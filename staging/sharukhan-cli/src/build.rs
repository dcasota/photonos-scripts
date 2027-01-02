//! Resolving a build-axis tuple to an ISO, and assembling the installer
//! variant patches. Ported from mc-build-iso.sh and mc-make-variant-patches.sh.
//!
//! The build-time axes are ISO type, installer version and canister, and
//! nothing else. Everything the matrix varies at install time (STIG,
//! filesystem, kickstart vs UI) is injected per VM, so 34 permutations need
//! only 4 ISOs.
//!
//! `make`, `build.py` and `git` stay external: the Photon build system is the
//! system under test, and reimplementing any of it would mean testing a
//! different builder than the one that ships.

use crate::config::Config;
use crate::{job, sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// An existing, empty patch file: a variant that changes nothing, the tree
/// as it is (`--baseline`). `git apply` refuses an empty input ("No valid
/// patches in input"), so every consumer of a variant patch checks this
/// first.
pub fn is_empty_patch(p: &Path) -> bool {
    p.metadata().map(|m| m.is_file() && m.len() == 0).unwrap_or(false)
}

#[derive(Clone)]
pub struct IsoRequest {
    pub iso_type: String,
    pub poi: String,
    pub canister: String,
    /// A kernel profile (`sharukhan wrapper`), e.g. `7.3-rc4`; None builds
    /// the release's own kernel.
    pub kernel: Option<String>,
    /// A systemd profile (`sharukhan systemd`), e.g. `262.2`; None builds the
    /// release's own systemd.
    pub systemd: Option<String>,
    /// `--compose-only`: compose the image from the phase-B kernels already
    /// in the stage, proven to be phase B's, instead of purging and
    /// rebuilding them. Only an equivalent build whose canister is already
    /// built has such kernels.
    pub compose_only: bool,
    /// `--hyperv`: the kernel flavours that carry Hyper-V guest support built
    /// in (the Azure variant); empty for the stock kernel. It changes the
    /// kernel, so it names its own cache slot and goes through the cascade,
    /// the only path that applies kernel-config injections.
    pub hyperv: Vec<String>,
    /// A photon-subrelease other than the tree's own (a matrix row's
    /// `subrelease` column): built in its own root, cached as `-sr<n>`.
    pub subrelease: Option<u32>,
    /// A Photon release other than the tree's own (a matrix row's `release`
    /// column): cached as `-rel<r>`. No build path serves it yet, so
    /// `subrelease_cfg` refuses it with the reason instead of building the
    /// tree's own release under its name.
    pub release: Option<String>,
    /// A matrix row's `flavour` when it is not linux-esx: the kernel whose
    /// canister an equivalent build makes (`Config::canister_flavour`). From
    /// 5.0 subrelease 93 on, an equivalent build for `linux` makes the 7.3.9
    /// canister and one for linux-esx the 6.12 one - different media - so it
    /// is cached as `-<flavour>`. Only an equivalent request carries it:
    /// every other canister mode builds the same ISO for both flavours.
    pub flavour: Option<String>,
}

impl IsoRequest {
    /// The ISO a matrix row is served by, under the run's kernel and systemd
    /// profiles.
    pub fn for_row(p: &crate::matrix::Permutation, cfg: &Config) -> IsoRequest {
        IsoRequest {
            iso_type: p.iso_type.clone(),
            poi: p.poi.clone(),
            canister: p.canister.clone(),
            kernel: cfg.kernel.as_ref().map(|k| k.name.clone()),
            systemd: cfg.systemd.as_ref().map(|s| s.name.clone()),
            compose_only: false,
            hyperv: Vec::new(),
            subrelease: p.subrelease,
            release: p.release.clone(),
            flavour: p.canister_flavour().map(str::to_string),
        }
    }

    /// runPh5's IMG_NAME. `minimal` is the matrix's word, `minimal-iso` is the
    /// build target's.
    pub fn img(&self) -> Result<&'static str, String> {
        match self.iso_type.as_str() {
            "minimal" => Ok("minimal-iso"),
            "full" => Ok("iso"),
            other => Err(format!(
                "unknown iso type '{other}' (expected minimal or full)"
            )),
        }
    }
    pub fn key(&self) -> String {
        let base = format!("{}-poi{}-{}{}", self.iso_type, self.poi, self.canister, self.hyperv_suffix());
        let base = match &self.kernel {
            Some(k) => format!("{base}-k{k}"),
            None => base,
        };
        let base = match &self.systemd {
            Some(s) => format!("{base}-s{s}"),
            None => base,
        };
        let base = match self.subrelease {
            Some(n) => format!("{base}-sr{n}"),
            None => base,
        };
        let base = match &self.release {
            Some(r) => format!("{base}-rel{r}"),
            None => base,
        };
        match &self.flavour {
            Some(f) => format!("{base}-{f}"),
            None => base,
        }
    }

    /// `-hyperv` for the default flavour (linux), `-hyperv-linux-linux-esx`
    /// otherwise; empty for the stock kernel.
    fn hyperv_suffix(&self) -> String {
        match self.hyperv.as_slice() {
            [] => String::new(),
            [only] if only == "linux" => "-hyperv".to_string(),
            all => format!("-hyperv-{}", all.join("-")),
        }
    }

    /// The cache directory of this request's ISO.
    pub fn dir(&self, cfg: &Config) -> PathBuf {
        let d = cfg.iso_dir(&self.iso_type, &self.poi, &self.canister);
        // the subrelease is part of the directory NAME, not a subdirectory:
        // the ISO store names a stored ISO by its directory's last component,
        // and the same commit's mainline ISO has the same file name
        let s = format!(
            "{}{}{}{}",
            self.hyperv_suffix(),
            self.subrelease.map(|n| format!("-sr{n}")).unwrap_or_default(),
            self.release.as_deref().map(|r| format!("-rel{r}")).unwrap_or_default(),
            self.flavour.as_deref().map(|f| format!("-{f}")).unwrap_or_default()
        );
        if s.is_empty() {
            return d;
        }
        let name = d.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        d.with_file_name(format!("{name}{s}"))
    }

    /// The flags that name this request on the command line.
    fn flags(&self) -> String {
        let k = self
            .kernel
            .as_deref()
            .map(|k| format!(" --kernel {k}"))
            .unwrap_or_default();
        let k = match &self.systemd {
            Some(s) => format!("{k} --systemd {s}"),
            None => k,
        };
        let h = match self.hyperv.as_slice() {
            [] => String::new(),
            [only] if only == "linux" => " --hyperv".to_string(),
            all => format!(" --hyperv --hyperv-flavours {}", all.join(",")),
        };
        let f = self.flavour.as_deref().map(|f| format!(" --flavour {f}")).unwrap_or_default();
        format!(
            "--iso-type {} --poi {} --canister {}{k}{h}{f}",
            self.iso_type, self.poi, self.canister
        )
    }
}

/// A kernel profile's build, and the configuration it runs under. Only the
/// canister modes such a build can honour are accepted: no canister of a
/// profile's series is published, so `prebuilt` (and the certification-only
/// `acvp`/`kat`) have nothing to link.
fn kernel_context(cfg: &Config, req: &IsoRequest) -> Result<Option<(Config, crate::kbuild::KernelBuild)>, String> {
    let Some(k) = &req.kernel else { return Ok(None) };
    let kb = crate::kbuild::load(k)?;
    if !matches!(req.canister.as_str(), "equivalent" | "build") {
        return Err(format!(
            "--kernel {k} builds with canister 'equivalent' or 'build' only: no {} canister \
             is published, so '{}' has nothing to link",
            kb.profile.fips.as_ref().map(|f| f.lkcm_version.as_str()).unwrap_or(k),
            req.canister
        ));
    }
    if kb.profile.fips.is_none() {
        return Err(format!("the {k} profile carries no FIPS series; a canister build cannot use it"));
    }
    let kc = crate::kbuild::effective_cfg(cfg, &kb);
    Ok(Some((kc, kb)))
}

/// Return the ISO for this tuple, building it only when the caller has said it
/// may.
///
/// The refusal is a POLICY, not a missing capability: an ISO build takes hours
/// and shares $PHOTON_TREE/stage with anything else building, so starting one
/// as a side effect of asking for a test run is never what the operator meant.
/// `--allow-build` is the explicit consent.
/// What [`resolve`] would do for `req`, decided without touching anything.
#[derive(Debug, PartialEq)]
pub enum Plan {
    /// The ISO is already in the cache.
    Cached(PathBuf),
    /// The ISO would be built, and land here.
    Build(PathBuf),
}

/// Decide what [`resolve`] would do, with no side effects.
///
/// `run --dry-run --allow-build` used to call `resolve` itself, and `resolve`
/// knew nothing about dry runs: past the decision it creates the cache
/// directory, deletes every cached photon-os-installer RPM from stage/RPMS and
/// starts a build that takes hours - all under a flag documented as "touches
/// nothing". A dry run asks this function instead, and `resolve` takes its
/// decision through it too, so the two cannot drift into promising different
/// things. Everything that can refuse a build is checked here, before any side
/// effect: the variant patch check used to come after the RPM purge.
pub fn plan(
    cfg: &Config,
    req: &IsoRequest,
    force: bool,
    allow_build: bool,
) -> Result<Plan, String> {
    plan_explained(cfg, req, force, allow_build).map(|(p, _)| p)
}

/// [`plan`], plus why a cached ISO that is present would not be reused.
pub fn plan_explained(
    cfg: &Config,
    req: &IsoRequest,
    force: bool,
    allow_build: bool,
) -> Result<(Plan, Option<String>), String> {
    let (c, kb, _) = build_context(cfg, req)?;
    plan_why(&c, req, force, allow_build, kb.as_ref())
}

/// What a build of `req` would do in `cfg`, plus why a cached ISO that is
/// present is not reused.
fn plan_why(
    cfg: &Config,
    req: &IsoRequest,
    force: bool,
    allow_build: bool,
    kb: Option<&crate::kbuild::KernelBuild>,
) -> Result<(Plan, Option<String>), String> {
    req.img()?;
    let iso = req.dir(cfg).join("photon.iso");

    // Nothing is created before the decision to build: an empty cache
    // directory looks exactly like an ISO that failed to copy.
    let mut stale: Option<String> = None;
    if !force && iso.exists() {
        match cached_inputs_differ(cfg, req, kb, iso.parent().unwrap_or(Path::new("/"))) {
            None => return Ok((Plan::Cached(iso), None)),
            Some(why) => stale = Some(why),
        }
    }
    if let (Some(why), false) = (&stale, allow_build) {
        return Err(format!(
            "the cached ISO at {} is stale: {why}. Rebuild it with `sharukhan build-iso \
             {} --allow-build`.",
            iso.display(),
            req.flags()
        ));
    }
    if !allow_build {
        return Err(format!(
            "no ISO at {} and building is off by default. An ISO build takes hours and shares \
             {}/stage with every other build on this host, so it is never started implicitly. \
             Run `sharukhan build-iso {} --allow-build` when you mean it.",
            iso.display(),
            cfg.photon_tree.display(),
            req.flags()
        ));
    }
    let patch = cfg.variant_patches.join(format!("poi-{}.patch", req.poi));
    if !patch.is_file() {
        let k = kb.map(|k| format!(" --kernel {}", k.name)).unwrap_or_default();
        let k = match &cfg.systemd {
            Some(s) => format!("{k} --systemd {}", s.name),
            None => k,
        };
        return Err(format!(
            "no variant patch at {} - run `sharukhan variant-patches{k}`",
            patch.display()
        ));
    }
    refuse_foreign_common_edits(cfg)?;
    Ok((Plan::Build(iso), stale))
}

/// Common-tree paths the build writes itself. Everything else that differs
/// from the checkout's HEAD was put there by someone else.
const HARNESS_COMMON_PATHS: &[&str] = &[
    "build-config.json",                         // rewired by the driver every run
    "common/data/mc_pkg_build_options.json",     // generated canister macros
    "support/package-builder/run-in-chroot.sh",  // fixup: run-in-chroot-fd-255
    "support/package-builder/ToolChainUtils.py", // embedded: sans-snapshot-local-canister
];

/// Refuse to build while the common tree carries edits the harness did not
/// make.
///
/// The driver restores every dirty file in the RELEASE tree, but in the
/// common tree only the files it patches: anything else is built as found.
/// On 2026-09-26 another session's uncommitted
/// common/data/packages_installer_initrd.json - without stig-hardening -
/// went into all six gate ISOs, and every STIG row stalled in the installer
/// after writing /etc/fstab. The common tree is shared by every Photon build
/// on the host, so this is strict: guessing which foreign edit cannot matter
/// is exactly how that one got in. An operator who has decided otherwise names
/// the paths in MC_COMMON_EDITS_ALLOWED (comma-separated).
pub fn refuse_foreign_common_edits(cfg: &Config) -> Result<(), String> {
    let tree = cfg.build_root.join(&cfg.build_common);
    if !tree.join(".git").exists() {
        return Ok(()); // not cloned yet: the driver clones it clean
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(&tree)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()
        .map_err(|e| format!("git status in {}: {e}", tree.display()))?;
    if !out.status.success() {
        return Err(format!(
            "git status in {} failed: {}",
            tree.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let allowed: Vec<String> = std::env::var("MC_COMMON_EDITS_ALLOWED")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let owned = harness_common_paths(cfg);
    let foreign = drop_inputs_fixup(&tree, foreign_edits(&String::from_utf8_lossy(&out.stdout), &owned, &allowed));
    if foreign.is_empty() {
        return Ok(());
    }
    // The modification time is what ties an edit to whoever made it: git
    // status says what differs, not when or by which of the builds sharing
    // this tree.
    let foreign: Vec<String> = foreign
        .into_iter()
        .map(|line| {
            let when = line
                .get(3..)
                .and_then(|p| fs::metadata(tree.join(p)).ok())
                .and_then(|m| m.modified().ok())
                .map(|t| {
                    let secs = t
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    Command::new("date")
                        .args(["-d", &format!("@{secs}"), "+%F %T"])
                        .output()
                        .ok()
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .unwrap_or_default()
                })
                .unwrap_or_default();
            if when.is_empty() { line } else { format!("{line}  (modified {when})") }
        })
        .collect();
    Err(format!(
        "{} carries edits the build did not make, and every ISO built now would \
         carry them too:\n  {}\nCommit or stash them in that checkout (git stash push -u \
         -m <tag>), or, if they are meant to ship, name them in MC_COMMON_EDITS_ALLOWED.",
        tree.display(),
        foreign.join("\n  ")
    ))
}

/// [`HARNESS_COMMON_PATHS`] plus whatever common-fixes.patch touches.
fn harness_common_paths(cfg: &Config) -> Vec<String> {
    let mut owned: Vec<String> = HARNESS_COMMON_PATHS.iter().map(|s| s.to_string()).collect();
    let fixes = cfg.variant_patches.join("common-fixes.patch");
    if let Ok(text) = fs::read_to_string(&fixes) {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("diff --git a/") {
                if let Some(path) = rest.split(" b/").next() {
                    owned.push(path.to_string());
                }
            }
        }
    }
    owned
}

/// Of `foreign` (porcelain lines), drop PackageBuilder.py when its only
/// difference from HEAD is the package-builder-inputs-at-info fixup
/// (`buildexec::inputs_fixup_only`); any other edit of it stays foreign.
fn drop_inputs_fixup(tree: &Path, mut foreign: Vec<String>) -> Vec<String> {
    let file = crate::buildexec::INPUTS_RECORD_FILE;
    foreign.retain(|l| !(l.get(3..) == Some(file) && l.get(..2).is_some_and(|c| c.trim() == "M") && crate::buildexec::inputs_fixup_only(tree)));
    foreign
}

/// The paths in `git status --porcelain` output that are neither owned nor
/// explicitly allowed. A rename counts under both names.
fn foreign_edits(porcelain: &str, owned: &[String], allowed: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for line in porcelain.lines() {
        if line.len() < 4 {
            continue;
        }
        let (code, paths) = line.split_at(3);
        for p in paths.split(" -> ") {
            let p = p.trim().trim_matches('"');
            if owned.iter().any(|o| o == p) || allowed.iter().any(|a| a == p) {
                continue;
            }
            out.push(format!("{}{p}", code));
        }
    }
    out
}

/// Clone the common and release trees into `cfg.build_root` when missing,
/// from `cfg.photon_remote`, each on its own branch.
pub fn ensure_build_trees(cfg: &Config, log: &mut dyn FnMut(&str)) -> Result<(), String> {
    fs::create_dir_all(&cfg.build_root).map_err(|e| format!("{}: {e}", cfg.build_root.display()))?;
    for (branch, dir) in [
        (cfg.build_common.as_str(), cfg.build_root.join(&cfg.build_common)),
        (cfg.release.as_str(), cfg.build_root.join(&cfg.release)),
    ] {
        if dir.join(".git").exists() {
            continue;
        }
        if let Some(parent) = dir.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        log(&format!("cloning {} ({branch}) -> {}", cfg.photon_remote, dir.display()));
        let ok = Command::new("git")
            .args(["clone", "--quiet", "-b", branch, &cfg.photon_remote])
            .arg(&dir)
            .status()
            .map_err(|e| format!("git clone: {e}"))?;
        if !ok.success() {
            return Err(format!("cloning {branch} from {} failed", cfg.photon_remote));
        }
    }
    Ok(())
}

/// How long `run`'s entry refresh may take, all trees together, before the
/// fetches still running are stopped.
pub const FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(900);

/// The grace `timeout -k` gives a stopped git between SIGTERM and SIGKILL.
const KILL_GRACE_SECS: &str = "5";

const SSH_BATCH: &str = "ssh -o BatchMode=yes -o ConnectTimeout=10";

/// How the deadline-bounded git of a tree (the entry fetch, ls-remote; never
/// the build's own fetch, which is master's) runs ssh. It runs in a process
/// group of its own (`timeout`), where an ssh that reads the terminal stops
/// on SIGTTIN and hangs silently until the deadline: every ssh there runs in
/// batch mode, the operator's own included.
#[derive(Debug, PartialEq)]
enum SshMode {
    /// The remote is not reached over ssh (https, http, file, a local
    /// path): no ssh setting is touched or refused.
    NotSsh,
    /// None set: sharukhan's batch-mode ssh.
    Default,
    /// `GIT_SSH_COMMAND`: theirs, in batch mode ([`with_batch_mode`]).
    EnvCommand(String),
    /// The tree's `core.sshCommand`: theirs in batch mode, for this
    /// invocation only (`git -c`); their configuration is untouched.
    CoreCommand(String),
    /// Only `GIT_SSH` (a program): it cannot be made batch-safe.
    Program,
}

const BATCH_OPT: &str = "-o BatchMode=yes";

/// The operator's ssh command `cmd` in batch mode: `-o BatchMode=yes` right
/// after its program word, before their own options (ssh takes the first
/// value of an option, so it wins over a later `BatchMode=no`). Only for
/// OpenSSH - a first word named `ssh` or `ssh.exe`; anything else (plink, a
/// wrapper) cannot be made batch-safe: Err, the warning for `tree`.
fn with_batch_mode(cmd: &str, tree: &Path) -> Result<String, String> {
    let cmd = cmd.trim();
    let end = cmd.find(char::is_whitespace).unwrap_or(cmd.len());
    let prog = &cmd[..end];
    let base = prog.rsplit(['/', '\\']).next().unwrap_or(prog);
    if base == "ssh" || base == "ssh.exe" {
        Ok(format!("{prog} {BATCH_OPT}{}", &cmd[end..]))
    } else {
        Err(format!("{cmd} is not OpenSSH; refresh {} yourself", tree.display()))
    }
}

/// The [`SshMode`] for these settings (an empty one counts as unset).
fn ssh_mode_of(env_cmd: Option<String>, env_ssh: Option<String>, core_cmd: Option<String>) -> SshMode {
    let set = |v: Option<String>| v.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    if let Some(c) = set(env_cmd) {
        SshMode::EnvCommand(c)
    } else if let Some(c) = set(core_cmd) {
        SshMode::CoreCommand(c)
    } else if set(env_ssh).is_some() {
        SshMode::Program
    } else {
        SshMode::Default
    }
}

/// Whether git reaches remote `url` over ssh: `ssh://`, `git+ssh://`,
/// `ssh+git://`, or scp-like `[user@]host:path` (no `://`, a `:` before any
/// `/`, and not a one-letter drive such as `C:`).
fn is_ssh_url(url: &str) -> bool {
    let url = url.trim();
    if ["ssh://", "git+ssh://", "ssh+git://"].iter().any(|p| url.starts_with(p)) {
        return true;
    }
    if url.contains("://") {
        return false;
    }
    match url.find(':') {
        Some(i) => i > 1 && !url[..i].contains('/'),
        None => false,
    }
}

/// The [`SshMode`] of git in `tree`: from its origin URL (local, no network),
/// and for an ssh remote from the environment and its config.
fn ssh_mode(tree: &Path) -> SshMode {
    let url = git(tree, &["remote", "get-url", "origin"]).unwrap_or_default();
    if !is_ssh_url(&url) {
        return SshMode::NotSsh;
    }
    let env = |k: &str| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned());
    ssh_mode_of(env("GIT_SSH_COMMAND"), env("GIT_SSH"), git(tree, &["config", "--get", "core.sshCommand"]).ok())
}

/// The first executable `timeout` in the directories of `path` (a `PATH`).
fn timeout_in(path: &std::ffi::OsStr) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path)
        .map(|d| d.join("timeout"))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// coreutils `timeout` from `PATH`, looked up once; when it is missing a
/// warning, once, and deadline-bounded commands run without their deadline.
fn timeout_bin() -> Option<&'static Path> {
    static BIN: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let b = std::env::var_os("PATH").and_then(|p| timeout_in(&p));
        if b.is_none() {
            eprintln!("[warn] coreutils `timeout` is not on PATH: git fetch and ls-remote run without their deadline");
        }
        b
    })
    .as_deref()
}

/// `prog` stopped after `limit` by `timeout -k 5`; plain `prog` when
/// `timeout` is missing.
///
/// Without `--foreground`, `timeout` puts itself and `prog` in a process
/// group of their own and signals that whole group at the deadline (SIGTERM,
/// then SIGKILL 5 s later): helpers git started (ssh, upload-pack) end with
/// it. The accepted trade-off: a Ctrl-C at the terminal reaches sharukhan's
/// group, not that one, so sharukhan ends and the fetch or ls-remote runs on
/// until its deadline at the latest - its lifetime stays bounded. No signal
/// is forwarded.
fn bounded(prog: &str, limit: std::time::Duration) -> Command {
    match timeout_bin() {
        Some(t) => {
            let mut c = Command::new(t);
            c.args(["-k", KILL_GRACE_SECS, &limit.as_secs().max(1).to_string(), prog]);
            c
        }
        None => Command::new(prog),
    }
}

/// `git` in `tree` that never waits on a person, stopped after `limit`.
/// `low_speed` also aborts a stalled https transfer: for the read-only
/// ls-remote only. Err (the warning) when only `GIT_SSH` is set: that tree
/// is not asked, its local refs stand.
fn git_unattended(tree: &Path, args: &[&str], low_speed: bool, limit: std::time::Duration) -> Result<Command, String> {
    git_unattended_with(ssh_mode(tree), tree, args, low_speed, limit)
}

fn git_unattended_with(ssh: SshMode, tree: &Path, args: &[&str], low_speed: bool, limit: std::time::Duration) -> Result<Command, String> {
    let mut c = bounded("git", limit);
    if low_speed {
        c.args(["-c", "http.lowSpeedLimit=1000", "-c", "http.lowSpeedTime=10"]);
    }
    match ssh {
        SshMode::NotSsh => {}
        SshMode::Default => {
            c.env("GIT_SSH_COMMAND", SSH_BATCH);
        }
        SshMode::EnvCommand(v) => {
            c.env("GIT_SSH_COMMAND", with_batch_mode(&v, tree)?);
        }
        SshMode::CoreCommand(v) => {
            c.arg("-c").arg(format!("core.sshCommand={}", with_batch_mode(&v, tree)?));
        }
        SshMode::Program => {
            return Err(format!("GIT_SSH is set; refresh {} yourself or unset it", tree.display()));
        }
    }
    c.arg("-C").arg(tree).args(args).env("GIT_TERMINAL_PROMPT", "0").stdin(std::process::Stdio::null());
    Ok(c)
}

/// Run `cmds` (each made by [`bounded`] with `limit`) at once and wait for
/// all: each its stdout, or why not (its stderr, that `timeout` stopped it,
/// or the Err it came as: not run). Output goes to private files, read after the exit: no pipe fills up,
/// and a background process left holding the output cannot keep us waiting.
fn run_all_within(cmds: Vec<Result<Command, String>>, limit: std::time::Duration) -> Vec<Result<String, String>> {
    let dir = match crate::safepath::private_tmp("shk-git") {
        Ok(d) => d,
        Err(e) => return cmds.iter().map(|_| Err(format!("a scratch directory for git's output: {e}"))).collect(),
    };
    let timed = timeout_bin().is_some();
    let files = |i: usize| (dir.join(format!("{i}.out")), dir.join(format!("{i}.err")));
    let mut children: Vec<Result<std::process::Child, String>> = Vec::with_capacity(cmds.len());
    for (i, c) in cmds.into_iter().enumerate() {
        let (o, e) = files(i);
        children.push((|| {
            let mut c = c?;
            let so = fs::File::create(&o).map_err(|x| format!("{}: {x}", o.display()))?;
            let se = fs::File::create(&e).map_err(|x| format!("{}: {x}", e.display()))?;
            c.stdout(so).stderr(se).spawn().map_err(|x| format!("running git: {x}"))
        })());
    }
    let out = children
        .into_iter()
        .enumerate()
        .map(|(i, ch)| {
            let st = ch?.wait().map_err(|e| format!("waiting for git: {e}"))?;
            let (o, e) = files(i);
            if timed && matches!(st.code(), Some(124 | 137)) {
                return Err(format!("stopped after {}s without an answer", limit.as_secs().max(1)));
            }
            if st.success() {
                Ok(fs::read_to_string(&o).unwrap_or_default())
            } else {
                Err(format!("git failed ({st}): {}", fs::read_to_string(&e).unwrap_or_default().trim()))
            }
        })
        .collect();
    let _ = fs::remove_dir_all(&dir);
    out
}

/// Lock files a stopped fetch can leave in `tree`: under
/// `.git/refs/remotes/origin/`, and `.git/packed-refs.lock`.
fn stale_git_locks(tree: &Path) -> Vec<PathBuf> {
    fn walk(d: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(d) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "lock") {
                out.push(p);
            }
        }
    }
    let git = tree.join(".git");
    let mut out = Vec::new();
    walk(&git.join("refs/remotes/origin"), &mut out);
    if git.join("packed-refs.lock").exists() {
        out.push(git.join("packed-refs.lock"));
    }
    out.sort();
    out
}

/// `git fetch -q origin` in each of `trees` for `run`'s entry refresh: in
/// parallel, unattended, stopped after `limit` in all. Each its result, and
/// the warnings on lock files a stopped fetch left.
fn fetch_origin_entry(trees: &[PathBuf], limit: std::time::Duration) -> (Vec<Result<(), String>>, Vec<String>) {
    let cmds = trees.iter().map(|t| git_unattended(t, &["fetch", "-q", "origin"], false, limit)).collect();
    let res: Vec<Result<(), String>> = run_all_within(cmds, limit).into_iter().map(|r| r.map(|_| ())).collect();
    let mut warn = Vec::new();
    for (t, r) in trees.iter().zip(&res) {
        if r.is_err() {
            let locks = stale_git_locks(t);
            if !locks.is_empty() {
                let names: Vec<String> = locks.iter().map(|l| l.display().to_string()).collect();
                warn.push(format!(
                    "[warn] git lock present in {}: {} (a running git may hold it; if none does, the next fetch there fails until it is removed)",
                    t.display(),
                    names.join(", ")
                ));
            }
        }
    }
    (res, warn)
}

/// The `(tree, branch)` pairs whose `origin/<branch>` a build of `cfg` reads:
/// the release tree's release, the common tree's common.
pub fn origin_refs(cfg: &Config) -> Vec<(PathBuf, String)> {
    vec![
        (cfg.photon_tree.clone(), cfg.release.clone()),
        (cfg.build_root.join(&cfg.build_common), cfg.build_common.clone()),
    ]
}

/// `git fetch -q origin` in each distinct tree of `refs` that exists, once
/// each. A failed fetch is logged with the tree and the error and returned
/// (tree, why - with the lock warning when a lock is present): the caller
/// decides whether it may go on with that tree's local refs.
pub fn refresh_trees(refs: &[(PathBuf, String)], log: &mut dyn FnMut(&str)) -> Vec<(PathBuf, String)> {
    refresh_trees_within(refs, FETCH_TIMEOUT, log)
}

/// [`refresh_trees`], the fetches in parallel, each killed after `limit`.
fn refresh_trees_within(refs: &[(PathBuf, String)], limit: std::time::Duration, log: &mut dyn FnMut(&str)) -> Vec<(PathBuf, String)> {
    let mut trees: Vec<PathBuf> = Vec::new();
    for (tree, _) in refs {
        if !trees.contains(tree) && tree.join(".git").exists() {
            trees.push(tree.clone());
        }
    }
    let (res, locks) = fetch_origin_entry(&trees, limit);
    let failed = trees
        .iter()
        .zip(&res)
        .filter_map(|(t, r)| {
            let e = r.as_ref().err()?;
            let lock = locks.iter().find(|w| w.contains(&format!("git lock present in {}:", t.display())));
            Some((t.clone(), match lock {
                Some(w) => format!("{e}; {}", w.trim_start_matches("[warn] ")),
                None => e.clone(),
            }))
        })
        .collect();
    log_refresh(&trees, res, locks, log);
    failed
}

/// One warning per failed (or skipped) fetch of `trees`, then the lock warnings.
fn log_refresh(trees: &[PathBuf], res: Vec<Result<(), String>>, locks: Vec<String>, log: &mut dyn FnMut(&str)) {
    for (tree, r) in trees.iter().zip(res) {
        if let Err(e) = r {
            log(&format!("[warn] fetching origin in {}: {e}; continuing with the local refs", tree.display()));
        }
    }
    for w in locks {
        log(&w);
    }
}

/// Read-only: one line for each `origin/<branch>` of `refs` that differs from
/// its remote's branch (`git ls-remote`), for a dry run or doctor, which never
/// fetch. The remotes are asked in parallel under one deadline; a remote that
/// cannot be asked in time is skipped: nothing is known.
pub fn stale_origin_notices(refs: &[(PathBuf, String)]) -> Vec<(PathBuf, String)> {
    let asked: Vec<(PathBuf, String, String)> = refs
        .iter()
        .filter_map(|(t, b)| origin_sha(t, b).map(|l| (t.clone(), b.clone(), l)))
        .collect();
    let pairs: Vec<(PathBuf, String)> = asked.iter().map(|(t, b, _)| (t.clone(), b.clone())).collect();
    let remote = remote_heads(&pairs);
    let mut out = Vec::new();
    for ((tree, branch, local), remote) in asked.iter().zip(remote) {
        let Some(remote) = remote else { continue };
        if *local != remote {
            out.push((
                tree.clone(),
                format!(
                    "origin/{branch} in {} is behind its remote ({} vs {}); a real run refreshes it first",
                    tree.display(),
                    &local[..local.len().min(10)],
                    &remote[..remote.len().min(10)]
                ),
            ));
        }
    }
    out
}

/// The `origin/<branch>` commits of a run's trees right after its entry
/// refresh, or `None` for a tree that did not exist then. Report-only: at the
/// end of the run [`EntrySnapshot::moved`] names the trees whose base moved
/// while it ran; nothing is refused on it.
#[derive(Clone, Debug, Default)]
pub struct EntrySnapshot(Vec<(PathBuf, String, Option<String>)>);

/// The local `origin/<branch>` of `tree`, if it is a git tree that has it.
pub fn origin_sha(tree: &Path, branch: &str) -> Option<String> {
    if !tree.join(".git").exists() {
        return None;
    }
    git(tree, &["rev-parse", "-q", "--verify", &format!("refs/remotes/origin/{branch}")])
        .ok()
        .map(|s| s.trim().to_string())
}

impl EntrySnapshot {
    /// The current local `origin/<branch>` of each tree of `refs`, or absent.
    pub fn take(refs: &[(PathBuf, String)]) -> Self {
        EntrySnapshot(refs.iter().map(|(t, b)| (t.clone(), b.clone(), origin_sha(t, b))).collect())
    }

    /// Re-read locally (no fetch): `(tree, branch, entry, now)` for each tree
    /// that existed at entry and has its `origin/<branch>` elsewhere now. A
    /// tree absent at entry, or gone since, is not reported.
    pub fn moved(&self) -> Vec<(PathBuf, String, String, String)> {
        let mut out = Vec::new();
        for (tree, branch, then) in &self.0 {
            let (Some(then), Some(now)) = (then, origin_sha(tree, branch)) else { continue };
            if *then != now {
                out.push((tree.clone(), branch.clone(), then.clone(), now));
            }
        }
        out
    }
}

const LS_REMOTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// The remote's head of each `(tree, branch)` by `git ls-remote`, asked in
/// parallel under one 20 s deadline; None where nothing is known.
pub fn remote_heads(refs: &[(PathBuf, String)]) -> Vec<Option<String>> {
    ls_remote_heads(refs, LS_REMOTE_TIMEOUT)
}

/// `git ls-remote origin refs/heads/<branch>` for each `(tree, branch)`, all
/// at once and never longer than `limit` in all: None for any that fails or
/// is still running at the deadline (killed). No prompt, ssh in batch mode
/// with a connect timeout, https aborted when it stalls: a read-only notice
/// must not hang doctor or a dry run on a remote that is down.
fn ls_remote_heads(refs: &[(PathBuf, String)], limit: std::time::Duration) -> Vec<Option<String>> {
    let cmds = refs.iter().map(|(t, b)| git_unattended(t, &["ls-remote", "origin", &format!("refs/heads/{b}")], true, limit)).collect();
    run_all_within(cmds, limit)
        .into_iter()
        .map(|r| r.ok().and_then(|o| o.split_whitespace().next().map(str::to_string)))
        .collect()
}

/// `git fetch origin` in the trees `build_inputs` reads. A failed fetch is
/// logged, not fatal: offline, the sync stage builds against local state too,
/// and the record then names what is local.
fn refresh_origins(cfg: &Config, log: &mut dyn FnMut(&str)) {
    for tree in [cfg.photon_tree.clone(), cfg.build_root.join(&cfg.build_common)] {
        if let Err(e) = git(&tree, &["fetch", "-q", "origin"]) {
            log(&format!("[warn] fetching origin in {}: {e}; the input record names the local refs", tree.display()));
        }
    }
}

/// Sidecar recording what a cached ISO was built from.
pub const INPUTS_FILE: &str = "inputs.txt";

/// Everything that decides what lands on an ISO, as `key value` lines: the
/// upstream commits of both trees, the variant patch, the common fixes, the
/// driver for a prebuilt build, and the embedded canister patch for an
/// equivalent one.
///
/// A cache hit used to mean only that `photon.iso` existed. After a 5.0 sync,
/// or once a PR branch was rebased, `plan` went on reporting ISOs built from
/// the old base as cached, and a gate run on them would have passed on media
/// that predates the code under test.
/// The configuration a request builds under: its subrelease's own root when
/// it is pinned. A pin with a kernel or systemd profile is refused: those
/// build in their own trees, and a pinned subrelease of them is a combination
/// nothing tests.
pub fn subrelease_cfg(cfg: &Config, req: &IsoRequest) -> Result<Config, String> {
    // Another release's ISO comes from that release's tree, installer and
    // canister. The build root holds the configured release, and the variant
    // patches are made from origin/<release>..<branch> of it, so building
    // here would produce this release's media under the other one's name.
    if let Some(r) = req.release.as_deref().filter(|r| *r != cfg.release) {
        return Err(format!(
            "release {r}: no build path for another release's ISO here - the build root holds \
             the {0} tree and `variant-patches` makes its patches from origin/{0}..<branch> \
             (variants.conf has no {r} section), so a build would produce {0} media",
            cfg.release
        ));
    }
    if req.subrelease.is_some() && (req.kernel.is_some() || req.systemd.is_some()) {
        return Err("a pinned subrelease cannot be combined with a kernel or systemd profile".into());
    }
    if let (Some(a), Some(b)) = (cfg.subrelease, req.subrelease) {
        if a != b {
            return Err(format!("the configuration is pinned to subrelease {a}, the request to {b}"));
        }
    }
    if let Some(f) = req.flavour.as_deref() {
        if f != "linux" || crate::matrix::canister_mode_of(&req.canister) != "equivalent" {
            return Err(format!("--flavour {f}: only --canister equivalent builds the canister of another flavour (linux)"));
        }
        // A kernel profile names its kernel itself, and nothing reads its
        // tree for a generic canister kernel: refused, not guessed.
        if let Some(k) = req.kernel.as_deref() {
            return Err(format!("--flavour {f} with --kernel {k}: a kernel profile builds the linux-esx canister only"));
        }
    }
    let mut c = cfg.for_subrelease(req.subrelease);
    c.canister_flavour = req.flavour.clone().unwrap_or_else(|| "linux-esx".into());
    Ok(c)
}

pub fn build_inputs(
    cfg: &Config,
    req: &IsoRequest,
    kb: Option<&crate::kbuild::KernelBuild>,
) -> Result<String, String> {
    let rev = |tree: &Path, r: &str| -> Result<String, String> {
        git(tree, &["rev-parse", &format!("origin/{r}")]).map(|s| s.trim().to_string())
    };
    let hash = |p: &Path| -> Result<String, String> {
        sha256::file(p).map_err(|e| format!("{}: {e}", p.display()))
    };
    let common = cfg.build_root.join(&cfg.build_common);
    let mut out = format!(
        "release-base {}\ncommon-base {}\nvariant {}\ncommon-fixes {}\n",
        rev(&cfg.photon_tree, &cfg.release)?,
        rev(&common, &cfg.build_common)?,
        hash(&cfg.variant_patches.join(format!("poi-{}.patch", req.poi)))?,
        hash(&cfg.variant_patches.join("common-fixes.patch"))?,
    );
    // Which installer COMPOSED the media (poiimage.rs). An ISO recorded
    // without this line was composed by whatever photon/installer:latest held
    // - POI 2.4 on this host - and is not evidence for the variant.
    out.push_str(&format!("composer {}\n", crate::poiimage::identity()?));
    // The Azure variant: which flavours, and the fragment that defines it.
    if !req.hyperv.is_empty() {
        out.push_str(&format!(
            "hyperv {} {}\n",
            req.hyperv.join(","),
            sha256::bytes(crate::kconfig::HYPERV_FRAGMENT.as_bytes())
        ));
        // the media step (azure.rs): an ISO built before it carries no console
        let arch = crate::remaster::Arch::parse(std::env::consts::ARCH)?;
        out.push_str(&format!("azure-console {}\n", crate::remaster::poi::console_line(arch)));
    }
    if cfg.baseline.is_some() {
        out.push_str("baseline the release and common trees without any PR\n");
    }
    if let Some(n) = req.subrelease {
        out.push_str(&format!("subrelease {n} (pinned; built in {})\n", cfg.build_root.display()));
    }
    if let Some(s) = &cfg.systemd {
        // the port branch's commit is already the release-base line
        out.push_str(&format!("systemd-profile {} {}\n", s.name, s.profile_sha256));
    }
    if let Some(kb) = kb {
        // The profile (and through it the rendered pin script, FIPS editor
        // included) and the release branch decide the kernel; the branch
        // commit is already the release-base line.
        out.push_str(&format!(
            "kernel-profile {} {}\nkernel-pins {}\n",
            kb.name,
            sha256::bytes(kb.profile_text.as_bytes()),
            sha256::bytes(kb.pins.as_bytes())
        ));
    } else if req.canister == "equivalent" {
        out.push_str(&format!(
            "embedded-canister-equivalent {}\n",
            sha256::bytes(crate::buildmode::Embedded::CanisterEquivalent.patch().as_bytes())
        ));
    }
    Ok(out)
}

/// None when the ISO in `dir` was built from exactly the inputs a build would
/// use now; otherwise which inputs moved. Comment lines are ignored.
fn cached_inputs_differ(
    cfg: &Config,
    req: &IsoRequest,
    kb: Option<&crate::kbuild::KernelBuild>,
    dir: &Path,
) -> Option<String> {
    let recorded = match fs::read_to_string(dir.join(INPUTS_FILE)) {
        Ok(t) => t,
        Err(_) => return Some(format!("it has no {INPUTS_FILE}, so what it was built from is unknown")),
    };
    let now = match build_inputs(cfg, req, kb) {
        Ok(t) => t,
        Err(e) => return Some(format!("the current inputs cannot be determined ({e})")),
    };
    if let Some(why) = inputs_diff(&recorded, &now) {
        return Some(why);
    }
    // the inputs match: is the linked ISO the one recorded?
    if let Err(e) = crate::cachecheck::iso_matches_record(dir) {
        return Some(e);
    }
    // and are its RPMs still what the stage records?
    crate::cachecheck::cached_rpms_differ(cfg, &cfg.variant_patches.join(format!("poi-{}.patch", req.poi)), dir, &req.canister)
}

/// The keys whose values differ between two input records.
fn inputs_diff(recorded: &str, now: &str) -> Option<String> {
    let parse = |t: &str| -> Vec<(String, String)> {
        t.lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .filter_map(|l| l.split_once(' ').map(|(k, v)| (k.to_string(), v.trim().to_string())))
            .collect()
    };
    let (r, n) = (parse(recorded), parse(now));
    let mut moved: Vec<String> = n
        .iter()
        .filter(|(k, v)| r.iter().find(|(rk, _)| rk == k).map(|(_, rv)| rv != v).unwrap_or(true))
        .map(|(k, _)| k.clone())
        .collect();
    moved.extend(r.iter().filter(|(k, _)| !n.iter().any(|(nk, _)| nk == k)).map(|(k, _)| k.clone()));
    if moved.is_empty() {
        None
    } else {
        Some(format!("built from other inputs ({} changed since)", moved.join(", ")))
    }
}

pub fn resolve(
    cfg: &Config,
    req: &IsoRequest,
    force: bool,
    allow_build: bool,
    log: &mut dyn FnMut(&str),
) -> Result<PathBuf, String> {
    let (c, kb, notes) = build_context(cfg, req)?;
    for n in &notes {
        log(n);
    }
    resolve_in(&c, req, force, allow_build, kb.as_ref(), log)
}

/// The configuration `req` is planned and built under - its subrelease root
/// (`subrelease_cfg`), then a systemd or kernel profile's own tree - with the
/// kernel build and the lines saying which. The one resolution the build, the
/// plan and a run's entry refresh and recorded bases all use.
pub fn build_context(
    cfg: &Config,
    req: &IsoRequest,
) -> Result<(Config, Option<crate::kbuild::KernelBuild>, Vec<String>), String> {
    let pinned = subrelease_cfg(cfg, req)?;
    let mut notes = Vec::new();
    if let Some(n) = req.subrelease {
        notes.push(format!("subrelease {n}: build root {}", pinned.build_root.display()));
    }
    if let Some(s) = &req.systemd {
        let (sc, p, source) = crate::sdver::context(&pinned, s, req.kernel.as_deref())?;
        notes.push(format!("systemd profile {}: {source} (branch {})", p.systemd, p.branch));
        return Ok((sc, None, notes));
    }
    match kernel_context(&pinned, req)? {
        Some((kc, kb)) => {
            notes.push(format!("kernel profile {}: {}", kb.name, kb.profile_source));
            Ok((kc, Some(kb), notes))
        }
        None => Ok((pinned, None, notes)),
    }
}

fn resolve_in(
    cfg: &Config,
    req: &IsoRequest,
    force: bool,
    allow_build: bool,
    kb: Option<&crate::kbuild::KernelBuild>,
    log: &mut dyn FnMut(&str),
) -> Result<PathBuf, String> {
    let img = req.img()?;
    if req.compose_only && req.canister != "equivalent" {
        return Err(format!(
            "--compose-only keeps proven phase-B kernels, which only --canister equivalent builds (got {})",
            req.canister
        ));
    }
    let dest = req.dir(cfg);
    let iso = match plan_why(cfg, req, force, allow_build, kb)? {
        (Plan::Cached(iso), _) => {
            log(&format!("cache hit: {} -> {}", req.key(), iso.display()));
            return Ok(iso);
        }
        (Plan::Build(iso), stale) => {
            if let Some(why) = stale {
                log(&format!("cached ISO {} is not reused: {why}", req.key()));
            }
            iso
        }
    };
    // Recorded before the build starts: the inputs this ISO is built FROM,
    // even if a patch is regenerated while it runs.
    if let Some(kb) = kb {
        // Before anything is purged: the branch must carry what the profile
        // names (tarball manifest, patch files, the FIPS series manifest and
        // every file in it).
        crate::kbuild::prepare_release_tree(cfg, kb, log)?;
    } else {
        // The input record names both trees' commits before the cascade's
        // sync stage runs, so a fresh build root (MC_BUILD_ROOT) must have
        // them cloned first.
        ensure_build_trees(cfg, log)?;
    }
    // A systemd port is built only once its branch passes the check: the
    // profile's pins, both architectures, the spec checker, every patch at
    // fuzz 0 and every meson option - refused here, not hours into %prep.
    if let Some(s) = &cfg.systemd {
        for l in crate::sdver::check(cfg, &s.name, log)? {
            log(&format!("  ok  {l}"));
        }
    }
    // A baseline builds with installer-only variant patches; its stage, like a systemd
    // port's, is seeded in the cascade right before the purge.
    if cfg.baseline.is_some() {
        crate::baseline::write_patches(cfg, log)?;
    }
    // The record names origin/<branch> of both trees, which the cascade's
    // sync stage merges. Fetch them first: when the base moved (a sync's
    // PREPARE points the gate's branches at new bases), the record would
    // otherwise name the old commit while the build compiles the new one, and
    // the fresh ISO is refused as stale the moment it is used.
    refresh_origins(cfg, log);
    let inputs = build_inputs(cfg, req, kb)?;

    fs::create_dir_all(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    fs::create_dir_all(&cfg.build_log_dir)
        .map_err(|e| format!("{}: {e}", cfg.build_log_dir.display()))?;

    // --- the stale-RPM landmine ------------------------------------------
    // tdnf picks the highest release it can see, so a months-old
    // photon-os-installer left in stage/RPMS silently wins and lands on the
    // ISO. A test run that exercises a stale installer is worse than no test
    // run: it reports a verdict for code nobody is shipping.
    let stage = cfg.photon_tree.join("stage/RPMS");
    if stage.is_dir() {
        let mut n = 0;
        for p in find_files_rec(&stage, "photon-os-installer-", ".rpm") {
            if fs::remove_file(&p).is_ok() {
                n += 1;
            }
        }
        if n > 0 {
            log(&format!(
                "purged {n} cached photon-os-installer RPM(s) so the build cannot pick a stale one"
            ));
        }
    }

    // --- installer version, without merging anything ---------------------
    // The point of this harness is to test PRs BEFORE they merge, so requiring
    // a merge to reach the poi=latest rows would invert that. Each variant
    // gets its own patch instead, generated from the PR branches and verified
    // to apply to a pristine 5.0 before use.
    //
    // `plan` has already refused a missing patch, before the purge above.
    let patch = cfg.variant_patches.join(format!("poi-{}.patch", req.poi));

    // Each variant patch must land on a PRISTINE SPECS tree. runPh5 applies it
    // on top of whatever is already there, so one variant's files survive into
    // the next: after a poi-2.8 build, 0003/0004/0005 were still on disk while
    // the poi-latest spec no longer referenced them, and Photon's own spec
    // check failed the build with "List of unused files". Everything removed
    // here is reproduced by the variant patch, so the reset is idempotent.
    let _ = git(&cfg.photon_tree, &["checkout", "--", "SPECS"]);
    let _ = git(&cfg.photon_tree, &["clean", "-fdq", "SPECS"]);
    log(&format!(
        "SPECS reset to pristine {} before applying poi-{}.patch",
        cfg.release, req.poi
    ));

    // The media are composed by the installer inside a docker image, not by
    // the RPM this build produces - so that installer is the variant's too
    // (see poiimage.rs for the minimal-ISO failure this closes).
    let composer = crate::poiimage::for_variant(cfg, &patch, &mut |l| log(l))?;

    let build_log = cfg
        .build_log_dir
        .join(format!("{}-{}.log", req.key(), job::stamp()));
    log(&format!(
        "building {img} (canister={}) -> {}",
        req.canister,
        build_log.display()
    ));
    log("this takes hours");
    // One invocation per phase. `equivalent` is one or two, decided HERE and
    // now - never assumed.
    //
    // Phase A exists only to make a canister that nobody has published. That is
    // true today and is not a property of the mode: the moment a canister is
    // published at the kernel level under test, building one locally would
    // throw away a certificate and spend hours doing it. So every canister run
    // re-asks, against the kernel it is actually about to build (which the
    // variant patch sets, not the pristine tree).
    let mut local_planned = false;
    let (phases, nevr): (Vec<&str>, String) = if req.canister == "equivalent" {
        // A kernel profile names its NEVR itself (the wrapper pins Version
        // and Release); the 5.0 tree and its embedded patch say nothing about it.
        let kernel = match kb {
            Some(kb) => kb.nevr.clone(),
            None => equivalent_kernel_nevr(cfg, &patch)?,
        };
        // Published canisters live in the userland release's repo; a kernel
        // profile's release branch has none of its own.
        let lookup = match kb {
            Some(kb) => {
                let mut q = cfg.clone();
                q.release = kb.userland.clone();
                q
            }
            None => cfg.clone(),
        };
        let state = crate::canister::detect_for(&lookup, std::env::consts::ARCH, Some(&kernel))?;
        // An equivalent canister already built at this exact kernel level is
        // as good as a published one for linking purposes - and rebuilding it
        // costs ~90 minutes to reproduce the same artifact from the same
        // inputs. Ask before spending them.
        let local = crate::canister::local_canister(&cfg.photon_tree.join("stage/RPMS"), &kernel);
        let local_ref = local.as_ref().map(|(n, p)| (n.as_str(), p.as_str()));
        match crate::canister::plan_with_local(&state, local_ref) {
            crate::canister::Plan::LinkPublished { version } => {
                log(&format!(
                    "canister {version} is published at this kernel level: linking it, \
no phase A. This build stays CMVP validated."
                ));
                (vec!["equivalent-b"], version)
            }
            crate::canister::Plan::LinkLocalEquivalent { version, path } => {
                log(&format!(
                    "an equivalent canister for {version} is already built at {path}: \
linking it, no phase A. Still NOT CMVP validated - it is locally built, not published."
                ));
                local_planned = true;
                (vec!["equivalent-b"], version)
            }
            crate::canister::Plan::BuildThenLink { version } => {
                log(&format!(
                    "no canister published for {version}: phase A builds one, phase B \
relinks both flavours against it. NOT CMVP validated."
                ));
                (vec!["equivalent-a", "equivalent-b"], version)
            }
            crate::canister::Plan::Nothing { reason } => {
                return Err(format!("no canister applies here: {reason}"));
            }
            crate::canister::Plan::Refuse { reason } => {
                return Err(format!(
                    "refusing to choose a canister plan: {reason}. Building one locally \
and failing to look are different things, and only the first is worth hours."
                ));
            }
        }
    } else {
        (vec![req.canister.as_str()], String::new())
    };

    if req.compose_only && phases.contains(&"equivalent-a") {
        return Err(format!(
            "--compose-only needs phase-B kernels linked against an existing canister, \
and none is built for {nevr}: phase A has to build it first. Run without --compose-only."
        ));
    }

    // a phase B planned on a canister in the stage falls back to phase A
    // once, when the purge removed that canister
    let from_stage = req.canister == "equivalent" && phases == vec!["equivalent-b"] && local_planned;
    let mut queue: std::collections::VecDeque<&str> = phases.iter().copied().collect();
    let mut fell_back = false;
    while let Some(phase) = queue.pop_front() {
        let phase = &phase;
        if phases.len() > 1 || fell_back {
            log(&format!("--- {phase} ---"));
        }

        // Every mode builds through the cascade (buildexec), built in: the
        // injections, the purge against the patched specs (kernel slot, the
        // canister vault, the package-manager and shadowing RPMs, rebuilt
        // content), the runtime-dependency pre-build and make, with make's
        // output stamped into the build log. No external build script.
        let mut spec = crate::buildmode::spec_for(
            &cfg.build_root.to_string_lossy(),
            &cfg.build_common,
            &cfg.release,
            &dest.to_string_lossy(),
            img,
            phase,
            (!nevr.is_empty()).then(|| nevr.clone()),
            &req.poi,
            &cfg.variant_patches.to_string_lossy(),
            cfg.subrelease,
            kb,
        )?;
        spec.poi_image = Some(composer.tag.clone());
        spec.remote = Some(cfg.photon_remote.clone());
        spec.canister_flavour = cfg.canister_flavour.clone();
        spec.compose_only = req.compose_only;
        spec.make_log = Some(build_log.clone());
        spec.seed_from = cfg.baseline.clone().or_else(|| cfg.systemd.as_ref().map(|s| s.gate_stage.clone()));
        spec.release_follows_rewrites = cfg.systemd.is_some();
        spec.port_base = cfg.systemd.as_ref().map(|s| format!("origin/{}", s.base_release));
        if !req.hyperv.is_empty() {
            crate::buildmode::add_hyperv(&mut spec, std::env::consts::ARCH, &req.hyperv)?;
        }
        spec.canister_from_stage = from_stage && !fell_back && *phase == "equivalent-b";
        match crate::buildexec::execute(&spec, false, &mut |l| log(l)) {
            Err(e) if spec.canister_from_stage && e.contains(crate::buildexec::LOCAL_CANISTER_GONE) => {
                log(&format!("{e}"));
                log("running phase A, then phase B again");
                fell_back = true;
                queue.push_front("equivalent-b");
                queue.push_front("equivalent-a");
            }
            r => {
                r?;
            }
        }
    }

    // Prove which image build.py was pointed at, not what was asked for.
    let common_cfg = cfg.build_root.join(&cfg.build_common).join("build-config.json");
    let used = fs::read_to_string(&common_cfg)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["photon-build-param"]["poi-image"].as_str().map(str::to_string));
    if used.as_deref() != Some(composer.tag.as_str()) {
        return Err(format!(
            "the build composed its media with poi-image {}, not the variant's composer {}: \
             the ISO is not evidence for this variant",
            used.as_deref().unwrap_or("(unset)"),
            composer.tag
        ));
    }
    log(&format!("media composed by {} (poi-image read back from {})", composer.tag, common_cfg.display()));

    // The NEWEST ISO, not `find -newer $BUILD_LOG`. The build log is still
    // being appended to when the ISO lands, so its mtime is later than the
    // artefact's and `-newer` matches nothing; the bash then fell back to
    // `head -1`, which can pick a stale ISO left in the same cache directory
    // by an earlier build. mtime order answers the question that was meant.
    let produced = find_files(&dest, "", ".iso")
        .into_iter()
        .filter(|p| p.file_name().map(|n| n != "photon.iso").unwrap_or(false))
        .max_by_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
        .ok_or_else(|| {
            format!(
                "build reported success but produced no ISO in {}",
                dest.display()
            )
        })?;
    if produced != iso {
        let _ = fs::remove_file(&iso);
        let name = produced.file_name().unwrap_or_default();
        std::os::unix::fs::symlink(name, &iso).map_err(|e| format!("{}: {e}", iso.display()))?;
    }

    // --- assert what actually shipped ------------------------------------
    let on_media = crate::media::installer_on_media(&produced).unwrap_or_else(|_| "ABSENT".into());
    log(&format!("installer on the produced media: {on_media}"));
    let _ = fs::write(dest.join("poi-nevr.txt"), format!("{on_media}\n"));
    if let Ok(h) = sha256::file(&produced) {
        let _ = fs::write(dest.join("photon.iso.sha256"), format!("{h}\n"));
    }
    // The ISO store, as the cascade does it (buildexec::write_sidecars): this
    // path left every prebuilt ISO in the cache.
    if let Some(store) = crate::safepath::env_path("MC_ISO_STORE")? {
        match crate::buildexec::store_iso(&produced, Path::new(&store)) {
            Ok(target) => log(&format!("stored in {}, linked as {}", target.display(), produced.display())),
            Err(e) => log(&format!("[warn] MC_ISO_STORE: {e}; the ISO stays in the cache")),
        }
    }
    fs::write(dest.join(INPUTS_FILE), &inputs)
        .map_err(|e| format!("{}: {e}", dest.join(INPUTS_FILE).display()))?;
    log(&format!("cached: {}", iso.display()));
    Ok(iso)
}

/// The one branch in a variant that sets the photon-os-installer version.
///
/// Matched by shape, and defined ONCE. There used to be two copies of an
/// allowlist of literal branch names - one here in `mirrors`, one in the test
/// that asserts exactly one installer branch per variant. Renaming the latest
/// variant's branch to fix/poi-2.9-fips-sshd-algorithms broke both, and the
/// mirrors copy would have failed at runtime with "variant latest has no
/// installer branch" rather than in the test suite.
///
/// Every installer branch is `fix/poi-*` or `upstream/photon-os-installer-*`,
/// and nothing else in either variant contains "poi".
pub use crate::variants::installer_branch;

/// Read Version/Release out of a patch's hunks of `spec` (the kernel
/// directory's linux.spec, e.g. `SPECS/92/linux/linux.spec`).
///
/// Context lines count: a patch that bumps Release but leaves Version alone
/// still tells us the Version, on a ' ' line.
fn scan_linux_spec_hunks(text: &str, spec: &str, version: &mut Option<String>, release: &mut Option<String>) {
    let mut in_linux_spec = false;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("+++ b/") {
            in_linux_spec = path.trim_end() == spec;
            continue;
        }
        if !in_linux_spec {
            continue;
        }
        let body = match line.chars().next() {
            Some('+') | Some(' ') => &line[1..],
            _ => continue,
        };
        if let Some(v) = body.strip_prefix("Version:") {
            version.get_or_insert(v.trim().to_string());
        } else if let Some(r) = body.strip_prefix("Release:") {
            release.get_or_insert(r.trim().to_string());
        }
    }
}

/// Does this RPM have to go before phase B runs?
///
/// Anchored to the kernel NEVR, not to the "linux" prefix. A bare prefix also
/// matches linux-api-headers, linux-firmware and linux-tools, which are
/// separate packages at their own versions - deleting them forces a needless
/// rebuild and, for linux-firmware, a large one. Matching "-<nevr>." keeps
/// every flavour and subpackage of the kernel under test (linux, linux-esx,
/// linux-devel, linux-esx-devel...) and nothing else, because only the kernel
/// carries that NEVR.
///
/// The canister is the one thing at that NEVR that must survive: it is what
/// phase B links against.
pub fn purged_before_phase_b(name: &str, nevr: &str) -> bool {
    !crate::canister::is_canister_family(name) && name.contains(&format!("-{nevr}."))
}

/// The per-flavour NEVRs the kernel specs declare, as `(prefix, "-ver-rel.")`.
///
/// `purged_before_phase_b` is anchored to the CANISTER's NEVR, and the two
/// kernel flavours do not share it: the embedded canister-equivalent patch
/// bumps `linux` 3 -> 4 and `linux-esx` 2 -> 3, so a stage holding
/// linux-esx-6.12.107-3 survives a purge keyed on 6.12.107-4 untouched.
/// build.py then sees that NEVR already built, skips it, and the ISO boots an
/// esx kernel that never linked the canister - on the flavour the matrix
/// actually boots.
///
/// Read from the specs rather than assumed, because the Releases move with
/// every rebase and a hardcoded pair is wrong the moment one does.
/// `kernel_specs` are the kernel spec directories of the tree
/// (`kernel_dirs`), `sub` the subrelease the build reads them as.
pub fn kernel_flavour_nevrs(kernel_specs: &crate::specresolve::KernelDirs, sub: Option<u32>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    // every directory a flavour builds from: from 5.0 subrelease 93 on linux
    // builds twice (7.3 and 6.12), and a stale RPM of either is stale
    for (flavour, dir) in &kernel_specs.building {
        let flavour = flavour.as_str();
        let read = crate::specresolve::dir_reader(dir);
        let Some(text) = crate::specresolve::resolve(&read, &format!("{flavour}.spec"), sub) else {
            continue;
        };
        let field = |k: &str| -> Option<String> {
            text.lines()
                .find(|l| l.starts_with(k))
                .and_then(|l| l.split_whitespace().nth(1))
                // "4%{?acvp_build:.acvp}%{?kat_build:.kat}%{?dist}" -> "4"
                .map(|v| v.split('%').next().unwrap_or("").to_string())
        };
        let (Some(ver), Some(rel)) = (field("Version:"), field("Release:")) else {
            continue;
        };
        // An unexpanded macro means the spec cannot be read without rpm. Do not
        // guess, and above all do not delete on a guess.
        if ver.is_empty() || rel.is_empty() || !rel.chars().all(|x| x.is_ascii_digit()) {
            continue;
        }
        out.push((format!("{flavour}-"), format!("-{ver}-{rel}.")));
    }
    out
}

/// Does this RPM belong to `prefix` at exactly `frag`, and is it not the
/// canister?
///
/// `linux-` is a prefix of `linux-esx-`, so the flavour test alone would let
/// `linux` purge the esx tree. The NEVR fragment separates them in practice -
/// the two flavours are at different Releases - but relying on that would make
/// the rule correct only by coincidence, so exclude esx from linux explicitly.
pub fn stale_flavour_rpm(name: &str, prefix: &str, frag: &str) -> bool {
    if crate::canister::is_canister_family(name) {
        return false;
    }
    if prefix == "linux-" && name.starts_with("linux-esx-") {
        return false;
    }
    name.starts_with(prefix) && name.contains(frag)
}

/// The ONE rule for what phase B must not inherit from phase A.
///
/// Both build paths call this. They used to carry the rule separately and
/// immediately drifted: the cascade grew the per-flavour half on 2026-09-03
/// (364a6f4) after a dry run found phase A's kernels with nothing scheduled to
/// remove them, and the legacy path kept the canister-NEVR-only version - so
/// `build-iso`, and every `run --allow-build`, could still ship an unrelinked
/// linux-esx. A rule that decides what to DELETE is the last place to keep two
/// copies of.
pub fn doomed_before_phase_b(name: &str, nevr: &str, flavours: &[(String, String)]) -> bool {
    purged_before_phase_b(name, nevr)
        || flavours
            .iter()
            .any(|(prefix, frag)| stale_flavour_rpm(name, prefix, frag))
}

/// Recursive variant, for `stage/RPMS`.
///
/// rpmbuild files its output under an arch subdirectory - `x86_64/`, `noarch/` -
/// so a single `read_dir` of `stage/RPMS` matches nothing at all. The purge
/// above was therefore a silent no-op for its whole life, and on 2026-09-01 it
/// let a 2.9-3 installer land on an ISO built for the 2.8 variant: exactly the
/// "verdict for code nobody is shipping" its own comment warns about. Walk the
/// tree instead. `find_files` stays flat because its other caller looks for the
/// ISO in one directory and must not reach into the build scratch dirs below it.
/// The NEVR `linux` will build to once the variant patch is applied.
///
/// It has to be known BEFORE phase A runs, because phase A stamps it into the
/// canister, and the variant patch is what sets Release - so reading the
/// pristine tree would give the wrong answer whenever a PR bumps the kernel.
/// Prefer the patch, fall back to the tree when the patch does not touch
/// linux.spec.
pub fn kernel_nevr(cfg: &Config, patch: &Path) -> Result<String, String> {
    kernel_nevr_layered(cfg, patch, false)
}

/// The kernel NEVR an `equivalent` build actually produces.
///
/// The embedded canister patch bumps Release on top of the variant patch, so
/// reading the variant patch alone answers for a DIFFERENT kernel than the one
/// that will be compiled. Getting this wrong is not cosmetic: the planner would
/// compare the wrong version against the published list, and phase A would
/// build a canister stamped for a kernel that never gets built - which the
/// guest-side assertion would then correctly fail.
///
/// The `linux` read is the one the canister is built from
/// (`specresolve::canister_kernel_dir`): from 5.0 subrelease 93 on the 6.12
/// spec in SPECS/92/linux, whose canister linux-esx links, not the 7.3.9 one
/// in SPECS/93/linux, which links none.
pub fn equivalent_kernel_nevr(cfg: &Config, patch: &Path) -> Result<String, String> {
    kernel_nevr_layered(cfg, patch, true)
}

fn kernel_nevr_layered(cfg: &Config, patch: &Path, with_embedded: bool) -> Result<String, String> {
    let sub = cfg.build_subrelease();
    let dist = crate::specresolve::tree_dist_tag(&cfg.photon_tree)
        .ok_or_else(|| format!("{}/build-config.json has no photon-dist-tag", cfg.photon_tree.display()))?;
    // Under git, apply the patches to a temporary index and read the spec as
    // the build's subrelease sees it. That follows the kernel into included
    // files - SPECS/linux/linux.spec keeps Release in linux-6.12.inc - and takes
    // the right side of photon_subrelease conditionals, neither of which a scan
    // of diff hunks can do: the hunks carry both kernels' Version lines.
    if cfg.photon_tree.join(".git").exists() {
        return kernel_nevr_from_index(cfg, patch, with_embedded, sub, &dist);
    }
    // an equivalent build is about the kernel its canister is built from,
    // which from 5.0 subrelease 93 on is not the highest linux (`canister_kernel_dir`)
    let kdir = if with_embedded && cfg.canister_flavour == "linux" {
        // Without git the tree is read as it is, which before a build is the
        // pristine release: the variant patch that gives the generic kernel
        // its canister is not applied yet (r13, gate job 175). The generic
        // canister kernel is the highest linux in either case; whether it can
        // build a canister is decided where the patched tree can be read
        // (the git index above) or by phase A itself.
        crate::specresolve::canister_kernel_dir_for(&cfg.photon_tree, sub, "linux")
            .or_else(|_| crate::specresolve::kernel_dir(&cfg.photon_tree, sub))?
    } else if with_embedded {
        crate::specresolve::canister_kernel_dir_for(&cfg.photon_tree, sub, &cfg.canister_flavour)?
    } else {
        crate::specresolve::kernel_dir(&cfg.photon_tree, sub)?
    };
    let kspec = format!("{kdir}/linux.spec");

    let mut version: Option<String> = None;
    let mut release: Option<String> = None;

    // The embedded patch is read FIRST, because it is applied last and
    // therefore wins: `get_or_insert` below keeps the first value seen.
    if with_embedded {
        scan_linux_spec_hunks(
            crate::buildmode::Embedded::CanisterEquivalent.patch(),
            &kspec,
            &mut version,
            &mut release,
        );
    }

    if let Ok(text) = fs::read_to_string(patch) {
        scan_linux_spec_hunks(&text, &kspec, &mut version, &mut release);
    }

    if version.is_none() || release.is_none() {
        let dir = cfg.photon_tree.join(&kdir);
        let text = crate::specresolve::resolve(&crate::specresolve::dir_reader(&dir), "linux.spec", sub)
        .ok_or_else(|| format!("{}: cannot read", dir.join("linux.spec").display()))?;
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("Version:") {
                version.get_or_insert(v.trim().to_string());
            } else if let Some(r) = line.strip_prefix("Release:") {
                release.get_or_insert(r.trim().to_string());
            }
        }
    }

    let v = version.ok_or("no Version: for linux")?;
    let r = release.ok_or("no Release: for linux")?;
    // Release carries rpm conditionals and the dist tag: 13%{?acvp_build:.acvp}%{?dist}
    let r = r.split('%').next().unwrap_or(&r).trim().to_string();
    Ok(format!("{v}-{r}{dist}"))
}

/// The kernel NEVR from `origin/<release>` with `patch` (and, for an
/// equivalent build, the embedded canister patch) applied to a throwaway index.
fn kernel_nevr_from_index(
    cfg: &Config,
    patch: &Path,
    with_embedded: bool,
    sub: Option<u32>,
    dist: &str,
) -> Result<String, String> {
    let scratch = crate::safepath::private_tmp("shk-nevr-index")?;
    let index = scratch.join("index");
    let embedded = scratch.join("embedded.patch");
    let run = |args: &[&str]| -> Result<(), String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(&cfg.photon_tree)
            .env("GIT_INDEX_FILE", &index)
            .args(args)
            .output()
            .map_err(|e| format!("git: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    };
    let result = (|| {
        run(&["read-tree", &format!("origin/{}", cfg.release)])?;
        if patch.is_file() && !is_empty_patch(patch) {
            run(&["apply", "--cached", &patch.to_string_lossy()])?;
        }
        if with_embedded {
            // the index holds the variant's files: align the patch's changelog dates to them
            let in_index = |f: &str| -> Option<String> {
                let o = Command::new("git")
                    .arg("-C")
                    .arg(&cfg.photon_tree)
                    .env("GIT_INDEX_FILE", &index)
                    .args(["show", &format!(":{f}")])
                    .output()
                    .ok()?;
                o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
            };
            fs::write(
                &embedded,
                crate::caneq::align_changelog_context(crate::buildmode::Embedded::CanisterEquivalent.patch(), &in_index),
            )
            .map_err(|e| format!("{}: {e}", embedded.display()))?;
            run(&["apply", "--cached", &embedded.to_string_lossy()])?;
        }
        // the kernel directory of the PATCHED index: a variant may move the
        // kernel (#36 builds subrelease 90 from SPECS/92/linux); an equivalent
        // build's is the canister kernel's (6.12 from subrelease 93 on)
        let kdir = if with_embedded {
            crate::specresolve::canister_kernel_dir_in_index_for(&cfg.photon_tree, &index, sub, &cfg.canister_flavour)?
        } else {
            crate::specresolve::kernel_dir_in_index(&cfg.photon_tree, &index, sub)?
        };
        let read = crate::specresolve::git_reader(&cfg.photon_tree, "", &kdir, Some(&index));
        let text = crate::specresolve::resolve(&read, "linux.spec", sub)
            .ok_or_else(|| format!("no {kdir}/linux.spec in the patched tree"))?;
        let v = crate::specresolve::field(&text, "Version:").ok_or("no Version: for linux")?;
        let r = crate::specresolve::field(&text, "Release:").ok_or("no Release: for linux")?;
        let r = r.split('%').next().unwrap_or(&r).trim().to_string();
        Ok(format!("{v}-{r}{dist}"))
    })();
    let _ = fs::remove_dir_all(&scratch);
    result
}

pub fn find_files_rec(dir: &Path, prefix: &str, suffix: &str) -> Vec<PathBuf> {
    find_files_rec_skipping(dir, prefix, suffix, &[])
}

/// The walk behind [`find_files_rec`]: it never follows a symlinked
/// directory and never leaves the filesystem it started on, and it does not
/// enter the directories named in `skip` (relative to `dir`).
///
/// A failed package's sandbox is kept for debugging with /proc still mounted
/// inside it; a walk that followed that mount (or a /proc/<pid>/cwd link)
/// went through the whole host, /mnt/c included, and a build sat for hours in
/// uninterruptible 9p reads between two make attempts.
pub fn find_files_rec_skipping(dir: &Path, prefix: &str, suffix: &str, skip: &[&str]) -> Vec<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let mut out = Vec::new();
    let Ok(root) = fs::symlink_metadata(dir) else {
        return out;
    };
    let dev = root.dev();
    let skip: Vec<PathBuf> = skip.iter().map(|s| dir.join(s)).collect();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                let same_fs = fs::symlink_metadata(&p).map(|m| m.dev() == dev).unwrap_or(false);
                if same_fs && !skip.iter().any(|s| s == &p) {
                    stack.push(p);
                }
                continue;
            }
            // Regular files, and symlinks to regular files; never a
            // symlinked directory.
            if !(ft.is_file() || (ft.is_symlink() && p.is_file())) {
                continue;
            }
            if p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with(prefix) && n.ends_with(suffix))
                .unwrap_or(false)
            {
                out.push(p);
            }
        }
    }
    out
}

fn find_files(dir: &Path, prefix: &str, suffix: &str) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.starts_with(prefix) && n.ends_with(suffix))
                        .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// How many files a patch touches - the same `grep -c '^+++ '` the bash
/// printed, and the number `doctor` compares between two copies of the
/// downstream patch.
pub fn patched_files(patch: &Path) -> usize {
    fs::read_to_string(patch)
        .map(|t| t.lines().filter(|l| l.starts_with("+++ ")).count())
        .unwrap_or(0)
}

/// `git -C <dir> <args>`, nothing else set: the command [`git`] runs.
fn git_cmd(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir).args(args);
    c
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = git_cmd(dir, args)
        .output()
        .map_err(|e| format!("running git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

// ---- variant patches -----------------------------------------------------

// The variants and their branches are data: config/variants.conf, read by
// crate::variants (SHARUKHAN_VARIANTS).
use crate::variants::Variant;

/// Build one patch per installer variant, from the PR branches, WITHOUT
/// merging any of them.
///
/// The whole point of the harness is to test PRs before they land, so a
/// variant that required a merge first would be untestable by definition.
/// Each variant is assembled by cherry-picking the PR branches onto a pristine
/// 5.0 in a throwaway clone and diffing the result.
pub fn make_variant_patches(cfg: &Config, log: &mut dyn FnMut(&str)) -> Result<(), String> {
    let clone = cfg.work.join("photon-variants");
    fs::create_dir_all(&cfg.work).map_err(|e| format!("{}: {e}", cfg.work.display()))?;
    fs::create_dir_all(&cfg.variant_patches)
        .map_err(|e| format!("{}: {e}", cfg.variant_patches.display()))?;
    if !clone.join(".git").is_dir() {
        log(&format!(
            "cloning {} (blobless) -> {}",
            cfg.photon_remote,
            clone.display()
        ));
        let ok = Command::new("git")
            .args(["clone", "--quiet", "--filter=blob:none", "--no-checkout"])
            .arg(&cfg.photon_remote)
            .arg(&clone)
            .status()
            .map_err(|e| format!("running git clone: {e}"))?;
        if !ok.success() {
            return Err("clone failed".into());
        }
    }

    let vs = crate::variants::load_file(&cfg.variants_file)?;
    assemble_variant_patches(cfg, &clone, &vs, true, log)
}

/// The assembly behind [`make_variant_patches`], for a given set of variants.
/// `with_common`: build `common-fixes.patch` from the `[common]` branches and
/// check the variants with that tree; without it the patch is written empty
/// and the variants are checked with pristine `common` (the baseline).
pub fn assemble_variant_patches(
    cfg: &Config,
    clone: &Path,
    vs: &crate::variants::Variants,
    with_common: bool,
    log: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let clone = clone.to_path_buf();
    let mut branches: Vec<&str> = vec![cfg.release.as_str()];
    for b in vs.all_variant_branches() {
        if !branches.contains(&b) {
            branches.push(b);
        }
    }
    // One ref per fetch, not all of them in one request. A single fetch naming
    // eight refs started failing against GitHub with
    //     error: RPC failed; HTTP 400 ... fatal: expected flush after ref listing
    // while the same refs fetched individually succeed. Fetching one at a time
    // also localises the failure: the error names the ref that could not be
    // fetched instead of the whole list.
    for b in &branches {
        git(&clone, &["fetch", "-q", "origin", b]).map_err(|e| format!("fetching {b}: {e}"))?;
    }

    let mut failed = Vec::new();
    // The common tree first: the variants are checked with ITS package builder
    // and spec checker, the ones a build runs once common-fixes is applied.
    let common = if with_common {
        log("common tree");
        if let Err(e) = build_common_patch(cfg, &clone, &vs.common, log) {
            log(&format!("  common: {e}"));
            failed.push("common");
        }
        common_check_tree(cfg, &clone, false)?
    } else {
        let out = cfg.variant_patches.join("common-fixes.patch");
        fs::write(&out, "").map_err(|e| format!("{}: {e}", out.display()))?;
        log("  common: empty (pristine common)");
        git(&clone, &["fetch", "-q", "origin", cfg.build_common.as_str()])
            .map_err(|e| format!("fetching {}: {e}", cfg.build_common))?;
        common_check_tree(cfg, &clone, true)?
    };
    log(&format!("  variants are checked with the package builder of {}", common.display()));
    for v in &vs.variants {
        log(&format!("variant poi-{}", v.name));
        match build_variant(cfg, &clone, v, &common, log) {
            Ok(()) => {}
            Err(e) => {
                log(&format!("  poi-{}: {e}", v.name));
                failed.push(v.name.as_str());
            }
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "variant(s) {} could not be built",
            failed.join(", ")
        ))
    }
}


/// The same assembly as a variant patch, against the `common` branch line.
///
/// Deliberately NOT limited by pathspec the way the variant diff is limited to
/// `SPECS/`: on this branch line every path is build tooling, and a filter here
/// would silently drop a fix that lands outside `support/`.
/// The branches are the `[common]` section of the variants file: changes that
/// live on the `common` branch line (the package builder, the spec checker),
/// which the SPECS-only variant patches can never carry.
fn build_common_patch(cfg: &Config, clone: &Path, branches: &[String], log: &mut dyn FnMut(&str)) -> Result<(), String> {
    let out = cfg.variant_patches.join("common-fixes.patch");
    let common = cfg.build_common.as_str();
    git(clone, &["fetch", "-q", "origin", common])
        .map_err(|e| format!("fetching {common}: {e}"))?;
    for b in branches {
        git(clone, &["fetch", "-q", "origin", b]).map_err(|e| format!("fetching {b}: {e}"))?;
    }

    let branch = "variant-common";
    let origin_common = format!("origin/{common}");
    git(clone, &["checkout", "-q", "-B", branch, &origin_common])?;
    for b in branches {
        let range = format!("{origin_common}..origin/{b}");
        if git(clone, &["cherry-pick", "-x", &range]).is_err() {
            let _ = git(clone, &["cherry-pick", "--abort"]);
            return Err(format!("CONFLICT applying {b}"));
        }
    }
    let diff = git(clone, &["diff", &origin_common, branch])?;
    if diff.trim().is_empty() {
        return Err(format!("produced an EMPTY patch - the branches add nothing to {origin_common}"));
    }
    fs::write(&out, &diff).map_err(|e| format!("{}: {e}", out.display()))?;
    log(&format!(
        "  common: {} files, {} lines",
        patched_files(&out),
        diff.lines().count()
    ));

    let tmp = cfg.work.join("apply-check-common");
    let _ = fs::remove_dir_all(&tmp);
    let _ = git(clone, &["worktree", "prune"]);
    git(
        clone,
        &[
            "worktree",
            "add",
            "--detach",
            "-q",
            &tmp.to_string_lossy(),
            &origin_common,
        ],
    )?;
    let applies = git(&tmp, &["apply", "--check", &out.to_string_lossy()]).is_ok();
    let _ = git(
        clone,
        &["worktree", "remove", "--force", &tmp.to_string_lossy()],
    );
    if applies {
        log(&format!("  common: applies to pristine {common}"));
        Ok(())
    } else {
        Err(format!("DOES NOT APPLY to pristine {common}"))
    }
}

/// Variant patches for a kernel profile's release branch.
///
/// Same variants, same PR branches, but assembled on the profile's branch
/// (`experimental/linux-<release>`) instead of 5.0, into the kernel build's own
/// patch directory. Two differences, both logged:
///
/// * a PR branch that touches `SPECS/linux` is left out - the profile owns
///   the kernel, and a 5.0 kernel-spec change cannot apply to it;
/// * a commit that conflicts is skipped only when the kernel branch already
///   carries it: a commit with the same subject whose non-spec files are
///   identical (the experimental branches take PR fixes early, at other
///   Release numbers). Any other conflict fails the variant.
pub fn make_kernel_variant_patches(
    cfg: &Config,
    kernel: &str,
    log: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let kb = crate::kbuild::load(kernel)?;
    log(&format!("kernel profile {kernel}: {}", kb.profile_source));
    let kc = crate::kbuild::effective_cfg(cfg, &kb);
    make_profile_variant_patches(
        cfg,
        &kc,
        &kb.branch,
        &is_kernel_path,
        "kernel file(s) (SPECS/linux or SPECS/<n>/linux), which the profile owns",
        log,
    )
}

/// `variant-patches --systemd <release>`: the variants on the port branch,
/// every PR that changes SPECS/systemd left out and named.
pub fn make_systemd_variant_patches(cfg: &Config, release: &str, log: &mut dyn FnMut(&str)) -> Result<(), String> {
    let (sc, p, source) = crate::sdver::context(cfg, release, None)?;
    log(&format!("systemd profile {}: {source}", p.systemd));
    make_profile_variant_patches(
        cfg,
        &sc,
        &p.branch,
        &is_systemd_path,
        "systemd file(s) (SPECS/systemd), which the port owns",
        log,
    )
}

/// The variant patches of a profile build (`--kernel`, `--systemd`): every
/// variant built on the profile's branch, a PR that changes a path `owns`
/// claims left out and named (`owned` says what those paths are).
pub fn make_profile_variant_patches(
    cfg: &Config,
    kc: &Config,
    pbranch: &str,
    owns: &dyn Fn(&str) -> bool,
    owned: &str,
    log: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let clone = cfg.work.join("photon-variants");
    fs::create_dir_all(&kc.variant_patches)
        .map_err(|e| format!("{}: {e}", kc.variant_patches.display()))?;
    if !clone.join(".git").is_dir() {
        return Err(format!(
            "{} is missing - run `sharukhan variant-patches` once first",
            clone.display()
        ));
    }
    let vs = crate::variants::load_file(&cfg.variants_file)?;
    let mut branches: Vec<&str> = vec![kc.release.as_str(), kc.build_common.as_str(), pbranch];
    for b in vs.all_variant_branches() {
        if !branches.contains(&b) {
            branches.push(b);
        }
    }
    for b in &branches {
        git(&clone, &["fetch", "-q", "origin", &format!("+{b}:refs/remotes/origin/{b}")])
            .map_err(|e| format!("fetching {b}: {e}"))?;
    }
    let mut failed = Vec::new();
    for v in &vs.variants {
        log(&format!("variant poi-{} on {pbranch}", v.name));
        if let Err(e) = build_kernel_variant(kc, &clone, v, pbranch, owns, owned, log) {
            log(&format!("  poi-{}: {e}", v.name));
            failed.push(v.name.as_str());
        }
    }
    log("common tree");
    if let Err(e) = build_common_patch(kc, &clone, &vs.common, log) {
        log(&format!("  common: {e}"));
        failed.push("common");
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("variant(s) {} could not be built", failed.join(", ")))
    }
}

/// A path of the systemd spec the mainline builds: SPECS/systemd/...
pub fn is_systemd_path(f: &str) -> bool {
    f.starts_with("SPECS/systemd/")
}

/// A path in a kernel spec directory: SPECS/linux/... or SPECS/<n>/linux/...
fn is_kernel_path(f: &str) -> bool {
    let rest = f.strip_prefix("SPECS/").unwrap_or("");
    rest.starts_with("linux/")
        || rest.split_once('/').is_some_and(|(n, r)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) && r.starts_with("linux/"))
}

/// Does `kbranch` already carry commit `h`? Same subject, and every file `h`
/// changes other than a spec is identical on the kernel branch.
fn already_on_kernel_branch(clone: &Path, h: &str, kbranch: &str, release: &str) -> Result<Option<String>, String> {
    let subject = git(clone, &["log", "-1", "--format=%s", h])?.trim().to_string();
    let base = git(clone, &["merge-base", &format!("origin/{release}"), &format!("origin/{kbranch}")])?;
    let own = git(
        clone,
        &["log", "--format=%H %s", &format!("{}..origin/{kbranch}", base.trim())],
    )?;
    let Some(k) = own
        .lines()
        .find(|l| l.split_once(' ').map(|(_, s)| s == subject).unwrap_or(false))
        .map(|l| l[..40.min(l.len())].to_string())
    else {
        return Ok(None);
    };
    for f in git(clone, &["diff-tree", "--no-commit-id", "--name-only", "-r", h])?.lines() {
        if f.ends_with(".spec") {
            continue;
        }
        let theirs = git(clone, &["rev-parse", &format!("{h}:{f}")]).ok();
        let ours = git(clone, &["rev-parse", &format!("origin/{kbranch}:{f}")]).ok();
        if theirs != ours {
            return Ok(None);
        }
    }
    Ok(Some(format!("{} ({subject})", &k[..12.min(k.len())])))
}

fn build_kernel_variant(
    kc: &Config,
    clone: &Path,
    v: &Variant,
    kbranch: &str,
    owns: &dyn Fn(&str) -> bool,
    owned: &str,
    log: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let branch = format!("variant-{}-{}", v.name, kbranch.replace('/', "-"));
    git(clone, &["checkout", "-q", "-f", "-B", &branch, &format!("origin/{kbranch}")])?;
    let rel = kc.release.as_str();
    for b in &v.branches {
        let touched = git(
            clone,
            &["diff", "--name-only", &format!("origin/{rel}...origin/{b}")],
        )?;
        let n = touched.lines().filter(|f| owns(f)).count();
        if n > 0 {
            log(&format!("  {b}: left out - it changes {n} {owned}"));
            continue;
        }
        let commits = git(clone, &["rev-list", "--reverse", &format!("origin/{rel}..origin/{b}")])?;
        for h in commits.lines() {
            if git(clone, &["cherry-pick", "-x", "--empty=drop", h]).is_ok() {
                continue;
            }
            let _ = git(clone, &["cherry-pick", "--abort"]);
            match already_on_kernel_branch(clone, h, kbranch, &kc.release)? {
                Some(k) => log(&format!(
                    "  {b}: {} already on {kbranch} as {k}; skipped",
                    &h[..12.min(h.len())]
                )),
                None => return Err(format!("CONFLICT applying {b} ({h}) on {kbranch}")),
            }
        }
    }
    let out = kc.variant_patches.join(format!("poi-{}.patch", v.name));
    let diff = git(clone, &["diff", &format!("origin/{kbranch}"), &branch, "--", "SPECS/"])?;
    fs::write(&out, &diff).map_err(|e| format!("{}: {e}", out.display()))?;
    log(&format!(
        "  poi-{}: {} files, {} lines",
        v.name,
        patched_files(&out),
        diff.lines().count()
    ));
    let tmp = kc.work.join(format!("apply-check-{}-k", v.name));
    let _ = fs::remove_dir_all(&tmp);
    let _ = git(clone, &["worktree", "prune"]);
    git(
        clone,
        &["worktree", "add", "--detach", "-q", &tmp.to_string_lossy(), &format!("origin/{kbranch}")],
    )?;
    let applies = git(&tmp, &["apply", "--check", &out.to_string_lossy()]).is_ok();
    let _ = git(clone, &["worktree", "remove", "--force", &tmp.to_string_lossy()]);
    if applies {
        log(&format!("  poi-{}: applies to pristine {kbranch}", v.name));
        Ok(())
    } else {
        Err(format!("DOES NOT APPLY to pristine {kbranch}"))
    }
}

/// The common tree a variant is checked with: `variant-common` (origin/common
/// plus every common PR, what common-fixes.patch applies) checked out at
/// `<work>/common-check`, or origin/common when no common patch was built.
///
/// Never the build root's own common tree. That tree is shared and its state
/// is whatever the last build or cleanup left: the kernel single-source spec
/// passed the spec checker for weeks only because a previous build had left
/// common-fixes applied there, and failed the moment the tree was reset to a
/// new upstream common - the checker without the common PRs cannot read its
/// %include layout.
pub fn common_check_tree(cfg: &Config, clone: &Path, pristine: bool) -> Result<PathBuf, String> {
    common_tree_at(clone, &cfg.work.join("common-check"), pristine).map(|(t, _)| t)
}

/// `tree` checked out from `clone` at `variant-common` (origin/common plus
/// every common PR), or at origin/common when `pristine` or when no common
/// patch was ever built. Returns the tree and the ref it holds.
fn common_tree_at(clone: &Path, tree: &Path, pristine: bool) -> Result<(PathBuf, &'static str), String> {
    let rev = if !pristine && git(clone, &["rev-parse", "--verify", "-q", "refs/heads/variant-common"]).is_ok() {
        "refs/heads/variant-common"
    } else {
        "refs/remotes/origin/common"
    };
    let _ = git(clone, &["worktree", "remove", "--force", &tree.to_string_lossy()]);
    let _ = git(clone, &["worktree", "prune"]);
    git(clone, &["worktree", "add", "--detach", "-q", &tree.to_string_lossy(), rev])
        .map_err(|e| format!("checking out {rev} for the spec checks: {e}"))?;
    Ok((tree.to_path_buf(), rev))
}

/// The common tree a sync's spec checks run with: `<work>/common-verify`,
/// its own worktree at `variant-common`, the common the gate builds with.
///
/// Not `<work>/common-check`: that worktree belongs to the last build, and a
/// baseline build leaves it at pristine origin/common, whose checker cannot
/// read the kernel single-source spec's %include layout (sync run 49 failed
/// its VERIFY on #36 and #54 that way, with the same trees run 47 passed).
pub fn verify_common_tree(work: &Path) -> Result<(PathBuf, &'static str), String> {
    common_tree_at(&work.join("photon-variants"), &work.join("common-verify"), false)
}

fn build_variant(
    cfg: &Config,
    clone: &Path,
    v: &Variant,
    common: &Path,
    log: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let branch = format!("variant-{}", v.name);
    let base = format!("origin/{}", cfg.release);
    git(clone, &["checkout", "-q", "-B", &branch, &base])?;
    for b in &v.branches {
        // The RANGE, not the tip. A PR branch grows commits over time (PR#9
        // gained the selinux-relabel ordering fix on top of its original
        // commit); cherry-picking only the tip applies a change without the
        // commit it builds on, which conflicts or silently produces a PARTIAL
        // variant patch. A partial patch here nearly reintroduced a resolved
        // release-number collision.
        let range = format!("{base}..origin/{b}");
        if git(clone, &["cherry-pick", "-x", &range]).is_err() {
            let _ = git(clone, &["cherry-pick", "--abort"]);
            return Err(format!("CONFLICT applying {b}"));
        }
    }
    let out = cfg.variant_patches.join(format!("poi-{}.patch", v.name));
    let diff = git(clone, &["diff", &base, &branch, "--", "SPECS/"])?;
    fs::write(&out, &diff).map_err(|e| format!("{}: {e}", out.display()))?;
    log(&format!(
        "  poi-{}: {} files, {} lines",
        v.name,
        patched_files(&out),
        diff.lines().count()
    ));

    // Prove it applies to a pristine tree before anything relies on it. A
    // detached worktree is the cheapest pristine 5.0 there is, and keeps this
    // to git rather than adding tar and patch(1) to the tool surface.
    let tmp = cfg.work.join(format!("apply-check-{}", v.name));
    let _ = fs::remove_dir_all(&tmp);
    let _ = git(clone, &["worktree", "prune"]);
    git(
        clone,
        &[
            "worktree",
            "add",
            "--detach",
            "-q",
            &tmp.to_string_lossy(),
            &base,
        ],
    )?;
    let applies = git(&tmp, &["apply", "--check", &out.to_string_lossy()]).is_ok();
    let _ = git(
        clone,
        &["worktree", "remove", "--force", &tmp.to_string_lossy()],
    );
    if !applies {
        return Err(format!("DOES NOT APPLY to pristine {}", cfg.release));
    }
    log(&format!(
        "  poi-{}: applies to pristine {}",
        v.name, cfg.release
    ));

    // The package builder must be able to parse the variant's tree: gate 49
    // lost every ISO to a branch adding `Requires: /usr/bin/tar`, which rpm
    // accepts and the builder's SpecData cannot resolve. The clone's working
    // tree is the variant now; parse it with the builder's own code.
    let inputs = crate::specdata::Inputs::from_trees(common, clone.join("build-config.json"));
    // ... and the spec checker must accept every spec the variant changes,
    // as build.py's check_spec_files demands before each build (gate 50 lost
    // its ISOs to a license key the checker does not know).
    let changed: Vec<PathBuf> = git(
        clone,
        &["diff", "--name-only", &base, &branch, "--", "SPECS/"],
    )?
    .lines()
    .filter(|l| l.ends_with(".spec"))
    .map(|l| clone.join(l))
    .collect();
    match crate::specdata::check(
        &inputs,
        &clone.join("SPECS"),
        &changed,
        &cfg.work.join(format!("specdata-{}", v.name)),
    ) {
        Ok((n, warnings)) => {
            log(&format!(
                "  poi-{}: the package builder parses all {n} specs and resolves every requirement; the spec checker accepts the {} changed spec(s){}",
                v.name,
                changed.len(),
                if warnings.is_empty() { String::new() } else { format!(", with {} advisory warning(s) a build does not stop for:", warnings.len()) }
            ));
            for w in &warnings {
                log(&format!("    {w}"));
            }
            Ok(())
        }
        Err(e) => Err(format!("the package builder refuses the variant's specs: {e}")),
    }
}

#[cfg(test)]
mod sd_tests {
    use super::*;

    #[test]
    fn a_systemd_request_names_its_cache_slot_and_flags() {
        let r = IsoRequest { iso_type: "full".into(), poi: "latest".into(), canister: "prebuilt".into(), kernel: None, systemd: Some("262.2".into()), compose_only: false, hyperv: Vec::new(), subrelease: None, release: None, flavour: None };
        assert_eq!(r.key(), "full-poilatest-prebuilt-s262.2");
        assert_eq!(r.flags(), "--iso-type full --poi latest --canister prebuilt --systemd 262.2");
    }

    #[test]
    fn the_port_owns_the_mainline_systemd_spec_only() {
        assert!(is_systemd_path("SPECS/systemd/systemd.spec"));
        assert!(is_systemd_path("SPECS/systemd/0006-x.patch"));
        assert!(!is_systemd_path("SPECS/90/systemd/systemd.spec"), "subrelease 90 is not the port's");
        assert!(!is_systemd_path("SPECS/systemd-rpm-macros/x.spec"));
        assert!(!is_systemd_path("SPECS/systemdx/x"));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn variants_are_checked_with_the_common_prs_not_the_shared_tree() {
        let root = crate::safepath::test_base().join(format!("shk-commoncheck-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let clone = root.join("clone");
        fs::create_dir_all(&clone).unwrap();
        let g = |a: &[&str]| git(&clone, a).unwrap();
        g(&["init", "-q", "-b", "common"]);
        fs::write(clone.join("check_spec.py"), "pristine\n").unwrap();
        g(&["add", "-A"]);
        g(&["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "upstream"]);
        g(&["update-ref", "refs/remotes/origin/common", "HEAD"]);
        let mut cfg = Config::defaults();
        cfg.work = root.join("work");
        // no common patch built: the pristine upstream common
        let t = common_check_tree(&cfg, &clone, false).unwrap();
        assert_eq!(fs::read_to_string(t.join("check_spec.py")).unwrap(), "pristine\n");
        // with one: its tree, and a second call replaces the first checkout
        g(&["checkout", "-q", "-b", "variant-common"]);
        fs::write(clone.join("check_spec.py"), "with the common PRs\n").unwrap();
        g(&["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-am", "pr"]);
        let t = common_check_tree(&cfg, &clone, false).unwrap();
        assert_eq!(t, cfg.work.join("common-check"));
        assert_eq!(fs::read_to_string(t.join("check_spec.py")).unwrap(), "with the common PRs\n");
        // the baseline asks for pristine common although variant-common exists
        let t = common_check_tree(&cfg, &clone, true).unwrap();
        assert_eq!(fs::read_to_string(t.join("check_spec.py")).unwrap(), "pristine\n");
        let _ = fs::remove_dir_all(&root);
    }
    #[test]
    fn verify_tree_holds_the_common_prs_whatever_the_last_build_left() {
        let root = crate::safepath::test_base().join(format!("shk-commonverify-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let work = root.join("work");
        let clone = work.join("photon-variants");
        fs::create_dir_all(&clone).unwrap();
        let g = |a: &[&str]| assert!(Command::new("git").current_dir(&clone).args(a).status().unwrap().success());
        g(&["init", "-q", "-b", "common"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "common"]);
        g(&["update-ref", "refs/remotes/origin/common", "HEAD"]);
        g(&["checkout", "-q", "-b", "variant-common"]);
        fs::write(clone.join("check_spec.py"), "with the common PRs\n").unwrap();
        g(&["add", "check_spec.py"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "common PRs"]);
        g(&["checkout", "-q", "common"]);
        let cfg_like_pristine = common_tree_at(&clone, &work.join("common-check"), true).unwrap();
        assert!(!cfg_like_pristine.0.join("check_spec.py").exists());
        let (t, rev) = verify_common_tree(&work).unwrap();
        assert_eq!(t, work.join("common-verify"));
        assert_eq!(rev, "refs/heads/variant-common");
        assert_eq!(fs::read_to_string(t.join("check_spec.py")).unwrap(), "with the common PRs\n");
        // the pristine common-check a baseline build left stays as it is
        assert!(!work.join("common-check/check_spec.py").exists());
        let _ = fs::remove_dir_all(&root);
    }


    #[test]
    fn the_file_walk_stays_out_of_symlinked_dirs_and_skipped_ones() {
        let t = crate::safepath::test_base().join(format!("shk-walk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        fs::create_dir_all(t.join("RPMS/x86_64")).unwrap();
        fs::create_dir_all(t.join("photonroot/sb/proc")).unwrap();
        fs::write(t.join("RPMS/x86_64/a-1.rpm"), "").unwrap();
        fs::write(t.join("photonroot/sb/proc/b-1.rpm"), "").unwrap();
        // a loop back to the top and an escape to /: neither may be walked
        std::os::unix::fs::symlink(&t, t.join("RPMS/loop")).unwrap();
        std::os::unix::fs::symlink("/", t.join("RPMS/escape")).unwrap();
        std::os::unix::fs::symlink(t.join("RPMS/x86_64/a-1.rpm"), t.join("RPMS/link.rpm")).unwrap();
        let mut all = find_files_rec(&t, "", ".rpm");
        all.sort();
        assert_eq!(all, vec![t.join("RPMS/link.rpm"), t.join("RPMS/x86_64/a-1.rpm"), t.join("photonroot/sb/proc/b-1.rpm")]);
        let some = find_files_rec_skipping(&t, "", ".rpm", &["photonroot"]);
        assert!(!some.iter().any(|p| p.starts_with(t.join("photonroot"))), "{some:?}");
        let _ = fs::remove_dir_all(&t);
    }

    /// The single-source kernel spec (#36) keeps the canister pin in an
    /// included file behind a subrelease conditional; the prebuilt row's
    /// canister label depends on still finding it there.
    #[test]
    fn the_canister_pin_is_found_through_the_single_source_include() {
        let (mut c, root) = plan_cfg("pin");
        let tree = root.join("tree");
        std::fs::create_dir_all(tree.join("SPECS/linux")).unwrap();
        std::fs::write(tree.join("build-config.json"),
            r#"{"photon-build-param": {"photon-subrelease": "92"}}"#).unwrap();
        std::fs::write(tree.join("SPECS/linux/linux.spec"),
            "Name: linux\nSource991: linux-6.12.inc\nSource990: linux-6.1.inc\n\
             %if 0%{?photon_subrelease} <= 90\n%include %{SOURCE990}\n%else\n%include %{SOURCE991}\n%endif\n").unwrap();
        std::fs::write(tree.join("SPECS/linux/linux-6.12.inc"),
            "%define fips_canister_version 6.12.60-18.2.ph5\n").unwrap();
        std::fs::write(tree.join("SPECS/linux/linux-6.1.inc"),
            "%define fips_canister_version 5.0.0-6.1.75-2.ph5-secure\n").unwrap();
        c.photon_tree = tree.clone();
        assert_eq!(spec_canister_pin(&c).as_deref(), Some("6.12.60-18.2.ph5"));
        // subrelease 90 selects the 6.1 kernel's include
        std::fs::write(tree.join("build-config.json"),
            r#"{"photon-build-param": {"photon-subrelease": 90}}"#).unwrap();
        assert_eq!(spec_canister_pin(&c).as_deref(), Some("5.0.0-6.1.75-2.ph5-secure"));
        // unknown subrelease: no guess
        std::fs::remove_file(tree.join("build-config.json")).unwrap();
        assert_eq!(spec_canister_pin(&c), None);
        let _ = fs::remove_dir_all(&root);
    }

    /// From 5.0 subrelease 93 on linux 7.3 pins no canister and linux-esx
    /// 6.12 its own: the build's pin is linux-esx's, and a canister either
    /// flavour pins stays in the stage.
    #[test]
    fn the_canister_pin_is_read_per_flavour_from_subrelease_93() {
        let (mut c, root) = plan_cfg("pin93");
        c.photon_tree = crate::specresolve::test_sr93_tree("pin93", false, 93);
        c.subrelease = None;
        assert_eq!(spec_canister_pin(&c).as_deref(), Some("6.12.60-18.2.ph5"));
        c.subrelease = Some(90);
        assert_eq!(spec_canister_pin(&c), None, "the 6.1 fixture pins none");
        let stage = root.join("stage");
        let rpms = stage.join("RPMS/x86_64");
        fs::create_dir_all(&rpms).unwrap();
        for n in ["linux-fips-canister-6.12.60-18.2.ph5.x86_64.rpm", "linux-fips-canister-7.3.9-1.ph5.x86_64.rpm", "linux-fips-canister-6.12.107-11.ph5.x86_64.rpm"] {
            fs::write(rpms.join(n), "").unwrap();
        }
        let want = vec!["6.12.60-18.2.ph5".to_string(), "7.3.9-1.ph5".to_string()];
        let moved = vault_mismatched_canisters(&stage, &want);
        assert_eq!(moved, vec!["linux-fips-canister-6.12.107-11.ph5.x86_64.rpm".to_string()]);
        assert!(rpms.join("linux-fips-canister-6.12.60-18.2.ph5.x86_64.rpm").is_file());
        assert!(rpms.join("linux-fips-canister-7.3.9-1.ph5.x86_64.rpm").is_file());
        let _ = fs::remove_dir_all(&c.photon_tree);
        let _ = fs::remove_dir_all(&root);
    }

    /// The vault moves only a mismatched linux-fips-canister: that is the
    /// name an unversioned install resolves. A kernel-scoped canister
    /// (SPECS/93/linux's linux-fips-canister73) shares no name with it, so a
    /// 6.12 run at subrelease 93 leaves the 7.3 equivalent where it is.
    #[test]
    fn the_vault_leaves_a_kernel_scoped_canister_alone() {
        let stage = crate::safepath::test_base().join(format!("shk-vault73-{}", std::process::id()));
        let _ = fs::remove_dir_all(&stage);
        let rpms = stage.join("RPMS/x86_64");
        fs::create_dir_all(&rpms).unwrap();
        for f in ["linux-fips-canister-6.12.60-18.2.ph5.x86_64.rpm", "linux-fips-canister-6.12.123-7.ph5.x86_64.rpm", "linux-fips-canister73-7.3.9-2.ph5.x86_64.rpm"] {
            fs::write(rpms.join(f), "").unwrap();
        }
        let moved = vault_mismatched_canisters(&stage, &["6.12.60-18.2.ph5".to_string()]);
        assert_eq!(moved, vec!["linux-fips-canister-6.12.123-7.ph5.x86_64.rpm".to_string()]);
        assert!(rpms.join("linux-fips-canister73-7.3.9-2.ph5.x86_64.rpm").exists());
        assert!(rpms.join("linux-fips-canister-6.12.60-18.2.ph5.x86_64.rpm").exists());
        let _ = fs::remove_dir_all(&stage);
    }

    /// A generic equivalent row (r13) is its own build: the flavour reaches
    /// the key, the cache directory, the command line and the build's
    /// configuration; r11 (linux-esx) and a prebuilt generic row do not
    /// carry it.
    #[test]
    fn a_generic_equivalent_row_is_its_own_build() {
        let rows = crate::matrix::parse(include_str!("../config/permutations.tsv"), "builtin").unwrap();
        let row = |id: &str| rows.iter().find(|p| p.id == id).unwrap().clone();
        let d = crate::safepath::test_base().join(format!("shk-flav-{}", std::process::id()));
        let cfg = Config::for_test(&d);
        let (r11, r13) = (IsoRequest::for_row(&row("r11"), &cfg), IsoRequest::for_row(&row("r13"), &cfg));
        assert_eq!(r11.flavour, None);
        assert_eq!(r13.flavour.as_deref(), Some("linux"));
        assert_eq!(r11.key(), "minimal-poi2.8-equivalent-sr93");
        assert_eq!(r13.key(), "minimal-poi2.8-equivalent-sr93-linux");
        assert_ne!(r11.dir(&cfg), r13.dir(&cfg));
        assert!(r13.dir(&cfg).to_string_lossy().ends_with("-sr93-linux"), "{}", r13.dir(&cfg).display());
        assert!(r13.flags().ends_with(" --flavour linux") && !r11.flags().contains("--flavour"));
        assert_eq!(subrelease_cfg(&cfg, &r13).unwrap().canister_flavour, "linux");
        assert_eq!(subrelease_cfg(&cfg, &r11).unwrap().canister_flavour, "linux-esx");
        // only an equivalent build makes another flavour's canister
        let bad = IsoRequest { canister: "prebuilt".into(), ..r13.clone() };
        assert!(subrelease_cfg(&cfg, &bad).err().unwrap_or_default().contains("--flavour linux"));
        // nor with a kernel profile, which builds the linux-esx canister only
        let profiled = IsoRequest { kernel: Some("7.3".into()), subrelease: None, ..r13.clone() };
        assert!(subrelease_cfg(&cfg, &profiled).err().unwrap_or_default().contains("--kernel 7.3"));
        let mut generic_prebuilt = row("r12");
        generic_prebuilt.flavour = "linux".into();
        assert_eq!(IsoRequest::for_row(&generic_prebuilt, &cfg).flavour, None, "prebuilt media serve both flavours");
    }

    /// A definition that takes its value from a build macro is no pin
    /// (SPECS/93/linux: phase B's override); a literal one beside it is.
    #[test]
    fn a_macro_valued_canister_definition_is_no_pin() {
        assert_eq!(canister_pin_in("%define fips_canister_version %{fips_canister73_override}\n"), None);
        assert_eq!(
            canister_pin_in("%if 0%{?canister_equivalent}\n%define fips_canister_version %{fips_canister_override}\n%else\n%define fips_canister_version 6.12.60-18.2.ph5\n%endif\n").as_deref(),
            Some("6.12.60-18.2.ph5")
        );
    }

    /// The 2026-09-26 contamination, as `git status --porcelain` showed it.
    #[test]
    fn a_foreign_edit_in_the_common_tree_is_named() {
        let status = " M build-config.json\n \
                      M common/data/packages_installer_initrd.json\n \
                      M support/package-builder/run-in-chroot.sh\n \
                      M support/spec-checker/check_spec.py\n\
                      ?? common/data/mc_pkg_build_options.json\n";
        let mut owned: Vec<String> = HARNESS_COMMON_PATHS.iter().map(|s| s.to_string()).collect();
        owned.push("support/spec-checker/check_spec.py".into()); // from common-fixes.patch
        assert_eq!(
            foreign_edits(status, &owned, &[]),
            vec![" M common/data/packages_installer_initrd.json".to_string()]
        );
    }

    /// A fixup-only PackageBuilder.py is not foreign; with another edit it is.
    #[test]
    fn package_builder_is_foreign_unless_the_fixup_is_its_only_change() {
        let t = crate::safepath::test_base().join(format!("shk-foreign-pb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        let f = t.join(crate::buildexec::INPUTS_RECORD_FILE);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        let real = include_str!("../tests/fixtures/photon-common/PackageBuilder.py");
        fs::write(&f, real).unwrap();
        let g = |args: &[&str]| {
            let o = Command::new("git").arg("-C").arg(&t).args(args).output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        };
        g(&["init", "-q"]);
        g(&["add", "."]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "c"]);
        let status = || {
            let o = Command::new("git").arg("-C").arg(&t).args(["status", "--porcelain"]).output().unwrap();
            String::from_utf8_lossy(&o.stdout).into_owned()
        };
        let owned: Vec<String> = HARNESS_COMMON_PATHS.iter().map(|s| s.to_string()).collect();
        let crate::buildexec::InputsRecord::Fixable(fixed) = crate::buildexec::inputs_record(real) else { panic!() };
        fs::write(&f, &fixed).unwrap();
        assert!(drop_inputs_fixup(&t, foreign_edits(&status(), &owned, &[])).is_empty());
        fs::write(&f, format!("{fixed}x = 1\n")).unwrap();
        assert_eq!(
            drop_inputs_fixup(&t, foreign_edits(&status(), &owned, &[])),
            vec![" M support/package-builder/PackageBuilder.py".to_string()]
        );
        // the clean before a sync run: the same rule
        fs::write(&f, &fixed).unwrap();
        let dirty = vec![crate::buildexec::INPUTS_RECORD_FILE.to_string()];
        assert!(crate::syncrun::unexplained(&t, &dirty, &[]).is_empty());
        fs::write(&f, format!("{fixed}x = 1\n")).unwrap();
        assert_eq!(crate::syncrun::unexplained(&t, &dirty, &[]), dirty);
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn an_explicitly_allowed_edit_passes_and_nothing_else_does() {
        let status = " M common/data/packages_gce.json\n?? support/poi/new.yaml\n";
        let allowed = vec!["common/data/packages_gce.json".to_string()];
        assert_eq!(foreign_edits(status, &[], &allowed), vec!["?? support/poi/new.yaml".to_string()]);
        assert!(foreign_edits("", &[], &[]).is_empty());
    }

    #[test]
    fn a_rename_is_checked_under_both_names() {
        let status = "R  common/data/a.json -> common/data/b.json\n";
        assert_eq!(foreign_edits(status, &[], &[]).len(), 2);
    }

    fn plan_cfg(tag: &str) -> (Config, std::path::PathBuf) {
        let root = crate::safepath::test_base().join(format!("sharukhan-plan-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("patches")).unwrap();
        let mut c = Config::defaults();
        c.iso_cache = root.join("cache");
        c.variant_patches = root.join("patches");
        // resolve purges <photon_tree>/stage/RPMS; a test must never reach
        // the real tree, even through a regression.
        c.photon_tree = root.join("tree");
        // plan checks <build_root>/<build_common> for foreign edits; a test
        // must not depend on whatever the host's shared common tree holds.
        c.build_root = root.clone();
        c.build_log_dir = root.join("logs");
        c.work = root.join("work");
        (c, root)
    }

    #[test]
    fn a_pinned_row_is_served_by_its_own_iso() {
        let cfg = Config::load();
        let m = crate::matrix::parse("k01 minimal 2.8 no ext4 ks none - pass prebuilt\nr01 minimal 2.8 no ext4 ks none - pass prebuilt - - 91\n", "t").unwrap();
        let (a, b) = (IsoRequest::for_row(&m[0], &cfg).dir(&cfg), IsoRequest::for_row(&m[1], &cfg).dir(&cfg));
        assert_ne!(a, b);
        assert!(b.to_string_lossy().ends_with("minimal-poi2.8-prebuilt-sr91"), "{}", b.display());
    }

    #[test]
    fn a_pinned_request_has_its_own_cache_directory_and_build_root() {
        let cfg = Config::load();
        let mainline = IsoRequest { iso_type: "minimal".into(), poi: "2.8".into(), canister: "prebuilt".into(), kernel: None, systemd: None, compose_only: false, hyperv: Vec::new(), subrelease: None, release: None, flavour: None };
        let sr = IsoRequest { subrelease: Some(91), ..mainline.clone() };
        assert_eq!(sr.key(), format!("{}-sr91", mainline.key()));
        assert_eq!(sr.dir(&cfg).parent(), mainline.dir(&cfg).parent(), "same cache, its own directory name");
        assert_eq!(sr.dir(&cfg).file_name().unwrap().to_string_lossy(), format!("{}-sr91", mainline.dir(&cfg).file_name().unwrap().to_string_lossy()));
        let c = subrelease_cfg(&cfg, &sr).unwrap();
        assert_eq!(c.build_root, cfg.work.join("sr91-root"));
        assert_eq!(c.photon_tree, cfg.work.join("sr91-root").join(&cfg.release));
        assert_eq!(c.subrelease, Some(91));
        assert_eq!(c.build_subrelease(), Some(91));
        assert_eq!(subrelease_cfg(&cfg, &mainline).unwrap().build_root, cfg.build_root, "mainline is unchanged");
        assert!(subrelease_cfg(&cfg, &IsoRequest { kernel: Some("6.12".into()), ..sr.clone() }).is_err());
        match subrelease_cfg(&c, &IsoRequest { subrelease: Some(90), ..sr.clone() }) {
            Err(e) => assert!(e.contains("pinned to subrelease 91"), "{e}"),
            Ok(_) => panic!("a 91 configuration accepted a request for 90"),
        }
    }

    /// Another release's request has its own cache directory and key, and is
    /// refused before any tree is touched: the build root holds the
    /// configured release, so a build would produce its media instead.
    #[test]
    fn another_release_is_cached_apart_and_refused_until_it_has_a_build_path() {
        let cfg = Config::load();
        let mainline = IsoRequest { iso_type: "minimal".into(), poi: "2.7".into(), canister: "prebuilt".into(), kernel: None, systemd: None, compose_only: false, hyperv: Vec::new(), subrelease: None, release: None, flavour: None };
        let r40 = IsoRequest { release: Some("4.0".into()), ..mainline.clone() };
        assert_ne!(mainline.dir(&cfg), r40.dir(&cfg));
        assert!(r40.dir(&cfg).to_string_lossy().ends_with("-rel4.0"), "{}", r40.dir(&cfg).display());
        assert!(r40.key().ends_with("-rel4.0"));
        let e = match subrelease_cfg(&cfg, &r40) { Err(e) => e, Ok(_) => panic!("a 4.0 request must be refused") };
        assert!(e.contains("release 4.0") && e.contains("origin/5.0"), "{e}");
        // the tree's own release named explicitly is just the tree's own
        let own = IsoRequest { release: Some(cfg.release.clone()), ..mainline.clone() };
        assert!(subrelease_cfg(&cfg, &own).is_ok());
    }

    fn plan_req() -> IsoRequest {
        IsoRequest { iso_type: "minimal".into(), poi: "2.8".into(), canister: "prebuilt".into(), kernel: None, systemd: None, compose_only: false, hyperv: Vec::new(), subrelease: None, release: None, flavour: None }
    }

    /// `run --dry-run --allow-build` once built an ISO: it called `resolve`,
    /// which has side effects past its decision. `plan` is that decision alone.
    #[test]
    fn plan_decides_without_creating_anything() {
        let (c, root) = plan_cfg("build");
        fs::write(root.join("patches/poi-2.8.patch"), "x").unwrap();
        let want = c.iso_dir("minimal", "2.8", "prebuilt").join("photon.iso");
        assert_eq!(plan(&c, &plan_req(), false, true).unwrap(), Plan::Build(want));
        assert!(!c.iso_cache.exists(), "plan must not create the cache directory");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_refuses_without_allow_build_and_a_bare_iso_is_not_a_cache_hit() {
        let (c, root) = plan_cfg("cache");
        assert!(plan(&c, &plan_req(), false, false).unwrap_err().contains("building is off"));
        // An ISO with no record of what it was built from is stale, not cached:
        // refused without --allow-build, rebuilt with it.
        let iso = c.iso_dir("minimal", "2.8", "prebuilt").join("photon.iso");
        fs::create_dir_all(iso.parent().unwrap()).unwrap();
        fs::write(&iso, "iso").unwrap();
        let err = plan(&c, &plan_req(), false, false).unwrap_err();
        assert!(err.contains("stale") && err.contains("inputs.txt"), "{err}");
        // --force skips the cache, and then needs a variant patch.
        assert!(plan(&c, &plan_req(), true, true).unwrap_err().contains("no variant patch"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn identical_inputs_are_a_hit_and_any_moved_input_is_named() {
        let rec = "release-base aaa\ncommon-base bbb\nvariant ccc\ncommon-fixes ddd\ndriver eee\n";
        assert_eq!(inputs_diff(rec, rec), None);
        // a comment (e.g. a retroactive note) does not count
        assert_eq!(inputs_diff(&format!("# note\n{rec}"), rec), None);
        let synced = rec.replace("release-base aaa", "release-base fff");
        assert!(inputs_diff(rec, &synced).unwrap().contains("release-base"));
        let rebased = rec.replace("variant ccc", "variant 999").replace("driver eee", "driver 000");
        let why = inputs_diff(rec, &rebased).unwrap();
        assert!(why.contains("variant") && why.contains("driver") && !why.contains("common-base"), "{why}");
        // an input that only one side knows about is a change too
        assert!(inputs_diff(rec, &format!("{rec}embedded-canister-equivalent fff\n")).is_some());
        // an ISO recorded before the composer line existed was composed by an
        // unknown installer image: it must not be a hit
        let why = inputs_diff(rec, &format!("{rec}composer poiimage-v1 sha256:73ce\n")).unwrap();
        assert!(why.contains("composer"), "{why}");
        let with = format!("{rec}composer poiimage-v1 sha256:73ce\n");
        assert!(inputs_diff(&with, &with.replace("73ce", "0bad")).unwrap().contains("composer"));
    }

    /// build-iso parsed --compose-only and dropped it, so a run asked to keep
    /// its proven kernels purged them and spent hours rebuilding.
    #[test]
    fn compose_only_outside_an_equivalent_build_is_refused_before_any_side_effect() {
        let (c, root) = plan_cfg("composeonly");
        let mut req = plan_req();
        req.compose_only = true;
        let err = resolve(&c, &req, false, true, &mut |_| {}).unwrap_err();
        assert!(err.contains("only --canister equivalent builds"), "{err}");
        assert!(!c.iso_cache.exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// A missing variant patch used to be noticed only AFTER resolve had
    /// purged the cached photon-os-installer RPMs from stage/RPMS.
    #[test]
    fn a_missing_variant_patch_is_refused_before_any_side_effect() {
        let (c, root) = plan_cfg("nopatch");
        let err = resolve(&c, &plan_req(), false, true, &mut |_| {}).unwrap_err();
        assert!(err.contains("no variant patch"), "{err}");
        assert!(!c.iso_cache.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_matrix_word_and_the_build_target_are_not_the_same_word() {
        let r = |t: &str| IsoRequest {
            iso_type: t.into(),
            poi: "2.8".into(),
            canister: "prebuilt".into(),
            kernel: None,
            systemd: None,
            compose_only: false,
            hyperv: Vec::new(),
            subrelease: None,
            release: None,
            flavour: None,
        };
        assert_eq!(r("minimal").img().unwrap(), "minimal-iso");
        assert_eq!(r("full").img().unwrap(), "iso");
        assert!(r("tiny").img().is_err());
    }

    /// The NEVR must come from the PATCH, not the tree: the patch is what sets
    /// Release, and phase A stamps that value into the canister. Reading the
    /// pristine tree would stamp the wrong kernel whenever a PR bumps it.
    #[test]
    fn the_kernel_nevr_is_read_from_the_variant_patch() {
        let tmp = crate::safepath::test_base().join(format!("shk-nevr-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        let patch = tmp.join("poi-2.8.patch");
        // Built line by line on purpose: a Rust \-continuation swallows the
        // leading whitespace of the next line, which would strip the single
        // space that makes " Version:" a diff CONTEXT line - and context is
        // exactly what this function has to read.
        let lines = [
            "diff --git a/SPECS/linux/linux.spec b/SPECS/linux/linux.spec",
            "--- a/SPECS/linux/linux.spec",
            "+++ b/SPECS/linux/linux.spec",
            " Version:        6.12.103",
            "-Release:        11%{?acvp_build:.acvp}%{?dist}",
            "+Release:        14%{?acvp_build:.acvp}%{?dist}",
        ];
        fs::write(&patch, lines.join("\n") + "\n").unwrap();
        // the tree the patch applies to: its kernel directory and subrelease
        fs::create_dir_all(tmp.join("SPECS/linux")).unwrap();
        fs::write(tmp.join("SPECS/linux/linux.spec"), "Name: linux\n").unwrap();
        crate::specresolve::test_release_config(&tmp, 92);
        let cfg = Config::for_test(&tmp);
        assert_eq!(kernel_nevr(&cfg, &patch).unwrap(), "6.12.103-14.ph5");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// From 5.0 subrelease 93 on two directories build linux: SPECS/92/linux
    /// (6.12, pins the canister) and SPECS/93/linux (7.3.9, links none). The
    /// media's linux is the highest, 7.3.9; an equivalent canister is built
    /// from and stamped with the 6.12 linux, so the equivalent NEVR is that
    /// one. At 92 both answers are the one 6.12 kernel.
    #[test]
    fn the_equivalent_kernel_at_93_is_the_canister_kernel_not_the_highest_linux() {
        for single in [false, true] {
            let tmp = crate::specresolve::test_sr93_tree(if single { "eqnevr-single" } else { "eqnevr-split" }, single, 93);
            let patch = tmp.join("no-such.patch");
            let cfg = Config::for_test(&tmp);
            assert_eq!(kernel_nevr(&cfg, &patch).unwrap(), "7.3.9-1.ph5", "single={single}");
            assert_eq!(equivalent_kernel_nevr(&cfg, &patch).unwrap(), "6.12.123-6.ph5", "single={single}");
            let mut c92 = cfg.clone();
            c92.subrelease = Some(92);
            assert_eq!(kernel_nevr(&c92, &patch).unwrap(), "6.12.123-6.ph5");
            assert_eq!(equivalent_kernel_nevr(&c92, &patch).unwrap(), "6.12.123-6.ph5");
            // a generic row (r13): the canister kernel is the 7.3.9 one, once
            // it carries the canister73 series; without it, an error
            let mut gen = cfg.clone();
            gen.canister_flavour = "linux".into();
            // without git the pristine tree is read (no variant patch yet):
            // the highest linux; the refusal of a generic kernel without a
            // canister happens on the patched index
            // (specresolve::the_canister_kernel_follows_the_flavour_at_93)
            assert_eq!(equivalent_kernel_nevr(&gen, &patch).unwrap(), "7.3.9-1.ph5", "single={single}");
            fs::write(
                tmp.join("SPECS/93/linux/linux.spec"),
                "%global build_if %{photon_subrelease} >= 93\nName: linux\nVersion: 7.3.9\nRelease: 2%{?dist}\n%if 0%{?canister73_equivalent}\n%define fips_canister_version %{fips_canister73_override}\n%endif\n",
            )
            .unwrap();
            assert_eq!(equivalent_kernel_nevr(&gen, &patch).unwrap(), "7.3.9-2.ph5", "single={single}");
            assert_eq!(equivalent_kernel_nevr(&cfg, &patch).unwrap(), "6.12.123-6.ph5", "r11 stays on 6.12");
            let _ = fs::remove_dir_all(&tmp);
        }
    }

    /// A patch that does not touch linux.spec must not silently yield a wrong
    /// answer - it falls back to the tree.
    #[test]
    fn a_patch_without_linux_spec_falls_back_to_the_tree() {
        let tmp = crate::safepath::test_base().join(format!("shk-nevr2-{}", std::process::id()));
        fs::create_dir_all(tmp.join("SPECS/linux")).unwrap();
        fs::write(
            tmp.join("SPECS/linux/linux.spec"),
            "Name:           linux\nVersion:        6.12.103\nRelease:        9%{?dist}\n",
        )
        .unwrap();
        let patch = tmp.join("other.patch");
        fs::write(
            &patch,
            "+++ b/SPECS/aide/aide.spec\n+Release:        3%{?dist}\n",
        )
        .unwrap();
        crate::specresolve::test_release_config(&tmp, 92);
        let cfg = Config::for_test(&tmp);
        assert_eq!(kernel_nevr(&cfg, &patch).unwrap(), "6.12.103-9.ph5");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// The single-source kernel spec keeps Version behind a subrelease
    /// conditional and Release in an included file. Read through a patched
    /// index at the tree's subrelease, the NEVR is that kernel's with the
    /// patch's Release - not the first Version line of the raw spec.
    #[test]
    fn the_kernel_nevr_follows_the_single_source_spec() {
        let tmp = crate::safepath::test_base().join(format!("shk-nevr-ss-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("SPECS/linux")).unwrap();
        let git = |args: &[&str]| {
            let o = Command::new("git")
                .arg("-C")
                .arg(&tmp)
                .args(args)
                .output()
                .unwrap();
            assert!(
                o.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
        };
        let spec = [
            "Name:           linux",
            "%if 0%{?photon_subrelease} <= 90",
            "Version:        6.1.183",
            "%else",
            "Version:        6.12.109",
            "%endif",
            "Source990:      linux-6.1.inc",
            "Source991:      linux-6.12.inc",
            "%if 0%{?photon_subrelease} <= 90",
            "%include %{SOURCE990}",
            "%else",
            "%include %{SOURCE991}",
            "%endif",
        ];
        fs::write(tmp.join("SPECS/linux/linux.spec"), spec.join("\n") + "\n").unwrap();
        fs::write(
            tmp.join("SPECS/linux/linux-6.1.inc"),
            "Release:        3%{?dist}\n",
        )
        .unwrap();
        fs::write(
            tmp.join("SPECS/linux/linux-6.12.inc"),
            "Release:        4%{?acvp_build:.acvp}%{?dist}\n",
        )
        .unwrap();
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "base",
        ]);
        git(&["update-ref", "refs/remotes/origin/5.0", "HEAD"]);
        let patch = tmp.join("poi-2.8.patch");
        let lines = [
            "--- a/SPECS/linux/linux-6.12.inc",
            "+++ b/SPECS/linux/linux-6.12.inc",
            "@@ -1 +1 @@",
            "-Release:        4%{?acvp_build:.acvp}%{?dist}",
            "+Release:        5%{?acvp_build:.acvp}%{?dist}",
        ];
        fs::write(&patch, lines.join("\n") + "\n").unwrap();
        let build_config = |n: u32| {
            format!(
                "{{\n  \"photon-build-param\": {{\n    \"photon-subrelease\": \"{n}\",\n    \"photon-dist-tag\": \".ph5\"\n  }}\n}}\n"
            )
        };
        let cfg = Config::for_test(&tmp);
        fs::write(tmp.join("build-config.json"), build_config(92)).unwrap();
        assert_eq!(kernel_nevr(&cfg, &patch).unwrap(), "6.12.109-5.ph5");
        fs::write(tmp.join("build-config.json"), build_config(90)).unwrap();
        assert_eq!(kernel_nevr(&cfg, &patch).unwrap(), "6.1.183-3.ph5");
        let _ = fs::remove_dir_all(&tmp);
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let o = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }

    /// `tree`'s HEAD becomes `branch` of a new bare `remote`, its origin, and
    /// origin/<branch> is fetched: a build root cloned from the gate repo.
    fn give_origin(tree: &Path, remote: &Path, branch: &str) {
        let o = Command::new("git").args(["init", "-q", "--bare"]).arg(remote).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        git_ok(tree, &["remote", "add", "origin", &remote.to_string_lossy()]);
        git_ok(tree, &["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")]);
        git_ok(tree, &["fetch", "-q", "origin"]);
    }

    /// A build root whose origin/5.0 is at base A (Release 4) while its
    /// remote's 5.0 has moved to base B (Release 6), and a variant patch made
    /// for B (6 -> 7): sync run 59's subrelease roots after PREPARE moved the
    /// gate repo's 5.0.
    pub(crate) fn stale_origin_root(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let tmp = crate::safepath::test_base().join(format!("shk-nevr-{name}-{}", std::process::id()));
        let remote = tmp.with_extension("remote.git");
        let other = tmp.with_extension("other");
        for d in [&tmp, &remote, &other] {
            let _ = fs::remove_dir_all(d);
        }
        fs::create_dir_all(tmp.join("SPECS/linux")).unwrap();
        let spec = |rel: u32| format!("Name:           linux\nVersion:        6.12.109\nRelease:        {rel}%{{?dist}}\n");
        fs::write(tmp.join("SPECS/linux/linux.spec"), spec(4)).unwrap();
        crate::specresolve::test_release_config(&tmp, 92);
        git_ok(&tmp, &["init", "-q", "-b", "5.0"]);
        git_ok(&tmp, &["add", "-A"]);
        git_ok(&tmp, &["commit", "-q", "-m", "base A"]);
        give_origin(&tmp, &remote, "5.0");
        // the gate repo moves on without this root fetching
        let o = Command::new("git").args(["clone", "-q", "-b", "5.0"]).arg(&remote).arg(&other).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        fs::write(other.join("SPECS/linux/linux.spec"), spec(6)).unwrap();
        git_ok(&other, &["commit", "-q", "-am", "base B"]);
        git_ok(&other, &["push", "-q", "origin", "5.0"]);
        let lines = [
            "--- a/SPECS/linux/linux.spec",
            "+++ b/SPECS/linux/linux.spec",
            "@@ -3 +3 @@",
            "-Release:        6%{?dist}",
            "+Release:        7%{?dist}",
        ];
        fs::write(patch_of(&tmp), lines.join("\n") + "\n").unwrap();
        (tmp, remote, other)
    }

    pub(crate) fn rm_all(ds: &[&PathBuf]) {
        for d in ds {
            let _ = fs::remove_dir_all(d);
        }
    }

    /// The NEVR read is a pure read of the local ref: it never fetches, so a
    /// verify after the build (or a dry run) answers for the base the ISO was
    /// built from, not the remote's newer one.
    #[test]
    fn the_kernel_nevr_read_never_moves_a_ref() {
        let (tmp, remote, other) = stale_origin_root("pure");
        let before = git(&tmp, &["rev-parse", "origin/5.0"]).unwrap();
        let cfg = Config::for_test(&tmp);
        // the patch for B does not apply to the local (stale) A
        assert!(kernel_nevr(&cfg, &patch_of(&tmp)).is_err());
        assert_eq!(kernel_nevr(&cfg, &tmp.join("no-such.patch")).unwrap(), "6.12.109-4.ph5");
        assert_eq!(before, git(&tmp, &["rev-parse", "origin/5.0"]).unwrap(), "the read moved origin/5.0");
        rm_all(&[&tmp, &remote, &other]);
    }

    /// After the refresh a real run does before its selection-time decisions,
    /// a stale root yields the new base's NEVR.
    #[test]
    fn a_refreshed_stale_root_yields_the_new_bases_nevr() {
        let (tmp, remote, other) = stale_origin_root("refresh");
        let mut cfg = Config::for_test(&tmp);
        cfg.build_root = tmp.join("no-build-root");
        let mut said = Vec::new();
        refresh_trees(&origin_refs(&cfg), &mut |m| said.push(m.to_string()));
        assert!(said.is_empty(), "{said:?}");
        assert_eq!(git(&tmp, &["rev-parse", "origin/5.0"]).unwrap(), git(&remote, &["rev-parse", "5.0"]).unwrap());
        assert_eq!(kernel_nevr(&cfg, &patch_of(&tmp)).unwrap(), "6.12.109-7.ph5");
        rm_all(&[&tmp, &remote, &other]);
    }

    /// A fetch that fails warns, naming the tree, and the decisions go on with
    /// the local refs - what the build itself does offline.
    #[test]
    fn a_failed_refresh_warns_and_the_nevr_is_the_local_refs() {
        let (tmp, remote, other) = stale_origin_root("nofetch");
        let lines = [
            "--- a/SPECS/linux/linux.spec",
            "+++ b/SPECS/linux/linux.spec",
            "@@ -3 +3 @@",
            "-Release:        4%{?dist}",
            "+Release:        5%{?dist}",
        ];
        fs::write(patch_of(&tmp), lines.join("\n") + "\n").unwrap();
        git_ok(&tmp, &["remote", "set-url", "origin", &remote.with_extension("gone").to_string_lossy()]);
        let mut cfg = Config::for_test(&tmp);
        cfg.build_root = tmp.join("no-build-root");
        let mut said = Vec::new();
        refresh_trees(&origin_refs(&cfg), &mut |m| said.push(m.to_string()));
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("[warn] fetching origin in") && said[0].contains(&tmp.display().to_string()), "{said:?}");
        assert_eq!(kernel_nevr(&cfg, &patch_of(&tmp)).unwrap(), "6.12.109-5.ph5");
        // nothing to compare with: no notice
        assert!(stale_origin_notices(&origin_refs(&cfg)).is_empty());
        rm_all(&[&tmp, &remote, &other]);
    }

    /// A dry run never fetches; it names a stale ref and leaves it where it is.
    #[test]
    fn a_stale_ref_is_named_read_only() {
        let (tmp, remote, other) = stale_origin_root("notice");
        let before = git(&tmp, &["rev-parse", "origin/5.0"]).unwrap();
        let mut cfg = Config::for_test(&tmp);
        cfg.build_root = tmp.join("no-build-root");
        let n: Vec<String> = stale_origin_notices(&origin_refs(&cfg)).into_iter().map(|(_, l)| l).collect();
        assert_eq!(n.len(), 1, "{n:?}");
        assert!(n[0].starts_with("origin/5.0 in ") && n[0].contains("is behind its remote") && n[0].contains("a real run refreshes it first"), "{n:?}");
        assert_eq!(before, git(&tmp, &["rev-parse", "origin/5.0"]).unwrap());
        // once refreshed, nothing to say
        refresh_trees(&origin_refs(&cfg), &mut |_| {});
        assert!(stale_origin_notices(&origin_refs(&cfg)).is_empty());
        rm_all(&[&tmp, &remote, &other]);
    }

    /// Remotes that do not answer leave the notice silent within ONE
    /// deadline, asked in parallel: three of them take about the deadline,
    /// not three times it.
    #[test]
    fn unanswering_remotes_are_skipped_within_one_deadline() {
        let roots: Vec<_> = ["hang1", "hang2", "hang3"].iter().map(|n| stale_origin_root(n)).collect();
        for (tmp, _, _) in &roots {
            git_ok(tmp, &["config", "remote.origin.uploadpack", "sleep 30; git-upload-pack"]);
        }
        let refs: Vec<(PathBuf, String)> = roots.iter().map(|(t, _, _)| (t.clone(), "5.0".to_string())).collect();
        let t0 = std::time::Instant::now();
        assert_eq!(ls_remote_heads(&refs, std::time::Duration::from_secs(2)), vec![None, None, None]);
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "{:?}", t0.elapsed());
        // answering again: each its remote's head
        for (tmp, _, _) in &roots {
            git_ok(tmp, &["config", "--unset", "remote.origin.uploadpack"]);
        }
        let got = ls_remote_heads(&refs, std::time::Duration::from_secs(20));
        for ((_, remote, _), g) in roots.iter().zip(&got) {
            assert_eq!(g.as_deref(), Some(git(remote, &["rev-parse", "5.0"]).unwrap().trim()));
        }
        for (tmp, remote, other) in &roots {
            rm_all(&[tmp, remote, other]);
        }
    }

    /// A fetch from a remote that stalls is killed at its deadline: a
    /// warning, and the local refs stay what they were.
    #[test]
    fn a_stalled_fetch_is_killed_at_its_deadline_and_the_local_refs_stay() {
        let (tmp, remote, other) = stale_origin_root("stallfetch");
        git_ok(&tmp, &["config", "remote.origin.uploadpack", "sleep 30; git-upload-pack"]);
        let before = git(&tmp, &["rev-parse", "origin/5.0"]).unwrap();
        let mut said = Vec::new();
        let t0 = std::time::Instant::now();
        refresh_trees_within(&[(tmp.clone(), "5.0".into())], std::time::Duration::from_secs(2), &mut |m| said.push(m.to_string()));
        assert!(t0.elapsed() < std::time::Duration::from_secs(8), "{:?}", t0.elapsed());
        assert!(said.len() == 1 && said[0].contains("stopped after 2s") && said[0].contains("continuing with the local refs"), "{said:?}");
        assert_eq!(before, git(&tmp, &["rev-parse", "origin/5.0"]).unwrap());
        rm_all(&[&tmp, &remote, &other]);
    }

    /// The build's fetch (`refresh_origins`) is master's command: `git -C
    /// <tree> fetch -q origin` with nothing set - no environment, stdin
    /// untouched, no deadline. The entry refresh has its own overall deadline
    /// of 900 s, through `timeout -k 5` (not `--foreground`).
    #[test]
    fn the_build_fetch_is_plain_and_the_entry_refresh_has_900s() {
        let c = git_cmd(Path::new("/x"), &["fetch", "-q", "origin"]);
        assert_eq!(c.get_program(), "git");
        let args: Vec<String> = c.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, vec!["-C", "/x", "fetch", "-q", "origin"]);
        assert_eq!(c.get_envs().count(), 0, "{:?}", envs_of(&c));
        assert_eq!(c.get_current_dir(), None);
        assert_eq!(FETCH_TIMEOUT, std::time::Duration::from_secs(900));
        let e = git_unattended_with(SshMode::Default, Path::new("/x"), &["fetch", "-q", "origin"], false, FETCH_TIMEOUT).unwrap();
        let ea: Vec<String> = e.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(!ea.iter().any(|a| a.contains("lowSpeed")), "the entry fetch has no lowSpeed options");
        assert!(e.get_program().to_string_lossy().ends_with("timeout"), "{:?}", e.get_program());
        assert_eq!(ea[..4], ["-k", "5", "900", "git"], "{ea:?}");
        assert!(!ea.iter().any(|a| a == "--foreground"), "{ea:?}");
        let l = git_unattended_with(SshMode::Default, Path::new("/x"), &["ls-remote"], true, LS_REMOTE_TIMEOUT).unwrap();
        assert!(l.get_args().any(|a| a.to_string_lossy().contains("http.lowSpeedLimit=1000")));
    }

    fn envs_of(c: &Command) -> Vec<(String, String)> {
        c.get_envs().filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned()))).collect()
    }

    /// Every ssh of the deadline-bounded git runs in batch mode, the
    /// operator's own included: GIT_SSH_COMMAND gets `-o BatchMode=yes`
    /// appended, a tree's core.sshCommand too (by `git -c`, its config left
    /// as it is), none set gets sharukhan's; a bare GIT_SSH program is not
    /// run at all, with the warning.
    #[test]
    fn every_ssh_of_a_bounded_git_runs_in_batch_mode() {
        let s = |v: &str| Some(v.to_string());
        assert_eq!(ssh_mode_of(None, None, None), SshMode::Default);
        assert_eq!(ssh_mode_of(s(""), s(" "), s("")), SshMode::Default, "empty counts as unset");
        assert_eq!(ssh_mode_of(s("ssh -i /k"), s("/bin/myssh"), s("ssh -F c")), SshMode::EnvCommand("ssh -i /k".into()));
        assert_eq!(ssh_mode_of(None, s("/bin/myssh"), s("ssh -F c")), SshMode::CoreCommand("ssh -F c".into()));
        assert_eq!(ssh_mode_of(None, s("/bin/myssh"), None), SshMode::Program);

        let args = |c: &Command| c.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>();
        let ssh_env = |c: &Command| envs_of(c).into_iter().find(|(k, _)| k == "GIT_SSH_COMMAND").map(|(_, v)| v);
        let t = Path::new("/x");
        let lim = LS_REMOTE_TIMEOUT;
        let d = git_unattended_with(SshMode::Default, t, &["ls-remote"], true, lim).unwrap();
        assert_eq!(ssh_env(&d).as_deref(), Some(SSH_BATCH));
        let e = git_unattended_with(SshMode::EnvCommand("ssh -i /k".into()), t, &["ls-remote"], true, lim).unwrap();
        assert_eq!(ssh_env(&e).as_deref(), Some("ssh -o BatchMode=yes -i /k"));
        assert!(!args(&e).iter().any(|a| a.starts_with("core.sshCommand")));
        let c = git_unattended_with(SshMode::CoreCommand("ssh -F c".into()), t, &["fetch"], false, lim).unwrap();
        assert_eq!(ssh_env(&c), None, "theirs is kept: no GIT_SSH_COMMAND over it");
        let a = args(&c);
        let i = a.iter().position(|x| x == "core.sshCommand=ssh -o BatchMode=yes -F c").expect("the -c value");
        assert_eq!(a[i - 1], "-c");
        assert!(i < a.iter().position(|x| x == "-C").unwrap(), "a git option, before -C: {a:?}");
        for c in [&d, &e, &c] {
            assert!(envs_of(c).contains(&("GIT_TERMINAL_PROMPT".into(), "0".into())));
        }
        // OpenSSH only, the option first so it wins over theirs; else skipped
        assert_eq!(with_batch_mode("ssh -i k", t).unwrap(), "ssh -o BatchMode=yes -i k");
        assert_eq!(with_batch_mode("ssh -o BatchMode=no", t).unwrap(), "ssh -o BatchMode=yes -o BatchMode=no");
        assert_eq!(with_batch_mode("/usr/bin/ssh", t).unwrap(), "/usr/bin/ssh -o BatchMode=yes");
        assert_eq!(with_batch_mode("C:\\OpenSSH\\ssh.exe -v", t).unwrap(), "C:\\OpenSSH\\ssh.exe -o BatchMode=yes -v");
        assert_eq!(with_batch_mode("plink -i k", t).unwrap_err(), "plink -i k is not OpenSSH; refresh /x yourself");
        assert_eq!(with_batch_mode("sshwrap", t).unwrap_err(), "sshwrap is not OpenSSH; refresh /x yourself");
        for m in [SshMode::EnvCommand("plink -i k".into()), SshMode::CoreCommand("plink -i k".into())] {
            assert_eq!(git_unattended_with(m, t, &["fetch"], false, lim).unwrap_err(), "plink -i k is not OpenSSH; refresh /x yourself");
        }
        let p = git_unattended_with(SshMode::Program, t, &["fetch"], false, lim).unwrap_err();
        assert_eq!(p, "GIT_SSH is set; refresh /x yourself or unset it");

        // a real tree's core.sshCommand is read, and its config not changed
        if std::env::var_os("GIT_SSH_COMMAND").is_none() && std::env::var_os("GIT_SSH").is_none() {
            let (tmp, remote, other) = stale_origin_root("sshcmd");
            git_ok(&tmp, &["remote", "set-url", "origin", "git@example.invalid:photon.git"]);
            assert_eq!(ssh_mode(&tmp), SshMode::Default, "negative control");
            git_ok(&tmp, &["config", "core.sshCommand", "ssh -i /operator/key"]);
            assert_eq!(ssh_mode(&tmp), SshMode::CoreCommand("ssh -i /operator/key".into()));
            let _ = git_unattended(&tmp, &["fetch"], false, FETCH_TIMEOUT).unwrap();
            assert_eq!(git(&tmp, &["config", "--get", "core.sshCommand"]).unwrap().trim(), "ssh -i /operator/key");
            rm_all(&[&tmp, &remote, &other]);
        }
    }

    /// The ssh handling applies to ssh remotes only: an https, http, file or
    /// local-path origin gets no ssh setting and no refusal - GIT_SSH set or
    /// a plink core.sshCommand there changes nothing, and the fetch runs.
    #[test]
    fn only_ssh_remotes_get_the_ssh_handling() {
        for u in ["git@github.com:vmware/photon.git", "host:repo", "ssh://h/r", "git+ssh://h/r", "ssh+git://h/r", "user@10.0.0.1:/srv/r.git"] {
            assert!(is_ssh_url(u), "{u}");
        }
        for u in ["https://github.com/vmware/photon.git", "http://h/r", "file:///srv/r.git", "/srv/r.git", "./r.git", "../x:y/r", "C:\\r.git", "C:/r.git", ""] {
            assert!(!is_ssh_url(u), "{u}");
        }
        // a file remote with a plink core.sshCommand: not refused, fetched
        let (tmp, remote, other) = stale_origin_root("nonssh");
        git_ok(&tmp, &["config", "core.sshCommand", "plink -i k"]);
        assert_eq!(ssh_mode(&tmp), SshMode::NotSsh);
        let c = git_unattended(&tmp, &["fetch", "-q", "origin"], false, LS_REMOTE_TIMEOUT).unwrap();
        assert!(!envs_of(&c).iter().any(|(k, _)| k == "GIT_SSH_COMMAND"), "{:?}", envs_of(&c));
        assert!(!c.get_args().any(|a| a.to_string_lossy().starts_with("core.sshCommand")));
        assert!(envs_of(&c).contains(&("GIT_TERMINAL_PROMPT".into(), "0".into())));
        let before = git(&tmp, &["rev-parse", "origin/5.0"]).unwrap();
        assert!(run_all_within(vec![Ok(c)], LS_REMOTE_TIMEOUT)[0].is_ok());
        assert_ne!(before, git(&tmp, &["rev-parse", "origin/5.0"]).unwrap(), "fetched normally");
        // GIT_SSH set (as the mode says) on an https or file remote: not refused
        assert_eq!(ssh_mode_of(None, Some("/bin/myssh".into()), None), SshMode::Program, "the ssh case is still refused");
        assert!(git_unattended_with(SshMode::Program, &tmp, &["fetch"], false, LS_REMOTE_TIMEOUT).is_err());
        assert!(git_unattended_with(SshMode::NotSsh, &tmp, &["fetch"], false, LS_REMOTE_TIMEOUT).is_ok());
        // and an ssh origin on the same tree brings the refusal back
        git_ok(&tmp, &["remote", "set-url", "origin", "git@example.invalid:photon.git"]);
        if std::env::var_os("GIT_SSH_COMMAND").is_none() {
            assert_eq!(ssh_mode(&tmp), SshMode::CoreCommand("plink -i k".into()));
            assert!(git_unattended(&tmp, &["fetch"], false, LS_REMOTE_TIMEOUT).unwrap_err().contains("is not OpenSSH"));
        }
        rm_all(&[&tmp, &remote, &other]);
    }

    /// A tree that cannot be asked (only GIT_SSH set) is skipped by the entry
    /// refresh with the one warning, not run: its local refs stand.
    #[test]
    fn a_git_ssh_program_tree_is_skipped_with_a_warning() {
        let r = run_all_within(vec![Err("GIT_SSH is set; refresh /x yourself or unset it".into())], std::time::Duration::from_secs(2));
        assert_eq!(r, vec![Err("GIT_SSH is set; refresh /x yourself or unset it".to_string())]);
        let mut said = Vec::new();
        log_refresh(&[PathBuf::from("/x")], r.into_iter().map(|x| x.map(|_| ())).collect(), Vec::new(), &mut |m| said.push(m.to_string()));
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].starts_with("[warn] ") && said[0].contains("GIT_SSH is set; refresh /x yourself or unset it") && said[0].contains("local refs"), "{said:?}");
    }

    /// Processes whose command line holds `marker` as one argument.
    fn procs_with_arg(marker: &str) -> Vec<String> {
        let mut out = Vec::new();
        for e in fs::read_dir("/proc").unwrap().flatten() {
            let Ok(cl) = fs::read(e.path().join("cmdline")) else { continue };
            if cl.split(|b| *b == 0).any(|a| a == marker.as_bytes()) {
                out.push(format!("{}: {}", e.file_name().to_string_lossy(), String::from_utf8_lossy(&cl).replace('\0', " ")));
            }
        }
        out
    }

    /// At the deadline `timeout` signals git's whole process group: the
    /// upload-pack helper of a stalled fetch (`sleep 30.<marker>`) is gone 2 s
    /// after it, not left running.
    #[test]
    fn a_stalled_fetch_leaves_no_helper_running_after_its_deadline() {
        let (tmp, remote, other) = stale_origin_root("orphan");
        let secs = format!("30.{}1", std::process::id());
        git_ok(&tmp, &["config", "remote.origin.uploadpack", &format!("sleep {secs}; git-upload-pack")]);
        let mut said = Vec::new();
        refresh_trees_within(&[(tmp.clone(), "5.0".into())], std::time::Duration::from_secs(2), &mut |m| said.push(m.to_string()));
        assert!(said.iter().any(|m| m.contains("stopped after 2s")), "{said:?}");
        std::thread::sleep(std::time::Duration::from_secs(2));
        let left = procs_with_arg(&secs);
        assert!(left.is_empty(), "helpers still running: {left:?}");
        rm_all(&[&tmp, &remote, &other]);
    }

    /// A child writing far more than a pipe holds to stderr still finishes
    /// normally within its deadline, and its output is read in full.
    #[test]
    fn a_child_with_much_stderr_exits_normally_within_the_deadline() {
        let mut c = bounded("sh", std::time::Duration::from_secs(20));
        c.args(["-c", "head -c 300000 /dev/zero | tr '\\0' x >&2; echo done"]);
        let t0 = std::time::Instant::now();
        let r = run_all_within(vec![Ok(c)], std::time::Duration::from_secs(20));
        assert_eq!(r[0].as_deref(), Ok("done\n"), "{:?}", r[0].as_ref().map_err(|e| e.len()));
        assert!(t0.elapsed() < std::time::Duration::from_secs(10), "{:?}", t0.elapsed());
        // and a failing one hands its (long) stderr back
        let mut f = bounded("sh", std::time::Duration::from_secs(20));
        f.args(["-c", "head -c 300000 /dev/zero | tr '\\0' y >&2; exit 3"]);
        let r = run_all_within(vec![Ok(f)], std::time::Duration::from_secs(20));
        let e = r[0].as_ref().unwrap_err();
        assert!(e.contains("exit status: 3") && e.matches('y').count() >= 300000, "{}", &e[..e.len().min(80)]);
    }

    /// A background process left holding the child's stdout does not keep
    /// the runner waiting: it returns when the child exits.
    #[test]
    fn a_background_holder_of_the_output_does_not_delay_the_runner() {
        let mut c = bounded("sh", std::time::Duration::from_secs(3));
        c.args(["-c", "sleep 20 & echo started"]);
        let t0 = std::time::Instant::now();
        let r = run_all_within(vec![Ok(c)], std::time::Duration::from_secs(3));
        assert!(t0.elapsed() < std::time::Duration::from_secs(3), "{:?}", t0.elapsed());
        assert_eq!(r[0].as_deref(), Ok("started\n"));
    }

    /// `timeout` is found on a PATH only where it is, and executable.
    #[test]
    fn timeout_is_looked_up_on_path() {
        assert!(timeout_in(std::ffi::OsStr::new("/nonexistent-dir")).is_none());
        let d = crate::safepath::test_base().join(format!("shk-tmo-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("timeout"), "").unwrap();
        assert!(timeout_in(d.as_os_str()).is_none(), "a non-executable file is not it");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(d.join("timeout"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(timeout_in(d.as_os_str()), Some(d.join("timeout")));
        let _ = fs::remove_dir_all(&d);
    }

    /// A lock file a stopped fetch left is named, not removed.
    #[test]
    fn a_stale_lock_after_a_stopped_fetch_is_warned_and_kept() {
        let (tmp, remote, other) = stale_origin_root("lockwarn");
        git_ok(&tmp, &["config", "remote.origin.uploadpack", "sleep 30; git-upload-pack"]);
        let lock = tmp.join(".git/refs/remotes/origin/5.0.lock");
        fs::write(&lock, "").unwrap();
        let mut said = Vec::new();
        refresh_trees_within(&[(tmp.clone(), "5.0".into())], std::time::Duration::from_secs(1), &mut |m| said.push(m.to_string()));
        assert!(said.iter().any(|m| m.contains("git lock present in") && m.contains("5.0.lock") && m.contains("a running git may hold it; if none does, the next fetch there fails until it is removed")), "{said:?}");
        assert!(lock.exists(), "the lock is not removed");
        rm_all(&[&tmp, &remote, &other]);
    }

    pub(crate) fn patch_of(tree: &Path) -> PathBuf {
        tree.join("poi-2.8.patch")
    }

    /// The purge that keeps a stale installer off the ISO has to look where
    /// rpmbuild actually files its output: `stage/RPMS/<arch>/`, not
    /// `stage/RPMS/`. A flat read_dir there matched nothing and the purge did
    /// nothing, which is how a 2.9-3 installer reached an ISO built for 2.8.
    #[test]
    fn the_installer_purge_reaches_into_the_arch_subdirectory() {
        let tmp = crate::safepath::test_base().join(format!("shk-purge-{}", std::process::id()));
        let arch = tmp.join("x86_64");
        fs::create_dir_all(&arch).unwrap();
        fs::write(arch.join("photon-os-installer-2.8-7.ph5.x86_64.rpm"), "").unwrap();
        fs::write(arch.join("photon-os-installer-2.9-3.ph5.x86_64.rpm"), "").unwrap();
        fs::write(arch.join("linux-6.12.103-1.ph5.x86_64.rpm"), "").unwrap();
        fs::write(tmp.join("photon-os-installer-1.0-1.ph5.noarch.rpm"), "").unwrap();

        assert!(find_files(&tmp, "photon-os-installer-", ".rpm").len() == 1);
        let mut hit = find_files_rec(&tmp, "photon-os-installer-", ".rpm");
        hit.sort();
        assert_eq!(hit.len(), 3, "arch subdirectory must be walked");
        assert!(hit
            .iter()
            .all(|p| p.to_string_lossy().contains("photon-os-installer-")));

        let _ = fs::remove_dir_all(&tmp);
    }

    /// The half of the rule the legacy path was missing.
    ///
    /// `purged_before_phase_b` keys on the CANISTER's NEVR. The two kernel
    /// flavours are not at the same Release - the embedded canister-equivalent
    /// patch bumps linux 3 -> 4 and linux-esx 2 -> 3 - so a stage holding
    /// linux-esx-6.12.107-3 walks straight past a purge keyed on 6.12.107-4.
    /// build.py then treats that NEVR as built, skips it, and the ISO boots an
    /// esx kernel that never linked the canister: the flavour these rows
    /// actually boot, failing only at runtime attestation.
    ///
    /// The cascade grew this in 364a6f4; `build-iso` and every
    /// `run --allow-build` kept the old rule until both were pointed at
    /// `doomed_before_phase_b`.
    #[test]
    fn the_shared_rule_catches_the_other_flavour_at_its_own_release() {
        let nevr = "6.12.107-4.ph5";
        let flavours = vec![
            ("linux-".to_string(), "-6.12.107-4.".to_string()),
            ("linux-esx-".to_string(), "-6.12.107-3.".to_string()),
        ];

        // What the canister-NEVR rule alone already caught.
        assert!(doomed_before_phase_b(
            "linux-6.12.107-4.ph5.x86_64.rpm",
            nevr,
            &flavours
        ));

        // What it MISSED, and what this rule exists for.
        for n in [
            "linux-esx-6.12.107-3.ph5.x86_64.rpm",
            "linux-esx-devel-6.12.107-3.ph5.x86_64.rpm",
            "linux-esx-debuginfo-6.12.107-3.ph5.x86_64.rpm",
        ] {
            assert!(
                !purged_before_phase_b(n, nevr),
                "{n} is precisely what the canister-NEVR rule does not see"
            );
            assert!(
                doomed_before_phase_b(n, nevr, &flavours),
                "{n} must be purged"
            );
        }

        // The canister still survives - it is phase B's input.
        assert!(!doomed_before_phase_b(
            "linux-fips-canister-6.12.107-4.ph5.x86_64.rpm",
            nevr,
            &flavours
        ));

        // Namesakes at their own versions are still spared.
        for n in [
            "linux-firmware-20250401-1.ph5.noarch.rpm",
            "linux-api-headers-6.12.1-1.ph5.noarch.rpm",
        ] {
            assert!(
                !doomed_before_phase_b(n, nevr, &flavours),
                "{n} must be spared"
            );
        }
    }

    /// With no readable specs the rule must fall back to the canister NEVR,
    /// never to a guess. Deleting on an unparsed Release is worse than not
    /// deleting: the build is recoverable, a wrongly deleted kernel costs a
    /// rebuild and can silently change what ships.
    #[test]
    fn no_flavour_nevrs_degrades_to_the_canister_rule_and_deletes_nothing_extra() {
        let nevr = "6.12.107-4.ph5";
        assert!(doomed_before_phase_b(
            "linux-6.12.107-4.ph5.x86_64.rpm",
            nevr,
            &[]
        ));
        assert!(!doomed_before_phase_b(
            "linux-esx-6.12.107-3.ph5.x86_64.rpm",
            nevr,
            &[]
        ));
    }

    /// A spec whose Release is still a macro cannot be read without rpm, and
    /// the parser must decline rather than invent a NEVR to delete on.
    #[test]
    fn an_unexpanded_release_yields_no_flavour_nevr() {
        let tmp = crate::safepath::test_base().join(format!("shk-flav-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(
            tmp.join("linux.spec"),
            "Version:        6.12.107\nRelease:        4%{?dist}\n",
        )
        .unwrap();
        fs::write(
            tmp.join("linux-esx.spec"),
            "Version:        6.12.107\nRelease:        %{kver_rel}\n",
        )
        .unwrap();
        let got = kernel_flavour_nevrs(&crate::specresolve::KernelDirs::same(&tmp), Some(92));
        assert_eq!(
            got.len(),
            1,
            "only the readable spec may contribute: {got:?}"
        );
        assert_eq!(got[0], ("linux-".to_string(), "-6.12.107-4.".to_string()));
        let _ = fs::remove_dir_all(&tmp);
    }

    /// The inter-phase purge deletes the canister-creation kernel so phase B
    /// cannot ship it. It used to match on the "linux" prefix alone, which
    /// also swept up linux-api-headers, linux-firmware and linux-tools -
    /// unrelated packages at their own versions, rebuilt for nothing. Only the
    /// kernel under test carries the NEVR, so that is what the purge keys on.
    #[test]
    fn the_phase_b_purge_takes_the_kernel_and_spares_its_namesakes() {
        let nevr = "6.12.103-14.ph5";

        // Every flavour and subpackage of the kernel under test must go.
        for n in [
            "linux-6.12.103-14.ph5.x86_64.rpm",
            "linux-esx-6.12.103-14.ph5.x86_64.rpm",
            "linux-devel-6.12.103-14.ph5.x86_64.rpm",
            "linux-esx-devel-6.12.103-14.ph5.x86_64.rpm",
        ] {
            assert!(purged_before_phase_b(n, nevr), "{n} must be purged");
        }

        // The canister is what phase B links against: it stays even though it
        // carries the very same NEVR.
        assert!(
            !purged_before_phase_b("linux-fips-canister-6.12.103-14.ph5.x86_64.rpm", nevr),
            "the canister must survive the purge that precedes phase B"
        );

        // Separate packages that merely start with "linux". This is the
        // regression: linux-api-headers was observed being rebuilt after the
        // prefix-only purge deleted it.
        for n in [
            "linux-api-headers-6.1.79-6.ph5.noarch.rpm",
            "linux-firmware-20250211-1.ph5.noarch.rpm",
            "linux-tools-6.12.103-13.ph5.x86_64.rpm",
        ] {
            assert!(!purged_before_phase_b(n, nevr), "{n} must be spared");
        }
    }

    /// The canister is a build-time axis, so it is part of the cache key.
    /// Rows that need a locally built canister must not silently reuse the
    /// prebuilt ISO - that is how an axis ends up never exercised.
    #[test]
    fn the_cache_key_carries_every_build_axis() {
        let a = IsoRequest {
            iso_type: "full".into(),
            poi: "2.8".into(),
            canister: "prebuilt".into(),
            kernel: None,
            systemd: None,
            compose_only: false,
            hyperv: Vec::new(),
            subrelease: None,
            release: None,
            flavour: None,
        };
        let b = IsoRequest {
            iso_type: "full".into(),
            poi: "2.8".into(),
            canister: "build".into(),
            kernel: None,
            systemd: None,
            compose_only: false,
            hyperv: Vec::new(),
            subrelease: None,
            release: None,
            flavour: None,
        };
        assert_eq!(a.key(), "full-poi2.8-prebuilt");
        assert_ne!(a.key(), b.key());
    }

    /// The Azure (Hyper-V) variant changes the kernel, so it is a build axis
    /// of its own: its own key, cache directory and command line, never the
    /// stock ISO's slot.
    #[test]
    fn the_hyperv_variant_has_its_own_slot_name_and_flags() {
        let stock = IsoRequest {
            iso_type: "full".into(),
            poi: "latest".into(),
            canister: "equivalent".into(),
            kernel: Some("7.3".into()),
            systemd: None,
            compose_only: false,
            hyperv: Vec::new(),
            subrelease: None,
            release: None,
            flavour: None,
        };
        let azure = IsoRequest { hyperv: vec!["linux".into()], ..stock.clone() };
        let both = IsoRequest { hyperv: vec!["linux".into(), "linux-esx".into()], ..stock.clone() };
        assert_eq!(stock.key(), "full-poilatest-equivalent-k7.3");
        assert_eq!(azure.key(), "full-poilatest-equivalent-hyperv-k7.3");
        assert_eq!(both.key(), "full-poilatest-equivalent-hyperv-linux-linux-esx-k7.3");
        let c = Config::defaults();
        assert_eq!(stock.dir(&c), c.iso_dir("full", "latest", "equivalent"));
        assert_eq!(azure.dir(&c), c.iso_dir("full", "latest", "equivalent").with_file_name("full-poilatest-equivalent-hyperv"));
        assert!(!stock.flags().contains("hyperv"));
        assert!(azure.flags().ends_with(" --hyperv"), "{}", azure.flags());
        assert!(both.flags().ends_with(" --hyperv --hyperv-flavours linux,linux-esx"), "{}", both.flags());
    }
}

#[cfg(test)]
mod mirror_tests {
    use super::*;

    /// A regenerated patch must compare equal to the stored copy even though
    /// git stamps a fresh sha, date and version footer on every run. Without
    /// this the check would cry stale on every invocation and be turned off.
    #[test]
    fn regeneration_noise_does_not_read_as_staleness() {
        let stored = "From 0000000000000000000000000000000000000000 Mon Sep 17 00:00:00 2001\n\
                      From: A <a@b>\n\
                      Date: Mon, 31 Aug 2026 00:00:00 +0000\n\
                      Subject: [PATCH] thing\n\
                      \n\
                      body\n";
        let fresh = "From 9a49a18dc221ef6ba448cb482e530c8fda4ba85c Mon Sep 17 00:00:00 2001\n\
                     From: A <a@b>\n\
                     Date: Tue, 1 Sep 2026 21:04:11 +0200\n\
                     Subject: [PATCH] thing\n\
                     \n\
                     body\n-- \n2.43.0\n";
        assert_eq!(stable_header(stored), stable_header(fresh));
    }

    /// ...but a real content change MUST read as stale. This is the case that
    /// actually happened: the reviewed import form sat on the fork while the
    /// spec still carried the pre-review one.
    #[test]
    fn a_real_content_change_reads_as_stale() {
        let old = "From 0000000000000000000000000000000000000000 Mon Sep 17 00:00:00 2001\n\
                   Subject: [PATCH] thing\n\n+from stigenable import KS_STIG_PACKAGES\n";
        let new = "From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001\n\
                   Subject: [PATCH] thing\n\n+import stigenable\n";
        assert_ne!(stable_header(old), stable_header(new));
    }

    /// Every mirror must name a patch the spec directory actually uses.
    #[test]
    fn every_mirror_targets_a_real_spec_patch() {
        for m in &MIRRORS {
            assert!(m.spec_patch.ends_with(".patch"), "{}", m.spec_patch);
            assert!(
                m.poi_remote_branch.starts_with("dcasota/"),
                "{}",
                m.poi_remote_branch
            );
        }
    }
}

// ------------------------------------------------------- published mirror ---

/// A SPECS patch that is a COPY of a commit on a photon-os-installer PR branch.
///
/// The copy is the thing that goes stale. A reviewer's change lands on the POI
/// branch, the spec patch keeps the old text, and the matrix then proves the
/// old text - which looks exactly like proving the new one. That is not
/// hypothetical: the isoBuilder review fix sat on the POI branch for a whole
/// ISO build while all three photon branches still carried the pre-review form.
pub struct Mirror {
    pub spec_patch: &'static str,
    pub poi_remote_branch: &'static str,
}

pub const MIRRORS: [Mirror; 6] = [
    Mirror {
        spec_patch: "0006-stig-drop-redundant-packages.patch",
        poi_remote_branch: "dcasota/fix/stig-drop-redundant-packages",
    },
    Mirror {
        spec_patch: "0007-installer-seed-locale.conf-before-package-install.patch",
        poi_remote_branch: "dcasota/fix/seed-locale-conf-before-pkg-install",
    },
    Mirror {
        spec_patch: "0008-isoBuilder-put-installer-requestable-packages-on-media.patch",
        poi_remote_branch: "dcasota/fix/isobuilder-installer-pkgs-on-media",
    },
    Mirror {
        spec_patch: "0010-isoBuilder-build-the-BIOS-El-Torito-image-with-the-theme.patch",
        poi_remote_branch: "dcasota/fix/eltorito-theme-image-loaders",
    },
    // The same file name in both variants: 0010 is the El Torito patch of the
    // 2.9 series, so the 2.8 series skips it rather than give one change two
    // names.
    // Both series, one file name: ISO installs take bootmode and live from
    // the firmware that booted the media, and release the installer's DHCP
    // leases before the reboot. One patch, because the release is gated on
    // the live flag the bootmode part sets for interactive installs.
    Mirror {
        spec_patch: "0011-installer-ISO-installs-follow-the-boot-firmware-and-.patch",
        poi_remote_branch: "dcasota/fix/release-dhcp-leases-before-reboot",
    },
    // Both series: the installer initrd writes KEYMAP=@kernel, since it ships
    // no keymaps for systemd-vconsole-setup to load.
    Mirror {
        spec_patch: "0012-installer-initrd-keep-the-kernel-keymap.patch",
        poi_remote_branch: "dcasota/fix/initrd-vconsole-kernel-keymap",
    },
];

/// Normalise a `git format-patch` header to the shape the spec patches use, so
/// regenerating one does not churn the spec on every run.
fn stable_header(patch: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for (i, line) in patch.lines().enumerate() {
        if i == 0 && line.starts_with("From ") {
            out.push(
                "From 0000000000000000000000000000000000000000 Mon Sep 17 00:00:00 2001".into(),
            );
        } else if i < 6 && line.starts_with("Date: ") {
            out.push("Date: Mon, 31 Aug 2026 00:00:00 +0000".into());
        } else {
            out.push(line.to_string());
        }
    }
    let joined = out.join("\n");
    let body = joined.split("\n-- \n").next().unwrap_or(&joined).trim_end();
    format!("{body}\n")
}

pub struct MirrorState {
    pub spec_patch: String,
    pub branch: String,
    pub current: bool,
    pub detail: String,
}

/// Verify each spec patch still equals what the PUBLISHED POI branch produces.
///
/// Everything is taken from remote-tracking refs after a fetch: the whole point
/// is to prove that what is on the fork is what gets built, not whatever a local
/// working tree happens to hold.
pub fn verify_mirrors(cfg: &Config, photon_branch: &str) -> Result<Vec<MirrorState>, String> {
    let poi = &cfg.poi_tree;
    git(poi, &["fetch", "-q", "dcasota"])?;
    git(&cfg.photon_tree, &["fetch", "-q", "origin", photon_branch])?;

    let mut out = Vec::new();
    for m in &MIRRORS {
        let spec_rel = format!("SPECS/photon-os-installer/{}", m.spec_patch);
        let in_spec = git(
            &cfg.photon_tree,
            &["show", &format!("origin/{photon_branch}:{spec_rel}")],
        );
        let Ok(in_spec) = in_spec else {
            out.push(MirrorState {
                spec_patch: m.spec_patch.into(),
                branch: m.poi_remote_branch.into(),
                current: true,
                detail: "not carried by this variant".into(),
            });
            continue;
        };
        let range = format!("{}~1..{}", m.poi_remote_branch, m.poi_remote_branch);
        let generated = match git(poi, &["format-patch", "--stdout", &range]) {
            Ok(g) => stable_header(&g),
            Err(e) => {
                out.push(MirrorState {
                    spec_patch: m.spec_patch.into(),
                    branch: m.poi_remote_branch.into(),
                    current: false,
                    detail: format!("cannot read the published branch: {e}"),
                });
                continue;
            }
        };
        let same = stable_header(&in_spec) == generated;
        out.push(MirrorState {
            spec_patch: m.spec_patch.into(),
            branch: m.poi_remote_branch.into(),
            current: same,
            detail: if same {
                "matches the published branch".into()
            } else {
                "STALE - the spec carries an older copy than the fork".into()
            },
        });
    }
    Ok(out)
}

/// Does the embedded canister-equivalent patch still apply on top of `variant`?
///
/// It has to be tested in a throwaway worktree with the variant patch applied
/// first: the embedded patch's context lines carry the kernel Release the
/// variant patch produces, so checking it against the pristine tree would
/// always fail and checking it against a dirty tree would prove nothing.
///
/// Returns the measured reason either way - never a bare boolean - because the
/// failure an operator needs to act on ("the kernel moved, regenerate it") and
/// the one they do not ("no worktree could be created") read identically
/// otherwise.
pub fn embedded_applies_over(cfg: &Config, variant: &Path) -> (bool, String) {
    let tmp = match crate::safepath::private_tmp("shk-embcheck") {
        Ok(p) => p,
        Err(e) => return (false, e),
    };
    let tree = tmp.join("t");
    let rel = cfg.photon_tree.clone();

    let made = git(
        &rel,
        &[
            "worktree",
            "add",
            "-f",
            "-q",
            "--detach",
            &tree.to_string_lossy(),
            &format!("origin/{}", cfg.release),
        ],
    )
    .is_ok();
    let cleanup = |tree: &Path| {
        let _ = git(
            &rel,
            &["worktree", "remove", "--force", &tree.to_string_lossy()],
        );
        let _ = fs::remove_dir_all(&tmp);
    };
    if !made {
        cleanup(&tree);
        return (false, "could not create a worktree to test against".into());
    }
    if git(&tree, &["apply", &variant.to_string_lossy()]).is_err() {
        cleanup(&tree);
        return (false, "the variant patch itself did not apply".into());
    }

    let emb = tmp.join("canister-equivalent.patch");
    let aligned = crate::caneq::align_changelog_context(crate::buildmode::Embedded::CanisterEquivalent.patch(), &|f: &str| {
        fs::read_to_string(tree.join(f)).ok()
    });
    if fs::write(&emb, aligned).is_err() {
        cleanup(&tree);
        return (false, "could not stage the embedded patch".into());
    }
    let ok = git(&tree, &["apply", "--check", &emb.to_string_lossy()]).is_ok();
    let nevr = equivalent_kernel_nevr(cfg, variant).unwrap_or_else(|_| "unknown".into());
    cleanup(&tree);

    if ok {
        (
            true,
            format!(
                "layers on {}, kernel {nevr}",
                variant.file_name().unwrap_or_default().to_string_lossy()
            ),
        )
    } else {
        (
            false,
            format!(
                "no - the kernel moved under it; regenerate with \
                 `sharukhan canister-equivalent --out src/embedded/canister-equivalent.patch`"
            ),
        )
    }
}

/// Move every `linux-fips-canister` RPM that is not `want` out of the stage's
/// local repo, into `stage/canister-aside`. Returns what it moved.
///
/// The cascade's purge stage calls this through
/// `buildexec::purge_mismatched_canister`, for every canister mode. It once
/// had to be called before dispatching too, while every mode except
/// `--canister equivalent` still ran `runPh5_normal.sh`, which has no purge
/// stage (the cascade has built every mode since 2026-11-05). On 2026-09-11
/// the rule existed only in the cascade, so
/// the first prebuilt build after an equivalent run died exactly as it had
/// that morning:
///
///     error: Failed build dependencies:
///         linux-fips-canister = 6.12.60-18.2.ph5 is needed by linux-6.12.109-3.ph5.x86_64
///
/// because the equivalent run's own 6.12.107-14 canister was still sitting in
/// stage/RPMS, and the toolchain step installs BuildRequires by NAME, so tdnf
/// takes the newest across the local and published repos - and 6.12.107 beats
/// 6.12.60 on the first segment.
///
/// Moved, not deleted: a canister costs ~90 minutes to reproduce.
///
/// `want` holds every canister a kernel flavour of this build pins: from 5.0
/// subrelease 93 on linux (7.3) pins none and linux-esx (6.12) its own, and a
/// canister either flavour links is not mismatched.
pub fn vault_mismatched_canisters(stage: &Path, want: &[String]) -> Vec<String> {
    let aside = stage.join("canister-aside");
    let mut moved = Vec::new();
    // Only linux-fips-canister itself: a mismatched one outranks the pinned
    // one for an unversioned install by NAME. A kernel-scoped canister
    // (linux-fips-canister73) shares no name with it and stays.
    for p in find_files_rec(&stage.join("RPMS"), "linux-fips-canister-", ".rpm") {
        let name = p
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if want.iter().any(|w| name.contains(w.as_str())) {
            continue;
        }
        if fs::create_dir_all(&aside).is_err() {
            continue;
        }
        if fs::rename(&p, aside.join(&name)).is_ok() {
            moved.push(name);
        }
    }
    moved
}

/// The canister NEVR a build will actually consume: the spec's
/// `fips_canister_version` pin, read from the tree rather than written down.
/// The first flavour that pins one (`kernel_canister_pins`): linux's up to
/// 5.0 subrelease 92, where both flavours share a directory and a pin; from 93
/// on linux-esx's, because linux 7.3 links no canister.
pub fn spec_canister_pin(cfg: &Config) -> Option<String> {
    // Without a subrelease the single-source spec keeps both kernels' includes
    // and the first pin - the 6.1 kernel's - would win. No answer beats the
    // wrong kernel's canister.
    let subrelease = cfg.build_subrelease()?;
    let dirs = crate::specresolve::kernel_dirs(&cfg.photon_tree, Some(subrelease)).ok()?;
    kernel_canister_pins(&dirs, Some(subrelease)).into_iter().next()
}

/// The `fips_canister_version` pin of each kernel flavour, linux first,
/// without repeats; each flavour read from its own directory.
pub fn kernel_canister_pins(dirs: &crate::specresolve::KernelDirs, subrelease: Option<u32>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for flavour in ["linux", "linux-esx"] {
        let text = crate::specresolve::resolve(&crate::specresolve::dir_reader(dirs.dir(flavour)), &format!("{flavour}.spec"), subrelease);
        if let Some(pin) = text.as_deref().and_then(canister_pin_in) {
            if !out.contains(&pin) {
                out.push(pin);
            }
        }
    }
    out
}

/// The `%define fips_canister_version` value of a resolved spec.
///
/// Only a literal version is a pin. A spec whose only definition takes the
/// value from a build macro (SPECS/93/linux, 7.3: `%{fips_canister73_override}`,
/// set by phase B of a canister-equivalent build) pins no canister: there is
/// nothing published to name, and the macro text is not a version.
pub fn canister_pin_in(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| l.starts_with("%define fips_canister_version"))
        .filter_map(|l| l.split_whitespace().nth(2))
        .find(|v| !v.starts_with('%'))
        .map(str::to_string)
}

/// Whether `patch` applies to `base_ref` as committed, whatever state the
/// working tree is in.
///
/// doctor used to run `git apply --check` in the tree itself. A build leaves
/// SPECS patched, so straight after every build it reported both variant
/// patches as not applying - on 2026-09-13, minutes after they had built six
/// ISOs. A build resets SPECS to the release before applying, so the question
/// doctor has to answer is about the pristine ref, not the tree. A temporary
/// index answers it without checking out a second worktree.
pub fn applies_to_pristine(tree: &Path, base_ref: &str, patch: &Path) -> (bool, String) {
    // A private directory per call: unique without a counter, so parallel
    // tests never share an index.
    let index_dir = match crate::safepath::private_tmp("shk-pristine") {
        Ok(p) => p,
        Err(e) => return (false, e),
    };
    let index = index_dir.join("index");
    let run = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(tree)
            .args(args)
            .env("GIT_INDEX_FILE", &index)
            .output()
    };
    let patch_arg = patch.to_string_lossy().to_string();
    let verdict = match run(&["read-tree", base_ref]) {
        Err(e) => (false, format!("could not run git: {e}")),
        Ok(o) if !o.status.success() => (
            false,
            format!(
                "could not read {base_ref}: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ),
        ),
        Ok(_) => match run(&["apply", "--cached", "--check", &patch_arg]) {
            Err(e) => (false, format!("could not run git: {e}")),
            Ok(o) if o.status.success() => (
                true,
                format!(
                    "{} files, against pristine {base_ref}",
                    patched_files(patch)
                ),
            ),
            Ok(o) => (
                false,
                format!(
                    "no - does not apply to pristine {base_ref} ({}); regenerate with \
                     `sharukhan variant-patches`",
                    String::from_utf8_lossy(&o.stderr)
                        .lines()
                        .next()
                        .unwrap_or("")
                        .trim()
                ),
            ),
        },
    };
    let _ = fs::remove_dir_all(&index_dir);
    verdict
}

#[cfg(test)]
mod pristine_tests {
    use super::applies_to_pristine;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// A repo whose committed `origin/5.0` holds "x", with the working tree
    /// changed to "q" - the state a build leaves SPECS in.
    fn dirty_repo(tag: &str) -> PathBuf {
        let d = crate::safepath::test_base().join(format!("sk-pristine-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert!(git(&d, &["init", "-q"]));
        std::fs::write(d.join("a.txt"), "x\n").unwrap();
        assert!(git(&d, &["add", "a.txt"]));
        assert!(git(&d, &["commit", "-q", "-m", "base"]));
        assert!(git(&d, &["update-ref", "refs/remotes/origin/5.0", "HEAD"]));
        std::fs::write(d.join("a.txt"), "q\n").unwrap();
        d
    }

    fn write_patch(d: &Path, from: &str) -> PathBuf {
        let p = d.join("change.patch");
        std::fs::write(
            &p,
            format!("--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-{from}\n+y\n"),
        )
        .unwrap();
        p
    }

    #[test]
    fn a_patch_for_the_pristine_ref_applies_even_when_the_tree_is_dirty() {
        let d = dirty_repo("ok");
        let p = write_patch(&d, "x");
        // the old check, run in the tree, is the false alarm this replaces
        assert!(!git(&d, &["apply", "--check", &p.to_string_lossy()]));
        let (ok, why) = applies_to_pristine(&d, "origin/5.0", &p);
        let _ = std::fs::remove_dir_all(&d);
        assert!(ok, "{why}");
        assert_eq!(why, "1 files, against pristine origin/5.0");
    }

    #[test]
    fn a_patch_for_content_that_never_existed_does_not_apply() {
        // negative control: a check that always says "applies" passes the test above
        let d = dirty_repo("stale");
        let p = write_patch(&d, "z");
        let (ok, why) = applies_to_pristine(&d, "origin/5.0", &p);
        let _ = std::fs::remove_dir_all(&d);
        assert!(!ok);
        assert!(
            why.starts_with("no - does not apply to pristine origin/5.0"),
            "{why}"
        );
    }

    #[test]
    fn a_missing_base_ref_is_reported_not_passed() {
        let d = dirty_repo("noref");
        let p = write_patch(&d, "x");
        let (ok, why) = applies_to_pristine(&d, "origin/9.9", &p);
        let _ = std::fs::remove_dir_all(&d);
        assert!(!ok);
        assert!(why.starts_with("could not read origin/9.9"), "{why}");
    }
}

