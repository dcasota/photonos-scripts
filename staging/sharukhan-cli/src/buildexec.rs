//! The cascade, executed. This is `runPh5_normal.sh` and its four siblings,
//! natively.
//!
//! Every phase keeps the comment naming the failure it exists to prevent. That
//! prose is the reason those scripts grew to 915 lines and is the most
//! valuable thing in them - the code is mostly obvious, the scars are not.
//!
//! What is deliberately NOT reimplemented: `make`, `build.py`, `createrepo_c`.
//! The Photon build system is the system under test, and a reimplementation
//! would test a different builder than the one that ships.

use crate::buildmode::{
    BuildSpec, CanisterMode, Embedded, Fixup, ImgType, Injection, Stage, Subrelease, Tree,
};
use crate::sha256;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Ctx<'a> {
    pub spec: &'a BuildSpec,
    pub dry: bool,
    pub log: &'a mut dyn FnMut(&str),
}

impl Ctx<'_> {
    fn say(&mut self, s: &str) {
        (self.log)(s);
    }
    /// Announce and skip. A phase that does nothing must say why, or the next
    /// reader assumes it ran.
    fn skip(&mut self, phase: &str, why: &str) {
        (self.log)(&format!("  [skip] {phase}: {why}"));
    }
}

fn run(dir: &Path, prog: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(prog)
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| format!("running {prog}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    run(dir, "git", args)
}

fn ok(dir: &Path, prog: &str, args: &[&str]) -> bool {
    Command::new(prog)
        .args(args)
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// 1. sync
// ---------------------------------------------------------------------------

/// Clone what is missing, then bring both trees up to their branch.
///
/// `merge --autostash`, not `reset --hard`: the common tree carries ambient
/// host configuration (`build-config.json`, and on this host an untracked
/// `mc_pkg_build_options.json`) that is not reproduced by anything. A reset
/// would discard it silently.
///
/// Offline is not fatal. The scripts gate the whole sync block on a ping and
/// build against local state when it fails, because a build that is otherwise
/// ready should not be stopped by a flaky uplink.
pub fn sync(c: &mut Ctx) -> Result<(), String> {
    // Offline shows per tree: a failed fetch builds against local state
    // (below), and a tree that is missing cannot be built without its clone.
    for t in [Tree::Common, Tree::Release] {
        let dir = c.spec.tree(t);
        let branch = match t {
            Tree::Common => c.spec.common_branch.clone(),
            Tree::Release => c.spec.release.clone(),
        };
        // `.git` is a FILE in a linked worktree, not a directory, so testing
        // is_dir() there reports "not a repository" and the clone below then
        // fails on a non-empty destination. Ask git instead of guessing from
        // the layout.
        let is_repo = dir.is_dir() && ok(&dir, "git", &["rev-parse", "--is-inside-work-tree"]);
        if !is_repo {
            if c.dry {
                c.say(&format!("  would clone {} -> {}", branch, dir.display()));
                continue;
            }
            let remote = c.spec.remote.clone().ok_or_else(|| {
                format!("{} is missing and no remote is configured (MC_PHOTON_REMOTE) to clone it from", dir.display())
            })?;
            c.say(&format!("  cloning {branch} from {remote} -> {}", dir.display()));
            let parent = dir.parent().ok_or("tree has no parent directory")?;
            run(
                parent,
                "git",
                &[
                    "clone",
                    "--quiet",
                    "-b",
                    &branch,
                    &remote,
                    &dir.to_string_lossy(),
                ],
            )?;
        }
        if c.dry {
            c.say(&format!("  would sync {} ({branch})", dir.display()));
            continue;
        }
        if git(&dir, &["rev-parse", "--is-shallow-repository"])
            .unwrap_or_default()
            .trim()
            == "true"
        {
            c.say(&format!("  {branch}: unshallowing"));
            let _ = git(&dir, &["fetch", "--unshallow", "origin"]);
        }
        if git(&dir, &["fetch", "origin"]).is_err() {
            c.say(&format!(
                "  WARNING {branch}: fetch failed, building against local state"
            ));
            continue;
        }
        let behind = git(
            &dir,
            &["rev-list", "--count", &format!("HEAD..origin/{branch}")],
        )
        .unwrap_or_default()
        .trim()
        .to_string();
        if behind != "0" && !behind.is_empty() {
            c.say(&format!("  {branch}: {behind} commit(s) behind, merging"));
        }
        let head_before = git(&dir, &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
        let rewritten = !ok(&dir, "git", &["merge-base", "--is-ancestor", "HEAD", &format!("origin/{branch}")]);
        if rewritten && t == Tree::Release && c.spec.release_follows_rewrites {
            let only_old = git(&dir, &["rev-list", "--count", &format!("origin/{branch}..HEAD")]).unwrap_or_default();
            // the last build's variant patch is still on SPECS; the reset stage
            // restores it right after this one anyway
            reset(c)?;
            if let Err(e) = git(&dir, &["reset", "--keep", &format!("origin/{branch}")]) {
                return Err(format!(
                    "{branch}: the reviewed branch was rewritten and {} cannot follow it without overwriting uncommitted paths: {e}",
                    dir.display()
                ));
            }
            let head_after = git(&dir, &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
            c.say(&format!(
                "  {branch}: rewritten in review - {} -> {} ({} commit(s) only in the old history, reset --keep)",
                head_before.trim(),
                head_after.trim(),
                only_old.trim()
            ));
            continue;
        }
        if git(&dir, &["merge", "--autostash", &format!("origin/{branch}")]).is_err() {
            let _ = git(&dir, &["merge", "--abort"]);
            return Err(format!(
                "{branch}: cannot merge origin/{branch}. Resolve it first - a \
                 common/release version skew breaks the spec generator"
            ));
        }
        // `merge --autostash` exits 0 when the MERGE succeeded even if popping
        // the stash afterwards conflicted, so the exit code alone says nothing.
        // That happened on the 6.12.103 -> 6.12.107 sync: HEAD advanced, the
        // stashed SPECS edits collided with the rewritten kernel specs, and the
        // tree was left with UU paths. `git checkout -- SPECS` cannot restore an
        // unmerged path, so reset silently left them and the variant patch then
        // "did not apply" - a message that points at the patch when the fault is
        // a half-finished merge.
        let unmerged = git(&dir, &["ls-files", "-u"])
            .unwrap_or_default()
            .lines()
            .count();
        if unmerged > 0 {
            return Err(format!(
                "{branch}: the merge left {unmerged} unmerged path entr(ies) in {} - \
                 autostash could not be reapplied. Resolve or discard them \
                 (git reset HEAD -- SPECS && git checkout -- SPECS) before building; \
                 a stash entry is probably still listed.",
                dir.display()
            ));
        }
        let head = git(&dir, &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
        let dirty = git(&dir, &["status", "--porcelain"])
            .unwrap_or_default()
            .lines()
            .count();
        c.say(&format!(
            "  {branch}: {} -> {} ({dirty} uncommitted path(s)) at {}",
            head_before.trim(),
            head.trim(),
            dir.display()
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 2. reset
// ---------------------------------------------------------------------------

/// Restore the release tree's tracked files before any patch is applied.
///
/// Each variant patch must land on a PRISTINE tree. Applying on top of
/// whatever is there lets one variant's files survive into the next: after a
/// poi-2.8 build, 0003/0004/0005 were still on disk while the poi-latest spec
/// no longer referenced them, and Photon's own spec check failed the build with
/// "List of unused files".
///
/// Scoped to `SPECS` and `build-config.json`. NOT a blanket clean of the tree.
pub fn reset(c: &mut Ctx) -> Result<(), String> {
    let dir = c.spec.tree(Tree::Release);
    if c.dry {
        c.say("  would reset SPECS and build-config.json to HEAD");
        return Ok(());
    }
    let before = git(
        &dir,
        &["status", "--porcelain", "SPECS", "build-config.json"],
    )
    .unwrap_or_default()
    .lines()
    .count();
    // Unstage first. A path left in the index - staged, or unmerged after a
    // failed autostash pop - cannot be restored by `checkout --`, and the reset
    // then reports success while leaving the tree modified.
    let _ = git(
        &dir,
        &["reset", "-q", "HEAD", "--", "SPECS", "build-config.json"],
    );
    let _ = git(&dir, &["checkout", "--", "SPECS"]);
    let _ = git(&dir, &["clean", "-fdq", "SPECS"]);
    let _ = git(&dir, &["checkout", "--", "build-config.json"]);
    let after = git(
        &dir,
        &["status", "--porcelain", "SPECS", "build-config.json"],
    )
    .unwrap_or_default()
    .lines()
    .count();
    c.say(&format!(
        "  {} restored {before} dirty path(s) under SPECS + build-config.json; {after} remain",
        dir.display()
    ));
    // Anything left means the next phase applies a patch to a tree that is not
    // pristine, and the failure surfaces as "patch does not apply" - blaming
    // the patch for the tree's state.
    if after > 0 {
        return Err(format!(
            "{after} path(s) under SPECS are still modified after the reset; a variant \
             patch must land on a pristine tree. Inspect with `git -C {} status --porcelain SPECS`",
            dir.display()
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 3. inject
// ---------------------------------------------------------------------------

pub fn inject(c: &mut Ctx, i: &Injection) -> Result<(), String> {
    match i {
        Injection::TreePatch { tree, patch } => tree_patch(c, *tree, patch),
        Injection::Embed(e) => embedded_patch(c, *e),
        Injection::PinSubrelease(n) => pin_subrelease(c, *n),
        Injection::PkgBuildOptions { mode, nevr } => pkg_build_options(c, *mode, nevr.as_deref()),
        Injection::SpecFixup(f) => spec_fixup(c, *f),
        Injection::KernelConfig { arch, flavour } => kernel_config(c, arch, flavour),
        Injection::ReleaseBump { flavour } => release_bump(c, flavour),
        Injection::KernelPins { kernel, script } => kernel_pins(c, kernel, script),
    }
}

/// KDIR and KDIR_ESX for a pin script: the directories linux and linux-esx
/// are built from, relative to the tree (`specresolve::kernel_dirs`).
pub(crate) fn pin_kernel_dirs(tree: &Path, sub: Option<u32>) -> Result<(String, String), String> {
    let dirs = crate::specresolve::kernel_dirs(tree, sub)?;
    let rel = |p: &Path| p.strip_prefix(tree).map(|r| r.to_string_lossy().to_string()).unwrap_or_else(|_| p.to_string_lossy().to_string());
    Ok((rel(&dirs.linux), rel(&dirs.linux_esx)))
}

/// Source a derived kernel wrapper's pin script in the release tree, the way
/// the wrapper does it (`set -eu`, the same variables, the canister mode that
/// decides whether the FIPS series is enabled). Every line it prints is
/// logged; a non-zero exit stops the build.
fn kernel_pins(c: &mut Ctx, kernel: &str, script: &str) -> Result<(), String> {
    let tree = c.spec.tree(Tree::Release);
    let mode = c.spec.canister.as_str();
    if c.dry {
        c.say(&format!(
            "  would source the {kernel} wrapper pin script in {} (CANISTER_MODE={mode})",
            tree.display()
        ));
        return Ok(());
    }
    // the kernel spec directories the build itself uses, per flavour; the pin
    // script takes them as KDIR (linux) and KDIR_ESX (linux-esx) instead of
    // resolving them again. From 5.0 subrelease 93 on they differ.
    let (kdir, kdir_esx) = pin_kernel_dirs(&tree, build_subrelease(c, &tree))?;
    let file = c.spec.base_dir.join(format!(".sharukhan-pins-{kernel}.sh"));
    fs::write(&file, script).map_err(|e| format!("{}: {e}", file.display()))?;
    c.say(&format!(
        "  sourcing {} in {} (CANISTER_MODE={mode}, KDIR={kdir}{})",
        file.display(),
        tree.display(),
        if kdir_esx == kdir { String::new() } else { format!(", KDIR_ESX={kdir_esx}") }
    ));
    let out = Command::new("sh")
        .arg("-c")
        .arg("set -eu; . \"$1\"")
        .arg("sh")
        .arg(&file)
        .current_dir(&tree)
        .env("BASE_DIR", &c.spec.base_dir)
        .env("COMMON_BRANCH", &c.spec.common_branch)
        .env("RELEASE_BRANCH", &c.spec.release)
        .env("COMMON_DIR", c.spec.tree(Tree::Common))
        .env("CANISTER_MODE", mode)
        .env("KDIR", &kdir)
        .env("KDIR_ESX", &kdir_esx)
        .env("PIN_REQUIRE_KVER", "1")
        .output()
        .map_err(|e| format!("running the {kernel} pin script: {e}"))?;
    for l in String::from_utf8_lossy(&out.stdout)
        .lines()
        .chain(String::from_utf8_lossy(&out.stderr).lines())
    {
        c.say(&format!("    {l}"));
    }
    if !out.status.success() {
        return Err(format!(
            "the {kernel} wrapper pin script failed (exit {}); see the lines above",
            out.status.code().unwrap_or(-1)
        ));
    }
    prune_kernel_specs(c, kernel)
}

/// Run Photon's spec checker on `specs` (file names under SPECS/linux) in one
/// process. The checker caches its per-directory unused-file verdict, so a
/// spec checked after another one in the same run reports less: the pruning
/// runs it once per spec, and once over both as build.py does.
fn kernel_spec_check(c: &Ctx, tree: &Path, which: &[&str]) -> Result<(bool, Vec<PathBuf>, String), String> {
    let common = c.spec.tree(Tree::Common);
    let sub = crate::specresolve::tree_subrelease(tree)
        .ok_or_else(|| format!("{}/build-config.json has no photon-subrelease", tree.display()))?;
    // each spec from the directory its flavour is built from
    let specs = crate::specresolve::kernel_dirs(tree, Some(sub))?;
    // as build.py checks them: a parse matrix finding is a warning, not a refusal
    let mut args: Vec<std::ffi::OsString> = crate::specdata::checker_argv(&common.join("support/spec-checker/check_spec.py"));
    args.extend(["--subrelease".into(), sub.to_string().into()]);
    args.extend(which.iter().map(|w| specs.dir(w.trim_end_matches(".spec")).join(w).into_os_string()));
    let out = crate::builder::python_command(&common, &args, &mut |l| eprintln!("{l}"))?
        .output()
        .map_err(|e| format!("running the spec checker: {e}"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let prefixes: Vec<String> = specs.distinct().iter().map(|d| format!("{}/", d.display())).collect();
    let mut listed: Vec<PathBuf> = text
        .lines()
        .filter(|l| prefixes.iter().any(|p| l.starts_with(p.as_str())))
        .map(PathBuf::from)
        .collect();
    listed.sort();
    listed.dedup();
    Ok((out.status.success(), listed, text))
}

/// Make the kernel spec directory pass Photon's spec checker after the pins.
///
/// A profile's pins apply its kernel's patch set and leave the release's own
/// kernel patches behind: their PatchN/SourceN lines stay in the specs and
/// their files on disk, which build.py's checker rejects ("List of unused
/// files", "mentioned but unused") whenever make runs without a TTY. The
/// wrapper's own runs never reached the check; the cascade does. Nothing is
/// skipped here: exactly what the checker lists is pruned from this working
/// tree (the reset stage restores it), and the checker must then pass.
///
/// * a PatchN line naming a listed file is removed - the checker found it is
///   not applied;
/// * a SourceN line naming a listed file is removed only when nothing in the
///   spec refers to that Source; otherwise the build stops;
/// * a listed file that no spec line names any more is deleted.
fn prune_kernel_specs(c: &mut Ctx, kernel: &str) -> Result<(), String> {
    let tree = c.spec.tree(Tree::Release);
    let (mut lines_removed, mut files_removed) = (0usize, 0usize);
    for round in 1..=4 {
        // Per spec: what that spec's own run lists (its lines may go); the
        // combined run as build.py does it (only its verdict and files).
        let mut per_spec: Vec<(&str, Vec<PathBuf>)> = Vec::new();
        let mut listed: Vec<PathBuf> = Vec::new();
        let mut all_ok = true;
        for spec in ["linux.spec", "linux-esx.spec"] {
            let (ok, l, _) = kernel_spec_check(c, &tree, &[spec])?;
            all_ok &= ok;
            listed.extend(l.iter().cloned());
            per_spec.push((spec, l));
        }
        let (ok, l, text) = kernel_spec_check(c, &tree, &["linux.spec", "linux-esx.spec"])?;
        if round == 1 {
            for w in crate::specdata::checker_warnings(&text) {
                c.say(&format!("    check_spec advisory: {w}"));
            }
        }
        all_ok &= ok;
        listed.extend(l);
        listed.sort();
        listed.dedup();
        if all_ok {
            if round == 1 {
                c.say("  kernel specs pass the spec checker as pinned");
            } else {
                c.say(&format!(
                    "  pruned what the spec checker lists after the {kernel} pins: \
                     {lines_removed} spec line(s), {files_removed} file(s) from this working tree"
                ));
                c.say("  kernel specs pass the spec checker (each spec, and both together)");
            }
            return Ok(());
        }
        if listed.is_empty() {
            let (_, _, text) = kernel_spec_check(c, &tree, &["linux.spec", "linux-esx.spec"])?;
            for l in text.lines().filter(|l| !l.trim().is_empty()).take(40) {
                c.say(&format!("    {l}"));
            }
            return Err("the kernel specs fail the spec checker for a reason pruning cannot address".into());
        }
        let (l, f) = prune_listed(&tree, &per_spec, &listed)?;
        lines_removed += l;
        files_removed += f;
        if l == 0 && f == 0 {
            return Err(format!(
                "the spec checker still lists {} path(s) that pruning cannot remove",
                listed.len()
            ));
        }
    }
    Err("the kernel specs still fail the spec checker after 4 pruning rounds".into())
}

/// Remove what `listed` names: unapplied PatchN lines, unreferenced SourceN
/// lines, and files no spec line names any more. Returns (lines, files).
fn prune_listed(
    tree: &Path,
    per_spec: &[(&str, Vec<PathBuf>)],
    listed: &[PathBuf],
) -> Result<(usize, usize), String> {
    let specs = crate::specresolve::kernel_dirs(tree, crate::specresolve::tree_subrelease(tree))?;
    let (mut lines_removed, mut files_removed) = (0usize, 0usize);
    let mut texts: Vec<(PathBuf, String)> = Vec::new();
    for (f, own) in per_spec {
        // Only what THIS spec's run listed: a file both specs name but only
        // one applies stays in the other.
        let names: std::collections::BTreeSet<String> = own
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .collect();
        let p = specs.dir(f.trim_end_matches(".spec")).join(f);
        let t = fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        let mut keep = String::with_capacity(t.len());
        for line in t.split_inclusive('\n') {
            let l = line.trim_end();
            let tag = l.split(':').next().unwrap_or("");
            let is_patch = tag.starts_with("Patch") && tag[5..].chars().all(|x| x.is_ascii_digit());
            let is_source = tag.starts_with("Source") && tag[6..].chars().all(|x| x.is_ascii_digit()) && tag.len() > 6;
            let file = l.split_once(':').map(|(_, v)| v.trim()).unwrap_or("");
            let base = file.rsplit('/').next().unwrap_or("");
            if (is_patch || is_source) && names.contains(base) {
                if is_source {
                    let n = &tag[6..];
                    let used = t.contains(&format!("%{{SOURCE{n}}}")) || t.contains(&format!("%{{S:{n}}}"));
                    if used {
                        return Err(format!(
                            "{f}: {tag} ({base}) is reported unused by the spec checker but the spec \
                             refers to %{{SOURCE{n}}}; refusing to prune a contradiction"
                        ));
                    }
                }
                lines_removed += 1;
                continue;
            }
            keep.push_str(line);
        }
        texts.push((p, keep));
    }
    for (p, t) in &texts {
        fs::write(p, t).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    let still_named = |base: &str| {
        texts.iter().any(|(_, t)| {
            t.lines().any(|l| {
                let tag = l.split(':').next().unwrap_or("");
                (tag.starts_with("Patch") || tag.starts_with("Source"))
                    && l.split_once(':').map(|(_, v)| v.trim().rsplit('/').next() == Some(base)).unwrap_or(false)
            })
        })
    };
    for p in listed {
        let base = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if !still_named(&base) && p.is_file() {
            fs::remove_file(p).map_err(|e| format!("{}: {e}", p.display()))?;
            files_removed += 1;
        }
    }
    Ok((lines_removed, files_removed))
}

/// Build Hyper-V guest support into one flavour's kernel config.
///
/// The closure is computed from the config IN THIS TREE, so the symbols that
/// get raised are a property of what is actually there rather than of a table
/// someone wrote once. Every forced symbol is reported.
///
/// The merge here is textual, because the cascade has no prepared kernel tree
/// to run `olddefconfig` in. That is safe rather than hopeful: Photon's own
/// `check_for_config_applicability.inc` runs `olddefconfig` during `%prep` and
/// FAILS THE BUILD if the result is not a fixed point, so an inconsistent merge
/// cannot reach an ISO. (`sharukhan remaster` does the round trip up front, and
/// asserts it, because there the build is the expensive part.)
fn kernel_config(c: &mut Ctx, arch: &str, flavour: &str) -> Result<(), String> {
    use crate::kconfig;
    let tree = c.spec.tree(Tree::Release);
    let sr = match c.spec.subrelease {
        Subrelease::Pinned(n) => n,
        Subrelease::Mainline => crate::specresolve::tree_subrelease(&tree).unwrap_or(u32::MAX),
    };
    let a = crate::remaster::Arch::parse(arch)?;
    let path = crate::remaster::kernel::kernel_config_path(&tree, a, flavour, sr)?;
    c.say(&format!("  config: {}", path.display()));
    if c.dry {
        c.say(&format!(
            "  would build Hyper-V support into {flavour} for {arch}"
        ));
        return Ok(());
    }
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let cfg = kconfig::Kconfig::parse(&text);
    let forced =
        kconfig::dependency_closure(&cfg, kconfig::HYPERV_FRAGMENT, kconfig::HYPERV_EDGES)?;
    for f in &forced {
        c.say(&format!("    {}", f.line()));
    }
    let want = kconfig::expected_y(kconfig::HYPERV_FRAGMENT, &forced);
    let merged = kconfig::apply_to_config(&text, &want);
    fs::write(&path, &merged).map_err(|e| format!("{}: {e}", path.display()))?;
    // Read it back: a config that silently failed to land is invisible until
    // the kernel cannot find VMBus devices.
    let back = kconfig::Kconfig::parse(
        &fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?,
    );
    kconfig::assert_all_y(&back, &want)?;
    c.say(&format!(
        "  {} symbols =y in {} ({} raised by the closure)",
        want.len(),
        basename(&path),
        forced.len()
    ));
    Ok(())
}

/// Bump the flavour's Release so the Hyper-V kernel has its own NEVR.
fn release_bump(c: &mut Ctx, flavour: &str) -> Result<(), String> {
    let spec = kernel_dirs_of(c)?.spec(flavour);
    if !spec.is_file() {
        return Err(format!("{} does not exist", spec.display()));
    }
    let text = fs::read_to_string(&spec).map_err(|e| format!("{}: {e}", spec.display()))?;
    let Some((idx, line)) = text
        .lines()
        .enumerate()
        .find(|(_, l)| l.starts_with("Release:"))
    else {
        return Err(format!("no Release: line in {}", spec.display()));
    };
    let value = line["Release:".len()..].trim().to_string();
    // Idempotent: a resumed or repeated run must not bump it again, or the
    // Release climbs by one every time the cascade is re-entered.
    if value.contains(".azure") {
        c.say(&format!("  {flavour}: Release already {value}"));
        return Ok(());
    }
    let bumped = crate::remaster::kernel::bump_release(&value)?;
    if c.dry {
        c.say(&format!(
            "  would bump {flavour} Release {value} -> {bumped}"
        ));
        return Ok(());
    }
    let mut out = String::with_capacity(text.len() + 256);
    for (i, l) in text.lines().enumerate() {
        if i == idx {
            out.push_str(&format!("Release:        {bumped}\n"));
            continue;
        }
        out.push_str(l);
        out.push('\n');
    }
    fs::write(&spec, out).map_err(|e| format!("{}: {e}", spec.display()))?;
    c.say(&format!("  {flavour}: Release {value} -> {bumped}"));
    Ok(())
}

/// Apply a patch to one of the two trees.
///
/// Three outcomes, and the third is the one that matters: a patch that is
/// ALREADY applied is success, not failure. `sync`'s merge can legitimately
/// bring it in, and treating that as an error would stop a correct build.
fn tree_patch(c: &mut Ctx, tree: Tree, patch: &Path) -> Result<(), String> {
    let dir = c.spec.tree(tree);
    if !patch.is_file() {
        c.skip(
            &format!("patch[{}]", tree.as_str()),
            &format!("{} not present", patch.display()),
        );
        return Ok(());
    }
    if crate::build::is_empty_patch(patch) {
        c.skip(
            &format!("patch[{}]", tree.as_str()),
            &format!("{} is empty: the {} tree as it is (a baseline)", patch.display(), tree.as_str()),
        );
        return Ok(());
    }
    if c.dry {
        c.say(&format!(
            "  would apply {} to the {} tree",
            patch.display(),
            tree.as_str()
        ));
        return Ok(());
    }
    let p = patch.to_string_lossy().to_string();

    // Files the patch CREATES survive a `git checkout --` restore (they are
    // untracked), and `git apply` then refuses the whole patch with "already
    // exists in working directory". That used to be swallowed as a warning, so
    // the build silently shipped with no downstream fix at all.
    if let Ok(summary) = git(&dir, &["apply", "--summary", &p]) {
        for line in summary.lines() {
            if let Some(rest) = line.trim().strip_prefix("create mode ") {
                if let Some(f) = rest.split_whitespace().nth(1) {
                    let path = dir.join(f);
                    if path.is_file() && git(&dir, &["ls-files", "--error-unmatch", f]).is_err() {
                        let _ = fs::remove_file(&path);
                    }
                }
            }
        }
    }

    // Restore only the tracked files this patch touches. On the common tree a
    // blanket restore would destroy build-config.json and run-in-chroot.sh,
    // which are ambient configuration rather than build artifacts.
    if let Ok(stat) = git(&dir, &["apply", "--numstat", &p]) {
        for line in stat.lines() {
            if let Some(f) = line.split_whitespace().nth(2) {
                if git(&dir, &["ls-files", "--error-unmatch", f]).is_ok() {
                    let _ = git(&dir, &["checkout", "--", f]);
                }
            }
        }
    }

    // A common patch is generated against origin/<common branch>. A common
    // checkout on a branch that already carries part of it - the sans-snapshot
    // fix committed, check_spec not - neither takes the whole patch nor holds
    // all of it. Restore the files the patch touches to its base and apply it
    // whole. Written from `git show`, so the checkout's index is left alone.
    if tree == Tree::Common
        && git(&dir, &["apply", "--check", &p]).is_err()
        && git(&dir, &["apply", "--reverse", "--check", &p]).is_err()
    {
        let base = format!("origin/{}", c.spec.common_branch);
        if git(&dir, &["rev-parse", "--verify", "-q", &base]).is_ok() {
            if let Ok(stat) = git(&dir, &["apply", "--numstat", &p]) {
                for line in stat.lines() {
                    let Some(f) = line.split_whitespace().nth(2) else {
                        continue;
                    };
                    let out = Command::new("git")
                        .arg("-C")
                        .arg(&dir)
                        .args(["show", &format!("{base}:{f}")])
                        .output();
                    if let Ok(o) = out {
                        if o.status.success() {
                            let _ = fs::write(dir.join(f), &o.stdout);
                        }
                    }
                }
            }
            c.say(&format!(
                "  restored the files {} touches to {base}",
                basename(patch)
            ));
        }
    }

    let files = git(&dir, &["apply", "--numstat", &p])
        .unwrap_or_default()
        .lines()
        .count();
    let bytes = fs::metadata(patch).map(|m| m.len()).unwrap_or(0);
    if git(&dir, &["apply", "--check", &p]).is_ok() {
        git(&dir, &["apply", &p])?;
        c.say(&format!(
            "  applied {} to {} ({files} file(s), {bytes} bytes) in {}",
            basename(patch),
            tree.as_str(),
            dir.display()
        ));
        Ok(())
    } else if git(&dir, &["apply", "--reverse", "--check", &p]).is_ok() {
        c.say(&format!(
            "  {} already present in {}",
            basename(patch),
            tree.as_str()
        ));
        Ok(())
    } else {
        Err(format!(
            "{} does not apply to the {} tree and is not already applied. \
             Rebase it - the files it touches moved on. Building without it \
             would silently drop the fixes it carries.",
            basename(patch),
            tree.as_str()
        ))
    }
}

/// Apply a patch that is compiled into this binary.
///
/// Written to a temp file rather than piped to `git apply` on stdin, so a
/// failure names a path the operator can inspect. The patch itself cannot go
/// missing - that is the point of embedding it - but it CAN stop applying when
/// the tree moves, and then the message has to be actionable.
fn embedded_patch(c: &mut Ctx, e: Embedded) -> Result<(), String> {
    let dir = c.spec.tree(e.tree());
    if c.dry {
        c.say(&format!(
            "  would apply embedded {} to the {} tree",
            e.as_str(),
            e.tree().as_str()
        ));
        return Ok(());
    }
    // a private directory: the patch is left there for inspection when it
    // no longer applies, and nobody else can place or read anything in it
    let tmp_dir = crate::safepath::private_tmp("sharukhan-embedded")?;
    let tmp = tmp_dir.join(format!("{}.patch", e.as_str()));
    let text = match e {
        Embedded::CanisterEquivalent => {
            crate::caneq::align_changelog_context(e.patch(), &|f: &str| fs::read_to_string(dir.join(f)).ok())
        }
        _ => e.patch().to_string(),
    };
    fs::write(&tmp, text).map_err(|x| format!("{}: {x}", tmp.display()))?;
    let p = tmp.to_string_lossy().to_string();

    if let Ok(stat) = git(&dir, &["apply", "--numstat", &p]) {
        for line in stat.lines() {
            if let Some(f) = line.split_whitespace().nth(2) {
                if git(&dir, &["ls-files", "--error-unmatch", f]).is_ok()
                    && git(&dir, &["apply", "--reverse", "--check", &p]).is_ok()
                {
                    // Already applied and tracked: restoring would undo the
                    // variant patch underneath it, so leave the tree alone.
                    c.say(&format!(
                        "  embedded {} already present in {}",
                        e.as_str(),
                        e.tree().as_str()
                    ));
                    let _ = fs::remove_dir_all(&tmp_dir);
                    return Ok(());
                }
            }
        }
    }
    let r = if git(&dir, &["apply", "--check", &p]).is_ok() {
        git(&dir, &["apply", &p]).map(|_| ()).map_err(|x| x)
    } else if git(&dir, &["apply", "--reverse", "--check", &p]).is_ok() {
        c.say(&format!(
            "  embedded {} already present in {}",
            e.as_str(),
            e.tree().as_str()
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        return Ok(());
    } else {
        Err(format!(
            "embedded patch {} no longer applies to the {} tree. It layers on top of \
             the variant patch, so either that changed or the tree moved under both. \
             The patch is at {} for inspection.",
            e.as_str(),
            e.tree().as_str(),
            tmp.display()
        ))
    };
    match r {
        Ok(()) => {
            c.say(&format!(
                "  applied embedded {} to {}",
                e.as_str(),
                e.tree().as_str()
            ));
            let _ = fs::remove_dir_all(&tmp_dir);
            Ok(())
        }
        Err(x) => Err(x),
    }
}

fn basename(p: &Path) -> String {
    p.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("?")
        .to_string()
}

/// `common-branch-path` as the release tree's build-config.json must say it
/// for this layout: relative to the release tree, which the Makefile's
/// `pushd` resolves. A release branch with a slash in its name
/// (`experimental/systemd-262.2`) sits one directory deeper than the common
/// tree's sibling, so the tracked `../common` would miss it.
pub(crate) fn common_path_for(release: &str, common: &str) -> String {
    let depth = Path::new(release).components().filter(|c| matches!(c, std::path::Component::Normal(_))).count();
    format!("{}{common}", "../".repeat(depth))
}

/// Point the release tree's `common-branch-path` at the common tree this
/// build uses, when the tracked value resolves elsewhere. The reset restores
/// build-config.json first, so every run starts from the tracked value.
fn point_common_tree(c: &mut Ctx) -> Result<(), String> {
    let rel = c.spec.tree(Tree::Release);
    let cfg = rel.join("build-config.json");
    let want = common_path_for(&c.spec.release, &c.spec.common_branch);
    if c.dry {
        c.say(&format!("  would check common-branch-path resolves to {want}"));
        return Ok(());
    }
    let text = fs::read_to_string(&cfg).map_err(|e| format!("{}: {e}", cfg.display()))?;
    let mut v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", cfg.display()))?;
    let have = v.get("common-branch-path").and_then(|x| x.as_str()).map(str::to_string);
    let Some(have) = have else {
        return Ok(());
    };
    let common = c.spec.tree(Tree::Common);
    let resolves = |p: &str| -> Option<PathBuf> {
        let q = Path::new(p);
        let full = if q.is_absolute() { q.to_path_buf() } else { rel.join(q) };
        fs::canonicalize(full).ok()
    };
    let target = fs::canonicalize(&common).map_err(|e| format!("{}: {e}", common.display()))?;
    if resolves(&have).as_deref() == Some(target.as_path()) {
        return Ok(());
    }
    if resolves(&want).as_deref() != Some(target.as_path()) {
        return Err(format!("{}: common-branch-path {have:?} misses {}, and {want:?} does too", cfg.display(), common.display()));
    }
    v["common-branch-path"] = serde_json::Value::String(want.clone());
    let out = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())? + "\n";
    fs::write(&cfg, out).map_err(|e| format!("{}: {e}", cfg.display()))?;
    c.say(&format!("  common-branch-path {have:?} -> {want:?}: the release tree {} is {} level(s) below the build root", c.spec.release, want.matches("../").count()));
    Ok(())
}

/// Seed this build's stage from `gate` (see `BuildSpec::seed_from`).
fn seed_stage(c: &mut Ctx, gate: &Path) -> Result<(), String> {
    let rel = c.spec.tree(Tree::Release);
    if c.dry {
        c.say(&format!("  would seed the stage from {}", gate.display()));
        return Ok(());
    }
    let sub = crate::specresolve::tree_subrelease(&rel);
    let s = crate::baseline::seed(gate, &rel, sub, &rel.join("stage"))?;
    c.say(&format!(
        "  stage seeded from {}: {} RPM(s) linked, {} already there, {} not what the tree's specs produce, {} at the tree's NEVR built from other content, {} source(s) linked",
        gate.display(),
        s.linked,
        s.present,
        s.not_produced,
        s.other_content.len(),
        s.sources
    ));
    for n in &s.other_content {
        c.say(&format!("    not linked, other content at the tree's NEVR: {n}"));
    }
    crate::bootstrap::provide(&rel, &rel.join("stage"), &mut |l| c.say(l))?;
    Ok(())
}

/// Pin `photon-subrelease` in build-config.json.
///
/// This was two entire scripts - `runPh5_pinned90.sh` and
/// `runPh5_pinned91.sh` - differing in one integer.
fn pin_subrelease(c: &mut Ctx, n: u32) -> Result<(), String> {
    let cfg = c.spec.tree(Tree::Release).join("build-config.json");
    if c.dry {
        c.say(&format!("  would pin photon-subrelease to {n}"));
        return Ok(());
    }
    let text = fs::read_to_string(&cfg).map_err(|e| format!("{}: {e}", cfg.display()))?;
    let mut out = String::with_capacity(text.len());
    let mut hit = false;
    for line in text.lines() {
        if line.contains("\"photon-subrelease\"") {
            let indent: String = line.chars().take_while(|ch| ch.is_whitespace()).collect();
            let comma = if line.trim_end().ends_with(',') {
                ","
            } else {
                ""
            };
            out.push_str(&format!("{indent}\"photon-subrelease\": \"{n}\"{comma}\n"));
            hit = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !hit {
        return Err(format!("no photon-subrelease key in {}", cfg.display()));
    }
    fs::write(&cfg, out).map_err(|e| format!("{}: {e}", cfg.display()))?;
    c.say(&format!("  pinned photon-subrelease to {n}"));
    Ok(())
}

/// Which override macros the `linux` spec of this build reads.
///
/// `Classic`: canister_build / canister_stamp_real + fips_certified_override /
/// canister_equivalent + fips_canister_override (SPECS/92/linux and older).
///
/// `Scoped73`: SPECS/93/linux (7.3) reads kernel-scoped names
/// (canister73_stamp_real + fips_certified73_override, canister73_equivalent +
/// fips_canister73_override) and builds its canister by default. build.py keys
/// pkg-build-options by package name only, and from 5.0 subrelease 93 on
/// SPECS/92/linux builds a second `linux` (6.12) that must not receive the 7.3
/// canister's macros: under the classic names its phase B would require the
/// 7.3 canister.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CanisterDialect {
    Classic,
    Scoped73,
}

impl CanisterDialect {
    /// Read from the resolved `linux` spec text: the scoped dialect is the
    /// spec that tests `canister73_equivalent`.
    pub(crate) fn of_spec(text: &str) -> CanisterDialect {
        if text.lines().any(|l| l.trim() == "%if 0%{?canister73_equivalent}") {
            CanisterDialect::Scoped73
        } else {
            CanisterDialect::Classic
        }
    }
}

/// The dialect of the `linux` spec whose canister this build makes: the
/// canister kernel of the build's flavour (`canister_kernel_dir_for`). From
/// 5.0 subrelease 93 on that is SPECS/92/linux (6.12, classic) for a
/// linux-esx row and SPECS/93/linux (7.3.9, canister73) for a generic one.
///
/// Before subrelease 93 every linux spec is classic, so an unreadable spec
/// reads as classic there. From 93 on two specs build a `linux`, and the
/// wrong names would reach the other one: an unreadable spec is an error,
/// never a guess.
fn canister_dialect(c: &Ctx) -> Result<CanisterDialect, String> {
    let release = c.spec.tree(Tree::Release);
    let sub = build_subrelease(c, &release);
    let text = crate::specresolve::canister_kernel_dir_for(&release, sub, &c.spec.canister_flavour).and_then(|d| {
        let dir = release.join(&d);
        let read = crate::specresolve::dir_reader(&dir);
        let text = crate::specresolve::resolve(&read, "linux.spec", sub);
        text.ok_or_else(|| format!("{}/linux.spec cannot be resolved", dir.display()))
    });
    match (text, sub) {
        (Ok(t), _) => Ok(CanisterDialect::of_spec(&t)),
        (Err(e), Some(n)) if n >= 93 => Err(format!(
            "subrelease {n}: the canister macros depend on the linux spec, which cannot be read ({e})"
        )),
        (Err(_), _) => Ok(CanisterDialect::Classic),
    }
}

/// The rpm macros each canister mode hands linux (and, in phase B,
/// linux-esx) through pkg-build-options. One definition: the macro file and
/// the kernel store's key both read it.
pub(crate) fn pkg_build_macros(mode: CanisterMode, nevr: Option<&str>, dialect: CanisterDialect) -> Result<Vec<String>, String> {
    if dialect == CanisterDialect::Scoped73 {
        return Ok(match mode {
            // the 7.3 spec builds no canister unless asked (opt-in)
            CanisterMode::Prebuilt => vec![],
            CanisterMode::Build => vec!["canister73_build 1".into()],
            CanisterMode::Acvp | CanisterMode::Kat => {
                return Err(format!("{}: acvp_build and kat_build are not ported to the 7.3 kernel spec", mode.as_str()))
            }
            CanisterMode::EquivalentA => {
                let n = nevr.ok_or("equivalent-a without a NEVR")?;
                vec!["canister73_build 1".into(), "canister73_stamp_real 1".into(), format!("fips_certified73_override {n}")]
            }
            CanisterMode::EquivalentB => {
                let n = nevr.ok_or("equivalent-b without a NEVR")?;
                vec!["canister73_equivalent 1".into(), format!("fips_canister73_override {n}")]
            }
        });
    }
    Ok(match mode {
        CanisterMode::Prebuilt => vec![],
        CanisterMode::Build => vec!["canister_build 1".into()],
        CanisterMode::Acvp => vec!["acvp_build 1".into()],
        CanisterMode::Kat => vec!["kat_build 1".into()],
        CanisterMode::EquivalentA => {
            let n = nevr.ok_or("equivalent-a without a NEVR")?;
            vec![
                "canister_build 1".into(),
                "canister_stamp_real 1".into(),
                format!("fips_certified_override {n}"),
            ]
        }
        CanisterMode::EquivalentB => {
            let n = nevr.ok_or("equivalent-b without a NEVR")?;
            vec![
                "canister_equivalent 1".into(),
                format!("fips_canister_override {n}"),
            ]
        }
    })
}

/// Canister macros into `pkg-build-options`.
///
/// The path is RELATIVE and resolved by build.py against the common tree;
/// an absolute path is silently dropped and the macros never apply, which is a
/// failure that looks exactly like the macros not working.
///
/// ALWAYS written, including for `prebuilt`, where it writes an EMPTY macro
/// list. Skipping the write there would leave whatever the previous run put in
/// the file, so a prebuilt build following an equivalent one would silently
/// inherit `canister_equivalent 1` and link a canister it was never asked to.
///
/// `equivalent-a` writes `linux` ONLY. linux-esx hardcodes `canister_build 0`
/// and cannot create a canister, so giving it these macros would be a lie
/// about what that package does.
fn pkg_build_options(c: &mut Ctx, mode: CanisterMode, nevr: Option<&str>) -> Result<(), String> {
    let dir = c.spec.tree(Tree::Common).join("common/data");
    let out = dir.join("mc_pkg_build_options.json");
    if !dir.is_dir() {
        return Err(format!(
            "{} does not exist; build.py resolves pkg-build-options there",
            dir.display()
        ));
    }

    // prebuilt hands no macros in either dialect
    let dialect = if mode == CanisterMode::Prebuilt { CanisterDialect::Classic } else { canister_dialect(c)? };
    let macros = pkg_build_macros(mode, nevr, dialect)?;
    c.say(&format!("  linux spec macro dialect: {dialect:?}"));
    let pkgs: &[&str] = if mode == CanisterMode::EquivalentA {
        &["linux"]
    } else {
        &["linux", "linux-esx"]
    };

    let body = pkgs
        .iter()
        .map(|p| {
            let m = macros
                .iter()
                .map(|x| format!("                \"{x}\""))
                .collect::<Vec<_>>()
                .join(",\n");
            let m = if m.is_empty() { String::new() } else { format!("\n{m}\n            ") };
            format!(
                "        \"{p}\": {{\n            \"pullsources\": [],\n            \"macros\": [{m}]\n        }}"
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    let json = format!("{{\n{body}\n}}\n");

    c.say(&format!("  target: {}", out.display()));
    c.say(&format!(
        "  mode {}: {} package(s), {} macro(s)",
        mode.as_str(),
        pkgs.len(),
        macros.len()
    ));
    for p in pkgs {
        c.say(&format!("    {p}: [{}]", macros.join(", ")));
    }
    if c.dry {
        c.say("  (dry run: not written)");
        return Ok(());
    }
    fs::write(&out, &json).map_err(|e| format!("{}: {e}", out.display()))?;
    // Read it back. A macro file that silently failed to land is the failure
    // mode this phase exists to prevent, and it is invisible until the build
    // links the wrong canister hours later.
    let back = fs::read_to_string(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    if back != json {
        return Err(format!("{} did not read back as written", out.display()));
    }
    c.say(&format!("  wrote and verified {} bytes", json.len()));

    // Point build.py at it. It reads photon-build-param.pkg-build-options
    // from the common tree's build-config.json, by bare name under
    // common/data. This used to be left to whatever the tree held: the
    // host's /root/common still carried the name from earlier driver runs,
    // so the macros were honoured there - and silently ignored in a fresh
    // clone, where phase A then built linux as a canister CONSUMER.
    let cfg_path = c.spec.tree(Tree::Common).join("build-config.json");
    let text = fs::read_to_string(&cfg_path).map_err(|e| format!("{}: {e}", cfg_path.display()))?;
    let mut v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", cfg_path.display()))?;
    let name = "mc_pkg_build_options.json";
    let param = v
        .as_object_mut()
        .ok_or_else(|| format!("{} is not a JSON object", cfg_path.display()))?
        .entry("photon-build-param")
        .or_insert_with(|| serde_json::json!({}));
    let param = param
        .as_object_mut()
        .ok_or_else(|| format!("{}: photon-build-param is not an object", cfg_path.display()))?;
    let before = param.get("pkg-build-options").and_then(|x| x.as_str()).map(str::to_string);
    param.insert("pkg-build-options".into(), serde_json::Value::String(name.into()));
    let new = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())? + "\n";
    fs::write(&cfg_path, &new).map_err(|e| format!("{}: {e}", cfg_path.display()))?;
    // Prove what build.py will open, rather than trusting the write.
    let check: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&cfg_path).map_err(|e| format!("{}: {e}", cfg_path.display()))?,
    )
    .map_err(|e| format!("{}: {e}", cfg_path.display()))?;
    if check["photon-build-param"]["pkg-build-options"].as_str() != Some(name) {
        return Err(format!("{} does not name {name} after the write", cfg_path.display()));
    }
    c.say(&format!(
        "  {}: photon-build-param.pkg-build-options {} -> {name}",
        cfg_path.display(),
        before.as_deref().unwrap_or("(unset)")
    ));
    Ok(())
}

/// The host workarounds, each guarded by its own precondition.
///
/// The five scripts each carried a different subset - `run-in-chroot` fd 255
/// was in two of five, `createrepo_c` repair in two, `rpm 6.x` removal in
/// three - and none of that was a decision about the release. Every one of
/// these asks the tree whether it needs fixing.
fn spec_fixup(c: &mut Ctx, f: Fixup) -> Result<(), String> {
    let root = c.spec.tree(f.tree()).to_path_buf();
    let (rel, needle, from, to, note): (&str, &str, &str, &str, &str) = match f {
        Fixup::Python3PgoTestGenerators => (
            "SPECS/python3/python3.spec",
            "PROFILE_TASK",
            "%make_build",
            "%make_build PROFILE_TASK=\"-m test --pgo -x test_generators\"",
            "python3 PGO training runs test_generators, which hangs under WSL2",
        ),
        Fixup::SssdSerialMakeInstall => (
            "SPECS/sssd/sssd.spec",
            "%make_install %{?_smp_mflags}",
            "%make_install %{?_smp_mflags}",
            "%make_install",
            "sssd's parallel make install races with itself",
        ),
        Fixup::RunInChrootFd255 => (
            "support/package-builder/run-in-chroot.sh",
            "[ $fd -gt 2 ]",
            "[ $fd -gt 2 ] && exec",
            "[ $fd -gt 2 ] && [ $fd -ne 255 ] && exec",
            "run-in-chroot closes fd 255, which is bash's own terminal fd",
        ),
        Fixup::OpenJdkWsl2 => return openjdk_wsl2(c),
        Fixup::SpecBlankLines => return spec_blank_lines(c),
        Fixup::PackageBuilderInputsAtInfo => return builder_inputs_at_info(c),
    };
    // A spec fixup applies to every copy of the spec: the subrelease copies
    // (SPECS/90/python3) are what a pinned subrelease builds, and a fixup
    // that saw only SPECS/<pkg> left them broken.
    let paths: Vec<PathBuf> = match rel.strip_prefix("SPECS/") {
        Some(sub) => spec_copies(&root, sub),
        None => vec![root.join(rel)].into_iter().filter(|p| p.is_file()).collect(),
    };
    if paths.is_empty() {
        c.skip(f.as_str(), &format!("{} not in this tree", basename(Path::new(rel))));
        return Ok(());
    }
    let mut fixed = 0;
    for path in paths {
        let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        // The precondition, evaluated against THIS file. For the fd-255 fix
        // the marker is the unfixed form; for the others, the absence of the fix.
        let needed = match f {
            Fixup::Python3PgoTestGenerators => !text.contains(needle),
            Fixup::SssdSerialMakeInstall => text.contains(needle),
            Fixup::RunInChrootFd255 => text.contains(needle) && !text.contains("255"),
            _ => false,
        };
        if !needed {
            continue;
        }
        let shown = path.strip_prefix(&root).unwrap_or(&path).display().to_string();
        fixed += 1;
        if c.dry {
            c.say(&format!("  would fix {shown}: {note}"));
            continue;
        }
        fs::write(&path, text.replacen(from, to, 1)).map_err(|e| format!("{}: {e}", path.display()))?;
        c.say(&format!("  fixed {shown}: {note}"));
    }
    if fixed == 0 {
        c.skip(f.as_str(), "already correct in this tree");
    }
    Ok(())
}

/// The package builder's file that lists each build's installed set.
pub(crate) const INPUTS_RECORD_FILE: &str = "support/package-builder/PackageBuilder.py";
/// The line [`Fixup::PackageBuilderInputsAtInfo`] adds (after its indent).
const INPUTS_RECORD_LINE: &str = "self.logger.info(response)  # sharukhan: package-builder-inputs-at-info";

/// Where the package builder's final-build-inputs record stands in a
/// PackageBuilder.py.
#[derive(Debug, PartialEq)]
pub(crate) enum InputsRecord {
    /// the info record follows the listing
    AtInfo,
    /// the listing is there, unrecorded at info: the text with the record
    Fixable(String),
    /// the expected code is not there (or not exactly once)
    NotFound,
}

/// Find, by content, PackageBuilder's one listing of the sandbox's
/// installed set:
///
/// ```text
/// response = tdnf.run(
///     args=["list", "--installed", "--disablerepo=*", "-j"],
///     errMsg="Listing final build inputs",
/// )
/// inputRPMS = tdnf.processInstalled(response)
/// ```
///
/// TDNF.run logs that output at debug only (`logfn`: `self.logger.debug`).
/// The fixup adds one `self.logger.info(response)` right after it, at the
/// same indent, into the same per-build logger: the same text, at info.
pub(crate) fn inputs_record(text: &str) -> InputsRecord {
    const SHAPE: [&str; 5] = [
        "response = tdnf.run(",
        "args=[\"list\", \"--installed\", \"--disablerepo=*\", \"-j\"],",
        "errMsg=\"Listing final build inputs\",",
        ")",
        "inputRPMS = tdnf.processInstalled(response)",
    ];
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let at: Vec<usize> = (0..lines.len().saturating_sub(SHAPE.len() - 1))
        .filter(|&i| SHAPE.iter().enumerate().all(|(k, s)| lines[i + k].trim() == *s))
        .collect();
    let [i] = at[..] else {
        return InputsRecord::NotFound;
    };
    let last = i + SHAPE.len() - 1;
    if lines.get(last + 1).map(|l| l.trim()) == Some(INPUTS_RECORD_LINE) {
        return InputsRecord::AtInfo;
    }
    // the rest of the file must not carry the record elsewhere
    if text.contains(INPUTS_RECORD_LINE) {
        return InputsRecord::NotFound;
    }
    let l = lines[last];
    let indent = &l[..l.len() - l.trim_start().len()];
    let mut out = String::with_capacity(text.len() + 100);
    for (k, line) in lines.iter().enumerate() {
        out.push_str(line);
        if k == last {
            if !line.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&format!("{indent}{INPUTS_RECORD_LINE}\n"));
        }
    }
    InputsRecord::Fixable(out)
}

/// The text before [`Fixup::PackageBuilderInputsAtInfo`]: `text` with its
/// record line taken out, when that is exactly what the fixup added (the
/// fixup applied to the result gives `text` back). None otherwise.
pub(crate) fn undo_inputs_fixup(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let at: Vec<usize> = (0..lines.len()).filter(|&i| lines[i].trim() == INPUTS_RECORD_LINE).collect();
    let [i] = at[..] else { return None };
    let undone: String = lines.iter().enumerate().filter(|(k, _)| *k != i).map(|(_, l)| *l).collect();
    match inputs_record(&undone) {
        InputsRecord::Fixable(again) if again == text => Some(undone),
        _ => None,
    }
}

/// Whether the tree's PackageBuilder.py differs from HEAD by the inputs
/// fixup and nothing else: the fixup undone in memory is HEAD's blob.
pub(crate) fn inputs_fixup_only(tree: &Path) -> bool {
    let Ok(now) = fs::read_to_string(tree.join(INPUTS_RECORD_FILE)) else { return false };
    let Some(undone) = undo_inputs_fixup(&now) else { return false };
    let head = Command::new("git").arg("-C").arg(tree).args(["show", &format!("HEAD:{INPUTS_RECORD_FILE}")]).output();
    matches!(head, Ok(o) if o.status.success() && o.stdout == undone.as_bytes())
}

/// [`Fixup::PackageBuilderInputsAtInfo`]: logging only; no build input
/// changes. Without it (pattern not found) the package store is off for
/// the build ([`pkgstore_open`] checks the tree as the build runs it).
fn builder_inputs_at_info(c: &mut Ctx) -> Result<(), String> {
    let name = crate::buildmode::Fixup::PackageBuilderInputsAtInfo.as_str();
    let path = c.spec.tree(Tree::Common).join(INPUTS_RECORD_FILE);
    let Ok(text) = fs::read_to_string(&path) else {
        c.skip(name, "PackageBuilder.py not in this tree; the package store is off for this build");
        return Ok(());
    };
    match inputs_record(&text) {
        InputsRecord::AtInfo => c.skip(name, "already at info"),
        InputsRecord::NotFound => c.skip(
            name,
            "pattern not found (PackageBuilder's \"Listing final build inputs\" listing); the package store is off for this build",
        ),
        InputsRecord::Fixable(out) => {
            if c.dry {
                c.say(&format!("  would fix {INPUTS_RECORD_FILE}: log the final build inputs at info"));
            } else {
                fs::write(&path, out).map_err(|e| format!("{}: {e}", path.display()))?;
                c.say(&format!("  fixed {INPUTS_RECORD_FILE}: log the final build inputs at info (logging only)"));
            }
        }
    }
    Ok(())
}

/// `SPECS/<pkg>` and every `SPECS/<n>/<pkg>` of a tree, unnumbered first,
/// then by subrelease; whether they exist is the caller's question.
fn spec_dirs(root: &Path, pkg: &str) -> Vec<PathBuf> {
    let specs = root.join("SPECS");
    let mut nums: Vec<String> = fs::read_dir(&specs)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
                .collect()
        })
        .unwrap_or_default();
    nums.sort();
    std::iter::once(specs.join(pkg)).chain(nums.iter().map(|n| specs.join(n).join(pkg))).collect()
}

/// Every copy of `SPECS/<rel>` that exists (`rel` = `python3/python3.spec`).
fn spec_copies(root: &Path, rel: &str) -> Vec<PathBuf> {
    let (pkg, file) = rel.split_once('/').unwrap_or((rel, ""));
    spec_dirs(root, pkg).into_iter().map(|d| d.join(file)).filter(|p| p.is_file()).collect()
}

/// OpenJDK's configure detects "x86_64-pc-wsl" inside a WSL2 chroot and fails
/// with "Incorrect wsl1 installation"; `--build=` overrides the auto-detected
/// triplet. Its config.guess turns `*-linux-gnu` into `pc-wsl` when `uname -r`
/// says "microsoft", and the chroot shares the host's kernel.
///
/// Gated on the host actually being WSL2. On any other host the flag would be
/// a gratuitous spec edit, and the five scripts all carried this guard.
fn openjdk_wsl2(c: &mut Ctx) -> Result<(), String> {
    let wsl = fs::read_to_string("/proc/version")
        .map(|v| {
            let v = v.to_ascii_lowercase();
            v.contains("microsoft") || v.contains("wsl")
        })
        .unwrap_or(false);
    if !wsl {
        c.skip(
            "openjdk-wsl2-build-flag",
            "not a WSL host; the triplet is detected correctly",
        );
        return Ok(());
    }
    let sub = build_subrelease(c, &c.spec.tree(Tree::Release));
    openjdk_build_flag(c, cascade_arch(), sub)
}

/// The architecture the cascade builds for. It is the host's by
/// construction: build.rs refuses a request for any other architecture
/// before the cascade starts, and emulated media (aarch64 on x86_64) take
/// their own build path, which must apply this fixup with its own target
/// arch (`openjdk_build_flag` takes it as an argument for that reason).
fn cascade_arch() -> &'static str {
    std::env::consts::ARCH
}

/// Gives every openjdk spec of both trees `--build=<arch>-unknown-linux-gnu`,
/// the subrelease copies (SPECS/90/openjdk) included: subrelease 90 builds
/// openjdk21 0.0.1 from source, which Broadcom does not publish. A spec that
/// already names a different `--build=` triplet is corrected.
///
/// A spec that runs configure without the anchor line is an error only when
/// it builds at `sub` (it would fail hours in); one that does not build there
/// is only reported.
fn openjdk_build_flag(c: &mut Ctx, arch: &str, sub: Option<u32>) -> Result<(), String> {
    let flag = format!("--build={arch}-unknown-linux-gnu");
    let mut done = 0;
    let mut unanchored = Vec::new();
    for tree in [Tree::Release, Tree::Common] {
        let root = c.spec.tree(tree).to_path_buf();
        for dir in spec_dirs(&root, "openjdk") {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            entries.sort();
            for path in entries {
                let name = path.file_name().and_then(|x| x.to_str()).unwrap_or("");
                if !(name.starts_with("openjdk") && name.ends_with(".spec")) {
                    continue;
                }
                let Ok(text) = fs::read_to_string(&path) else {
                    continue;
                };
                if !text.contains("sh ./configure") || text.contains(&flag) {
                    continue;
                }
                let shown = path.strip_prefix(&root).unwrap_or(&path).display().to_string();
                let out = match wrong_build_flag(&text) {
                    Some(wrong) => text.replace(&wrong, &flag),
                    None => text.replace(
                        "--disable-warnings-as-errors\n",
                        &format!("--disable-warnings-as-errors \\\n    {flag}\n"),
                    ),
                };
                if out == text {
                    let active = match (text.lines().find_map(|l| l.trim().strip_prefix("%global build_if").map(str::trim)), sub) {
                        (Some(expr), Some(n)) => crate::sync::eval_build_if(expr, n).unwrap_or(true),
                        _ => true,
                    };
                    if active {
                        unanchored.push(shown);
                    } else {
                        c.say(&format!(
                            "  warning: {shown} runs configure without a `--disable-warnings-as-errors` line for {flag}; \
                             it does not build at this subrelease"
                        ));
                    }
                    continue;
                }
                done += 1;
                if c.dry {
                    c.say(&format!("  would set {flag} in {shown}"));
                    continue;
                }
                fs::write(&path, out).map_err(|x| format!("{}: {x}", path.display()))?;
                c.say(&format!("  fixed {shown}: {flag} for WSL2"));
            }
        }
    }
    // A spec this build compiles without the anchor would fail exactly as
    // before, hours into the build: say so now.
    if !unanchored.is_empty() {
        return Err(format!(
            "openjdk-wsl2-build-flag: {} run configure without a `--disable-warnings-as-errors` line to \
             append {flag} to; configure would detect pc-wsl on this host",
            unanchored.join(", ")
        ));
    }
    if done == 0 {
        c.skip(
            "openjdk-wsl2-build-flag",
            "already correct in every openjdk spec",
        );
    }
    Ok(())
}

/// The first `--build=<triplet>` token of a spec, when it has one.
fn wrong_build_flag(text: &str) -> Option<String> {
    let i = text.find("--build=")?;
    let tok: String = text[i..].chars().take_while(|ch| !ch.is_whitespace() && *ch != '\\' && *ch != '"' && *ch != '\'').collect();
    Some(tok)
}

/// Photon's spec checker rejects consecutive blank lines as a formatting error,
/// and a formatting error fails the whole build long before anything compiles.
fn spec_blank_lines(c: &mut Ctx) -> Result<(), String> {
    let path = c
        .spec
        .tree(Tree::Release)
        .join("SPECS/91/python3-setuptools/python3-setuptools.spec");
    if !path.is_file() {
        c.skip(
            "spec-consecutive-blank-lines",
            "python3-setuptools spec not in this tree",
        );
        return Ok(());
    }
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let has_double = text
        .lines()
        .collect::<Vec<_>>()
        .windows(2)
        .any(|w| w[0].trim().is_empty() && w[1].trim().is_empty());
    if !has_double {
        c.skip("spec-consecutive-blank-lines", "no consecutive blank lines");
        return Ok(());
    }
    if c.dry {
        c.say("  would collapse consecutive blank lines in python3-setuptools.spec");
        return Ok(());
    }
    let mut out = String::with_capacity(text.len());
    let mut prev_blank = false;
    for line in text.lines() {
        let blank = line.trim().is_empty();
        if !(blank && prev_blank) {
            out.push_str(line);
            out.push('\n');
        }
        prev_blank = blank;
    }
    fs::write(&path, out).map_err(|e| format!("{}: {e}", path.display()))?;
    c.say("  collapsed consecutive blank lines in python3-setuptools.spec");
    Ok(())
}

/// Make sure every declared source archive is present and matches its checksum.
///
/// Three failure modes, all seen:
///
///  - a spec's url points at `invisible-island.net/.../current/`, which 404s
///    the moment a dated snapshot is superseded (ncurses-6.5-20250816.tgz).
///    The Broadcom photon_sources mirror keeps every historical archive, so it
///    is always tried as a second candidate.
///  - `wget -O target` TRUNCATES the target before the request, so a 404 leaves
///    a zero-byte file that poisons the SOURCES cache for every later build.
///    Downloads go to a temp file and are moved only once validated.
///  - a cached archive whose checksum no longer matches is often still correct
///    in the common tree's cache, so that is checked before re-downloading.
///  - a fresh build root (a kernel-profile build) has no SOURCES at all, and an
///    upstream that has gone away (rpcbind-1.3.1, pgbouncer-1.26.0) is not on
///    the mirror either, while the configured build root holds verified copies.
///    Every local cache (`local_source_caches`) is tried before the network,
///    and a copy counts only when its sha512 is the declared one.
/// Photon's source mirror: the second place an archive is fetched from when
/// its declared upstream url fails.
pub(crate) const SOURCES_MIRROR: &str = "https://packages.broadcom.com/photon/photon_sources/1.0";

/// The SOURCES caches an archive may be restored from, other than `dest`:
/// this build's common tree, then the configured build root's release and
/// common trees (a kernel-profile build runs in its own root beside them).
pub fn local_source_caches(dest: &Path, common: &Path, cfg: &crate::config::Config) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = vec![
        common.join("stage/SOURCES"),
        cfg.build_root.join(&cfg.release).join("stage/SOURCES"),
        cfg.build_root.join(&cfg.build_common).join("stage/SOURCES"),
    ];
    let same = |a: &Path, b: &Path| a == b || matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y);
    let mut out: Vec<PathBuf> = Vec::new();
    for p in v.drain(..) {
        if !same(&p, dest) && !out.iter().any(|o| same(o, &p)) {
            out.push(p);
        }
    }
    out
}

pub fn sources(c: &mut Ctx) -> Result<(), String> {
    let dest = c.spec.tree(Tree::Release).join("stage/SOURCES");
    let backup = c.spec.tree(Tree::Common).join("stage/SOURCES");
    // the configured build root as the environment gives it, not this build's own
    let caches = local_source_caches(&dest, &c.spec.tree(Tree::Common), &crate::config::Config::load());
    let specs = c.spec.tree(Tree::Release).join("SPECS");
    if !specs.is_dir() {
        c.skip("sources", "no SPECS tree yet");
        return Ok(());
    }
    if c.dry {
        c.say("  would verify every declared source archive and fetch what is missing");
        return Ok(());
    }
    fs::create_dir_all(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;

    let (mut checked, mut restored, mut fetched, mut failed) = (0u32, 0u32, 0u32, 0u32);
    for cfg in crate::build::find_files_rec(&specs, "config", ".yaml") {
        for (archive, url, sha) in declared_sources(&cfg) {
            checked += 1;
            let target = dest.join(&archive);
            if target.is_file() {
                if sha.is_empty() {
                    continue; // cached, nothing to validate against
                }
                if sha512(&target).as_deref() == Some(sha.as_str()) {
                    continue;
                }
                c.say(&format!("  sha512 mismatch for {archive}"));
                let b = backup.join(&archive);
                if b.is_file() && sha512(&b).as_deref() == Some(sha.as_str()) {
                    if fs::copy(&b, &target).is_ok() {
                        c.say(&format!("  restored {archive} from the common cache"));
                        restored += 1;
                        continue;
                    }
                }
                let _ = fs::remove_file(&target);
            }
            // a verified local copy before the network
            if !sha.is_empty() {
                if let Some(b) = caches.iter().map(|d| d.join(&archive)).find(|b| b.is_file() && sha512(b).as_deref() == Some(sha.as_str())) {
                    let tmp = dest.join(format!("{archive}.tmp"));
                    let _ = fs::remove_file(&tmp);
                    if fs::copy(&b, &tmp).is_ok() && sha512(&tmp).as_deref() == Some(sha.as_str()) && fs::rename(&tmp, &target).is_ok() {
                        c.say(&format!("  restored {archive} from {} (sha512 verified)", b.parent().map(|p| p.display().to_string()).unwrap_or_default()));
                        restored += 1;
                        continue;
                    }
                    let _ = fs::remove_file(&tmp);
                }
            }
            let mirror = format!("{SOURCES_MIRROR}/{archive}");
            let mut got = false;
            for src in [url.as_str(), mirror.as_str()] {
                if src.is_empty() {
                    continue;
                }
                let tmp = dest.join(format!("{archive}.tmp"));
                let _ = fs::remove_file(&tmp);
                if !ok(&dest, "wget", &["-q", src, "-O", &tmp.to_string_lossy()]) {
                    let _ = fs::remove_file(&tmp);
                    continue;
                }
                if tmp.metadata().map(|m| m.len() == 0).unwrap_or(true) {
                    let _ = fs::remove_file(&tmp);
                    continue;
                }
                if !sha.is_empty() && sha512(&tmp).as_deref() != Some(sha.as_str()) {
                    c.say(&format!(
                        "  checksum mismatch for fetched {archive}, discarding"
                    ));
                    let _ = fs::remove_file(&tmp);
                    continue;
                }
                if fs::rename(&tmp, &target).is_ok() {
                    c.say(&format!("  fetched {archive}"));
                    fetched += 1;
                    got = true;
                    break;
                }
            }
            if !got {
                c.say(&format!(
                    "  WARNING: could not obtain {archive} from any source"
                ));
                failed += 1;
            }
        }
    }
    c.say(&format!(
        "  sources: {checked} declared, {restored} restored, {fetched} fetched, {failed} unresolved"
    ));
    Ok(())
}

/// `(archive, url, sha512)` for every source declared in a `config.yaml`.
///
/// The keys are `archive`, `url` and `archive_sha512sum` - verified against the
/// real files, not assumed. An earlier version of this parser looked for
/// `file:`/`sha512:` and returned NOTHING from every config.yaml in the tree,
/// which would have made the whole sources phase a silent no-op whose only
/// symptom is a 404 hours later.
///
/// Parsed directly rather than through python+pyyaml: the shape is a flat list
/// under `sources:` and three string fields, and the entries are `- archive:`
/// with the rest indented beneath.
pub(crate) fn declared_sources(cfg: &Path) -> Vec<(String, String, String)> {
    let Ok(text) = fs::read_to_string(cfg) else {
        return Vec::new();
    };
    let mut out: Vec<(String, String, String)> = Vec::new();
    let mut cur: Option<(String, String, String)> = None;
    let mut in_sources = false;
    // Which field is waiting for its value on the following line, if any.
    let mut pending: Option<u8> = None;
    // Indentation of a real source item. Nested lists inside an entry -
    // license_manual_review carries one - also begin with "- ", and treating
    // those as new sources splits an entry in two: the archive lands on the
    // first half and the url on a second that has no archive and is dropped.
    // A real item sits at exactly one indent level, and its fields two deeper.
    let mut item_indent: Option<usize> = None;

    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('-');
        if !indented {
            // A new top-level key ends the sources block.
            if let Some(c) = cur.take() {
                out.push(c);
            }
            in_sources = t.starts_with("sources:");
            item_indent = None;
            pending = None;
            continue;
        }
        if !in_sources {
            continue;
        }
        // `- archive: x` starts a new entry; the rest of its fields follow
        // indented beneath it.
        let indent = line.len() - line.trim_start().len();
        let is_item = t.starts_with("- ") && item_indent.map(|i| indent == i).unwrap_or(true);
        if is_item {
            item_indent.get_or_insert(indent);
        }
        // Fields belong to the item directly, not to anything nested deeper.
        let field_indent = item_indent.map(|i| i + 2);
        let at_field_level = is_item || field_indent.map(|f| indent == f).unwrap_or(false);
        let kv = t.trim_start_matches("- ").trim();
        if is_item {
            if let Some(c) = cur.take() {
                out.push(c);
            }
            cur = Some((String::new(), String::new(), String::new()));
            pending = None;
        }
        // A continuation value sits DEEPER than field level - the key is at
        // field level and its scalar on the next, more-indented line. So this
        // is checked before the field-level gate, or glibc's sha512 and
        // cri-tools' url are both discarded as "nested".
        if let (Some(field), Some(fi)) = (pending, field_indent) {
            if indent > fi && cur.is_some() && (!kv.contains(':') || kv.starts_with("http")) {
                let e = cur.as_mut().unwrap();
                let v = kv.trim().trim_matches('"').trim_matches('\'').to_string();
                match field {
                    0 => e.0 = v,
                    1 => e.1 = v,
                    _ => e.2 = v,
                }
                pending = None;
                continue;
            }
        }
        if !at_field_level {
            pending = None;
            continue;
        }
        let Some(e) = cur.as_mut() else {
            pending = None;
            continue;
        };
        let val = |v: &str| v.trim().trim_matches('"').trim_matches('\'').to_string();

        // A key whose value is empty carries it on the NEXT, more-indented
        // line - plain YAML, and used in this tree: glibc puts its
        // archive_sha512sum there, cri-tools its url. Reading only the key line
        // silently loses both, and a lost sha512 means an archive that is never
        // validated.
        // archive_sha512sum before archive: the longer key is a prefix match of
        // the shorter one otherwise.
        let (field, v) = if let Some(v) = kv.strip_prefix("archive_sha512sum:") {
            (2u8, v)
        } else if let Some(v) = kv.strip_prefix("archive:") {
            (0u8, v)
        } else if let Some(v) = kv.strip_prefix("url:") {
            (1u8, v)
        } else {
            continue;
        };
        if v.trim().is_empty() {
            pending = Some(field);
        } else {
            match field {
                0 => e.0 = val(v),
                1 => e.1 = val(v),
                _ => e.2 = val(v),
            }
        }
    }
    if let Some(c) = cur.take() {
        out.push(c);
    }
    // An entry with no archive name is not a source.
    out.retain(|(a, _, _)| !a.is_empty());
    out
}

fn sha512(p: &Path) -> Option<String> {
    run(Path::new("/"), "sha512sum", &[&p.to_string_lossy()])
        .ok()
        .and_then(|o| o.split_whitespace().next().map(|s| s.to_string()))
}

/// Report the subrelease the tree will actually build at.
///
/// Not decorative: `photon-subrelease` selects which SPECS/<n>/ overlay wins,
/// and the snapshot list pins the remote package repository the build falls
/// back to (common 9c623e1611: enforced at every subrelease unless
/// SKIP_SNAPSHOT is set; before, never at the mainline one). A build
/// that silently runs at a different subrelease than the operator believes
/// produces packages from a different overlay - which is how a SELinux
/// expectation was once written against the wrong one.
fn report_subrelease(c: &mut Ctx) -> Result<(), String> {
    let cfg = c.spec.tree(Tree::Release).join("build-config.json");
    let Ok(text) = fs::read_to_string(&cfg) else {
        c.skip("subrelease", "no build-config.json yet");
        return Ok(());
    };
    let field = |k: &str| -> Option<String> {
        let pat = format!("\"{k}\"");
        text.lines().find(|l| l.contains(&pat)).and_then(|l| {
            l.split(':').nth(1).map(|v| {
                v.trim()
                    .trim_end_matches(',')
                    .trim()
                    .trim_matches('"')
                    .to_string()
            })
        })
    };
    let sub = field("photon-subrelease").unwrap_or_else(|| "?".into());
    let main = field("photon-mainline").unwrap_or_else(|| sub.clone());
    c.say(&format!(
        "  upstream photon-subrelease: {sub} (mainline: {main})"
    ));
    let common_cfg = fs::read_to_string(c.spec.tree(Tree::Common).join("build-config.json")).unwrap_or_default();
    c.say(&format!("  {}", snapshot_line(&text, &common_cfg, &sub)));
    // In a dry run the pin was deliberately not written, so reading the
    // unpinned value is the correct observation rather than a fault.
    if let Subrelease::Pinned(n) = c.spec.subrelease {
        if !c.dry && sub != n.to_string() {
            return Err(format!(
                "asked for subrelease {n} but build-config.json says {sub} - the pin \
                 did not take, and the build would use the wrong SPECS overlay"
            ));
        }
    }
    Ok(())
}

/// What build.py does with snapshots (common 9c623e1611): the release
/// tree's `package-repo-snapshot-file-url` if it has one, else the common
/// tree's, with SUBRELEASE replaced; it pins only the remote package
/// repository (priority 90), the stage's own RPMs (priority 10) still win.
pub fn snapshot_line(release_cfg: &str, common_cfg: &str, sub: &str) -> String {
    let url = |text: &str| -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(text).ok()?;
        v["photon-build-param"]["package-repo-snapshot-file-url"].as_str().map(str::to_string).filter(|s| !s.is_empty())
            .or_else(|| v["package-repo-snapshot-file-url"].as_str().map(str::to_string).filter(|s| !s.is_empty()))
    };
    match url(release_cfg).or_else(|| url(common_cfg)) {
        Some(u) => format!("snapshot: remote fallbacks pinned to {} (unless SKIP_SNAPSHOT=1)", u.replace("SUBRELEASE", sub)),
        None => "snapshot: no package-repo-snapshot-file-url in build-config.json - build.py refuses to build unless SKIP_SNAPSHOT=1".to_string(),
    }
}

// ---------------------------------------------------------------------------
// 4. preflight
// ---------------------------------------------------------------------------

/// Checks that must happen BEFORE hours are spent, not after.
///
/// The POI image check is the reason this phase exists: ISO assembly calls
/// `file` inside the composer image, and an image without it fails in
/// generateInitrd() - after every package has already been rebuilt. The
/// composer is the variant's own installer (`poiimage.rs`), not whatever
/// `photon/installer:latest` holds; it is built here from the tree's
/// installer spec, which the injections have already patched, unless the
/// caller built it first.
pub fn preflight(c: &mut Ctx) -> Result<(), String> {
    let stage = c.spec.tree(Tree::Release).join("stage");
    if c.dry {
        c.say("  would build/prove the composer image, check createrepo_c and disk headroom");
        return Ok(());
    }
    let k = kernel_dirs_of(c)?;
    c.say(&format!("  kernel specs: {}", k.linux.display()));
    if k.linux_esx != k.linux {
        c.say(&format!("  kernel specs of linux-esx: {}", k.linux_esx.display()));
    }
    let tag = match &c.spec.poi_image {
        Some(t) => t.clone(),
        None => {
            let spec_dir = c.spec.tree(Tree::Release).join("SPECS/photon-os-installer");
            let sources = [stage.join("SOURCES"), c.spec.tree(Tree::Common).join("stage/SOURCES")];
            let work = c.spec.base_dir.join(".sharukhan-poi-image");
            let base = crate::poiimage::base_ref();
            let mut lines = Vec::new();
            let r = crate::poiimage::ensure(&spec_dir, &sources, &work, &base, &mut |l| {
                lines.push(l.to_string())
            });
            for l in lines {
                c.say(&format!("  {l}"));
            }
            r?.tag
        }
    };
    c.say(&format!("  checking the composer {tag} carries a `file` binary"));
    if !ok(Path::new("/"), "docker", &["image", "inspect", &tag])
        || !ok(
            Path::new("/"),
            "docker",
            &["run", "--rm", "--entrypoint", "/bin/sh", &tag, "-c", "command -v file"],
        )
    {
        return Err(format!(
            "{tag} is missing or has no 'file' binary. ISO assembly would fail in \
             generateInitrd() AFTER every package has been rebuilt - aborting now instead."
        ));
    }
    let before = crate::poiimage::point_build_config(&c.spec.tree(Tree::Common), &tag)?;
    c.say(&format!(
        "  POI image ok; photon-build-param.poi-image {} -> {tag}",
        before.as_deref().unwrap_or("(unset)")
    ));
    c.say("  checking createrepo_c");
    if !ok(Path::new("/"), "createrepo_c", &["--version"]) {
        return Err(
            "createrepo_c is broken on this host, so the build cannot create \
             the local repo. It is usually a glib mismatch; fix the host first."
                .into(),
        );
    }
    c.say("  createrepo_c ok");
    // A stopped build leaves its sandboxes, mounts and all; they are this
    // stage's own and count against its headroom. The make step cleans them,
    // but after this check, so one stopped build (21 GB of sandboxes in the
    // subrelease-91 stage, 2026-12-04) refused every build after it. Cleaned
    // here first, only when no process runs inside the stage.
    if stage.join("photonroot").is_dir() && processes_rooted_under(&stage).is_empty() {
        c.say("  cleaning sandboxes left by an earlier run before measuring headroom");
        clean_sandboxes(c, &stage);
    }
    check_headroom(c, &stage)
}

/// Free space on the two filesystems this build actually writes to.
///
/// This used to run `df -h /` and PRINT the answer. It was described as a
/// check in the dry run and in the build-mode plan (specs/archive/build-mode-plan-2026-09.md), and it never compared the
/// number to anything, so it could not fail - and it looked at the wrong
/// filesystem anyway. The stage is on `/`; the ISO is delivered to
/// `output_dir`, which on this host is `/mnt/c/photon-mc/iso-cache` - a
/// different mount, and the one that is nearly full. Running out there
/// happens at the END of the compose, wasting the whole build, which is
/// precisely what a preflight exists to prevent.
///
/// The numbers, so the next person can argue with them rather than guess:
///
///   stage    a full build's stage measured 67 GB, and an incremental one
///            still writes the kernel and its 582 MB debuginfo, so 20 GB is
///            the floor at which a compose is likely to survive
///   output   a full ISO is 3.9 GB and a minimal one 0.6 GB; require 3x, so
///            the existing copy, the new one and the temp all fit
fn check_headroom(c: &mut Ctx, stage: &Path) -> Result<(), String> {
    for (label, path, need) in [
        ("stage", stage.to_path_buf(), STAGE_MIN_GB),
        (
            "output",
            c.spec.output_dir.clone(),
            output_need_gb(c.spec.img),
        ),
    ] {
        let Some(avail) = avail_gb(&path) else {
            c.say(&format!(
                "  [skip] {label} headroom: cannot stat {}",
                path.display()
            ));
            continue;
        };
        if avail < need {
            return Err(format!(
                "{label} filesystem ({}) has {avail} GB free, below the {need} GB this \
build needs. A compose that runs out here fails at the END, after hours. Free \
space first - and note that {} holds the only prebuilt ISOs that exist, which \
cannot be rebuilt while the canister pin is unpublished",
                path.display(),
                c.spec.output_dir.display()
            ));
        }
        c.say(&format!(
            "  {label} headroom: {avail} GB free on {} (need {need})",
            path.display()
        ));
    }
    Ok(())
}

/// A full build's stage measured 67 GB; an incremental one still writes the
/// kernel and its 582 MB debuginfo. 20 GB is the floor at which a compose is
/// likely to survive.
const STAGE_MIN_GB: u64 = 20;

/// A full ISO is 3.9 GB and a minimal one 0.6 GB. Require 3x, so the existing
/// copy, the new one and the temp all fit.
fn output_need_gb(img: crate::buildmode::ImgType) -> u64 {
    use crate::buildmode::ImgType;
    match img {
        ImgType::MinimalIso | ImgType::BasicIso => 3,
        _ => 12,
    }
}

/// Free gibibytes on the filesystem holding `path`, or None if df cannot say.
///
/// `--output=avail` with `-BG` gives whole gibibytes and one number to parse,
/// rather than a human-readable string that needs a unit-suffix parser.
fn avail_gb(path: &Path) -> Option<u64> {
    let p = path.to_string_lossy().to_string();
    let out = run(Path::new("/"), "df", &["-BG", "--output=avail", &p]).ok()?;
    out.lines()
        .nth(1)?
        .trim()
        .trim_end_matches('G')
        .parse::<u64>()
        .ok()
}

// ---------------------------------------------------------------------------
// 5. purge
// ---------------------------------------------------------------------------

/// Remove artifacts that would silently win over what this build produces.
///
/// A stale RPM is worse than a missing one: tdnf picks the highest release it
/// can see, so a months-old package quietly lands on the ISO and the run
/// reports a verdict for code nobody is shipping.
/// The error a phase B reports when the canister it was planned on did not
/// survive the purge; build::resolve answers it with phase A.
pub const LOCAL_CANISTER_GONE: &str = "LOCAL_CANISTER_GONE";

pub fn purge(c: &mut Ctx) -> Result<(), String> {
    let stage = c.spec.tree(Tree::Release).join("stage");
    if c.dry {
        subrelease_preview(c, &stage)?;
        // Name the phase-A kernels explicitly. A dry run that says only
        // "would purge stale RPMs" hides the single most destructive thing
        // this phase does, and the operator cannot check it before it runs.
        // --compose-only does not purge the kernels at all: it PROVES the
        // ones in the stage are phase B's and keeps them. Saying otherwise
        // here described the most destructive thing this phase can do to a
        // run that will not do it, and a reader checking the plan before
        // spending two hours would have concluded the flag was broken.
        if c.spec.compose_only {
            c.say(
                "  would keep the kernels already in the stage and PROVE they are phase B's, rather than purging and rebuilding them",
            );
            if let Some(nevr) = c.spec.canister_nevr.as_deref() {
                c.say(&format!(
                    "  would require every linux* RPM to postdate linux-fips-canister-{nevr}, and refuse the build if any does not"
                ));
            }
            c.say("  would purge stale sandboxes, SRPMs, logs and shadowing RPMs");
            return Ok(());
        }
        if let (CanisterMode::EquivalentB, Some(nevr)) =
            (c.spec.canister, c.spec.canister_nevr.as_deref())
        {
            // Must apply the SAME rule the real purge applies, including the
            // per-flavour NEVRs - listing only the canister-NEVR matches would
            // hide every linux-esx RPM the purge is about to delete, which is
            // how this message came to under-report in the first place.
            let flavours = kernel_flavour_nevrs(c);
            let doomed: Vec<String> =
                crate::build::find_files_rec(&stage.join("RPMS"), "linux", ".rpm")
                    .iter()
                    .map(|p| basename(p))
                    .filter(|n| crate::build::doomed_before_phase_b(n, nevr, &flavours))
                    .collect();
            c.say(&format!(
                "  would remove {} phase-A kernel RPM(s), keeping linux-fips-canister-{nevr}",
                doomed.len()
            ));
            for n in &doomed {
                c.say(&format!("    - {n}"));
            }
        }
        c.say("  would purge stale sandboxes, SRPMs, logs and shadowing RPMs");
        slot_enter(c, &stage);
        return Ok(());
    }
    c.say(&format!("  stage: {}", stage.display()));
    // The kernel slot first: kernels of another build class leave the stage
    // before any purge reasons about what is in it.
    slot_enter(c, &stage);
    // Then what another subrelease built, before any purge below can mistake
    // the mainline's output for a stale copy and delete it.
    subrelease_enter(c, &stage)?;
    if c.spec.compose_only {
        // Do not purge the kernels - prove they are the ones we want to keep.
        // They were filed in the store when phase B built them.
        slot_restore(c, &stage);
        assert_phase_b_kernels(c, &stage)?;
    } else {
        purge_phase_a_kernels(c, &stage);
    }
    purge_toolchain_blockers(c, &stage)?;
    purge_mismatched_canister(c, &stage);
    purge_shadowing_rpms(c, &stage);
    purge_rebuilt_content(c, &stage);
    purge_leftover_isos(c, &stage);
    purge_iso_workdirs(c, &stage);
    let n = purge_corrupt_rpms(c, &stage);
    c.say(&format!("  corrupted RPMs removed: {n}"));
    // Last, against the stage as the build will see it: the toolchain part of
    // the key is what is left after every purge above.
    if !c.spec.compose_only {
        slot_restore(c, &stage);
    }
    // A phase B planned on a canister already in the stage needs it to have
    // survived the purges above; nothing adds one before make.
    if let (CanisterMode::EquivalentB, true, Some(nevr)) = (c.spec.canister, c.spec.canister_from_stage, c.spec.canister_nevr.as_deref()) {
        if crate::canister::local_canister(&stage.join("RPMS"), nevr).is_none() {
            return Err(format!(
                "{LOCAL_CANISTER_GONE}: linux-fips-canister-{nevr} was planned from the stage, and the purge removed it (see above): phase A has to build it"
            ));
        }
    }
    clean_sandboxes(c, &stage);
    for sub in ["SRPMS", "LOGS"] {
        let d = stage.join(sub);
        if d.is_dir() {
            let mut n = 0;
            if let Ok(rd) = fs::read_dir(&d) {
                for e in rd.flatten() {
                    let p = e.path();
                    let r = if p.is_dir() {
                        fs::remove_dir_all(&p)
                    } else {
                        fs::remove_file(&p)
                    };
                    if r.is_ok() {
                        n += 1;
                    }
                }
            }
            if n > 0 {
                c.say(&format!("  cleaned {n} stale {sub} entr(ies)"));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// the kernel slot (see kernelslot.rs)
// ---------------------------------------------------------------------------

fn slot_store_root(c: &Ctx) -> PathBuf {
    crate::kernelslot::store_root(&c.spec.base_dir, &c.spec.release)
}

fn slot_families(c: &Ctx) -> std::collections::BTreeSet<String> {
    let release = c.spec.tree(Tree::Release);
    crate::kernelslot::kernel_families(&kernel_dirs_checked(c), build_subrelease(c, &release))
}

/// The rule that decides which stage RPMs are the kernels this equivalent
/// phase produces: the phase-B purge's own (`doomed_before_phase_b`).
fn slot_build_nevr(c: &mut Ctx) -> Box<dyn Fn(&str) -> bool> {
    match (c.spec.canister.needs_nevr(), c.spec.canister_nevr.clone()) {
        (true, Some(nevr)) => {
            let flavours = kernel_flavour_nevrs(c);
            Box::new(move |n: &str| crate::build::doomed_before_phase_b(n, &nevr, &flavours))
        }
        _ => Box::new(|_: &str| false),
    }
}

/// Take every kernel of another build class out of the stage, and return
/// this class's parked ones.
fn slot_enter(c: &mut Ctx, stage: &Path) {
    let class = crate::kernelslot::class_of(c.spec.canister.as_str()).to_string();
    let fams = slot_families(c);
    if fams.is_empty() {
        c.say("  kernel slot: the kernel specs declare no package here; nothing to sort");
        return;
    }
    let root = slot_store_root(c);
    let at_nevr = slot_build_nevr(c);
    let dry = c.dry;
    let mut lines = Vec::new();
    crate::kernelslot::enter(stage, &root, &class, &fams, &*at_nevr, dry, &mut |l| {
        lines.push(l.to_string())
    });
    for l in lines {
        c.say(&l);
    }
}

/// The inputs this equivalent phase's kernels are built from.
fn slot_inputs(c: &Ctx, stage: &Path) -> Option<crate::kernelslot::Inputs> {
    let release = c.spec.tree(Tree::Release);
    let patches: Vec<(&str, &str)> = c
        .spec
        .injections
        .iter()
        .filter_map(|i| match i {
            Injection::Embed(e) => Some((e.as_str(), e.patch())),
            _ => None,
        })
        .collect();
    // as pkg_build_options: prebuilt hands no macros in either dialect
    let dialect = if c.spec.canister == CanisterMode::Prebuilt { CanisterDialect::Classic } else { canister_dialect(c).ok()? };
    let macros = pkg_build_macros(c.spec.canister, c.spec.canister_nevr.as_deref(), dialect).ok()?;
    crate::kernelslot::inputs(
        &kernel_dirs_checked(c),
        build_subrelease(c, &release),
        &patches,
        c.spec.canister_nevr.as_deref(),
        c.spec.canister.as_str(),
        &macros,
        std::env::consts::ARCH,
        stage,
    )
}

/// Put back the stored output of this equivalent phase when every input is
/// identical; otherwise say what moved, and let the build make it.
fn slot_restore(c: &mut Ctx, stage: &Path) {
    if !c.spec.canister.needs_nevr() || c.dry {
        return;
    }
    let mode = c.spec.canister.as_str();
    let Some(inp) = slot_inputs(c, stage) else {
        c.say(&format!(
            "  kernel store: the {mode} inputs cannot be read (kernel specs or toolchain); no reuse, the build makes them"
        ));
        return;
    };
    let root = slot_store_root(c);
    let key = inp.key[..12].to_string();
    let mut lines = Vec::new();
    let r = crate::kernelslot::restore(&root, &inp, stage, &mut |l| lines.push(l.to_string()));
    for l in lines {
        c.say(&l);
    }
    match r {
        crate::kernelslot::Restore::Reused(rels) => {
            c.say(&format!(
                "  kernel store: REUSED {} {mode} RPM(s) under key {key} - kernel spec content, \
embedded patches, canister version, macros and toolchain identical; every file verified \
byte-identical by sha256:",
                rels.len()
            ));
            for r in rels {
                c.say(&format!("    + {r}"));
            }
        }
        crate::kernelslot::Restore::Miss(why) => {
            c.say(&format!("  kernel store: no {mode} RPMs stored under key {key}; the build makes them, because:"));
            for w in why {
                c.say(&format!("    - {w}"));
            }
        }
        crate::kernelslot::Restore::Refused(why) => c.say(&format!(
            "  kernel store: REFUSED the stored {mode} RPMs under key {key}: {why}. The entry \
is discarded and the build makes them again"
        )),
    }
}

/// After a successful build: file an equivalent phase's output under the key
/// its purge computed, and record every kernel left in the stage under the
/// class that put it there.
fn slot_after(c: &mut Ctx) {
    if c.dry {
        return;
    }
    let stage = c.spec.tree(Tree::Release).join("stage");
    let root = slot_store_root(c);
    let mode = c.spec.canister;
    let mut lines = Vec::new();
    let mut say = |l: &str| lines.push(l.to_string());
    match (mode, c.spec.canister_nevr.clone()) {
        (CanisterMode::EquivalentA | CanisterMode::EquivalentB, Some(nevr)) => {
            let at_nevr = slot_build_nevr(c);
            let rpms = crate::kernelslot::stage_rpms(&stage);
            let kernels: Vec<PathBuf> = rpms
                .iter()
                .filter(|(_, p)| at_nevr(&basename(p)))
                .map(|(_, p)| p.clone())
                .collect();
            let canister: Vec<PathBuf> = rpms
                .iter()
                .map(|(_, p)| p.clone())
                .filter(|p| {
                    let n = basename(p);
                    crate::canister::is_canister_family(&n) && n.contains(&format!("-{nevr}."))
                })
                .collect();
            // Phase A's deliverable is the canister; its kernels are purged by
            // phase B and only recorded, so no later build mistakes them for
            // another class's. Phase B's deliverable is its kernels.
            let (keep, rest) = if mode == CanisterMode::EquivalentA {
                (canister, kernels)
            } else {
                (kernels, Vec::new())
            };
            match crate::kernelslot::store(&root, mode.as_str(), &stage, &keep, &mut say) {
                Ok(_) => {}
                Err(e) => say(&format!(
                    "  kernel store: not stored ({e}); the next {} build makes them again",
                    mode.as_str()
                )),
            }
            let rels: Vec<String> = rest
                .iter()
                .filter_map(|p| p.strip_prefix(stage.join("RPMS")).ok())
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            crate::kernelslot::record(&stage, &rels, crate::kernelslot::EQUIVALENT, "-", &mut say);
        }
        _ => {
            let fams = slot_families(c);
            let class = crate::kernelslot::class_of(mode.as_str()).to_string();
            crate::kernelslot::record_unrecorded(&stage, &fams, &class, &mut say);
        }
    }
    for l in lines {
        c.say(&l);
    }
}

/// Move aside any `linux-fips-canister` RPM in the stage that is not the one
/// this build is supposed to consume.
///
/// `purge_shadowing_rpms` cannot catch this. It compares a stage RPM against
/// the Version-Release of the spec that produces it, and the canister's spec is
/// `linux.spec` - so with linux.spec at 6.12.107-13, a canister RPM at
/// 6.12.107-11 is *older* and looks perfectly fine. The version that matters
/// for the canister is not linux.spec's: it is the `fips_canister_version`
/// pin, which is a different version line entirely (6.12.60-*).
///
/// Why a mismatch is fatal rather than merely untidy: the toolchain step
/// installs BuildRequires by NAME, not by NEVR
/// (`ToolChainUtils._installExtraToolchainRPMS` -> `packages.append(package)`),
/// and `stage/RPMS` is a repo at higher precedence than the published one. So
/// tdnf resolves `linux-fips-canister` to whatever is newest across both, and
/// `6.12.107-11` beats the pinned `6.12.60-18.2` on the first version segment.
/// rpmbuild then evaluates the real `BuildRequires: linux-fips-canister =
/// 6.12.60-18.2.ph5`, finds 6.12.107-11 installed, and fails:
///
///     error: Failed build dependencies:
///         linux-fips-canister = 6.12.60-18.2.ph5 is needed by linux-6.12.107-13.ph5.x86_64
///
/// That is how the 2026-09-11 prebuilt rebuild died. It had been invisible for
/// as long as the stage happened to hold a kernel at the release the specs
/// asked for, because then no kernel was rebuilt and no BuildRequires was ever
/// resolved; upstream moving 6.12.107-8 -> -11 forced the rebuild and exposed
/// it. The canister left in the stage was a locally built equivalent from an
/// earlier `--canister equivalent` run at a kernel level that no longer exists.
///
/// Moved, not deleted: a canister costs ~90 minutes to reproduce, and phase B
/// of an equivalent build legitimately consumes a local one. The NEVR this
/// build wants is `c.spec.canister_nevr` when set (equivalent phase B overrides
/// the pin with `-D fips_canister_version`), otherwise the pin as written in
/// the spec.
fn purge_mismatched_canister(c: &mut Ctx, stage: &Path) {
    let release_tree = c.spec.tree(Tree::Release);
    // every flavour's pin, each from its own directory: from 5.0 subrelease
    // 93 on linux (7.3) pins none and linux-esx (6.12) its own
    let spec_pins = kernel_dirs_of(c)
        .map(|d| crate::build::kernel_canister_pins(&d, build_subrelease(c, &release_tree)))
        .unwrap_or_default();
    // Classic: phase B of an equivalent build overrides the pin with -D
    // fips_canister_override, so canister_nevr is the truth when it is set,
    // and the published canister is moved aside. Scoped73 (a generic row from
    // 93 on): only the 7.3.9 linux links canister_nevr (linux-fips-canister73,
    // outside the vault's family); the 6.12 linux and linux-esx still link
    // their published pin, so that one stays.
    let scoped = c.spec.canister != CanisterMode::Prebuilt && matches!(canister_dialect(c), Ok(CanisterDialect::Scoped73));
    let want = mismatch_wanted(spec_pins, c.spec.canister_nevr.clone(), scoped);
    // No pin readable means no rule to apply. Never guess, and above all
    // never move a canister on a guess.
    if want.is_empty() {
        return;
    }
    let wanted = want.join(", ");
    if c.dry {
        for p in crate::build::find_files_rec(&stage.join("RPMS"), "linux-fips-canister-", ".rpm") {
            let name = basename(&p);
            if !want.iter().any(|w| name.contains(w.as_str())) {
                c.say(&format!(
                    "  would move aside {name}: not the pinned canister {wanted}"
                ));
            }
        }
        return;
    }
    for m in crate::build::vault_mismatched_canisters(stage, &want) {
        c.say(&format!(
            "  moved aside {m}: the build consumes linux-fips-canister-{wanted}, and a \
mismatched canister in the stage outranks the pinned one for an unversioned tdnf install"
        ));
    }
}

/// The canister versions the stage may hold (`purge_mismatched_canister`).
fn mismatch_wanted(spec_pins: Vec<String>, canister_nevr: Option<String>, scoped73: bool) -> Vec<String> {
    match canister_nevr {
        Some(w) if !scoped73 => vec![w],
        Some(w) => {
            let mut want = spec_pins;
            if !want.contains(&w) {
                want.push(w);
            }
            want
        }
        None => spec_pins,
    }
}

/// The kernel RPMs phase A left behind, which phase B must never ship.
///
/// Phase A builds `linux` with `canister_build 1`: that kernel PRODUCES the
/// canister object, it does not link against it. Phase B builds the same NEVR
/// with `canister_usage 1`, and the two are indistinguishable by name. So if
/// phase A's output is still in `stage/RPMS`, build.py sees the NEVR already
/// built, skips it, and the ISO ships a kernel that never consumed the
/// canister at all - passing every build check and failing only at runtime
/// attestation, if anyone thinks to look.
///
/// The canister RPM itself is the one thing that MUST survive: it is phase A's
/// deliverable and phase B's input.
///
/// The legacy script path carried this rule (`build::purged_before_phase_b`);
/// the cascade did not, and a dry run on 2026-09-03 found phase A's eight
/// kernel RPMs sitting in the stage with nothing scheduled to remove them.
fn purge_phase_a_kernels(c: &mut Ctx, stage: &Path) {
    let CanisterMode::EquivalentB = c.spec.canister else {
        return;
    };
    let flavours = kernel_flavour_nevrs(c);
    let Some(nevr) = c.spec.canister_nevr.as_deref() else {
        return;
    };
    let mut n = 0;
    for p in crate::build::find_files_rec(&stage.join("RPMS"), "linux", ".rpm") {
        let name = basename(&p);
        let doomed = crate::build::doomed_before_phase_b(&name, nevr, &flavours);
        if doomed && fs::remove_file(&p).is_ok() {
            c.say(&format!("  removed phase-A kernel {name}"));
            n += 1;
        }
    }
    c.say(&format!(
        "  phase-A kernel RPMs removed: {n}, keeping linux-fips-canister-{nevr}"
    ));
}

/// Prove every kernel in the stage POSTDATES the canister, or refuse.
///
/// `--compose-only` exists because rebuilding an image must not cost a kernel
/// rebuild: the kernels are already linked against the canister and verified,
/// and `purge` would delete them for the sake of a 25-minute recompose. But
/// skipping the purge is exactly how an ISO ships a canister-CREATING kernel,
/// so the skip has to be earned rather than asserted by a flag.
///
/// The discriminator is in the artifacts, not in bookkeeping. Phase A builds
/// the canister as a SUBPACKAGE of the kernel, so a phase-A kernel and the
/// canister come out of one rpmbuild and carry the same BUILDTIME. A phase-B
/// kernel is a separate, later build - hours later - and links the canister
/// that already existed. So:
///
///     kernel BUILDTIME > canister BUILDTIME   =>  it could only be phase B
///     kernel BUILDTIME <= canister BUILDTIME  =>  it is phase A, or predates
///                                                 the canister entirely
///
/// Measured on the real artifacts: canister 18:56, both kernels 21:18.
///
/// A failure here is an ERROR, never a silent fallback to purging. If the
/// stage is not in the state the operator believes it is in, the honest answer
/// is to stop and say so - falling back would turn a 25-minute recompose into
/// a surprise three-hour one, and falling through would ship the wrong kernel.
fn assert_phase_b_kernels(c: &mut Ctx, stage: &Path) -> Result<(), String> {
    let Some(nevr) = c.spec.canister_nevr.as_deref() else {
        return Err("--compose-only needs MC_CANISTER_NEVR to identify the canister".into());
    };
    let rpms = stage.join("RPMS");
    let canister = crate::build::find_files_rec(&rpms, "linux-fips-canister", ".rpm")
        .into_iter()
        .find(|p| crate::canister::is_canister_rpm_of(&basename(p), nevr))
        .ok_or_else(|| {
            format!(
                "--compose-only found no linux-fips-canister-{nevr} to date the kernels against"
            )
        })?;
    let ct = buildtime(&canister)
        .ok_or_else(|| format!("cannot read BUILDTIME of {}", basename(&canister)))?;
    c.say(&format!("  canister {nevr} built at {ct}"));

    let flavours = kernel_flavour_nevrs(c);
    if flavours.is_empty() {
        return Err("--compose-only could not read either kernel spec".into());
    }
    for (prefix, frag) in flavours {
        let found: Vec<_> = crate::build::find_files_rec(&rpms, "linux", ".rpm")
            .into_iter()
            .filter(|p| stale_flavour_rpm(&basename(p), &prefix, &frag))
            .collect();
        if found.is_empty() {
            return Err(format!(
                "--compose-only found no {prefix}* at {frag} in the stage. There is \
nothing proven to compose from; run phase B first"
            ));
        }
        for p in found {
            let name = basename(&p);
            let kt = buildtime(&p).ok_or_else(|| format!("cannot read BUILDTIME of {name}"))?;
            if kt <= ct {
                return Err(format!(
                    "{name} was built at {kt}, not after the canister at {ct}. A kernel \
that does not postdate the canister cannot have linked it - it is phase A output, and \
composing it would ship a canister-CREATING kernel. Re-run without --compose-only"
                ));
            }
        }
        c.say(&format!(
            "  {prefix}* at {frag} postdates the canister - phase B output, kept"
        ));
    }
    Ok(())
}

/// An RPM's BUILDTIME as a unix timestamp.
fn buildtime(p: &Path) -> Option<u64> {
    run(
        Path::new("/"),
        "rpm",
        &["-qp", "--qf", "%{BUILDTIME}", &p.to_string_lossy()],
    )
    .ok()?
    .trim()
    .parse()
    .ok()
}

/// The two kernel flavours do NOT share a Release, so one NEVR cannot purge
/// both.
///
/// The canister-equivalent patch bumps `linux` 3 -> 4 and `linux-esx` 2 -> 3.
/// The purge above is anchored to the canister's NEVR, which is `linux`'s, so
/// it can never match `linux-esx-6.12.107-3`. That is the same defect it was
/// written to fix, one flavour over - and on the flavour that matters more,
/// because `linux-esx` is the kernel the ISO actually boots. A stale
/// `linux-esx` at its own Release, built before the canister macros existed,
/// would survive the purge, be counted as already built, and ship a boot
/// kernel with no canister linkage at all.
///
/// So read each flavour's Release from its own spec rather than assuming the
/// canister's applies to both.
fn kernel_flavour_nevrs(c: &mut Ctx) -> Vec<(String, String)> {
    let release = c.spec.tree(Tree::Release);
    crate::build::kernel_flavour_nevrs(&kernel_dirs_checked(c), build_subrelease(c, &release))
}

/// Copy the logs of the packages an attempt failed (or left unfinished) out of
/// `stage/LOGS` before the next attempt rewrites them: every
/// `LOGS/<name>-<version>-<release>/` written since `since` whose package has
/// no RPM in `stage/RPMS`. Returns the packages kept.
pub fn preserve_failed_logs(stage: &Path, since: std::time::SystemTime, keep: &Path) -> Result<Vec<String>, String> {
    let logs = stage.join("LOGS");
    let Ok(rd) = fs::read_dir(&logs) else { return Ok(Vec::new()) };
    let mut rpms: Vec<String> = Vec::new();
    if let Ok(arches) = fs::read_dir(stage.join("RPMS")) {
        for a in arches.flatten() {
            if let Ok(files) = fs::read_dir(a.path()) {
                rpms.extend(files.flatten().filter_map(|f| f.file_name().into_string().ok()));
            }
        }
    }
    let mut kept = Vec::new();
    for e in rd.flatten() {
        let dir = e.path();
        let Some(name) = dir.file_name().and_then(|n| n.to_str()).map(str::to_string) else { continue };
        if !dir.is_dir() || rpms.iter().any(|r| r.starts_with(&format!("{name}."))) {
            continue;
        }
        let files: Vec<PathBuf> = fs::read_dir(&dir).map(|r| r.flatten().map(|f| f.path()).filter(|p| p.is_file()).collect()).unwrap_or_default();
        let fresh = files.iter().any(|f| fs::metadata(f).and_then(|m| m.modified()).map(|m| m >= since).unwrap_or(false));
        if !fresh {
            continue;
        }
        let to = keep.join(&name);
        fs::create_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
        for f in &files {
            let dest = to.join(f.file_name().unwrap_or_default());
            fs::copy(f, &dest).map_err(|e| format!("{} -> {}: {e}", f.display(), dest.display()))?;
        }
        kept.push(name);
    }
    kept.sort();
    Ok(kept)
}

/// The same, for the steps that run after preflight proved it readable. Should
/// the tree change under the build, the failure is printed, and the path then
/// names no directory, so the kernel steps find nothing rather than another
/// kernel's specs.
fn kernel_dirs_checked(c: &Ctx) -> crate::specresolve::KernelDirs {
    kernel_dirs_of(c).unwrap_or_else(|e| {
        eprintln!("sharukhan: ERROR {e}");
        crate::specresolve::KernelDirs::same(&c.spec.tree(Tree::Release).join("SPECS/.no-kernel-directory"))
    })
}

/// Both flavours' kernel spec directories at this build's subrelease
/// (`specresolve::kernel_dirs`): one directory up to subrelease 92, two from
/// 93 on (linux from SPECS/93/linux, linux-esx from SPECS/92/linux).
fn kernel_dirs_of(c: &Ctx) -> Result<crate::specresolve::KernelDirs, String> {
    let release = c.spec.tree(Tree::Release);
    crate::specresolve::kernel_dirs(&release, build_subrelease(c, &release))
}

use crate::build::stale_flavour_rpm;

/// Two package families that block the toolchain bootstrap if left behind.
///
/// rpm: a package-manager RPM that is not what the specs building at this
/// subrelease produce wins over the build or is stale ([`rpm_toolchain_split`]);
/// the ones the specs produce are kept, so the core toolchain is not built
/// again. libcap: the tree has moved on and an older
/// one shadows the rebuild. Both also invalidate sandboxBase, which is why it
/// goes with them - a sandbox built against the removed RPM is a sandbox that
/// reintroduces it.
///
/// Both family lists used to be literals, and both were already WRONG: the rpm
/// list omitted `rpm-plugin-selinux`, and the libcap rule matched only
/// `libcap-` and `libcap-debuginfo-`, missing `libcap-libs`, `-devel`,
/// `-minimal` and `-doc`. A hand-maintained list of a spec's subpackages drifts
/// from the spec the moment anyone adds one, so read the spec.
fn purge_toolchain_blockers(c: &mut Ctx, stage: &Path) -> Result<(), String> {
    let rpms = stage.join("RPMS/x86_64");
    let Ok(rd) = fs::read_dir(&rpms) else { return Ok(()) };
    let names: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
        .collect();
    let release_tree = c.spec.tree(Tree::Release);
    let specs = release_tree.join("SPECS");
    let sub = build_subrelease(c, &release_tree);

    let (rpm_purge, mut kept) = rpm_toolchain_split(&release_tree, &names, sub).map_err(|e| format!("rpm toolchain RPMs: {e}"))?;
    // an OLDER package-manager RPM a kept one still needs stays until the
    // build replaces it: rpm-libs needs librpm_sequoia.so.1, and when the
    // rpm-sequoia spec moves on, nothing else provides it before the
    // sandbox is made (Photon's toolchain list has rpm, not rpm-sequoia)
    let older = |n: &str| older_than_building(&release_tree, n, sub);
    let caps = |n: &str| rpm_caps(&rpms.join(n));
    let rescued = rescue_providers(&rpm_purge, &kept, &older, &caps)?;
    for (n, why) in &rescued {
        c.say(&format!("  kept {n} until the build replaces it: {why}"));
        kept.push(n.clone());
    }
    let rpm_purge: Vec<&String> = rpm_purge.iter().filter(|n| !rescued.iter().any(|(r, _)| r == *n)).collect();
    if !kept.is_empty() {
        c.say(&format!("  kept {} rpm toolchain RPM(s) the specs produce: {}", kept.len(), kept.join(" ")));
    }

    // libcap is keyed on "not the version the spec declares" rather than on a
    // named old version, so it keeps working when the tree moves past 2.77.
    let libcap = spec_families(&specs.join("libcap/libcap.spec"));
    let stale_libcap: Vec<&String> = match &libcap {
        Some(f) => names.iter().filter(|n| is_stale_version(n, f)).collect(),
        None => Vec::new(),
    };
    let libcap_why = match &libcap {
        Some(f) => format!("they shadow the rebuild to {}", f.version),
        None => String::new(),
    };

    for (label, set, why) in [
        ("rpm toolchain", &rpm_purge, "the specs building at this subrelease do not produce them"),
        ("stale libcap", &stale_libcap, libcap_why.as_str()),
    ] {
        if set.is_empty() {
            continue;
        }
        let mut n = 0;
        for f in set {
            if fs::remove_file(rpms.join(f)).is_ok() {
                n += 1;
            }
        }
        if n > 0 {
            c.say(&format!("  removed {n} {label} RPM(s): {why}"));
            let _ = fs::remove_dir_all(stage.join("images/sandboxBase"));
        }
    }
    Ok(())
}

/// A spec's package name, its Version, and every binary package it declares.
#[derive(Debug, Clone)]
pub struct SpecFamilies {
    pub name: String,
    pub version: String,
    pub families: Vec<String>,
}

/// Read `Name:`, `Version:` and every `%package` from a spec.
///
/// Covers both `%package devel` (which yields `<name>-devel`) and
/// `%package -n python3-%{name}` (which yields a literal, with `%{name}`
/// expanded). `-debuginfo` is added because rpmbuild generates it without the
/// spec ever mentioning it, and it was the one subpackage the old libcap
/// literal did remember.
fn spec_families(spec: &Path) -> Option<SpecFamilies> {
    spec_families_text(&fs::read_to_string(spec).ok()?)
}

/// The subrelease this build runs at: the pin when there is one, otherwise
/// what the release tree's build-config.json says.
fn build_subrelease(c: &Ctx, release_tree: &Path) -> Option<u32> {
    match c.spec.subrelease {
        Subrelease::Pinned(n) => Some(n),
        Subrelease::Mainline => crate::specresolve::tree_subrelease(release_tree),
    }
}

/// A spec of the release tree as this build's subrelease sees it: its
/// photon_subrelease conditionals decided and its includes inlined.
fn resolved_spec(c: &Ctx, release_tree: &Path, spec: &Path) -> Option<String> {
    let dir = release_tree.join(spec.parent()?);
    let name = spec.file_name()?.to_string_lossy().into_owned();
    let text = crate::specresolve::resolve(
        &crate::specresolve::dir_reader(&dir),
        &name,
        build_subrelease(c, release_tree),
    );
    text
}

pub(crate) fn spec_families_text(text: &str) -> Option<SpecFamilies> {
    let field = |k: &str| -> Option<String> {
        text.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .map(|v| v.split('%').next().unwrap_or("").to_string())
    };
    let name = field("Name:")?;
    let version = field("Version:")?;
    if name.is_empty() || version.is_empty() {
        return None;
    }
    let mut families = vec![name.clone(), format!("{name}-debuginfo")];
    for l in text.lines() {
        let Some(rest) = l.strip_prefix("%package") else {
            continue;
        };
        let rest = rest.trim();
        let sub = match rest.strip_prefix("-n") {
            // "%package -n python3-%{name}" names the package outright
            Some(lit) => lit.trim().replace("%{name}", &name),
            None => {
                let first = rest.split_whitespace().next().unwrap_or("");
                if first.is_empty() {
                    continue;
                }
                format!("{name}-{first}")
            }
        };
        if !sub.is_empty() && !families.contains(&sub) {
            families.push(sub);
        }
    }
    Some(SpecFamilies {
        name,
        version,
        families,
    })
}

/// Split `libcap-2.66-1.ph5.x86_64.rpm` into ("libcap", "2.66", "1.ph5").
///
/// Prefix matching cannot do this job: `libcap-` is a prefix of `libcap-libs-`,
/// so a prefix test either misses subpackages or over-matches neighbours. The
/// name is everything before the last two `-`-separated fields.
pub(crate) fn parse_rpm_name(file: &str) -> Option<(String, String, String)> {
    let stem = file.strip_suffix(".rpm")?;
    // drop the arch
    let stem = stem.rsplit_once('.').map(|(l, _)| l)?;
    let (rest, release) = stem.rsplit_once('-')?;
    let (name, version) = rest.rsplit_once('-')?;
    if name.is_empty() || version.is_empty() {
        return None;
    }
    Some((name.to_string(), version.to_string(), release.to_string()))
}

/// Every spec named `name` in the release tree (`SPECS/<name>` and
/// `SPECS/<NN>/<name>`), resolved for `sub`: whether it builds at `sub`, its
/// families, Version and Release without the dist. None when one of them
/// cannot be read or has a Release behind a macro: nothing is then decided on
/// a guess.
fn specs_named(release_tree: &Path, name: &str, sub: Option<u32>) -> Option<Vec<(bool, SpecFamilies, String)>> {
    // an unreadable SPECS is "cannot decide", not "no such spec"
    fs::read_dir(release_tree.join("SPECS")).ok()?;
    let dirs = spec_dirs(release_tree, name);
    let file = format!("{name}.spec");
    let mut out = Vec::new();
    for d in dirs {
        if !d.join(&file).is_file() {
            continue;
        }
        let text = crate::specresolve::resolve(&crate::specresolve::dir_reader(&d), &file, sub)?;
        let fams = spec_families_text(&text)?;
        let rel = text
            .lines()
            .find(|l| l.starts_with("Release:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .map(|v| v.split('%').next().unwrap_or("").to_string())?;
        let plain = !rel.is_empty()
            && rel.chars().all(|x| x.is_ascii_digit() || x == '.')
            && !rel.starts_with('.')
            && !rel.ends_with('.');
        if !plain {
            return None;
        }
        out.push((builds_at(&text, sub), fams, rel));
    }
    Some(out)
}

/// The dist tag the release tree builds with (`photon-dist-tag`).
fn dist_tag(release_tree: &Path) -> Option<String> {
    crate::specresolve::dist_tag_of(release_tree)
}

/// The specs whose RPMs make up the toolchain's package manager. Spec names
/// only: every version and release is read from the specs.
const TOOLCHAIN_RPM_SPECS: [&str; 2] = ["rpm", "rpm-sequoia"];

/// Split the stage's RPM file names into the package-manager RPMs to purge
/// and the ones to keep, from the specs alone - no version is written here.
///
/// For each spec name in [`TOOLCHAIN_RPM_SPECS`]:
/// - an RPM at exactly the Version-Release of the spec that builds at this
///   subrelease is what the build produces anyway: kept;
/// - one higher than that wins over the build on version: purged (a pinned
///   build of an older subrelease bootstraps with an older rpm);
/// - one lower that another subrelease's spec produces is that subrelease's
///   output, which a build here never picks over its own: kept;
/// - anything else, and every RPM of a name no spec builds here, is stale:
///   purged.
/// Err when the specs or the dist cannot be read, or two specs of one name
/// build at this subrelease: the caller refuses rather than guess.
pub(crate) fn rpm_toolchain_split(release_tree: &Path, names: &[String], sub: Option<u32>) -> Result<(Vec<String>, Vec<String>), String> {
    let dist = dist_tag(release_tree).ok_or_else(|| format!("{}: no photon-dist-tag", release_tree.join("build-config.json").display()))?;
    let (mut purge, mut keep) = (Vec::new(), Vec::new());
    let mut seen = std::collections::BTreeSet::new();
    for spec in TOOLCHAIN_RPM_SPECS {
        let all = specs_named(release_tree, spec, sub).ok_or_else(|| format!("SPECS/**/{spec}/{spec}.spec cannot be read without rpm"))?;
        if all.is_empty() {
            continue;
        }
        let building: Vec<&(bool, SpecFamilies, String)> = all.iter().filter(|x| x.0).collect();
        if building.len() > 1 {
            return Err(format!("{} specs named {spec} build at subrelease {sub:?}", building.len()));
        }
        let building = building.first().map(|(_, f, r)| (f.version.clone(), r.clone()));
        for n in names {
            if seen.contains(n) {
                continue;
            }
            let Some((pkg, ver, rel)) = parse_rpm_name(n) else { continue };
            if !all.iter().any(|(_, f, _)| f.families.iter().any(|x| *x == pkg)) {
                continue;
            }
            seen.insert(n.clone());
            let rel = rel.strip_suffix(dist.as_str()).map(str::to_string);
            let decision = match (&building, &rel) {
                (Some((bv, br)), Some(r)) if ver == *bv && r == br => true,
                (Some((bv, br)), Some(r)) => {
                    let higher = match vercmp(&ver, bv) {
                        std::cmp::Ordering::Equal => vercmp(r, br) == std::cmp::Ordering::Greater,
                        o => o == std::cmp::Ordering::Greater,
                    };
                    !higher && all.iter().any(|(b, f, fr)| !*b && f.version == ver && fr == r)
                }
                _ => false,
            };
            if decision {
                keep.push(n.clone());
            } else {
                purge.push(n.clone());
            }
        }
    }
    Ok((purge, keep))
}

/// Is this package-manager RPM older than what the spec building at `sub`
/// produces? Unknown (no spec of its family builds): not older.
fn older_than_building(release_tree: &Path, name: &str, sub: Option<u32>) -> bool {
    let Some((pkg, ver, rel)) = parse_rpm_name(name) else { return false };
    let Some(dist) = dist_tag(release_tree) else { return false };
    let Some(rel) = rel.strip_suffix(dist.as_str()).map(str::to_string) else { return false };
    for spec in TOOLCHAIN_RPM_SPECS {
        let Some(all) = specs_named(release_tree, spec, sub) else { continue };
        let Some((_, f, r)) = all.iter().find(|(b, f, _)| *b && f.families.iter().any(|x| *x == pkg)) else { continue };
        return match vercmp(&ver, &f.version) {
            std::cmp::Ordering::Equal => vercmp(&rel, r) == std::cmp::Ordering::Less,
            o => o == std::cmp::Ordering::Less,
        };
    }
    false
}

/// An RPM's provides and requires (`rpm -qp`), versions dropped, rpmlib()
/// and file requires left out.
fn rpm_caps(file: &Path) -> Result<(Vec<String>, Vec<String>), String> {
    let q = |what: &str| -> Result<Vec<String>, String> {
        let o = std::process::Command::new("rpm").args(["-qp", what]).arg(file).output().map_err(|e| format!("rpm -qp {what}: {e}"))?;
        if !o.status.success() {
            return Err(format!("rpm -qp {what} {}: {}", file.display(), String::from_utf8_lossy(&o.stderr).trim()));
        }
        Ok(String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .filter(|c| !c.starts_with("rpmlib(") && !c.starts_with('/'))
            .map(str::to_string)
            .collect())
    };
    Ok((q("--provides")?, q("--requires")?))
}

/// The purge candidates to keep after all: an older one that provides a
/// capability a kept RPM requires and no kept RPM provides, followed to a
/// fixpoint (a rescued RPM's own requires count too). A newer one is never
/// rescued: it would shadow the rebuild. Each with the reason.
pub(crate) fn rescue_providers(
    purge: &[String],
    kept: &[String],
    older: &dyn Fn(&str) -> bool,
    caps: &dyn Fn(&str) -> Result<(Vec<String>, Vec<String>), String>,
) -> Result<Vec<(String, String)>, String> {
    let mut have: Vec<String> = kept.to_vec();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut cache: std::collections::BTreeMap<String, (Vec<String>, Vec<String>)> = std::collections::BTreeMap::new();
    let mut get = |n: &str| -> Result<(Vec<String>, Vec<String>), String> {
        if let Some(c) = cache.get(n) {
            return Ok(c.clone());
        }
        let c = caps(n)?;
        cache.insert(n.to_string(), c.clone());
        Ok(c)
    };
    loop {
        let mut provided = std::collections::BTreeSet::new();
        let mut needed: Vec<(String, String)> = Vec::new();
        for n in &have {
            let (p, r) = get(n)?;
            provided.extend(p);
            needed.extend(r.into_iter().map(|x| (x, n.clone())));
        }
        let mut added = false;
        for (cap, by) in needed {
            if provided.contains(&cap) {
                continue;
            }
            for cand in purge.iter().filter(|c| !have.contains(c) && older(c)) {
                if get(cand)?.0.contains(&cap) {
                    out.push((cand.clone(), format!("{by} needs {cap}, which no kept RPM provides")));
                    have.push(cand.clone());
                    provided.extend(get(cand)?.0);
                    added = true;
                    break;
                }
            }
        }
        if !added {
            return Ok(out);
        }
    }
}

/// Does this RPM belong to `fams` at a version the spec no longer declares?
fn is_stale_version(name: &str, fams: &SpecFamilies) -> bool {
    let Some((pkg, version, _)) = parse_rpm_name(name) else {
        return false;
    };
    fams.families.iter().any(|x| *x == pkg) && version != fams.version
}

/// A previously built RPM whose Release is HIGHER than the patched spec's.
///
/// tdnf picks the highest release it can see, so such a package silently wins
/// over the one this build is about to produce and lands on the ISO. The run
/// then reports a verdict for code nobody is shipping - which is exactly how a
/// 2.9-3 installer reached an ISO built for 2.8.
///
/// The package list used to be the literal
/// `["photon-os-installer", "stig-hardening", "linux"]`, which had two holes.
/// It omitted `linux-esx` - bumped 2 -> 3 by the very same embedded patch that
/// bumps `linux` 3 -> 4, and the kernel the ISO boots. And by matching the
/// prefix `{pkg}-{ver}-` it never covered a single SUBPACKAGE, so a shadowing
/// `linux-devel` or `photon-os-installer-debuginfo` went untouched.
///
/// Derive it instead from the specs THIS build patches. That set is exactly
/// the set at risk: a stale RPM can only shadow a package whose Release the
/// build changes, and every such package is, by definition, one the injections
/// touch.
///
/// An RPM at exactly the NEVR another copy of the spec builds at this
/// subrelease is that copy's output, not a leftover ([`other_copy_building`]):
/// it is kept.
fn purge_shadowing_rpms(c: &mut Ctx, stage: &Path) {
    let release_tree = c.spec.tree(Tree::Release);
    let sub = build_subrelease(c, &release_tree);
    for spec in patched_specs(c) {
        // Resolved, not read: a kernel spec that serves several subreleases
        // keeps Release in an included file behind a subrelease conditional.
        let Some(text) = resolved_spec(c, &release_tree, Path::new(&spec)) else {
            continue;
        };
        // A spec this subrelease does not build (SPECS/91/mariadb 11.8.8 at
        // 92) shadows nothing: the RPM above it is the one that builds here.
        if !builds_at(&text, sub) {
            continue;
        }
        let Some(fams) = spec_families_text(&text) else {
            continue;
        };
        let rel = text
            .lines()
            .find(|l| l.starts_with("Release:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .map(|v| v.split('%').next().unwrap_or("").to_string())
            .unwrap_or_default();
        // An unexpanded macro means the spec cannot be read without rpm; do not
        // guess, and above all do not delete on a guess.
        if rel.is_empty() || !rel.chars().all(|x| x.is_ascii_digit()) {
            continue;
        }
        let Ok(want) = rel.parse::<u32>() else {
            continue;
        };
        for p in crate::build::find_files_rec(&stage.join("RPMS"), &fams.name, ".rpm") {
            let name = basename(&p);
            let Some((pkg, ver, got_rel)) = parse_rpm_name(&name) else {
                continue;
            };
            if !fams.families.iter().any(|x| *x == pkg) {
                continue;
            }
            // A HIGHER VERSION shadows just as surely as a higher release, and
            // is the case that actually shipped: with the spec at 2.8-7, a
            // leftover photon-os-installer-2.9-4 wins outright. Comparing only
            // within an equal version - which is what this did - made the
            // higher-version case invisible.
            let newer = match vercmp(&ver, &fams.version) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Less => false,
                std::cmp::Ordering::Equal => {
                    let got = got_rel.split(".ph").next().unwrap_or("");
                    if got.is_empty() || !got.chars().all(|x| x.is_ascii_digit()) {
                        continue;
                    }
                    got.parse::<u32>().map(|g| g > want).unwrap_or(false)
                }
            };
            if !newer {
                continue;
            }
            // Higher than the patched spec, and exactly what ANOTHER copy of
            // it builds at this subrelease: that copy's own output, which the
            // ISO carries beside the patched one (subrelease 93 builds linux
            // 6.12 from SPECS/92/linux and 7.3 from SPECS/93/linux). Purging
            // it deleted a current kernel and rebuilt it for an hour in every
            // gate, after which the cached ISO no longer matched (gate 57).
            if let Some(other) = other_copy_building(&release_tree, Path::new(&spec), sub, &pkg, &ver, &got_rel) {
                c.say(&format!(
                    "  kept {name}: {other} builds {ver}-{got_rel} at subrelease {}; it is that spec's output, not a stale copy",
                    sub.map(|n| n.to_string()).unwrap_or_else(|| "?".into())
                ));
                continue;
            }
            if fs::remove_file(&p).is_ok() {
                c.say(&format!(
                    "  removed stale {name}: {ver}-{got_rel} shadows the patched \
{}-{want}",
                    fams.version
                ));
            }
        }
    }
}

/// Another copy of `spec` (the same directory and file name, under `SPECS/`
/// or `SPECS/<NN>/`) that builds at `sub` and produces package `pkg` at
/// exactly `ver`-`rel` (`rel` with the dist, as in the file name): the path
/// of its spec, relative to the tree. None when no copy does, when the
/// subrelease or the dist is unknown, or when a copy cannot be read without
/// rpm (a Release behind a macro): nothing is kept on a guess.
fn other_copy_building(release_tree: &Path, spec: &Path, sub: Option<u32>, pkg: &str, ver: &str, rel: &str) -> Option<String> {
    sub?;
    let dist = dist_tag(release_tree)?;
    let rel = rel.strip_suffix(dist.as_str())?;
    let file = spec.file_name()?.to_str()?;
    let dir = spec.parent()?.file_name()?.to_str()?;
    let own = release_tree.join(spec.parent()?);
    for d in spec_dirs(release_tree, dir) {
        if d == own || !d.join(file).is_file() {
            continue;
        }
        let Some(text) = crate::specresolve::resolve(&crate::specresolve::dir_reader(&d), file, sub) else { continue };
        if !builds_at(&text, sub) {
            continue;
        }
        let Some(fams) = spec_families_text(&text) else { continue };
        let their_rel = text
            .lines()
            .find(|l| l.starts_with("Release:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .map(|v| v.split('%').next().unwrap_or("").to_string())
            .unwrap_or_default();
        let plain = !their_rel.is_empty() && their_rel.chars().all(|x| x.is_ascii_digit() || x == '.');
        if plain && fams.version == ver && their_rel == rel && fams.families.iter().any(|x| x == pkg) {
            return Some(d.join(file).strip_prefix(release_tree).ok()?.display().to_string());
        }
    }
    None
}

/// False only when the spec's `%global build_if` decides it is not built at
/// `sub`; an unknown subrelease or an expression that cannot be read builds.
pub(crate) fn builds_at(spec: &str, sub: Option<u32>) -> bool {
    let Some(sub) = sub else { return true };
    let cond = spec.lines().find_map(|l| l.trim().strip_prefix("%global build_if").map(|r| r.trim().to_string()));
    cond.map(|c| crate::sync::eval_build_if(&c, sub) != Some(false)).unwrap_or(true)
}

/// ISOs at the top of the stage. A build moves its ISO out when it delivers
/// it, so one still there is the output of a build that was interrupted
/// during delivery - and Photon's build.py refuses to build at all while it
/// exists ("photon-5.0-<head>.x86_64.iso already exists ..."), which ended
/// both full builds of gate 51 after three empty attempts.
pub fn leftover_isos(stage: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(stage) else {
        return Vec::new();
    };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|x| x.to_str()) == Some("iso"))
        .collect();
    v.sort();
    v
}

fn purge_leftover_isos(c: &mut Ctx, stage: &Path) {
    for p in leftover_isos(stage) {
        match fs::remove_file(&p) {
            Ok(()) => c.say(&format!(
                "  removed leftover {}: an interrupted delivery; build.py would refuse to build over it",
                basename(&p)
            )),
            Err(e) => c.say(&format!("  could not remove leftover {}: {e}", p.display())),
        }
    }
}

/// The work directories ISO builds leave in the image output directories
/// (`photon-XXXXXXXX`): one per finished build is never removed. 17 of them
/// in `stage/iso` (full ISOs, about 3.7 GB each) took 63 GB of the WSL root
/// during gate 55 (finding stage-iso-workdirs-leak); a minimal ISO is composed
/// in `stage/minimal-iso`, which the purge did not look at, and 117 of those
/// (about 350 MB each) filled the root during sync run 25. Every image output
/// directory is scanned: `stage/iso` and `stage/<name>-iso`. Returns the work
/// directories `in_use` does not claim.
pub fn stale_iso_workdirs(stage: &Path, in_use: &dyn Fn(&str) -> bool) -> Vec<PathBuf> {
    let Ok(top) = fs::read_dir(stage) else {
        return Vec::new();
    };
    let mut outs: Vec<PathBuf> = top
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && !p.is_symlink())
        .filter(|p| {
            let n = basename(p);
            n == "iso" || (n.ends_with("-iso") && n.len() > "-iso".len())
        })
        .collect();
    outs.sort();
    let mut v: Vec<PathBuf> = outs
        .iter()
        .filter_map(|o| fs::read_dir(o).ok())
        .flat_map(|rd| rd.flatten())
        .map(|e| e.path())
        .filter(|p| p.is_dir() && !p.is_symlink())
        .filter(|p| {
            let n = basename(p);
            n.starts_with("photon-") && n.len() > "photon-".len() && !in_use(&n)
        })
        // a build that is just starting may not hold it yet: keep fresh ones
        .filter(|p| {
            p.metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .map(|age| age.as_secs() >= 600)
                .unwrap_or(false)
        })
        .collect();
    v.sort();
    v
}

/// Whether a running process uses a work directory, by its unique name: its
/// cwd, root, an open file, a mapping or a mount. The builder runs in a
/// container, where the directory is /workdir/<name>, so the name is matched
/// as a path component rather than the host path.
pub fn workdir_in_use(name: &str) -> bool {
    let comp = format!("/{name}");
    let hit = |t: &str| t.contains(&format!("{comp}/")) || t.ends_with(&comp);
    let Ok(rd) = fs::read_dir("/proc") else {
        return true; // cannot tell: keep it
    };
    for e in rd.flatten() {
        let pid = e.file_name();
        let Some(pid) = pid.to_str().filter(|s| s.chars().all(|c| c.is_ascii_digit())) else {
            continue;
        };
        let base = PathBuf::from("/proc").join(pid);
        for l in ["cwd", "root"] {
            if let Ok(t) = fs::read_link(base.join(l)) {
                if hit(&t.to_string_lossy()) {
                    return true;
                }
            }
        }
        if let Ok(fds) = fs::read_dir(base.join("fd")) {
            for fd in fds.flatten() {
                if let Ok(t) = fs::read_link(fd.path()) {
                    if hit(&t.to_string_lossy()) {
                        return true;
                    }
                }
            }
        }
        for f in ["maps", "mountinfo"] {
            if let Ok(txt) = fs::read_to_string(base.join(f)) {
                if txt.lines().any(|l| l.split_whitespace().any(hit)) {
                    return true;
                }
            }
        }
    }
    false
}

fn dir_bytes(d: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![d.to_path_buf()];
    while let Some(p) = stack.pop() {
        let Ok(rd) = fs::read_dir(&p) else { continue };
        for e in rd.flatten() {
            let Ok(m) = e.path().symlink_metadata() else { continue };
            if m.is_dir() {
                stack.push(e.path());
            } else {
                total += m.len();
            }
        }
    }
    total
}

fn purge_iso_workdirs(c: &mut Ctx, stage: &Path) {
    let mut freed = 0u64;
    let mut n = 0;
    for d in stale_iso_workdirs(stage, &workdir_in_use) {
        let bytes = dir_bytes(&d);
        match fs::remove_dir_all(&d) {
            Ok(()) => {
                freed += bytes;
                n += 1;
            }
            Err(e) => c.say(&format!("  could not remove ISO work dir {}: {e}", d.display())),
        }
    }
    if n > 0 {
        c.say(&format!(
            "  removed {n} ISO work dir(s) no process uses from the stage's image output directories: {:.1} GB reclaimed",
            freed as f64 / 1e9
        ));
    }
}

/// The stage file that records, per patched NEVR, the content it was built
/// from (see [`purge_rebuilt_content`]).
pub const BUILT_FROM_LEDGER: &str = ".sharukhan-built-from.tsv";

/// sha256 over every file below a spec directory (relative path and content),
/// in a stable order: the spec, its included files, its patches and sources.
pub fn spec_dir_hash(dir: &Path) -> Option<String> {
    let mut files = crate::build::find_files_rec(dir, "", "");
    if files.is_empty() {
        return None;
    }
    files.sort();
    let mut acc = String::new();
    for f in &files {
        let rel = f.strip_prefix(dir).ok()?.to_string_lossy().into_owned();
        let h = crate::sha256::file(f).ok()?;
        acc.push_str(&format!("{rel}\t{h}\n"));
    }
    Some(crate::sha256::bytes(acc.as_bytes()))
}

/// What the ledger text records: NEVR -> content hash.
pub fn parse_ledger(text: &str) -> std::collections::BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
        .collect()
}

/// The decision for one patched NEVR: remove its stage RPMs unless the ledger
/// says they were built from exactly the content the spec directory holds now.
/// RPMs without a record count as stale: gate 58 found systemd 257.13-6 and
/// python3-rpm 6.1.0-4 in the stage that an experiment had built from older
/// spec content, and an unrecorded origin is no evidence of the current one.
pub fn rebuilt_content_is_stale(recorded: Option<&str>, now: &str, rpms_exist: bool) -> bool {
    rpms_exist && recorded != Some(now)
}

/// The stage RPMs that belong to one patched NEVR: every RPM under
/// `stage/RPMS` whose package is one of the spec's families at that version
/// and release. The walk takes every file name: a `%package -n` subpackage
/// (python3-rpm from rpm.spec) does not start with the spec's Name, so a
/// prefix walk missed it and the stale RPM stayed.
pub fn stage_rpms_of(stage: &Path, fams: &SpecFamilies, rel: &str) -> Vec<PathBuf> {
    crate::build::find_files_rec(&stage.join("RPMS"), "", ".rpm")
        .into_iter()
        .filter(|p| {
            parse_rpm_name(&basename(p)).is_some_and(|(pkg, ver, got)| {
                fams.families.iter().any(|x| *x == pkg)
                    && ver == fams.version
                    && got.split(".ph").next() == Some(rel)
            })
        })
        .collect()
}

/// Previously built RPMs whose NEVR is unchanged but whose spec content is not.
///
/// The package builder treats an RPM at the spec's NEVR as done. A fix
/// branch amended after a gate built it (mariadb 11.8.8-2, gate 48, amended
/// before gate 51) keeps its NEVR, so the old build would silently reach the
/// ISO and the lifecycle run would judge code nobody changed. Neither
/// `purge_shadowing_rpms` (higher versions only) nor a NEVR comparison can
/// see it.
///
/// So the stage keeps a ledger: for every NEVR a patched spec declares, the
/// hash of its spec directory after patching. When the hash differs from the
/// recorded one and RPMs of that NEVR exist, they are removed and the build
/// makes them again. RPMs of a NEVR the ledger does not know are removed as
/// well, and said: where they came from is unknown, so they are not evidence
/// that the current content was built.
fn purge_rebuilt_content(c: &mut Ctx, stage: &Path) {
    let release_tree = c.spec.tree(Tree::Release);
    let specs = patched_specs(c);
    let sub = build_subrelease(c, &release_tree);
    let mut lines = Vec::new();
    purge_rebuilt_content_at(&release_tree, stage, &specs, sub, &mut |l| lines.push(l.to_string()));
    for l in lines {
        c.say(&l);
    }
}

/// [`purge_rebuilt_content`] for any caller: `specs` are release-tree
/// relative spec paths the build patches, `subrelease` the one it builds.
pub fn purge_rebuilt_content_at(
    release_tree: &Path,
    stage: &Path,
    specs: &[String],
    subrelease: Option<u32>,
    say: &mut dyn FnMut(&str),
) {
    let ledger_path = stage.join(BUILT_FROM_LEDGER);
    let mut ledger = parse_ledger(&fs::read_to_string(&ledger_path).unwrap_or_default());
    let mut handled = std::collections::BTreeSet::new();
    for spec in specs {
        let sp = Path::new(spec);
        let (Some(parent), Some(fname)) = (sp.parent(), sp.file_name()) else {
            continue;
        };
        let dir = release_tree.join(parent);
        let Some(text) = crate::specresolve::resolve(
            &crate::specresolve::dir_reader(&dir),
            &fname.to_string_lossy(),
            subrelease,
        ) else {
            continue;
        };
        let Some(fams) = spec_families_text(&text) else {
            continue;
        };
        let rel = text
            .lines()
            .find(|l| l.starts_with("Release:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .map(|v| v.split('%').next().unwrap_or("").to_string())
            .unwrap_or_default();
        if rel.is_empty() || !rel.chars().all(|x| x.is_ascii_digit()) {
            continue;
        }
        let Some(now) = spec_dir_hash(&dir) else {
            continue;
        };
        let key = format!("{}-{}-{}", fams.name, fams.version, rel);
        let rpms = stage_rpms_of(stage, &fams, &rel);
        let recorded = ledger.get(&key).cloned();
        if rebuilt_content_is_stale(recorded.as_deref(), &now, !rpms.is_empty()) {
            let why = if recorded.is_some() {
                "built from other content of"
            } else {
                "no record of what it was built from, so not from the current"
            };
            for p in &rpms {
                if fs::remove_file(p).is_ok() {
                    say(&format!("  removed {}: {why} {} at the same NEVR", basename(p), spec));
                }
            }
        }
        handled.insert(key.clone());
        ledger.insert(key, now);
    }
    // A NEVR recorded by an earlier build that this build does not patch: the
    // spec that declares it now is pristine, or patched differently, while the
    // stage still holds the RPMs built from the recorded content. The package
    // builder treats an RPM at the spec's NEVR as done, so a build without the
    // PR would ship the PR's content under the release's name: on 2026-11-05
    // 5.0 took systemd to 257.13-6 while the stage held the 257.13-6 a PR stack
    // had built. Each such NEVR is checked against the spec that builds it at
    // this subrelease; a NEVR no spec declares is left alone.
    let recorded: Vec<(String, String)> = ledger
        .iter()
        .filter(|(k, _)| !handled.contains(*k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (key, was) in recorded {
        let Some((dir, fams, rel)) = spec_declaring(release_tree, &key, subrelease) else {
            continue;
        };
        let Some(now) = spec_dir_hash(&dir) else {
            continue;
        };
        if now == was {
            continue;
        }
        let rpms = stage_rpms_of(stage, &fams, &rel);
        for p in &rpms {
            if fs::remove_file(p).is_ok() {
                say(&format!(
                    "  removed {}: built from other content than {} declares at the same NEVR now",
                    basename(p),
                    dir.strip_prefix(release_tree).unwrap_or(&dir).display()
                ));
            }
        }
        ledger.insert(key, now);
    }
    let text: String = ledger.iter().map(|(k, v)| format!("{k}\t{v}\n")).collect();
    if let Err(e) = fs::write(&ledger_path, text) {
        say(&format!("  could not write {}: {e}", ledger_path.display()));
    }
}

/// The spec directory whose spec builds at `subrelease` and declares exactly
/// the ledger key `<name>-<version>-<release>`, with its families and plain
/// Release. Looked for as `SPECS/<name>/<name>.spec` and
/// `SPECS/<NN>/<name>/<name>.spec`; None when no such spec declares it, or
/// more than one does (nothing is decided on an ambiguity).
fn spec_declaring(release_tree: &Path, key: &str, subrelease: Option<u32>) -> Option<(PathBuf, SpecFamilies, String)> {
    let (rest, rel) = key.rsplit_once('-')?;
    let (name, version) = rest.rsplit_once('-')?;
    if name.is_empty() || version.is_empty() || rel.is_empty() {
        return None;
    }
    let dirs = spec_dirs(release_tree, name);
    let file = format!("{name}.spec");
    let mut found = Vec::new();
    for dir in dirs {
        if !dir.join(&file).is_file() {
            continue;
        }
        let Some(text) = crate::specresolve::resolve(&crate::specresolve::dir_reader(&dir), &file, subrelease) else {
            continue;
        };
        if !builds_at(&text, subrelease) {
            continue;
        }
        let Some(fams) = spec_families_text(&text) else { continue };
        let r = text
            .lines()
            .find(|l| l.starts_with("Release:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .map(|v| v.split('%').next().unwrap_or("").to_string())
            .unwrap_or_default();
        if fams.name == name && fams.version == version && r == rel {
            found.push((dir, fams, r));
        }
    }
    (found.len() == 1).then(|| found.pop()).flatten()
}

/// Compare two RPM version strings the way rpm does.
///
/// String comparison is wrong in the way that matters: "2.10" < "2.9"
/// lexically, and >  numerically. Segments are runs of digits or runs of
/// letters; digits compare numerically and outrank letters, and separators are
/// insignificant.
///
/// This is `rpmvercmp` minus the tilde and caret handling, which Photon's
/// package versions do not use. If one ever does, the segments before it still
/// decide, and the comparison degrades to equal rather than to a wrong answer.
pub(crate) fn vercmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let seg = |s: &str| -> Vec<String> {
        let mut out = Vec::new();
        let mut it = s.chars().peekable();
        while let Some(&ch) = it.peek() {
            if !ch.is_ascii_alphanumeric() {
                it.next();
                continue;
            }
            let digit = ch.is_ascii_digit();
            let mut buf = String::new();
            while let Some(&c2) = it.peek() {
                if c2.is_ascii_digit() == digit && c2.is_ascii_alphanumeric() {
                    buf.push(c2);
                    it.next();
                } else {
                    break;
                }
            }
            out.push(buf);
        }
        out
    };
    let (x, y) = (seg(a), seg(b));
    for i in 0..x.len().max(y.len()) {
        match (x.get(i), y.get(i)) {
            // a longer version is newer: 6.12.107 > 6.12
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (Some(p), Some(q)) => {
                let (pd, qd) = (
                    p.chars()
                        .next()
                        .map(|c| c.is_ascii_digit())
                        .unwrap_or(false),
                    q.chars()
                        .next()
                        .map(|c| c.is_ascii_digit())
                        .unwrap_or(false),
                );
                let ord = match (pd, qd) {
                    // numeric outranks alphabetic: 1.2 > 1.beta
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    (true, true) => {
                        let (pt, qt) = (p.trim_start_matches('0'), q.trim_start_matches('0'));
                        pt.len().cmp(&qt.len()).then_with(|| pt.cmp(qt))
                    }
                    (false, false) => p.cmp(q),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (None, None) => break,
        }
    }
    Ordering::Equal
}

/// Which release-tree specs this build's injections modify.
///
/// Read out of the patch texts themselves rather than listed by hand, so a
/// patch that starts touching a new spec is covered the day it does. The three
/// historical names stay as a floor: if no patch parses - a renamed variant
/// patch, a diff in an unexpected format - purging NOTHING would be a silent
/// regression of the check that caught the 2.9-3 installer.
fn patched_specs(c: &mut Ctx) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |p: &str| {
        let p = p.to_string();
        if !out.contains(&p) {
            out.push(p);
        }
    };
    // Files other than specs the patches change, by directory. An included
    // file is part of every spec beside it: the single-source kernel spec keeps
    // Release in linux-6.12.inc, so a patch that bumps the kernel may not touch
    // a single .spec file.
    let mut other_dirs: Vec<String> = Vec::new();
    let scan = |text: &str, add: &mut dyn FnMut(&str), dirs: &mut Vec<String>| {
        for l in text.lines() {
            // "+++ b/SPECS/linux/linux-esx.spec" - the post-image side, so a
            // spec the patch CREATES is included and one it deletes is not.
            let Some(rest) = l.strip_prefix("+++ b/") else {
                continue;
            };
            let path = rest.split_whitespace().next().unwrap_or("");
            if !path.starts_with("SPECS/") {
                continue;
            }
            if path.ends_with(".spec") {
                add(path);
            } else if let Some((dir, _)) = path.rsplit_once('/') {
                if !dirs.iter().any(|d| d == dir) {
                    dirs.push(dir.to_string());
                }
            }
        }
    };
    for inj in &c.spec.injections {
        match inj {
            Injection::TreePatch {
                tree: Tree::Release,
                patch,
            } => {
                if let Ok(t) = fs::read_to_string(patch) {
                    scan(&t, &mut add, &mut other_dirs);
                }
            }
            Injection::Embed(e) if e.tree() == Tree::Release => {
                scan(e.patch(), &mut add, &mut other_dirs)
            }
            _ => {}
        }
    }
    let release_tree = c.spec.tree(Tree::Release);
    // A port branch's own commits change specs no variant patch touches
    // (systemd.spec on experimental/systemd-*): amended in review at the same
    // NEVR, they must be judged by the ledger too, or the old build ships.
    if let Some(base) = c.spec.port_base.clone() {
        match git(&release_tree, &["merge-base", &base, "HEAD"]).and_then(|mb| git(&release_tree, &["diff", "--name-only", mb.trim(), "HEAD", "--", "SPECS"])) {
            Ok(names) => {
                let as_diff: String = names.lines().filter(|l| !l.trim().is_empty()).map(|l| format!("+++ b/{}\n", l.trim())).collect();
                scan(&as_diff, &mut add, &mut other_dirs);
            }
            Err(e) => c.say(&format!("  [warn] the specs the port branch changes against {base} are unknown ({e}): they are not in the purge floor")),
        }
    }
    // A patch in a subdirectory (SPECS/linux/6.1/CVE/x.patch) belongs to the
    // specs of the nearest directory up that has any.
    for dir in &other_dirs {
        let mut d = dir.as_str();
        loop {
            let mut specs: Vec<String> = fs::read_dir(release_tree.join(d))
                .map(|it| {
                    it.flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .filter(|n| n.ends_with(".spec"))
                        .collect()
                })
                .unwrap_or_default();
            if !specs.is_empty() {
                specs.sort();
                for s in specs {
                    add(&format!("{d}/{s}"));
                }
                break;
            }
            match d.rsplit_once('/') {
                Some((parent, _)) if parent != "SPECS" => d = parent,
                _ => break,
            }
        }
    }
    for pkg in ["photon-os-installer", "stig-hardening"] {
        add(&format!("SPECS/{pkg}/{pkg}.spec"));
    }
    // the kernel floor is the build's kernel directories, both flavours
    match kernel_dirs_of(c) {
        Ok(k) => {
            for f in ["linux", "linux-esx"] {
                let rel = k.dir(f).strip_prefix(&release_tree).map(|r| r.to_string_lossy().to_string()).unwrap_or_default();
                add(&format!("{rel}/{f}.spec"));
            }
        }
        Err(e) => c.say(&format!("  [warn] {e}: the kernel specs are not in the purge floor")),
    }
    out
}

/// An RPM that fails its own signature/digest check.
///
/// A truncated package from an interrupted build is not detected by anything
/// downstream; it simply fails at install time, deep inside the ISO build,
/// with an error that names the package but not the reason.
fn purge_corrupt_rpms(c: &mut Ctx, stage: &Path) -> u32 {
    let dir = stage.join("RPMS/x86_64");
    if !dir.is_dir() {
        return 0;
    }
    let mut n = 0;
    for p in crate::build::find_files_rec(&dir, "", ".rpm") {
        if !ok(Path::new("/"), "rpm", &["-K", &p.to_string_lossy()]) {
            if fs::remove_file(&p).is_ok() {
                c.say(&format!("  removed corrupted RPM: {}", basename(&p)));
                n += 1;
            }
        }
    }
    n
}

/// Unmount the sandbox tree and kill what is still living in it.
///
/// Match a process by its ROOT under the stage, never by a pattern on its
/// command line and never by mount point: a pattern naming this build matches
/// this build, and killing your own waiter is a lesson already learned.
///
/// This function used to run `fuser -km <mountpoint>` over each sandbox mount
/// first. Every stage/photonroot mount is an overlay or bind mount whose
/// backing filesystem is the ROOT filesystem, and `fuser -m` reports every
/// process using that filesystem - every process on the machine. On
/// 2026-09-11 a kernel BuildRequires failure drove the retry path here twice
/// and each sweep SIGKILLed PID 1 with everything else, taking the WSL2
/// instance down mid-build; the only trace was a build log ending at
/// "cleaning stale sandboxes" followed by a bare PID list with 1 and 2 in it.
/// The /proc root scan below is the whole of the kill step now.
///
/// Gradle daemons outlive their build. kafka builds with gradle, and a daemon
/// left from a failed attempt keeps holding
/// `<sandbox>/root/.gradle/caches/*/zinc-*/zinc-*.lock`, so the next attempt
/// dies with "Timeout waiting to lock zinc-..." - which is how kafka broke a
/// canister ISO while nothing was wrong with kafka.
/// Processes whose root is under `stage`: a build sandbox in use.
pub fn processes_rooted_under(stage: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir("/proc") {
        for e in rd.flatten() {
            let name = e.file_name();
            let Some(pid) = name.to_str().filter(|s| s.chars().all(|c| c.is_ascii_digit())) else { continue };
            if pid == "1" {
                continue;
            }
            if fs::read_link(format!("/proc/{pid}/root")).is_ok_and(|t| t.starts_with(stage)) {
                out.push(pid.to_string());
            }
        }
    }
    out
}

/// Unmount sandbox mounts a stopped build left under `stage/photonroot`.
///
/// Only when nothing runs inside the stage: a mount with a process rooted
/// under it is a build in progress, and that is refused, never cleaned. The
/// mount points come from the mount table, deepest first; nothing is killed.
pub fn unmount_stale_sandboxes(stage: &Path) -> Result<usize, String> {
    let live = processes_rooted_under(stage);
    if !live.is_empty() {
        return Err(format!(
            "{}: a build is running in its sandbox (pid {})",
            stage.display(),
            live.join(", ")
        ));
    }
    let prefix = stage.join("photonroot");
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mut mps: Vec<String> = table
        .lines()
        .filter_map(|l| l.split(' ').nth(4).map(str::to_string))
        .filter(|m| Path::new(m).starts_with(&prefix))
        .collect();
    mps.sort_unstable();
    mps.dedup();
    mps.reverse();
    for mp in &mps {
        if !ok(Path::new("/"), "umount", &[mp]) && !ok(Path::new("/"), "umount", &["-l", mp]) {
            return Err(format!("{mp}: cannot be unmounted"));
        }
    }
    Ok(mps.len())
}

/// Photon sandbox containers (`photon-sandbox-*`) with a mount source under
/// `stage`, removed; how many. Another stage's are never touched.
fn reap_sandbox_containers(stage: &Path) -> usize {
    let Ok(ids) = run(Path::new("/"), "docker", &["ps", "-aq", "--filter", "name=^photon-sandbox-"]) else { return 0 };
    let mut n = 0;
    for id in ids.split_whitespace() {
        let Ok(srcs) = run(Path::new("/"), "docker", &["inspect", "--format", "{{range .Mounts}}{{.Source}}\n{{end}}", id]) else { continue };
        if sandbox_container_of(&srcs, stage) && ok(Path::new("/"), "docker", &["rm", "-f", id]) {
            n += 1;
        }
    }
    n
}

/// Does a container with these mount sources (one per line) belong to
/// `stage`: some source under it (the Docker socket and /dev/shm are not).
fn sandbox_container_of(sources: &str, stage: &Path) -> bool {
    sources.lines().map(str::trim).filter(|s| !s.is_empty()).any(|s| Path::new(s).starts_with(stage))
}

fn clean_sandboxes(c: &mut Ctx, stage: &Path) {
    let root = stage.join("photonroot");
    // this stage's sandboxes only: a mount of ANOTHER root's stage/photonroot
    // (the mainline stage while a subrelease builds) is a live build
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mut mps: Vec<&str> = table
        .lines()
        .filter_map(|l| l.split(' ').nth(4))
        .filter(|m| Path::new(m).starts_with(&root))
        .collect();
    mps.dedup();
    mps.sort_unstable();
    mps.reverse();
    // Holders are killed by the /proc root scan below, not by mount point.
    for mp in &mps {
        if !ok(Path::new("/"), "umount", &[mp]) {
            let _ = ok(Path::new("/"), "umount", &["-l", mp]);
        }
    }
    if !mps.is_empty() {
        c.say(&format!("  unmounted {} sandbox mount(s)", mps.len()));
    }

    let mut killed = 0;
    if let Ok(rd) = fs::read_dir("/proc") {
        for e in rd.flatten() {
            let name = e.file_name();
            let Some(pid) = name
                .to_str()
                .filter(|s| s.chars().all(|c| c.is_ascii_digit()))
            else {
                continue;
            };
            // PID 1 is init: killing it ends the instance, not a sandbox.
            if pid == "1" {
                continue;
            }
            let Ok(target) = fs::read_link(format!("/proc/{pid}/root")) else {
                continue;
            };
            if target.starts_with(stage) {
                if ok(Path::new("/"), "kill", &["-9", pid]) {
                    killed += 1;
                }
            }
        }
    }
    if killed > 0 {
        c.say(&format!(
            "  killed {killed} process(es) rooted under the stage"
        ));
    }
    // Photon's Sandbox.py runs some steps in containers named
    // photon-sandbox-<package>, started through the Docker socket with no
    // label of ours, so a stopped job leaves them running. The next build of
    // that package in this stage collides with the name. Those whose mounts
    // lie under this stage are this stage's; no process runs inside it here.
    let reaped = reap_sandbox_containers(stage);
    if reaped > 0 {
        c.say(&format!("  removed {reaped} sandbox container(s) left in this stage by an earlier run"));
    }

    for p in crate::build::find_files_rec(stage, "", ".lock") {
        if p.to_string_lossy().contains("/.gradle/") {
            let _ = fs::remove_file(&p);
        }
    }
    if root.is_dir() {
        if let Ok(rd) = fs::read_dir(&root) {
            for e in rd.flatten() {
                let p = e.path();
                let _ = if p.is_dir() {
                    fs::remove_dir_all(&p)
                } else {
                    fs::remove_file(&p)
                };
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 6. make, 7. post
// ---------------------------------------------------------------------------

/// The retry loop, with the stall detector that stops it being a waste.
///
/// "progress" is the number of files touched anywhere under the stages since a
/// marker was dropped. If two consecutive attempts fail with the SAME make exit
/// code and both touch nothing, the build is stuck in the same deterministic
/// way; retrying burns the remaining budget re-running for hours to reproduce
/// one error. Ten attempts of a flaky failure is worth having. Ten attempts of
/// a deterministic one is not.
/// How many times a failing make is worth retrying.
///
/// Named once. It appeared as a literal in the dry-run text, the loop bound
/// and the per-attempt message, which is three places to change and two to
/// forget.
const MAKE_ATTEMPTS: u32 = 10;

/// Build parallelism, from the host rather than from a literal.
///
/// `-j8`/`THREADS=8` were hardcoded here and in `runPh5_normal.sh` before it,
/// so a 14-core host built at 8 and a 4-core host oversubscribed at 8.
///
/// `MC_BUILD_THREADS` overrides outright, for a host that must be pinned.
fn build_threads() -> usize {
    if let Ok(v) = std::env::var("MC_BUILD_THREADS") {
        if let Ok(n) = v.trim().parse::<usize>() {
            if n > 0 {
                return n;
            }
        }
    }
    threads_for(
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(8),
    )
}

/// `roundup((cpus - 4) * 4/5)`, floored at 1.
///
/// Reserve four cores outright, then take four fifths of what is left. The
/// reservation is what keeps this host usable: it is shared, and a kernel
/// compile that takes every core starves the jobs running beside it. The four
/// fifths leaves the scheduler somewhere to put I/O while the compile runs.
///
/// On the 14-core host this yields exactly 8 - the value the scripts
/// hardcoded - so the derivation reproduces the number that was already known
/// to work here, rather than changing behaviour under the mission.
///
/// Floored at 1 because the formula goes to zero at four cores and negative
/// below, and `make -j0` is not a build.
fn threads_for(cpus: usize) -> usize {
    let usable = cpus.saturating_sub(4);
    // ceiling division without div_ceil, which is newer than this crate's floor
    (((usable * 4) + 4) / 5).max(1)
}

pub fn make_and_deliver(c: &mut Ctx) -> Result<PathBuf, String> {
    let release = c.spec.tree(Tree::Release);
    let stage = release.join("stage");
    let common_stage = c.spec.tree(Tree::Common).join("stage");
    let target = c.spec.canister.make_target();
    let j = build_threads();
    let jflag = format!("-j{j}");
    let threads = format!("THREADS={j}");
    if !c.spec.packages.is_empty() {
        return make_packages(c, &release, &stage, &common_stage, &jflag, &threads);
    }
    if c.dry {
        c.say(&format!(
            "  would run: make {jflag} {} {} {threads}, up to {MAKE_ATTEMPTS} attempts",
            target,
            if target == "image" {
                format!("IMG_NAME={}", c.spec.img.as_str())
            } else {
                String::new()
            }
        ));
        return Ok(PathBuf::from("(dry-run: no ISO)"));
    }

    // Phase A exists to produce the canister. When the purge restored it
    // from the kernel store (identical inputs, verified bytes), `make linux`
    // would only rebuild what is already here. The planner chose phase A
    // because no canister was in the stage, so one present now is the store's.
    if c.spec.canister == CanisterMode::EquivalentA {
        let nevr = c.spec.canister_nevr.clone().unwrap_or_default();
        if let Some(p) =
            crate::build::find_files_rec(&stage.join("RPMS"), "linux-fips-canister", ".rpm")
                .into_iter()
                .find(|p| crate::canister::is_canister_rpm_of(&basename(p), &nevr))
        {
            c.say(&format!(
                "  phase A skipped: linux-fips-canister-{nevr} is already in the stage ({}), \
restored from the kernel store or left by an earlier phase A",
                p.display()
            ));
            return Ok(p);
        }
    }

    // Sandboxes a previous run left behind (a failed package's is kept for
    // debugging, mounts and all) are cleaned before the first attempt too,
    // not only between attempts.
    c.say("  cleaning sandboxes left by an earlier run");
    clean_sandboxes(c, &stage);

    // The package builder skips an image package that is already built
    // without looking at its Requires (specdata::DEPS_DRIVER), so a runtime
    // dependency whose spec moved to a new NEVR is never built. Those go into
    // the pre-build, ahead of the kernel profile's own.
    let mut prebuild = c.spec.prebuild.clone();
    if target == "image" {
        for spec in unbuilt_runtime_specs(c, &release, &stage)? {
            if !prebuild.contains(&spec) {
                prebuild.push(spec);
            }
        }
    }

    let marker = stage.join(".sharukhan-iso-marker");
    let _ = fs::write(&marker, "");
    let (mut prev_rc, mut prev_progress) = (i32::MIN, u64::MAX);
    let mut attempt_start = std::time::SystemTime::now();
    // The package store files what this build made in any attempt: a
    // package built in a failed attempt and skipped by the next is filed
    // too. Each spec is still judged by its own build start (its LOGS dir).
    let build_start = attempt_start;
    let mut pkgstore = if target == "image" { pkgstore_open(c, &release) } else { None };

    for attempt in 1..=MAKE_ATTEMPTS {
        if attempt > 1 {
            // the next attempt rewrites stage/LOGS: keep what the last one failed with
            let keep = crate::config::Config::load().build_log_dir.join("failed-attempts").join(format!(
                "{}-{}-attempt{}",
                release.file_name().and_then(|n| n.to_str()).unwrap_or("release"),
                crate::job::stamp(),
                attempt - 1
            ));
            match preserve_failed_logs(&stage, attempt_start, &keep) {
                Ok(kept) if !kept.is_empty() => c.say(&format!("  attempt {}: kept the logs of {} in {}", attempt - 1, kept.join(", "), keep.display())),
                Ok(_) => {}
                Err(e) => c.say(&format!("  [warn] attempt {}: the failed packages' logs were not kept: {e}", attempt - 1)),
            }
            c.say(&format!(
                "  attempt {attempt}: cleaning sandboxes from the previous attempt"
            ));
            clean_sandboxes(c, &stage);
        }
        attempt_start = std::time::SystemTime::now();
        // A kernel profile's pre-build: its own make run, part of the attempt,
        // so a failure is retried and judged like any other - never skipped.
        //
        // One package per make, by its own target (build.py -t <pkg>), not
        // `make pkgs=a,b,c`: that path (buildGivenPackages) never creates the
        // base sandbox, so after the phase-B purge invalidates sandboxBase
        // every package fails with "special device overlay does not exist".
        // The per-package target goes through buildPackages, which creates it.
        if target == "image" && !prebuild.is_empty() {
            c.say(&format!(
                "  attempt {attempt}/{MAKE_ATTEMPTS}: pre-build {} package(s): {}",
                prebuild.len(),
                prebuild.join(", ")
            ));
            let mut prc = 0;
            for p in &prebuild {
                if let Some(ps) = pkgstore.as_mut() {
                    pkgstore_lookup(c, ps, &release, &stage, std::slice::from_ref(p));
                }
                prc = crate::builder::make_command(&release, &[&jflag, p.as_str(), &threads], &mut |l| c.say(l))?
                    .status()
                    .map_err(|e| format!("running the pre-build of {p}: {e}"))?
                    .code()
                    .unwrap_or(-1);
                if prc != 0 {
                    c.say(&format!("  attempt {attempt}: pre-build of {p} exited {prc}"));
                    break;
                }
            }
            if prc == 0 {
                if let Some(ps) = pkgstore.as_mut() {
                    pkgstore_file(c, ps, &release, &stage, build_start);
                }
                let left = crate::bootstrap::retire(&stage, &mut |l| c.say(l))?;
                if !left.is_empty() {
                    return Err(format!(
                        "the pre-build did not build the tree's own {}: the published bootstrap RPM would reach the media",
                        left.join(", ")
                    ));
                }
            }
            if prc != 0 {
                let progress = count_newer(&[&stage, &common_stage], &marker);
                c.say(&format!(
                    "  attempt {attempt}: pre-build exited {prc} ({progress} file(s) touched since marker)"
                ));
                if attempt > 1 && prc == prev_rc && progress == 0 && prev_progress == 0 {
                    return Err(format!(
                        "the pre-build failed identically twice (exit {prc}, no new output): \
                         deterministic, not flaky. Fix it and re-run."
                    ));
                }
                prev_rc = prc;
                prev_progress = progress;
                continue;
            }
        }
        if let Some(ps) = pkgstore.as_mut() {
            let names = image_make_targets(&c.spec.tree(Tree::Common), c.spec.img);
            pkgstore_lookup(c, ps, &release, &stage, &names);
        }
        let img = format!("IMG_NAME={}", c.spec.img.as_str());
        let mut args: Vec<&str> = vec!["make", &jflag, target];
        if target == "image" {
            args.push(&img);
        }
        args.push(&threads);
        c.say(&format!(
            "  attempt {attempt}/{MAKE_ATTEMPTS}: {} (cwd {}, builder {:?})",
            args.join(" "),
            release.display(),
            crate::builder::mode()?
        ));
        let t0 = std::time::SystemTime::now();
        let mut cmd = crate::builder::make_command(&release, &args[1..], &mut |l| c.say(l))?;
        let status = match c.spec.make_log.clone() {
            Some(log) => {
                c.say(&format!("  make output -> {}", log.display()));
                crate::tslog::run_to_log(&mut cmd, &log).map_err(|e| format!("running make: {e}"))?
            }
            None => cmd.status().map_err(|e| format!("running make: {e}"))?,
        };
        let rc = status.code().unwrap_or(-1);
        let secs = t0.elapsed().map(|d| d.as_secs()).unwrap_or(0);
        c.say(&format!(
            "  attempt {attempt}: make exited {rc} after {}m{:02}s",
            secs / 60,
            secs % 60
        ));

        // Phase A is not judged by make's exit code but by whether the artifact
        // it exists to produce is on disk.
        if c.spec.canister == CanisterMode::EquivalentA {
            let nevr = c.spec.canister_nevr.clone().unwrap_or_default();
            if let Some(p) =
                crate::build::find_files_rec(&stage.join("RPMS"), "linux-fips-canister", ".rpm")
                    .into_iter()
                    .find(|p| crate::canister::is_canister_rpm_of(&basename(p), &nevr))
            {
                c.say(&format!("  phase A produced: {}", p.display()));
                return Ok(p);
            }
            return Err(format!(
                "phase A did not produce linux-fips-canister-{nevr} (make rc={rc})"
            ));
        }

        if let Some(iso) = find_iso(&stage, &common_stage, &marker) {
            c.say(&format!("  built ISO: {}", iso.display()));
            if let Some(ps) = pkgstore.as_mut() {
                pkgstore_file(c, ps, &release, &stage, build_start);
            }
            // The Azure variant: the installed system's console is the
            // target's serial port (azure.rs), set on the composed media.
            let azure = c.spec.injections.iter().find_map(|i| match i {
                Injection::KernelConfig { arch, .. } => Some(arch.clone()),
                _ => None,
            });
            if let Some(arch) = azure {
                let a = crate::remaster::Arch::parse(&arch)?;
                crate::azure::installer_console(&iso, a, &mut |l| c.say(l))?;
            }
            return deliver(c, &iso, true);
        }

        let progress = count_newer(&[&stage, &common_stage], &marker);
        c.say(&format!(
            "  attempt {attempt}: no ISO (make exit={rc}, {progress} file(s) touched since marker)"
        ));
        if attempt > 1 && rc == prev_rc && progress == 0 && prev_progress == 0 {
            return Err(format!(
                "attempt {attempt} failed identically to attempt {} (same make exit \
                 code, zero new output both times). That is a deterministic failure, \
                 not a flaky one - further retries would reproduce it. Fix the build \
                 error and re-run.",
                attempt - 1
            ));
        }
        prev_rc = rc;
        prev_progress = progress;
    }
    Err("exhausted all 10 attempts without producing an ISO".into())
}

// ---------------------------------------------------------------------------
// the package store (see pkgstore.rs)
// ---------------------------------------------------------------------------

/// What one build keeps for the package store between its makes.
struct PkgStore {
    session: crate::pkgstore::Session,
    ctx: crate::pkgstore::KeyCtx,
    store: PathBuf,
    remote: Option<crate::pkgstore::Remote>,
    repo_url: String,
    snapshot_url: String,
    /// the same with the consumed release's $releasever (ExtraBuildRequires)
    repo_url_c: String,
    snapshot_url_c: String,
    filed: std::collections::BTreeSet<String>,
    /// the parameters read from the config files; the plan driver's
    /// effective ones (the make variables included) are hashed over them
    base_params: String,
    /// where the plan driver's package-builder logs go: outside the stage,
    /// so a lookup is never mistaken for build progress (count_newer)
    plan_logs: PathBuf,
    /// $releasever, $basearch and SUBRELEASE in the repository URLs
    url_vars: (String, String, String),
    /// the published side as this build's first make began (see note_stamp)
    make_stamp: Option<Result<String, String>>,
    /// how the published side is read (tests inject their own)
    stamp_fn: fn(&Path, &str, &str) -> Result<String, String>,
    fetch_fn: fn(&Path, &str, &str) -> crate::pkgstore::Remote,
    /// the stage as each make of this build began (after its lookups)
    marks: Vec<crate::pkgstore::MakeMark>,
}

impl PkgStore {
    fn cache(&self) -> PathBuf {
        self.store.join(".remote")
    }

    fn consume_differs(&self) -> bool {
        (&self.repo_url_c, &self.snapshot_url_c) != (&self.repo_url, &self.snapshot_url)
    }

    fn stamp_now(&self) -> Result<String, String> {
        let a = (self.stamp_fn)(&self.cache(), &self.repo_url, &self.snapshot_url)?;
        if !self.consume_differs() {
            return Ok(a);
        }
        let b = (self.stamp_fn)(&self.cache(), &self.repo_url_c, &self.snapshot_url_c)?;
        Ok(format!("{a}+{b}"))
    }

    /// Record the published side as a make begins: the build's first make
    /// sets it, and any later one that reads otherwise spoils it for the rest
    /// of the build (what is filed may come from any attempt).
    fn note_stamp(&mut self, now: Result<String, String>) {
        self.make_stamp = match self.make_stamp.take() {
            None => Some(now),
            Some(Ok(a)) if now.as_ref() == Ok(&a) => Some(Ok(a)),
            Some(_) => Some(Err("it changed between this build's makes".into())),
        };
        // the cached candidates must be the ones the make begins with
        if let (Some(r), Some(Ok(s))) = (&self.remote, &self.make_stamp) {
            if r.stamp.as_ref() != Some(s) {
                self.remote = None;
            }
        }
    }
}

/// Whether the build runs the packages' %check (build.py: the build
/// config's rpm-check-flag, or the make variable RPMCHECK). Those builds
/// differ by more than a macro, and their results are not shared.
///
/// The package builder tests the flag by Python truth, and build.py stores
/// a non-empty RPMCHECK that strtobool does not read as true as that very
/// string - "0" included, which is truthy. So any non-empty RPMCHECK is check
/// mode, and a config value is on when Python would call it true.
fn rpm_check_on(common_params: &serde_json::Value, release_params: &serde_json::Value, env: Option<&str>) -> bool {
    if env.is_some_and(|e| !e.is_empty()) {
        return true;
    }
    let truthy = |v: &serde_json::Value| match v {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Number(n) => n.as_f64().unwrap_or(1.0) != 0.0,
        serde_json::Value::Array(a) => !a.is_empty(),
        serde_json::Value::Object(o) => !o.is_empty(),
    };
    // the release config's value replaces the common one (build.py merges)
    match release_params.get("rpm-check-flag") {
        Some(v) => truthy(v),
        None => truthy(&common_params["rpm-check-flag"]),
    }
}

fn json_file(p: &Path) -> serde_json::Value {
    fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(serde_json::Value::Null)
}

/// build.py's merge_dicts: the release config's values over the common
/// ones, a dict merged into a dict recursively, anything else (a list
/// included) replacing what was there. The two are the values of one key
/// (`photon-build-param`): one the release config lacks (Null) leaves the
/// common value; a release dict over a common value that is not a dict
/// (or missing) merges into {}, as merge_dicts replaces it with that dict.
fn merged_params(common: &serde_json::Value, release: &serde_json::Value) -> serde_json::Value {
    let r = match release {
        serde_json::Value::Null => return common.clone(),
        serde_json::Value::Object(r) => r,
        other => return other.clone(),
    };
    let mut m = common.as_object().cloned().unwrap_or_default();
    for (k, v) in r {
        let next = match m.get(k) {
            Some(old) if old.is_object() && v.is_object() => merged_params(old, v),
            _ => v.clone(),
        };
        m.insert(k.clone(), next);
    }
    serde_json::Value::Object(m)
}

/// The build parameters that do not reach a package build: the ISO
/// composer's (`poi-image`, `target`), the thread count, the log level, the
/// scheduler server; `photon-subrelease` is keyed as the builder's
/// `photon_subrelease` macro, and `pkg-build-options` by the content of the
/// file in effect, per spec (its path is this root's). The plan driver skips the same names
/// (specdata::PLAN_DRIVER).
pub(crate) const PARAMS_NOT_KEYED: &[&str] = &["poi-image", "target", "threads", "loglevel", "photon-subrelease", "start-scheduler-server", "pkg-build-options"];

/// The build-config.json values that reach a package build: the common
/// `photon-build-param` with the release's merged over it (build.py's
/// merge_dicts), without [`PARAMS_NOT_KEYED`]. The files' other keys are
/// paths of this root (photon-path, stage-path, ...) and are not keyed.
fn config_params_key(cp: &serde_json::Value, rp: &serde_json::Value) -> String {
    let mut m = merged_params(cp, rp);
    if let Some(o) = m.as_object_mut() {
        for k in PARAMS_NOT_KEYED {
            o.remove(*k);
        }
    }
    sha256::bytes(serde_json::to_string(&m).unwrap_or_default().as_bytes())
}

/// The package builder's own code, as it reaches a package build: every file
/// of support/package-builder (no byte-code caches, no tests), what it
/// copies into each sandbox (`copy-to-sandbox` of the merged parameters:
/// a file by its bytes, a directory by its sorted relative paths and their
/// bytes; relative to the common tree, or absolute as it is), and the
/// toolchain lists. The build driver is keyed as code (build.py and the
/// Makefiles); of the data, only what a package build reads (see below).
/// build-config.json is not: its values reach the key as the merged,
/// filtered parameters ([`config_params_key`] and the plan driver's
/// PARAM lines). None only when one of them cannot be read.
fn builder_code_hash(common: &Path, release: &Path, params: &serde_json::Value) -> Option<String> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    // the package builder, the spec checker build.py imports, and the spec
    // generator the package stage runs (build.py RpmBuildTarget.__init__:
    // generate-specs-from-templates.sh)
    for dir in ["support/package-builder", "support/spec-checker", "support/spec-generator"] {
        let d = common.join(dir);
        files.extend(crate::build::find_files_rec(&d, "", "").into_iter().filter_map(|f| {
            let r = f.strip_prefix(common).ok()?.to_string_lossy().into_owned();
            let inner = f.strip_prefix(&d).ok()?.to_string_lossy().into_owned();
            (!inner.contains("__pycache__") && !inner.ends_with(".pyc") && !inner.starts_with("tests/")).then_some((r, f))
        }));
    }
    // The build driver as code: build.py and the Makefiles that run it.
    for (tree, label, name) in [(common, "common", "build.py"), (common, "common", "Makefile"), (release, "release", "Makefile")] {
        files.push((format!("{label}:{name}"), tree.join(name)));
    }
    // The data a PACKAGE build reads (build.py's package path, traced):
    // - kernel-deps.json: Build_Config.setKernelDepsPath prefers the release
    //   tree's common/data copy, else the common one; RpmBuildTarget.__init__
    //   hands it to generate-specs-from-templates.sh. Keyed as the one in
    //   effect.
    // - builder-pkg-preq.json: constants.setPkgPreqPath (build.py main), read
    //   by constants.py for the toolchain lists. Pushed below.
    // - the pkg-build-options file in effect: Builder.get_packages_with_
    //   build_options. Keyed per spec by content (KeyCtx::build_options, from
    //   the plan driver), so another spec's entry does not change this key.
    // Not read by a package build, so not keyed:
    // - packages_*.json and build_install_options_*.json: the image stage
    //   (BuildImage, packages_minimal & co. choose what `make image` builds;
    //   the plan names those specs: image_make_targets);
    // - packageWeights.json: Scheduler._parseWeights, the build order only;
    // - distributed_build_options.json: the distributed-build target only.
    let kd_rel = release.join("common/data/kernel-deps.json");
    let kd = if kd_rel.is_file() { kd_rel } else { common.join("common/data/kernel-deps.json") };
    files.push(("kernel-deps.json".into(), kd));
    if let Some(m) = params["copy-to-sandbox"].as_object() {
        for v in m.values() {
            let src = v["src"].as_str()?;
            let p = if Path::new(src).is_absolute() { PathBuf::from(src) } else { common.join(src) };
            let md = fs::metadata(&p).ok()?;
            if md.is_dir() {
                let mut inner: Vec<PathBuf> = crate::build::find_files_rec(&p, "", "");
                inner.sort();
                if inner.is_empty() {
                    files.push((format!("{src}/"), PathBuf::new()));
                }
                for f in inner {
                    let rel = f.strip_prefix(&p).ok()?.to_string_lossy().into_owned();
                    files.push((format!("{src}/{rel}"), f));
                }
            } else {
                files.push((src.to_string(), p));
            }
        }
    }
    files.push(("common/data/builder-pkg-preq.json".into(), common.join("common/data/builder-pkg-preq.json")));
    files.sort();
    files.dedup();
    let mut acc = String::new();
    for (label, f) in &files {
        let h = if f.as_os_str().is_empty() { "empty-dir".to_string() } else { sha256::file(f).ok()? };
        acc.push_str(&format!("{label}\t{h}\n"));
    }
    Some(sha256::bytes(acc.as_bytes()))
}

/// Why the store is off for the builder in `common`, if it is: its
/// PackageBuilder.py does not record the final build inputs at info.
fn inputs_record_off(common: &Path) -> Option<String> {
    let f = common.join(INPUTS_RECORD_FILE);
    match fs::read_to_string(&f).map(|t| inputs_record(&t)) {
        Ok(InputsRecord::AtInfo) => None,
        Ok(_) => Some(format!(
            "the package builder does not log its final build inputs at info ({} without the package-builder-inputs-at-info fixup)",
            f.display()
        )),
        Err(e) => Some(format!("{}: {e}", f.display())),
    }
}

/// Set up the package store for this build, or say why it is not used.
fn pkgstore_open(c: &mut Ctx, release: &Path) -> Option<PkgStore> {
    if c.dry {
        return None;
    }
    if !crate::pkgstore::enabled_env() {
        c.say("  package store: off (SHARUKHAN_PKG_STORE)");
        return None;
    }
    {
        let common = c.spec.tree(Tree::Common);
        let cp = json_file(&common.join("build-config.json"));
        let rp = json_file(&release.join("build-config.json"));
        if rpm_check_on(&cp["photon-build-param"], &rp["photon-build-param"], std::env::var("RPMCHECK").ok().as_deref()) {
            c.say("  package store off: rpm check mode");
            return None;
        }
    }
    if !matches!(crate::builder::mode(), Ok(crate::builder::Mode::Container)) {
        c.say("  package store: not used - the builder is the host, which has no image digest to key builds on");
        return None;
    }
    let mut lines = Vec::new();
    let image = crate::builder::ensure(&mut |l| lines.push(l.to_string())).ok();
    for l in lines {
        c.say(&l);
    }
    let id = image.and_then(|t| {
        Command::new("docker").args(["image", "inspect", "--format", "{{.Id}}", &t]).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    });
    let Some(builder_image) = id.filter(|i| i.starts_with("sha256:")) else {
        c.say("  package store: not used - the builder image's digest cannot be read");
        return None;
    };
    let common = c.spec.tree(Tree::Common);
    let rel_cfg = json_file(&release.join("build-config.json"));
    let com_cfg = json_file(&common.join("build-config.json"));
    let rp = &rel_cfg["photon-build-param"];
    let cp = &com_cfg["photon-build-param"];
    // what reaches a package build; the ISO composer, the target and the
    // thread count do not
    // The store files a build only with the sandbox's installed set, which
    // the builder logs at info only with the fixup in effect. This runs in
    // the make stage, after every injection: the tree, and so the builder
    // code hash below, is the one the build runs.
    if let Some(why) = inputs_record_off(&common) {
        c.say(&format!("  package store off: {why}"));
        return None;
    }
    let Some(builder_code) = builder_code_hash(&common, release, &merged_params(cp, rp)) else {
        c.say("  package store: not used - the package builder's code cannot be read");
        return None;
    };
    let s = |v: &serde_json::Value| v.as_str().unwrap_or("").to_string();
    // set from the plan driver's effective options file (pkgstore_plan)
    let build_options = std::collections::BTreeMap::new();
    let arch = std::env::consts::ARCH.to_string();
    let release_version = s(&rp["photon-release-version"]);
    let sub = s(&rp["photon-subrelease"]);
    let base_params = config_params_key(cp, rp);
    let root_label = c.spec.base_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| c.spec.base_dir.display().to_string());
    let plan_logs = crate::config::Config::load().build_log_dir.join("pkg-store-plan").join(&root_label);
    let ctx = crate::pkgstore::KeyCtx {
        arch: arch.clone(),
        // set from the plan driver before every lookup (pkgstore_plan)
        macros: Default::default(),
        // the builder's own values, from the plan driver (apply_plan)
        variant: Default::default(),
        build_options,
        build_params: base_params.clone(),
        builder_code,
        builder_image,
        root_label,
        run_label: std::env::var("SHARUKHAN_JOB").unwrap_or_else(|_| "-".into()),
        // set from the plan driver before every lookup and filing (apply_plan)
        srpm: true,
        debuginfo: true,
        debuginfo_list: Vec::new(),
    };
    let store = crate::pkgstore::store_root(&crate::config::Config::load().work, &c.spec.release);
    let mut lines = Vec::new();
    crate::pkgstore::prune_on_open(&store, store_free_gb(&store), crate::pkgstore::max_gb_env(), &mut |l| lines.push(l.to_string()));
    for l in lines {
        c.say(&l);
    }
    Some(PkgStore {
        session: Default::default(),
        ctx,
        store,
        remote: None,
        // set from the plan driver's effective parameters (pkgstore_plan)
        repo_url: String::new(),
        snapshot_url: String::new(),
        repo_url_c: String::new(),
        snapshot_url_c: String::new(),
        url_vars: (release_version, arch, sub),
        make_stamp: None,
        stamp_fn: crate::pkgstore::remote_stamp,
        fetch_fn: crate::pkgstore::fetch_remote,
        marks: Vec::new(),
        filed: Default::default(),
        base_params,
        plan_logs,
    })
}

/// Free space, in GB, on the filesystem that holds (or will hold) the store.
fn store_free_gb(store: &Path) -> Option<u64> {
    avail_gb(store.ancestors().find(|a| a.exists())?)
}

/// Never shared: every spec that builds a kernel package or the canister.
fn pkgstore_excluded(c: &Ctx, plan: &[crate::pkgstore::SpecPlan]) -> std::collections::BTreeMap<String, String> {
    let fams = slot_families(c);
    plan.iter()
        .filter(|p| p.rpms.iter().any(|(n, _)| fams.contains(n) || crate::canister::is_canister_family(n)))
        .map(|p| (p.spec.clone(), "it builds a kernel or the canister, which the kernel store and the kernel slot keep apart".to_string()))
        .collect()
}

/// The package builder's plan for `names`, with the toolchain every sandbox
/// installs; sets the key's macros and parameters from what the builder
/// itself reads. None, said why, when the plan cannot be read or names a
/// mode the store cannot key.
fn pkgstore_plan(c: &mut Ctx, ps: &mut PkgStore, release: &Path, stage: &Path, names: &[String], expand: bool) -> Option<(Vec<crate::pkgstore::SpecPlan>, Vec<String>)> {
    let common = c.spec.tree(Tree::Common);
    let inputs = crate::specdata::Inputs::from_trees(&common, release.join("build-config.json"));
    let out = match crate::specdata::build_plan(&inputs, &release.join("SPECS"), &stage.join("RPMS"), names, expand, &ps.plan_logs) {
        Ok(p) => p,
        Err(e) => {
            c.say(&format!("  package store: the package builder's plan cannot be read ({e}); not used for this make"));
            return None;
        }
    };
    match apply_plan(&mut ps.ctx, &ps.base_params, &ps.url_vars, &out) {
        Ok((repo, snap, repo_c, snap_c)) => {
            if (&repo, &snap, &repo_c, &snap_c) != (&ps.repo_url, &ps.snapshot_url, &ps.repo_url_c, &ps.snapshot_url_c) {
                (ps.repo_url, ps.snapshot_url, ps.repo_url_c, ps.snapshot_url_c) = (repo, snap, repo_c, snap_c);
                ps.remote = None;
            }
        }
        Err(e) => {
            c.say(&format!("  package store off: {e}"));
            return None;
        }
    }
    // the base sandbox's install list counts like the toolchain: seeds of
    // every closure, and a feeder of every spec
    let mut tc = out.tc;
    tc.extend(out.base);
    Some((out.plans, tc))
}

/// Set the key's builder values from what the plan driver read: the macros,
/// the effective parameters, and the options file in effect (after the
/// release config's merge and the make variables, as build.py reads them).
/// Returns the repository and snapshot URLs in effect, or why the store is
/// off for this make.
fn apply_plan(ctx: &mut crate::pkgstore::KeyCtx, base_params: &str, url_vars: &(String, String, String), out: &crate::pkgstore::PlanOut) -> Result<(String, String, String, String), String> {
    if !out.off.is_empty() {
        return Err(out.off.join("; "));
    }
    if out.macros.is_empty() {
        return Err("the package builder's macros cannot be read".into());
    }
    let Some((srpm, dbg, list)) = &out.flags else {
        return Err("the source/debuginfo switches were not reported".into());
    };
    (ctx.srpm, ctx.debuginfo, ctx.debuginfo_list) = (*srpm, *dbg, list.clone());
    ctx.macros = out.macros.clone();
    // the macros that differ between roots and runs: only as the builder
    // reports them; one it does not report cannot be keyed (pkgstore::compute)
    ctx.variant = crate::pkgstore::VARIANT_MACROS
        .iter()
        .filter_map(|m| out.macros.get(*m).map(|v| (m.to_string(), v.clone())))
        .collect();
    ctx.build_params = sha256::bytes(format!("{base_params}\n{}", out.params.join("\n")).as_bytes());
    ctx.build_options = match &out.opts {
        Some(j) => match serde_json::from_str::<serde_json::Value>(j) {
            Ok(serde_json::Value::Object(m)) => m.into_iter().map(|(k, v)| (k, v.to_string())).collect(),
            _ => return Err("the package build options in effect are not a JSON object".into()),
        },
        None => Default::default(),
    };
    let param = |name: &str| {
        out.params.iter().find_map(|l| l.strip_prefix(&format!("{name} "))).and_then(|j| serde_json::from_str::<String>(j).ok()).unwrap_or_default()
    };
    let (rv0, arch, sub) = url_vars;
    // PHOTON_SUBRELEASE may override the config's subrelease
    let sub = ctx.variant.get("photon_subrelease").unwrap_or(sub);
    // $releasever as tdnf expands it per use: the release's own version
    // (the sandbox's photon-release) without --releasever, the merged
    // photon-release-version-to-consume where the builder passes it
    let rv = Some(param("photon-release-version")).filter(|v| !v.is_empty()).unwrap_or_else(|| rv0.clone());
    let rvc = Some(param("photon-release-version-to-consume")).filter(|v| !v.is_empty()).unwrap_or_else(|| rv.clone());
    // build.py replaces SUBRELEASE in the snapshot URL; tdnf the variables
    let url = |u: String, rv: &str| u.replace("SUBRELEASE", sub).replace("$releasever", rv).replace("$basearch", arch);
    Ok((
        url(param("package-repo-url"), &rv),
        url(param("package-repo-snapshot-file-url"), &rv),
        url(param("package-repo-url"), &rvc),
        url(param("package-repo-snapshot-file-url"), &rvc),
    ))
}

/// Whether a plan's unbuilt specs install from the published repository.
fn needs_remote(plan: &[crate::pkgstore::SpecPlan]) -> bool {
    plan.iter().any(|p| p.unbuilt && (p.strict || p.extra || p.sans || p.stage != crate::pkgstore::Stage::Packages))
}

fn pkgstore_remote(c: &mut Ctx, ps: &mut PkgStore, plan: &[crate::pkgstore::SpecPlan]) -> crate::pkgstore::Remote {
    if !needs_remote(plan) {
        return crate::pkgstore::Remote::none();
    }
    if ps.remote.is_none() {
        c.say(&format!("  package store: reading the published repository {} and the snapshot {}", ps.repo_url, ps.snapshot_url));
        let mut r = (ps.fetch_fn)(&ps.cache(), &ps.repo_url, &ps.snapshot_url);
        if let Err(e) = &r.packages {
            c.say(&format!("  package store: the published repository cannot be identified ({e}): packages that install from it are not shared"));
        }
        if ps.consume_differs() {
            c.say(&format!("  package store: reading the consumed release's repository {} and snapshot {}", ps.repo_url_c, ps.snapshot_url_c));
            let rc = (ps.fetch_fn)(&ps.cache(), &ps.repo_url_c, &ps.snapshot_url_c);
            if let Err(e) = &rc.packages {
                c.say(&format!("  package store: the consumed release's repository cannot be identified ({e}): packages that install from it are not shared"));
            }
            r.stamp = match (r.stamp.take(), rc.stamp.clone()) {
                (Some(a), Some(b)) => Some(format!("{a}+{b}")),
                _ => None,
            };
            r.consume = Some(Box::new(rc));
        }
        ps.remote = Some(r);
    }
    ps.remote.clone().unwrap_or_else(crate::pkgstore::Remote::none)
}

/// Before a pre-build `make <targets>`: reuse what the store holds for the
/// specs that make would build.
fn pkgstore_lookup(c: &mut Ctx, ps: &mut PkgStore, release: &Path, stage: &Path, targets: &[String]) {
    if let Some((plan, tc)) = pkgstore_plan(c, ps, release, stage, targets, true) {
        pkgstore_lookup_plan(c, ps, stage, plan, &tc);
    }
    // the stage as the make begins: filing checks its keys against it
    ps.marks.push(crate::pkgstore::make_mark(stage));
}

/// `rpm -qa` of a base sandbox, run by the builder container's rpm (its
/// rpm version and dbpath are the image's), read-only.
fn base_rpm_query(root: &Path) -> Result<String, String> {
    let args: Vec<std::ffi::OsString> = vec!["--root".into(), root.as_os_str().to_owned(), "-qa".into(), "--qf".into(), crate::pkgstore::BASE_QF.into()];
    let mut cmd = crate::builder::tool_command("rpm", root, &args, &mut |_| {})?;
    let o = cmd.output().map_err(|e| format!("running rpm in the builder: {e}"))?;
    if !o.status.success() {
        return Err(format!("rpm -qa --root {} in the builder failed: {}", root.display(), String::from_utf8_lossy(&o.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// The lookups over a make's plan. The published side is read only when
/// an unbuilt spec installs from it: its stamp is recorded for the filing
/// check then, and never for a plan that reads only the stage.
fn pkgstore_lookup_plan(c: &mut Ctx, ps: &mut PkgStore, stage: &Path, mut plan: Vec<crate::pkgstore::SpecPlan>, tc: &[String]) {
    if !plan.iter().any(|p| p.unbuilt) {
        return;
    }
    if needs_remote(&plan) {
        let now = ps.stamp_now();
        ps.note_stamp(now);
    }
    let excluded = pkgstore_excluded(c, &plan);
    let remote = pkgstore_remote(c, ps, &plan);
    let env = crate::pkgstore::Env {
        store: &ps.store,
        stage,
        ctx: &ps.ctx,
        tc: &tc,
        remote: &remote,
        excluded: &excluded,
        free_gb: store_free_gb(&ps.store),
        max_gb: crate::pkgstore::max_gb_env(),
        makes: &ps.marks,
        base_query: base_rpm_query,
    };
    let mut lines = Vec::new();
    let reused = crate::pkgstore::lookup_all(&mut ps.session, &env, &mut plan, &mut |l| lines.push(l.to_string()));
    for l in lines {
        c.say(&l);
    }
    ps.filed.extend(reused);
}

/// After a successful make: file every package it built since `marker`, in
/// the order they were finished (a dependency before its dependents).
/// `since` is the start of this make attempt: only what the attempt built
/// is filed, and judged against the stage as it stood then.
fn pkgstore_file(c: &mut Ctx, ps: &mut PkgStore, release: &Path, stage: &Path, since: std::time::SystemTime) {
    let mut first: std::collections::BTreeMap<String, std::time::SystemTime> = Default::default();
    for f in crate::build::find_files_rec(&stage.join("RPMS"), "", ".rpm") {
        let Some(t) = fs::metadata(&f).and_then(|m| m.modified()).ok().filter(|t| *t > since) else { continue };
        let Ok(h) = crate::rpmhdr::read(&f) else { continue };
        let Some(spec) = h.sourcerpm.as_deref().and_then(|s| s.strip_suffix(".src.rpm")).and_then(|s| parse_rpm_name(&format!("{s}.x.rpm"))).map(|(n, _, _)| n) else { continue };
        if ps.filed.contains(&spec) {
            continue;
        }
        let e = first.entry(spec).or_insert(t);
        if t < *e {
            *e = t;
        }
    }
    if first.is_empty() {
        return;
    }
    let mut names: Vec<(std::time::SystemTime, String)> = first.into_iter().map(|(n, t)| (t, n)).collect();
    names.sort();
    let names: Vec<String> = names.into_iter().map(|(_, n)| n).collect();
    let Some((plan, tc)) = pkgstore_plan(c, ps, release, stage, &names, false) else { return };
    // describe lists each spec's versions; keep the built ones, in that order
    let mut ordered = Vec::new();
    for n in &names {
        ordered.extend(plan.iter().filter(|p| &p.spec == n && !p.unbuilt).cloned());
    }
    let excluded = pkgstore_excluded(c, &ordered);
    let mut all = ordered.clone();
    for p in &mut all {
        p.unbuilt = true; // for the remote decision: how it was built
    }
    // the published side must read as it did when the attempt's makes began
    let (at_start, now) = if needs_remote(&all) {
        (ps.make_stamp.clone(), ps.stamp_now())
    } else {
        // nothing of it installed from the published side
        (Some(Ok(String::new())), Ok(String::new()))
    };
    if needs_remote(&all) && ps.remote.as_ref().and_then(|r| r.stamp.as_ref()) != now.as_ref().ok() {
        ps.remote = None;
    }
    let remote = pkgstore_remote(c, ps, &all);
    let env = crate::pkgstore::Env {
        store: &ps.store,
        stage,
        ctx: &ps.ctx,
        tc: &tc,
        remote: &remote,
        excluded: &excluded,
        free_gb: store_free_gb(&ps.store),
        max_gb: crate::pkgstore::max_gb_env(),
        makes: &ps.marks,
        base_query: base_rpm_query,
    };
    let mut lines = Vec::new();
    crate::pkgstore::file_checked(&mut ps.session, &env, &ordered, since, at_start.as_ref(), &now, &mut |l| lines.push(l.to_string()));
    for l in lines {
        c.say(&l);
    }
    ps.filed.extend(names);
}

/// `--packages`: one make per package, in the order given, each judged by a
/// binary RPM of that package newer than the start marker.
///
/// make's exit code alone proves nothing here: build.py exits 0 when an RPM
/// at the spec's NEVR is already in the stage, without building anything. A
/// package list exists to get a fresh build, so a 0 with no fresh RPM is an
/// error, never a pass.
/// What the image make builds, as the plan driver names it (`@image` first:
/// the extra packages are left out, as build.py does): the image's
/// package lists (build.py's buildPackagesInJson), or every spec
/// (buildPackagesForAllSpecs) for the full ISO.
fn image_make_targets(common: &Path, img: ImgType) -> Vec<String> {
    let lists = image_package_lists(common, img);
    if lists.is_empty() {
        return vec!["@image".to_string(), "@all".to_string()];
    }
    let arch = format!("packages_{}", std::env::consts::ARCH);
    let mut out: Vec<String> = vec!["@image".to_string()];
    for l in lists {
        let v = json_file(&l);
        for key in ["packages", arch.as_str()] {
            for n in v[key].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
                if !out.iter().any(|o| o == n) {
                    out.push(n.to_string());
                }
            }
        }
    }
    out
}

/// The package lists build.py builds for `img` before it runs poi. The full
/// ISO builds every spec, so nothing it needs can be left unbuilt.
fn image_package_lists(common: &Path, img: ImgType) -> Vec<PathBuf> {
    let data = common.join("common/data");
    let list = match img {
        ImgType::Iso => return Vec::new(),
        ImgType::MinimalIso => "packages_minimal.json",
        ImgType::BasicIso => "packages_basic.json",
        ImgType::RtIso => "packages_rt.json",
    };
    vec![data.join(list), data.join("packages_installer_initrd.json")]
}

/// The specs an already-built image package needs at runtime whose RPMs are
/// not in the stage, named and logged; see specdata::DEPS_DRIVER.
fn unbuilt_runtime_specs(c: &mut Ctx, release: &Path, stage: &Path) -> Result<Vec<String>, String> {
    let common = c.spec.tree(Tree::Common);
    // The composer is the image poi.py will run: the common tree's poi-image,
    // which preflight pointed at the variant's composer, else poi.py's default.
    let image = fs::read_to_string(common.join("build-config.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["photon-build-param"]["poi-image"].as_str().map(str::to_string))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "photon/installer".to_string());
    let roots = c.spec.prebuild.clone();
    let img = c.spec.img;
    let mut lines = Vec::new();
    let r = unbuilt_runtime_specs_for(&common, release, stage, img, roots, &image, &mut |l| lines.push(l.to_string()));
    for l in lines {
        c.say(&l);
    }
    r
}

/// [`unbuilt_runtime_specs`] for any build driver: the release tree as the
/// build will see it (patched), its stage, the image type, extra roots, and
/// the composer image whose STIG set reaches the media.
pub fn unbuilt_runtime_specs_for(
    common: &Path,
    release: &Path,
    stage: &Path,
    img: ImgType,
    mut roots: Vec<String>,
    composer: &str,
    say: &mut dyn FnMut(&str),
) -> Result<Vec<String>, String> {
    let lists = image_package_lists(common, img);
    if lists.is_empty() && roots.is_empty() {
        return Ok(Vec::new());
    }
    // The composer adds its installer's STIG set to the media's package list,
    // so those packages are roots too (aide reaches the media only that way).
    if !lists.is_empty() {
        let stig = crate::poiimage::composer_stig_set(composer)?;
        say(&format!("  the composer {composer} adds its STIG set to the media: {}", stig.join(" ")));
        for p in stig {
            if !roots.contains(&p) {
                roots.push(p);
            }
        }
        // and installs the boot media's own packages, which no package list
        // names: a fresh stage has them only if they are built first
        let boot = crate::poiimage::composer_boot_packages(composer, std::env::consts::ARCH)?;
        if !boot.is_empty() {
            say(&format!("  the composer {composer} installs for the boot media: {}", boot.join(" ")));
        }
        for p in boot {
            if !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    let inputs = crate::specdata::Inputs::from_trees(common, release.join("build-config.json"));
    let unbuilt = crate::specdata::unbuilt_runtime_deps(
        &inputs,
        &release.join("SPECS"),
        &stage.join("RPMS"),
        &roots,
        &lists,
        &stage.join("sharukhan-runtime-deps"),
    )
    .map_err(|e| format!("resolving the image's runtime dependencies: {e}"))?;
    // Toolchain specs first: each later build sandbox installs them, so a
    // package built before them is built with the stage's previous rpm. That
    // made systemd 257.13-6 come out with x86_64-vmware-linux (rpm 4.18's
    // vendor) in its debug paths and build IDs instead of x86_64-unknown-linux.
    let mut unbuilt = unbuilt;
    unbuilt.sort_by_key(|u| !u.toolchain);
    let mut specs: Vec<String> = Vec::new();
    for u in &unbuilt {
        match u.needed_by.strip_suffix("(root)") {
            Some(root) => say(&format!(
                "  {}-{} is not built, and the media need {root} itself: pre-building {}",
                u.spec, u.version, u.spec
            )),
            None => say(&format!(
                "  {}-{} is not built, and the already-built {} requires it: pre-building {}",
                u.spec, u.version, u.needed_by, u.spec
            )),
        }
        if !specs.contains(&u.spec) {
            specs.push(u.spec.clone());
        }
    }
    if unbuilt.is_empty() {
        say("  every runtime dependency of the image's already-built packages is built");
    }
    Ok(specs)
}

fn make_packages(
    c: &mut Ctx,
    release: &Path,
    stage: &Path,
    common_stage: &Path,
    jflag: &str,
    threads: &str,
) -> Result<PathBuf, String> {
    let pkgs = c.spec.packages.clone();
    if c.dry {
        for p in &pkgs {
            c.say(&format!(
                "  would run: sudo make {jflag} {p} {threads}, up to {MAKE_ATTEMPTS} attempts; \
it passes only with a {p} RPM newer than the start marker"
            ));
        }
        return Ok(PathBuf::from("(dry-run: no RPMs)"));
    }
    // The tree is final here, after every injection: a name with no spec is a
    // typo, and make would report it as an unknown target only after the
    // purge and the sandbox cleanup.
    let specs = release.join("SPECS");
    for p in &pkgs {
        let want = format!("{p}.spec");
        if !crate::build::find_files_rec(&specs, p, ".spec")
            .iter()
            .any(|s| basename(s) == want)
        {
            return Err(format!("--packages: no {want} under {}", specs.display()));
        }
    }
    c.say("  cleaning sandboxes left by an earlier run");
    clean_sandboxes(c, stage);
    let marker = stage.join(".sharukhan-iso-marker");
    fs::write(&marker, "").map_err(|e| format!("{}: {e}", marker.display()))?;
    let since = marker
        .metadata()
        .and_then(|m| m.modified())
        .map_err(|e| format!("{}: {e}", marker.display()))?;
    let rpms = stage.join("RPMS");
    let fresh = |p: &str| -> Vec<PathBuf> {
        crate::build::find_files_rec(&rpms, p, ".rpm")
            .into_iter()
            .filter(|f| crate::buildmode::is_binary_rpm_of(&basename(f), p))
            .filter(|f| {
                fs::metadata(f)
                    .and_then(|m| m.modified())
                    .map(|t| t > since)
                    .unwrap_or(false)
            })
            .collect()
    };
    let mut produced = Vec::new();
    for p in &pkgs {
        let (mut prev_rc, mut prev_progress) = (i32::MIN, u64::MAX);
        let mut built = None;
        for attempt in 1..=MAKE_ATTEMPTS {
            if attempt > 1 {
                c.say(&format!("  {p} attempt {attempt}: cleaning sandboxes from the previous attempt"));
                clean_sandboxes(c, stage);
            }
            c.say(&format!(
                "  {p} attempt {attempt}/{MAKE_ATTEMPTS}: sudo make {jflag} {p} {threads} (cwd {})",
                release.display()
            ));
            let t0 = std::time::SystemTime::now();
            let rc = crate::builder::make_command(release, &[jflag, p.as_str(), threads], &mut |l| c.say(l))?
                .status()
                .map_err(|e| format!("running make {p}: {e}"))?
                .code()
                .unwrap_or(-1);
            let secs = t0.elapsed().map(|d| d.as_secs()).unwrap_or(0);
            c.say(&format!(
                "  {p} attempt {attempt}: make exited {rc} after {}m{:02}s",
                secs / 60,
                secs % 60
            ));
            let new = fresh(p);
            if rc == 0 {
                if new.is_empty() {
                    return Err(format!(
                        "make {p} exited 0 but no {p} RPM newer than the start marker is in {}: \
build.py skipped it because one at the spec's NEVR was already there",
                        rpms.display()
                    ));
                }
                built = Some(new);
                break;
            }
            let progress = count_newer(&[stage, common_stage], &marker);
            if attempt > 1 && rc == prev_rc && progress == prev_progress {
                return Err(format!(
                    "make {p} failed identically twice (exit {rc}, no new output in between): \
deterministic, not flaky. Fix it and re-run."
                ));
            }
            prev_rc = rc;
            prev_progress = progress;
        }
        let Some(new) = built else {
            return Err(format!("make {p}: exhausted all {MAKE_ATTEMPTS} attempts"));
        };
        for f in &new {
            c.say(&format!("  built: {}", f.display()));
        }
        produced.extend(new);
    }
    produced
        .into_iter()
        .max_by_key(|f| fs::metadata(f).and_then(|m| m.modified()).ok())
        .ok_or_else(|| "--packages produced nothing".to_string())
}

/// The newest ISO the build wrote: only one modified after `marker`, which is
/// touched before make starts. An older one is not this build's output.
fn find_iso(stage: &Path, common_stage: &Path, marker: &Path) -> Option<PathBuf> {
    let since = marker.metadata().and_then(|m| m.modified()).ok();
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for root in [stage, common_stage] {
        for p in crate::build::find_files_rec(root, "", ".iso") {
            let Ok(md) = p.metadata() else { continue };
            let Ok(t) = md.modified() else { continue };
            if since.is_some_and(|m| t <= m) {
                continue;
            }
            if best.as_ref().map(|(bt, _)| t > *bt).unwrap_or(true) {
                best = Some((t, p));
            }
        }
    }
    best.map(|(_, p)| p)
}

pub(crate) fn count_newer(roots: &[&Path], marker: &Path) -> u64 {
    let Ok(m) = marker.metadata().and_then(|x| x.modified()) else {
        return 0;
    };
    let mut n = 0;
    for r in roots {
        // what the package store placed is not build output either
        let placed: std::collections::BTreeSet<PathBuf> = crate::pkgstore::placed_rels(r).into_iter().map(|rel| crate::pkgstore::stage_path(r, &rel)).collect();
        // Sandboxes are not progress, and a failed one keeps /proc mounted.
        for p in crate::build::find_files_rec_skipping(r, "", "", &["photonroot"]) {
            if placed.contains(&p) {
                continue;
            }
            // the package store's record of where stage RPMs came from
            if p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(crate::pkgstore::PROVENANCE)) {
                continue;
            }
            if let Ok(t) = p.metadata().and_then(|x| x.modified()) {
                if t > m {
                    n += 1;
                }
            }
        }
    }
    n
}

/// Move the ISO out, refusing to overwrite a different image that is already
/// there. An identical one is not an error - it is the same build again.
fn deliver(c: &mut Ctx, iso: &Path, move_source: bool) -> Result<PathBuf, String> {
    let out = &c.spec.output_dir;
    fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let sum = sha256::file(iso)?;
    if let Ok(rd) = fs::read_dir(out) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) == Some("iso") {
                if sha256::file(&p).map(|s| s == sum).unwrap_or(false) {
                    c.say(&format!(
                        "  identical ISO already at {} - nothing to do",
                        p.display()
                    ));
                    return Ok(p);
                }
            }
        }
    }
    let mut dest = out.join(basename(iso));
    if dest.exists() {
        let stem = dest
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("photon")
            .to_string();
        dest = out.join(format!("{stem}-{}.iso", &sum[..12]));
        c.say(&format!(
            "  destination existed with different content; delivering as {}",
            basename(&dest)
        ));
    }
    // Moving is right for stage -> output: it frees the stage, and the stage
    // copy has no further use. It is WRONG for installing an ISO that has
    // already been delivered somewhere into a second location, which would
    // silently remove it from the first.
    if move_source {
        fs::rename(iso, &dest)
            .or_else(|_| {
                fs::copy(iso, &dest)
                    .map(|_| ())
                    .and_then(|_| fs::remove_file(iso))
            })
            .map_err(|e| format!("moving ISO to {}: {e}", dest.display()))?;
    } else {
        fs::copy(iso, &dest).map_err(|e| format!("copying ISO to {}: {e}", dest.display()))?;
    }
    let size = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
    c.say(&format!(
        "  delivered {} ({:.2} GB, sha256 {})",
        dest.display(),
        size as f64 / 1_073_741_824.0,
        &sum[..16]
    ));
    write_sidecars(c, &dest, &sum);
    Ok(dest)
}

/// Prove the canister phase did what it claims, before anyone boots the ISO.
///
/// Until now `post` printed a filename and asserted nothing, while the oracle's
/// own comment said "the canister linkage is proved at build time only". Both
/// cannot be true: nothing was checking at build time.
///
/// What is checkable here, cheaply and without booting:
///
/// - phase A must have produced the canister RPM. It is the entire deliverable
///   of a 140-minute build; if it is absent the build should not be reported as
///   a success.
/// - phase B must have REBUILT the kernel. `purge` deletes every kernel RPM at
///   this NEVR precisely so build.py cannot skip it, so their presence again at
///   post is proof the rebuild ran - the same-name/same-version trap that
///   shipped a canister-creating kernel is exactly what this catches if the
///   purge ever regresses.
///
/// The stronger claim - that the kernel binary really links the canister object
/// - is settled at runtime by a fips=1 row reading the canister stamp, because
/// only the FIPS self-test prints it. See `oracle::based_on_check`.
fn post_assert(c: &mut Ctx) -> Result<(), String> {
    if c.dry {
        return Ok(());
    }
    let Some(nevr) = c.spec.canister_nevr.as_deref() else {
        return Ok(());
    };
    let rpms = c.spec.tree(Tree::Release).join("stage/RPMS");
    // The canister is itself a "linux-" RPM at this NEVR, so a naive prefix
    // test would let the canister alone satisfy phase B - the exact skip this
    // assertion exists to catch. `purged_before_phase_b` already draws that
    // line; reuse it rather than restate it.
    let kernel_rebuilt = || -> bool {
        crate::build::find_files_rec(&rpms, "linux", ".rpm")
            .iter()
            .any(|p| crate::build::purged_before_phase_b(&basename(p), nevr))
    };
    let canister_present = || -> bool {
        crate::build::find_files_rec(&rpms, "linux-fips-canister", ".rpm")
            .iter()
            .any(|p| crate::canister::is_canister_rpm_of(&basename(p), nevr))
    };
    match c.spec.canister {
        CanisterMode::EquivalentA => {
            if !canister_present() {
                return Err(format!(
                    "phase A reported success but produced no \
linux-fips-canister-{nevr}: the canister is the whole point of the phase"
                ));
            }
            c.say(&format!("  asserted: linux-fips-canister-{nevr} exists"));
        }
        CanisterMode::EquivalentB => {
            if !kernel_rebuilt() {
                return Err(format!(
                    "phase B produced no kernel RPM at {nevr}. purge removed them \
so build.py could not skip the rebuild; their absence now means the rebuild \
never ran and the ISO cannot contain a canister-consuming kernel"
                ));
            }
            c.say(&format!(
                "  asserted: kernel RPMs at {nevr} were rebuilt after the phase-A purge"
            ));
            // linux-esx is the kernel the ISO boots, it is in packages_minimal
            // alongside linux, and equivalent-b writes canister macros for it
            // too - so "the kernel was rebuilt" is not settled by `linux` alone.
            // It sits at its OWN Release (the patch bumps linux 3->4 and
            // linux-esx 2->3), which is why this cannot reuse the canister NEVR.
            for (prefix, frag) in kernel_flavour_nevrs(c) {
                let seen = crate::build::find_files_rec(&rpms, "linux", ".rpm")
                    .iter()
                    .any(|p| stale_flavour_rpm(&basename(p), &prefix, &frag));
                if !seen {
                    return Err(format!(
                        "phase B rebuilt no {prefix}* RPM at {frag} - purge removed \
that flavour, so its absence means build.py never rebuilt it and the ISO would \
carry no canister-consuming {}",
                        prefix.trim_end_matches('-')
                    ));
                }
                c.say(&format!("  asserted: {prefix}* rebuilt at {frag}"));
            }
        }
        _ => {}
    }
    Ok(())
}

/// The store prefix of an ISO in a cache entry: the entry's path under the
/// cache root, `-`-joined. A nested cache (the baseline's, a kernel or
/// systemd profile's) has entries with the same names as the gated cache;
/// with the parent name alone their ISOs took the gated ISOs' store names.
fn store_label(dest: &Path, cache_root: Option<&Path>) -> Result<String, String> {
    let parent = dest.parent().ok_or_else(|| format!("{}: no cache directory", dest.display()))?;
    if let Some(rel) = cache_root.and_then(|r| parent.strip_prefix(r).ok()) {
        let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
        if !parts.is_empty() && parts.iter().all(|p| !p.is_empty() && p != "..") {
            return Ok(parts.join("-"));
        }
    }
    parent
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| format!("{}: no cache directory", dest.display()))
}

/// Move a delivered ISO into the store directory and leave a link under its
/// cache name, so the cache entry is unchanged for every reader.
///
/// The stored name is `<cache dir>__<iso name>`: the six cache directories
/// produce ISOs with equal names, and the prefix keeps them apart in one
/// flat store. `iso_for_vmx` resolves the link, so a VM attaches the stored
/// file by its real Windows path - VMware cannot follow a WSL symlink. An
/// existing target is never overwritten. A rename that cannot cross
/// filesystems falls back to copy, size check and removal.
pub(crate) fn store_iso(dest: &Path, store: &Path) -> Result<PathBuf, String> {
    let root = crate::safepath::env_path("MC_ISO_CACHE").ok().flatten().map(PathBuf::from);
    let dir = store_label(dest, root.as_deref())?;
    if !store.is_dir() {
        return Err(format!("{} is not a directory", store.display()));
    }
    // Already stored: the cache name is a link into the store. Storing it
    // again moved the link itself into the store under a time-stamped name
    // (2026-11-06, when the cascade's delivery and build-iso both stored the
    // same ISO), leaving a dangling-looking file beside the ISOs. The stored
    // file is the answer; nothing moves.
    if dest.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        let real = fs::canonicalize(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        let store_real = fs::canonicalize(store).map_err(|e| format!("{}: {e}", store.display()))?;
        if real.starts_with(&store_real) && real.is_file() {
            return Ok(real);
        }
        return Err(format!("{} is a link to {}, not an ISO in {}", dest.display(), real.display(), store.display()));
    }
    // The checksum is taken before and compared after, whether the move was a
    // rename or a copy: the store is on another filesystem (drvfs) as often as not.
    let before = sha256::file(dest)?;
    // A rebuild of the same commit has the same file name. Identical bytes
    // already in the store: keep that copy and link to it. Different bytes:
    // store this one beside it under a time-stamped name, never overwrite.
    let mut target = store.join(format!("{dir}__{}", basename(dest)));
    if target.exists() {
        if sha256::file(&target)? == before {
            fs::remove_file(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
            std::os::unix::fs::symlink(&target, dest).map_err(|e| format!("link {}: {e}", dest.display()))?;
            return Ok(target);
        }
        target = store.join(format!("{dir}__{}-{}", crate::job::stamp(), basename(dest)));
        if target.exists() {
            return Err(format!("{} already exists", target.display()));
        }
    }
    if fs::rename(dest, &target).is_err() {
        let size = fs::copy(dest, &target).map_err(|e| format!("copy to {}: {e}", target.display()))?;
        let want = fs::metadata(dest).map(|m| m.len()).map_err(|e| format!("{}: {e}", dest.display()))?;
        if size != want {
            let _ = fs::remove_file(&target);
            return Err(format!("copied {size} of {want} bytes to {}", target.display()));
        }
        if sha256::file(&target)? != before {
            let _ = fs::remove_file(&target);
            return Err(format!("{}: sha256 differs after the copy", target.display()));
        }
        fs::remove_file(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    } else if sha256::file(&target)? != before {
        let _ = fs::rename(&target, dest);
        return Err(format!("{}: sha256 differs after the move", target.display()));
    }
    std::os::unix::fs::symlink(&target, dest).map_err(|e| format!("link {}: {e}", dest.display()))?;
    Ok(target)
}

/// The three files that make a directory an ISO CACHE ENTRY, not just a
/// directory with an ISO in it.
///
/// `build-iso` writes them; the cascade did not, so an ISO the cascade
/// produced was invisible to the matrix - `create-vm` attaches `photon.iso`,
/// and `plan` reads `poi-nevr.txt` to say what installer is on the media.
/// Pointing `--out` at a cache directory is now enough to make the cascade a
/// drop-in for the legacy path, which is the last thing P5 needed.
///
/// Failures here are logged, not fatal: the ISO itself is delivered and
/// nothing is lost by a missing convenience symlink on a filesystem that
/// cannot make one (drvfs).
fn write_sidecars(c: &mut Ctx, dest: &Path, sum: &str) {
    let Some(dir) = dest.parent() else { return };
    let name = basename(dest);

    let store = crate::safepath::env_path("MC_ISO_STORE").unwrap_or_else(|e| {
        c.say(&format!("  [warn] {e}; the ISO stays in the cache"));
        None
    });
    if let Some(store) = store {
        match store_iso(dest, Path::new(&store)) {
            Ok(target) => c.say(&format!("  stored in {}, linked as {name}", target.display())),
            Err(e) => c.say(&format!("  [warn] MC_ISO_STORE: {e}; the ISO stays in the cache")),
        }
    }

    let link = dir.join("photon.iso");
    let _ = fs::remove_file(&link);
    match std::os::unix::fs::symlink(&name, &link) {
        Ok(()) => c.say(&format!("  photon.iso -> {name}")),
        Err(e) => c.say(&format!("  [warn] photon.iso symlink: {e}")),
    }

    if let Err(e) = fs::write(dir.join("photon.iso.sha256"), format!("{sum}\n")) {
        c.say(&format!("  [warn] photon.iso.sha256: {e}"));
    }

    // What installer actually shipped, read off the media rather than assumed
    // from the variant - that assumption is how a 2.9-3 installer once reached
    // an ISO built for 2.8.
    match crate::media::installer_on_media(dest) {
        Ok(nevr) => {
            c.say(&format!("  installer on the produced media: {nevr}"));
            let _ = fs::write(dir.join("poi-nevr.txt"), format!("{nevr}\n"));
        }
        Err(e) => c.say(&format!(
            "  [warn] could not read the installer off the media: {e}"
        )),
    }
}

/// Deliver an ISO that already exists, without building anything.
///
/// The cascade delivers to `--out`, and the matrix reads a different
/// directory, so an ISO built for one has to be installable into the other.
/// Rebuilding to move a file would cost a kernel rebuild here - `purge`
/// removes both flavours before make, by design - so re-running the cascade is
/// the one thing that must NOT be the answer.
pub fn deliver_existing(
    spec: &BuildSpec,
    iso: Option<&Path>,
    log: &mut dyn FnMut(&str),
) -> Result<PathBuf, String> {
    let mut c = Ctx {
        spec,
        dry: false,
        log,
    };
    let src = match iso {
        Some(p) => p.to_path_buf(),
        None => {
            let stage = spec.tree(Tree::Release).join("stage");
            crate::build::find_files_rec(&stage, "photon", ".iso")
                .into_iter()
                .filter(|p| basename(p) != "photon.iso")
                .max_by_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
                .ok_or_else(|| format!("no ISO found under {}", stage.display()))?
        }
    };
    if !src.is_file() {
        return Err(format!("{}: not a file", src.display()));
    }
    c.say(&format!("[deliver-only] {}", src.display()));
    deliver(&mut c, &src, false)
}

// ---------------------------------------------------------------------------
// driver
// ---------------------------------------------------------------------------

/// Run the cascade. `dry` renders every phase without touching anything.
pub fn execute(spec: &BuildSpec, dry: bool, log: &mut dyn FnMut(&str)) -> Result<PathBuf, String> {
    let mut c = Ctx { spec, dry, log };
    let r = run_cascade(&mut c);
    subrelease_exit(&mut c);
    r
}

fn run_cascade(c: &mut Ctx) -> Result<PathBuf, String> {
    let spec = c.spec;
    let mut produced = PathBuf::new();
    for stage in spec.cascade() {
        // each phase stamped and timed, so a build's log shows where its
        // minutes go
        let t0 = std::time::SystemTime::now();
        c.say(&format!("[{}] {} UTC", stage.name(), crate::tslog::hms(t0)));
        let r: Result<(), String> = (|| {
            match &stage {
                Stage::Resolve => {
                    if let Subrelease::Pinned(n) = spec.subrelease {
                        c.say(&format!("  subrelease pinned to {n}"));
                    }
                }
                Stage::Sync => sync(c)?,
                Stage::Reset => {
                    reset(c)?;
                    point_common_tree(c)?
                }
                Stage::Inject(i) => inject(c, i)?,
                Stage::Sources => {
                    report_subrelease(c)?;
                    sources(c)?
                }
                Stage::Preflight => preflight(c)?,
                Stage::Purge => {
                    if let Some(gate) = &spec.seed_from {
                        seed_stage(c, gate)?;
                    }
                    purge(c)?
                }
                Stage::Make => produced = make_and_deliver(c)?,
                Stage::Post => {
                    c.say(&format!("  produced {}", produced.display()));
                    post_assert(c)?;
                    slot_after(c);
                }
            }
            Ok(())
        })();
        let secs = t0.elapsed().map(|d| d.as_secs()).unwrap_or(0);
        c.say(&format!(
            "  [{}] {} after {}m{:02}s",
            stage.name(),
            if r.is_ok() { "done" } else { "failed" },
            secs / 60,
            secs % 60
        ));
        r?;
    }
    Ok(produced)
}

/// What a pinned-subrelease build moved aside goes back to the stage once the
/// cascade ends, whether it succeeded or not: those RPMs are other builds'.
fn subrelease_exit(c: &mut Ctx) {
    if c.dry || !matches!(c.spec.subrelease, Subrelease::Pinned(_)) {
        return;
    }
    let stage = c.spec.tree(Tree::Release).join("stage");
    let mut lines = Vec::new();
    crate::subvault::restore(&stage, &mut |l| lines.push(l.to_string()));
    for l in lines {
        c.say(&l);
    }
}

/// The dry run's account of `subrelease_enter`: what would move aside, by
/// name, read from the stage as it is now (the tree is not patched yet in a
/// dry run, so it can differ from the real run by the variant patch's specs).
fn subrelease_preview(c: &mut Ctx, stage: &Path) -> Result<(), String> {
    let Subrelease::Pinned(n) = c.spec.subrelease else {
        return Ok(());
    };
    let plan = crate::subvault::plan_tree(&c.spec.tree(Tree::Release), n)?;
    let mut hits = Vec::new();
    for p in crate::build::find_files_rec(&stage.join("RPMS"), "", ".rpm") {
        if let Some(why) = crate::subvault::hide_reason(&plan, &basename(&p), n) {
            hits.push(format!("    - {}: {why}", basename(&p)));
        }
    }
    c.say(&format!(
        "  would move {} RPM(s) of other subreleases aside for subrelease {n}, and back after the build",
        hits.len()
    ));
    for h in hits {
        c.say(&h);
    }
    Ok(())
}

/// Every build first puts back what an interrupted pinned build left aside;
/// a pinned build then hides what its subrelease does not build (`subvault`).
fn subrelease_enter(c: &mut Ctx, stage: &Path) -> Result<(), String> {
    let mut lines = Vec::new();
    let res = match c.spec.subrelease {
        Subrelease::Pinned(n) => {
            let plan = crate::subvault::plan_tree(&c.spec.tree(Tree::Release), n)?;
            crate::subvault::vault(stage, &plan, n, &mut |l| lines.push(l.to_string())).map(|k| {
                lines.push(format!("  {k} RPM(s) of other subreleases moved aside for subrelease {n}"));
            })
        }
        Subrelease::Mainline => {
            crate::subvault::restore(stage, &mut |l| lines.push(l.to_string()));
            Ok(())
        }
    };
    for l in lines {
        c.say(&l);
    }
    res
}

#[cfg(test)]
mod tests {

    /// What reaches each sandbox is keyed wherever it lives: a directory by
    /// its files, an absolute path as it is, the release config's list over
    /// the common one; only an unreadable entry gives no key.
    #[test]
    fn the_sandbox_copies_are_keyed_as_files_directories_and_absolute_paths() {
        let t = crate::safepath::test_base().join(format!("shk-pkgstore-sandboxcopy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let common = t.join("common");
        std::fs::create_dir_all(common.join("support/package-builder")).unwrap();
        std::fs::create_dir_all(common.join("common/data")).unwrap();
        std::fs::write(common.join("support/package-builder/constants.py"), "x").unwrap();
        std::fs::write(common.join("common/data/builder-pkg-preq.json"), "{}").unwrap();
        for f in ["build.py", "Makefile", "build-config.json"] {
            std::fs::write(common.join(f), f).unwrap();
        }
        let rel = t.join("release");
        std::fs::create_dir_all(rel.join("common/data")).unwrap();
        for f in ["Makefile", "build-config.json", "common/data/kernel-deps.json"] {
            std::fs::write(rel.join(f), f).unwrap();
        }
        std::fs::create_dir_all(common.join("tools/dir/sub")).unwrap();
        std::fs::write(common.join("tools/dir/a"), "a").unwrap();
        std::fs::write(common.join("tools/dir/sub/b"), "b").unwrap();
        let abs = t.join("elsewhere/helper.sh");
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        std::fs::write(&abs, "1").unwrap();
        let cp = serde_json::json!({"copy-to-sandbox": {"d": {"src": "tools/dir"}, "h": {"src": abs.to_str().unwrap()}}});
        let base = builder_code_hash(&common, &rel, &merged_params(&cp, &serde_json::json!({}))).expect("a directory and an absolute path are keyed");
        // a file inside the directory
        std::fs::write(common.join("tools/dir/sub/b"), "B").unwrap();
        let dir_changed = builder_code_hash(&common, &rel, &cp).unwrap();
        assert_ne!(dir_changed, base);
        // the absolute file
        std::fs::write(&abs, "2").unwrap();
        let abs_changed = builder_code_hash(&common, &rel, &cp).unwrap();
        assert_ne!(abs_changed, dir_changed);
        // the release config's entries merge into the common ones (build.py's
        // merge_dicts: a dict recursively), and one it names again wins
        std::fs::write(common.join("tools/other"), "o").unwrap();
        let rp = serde_json::json!({"copy-to-sandbox": {"o": {"src": "tools/other"}}});
        let merged = merged_params(&cp, &rp);
        assert_eq!(merged["copy-to-sandbox"].as_object().unwrap().len(), 3, "{merged}");
        let over = builder_code_hash(&common, &rel, &merged).unwrap();
        assert_ne!(over, abs_changed);
        std::fs::write(common.join("tools/other"), "O").unwrap();
        let over2 = builder_code_hash(&common, &rel, &merged_params(&cp, &rp)).unwrap();
        assert_ne!(over2, over, "the release's own entry is keyed");
        std::fs::write(common.join("tools/dir/a"), "A").unwrap();
        assert_ne!(builder_code_hash(&common, &rel, &merged_params(&cp, &rp)).unwrap(), over2, "and the common ones still are");
        let swap = merged_params(&cp, &serde_json::json!({"copy-to-sandbox": {"d": {"src": "tools/other"}}}));
        assert_eq!(swap["copy-to-sandbox"]["d"]["src"], "tools/other", "a named entry is replaced");
        // a list replaces, as merge_dicts does
        let lists = merged_params(&serde_json::json!({"l": [1, 2], "x": {"a": 1, "b": 2}}), &serde_json::json!({"l": [3], "x": {"b": 3}}));
        assert_eq!(lists, serde_json::json!({"l": [3], "x": {"a": 1, "b": 3}}));
        // unreadable: no key
        let gone = serde_json::json!({"copy-to-sandbox": {"x": {"src": "tools/missing"}}});
        assert!(builder_code_hash(&common, &rel, &gone).is_none());
        // the build driver as code: a byte of build.py or the Makefiles;
        // of the data, what a package build reads
        let now = builder_code_hash(&common, &rel, &cp).unwrap();
        let mut seen = vec![now.clone()];
        for (tree, f) in [(&common, "build.py"), (&common, "Makefile"), (&rel, "Makefile"), (&rel, "common/data/kernel-deps.json"), (&common, "common/data/builder-pkg-preq.json")] {
            std::fs::write(tree.join(f), format!("{f} changed")).unwrap();
            let k = builder_code_hash(&common, &rel, &cp).unwrap();
            assert!(!seen.contains(&k), "{f} is keyed");
            seen.push(k);
        }
        // the image stage's lists, the scheduler's weights, the distributed
        // build's options and the raw configs (paths of this root) are not
        let last = seen.last().unwrap().clone();
        for (tree, f) in [(&common, "build-config.json"), (&rel, "build-config.json"), (&common, "common/data/packages_minimal.json"), (&common, "common/data/build_install_options_minimal.json"), (&common, "common/data/packageWeights.json"), (&common, "common/data/distributed_build_options.json"), (&rel, "common/data/packages_minimal.json")] {
            std::fs::write(tree.join(f), format!("{f} changed")).unwrap();
            assert_eq!(builder_code_hash(&common, &rel, &cp).unwrap(), last, "{f} is not keyed");
        }
        // kernel-deps.json: the release tree's copy wins; without it, the common one
        std::fs::write(common.join("common/data/kernel-deps.json"), "c").unwrap();
        assert_eq!(builder_code_hash(&common, &rel, &cp).unwrap(), last, "the common copy is shadowed");
        std::fs::remove_file(rel.join("common/data/kernel-deps.json")).unwrap();
        let from_common = builder_code_hash(&common, &rel, &cp).unwrap();
        assert_ne!(from_common, last);
        std::fs::write(common.join("common/data/kernel-deps.json"), "c2").unwrap();
        assert_ne!(builder_code_hash(&common, &rel, &cp).unwrap(), from_common, "the common copy in effect is keyed");
        // a build driver file that cannot be read: no key
        std::fs::remove_file(common.join("build.py")).unwrap();
        assert!(builder_code_hash(&common, &rel, &cp).is_none());
        let _ = std::fs::remove_dir_all(&t);
    }

    /// What build-config.json contributes is the merged, filtered
    /// parameters: thread count, ISO type (target, poi-image), log level
    /// and the root's own paths leave the key alone; a package parameter,
    /// the release's included, does not.
    #[test]
    fn only_the_parameters_a_package_build_reads_are_keyed() {
        let cp = serde_json::json!({"photon-dist-tag": ".ph5", "threads": 4, "loglevel": "info", "target": "iso", "poi-image": "a.yaml", "compression-macro": "w19.zstdio", "start-scheduler-server": false});
        let rp = serde_json::json!({"photon-release-version": "5.0", "photon-subrelease": "92"});
        let base = config_params_key(&cp, &rp);
        for (k, v) in [("threads", serde_json::json!(14)), ("loglevel", serde_json::json!("debug")), ("target", serde_json::json!("minimal-iso")), ("poi-image", serde_json::json!("b.yaml")), ("start-scheduler-server", serde_json::json!(true))] {
            let mut c2 = cp.clone();
            c2[k] = v.clone();
            assert_eq!(config_params_key(&c2, &rp), base, "{k} in the common config");
            let mut r2 = rp.clone();
            r2[k] = v;
            assert_eq!(config_params_key(&cp, &r2), base, "{k} in the release config");
        }
        let mut r2 = rp.clone();
        r2["photon-subrelease"] = serde_json::json!("93");
        assert_eq!(config_params_key(&cp, &r2), base, "keyed as the builder's macro instead");
        let mut c2 = cp.clone();
        c2["compression-macro"] = serde_json::json!("w9.gzdio");
        assert_ne!(config_params_key(&c2, &rp), base);
        let mut r2 = rp.clone();
        r2["photon-dist-tag"] = serde_json::json!(".ph5x");
        assert_ne!(config_params_key(&cp, &r2), base, "the release's value wins and is keyed");
        // the plan driver skips the same names
        for k in PARAMS_NOT_KEYED {
            assert!(crate::specdata::PLAN_DRIVER.contains(&format!("\"{k}\"")), "{k}");
        }
    }

    /// Through the real plan driver: threads, the ISO target and the log
    /// level leave the keyed parameters as they are; the spec's
    /// pkg-build-options entry in effect changes them.
    #[test]
    fn the_plan_drivers_keyed_parameters_ignore_threads_iso_type_and_loglevel() {
        let t = crate::safepath::test_base().join(format!("shk-pkgstore-notkeyed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let vars = ("5.0".to_string(), "x86_64".to_string(), "93".to_string());
        let key = |out: &crate::pkgstore::PlanOut| {
            let mut ctx = crate::pkgstore::KeyCtx::default();
            apply_plan(&mut ctx, "base", &vars, out).unwrap();
            (ctx.build_params, ctx.build_options)
        };
        let base = key(&plan_driver_out(&t, serde_json::json!({}), &[]));
        let other = key(&plan_driver_out(&t, serde_json::json!({"threads": 14, "loglevel": "debug", "target": "minimal-iso", "poi-image": "x.yaml"}), &[]));
        assert_eq!(other, base);
        let opts = key(&plan_driver_out(&t, serde_json::json!({"pkg-build-options": "opts-b.json"}), &[]));
        assert_ne!(opts.1.get("llvm"), base.1.get("llvm"), "the spec's build options in effect are keyed");
        let _ = std::fs::remove_dir_all(&t);
    }

    /// A plan that reads only the stage never touches the published side:
    /// with a fetcher that fails (and counts), the lookup records no stamp.
    #[test]
    fn a_local_only_plan_reads_nothing_published() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        fn stamp(_: &Path, _: &str, _: &str) -> Result<String, String> {
            CALLS.fetch_add(1, Ordering::SeqCst);
            Err("no network in this test".into())
        }
        fn fetch(_: &Path, _: &str, _: &str) -> crate::pkgstore::Remote {
            CALLS.fetch_add(1, Ordering::SeqCst);
            crate::pkgstore::Remote::none()
        }
        let t = crate::safepath::test_base().join(format!("shk-pkgstore-localonly-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let stage = t.join("stage");
        std::fs::create_dir_all(stage.join("RPMS")).unwrap();
        let sp = spec_at(&t);
        let mut ps = PkgStore {
            session: Default::default(),
            ctx: Default::default(),
            store: t.join("store"),
            remote: None,
            repo_url: "https://unreachable.invalid/repo".into(),
            snapshot_url: "https://unreachable.invalid/snap".into(),
            repo_url_c: "https://unreachable.invalid/repo".into(),
            snapshot_url_c: "https://unreachable.invalid/snap".into(),
            filed: Default::default(),
            base_params: String::new(),
            plan_logs: t.join("logs"),
            url_vars: Default::default(),
            make_stamp: None,
            stamp_fn: stamp,
            fetch_fn: fetch,
            marks: Vec::new(),
        };
        let plan = |stage_kind: crate::pkgstore::Stage| crate::pkgstore::SpecPlan {
            spec: "lib".into(),
            version: "1-1.ph5".into(),
            dir: t.join("SPECS/lib"),
            stage: stage_kind,
            strict: false,
            extra: false,
            sans: false,
            brs: vec![],
            rpms: vec![("lib".into(), "x86_64".into())],
            unbuilt: true,
            outs: Default::default(),
        };
        let mut seen = Vec::new();
        {
            let mut c = Ctx { spec: &sp, dry: false, log: &mut |l: &str| seen.push(l.to_string()) };
            pkgstore_lookup_plan(&mut c, &mut ps, &stage, vec![plan(crate::pkgstore::Stage::Packages)], &[]);
        }
        assert_eq!(CALLS.load(Ordering::SeqCst), 0, "{seen:?}");
        assert!(ps.make_stamp.is_none(), "no stamp for a local-only plan");
        // a toolchain-stage spec installs from the snapshot: now it is read
        {
            let mut c = Ctx { spec: &sp, dry: false, log: &mut |l: &str| seen.push(l.to_string()) };
            pkgstore_lookup_plan(&mut c, &mut ps, &stage, vec![plan(crate::pkgstore::Stage::Toolchain)], &[]);
        }
        assert!(CALLS.load(Ordering::SeqCst) > 0);
        assert!(matches!(ps.make_stamp, Some(Err(_))), "an unreadable side is recorded as such");
        let _ = std::fs::remove_dir_all(&t);
    }

    /// The plan driver over a stand-in package builder: what it reports
    /// for a build config, a release override and make variables.
    /// The source/debuginfo switches reach the key as build.py reads them:
    /// a make variable through strtobool (it wins), else int() of the merged
    /// config value; the debuginfo list as given. Only a value build.py
    /// would fail on turns the store off.
    #[test]
    fn the_source_and_debuginfo_switches_are_read_as_build_py_reads_them() {
        let t = crate::safepath::test_base().join(format!("shk-pkgstore-srcdbg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let flags = |rp: serde_json::Value, env: &[(&str, &str)]| {
            let out = plan_driver_out(&t, rp, env);
            (out.flags.clone(), out.off.clone())
        };
        let on = |srpm: bool, dbg: bool, list: &[&str]| Some((srpm, dbg, list.iter().map(|s| s.to_string()).collect::<Vec<_>>()));
        assert_eq!(flags(serde_json::json!({}), &[]).0, on(false, false, &[]));
        assert_eq!(flags(serde_json::json!({}), &[("BUILD_SRC_RPM", "")]).0, on(false, false, &[]), "an empty make variable is skipped");
        for (rp, want) in [
            (serde_json::json!({"build-src-rpm": true}), on(true, false, &[])),
            (serde_json::json!({"build-src-rpm": 1}), on(true, false, &[])),
            (serde_json::json!({"build-src-rpm": "1"}), on(true, false, &[])),
            (serde_json::json!({"build-dbginfo-rpm": true}), on(false, true, &[])),
            (serde_json::json!({"build-dbginfo-rpm-list": ["glibc", "linux"]}), on(false, false, &["glibc", "linux"])),
        ] {
            assert_eq!(flags(rp.clone(), &[]).0, want, "{rp}");
        }
        for (env, want) in [
            (("BUILD_SRC_RPM", "yes"), on(true, false, &[])),
            (("BUILD_SRC_RPM", "enable"), on(true, false, &[])),
            (("BUILD_DBGINFO_RPM", "1"), on(false, true, &[])),
            (("BUILD_DBGINFO_RPM", "On"), on(false, true, &[])),
        ] {
            assert_eq!(flags(serde_json::json!({}), &[env]).0, want, "{env:?}");
        }
        // a make variable wins over the config
        assert_eq!(flags(serde_json::json!({"build-src-rpm": true}), &[("BUILD_SRC_RPM", "false")]).0, on(false, false, &[]));
        // values build.py fails on: off
        let msg = "the source/debuginfo switches cannot be read as build.py reads them";
        for (rp, env) in [
            (serde_json::json!({"build-src-rpm": "true"}), vec![]), // int("true")
            (serde_json::json!({"build-src-rpm": null}), vec![]),
            (serde_json::json!({}), vec![("BUILD_SRC_RPM", "bogus")]),
        ] {
            let (f, off) = flags(rp.clone(), &env);
            assert!(f.is_none() && off.iter().any(|o| o == msg), "{rp} {env:?}: {off:?}");
        }
        // apply_plan sets them on the key context
        let mut ctx = crate::pkgstore::KeyCtx::default();
        let out = plan_driver_out(&t, serde_json::json!({"build-src-rpm": true, "build-dbginfo-rpm-list": ["lib"]}), &[]);
        let vars = ("5.0".to_string(), "x86_64".to_string(), String::new());
        apply_plan(&mut ctx, "base", &vars, &out).unwrap();
        assert_eq!(ctx.outputs("lib"), (true, true));
        assert_eq!(ctx.outputs("app"), (true, false));
        let _ = std::fs::remove_dir_all(&t);
    }

    fn plan_driver_out(t: &Path, release_params: serde_json::Value, env: &[(&str, &str)]) -> crate::pkgstore::PlanOut {
        let pb = t.join("common/support/package-builder");
        std::fs::create_dir_all(&pb).unwrap();
        std::fs::create_dir_all(t.join("common/common/data")).unwrap();
        std::fs::write(pb.join("constants.py"), "class _C:\n    listCoreToolChainPackages = []\n    listToolChainPackages = []\n    listToolChainRPMsToInstall = []\n    extraPackagesList = []\n    userDefinedMacros = {'dist': '.ph5'}\n    def setSubreleaseVersion(self, v):\n        self.userDefinedMacros['photon_subrelease'] = v\n    def initialize(self):\n        import os\n        if os.environ.get('STANDIN_REQUIRES_SUBRELEASE') and 'photon_subrelease' not in self.userDefinedMacros:\n            raise Exception('Photon subrelease version must be set')\n    def __getattr__(self, n):\n        return lambda *a, **k: None\nconstants = _C()\n").unwrap();
        std::fs::write(pb.join("SpecData.py"), "class _D:\n    pass\nclass SPECS:\n    @staticmethod\n    def getData():\n        return _D()\n").unwrap();
        std::fs::write(pb.join("StringUtils.py"), "class StringUtils:\n    pass\n").unwrap();
        if !pb.join("PackageManager.py").exists() {
            std::fs::write(pb.join("PackageManager.py"), "class PackageManager:\n    def _createBuildImage(self, overwrite=False):\n        self._createSandboxBase(\n            overwrite=overwrite,\n            packagesToInstall=[\n                \"coreutils-selinux\",\n                \"shadow\",\n                \"rpm-build\",\n            ],\n        )\n").unwrap();
        }
        std::fs::write(t.join("common/build-config.json"), serde_json::json!({"photon-build-param": {"pkg-build-options": "opts-a.json", "package-repo-url": "https://repo/$releasever/common", "build-src-rpm": false, "build-dbginfo-rpm": 0, "build-dbginfo-rpm-list": []}}).to_string()).unwrap();
        std::fs::write(t.join("common/common/data/opts-a.json"), r#"{"llvm": {"macros": ["a"]}}"#).unwrap();
        std::fs::write(t.join("common/common/data/opts-b.json"), r#"{"llvm": {"macros": ["b"]}}"#).unwrap();
        let mut rp = serde_json::json!({"photon-dist-tag": ".ph5", "photon-release-version": "5.0", "photon-subrelease": "93"});
        for (k, v) in release_params.as_object().unwrap() {
            if v == "<absent>" {
                rp.as_object_mut().unwrap().remove(k); // the release config lacks it
            } else {
                rp[k] = v.clone();
            }
        }
        let cfg = t.join("release-build-config.json");
        std::fs::write(&cfg, serde_json::json!({"photon-branch": "5.0", "photon-build-param": rp}).to_string()).unwrap();
        let preq = t.join("preq.json");
        std::fs::write(&preq, "{}").unwrap();
        let names = t.join("names");
        std::fs::write(&names, "").unwrap();
        let mut cmd = Command::new("python3");
        cmd.env_clear().env("PATH", "/usr/bin:/bin");
        for (k, v) in env {
            cmd.env(k, v);
        }
        let o = cmd
            .arg("-c")
            .arg(crate::specdata::PLAN_DRIVER)
            .args([&pb, &t.join("cs"), &t.join("rs"), &cfg, &t.join("log"), &t.join("rpms"), &preq])
            .arg("describe")
            .arg(&names)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        crate::specdata::parse_plan(&String::from_utf8_lossy(&o.stdout)).unwrap()
    }

    /// PKG_BUILD_OPTIONS as build.py reads it: the config value joined onto
    /// <common>/common/data/, a make variable replacing it as given and read
    /// relative to the common tree (build.py's cwd). The file build.py would
    /// read is the one whose content is keyed.
    #[test]
    fn pkg_build_options_resolve_as_build_py_resolves_them() {
        let t = crate::safepath::test_base().join(format!("shk-pkgstore-optpath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let vars = ("5.0".to_string(), "x86_64".to_string(), "93".to_string());
        let key = |out: &crate::pkgstore::PlanOut| {
            let mut ctx = crate::pkgstore::KeyCtx::default();
            apply_plan(&mut ctx, "base", &vars, out).map(|_| ctx.build_options.get("llvm").cloned())
        };
        // the layout plan_driver_out writes, plus a common-tree-level opts.json
        plan_driver_out(&t, serde_json::json!({}), &[]);
        std::fs::write(t.join("common/opts.json"), r#"{"llvm": {"macros": ["top"]}}"#).unwrap();
        std::fs::write(t.join("common/common/data/opts.json"), r#"{"llvm": {"macros": ["data"]}}"#).unwrap();
        let b = Some(r#"{"macros":["b"]}"#.to_string());
        // config value: under common/data
        assert_eq!(key(&plan_driver_out(&t, serde_json::json!({"pkg-build-options": "opts-b.json"}), &[])).unwrap(), b);
        assert_eq!(key(&plan_driver_out(&t, serde_json::json!({"pkg-build-options": "opts.json"}), &[])).unwrap(), Some(r#"{"macros":["data"]}"#.to_string()));
        // make variable: as given, from the common tree
        assert_eq!(key(&plan_driver_out(&t, serde_json::json!({}), &[("PKG_BUILD_OPTIONS", "common/data/opts-b.json")])).unwrap(), b);
        assert_eq!(key(&plan_driver_out(&t, serde_json::json!({}), &[("PKG_BUILD_OPTIONS", "opts.json")])).unwrap(), Some(r#"{"macros":["top"]}"#.to_string()), "opts.json from the common tree, as build.py opens it");
        let abs = t.join("common/common/data/opts-b.json");
        assert_eq!(key(&plan_driver_out(&t, serde_json::json!({}), &[("PKG_BUILD_OPTIONS", abs.to_str().unwrap())])).unwrap(), b);
        // a make variable naming what is only under common/data: build.py would not find it
        assert!(key(&plan_driver_out(&t, serde_json::json!({}), &[("PKG_BUILD_OPTIONS", "opts-b.json")])).unwrap_err().contains("opts-b.json"));
        let _ = std::fs::remove_dir_all(&t);
    }

    /// A release config without photon-subrelease (4.0) or with an empty
    /// one: the driver still reports a plan, sets no subrelease, and the
    /// key's shelf is sr-none. A common tree whose build.py stops on an
    /// empty subrelease turns the store off instead.
    #[test]
    fn a_missing_or_empty_subrelease_does_not_crash_the_plan_driver() {
        let t = crate::safepath::test_base().join(format!("shk-pkgstore-nosub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        // a build.py (4.0's) that takes no subrelease
        std::fs::create_dir_all(t.join("common")).unwrap();
        std::fs::write(t.join("common/build.py"), "# sets no subrelease\n").unwrap();
        for rp in [serde_json::json!({"photon-subrelease": "<absent>", "photon-release-version": "4.0", "photon-dist-tag": ".ph4"}), serde_json::json!({"photon-subrelease": ""})] {
            let out = plan_driver_out(&t, rp.clone(), &[]);
            assert!(out.off.is_empty(), "{rp}: {:?}", out.off);
            assert!(!out.macros.contains_key("photon_subrelease"), "{rp}");
            let mut ctx = crate::pkgstore::KeyCtx::default();
            apply_plan(&mut ctx, "base", &("5.0".into(), "x86_64".into(), String::new()), &out).unwrap();
            assert_eq!(crate::pkgstore::shelf_of(&ctx), "sr-none");
        }
        // this build.py stops on an empty subrelease
        std::fs::write(t.join("common/build.py"), "raise Exception(\"ERROR: photon-subrelease is empty\")\n").unwrap();
        let out = plan_driver_out(&t, serde_json::json!({"photon-subrelease": ""}), &[]);
        assert!(out.off.iter().any(|o| o.contains("photon-subrelease is empty")), "{:?}", out.off);
        // a package builder that requires a subrelease, with a build.py that does not stop: off, PLAN-OK
        std::fs::write(t.join("common/build.py"), "# sets no subrelease\n").unwrap();
        let out = plan_driver_out(&t, serde_json::json!({"photon-subrelease": "<absent>"}), &[("STANDIN_REQUIRES_SUBRELEASE", "1")]);
        assert!(out.off.iter().any(|o| o.contains("cannot start without a subrelease")), "{:?}", out.off);
        let out = plan_driver_out(&t, serde_json::json!({}), &[("STANDIN_REQUIRES_SUBRELEASE", "1")]);
        assert!(out.off.is_empty(), "with a subrelease the builder starts: {:?}", out.off);
        std::fs::write(t.join("common/build.py"), "raise Exception(\"ERROR: photon-subrelease is empty\")\n").unwrap();
        // a set but empty PHOTON_SUBRELEASE wins over the config, as in build.py
        let out = plan_driver_out(&t, serde_json::json!({}), &[("PHOTON_SUBRELEASE", "")]);
        assert!(out.off.iter().any(|o| o.contains("photon-subrelease is empty")), "{:?}", out.off);
        let _ = std::fs::remove_dir_all(&t);
    }

    /// $releasever as tdnf expands it per use: the release's own version
    /// where the builder passes no --releasever, the merged
    /// photon-release-version-to-consume for ExtraBuildRequires.
    #[test]
    fn releasever_is_the_release_or_the_consumed_one_per_use() {
        let t = crate::safepath::test_base().join(format!("shk-pkgstore-releasever-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let vars = ("6.0".to_string(), "x86_64".to_string(), "93".to_string());
        let out = plan_driver_out(&t, serde_json::json!({"photon-release-version": "6.0", "photon-release-version-to-consume": "5.0", "package-repo-snapshot-file-url": "https://repo/$releasever/snap/SUBRELEASE.list"}), &[]);
        let mut ctx = crate::pkgstore::KeyCtx::default();
        let (repo, snap, repo_c, snap_c) = apply_plan(&mut ctx, "base", &vars, &out).unwrap();
        assert_eq!(repo, "https://repo/6.0/common");
        assert_eq!(snap, "https://repo/6.0/snap/93.list");
        assert_eq!(repo_c, "https://repo/5.0/common", "ExtraBuildRequires read the 5.0 repository");
        assert_eq!(snap_c, "https://repo/5.0/snap/93.list");
        // the same release: one set of URLs
        let out = plan_driver_out(&t, serde_json::json!({"photon-release-version": "5.0", "photon-release-version-to-consume": "5.0"}), &[]);
        let (repo, _, repo_c, _) = apply_plan(&mut ctx, "base", &vars, &out).unwrap();
        assert_eq!(repo, repo_c);
        // SKIP_SNAPSHOT drops the snapshot pin in build.py: off
        let out = plan_driver_out(&t, serde_json::json!({}), &[("SKIP_SNAPSHOT", "1")]);
        assert!(out.off.iter().any(|o| o.contains("SKIP_SNAPSHOT")), "{:?}", out.off);
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn the_keyed_options_and_repositories_are_the_ones_in_effect() {
        let t = crate::safepath::test_base().join(format!("shk-pkgstore-effective-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let vars = ("5.0".to_string(), "x86_64".to_string(), "93".to_string());
        let key = |out: &crate::pkgstore::PlanOut| {
            let mut ctx = crate::pkgstore::KeyCtx::default();
            let urls = apply_plan(&mut ctx, "base", &vars, out).unwrap();
            (ctx.build_params, ctx.build_options, urls)
        };
        let base = key(&plan_driver_out(&t, serde_json::json!({}), &[]));
        assert_eq!(base.1.get("llvm").map(String::as_str), Some(r#"{"macros":["a"]}"#), "the options file's content");
        assert_eq!(base.2 .0, "https://repo/5.0/common");
        // the release config names another options file: its content is keyed
        let rel = key(&plan_driver_out(&t, serde_json::json!({"pkg-build-options": "opts-b.json"}), &[]));
        assert_eq!(rel.1.get("llvm").map(String::as_str), Some(r#"{"macros":["b"]}"#));
        assert_eq!(rel.0, base.0, "the options file's path is not keyed, its content per spec is");
        // make variables: the options file (as given, relative to the
        // common tree, where build.py runs) and the repository
        let env = key(&plan_driver_out(&t, serde_json::json!({}), &[("PKG_BUILD_OPTIONS", "common/data/opts-b.json")]));
        assert_eq!(env.1, rel.1);
        let repo = key(&plan_driver_out(&t, serde_json::json!({}), &[("PACKAGE_REPO_URL", "https://mirror/$basearch")]));
        assert_eq!(repo.2 .0, "https://mirror/x86_64");
        assert_ne!(repo.0, base.0);
        // check mode by make variable, in any spelling, and an unreadable options file: off
        for v in ["enable", "0", "yes"] {
            let out = plan_driver_out(&t, serde_json::json!({}), &[("RPMCHECK", v)]);
            let mut ctx = crate::pkgstore::KeyCtx::default();
            assert_eq!(apply_plan(&mut ctx, "base", &vars, &out).unwrap_err(), "rpm check mode", "RPMCHECK={v}");
        }
        let out = plan_driver_out(&t, serde_json::json!({"pkg-build-options": "missing.json"}), &[]);
        let mut ctx = crate::pkgstore::KeyCtx::default();
        assert!(apply_plan(&mut ctx, "base", &vars, &out).unwrap_err().contains("missing.json"));
        // the base sandbox's install list, from the builder's own code
        let out = plan_driver_out(&t, serde_json::json!({}), &[]);
        assert_eq!(out.base, vec!["coreutils-selinux", "shadow", "rpm-build"]);
        // PHOTON_SUBRELEASE over the config, as build.py takes it
        assert_eq!(out.macros.get("photon_subrelease").map(String::as_str), Some("93"));
        let out = plan_driver_out(&t, serde_json::json!({}), &[("PHOTON_SUBRELEASE", "91")]);
        assert_eq!(out.macros.get("photon_subrelease").map(String::as_str), Some("91"));
        let mut ctx = crate::pkgstore::KeyCtx::default();
        apply_plan(&mut ctx, "base", &vars, &out).unwrap();
        assert_eq!(ctx.variant.get("photon_subrelease").map(String::as_str), Some("91"));
        // a builder whose list is not a literal: off
        let pb = t.join("common/support/package-builder");
        std::fs::write(pb.join("PackageManager.py"), "PKGS = ['a']\nclass PackageManager:\n    def _createBuildImage(self):\n        self._createSandboxBase(packagesToInstall=PKGS)\n").unwrap();
        let out = plan_driver_out(&t, serde_json::json!({}), &[]);
        assert!(out.off.iter().any(|o| o.contains("base sandbox's install list")), "{:?}", out.off);
        let _ = std::fs::remove_dir_all(&t);
    }

    /// The store's own files never count as build progress: an instantly
    /// failing pre-build still shows zero new output and stops after two
    /// identical attempts. The plan driver's logs are not in the stage at
    /// all, and the provenance record is skipped.
    #[test]
    fn the_package_stores_files_are_not_build_progress() {
        let t = crate::safepath::test_base().join(format!("shk-pkgstore-progress-{}", std::process::id()));
        let stage = t.join("5.0/stage");
        let common_stage = t.join("common/stage");
        std::fs::create_dir_all(stage.join("RPMS/x86_64")).unwrap();
        std::fs::create_dir_all(&common_stage).unwrap();
        let marker = stage.join(".sharukhan-iso-marker");
        std::fs::write(&marker, "").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        // what a lookup writes in the stage: the provenance record (and its temp file)
        std::fs::write(stage.join(crate::pkgstore::PROVENANCE), "x\n").unwrap();
        std::fs::write(stage.join(format!("{}.tmp", crate::pkgstore::PROVENANCE)), "x\n").unwrap();
        for attempt in 1..=2 {
            assert_eq!(count_newer(&[&stage, &common_stage], &marker), 0, "attempt {attempt}");
        }
        // an RPM the store placed after the marker, as its ledger records:
        // an instantly failing pre-build after a restore still stops after
        // 2 attempts (the rule in the pre-build loop: same exit, no progress)
        let placed = "RPMS/x86_64/p-1-1.ph5.x86_64.rpm";
        std::fs::write(stage.join(placed), "placed").unwrap();
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        std::fs::write(stage.join(crate::pkgstore::PROVENANCE), format!("x86_64/p-1-1.ph5.x86_64.rpm\t{}\t{}\troot-a\t{at}\n", "a".repeat(64), "b".repeat(64))).unwrap();
        let (mut prev_rc, mut prev_progress, mut stopped) = (0, 0, None);
        for attempt in 1..=3 {
            let prc = 2;
            let progress = count_newer(&[&stage, &common_stage], &marker);
            if attempt > 1 && prc == prev_rc && progress == 0 && prev_progress == 0 {
                stopped = Some(attempt);
                break;
            }
            prev_rc = prc;
            prev_progress = progress;
        }
        assert_eq!(stopped, Some(2));
        // a real output still counts
        std::fs::write(stage.join("RPMS/x86_64/a-1-1.ph5.x86_64.rpm"), "rpm").unwrap();
        assert_eq!(count_newer(&[&stage, &common_stage], &marker), 1);
        // the plan driver's log dir is the build log dir's, never the stage's
        let logs = crate::config::Config::load().build_log_dir.join("pkg-store-plan").join("sr91-root");
        assert!(!logs.starts_with(&stage) && !logs.starts_with(&common_stage));
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn rpm_check_mode_turns_the_store_off() {
        let off = serde_json::json!({});
        assert!(!rpm_check_on(&off, &off, None));
        assert!(!rpm_check_on(&off, &off, Some("")), "build.py skips an empty make variable");
        assert!(!rpm_check_on(&serde_json::json!({"rpm-check-flag": false}), &off, None));
        // every value build.py reads as on, and the ones it stores as a truthy string
        for v in ["enable", "enable_stop_on_error", "t", "true", "1", "yes", "y", "on", "TRUE", "0", "false", "bogus"] {
            assert!(rpm_check_on(&off, &off, Some(v)), "RPMCHECK={v}");
        }
        assert!(rpm_check_on(&serde_json::json!({"rpm-check-flag": true}), &off, None));
        assert!(rpm_check_on(&off, &serde_json::json!({"rpm-check-flag": "false"}), None), "a non-empty string is Python-true");
        assert!(!rpm_check_on(&serde_json::json!({"rpm-check-flag": true}), &serde_json::json!({"rpm-check-flag": false}), None), "the release config wins");
    }

    /// The image make's own builds are looked up before it starts: the
    /// image's package lists, or every spec for the full ISO.
    #[test]
    fn the_image_make_is_looked_up_over_what_it_builds() {
        let t = crate::safepath::test_base().join(format!("shk-pkgstore-imgtargets-{}", std::process::id()));
        let data = t.join("common/data");
        std::fs::create_dir_all(&data).unwrap();
        let arch = format!("packages_{}", std::env::consts::ARCH);
        std::fs::write(data.join("packages_minimal.json"), serde_json::json!({"packages": ["bash", "llvm"], arch.clone(): ["grub2-efi"], "packages_other": ["nope"]}).to_string()).unwrap();
        std::fs::write(data.join("packages_installer_initrd.json"), serde_json::json!({"packages": ["llvm", "initramfs"]}).to_string()).unwrap();
        assert_eq!(image_make_targets(&t, ImgType::MinimalIso), vec!["@image", "bash", "llvm", "grub2-efi", "initramfs"]);
        assert_eq!(image_make_targets(&t, ImgType::Iso), vec!["@image", "@all"]);
        let _ = std::fs::remove_dir_all(&t);
    }

    /// A retried make must not destroy the evidence of the attempt it retries:
    /// the failed (and the unfinished) packages' logs are kept, the built ones
    /// and the ones untouched by the attempt are not.
    #[test]
    fn a_failed_attempts_package_logs_are_kept() {
        let d = crate::safepath::test_base().join(format!("shk-keep-logs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let stage = d.join("stage");
        let put = |rel: &str, text: &str| {
            let p = stage.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, text).unwrap();
        };
        put("LOGS/old-1.0-1.ph5/old.log", "an earlier attempt");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let since = std::time::SystemTime::now();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        put("LOGS/linux-esx-7.3.0-1.ph5/linux-esx.log", "cc1: internal compiler error: Bus error");
        put("LOGS/linux-esx-7.3.0-1.ph5/build-linux-esx-7.3.0-1.ph5.log", "");
        put("LOGS/linux-7.3.0-1.ph5/linux.log", "built");
        put("RPMS/x86_64/linux-7.3.0-1.ph5.x86_64.rpm", "rpm");
        put("RPMS/x86_64/linux-esx-devel-7.3.0-1.ph5.x86_64.rpm", "a subpackage name is not the package");
        let keep = d.join("kept");
        let k = preserve_failed_logs(&stage, since, &keep).unwrap();
        assert_eq!(k, vec!["linux-esx-7.3.0-1.ph5".to_string()]);
        assert_eq!(fs::read_to_string(keep.join("linux-esx-7.3.0-1.ph5/linux-esx.log")).unwrap(), "cc1: internal compiler error: Bus error");
        assert!(!keep.join("old-1.0-1.ph5").exists() && !keep.join("linux-7.3.0-1.ph5").exists());
        assert!(preserve_failed_logs(&d.join("none"), since, &keep).unwrap().is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    /// Classic equivalent builds move the published canister aside (the
    /// override is the only canister linked); a generic Scoped73 build keeps
    /// it, because the 6.12 kernels beside the 7.3.9 one still link it.
    #[test]
    fn the_wanted_canisters_follow_the_dialect() {
        let pins = vec!["6.12.60-18.2.ph5".to_string()];
        assert_eq!(mismatch_wanted(pins.clone(), Some("6.12.123-7.ph5".into()), false), vec!["6.12.123-7.ph5".to_string()]);
        assert_eq!(
            mismatch_wanted(pins.clone(), Some("7.3.9-2.ph5".into()), true),
            vec!["6.12.60-18.2.ph5".to_string(), "7.3.9-2.ph5".to_string()]
        );
        assert_eq!(mismatch_wanted(pins.clone(), None, false), pins);
        assert_eq!(mismatch_wanted(pins.clone(), None, true), pins);
    }


    /// A kernel-profile build's own root restores from the configured build
    /// root's caches; the build that IS the configured root does not list its
    /// own SOURCES as a source of itself.
    #[test]
    fn local_source_caches_name_the_configured_root_and_never_dest() {
        let mut cfg = crate::config::Config::defaults();
        cfg.build_root = PathBuf::from("/b");
        let kdest = Path::new("/w/kbuild/7.3/experimental/linux-7.3/stage/SOURCES");
        let k = local_source_caches(kdest, Path::new("/w/kbuild/7.3/common"), &cfg);
        assert_eq!(
            k,
            vec![
                PathBuf::from("/w/kbuild/7.3/common/stage/SOURCES"),
                PathBuf::from(format!("/b/{}/stage/SOURCES", cfg.release)),
                PathBuf::from(format!("/b/{}/stage/SOURCES", cfg.build_common)),
            ]
        );
        let own = PathBuf::from(format!("/b/{}/stage/SOURCES", cfg.release));
        let g = local_source_caches(&own, &PathBuf::from(format!("/b/{}", cfg.build_common)), &cfg);
        assert_eq!(g, vec![PathBuf::from(format!("/b/{}/stage/SOURCES", cfg.build_common))], "no duplicate, never dest");
    }

    #[test]
    fn a_stored_iso_moves_and_its_cache_name_links_to_it() {
        let root = crate::safepath::test_base().join(format!("shk-store-{}", std::process::id()));
        let cache = root.join("cache").join("minimal-poi2.8-prebuilt");
        let store = root.join("Ph-Builds");
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&store).unwrap();
        let iso = cache.join("photon-minimal-5.0-abc.x86_64.iso");
        fs::write(&iso, b"iso bytes").unwrap();
        // nested caches get their own store names
        let r = Path::new("/c");
        assert_eq!(store_label(Path::new("/c/full-poi2.8-prebuilt/a.iso"), Some(r)).unwrap(), "full-poi2.8-prebuilt");
        assert_eq!(store_label(Path::new("/c/baseline/full-poi2.8-prebuilt/a.iso"), Some(r)).unwrap(), "baseline-full-poi2.8-prebuilt");
        assert_eq!(store_label(Path::new("/c/k7.3/full-poilatest-equivalent/a.iso"), Some(r)).unwrap(), "k7.3-full-poilatest-equivalent");
        assert_eq!(store_label(Path::new("/elsewhere/full-poi2.8-prebuilt/a.iso"), Some(r)).unwrap(), "full-poi2.8-prebuilt");
        assert_eq!(store_label(Path::new("/c/baseline/x/a.iso"), None).unwrap(), "x");
        let target = store_iso(&iso, &store).unwrap();
        assert_eq!(target, store.join("minimal-poi2.8-prebuilt__photon-minimal-5.0-abc.x86_64.iso"));
        assert!(iso.is_symlink());
        assert_eq!(fs::canonicalize(&iso).unwrap(), fs::canonicalize(&target).unwrap());
        assert_eq!(fs::read(&iso).unwrap(), b"iso bytes");
        // a rebuild with different bytes is stored beside the old one, never over it
        let again = cache.join("x.iso");
        fs::write(&again, b"other").unwrap();
        fs::write(store.join("minimal-poi2.8-prebuilt__x.iso"), b"kept").unwrap();
        let t2 = store_iso(&again, &store).unwrap();
        assert_ne!(t2, store.join("minimal-poi2.8-prebuilt__x.iso"));
        assert!(t2.file_name().unwrap().to_string_lossy().ends_with("-x.iso"), "{t2:?}");
        assert_eq!(fs::read(store.join("minimal-poi2.8-prebuilt__x.iso")).unwrap(), b"kept");
        assert_eq!(fs::read(&again).unwrap(), b"other");
        assert!(again.is_symlink());
        // identical bytes already in the store: linked, not duplicated
        let same = cache.join("y.iso");
        fs::write(&same, b"same").unwrap();
        fs::write(store.join("minimal-poi2.8-prebuilt__y.iso"), b"same").unwrap();
        assert_eq!(store_iso(&same, &store).unwrap(), store.join("minimal-poi2.8-prebuilt__y.iso"));
        assert!(same.is_symlink());
        let again = cache.join("z.iso");
        fs::write(&again, b"z").unwrap();
        assert!(store_iso(&again, &root.join("missing")).unwrap_err().contains("is not a directory"));
        // a cache name that is already a link into the store is stored: the
        // link is not moved into the store a second time
        let before: Vec<_> = fs::read_dir(&store).unwrap().flatten().map(|e| e.file_name()).collect();
        let real = store_iso(&iso, &store).unwrap();
        assert!(real.is_file() && real.starts_with(fs::canonicalize(&store).unwrap()));
        let after: Vec<_> = fs::read_dir(&store).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(before.len(), after.len(), "storing a stored ISO adds nothing to the store");
        fs::remove_dir_all(&root).ok();
    }


    #[test]
    fn iso_work_dirs_no_process_uses_are_stale_and_one_in_use_is_kept() {
        let t = crate::safepath::test_base().join(format!("sharukhan-isowork-{}", std::process::id()));
        let iso = t.join("iso");
        for d in ["photon-aaaaaaaa", "photon-bbbbbbbb", "photon-inuse01", "other-dir"] {
            fs::create_dir_all(iso.join(d)).unwrap();
        }
        fs::write(iso.join("photon-file"), "x").unwrap(); // a file, not a work dir
        // fresh directories are kept: a starting build may not hold them yet
        assert!(stale_iso_workdirs(&t, &|_: &str| false).is_empty());
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for d in ["photon-aaaaaaaa", "photon-bbbbbbbb", "photon-inuse01"] {
            fs::File::open(iso.join(d)).unwrap().set_modified(old).unwrap();
        }
        let stale = stale_iso_workdirs(&t, &|n: &str| n == "photon-inuse01");
        let names: Vec<String> = stale.iter().map(|p| basename(p)).collect();
        assert_eq!(names, vec!["photon-aaaaaaaa", "photon-bbbbbbbb"]);
        // the minimal ISO's output directory is scanned as well; a directory
        // that is not an image output directory is not
        for (dir, d) in [("minimal-iso", "photon-mmmmmmmm"), ("RPMS", "photon-notanimg"), ("-iso", "photon-noname00")] {
            fs::create_dir_all(t.join(dir).join(d)).unwrap();
            fs::File::open(t.join(dir).join(d)).unwrap().set_modified(old).unwrap();
        }
        fs::write(t.join("minimal-iso/minimal-iso.yaml"), "x").unwrap();
        let stale = stale_iso_workdirs(&t, &|n: &str| n == "photon-inuse01");
        let rel: Vec<String> = stale.iter().map(|p| p.strip_prefix(&t).unwrap().display().to_string()).collect();
        assert_eq!(rel, vec!["iso/photon-aaaaaaaa", "iso/photon-bbbbbbbb", "minimal-iso/photon-mmmmmmmm"]);
        // negative control: a directory a live process has as its cwd is in use
        let held = iso.join("photon-heldcwd1");
        fs::create_dir_all(&held).unwrap();
        let mut child = std::process::Command::new("sleep").arg("30").current_dir(&held).spawn().unwrap();
        assert!(workdir_in_use("photon-heldcwd1"));
        child.kill().ok();
        child.wait().ok();
        assert!(!workdir_in_use("photon-heldcwd1"), "a released directory is not in use");
        assert!(!workdir_in_use("photon-neverexisted"));
        fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn only_top_level_isos_of_the_stage_are_leftovers() {
        let t = crate::safepath::test_base().join(format!("shk-leftover-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        fs::create_dir_all(t.join("iso")).unwrap();
        fs::write(t.join("photon-5.0-a43a312c3.x86_64.iso"), "x").unwrap();
        fs::write(t.join("iso/inner.iso"), "x").unwrap();
        fs::write(t.join("photon-5.0.txt"), "x").unwrap();
        let v = leftover_isos(&t);
        assert_eq!(v, vec![t.join("photon-5.0-a43a312c3.x86_64.iso")]);
        let _ = fs::remove_dir_all(&t);
        assert!(leftover_isos(&t).is_empty());
    }

    #[test]
    fn an_iso_older_than_the_marker_is_not_this_builds_output() {
        let t = crate::safepath::test_base().join(format!("shk-findiso-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        fs::create_dir_all(t.join("common")).unwrap();
        fs::write(t.join("old.iso"), "x").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let marker = t.join(".marker");
        fs::write(&marker, "").unwrap();
        assert!(find_iso(&t, &t.join("common"), &marker).is_none(), "the leftover is not picked");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(t.join("new.iso"), "x").unwrap();
        assert_eq!(find_iso(&t, &t.join("common"), &marker), Some(t.join("new.iso")));
        let _ = fs::remove_dir_all(&t);
    }


    #[test]
    fn a_same_nevr_rebuild_is_stale_only_when_the_recorded_content_differs() {
        // recorded other content and RPMs present: rebuild
        assert!(rebuilt_content_is_stale(Some("aaa"), "bbb", true));
        // no record and RPMs present: their origin is unknown, rebuild
        assert!(rebuilt_content_is_stale(None, "bbb", true));
        // negative controls: same content, or nothing built
        assert!(!rebuilt_content_is_stale(Some("aaa"), "aaa", true));
        assert!(!rebuilt_content_is_stale(Some("aaa"), "bbb", false));
        assert!(!rebuilt_content_is_stale(None, "bbb", false));
        let l = parse_ledger("mariadb-11.8.8-2\tabc\nbroken line\n\tx\nglibc-2.43-8\tdef\n");
        assert_eq!(l.len(), 2);
        assert_eq!(l.get("mariadb-11.8.8-2").map(String::as_str), Some("abc"));
    }

    #[test]
    fn the_spec_dir_hash_follows_every_file_of_the_directory() {
        let t = crate::safepath::test_base().join(format!("shk-sdh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        fs::create_dir_all(t.join("sub")).unwrap();
        fs::write(t.join("x.spec"), "Name: x\n").unwrap();
        fs::write(t.join("sub/0001.patch"), "a\n").unwrap();
        let h1 = spec_dir_hash(&t).unwrap();
        assert_eq!(spec_dir_hash(&t).unwrap(), h1, "stable");
        fs::write(t.join("sub/0001.patch"), "b\n").unwrap();
        let h2 = spec_dir_hash(&t).unwrap();
        assert_ne!(h1, h2, "a patch change is a content change");
        fs::write(t.join("license.txt"), "License: MIT\n").unwrap();
        assert_ne!(spec_dir_hash(&t).unwrap(), h2, "a new file is a content change");
        let _ = fs::remove_dir_all(&t);
        assert!(spec_dir_hash(&t).is_none());
    }

    use super::*;
    use crate::buildmode::ImgType;

    /// The bump is RELATIVE to what is in the tree. After the variant patch and
    /// the embedded canister patch the kernel is not at Release 1, so a bump
    /// computed from the pristine spec would name a kernel nobody builds - the
    /// same class of mistake that made the legacy path purge on a NEVR its own
    /// build could not produce.
    #[test]
    fn release_bump_is_relative_to_an_already_bumped_release() {
        let tmp = crate::safepath::test_base().join(format!("shk-relbump-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let specs = tmp.join("5.0/SPECS/linux");
        crate::specresolve::test_release_config(&tmp.join("5.0"), 92);
        fs::create_dir_all(&specs).unwrap();
        // 4 is what the embedded canister-equivalent patch leaves behind.
        fs::write(
            specs.join("linux.spec"),
            "Name:           linux\nVersion:        6.12.109\nRelease:        4%{?dist}\n%changelog\n",
        )
        .unwrap();

        let sp = spec_at(&tmp);
        let mut seen = Vec::new();
        let mut c = Ctx {
            spec: &sp,
            dry: false,
            log: &mut |l: &str| seen.push(l.to_string()),
        };
        release_bump(&mut c, "linux").unwrap();

        let text = fs::read_to_string(specs.join("linux.spec")).unwrap();
        assert!(text.contains("Release:        5.azure%{?dist}"), "{text}");
        // NOT 2.azure: the bump must not restart from the pristine Release.
        assert!(!text.contains("2.azure"), "{text}");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// A cascade can be re-entered. If the bump were not idempotent the
    /// Release would climb by one every time, and the predicted RPM names
    /// would drift away from what the build produces.
    #[test]
    fn release_bump_is_idempotent_on_rerun() {
        let tmp = crate::safepath::test_base().join(format!("shk-relidem-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let specs = tmp.join("5.0/SPECS/linux");
        crate::specresolve::test_release_config(&tmp.join("5.0"), 92);
        fs::create_dir_all(&specs).unwrap();
        fs::write(
            specs.join("linux.spec"),
            "Name:           linux\nVersion:        6.12.109\nRelease:        3%{?dist}\n%changelog\n",
        )
        .unwrap();

        let sp = spec_at(&tmp);
        let mut seen = Vec::new();
        let mut c = Ctx {
            spec: &sp,
            dry: false,
            log: &mut |l: &str| seen.push(l.to_string()),
        };
        release_bump(&mut c, "linux").unwrap();
        let once = fs::read_to_string(specs.join("linux.spec")).unwrap();
        assert!(once.contains("Release:        4.azure%{?dist}"), "{once}");

        // Twice, three times: the file must not change again.
        release_bump(&mut c, "linux").unwrap();
        release_bump(&mut c, "linux").unwrap();
        let twice = fs::read_to_string(specs.join("linux.spec")).unwrap();
        assert_eq!(once, twice, "re-running the bump must change nothing");
        assert!(
            !twice.contains("5.azure") && !twice.contains("azure.azure"),
            "{twice}"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_port_branchs_own_specs_are_in_the_purge_floor() {
        let tmp = crate::safepath::test_base().join(format!("shk-portfloor-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let rel = tmp.join("experimental/systemd-262.2");
        fs::create_dir_all(rel.join("SPECS/systemd")).unwrap();
        fs::create_dir_all(rel.join("SPECS/bash")).unwrap();
        let g = |a: &[&str]| {
            let o = Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(a).current_dir(&rel).output().unwrap();
            assert!(o.status.success(), "git {a:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        g(&["init", "-q", "-b", "5.0"]);
        fs::write(rel.join("SPECS/systemd/systemd.spec"), "Version: 257.13\n").unwrap();
        fs::write(rel.join("SPECS/bash/bash.spec"), "Version: 5\n").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-qm", "base"]);
        g(&["checkout", "-qb", "experimental/systemd-262.2"]);
        fs::write(rel.join("SPECS/systemd/systemd.spec"), "Version: 262.2\n").unwrap();
        fs::write(rel.join("SPECS/systemd/0004.patch"), "x\n").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-qm", "port"]);
        let mut sp = spec_at(&tmp);
        sp.release = "experimental/systemd-262.2".into();
        let mut seen = Vec::new();
        let without = patched_specs(&mut Ctx { spec: &sp, dry: false, log: &mut |l: &str| seen.push(l.to_string()) });
        assert!(!without.iter().any(|p| p == "SPECS/systemd/systemd.spec"));
        sp.port_base = Some("5.0".into());
        let with = patched_specs(&mut Ctx { spec: &sp, dry: false, log: &mut |l: &str| seen.push(l.to_string()) });
        assert!(with.iter().any(|p| p == "SPECS/systemd/systemd.spec"), "{with:?}");
        assert!(!with.iter().any(|p| p == "SPECS/bash/bash.spec"), "only what the port changes: {with:?}");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_rewritten_port_branch_is_followed_only_when_the_build_says_so() {
        let tmp = crate::safepath::test_base().join(format!("shk-rewrite-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let g = |dir: &Path, a: &[&str]| {
            let o = Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"]).args(a).current_dir(dir).output().unwrap();
            assert!(o.status.success(), "git {a:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let src = tmp.join("src");
        fs::create_dir_all(src.join("SPECS")).unwrap();
        g(&src, &["init", "-q"]);
        fs::write(src.join("SPECS/a.spec"), "v1\n").unwrap();
        fs::write(src.join("build-config.json"), "{}\n").unwrap();
        g(&src, &["add", "-A"]);
        g(&src, &["commit", "-qm", "base"]);
        g(&src, &["branch", "-q", "common"]);
        g(&src, &["checkout", "-qb", "experimental/systemd-262.2"]);
        fs::write(src.join("SPECS/a.spec"), "port1\n").unwrap();
        g(&src, &["commit", "-qam", "port"]);
        let base = tmp.join("root");
        fs::create_dir_all(base.join("experimental")).unwrap();
        g(&base, &["clone", "-q", "-b", "common", &src.to_string_lossy(), "common"]);
        g(&base.join("experimental"), &["clone", "-q", "-b", "experimental/systemd-262.2", &src.to_string_lossy(), "systemd-262.2"]);
        let rel = base.join("experimental/systemd-262.2");
        // amended in review, as the port branch is
        fs::write(src.join("SPECS/a.spec"), "port2\n").unwrap();
        g(&src, &["commit", "-q", "--amend", "-am", "port"]);
        let want = g(&src, &["rev-parse", "HEAD"]);
        // and the last build left its variant patch on SPECS
        fs::write(rel.join("SPECS/a.spec"), "patched\n").unwrap();

        let mut sp = spec_at(&base);
        sp.release = "experimental/systemd-262.2".into();
        let mut seen = Vec::new();
        let r = sync(&mut Ctx { spec: &sp, dry: false, log: &mut |l: &str| seen.push(l.to_string()) });
        assert!(r.unwrap_err().contains("cannot merge"), "a release branch is never reset");

        sp.release_follows_rewrites = true;
        let mut seen = Vec::new();
        sync(&mut Ctx { spec: &sp, dry: false, log: &mut |l: &str| seen.push(l.to_string()) }).unwrap();
        assert_eq!(g(&rel, &["rev-parse", "HEAD"]), want);
        assert_eq!(fs::read_to_string(rel.join("SPECS/a.spec")).unwrap(), "port2\n");
        assert!(seen.iter().any(|l| l.contains("rewritten in review") && l.contains("1 commit(s) only in the old history")), "{seen:?}");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_release_branch_with_a_slash_finds_the_common_tree() {
        assert_eq!(common_path_for("5.0", "common"), "../common");
        assert_eq!(common_path_for("experimental/systemd-262.2", "common"), "../../common");

        let tmp = crate::safepath::test_base().join(format!("shk-commonpath-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let rel = tmp.join("experimental/systemd-262.2");
        fs::create_dir_all(&rel).unwrap();
        fs::create_dir_all(tmp.join("common")).unwrap();
        let cfgf = rel.join("build-config.json");
        fs::write(&cfgf, "{\n  \"common-branch-path\": \"../common\",\n  \"photon-build-param\": {\"photon-subrelease\": \"92\"}\n}\n").unwrap();
        let mut sp = spec_at(&tmp);
        sp.release = "experimental/systemd-262.2".into();
        let mut seen = Vec::new();
        let mut c = Ctx { spec: &sp, dry: false, log: &mut |l: &str| seen.push(l.to_string()) };
        point_common_tree(&mut c).unwrap();
        let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&cfgf).unwrap()).unwrap();
        assert_eq!(v["common-branch-path"], "../../common");
        assert_eq!(v["photon-build-param"]["photon-subrelease"], "92");
        // already right: left as it is
        let before = fs::read_to_string(&cfgf).unwrap();
        point_common_tree(&mut c).unwrap();
        assert_eq!(fs::read_to_string(&cfgf).unwrap(), before);
        // no common tree where either path points: refused, never guessed
        fs::remove_dir_all(tmp.join("common")).unwrap();
        assert!(point_common_tree(&mut c).unwrap_err().contains(&tmp.join("common").display().to_string()));
        drop(c);
        assert!(seen.iter().any(|l| l.contains("\"../common\" -> \"../../common\"")), "{seen:?}");
        let _ = fs::remove_dir_all(&tmp);
    }

    fn spec_at(base: &Path) -> BuildSpec {
        BuildSpec {
            base_dir: base.to_path_buf(),
            common_branch: "common".into(),
            release: "5.0".into(),
            subrelease: Subrelease::Mainline,
            output_dir: base.join("out"),
            img: ImgType::MinimalIso,
            canister: CanisterMode::Prebuilt,
            canister_nevr: None,
            canister_flavour: "linux-esx".into(),
            canister_from_stage: false,
            compose_only: false,
            injections: vec![],
            prebuild: vec![],
            packages: vec![],
            poi_image: None,
            remote: None,
            make_log: None,
            seed_from: None,
            release_follows_rewrites: false,
            port_base: None,
        }
    }

    /// The canister the build consumes is pinned on its OWN version line
    /// (`fips_canister_version`, 6.12.60-*), not linux.spec's (6.12.107-*), so
    /// `purge_shadowing_rpms` reads a mismatched canister as merely older and
    /// keeps it. It must not be kept: the toolchain step installs BuildRequires
    /// by name and the stage repo outranks the published one, so 6.12.107-11
    /// wins over the pinned 6.12.60-18.2 and rpmbuild then fails the exact
    /// `BuildRequires: linux-fips-canister = 6.12.60-18.2.ph5`. That is the
    /// 2026-09-11 prebuilt-rebuild failure.
    #[test]
    fn a_canister_that_is_not_the_pinned_one_is_moved_out_of_the_stage() {
        let tmp = crate::safepath::test_base().join(format!("shk-can-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let specs = tmp.join("5.0/SPECS/linux");
        crate::specresolve::test_release_config(&tmp.join("5.0"), 92);
        let rpms = tmp.join("5.0/stage/RPMS/x86_64");
        fs::create_dir_all(&specs).unwrap();
        fs::create_dir_all(&rpms).unwrap();
        fs::write(
            specs.join("linux.spec"),
            "Version:        6.12.107\nRelease:        13%{?dist}\n\
%define fips_canister_version 6.12.60-18.2.ph5\n",
        )
        .unwrap();
        let pinned = "linux-fips-canister-6.12.60-18.2.ph5.x86_64.rpm";
        let stale = "linux-fips-canister-6.12.107-11.ph5.x86_64.rpm";
        for n in [pinned, stale] {
            fs::write(rpms.join(n), "x").unwrap();
        }

        let mut seen = Vec::new();
        let sp = spec_at(&tmp);
        let mut c = Ctx {
            spec: &sp,
            dry: false,
            log: &mut |l: &str| seen.push(l.to_string()),
        };
        let stage = tmp.join("5.0/stage");
        purge_mismatched_canister(&mut c, &stage);

        assert!(rpms.join(pinned).exists(), "the pinned canister must stay");
        assert!(
            !rpms.join(stale).exists(),
            "the mismatched canister must leave stage/RPMS"
        );
        // Moved, not deleted: ~90 minutes to reproduce one.
        assert!(
            stage.join("canister-aside").join(stale).exists(),
            "it must be moved aside, not destroyed"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    /// A dry run must touch nothing. It exists so an operator can read what a
    /// multi-hour, two-tree mutation would do before consenting to it.
    #[test]
    fn a_dry_run_creates_no_files_and_still_names_every_stage() {
        let tmp = crate::safepath::test_base().join(format!("shk-dry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut s = spec_at(&tmp);
        s.injections = vec![Injection::PinSubrelease(91)];
        let mut seen = Vec::new();
        let r = execute(&s, true, &mut |l| seen.push(l.to_string()));
        assert!(r.is_ok(), "{r:?}");
        assert!(
            !tmp.join("out").exists(),
            "a dry run must not create the output dir"
        );
        let joined = seen.join("\n");
        for want in [
            "[sync]",
            "[reset-specs]",
            "[preflight]",
            "[purge]",
            "[make]",
        ] {
            assert!(joined.contains(want), "missing {want} in:\n{joined}");
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// A dry run must describe the run that would actually happen.
    ///
    /// With --compose-only the purge keeps the kernels and proves them; the
    /// dry run described the opposite, listing twelve phase-A deletions that
    /// the real path would never make. Someone checking the plan before
    /// spending two hours would have read it as the flag not working - the
    /// exact failure a dry run exists to prevent.
    #[test]
    fn a_compose_only_dry_run_promises_no_kernel_deletions() {
        let tmp = crate::safepath::test_base().join(format!("shk-dryco-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut s = spec_at(&tmp);
        s.canister = CanisterMode::EquivalentB;
        s.canister_nevr = Some("6.12.107-4.ph5".into());

        s.compose_only = false;
        let mut purging = Vec::new();
        execute(&s, true, &mut |l| purging.push(l.to_string())).unwrap();
        let purging = purging.join("\n");
        assert!(
            purging.contains("phase-A kernel RPM(s)"),
            "without the flag the dry run must still name the purge:\n{purging}"
        );

        s.compose_only = true;
        let mut composing = Vec::new();
        execute(&s, true, &mut |l| composing.push(l.to_string())).unwrap();
        let composing = composing.join("\n");
        assert!(
            !composing.contains("would remove"),
            "compose-only removes no kernels, so the dry run must not say it does:\n{composing}"
        );
        assert!(
            composing.contains("PROVE they are phase B's"),
            "it must say what it does instead:\n{composing}"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    /// A missing patch is skipped with a reason, not silently ignored: the
    /// difference between "no tooling patch was needed" and "the tooling patch
    /// went missing" is the whole failure this module exists to prevent.
    /// The regression this exists to stop. A "-6." substring match also hits
    /// `rpm-4.18.0-6.ph5`, whose RELEASE is 6 - and deleting that removes the
    /// rpm 4.x the toolchain bootstrap requires, turning a cleanup into a
    /// broken build.
    /// Parsed against the real shape Photon uses. A parser that silently
    /// returns nothing would make the whole sources phase a no-op, and the
    /// failure would only appear as a 404 hours later.
    #[test]
    fn declared_sources_reads_the_shape_photon_actually_uses() {
        // Verbatim shape from /root/5.0/SPECS/*/config.yaml.
        let tmp = crate::safepath::test_base().join(format!("shk-yaml-{}.yaml", std::process::id()));
        fs::write(
            &tmp,
            "sources:\n- archive: fuse-overlayfs-snapshotter-2.1.7.tar.gz\n  \
             archive_sha512sum: c6027cdf\n  archive_type: upstream\n  \
             skip_validation: false\n- archive: second.tar.xz\n  url: https://x/second.tar.xz\n  \
             archive_sha512sum: def456\nspdx:\n  package:\n    home_page: http://x.org/\n",
        )
        .unwrap();
        let got = declared_sources(&tmp);
        assert_eq!(got.len(), 2, "both sources must be seen: {got:?}");
        assert_eq!(got[0].0, "fuse-overlayfs-snapshotter-2.1.7.tar.gz");
        assert_eq!(got[0].2, "c6027cdf", "archive_sha512sum, not sha512");
        assert_eq!(got[0].1, "", "no url declared for this one");
        assert_eq!(got[1].0, "second.tar.xz");
        assert_eq!(got[1].1, "https://x/second.tar.xz");
        assert_eq!(got[1].2, "def456");
        let _ = fs::remove_file(&tmp);
    }

    /// The package-manager RPMs are judged against the specs alone: kept at
    /// exactly what the subrelease's specs produce or at what another
    /// subrelease's spec produces below it; purged when higher, stale, or of a
    /// spec that does not build here. Refused when the specs cannot decide.
    #[test]
    fn the_rpm_toolchain_purge_follows_the_specs() {
        let root = crate::safepath::test_base().join(format!("shk-rpmtc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("build-config.json"), r#"{"photon-build-param": {"photon-dist-tag": ".ph5", "photon-subrelease": "92"}}"#).unwrap();
        let spec = |dir: &str, name: &str, cond: &str, ver: &str, rel: &str, extra: &str| {
            let d = root.join("SPECS").join(dir);
            fs::create_dir_all(&d).unwrap();
            fs::write(
                d.join(format!("{name}.spec")),
                format!("%global build_if %{{photon_subrelease}} {cond}\nName: {name}\nVersion: {ver}\nRelease: {rel}%{{?dist}}\n{extra}"),
            )
            .unwrap();
        };
        let rpm_pkgs = "%package libs\nSummary: x\n%package -n python3-%{name}\nSummary: y\n";
        spec("rpm", "rpm", ">= 92", "6.1.0", "5", rpm_pkgs);
        spec("91/rpm", "rpm", "== 91", "4.18.2", "8.5", rpm_pkgs);
        spec("rpm-sequoia", "rpm-sequoia", ">= 92", "1.10.0", "1", "");
        let names: Vec<String> = [
            // 0..4: what the specs building at 92 produce
            "rpm-6.1.0-5.ph5.x86_64.rpm",
            "rpm-libs-6.1.0-5.ph5.x86_64.rpm",
            "python3-rpm-6.1.0-5.ph5.x86_64.rpm",
            "rpm-sequoia-1.10.0-1.ph5.x86_64.rpm",
            // 4..6: what SPECS/91/rpm produces
            "rpm-4.18.2-8.5.ph5.x86_64.rpm",
            "rpm-libs-4.18.2-8.5.ph5.x86_64.rpm",
            // 6..11: stale or higher at 92
            "rpm-6.1.0-4.ph5.x86_64.rpm",
            "rpm-libs-6.0.1-2.ph5.x86_64.rpm",
            "rpm-sequoia-1.9.0-1.ph5.x86_64.rpm",
            "rpm-6.1.0-6.ph5.x86_64.rpm",
            "rpm-4.18.0-6.ph5.x86_64.rpm",
            // not a package-manager RPM at all
            "rpmdevtools-9.6-1.ph5.x86_64.rpm",
            "librpm-6.0.0-1.ph5.x86_64.rpm",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let sorted = |mut v: Vec<String>| {
            v.sort();
            v
        };
        let (purge, keep) = rpm_toolchain_split(&root, &names, Some(92)).unwrap();
        assert_eq!(sorted(keep), sorted(names[..6].to_vec()), "92's own output and 91's lower output stay");
        assert_eq!(sorted(purge), sorted(names[6..11].to_vec()), "higher, stale; nothing outside the families");

        // at 91 rpm 6.1.0 wins over the 4.18.2 the build installs; rpm-sequoia does not build there
        let (purge, keep) = rpm_toolchain_split(&root, &names, Some(91)).unwrap();
        assert_eq!(sorted(keep), sorted(names[4..6].to_vec()));
        let mut want = names[..4].to_vec();
        want.extend(names[6..11].to_vec());
        assert_eq!(sorted(purge), sorted(want));

        // the Release is compared whole: 5.1 is not 5
        spec("rpm", "rpm", ">= 92", "6.1.0", "5.1", rpm_pkgs);
        let (_, keep) = rpm_toolchain_split(&root, &names, Some(92)).unwrap();
        assert!(!keep.contains(&names[0]), "{keep:?}");
        spec("rpm", "rpm", ">= 92", "6.1.0", "5", rpm_pkgs);

        // a foreign dist is not this tree's output
        let foreign = vec!["rpm-6.1.0-5.ph6.x86_64.rpm".to_string()];
        let (purge, _) = rpm_toolchain_split(&root, &foreign, Some(92)).unwrap();
        assert_eq!(purge, foreign);

        // the specs cannot decide: refused, never guessed
        spec("93/rpm", "rpm", ">= 92", "6.1.0", "5", rpm_pkgs);
        assert!(rpm_toolchain_split(&root, &names, Some(92)).unwrap_err().contains("2 specs named rpm"));
        fs::remove_dir_all(root.join("SPECS/93")).unwrap();
        spec("rpm", "rpm", ">= 92", "6.1.0", "%{rel}", rpm_pkgs);
        assert!(rpm_toolchain_split(&root, &names, Some(92)).is_err());
        spec("rpm", "rpm", ">= 92", "6.1.0", "5", rpm_pkgs);
        fs::write(root.join("build-config.json"), "{}").unwrap();
        assert!(rpm_toolchain_split(&root, &names, Some(92)).unwrap_err().contains("photon-dist-tag"));
        fs::write(root.join("build-config.json"), r#"{"photon-build-param": {"photon-dist-tag": ".ph5"}}"#).unwrap();

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_older_provider_a_kept_rpm_needs_stays_until_the_rebuild() {
        let caps = |n: &str| -> Result<(Vec<String>, Vec<String>), String> {
            let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
            Ok(match n {
                "rpm-libs-6.1.0-5.ph5.x86_64.rpm" => (v(&["librpm.so.10()(64bit)"]), v(&["librpm_sequoia.so.1()(64bit)", "libc.so.6()(64bit)"])),
                "rpm-sequoia-1.10.0-1.ph5.x86_64.rpm" => (v(&["librpm_sequoia.so.1()(64bit)", "rpm-sequoia"]), v(&["libssl.so.3()(64bit)"])),
                "rpm-sequoia-9.0.0-1.ph5.x86_64.rpm" => (v(&["librpm_sequoia.so.1()(64bit)"]), vec![]),
                "rpm-sequoia-devel-1.10.0-1.ph5.x86_64.rpm" => (v(&["rpm-sequoia-devel"]), v(&["rpm-sequoia"])),
                "rpm-4.18.2-8.5.ph5.x86_64.rpm" => (v(&["rpm"]), vec![]),
                _ => (vec![], vec![]),
            })
        };
        let s = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let kept = s(&["rpm-libs-6.1.0-5.ph5.x86_64.rpm"]);
        let older = |n: &str| n.contains("1.10.0") || n.contains("4.18.2");
        // the older provider stays; its -devel, which nothing kept needs, goes; so does an unrelated older rpm
        let purge = s(&["rpm-sequoia-1.10.0-1.ph5.x86_64.rpm", "rpm-sequoia-devel-1.10.0-1.ph5.x86_64.rpm", "rpm-4.18.2-8.5.ph5.x86_64.rpm"]);
        let r = rescue_providers(&purge, &kept, &older, &caps).unwrap();
        assert_eq!(r.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), vec!["rpm-sequoia-1.10.0-1.ph5.x86_64.rpm"]);
        assert!(r[0].1.contains("rpm-libs-6.1.0-5.ph5.x86_64.rpm needs librpm_sequoia.so.1()(64bit)"));
        // a newer one would shadow the rebuild: never kept
        let purge = s(&["rpm-sequoia-9.0.0-1.ph5.x86_64.rpm"]);
        assert!(rescue_providers(&purge, &kept, &older, &caps).unwrap().is_empty());
        // satisfied by a kept RPM already: nothing to keep
        let kept2 = s(&["rpm-libs-6.1.0-5.ph5.x86_64.rpm", "rpm-sequoia-9.0.0-1.ph5.x86_64.rpm"]);
        let purge = s(&["rpm-sequoia-1.10.0-1.ph5.x86_64.rpm"]);
        assert!(rescue_providers(&purge, &kept2, &older, &caps).unwrap().is_empty());
        // a failing query is an error, not a guess
        let bad = |_: &str| -> Result<(Vec<String>, Vec<String>), String> { Err("rpm: broken".into()) };
        assert!(rescue_providers(&purge, &kept, &older, &bad).is_err());
    }

    #[test]
    fn the_snapshot_report_names_the_list_build_py_uses() {
        let common = r#"{"photon-build-param": {"package-repo-snapshot-file-url": "https://h/SUBRELEASE/snapshot-SUBRELEASE-latest.$basearch.list"}}"#;
        let release = r#"{"photon-build-param": {"photon-subrelease": "92", "photon-mainline": "92"}}"#;
        assert_eq!(snapshot_line(release, common, "92"), "snapshot: remote fallbacks pinned to https://h/92/snapshot-92-latest.$basearch.list (unless SKIP_SNAPSHOT=1)");
        let own = r#"{"photon-build-param": {"package-repo-snapshot-file-url": "/local/snap.list"}}"#;
        assert!(snapshot_line(own, common, "92").contains("/local/snap.list"), "the release tree's own wins");
        assert!(snapshot_line(release, "{}", "92").contains("build.py refuses"));
        assert!(snapshot_line("not json", "", "92").contains("build.py refuses"));
    }

    /// A NEVR an earlier, patched build recorded is checked against the spec
    /// that declares it now, even when this build does not patch that spec:
    /// a pristine 257.13-6 must not take a PR's 257.13-6 from the stage.
    #[test]
    fn a_recorded_nevr_is_judged_against_the_spec_that_declares_it_now() {
        let root = crate::safepath::test_base().join(format!("shk-ledger-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let tree = root.join("5.0");
        let stage = root.join("stage");
        fs::create_dir_all(stage.join("RPMS/x86_64")).unwrap();
        let spec = |dir: &str, name: &str, ver: &str, rel: &str, body: &str| {
            let d = tree.join("SPECS").join(dir);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join(format!("{name}.spec")), format!("%global build_if %{{photon_subrelease}} >= 91\nName: {name}\nVersion: {ver}\nRelease: {rel}%{{?dist}}\n%package devel\nSummary: x\n{body}")).unwrap();
        };
        let rpm = |n: &str| fs::write(stage.join("RPMS/x86_64").join(n), b"x").unwrap();
        let has = |n: &str| stage.join("RPMS/x86_64").join(n).exists();
        // the release's own 257.13-6, pristine; the stage holds a PR's 257.13-6
        spec("systemd", "systemd", "257.13", "6", "# upstream\n");
        // a package whose recorded content is the content it has now
        spec("same", "same", "1.0", "2", "# unchanged\n");
        let same_now = spec_dir_hash(&tree.join("SPECS/same")).unwrap();
        // a NEVR no spec declares any more (the spec moved on to -4)
        spec("moved", "moved", "2.0", "4", "");
        for n in ["systemd-257.13-6.ph5.x86_64.rpm", "systemd-devel-257.13-6.ph5.x86_64.rpm", "same-1.0-2.ph5.x86_64.rpm", "moved-2.0-3.ph5.x86_64.rpm"] {
            rpm(n);
        }
        fs::write(
            stage.join(BUILT_FROM_LEDGER),
            format!("systemd-257.13-6\tpr-content\nsame-1.0-2\t{same_now}\nmoved-2.0-3\tolder\n"),
        )
        .unwrap();
        let mut said = Vec::new();
        purge_rebuilt_content_at(&tree, &stage, &[], Some(92), &mut |l| said.push(l.to_string()));
        assert!(!has("systemd-257.13-6.ph5.x86_64.rpm") && !has("systemd-devel-257.13-6.ph5.x86_64.rpm"), "{said:?}");
        assert!(said.iter().any(|l| l.contains("SPECS/systemd declares at the same NEVR")), "{said:?}");
        assert!(has("same-1.0-2.ph5.x86_64.rpm"), "identical content is kept");
        assert!(has("moved-2.0-3.ph5.x86_64.rpm"), "no spec declares 2.0-3: nothing to confuse it with");
        let ledger = parse_ledger(&fs::read_to_string(stage.join(BUILT_FROM_LEDGER)).unwrap());
        assert_eq!(ledger.get("systemd-257.13-6"), spec_dir_hash(&tree.join("SPECS/systemd")).as_ref(), "the record follows what is built now");

        // at a subrelease the spec does not build, its NEVR is not judged
        rpm("systemd-257.13-6.ph5.x86_64.rpm");
        fs::write(stage.join(BUILT_FROM_LEDGER), "systemd-257.13-6\tpr-content\n").unwrap();
        purge_rebuilt_content_at(&tree, &stage, &[], Some(90), &mut |_| {});
        assert!(has("systemd-257.13-6.ph5.x86_64.rpm"));

        // a NEVR this build patches is judged by the patched-spec check once
        purge_rebuilt_content_at(&tree, &stage, &["SPECS/systemd/systemd.spec".to_string()], Some(92), &mut |_| {});
        assert!(!has("systemd-257.13-6.ph5.x86_64.rpm"), "recorded content differs from the patched spec");
        let _ = fs::remove_dir_all(&root);
    }

    /// Filenames split on the last two dashes, not on a prefix.
    #[test]
    fn an_rpm_filename_splits_into_name_version_release() {
        assert_eq!(
            parse_rpm_name("libcap-2.66-1.ph5.x86_64.rpm"),
            Some(("libcap".into(), "2.66".into(), "1.ph5".into()))
        );
        // a subpackage must not be mistaken for the base package
        assert_eq!(
            parse_rpm_name("libcap-libs-2.66-1.ph5.x86_64.rpm")
                .unwrap()
                .0,
            "libcap-libs"
        );
        assert_eq!(
            parse_rpm_name("linux-fips-canister-6.12.107-4.ph5.x86_64.rpm").unwrap(),
            (
                "linux-fips-canister".into(),
                "6.12.107".into(),
                "4.ph5".into()
            )
        );
        assert_eq!(parse_rpm_name("notanrpm.txt"), None);
    }

    /// libcap was keyed on the literal 2.66, and only on two of its six
    /// subpackages. Key it on "not the version the spec declares" instead, so
    /// it keeps working when the tree moves past 2.77.
    #[test]
    fn stale_libcap_is_any_version_the_spec_no_longer_declares() {
        let fams = SpecFamilies {
            name: "libcap".into(),
            version: "2.77".into(),
            families: [
                "libcap",
                "libcap-debuginfo",
                "libcap-libs",
                "libcap-minimal",
                "libcap-devel",
                "libcap-doc",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        };
        for stale in [
            "libcap-2.66-1.ph5.x86_64.rpm",
            "libcap-debuginfo-2.66-1.ph5.x86_64.rpm",
            // the four the old literal missed entirely
            "libcap-libs-2.66-1.ph5.x86_64.rpm",
            "libcap-devel-2.66-1.ph5.x86_64.rpm",
            "libcap-minimal-2.66-1.ph5.x86_64.rpm",
            "libcap-doc-2.66-1.ph5.noarch.rpm",
            // and a FUTURE stale version, which a 2.66 literal could never catch
            "libcap-2.70-1.ph5.x86_64.rpm",
        ] {
            assert!(is_stale_version(stale, &fams), "{stale} must be removed");
        }
        for keep in [
            "libcap-2.77-1.ph5.x86_64.rpm",
            "libcap-libs-2.77-1.ph5.x86_64.rpm",
            // a different package that merely starts with the same letters
            "libcap-ng-0.8.3-1.ph5.x86_64.rpm",
        ] {
            assert!(!is_stale_version(keep, &fams), "{keep} must be kept");
        }
    }

    /// roundup((cpus - 4) * 4/5), floored at 1.
    #[test]
    fn build_threads_reserve_four_cores_then_take_four_fifths() {
        for (cpus, want) in [
            (1, 1),
            (2, 1),
            (4, 1),   // the formula is <= 0 here; a build still needs 1
            (5, 1),   // ceil(0.8)
            (6, 2),   // ceil(1.6)
            (8, 4),   // ceil(3.2)
            (14, 8),  // this host - the value the scripts hardcoded
            (16, 10), // ceil(9.6)
            (32, 23), // ceil(22.4)
            (64, 48),
        ] {
            assert_eq!(threads_for(cpus), want, "{cpus} cpus");
        }
        // never zero, whatever the host reports
        for cpus in 0..64 {
            assert!(
                threads_for(cpus) >= 1,
                "make -j0 is not a build ({cpus} cpus)"
            );
        }
        // and never more cores than the machine has
        for cpus in 1..64 {
            assert!(threads_for(cpus) <= cpus, "{cpus} cpus oversubscribed");
        }
    }

    /// compose-only must REFUSE rather than fall back, and must not delete.
    ///
    /// The whole risk of the mode is that skipping the purge ships a
    /// canister-CREATING kernel. So every path where the claim cannot be
    /// PROVEN has to be an error - not a quiet purge (which would turn a
    /// 25-minute recompose into a surprise three-hour one) and above all not a
    /// quiet pass.
    #[test]
    fn compose_only_refuses_when_it_cannot_prove_phase_b() {
        let tmp = crate::safepath::test_base().join(format!("shk-co-{}", std::process::id()));
        let rpms = tmp.join("release/5.0/stage/RPMS/x86_64");
        let specs = tmp.join("release/5.0/SPECS/linux");
        let _ = fs::remove_dir_all(&tmp);
        crate::specresolve::test_release_config(&tmp.join("release/5.0"), 92);
        fs::create_dir_all(&rpms).unwrap();
        fs::create_dir_all(&specs).unwrap();
        fs::write(
            specs.join("linux.spec"),
            "Version:        6.12.107\nRelease:        4%{?dist}\n",
        )
        .unwrap();
        fs::write(
            specs.join("linux-esx.spec"),
            "Version:        6.12.107\nRelease:        3%{?dist}\n",
        )
        .unwrap();
        let kernel = "linux-6.12.107-4.ph5.x86_64.rpm";
        fs::write(rpms.join(kernel), b"x").unwrap();

        let mk = |compose: bool| {
            let mut sp = BuildSpec::from_args(
                &tmp.join("release").to_string_lossy(),
                "common",
                "5.0",
                "/out",
                "minimal-iso",
                "equivalent-b",
                Some("6.12.107-4.ph5".to_string()),
            )
            .unwrap();
            sp.subrelease = Subrelease::Mainline;
            sp.compose_only = compose;
            sp
        };

        // no canister in the stage: nothing to date the kernels against
        let sp = mk(true);
        let e = {
            let mut c = Ctx {
                spec: &sp,
                dry: false,
                log: &mut |_: &str| {},
            };
            assert_phase_b_kernels(&mut c, &tmp.join("release/5.0/stage")).unwrap_err()
        };
        assert!(e.contains("no linux-fips-canister"), "{e}");
        // and it must NOT have deleted anything on the way to refusing
        assert!(rpms.join(kernel).exists(), "a refusal must not purge");

        // without the flag the same stage is purged, as before
        let sp = mk(false);
        {
            let mut c = Ctx {
                spec: &sp,
                dry: false,
                log: &mut |_: &str| {},
            };
            purge_phase_a_kernels(&mut c, &tmp.join("release/5.0/stage"));
        }
        assert!(!rpms.join(kernel).exists(), "the default path still purges");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// A kernel that does not POSTDATE the canister is phase-A output.
    ///
    /// Phase A builds the canister as a subpackage of the kernel, so the two
    /// share a BUILDTIME; a phase-B kernel is a separate, later build. Equal
    /// is therefore NOT good enough - it is the phase-A signature.
    #[test]
    fn only_a_kernel_built_after_the_canister_can_have_linked_it() {
        // canister 18:56, kernels 21:18, measured on the real artifacts
        let canister = 1788454565u64;
        for (kernel, want_ok) in [
            (1788463106u64, true), // linux, 2h22m later
            (1788463117u64, true), // linux-esx
            (canister, false),     // same rpmbuild = phase A
            (canister - 1, false), // predates the canister entirely
        ] {
            assert_eq!(
                kernel > canister,
                want_ok,
                "kernel {kernel} vs canister {canister}"
            );
        }
    }

    /// "2.10" < "2.9" as a string, and > as a version. That is the whole point.
    #[test]
    fn vercmp_follows_rpm_not_ascii() {
        use std::cmp::Ordering::*;
        for (a, b, want) in [
            ("2.9", "2.8", Greater), // the case that shipped a wrong installer
            ("2.8", "2.9", Less),
            ("2.8", "2.8", Equal),
            ("2.10", "2.9", Greater), // ascii would say Less
            ("6.12.107", "6.12.103", Greater),
            ("6.12.107", "6.12", Greater), // longer is newer
            ("1.2", "1.beta", Greater),    // numeric outranks alpha
            ("1.0.8", "1.0.8", Equal),
            ("2.30.18", "2.25.7", Greater),
            ("013", "13", Equal), // leading zeros are insignificant
        ] {
            assert_eq!(vercmp(a, b), want, "{a} vs {b}");
        }
    }

    /// A leftover 2.9-4 beside a patched 2.8-7 is what actually reached an ISO.
    ///
    /// The purge compared releases only WITHIN an equal version, so a higher
    /// version was invisible to it - and tdnf picks the highest version it can
    /// see. This is the scar the file has warned about twice ("a 2.9-3
    /// installer reached an ISO built for 2.8") recurring as 2.9-4, because
    /// the guard only ever covered half the comparison.
    #[test]
    fn a_higher_version_shadows_and_must_be_purged() {
        let tmp = crate::safepath::test_base().join(format!("shk-poi-{}", std::process::id()));
        let rpms = tmp.join("release/5.0/stage/RPMS/x86_64");
        let specs = tmp.join("release/5.0/SPECS/photon-os-installer");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&rpms).unwrap();
        fs::create_dir_all(&specs).unwrap();
        fs::write(
            specs.join("photon-os-installer.spec"),
            "Name:           photon-os-installer\nVersion:       2.8\nRelease:       7%{?dist}\n",
        )
        .unwrap();

        let doomed = [
            "photon-os-installer-2.9-4.ph5.x86_64.rpm", // higher VERSION
            "photon-os-installer-2.8-9.ph5.x86_64.rpm", // higher release
            "photon-os-installer-2.10-1.ph5.x86_64.rpm", // higher, and ascii-lower
        ];
        let spared = [
            "photon-os-installer-2.8-7.ph5.x86_64.rpm", // the one being built
            "photon-os-installer-2.8-6.ph5.x86_64.rpm", // older loses to it anyway
            "photon-os-installer-2.7-9.ph5.x86_64.rpm", // older version
        ];
        for f in doomed.iter().chain(spared.iter()) {
            fs::write(rpms.join(f), b"x").unwrap();
        }

        let mut sp = BuildSpec::from_args(
            &tmp.join("release").to_string_lossy(),
            "common",
            "5.0",
            "/out",
            "minimal-iso",
            "prebuilt",
            None,
        )
        .unwrap();
        sp.subrelease = Subrelease::Mainline;
        {
            let mut c = Ctx {
                spec: &sp,
                dry: false,
                log: &mut |_: &str| {},
            };
            purge_shadowing_rpms(&mut c, &tmp.join("release/5.0/stage"));
        }
        for f in doomed {
            assert!(
                !rpms.join(f).exists(),
                "{f} shadows the patched 2.8-7 and must go"
            );
        }
        for f in spared {
            assert!(rpms.join(f).exists(), "{f} must survive");
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// The common checkout sits on a branch that already carries one of the two
    /// changes in the common patch. The patch must still land whole, and the
    /// checkout's index must not change.
    #[test]
    fn a_common_patch_partly_on_the_branch_applies_from_its_base() {
        let tmp = crate::safepath::test_base().join(format!("shk-commonbase-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let repo = tmp.join("common");
        fs::create_dir_all(&repo).unwrap();
        let g = |args: &[&str]| {
            let o = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                o.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            String::from_utf8_lossy(&o.stdout).into_owned()
        };
        g(&["init", "-q"]);
        fs::write(repo.join("a.txt"), "1\n").unwrap();
        fs::write(repo.join("b.txt"), "1\n").unwrap();
        g(&["add", "-A"]);
        g(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "base",
        ]);
        g(&["update-ref", "refs/remotes/origin/common", "HEAD"]);
        fs::write(repo.join("a.txt"), "2\n").unwrap();
        g(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-am",
            "part of the patch",
        ]);
        let patch = tmp.join("common-fixes.patch");
        fs::write(
            &patch,
            "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-1\n+2\n--- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-1\n+2\n",
        )
        .unwrap();
        let sp = BuildSpec::from_args(
            &tmp.to_string_lossy(),
            "common",
            "5.0",
            "/out",
            "minimal-iso",
            "equivalent-b",
            Some("6.12.109-4.ph5".to_string()),
        )
        .unwrap();
        {
            let mut c = Ctx {
                spec: &sp,
                dry: false,
                log: &mut |_: &str| {},
            };
            tree_patch(&mut c, Tree::Common, &patch).unwrap();
        }
        assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "2\n");
        assert_eq!(fs::read_to_string(repo.join("b.txt")).unwrap(), "2\n");
        assert!(
            g(&["diff", "--cached", "--name-only"]).trim().is_empty(),
            "index must be untouched"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    /// An included file is part of every spec in its directory, and a patch in
    /// a subdirectory belongs to the specs above it.
    #[test]
    fn patched_specs_counts_an_included_file_for_its_specs() {
        let tmp = crate::safepath::test_base().join(format!("shk-incspec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let specs = tmp.join("release/5.0/SPECS/linux");
        crate::specresolve::test_release_config(&tmp.join("release/5.0"), 92);
        fs::create_dir_all(specs.join("6.1/CVE")).unwrap();
        for f in [
            "linux.spec",
            "linux-esx.spec",
            "linux-6.12.inc",
            "6.1/CVE/fix.patch",
        ] {
            fs::write(specs.join(f), "x\n").unwrap();
        }
        let patch = tmp.join("v.patch");
        fs::write(
            &patch,
            "--- a/SPECS/linux/linux-6.12.inc\n+++ b/SPECS/linux/linux-6.12.inc\n@@ -1 +1 @@\n-x\n+y\n\
--- a/SPECS/linux/6.1/CVE/fix.patch\n+++ b/SPECS/linux/6.1/CVE/fix.patch\n@@ -1 +1 @@\n-x\n+y\n",
        )
        .unwrap();
        let mut sp = BuildSpec::from_args(
            &tmp.join("release").to_string_lossy(),
            "common",
            "5.0",
            "/out",
            "minimal-iso",
            "equivalent-b",
            Some("6.12.107-4.ph5".to_string()),
        )
        .unwrap();
        sp.injections = vec![Injection::TreePatch {
            tree: Tree::Release,
            patch: patch.clone(),
        }];
        let got = {
            let mut c = Ctx {
                spec: &sp,
                dry: false,
                log: &mut |_: &str| {},
            };
            patched_specs(&mut c)
        };
        assert!(
            got.iter().any(|p| p == "SPECS/linux/linux-esx.spec"),
            "{got:?}"
        );
        assert_eq!(
            got.iter()
                .filter(|p| p.as_str() == "SPECS/linux/linux-esx.spec")
                .count(),
            1,
            "{got:?}"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    /// The shadowing list was three literal names; linux-esx was not among them.
    ///
    /// It is bumped 2 -> 3 by the same embedded patch that bumps linux 3 -> 4,
    /// and it is the kernel the ISO boots. Asserted against the REAL compiled-in
    /// patch, so the day that patch stops touching linux-esx this test says so.
    #[test]
    fn patched_specs_finds_linux_esx_in_the_real_embedded_patch() {
        // a tree laid out as the embedded patch expects, not this host's
        let tmp = crate::safepath::test_base().join(format!("shk-embspec-{}", std::process::id()));
        let kdir_of_patch = Embedded::CanisterEquivalent
            .patch()
            .lines()
            .find_map(|l| l.strip_prefix("+++ b/"))
            .and_then(|p| p.rsplit_once('/'))
            .map(|(d, _)| d.to_string())
            .unwrap();
        let k = tmp.join("5.0").join(&kdir_of_patch);
        fs::create_dir_all(&k).unwrap();
        for f in ["linux.spec", "linux-esx.spec", "linux-6.12.inc", "linux-esx-6.12.inc"] {
            fs::write(k.join(f), "Name: x\n").unwrap();
        }
        crate::specresolve::test_release_config(&tmp.join("5.0"), 92);
        let mut sp = BuildSpec::from_args(
            &tmp.to_string_lossy(),
            "common",
            "5.0",
            "/out",
            "minimal-iso",
            "equivalent-b",
            Some("6.12.107-4.ph5".to_string()),
        )
        .unwrap();
        sp.subrelease = Subrelease::Mainline;
        sp.injections = vec![Injection::Embed(Embedded::CanisterEquivalent)];
        let got = {
            let mut c = Ctx {
                spec: &sp,
                dry: true,
                log: &mut |_: &str| {},
            };
            patched_specs(&mut c)
        };
        // the kernel directory the embedded patch targets, read from it
        let kdir = Embedded::CanisterEquivalent
            .patch()
            .lines()
            .find_map(|l| l.strip_prefix("+++ b/"))
            .and_then(|p| p.rsplit_once('/'))
            .map(|(d, _)| d.to_string())
            .unwrap();
        assert!(
            got.iter().any(|p| *p == format!("{kdir}/linux-esx.spec")),
            "the embedded patch bumps linux-esx and the purge must know: {got:?}"
        );
        assert!(got.iter().any(|p| *p == format!("{kdir}/linux.spec")), "{got:?}");
        // the historical three survive as a floor
        for p in [
            "SPECS/photon-os-installer/photon-os-installer.spec",
            "SPECS/stig-hardening/stig-hardening.spec",
        ] {
            assert!(
                got.iter().any(|x| x == p),
                "{p} must remain a floor: {got:?}"
            );
        }
    }

    /// A common-tree patch is not a release-tree spec.
    #[test]
    fn patched_specs_ignores_the_common_tree_and_non_specs() {
        let tmp = crate::safepath::test_base().join(format!("shk-ps-{}.patch", std::process::id()));
        fs::write(
            &tmp,
            "--- a/support/package-builder/ToolChainUtils.py\n\
+++ b/support/package-builder/ToolChainUtils.py\n\
--- a/SPECS/foo/foo.spec\n+++ b/SPECS/foo/foo.spec\n\
--- a/README.md\n+++ b/README.md\n",
        )
        .unwrap();
        let mut sp = BuildSpec::from_args(
            "/root",
            "common",
            "5.0",
            "/out",
            "minimal-iso",
            "prebuilt",
            None,
        )
        .unwrap();
        sp.subrelease = Subrelease::Mainline;
        sp.injections = vec![
            Injection::TreePatch {
                tree: Tree::Release,
                patch: tmp.clone(),
            },
            // a common-tree patch must contribute nothing to a release purge
            Injection::TreePatch {
                tree: Tree::Common,
                patch: tmp.clone(),
            },
        ];
        let got = {
            let mut c = Ctx {
                spec: &sp,
                dry: true,
                log: &mut |_: &str| {},
            };
            patched_specs(&mut c)
        };
        assert!(got.iter().any(|p| p == "SPECS/foo/foo.spec"), "{got:?}");
        assert!(!got.iter().any(|p| p.contains("ToolChainUtils")), "{got:?}");
        assert!(!got.iter().any(|p| p.contains("README")), "{got:?}");
        let _ = fs::remove_file(&tmp);
    }

    /// Sync run 15: the subrelease-91 copy SPECS/91/mariadb (11.8.8-2) made
    /// the purge delete mariadb 11.8.9-2, the build at 92's own package, and
    /// mariadb was built a second time in the same gate.
    #[test]
    fn a_spec_this_subrelease_does_not_build_shadows_nothing() {
        let tmp = crate::safepath::test_base().join(format!("shk-shadow-sr-{}", std::process::id()));
        let rpms = tmp.join("release/5.0/stage/RPMS/x86_64");
        let _ = fs::remove_dir_all(&tmp);
        crate::specresolve::test_release_config(&tmp.join("release/5.0"), 92);
        fs::create_dir_all(&rpms).unwrap();
        for (dir, cond, ver, rel) in [
            ("SPECS/mariadb", ">= 92", "11.8.9", "2"),
            ("SPECS/91/mariadb", "== 91", "11.8.8", "2"),
        ] {
            let d = tmp.join("release/5.0").join(dir);
            fs::create_dir_all(&d).unwrap();
            fs::write(
                d.join("mariadb.spec"),
                format!("%global build_if %{{photon_subrelease}} {cond}\nName:           mariadb\nVersion:        {ver}\nRelease:        {rel}%{{?dist}}\n%package server\n"),
            )
            .unwrap();
        }
        let spared = ["mariadb-11.8.9-2.ph5.x86_64.rpm", "mariadb-server-11.8.9-2.ph5.x86_64.rpm"];
        // a real shadow of the spec 92 builds still goes
        let doomed = ["mariadb-11.8.9-3.ph5.x86_64.rpm", "mariadb-server-11.9.0-1.ph5.x86_64.rpm"];
        for f in doomed.iter().chain(spared.iter()) {
            fs::write(rpms.join(f), b"x").unwrap();
        }
        // the variant patch touches both copies, as #57 does
        let patch = tmp.join("variant.patch");
        fs::write(&patch, "+++ b/SPECS/mariadb/mariadb.spec\n+++ b/SPECS/91/mariadb/mariadb.spec\n").unwrap();
        let mut sp = BuildSpec::from_args(&tmp.join("release").to_string_lossy(), "common", "5.0", "/out", "minimal-iso", "prebuilt", None).unwrap();
        sp.subrelease = Subrelease::Mainline;
        sp.injections.push(Injection::TreePatch { tree: Tree::Release, patch });
        {
            let mut c = Ctx { spec: &sp, dry: false, log: &mut |_: &str| {} };
            purge_shadowing_rpms(&mut c, &tmp.join("release/5.0/stage"));
        }
        for f in spared {
            assert!(rpms.join(f).exists(), "{f} is what 92 builds and must survive");
        }
        for f in doomed {
            assert!(!rpms.join(f).exists(), "{f} shadows the spec 92 builds and must go");
        }
        assert!(builds_at("%global build_if %{photon_subrelease} == 91\n", None), "an unknown subrelease decides nothing");
        assert!(builds_at("%global build_if %{with_x}\n", Some(92)), "an unreadable condition decides nothing");
        assert!(!builds_at("%global build_if %{photon_subrelease} <= 90\n", Some(92)));
        let _ = fs::remove_dir_all(&tmp);
    }

    /// Gate 57: at subrelease 93 two linux specs build - SPECS/92/linux
    /// (6.12.123-6, patched, build_if >= 91) and SPECS/93/linux (7.3.9-1,
    /// build_if >= 93) - and both kernels are on the ISO. The purge took
    /// 7.3.9-1 for a stale copy shadowing the patched 6.12 kernel, deleted it
    /// and rebuilt it for an hour in every ISO build. The other copy's exact
    /// output is kept; anything above it, or a 7.3 at a subrelease where
    /// SPECS/93/linux does not build, is still purged.
    #[test]
    fn what_another_active_copy_of_the_spec_builds_is_kept() {
        for sub in [93u32, 92] {
            let tmp = crate::safepath::test_base().join(format!("shk-shadow-two-{sub}-{}", std::process::id()));
            let tree = tmp.join("release/5.0");
            let rpms = tree.join("stage/RPMS/x86_64");
            let _ = fs::remove_dir_all(&tmp);
            crate::specresolve::test_release_config(&tree, sub);
            fs::create_dir_all(&rpms).unwrap();
            for (dir, cond, ver, rel) in [("SPECS/92/linux", ">= 91", "6.12.123", "6"), ("SPECS/93/linux", ">= 93", "7.3.9", "1")] {
                let d = tree.join(dir);
                fs::create_dir_all(&d).unwrap();
                fs::write(
                    d.join("linux.spec"),
                    format!(
                        "%global build_if %{{photon_subrelease}} {cond}\nName:           linux\nVersion:        {ver}\nRelease:        {rel}%{{?dist}}\n%package devel\n%package tools\n"
                    ),
                )
                .unwrap();
            }
            let current = ["linux-7.3.9-1.ph5.x86_64.rpm", "linux-devel-7.3.9-1.ph5.x86_64.rpm", "linux-tools-7.3.9-1.ph5.x86_64.rpm"];
            let doomed = [
                "linux-7.3.9-2.ph5.x86_64.rpm",       // above what SPECS/93 builds
                "linux-devel-7.4.1-1.ph5.x86_64.rpm", // a version no copy builds
                "linux-6.12.123-7.ph5.x86_64.rpm",    // above the patched spec
            ];
            let spared = ["linux-6.12.123-6.ph5.x86_64.rpm"];
            for f in current.iter().chain(doomed.iter()).chain(spared.iter()) {
                fs::write(rpms.join(f), b"x").unwrap();
            }
            // the variant patch touches the 6.12 spec only, as #36 does
            let patch = tmp.join("variant.patch");
            fs::write(&patch, "+++ b/SPECS/92/linux/linux.spec\n").unwrap();
            let mut sp = BuildSpec::from_args(&tmp.join("release").to_string_lossy(), "common", "5.0", "/out", "minimal-iso", "prebuilt", None).unwrap();
            sp.subrelease = Subrelease::Mainline;
            sp.injections.push(Injection::TreePatch { tree: Tree::Release, patch });
            let mut said = Vec::new();
            {
                let mut c = Ctx { spec: &sp, dry: false, log: &mut |m: &str| said.push(m.to_string()) };
                purge_shadowing_rpms(&mut c, &tree.join("stage"));
            }
            for f in doomed {
                assert!(!rpms.join(f).exists(), "sr{sub}: {f} shadows and must go");
            }
            for f in spared {
                assert!(rpms.join(f).exists(), "sr{sub}: {f} is the patched build and must survive");
            }
            for f in current {
                if sub == 93 {
                    assert!(rpms.join(f).exists(), "sr93: {f} is what SPECS/93/linux builds and must survive");
                    assert!(
                        said.iter().any(|m| m.contains(&format!("kept {f}: SPECS/93/linux/linux.spec builds")) && m.contains("subrelease 93")),
                        "{said:?}"
                    );
                } else {
                    assert!(!rpms.join(f).exists(), "sr92: SPECS/93/linux does not build here, so {f} shadows the patched kernel");
                }
            }
            let _ = fs::remove_dir_all(&tmp);
        }
    }

    /// The other copy must be readable to keep anything: a Release behind a
    /// macro, an unknown dist or no subrelease decides nothing.
    #[test]
    fn another_copy_keeps_nothing_on_a_guess() {
        let tmp = crate::safepath::test_base().join(format!("shk-othercopy-{}", std::process::id()));
        let tree = tmp.join("5.0");
        let _ = fs::remove_dir_all(&tmp);
        crate::specresolve::test_release_config(&tree, 93);
        let own = Path::new("SPECS/92/linux/linux.spec");
        let d = tree.join("SPECS/93/linux");
        fs::create_dir_all(&d).unwrap();
        fs::create_dir_all(tree.join("SPECS/92/linux")).unwrap();
        fs::write(tree.join(own), "Name: linux\nVersion: 6.12.123\nRelease: 6%{?dist}\n").unwrap();
        let write = |rel: &str| fs::write(d.join("linux.spec"), format!("%global build_if %{{photon_subrelease}} >= 93\nName:           linux\nVersion:        7.3.9\nRelease:        {rel}\n")).unwrap();
        write("1%{?dist}");
        assert_eq!(other_copy_building(&tree, own, Some(93), "linux", "7.3.9", "1.ph5").as_deref(), Some("SPECS/93/linux/linux.spec"));
        assert_eq!(other_copy_building(&tree, own, None, "linux", "7.3.9", "1.ph5"), None, "no subrelease");
        assert_eq!(other_copy_building(&tree, own, Some(93), "linux", "7.3.9", "1.ph6"), None, "another dist");
        assert_eq!(other_copy_building(&tree, own, Some(93), "linux-esx", "7.3.9", "1.ph5"), None, "not its package");
        assert_eq!(other_copy_building(&tree, own, Some(93), "linux", "7.3.9", "2.ph5"), None, "not its release");
        // the patched spec itself is no "other" copy
        assert_eq!(other_copy_building(&tree, own, Some(93), "linux", "6.12.123", "6.ph5"), None);
        write("%{kernel_release}%{?dist}");
        assert_eq!(other_copy_building(&tree, own, Some(93), "linux", "7.3.9", "1.ph5"), None, "a Release behind a macro");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// The old prefix match `{pkg}-{ver}-` never covered a subpackage.
    #[test]
    fn the_shadowing_purge_covers_subpackages() {
        let tmp = crate::safepath::test_base().join(format!("shk-shadow-{}", std::process::id()));
        let rpms = tmp.join("release/5.0/stage/RPMS/x86_64");
        let specs = tmp.join("release/5.0/SPECS/linux");
        let _ = fs::remove_dir_all(&tmp);
        crate::specresolve::test_release_config(&tmp.join("release/5.0"), 92);
        fs::create_dir_all(&rpms).unwrap();
        fs::create_dir_all(&specs).unwrap();
        fs::write(
            specs.join("linux.spec"),
            "Name:           linux\nVersion:        6.12.107\nRelease:        4%{?dist}\n\
%package devel\n%package docs\n",
        )
        .unwrap();

        let doomed = [
            "linux-6.12.107-9.ph5.x86_64.rpm",
            // the subpackage the prefix match could never reach
            "linux-devel-6.12.107-9.ph5.x86_64.rpm",
            "linux-debuginfo-6.12.107-14.ph5.x86_64.rpm",
        ];
        let spared = [
            "linux-6.12.107-4.ph5.x86_64.rpm",           // equal, not higher
            "linux-6.12.107-3.ph5.x86_64.rpm",           // lower
            "linux-6.12.103-9.ph5.x86_64.rpm",           // different Version entirely
            "linux-firmware-20250101-99.ph5.noarch.rpm", // not a declared family
        ];
        for f in doomed.iter().chain(spared.iter()) {
            fs::write(rpms.join(f), b"x").unwrap();
        }

        let mut sp = BuildSpec::from_args(
            &tmp.join("release").to_string_lossy(),
            "common",
            "5.0",
            "/out",
            "minimal-iso",
            "prebuilt",
            None,
        )
        .unwrap();
        sp.subrelease = Subrelease::Mainline;
        {
            let mut c = Ctx {
                spec: &sp,
                dry: false,
                log: &mut |_: &str| {},
            };
            purge_shadowing_rpms(&mut c, &tmp.join("release/5.0/stage"));
        }
        for f in doomed {
            assert!(
                !rpms.join(f).exists(),
                "{f} shadows the patched release and must go"
            );
        }
        for f in spared {
            assert!(rpms.join(f).exists(), "{f} must survive");
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// The families come from the spec text, including the `-n` form.
    #[test]
    fn spec_families_reads_every_declared_subpackage() {
        let tmp = crate::safepath::test_base().join(format!("shk-fam-{}.spec", std::process::id()));
        fs::write(
            &tmp,
            "Name:       rpm\nVersion:    6.1.0\n%package devel\n%package libs\n\
%package -n python3-%{name}\n%package plugin-selinux\n",
        )
        .unwrap();
        let f = spec_families(&tmp).unwrap();
        assert_eq!(f.name, "rpm");
        assert_eq!(f.version, "6.1.0");
        for want in [
            "rpm",
            "rpm-debuginfo",
            "rpm-devel",
            "rpm-libs",
            "python3-rpm",
            "rpm-plugin-selinux",
        ] {
            assert!(
                f.families.iter().any(|x| x == want),
                "missing {want}: {:?}",
                f.families
            );
        }
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn stage_rpms_of_a_nevr_include_dash_n_subpackages_and_nothing_else() {
        let tmp = crate::safepath::test_base().join(format!("shk-nevr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let x = tmp.join("RPMS/x86_64");
        fs::create_dir_all(&x).unwrap();
        for f in [
            "rpm-6.1.0-4.ph5.x86_64.rpm",
            "python3-rpm-6.1.0-4.ph5.x86_64.rpm",
            "rpm-plugin-selinux-6.1.0-4.ph5.x86_64.rpm",
            "rpm-6.1.0-3.ph5.x86_64.rpm",
            "rpm-6.0.0-4.ph5.x86_64.rpm",
            "rpm-sequoia-1.10.0-1.ph5.x86_64.rpm",
            "python3-rpmfluff-0.6-1.ph5.noarch.rpm",
        ] {
            fs::write(x.join(f), b"").unwrap();
        }
        let fams = SpecFamilies {
            name: "rpm".into(),
            version: "6.1.0".into(),
            families: vec!["rpm".into(), "rpm-debuginfo".into(), "python3-rpm".into(), "rpm-plugin-selinux".into()],
        };
        let mut got: Vec<String> = stage_rpms_of(&tmp, &fams, "4").iter().map(|p| basename(p)).collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                "python3-rpm-6.1.0-4.ph5.x86_64.rpm",
                "rpm-6.1.0-4.ph5.x86_64.rpm",
                "rpm-plugin-selinux-6.1.0-4.ph5.x86_64.rpm"
            ]
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_missing_patch_is_reported_as_skipped() {
        let tmp = crate::safepath::test_base().join(format!("shk-miss-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let s = spec_at(&tmp);
        let mut seen = Vec::new();
        {
            let mut c = Ctx {
                spec: &s,
                dry: false,
                log: &mut |l: &str| seen.push(l.to_string()),
            };
            tree_patch(&mut c, Tree::Common, &tmp.join("nope.patch")).unwrap();
        }
        let j = seen.join("\n");
        assert!(j.contains("[skip]") && j.contains("not present"), "{j}");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// The precondition is evaluated against the tree, not against which
    /// release is being built - that is the property that stops the five
    /// scripts' fixup table growing back.
    #[test]
    fn a_fixup_that_is_already_correct_is_skipped() {
        let tmp = crate::safepath::test_base().join(format!("shk-fix-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let spec_dir = tmp.join("5.0/SPECS/python3");
        fs::create_dir_all(&spec_dir).unwrap();
        fs::write(
            spec_dir.join("python3.spec"),
            "%make_build PROFILE_TASK=\"already\"\n",
        )
        .unwrap();
        let s = spec_at(&tmp);
        let mut seen = Vec::new();
        {
            let mut c = Ctx {
                spec: &s,
                dry: false,
                log: &mut |l: &str| seen.push(l.to_string()),
            };
            spec_fixup(&mut c, Fixup::Python3PgoTestGenerators).unwrap();
        }
        assert!(seen.join("").contains("already correct"), "{seen:?}");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_fixup_whose_file_is_absent_is_skipped_not_failed() {
        let tmp = crate::safepath::test_base().join(format!("shk-abs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let s = spec_at(&tmp);
        let mut seen = Vec::new();
        {
            let mut c = Ctx {
                spec: &s,
                dry: false,
                log: &mut |l: &str| seen.push(l.to_string()),
            };
            spec_fixup(&mut c, Fixup::SssdSerialMakeInstall).unwrap();
        }
        assert!(seen.join("").contains("not in this tree"), "{seen:?}");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// Subrelease 90 builds SPECS/90/python3 and SPECS/90/openjdk: a fixup
    /// that looked only at SPECS/<pkg> left openjdk21 0.0.1 failing configure
    /// with "Incorrect wsl1 installation" in all 10 attempts (gate 57).
    #[test]
    fn a_fixup_reaches_every_subrelease_copy() {
        let tmp = crate::safepath::test_base().join(format!("shk-fixsub-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        for d in ["5.0/SPECS/python3", "5.0/SPECS/90/python3", "5.0/SPECS/openjdk", "5.0/SPECS/90/openjdk"] {
            fs::create_dir_all(tmp.join(d)).unwrap();
        }
        fs::write(tmp.join("5.0/SPECS/python3/python3.spec"), "%make_build\n").unwrap();
        fs::write(tmp.join("5.0/SPECS/90/python3/python3.spec"), "%make_build\n").unwrap();
        let jdk = "sh ./configure \\\n    --disable-warnings-as-errors\n";
        fs::write(tmp.join("5.0/SPECS/openjdk/openjdk21.spec"), jdk).unwrap();
        fs::write(tmp.join("5.0/SPECS/90/openjdk/openjdk21.spec"), jdk).unwrap();
        let s = spec_at(&tmp);
        let mut seen = Vec::new();
        {
            let mut c = Ctx { spec: &s, dry: false, log: &mut |l: &str| seen.push(l.to_string()) };
            spec_fixup(&mut c, Fixup::Python3PgoTestGenerators).unwrap();
            openjdk_build_flag(&mut c, "x86_64", Some(90)).unwrap();
        }
        for f in ["SPECS/python3/python3.spec", "SPECS/90/python3/python3.spec"] {
            assert!(fs::read_to_string(tmp.join("5.0").join(f)).unwrap().contains("PROFILE_TASK"), "{f}: {seen:?}");
        }
        for f in ["SPECS/openjdk/openjdk21.spec", "SPECS/90/openjdk/openjdk21.spec"] {
            let t = fs::read_to_string(tmp.join("5.0").join(f)).unwrap();
            assert!(t.ends_with("--disable-warnings-as-errors \\\n    --build=x86_64-unknown-linux-gnu\n"), "{f}: {t}");
        }
        // a second pass changes nothing and says so
        seen.clear();
        {
            let mut c = Ctx { spec: &s, dry: false, log: &mut |l: &str| seen.push(l.to_string()) };
            spec_fixup(&mut c, Fixup::Python3PgoTestGenerators).unwrap();
            openjdk_build_flag(&mut c, "x86_64", Some(90)).unwrap();
        }
        assert_eq!(seen.iter().filter(|l| l.contains("already correct")).count(), 2, "{seen:?}");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// An openjdk spec that runs configure without the anchor line would fail
    /// hours later exactly as before: refused up front, naming the spec.
    #[test]
    fn an_openjdk_spec_without_the_anchor_is_refused() {
        let tmp = crate::safepath::test_base().join(format!("shk-jdkanchor-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("5.0/SPECS/90/openjdk")).unwrap();
        fs::write(tmp.join("5.0/SPECS/90/openjdk/openjdk21.spec"), "sh ./configure \\\n    --with-x\n").unwrap();
        let s = spec_at(&tmp);
        let mut c = Ctx { spec: &s, dry: false, log: &mut |_: &str| {} };
        let e = openjdk_build_flag(&mut c, "x86_64", Some(90)).unwrap_err();
        assert!(e.contains("SPECS/90/openjdk/openjdk21.spec"), "{e}");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// A spec inactive at the build's subrelease is only reported when it
    /// lacks the anchor; a wrong `--build=` triplet is replaced, not kept.
    #[test]
    fn openjdk_specs_are_judged_at_the_build_subrelease_and_wrong_triplets_corrected() {
        let tmp = crate::safepath::test_base().join(format!("shk-jdksub-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        for d in ["5.0/SPECS/openjdk", "5.0/SPECS/90/openjdk"] {
            fs::create_dir_all(tmp.join(d)).unwrap();
        }
        // inactive at 92, no anchor: warned, the build goes on
        fs::write(tmp.join("5.0/SPECS/90/openjdk/openjdk21.spec"), "%global build_if %{photon_subrelease} <= 90\nsh ./configure \\\n    --with-x\n").unwrap();
        // active, carrying another arch's triplet: corrected
        fs::write(
            tmp.join("5.0/SPECS/openjdk/openjdk21.spec"),
            "%global build_if %{photon_subrelease} >= 91\nsh ./configure \\\n    --disable-warnings-as-errors \\\n    --build=aarch64-unknown-linux-gnu\n",
        )
        .unwrap();
        let s = spec_at(&tmp);
        let mut seen = Vec::new();
        {
            let mut c = Ctx { spec: &s, dry: false, log: &mut |l: &str| seen.push(l.to_string()) };
            openjdk_build_flag(&mut c, "x86_64", Some(92)).unwrap();
        }
        assert!(seen.iter().any(|l| l.contains("warning: SPECS/90/openjdk/openjdk21.spec")), "{seen:?}");
        let t = fs::read_to_string(tmp.join("5.0/SPECS/openjdk/openjdk21.spec")).unwrap();
        assert!(t.contains("--build=x86_64-unknown-linux-gnu\n") && !t.contains("aarch64"), "{t}");
        // at 90 the same anchorless spec builds: refused
        let mut c = Ctx { spec: &s, dry: false, log: &mut |_: &str| {} };
        assert!(openjdk_build_flag(&mut c, "x86_64", Some(90)).unwrap_err().contains("SPECS/90/openjdk/openjdk21.spec"));
        // the target arch is the argument, not the binary's
        fs::write(tmp.join("5.0/SPECS/90/openjdk/openjdk21.spec"), "sh ./configure \\\n    --disable-warnings-as-errors\n").unwrap();
        let mut c = Ctx { spec: &s, dry: false, log: &mut |_: &str| {} };
        openjdk_build_flag(&mut c, "aarch64", Some(90)).unwrap();
        assert!(fs::read_to_string(tmp.join("5.0/SPECS/90/openjdk/openjdk21.spec")).unwrap().contains("--build=aarch64-unknown-linux-gnu\n"));
        let _ = fs::remove_dir_all(&tmp);
    }

    /// pinned90/pinned91 were separate scripts for this one edit.
    #[test]
    fn pinning_the_subrelease_rewrites_only_that_key() {
        let tmp = crate::safepath::test_base().join(format!("shk-pin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("5.0")).unwrap();
        fs::write(
            tmp.join("5.0/build-config.json"),
            "{\n  \"photon-build-param\": {\n    \"photon-subrelease\": \"92\",\n    \"keep\": \"me\"\n  }\n}\n",
        )
        .unwrap();
        let s = spec_at(&tmp);
        {
            let mut c = Ctx {
                spec: &s,
                dry: false,
                log: &mut |_: &str| {},
            };
            pin_subrelease(&mut c, 91).unwrap();
        }
        let got = fs::read_to_string(tmp.join("5.0/build-config.json")).unwrap();
        assert!(got.contains("\"photon-subrelease\": \"91\""), "{got}");
        assert!(
            got.contains("\"keep\": \"me\""),
            "the rest of the config must survive: {got}"
        );
        let _ = fs::remove_dir_all(&tmp);
    }
    // ---- package-builder-inputs-at-info ----

    const REAL_PACKAGE_BUILDER: &str = include_str!("../tests/fixtures/photon-common/PackageBuilder.py");

    fn run_inputs_fixup(base: &Path) -> Vec<String> {
        let s = spec_at(base);
        let mut seen = Vec::new();
        {
            let mut c = Ctx {
                spec: &s,
                dry: false,
                log: &mut |l: &str| seen.push(l.to_string()),
            };
            spec_fixup(&mut c, Fixup::PackageBuilderInputsAtInfo).unwrap();
        }
        seen
    }

    /// On a copy of the real PackageBuilder.py (vmware/photon common
    /// 229c1fb38b): exactly one line is added, right after the listing, at
    /// its indent, and the file still parses as Python; a second run skips.
    #[test]
    fn the_inputs_fixup_adds_one_info_record_to_the_real_package_builder() {
        let tmp = crate::safepath::test_base().join(format!("shk-inputs-fixup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let f = tmp.join("common").join(INPUTS_RECORD_FILE);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, REAL_PACKAGE_BUILDER).unwrap();
        assert!(inputs_record_off(&tmp.join("common")).is_some(), "unfixed: the store is off");
        let seen = run_inputs_fixup(&tmp);
        assert!(seen.iter().any(|l| l.contains("fixed support/package-builder/PackageBuilder.py")), "{seen:?}");
        let after = fs::read_to_string(&f).unwrap();
        let (a, b): (Vec<&str>, Vec<&str>) = (REAL_PACKAGE_BUILDER.lines().collect(), after.lines().collect());
        assert_eq!(b.len(), a.len() + 1);
        let at = a.iter().position(|l| l.trim() == "inputRPMS = tdnf.processInstalled(response)").unwrap();
        assert_eq!(&b[..=at], &a[..=at]);
        assert_eq!(&b[at + 2..], &a[at + 1..]);
        assert_eq!(b[at + 1], "                self.logger.info(response)  # sharukhan: package-builder-inputs-at-info");
        let o = Command::new("python3")
            .args(["-c", "import ast,sys; ast.parse(open(sys.argv[1]).read())"])
            .arg(&f)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(inputs_record_off(&tmp.join("common")), None, "fixed: the store may run");
        // idempotent
        let seen = run_inputs_fixup(&tmp);
        assert!(seen.iter().any(|l| l.contains("[skip] package-builder-inputs-at-info: already at info")), "{seen:?}");
        assert_eq!(fs::read_to_string(&f).unwrap(), after);
        let _ = fs::remove_dir_all(&tmp);
    }

    /// Code that is not the expected listing is left alone, said, and the
    /// store is off for the build.
    #[test]
    fn an_inputs_fixup_without_its_pattern_turns_the_store_off() {
        let tmp = crate::safepath::test_base().join(format!("shk-inputs-nf-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let f = tmp.join("common").join(INPUTS_RECORD_FILE);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        let changed = REAL_PACKAGE_BUILDER.replace("errMsg=\"Listing final build inputs\",", "errMsg=\"Listing inputs\",");
        let twice = format!("{REAL_PACKAGE_BUILDER}\n{REAL_PACKAGE_BUILDER}");
        for text in [changed.as_str(), twice.as_str(), "print('no builder')\n"] {
            fs::write(&f, text).unwrap();
            let seen = run_inputs_fixup(&tmp);
            assert!(seen.iter().any(|l| l.contains("[skip] package-builder-inputs-at-info: pattern not found")), "{seen:?}");
            assert_eq!(fs::read_to_string(&f).unwrap(), text, "untouched");
            let why = inputs_record_off(&tmp.join("common")).expect("store off");
            assert!(why.contains("does not log its final build inputs at info"), "{why}");
        }
        fs::remove_file(&f).unwrap();
        let seen = run_inputs_fixup(&tmp);
        assert!(seen.iter().any(|l| l.contains("not in this tree")), "{seen:?}");
        assert!(inputs_record_off(&tmp.join("common")).is_some());
        let _ = fs::remove_dir_all(&tmp);
    }

    /// merge_dicts over a common config without photon-build-param: the
    /// release's dict is merged into {}, and its copy-to-sandbox files are
    /// hashed.
    #[test]
    fn a_release_only_copy_to_sandbox_is_keyed() {
        assert_eq!(merged_params(&serde_json::Value::Null, &serde_json::json!({"a": 1})), serde_json::json!({"a": 1}));
        assert_eq!(merged_params(&serde_json::json!([1]), &serde_json::json!({"a": {"b": 1}})), serde_json::json!({"a": {"b": 1}}));
        assert_eq!(merged_params(&serde_json::json!({"a": 1}), &serde_json::Value::Null), serde_json::json!({"a": 1}));
        let t = crate::safepath::test_base().join(format!("shk-pkgstore-relcopy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        let common = t.join("common");
        let rel = t.join("5.0");
        fs::create_dir_all(common.join("support/package-builder")).unwrap();
        fs::create_dir_all(common.join("common/data")).unwrap();
        fs::create_dir_all(common.join("tools")).unwrap();
        fs::create_dir_all(&rel).unwrap();
        fs::write(common.join("support/package-builder/constants.py"), "x").unwrap();
        for (d, n) in [(&common, "build.py"), (&common, "Makefile"), (&rel, "Makefile")] {
            fs::write(d.join(n), "x\n").unwrap();
        }
        fs::write(common.join("common/data/builder-pkg-preq.json"), "{}").unwrap();
        fs::write(common.join("common/data/kernel-deps.json"), "{}").unwrap();
        fs::write(common.join("tools/helper.sh"), "1").unwrap();
        let com_cfg = serde_json::json!({"photon-path": "/x"});
        let rel_cfg = serde_json::json!({"photon-build-param": {"copy-to-sandbox": {"h": {"src": "tools/helper.sh", "dest": "/root/h"}}}});
        let merged = merged_params(&com_cfg["photon-build-param"], &rel_cfg["photon-build-param"]);
        assert_eq!(merged["copy-to-sandbox"]["h"]["src"], "tools/helper.sh");
        let a = builder_code_hash(&common, &rel, &merged).unwrap();
        fs::write(common.join("tools/helper.sh"), "2").unwrap();
        assert_ne!(builder_code_hash(&common, &rel, &merged).unwrap(), a, "the release's copied file is hashed");
        let _ = fs::remove_dir_all(&t);
    }

    fn git_tree_with_real_package_builder(tag: &str) -> PathBuf {
        let t = crate::safepath::test_base().join(format!("shk-inputs-git-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        let f = t.join(INPUTS_RECORD_FILE);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, REAL_PACKAGE_BUILDER).unwrap();
        let g = |args: &[&str]| {
            let o = Command::new("git").arg("-C").arg(&t).args(args).output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        };
        g(&["init", "-q"]);
        g(&["add", "."]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "c"]);
        t
    }

    /// PackageBuilder.py counts as the harness's own edit only when the
    /// fixup is its one difference from HEAD; any other edit is foreign.
    #[test]
    fn only_the_inputs_fixup_is_the_harness_edit_of_package_builder() {
        let t = git_tree_with_real_package_builder("only");
        let f = t.join(INPUTS_RECORD_FILE);
        assert!(!inputs_fixup_only(&t), "unchanged: nothing to explain by the fixup");
        let InputsRecord::Fixable(fixed) = inputs_record(REAL_PACKAGE_BUILDER) else { panic!() };
        fs::write(&f, &fixed).unwrap();
        assert!(inputs_fixup_only(&t));
        assert_eq!(undo_inputs_fixup(&fixed).as_deref(), Some(REAL_PACKAGE_BUILDER));
        // the fixup plus another edit
        fs::write(&f, format!("{fixed}# another edit\n")).unwrap();
        assert!(!inputs_fixup_only(&t));
        // the record line moved elsewhere
        let moved = REAL_PACKAGE_BUILDER.replacen("import os\n", &format!("import os\n{INPUTS_RECORD_LINE}\n"), 1);
        fs::write(&f, &moved).unwrap();
        assert!(!inputs_fixup_only(&t));
        let _ = fs::remove_dir_all(&t);
    }

    /// The key's builder code hash is taken of the tree the build runs: the
    /// fixup is an injection, every injection precedes the make stage (where
    /// the store opens), and the hash after it is that of the fixed file.
    #[test]
    fn the_store_key_is_computed_over_the_fixed_up_package_builder() {
        let tmp = crate::safepath::test_base().join(format!("shk-inputs-key-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let common = tmp.join("common");
        let rel = tmp.join("5.0");
        let f = common.join(INPUTS_RECORD_FILE);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::create_dir_all(common.join("common/data")).unwrap();
        fs::create_dir_all(&rel).unwrap();
        for (d, n) in [(&common, "build.py"), (&common, "Makefile"), (&common, "build-config.json"), (&rel, "Makefile"), (&rel, "build-config.json")] {
            fs::write(d.join(n), "x\n").unwrap();
        }
        fs::write(common.join("common/data/builder-pkg-preq.json"), "{}").unwrap();
        fs::write(common.join("common/data/kernel-deps.json"), "{}").unwrap();
        fs::write(&f, REAL_PACKAGE_BUILDER).unwrap();
        let p = serde_json::json!({});
        let before = builder_code_hash(&common, &rel, &p).unwrap();
        run_inputs_fixup(&tmp);
        let after = builder_code_hash(&common, &rel, &p).unwrap();
        assert_ne!(before, after);
        let InputsRecord::Fixable(fixed) = inputs_record(REAL_PACKAGE_BUILDER) else { panic!() };
        fs::write(&f, fixed).unwrap();
        assert_eq!(builder_code_hash(&common, &rel, &p).unwrap(), after, "the hash is of the fixed file");
        // the ordering: the fixup is an injection, and all of them precede the make
        let sp = crate::buildmode::spec_for(&tmp.to_string_lossy(), "common", "5.0", "/out", "minimal-iso", "prebuilt", None, "2.8", &tmp.to_string_lossy(), None, None).unwrap();
        let stages = sp.cascade();
        let make = stages.iter().position(|s| matches!(s, Stage::Make)).unwrap();
        let fix = stages
            .iter()
            .position(|s| matches!(s, Stage::Inject(Injection::SpecFixup(Fixup::PackageBuilderInputsAtInfo))))
            .expect("the fixup is in every cascade");
        assert!(fix < make);
        assert!(stages.iter().enumerate().all(|(i, s)| !matches!(s, Stage::Inject(_)) || i < make));
        let _ = fs::remove_dir_all(&tmp);
    }

}

#[cfg(test)]
mod parity_tests {
    use super::*;

    #[test]
    fn a_sandbox_container_belongs_to_the_stage_it_mounts_and_no_other() {
        let s91 = Path::new("/root/photon-mc/gate/work/sr91-root/5.0/stage");
        let main = Path::new("/root/photon-mc/gate/build-root/5.0/stage");
        let m = "/var/run/docker.sock\n/root/photon-mc/gate/work/sr91-root/5.0/stage\n/root/photon-mc/gate/work/sr91-root/5.0/stage/photonroot/fio-3.33-9.ph5\n/dev/shm\n";
        assert!(sandbox_container_of(m, s91));
        assert!(!sandbox_container_of(m, main));
        assert!(!sandbox_container_of("/var/run/docker.sock\n/dev/shm\n", s91));
        assert!(!sandbox_container_of("/root/photon-mc/gate/work/sr91-root/5.0/stage-other\n", s91), "a sibling path is not under the stage");
    }

    /// Parity against the real tree, not a fixture.
    ///
    /// The fixture test passes even when the KEYS are wrong, because the
    /// fixture is written to match whatever the parser expects. This one reads
    /// the actual SPECS tree, so a parser looking for the wrong key names
    /// returns zero and fails here. That is exactly the bug this replaced:
    /// `file:`/`sha512:` instead of `archive:`/`archive_sha512sum:`.
    ///
    /// A live test: it reads a real SPECS tree (SHARUKHAN_LIVE_SPECS), so the
    /// unit suite does not depend on this host. Run with
    /// `cargo test live_ -- --ignored`; without the tree it fails, it does not skip.
    #[test]
    #[ignore = "live: needs SHARUKHAN_LIVE_SPECS=<release tree>/SPECS"]
    fn live_the_parser_agrees_with_the_real_specs_tree() {
        let specs_env = crate::safepath::env_path("SHARUKHAN_LIVE_SPECS").unwrap_or_else(|e| panic!("{e}")).expect("SHARUKHAN_LIVE_SPECS=<release tree>/SPECS").to_string_lossy().into_owned();
        let specs = Path::new(&specs_env);
        assert!(specs.is_dir(), "{} is not a directory", specs.display());
        let mut files = 0;
        let mut archives = 0;
        let mut with_sha = 0;
        for cfg in crate::build::find_files_rec(specs, "config", ".yaml") {
            files += 1;
            for (a, _u, h) in declared_sources(&cfg) {
                assert!(
                    !a.contains(' '),
                    "archive name must be a single token: {a:?}"
                );
                archives += 1;
                if !h.is_empty() {
                    with_sha += 1;
                }
            }
            if files >= 200 {
                break;
            }
        }
        assert!(files > 0, "found no config.yaml at all");
        assert!(
            archives > 0,
            "parsed {files} config.yaml files and found NO archives - the key names are wrong"
        );
        assert!(
            with_sha * 2 > archives,
            "most archives should carry archive_sha512sum; got {with_sha}/{archives}"
        );
        eprintln!("parity: {archives} archives ({with_sha} with sha512) across {files} files");
    }
}

#[cfg(test)]
mod parity_exact {
    use super::*;
    /// Exact per-file agreement with pyyaml, written to a file the reference
    /// implementation can be diffed against. Counts that merely look similar
    /// are not agreement.
    #[test]
    #[ignore = "live: needs SHARUKHAN_LIVE_SPECS=<release tree>/SPECS"]
    fn live_dump_for_reference_diff() {
        // Regenerate with:
        //   SHARUKHAN_LIVE_SPECS=<tree>/SPECS cargo test --release live_dump_for_reference -- --ignored
        //   diff <(sort /tmp/py-sources.txt) <(sort /tmp/rust-sources.txt)
        // Last run: 0 differences over 1968 entries in 1745 files.
        let specs_env = crate::safepath::env_path("SHARUKHAN_LIVE_SPECS").unwrap_or_else(|e| panic!("{e}")).expect("SHARUKHAN_LIVE_SPECS=<release tree>/SPECS").to_string_lossy().into_owned();
        let specs = Path::new(&specs_env);
        assert!(specs.is_dir(), "{} is not a directory", specs.display());
        let mut lines: Vec<String> = Vec::new();
        let mut files: Vec<PathBuf> = crate::build::find_files_rec(specs, "config", ".yaml");
        files.sort();
        for cfg in files.iter() {
            for (a, u, h) in declared_sources(cfg) {
                lines.push(format!("{}|{a}|{u}|{h}", cfg.display()));
            }
        }
        let _ = fs::write("/tmp/rust-sources.txt", lines.join("\n") + "\n");
    }
}

#[cfg(test)]
mod worktree_tests {
    use super::*;

    /// A linked git worktree has `.git` as a FILE. Testing `.git/` with
    /// is_dir() calls it "not a repository", and the cascade then tries to
    /// clone over a populated directory:
    ///   fatal: destination path '...' already exists and is not an empty directory
    /// Found by running the cascade for real against worktrees, not by review.
    #[test]
    fn a_linked_worktree_is_recognised_as_a_repository() {
        let base = Path::new("/root/photon-mc/work/parity/5.0");
        if !base.is_dir() {
            eprintln!("no parity worktree here; skipping");
            return;
        }
        assert!(base.join(".git").exists(), "a worktree has a .git entry");
        assert!(
            !base.join(".git").is_dir(),
            "and in a worktree it is a FILE, not a directory"
        );
        assert!(
            ok(base, "git", &["rev-parse", "--is-inside-work-tree"]),
            "git must still recognise it as a work tree"
        );
    }
}

#[cfg(test)]
mod pkgopts_tests {
    use super::*;

    /// The file is written for EVERY mode, including prebuilt.
    ///
    /// Skipping the write on prebuilt leaves whatever the previous run put
    /// there, so a prebuilt build following an equivalent one silently
    /// inherits `canister_equivalent 1` and links a canister nobody asked for.
    /// An empty macro list is the instruction "no canister macros", and it has
    /// to be written to mean anything.
    #[test]
    fn prebuilt_writes_an_empty_macro_list_rather_than_skipping() {
        let tmp = crate::safepath::test_base().join(format!("shk-opts-{}", std::process::id()));
        let dir = tmp.join("common/common/data");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&dir).unwrap();
        let out = dir.join("mc_pkg_build_options.json");
        fs::write(&out, "{\"stale\": \"canister_equivalent 1\"}").unwrap();
        // A fresh common clone names Photon's own options file.
        let bc = tmp.join("common/build-config.json");
        fs::write(&bc, "{\"photon-build-param\": {\"pkg-build-options\": \"pkg_build_options.json\", \"photon-subrelease\": \"92\"}}").unwrap();

        let mut s = BuildSpec::from_args(
            &tmp.to_string_lossy(),
            "common",
            "5.0",
            "/out",
            "minimal-iso",
            "prebuilt",
            None,
        )
        .unwrap();
        s.subrelease = Subrelease::Mainline;
        {
            let mut c = Ctx {
                spec: &s,
                dry: false,
                log: &mut |_: &str| {},
            };
            pkg_build_options(&mut c, CanisterMode::Prebuilt, None).unwrap();
        }
        let got = fs::read_to_string(&out).unwrap();
        assert!(
            !got.contains("stale"),
            "the stale file must be overwritten: {got}"
        );
        assert!(got.contains("\"linux\""), "{got}");
        assert!(got.contains("\"linux-esx\""), "{got}");
        assert!(
            !got.contains("canister_equivalent"),
            "prebuilt must carry no macros: {got}"
        );
        // ...and build.py is pointed at it, other settings kept.
        let bcv: serde_json::Value = serde_json::from_str(&fs::read_to_string(&bc).unwrap()).unwrap();
        assert_eq!(bcv["photon-build-param"]["pkg-build-options"], "mc_pkg_build_options.json");
        assert_eq!(bcv["photon-build-param"]["photon-subrelease"], "92");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// preflight printed df and called it a check.
    ///
    /// It compared the number to nothing, so it could not fail, and it looked
    /// at `/` while the ISO is delivered to output_dir - a different mount,
    /// and the one at 98%. Running out there fails at the END of a compose.
    ///
    /// These stay off the real filesystem deliberately: a test that asserts on
    /// this host's free space passes or fails for reasons that have nothing to
    /// do with the code. The first draft did exactly that and broke on a /tmp
    /// with 2 GB free.
    #[test]
    fn a_full_image_needs_more_output_headroom_than_a_minimal_one() {
        use crate::buildmode::ImgType;
        assert_eq!(output_need_gb(ImgType::MinimalIso), 3);
        assert_eq!(output_need_gb(ImgType::BasicIso), 3);
        assert_eq!(output_need_gb(ImgType::Iso), 12);
        assert_eq!(output_need_gb(ImgType::RtIso), 12);
        assert!(
            output_need_gb(ImgType::Iso) > output_need_gb(ImgType::MinimalIso),
            "a 3.9 GB ISO cannot need the same headroom as a 0.6 GB one"
        );
        assert!(
            STAGE_MIN_GB >= 20,
            "a kernel plus its debuginfo does not fit below this"
        );
    }

    /// df on a path that does not exist must yield None, not 0.
    ///
    /// 0 would read as "no space" and refuse every build on a host where the
    /// output directory has not been created yet.
    #[test]
    fn an_unstattable_path_is_unknown_not_empty() {
        assert_eq!(avail_gb(Path::new("/definitely/not/here/xyzzy")), None);
        // and a path that does exist parses to a number
        assert!(
            avail_gb(Path::new("/")).is_some(),
            "df must be readable for /"
        );
    }

    /// A rebuilt `linux` does not prove a rebuilt `linux-esx`.
    ///
    /// packages_minimal ships both, equivalent-b writes canister macros for
    /// both, and linux-esx is the one that boots - so post must fail when only
    /// the non-booting flavour came back.
    #[test]
    fn post_is_not_satisfied_by_linux_when_linux_esx_is_missing() {
        let tmp = crate::safepath::test_base().join(format!("shk-postesx-{}", std::process::id()));
        let rpms = tmp.join("release/5.0/stage/RPMS/x86_64");
        let specs = tmp.join("release/5.0/SPECS/linux");
        let _ = fs::remove_dir_all(&tmp);
        crate::specresolve::test_release_config(&tmp.join("release/5.0"), 92);
        fs::create_dir_all(&rpms).unwrap();
        fs::create_dir_all(&specs).unwrap();
        fs::write(
            specs.join("linux.spec"),
            "Version:        6.12.107\nRelease:        4%{?dist}\n",
        )
        .unwrap();
        fs::write(
            specs.join("linux-esx.spec"),
            "Version:        6.12.107\nRelease:        3%{?dist}\n",
        )
        .unwrap();

        let mut sp = BuildSpec::from_args(
            &tmp.join("release").to_string_lossy(),
            "common",
            "5.0",
            "/out",
            "minimal-iso",
            "equivalent-b",
            Some("6.12.107-4.ph5".to_string()),
        )
        .unwrap();
        sp.subrelease = Subrelease::Mainline;

        // only the non-booting flavour came back
        fs::write(rpms.join("linux-6.12.107-4.ph5.x86_64.rpm"), b"x").unwrap();
        let e = {
            let mut c = Ctx {
                spec: &sp,
                dry: false,
                log: &mut |_: &str| {},
            };
            post_assert(&mut c).unwrap_err()
        };
        assert!(
            e.contains("linux-esx-"),
            "post must name the missing flavour: {e}"
        );

        // with the boot kernel present it passes
        fs::write(rpms.join("linux-esx-6.12.107-3.ph5.x86_64.rpm"), b"x").unwrap();
        {
            let mut c = Ctx {
                spec: &sp,
                dry: false,
                log: &mut |_: &str| {},
            };
            post_assert(&mut c).unwrap();
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// linux is at Release 4 and linux-esx at Release 3, by the same patch.
    ///
    /// So the canister's NEVR purges one flavour and silently misses the
    /// other - the one the ISO boots. A stale linux-esx built before the
    /// canister macros existed would be counted as already built and shipped
    /// with no canister linkage.
    #[test]
    fn the_purge_covers_both_flavours_at_their_own_releases() {
        let tmp = crate::safepath::test_base().join(format!("shk-esx-{}", std::process::id()));
        let rpms = tmp.join("release/5.0/stage/RPMS/x86_64");
        let specs = tmp.join("release/5.0/SPECS/linux");
        let _ = fs::remove_dir_all(&tmp);
        crate::specresolve::test_release_config(&tmp.join("release/5.0"), 92);
        fs::create_dir_all(&rpms).unwrap();
        fs::create_dir_all(&specs).unwrap();
        fs::write(
            specs.join("linux.spec"),
            "Version:        6.12.107\nRelease:        4%{?dist}\n",
        )
        .unwrap();
        fs::write(
            specs.join("linux-esx.spec"),
            "Version:        6.12.107\nRelease:        3%{?dist}\n",
        )
        .unwrap();

        let doomed = [
            "linux-6.12.107-4.ph5.x86_64.rpm",
            "linux-devel-6.12.107-4.ph5.x86_64.rpm",
            // the boot kernel, at ITS release - missed by the canister NEVR
            "linux-esx-6.12.107-3.ph5.x86_64.rpm",
            "linux-esx-devel-6.12.107-3.ph5.x86_64.rpm",
        ];
        let spared = [
            "linux-fips-canister-6.12.107-4.ph5.x86_64.rpm",
            // driver packages encode the kernel in their Release, not as a
            // kernel NEVR, so they must not be swept up
            "linux-esx-drivers-intel-i40e-2.30.18-2.0612107003.ph5.x86_64.rpm",
            "linux-api-headers-6.12.107-1.ph5.noarch.rpm",
            "linux-firmware-20250101-1.ph5.noarch.rpm",
        ];
        for f in doomed.iter().chain(spared.iter()) {
            fs::write(rpms.join(f), b"x").unwrap();
        }

        let mut sp = BuildSpec::from_args(
            &tmp.join("release").to_string_lossy(),
            "common",
            "5.0",
            "/out",
            "minimal-iso",
            "equivalent-b",
            Some("6.12.107-4.ph5".to_string()),
        )
        .unwrap();
        sp.subrelease = Subrelease::Mainline;
        {
            let mut c = Ctx {
                spec: &sp,
                dry: false,
                log: &mut |_: &str| {},
            };
            purge_phase_a_kernels(&mut c, &tmp.join("release/5.0/stage"));
        }
        for f in doomed {
            assert!(!rpms.join(f).exists(), "{f} must be purged");
        }
        for f in spared {
            assert!(rpms.join(f).exists(), "{f} must survive");
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// linux- is a prefix of linux-esx-, so the flavour scoping must be
    /// explicit rather than rely on the two Releases happening to differ.
    #[test]
    fn linux_does_not_purge_the_esx_tree() {
        assert!(!stale_flavour_rpm(
            "linux-esx-6.12.107-4.ph5.x86_64.rpm",
            "linux-",
            "-6.12.107-4."
        ));
        assert!(stale_flavour_rpm(
            "linux-esx-6.12.107-4.ph5.x86_64.rpm",
            "linux-esx-",
            "-6.12.107-4."
        ));
        assert!(!stale_flavour_rpm(
            "linux-fips-canister-6.12.107-4.ph5.x86_64.rpm",
            "linux-",
            "-6.12.107-4."
        ));
    }

    /// post used to print a filename and assert nothing.
    ///
    /// The oracle says the canister linkage "is proved at build time only".
    /// Nothing was proving it. These pin the two claims post can actually
    /// settle without booting anything.
    #[test]
    fn post_rejects_a_phase_a_that_produced_no_canister() {
        let tmp = crate::safepath::test_base().join(format!("shk-posta-{}", std::process::id()));
        // tree(Release) is base_dir.join(release), so the stage lives one
        // level deeper than the base_dir handed to from_args.
        let rpms = tmp.join("release/5.0/stage/RPMS/x86_64");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&rpms).unwrap();
        let nevr = "6.12.107-4.ph5";
        let mk = |mode: &str| {
            let mut s = BuildSpec::from_args(
                &tmp.join("release").to_string_lossy(),
                "common",
                "5.0",
                "/out",
                "minimal-iso",
                mode,
                Some(nevr.to_string()),
            )
            .unwrap();
            s.subrelease = Subrelease::Mainline;
            s
        };

        // phase A with an empty stage: the deliverable is missing
        let s = mk("equivalent-a");
        let e = {
            let mut c = Ctx {
                spec: &s,
                dry: false,
                log: &mut |_: &str| {},
            };
            post_assert(&mut c).unwrap_err()
        };
        assert!(e.contains("no linux-fips-canister"), "{e}");

        // with the canister present it passes
        fs::write(
            rpms.join(format!("linux-fips-canister-{nevr}.x86_64.rpm")),
            b"x",
        )
        .unwrap();
        {
            let mut c = Ctx {
                spec: &s,
                dry: false,
                log: &mut |_: &str| {},
            };
            post_assert(&mut c).unwrap();
        }

        // phase B, with ONLY the canister in the stage. The canister is itself
        // a "linux-" RPM at this NEVR, so a prefix test would pass here - and
        // that is precisely the skipped-rebuild case post exists to catch.
        let s = mk("equivalent-b");
        let e = {
            let mut c = Ctx {
                spec: &s,
                dry: false,
                log: &mut |_: &str| {},
            };
            post_assert(&mut c).unwrap_err()
        };
        assert!(
            e.contains("no kernel RPM"),
            "the canister must not satisfy phase B: {e}"
        );

        // a real rebuilt kernel does satisfy it
        fs::write(rpms.join(format!("linux-{nevr}.x86_64.rpm")), b"x").unwrap();
        {
            let mut c = Ctx {
                spec: &s,
                dry: false,
                log: &mut |_: &str| {},
            };
            post_assert(&mut c).unwrap();
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// The predicate was tested; the CALL was not, and the cascade never made it.
    ///
    /// `build::purged_before_phase_b` has had unit tests since it was written,
    /// and they all passed while the cascade's purge phase - the only caller
    /// that matters now that `build` replaces the scripts - did not invoke it.
    /// A phase B run would have found phase A's `linux-6.12.107-4.ph5` already
    /// in the stage, skipped the rebuild, and shipped the canister-CREATING
    /// kernel on the ISO. So this test exercises the phase, not the predicate.
    #[test]
    fn cascade_purge_removes_phase_a_kernels_but_keeps_the_canister() {
        let tmp = crate::safepath::test_base().join(format!("shk-purgeb-{}", std::process::id()));
        let rpms = tmp.join("release/stage/RPMS/x86_64");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&rpms).unwrap();
        let nevr = "6.12.107-4.ph5";
        let doomed = [
            "linux-6.12.107-4.ph5.x86_64.rpm",
            "linux-devel-6.12.107-4.ph5.x86_64.rpm",
            "linux-esx-6.12.107-4.ph5.x86_64.rpm",
            "linux-debuginfo-6.12.107-4.ph5.x86_64.rpm",
        ];
        let spared = [
            // phase A's deliverable and phase B's input
            "linux-fips-canister-6.12.107-4.ph5.x86_64.rpm",
            // a different NEVR is not phase A's output
            "linux-6.12.103-14.ph5.x86_64.rpm",
            // packages whose names merely start with "linux"
            "linux-api-headers-6.12.107-1.ph5.noarch.rpm",
            "linux-firmware-20250101-1.ph5.noarch.rpm",
        ];
        for f in doomed.iter().chain(spared.iter()) {
            fs::write(rpms.join(f), b"x").unwrap();
        }

        let mut s = BuildSpec::from_args(
            &tmp.join("release").to_string_lossy(),
            "common",
            "5.0",
            "/out",
            "minimal-iso",
            "equivalent-b",
            Some(nevr.to_string()),
        )
        .unwrap();
        s.subrelease = Subrelease::Mainline;
        {
            let mut c = Ctx {
                spec: &s,
                dry: false,
                log: &mut |_: &str| {},
            };
            purge_phase_a_kernels(&mut c, &tmp.join("release/stage"));
        }
        for f in doomed {
            assert!(
                !rpms.join(f).exists(),
                "{f} is phase-A output and must be purged"
            );
        }
        for f in spared {
            assert!(rpms.join(f).exists(), "{f} must survive the phase-B purge");
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// The cascade's glue end to end: phase B files its kernels under the key
    /// its purge computed, the next phase B with identical inputs gets them
    /// back byte-identical, a prebuilt build entering the slot never sees
    /// them, and a phase A whose canister is back skips its make.
    #[test]
    fn the_cascade_stores_reuses_and_never_leaks_equivalent_kernels() {
        let tmp = crate::safepath::test_base().join(format!("shk-slot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let specs = tmp.join("root/5.0/SPECS/linux");
        crate::specresolve::test_release_config(&tmp.join("root/5.0"), 92);
        let rpms = tmp.join("root/5.0/stage/RPMS/x86_64");
        fs::create_dir_all(&specs).unwrap();
        fs::create_dir_all(&rpms).unwrap();
        fs::write(
            specs.join("linux.spec"),
            "Name: linux\nVersion: 6.12.111\nRelease: 4%{?dist}\nBuildRequires: gcc\n\
%package devel\n%package fips-canister\n",
        )
        .unwrap();
        fs::write(
            specs.join("linux-esx.spec"),
            "Name: linux-esx\nVersion: 6.12.111\nRelease: 5%{?dist}\nBuildRequires: gcc\n",
        )
        .unwrap();
        let nevr = "6.12.111-4.ph5";
        let canister = rpms.join(format!("linux-fips-canister-{nevr}.x86_64.rpm"));
        fs::write(&canister, "CANISTER").unwrap();
        fs::write(rpms.join("gcc-12.5.0-2.ph5.x86_64.rpm"), "GCC").unwrap();
        let kernels = [
            ("linux-6.12.111-4.ph5.x86_64.rpm", "K"),
            ("linux-devel-6.12.111-4.ph5.x86_64.rpm", "KD"),
            ("linux-esx-6.12.111-5.ph5.x86_64.rpm", "E"),
        ];
        let base = tmp.join("root").to_string_lossy().to_string();
        let mk = |mode: &str| {
            let mut s = BuildSpec::from_args(
                &base,
                "common",
                "5.0",
                "/out",
                "minimal-iso",
                mode,
                (mode != "prebuilt").then(|| nevr.to_string()),
            )
            .unwrap();
            s.subrelease = Subrelease::Mainline;
            s.injections = vec![Injection::Embed(Embedded::CanisterEquivalent)];
            s
        };
        let stage = tmp.join("root/5.0/stage");
        let b = mk("equivalent-b");
        let mut log: Vec<String> = Vec::new();

        // first phase B: nothing stored, the build makes the kernels
        {
            let mut c = Ctx { spec: &b, dry: false, log: &mut |l: &str| log.push(l.to_string()) };
            slot_enter(&mut c, &stage);
            slot_restore(&mut c, &stage);
            for (n, body) in kernels {
                fs::write(rpms.join(n), body).unwrap();
            }
            slot_after(&mut c);
        }
        assert!(log.iter().any(|l| l.contains("no equivalent-b RPMs stored")), "{log:?}");
        assert!(log.iter().any(|l| l.contains("stored 3 equivalent-b RPM(s)")), "{log:?}");
        assert!(canister.exists(), "the canister is phase B's input, never the slot's");

        // a prebuilt build enters the slot: no equivalent kernel stays
        let p = mk("prebuilt");
        {
            let mut c = Ctx { spec: &p, dry: false, log: &mut |l: &str| log.push(l.to_string()) };
            slot_enter(&mut c, &stage);
        }
        for (n, _) in kernels {
            assert!(!rpms.join(n).exists(), "{n} leaked into a prebuilt build");
        }

        // the next phase B, inputs identical: reused, byte for byte
        log.clear();
        {
            let mut c = Ctx { spec: &b, dry: false, log: &mut |l: &str| log.push(l.to_string()) };
            slot_enter(&mut c, &stage);
            slot_restore(&mut c, &stage);
        }
        assert!(log.iter().any(|l| l.contains("REUSED 3 equivalent-b RPM(s)")), "{log:?}");
        for (n, body) in kernels {
            assert_eq!(fs::read_to_string(rpms.join(n)).unwrap(), body);
        }

        // a toolchain package moved: no reuse, and the log names it
        for (n, _) in kernels {
            fs::remove_file(rpms.join(n)).unwrap();
        }
        fs::write(rpms.join("gcc-12.5.0-2.ph5.x86_64.rpm"), "GCC rebuilt").unwrap();
        log.clear();
        {
            let mut c = Ctx { spec: &b, dry: false, log: &mut |l: &str| log.push(l.to_string()) };
            slot_restore(&mut c, &stage);
        }
        assert!(log.iter().any(|l| l.contains("the toolchain package gcc changed")), "{log:?}");
        for (n, _) in kernels {
            assert!(!rpms.join(n).exists());
        }

        // phase A with its canister in the stage does not run make
        let a = mk("equivalent-a");
        {
            let mut c = Ctx { spec: &a, dry: false, log: &mut |_: &str| {} };
            assert_eq!(make_and_deliver(&mut c).unwrap(), canister);
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// Phase A must not purge its own inputs, and prebuilt has no phase at all.
    #[test]
    fn only_phase_b_purges_kernels() {
        let tmp = crate::safepath::test_base().join(format!("shk-purgea-{}", std::process::id()));
        let rpms = tmp.join("release/stage/RPMS/x86_64");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&rpms).unwrap();
        let f = "linux-6.12.107-4.ph5.x86_64.rpm";
        for mode in ["equivalent-a", "prebuilt"] {
            fs::write(rpms.join(f), b"x").unwrap();
            let nevr = if mode == "prebuilt" {
                None
            } else {
                Some("6.12.107-4.ph5".to_string())
            };
            let mut s = BuildSpec::from_args(
                &tmp.join("release").to_string_lossy(),
                "common",
                "5.0",
                "/out",
                "minimal-iso",
                mode,
                nevr,
            )
            .unwrap();
            s.subrelease = Subrelease::Mainline;
            let mut c = Ctx {
                spec: &s,
                dry: false,
                log: &mut |_: &str| {},
            };
            purge_phase_a_kernels(&mut c, &tmp.join("release/stage"));
            assert!(rpms.join(f).exists(), "{mode} must not purge kernels");
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// linux-esx hardcodes `canister_build 0` and cannot create a canister, so
    /// handing it phase A's macros would be a lie about what it does.
    #[test]
    fn phase_a_targets_linux_only_and_phase_b_targets_both() {
        let tmp = crate::safepath::test_base().join(format!("shk-opts2-{}", std::process::id()));
        let dir = tmp.join("common/common/data");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&dir).unwrap();
        fs::write(tmp.join("common/build-config.json"), "{}").unwrap();
        let out = dir.join("mc_pkg_build_options.json");
        let s = BuildSpec::from_args(
            &tmp.to_string_lossy(),
            "common",
            "5.0",
            "/out",
            "minimal-iso",
            "prebuilt",
            None,
        )
        .unwrap();

        {
            let mut c = Ctx {
                spec: &s,
                dry: false,
                log: &mut |_: &str| {},
            };
            pkg_build_options(&mut c, CanisterMode::EquivalentA, Some("6.12.103-14.ph5")).unwrap();
        }
        let a = fs::read_to_string(&out).unwrap();
        assert!(a.contains("\"linux\""), "{a}");
        assert!(
            !a.contains("linux-esx"),
            "phase A must NOT name linux-esx: {a}"
        );
        assert!(
            a.contains("canister_build 1") && a.contains("canister_stamp_real 1"),
            "{a}"
        );
        assert!(a.contains("fips_certified_override 6.12.103-14.ph5"), "{a}");

        {
            let mut c = Ctx {
                spec: &s,
                dry: false,
                log: &mut |_: &str| {},
            };
            pkg_build_options(&mut c, CanisterMode::EquivalentB, Some("6.12.103-14.ph5")).unwrap();
        }
        let b = fs::read_to_string(&out).unwrap();
        assert!(
            b.contains("\"linux-esx\""),
            "phase B relinks BOTH flavours: {b}"
        );
        assert!(b.contains("canister_equivalent 1"), "{b}");
        assert!(b.contains("fips_canister_override 6.12.103-14.ph5"), "{b}");
        assert!(
            !b.contains("canister_build 1"),
            "phase B must not create a canister: {b}"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    /// The 7.3 spec (SPECS/93/linux) reads kernel-scoped override names, so
    /// the 6.12 `linux` that also builds at subrelease 93 never receives
    /// them; the classic names stay for every other spec. Negative control:
    /// a spec that only mentions the 73 names in a comment is classic.
    #[test]
    fn the_7_3_spec_gets_kernel_scoped_canister_macros() {
        let spec73 = "Name: linux\n%if 0%{?fips}\n%if 0%{?canister73_equivalent}\n%global canister_usage 1\n%endif\n%endif\n";
        assert_eq!(CanisterDialect::of_spec(spec73), CanisterDialect::Scoped73);
        assert_eq!(CanisterDialect::of_spec("# canister73_equivalent is for 7.3\n%if 0%{?canister_equivalent}\n"), CanisterDialect::Classic);
        let d = CanisterDialect::Scoped73;
        assert_eq!(pkg_build_macros(CanisterMode::Prebuilt, None, d).unwrap(), Vec::<String>::new());
        assert_eq!(pkg_build_macros(CanisterMode::Build, None, d).unwrap(), vec!["canister73_build 1".to_string()], "the 7.3 canister is opt-in");
        let a = pkg_build_macros(CanisterMode::EquivalentA, Some("7.3.9-2.ph5"), d).unwrap();
        assert_eq!(a, vec!["canister73_build 1".to_string(), "canister73_stamp_real 1".to_string(), "fips_certified73_override 7.3.9-2.ph5".to_string()]);
        let b = pkg_build_macros(CanisterMode::EquivalentB, Some("7.3.9-2.ph5"), d).unwrap();
        assert_eq!(b, vec!["canister73_equivalent 1".to_string(), "fips_canister73_override 7.3.9-2.ph5".to_string()]);
        for m in a.iter().chain(b.iter()) {
            assert!(!m.starts_with("canister_") && !m.starts_with("fips_canister_override") && !m.starts_with("fips_certified_override"), "a 6.12 spec reads {m}");
        }
        assert!(pkg_build_macros(CanisterMode::Acvp, None, d).is_err());
        assert!(pkg_build_macros(CanisterMode::EquivalentB, None, d).is_err());
        // the classic dialect is unchanged
        assert_eq!(pkg_build_macros(CanisterMode::EquivalentB, Some("6.12.123-7.ph5"), CanisterDialect::Classic).unwrap(),
            vec!["canister_equivalent 1".to_string(), "fips_canister_override 6.12.123-7.ph5".to_string()]);
    }
}
