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

/// Each row's `(tree, branch)` refs: the tree its exclusion decisions read
/// (`exclusion::decision_cfg`, kept even when the build's context cannot be
/// resolved) and the trees it is built from (`build::build_context`: the
/// subrelease root, then a kernel or systemd profile's own tree), each with
/// its common. Resolved once per row. `build_context` only reads profile
/// files and `build-config.json` - it clones, fetches and writes nothing.
fn row_refs_of(cfg: &Config, rows: &[Permutation]) -> Vec<(String, Vec<(PathBuf, String)>)> {
    rows.iter()
        .map(|p| {
            let mut refs = build::origin_refs(&crate::exclusion::decision_cfg(cfg, p));
            if let Ok((c, _, _)) = build::build_context(cfg, &build::IsoRequest::for_row(p, cfg)) {
                for r in build::origin_refs(&c) {
                    if !refs.contains(&r) {
                        refs.push(r);
                    }
                }
            }
            (p.id.clone(), refs)
        })
        .collect()
}

/// The distinct refs of [`row_refs_of`].
fn distinct_refs(row_refs: &[(String, Vec<(PathBuf, String)>)]) -> Vec<(PathBuf, String)> {
    let mut out: Vec<(PathBuf, String)> = Vec::new();
    for (_, refs) in row_refs {
        for r in refs {
            if !out.contains(r) {
                out.push(r.clone());
            }
        }
    }
    out
}

/// The distinct `(tree, branch)` refs the rows are decided and built from.
#[cfg(test)]
fn origin_refs_of(cfg: &Config, rows: &[Permutation]) -> Vec<(PathBuf, String)> {
    distinct_refs(&row_refs_of(cfg, rows))
}

/// What the entry refresh leaves for the end of the run: the bases, and each
/// row's `(tree, branch)` refs as resolved then.
pub(crate) struct Entry {
    snapshot: build::EntrySnapshot,
    row_refs: Vec<(String, Vec<(PathBuf, String)>)>,
    /// Dry run: the trees whose ref is behind its remote.
    stale: Vec<PathBuf>,
    /// Real run: the trees whose fetch failed, and why.
    failed: Vec<(PathBuf, String)>,
}

/// How many times the entry refresh resolves the rows' trees again: a kernel
/// or systemd profile read from a tree the refresh just moved can name
/// another tree.
const REFRESH_ROUNDS: usize = 3;

/// Fetch each tree `resolve` names, once; resolve again after each round and
/// fetch what is new, until nothing is, at most [`REFRESH_ROUNDS`] rounds.
/// Returns every tree named, the last resolution (row id -> refs), and the
/// trees whose fetch failed (why).
#[allow(clippy::type_complexity)]
fn refresh_until_stable(
    resolve: &mut dyn FnMut() -> Vec<(String, Vec<(PathBuf, String)>)>,
    say: &mut dyn FnMut(&str),
) -> (Vec<(PathBuf, String)>, Vec<(String, Vec<(PathBuf, String)>)>, Vec<(PathBuf, String)>) {
    let mut seen: Vec<(PathBuf, String)> = Vec::new();
    let mut last = Vec::new();
    let mut failed = Vec::new();
    for round in 0..=REFRESH_ROUNDS {
        last = resolve();
        let new: Vec<(PathBuf, String)> = distinct_refs(&last).into_iter().filter(|r| !seen.contains(r)).collect();
        if new.is_empty() {
            break;
        }
        if round == REFRESH_ROUNDS {
            let names: Vec<String> = new.iter().map(|(t, b)| format!("origin/{b} in {}", t.display())).collect();
            say(&format!(
                "[warn] the rows' trees still changed after {REFRESH_ROUNDS} refresh rounds; not fetched: {}",
                names.join(", ")
            ));
            // never fetched: as failed, so an until tree among them stops the run
            for (t, _) in &new {
                if !failed.iter().any(|(f, _): &(PathBuf, String)| f == t) {
                    failed.push((t.clone(), format!("not fetched: still changed after {REFRESH_ROUNDS} refresh rounds")));
                }
            }
            seen.extend(new);
            break;
        }
        failed.extend(crate::build::refresh_trees(&new, say));
        seen.extend(new);
    }
    (seen, last, failed)
}

/// Before `run`'s selection-time decisions: fetch each distinct tree of
/// `rows` once (warn-only, as the build), or, for a dry run, only name the
/// refs that are behind their remote. Returns the bases the decisions read
/// and each row's refs.
fn refresh_for_run(cfg: &Config, rows: &[Permutation], dry_run: bool, say: &mut dyn FnMut(&str)) -> Entry {
    let mut stale = Vec::new();
    let mut failed = Vec::new();
    let (refs, row_refs) = if dry_run {
        let row_refs = row_refs_of(cfg, rows);
        let refs = distinct_refs(&row_refs);
        for (t, n) in crate::build::stale_origin_notices(&refs) {
            say(&format!("  warning {n}"));
            stale.push(t);
        }
        (refs, row_refs)
    } else {
        let (refs, row_refs, f) = refresh_until_stable(&mut || row_refs_of(cfg, rows), say);
        failed = f;
        (refs, row_refs)
    };
    Entry { snapshot: build::EntrySnapshot::take(&refs), row_refs, stale, failed }
}

/// Never decide on refs that may be stale: an `until` tree (`until`: tree,
/// branch) whose phase-2 fetch failed (`failed`: error, lock, deadline, an
/// ssh that cannot run unattended, not fetched at the round cap) stops the
/// run, naming each such tree, why, and the remedy - unless its local ref is
/// shown current: phase 1 did not defer it (`deferred`: its remote head was
/// known to differ), and one bounded ls-remote now (`heads`) gives a remote
/// head equal to the local `origin/<branch>`. Then one warning (`say`) and
/// the decision goes on. No answer, a skipped tree or a different head
/// stops. A failed fetch of any other tree only warned.
fn stale_decision_trees(
    failed: &[(PathBuf, String)],
    until: &[(PathBuf, String)],
    deferred: &[PathBuf],
    heads: &dyn Fn(&[(PathBuf, String)]) -> Vec<Option<String>>,
    say: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let hits: Vec<(&PathBuf, &String, &String)> = failed
        .iter()
        .filter_map(|(t, why)| until.iter().find(|(u, _)| u == t).map(|(_, b)| (t, b, why)))
        .collect();
    // the ones phase 1 did not defer: is the local ref current after all?
    let ask: Vec<(PathBuf, String)> = hits.iter().filter(|(t, _, _)| !deferred.contains(t)).map(|(t, b, _)| ((*t).clone(), (*b).clone())).collect();
    let answers = if ask.is_empty() { Vec::new() } else { heads(&ask) };
    let mut stop = Vec::new();
    for (t, b, why) in hits {
        let current = ask
            .iter()
            .position(|(a, _)| a == t)
            .and_then(|i| answers.get(i).cloned().flatten())
            .is_some_and(|head| crate::build::origin_sha(t, b).as_deref() == Some(head.as_str()));
        if current {
            say(&format!("[warn] fetch of {} failed ({why}), but origin/{b} equals the remote head; deciding on it", t.display()));
        } else {
            stop.push(format!(
                "origin of {} could not be refreshed ({why}), and an exclusion's until is decided from it: refresh {} yourself (git -C {} fetch origin) and rerun",
                t.display(),
                t.display(),
                t.display()
            ));
        }
    }
    if stop.is_empty() {
        Ok(())
    } else {
        Err(stop.join("; "))
    }
}

/// Close the claimed `job` as failed with `e`, in its log when there is one.
fn fail_job(conn: &rusqlite::Connection, job: &Option<(i64, i32, String, PathBuf)>, jlog: Option<&mut File>, e: &str) -> Result<(), String> {
    if let Some((job_id, _, _, _)) = job {
        if let Some(f) = jlog {
            say(f, &format!("job {job_id} failed before any row ran: {e}"));
        }
        job::finish(conn, *job_id, job::FAILED)?;
    }
    Ok(())
}

/// One warning per tree whose `origin/<branch>` moved while the run ran
/// (read locally, no fetch), naming the rows whose refs at entry include it.
/// Report-only.
fn moved_warnings(entry: &Entry) -> Vec<String> {
    let short = |s: &str| s.chars().take(10).collect::<String>();
    entry
        .snapshot
        .moved()
        .into_iter()
        .map(|(tree, branch, then, now)| {
            let ids: Vec<&str> = entry
                .row_refs
                .iter()
                .filter(|(_, refs)| refs.iter().any(|(t, b)| *t == tree && *b == branch))
                .map(|(id, _)| id.as_str())
                .collect();
            format!(
                "WARNING origin/{branch} in {} moved during the run ({} -> {}): rows decided before the move may have been built on the newer base: {}",
                tree.display(),
                short(&then),
                short(&now),
                ids.join(",")
            )
        })
        .collect()
}

/// Print and log `lines`; the run's result is returned unchanged.
fn report_moved(result: Result<(), String>, lines: &[String], out: &mut dyn FnMut(&str)) -> Result<(), String> {
    for l in lines {
        out(l);
    }
    result
}

/// What a real run records at its entry refresh for the end-of-run check.
struct RunEntry {
    entry: Entry,
    log: Option<PathBuf>,
}

/// The two waits a run passes before its authoritative decisions: foreign
/// build/install work going idle, and disk admission. Injectable for tests.
struct Gates<'a> {
    idle: &'a mut dyn FnMut() -> Result<(), String>,
    disk: &'a mut dyn FnMut() -> Result<(), String>,
    /// Whether a recorded job is live (`job::Job::is_live`).
    live: &'a dyn Fn(&job::Job) -> bool,
}

pub fn cmd_run(cfg: &Config, o: &RunOpts) -> Result<(), String> {
    let mut idle = || wait_for_idle(o.wait_idle);
    let mut disk = || {
        let vmstore = cfg.vm_root.to_str().unwrap_or("/");
        println!("\ndisk");
        match disk::admit(&disk::VM_RUN, "/", vmstore) {
            disk::Verdict::Admit => {
                let r = disk::space("/").map(|s| s.avail_gb).unwrap_or(0);
                let v = disk::space(vmstore).map(|s| s.avail_gb).unwrap_or(0);
                println!("  ok      / {r}G free, VM store {v}G free");
                Ok(())
            }
            disk::Verdict::Refuse(why) => Err(why),
        }
    };
    run_gated(cfg, o, &mut Gates { idle: &mut idle, disk: &mut disk, live: &job::Job::is_live })
}

fn run_gated(cfg: &Config, o: &RunOpts, gates: &mut Gates) -> Result<(), String> {
    let mut entry: Option<RunEntry> = None;
    let result = run_body(cfg, o, gates, &mut entry);
    // Success or failure: the bases the run decided on, read again. A move
    // is named once per tree; it never changes a verdict or the exit code.
    let Some(e) = entry else { return result };
    let lines = moved_warnings(&e.entry);
    let mut logf = e.log.as_ref().and_then(|p| OpenOptions::new().append(true).open(p).ok());
    report_moved(result, &lines, &mut |l| {
        println!("\n{l}");
        if let Some(f) = logf.as_mut() {
            say(f, l);
        }
    })
}

fn run_body(cfg: &Config, o: &RunOpts, gates: &mut Gates, entry: &mut Option<RunEntry>) -> Result<(), String> {
    if !o.all && o.only.is_none() {
        return Err("run needs --only <ids> or --all; it will not guess a selection".into());
    }
    let all_rows = matrix::rows(cfg)?;
    let sel = matrix::select(&all_rows, o.only.as_deref())?;
    // Before anything else: a malformed or stale exclusion stops the run
    // here, checked against the whole matrix. Local only - no `until` is
    // decided and no tree is read, so it needs no fetch and claims no job.
    crate::exclusion::check_config(cfg, &all_rows)?;

    // --- what this host and this harness can actually drive ----------------
    println!("selection: {} row(s)", sel.len());
    let runnable = host_runnable(&sel, &mut |m| println!("{m}"));
    if runnable.is_empty() {
        return Err("nothing in the selection can be run autonomously on this host".into());
    }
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
        if (gates.live)(&j) {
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

    // --- decisions, phase 1: local ---------------------------------------
    // `until` is decided for the groups of rows that would run, and an
    // undecidable one among them stops the run; a row this host refuses
    // anyway reads no tree for it. First on the trees as they are, in
    // seconds and before any wait: every problem stops a real run here but
    // an undecidable `until` a fetch can change (a patch that does not apply
    // to an existing origin/<b> whose remote head differs or is unknown),
    // which is deferred to phase 2; a current ref, a missing tree or any
    // other error is not. A dry run never fetches: it names the
    // refs behind their remote (read-only) and decides here for good, an
    // undecidable `until` stopping it as always.
    println!("\ndecisions");
    let mut exclusions = if o.dry_run {
        let at = refresh_for_run(cfg, &runnable, true, &mut |m| println!("{m}"));
        crate::exclusion::load_for_run(cfg, &all_rows, &runnable, &mut |m| println!("{m}")).map_err(|e| {
            let hints: Vec<String> = at.stale.iter().map(|t| format!("a real run refreshes {} first and decides again", t.display())).collect();
            if hints.is_empty() {
                e
            } else {
                format!("{e} ({})", hints.join("; "))
            }
        })?
    } else {
        crate::exclusion::precheck_for_run(cfg, &all_rows, &runnable, &mut |m| println!("{m}"))?
    };
    if !o.dry_run {
        // Local too, so before any wait, claim or fetch: every autonomous row
        // authenticates with this key; a run that generates kickstarts without
        // one installs guests nothing can log into. A dry run checks neither,
        // as on master.
        phases::ensure_ssh_key(cfg, &mut |m| println!("  {m}"))?;
        cfg.guest_password()?;
    }

    (gates.idle)()?;
    // --- disk, before anything starts --------------------------------------
    (gates.disk)()?;
    let vmstore = cfg.vm_root.to_str().unwrap_or("/");

    let job = if o.dry_run {
        None
    } else {
        // --- the job, before anything slow -------------------------------------
        // Claimed BEFORE the refresh and the media phase: with --allow-build
        // that phase is where the hours go, and a job recorded only after it
        // left every ISO build of a run invisible to `watch` and unreachable
        // by `stop`. The claim checks again, atomically, that no other job is
        // live: a second run that passed the check above during this one's
        // idle wait is refused here. A dry run records none.
        let stamp = job::stamp();
        let log_path = match &o.log {
            Some(p) => PathBuf::from(p),
            None => cfg.run_log_dir.join(format!("run-{stamp}.log")),
        };
        let label = runnable
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let pid = std::process::id() as i32;
        let job_id = job::claim(&conn, "run", &label, pid, &log_path.to_string_lossy(), gates.live)?;
        // The log is created (truncated) only once the claim holds: a run
        // refused at the claim touches no log, not even one of the same name
        // a live job writes to.
        let created = log_path
            .parent()
            .map_or(Ok(()), |dir| std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display())))
            .and_then(|()| File::create(&log_path).map(drop).map_err(|e| format!("the job log {}: {e}", log_path.display())));
        if let Err(e) = created {
            fail_job(&conn, &Some((job_id, pid, label, log_path)), None, &e)?;
            return Err(e);
        }
        // every container this job starts is labelled with it (builder::JOB_LABEL)
        std::env::set_var("SHARUKHAN_JOB", job_id.to_string());
        println!("\njob {job_id} (pid {pid}) -> {}", log_path.display());
        println!("  sharukhan watch --job {job_id}");
        println!("  sharukhan stop  --job {job_id}");
        Some((job_id, pid, label, log_path))
    };

    // The job log, opened once: a log that cannot be opened after the claim
    // stops the run and closes the job as failed (there is no log to say it in).
    let mut jlog = match &job {
        Some((_, _, _, log_path)) => match OpenOptions::new().append(true).open(log_path) {
            Ok(f) => Some(f),
            Err(e) => {
                let e = format!("the job log {}: {e}", log_path.display());
                fail_job(&conn, &job, None, &e)?;
                return Err(e);
            }
        },
        None => None,
    };

    // --- decisions, phase 2: authoritative ---------------------------------
    // The decisions read origin/<branch> of the rows' trees, which each build
    // fetches again right before it compiles. Once the host is idle, the disk
    // admitted - a long wait lets a base move, and foreign builds may be
    // reading these trees meanwhile - and the job claimed, a real run
    // refreshes every tree once (sync run 59 stopped on subrelease roots still
    // at the previous base) and decides again. A stop here closes the job as
    // failed. If a base moves while the run goes
    // on, the end of the run names it (report-only).
    if job.is_some() {
        // everything phase 2 says (refresh, lock and round-cap warnings, the
        // verdicts) goes to the output and the job log alike
        let mut tee = |m: &str| {
            println!("{m}");
            if let Some(f) = jlog.as_mut() {
                say(f, m);
            }
        };
        let phase2 = (|| -> Result<Vec<crate::exclusion::Decision>, String> {
            println!();
            tee("decisions on the refreshed trees");
            let at_entry = refresh_for_run(cfg, &runnable, false, &mut tee);
            let until = crate::exclusion::until_trees(cfg, &all_rows, &runnable)?;
            let deferred = crate::exclusion::deferred_trees(cfg, &all_rows, &exclusions);
            let stop = stale_decision_trees(&at_entry.failed, &until, &deferred, &crate::build::remote_heads, &mut tee);
            *entry = Some(RunEntry { entry: at_entry, log: job.as_ref().map(|j| j.3.clone()) });
            stop?;
            crate::exclusion::load_for_run(cfg, &all_rows, &runnable, &mut tee)
        })();
        match phase2 {
            Ok(x) => exclusions = x,
            Err(e) => {
                fail_job(&conn, &job, jlog.as_mut(), &e)?;
                return Err(e);
            }
        }
    }

    let (groups, admissible) = match prepare_media(cfg, o, &runnable, &exclusions, jlog.as_mut()) {
        Ok(v) => v,
        Err(e) => {
            fail_job(&conn, &job, jlog.as_mut(), &e)?;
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

    // the job log opened after the claim; a real run always has it
    let Some(mut logf) = jlog else {
        let e = format!("the job log {} is not open", log_path.display());
        fail_job(&conn, &Some((job_id, pid, label, log_path)), None, &e)?;
        return Err(e);
    };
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
            let line = match run_row(cfg, p, &g.iso, o.keep, o.lifecycle.as_ref(), &mut logf) {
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

/// Group rows by the ISO that serves them, keeping matrix order so the cheap
/// rows of a cached ISO run before anything that needs another one.
fn group_rows(cfg: &Config, rows: &[Permutation]) -> Vec<Group> {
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
        match media::gate(
            &g.iso,
            &patch,
            &cfg.for_subrelease(g.rows[0].subrelease).photon_tree,
            g.rows[0].subrelease,
            cfg.kernel.as_ref().map(|k| k.installer_release_bump).unwrap_or(0),
        ) {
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

    /// (6) A base that moves while the run goes on is named once, with the
    /// rows built from that tree; the run's result is unchanged.
    #[test]
    fn a_base_moved_during_the_run_is_named_once_and_changes_no_verdict() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root("movedwarn");
        let tsv = "# id iso poi stig fs mode variant doc expect canister net firmware subrelease\n\
                   m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi 90\n\
                   m04 full 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi 90\n";
        let rows = crate::matrix::parse(tsv, "test").unwrap();
        let mut cfg = Config::for_test(&tmp);
        cfg.subrelease = Some(90);
        cfg.build_root = tmp.join("no-build-root");
        let at_entry = refresh_for_run(&cfg, &rows, false, &mut |_| {});
        assert!(moved_warnings(&at_entry).is_empty());
        // from here on the row-to-tree mapping is what the entry recorded:
        // a config that resolves elsewhere now does not change the warning
        cfg.photon_tree = tmp.join("elsewhere");
        // a build's own fetch picks up a newer base while the run goes on
        std::fs::write(other.join("SPECS/linux/linux.spec"), "Name: linux\nVersion: 6.12.109\nRelease: 8%{?dist}\n").unwrap();
        let g = |d: &std::path::Path, a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(d).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(a).status().unwrap().success());
        g(&other, &["commit", "-q", "-am", "base C"]);
        g(&other, &["push", "-q", "origin", "5.0"]);
        g(&tmp, &["fetch", "-q", "origin"]);
        let w = moved_warnings(&at_entry);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].starts_with("WARNING origin/5.0 in ") && w[0].contains(&tmp.display().to_string()), "{w:?}");
        assert!(w[0].contains("moved during the run") && w[0].ends_with(": m03,m04"), "{w:?}");
        let mut out = Vec::new();
        assert_eq!(report_moved(Ok(()), &w, &mut |l| out.push(l.to_string())), Ok(()));
        assert_eq!(report_moved(Err("1 row(s) failed: m03".into()), &w, &mut |_| {}), Err("1 row(s) failed: m03".into()));
        assert_eq!(out, w);
        rm_all(&[&tmp, &remote, &other]);
    }

    /// (7) A tree absent at entry and created later (a fresh sr<n>-root), or
    /// one that vanished, gets no warning.
    #[test]
    fn a_tree_absent_at_entry_and_created_later_gets_no_warning() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root("absentwarn");
        let tsv = "# id iso poi stig fs mode variant doc expect canister net firmware subrelease\n\
                   m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi 91\n";
        let rows = crate::matrix::parse(tsv, "test").unwrap();
        let mut cfg = Config::for_test(&tmp);
        cfg.build_root = tmp.join("no-build-root");
        cfg.work = tmp.join("work");
        let root = cfg.for_subrelease(Some(91)).photon_tree;
        assert!(!root.exists());
        let at_entry = refresh_for_run(&cfg, &rows, false, &mut |_| {});
        // the row's build creates its root
        std::fs::create_dir_all(root.parent().unwrap()).unwrap();
        assert!(std::process::Command::new("git").args(["clone", "-q", "-b", "5.0"]).arg(&remote).arg(&root).status().unwrap().success());
        assert!(moved_warnings(&at_entry).is_empty());
        rm_all(&[&tmp, &remote, &other]);
    }

    /// (3) A tree named only once the first refresh has moved the refs (a
    /// profile read from the refreshed tree) is fetched in a second round; a
    /// mapping that never settles stops after the cap, with a warning.
    #[test]
    fn a_tree_named_after_the_first_refresh_is_fetched_too() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (a, ar, ao) = stale_origin_root("round-a");
        let (b, br, bo) = stale_origin_root("round-b");
        let rev = |t: &std::path::Path, r: &str| {
            let o = std::process::Command::new("git").arg("-C").arg(t).args(["rev-parse", r]).output().unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let (a_remote, b_stale) = (rev(&ar, "5.0"), rev(&b, "origin/5.0"));
        // B is named only once A's origin/5.0 is at its remote's head
        let mut resolve = || {
            let mut v = vec![(a.clone(), "5.0".to_string())];
            if rev(&a, "origin/5.0") == a_remote {
                v.push((b.clone(), "5.0".to_string()));
            }
            vec![("r01".to_string(), v)]
        };
        let mut said = Vec::new();
        let (all, last, _) = refresh_until_stable(&mut resolve, &mut |m| said.push(m.to_string()));
        assert_eq!(all.len(), 2, "{all:?}");
        assert_eq!(last[0].1.len(), 2, "the row refs are the last resolution: {last:?}");
        assert_ne!(rev(&b, "origin/5.0"), b_stale, "the tree named in round 2 was fetched");
        assert_eq!(rev(&b, "origin/5.0"), rev(&br, "5.0"));
        assert!(said.is_empty(), "{said:?}");
        // a mapping that names a new tree every time: capped, warned
        let mut n = 0;
        let mut endless = || {
            n += 1;
            vec![("r01".to_string(), vec![(a.join(format!("nowhere-{n}")), "5.0".to_string())])]
        };
        let mut said = Vec::new();
        let _ = refresh_until_stable(&mut endless, &mut |m| said.push(m.to_string()));
        assert!(said.len() == 1 && said[0].contains("still changed after 3 refresh rounds"), "{said:?}");
        rm_all(&[&a, &ar, &ao, &b, &br, &bo]);
    }

    /// (2) A malformed exclusion stops `run` at its local-only pre-check
    /// (`exclusion::check_config`, which decides no `until` and reads no
    /// tree): before the job is claimed and before any ref moves.
    #[test]
    fn a_malformed_exclusion_stops_before_any_fetch_or_job() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root("badexcl");
        let d = tmp.with_extension("cfgdir");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("m.tsv"), "m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi\n").unwrap();
        std::fs::write(
            d.join("v.conf"),
            "[variant 2.8]\nfix/poi-a\n[common]\n[excluded groups]\nminimal/9.9/prebuilt decided=2026-12-27 # no such group\n",
        )
        .unwrap();
        let db = d.join("memory.db");
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(include_str!("../schema/memory.sql")).unwrap();
        let mut cfg = Config::for_test(&tmp);
        cfg.build_root = tmp.join("no-build-root");
        cfg.matrix_tsv = crate::config::DataFile::file("SHARUKHAN_MATRIX", "permutations.tsv", d.join("m.tsv"));
        cfg.variants_file = crate::config::DataFile::file("SHARUKHAN_VARIANTS", "variants.conf", d.join("v.conf"));
        cfg.memory_db = db;
        let rev = || {
            let o = std::process::Command::new("git").arg("-C").arg(&tmp).args(["rev-parse", "origin/5.0"]).output().unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let before = rev();
        let mut waited = false;
        let mut idle = || {
            waited = true;
            Ok(())
        };
        let mut disk = || Ok(());
        let e = run_gated(&cfg, &opts(false), &mut Gates { idle: &mut idle, disk: &mut disk, live: &job::Job::is_live }).unwrap_err();
        assert!(!waited, "phase 1 stops it before the idle gate");
        assert!(e.contains("is no ISO group of the matrix"), "{e}");
        assert_eq!(before, rev(), "a run stopped by its configuration moved origin/5.0");
        assert!(job::list(&c, false).unwrap().is_empty(), "no job is recorded");
        rm_all(&[&tmp, &remote, &other, &d]);
    }

    /// (2) A failure after the job is claimed closes the job as FAILED even
    /// without a job log to write to.
    #[test]
    fn a_failure_after_the_claim_finishes_the_job_without_a_log() {
        let d = crate::safepath::test_base().join(format!("shk-failjob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let c = rusqlite::Connection::open(d.join("memory.db")).unwrap();
        c.execute_batch(include_str!("../schema/memory.sql")).unwrap();
        let id = job::start(&c, "run", "m03", std::process::id() as i32, "/dev/null").unwrap();
        let j = Some((id, std::process::id() as i32, "m03".to_string(), d.join("run.log")));
        fail_job(&c, &j, None, "every ISO group was refused").unwrap();
        assert_eq!(job::get(&c, id).unwrap().unwrap().state, job::FAILED);
        // no job claimed: nothing to finish
        fail_job(&c, &None, None, "x").unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// (3) The refresh set holds the tree the exclusion decisions read
    /// (`exclusion::decision_cfg`), also for a systemd-profile run, whose
    /// build resolves to the port's own tree.
    #[test]
    fn the_decision_tree_of_a_systemd_row_is_refreshed() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root("sdrow");
        let tsv = "# id iso poi stig fs mode variant doc expect canister net firmware\n\
                   m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi\n";
        let rows = crate::matrix::parse(tsv, "test").unwrap();
        let mut cfg = Config::for_test(&tmp);
        cfg.build_root = tmp.join("no-build-root");
        cfg.work = tmp.join("work");
        cfg.systemd = Some(crate::config::SystemdAxis {
            name: "999.9".into(),
            nevr: "999.9-1.ph5".into(),
            profile_sha256: "0".repeat(64),
            base_release: "5.0".into(),
            gate_stage: tmp.join("stage"),
        });
        let refs = origin_refs_of(&cfg, &rows);
        assert!(refs.contains(&(tmp.clone(), "5.0".to_string())), "{refs:?}");
        let rev = |r: &std::path::Path, x: &str| {
            let o = std::process::Command::new("git").arg("-C").arg(r).args(["rev-parse", x]).output().unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let _ = refresh_for_run(&cfg, &rows, false, &mut |_| {});
        assert_eq!(rev(&tmp, "origin/5.0"), rev(&remote, "5.0"), "the base release tree was fetched");
        rm_all(&[&tmp, &remote, &other]);
    }

    /// (4) A row whose build context cannot be resolved (a configuration
    /// pinned to subrelease 90, a row of 91) still has its decision tree -
    /// the sr91-root - refreshed.
    #[test]
    fn a_row_whose_build_context_fails_keeps_its_decision_tree() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root("pinned");
        let tsv = "# id iso poi stig fs mode variant doc expect canister net firmware subrelease\n\
                   m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi 91\n";
        let rows = crate::matrix::parse(tsv, "test").unwrap();
        let work = tmp.with_extension("work");
        let _ = std::fs::remove_dir_all(&work);
        let sr91 = work.join("sr91-root").join("5.0");
        std::fs::create_dir_all(sr91.parent().unwrap()).unwrap();
        // the sr91-root: a clone of the remote, then left behind as it moves
        assert!(std::process::Command::new("git").args(["clone", "-q", "-b", "5.0"]).arg(&remote).arg(&sr91).status().unwrap().success());
        let rev = |r: &std::path::Path, x: &str| {
            let o = std::process::Command::new("git").arg("-C").arg(r).args(["rev-parse", x]).output().unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        std::fs::write(other.join("SPECS/linux/linux.spec"), "Name: linux\nVersion: 6.12.109\nRelease: 8%{?dist}\n").unwrap();
        let g = |d: &std::path::Path, a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(d).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(a).status().unwrap().success());
        g(&other, &["commit", "-q", "-am", "base C"]);
        g(&other, &["push", "-q", "origin", "5.0"]);
        let before = rev(&sr91, "origin/5.0");
        let mut cfg = Config::for_test(&tmp);
        cfg.subrelease = Some(90);
        cfg.work = work.clone();
        cfg.build_root = tmp.join("no-build-root");
        assert!(build::build_context(&cfg, &build::IsoRequest::for_row(&rows[0], &cfg)).is_err());
        let refs = origin_refs_of(&cfg, &rows);
        assert!(refs.contains(&(sr91.clone(), "5.0".to_string())), "{refs:?}");
        let _ = refresh_for_run(&cfg, &rows, false, &mut |_| {});
        assert_ne!(before, rev(&sr91, "origin/5.0"));
        assert_eq!(rev(&sr91, "origin/5.0"), rev(&remote, "5.0"));
        rm_all(&[&tmp, &remote, &other, &work]);
    }

    /// A matrix, variants file and empty memory database for a whole `run`.
    const NO_BASE_PATCH: &str = "diff --git a/no-such-file b/no-such-file\n--- a/no-such-file\n+++ b/no-such-file\n@@ -1 +1 @@\n-x\n+y\n";

    fn run_fixture(d: &std::path::Path, tsv: &str, variants: &str, tree: &std::path::Path) -> (Config, rusqlite::Connection) {
        let _ = std::fs::remove_dir_all(d);
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("m.tsv"), tsv).unwrap();
        std::fs::write(d.join("v.conf"), variants).unwrap();
        let db = d.join("memory.db");
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(include_str!("../schema/memory.sql")).unwrap();
        let mut cfg = Config::for_test(tree);
        cfg.build_root = d.join("no-build-root");
        cfg.work = d.join("work");
        cfg.variant_patches = d.join("patches");
        cfg.matrix_tsv = crate::config::DataFile::file("SHARUKHAN_MATRIX", "permutations.tsv", d.join("m.tsv"));
        cfg.variants_file = crate::config::DataFile::file("SHARUKHAN_VARIANTS", "variants.conf", d.join("v.conf"));
        cfg.memory_db = db;
        cfg.run_log_dir = d.join("logs");
        cfg.ssh_key_dir = d.join("ssh");
        cfg.set_guest_password(Some("test-only"));
        // a patch that applies to no base: an `until` on tree's group is
        // deferred in phase 1 (when the tree exists) and still undecidable in
        // phase 2
        std::fs::create_dir_all(&cfg.variant_patches).unwrap();
        std::fs::write(cfg.variant_patches.join("poi-2.8.patch"), NO_BASE_PATCH).unwrap();
        (cfg, c)
    }

    /// (a) An undecidable `until` whose decision tree is missing is no case
    /// a fetch can change: it stops the run in phase 1, before the idle and
    /// disk gates, with no job and no fetch.
    #[test]
    fn an_undecidable_until_on_a_missing_tree_stops_in_phase_1() {
        let d = crate::safepath::test_base().join(format!("shk-undecided-{}", std::process::id()));
        let tsv = "m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi\n";
        let key = crate::matrix::parse(tsv, "test").unwrap()[0].iso_key();
        let v = format!("[variant 2.8]\nfix/poi-a\n[common]\n[excluded groups]\n{key} decided=2026-12-27 until=kernel:6.1.196-3.ph5 # owner decision\n");
        let (cfg, c) = run_fixture(&d, tsv, &v, &d.join("no-tree"));
        let (mut idled, mut admitted) = (0, 0);
        let mut idle = || {
            idled += 1;
            Ok(())
        };
        let mut disk = || {
            admitted += 1;
            Ok(())
        };
        let e = run_gated(&cfg, &opts(false), &mut Gates { idle: &mut idle, disk: &mut disk, live: &job::Job::is_live }).unwrap_err();
        assert!(e.contains("cannot be decided"), "{e}");
        assert_eq!((idled, admitted), (0, 0), "phase 1 stopped it");
        assert!(job::list(&c, false).unwrap().is_empty(), "no job");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A patch that does not apply to a CURRENT tree is no case a fetch can
    /// change: phase 1 asks the remote, finds origin/5.0 current and stops
    /// at once - no wait, no job, no fetch. (A stale tree is deferred:
    /// the_authoritative_fetch_comes_after_the_idle_gate and
    /// the_run_entry_refresh_makes_a_stale_root_answer_for_the_new_base.)
    #[test]
    fn a_broken_patch_on_a_current_tree_stops_in_phase_1() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root("curtree");
        assert!(std::process::Command::new("git").arg("-C").arg(&tmp).args(["fetch", "-q", "origin"]).status().unwrap().success());
        let d = tmp.with_extension("cfgdir");
        let tsv = "m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi\n";
        let key = crate::matrix::parse(tsv, "test").unwrap()[0].iso_key();
        let v = format!("[variant 2.8]\nfix/poi-a\n[common]\n[excluded groups]\n{key} decided=2026-12-27 until=kernel:6.1.196-3.ph5 # owner decision\n");
        let (cfg, c) = run_fixture(&d, tsv, &v, &tmp);
        let fetch_head = tmp.join(".git/FETCH_HEAD");
        let stamp = std::fs::metadata(&fetch_head).unwrap().modified().unwrap();
        let mut waited = false;
        let mut idle = || {
            waited = true;
            Ok(())
        };
        let mut disk = || Ok(());
        let e = run_gated(&cfg, &opts(false), &mut Gates { idle: &mut idle, disk: &mut disk, live: &job::Job::is_live }).unwrap_err();
        assert!(e.contains("cannot be decided") && e.contains("origin/5.0 is current; the patch itself does not apply"), "{e}");
        assert!(!waited, "it waited");
        assert!(job::list(&c, false).unwrap().is_empty(), "no job");
        assert_eq!(std::fs::metadata(&fetch_head).unwrap().modified().unwrap(), stamp, "it fetched");
        rm_all(&[&tmp, &remote, &other, &d]);
    }

    /// A stale clone for phase 1 tests: `stale_origin_root` with the
    /// exclusion `until=kernel:6.12.109-7.ph5` (base B plus its patch) on m03,
    /// built from the root as subrelease 90.
    fn stale_sr90(name: &str) -> (PathBuf, PathBuf, PathBuf, Config, Vec<crate::matrix::Permutation>, PathBuf) {
        use crate::build::tests::{patch_of, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root(name);
        let tsv = "# id iso poi stig fs mode variant doc expect canister net firmware subrelease\n\
                   m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi 90\n";
        let rows = crate::matrix::parse(tsv, "test").unwrap();
        let mut cfg = Config::for_test(&tmp);
        cfg.subrelease = Some(90);
        cfg.build_root = tmp.join("no-build-root");
        cfg.variant_patches = patch_of(&tmp).parent().unwrap().to_path_buf();
        let vfile = tmp.with_extension("v.conf");
        std::fs::write(
            &vfile,
            format!("[variant 2.8]\nfix/poi-a\n[common]\n[excluded groups]\n{} decided=2026-12-27 until=kernel:6.12.109-7.ph5 # owner decision\n", rows[0].iso_key()),
        )
        .unwrap();
        cfg.variants_file = crate::config::DataFile::file("SHARUKHAN_VARIANTS", "variants.conf", vfile.clone());
        (tmp, remote, other, cfg, rows, vfile)
    }

    fn git_in(t: &std::path::Path, a: &[&str]) {
        let o = std::process::Command::new("git").arg("-C").arg(t).args(a).output().unwrap();
        assert!(o.status.success(), "git {a:?}: {}", String::from_utf8_lossy(&o.stderr));
    }

    fn precheck(cfg: &Config, rows: &[crate::matrix::Permutation]) -> (Result<Vec<crate::exclusion::Decision>, String>, Vec<String>) {
        let mut said = Vec::new();
        let r = crate::exclusion::precheck_for_run(cfg, rows, rows, &mut |m| said.push(m.to_string()));
        (r, said)
    }

    /// (12a) A read-tree failure - the clone has no origin/5.0 at all while
    /// its remote has 5.0 - is deferred in phase 1 and decided once the
    /// refresh fetched the ref.
    #[test]
    fn a_missing_origin_ref_is_deferred_and_decided_after_the_refresh() {
        let (tmp, remote, other, cfg, rows, vfile) = stale_sr90("noref");
        git_in(&tmp, &["update-ref", "-d", "refs/remotes/origin/5.0"]);
        let e = crate::exclusion::row_kernel_nevr(&cfg, &rows[0]).unwrap_err();
        assert!(e.contains("read-tree"), "{e}");
        let (r, said) = precheck(&cfg, &rows);
        let pre = r.unwrap();
        assert!(matches!(pre[0].state, crate::exclusion::State::Undecided(_)), "{:?}", pre[0].state);
        assert!(said.iter().any(|m| m.contains("deferred")), "{said:?}");
        let _ = refresh_for_run(&cfg, &rows, false, &mut |_| {});
        let after = crate::exclusion::load_for_run(&cfg, &rows, &rows, &mut |_| {}).unwrap();
        assert_eq!(after[0].state, crate::exclusion::State::InForce);
        crate::build::tests::rm_all(&[&tmp, &remote, &other]);
        let _ = std::fs::remove_file(&vfile);
    }

    /// A stale base without the kernel directory: origin/5.0 at a commit
    /// with no SPECS/linux (not a patch error).
    fn drop_the_kernel_locally(tmp: &std::path::Path) {
        git_in(tmp, &["rm", "-q", "-r", "SPECS/linux"]);
        git_in(tmp, &["commit", "-q", "-m", "no kernel"]);
        git_in(tmp, &["update-ref", "refs/remotes/origin/5.0", "HEAD"]);
    }

    /// (12b) A kernel-directory error on a stale tree is deferred too.
    #[test]
    fn a_kernel_dir_error_on_a_stale_tree_is_deferred() {
        let (tmp, remote, other, mut cfg, rows, vfile) = stale_sr90("nokdir");
        cfg.variant_patches = tmp.join("no-patches");
        drop_the_kernel_locally(&tmp);
        let e = crate::exclusion::row_kernel_nevr(&cfg, &rows[0]).unwrap_err();
        assert!(!e.starts_with("git apply") && !e.contains("read-tree"), "{e}");
        let (r, said) = precheck(&cfg, &rows);
        assert!(matches!(r.unwrap()[0].state, crate::exclusion::State::Undecided(_)));
        assert!(said.iter().any(|m| m.contains("deferred")), "{said:?}");
        crate::build::tests::rm_all(&[&tmp, &remote, &other]);
        let _ = std::fs::remove_file(&vfile);
    }

    /// (12c) The same error on a CURRENT tree (its remote is at that commit
    /// too) stops phase 1: a fetch cannot change it.
    #[test]
    fn a_kernel_dir_error_on_a_current_tree_stops_in_phase_1() {
        let (tmp, remote, other, mut cfg, rows, vfile) = stale_sr90("curkdir");
        cfg.variant_patches = tmp.join("no-patches");
        drop_the_kernel_locally(&tmp);
        git_in(&tmp, &["push", "-q", "-f", "origin", "HEAD:5.0"]);
        git_in(&tmp, &["fetch", "-q", "origin"]);
        let (r, said) = precheck(&cfg, &rows);
        let e = r.unwrap_err();
        assert!(e.contains("cannot be decided") && e.contains("origin/5.0 is current; a fetch cannot change this"), "{e}");
        assert!(!said.iter().any(|m| m.contains("deferred")), "{said:?}");
        crate::build::tests::rm_all(&[&tmp, &remote, &other]);
        let _ = std::fs::remove_file(&vfile);
    }

    /// (12-3) Phase 1 says only problems and deferrals; the verdicts (in
    /// force, ended) come from the authoritative pass.
    #[test]
    fn phase_1_prints_no_verdicts_and_phase_2_does() {
        let (tmp, remote, other, mut cfg, rows, vfile) = stale_sr90("quiet");
        git_in(&tmp, &["fetch", "-q", "origin"]);
        // one in force (no until), one ended (the kernel is not 6.0.0-1)
        let tsv = "# id iso poi stig fs mode variant doc expect canister net firmware subrelease\n\
                   m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi 90\n\
                   m04 full 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi 90\n";
        let rows2 = crate::matrix::parse(tsv, "test").unwrap();
        std::fs::write(
            &vfile,
            format!(
                "[variant 2.8]\nfix/poi-a\n[common]\n[excluded groups]\n{} decided=2026-12-27 # owner decision\n{} decided=2026-12-27 until=kernel:6.0.0-1.ph5 # owner decision\n",
                rows2[0].iso_key(),
                rows2[1].iso_key()
            ),
        )
        .unwrap();
        cfg.variants_file = crate::config::DataFile::file("SHARUKHAN_VARIANTS", "variants.conf", vfile.clone());
        let _ = rows;
        let (r, said) = precheck(&cfg, &rows2);
        r.unwrap();
        assert!(!said.iter().any(|m| m.contains("excluded") || m.contains("has ended")), "{said:?}");
        let mut said2 = Vec::new();
        crate::exclusion::load_for_run(&cfg, &rows2, &rows2, &mut |m| said2.push(m.to_string())).unwrap();
        assert!(said2.iter().any(|m| m.contains("excluded")) && said2.iter().any(|m| m.contains("has ended")), "{said2:?}");
        crate::build::tests::rm_all(&[&tmp, &remote, &other]);
        let _ = std::fs::remove_file(&vfile);
    }

    /// (13-1, 13-2, 12-4) The phase-2 fetch of an `until`'s decision tree
    /// fails (a lock there; its remote answers ls-remote, so phase 1
    /// deferred): the run stops before the decision, naming the tree, why
    /// (the lock warning included) and the remedy; the job is FAILED, and the
    /// fetch warning reached the job log (phase 2's output is teed there).
    #[test]
    fn a_failed_decision_tree_fetch_stops_the_run() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root("teelog");
        std::fs::write(tmp.join(".git/refs/remotes/origin/5.0.lock"), "").unwrap();
        let d = tmp.with_extension("cfgdir");
        let tsv = "m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi\n";
        let key = crate::matrix::parse(tsv, "test").unwrap()[0].iso_key();
        let v = format!("[variant 2.8]\nfix/poi-a\n[common]\n[excluded groups]\n{key} decided=2026-12-27 until=kernel:6.1.196-3.ph5 # owner decision\n");
        let (cfg, c) = run_fixture(&d, tsv, &v, &tmp);
        let log = d.join("run.log");
        let mut o = opts(false);
        o.log = Some(log.to_string_lossy().into_owned());
        let (mut idle, mut disk) = (|| Ok(()), || Ok(()));
        let e = run_gated(&cfg, &o, &mut Gates { idle: &mut idle, disk: &mut disk, live: &job::Job::is_live }).unwrap_err();
        let t = tmp.display().to_string();
        assert!(e.contains(&format!("origin of {t} could not be refreshed")), "{e}");
        assert!(e.contains("git lock present in") && e.contains("5.0.lock"), "{e}");
        assert!(e.contains(&format!("refresh {t} yourself (git -C {t} fetch origin) and rerun")), "{e}");
        assert!(!e.contains("cannot be decided"), "it decided on the stale ref: {e}");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("[warn] fetching origin in") && text.contains("decisions on the refreshed trees"), "{text}");
        assert!(text.contains("could not be refreshed"), "{text}");
        let jobs = job::list(&c, false).unwrap();
        assert!(jobs.len() == 1 && jobs[0].state == job::FAILED);
        rm_all(&[&tmp, &remote, &other, &d]);
    }

    /// (14-2) An until tree first named in the last round is never fetched:
    /// it counts as failed with that reason, and stops the run.
    #[test]
    fn an_until_tree_first_named_at_the_round_cap_stops_the_run() {
        let base = crate::safepath::test_base().join(format!("shk-roundcap-{}", std::process::id()));
        let tree = |i: usize| base.join(format!("t{i}"));
        let mut round = 0;
        let mut resolve = || {
            round += 1;
            vec![("m03".to_string(), (0..round).map(|i| (tree(i), "5.0".to_string())).collect())]
        };
        let (_, _, failed) = refresh_until_stable(&mut resolve, &mut |_| {});
        let last = tree(REFRESH_ROUNDS);
        assert_eq!(failed, vec![(last.clone(), "not fetched: still changed after 3 refresh rounds".to_string())]);
        let heads = crate::build::remote_heads;
        let e = stale_decision_trees(&failed, &[(last.clone(), "5.0".into())], &[], &heads, &mut |_| {}).unwrap_err();
        assert!(e.contains(&format!("origin of {} could not be refreshed (not fetched: still changed after 3 refresh rounds)", last.display())), "{e}");
        assert!(stale_decision_trees(&failed, &[(tree(0), "5.0".into())], &[], &heads, &mut |_| {}).is_ok(), "a tree fetched in time does not stop it");
    }

    /// (15) A failed fetch of an until tree phase 1 did not defer:
    /// one ls-remote decides. Current - one warning and the decision goes
    /// on; stale (the remote moved since), or no answer - the run stops; a
    /// tree phase 1 deferred stops without asking.
    #[test]
    fn a_failed_fetch_on_a_current_until_tree_continues_only_when_shown_current() {
        use crate::build::tests::rm_all;
        let (tmp, remote, other, cfg, rows, vfile) = stale_sr90("curfail");
        git_in(&tmp, &["fetch", "-q", "origin"]);
        // every fetch fails (it cannot write FETCH_HEAD); ls-remote still answers
        std::fs::remove_file(tmp.join(".git/FETCH_HEAD")).unwrap();
        std::fs::create_dir(tmp.join(".git/FETCH_HEAD")).unwrap();
        let until = vec![(tmp.clone(), "5.0".to_string())];
        let heads = crate::build::remote_heads;
        let fetch = || crate::build::refresh_trees(&until, &mut |_| {});
        // current: the warning, then the decision
        let failed = fetch();
        assert_eq!(failed.len(), 1, "the fetch fails");
        let mut said = Vec::new();
        stale_decision_trees(&failed, &until, &[], &heads, &mut |m| said.push(m.to_string())).unwrap();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].starts_with(&format!("[warn] fetch of {} failed (", tmp.display())) && said[0].ends_with("but origin/5.0 equals the remote head; deciding on it"), "{said:?}");
        let x = crate::exclusion::load_for_run(&cfg, &rows, &rows, &mut |_| {}).unwrap();
        assert_eq!(x[0].state, crate::exclusion::State::InForce);
        // deferred by phase 1: stops without asking
        let never = |_: &[(PathBuf, String)]| -> Vec<Option<String>> { panic!("asked the remote") };
        assert!(stale_decision_trees(&failed, &until, &[tmp.clone()], &never, &mut |_| {}).unwrap_err().contains("could not be refreshed"));
        // stale: the remote moved after the last fetch
        std::fs::write(other.join("SPECS/linux/linux.spec"), "Name: linux\nVersion: 6.12.110\nRelease: 1%{?dist}\n").unwrap();
        git_in(&other, &["commit", "-q", "-am", "base C"]);
        git_in(&other, &["push", "-q", "origin", "5.0"]);
        let failed = fetch();
        let mut said = Vec::new();
        let e = stale_decision_trees(&failed, &until, &[], &heads, &mut |m| said.push(m.to_string())).unwrap_err();
        assert!(e.contains(&format!("refresh {} yourself", tmp.display())) && said.is_empty(), "{e} {said:?}");
        // no answer: stops
        git_in(&tmp, &["config", "remote.origin.url", &tmp.with_extension("gone.git").to_string_lossy()]);
        let failed = fetch();
        assert!(stale_decision_trees(&failed, &until, &[], &heads, &mut |_| {}).unwrap_err().contains("could not be refreshed"));
        rm_all(&[&tmp, &remote, &other]);
        let _ = std::fs::remove_file(&vfile);
    }

    /// (13-1) A failed fetch of a tree no `until` depends on (the common
    /// tree) only warns: the run goes on to the decision (which then stops
    /// on its own, undecidable patch).
    #[test]
    fn a_failed_fetch_of_a_non_decision_tree_only_warns() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root("nondec");
        let (ctree, cremote, cother) = stale_origin_root("nondec-common");
        std::fs::write(ctree.join(".git/refs/remotes/origin/5.0.lock"), "").unwrap();
        let d = tmp.with_extension("cfgdir");
        let tsv = "m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi\n";
        let key = crate::matrix::parse(tsv, "test").unwrap()[0].iso_key();
        let v = format!("[variant 2.8]\nfix/poi-a\n[common]\n[excluded groups]\n{key} decided=2026-12-27 until=kernel:6.1.196-3.ph5 # owner decision\n");
        let (mut cfg, c) = run_fixture(&d, tsv, &v, &tmp);
        cfg.build_root = ctree.parent().unwrap().to_path_buf();
        cfg.build_common = ctree.file_name().unwrap().to_string_lossy().into_owned();
        let rows = crate::matrix::parse(tsv, "test").unwrap();
        assert!(origin_refs_of(&cfg, &rows).iter().any(|(t, _)| *t == ctree), "the common tree is refreshed");
        let log = d.join("run.log");
        let mut o = opts(false);
        o.log = Some(log.to_string_lossy().into_owned());
        let (mut idle, mut disk) = (|| Ok(()), || Ok(()));
        let e = run_gated(&cfg, &o, &mut Gates { idle: &mut idle, disk: &mut disk, live: &job::Job::is_live }).unwrap_err();
        assert!(e.contains("cannot be decided") && !e.contains("could not be refreshed"), "{e}");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains(&format!("[warn] fetching origin in {}", ctree.display())), "{text}");
        assert!(job::list(&c, false).unwrap()[0].state == job::FAILED);
        rm_all(&[&tmp, &remote, &other, &ctree, &cremote, &cother, &d]);
    }

    /// (13-3) A remote that does not answer is no reason to defer: phase 1
    /// stops at once - no wait, no job, no fetch.
    #[test]
    fn an_unreachable_remote_stops_in_phase_1() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root("unreach");
        git_in(&tmp, &["config", "remote.origin.url", &tmp.with_extension("gone.git").to_string_lossy()]);
        let d = tmp.with_extension("cfgdir");
        let tsv = "m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi\n";
        let key = crate::matrix::parse(tsv, "test").unwrap()[0].iso_key();
        let v = format!("[variant 2.8]\nfix/poi-a\n[common]\n[excluded groups]\n{key} decided=2026-12-27 until=kernel:6.1.196-3.ph5 # owner decision\n");
        let (cfg, c) = run_fixture(&d, tsv, &v, &tmp);
        let fh = tmp.join(".git/FETCH_HEAD");
        let stamp = std::fs::metadata(&fh).unwrap().modified().unwrap();
        let mut waited = false;
        let mut idle = || {
            waited = true;
            Ok(())
        };
        let mut disk = || Ok(());
        let e = run_gated(&cfg, &opts(false), &mut Gates { idle: &mut idle, disk: &mut disk, live: &job::Job::is_live }).unwrap_err();
        assert!(e.contains("cannot be decided") && e.contains(&format!("the remote of {} did not answer, so a refresh cannot help now", tmp.display())), "{e}");
        assert!(!waited, "it waited");
        assert!(job::list(&c, false).unwrap().is_empty(), "no job");
        assert_eq!(std::fs::metadata(&fh).unwrap().modified().unwrap(), stamp, "it fetched");
        rm_all(&[&tmp, &remote, &other, &d]);
    }

    /// A missing guest password stops a real run in phase 1: no wait, no
    /// fetch, no job.
    #[test]
    fn a_missing_guest_password_stops_in_phase_1() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root("nopw");
        let d = tmp.with_extension("cfgdir");
        let tsv = "m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi\n";
        let (mut cfg, c) = run_fixture(&d, tsv, "[variant 2.8]\nfix/poi-a\n[common]\n", &tmp);
        cfg.set_guest_password(None);
        let rev = || {
            let o = std::process::Command::new("git").arg("-C").arg(&tmp).args(["rev-parse", "origin/5.0"]).output().unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let before = rev();
        let mut waited = false;
        let mut idle = || {
            waited = true;
            Ok(())
        };
        let mut disk = || Ok(());
        let e = run_gated(&cfg, &opts(false), &mut Gates { idle: &mut idle, disk: &mut disk, live: &job::Job::is_live }).unwrap_err();
        assert!(e.contains("MC_GUEST_PASSWORD is not set"), "{e}");
        assert!(!waited, "it waited before the check");
        assert_eq!(before, rev(), "it fetched");
        assert!(job::list(&c, false).unwrap().is_empty(), "no job");
        rm_all(&[&tmp, &remote, &other, &d]);
    }

    /// A job log that cannot be created once the job is claimed stops the run
    /// with the reason and leaves the job FAILED, not running. A directory
    /// takes the log's path from inside the liveness checks of a dead job
    /// already on the books.
    #[test]
    fn an_unopenable_log_after_the_claim_leaves_the_job_failed() {
        let d = crate::safepath::test_base().join(format!("shk-nolog-{}", std::process::id()));
        let tsv = "m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi\n";
        let (cfg, c) = run_fixture(&d, tsv, "[variant 2.8]\nfix/poi-a\n[common]\n", &d.join("no-tree"));
        let mut dead = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = dead.id() as i32;
        dead.wait().unwrap();
        let stale = job::start(&c, "run", "old", dead_pid, "/dev/null").unwrap();
        let log = d.join("run.log");
        let mut o = opts(false);
        o.log = Some(log.to_string_lossy().into_owned());
        // a directory where the log goes: its creation after the claim fails
        let live = |_: &job::Job| {
            let _ = std::fs::create_dir(&log);
            false
        };
        let (mut idle, mut disk) = (|| Ok(()), || Ok(()));
        let e = run_gated(&cfg, &o, &mut Gates { idle: &mut idle, disk: &mut disk, live: &live }).unwrap_err();
        assert!(e.contains("the job log") && e.contains("run.log"), "{e}");
        let ours: Vec<_> = job::list(&c, false).unwrap().into_iter().filter(|j| j.id != stale).collect();
        assert!(ours.len() == 1 && ours[0].state == job::FAILED, "{:?}", ours.iter().map(|j| &j.state).collect::<Vec<_>>());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// (c) Phase 2's fetch comes after the idle gate: no ref has moved while
    /// the run waits, and the tree is refreshed once it has.
    #[test]
    fn the_authoritative_fetch_comes_after_the_idle_gate() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root("afteridle");
        let d = tmp.with_extension("cfgdir");
        // m03's until reads the stale root with a patch that applies to no
        // base: deferred in phase 1, still undecidable in phase 2 after its fetch
        let tsv = "# id iso poi stig fs mode variant doc expect canister net firmware subrelease\n\
                   m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi\n";
        let key = crate::matrix::parse(tsv, "test").unwrap()[0].iso_key();
        let v = format!("[variant 2.8]\nfix/poi-a\n[common]\n[excluded groups]\n{key} decided=2026-12-27 until=kernel:6.1.196-3.ph5 # owner decision\n");
        let (cfg, c) = run_fixture(&d, tsv, &v, &tmp);
        let rev = || {
            let o = std::process::Command::new("git").arg("-C").arg(&tmp).args(["rev-parse", "origin/5.0"]).output().unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let before = rev();
        let mut at_idle = None;
        let mut idle = || {
            at_idle = Some(rev());
            Ok(())
        };
        let mut disk = || Ok(());
        let e = run_gated(&cfg, &opts(false), &mut Gates { idle: &mut idle, disk: &mut disk, live: &job::Job::is_live }).unwrap_err();
        assert!(e.contains("cannot be decided"), "{e}");
        assert_eq!(at_idle.as_deref(), Some(before.as_str()), "a ref moved before the idle gate returned");
        let o = std::process::Command::new("git").arg("-C").arg(&remote).args(["rev-parse", "5.0"]).output().unwrap();
        assert_eq!(rev(), String::from_utf8_lossy(&o.stdout).trim(), "phase 2 refreshed the tree");
        assert!(job::list(&c, true).unwrap().is_empty(), "no job stays running");
        rm_all(&[&tmp, &remote, &other, &d]);
    }

    /// A dry run decides for good on the local trees: an undecidable `until`
    /// fails it, as always, with no wait and no job.
    #[test]
    fn a_dry_run_fails_on_an_undecidable_until() {
        let d = crate::safepath::test_base().join(format!("shk-dryundec-{}", std::process::id()));
        let tsv = "m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi\n";
        let key = crate::matrix::parse(tsv, "test").unwrap()[0].iso_key();
        let v = format!("[variant 2.8]\nfix/poi-a\n[common]\n[excluded groups]\n{key} decided=2026-12-27 until=kernel:6.1.196-3.ph5 # owner decision\n");
        let (cfg, c) = run_fixture(&d, tsv, &v, &d.join("no-tree"));
        let mut waited = false;
        let mut idle = || {
            waited = true;
            Ok(())
        };
        let mut disk = || Ok(());
        let e = run_gated(&cfg, &opts(true), &mut Gates { idle: &mut idle, disk: &mut disk, live: &job::Job::is_live }).unwrap_err();
        assert!(e.contains("cannot be decided"), "{e}");
        assert!(!waited);
        assert!(job::list(&c, false).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A second run that passes the live-job check while the first waits in
    /// its idle gate is refused by the claim: the first claims before it
    /// refreshes, and the second's claim re-checks atomically. The second
    /// moves no ref.
    #[test]
    fn a_run_started_during_anothers_idle_wait_is_refused_at_the_claim() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (ta, ra, oa) = stale_origin_root("claim-a");
        let (tb, rb, ob) = stale_origin_root("claim-b");
        // A's fetch takes a few seconds, so its job is running while B claims
        let g = |d: &std::path::Path, a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(d).args(a).status().unwrap().success());
        g(&ta, &["config", "remote.origin.uploadpack", "sleep 4; git-upload-pack"]);
        let d = ta.with_extension("cfgdir");
        let tsv = "# id iso poi stig fs mode variant doc expect canister net firmware subrelease\n\
                   m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi\n";
        let key = crate::matrix::parse(tsv, "test").unwrap()[0].iso_key();
        let v = format!("[variant 2.8]\nfix/poi-a\n[common]\n[excluded groups]\n{key} decided=2026-12-27 until=kernel:6.1.196-3.ph5 # owner decision\n");
        let (cfg_a, c) = run_fixture(&d, tsv, &v, &ta);
        let mut cfg_b = cfg_a.clone();
        cfg_b.photon_tree = tb.clone();
        cfg_b.work = d.join("work-b");
        let rev = |t: &std::path::Path| {
            let o = std::process::Command::new("git").arg("-C").arg(t).args(["rev-parse", "origin/5.0"]).output().unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let b_before = rev(&tb);
        // a job of this process counts as live: both runs are in this process
        let live = |j: &job::Job| j.pid.is_some_and(|p| crate::proc::alive(p as i32));
        let db = cfg_a.memory_db.clone();
        // both runs name the same log: B, refused at the claim, must not
        // truncate the one A created
        let log = d.join("shared.log");
        let mut o = opts(false);
        o.log = Some(log.to_string_lossy().into_owned());
        let log_b = log.clone();
        let mut b_thread = None;
        let mut idle_a = || {
            // B starts now: it passes the live-job check (A has not claimed)
            // and waits in its own idle gate until A's job exists
            let cfg_b = cfg_b.clone();
            let db = db.clone();
            let log_b = log_b.clone();
            b_thread = Some(std::thread::spawn(move || {
                let mut idle_b = || {
                    let c = job::open_rw(&db).unwrap();
                    for _ in 0..200 {
                        if !job::list(&c, true).unwrap().is_empty() && log_b.is_file() {
                            use std::io::Write;
                            let mut f = std::fs::OpenOptions::new().append(true).open(&log_b).unwrap();
                            writeln!(f, "A-WROTE-THIS").unwrap();
                            return Ok(());
                        }
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    Err("A never claimed".to_string())
                };
                let mut disk_b = || Ok(());
                let live = |j: &job::Job| j.pid.is_some_and(|p| crate::proc::alive(p as i32));
                let mut o_b = opts(false);
                o_b.log = Some(log_b.to_string_lossy().into_owned());
                run_gated(&cfg_b, &o_b, &mut Gates { idle: &mut idle_b, disk: &mut disk_b, live: &live })
            }));
            std::thread::sleep(std::time::Duration::from_millis(300));
            Ok(())
        };
        let mut disk_a = || Ok(());
        let ea = run_gated(&cfg_a, &o, &mut Gates { idle: &mut idle_a, disk: &mut disk_a, live: &live }).unwrap_err();
        let eb = b_thread.take().unwrap().join().unwrap().unwrap_err();
        assert!(eb.contains("is still running") && eb.contains("refusing to start a second one"), "{eb}");
        assert_eq!(b_before, rev(&tb), "B moved a ref");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("A-WROTE-THIS") && text.contains("failed before any row ran"), "B truncated A's log: {text}");
        assert!(ea.contains("cannot be decided"), "{ea}");
        let jobs = job::list(&c, false).unwrap();
        assert!(jobs.len() == 1 && jobs[0].state == job::FAILED, "only A claimed, and it is closed: {}", jobs.len());
        rm_all(&[&ta, &ra, &oa, &tb, &rb, &ob, &d]);
    }

    fn opts(dry_run: bool) -> RunOpts {
        RunOpts {
            only: None,
            all: true,
            dry_run,
            keep: false,
            settle: 0,
            wait_idle: 0,
            log: None,
            allow_build: true,
            lifecycle: None,
            reuse_since: None,
        }
    }

    /// A second `run` while a job is live is refused before it fetches
    /// anything: its refresh would move the refs under the live job's builds.
    #[test]
    fn a_run_refused_for_a_live_job_moves_no_ref() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root("livejob");
        let d = tmp.with_extension("cfgdir");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("m.tsv"), "m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi\n").unwrap();
        std::fs::write(d.join("v.conf"), "[variant 2.8]\nfix/poi-a\n[common]\n").unwrap();
        let db = d.join("memory.db");
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(include_str!("../schema/memory.sql")).unwrap();
        // a live sharukhan: argv[0] is what `proc::looks_like_sharukhan` reads
        let mut live = std::process::Command::new("bash").args(["-c", "exec -a sharukhan sleep 60"]).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        job::start(&c, "run", "other", live.id() as i32, "/dev/null").unwrap();
        drop(c);
        let mut cfg = Config::for_test(&tmp);
        cfg.build_root = tmp.join("no-build-root");
        cfg.matrix_tsv = crate::config::DataFile::file("SHARUKHAN_MATRIX", "permutations.tsv", d.join("m.tsv"));
        cfg.variants_file = crate::config::DataFile::file("SHARUKHAN_VARIANTS", "variants.conf", d.join("v.conf"));
        cfg.memory_db = db;
        let rev = || {
            let o = std::process::Command::new("git").arg("-C").arg(&tmp).args(["rev-parse", "origin/5.0"]).output().unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let before = rev();
        let e = cmd_run(&cfg, &opts(false)).unwrap_err();
        let _ = live.kill();
        let _ = live.wait();
        assert!(e.contains("is still running") && e.contains("refusing to start a second one"), "{e}");
        assert_eq!(before, rev(), "a refused run moved origin/5.0");
        rm_all(&[&tmp, &remote, &other, &d]);
    }

    /// `run`'s entry refresh: a row's stale root is fetched once before the
    /// exclusions are decided, so its NEVR is the new base's; a dry run only
    /// names the stale ref and leaves it.
    #[test]
    fn the_run_entry_refresh_makes_a_stale_root_answer_for_the_new_base() {
        use crate::build::tests::{patch_of, rm_all, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root("runentry");
        let tsv = "# id iso poi stig fs mode variant doc expect canister net firmware subrelease\n\
                   m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi 90\n";
        let rows = crate::matrix::parse(tsv, "test").unwrap();
        let mut cfg = Config::for_test(&tmp);
        cfg.subrelease = Some(90);
        cfg.build_root = tmp.join("no-build-root");
        cfg.variant_patches = patch_of(&tmp).parent().unwrap().to_path_buf();
        let rev = || {
            let o = std::process::Command::new("git").arg("-C").arg(&tmp).args(["rev-parse", "origin/5.0"]).output().unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let before = rev();
        assert!(crate::exclusion::row_kernel_nevr(&cfg, &rows[0]).is_err(), "the patch for B must not apply to stale A");
        // phase 1 defers the until on the stale, existing root; phase 2
        // decides it after the refresh
        let vfile = tmp.with_extension("v.conf");
        std::fs::write(
            &vfile,
            format!("[variant 2.8]\nfix/poi-a\n[common]\n[excluded groups]\n{} decided=2026-12-27 until=kernel:6.12.109-7.ph5 # owner decision\n", rows[0].iso_key()),
        )
        .unwrap();
        cfg.variants_file = crate::config::DataFile::file("SHARUKHAN_VARIANTS", "variants.conf", vfile.clone());
        let mut notes = Vec::new();
        let pre = crate::exclusion::precheck_for_run(&cfg, &rows, &rows, &mut |m| notes.push(m.to_string())).unwrap();
        assert!(matches!(pre[0].state, crate::exclusion::State::Undecided(_)), "{:?}", pre[0].state);
        assert!(notes.iter().any(|m| m.contains("deferred")), "{notes:?}");
        let mut said = Vec::new();
        let _ = refresh_for_run(&cfg, &rows, true, &mut |m| said.push(m.to_string()));
        assert!(said.len() == 1 && said[0].contains("is behind its remote"), "{said:?}");
        assert_eq!(before, rev(), "a dry run moved the ref");
        said.clear();
        let _ = refresh_for_run(&cfg, &rows, false, &mut |m| said.push(m.to_string()));
        assert!(said.is_empty(), "{said:?}");
        assert_ne!(before, rev());
        assert_eq!(crate::exclusion::row_kernel_nevr(&cfg, &rows[0]).unwrap(), "6.12.109-7.ph5");
        let after = crate::exclusion::load_for_run(&cfg, &rows, &rows, &mut |_| {}).unwrap();
        assert_eq!(after[0].state, crate::exclusion::State::InForce);
        rm_all(&[&tmp, &remote, &other]);
        let _ = std::fs::remove_file(&vfile);
    }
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
