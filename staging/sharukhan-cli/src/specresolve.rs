//! Read a spec the way one Photon subrelease sees it.
//!
//! A spec can serve several subreleases. SPECS/linux/linux.spec builds kernel
//! 6.1 up to photon_subrelease 90 and 6.12 from 91, with each kernel's preamble
//! and changelog in included files. A reader that takes the first `Version:`
//! line of the raw file answers for the wrong kernel, and one that ignores
//! `%include` finds no `Release:` at all.
//!
//! This applies the two steps check_spec applies: plain
//! `%if 0%{?photon_subrelease} <op> <n>` blocks are decided for one
//! subrelease, and `%include`d files are inlined. Every other conditional is
//! left in place, because deciding those needs rpm. A spec with neither comes
//! back unchanged.

use std::path::Path;
use std::process::Command;

/// Includes nest a level or two in practice; the bound only stops a file that
/// includes itself.
const MAX_INCLUDE_DEPTH: usize = 8;

/// The spec `spec` as subrelease `subrelease` sees it, or None when it cannot
/// be read. `read` maps a file name inside the spec directory to its content.
///
/// With `subrelease` None the subrelease conditionals stay, and includes on
/// both sides of them are inlined.
pub fn resolve(
    read: &dyn Fn(&str) -> Option<String>,
    spec: &str,
    subrelease: Option<u32>,
) -> Option<String> {
    let text = read(spec)?;
    let mut st = State {
        stack: Vec::new(),
        sources: Vec::new(),
        out: String::new(),
    };
    process(read, &text, subrelease, &mut st, 0);
    Some(st.out)
}

struct State {
    /// One frame per open conditional: None when it is left to rpm,
    /// Some(taken) for a subrelease comparison decided here. Frames span
    /// include boundaries, as they do in rpm.
    stack: Vec<Option<bool>>,
    /// Source tags seen so far, for `%include %{SOURCEn}`.
    sources: Vec<(String, String)>,
    out: String,
}

fn active(stack: &[Option<bool>]) -> bool {
    stack.iter().all(|f| f.unwrap_or(true))
}

fn process(
    read: &dyn Fn(&str) -> Option<String>,
    text: &str,
    subrelease: Option<u32>,
    st: &mut State,
    depth: usize,
) {
    for line in text.lines() {
        let t = line.trim();
        if let (Some(n), Some((op, rhs))) = (subrelease, subrelease_cond(t)) {
            st.stack.push(Some(compare(op, n, rhs)));
            continue;
        }
        if t.starts_with("%if") {
            if active(&st.stack) {
                push(&mut st.out, line);
            }
            st.stack.push(None);
            continue;
        }
        if t.starts_with("%else") && !st.stack.is_empty() {
            let keep = active(&st.stack[..st.stack.len() - 1]);
            match st.stack.last_mut() {
                Some(Some(taken)) => *taken = !*taken,
                _ => {
                    if keep {
                        push(&mut st.out, line);
                    }
                }
            }
            continue;
        }
        if t.starts_with("%endif") && !st.stack.is_empty() {
            if st.stack.pop().flatten().is_none() && active(&st.stack) {
                push(&mut st.out, line);
            }
            continue;
        }
        if !active(&st.stack) {
            continue;
        }
        if let Some(target) = t.strip_prefix("%include") {
            if depth < MAX_INCLUDE_DEPTH {
                if let Some(inner) =
                    include_target(target.trim(), &st.sources).and_then(|n| read(&n))
                {
                    process(read, &inner, subrelease, st, depth + 1);
                    continue;
                }
            }
        }
        if let Some(tag) = source_tag(t) {
            st.sources.push(tag);
        }
        push(&mut st.out, line);
    }
}

fn push(out: &mut String, line: &str) {
    out.push_str(line);
    out.push('\n');
}

/// `%if 0%{?photon_subrelease} >= 91` (also without the `0` or the `?`) as an
/// operator and a number. Anything more complex is rpm's to decide.
fn subrelease_cond(line: &str) -> Option<(&str, u32)> {
    let rest = line.strip_prefix("%if")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let mut words = rest.split_whitespace();
    let (lhs, op, rhs) = (words.next()?, words.next()?, words.next()?);
    if words.next().is_some() {
        return None;
    }
    let lhs = lhs.strip_prefix('0').unwrap_or(lhs);
    if lhs != "%{?photon_subrelease}" && lhs != "%{photon_subrelease}" {
        return None;
    }
    if !["==", "!=", ">=", "<=", ">", "<"].contains(&op) {
        return None;
    }
    Some((op, rhs.parse().ok()?))
}

fn compare(op: &str, a: u32, b: u32) -> bool {
    match op {
        "==" => a == b,
        "!=" => a != b,
        ">=" => a >= b,
        "<=" => a <= b,
        ">" => a > b,
        _ => a < b,
    }
}

/// `Source55: license.txt` as ("55", "license.txt").
fn source_tag(line: &str) -> Option<(String, String)> {
    if line.len() < 7 || !line[..6].eq_ignore_ascii_case("source") {
        return None;
    }
    let rest = &line[6..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    let value = rest[digits.len()..].trim_start().strip_prefix(':')?.trim();
    let value = value.split_whitespace().next()?;
    Some((digits, value.to_string()))
}

/// The file an `%include` names: `%{SOURCEn}` through the Source tags seen so
/// far, otherwise the literal name. rpm stages sources by bare name, so only
/// the last path component counts.
fn include_target(arg: &str, sources: &[(String, String)]) -> Option<String> {
    let name = match arg
        .strip_prefix("%{SOURCE")
        .and_then(|r| r.strip_suffix('}'))
    {
        Some(n) => sources.iter().rev().find(|(num, _)| num == n)?.1.clone(),
        None => arg.to_string(),
    };
    if name.contains('%') {
        return None;
    }
    name.rsplit('/').next().map(str::to_string)
}

/// Files of a spec directory on disk.
pub fn dir_reader(dir: &Path) -> impl Fn(&str) -> Option<String> + '_ {
    move |name: &str| std::fs::read_to_string(dir.join(name)).ok()
}

/// Files of a spec directory as git has them: at `rev` (e.g. `origin/5.0`),
/// or in the index `index` when `rev` is empty.
pub fn git_reader<'a>(
    tree: &'a Path,
    rev: &'a str,
    dir: &'a str,
    index: Option<&'a Path>,
) -> impl Fn(&str) -> Option<String> + 'a {
    move |name: &str| {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(tree);
        if let Some(i) = index {
            cmd.env("GIT_INDEX_FILE", i);
        }
        let out = cmd
            .args(["show", &format!("{rev}:{dir}/{name}")])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// The value of the first `key` line, e.g. `field(t, "Version:")`.
pub fn field(text: &str, key: &str) -> Option<String> {
    text.lines()
        .find(|l| l.starts_with(key))
        .map(|l| l[key.len()..].trim().to_string())
}

/// The kernel spec directory of a release tree at subrelease `sub`, relative
/// to the tree: the directory `linux` is built from (`kernel_dir_for`).
pub fn kernel_dir(tree: &Path, sub: Option<u32>) -> Result<String, String> {
    kernel_dir_for(tree, sub, "linux")
}

/// The kernel spec directory a kernel `flavour` (`linux`, `linux-esx`) is
/// built from at subrelease `sub`, relative to the tree: `SPECS/linux` or
/// `SPECS/<n>/linux`, whichever's `<flavour>.spec` builds `sub` (its
/// `%global build_if`; none means every subrelease). Upstream moves the
/// kernel between these (6.12.113 went to SPECS/92/linux in preparation for a
/// new kernel in SPECS/linux), and a path written into the code checks the
/// wrong kernel or none.
///
/// More than one directory may build a flavour: from subrelease 93 on, 5.0
/// builds `linux` from SPECS/93/linux (7.3) while SPECS/92/linux, which builds
/// from 91 on, still carries `linux` and `linux-esx` (6.12). Photon's build
/// then takes the highest Version of a package (SpecData sorts a package's
/// specs by version, newest first), so this does too: `linux` from SPECS/93,
/// `linux-esx` from SPECS/92. Two directories at the same Version, or one
/// whose Version cannot be read, are refused - Photon's choice between them is
/// not decided by the spec, and guessing checks the wrong kernel.
pub fn kernel_dir_for(tree: &Path, sub: Option<u32>, flavour: &str) -> Result<String, String> {
    let nums: Vec<String> = std::fs::read_dir(tree.join("SPECS"))
        .map(|rd| rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect())
        .unwrap_or_default();
    kernel_dir_with(&tree.display().to_string(), &nums, sub, flavour, &|rel| std::fs::read_to_string(tree.join(rel)).ok())
}

/// The same at a revision of a git repository, for `linux`.
pub fn kernel_dir_at(repo: &Path, rev: &str, sub: Option<u32>) -> Result<String, String> {
    let git = |args: &[&str]| -> Option<String> {
        let o = std::process::Command::new("git").arg("-C").arg(repo).args(args).output().ok()?;
        o.status.success().then(|| String::from_utf8_lossy(&o.stdout).to_string())
    };
    let nums: Vec<String> = git(&["ls-tree", "--name-only", rev, "SPECS/"])
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("SPECS/").map(str::to_string))
        .collect();
    kernel_dir_with(&format!("{}@{rev}", repo.display()), &nums, sub, "linux", &|rel| git(&["show", &format!("{rev}:{rel}")]))
}

/// The kernel spec directories of both flavours at a subrelease, absolute.
/// They are one directory except where two kernel directories build the
/// subrelease (`kernel_dir_for`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelDirs {
    /// where `linux` is built from: the highest Version
    pub linux: std::path::PathBuf,
    /// where `linux-esx` is built from: the highest Version
    pub linux_esx: std::path::PathBuf,
    /// every (flavour, directory) whose spec builds the subrelease, linux's
    /// first, each in path order. build.py builds every version of a package
    /// (PackageManager adds each of SpecData's versions), so from 5.0
    /// subrelease 93 on this is linux from SPECS/92/linux (6.12) AND from
    /// SPECS/93/linux (7.3), and linux-esx from SPECS/92/linux; the media
    /// take the highest, `linux`.
    pub building: Vec<(String, std::path::PathBuf)>,
}

impl KernelDirs {
    /// Both flavours in one directory, as every tree up to subrelease 92 has
    /// them.
    pub fn same(dir: &Path) -> KernelDirs {
        KernelDirs {
            linux: dir.to_path_buf(),
            linux_esx: dir.to_path_buf(),
            building: vec![("linux".into(), dir.to_path_buf()), ("linux-esx".into(), dir.to_path_buf())],
        }
    }

    /// The directory of `flavour` (`linux` or `linux-esx`).
    pub fn dir(&self, flavour: &str) -> &Path {
        if flavour == "linux-esx" {
            &self.linux_esx
        } else {
            &self.linux
        }
    }

    /// `<flavour>.spec` in its directory.
    pub fn spec(&self, flavour: &str) -> std::path::PathBuf {
        self.dir(flavour).join(format!("{flavour}.spec"))
    }

    /// The distinct directories of `building`, in its order.
    pub fn distinct(&self) -> Vec<&Path> {
        let mut v: Vec<&Path> = Vec::new();
        for (_, d) in &self.building {
            if !v.contains(&d.as_path()) {
                v.push(d.as_path());
            }
        }
        v
    }
}

/// Both flavours' directories of `tree` at `sub`. `linux` is required; a
/// tree in which no directory builds `linux-esx` keeps it beside `linux`, so
/// a reader of linux-esx.spec finds no file there rather than another
/// kernel's.
pub fn kernel_dirs(tree: &Path, sub: Option<u32>) -> Result<KernelDirs, String> {
    let nums: Vec<String> = std::fs::read_dir(tree.join("SPECS"))
        .map(|rd| rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect())
        .unwrap_or_default();
    let what = tree.display().to_string();
    let read = |rel: &str| std::fs::read_to_string(tree.join(rel)).ok();
    let mut building = Vec::new();
    let mut chosen = Vec::new();
    for flavour in ["linux", "linux-esx"] {
        let hits = kernel_dir_candidates(&what, &nums, sub, flavour, &read)?;
        chosen.push(choose_kernel_dir(&what, &hits, sub, flavour, &read)?);
        building.extend(hits.iter().map(|d| (flavour.to_string(), tree.join(d))));
    }
    let linux = match &chosen[0] {
        Some(d) => tree.join(d),
        None => return Err(format!("{what}: 0 kernel directories build linux at subrelease {}; expected one", sub.map(|s| s.to_string()).unwrap_or_default())),
    };
    let linux_esx = match &chosen[1] {
        Some(d) => tree.join(d),
        None => {
            building.push(("linux-esx".into(), linux.clone()));
            linux.clone()
        }
    };
    Ok(KernelDirs { linux, linux_esx, building })
}

fn kernel_dir_with(what: &str, specs_entries: &[String], sub: Option<u32>, flavour: &str, read: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let hits = kernel_dir_candidates(what, specs_entries, sub, flavour, read)?;
    match choose_kernel_dir(what, &hits, sub, flavour, read)? {
        Some(d) => Ok(d),
        None => Err(format!(
            "{what}: 0 kernel directories build {flavour} at subrelease {}; expected one",
            sub.map(|s| s.to_string()).unwrap_or_default()
        )),
    }
}

/// The kernel spec directory a FIPS canister is built from and linked into
/// at subrelease `sub`, relative to the tree: of the directories building
/// `linux`, the highest Version among those whose spec pins a canister
/// (`%define fips_canister_version`). From 5.0 subrelease 93 on that is
/// SPECS/92/linux (6.12, the canister kernel linux-esx shares) and not
/// SPECS/93/linux (7.3.9), which links none: an equivalent canister is
/// stamped with the 6.12 linux NEVR, never the 7.3.9 one. With one building
/// directory it is that directory, as `kernel_dir` answers.
pub fn canister_kernel_dir(tree: &Path, sub: Option<u32>) -> Result<String, String> {
    let nums: Vec<String> = std::fs::read_dir(tree.join("SPECS"))
        .map(|rd| rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect())
        .unwrap_or_default();
    canister_kernel_dir_with(&tree.display().to_string(), &nums, sub, &|rel| std::fs::read_to_string(tree.join(rel)).ok())
}

/// The canister kernel directory for a row that boots `flavour`.
///
/// `linux-esx` (every row but a generic FIPS one): [`canister_kernel_dir`],
/// the 6.12 kernel from 5.0 subrelease 93 on. `linux`: the highest building
/// linux, the kernel the row boots - SPECS/93/linux (7.3.9) at 93 - which
/// must be able to build a canister (it pins one, or reads the kernel-scoped
/// canister73 macros of dcasota/photon fix/fips-canister-7.3); a tree
/// without one is an error, never the 6.12 kernel in its place.
pub fn canister_kernel_dir_for(tree: &Path, sub: Option<u32>, flavour: &str) -> Result<String, String> {
    if flavour != "linux" {
        return canister_kernel_dir(tree, sub);
    }
    let nums: Vec<String> = std::fs::read_dir(tree.join("SPECS"))
        .map(|rd| rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect())
        .unwrap_or_default();
    generic_canister_dir_with(&tree.display().to_string(), &nums, sub, &|rel| std::fs::read_to_string(tree.join(rel)).ok())
}

/// [`canister_kernel_dir_for`] in a git index, as [`canister_kernel_dir_in_index`].
pub fn canister_kernel_dir_in_index_for(repo: &Path, index: &Path, sub: Option<u32>, flavour: &str) -> Result<String, String> {
    if flavour != "linux" {
        return canister_kernel_dir_in_index(repo, index, sub);
    }
    let listing = index_git(repo, index, &["ls-files", "--", "SPECS/"])
        .ok_or_else(|| format!("{}: cannot list the index {}", repo.display(), index.display()))?;
    let mut nums: Vec<String> = listing
        .lines()
        .filter_map(|l| l.strip_prefix("SPECS/")?.split('/').next().map(str::to_string))
        .collect();
    nums.sort();
    nums.dedup();
    generic_canister_dir_with(&format!("{} (patched index)", repo.display()), &nums, sub, &|rel| {
        index_git(repo, index, &["show", &format!(":{rel}")])
    })
}

/// Does this resolved linux spec build a canister of its own on request?
pub fn spec_can_build_canister(text: &str) -> bool {
    crate::build::canister_pin_in(text).is_some() || crate::buildexec::CanisterDialect::of_spec(text) == crate::buildexec::CanisterDialect::Scoped73
}

fn generic_canister_dir_with(what: &str, specs_entries: &[String], sub: Option<u32>, read: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let d = kernel_dir_with(what, specs_entries, sub, "linux", read)?;
    let dread = |n: &str| read(&format!("{d}/{n}"));
    match resolve(&dread, "linux.spec", sub) {
        Some(t) if spec_can_build_canister(&t) => Ok(d),
        Some(_) => Err(format!(
            "{what}: {d}/linux.spec (the generic kernel at subrelease {}) builds no FIPS canister: \
             no fips_canister_version pin and no canister73 macros",
            sub.map(|s| s.to_string()).unwrap_or_default()
        )),
        None => Err(format!("{what}: {d}/linux.spec cannot be resolved")),
    }
}

/// [`canister_kernel_dir`] in a git index (`GIT_INDEX_FILE`), as
/// [`kernel_dir_in_index`] reads it.
pub fn canister_kernel_dir_in_index(repo: &Path, index: &Path, sub: Option<u32>) -> Result<String, String> {
    let listing = index_git(repo, index, &["ls-files", "--", "SPECS/"])
        .ok_or_else(|| format!("{}: cannot list the index {}", repo.display(), index.display()))?;
    let mut nums: Vec<String> = listing
        .lines()
        .filter_map(|l| l.strip_prefix("SPECS/")?.split('/').next().map(str::to_string))
        .collect();
    nums.sort();
    nums.dedup();
    canister_kernel_dir_with(&format!("{} (patched index)", repo.display()), &nums, sub, &|rel| {
        index_git(repo, index, &["show", &format!(":{rel}")])
    })
}

fn canister_kernel_dir_with(what: &str, specs_entries: &[String], sub: Option<u32>, read: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let hits = kernel_dir_candidates(what, specs_entries, sub, "linux", read)?;
    if hits.len() <= 1 {
        return kernel_dir_with(what, specs_entries, sub, "linux", read);
    }
    let pinning: Vec<String> = hits
        .iter()
        .filter(|d| {
            let dread = |n: &str| read(&format!("{d}/{n}"));
            resolve(&dread, "linux.spec", sub).is_some_and(|t| crate::build::canister_pin_in(&t).is_some())
        })
        .cloned()
        .collect();
    match choose_kernel_dir(what, &pinning, sub, "linux", read)? {
        Some(d) => Ok(d),
        None => Err(format!(
            "{what}: {} kernel directories build linux at subrelease {} ({}) and none pins a FIPS canister (%define fips_canister_version); expected one",
            hits.len(),
            sub.map(|s| s.to_string()).unwrap_or_default(),
            hits.join(", ")
        )),
    }
}

/// Every directory whose `<flavour>.spec` builds `sub`, in path order.
fn kernel_dir_candidates(what: &str, specs_entries: &[String], sub: Option<u32>, flavour: &str, read: &dyn Fn(&str) -> Option<String>) -> Result<Vec<String>, String> {
    let sub = sub.ok_or_else(|| format!("{what}: no photon-subrelease to choose the kernel directory with"))?;
    let mut nums: Vec<String> = specs_entries
        .iter()
        .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        .map(|n| format!("SPECS/{n}/linux"))
        .collect();
    nums.sort();
    let mut hits = Vec::new();
    for d in std::iter::once("SPECS/linux".to_string()).chain(nums) {
        let spec = format!("{d}/{flavour}.spec");
        let Some(text) = read(&spec) else { continue };
        let builds = match text.lines().find_map(|l| l.trim().strip_prefix("%global build_if").map(str::trim)) {
            None => true,
            Some(expr) => crate::sync::eval_build_if(expr, sub)
                .ok_or_else(|| format!("{what}: {spec}: build_if '{expr}' is not a subrelease comparison"))?,
        };
        if builds {
            hits.push(d);
        }
    }
    Ok(hits)
}

/// Of the directories building `flavour`, the one at the highest Version, as
/// Photon's SpecData orders a package's versions. None when there is none.
fn choose_kernel_dir(what: &str, hits: &[String], sub: Option<u32>, flavour: &str, read: &dyn Fn(&str) -> Option<String>) -> Result<Option<String>, String> {
    if hits.len() <= 1 {
        return Ok(hits.first().cloned());
    }
    let sub = sub.ok_or_else(|| format!("{what}: no photon-subrelease to choose the kernel directory with"))?;
    let mut versions: Vec<(String, String)> = Vec::new();
    for d in hits {
        let dread = |n: &str| read(&format!("{d}/{n}"));
        let v = resolve(&dread, &format!("{flavour}.spec"), Some(sub))
            .and_then(|t| field(&t, "Version:"))
            .filter(|v| !v.is_empty() && !v.contains('%'))
            .ok_or_else(|| {
                format!(
                    "{what}: {} kernel directories build {flavour} at subrelease {sub} ({}), and {d}/{flavour}.spec has no readable Version to choose by",
                    hits.len(),
                    hits.join(", ")
                )
            })?;
        versions.push((d.clone(), v));
    }
    versions.sort_by(|a, b| crate::buildexec::vercmp(&b.1, &a.1));
    if crate::buildexec::vercmp(&versions[0].1, &versions[1].1) == std::cmp::Ordering::Equal {
        return Err(format!(
            "{what}: {} kernel directories build {flavour} at subrelease {sub} ({}) and {} and {} are both at {}; expected one highest",
            hits.len(),
            hits.join(", "),
            versions[0].0,
            versions[1].0,
            versions[0].1
        ));
    }
    Ok(Some(versions.remove(0).0))
}

/// The same in a git index (`GIT_INDEX_FILE`): the tree a patch leaves
/// before it is checked out. The kernel directory must come from there, not
/// from the revision the index started at: #36 removes SPECS/90/linux/linux.spec
/// and builds subrelease 90 from SPECS/92/linux, so a directory read from
/// origin/5.0 named a spec the patched tree no longer has (gate 57).
pub fn kernel_dir_in_index(repo: &Path, index: &Path, sub: Option<u32>) -> Result<String, String> {
    let listing = index_git(repo, index, &["ls-files", "--", "SPECS/"])
        .ok_or_else(|| format!("{}: cannot list the index {}", repo.display(), index.display()))?;
    let mut nums: Vec<String> = listing
        .lines()
        .filter_map(|l| l.strip_prefix("SPECS/")?.split('/').next().map(str::to_string))
        .collect();
    nums.sort();
    nums.dedup();
    // #393's rule: every building directory, the highest Version wins
    kernel_dir_with(&format!("{} (patched index)", repo.display()), &nums, sub, "linux", &|rel| {
        index_git(repo, index, &["show", &format!(":{rel}")])
    })
}

/// The directories of a git index holding `<pkg>.spec`: `SPECS/<pkg>` and
/// `SPECS/<n>/<pkg>`, unnumbered first, then by subrelease.
pub fn spec_copies_in_index(repo: &Path, index: &Path, pkg: &str) -> Result<Vec<String>, String> {
    let listing = index_git(repo, index, &["ls-files", "--", "SPECS/"])
        .ok_or_else(|| format!("{}: cannot list the index {}", repo.display(), index.display()))?;
    let file = format!("{pkg}/{pkg}.spec");
    let mut out: Vec<String> = Vec::new();
    let mut nums: Vec<String> = Vec::new();
    for l in listing.lines() {
        let Some(rest) = l.strip_prefix("SPECS/") else { continue };
        if rest == file {
            out.push(format!("SPECS/{pkg}"));
        } else if let Some((n, tail)) = rest.split_once('/') {
            if tail == file && !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
                nums.push(format!("SPECS/{n}/{pkg}"));
            }
        }
    }
    nums.sort();
    out.extend(nums);
    Ok(out)
}

/// [`single_spec_dir_with`] over a git index: for packages Photon builds
/// from exactly one copy at a subrelease (the installer).
pub fn spec_dir_in_index(repo: &Path, index: &Path, kind: &str, pkg: &str, sub: Option<u32>) -> Result<String, String> {
    let listing = index_git(repo, index, &["ls-files", "--", "SPECS/"])
        .ok_or_else(|| format!("{}: cannot list the index {}", repo.display(), index.display()))?;
    let mut nums: Vec<String> = listing
        .lines()
        .filter_map(|l| l.strip_prefix("SPECS/")?.split('/').next().map(str::to_string))
        .collect();
    nums.sort();
    nums.dedup();
    single_spec_dir_with(&format!("{} (patched index)", repo.display()), kind, &nums, pkg, sub, &|rel| {
        index_git(repo, index, &["show", &format!(":{rel}")])
    })
}

fn index_git(repo: &Path, index: &Path, args: &[&str]) -> Option<String> {
    let o = Command::new("git").arg("-C").arg(repo).env("GIT_INDEX_FILE", index).args(args).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).to_string())
}

/// The one directory among `SPECS/<pkg>` and `SPECS/<n>/<pkg>` whose
/// `<pkg>.spec` builds `sub` (its `%global build_if`; none means every
/// subrelease). A build_if with no subrelease to evaluate it is an error,
/// never a guess; `kind` names the package in messages.
fn single_spec_dir_with(
    what: &str,
    kind: &str,
    specs_entries: &[String],
    pkg: &str,
    sub: Option<u32>,
    read: &dyn Fn(&str) -> Option<String>,
) -> Result<String, String> {
    let mut nums: Vec<String> = specs_entries
        .iter()
        .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        .map(|n| format!("SPECS/{n}/{pkg}"))
        .collect();
    nums.sort();
    let mut hits = Vec::new();
    for d in std::iter::once(format!("SPECS/{pkg}")).chain(nums) {
        let spec = format!("{d}/{pkg}.spec");
        let Some(text) = read(&spec) else { continue };
        let builds = match (text.lines().find_map(|l| l.trim().strip_prefix("%global build_if").map(str::trim)), sub) {
            (None, _) => true,
            (Some(expr), Some(sub)) => crate::sync::eval_build_if(expr, sub)
                .ok_or_else(|| format!("{what}: {spec}: build_if '{expr}' is not a subrelease comparison"))?,
            (Some(expr), None) => {
                return Err(format!("{what}: {spec} builds only if '{expr}', and no photon-subrelease is known to decide it"))
            }
        };
        if builds {
            hits.push(d);
        }
    }
    let at = sub.map(|s| format!("subrelease {s}")).unwrap_or_else(|| "this tree".into());
    match hits.len() {
        1 => Ok(hits.remove(0)),
        n => Err(format!("{what}: {n} {kind} directories build {at} ({}); expected one", hits.join(", "))),
    }
}

/// Test fixture: 5.0 as vmware lays it out from subrelease 93 on (or as the
/// single-source variant #36 leaves it), with Release lines and the 6.12
/// specs' canister pin; build-config.json at subrelease `sub`.
#[cfg(test)]
pub fn test_sr93_tree(name: &str, single_source: bool, sub: u32) -> std::path::PathBuf {
    let d = crate::safepath::test_base().join(format!("shk-kdir93-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let put = |rel: &str, text: &str| {
        let p = d.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    let pin = "%define fips_canister_version 6.12.60-18.2.ph5\n";
    if single_source {
        // one spec for every subrelease: no build_if, Version by conditional
        for (f, r) in [("linux", 6), ("linux-esx", 7)] {
            put(
                &format!("SPECS/92/linux/{f}.spec"),
                &format!("Name: {f}\n%if 0%{{?photon_subrelease}} <= 90\nVersion: 6.1.196\n%else\nVersion: 6.12.123\n%endif\nRelease: {r}%{{?dist}}\n{pin}"),
            );
        }
        put("SPECS/90/linux/linux-rt.spec", "%global build_if %{photon_subrelease} <= 90\nName: linux-rt\n");
    } else {
        for (f, r) in [("linux", 6), ("linux-esx", 7)] {
            put(&format!("SPECS/90/linux/{f}.spec"), &format!("%global build_if %{{photon_subrelease}} <= 90\nName: {f}\nVersion: 6.1.196\nRelease: 3%{{?dist}}\n"));
            put(&format!("SPECS/92/linux/{f}.spec"), &format!("%global build_if %{{photon_subrelease}} >= 91\nName: {f}\nVersion: 6.12.123\nRelease: {r}%{{?dist}}\n{pin}"));
        }
    }
    put("SPECS/93/linux/linux.spec", "%global build_if %{photon_subrelease} >= 93\nName: linux\nVersion: 7.3.9\nRelease: 1%{?dist}\n");
    test_release_config(&d, sub);
    d
}

/// Test fixtures: a release tree's minimal build-config.json (subrelease and
/// dist tag), written only where the fixture has none.
#[cfg(test)]
pub fn test_release_config(tree: &Path, sub: u32) {
    let p = tree.join("build-config.json");
    if !p.exists() {
        std::fs::create_dir_all(tree).unwrap();
        std::fs::write(&p, format!("{{\"photon-build-param\": {{\"photon-subrelease\": \"{sub}\", \"photon-dist-tag\": \".ph5\"}}}}\n")).unwrap();
    }
}

/// The dist tag of a release tree, required: an rpm query or a NEVR built
/// with a guessed tag names a package no build produces.
pub fn dist_of(tree: &Path) -> Result<String, String> {
    tree_dist_tag(tree).ok_or_else(|| format!("{}/build-config.json has no photon-dist-tag", tree.display()))
}

/// The git branch a release tree tracks (`photon-branch`, e.g. "5.0").
pub fn branch_of(tree: &Path) -> Result<String, String> {
    let p = tree.join("build-config.json");
    let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", p.display()))?;
    v["photon-branch"]
        .as_str()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{} has no photon-branch", p.display()))
}

/// `photon-dist-tag` of a tree's build-config.json (".ph5").
pub fn tree_dist_tag(tree: &Path) -> Option<String> {
    let text = std::fs::read_to_string(tree.join("build-config.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v["photon-build-param"]["photon-dist-tag"].as_str().map(|s| s.trim().to_string()).filter(|s| s.starts_with('.') && s.len() > 1)
}

/// The dist tag a tree builds with (`photon-dist-tag` of its build-config.json).
pub fn dist_tag_of(tree: &Path) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(tree.join("build-config.json")).ok()?).ok()?;
    let d = v["photon-build-param"]["photon-dist-tag"].as_str()?.trim().to_string();
    (!d.is_empty()).then_some(d)
}

/// `photon-release-version` of a tree's build-config.json (`5.0`).
pub fn release_version_of(tree: &Path) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(tree.join("build-config.json")).ok()?).ok()?;
    let r = v["photon-build-param"]["photon-release-version"].as_str()?.trim().to_string();
    (!r.is_empty()).then_some(r)
}

/// `photon-subrelease` from a tree's build-config.json.
pub fn tree_subrelease(tree: &Path) -> Option<u32> {
    subrelease_in(&std::fs::read_to_string(tree.join("build-config.json")).ok()?)
}

/// The photon-subrelease of a build-config.json text.
pub fn subrelease_in(text: &str) -> Option<u32> {
    // Parsed as JSON, not scanned line by line: the scan needed the key on a
    // line of its own, so the same file written compactly read as "unknown".
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    match &v["photon-build-param"]["photon-subrelease"] {
        serde_json::Value::String(s) => s.trim().parse().ok(),
        serde_json::Value::Number(n) => n.as_u64().and_then(|n| u32::try_from(n).ok()),
        _ => None,
    }
}

/// Is `tree` a common tree (build.py, the package builder, common SPECS) or a
/// release tree? Read from its build-config.json: a common tree names the
/// release it builds (`release-branch-path`), a release tree names its common
/// tree (`common-branch-path`). None when it says neither or both - never a
/// guess, since the two are checked in opposite ways.
pub fn is_common_tree(tree: &Path) -> Option<bool> {
    let text = std::fs::read_to_string(tree.join("build-config.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    match (v.get("release-branch-path").is_some(), v.get("common-branch-path").is_some()) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_kernel_directory_is_the_one_whose_build_if_holds() {
        let d = crate::safepath::test_base().join(format!("shk-kdir-{}", std::process::id()));
        for (dir, b) in [("SPECS/90/linux", "%global build_if %{photon_subrelease} <= 90"), ("SPECS/91/linux", "%global build_if %{photon_subrelease} == 91"), ("SPECS/92/linux", "%global build_if %{photon_subrelease} >= 92")] {
            std::fs::create_dir_all(d.join(dir)).unwrap();
            std::fs::write(d.join(dir).join("linux.spec"), format!("{b}\nName: linux\n")).unwrap();
        }
        assert_eq!(kernel_dir(&d, Some(92)).unwrap(), "SPECS/92/linux");
        assert_eq!(kernel_dir(&d, Some(91)).unwrap(), "SPECS/91/linux");
        assert_eq!(kernel_dir(&d, Some(88)).unwrap(), "SPECS/90/linux");
        assert!(kernel_dir(&d, None).is_err());
        // a second directory claiming 92 is ambiguous, not a choice
        std::fs::create_dir_all(d.join("SPECS/linux")).unwrap();
        std::fs::write(d.join("SPECS/linux/linux.spec"), "Name: linux\n").unwrap();
        assert!(kernel_dir(&d, Some(92)).unwrap_err().contains("2 kernel directories"));
        let _ = std::fs::remove_dir_all(&d);
    }

    use super::*;

    /// A git repo whose HEAD has the stock 5.0 layout (6.1 in SPECS/90/linux
    /// for <= 90, 6.12 in SPECS/92/linux for >= 91), plus the index `index`
    /// with #36's layout (SPECS/90/linux/linux.spec gone, SPECS/92/linux for
    /// every subrelease).
    fn two_kernel_layouts(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let t = crate::safepath::test_base().join(format!("shk-kidx-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        for (d, b) in [("SPECS/90/linux", "<= 90"), ("SPECS/92/linux", ">= 91")] {
            std::fs::create_dir_all(t.join(d)).unwrap();
            std::fs::write(t.join(d).join("linux.spec"), format!("%global build_if %{{photon_subrelease}} {b}\nName: linux\n")).unwrap();
        }
        std::fs::write(t.join("SPECS/90/linux/linux-rt.spec"), "%global build_if %{photon_subrelease} <= 90\n").unwrap();
        let g = |a: &[&str], idx: Option<&Path>| {
            let mut c = Command::new("git");
            c.arg("-C").arg(&t).args(a);
            if let Some(i) = idx {
                c.env("GIT_INDEX_FILE", i);
            }
            assert!(c.status().unwrap().success(), "{a:?}");
        };
        g(&["init", "-q"], None);
        g(&["add", "-A"], None);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "stock"], None);
        let index = t.join(".git/shk-test-index");
        g(&["read-tree", "HEAD"], Some(&index));
        g(&["rm", "--cached", "-q", "SPECS/90/linux/linux.spec"], Some(&index));
        let single = t.join("single.spec");
        std::fs::write(&single, "Name: linux\n%if 0%{?photon_subrelease} <= 90\nVersion: 6.1.196\n%endif\n").unwrap();
        let blob = String::from_utf8(Command::new("git").arg("-C").arg(&t).args(["hash-object", "-w"]).arg(&single).output().unwrap().stdout).unwrap();
        g(&["update-index", "--cacheinfo", &format!("100644,{},SPECS/92/linux/linux.spec", blob.trim())], Some(&index));
        (t, index)
    }

    /// Gate 57: the sr90 equivalent ISO was refused with "no SPECS/90/linux/
    /// linux.spec in the patched tree" - the directory came from origin/5.0,
    /// where #36 has not removed it yet. Both layouts must resolve.
    #[test]
    fn the_kernel_directory_follows_the_patched_index_not_the_base() {
        let (t, index) = two_kernel_layouts("follow");
        // the stock layout, as the revision has it
        assert_eq!(kernel_dir_at(&t, "HEAD", Some(90)).unwrap(), "SPECS/90/linux");
        assert_eq!(kernel_dir_at(&t, "HEAD", Some(92)).unwrap(), "SPECS/92/linux");
        // #36's layout, as the patched index has it
        assert_eq!(kernel_dir_in_index(&t, &index, Some(90)).unwrap(), "SPECS/92/linux");
        assert_eq!(kernel_dir_in_index(&t, &index, Some(92)).unwrap(), "SPECS/92/linux");
        // the stock layout read from an index is the same answer as from the revision
        let stock = t.join(".git/shk-stock-index");
        assert!(Command::new("git").arg("-C").arg(&t).env("GIT_INDEX_FILE", &stock).args(["read-tree", "HEAD"]).status().unwrap().success());
        assert_eq!(kernel_dir_in_index(&t, &stock, Some(90)).unwrap(), "SPECS/90/linux");
        let _ = std::fs::remove_dir_all(&t);
    }

    /// The index answers with #393's rule: at 93 both SPECS/92/linux (6.12)
    /// and SPECS/93/linux (7.3) build linux, and the highest Version wins.
    #[test]
    fn the_patched_index_keeps_the_highest_version_rule() {
        let d = test_sr93_tree("idx", true, 93);
        let g = |a: &[&str], idx: Option<&Path>| {
            let mut c = Command::new("git");
            c.arg("-C").arg(&d).args(a);
            if let Some(i) = idx {
                c.env("GIT_INDEX_FILE", i);
            }
            assert!(c.status().unwrap().success(), "{a:?}");
        };
        g(&["init", "-q"], None);
        g(&["add", "-A"], None);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "sr93"], None);
        let index = d.join(".git/shk-idx93");
        g(&["read-tree", "HEAD"], Some(&index));
        assert_eq!(kernel_dir_in_index(&d, &index, Some(93)).unwrap(), "SPECS/93/linux");
        assert_eq!(kernel_dir_in_index(&d, &index, Some(92)).unwrap(), "SPECS/92/linux");
        assert_eq!(kernel_dir_in_index(&d, &index, Some(90)).unwrap(), "SPECS/92/linux");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Negative control: an index with no kernel spec for the subrelease is
    /// an error naming the patched index, never the base's directory.
    #[test]
    fn an_index_without_a_kernel_for_the_subrelease_is_refused() {
        let (t, index) = two_kernel_layouts("none");
        assert!(Command::new("git").arg("-C").arg(&t).env("GIT_INDEX_FILE", &index).args(["rm", "--cached", "-f", "-q", "SPECS/92/linux/linux.spec"]).status().unwrap().success());
        let e = kernel_dir_in_index(&t, &index, Some(90)).unwrap_err();
        assert!(e.contains("patched index") && e.contains("0 kernel directories build linux at subrelease 90"), "{e}");
        let _ = std::fs::remove_dir_all(&t);
    }

    use std::fs;
    #[test]
    fn from_subrelease_93_each_flavour_comes_from_its_highest_version() {
        for single in [false, true] {
            let d = test_sr93_tree(if single { "single" } else { "split" }, single, 93);
            let low = if single { "SPECS/92/linux" } else { "SPECS/90/linux" };
            // up to 92 one directory builds both flavours, as before
            for (sub, dir) in [(88, low), (90, low), (91, "SPECS/92/linux"), (92, "SPECS/92/linux")] {
                assert_eq!(kernel_dir(&d, Some(sub)).unwrap(), dir, "single={single} sr{sub}");
                assert_eq!(kernel_dirs(&d, Some(sub)).unwrap(), KernelDirs::same(&d.join(dir)), "single={single} sr{sub}");
            }
            // 93: linux 7.3.9 from SPECS/93, linux-esx 6.12.123 from SPECS/92
            assert_eq!(kernel_dir(&d, Some(93)).unwrap(), "SPECS/93/linux");
            assert_eq!(kernel_dir_for(&d, Some(93), "linux-esx").unwrap(), "SPECS/92/linux");
            let k = kernel_dirs(&d, Some(93)).unwrap();
            assert_eq!(k.spec("linux"), d.join("SPECS/93/linux/linux.spec"));
            assert_eq!(k.spec("linux-esx"), d.join("SPECS/92/linux/linux-esx.spec"));
            assert_eq!(k.distinct().len(), 2);
            // build.py builds every linux version: 6.12 from SPECS/92 and 7.3 from SPECS/93
            assert_eq!(
                k.building,
                vec![
                    ("linux".to_string(), d.join("SPECS/92/linux")),
                    ("linux".to_string(), d.join("SPECS/93/linux")),
                    ("linux-esx".to_string(), d.join("SPECS/92/linux")),
                ]
            );
            let nevrs = crate::build::kernel_flavour_nevrs(&k, Some(93));
            assert_eq!(
                nevrs,
                vec![
                    ("linux-".to_string(), "-6.12.123-6.".to_string()),
                    ("linux-".to_string(), "-7.3.9-1.".to_string()),
                    ("linux-esx-".to_string(), "-6.12.123-7.".to_string()),
                ]
            );
            // 92: one directory, both flavours, as before
            let k92 = kernel_dirs(&d, Some(92)).unwrap();
            assert_eq!(k92, KernelDirs::same(&d.join("SPECS/92/linux")));
            assert_eq!(crate::build::kernel_flavour_nevrs(&k92, Some(92)).len(), 2);
            // the canister pin: linux 7.3 has none, linux-esx 6.12 pins one
            assert_eq!(crate::build::kernel_canister_pins(&k, Some(93)), vec!["6.12.60-18.2.ph5".to_string()]);
            assert_eq!(crate::build::kernel_canister_pins(&k92, Some(92)), vec!["6.12.60-18.2.ph5".to_string()]);
            // the pin script's KDIR / KDIR_ESX
            assert_eq!(
                crate::buildexec::pin_kernel_dirs(&d, Some(93)).unwrap(),
                ("SPECS/93/linux".to_string(), "SPECS/92/linux".to_string())
            );
            assert_eq!(
                crate::buildexec::pin_kernel_dirs(&d, Some(92)).unwrap(),
                ("SPECS/92/linux".to_string(), "SPECS/92/linux".to_string())
            );
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    /// The canister kernel: from 93 on SPECS/92/linux (6.12, pins the
    /// canister) although SPECS/93/linux (7.3.9) is the highest linux; with
    /// one building directory the same answer as `kernel_dir`. Negative
    /// control: two building directories of which none pins a canister.
    #[test]
    fn the_canister_kernel_at_93_is_the_6_12_spec_not_the_highest_linux() {
        for single in [false, true] {
            let d = test_sr93_tree(if single { "can-single" } else { "can-split" }, single, 93);
            let low = if single { "SPECS/92/linux" } else { "SPECS/90/linux" };
            for (sub, dir) in [(90, low), (91, "SPECS/92/linux"), (92, "SPECS/92/linux"), (93, "SPECS/92/linux")] {
                assert_eq!(canister_kernel_dir(&d, Some(sub)).unwrap(), dir, "single={single} sr{sub}");
            }
            assert_eq!(kernel_dir(&d, Some(93)).unwrap(), "SPECS/93/linux", "the media's linux stays the highest");
            // the same in a git index
            let g = |a: &[&str], idx: Option<&Path>| {
                let mut c = Command::new("git");
                c.arg("-C").arg(&d).args(a);
                if let Some(i) = idx {
                    c.env("GIT_INDEX_FILE", i);
                }
                assert!(c.status().unwrap().success(), "{a:?}");
            };
            g(&["init", "-q"], None);
            g(&["add", "-A"], None);
            g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "sr93"], None);
            let index = d.join(".git/shk-canidx93");
            g(&["read-tree", "HEAD"], Some(&index));
            assert_eq!(canister_kernel_dir_in_index(&d, &index, Some(93)).unwrap(), "SPECS/92/linux");
            assert_eq!(canister_kernel_dir_in_index(&d, &index, Some(92)).unwrap(), "SPECS/92/linux");
            // negative control: no building directory pins a canister
            let spec = d.join("SPECS/92/linux/linux.spec");
            let text = std::fs::read_to_string(&spec).unwrap().replace("%define fips_canister_version 6.12.60-18.2.ph5\n", "");
            std::fs::write(&spec, text).unwrap();
            let e = canister_kernel_dir(&d, Some(93)).unwrap_err();
            assert!(e.contains("2 kernel directories build linux at subrelease 93") && e.contains("none pins a FIPS canister"), "{e}");
            // one building directory needs no pin
            assert_eq!(canister_kernel_dir(&d, Some(92)).unwrap(), "SPECS/92/linux");
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    /// The canister kernel follows the row: a linux-esx row (r11) keeps the
    /// 6.12 spec at 93 also when the 7.3.9 spec carries the opt-in canister73
    /// series (dcasota/photon fix/fips-canister-7.3, whose pin is a macro
    /// value and so no pin); a generic row (r13) takes 7.3.9, and refuses a
    /// 7.3.9 spec without a canister instead of falling back to 6.12.
    #[test]
    fn the_canister_kernel_follows_the_flavour_at_93() {
        let d = test_sr93_tree("can-flavour", false, 93);
        // negative control first: vmware's 7.3.9 spec has no canister
        let e = canister_kernel_dir_for(&d, Some(93), "linux").unwrap_err();
        assert!(e.contains("SPECS/93/linux/linux.spec") && e.contains("builds no FIPS canister"), "{e}");
        assert_eq!(canister_kernel_dir_for(&d, Some(93), "linux-esx").unwrap(), "SPECS/92/linux");
        std::fs::write(
            d.join("SPECS/93/linux/linux.spec"),
            "%global build_if %{photon_subrelease} >= 93\nName: linux\nVersion: 7.3.9\nRelease: 2%{?dist}\n%if 0%{?fips}\n%if 0%{?canister73_equivalent}\n%define fips_canister_version %{fips_canister73_override}\n%endif\n%endif\n",
        )
        .unwrap();
        assert_eq!(canister_kernel_dir_for(&d, Some(93), "linux").unwrap(), "SPECS/93/linux", "r13");
        assert_eq!(canister_kernel_dir_for(&d, Some(93), "linux-esx").unwrap(), "SPECS/92/linux", "r11");
        assert_eq!(canister_kernel_dir(&d, Some(93)).unwrap(), "SPECS/92/linux", "a macro-valued pin is no pin");
        // below 93 one directory serves both flavours
        assert_eq!(canister_kernel_dir_for(&d, Some(92), "linux").unwrap(), "SPECS/92/linux");
        // the same in a git index
        let g = |a: &[&str], idx: Option<&Path>| {
            let mut c = Command::new("git");
            c.arg("-C").arg(&d).args(a);
            if let Some(i) = idx {
                c.env("GIT_INDEX_FILE", i);
            }
            assert!(c.status().unwrap().success(), "{a:?}");
        };
        g(&["init", "-q"], None);
        g(&["add", "-A"], None);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "sr93"], None);
        let index = d.join(".git/shk-canidx93f");
        g(&["read-tree", "HEAD"], Some(&index));
        assert_eq!(canister_kernel_dir_in_index_for(&d, &index, Some(93), "linux").unwrap(), "SPECS/93/linux");
        assert_eq!(canister_kernel_dir_in_index_for(&d, &index, Some(93), "linux-esx").unwrap(), "SPECS/92/linux");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn two_kernel_directories_at_one_version_or_an_unreadable_one_are_refused() {
        let d = test_sr93_tree("tie", false, 93);
        std::fs::write(d.join("SPECS/93/linux/linux.spec"), "%global build_if %{photon_subrelease} >= 93\nName: linux\nVersion: 6.12.123\n").unwrap();
        let e = kernel_dir(&d, Some(93)).unwrap_err();
        assert!(e.contains("2 kernel directories build linux at subrelease 93") && e.contains("both at 6.12.123"), "{e}");
        assert!(kernel_dirs(&d, Some(93)).is_err());
        std::fs::write(d.join("SPECS/93/linux/linux.spec"), "%global build_if %{photon_subrelease} >= 93\nName: linux\nVersion: %{kver}\n").unwrap();
        let e = kernel_dir(&d, Some(93)).unwrap_err();
        assert!(e.contains("no readable Version"), "{e}");
        // linux-esx is not affected by linux's tie
        assert_eq!(kernel_dir_for(&d, Some(93), "linux-esx").unwrap(), "SPECS/92/linux");
        // 92 still has one directory: no Version needed
        assert_eq!(kernel_dir(&d, Some(92)).unwrap(), "SPECS/92/linux");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_kernel_directory_at_a_revision_follows_the_same_rule() {
        let d = test_sr93_tree("git", false, 93);
        let g = |args: &[&str]| {
            let o = std::process::Command::new("git").arg("-C").arg(&d).args(args).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        g(&["init", "-q"]);
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "fixture"]);
        assert_eq!(kernel_dir_at(&d, "HEAD", Some(93)).unwrap(), "SPECS/93/linux");
        assert_eq!(kernel_dir_at(&d, "HEAD", Some(92)).unwrap(), "SPECS/92/linux");
        assert_eq!(kernel_dir_at(&d, "HEAD", Some(90)).unwrap(), "SPECS/90/linux");
        let _ = std::fs::remove_dir_all(&d);
    }


    #[test]
    fn a_tree_says_whether_it_is_common_or_a_release() {
        let d = crate::safepath::test_base().join(format!("shk-treekind-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let w = |s: &str| fs::write(d.join("build-config.json"), s).unwrap();
        w(r#"{"release-branch-path": "../5.0", "photon-build-param": {}}"#);
        assert_eq!(is_common_tree(&d), Some(true));
        w(r#"{"common-branch-path": "../common", "photon-build-param": {"photon-subrelease": "92"}}"#);
        assert_eq!(is_common_tree(&d), Some(false));
        w(r#"{"photon-build-param": {}}"#);
        assert_eq!(is_common_tree(&d), None);
        w(r#"{"release-branch-path": "a", "common-branch-path": "b"}"#);
        assert_eq!(is_common_tree(&d), None);
        let _ = fs::remove_dir_all(&d);
    }
    use std::path::PathBuf;

    const SKELETON: &str = "\
Summary:        Kernel
Name:           linux
%if 0%{?photon_subrelease} <= 90
Version:        6.1.183
%else
Version:        6.12.109
%endif
Source990:      linux-6.1.inc
Source991:      linux-6.12.inc

%if 0%{?photon_subrelease} <= 90
%include %{SOURCE990}
%else
%include %{SOURCE991}
%endif

%ifarch x86_64
%if 0%{?photon_subrelease} >= 92
BuildRequires:  gcc >= 12.5
%endif
%endif
";

    fn fixture(tag: &str) -> PathBuf {
        let d = crate::safepath::test_base().join(format!("shk-resolve-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("linux.spec"), SKELETON).unwrap();
        fs::write(
            d.join("linux-6.1.inc"),
            "Release:        3%{?acvp_build:.acvp}%{?dist}\n%define fips_canister_version 5.0.0-6.1.75-2%{?dist}-secure\n",
        )
        .unwrap();
        fs::write(
            d.join("linux-6.12.inc"),
            "Release:        4%{?acvp_build:.acvp}%{?dist}\nSource55: license.txt\n%include %{SOURCE55}\n",
        )
        .unwrap();
        fs::write(d.join("license.txt"), "License:        GPLv2\n").unwrap();
        d
    }

    #[test]
    fn each_subrelease_reads_its_own_kernel() {
        let d = fixture("kernels");
        let read = dir_reader(&d);
        let old = resolve(&read, "linux.spec", Some(90)).unwrap();
        assert_eq!(field(&old, "Version:").unwrap(), "6.1.183");
        assert!(field(&old, "Release:").unwrap().starts_with("3%"));
        assert!(old.contains("5.0.0-6.1.75-2"), "{old}");
        assert!(!old.contains("6.12.109"), "{old}");

        let new = resolve(&read, "linux.spec", Some(92)).unwrap();
        assert_eq!(field(&new, "Version:").unwrap(), "6.12.109");
        assert!(field(&new, "Release:").unwrap().starts_with("4%"));
        // nested include, reached through a Source tag of the included file
        assert_eq!(field(&new, "License:").unwrap(), "GPLv2");
        let _ = fs::remove_dir_all(&d);
    }

    /// Only subrelease comparisons are decided; the arch conditional around
    /// one stays for rpm, and the decided one disappears inside it.
    #[test]
    fn other_conditionals_are_left_to_rpm() {
        let d = fixture("arch");
        let read = dir_reader(&d);
        let at91 = resolve(&read, "linux.spec", Some(91)).unwrap();
        assert!(at91.contains("%ifarch x86_64\n%endif\n"), "{at91}");
        assert!(!at91.contains("gcc >= 12.5"), "{at91}");
        let at92 = resolve(&read, "linux.spec", Some(92)).unwrap();
        assert!(
            at92.contains("%ifarch x86_64\nBuildRequires:  gcc >= 12.5\n%endif\n"),
            "{at92}"
        );
        let _ = fs::remove_dir_all(&d);
    }

    /// A spec without subrelease conditionals or includes reads unchanged, so
    /// the resolver is safe for every spec, not only the kernel.
    #[test]
    fn a_plain_spec_is_unchanged() {
        let d = crate::safepath::test_base().join(format!("shk-resolve-plain-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let text = "Name:           aide\nVersion:        0.18\nRelease:        3%{?dist}\n%ifarch x86_64\nPatch0: a.patch\n%else\nPatch1: b.patch\n%endif\n";
        fs::write(d.join("aide.spec"), text).unwrap();
        assert_eq!(
            resolve(&dir_reader(&d), "aide.spec", Some(92)).unwrap(),
            text
        );
        let _ = fs::remove_dir_all(&d);
    }

    /// An include that cannot be read stays a line rather than vanishing, so
    /// a reader looking for a field finds nothing instead of a wrong value.
    #[test]
    fn an_unreadable_include_is_kept() {
        let d = crate::safepath::test_base().join(format!("shk-resolve-missing-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("x.spec"), "Source7: gone.inc\n%include %{SOURCE7}\n").unwrap();
        let got = resolve(&dir_reader(&d), "x.spec", Some(92)).unwrap();
        assert!(got.contains("%include %{SOURCE7}"), "{got}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_subrelease_comes_from_build_config() {
        let d = crate::safepath::test_base().join(format!("shk-resolve-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("build-config.json"),
            "{\n  \"photon-build-param\": {\n    \"photon-subrelease\": \"92\",\n    \"photon-mainline\": \"92\"\n  }\n}\n",
        )
        .unwrap();
        assert_eq!(tree_subrelease(&d), Some(92));
        assert_eq!(tree_subrelease(&d.join("nowhere")), None);
        let _ = fs::remove_dir_all(&d);
    }

    /// The index reader sees a patch applied with `git apply --cached`, which
    /// is how the kernel NEVR is read before a build without a checkout.
    #[test]
    fn the_index_reader_sees_a_cached_patch() {
        let d = crate::safepath::test_base().join(format!("shk-resolve-git-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("SPECS/linux")).unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&d)
                .args(args)
                .output()
                .unwrap();
            assert!(
                ok.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&ok.stderr)
            );
        };
        git(&["init", "-q"]);
        fs::write(
            d.join("SPECS/linux/linux.spec"),
            "Name: linux\nVersion: 6.12.109\nSource1: a.inc\n%include %{SOURCE1}\n",
        )
        .unwrap();
        fs::write(d.join("SPECS/linux/a.inc"), "Release: 3%{?dist}\n").unwrap();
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
        let patch = d.join("bump.patch");
        fs::write(
            &patch,
            "--- a/SPECS/linux/a.inc\n+++ b/SPECS/linux/a.inc\n@@ -1 +1 @@\n-Release: 3%{?dist}\n+Release: 4%{?dist}\n",
        )
        .unwrap();
        let index = d.join("tmp-index");
        let with_index = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&d)
                .env("GIT_INDEX_FILE", &index)
                .args(args)
                .output()
                .unwrap();
            assert!(
                ok.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&ok.stderr)
            );
        };
        with_index(&["read-tree", "HEAD"]);
        with_index(&["apply", "--cached", &patch.to_string_lossy()]);
        let read = git_reader(&d, "", "SPECS/linux", Some(&index));
        let got = resolve(&read, "linux.spec", Some(92)).unwrap();
        assert_eq!(field(&got, "Release:").unwrap(), "4%{?dist}");
        let head = git_reader(&d, "HEAD", "SPECS/linux", None);
        assert_eq!(
            field(&resolve(&head, "linux.spec", Some(92)).unwrap(), "Release:").unwrap(),
            "3%{?dist}"
        );
        let _ = fs::remove_dir_all(&d);
    }
}
