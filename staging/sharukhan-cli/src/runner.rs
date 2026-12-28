//! `run`, `stop`, `watch` - the orchestration that eight bash drivers each
//! reimplemented.
//!
//! `run` decides, serialises, and then drives the phases itself: ISO
//! resolution, kickstart, VM creation, install, verification, teardown are all
//! in this process now (see `phases.rs`). What the eight bash drivers got
//! wrong often enough to be worth writing once lives here - the gates in front
//! of the work, and the record that makes it findable afterwards.

use crate::config::Config;
use crate::matrix::Permutation;
use crate::{build, disk, install, job, matrix, media, phases, proc, verify, vm, vmware};
use crate::oracle::RowVerdict;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// What to wait on: a build or an install already in flight. The two bash
/// names stay in the list even though the scripts are superseded - a copy of
/// either may still be running from before the port, and starting a second
/// install on top of one would corrupt both.
///
/// The builds are keyed on what they contend for, not on what launched them.
/// This list used to name only runPh5_normal, and on 2026-09-26 a sharukhan
/// build started beside `/tmp/runPh7-3-RC4.<rand>.sh`: another wrapper, the
/// same `python3 build.py` underneath, the same common tree, stage and
/// fixed-name tdnf sandbox containers. Every Photon build runs build.py
/// whatever wraps it - [`is_foreign`] catches that - and `runPh` covers the
/// wrapper family (runPh4, the runPh5 variants, runPh6, runPh7-*) in the
/// window before build.py starts.
const FOREIGN: &[&str] = &["bin/mc-run.sh", "bin/mc-build-iso.sh", "runPh"];

/// A process that contends with a build: a wrapper named in [`FOREIGN`], or
/// Photon's package builder itself, run by any wrapper.
fn is_foreign(cmd: &str) -> bool {
    proc::head_matches(cmd, FOREIGN) || proc::runs_python_script(cmd, "build.py")
}

pub struct RunOpts {
    pub only: Option<String>,
    pub all: bool,
    pub dry_run: bool,
    pub keep: bool,
    pub settle: u64,
    pub wait_idle: u64,
    pub log: Option<String>,
    /// Building an ISO is a policy decision, not a capability the harness
    /// lacks. It takes hours and shares $PHOTON_TREE/stage with every other
    /// build on the host, so it happens only when the operator says so.
    pub allow_build: bool,
    /// `--package-lifecycle`: after verify, install/test/remove every package
    /// the row's media offers (ADR-0008). None = off.
    pub lifecycle: Option<crate::pkglife::Opts>,
    /// `--reuse-since`: a row whose passed result was recorded at or after
    /// this stamp, with an identical fingerprint now, is not installed again.
    pub reuse_since: Option<String>,
    /// `--own-release`: only the rows of the configured release, built for
    /// the host's architecture - what a sync's gate decides on. Another
    /// release's rows (4.0) and build-only rows are left out, named.
    pub own_release: bool,
}

// ---------------------------------------------------------------- run ------

/// One ISO's worth of rows, with the verdict of the gates in front of it.
struct Group {
    key: String,
    iso: PathBuf,
    rows: Vec<Permutation>,
    /// None while the group is still admissible; Some(reason) once refused.
    refused: Option<String>,
    /// Left out by owner decision (`[excluded groups]`): not built, its rows
    /// not run, and neither passed nor failed. Never refused as well.
    excluded: Option<crate::variants::GroupExclusion>,
    /// The media observation, made exactly once. A later phase never re-derives
    /// it: evidence observed in one phase is authoritative.
    gate: Option<media::Gate>,
    age: u64,
    /// Dry run only: the ISO does not exist yet and a real run would build it.
    would_build: bool,
}

pub fn cmd_run(cfg: &Config, o: &RunOpts) -> Result<(), String> {
    if !o.all && o.only.is_none() {
        return Err("run needs --only <ids> or --all; it will not guess a selection".into());
    }
    let all_rows = matrix::rows(cfg)?;
    let sel = matrix::select(&all_rows, o.only.as_deref())?;
    // Before anything else: a malformed or stale exclusion stops the run
    // here, checked against the whole matrix.
    crate::exclusion::check_config(cfg, &all_rows)?;

    // --- what this host and this harness can actually drive ----------------
    println!("selection: {} row(s)", sel.len());
    let sel = in_scope_rows(cfg, &sel, o.own_release, &mut |m| println!("{m}"));
    let runnable = host_runnable(&sel, &mut |m| println!("{m}"));
    if runnable.is_empty() {
        return Err("nothing in the selection can be run autonomously on this host".into());
    }
    // `until` is decided for the groups of rows that would run, and an
    // undecidable one among them stops the run; a row this host refuses
    // anyway reads no tree for it.
    let exclusions = crate::exclusion::load_for_run(cfg, &all_rows, &runnable, &mut |m| println!("{m}"))?;
    println!("  {} row(s) can run autonomously", runnable.len());

    // --- serialisation -----------------------------------------------------
    // Chained on a recorded job, not on a generic idle poll. Two drivers
    // polling the same idle condition both wake when it clears, and both start
    // work; a row in the database is a completion marker one of them owns.
    let conn = job::open_rw(&cfg.memory_db)?;
    println!("\nserialisation");
    let mut stale = Vec::new();
    let mut live = Vec::new();
    for j in job::list(&conn, true)? {
        if j.is_live() {
            live.push(j);
        } else {
            stale.push(j);
        }
    }
    for j in &stale {
        println!(
            "  note    job {} claims 'running' but {} - it did not finish cleanly; \
             `sharukhan stop --job {}` will close it",
            j.id,
            j.liveness(),
            j.id
        );
    }
    if let Some(j) = live.first() {
        return Err(format!(
            "job {} ({} {}) is still running as pid {}; refusing to start a second one. \
             Watch it with `sharukhan watch --job {}` or end it with `sharukhan stop --job {}`",
            j.id,
            j.kind,
            j.label,
            j.pid.unwrap_or(0),
            j.id,
            j.id
        ));
    }
    println!("  ok      no sharukhan job is running");
    wait_for_idle(o.wait_idle)?;

    // --- disk, before anything starts --------------------------------------
    let vmstore = cfg.vm_root.to_str().unwrap_or("/");
    println!("\ndisk");
    match disk::admit(&disk::VM_RUN, "/", vmstore) {
        disk::Verdict::Admit => {
            let r = disk::space("/").map(|s| s.avail_gb).unwrap_or(0);
            let v = disk::space(vmstore).map(|s| s.avail_gb).unwrap_or(0);
            println!("  ok      / {r}G free, VM store {v}G free");
        }
        disk::Verdict::Refuse(why) => return Err(why),
    }

    let job = if o.dry_run {
        None
    } else {
        // --- the job, before anything slow -------------------------------------
        // Opened BEFORE the media phase: with --allow-build that phase is where the
        // hours go, and a job recorded only after it left every ISO build of a run
        // invisible to `watch` and unreachable by `stop`. A dry run records none.
        let stamp = job::stamp();
        let log_path = match &o.log {
            Some(p) => PathBuf::from(p),
            None => cfg.run_log_dir.join(format!("run-{stamp}.log")),
        };
        if let Some(dir) = log_path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        File::create(&log_path).map_err(|e| format!("{}: {e}", log_path.display()))?;

        // Every autonomous row authenticates with this key; a run that generates
        // kickstarts without one installs guests nothing can log into.
        phases::ensure_ssh_key(cfg, &mut |m| println!("  {m}"))?;
        cfg.guest_password()?;

        let label = runnable
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let pid = std::process::id() as i32;
        let job_id = job::start(&conn, "run", &label, pid, &log_path.to_string_lossy())?;
        // every container this job starts is labelled with it (builder::JOB_LABEL)
        std::env::set_var("SHARUKHAN_JOB", job_id.to_string());
        println!("\njob {job_id} (pid {pid}) -> {}", log_path.display());
        println!("  sharukhan watch --job {job_id}");
        println!("  sharukhan stop  --job {job_id}");
        Some((job_id, pid, label, log_path))
    };

    let mut jlog = match &job {
        Some((_, _, _, log_path)) => Some(
            OpenOptions::new()
                .append(true)
                .open(log_path)
                .map_err(|e| format!("{}: {e}", log_path.display()))?,
        ),
        None => None,
    };
    let (groups, admissible) = match prepare_media(cfg, o, &runnable, &exclusions, jlog.as_mut()) {
        Ok(v) => v,
        Err(e) => {
            if let (Some((job_id, _, _, _)), Some(f)) = (&job, jlog.as_mut()) {
                say(f, &format!("job {job_id} failed before any row ran: {e}"));
                job::finish(&conn, *job_id, job::FAILED)?;
            }
            return Err(e);
        }
    };

    if o.dry_run {
        println!("\nwould run {admissible} row(s), sequentially:");
        for g in &groups {
            if g.refused.is_some() || g.excluded.is_some() {
                continue;
            }
            for p in &g.rows {
                println!(
                    "  {:<5} {:<24} {}kickstart -> create-vm -> install -> verify{}{}",
                    p.id,
                    g.key,
                    if g.would_build { "[build ISO] -> " } else { "" },
                    if o.lifecycle.is_some() {
                        " -> package-lifecycle"
                    } else {
                        ""
                    },
                    if o.keep { "" } else { " -> teardown --purge" }
                );
            }
        }
        for (key, rows, why) in excluded_groups(&groups) {
            println!("  not run {key:<24} {rows}: {why}");
        }
        println!("\ndry run: no job recorded, nothing executed");
        return Ok(());
    }

    // --- execute -----------------------------------------------------------
    let (job_id, pid, label, log_path) = job.expect("a real run opened its job before the media phase");

    let mut logf = OpenOptions::new()
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("{}: {e}", log_path.display()))?;
    say(
        &mut logf,
        &format!("job {job_id} pid {pid} selection {label}"),
    );
    for g in &groups {
        if let Some(x) = &g.excluded {
            say(&mut logf, &format!("group {} {}; {} row(s) not run", g.key, x.describe(), g.rows.len()));
            continue;
        }
        match (&g.refused, &g.gate) {
            (Some(why), _) => say(&mut logf, &format!("group {} REFUSED: {why}", g.key)),
            (None, Some(gate)) => say(
                &mut logf,
                &format!(
                    "group {} admitted: media {} matches {}*, ISO {}s old",
                    g.key, gate.actual, gate.expected, g.age
                ),
            ),
            (None, None) => say(&mut logf, &format!("group {} admitted", g.key)),
        }
    }

    let mut attempted = 0usize;
    let mut halted: Option<String> = None;
    let mut failed: Vec<String> = Vec::new();
    let mut inconclusive: Vec<String> = Vec::new();
    let refused: Vec<String> = groups.iter().filter_map(|g| g.refused.as_ref().map(|w| format!("{} ({w})", g.key))).collect();
    let excluded: Vec<String> = excluded_groups(&groups).into_iter().map(|(k, rows, why)| format!("{k} [{rows}] ({why})")).collect();
    'outer: for g in &groups {
        if g.refused.is_some() || g.excluded.is_some() {
            continue;
        }
        for p in &g.rows {
            // Re-check before EVERY row, and stop rather than skip: one row
            // short of space means the next one is too.
            if let disk::Verdict::Refuse(why) = disk::admit(&disk::VM_RUN, "/", vmstore) {
                halted = Some(format!("stopped before {}: {why}", p.id));
                say(&mut logf, halted.as_ref().unwrap());
                println!("  {}", halted.as_ref().unwrap());
                break 'outer;
            }
            if let Some(since) = o.reuse_since.as_deref() {
                if let Some((checks, why)) = crate::reuse::find(cfg, p, &g.iso, since) {
                    crate::reuse::point_latest(&checks)?;
                    let line = format!("{}: {why}", p.id);
                    say(&mut logf, &format!("--- {} ---", p.id));
                    say(&mut logf, &line);
                    println!("  {line}");
                    continue;
                }
            }
            attempted += 1;
            say(&mut logf, &format!("--- {} ---", p.id));
            println!("  running {} ({})", p.id, g.key);
            let outcome = if p.is_build_only() {
                build_only_row(cfg, p, &g.iso, g.gate.as_ref(), &mut logf)
            } else {
                run_row(cfg, p, &g.iso, o.keep, o.lifecycle.as_ref(), &mut logf)
            };
            let line = match outcome {
                Ok((v, RowVerdict::Passed)) => format!("{}: {v}", p.id),
                Ok((v, RowVerdict::Failed)) => {
                    failed.push(format!("{} ({v})", p.id));
                    format!("{}: {v}", p.id)
                }
                Ok((v, RowVerdict::Inconclusive(why))) => {
                    inconclusive.push(format!("{} inconclusive: {why}", p.id));
                    format!("{}: inconclusive ({why}), neither passed nor failed: {v}", p.id)
                }
                Err(e) => {
                    failed.push(format!("{} ({e})", p.id));
                    format!("{}: {e}", p.id)
                }
            };
            say(&mut logf, &line);
            println!("  {line}");
        }
    }

    let outcome = run_outcome(&failed, &inconclusive, &refused, &excluded, halted.as_deref());
    let state = if outcome.is_err() { job::FAILED } else { job::DONE };
    say(
        &mut logf,
        &format!("job {job_id} {state}: {attempted} row(s) attempted"),
    );
    job::finish(&conn, job_id, state)?;

    // Fold this run's evidence into the memory database before reporting, so
    // the database is current the moment the run ends rather than whenever
    // someone next remembers to index it. Ingest is idempotent, so doing it
    // here costs nothing on a re-run - and a failure to index must not turn a
    // completed run into a failed one, so it is reported and swallowed.
    match crate::ingest::all(cfg) {
        Ok(sum) => say(
            &mut logf,
            &format!(
                "indexed: {} run(s), {} permutation result(s), {} check(s), {} package \
                 lifecycle record(s) in the memory database",
                sum.runs, sum.permutations, sum.checks, sum.packages
            ),
        ),
        Err(e) => {
            let m = format!("WARNING: could not index results into the memory database: {e}");
            say(&mut logf, &m);
            eprintln!("sharukhan: {m}");
        }
    }

    println!("\njob {job_id} {state}: {attempted} of {admissible} admissible row(s) attempted");
    println!("evidence: {}", log_path.display());
    println!("results:  sharukhan report --only {label}");
    match &outcome {
        Ok(summary) => {
            say(&mut logf, &format!("job {job_id} passed: {summary}"));
            println!("{summary}");
        }
        Err(e) => say(&mut logf, &format!("job {job_id} did not pass: {e}")),
    }
    outcome.map(|_| ())
}

/// The excluded groups of a run: key, row ids, and the decision.
fn excluded_groups(groups: &[Group]) -> Vec<(String, String, String)> {
    groups
        .iter()
        .filter_map(|g| {
            let x = g.excluded.as_ref()?;
            let ids: Vec<&str> = g.rows.iter().map(|p| p.id.as_str()).collect();
            Some((g.key.clone(), ids.join(","), x.describe()))
        })
        .collect()
}

/// The rows of `sel` this run is about; every other one is named, skipped.
/// `--own-release` keeps the configured release's rows built for the host's
/// architecture (another release's rows and build-only rows are left out);
/// a configured kernel or systemd profile leaves out another release's rows
/// (matrix::profile_skip).
fn in_scope_rows(cfg: &Config, sel: &[Permutation], own_release: bool, say: &mut dyn FnMut(&str)) -> Vec<Permutation> {
    let mut out = Vec::new();
    for p in sel {
        if own_release && (p.release.as_deref().is_some_and(|r| r != cfg.release) || p.is_build_only()) {
            say(&format!("  skipped {:<5} not the configured release on this architecture (--own-release)", p.id));
        } else if let Some(why) = matrix::profile_skip(cfg, p) {
            say(&format!("  skipped {:<5} {why}", p.id));
        } else {
            out.push(p.clone());
        }
    }
    out
}

/// The rows of `sel` this host and harness can drive on their own; every
/// other one is named with the reason.
fn host_runnable(sel: &[Permutation], say: &mut dyn FnMut(&str)) -> Vec<Permutation> {
    let mut runnable = Vec::new();
    for p in sel {
        if let Some(why) = p.unrunnable_reason() {
            // The REASON, not just the refusal: a row absent from a run is
            // only recoverable a year later if the run said why.
            say(&format!("  refused {:<5} {why}", p.id));
        } else if p.needs_operator() {
            say(&format!(
                "  refused {:<5} mode=ui needs a human at the console: \
                 `sharukhan card --id {}`, then `install --id {} --mode interactive`, \
                 then `verify --id {}`",
                p.id, p.id, p.id, p.id
            ));
        } else {
            runnable.push(p.clone());
        }
    }
    runnable
}

/// The order build roots are built in, so each reuses what the ones before
/// it downloaded: the mainline root first (its stage/SOURCES is the source
/// cache every subrelease root restores from), then the pinned subreleases,
/// then another release (its published RPMs and sources go to the shared
/// caches under the work directory), then the emulated architecture last -
/// its builds are the slowest, and nothing on this host reuses their output.
/// Within a root, the row order of the matrix.
pub fn root_rank(p: &Permutation) -> (bool, bool, u32) {
    (p.arch() != std::env::consts::ARCH, p.release.is_some(), p.subrelease.unwrap_or(0))
}

/// Group rows by the ISO that serves them. The groups are ordered by their
/// build root ([`root_rank`], stable), and within a root keep matrix order,
/// so the cheap rows of a cached ISO run before anything that needs another
/// one of the same root.
fn group_rows(cfg: &Config, rows: &[Permutation]) -> Vec<Group> {
    let mut out = group_rows_in_matrix_order(cfg, rows);
    out.sort_by_key(|g| root_rank(&g.rows[0]));
    out
}

fn group_rows_in_matrix_order(cfg: &Config, rows: &[Permutation]) -> Vec<Group> {
    let mut out: Vec<Group> = Vec::new();
    for p in rows {
        let key = p.iso_key();
        if let Some(g) = out.iter_mut().find(|g| g.key == key) {
            g.rows.push(p.clone());
            continue;
        }
        out.push(Group {
            key,
            iso: build::IsoRequest::for_row(p, cfg).dir(cfg).join("photon.iso"),
            rows: vec![p.clone()],
            refused: None,
            excluded: None,
            gate: None,
            age: 0,
            would_build: false,
        });
    }
    out
}

/// Wait for foreign build/install work, bounded. The bash form waited forever,
/// which is only safe when a human is watching.
///
/// Called before every build, not only by `run`: `build` and `build-iso` start
/// the same build.py and used to check nothing at all.
pub fn wait_for_idle(max_secs: u64) -> Result<(), String> {
    let mut waited = 0;
    loop {
        let busy = proc::matching_by(is_foreign);
        if busy.is_empty() {
            println!("  ok      no mc-run / mc-build-iso / runPh* / build.py in flight");
            return Ok(());
        }
        if waited >= max_secs {
            let who: Vec<String> = busy
                .iter()
                .map(|p| format!("pid {} {}", p.pid, first_words(&p.cmdline, 6)))
                .collect();
            return Err(format!(
                "foreign work is in flight: {}. ISO builds share $PHOTON_TREE/stage and the VM \
                 store cannot hold two installs, so this would corrupt both. Wait, or pass \
                 --wait-idle <sec>",
                who.join("; ")
            ));
        }
        println!(
            "  wait    {} process(es) in flight, waited {waited}s of {max_secs}s",
            busy.len()
        );
        std::thread::sleep(std::time::Duration::from_secs(15));
        waited += 15;
    }
}

/// One row, end to end: kickstart, VM, install, verify, teardown.
///
/// Sequential by design. Every ISO build shares $PHOTON_TREE/stage, and the VM
/// store cannot hold many installed VMs at once.
fn run_row(
    cfg: &Config,
    p: &Permutation,
    iso: &Path,
    keep: bool,
    lifecycle: Option<&crate::pkglife::Opts>,
    logf: &mut File,
) -> Result<(String, RowVerdict), String> {
    let mut log = |m: &str| {
        say(logf, m);
        println!("    {m}");
    };

    let ks = if p.mode == "ks" {
        let path = phases::write_kickstart(cfg, p)?;
        log(&format!("kickstart {}", path.display()));
        Some(std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?)
    } else {
        None
    };

    // Every row starts from a fresh disk. A VM left behind by an earlier
    // create-vm/install - still powered on, its disk held open by VMware -
    // made recreate's stash fail silently, and create then booted the OLD
    // installation: c03 was "installed" in 18 seconds on 2026-09-13 and passed
    // on a disk that predated the ISO under test. Teardown stops our own VM and
    // stashes its disk chain first; create refuses if a disk still survives.
    if cfg.vm_dir(&p.id).is_dir() {
        vm::teardown(cfg, &p.id, false, &mut log)?;
    }
    let vmrow = vm::create(cfg, p, iso, ks, true, &mut log)?;
    let facts = install::run(
        cfg,
        &vmrow,
        &install::Opts {
            mode: install::Mode::Auto,
            timeout_sec: cfg.install_timeout_sec,
            no_wait: false,
            second_nic: p.net.needs_second_nic(),
        },
        &mut log,
    )?;

    // Verify regardless of the install result. An install that failed with
    // Error(1011) still has a serial log, and that log is the evidence for
    // WHY - discarding it because the install "did not work" throws away the
    // finding the row exists to produce.
    let stamp = job::stamp();
    // The lifecycle needs an installed guest; on a failed install there is
    // nothing to put packages on, and verify records why.
    let lc = lifecycle.filter(|_| facts.install_result == install::INSTALLED);
    let v = verify::run(cfg, p, None, &stamp, lc, None, &mut log)?;
    let verdict = format!(
        "{} checks, {} pass, {} fail (install {})",
        v.checks.total(),
        v.checks.pass,
        v.checks.fail,
        facts.install_result
    );
    let passed = row_verdict(&facts, &v.checks);

    if keep && facts.install_result == install::INSTALLED {
        log("--keep: leaving the VM up");
    } else if keep {
        // A VM whose install did not finish holds a hung installer: nothing
        // will ever inspect it live, and left running it holds RAM while every
        // later row installs beside it. Its DISK is the evidence - the
        // 2026-09-27 k03 diagnosis read it offline - so power off, keep files.
        let stopped = vm::power_off_keep(cfg, &p.id);
        log(&format!(
            "--keep: install {}; VM {}, disk kept at {}",
            facts.install_result,
            if stopped { "powered off" } else { "was not running" },
            cfg.vm_dir(&p.id).display()
        ));
    } else {
        vm::teardown(cfg, &p.id, true, &mut log)?;
    }
    Ok((verdict, passed))
}

/// What a row comes to: oracle::row_verdict over the checks verify
/// recorded, the same rule `report` applies to them. An inconclusive row's
/// reason names the outage the install measured.
fn row_verdict(facts: &install::Facts, checks: &crate::evidence::Checks) -> RowVerdict {
    match crate::oracle::row_verdict(checks.inconclusive.as_deref(), checks.fail, facts.install_result == install::INSTALLED) {
        RowVerdict::Inconclusive(cause) if cause == "interop" => {
            RowVerdict::Inconclusive(format!("WSL interop down {}s", facts.interop_down))
        }
        v => v,
    }
}

/// A build-only row (its guest cannot run on this host): the verdict is the
/// built ISO and the checks its media allow - the media gate the run already
/// made, and oracle::media on the ISO - recorded as evidence like any row's,
/// and never an install.
fn build_only_row(cfg: &Config, p: &Permutation, iso: &Path, gate: Option<&media::Gate>, logf: &mut File) -> Result<(String, RowVerdict), String> {
    use crate::evidence::{Checks, Status};
    // everything that can fail before Checks::init: init points the row's
    // checks-latest at the new file, and a file left with its meta lines
    // alone would read as a passed row in `report`
    let attribution = crate::evidence::load_attribution_file(&cfg.check_prs)?;
    let real = std::fs::canonicalize(iso).map_err(|e| format!("{}: {e}", iso.display()))?;
    let stamp = job::stamp();
    let mut c = Checks::init(&cfg.results_dir, &p.id, &stamp)?;
    c.attribution = attribution;
    c.check("meta.doc_verdict", Status::Info, "", &p.doc, "what ISO-PERMUTATION-MATRIX.md records");
    c.check("meta.expected", Status::Info, "", &p.expect, "expected with all PRs applied");
    let sum = iso.parent().map(|d| d.join("photon.iso.sha256")).and_then(|f| std::fs::read_to_string(f).ok()).unwrap_or_default();
    // the media must be for the row's architecture: its RPMs, its EFI
    // loaders and its EFI-stub kernels
    match crate::isocontent::media_arch(iso, p.arch()) {
        Ok((bad, seen)) if bad.is_empty() => c.check(
            "build.iso",
            Status::Pass,
            p.arch(),
            &real.display().to_string(),
            &format!("built for {}; sha256 {}; {}", p.arch(), sum.trim(), seen.join("; ")),
        ),
        Ok((bad, _)) => c.check("build.iso", Status::Fail, p.arch(), &real.display().to_string(), &format!("the media are not {} media: {}", p.arch(), bad.join("; "))),
        Err(e) => c.check("build.iso", Status::Fail, p.arch(), &real.display().to_string(), &format!("the media's architecture cannot be read: {e}")),
    }
    match gate {
        Some(g) => c.check(
            "media.poi_rpm",
            if g.ok { Status::Pass } else { Status::Fail },
            &format!("{}*", g.expected),
            &g.actual,
            "the installer on the media is the one the build expected",
        ),
        None => c.check("media.poi_rpm", Status::Fail, "a media gate", "none", "the run made no media gate for this ISO"),
    }
    crate::oracle::media(iso, &p.iso_type, &mut c);
    c.check(
        "install",
        Status::Skip,
        "",
        "build-only",
        &format!("an {} guest cannot run under VMware on this {} host", p.arch(), std::env::consts::ARCH),
    );
    let s = c.summary();
    say(logf, &s);
    println!("    {s}");
    // the one rule run and report judge a row by; the build completed (the
    // ISO is there), and no install means no interop-bound boot wait
    let verdict = crate::oracle::row_verdict(c.inconclusive.as_deref(), c.fail, true);
    Ok((format!("{} checks, {} pass, {} fail (build-only)", c.total(), c.pass, c.fail), verdict))
}

/// What a run comes to. A run with a failed row, or an admissible row whose
/// ISO could not be had, did not pass - whatever else went well - and says
/// which; a caller such as a sync's GATE stage reads only this.
///
/// A group excluded by owner decision is neither: it does not fail the run,
/// and the summary of a passed run names it as not run, never as passed.
///
/// An inconclusive row (RowVerdict::Inconclusive) is like a halt with a
/// named reason: the run did not pass, but the row is not listed as failed.
pub fn run_outcome(failed: &[String], inconclusive: &[String], refused: &[String], excluded: &[String], halted: Option<&str>) -> Result<String, String> {
    let not_run = (!excluded.is_empty()).then(|| {
        format!(
            "{} ISO group(s) excluded by decision, their rows not run and neither passed nor failed: {}",
            excluded.len(),
            excluded.join("; ")
        )
    });
    let mut why = Vec::new();
    if let Some(h) = halted {
        why.push(h.to_string());
    }
    if !failed.is_empty() {
        why.push(format!("{} row(s) failed: {}", failed.len(), failed.join(", ")));
    }
    if !inconclusive.is_empty() {
        why.push(format!("{} row(s) neither passed nor failed: {}", inconclusive.len(), inconclusive.join(", ")));
    }
    if !refused.is_empty() {
        why.push(format!("{} ISO group(s) refused, their rows not run: {}", refused.len(), refused.join("; ")));
    }
    match (why.is_empty(), not_run) {
        (true, None) => Ok("every admissible row passed".into()),
        (true, Some(n)) => Ok(format!("every admissible row passed; {n}")),
        (false, None) => Err(why.join("; ")),
        (false, Some(n)) => Err(format!("{}; {n}", why.join("; "))),
    }
}

/// The media phase: one ISO per group, resolved - and with --allow-build,
/// built - before any row runs. Its own function so a failure here can
/// close the job it runs under instead of leaving it claiming 'running'.
fn prepare_media(
    cfg: &Config,
    o: &RunOpts,
    runnable: &[Permutation],
    exclusions: &[crate::exclusion::Decision],
    mut jlog: Option<&mut File>,
) -> Result<(Vec<Group>, usize), String> {
    // --- media, once per ISO -----------------------------------------------
    let mut groups = group_rows(cfg, &runnable);
    println!("\nmedia");
    for g in &mut groups {
        // Excluded by owner decision: never built. Asked only what a build
        // WOULD do (plan, as a dry run asks), so a group that has become
        // runnable is pointed out - and still left out: lifting a decision
        // is the owner's, not the cache's.
        if let Some(d) = crate::exclusion::in_force(exclusions, &g.key) {
            let x = &d.excl;
            println!("  EXCLUDED {:<23} {}; {} row(s) not run", g.key, d.label(), g.rows.len());
            let req = build::IsoRequest::for_row(&g.rows[0], cfg);
            if let Ok(build::Plan::Cached(iso)) = build::plan(cfg, &req, false, o.allow_build) {
                println!(
                    "  notice   {:<23} a current ISO is cached ({}), so the group could run; it stays excluded \
                     until line {} of {} is removed",
                    g.key,
                    iso.display(),
                    x.line,
                    cfg.variants_file.label()
                );
            }
            g.excluded = Some(x.clone());
            continue;
        }
        // Asked for EVERY group, cached or not. Asking only when photon.iso was
        // missing let a cached ISO built from other inputs (another driver,
        // another variant patch, no inputs.txt at all) pass as current: the
        // run then tested media nobody would ship (2026-09-27).
        {
            // With --allow-build this is where the hours go; without it, the
            // refusal names the exact command that would do it.
            let req = build::IsoRequest::for_row(&g.rows[0], cfg);
            // A dry run only asks what resolve WOULD do. Calling resolve here
            // with --allow-build is how a dry run once purged stage/RPMS and
            // started an ISO build (2026-09-26).
            if o.dry_run {
                match build::plan_explained(cfg, &req, false, o.allow_build) {
                    Ok((build::Plan::Build(iso), stale)) => {
                        println!(
                            "  would build {:<20} {} - hours; its media is checked once it exists",
                            g.key,
                            iso.display()
                        );
                        // the reason a real run prints before it builds
                        if let Some(why) = stale {
                            println!("              the cached ISO is not reused: {why}");
                        }
                        g.iso = iso;
                        g.would_build = true;
                        continue;
                    }
                    Ok((build::Plan::Cached(iso), _)) => g.iso = iso,
                    Err(why) => {
                        g.refused = Some(why);
                        println!("  REFUSED {:<24} {}", g.key, g.refused.as_ref().unwrap());
                        continue;
                    }
                }
            } else {
                // Checked again before EVERY build: a run can build several
                // ISOs over many hours, and the check at the start says
                // nothing about a build started since.
                if matches!(build::plan(cfg, &req, false, o.allow_build), Ok(build::Plan::Build(_))) {
                    wait_for_idle(o.wait_idle)?;
                    // one build at a time, and none that would fill the disk:
                    // the run stops here rather than start a root it cannot finish
                    let avail = crate::disk::build_floor(&cfg.work, &format!("the build of {}", g.key))?;
                    println!("  ok      {avail} GB free on {} (floor {} GB)", cfg.work.display(), crate::disk::min_free_gb());
                }
                if let Some(f) = jlog.as_deref_mut() {
                    say(f, &format!("building {} for {} row(s); the build log is named below and in the build-logs directory", g.key, g.rows.len()));
                }
                let mut say = |m: &str| println!("  build   {m}");
                match build::resolve(cfg, &req, false, o.allow_build, &mut say) {
                    Ok(iso) => g.iso = iso,
                    Err(why) => {
                        g.refused = Some(why);
                        println!("  REFUSED {:<24} {}", g.key, g.refused.as_ref().unwrap());
                        continue;
                    }
                }
            }
        }
        // Finding #29 asks for a settle delay. Refusing instead skipped a whole
        // group when a campaign's last build flowed straight into its run
        // (c01, 2026-09-13: "written 48s ago"), and the report went on showing
        // that row's result from an earlier run. The wait states the measured
        // age and the seconds left, and is bounded by --settle itself.
        let settled = match media::settled(&g.iso, o.settle) {
            // A dry run changes nothing and must not block either: it reports
            // the wait a real run would make, then carries on as if settled.
            Err(media::Unsettled::Young { age, remaining, .. }) if o.dry_run => {
                println!(
                    "  would wait {:<21} {} was written {age}s ago; --settle {} needs {remaining}s more (finding #29)",
                    g.key,
                    g.iso.display(),
                    o.settle
                );
                Ok(age)
            }
            Err(media::Unsettled::Young { age, remaining, .. }) => {
                println!(
                    "  waiting {:<24} {} was written {age}s ago; --settle {} needs {remaining}s more (finding #29)",
                    g.key,
                    g.iso.display(),
                    o.settle
                );
                std::thread::sleep(std::time::Duration::from_secs(remaining + 2));
                media::settled(&g.iso, o.settle)
            }
            other => other,
        };
        match settled {
            Ok(age) => g.age = age,
            Err(why) => {
                g.refused = Some(why.to_string());
                println!("  REFUSED {:<24} {}", g.key, g.refused.as_ref().unwrap());
                continue;
            }
        }
        // the linked ISO must be the one its cache entry recorded: a store
        // emptied and refilled under the same name hands over other media
        if let Some(dir) = g.iso.parent() {
            if let Err(why) = crate::cachecheck::iso_matches_record(dir) {
                g.refused = Some(why);
                println!("  REFUSED {:<24} {}", g.key, g.refused.as_ref().unwrap());
                continue;
            }
        }
        let patch = cfg
            .variant_patches
            .join(format!("poi-{}.patch", g.rows[0].poi));
        // another release's ISO is gated against the installer its own tree's
        // spec builds, which its build recorded; this release's variant
        // patches say nothing about it
        let req = build::IsoRequest::for_row(&g.rows[0], cfg);
        let gated = if crate::relbuild::other_release(cfg, &req).is_some() {
            crate::relbuild::gate(&g.iso)
        } else {
            media::gate(
                &g.iso,
                &patch,
                &cfg.for_subrelease(g.rows[0].subrelease).photon_tree,
                g.rows[0].subrelease,
                cfg.kernel.as_ref().map(|k| k.installer_release_bump).unwrap_or(0),
            )
        };
        match gated {
            Ok(gate) => {
                println!(
                    "  {} {:<24} media has {} (expected {}*), written {}s ago",
                    if gate.ok { "ok     " } else { "REFUSED" },
                    g.key,
                    gate.actual,
                    gate.expected,
                    g.age
                );
                if !gate.ok {
                    g.refused = Some(format!(
                        "media carries {} but this variant asks for {}* - verdicts would be meaningless",
                        gate.actual, gate.expected
                    ));
                }
                g.gate = Some(gate);
            }
            Err(why) => {
                g.refused = Some(why);
                println!("  REFUSED {:<24} {}", g.key, g.refused.as_ref().unwrap());
            }
        }
    }

    let admissible: usize = groups
        .iter()
        .filter(|g| g.refused.is_none() && g.excluded.is_none())
        .map(|g| g.rows.len())
        .sum();
    if admissible == 0 {
        return Err("every ISO group was refused or excluded by decision; nothing would be run".into());
    }
    Ok((groups, admissible))
}

fn say(f: &mut File, msg: &str) {
    let _ = writeln!(f, "[sharukhan {}] {msg}", job::now());
    let _ = f.flush();
}

fn first_words(s: &str, n: usize) -> String {
    s.split_whitespace().take(n).collect::<Vec<_>>().join(" ")
}

// --------------------------------------------------------------- stop ------

pub fn cmd_stop(cfg: &Config, target: Option<i64>, all: bool, dry: bool) -> Result<(), String> {
    let conn = job::open_rw(&cfg.memory_db)?;
    let jobs = match (target, all) {
        (Some(id), _) => vec![job::get(&conn, id)?.ok_or_else(|| format!("no job {id}"))?],
        (None, true) => job::list(&conn, true)?,
        (None, false) => return Err("stop needs --job <id> or --all".into()),
    };
    if jobs.is_empty() {
        println!("no job is running");
        return Ok(());
    }

    for j in &jobs {
        println!(
            "job {} {} {} (state {}, {})",
            j.id,
            j.kind,
            j.label,
            j.state,
            j.liveness()
        );
        if j.state != job::RUNNING {
            println!(
                "  already {} at {}; nothing to signal",
                j.state, j.finished_at
            );
            continue;
        }
        if !j.is_live() {
            // The crashed-driver case. The row is stale, not true.
            if dry {
                println!("  would close the row: {}", j.liveness());
                continue;
            }
            job::finish(&conn, j.id, job::STOPPED)?;
            println!("  {} - closed the row, no process to signal", j.liveness());
            continue;
        }

        let pid = j.pid.unwrap_or(0) as i32;
        let kids = proc::descendants(pid);
        println!("  pid {pid} plus {} descendant(s)", kids.len());
        for k in &kids {
            println!("    {} {}", k.pid, first_words(&k.cmdline, 8));
        }
        let containers = crate::builder::job_containers(j.id).unwrap_or_default();
        if !containers.is_empty() {
            println!("  {} container(s) of the job: {}", containers.len(), containers.join(" "));
        }
        if dry {
            println!("  dry run: nothing signalled");
            continue;
        }

        // The parent first, so it cannot start another row while its children
        // are being ended.
        proc::signal(pid, proc::SIGTERM);
        for k in &kids {
            proc::signal(k.pid, proc::SIGTERM);
        }
        let mut left = survivors(pid, &kids);
        let mut waited = 0;
        while !left.is_empty() && waited < 10 {
            std::thread::sleep(std::time::Duration::from_secs(1));
            waited += 1;
            left = survivors(pid, &kids);
        }
        if !left.is_empty() {
            println!(
                "  {} process(es) ignored SIGTERM after {waited}s; sending SIGKILL",
                left.len()
            );
            for p in &left {
                proc::signal(*p, proc::SIGKILL);
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
            left = survivors(pid, &kids);
        }
        // the processes are gone; a container they started may not be
        match crate::builder::stop_job_containers(j.id) {
            Ok(still) if still.is_empty() => {
                if !containers.is_empty() {
                    println!("  its container(s) stopped");
                }
            }
            Ok(still) => println!("  container(s) still running after docker stop: {} - `docker stop` them", still.join(" ")),
            Err(e) => println!("  could not list the job's containers: {e}"),
        }
        job::finish(&conn, j.id, job::STOPPED)?;
        if left.is_empty() {
            println!("  stopped after {waited}s; job {} closed", j.id);
        } else {
            // Never claim a kill that did not happen.
            println!(
                "  job {} closed, but {} process(es) are STILL ALIVE: {}",
                j.id,
                left.len(),
                left.iter()
                    .map(|p| p.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }

    // A VM outlives the driver that started it. Powering one off is
    // mc-teardown.sh's job - it has stash-not-delete and UEFI NVRAM semantics
    // that must not be duplicated - and this host also runs VMs that are not
    // ours. So: report, never act.
    report_vms(cfg, "still powered on");
    Ok(())
}

fn survivors(root: i32, kids: &[proc::Proc]) -> Vec<i32> {
    let mut out = Vec::new();
    if proc::alive(root) {
        out.push(root);
    }
    for k in kids {
        if proc::alive(k.pid) {
            out.push(k.pid);
        }
    }
    out
}

/// Which VMs are up, split into ours and everything else. The inventory is the
/// authority; no exit code is consulted.
fn report_vms(cfg: &Config, when: &str) {
    let Ok(all) = matrix::rows(cfg) else {
        return;
    };
    match vmware::running(&cfg.vmrun) {
        Ok(list) => {
            let mine: Vec<&str> = all
                .iter()
                .filter(|p| {
                    let vm = format!("mc-{}.vmx", p.id).to_lowercase();
                    list.iter().any(|l| l.to_lowercase().contains(&vm))
                })
                .map(|p| p.id.as_str())
                .collect();
            let others = list.len() - mine.len();
            if mine.is_empty() {
                println!("\nno matrix VM is {when} ({others} other VM(s) on this host, untouched)");
            } else {
                println!(
                    "\nmatrix VMs {when}: {} - not powered off; use `sharukhan teardown --id <id>`",
                    mine.join(", ")
                );
                println!("{others} other VM(s) on this host, untouched");
            }
        }
        Err(e) => println!("\nVM inventory unavailable: {e}"),
    }
}

// -------------------------------------------------------------- watch ------

pub fn cmd_watch(
    cfg: &Config,
    target: Option<i64>,
    once: bool,
    interval: u64,
) -> Result<(), String> {
    let conn = job::open_rw(&cfg.memory_db)?;
    match target {
        None => {
            snapshot(cfg, &conn)?;
            Ok(())
        }
        Some(id) => follow(cfg, &conn, id, once, interval),
    }
}

fn snapshot(cfg: &Config, conn: &rusqlite::Connection) -> Result<(), String> {
    let jobs = job::list(conn, false)?;
    if jobs.is_empty() {
        println!("no jobs recorded");
    } else {
        println!(
            "  {:<4} {:<8} {:<9} {:<26} {:<20} {}",
            "JOB", "KIND", "STATE", "LIVENESS", "STARTED", "LABEL"
        );
        for j in &jobs {
            let liveness = if j.state == job::RUNNING {
                j.liveness().to_string()
            } else {
                format!("pid {}", j.pid.unwrap_or(0))
            };
            println!(
                "  {:<4} {:<8} {:<9} {:<26} {:<20} {}",
                j.id, j.kind, j.state, liveness, j.started_at, j.label
            );
        }
        let confused: Vec<i64> = jobs
            .iter()
            .filter(|j| j.state == job::RUNNING && !j.is_live())
            .map(|j| j.id)
            .collect();
        if !confused.is_empty() {
            println!(
                "\njob(s) {} claim 'running' but their process is gone - they did not finish \
                 cleanly. `sharukhan stop --job <id>` closes the row.",
                confused
                    .iter()
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    report_vms(cfg, "up");
    let vmstore = cfg.vm_root.to_str().unwrap_or("/");
    for (label, path) in [("/", "/"), ("VM store", vmstore)] {
        match disk::space(path) {
            Some(s) => println!("{:<10} {}G free ({}% used)", label, s.avail_gb, s.use_pct),
            None => println!("{label:<10} unreadable"),
        }
    }
    Ok(())
}

fn follow(
    cfg: &Config,
    conn: &rusqlite::Connection,
    id: i64,
    once: bool,
    interval: u64,
) -> Result<(), String> {
    let j = job::get(conn, id)?.ok_or_else(|| format!("no job {id}"))?;
    println!(
        "job {} {} {} - state {}, {}, started {}",
        j.id,
        j.kind,
        j.label,
        j.state,
        j.liveness(),
        j.started_at
    );
    println!("log {}", j.log_path);
    let log = PathBuf::from(&j.log_path);

    if once {
        tail(&log, 20);
        return finished_verdict(&j);
    }

    // Start from the end of the log so following an in-flight job does not
    // replay hours of output, but show the last few lines for context.
    tail(&log, 10);
    let mut offset = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
    loop {
        let cur = job::get(conn, id)?.ok_or_else(|| format!("job {id} disappeared"))?;
        offset = drain(&log, offset);
        if cur.state != job::RUNNING {
            println!("\njob {id} finished: {} at {}", cur.state, cur.finished_at);
            report_vms(cfg, "up");
            return finished_verdict(&cur);
        }
        if !cur.is_live() {
            // The failure that made a bash waiter loop forever: waiting on
            // something that is already gone. Say so and stop.
            println!(
                "\njob {id} still says 'running' but {} - it did not finish cleanly. \
                 `sharukhan stop --job {id}` closes the row.",
                cur.liveness()
            );
            return Err(format!("job {id} died without finishing"));
        }
        std::thread::sleep(std::time::Duration::from_secs(interval.max(1)));
    }
}

fn finished_verdict(j: &job::Job) -> Result<(), String> {
    match j.state.as_str() {
        job::DONE => Ok(()),
        job::RUNNING => Ok(()),
        other => Err(format!("job {} ended {other}", j.id)),
    }
}

fn tail(log: &Path, lines: usize) {
    let Ok(text) = std::fs::read_to_string(log) else {
        println!("(log not readable yet: {})", log.display());
        return;
    };
    let all: Vec<&str> = text.lines().collect();
    for l in all.iter().skip(all.len().saturating_sub(lines)) {
        println!("  {l}");
    }
}

/// Print whatever was appended since `from` and return the new offset. A log
/// that shrank (rotated or recreated) restarts from zero rather than seeking
/// past the end and printing nothing forever.
fn drain(log: &Path, from: u64) -> u64 {
    let len = std::fs::metadata(log).map(|m| m.len()).unwrap_or(0);
    let start = if len < from { 0 } else { from };
    let Ok(mut f) = File::open(log) else {
        return start;
    };
    if f.seek(SeekFrom::Start(start)).is_err() {
        return start;
    }
    let mut buf = String::new();
    if f.read_to_string(&mut buf).is_err() {
        return start;
    }
    for l in buf.lines() {
        println!("  {l}");
    }
    start + buf.len() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_passes_only_when_every_row_passed_and_every_iso_was_had() {
        assert_eq!(run_outcome(&[], &[], &[], &[], None).unwrap(), "every admissible row passed");
        let e = run_outcome(&["n05 (19 checks, 8 pass, 1 fail (install installed))".into()], &[], &[], &[], None).unwrap_err();
        assert!(e.starts_with("1 row(s) failed: n05"), "{e}");
        let e = run_outcome(&[], &[], &["full/2.8/equivalent (build failed)".into()], &[], None).unwrap_err();
        assert!(e.contains("1 ISO group(s) refused") && e.contains("full/2.8/equivalent"), "{e}");
        let e = run_outcome(&["k03 (boom)".into()], &[], &[], &[], Some("stopped before k04: disk")).unwrap_err();
        assert!(e.starts_with("stopped before k04") && e.contains("k03"), "{e}");
    }

    /// An excluded group is neither passed nor failed: alone it does not
    /// fail the run, it never hides a failure or a refusal, and a passed
    /// run's summary names its rows as not run - never as passed.
    #[test]
    fn an_excluded_group_neither_passes_nor_fails_the_run() {
        let ex = vec!["minimal/2.8/equivalent/sr90 [e01,e02] (excluded by decision (2026-12-27): FIPS checks)".to_string()];
        let ok = run_outcome(&[], &[], &[], &ex, None).unwrap();
        assert!(ok.starts_with("every admissible row passed; 1 ISO group(s) excluded by decision"), "{ok}");
        assert!(ok.contains("not run and neither passed nor failed") && ok.contains("e01,e02") && ok.contains("2026-12-27"), "{ok}");
        let e = run_outcome(&["k16 (install timeout)".into()], &[], &[], &ex, None).unwrap_err();
        assert!(e.starts_with("1 row(s) failed: k16") && e.contains("excluded by decision"), "{e}");
        let e = run_outcome(&[], &[], &["full/2.8/prebuilt/sr93 (build failed)".into()], &ex, None).unwrap_err();
        assert!(e.contains("1 ISO group(s) refused") && e.contains("sr93"), "{e}");
        let e = run_outcome(&[], &[], &[], &ex, Some("stopped before k04: disk")).unwrap_err();
        assert!(e.starts_with("stopped before k04"), "{e}");
    }

    /// An inconclusive row fails the run with its reason named, and is not
    /// listed as a failed row.
    #[test]
    fn an_inconclusive_row_is_named_but_not_failed() {
        let e = run_outcome(&[], &["k16 inconclusive: WSL interop down 87600s".into()], &[], &[], None).unwrap_err();
        assert_eq!(e, "1 row(s) neither passed nor failed: k16 inconclusive: WSL interop down 87600s");
        assert!(!e.contains("row(s) failed"), "not listed as failed: {e}");
        // the row's verdict is the oracle's over its checks
        let d = crate::safepath::test_base().join(format!("sharukhan-rv-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let mut ck = crate::evidence::Checks::init(&d, "k16", "20261228T000000Z").unwrap();
        ck.echo = false;
        let f = |r: &str, down: u64| install::Facts { install_result: r.into(), interop_down: down, ..Default::default() };
        ck.check("media.iso", crate::evidence::Status::Pass, "", "x", "");
        assert_eq!(row_verdict(&f(install::INSTALLED, 0), &ck), RowVerdict::Passed);
        assert_eq!(row_verdict(&f(install::TIMEOUT, 2410), &ck), RowVerdict::Failed, "a plain timeout fails");
        ck.check(crate::oracle::INCONCLUSIVE_CHECK, crate::evidence::Status::Info, "", "interop", "");
        assert_eq!(row_verdict(&f(install::TIMEOUT_INTEROP, 87600), &ck), RowVerdict::Inconclusive("WSL interop down 87600s".into()));
        // a real failure beside the outage is never hidden
        ck.check("install.ansible_no_assert", crate::evidence::Status::Fail, "0", "1", "");
        assert_eq!(row_verdict(&f(install::TIMEOUT_INTEROP, 87600), &ck), RowVerdict::Failed);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A selected group the host refuses anyway (here mode=ui) is no
    /// selection for `until`: an undecidable one does not stop the run.
    #[test]
    fn an_unrunnable_selected_group_does_not_decide_its_until() {
        let sel = crate::matrix::parse(
            "u01 minimal 2.8 no ext4 ui none pass pass equivalent v4-dhcp-untag efi 90\n\
             k16 full latest yes btrfs ks none pass pass prebuilt v4-dhcp-untag efi\n",
            "test",
        )
        .unwrap();
        let mut said = Vec::new();
        let runnable = host_runnable(&sel, &mut |m| said.push(m.to_string()));
        assert_eq!(runnable.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), vec!["k16"]);
        assert!(said.iter().any(|m| m.contains("refused u01") && m.contains("mode=ui")), "{said:?}");
        let excl = crate::variants::GroupExclusion {
            key: sel[0].iso_key(),
            decided: "2026-12-27".into(),
            until: Some(crate::variants::Until::Kernel("6.1.196-3.ph5".into())),
            reason: "FIPS checks".into(),
            line: 3,
        };
        let keys: Vec<String> = runnable.iter().map(Permutation::iso_key).collect();
        let mut asked = 0;
        let r = crate::exclusion::resolve(&[excl], &sel, "2026-12-28", &|k| keys.iter().any(|x| x == k), &mut |_| {
            asked += 1;
            Err("no tree".into())
        });
        let d = crate::exclusion::for_run(r, "v", &mut |_| {}).unwrap();
        assert_eq!(asked, 0);
        assert_eq!(d[0].state, crate::exclusion::State::Unchecked);
    }

    /// The excluded groups a run reports: key, its rows, the decision.
    #[test]
    fn excluded_groups_name_their_rows_and_decision() {
        let cfg = crate::config::Config::defaults();
        let rows = crate::matrix::parse(
            "e01 minimal 2.8 no ext4 ks none pass pass equivalent v4-dhcp-untag efi 90\n\
             e02 minimal 2.8 yes ext4 ks none pass pass equivalent v4-dhcp-untag efi 90\n\
             p01 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi 90\n",
            "test",
        )
        .unwrap();
        let mut groups = group_rows(&cfg, &rows);
        assert_eq!(groups.len(), 2);
        groups[0].excluded = Some(crate::variants::GroupExclusion {
            key: groups[0].key.clone(),
            decided: "2026-12-27".into(),
            until: None,
            reason: "FIPS checks".into(),
            line: 3,
        });
        let x = excluded_groups(&groups);
        assert_eq!(
            x,
            vec![("minimal/2.8/equivalent/sr90".to_string(), "e01,e02".to_string(), "excluded by decision (2026-12-27): FIPS checks".to_string())]
        );
    }
}
