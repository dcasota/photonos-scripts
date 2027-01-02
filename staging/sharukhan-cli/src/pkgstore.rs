//! The package store: built RPM sets shared between build roots, addressed
//! by their inputs.
//!
//! The gate builds ISOs in separate roots (mainline, `work/sr<n>-root`,
//! `work/baseline-sr<n>-root`), and each root rebuilds what a PR or the base
//! changed. The same package at the same inputs used to be compiled once per
//! root: gate 59's sr91 spent 2 h 56 min on llvm alone.
//!
//! **The key is input-addressed (Nix-style), not byte-addressed.** Two
//! rpmbuild runs of identical inputs never give identical bytes (BUILDTIME,
//! build host), so a key over dependency bytes would break at the first
//! locally rebuilt package and everything built on top of it. A package's key
//! is the sha256 of the text of its inputs:
//!
//! - the spec directory as the subrelease selects it, by content (spec, the
//!   `.inc` files and local Sources/Patches; remote Sources are pinned by the
//!   spec's own `sha512` lines);
//! - the rpmbuild macros the package builder passes (`dist`,
//!   `photon_release_version`, `with_check`). The macros that differ between
//!   roots and runs - `photon_subrelease`, `photon_build_number`, `phvcs` -
//!   are keyed by value when the spec directory mentions them (outside the
//!   builder's `build_if` selector line) or when a macro file in the build
//!   root might (a local RPM shipping rpm macros that mention them, or any
//!   published one, whose payload is not read); otherwise as "not read";
//! - the package's `pkg-build-options` entry, the common build parameters
//!   that reach a package build, the package builder's code, and the builder
//!   image digest;
//! - **every RPM that can be installed into the build sandbox**: for one that
//!   sharukhan filed or placed in this stage (the provenance ledger
//!   `stage/.sharukhan-pkg-provenance.tsv`, checked against the file's
//!   sha256), that package's own input key - recursively, so a dependency
//!   rebuilt from identical inputs in two roots gives its dependents identical
//!   keys; for every other RPM (built before the store existed, seeded,
//!   published), its sha256.
//!
//! "Can be installed" is a superset of what tdnf installs, so the key can
//! only be stricter than necessary, never miss an input. It is the closure,
//! over the RPM headers, of the spec's BuildRequires, the toolchain every
//! sandbox installs (`listToolChainRPMsToInstall`, build-essential) and
//! every requires/recommends edge, with every version of every provider, plus
//! every package that obsoletes or supplements a member. The candidates are
//! the repositories the builder enables for that package: the stage (the
//! `local` repo) always; the published snapshot (`packages-snapshot`, the
//! subrelease's `snapshot-<n>-latest` list) in the core-toolchain and
//! toolchain stages and for `ExtraBuildRequires`; the full published repo
//! (`packages`) for versioned BuildRequires and `ExtraBuildRequiresSansSnapshot`.
//! A published RPM is identified by the sha256 its repository metadata
//! records; a repository whose metadata cannot be read, or that records no
//! sha256, makes the package unshareable, and the log says so.
//!
//! **When a key is computed.** Before a make, a package is looked up only
//! when no other package this make builds produces a name in its closure
//! (otherwise its sandbox would see RPMs that do not exist yet). After the
//! make, a freshly built package is filed under the key computed from the
//! stage as its sandbox saw it: its own outputs left out. Times never decide
//! that (a build renamed into the stage keeps its mtime). Each make records
//! the stage as it begins (every RPM's inode, size and mtime, and where the
//! package builder's PackageUtils and PackageManager logs end). A closure
//! member not as it was then must have been built in that make, by a build
//! the builder's log shows done before this one started, in a make that
//! built one package at a time, and not rebuilt after; else nothing is
//! filed. Lookups repeat in
//! rounds, so a reused toolchain package makes its dependents ready.
//!
//! **Every file the build writes.** An entry holds what the build's log
//! names in its `Wrote:` lines: the binary RPMs, the debuginfo RPMs when
//! build-dbginfo-rpm or its list asks for them, and the SRPM (as
//! `SRPMS/<spec>-<version>.src.rpm`) when build-src-rpm is on. The switches
//! are keyed (`outputs`) and recorded in `outputs.tsv`; an entry lacking a
//! file they require is a miss, and a build that did not write one is not
//! filed.
//!
//! **What the sandbox really had.** Before filing, the build's installed set
//! as the package builder lists it (`tdnf list --installed -j`, at info with
//! the package-builder-inputs-at-info fixup) must be closure members by
//! NEVRA, each the version the key resolves for its name (the newest in the
//! highest-priority repository holding it), and a package the base
//! sandbox (`stage/images/sandboxBase`, made once) holds must carry the
//! header digest of the stage RPM of that NEVRA. An unrecorded list, or any
//! mismatch, files nothing.
//!
//! **Shelves.** Entries live under `sr<photon_subrelease>/<spec>/<key>`: the
//! newest [`KEEP_PER_SPEC`] per spec and shelf are kept, the byte bound is
//! over the whole store, and entries are copies, never hard links.
//!
//! **Consistency within a root.** A reused package is the stored RPMs,
//! placed into `stage/RPMS` and recorded in the provenance ledger under the
//! key; every later build in that root installs those bytes and keys them
//! by that key. A file replaced later no longer matches the recorded sha256
//! and counts by its own bytes again.
//!
//! **Never shared:** kernel and canister packages (the kernel store and the
//! kernel slot keep their classes apart), and everything under a builder that
//! is the host (no image digest).
//!
//! Layout: `<work>/.sharukhan-pkg-store/<release>/<spec>/<key>/` with
//! `inputs.tsv` (the key's text), `origin.tsv` (root, run, time),
//! `manifest.tsv` (rel \t sha256) and `rpms/<arch>/<file>`. An entry is
//! written into `.tmp/` and renamed into place; one without a manifest is not
//! an entry. Every placed file is hashed against the manifest; a mismatch
//! discards the entry and the package is built. The newest
//! [`KEEP_PER_SPEC`] entries of each spec are kept, and the store's own bytes
//! (files no stage links any more) are held under the smaller of
//! SHARUKHAN_PKG_STORE_MAX_GB (default [`DEFAULT_MAX_GB`] GiB) and
//! [`FREE_SHARE_PCT`] % of the free space; below [`MIN_FREE_GB`] GB free
//! nothing is filed, and every make prunes the store as it opens it.
//! `SHARUKHAN_PKG_STORE=off` turns it off.

use crate::rpmhdr::Hdr;
use crate::sha256;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::SystemTime;

pub const STORE_DIR: &str = ".sharukhan-pkg-store";
/// The stage's record of which RPMs the store filed or placed, under which key.
pub const PROVENANCE: &str = ".sharukhan-pkg-provenance.tsv";
const SCHEMA: &str = "2";
pub const KEEP_PER_SPEC: usize = 3;
/// The store's own bytes (files no stage shares by hard link) are pruned,
/// oldest entry first, beyond SHARUKHAN_PKG_STORE_MAX_GB or this many GiB.
pub const DEFAULT_MAX_GB: u64 = 10;
/// ... and beyond this share (%) of the free space at filing time.
pub const FREE_SHARE_PCT: u64 = 15;
/// Below this much free space (GB) on its filesystem nothing is filed: the
/// gate's own build headroom.
pub const MIN_FREE_GB: u64 = 60;
/// Old primary metadata files kept in `.remote` besides the current one.
pub const KEEP_REMOTE: usize = 2;
/// The macros the package builder passes that differ between roots and runs.
pub const VARIANT_MACROS: &[&str] = &["photon_subrelease", "photon_build_number", "phvcs"];

/// `SHARUKHAN_PKG_STORE`: unset or anything but off/0/no/false is on.
pub fn enabled(v: Option<&str>) -> bool {
    !matches!(
        v.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("off" | "0" | "no" | "false")
    )
}

pub fn enabled_env() -> bool {
    enabled(std::env::var("SHARUKHAN_PKG_STORE").ok().as_deref())
}

pub fn store_root(work: &Path, release: &str) -> PathBuf {
    work.join(STORE_DIR).join(release)
}

fn short(k: &str) -> &str {
    &k[..k.len().min(12)]
}

// ---------------------------------------------------------------------------
// candidates and the closure
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Repo {
    Local,
    Snapshot,
    Packages,
    /// the same repositories as tdnf reads them with
    /// `--releasever=<photon-release-version-to-consume>`
    SnapshotC,
    PackagesC,
}

impl Repo {
    fn as_str(self) -> &'static str {
        match self {
            Repo::Local => "local",
            Repo::Snapshot => "snapshot",
            Repo::Packages => "packages",
            Repo::SnapshotC => "snapshot@consume",
            Repo::PackagesC => "packages@consume",
        }
    }
}

/// One RPM a sandbox could install.
#[derive(Debug, Clone)]
pub struct Cand {
    pub repo: Repo,
    /// `<arch>/<file>` under stage/RPMS for a local one, the location for a published one
    pub rel: String,
    pub hdr: Hdr,
    /// the published sha256; None for a local file (hashed on use)
    pub sha: Option<String>,
    pub path: Option<PathBuf>,
}

impl Cand {
    fn file(&self) -> &str {
        self.rel.rsplit('/').next().unwrap_or(&self.rel)
    }
}

/// Header cache and file hashes, for one sharukhan process.
#[derive(Default)]
pub struct Session {
    hdrs: HashMap<PathBuf, (u64, SystemTime, Hdr)>,
    shas: HashMap<PathBuf, (u64, SystemTime, String)>,
    macro_reads: HashMap<String, BTreeSet<String>>,
}

fn stamp(p: &Path) -> Option<(u64, SystemTime)> {
    let m = fs::metadata(p).ok()?;
    Some((m.len(), m.modified().ok()?))
}

impl Session {
    fn hdr(&mut self, p: &Path) -> Result<Hdr, String> {
        let st = stamp(p).ok_or_else(|| format!("{}: unreadable", p.display()))?;
        if let Some((l, t, h)) = self.hdrs.get(p) {
            if (*l, *t) == st {
                return Ok(h.clone());
            }
        }
        let h = crate::rpmhdr::read(p)?;
        self.hdrs.insert(p.to_path_buf(), (st.0, st.1, h.clone()));
        Ok(h)
    }

    pub fn sha(&mut self, p: &Path) -> Result<String, String> {
        let st = stamp(p).ok_or_else(|| format!("{}: unreadable", p.display()))?;
        if let Some((l, t, h)) = self.shas.get(p) {
            if (*l, *t) == st {
                return Ok(h.clone());
            }
        }
        let h = sha256::file(p)?;
        self.shas.insert(p.to_path_buf(), (st.0, st.1, h.clone()));
        Ok(h)
    }

    /// Which of [`VARIANT_MACROS`] a local RPM's macro files mention.
    fn macros_read_by(&mut self, p: &Path, sha: &str) -> BTreeSet<String> {
        if let Some(s) = self.macro_reads.get(sha) {
            return s.clone();
        }
        let text = macro_text(
            p,
            &["rpm2cpio"],
            &[
                "cpio",
                "-i",
                "--quiet",
                "--to-stdout",
                "./usr/lib/rpm/*macros*",
                "./usr/lib/rpm/macros.d/*",
                "./etc/rpm/*",
            ],
        );
        let set: BTreeSet<String> = match text {
            // unreadable: assume it reads every one
            None => VARIANT_MACROS.iter().map(|s| s.to_string()).collect(),
            Some(t) => VARIANT_MACROS
                .iter()
                .filter(|m| t.contains(*m))
                .map(|s| s.to_string())
                .collect(),
        };
        self.macro_reads.insert(sha.to_string(), set.clone());
        set
    }
}

/// The text of an RPM's macro files: `unpack <rpm>` (rpm2cpio) into
/// `extract` (cpio), each by its argument vector. None unless both succeed:
/// a failed or partial read says nothing about what the files mention.
fn macro_text(p: &Path, unpack: &[&str], extract: &[&str]) -> Option<String> {
    use std::process::{Command, Stdio};
    let mut src = Command::new(unpack.first()?)
        .args(&unpack[1..])
        .arg(p)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let out = Command::new(extract.first()?)
        .args(&extract[1..])
        .stdin(src.stdout.take()?)
        .stderr(Stdio::null())
        .output();
    let unpacked = src.wait().ok()?.success();
    let out = out.ok()?;
    (unpacked && out.status.success()).then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Every RPM under `stage/RPMS`, header read.
pub fn stage_cands(s: &mut Session, stage: &Path) -> Result<Vec<Cand>, String> {
    let root = stage.join("RPMS");
    let mut v = Vec::new();
    for p in crate::build::find_files_rec(&root, "", ".rpm") {
        let Ok(rel) = p
            .strip_prefix(&root)
            .map(|r| r.to_string_lossy().into_owned())
        else {
            continue;
        };
        if rel.starts_with('.') || rel.contains("/.") {
            continue;
        }
        let hdr = s.hdr(&p)?;
        v.push(Cand {
            repo: Repo::Local,
            rel,
            hdr,
            sha: None,
            path: Some(p),
        });
    }
    v.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(v)
}

/// `name=version-release.dist` lines of a snapshot list.
pub fn parse_snapshot(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(a, b)| (a.trim().to_string(), b.trim().to_string()))
        .collect()
}

fn unxml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let pat = format!(" {name}=\"");
    let i = tag.find(&pat)? + pat.len();
    let j = tag[i..].find('"')? + i;
    Some(unxml(&tag[i..j]))
}

fn elem(body: &str, name: &str) -> Option<String> {
    let open = format!("<{name}");
    let i = body.find(&open)?;
    let gt = body[i..].find('>')? + i + 1;
    let close = format!("</{name}>");
    let j = body[gt..].find(&close)? + gt;
    Some(unxml(body[gt..j].trim()))
}

fn entries(body: &str, section: &str) -> Vec<String> {
    let (open, close) = (format!("<rpm:{section}>"), format!("</rpm:{section}>"));
    let Some(i) = body.find(&open) else {
        return Vec::new();
    };
    let Some(j) = body[i..].find(&close) else {
        return Vec::new();
    };
    body[i..i + j]
        .split("<rpm:entry")
        .skip(1)
        .filter_map(|e| attr(e, "name"))
        .collect()
}

/// A repository's primary metadata as candidates. A package with no sha256
/// checksum is an Err for the whole repository: its RPMs could not be
/// identified. With `snapshot`, a package whose name the list pins to another
/// version is left out (names the list does not know stay: a superset).
pub fn parse_primary(
    xml: &str,
    repo: Repo,
    snapshot: Option<&BTreeMap<String, String>>,
) -> Result<Vec<Cand>, String> {
    let mut out = Vec::new();
    for chunk in xml.split("<package ").skip(1) {
        let body = chunk.split("</package>").next().unwrap_or(chunk);
        let name = elem(body, "name").ok_or("a package without <name>")?;
        let arch = elem(body, "arch").unwrap_or_default();
        if arch == "src" {
            continue;
        }
        let vtag = body
            .find("<version")
            .map(|i| &body[i..i + body[i..].find('>').unwrap_or(0)])
            .unwrap_or("");
        let (ver, rel) = (
            attr(vtag, "ver").unwrap_or_default(),
            attr(vtag, "rel").unwrap_or_default(),
        );
        let epoch = attr(vtag, "epoch")
            .and_then(|e| e.parse().ok())
            .filter(|e| *e > 0);
        let ctag_at = body
            .find("<checksum")
            .ok_or_else(|| format!("{name}: no checksum in the metadata"))?;
        let ctag = &body[ctag_at..];
        if attr(&ctag[..ctag.find('>').unwrap_or(0)], "type").as_deref() != Some("sha256") {
            return Err(format!("{name}: the metadata records no sha256 checksum"));
        }
        let sha = elem(ctag, "checksum")
            .filter(|h| h.len() == 64)
            .ok_or_else(|| format!("{name}: malformed checksum"))?;
        let loc = body
            .find("<location")
            .and_then(|i| attr(&body[i..i + body[i..].find('>').unwrap_or(0)], "href"))
            .unwrap_or_default();
        if let Some(snap) = snapshot {
            if let Some(pinned) = snap.get(&name) {
                if *pinned != format!("{ver}-{rel}") {
                    continue;
                }
            }
        }
        let files: Vec<String> = body
            .split("<file")
            .skip(1)
            .filter(|f| !f.starts_with(" type=\"dir\""))
            .filter_map(|f| Some(unxml(f[f.find('>')? + 1..f.find("</file>")?].trim())))
            .collect();
        let hdr = Hdr {
            name,
            epoch,
            version: ver,
            release: rel,
            arch,
            sourcerpm: elem(body, "rpm:sourcerpm").filter(|x| !x.is_empty()),
            provides: entries(body, "provides"),
            requires: entries(body, "requires"),
            obsoletes: entries(body, "obsoletes"),
            recommends: entries(body, "recommends"),
            supplements: entries(body, "supplements"),
            files,
            // the payload is not read: whatever it ships may mention any macro
            ships_macros: true,
            // the metadata carries the file's checksum, not the header's
            header_sha256: String::new(),
        };
        out.push(Cand {
            repo,
            rel: loc,
            hdr,
            sha: Some(sha),
            path: None,
        });
    }
    Ok(out)
}

pub struct Pool {
    cands: Vec<Rc<Cand>>,
    by_prov: HashMap<String, Vec<usize>>,
    by_file: HashMap<String, Vec<usize>>,
    obsoleters: HashMap<String, Vec<usize>>,
    supplementers: HashMap<String, Vec<usize>>,
}

/// The name part of a dependency token (`foo >= 1` is read as `foo`).
fn requirement_names(dep: &str) -> Vec<String> {
    let d = dep.trim();
    if d.starts_with('(') {
        // a rich dependency: every name in it, a superset
        return d
            .split(|c: char| c.is_whitespace() || c == '(' || c == ')')
            .filter(|t| !t.is_empty())
            .filter(|t| {
                !matches!(
                    *t,
                    "and" | "or" | "if" | "else" | "with" | "without" | "unless"
                )
            })
            .filter(|t| {
                !t.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '<' | '>' | '='))
            })
            .map(str::to_string)
            .collect();
    }
    let n = d.split_whitespace().next().unwrap_or("");
    if n.is_empty() || n.starts_with("rpmlib(") {
        return Vec::new();
    }
    vec![n.to_string()]
}

impl Pool {
    pub fn new(cands: Vec<Rc<Cand>>) -> Pool {
        let mut p = Pool {
            cands: Vec::with_capacity(cands.len()),
            by_prov: HashMap::new(),
            by_file: HashMap::new(),
            obsoleters: HashMap::new(),
            supplementers: HashMap::new(),
        };
        for c in cands {
            p.push(c);
        }
        p
    }

    /// Index one more candidate (an RPM a lookup placed).
    pub fn push(&mut self, c: Rc<Cand>) {
        let i = self.cands.len();
        self.cands.push(c);
        let p = self;
        {
            let c = p.cands[i].clone();
            let h = &c.hdr;
            p.by_prov.entry(h.name.clone()).or_default().push(i);
            for pr in &h.provides {
                for n in requirement_names(pr) {
                    p.by_prov.entry(n).or_default().push(i);
                }
            }
            for f in &h.files {
                p.by_file.entry(f.clone()).or_default().push(i);
            }
            for o in &h.obsoletes {
                for n in requirement_names(o) {
                    p.obsoleters.entry(n).or_default().push(i);
                }
            }
            for s in &h.supplements {
                for n in requirement_names(s) {
                    p.supplementers.entry(n).or_default().push(i);
                }
            }
        }
    }

    fn providers(&self, req: &str) -> Vec<usize> {
        let mut v = self.by_prov.get(req).cloned().unwrap_or_default();
        if req.starts_with('/') {
            v.extend(self.by_file.get(req).cloned().unwrap_or_default());
        }
        v
    }
}

#[derive(Debug, Default)]
pub struct Closure {
    pub members: Vec<usize>,
    /// package names of the members
    pub names: BTreeSet<String>,
    /// requirements nothing in the pool provides
    pub unresolved: BTreeSet<String>,
    /// every requirement name the closure asked for
    pub requirements: BTreeSet<String>,
    /// every name a member provides (its own name included)
    pub provided: BTreeSet<String>,
}

/// Everything installable from `seeds` over `pool`: see the module doc.
#[cfg(test)]
pub fn closure(pool: &Pool, seeds: &[String]) -> Closure {
    closure_skipping(pool, seeds, None)
}

/// [`closure`], leaving out every candidate of the source RPM `skip` (a
/// spec's own outputs, which do not exist while it builds).
pub fn closure_skipping(pool: &Pool, seeds: &[String], skip: Option<&str>) -> Closure {
    let mut seen: Vec<bool> = pool
        .cands
        .iter()
        .map(|c| skip.is_some() && c.hdr.sourcerpm.as_deref() == skip)
        .collect();
    let mut out = Closure::default();
    let reqs: VecDeque<String> = seeds.iter().flat_map(|s| requirement_names(s)).collect();
    let mut asked = BTreeSet::new();
    let mut reqs = reqs;
    let add = |i: usize, seen: &mut Vec<bool>, out: &mut Closure, reqs: &mut VecDeque<String>| {
        if seen[i] {
            return;
        }
        seen[i] = true;
        out.members.push(i);
        let h = &pool.cands[i].hdr;
        out.names.insert(h.name.clone());
        out.provided.insert(h.name.clone());
        for pr in &h.provides {
            out.provided.extend(requirement_names(pr));
        }
        for r in h.requires.iter().chain(&h.recommends) {
            reqs.extend(requirement_names(r));
        }
        // whatever obsoletes or supplements it can be pulled in beside it
        reqs.push_back(format!("\u{1}{}", h.name));
        for pr in &h.provides {
            for n in requirement_names(pr) {
                reqs.push_back(format!("\u{2}{n}"));
            }
        }
    };
    while let Some(r) = reqs.pop_front() {
        if !asked.insert(r.clone()) {
            continue;
        }
        let found = if let Some(n) = r.strip_prefix('\u{1}') {
            let mut v = pool.obsoleters.get(n).cloned().unwrap_or_default();
            v.extend(pool.supplementers.get(n).cloned().unwrap_or_default());
            v
        } else if let Some(n) = r.strip_prefix('\u{2}') {
            pool.supplementers.get(n).cloned().unwrap_or_default()
        } else {
            out.requirements.insert(r.clone());
            let v = pool.providers(&r);
            if v.is_empty() {
                out.unresolved.insert(r.clone());
            }
            v
        };
        for i in found {
            add(i, &mut seen, &mut out, &mut reqs);
        }
    }
    out.members.sort();
    out
}

// ---------------------------------------------------------------------------
// what a package is built with
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    CoreToolchain,
    Toolchain,
    Packages,
}

impl Stage {
    pub fn parse(s: &str) -> Stage {
        match s {
            "core" => Stage::CoreToolchain,
            "toolchain" => Stage::Toolchain,
            _ => Stage::Packages,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Stage::CoreToolchain => "core_toolchain",
            Stage::Toolchain => "toolchain",
            Stage::Packages => "packages",
        }
    }
}

/// One spec the package builder builds, as its SpecData reads it.
#[derive(Debug, Clone)]
pub struct SpecPlan {
    pub spec: String,
    /// version-release.dist, as SpecData names it
    pub version: String,
    pub dir: PathBuf,
    pub stage: Stage,
    /// versioned BuildRequires (installed from local + snapshot + packages)
    pub strict: bool,
    /// ExtraBuildRequires (snapshot, packages for what it lacks)
    pub extra: bool,
    /// ExtraBuildRequiresSansSnapshot (packages)
    pub sans: bool,
    pub brs: Vec<String>,
    /// (rpm name, arch) of every binary package the builder checks
    pub rpms: Vec<(String, String)>,
    pub unbuilt: bool,
    /// what its build will put into the stage besides its binary names
    pub outs: Outputs,
}

/// A spec's outputs as its spec file declares them, before it is built:
/// explicit Provides (the package builder's providedBy), and the Obsoletes
/// and Supplements lines. What rpmbuild generates (sonames, file and
/// pkgconfig provides) is not known until it is built.
#[derive(Debug, Clone, Default)]
pub struct Outputs {
    pub provides: Vec<String>,
    pub obsoletes: Vec<String>,
    pub supplements: Vec<String>,
    /// a declaration whose name is a macro: it may name anything
    pub unknown: bool,
}

impl SpecPlan {
    /// The repositories the package builder installs this spec's build
    /// dependencies from, each with the `$releasever` tdnf expands it with:
    /// the stage's dependencies (packages-snapshot for the toolchain
    /// stages) and the versioned reinstalls (local, packages-snapshot,
    /// packages) without `--releasever`, so with the sandbox's own release;
    /// ExtraBuildRequires (packages-snapshot) and
    /// ExtraBuildRequiresSansSnapshot (packages) with
    /// `--releasever=<photon-release-version-to-consume>`; what an
    /// ExtraBuildRequires misses in the snapshot is reinstalled like a
    /// versioned one (ToolChainUtils).
    fn repos(&self) -> BTreeSet<Repo> {
        let mut r = BTreeSet::from([Repo::Local]);
        if matches!(self.stage, Stage::CoreToolchain | Stage::Toolchain) {
            r.insert(Repo::Snapshot);
        }
        if self.strict || self.extra {
            r.insert(Repo::Snapshot);
            r.insert(Repo::Packages);
        }
        if self.extra {
            r.insert(Repo::SnapshotC);
        }
        if self.sans {
            r.insert(Repo::PackagesC);
        }
        r
    }
    fn srpm(&self) -> String {
        format!("{}-{}.src.rpm", self.spec, self.version)
    }
    fn rpm_rels(&self) -> Vec<String> {
        self.rpms
            .iter()
            .map(|(n, a)| format!("{a}/{n}-{}.{a}.rpm", self.version))
            .collect()
    }
    fn logs_dir(&self, stage: &Path) -> PathBuf {
        stage
            .join("LOGS")
            .join(format!("{}-{}", self.spec, self.version))
    }
}

/// What the plan driver reads for one make.
#[derive(Debug, Clone, Default)]
pub struct PlanOut {
    pub plans: Vec<SpecPlan>,
    /// what every sandbox installs: the toolchain and the optional toolchain
    pub tc: Vec<String>,
    /// every macro the package builder passes to rpmbuild
    pub macros: BTreeMap<String, String>,
    /// the effective build parameters, `name json`
    pub params: Vec<String>,
    /// why the store cannot key this make at all
    pub off: Vec<String>,
    /// the package build options file in effect, as canonical JSON
    pub opts: Option<String>,
    /// what the base sandbox installs (PackageManager._createBuildImage)
    pub base: Vec<String>,
    /// build-src-rpm, build-dbginfo-rpm and build-dbginfo-rpm-list in effect
    pub flags: Option<(bool, bool, Vec<String>)>,
}

/// The inputs every package of one build shares.
#[derive(Debug, Clone, Default)]
pub struct KeyCtx {
    pub arch: String,
    /// every macro the builder passes (the plan driver's), keyed always;
    /// [`VARIANT_MACROS`] among them only as `variant` says
    pub macros: BTreeMap<String, String>,
    /// values of [`VARIANT_MACROS`]
    pub variant: BTreeMap<String, String>,
    /// canonical JSON of each spec's pkg-build-options entry
    pub build_options: BTreeMap<String, String>,
    pub build_params: String,
    pub builder_code: String,
    pub builder_image: String,
    /// who builds: recorded in the origin of what is filed
    pub root_label: String,
    pub run_label: String,
    /// build-src-rpm in effect: every build also writes its SRPM
    pub srpm: bool,
    /// build-dbginfo-rpm in effect, and build-dbginfo-rpm-list
    pub debuginfo: bool,
    pub debuginfo_list: Vec<String>,
}

impl KeyCtx {
    /// What a build of `spec` writes besides its binary RPMs, as the
    /// package builder decides it: (its SRPM, its debuginfo RPMs).
    pub fn outputs(&self, spec: &str) -> (bool, bool) {
        (
            self.srpm,
            self.debuginfo || self.debuginfo_list.iter().any(|s| s == spec),
        )
    }
}

/// The entry's `outputs.tsv`: what its build was asked to write.
fn outputs_text(srpm: bool, debuginfo: bool) -> String {
    format!("srpm\t{}\ndebuginfo\t{}\n", srpm as u8, debuginfo as u8)
}

/// Where a manifest path lives in the stage: `SRPMS/<file>` under the
/// stage's SRPMS, anything else (`<arch>/<file>`) under its RPMS.
pub(crate) fn stage_path(stage: &Path, rel: &str) -> PathBuf {
    match rel.strip_prefix("SRPMS/") {
        Some(f) => stage.join("SRPMS").join(f),
        None => stage.join("RPMS").join(rel),
    }
}

/// The manifest path of a stage file: the inverse of [`stage_path`].
fn stage_rel(stage: &Path, f: &Path) -> Option<String> {
    if let Ok(r) = f.strip_prefix(stage.join("SRPMS")) {
        return Some(format!("SRPMS/{}", r.to_string_lossy()));
    }
    f.strip_prefix(stage.join("RPMS"))
        .ok()
        .map(|r| r.to_string_lossy().into_owned())
}

/// The published repositories' candidates, as read before the make.
#[derive(Debug, Clone)]
pub struct Remote {
    pub snapshot: Result<Vec<Cand>, String>,
    pub packages: Result<Vec<Cand>, String>,
    /// what was read: see [`remote_stamp`]
    pub stamp: Option<String>,
    /// the repositories with the consumed release's `$releasever`, when it
    /// names other URLs (None: the same as `snapshot` and `packages`)
    pub consume: Option<Box<Remote>>,
}

impl Remote {
    pub fn none() -> Remote {
        Remote {
            snapshot: Err("not read".into()),
            packages: Err("not read".into()),
            stamp: None,
            consume: None,
        }
    }
}

/// Which spec directory files mention a variant macro; a `build_if` line only
/// selects the directory for the builder and reaches no rpmbuild.
pub fn spec_dir_reads(dir: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for f in crate::build::find_files_rec(dir, "", "") {
        let Ok(t) = fs::read(&f) else {
            // unreadable: it may read anything
            return VARIANT_MACROS.iter().map(|s| s.to_string()).collect();
        };
        let t = String::from_utf8_lossy(&t);
        for l in t.lines() {
            let w: Vec<&str> = l.split_whitespace().take(2).collect();
            if w.len() == 2 && matches!(w[0], "%global" | "%define") && w[1] == "build_if" {
                continue;
            }
            for m in VARIANT_MACROS {
                if l.contains(m) {
                    out.insert(m.to_string());
                }
            }
        }
    }
    out
}

/// The key text of one package, or why there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inputs {
    pub spec: String,
    pub text: String,
    pub key: String,
    /// the store's shelf for the effective subrelease (see [`shelf_of`])
    pub shelf: String,
}

/// The shelf of a build: `sr<photon_subrelease>`, as the package builder
/// reports it. Entries of one subrelease never evict another's.
pub fn shelf_of(ctx: &KeyCtx) -> String {
    let sub = ctx
        .variant
        .get("photon_subrelease")
        .or_else(|| ctx.macros.get("photon_subrelease"))
        .map(String::as_str)
        .unwrap_or("");
    let clean: String = sub
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    if clean.is_empty() {
        "sr-none".into()
    } else {
        format!("sr{clean}")
    }
}

/// The shelves of a store: `sr*` directories.
fn shelves(root: &Path) -> Vec<PathBuf> {
    fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("sr"))
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect()
}

/// The specs a shelf holds.
fn shelf_specs(shelf: &Path) -> Vec<String> {
    fs::read_dir(shelf)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .collect()
}

/// Where the candidate set and the stage stand for one computation.
pub struct View<'a> {
    pub stage: &'a Path,
    /// the candidates [`compute`] pools; a pass's [`Pools`] hold their own
    #[cfg_attr(not(test), allow(dead_code))]
    pub local: &'a [Cand],
    #[cfg_attr(not(test), allow(dead_code))]
    pub remote: &'a Remote,
    pub tc: &'a [String],
    pub ctx: &'a KeyCtx,
}

/// The provenance ledger: stage RPM (rel under RPMS) -> its sha256, its
/// input key, where it was built, and when a restore placed it (None for a
/// file this stage built and filed).
pub type Prov = BTreeMap<String, (String, String, String, Option<SystemTime>)>;

fn nanos(t: SystemTime) -> u128 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

pub fn read_provenance(stage: &Path) -> Prov {
    fs::read_to_string(stage.join(PROVENANCE))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let (rel, sha, key) = (f.next()?, f.next()?, f.next()?);
            let origin = f.next().unwrap_or("-");
            let placed = f
                .next()
                .and_then(|t| t.parse::<u64>().ok())
                .map(|n| SystemTime::UNIX_EPOCH + std::time::Duration::from_nanos(n));
            (sha.len() == 64 && key.len() == 64).then(|| {
                (
                    rel.to_string(),
                    (sha.to_string(), key.to_string(), origin.to_string(), placed),
                )
            })
        })
        .collect()
}

fn write_provenance(stage: &Path, p: &Prov) -> Result<(), String> {
    let text: String = p
        .iter()
        .map(|(r, (s, k, o, t))| {
            let t = t
                .map(|t| nanos(t).to_string())
                .unwrap_or_else(|| "-".into());
            format!("{r}\t{s}\t{k}\t{o}\t{t}\n")
        })
        .collect();
    let path = stage.join(PROVENANCE);
    let tmp = stage.join(format!("{PROVENANCE}.tmp"));
    fs::write(&tmp, text)
        .and_then(|_| fs::rename(&tmp, &path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The stage RPMs (rel under RPMS) a restore placed: not build output.
pub fn placed_rels(stage: &Path) -> BTreeSet<String> {
    read_provenance(stage)
        .into_iter()
        .filter(|(_, v)| v.3.is_some())
        .map(|(r, _)| r)
        .collect()
}

/// A closure member as the installed-set check reads it.
#[derive(Debug, Clone)]
pub struct Member {
    pub name: String,
    pub evr: String,
    pub arch: String,
    pub header_sha256: Option<String>,
    pub repo: Repo,
}

/// The result of the closure for one spec: its members and what it needs.
pub struct Computed {
    pub inputs: Inputs,
    pub closure_names: BTreeSet<String>,
    pub unresolved: BTreeSet<String>,
    pub requirements: BTreeSet<String>,
    pub provided: BTreeSet<String>,
    /// local members, for the after-the-build check
    pub local_members: Vec<PathBuf>,
    /// every member as (name, evr, arch) with its header sha256 where the
    /// member is a stage file, and its repository: what the sandbox's
    /// installed set is checked against
    pub members: Vec<Member>,
}

/// The key of `plan` over `view`. Its own outputs at its NEVR are left out
/// (they do not exist while it builds).
/// One key over pools of its own (a test's single computation).
#[cfg(test)]
pub fn compute(s: &mut Session, plan: &SpecPlan, view: &View) -> Result<Computed, String> {
    let mut pools = Pools::new(view.local, view.remote);
    compute_in(s, plan, &mut pools, view)
}

/// The candidate pools of one pass: one per repository set, built once and
/// grown by what a lookup places, never rebuilt per spec.
pub struct Pools {
    local: Vec<Rc<Cand>>,
    snapshot: Result<Vec<Rc<Cand>>, String>,
    packages: Result<Vec<Rc<Cand>>, String>,
    snapshot_c: Result<Vec<Rc<Cand>>, String>,
    packages_c: Result<Vec<Rc<Cand>>, String>,
    built: BTreeMap<Vec<Repo>, Pool>,
}

impl Pools {
    pub fn new(local: &[Cand], remote: &Remote) -> Pools {
        let rc = |v: &Result<Vec<Cand>, String>| {
            v.as_ref()
                .map(|v| v.iter().cloned().map(Rc::new).collect())
                .map_err(|e| e.clone())
        };
        let c = remote.consume.as_deref().unwrap_or(remote);
        Pools {
            local: local.iter().cloned().map(Rc::new).collect(),
            snapshot: rc(&remote.snapshot),
            packages: rc(&remote.packages),
            snapshot_c: rc(&c.snapshot),
            packages_c: rc(&c.packages),
            built: BTreeMap::new(),
        }
    }

    fn pool(&mut self, repos: &BTreeSet<Repo>) -> Result<&Pool, String> {
        let key: Vec<Repo> = repos.iter().copied().collect();
        if !self.built.contains_key(&key) {
            let mut cands = self.local.clone();
            for (repo, list) in [
                (Repo::Snapshot, &self.snapshot),
                (Repo::Packages, &self.packages),
                (Repo::SnapshotC, &self.snapshot_c),
                (Repo::PackagesC, &self.packages_c),
            ] {
                if !repos.contains(&repo) {
                    continue;
                }
                match list {
                    Ok(v) => cands.extend(v.iter().cloned()),
                    Err(e) => return Err(format!("the builder installs from the published {} repository, which cannot be identified: {e}", repo.as_str())),
                }
            }
            self.built.insert(key.clone(), Pool::new(cands));
        }
        Ok(&self.built[&key])
    }

    /// RPMs placed into the stage: into the local set and every pool built.
    fn add_local(&mut self, cands: Vec<Cand>) {
        for c in cands {
            let c = Rc::new(c);
            self.local.push(c.clone());
            for p in self.built.values_mut() {
                p.push(c.clone());
            }
        }
    }
}

/// [`compute`] over pools built once for the pass.
pub fn compute_in(
    s: &mut Session,
    plan: &SpecPlan,
    pools: &mut Pools,
    view: &View,
) -> Result<Computed, String> {
    let own = plan.srpm();
    let pool = pools.pool(&plan.repos())?;
    let mut seeds: Vec<String> = plan.brs.clone();
    seeds.extend(view.tc.iter().cloned());
    seeds.push("build-essential".into());
    let cl = closure_skipping(pool, &seeds, Some(own.as_str()));
    let prov = read_provenance(view.stage);
    let mut reads = spec_dir_reads(&plan.dir);
    let mut ins: Vec<String> = Vec::new();
    let mut local_members = Vec::new();
    let mut members = Vec::new();
    for &i in &cl.members {
        let c = &pool.cands[i];
        members.push(Member {
            name: c.hdr.name.clone(),
            evr: evr_of(&c.hdr),
            arch: c.hdr.arch.clone(),
            header_sha256: c.path.as_ref().map(|_| c.hdr.header_sha256.clone()),
            repo: c.repo,
        });
        let id = match (&c.sha, &c.path) {
            (Some(h), _) => {
                if c.hdr.ships_macros {
                    reads.extend(VARIANT_MACROS.iter().map(|m| m.to_string()));
                }
                format!("sha:{h}")
            }
            (None, Some(p)) => {
                let h = s.sha(p)?;
                local_members.push(p.clone());
                if c.hdr.ships_macros {
                    reads.extend(s.macros_read_by(p, &h));
                }
                match prov.get(&c.rel) {
                    Some((sh, k, _, _)) if *sh == h => format!("key:{k}"),
                    _ => format!("sha:{h}"),
                }
            }
            _ => return Err(format!("{}: neither a file nor a checksum", c.rel)),
        };
        ins.push(format!("in:{}:{}\t{id}", c.repo.as_str(), c.file()));
    }
    ins.sort();
    ins.dedup();
    let dir_hash = crate::buildexec::spec_dir_hash(&plan.dir)
        .ok_or_else(|| format!("{}: the spec directory cannot be read", plan.dir.display()))?;
    let ctx = view.ctx;
    let mut lines = vec![
        format!("schema\t{SCHEMA}"),
        format!("spec\t{}-{}", plan.spec, plan.version),
        format!("stage\t{}", plan.stage.as_str()),
        format!("arch\t{}", ctx.arch),
        format!("specdir\t{dir_hash}"),
    ];
    for (k, v) in &ctx.macros {
        if !VARIANT_MACROS.contains(&k.as_str()) {
            lines.push(format!("macro:{k}\t{v}"));
        }
    }
    for m in VARIANT_MACROS {
        let v = if reads.contains(*m) {
            ctx.variant.get(*m).cloned().ok_or_else(|| {
                format!(
                    "its build may read %{{{m}}}, whose value the package builder does not report"
                )
            })?
        } else {
            "not read".into()
        };
        lines.push(format!("macro:{m}\t{v}"));
    }
    lines.push(format!(
        "buildopts\t{}",
        ctx.build_options
            .get(&plan.spec)
            .map(String::as_str)
            .unwrap_or("-")
    ));
    // what every sandbox installs, by name: a list change is a key change even
    // before the closure shows it
    let mut tc: Vec<&String> = view.tc.iter().collect();
    tc.sort();
    tc.dedup();
    lines.push(format!(
        "toolchain\t{}",
        tc.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(",")
    ));
    let (want_srpm, want_dbg) = ctx.outputs(&plan.spec);
    lines.push(format!(
        "outputs\tsrpm={} debuginfo={}",
        want_srpm as u8, want_dbg as u8
    ));
    lines.push(format!("buildparams\t{}", ctx.build_params));
    lines.push(format!("buildercode\t{}", ctx.builder_code));
    lines.push(format!("builder\t{}", ctx.builder_image));
    lines.extend(ins);
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    let key = sha256::bytes(text.as_bytes());
    Ok(Computed {
        inputs: Inputs {
            spec: plan.spec.clone(),
            text,
            key,
            shelf: shelf_of(ctx),
        },
        closure_names: cl.names,
        unresolved: cl.unresolved,
        requirements: cl.requirements,
        provided: cl.provided,
        local_members,
        members,
    })
}

fn input_map(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Which inputs differ from a stored entry's, in words.
pub fn explain(stored: &str, now: &str) -> Vec<String> {
    let (a, b) = (input_map(stored), input_map(now));
    let label = |k: &str| -> String {
        match k {
            "specdir" => "the spec directory content (spec, patches, local sources)".into(),
            "spec" => "the spec's version".into(),
            "stage" => "the builder stage".into(),
            "buildopts" => "the package's build options (macros)".into(),
            "buildparams" => "the common build parameters".into(),
            "buildercode" => "the package builder's code".into(),
            "builder" => "the builder image digest".into(),
            "toolchain" => "the toolchain every sandbox installs (builder-pkg-preq.json)".into(),
            k if k.starts_with("macro:") => format!("the rpmbuild macro {}", &k[6..]),
            k if k.starts_with("in:") => format!("the build root RPM {}", &k[3..]),
            k => k.to_string(),
        }
    };
    let mut out = Vec::new();
    for k in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
        match (a.get(k), b.get(k)) {
            (Some(x), Some(y)) if x == y => {}
            (Some(_), None) => out.push(format!("{} is no longer an input", label(k))),
            (None, Some(_)) => out.push(format!("{} is a new input", label(k))),
            _ => out.push(format!("{} changed", label(k))),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// the store
// ---------------------------------------------------------------------------

fn lock(root: &Path, shared: bool) -> Result<fs::File, String> {
    fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(".lock"))
        .map_err(|e| format!("{}: {e}", root.display()))?;
    if shared { f.lock_shared() } else { f.lock() }
        .map_err(|e| format!("locking {}: {e}", root.display()))?;
    Ok(f)
}

fn parse_manifest(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(a, b)| (a.trim().to_string(), b.trim().to_string()))
        .filter(|(a, b)| !a.is_empty() && b.len() == 64 && !a.contains("..") && !a.starts_with('/'))
        .collect()
}

/// The entries of one spec, newest (by manifest time) first.
fn spec_entries(root: &Path, spec: &str) -> Vec<PathBuf> {
    let mut v: Vec<(SystemTime, PathBuf)> = fs::read_dir(root.join(spec))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let t = p.join("manifest.tsv").metadata().ok()?.modified().ok()?;
            Some((t, p))
        })
        .collect();
    v.sort_by_key(|e| std::cmp::Reverse(e.0));
    v.into_iter().map(|(_, p)| p).collect()
}

fn discard(dir: &Path) {
    // the manifest first: from then on it is no entry
    let _ = fs::remove_file(dir.join("manifest.tsv"));
    let _ = fs::remove_dir_all(dir);
}

fn copy_verified(src: &Path, dst: &Path) -> Result<String, String> {
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    let tmp = dst.with_file_name(format!(
        ".{}.shk-tmp",
        dst.file_name().and_then(|n| n.to_str()).unwrap_or("rpm")
    ));
    let r = (|| {
        fs::copy(src, &tmp)
            .map_err(|e| format!("copying {} to {}: {e}", src.display(), tmp.display()))?;
        // the stored file's mtime: a placed RPM is not new build output
        let mtime = fs::metadata(src)
            .and_then(|m| m.modified())
            .map_err(|e| e.to_string())?;
        fs::File::options()
            .append(true)
            .open(&tmp)
            .and_then(|f| f.set_modified(mtime))
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        let h = sha256::file(&tmp)?;
        fs::rename(&tmp, dst).map_err(|e| format!("{}: {e}", dst.display()))?;
        Ok(h)
    })();
    if r.is_err() && tmp.is_file() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

#[derive(Debug, PartialEq, Eq)]
pub enum Lookup {
    /// the files placed (rel under stage/RPMS), and the origin
    Reused(Vec<String>, String),
    Miss(Vec<String>),
    /// the entry is bad and was discarded
    Refused(String),
    /// the entry is fine but cannot be placed here; it is kept
    Blocked(String),
}

/// Place the entry stored under `inp` into the stage, or say why not.
/// Why `inp` has no entry: the inputs that differ from the spec's newest
/// one. Reads the store only; never writes the stage.
pub fn explain_miss(root: &Path, spec: &str, inp: &Inputs) -> Vec<String> {
    // the shelf's newest, else the newest of any subrelease's, for the reasons
    let newest = spec_entries(&root.join(&inp.shelf), spec)
        .into_iter()
        .next()
        .or_else(|| {
            shelves(root)
                .iter()
                .flat_map(|sh| spec_entries(sh, spec))
                .filter_map(|p| Some((p.join("manifest.tsv").metadata().ok()?.modified().ok()?, p)))
                .max_by_key(|e| e.0)
                .map(|e| e.1)
        });
    match newest.as_ref() {
        Some(prev) => {
            let r = explain(
                &fs::read_to_string(prev.join("inputs.tsv")).unwrap_or_default(),
                &inp.text,
            );
            if r.is_empty() {
                vec!["the newest stored entry has unreadable inputs".into()]
            } else {
                r
            }
        }
        None => vec![format!("nothing stored for {spec} yet")],
    }
}

/// The source/debuginfo switches `inp` was keyed under.
fn ctx_outputs(inp: &Inputs) -> (bool, bool) {
    let line = inp
        .text
        .lines()
        .find_map(|l| l.strip_prefix("outputs\t"))
        .unwrap_or("");
    (line.contains("srpm=1"), line.contains("debuginfo=1"))
}

/// Place the entry stored under `inp` into the stage, or say why not.
///
/// An entry is discarded only when the store shows it is bad: its inputs
/// do not match its key, or a stored file does not match its manifest. A
/// failure on the stage's side (no space, I/O, permissions) blocks this
/// restore and keeps the entry. A failed restore takes out only the files it
/// created; a file that was already there with the same bytes stays.
pub fn restore(root: &Path, plan: &SpecPlan, inp: &Inputs, stage: &Path) -> Lookup {
    let _l = match lock(root, true) {
        Ok(l) => l,
        Err(e) => return Lookup::Blocked(e),
    };
    let dir = root.join(&inp.shelf).join(&plan.spec).join(&inp.key);
    let Ok(man_text) = fs::read_to_string(dir.join("manifest.tsv")) else {
        return Lookup::Miss(explain_miss(root, &plan.spec, inp));
    };
    let origin = fs::read_to_string(dir.join("origin.tsv"))
        .unwrap_or_default()
        .lines()
        .next()
        .unwrap_or("-")
        .to_string();
    let man = parse_manifest(&man_text);
    let bad = |why: String, l: fs::File| {
        drop(l);
        let _x = lock(root, false);
        discard(&dir);
        Lookup::Refused(why)
    };
    if fs::read_to_string(dir.join("inputs.tsv")).ok().as_deref() != Some(inp.text.as_str()) {
        return bad("the entry's inputs do not match its key".into(), _l);
    }
    let rels: BTreeSet<&str> = man.iter().map(|(r, _)| r.as_str()).collect();
    if let Some(m) = plan.rpm_rels().iter().find(|r| !rels.contains(r.as_str())) {
        return Lookup::Refused(format!(
            "the entry lacks {m}, which the package builder looks for"
        ));
    }
    // every file the real build would write: its SRPM and its debuginfo
    // RPMs when the switches in effect ask for them. An entry filed under
    // other switches, or that lacks them, is a miss, never a partial restore.
    let (want_srpm, want_dbg) = ctx_outputs(inp);
    let srpm_rel = format!("SRPMS/{}", plan.srpm());
    if want_srpm && !rels.contains(srpm_rel.as_str()) {
        return Lookup::Miss(vec![format!(
            "the entry has no source RPM {}, and build-src-rpm is on",
            plan.srpm()
        )]);
    }
    if !want_srpm && rels.iter().any(|r| r.starts_with("SRPMS/")) {
        return Lookup::Miss(vec![
            "the entry holds a source RPM, and build-src-rpm is off".into(),
        ]);
    }
    let filed = fs::read_to_string(dir.join("outputs.tsv")).unwrap_or_default();
    if filed != outputs_text(want_srpm, want_dbg) {
        return Lookup::Miss(vec![format!(
            "the entry was not filed with the source/debuginfo RPMs this build writes (srpm {}, debuginfo {}; the entry records {:?})",
            want_srpm as u8,
            want_dbg as u8,
            filed.trim().replace('\n', " ")
        )]);
    }
    // the stored files against their manifest: the only proof of a bad entry
    for (rel, want) in &man {
        match sha256::file(&dir.join("rpms").join(rel)) {
            Ok(h) if h == *want => {}
            Ok(h) => {
                return bad(
                    format!(
                        "the stored {rel} reads as sha256 {} but was stored as {}",
                        short(&h),
                        short(want)
                    ),
                    _l,
                )
            }
            Err(e) => return Lookup::Blocked(format!("the stored {rel} cannot be read ({e})")),
        }
    }
    // A file already in the stage under the same name but with other bytes
    // would be replaced under metadata createrepo --update may keep: the
    // build makes the package instead. One with the same bytes is kept as is.
    let mut there: BTreeSet<String> = BTreeSet::new();
    for (rel, want) in &man {
        let dst = stage_path(stage, rel);
        if dst.exists() {
            if sha256::file(&dst).ok().as_deref() != Some(want.as_str()) {
                return Lookup::Blocked(format!(
                    "the stage already holds {rel} with other bytes, and replacing it could leave its repository metadata stale"
                ));
            }
            there.insert(rel.clone());
        }
    }
    let mut placed: Vec<(String, String)> = Vec::new();
    let mut created: Vec<String> = Vec::new();
    let mut fail = None;
    for (rel, want) in &man {
        if there.contains(rel) {
            placed.push((rel.clone(), want.clone()));
            continue;
        }
        let dst = stage_path(stage, rel);
        match copy_verified(&dir.join("rpms").join(rel), &dst) {
            Ok(h) if h == *want => {
                created.push(rel.clone());
                placed.push((rel.clone(), h));
            }
            Ok(h) => {
                // the stored file was sound a moment ago: the stage side failed
                created.push(rel.clone());
                fail = Some(format!(
                    "{rel} reads as sha256 {} in the stage but {} in the store",
                    short(&h),
                    short(want)
                ));
                break;
            }
            Err(e) => {
                fail = Some(e);
                break;
            }
        }
    }
    let undo = |created: &[String]| {
        for r in created {
            let _ = fs::remove_file(stage_path(stage, r));
        }
    };
    if let Some(why) = fail {
        undo(&created);
        return Lookup::Blocked(format!("placing it failed ({why})"));
    }
    let mut prov = read_provenance(stage);
    let at = SystemTime::now();
    for (r, h) in &placed {
        prov.insert(
            r.clone(),
            (h.clone(), inp.key.clone(), origin.clone(), Some(at)),
        );
    }
    if let Err(e) = write_provenance(stage, &prov) {
        // unrecorded files would count by their bytes, not the key: take out
        // what this restore created
        undo(&created);
        return Lookup::Blocked(format!("the provenance record cannot be written ({e})"));
    }
    // a reused entry is the newest one when old ones are pruned
    if let Ok(f) = fs::File::options()
        .append(true)
        .open(dir.join("manifest.tsv"))
    {
        let _ = f.set_modified(SystemTime::now());
    }
    Lookup::Reused(placed.into_iter().map(|(r, _)| r).collect(), origin)
}

/// File `files` (paths under stage/RPMS) under `inp`, then prune.
pub fn store(
    root: &Path,
    plan: &SpecPlan,
    inp: &Inputs,
    stage: &Path,
    files: &[PathBuf],
    origin: &str,
    say: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let _l = lock(root, false)?;
    let shelf = root.join(&inp.shelf);
    let dir = shelf.join(&plan.spec).join(&inp.key);
    if dir.join("manifest.tsv").is_file() {
        say(&format!(
            "  package store: {} already stored under key {}",
            plan.spec,
            short(&inp.key)
        ));
    } else {
        if dir.exists() {
            // a directory without a manifest is no entry: what a failed write left
            discard(&dir);
        }
        let tmp_root = root.join(".tmp");
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = tmp_root.join(format!(
            "{}-{}-{}-{nanos}",
            plan.spec,
            short(&inp.key),
            std::process::id()
        ));
        fs::create_dir_all(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        let r = (|| -> Result<(), String> {
            let mut man = Vec::new();
            for f in files {
                let rel = stage_rel(stage, f).ok_or_else(|| {
                    format!(
                        "{} is not under {}'s RPMS or SRPMS",
                        f.display(),
                        stage.display()
                    )
                })?;
                let dst = tmp.join("rpms").join(&rel);
                fs::create_dir_all(dst.parent().unwrap_or(&tmp)).map_err(|e| e.to_string())?;
                // A copy, never a hard link: a link would share the stage's
                // inode, and an in-place rewrite of the stage file would
                // change the entry. fs::copy uses copy_file_range, which the
                // kernel serves as a reflink where the filesystem has them.
                let before = sha256::file(f)?;
                fs::copy(f, &dst).map_err(|e| format!("copying {}: {e}", f.display()))?;
                let after = sha256::file(&dst)?;
                if after != before {
                    return Err(format!(
                        "the copy of {rel} reads as sha256 {} but the stage file as {}",
                        short(&after),
                        short(&before)
                    ));
                }
                man.push((rel, after));
            }
            man.sort();
            fs::write(tmp.join("inputs.tsv"), &inp.text).map_err(|e| e.to_string())?;
            fs::write(tmp.join("origin.tsv"), format!("{origin}\n")).map_err(|e| e.to_string())?;
            let (ws, wd) = ctx_outputs(inp);
            fs::write(tmp.join("outputs.tsv"), outputs_text(ws, wd)).map_err(|e| e.to_string())?;
            let text: String = man.iter().map(|(a, b)| format!("{a}\t{b}\n")).collect();
            fs::write(tmp.join("manifest.tsv"), text).map_err(|e| e.to_string())?;
            fs::create_dir_all(shelf.join(&plan.spec)).map_err(|e| e.to_string())?;
            fs::rename(&tmp, &dir).map_err(|e| format!("{}: {e}", dir.display()))
        })();
        if let Err(e) = r {
            let _ = fs::remove_dir_all(&tmp);
            return Err(e);
        }
        say(&format!(
            "  package store: stored {} RPM(s) of {}-{} under key {} (built in {origin})",
            files.len(),
            plan.spec,
            plan.version,
            short(&inp.key)
        ));
    }
    let mut prov = read_provenance(stage);
    for f in files {
        if let (Some(rel), Ok(h)) = (stage_rel(stage, f), sha256::file(f)) {
            prov.insert(rel, (h, inp.key.clone(), origin.to_string(), None));
        }
    }
    write_provenance(stage, &prov)?;
    // the byte bound: once per filing pass (file_built), and at open
    prune_spec(&shelf, &plan.spec, say);
    Ok(())
}

/// An entry's bytes: its files are its own copies.
fn own_bytes(dir: &Path) -> u64 {
    crate::build::find_files_rec(&dir.join("rpms"), "", "")
        .iter()
        .filter_map(|f| f.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// The store's size bound: SHARUKHAN_PKG_STORE_MAX_GB or [`DEFAULT_MAX_GB`],
/// and never more than [`FREE_SHARE_PCT`] % of the free space.
pub fn cap_bytes(max_gb: Option<u64>, free_gb: u64) -> u64 {
    let set = max_gb.unwrap_or(DEFAULT_MAX_GB) << 30;
    set.min((free_gb << 30) / 100 * FREE_SHARE_PCT)
}

/// SHARUKHAN_PKG_STORE_MAX_GB: a whole number of GiB, else the default.
pub fn max_gb_env() -> Option<u64> {
    std::env::var("SHARUKHAN_PKG_STORE_MAX_GB")
        .ok()
        .and_then(|v| v.trim().parse().ok())
}

/// As a make opens the store: prune it under its bound, when the free space
/// is known. Unknown is not zero: a bound of 0 would empty the store.
pub fn prune_on_open(
    root: &Path,
    free_gb: Option<u64>,
    max_gb: Option<u64>,
    say: &mut dyn FnMut(&str),
) {
    match free_gb {
        Some(free) => prune_at_open(root, cap_bytes(max_gb, free), say),
        None => say("  package store: not pruned, the free space of its filesystem cannot be read"),
    }
}

/// Prune the whole store under its bound: as a make opens it, and after a
/// filing pass.
pub fn prune_at_open(root: &Path, cap: u64, say: &mut dyn FnMut(&str)) {
    if !root.is_dir() {
        return;
    }
    match lock(root, false) {
        Ok(_l) => prune(root, cap, say),
        Err(e) => say(&format!("  package store: not pruned ({e})")),
    }
    let cache = root.join(".remote");
    if cache.is_dir() {
        prune_remote(&cache);
    }
}

/// Keep the newest [`KEEP_PER_SPEC`] entries of every spec on every shelf
/// (a subrelease's entries never evict another's), then the store's bytes,
/// over all shelves, under `cap`. Runs under the exclusive
/// lock: no restore copies from an entry while it goes.
fn prune(root: &Path, cap: u64, say: &mut dyn FnMut(&str)) {
    for shelf in shelves(root) {
        for spec in shelf_specs(&shelf) {
            prune_spec(&shelf, &spec, say);
        }
    }
    prune_bytes(root, cap, say);
}

fn prune_spec(root: &Path, spec: &str, say: &mut dyn FnMut(&str)) {
    for old in spec_entries(root, spec).into_iter().skip(KEEP_PER_SPEC) {
        say(&format!(
            "  package store: pruned {spec} entry {} (keeping the newest {KEEP_PER_SPEC})",
            old.file_name()
                .and_then(|n| n.to_str())
                .map(short)
                .unwrap_or("?")
        ));
        discard(&old);
    }
}

/// The published metadata cache: every repository URL's current primary
/// (`current.tsv`) stays, and at most [`KEEP_REMOTE`] of the newest others.
pub fn prune_remote(cache: &Path) {
    if let Ok(_l) = lock(cache, false) {
        prune_remote_locked(cache);
    }
}

/// [`file_built`] only when the published side read the same when the
/// attempt's makes began (`at_start`), now, and in the candidates `env`
/// holds: a package built against other candidates would be filed under a
/// key it was not built with.
#[allow(clippy::too_many_arguments)]
pub fn file_checked(
    s: &mut Session,
    env: &Env,
    plan: &[SpecPlan],
    since: SystemTime,
    at_start: Option<&Result<String, String>>,
    now: &Result<String, String>,
    say: &mut dyn FnMut(&str),
) {
    let why = filing_allowed(at_start, now).err().or_else(|| {
        (env.remote.stamp.is_some() && env.remote.stamp.as_ref() != now.as_ref().ok())
            .then(|| "the published repository changed while it was read".to_string())
    });
    if let Some(why) = why {
        say(&format!(
            "  package store: not filing this attempt's packages: {why}"
        ));
        return;
    }
    file_built(s, env, plan, since, say);
}

/// [`prune_remote`] for a caller that holds the cache's lock.
fn prune_remote_locked(cache: &Path) {
    let keep: BTreeSet<String> = current_primaries(cache).into_values().collect();
    let mut old: Vec<(SystemTime, PathBuf)> = fs::read_dir(cache)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("primary-") && !keep.contains(n))
        })
        .map(|p| {
            (
                p.metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH),
                p,
            )
        })
        .collect();
    old.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, p) in old.into_iter().skip(KEEP_REMOTE) {
        let _ = fs::remove_file(p);
    }
}

fn prune_bytes(root: &Path, cap: u64, say: &mut dyn FnMut(&str)) {
    let mut all: Vec<(SystemTime, PathBuf, u64)> = Vec::new();
    for (shelf, n) in shelves(root)
        .into_iter()
        .flat_map(|sh| shelf_specs(&sh).into_iter().map(move |n| (sh.clone(), n)))
    {
        for d in spec_entries(&shelf, &n) {
            let t = d
                .join("manifest.tsv")
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let b = own_bytes(&d);
            all.push((t, d, b));
        }
    }
    // the published metadata cache counts against the bound too
    let remote: u64 = crate::build::find_files_rec(&root.join(".remote"), "", "")
        .iter()
        .filter_map(|f| f.metadata().ok())
        .map(|m| m.len())
        .sum();
    let mut total: u64 = all.iter().map(|x| x.2).sum::<u64>() + remote;
    all.sort_by_key(|e| e.0);
    for (_, d, b) in all {
        if total <= cap {
            break;
        }
        say(&format!(
            "  package store: pruned {} ({} MiB of its own, the store holds more than {} MiB)",
            d.display(),
            b >> 20,
            cap >> 20
        ));
        discard(&d);
        total = total.saturating_sub(b);
    }
    // what an interrupted store left behind
    for e in fs::read_dir(root.join(".tmp"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let _ = fs::remove_dir_all(e.path());
    }
}

// ---------------------------------------------------------------------------
// the published repositories
// ---------------------------------------------------------------------------

fn curl(url: &str, out: &Path) -> Result<(), String> {
    // a plain GET; packages.broadcom.com drops bursts, so it is retried
    let st = std::process::Command::new("curl")
        .args([
            "-sSfL",
            "--retry",
            "4",
            "--retry-delay",
            "15",
            "--connect-timeout",
            "30",
            "--max-time",
            "900",
            "-o",
        ])
        .arg(out)
        .arg(url)
        .status()
        .map_err(|e| format!("running curl: {e}"))?;
    if st.success() {
        Ok(())
    } else {
        Err(format!("fetching {url} failed ({st})"))
    }
}

/// The primary metadata's location and sha256 from a repomd.xml.
pub fn repomd_primary(repomd: &str) -> Option<(String, String)> {
    let i = repomd.find("<data type=\"primary\">")?;
    let body = &repomd[i..i + repomd[i..].find("</data>")?];
    let ctag = &body[body.find("<checksum")?..];
    (attr(&ctag[..ctag.find('>')?], "type").as_deref() == Some("sha256")).then_some(())?;
    let sha = elem(ctag, "checksum")?;
    let loc = attr(&body[body.find("<location")?..], "href")?;
    Some((loc, sha))
}

/// The published repository `base` (a baseurl) and the snapshot list
/// `snapshot_url` as candidates. The primary metadata is cached under
/// `cache` by its sha256 and verified against repomd.xml.
/// A cache file's temp name, unique to this process and thread.
fn tmp_name(cache: &Path, what: &str) -> PathBuf {
    cache.join(
        format!(
            ".{what}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        )
        .replace(['(', ')'], ""),
    )
}

fn fetch_text(cache: &Path, url: &str, what: &str) -> Result<String, String> {
    let f = tmp_name(cache, what);
    let r = curl(url, &f)
        .and_then(|_| fs::read_to_string(&f).map_err(|e| format!("{}: {e}", f.display())));
    let _ = fs::remove_file(&f);
    r
}

/// What the published side says now, in one line: the primary metadata's
/// sha256 as repomd.xml names it, and the snapshot list's sha256. Cheap (two
/// small files); a change means the candidates changed.
pub fn remote_stamp(cache: &Path, base: &str, snapshot_url: &str) -> Result<String, String> {
    fs::create_dir_all(cache).map_err(|e| format!("{}: {e}", cache.display()))?;
    let repomd = fetch_text(
        cache,
        &format!("{}/repodata/repomd.xml", base.trim_end_matches('/')),
        "repomd",
    )?;
    let (_, sha) =
        repomd_primary(&repomd).ok_or("repomd.xml names no primary metadata with a sha256")?;
    let list = fetch_text(cache, snapshot_url, "snapshot")?;
    Ok(format!("{sha}:{}", sha256::bytes(list.as_bytes())))
}

/// Whether a make's packages may be filed: the published side must read as
/// it did when the make began. Unknown either way is a no.
pub fn filing_allowed(
    at_start: Option<&Result<String, String>>,
    now: &Result<String, String>,
) -> Result<(), String> {
    match (at_start, now) {
        (Some(Ok(a)), Ok(b)) if a == b => Ok(()),
        (Some(Ok(_)), Ok(_)) => {
            Err("the published repository or its snapshot changed during the make".into())
        }
        (_, Err(e)) => Err(format!("the published repository cannot be read now ({e})")),
        (Some(Err(e)), _) => Err(format!(
            "the published repository could not be read when the make began ({e})"
        )),
        (None, _) => Err("the published repository was not read when the make began".into()),
    }
}

/// `.remote/current.tsv`: the primary file each repository URL named last.
fn current_primaries(cache: &Path) -> BTreeMap<String, String> {
    fs::read_to_string(cache.join("current.tsv"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(u, f)| (u.to_string(), f.to_string()))
        .collect()
}

/// Read the published repository and its snapshot list. The whole fetch,
/// verify and read holds the cache's exclusive lock, so a concurrent fetch
/// or prune never removes or half-writes a file another process reads.
pub fn fetch_remote(cache: &Path, base: &str, snapshot_url: &str) -> Remote {
    let r = (|| -> Result<(String, String, String), String> {
        let _l = lock(cache, false)?;
        let repomd = fetch_text(
            cache,
            &format!("{}/repodata/repomd.xml", base.trim_end_matches('/')),
            "repomd",
        )?;
        let (loc, sha) =
            repomd_primary(&repomd).ok_or("repomd.xml names no primary metadata with a sha256")?;
        let name = format!(
            "primary-{sha}{}",
            if loc.ends_with(".zst") {
                ".xml.zst"
            } else {
                ".xml.gz"
            }
        );
        let gz = cache.join(&name);
        if sha256::file(&gz).ok().as_deref() != Some(sha.as_str()) {
            let part = tmp_name(cache, "part");
            curl(&format!("{}/{loc}", base.trim_end_matches('/')), &part)?;
            let got = sha256::file(&part)?;
            if got != sha {
                let _ = fs::remove_file(&part);
                return Err(format!(
                    "the primary metadata reads as sha256 {} but repomd.xml says {}",
                    short(&got),
                    short(&sha)
                ));
            }
            fs::rename(&part, &gz).map_err(|e| e.to_string())?;
        }
        // this URL's current primary, then the retention over every URL's
        let mut cur = current_primaries(cache);
        cur.insert(base.trim_end_matches('/').to_string(), name.clone());
        let text: String = cur.iter().map(|(u, f)| format!("{u}\t{f}\n")).collect();
        let tmp = tmp_name(cache, "current");
        fs::write(&tmp, text)
            .and_then(|_| fs::rename(&tmp, cache.join("current.tsv")))
            .map_err(|e| e.to_string())?;
        prune_remote_locked(cache);
        let tool = if loc.ends_with(".zst") {
            "zstd"
        } else {
            "gzip"
        };
        let out = std::process::Command::new(tool)
            .arg("-dc")
            .arg(&gz)
            .output()
            .map_err(|e| format!("running {tool}: {e}"))?;
        if !out.status.success() {
            return Err(format!("{tool} -dc {} failed", gz.display()));
        }
        let xml = String::from_utf8_lossy(&out.stdout).into_owned();
        let list = fetch_text(cache, snapshot_url, "snapshot")?;
        let stamp = format!("{sha}:{}", sha256::bytes(list.as_bytes()));
        Ok((xml, list, stamp))
    })();
    match r {
        Ok((xml, list, stamp)) => {
            let snap = parse_snapshot(&list);
            Remote {
                snapshot: parse_primary(&xml, Repo::Snapshot, Some(&snap)),
                packages: parse_primary(&xml, Repo::Packages, None),
                stamp: Some(stamp),
                consume: None,
            }
        }
        Err(e) => Remote {
            snapshot: Err(e.clone()),
            packages: Err(e),
            stamp: None,
            consume: None,
        },
    }
}

// ---------------------------------------------------------------------------
// one make: lookups before, filing after
// ---------------------------------------------------------------------------

pub struct Env<'a> {
    pub store: &'a Path,
    pub stage: &'a Path,
    pub ctx: &'a KeyCtx,
    pub tc: &'a [String],
    pub remote: &'a Remote,
    /// spec name -> why it is never shared
    pub excluded: &'a BTreeMap<String, String>,
    /// free space on the store's filesystem, in GB, measured before filing
    /// (None: unknown, and nothing is filed)
    pub free_gb: Option<u64>,
    /// SHARUKHAN_PKG_STORE_MAX_GB, if set
    pub max_gb: Option<u64>,
    /// the stage as each of this build's makes began (see [`make_mark`])
    pub makes: &'a [MakeMark],
    /// `rpm -qa` of a base sandbox root, in [`BASE_QF`]'s format (the
    /// builder container's rpm; tests inject their own)
    pub base_query: fn(&Path) -> Result<String, String>,
}

/// The query format [`Env::base_query`] prints.
pub const BASE_QF: &str = "%{NAME}\t%{EPOCHNUM}:%{VERSION}-%{RELEASE}\t%{ARCH}\t%{SHA256HEADER}\n";

/// A stage file's identity: a file written or renamed into its place has
/// another inode, size or mtime (a rename keeps the moved file's mtime, not
/// the inode of the file it replaces). Times alone never decide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileId {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i128,
}

fn file_id(p: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(p).ok()?;
    Some(FileId {
        dev: m.dev(),
        ino: m.ino(),
        size: m.size(),
        mtime_ns: m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
    })
}

/// The stage as a make begins (after its lookups placed what they reuse):
/// every stage RPM's identity, and where the package builder's
/// `LOGS/PackageUtils.log` and `LOGS/PackageManager.log` end.
#[derive(Debug, Clone)]
pub struct MakeMark {
    ids: HashMap<String, FileId>,
    utils_off: u64,
    mgr_off: u64,
}

const UTILS_LOG: &str = "LOGS/PackageUtils.log";
const MGR_LOG: &str = "LOGS/PackageManager.log";

pub fn make_mark(stage: &Path) -> MakeMark {
    let rpms = stage.join("RPMS");
    let ids = crate::build::find_files_rec(&rpms, "", ".rpm")
        .into_iter()
        .filter_map(|f| {
            let rel = f.strip_prefix(&rpms).ok()?.to_string_lossy().into_owned();
            Some((rel, file_id(&f)?))
        })
        .collect();
    let len = |r: &str| fs::metadata(stage.join(r)).map(|m| m.len()).unwrap_or(0);
    MakeMark {
        ids,
        utils_off: len(UTILS_LOG),
        mgr_off: len(MGR_LOG),
    }
}

/// One record of the package builder's PackageUtils log.
#[derive(Debug)]
enum BuildEv {
    /// "Building package: <spec>-<version>" (after the sandbox install)
    Start { off: u64, nv: String },
    /// "<spec> build done - RPMs: [ <files> ]" (the RPMs are in the stage)
    Done {
        off: u64,
        spec: String,
        files: Vec<String>,
    },
}

/// The package builder's log records (`record_start` lines) with the byte
/// offset each begins at.
fn log_records(text: &str) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    let mut off = 0u64;
    for l in text.split_inclusive('\n') {
        if let Some(m) = record_start(l.trim_end_matches('\n')) {
            out.push((off, m.to_string()));
        }
        off += l.len() as u64;
    }
    out
}

fn build_events(text: &str) -> Vec<BuildEv> {
    log_records(text)
        .into_iter()
        .filter_map(|(off, m)| {
            if let Some(nv) = m.strip_prefix("Building package: ") {
                return Some(BuildEv::Start {
                    off,
                    nv: nv.trim().to_string(),
                });
            }
            let (spec, rest) = m.split_once(" build done - RPMs: [")?;
            let files = rest
                .split(']')
                .next()?
                .split_whitespace()
                .map(String::from)
                .collect();
            Some(BuildEv::Done {
                off,
                spec: spec.to_string(),
                files,
            })
        })
        .collect()
}

/// "Package Status: ... Building: <n> ..." records: how many packages were
/// building as the scheduler handed out each one.
fn building_counts(text: &str) -> Vec<(u64, u32)> {
    log_records(text)
        .into_iter()
        .filter_map(|(off, m)| {
            let rest = m.strip_prefix("Package Status: ")?;
            let n = rest
                .split("Building: ")
                .nth(1)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()?;
            Some((off, n))
        })
        .collect()
}

/// Whether the key computed now describes the stage the build of `p` saw.
/// Its closure's stage members that are not as they were when `p`'s make
/// began (another inode, size or mtime, or new) must each have been built
/// in that make, by a build the package builder's log shows finished before
/// `p`'s started, in a make that built one package at a time; and never
/// rebuilt after. Anything else, or logs that cannot say, is a no.
fn stage_as_seen(
    stage: &Path,
    marks: &[MakeMark],
    p: &SpecPlan,
    members: &[PathBuf],
) -> Result<(), String> {
    let Some(first) = marks.first() else {
        return Err("there is no record of the stage as its make began".into());
    };
    let rpms = stage.join("RPMS");
    let utils = fs::read_to_string(stage.join(UTILS_LOG)).unwrap_or_default();
    let mgr = fs::read_to_string(stage.join(MGR_LOG)).unwrap_or_default();
    // a log shorter than a mark's offset was rewritten: its offsets say nothing
    let logs_whole = marks
        .iter()
        .all(|m| m.utils_off <= utils.len() as u64 && m.mgr_off <= mgr.len() as u64);
    let evs = if logs_whole {
        build_events(&utils)
    } else {
        Vec::new()
    };
    let nv = format!("{}-{}", p.spec, p.version);
    let start = evs.iter().rev().find_map(|e| match e {
        BuildEv::Start { off, nv: n } if *n == nv => Some(*off),
        _ => None,
    });
    // the make it was built in: the last mark before its start record
    let k = start.and_then(|s| marks.iter().rposition(|m| m.utils_off <= s));
    let base = k.map(|k| &marks[k]).unwrap_or(first);
    let changed: Vec<(String, String)> = members
        .iter()
        .filter_map(|m| {
            let rel = m.strip_prefix(&rpms).ok()?.to_string_lossy().into_owned();
            (base.ids.get(&rel) != file_id(m).as_ref()).then(|| {
                let name = m
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (rel, name)
            })
        })
        .collect();
    if changed.is_empty() {
        return Ok(());
    }
    let shown = changed
        .iter()
        .take(3)
        .map(|c| c.1.clone())
        .collect::<Vec<_>>()
        .join(", ");
    let (Some(k), Some(start)) = (k, start) else {
        return Err(format!(
            "{shown} changed in the stage during this build, and the package builder's log does not show when {nv} was built"
        ));
    };
    let seg_end = marks
        .get(k + 1)
        .map(|m| m.utils_off)
        .unwrap_or(utils.len() as u64);
    let mgr_end = marks
        .get(k + 1)
        .map(|m| m.mgr_off)
        .unwrap_or(mgr.len() as u64);
    let done = evs.iter().any(|e| matches!(e, BuildEv::Done { off, spec, .. } if *off > start && *off < seg_end && *spec == p.spec));
    if !done {
        return Err(format!("{shown} changed in the stage during this build, and the package builder's log does not show {nv} finish"));
    }
    let counts: Vec<u32> = building_counts(&mgr)
        .into_iter()
        .filter(|(off, _)| *off >= marks[k].mgr_off && *off < mgr_end)
        .map(|(_, n)| n)
        .collect();
    if counts.is_empty() {
        return Err(format!("{shown} changed in the stage during this build, and the package builder's log does not say how many packages its make built at once"));
    }
    if counts.iter().any(|n| *n > 1) {
        return Err(format!(
            "{shown} changed in the stage during a make that built packages in parallel, so what {nv}'s sandbox saw cannot be told"
        ));
    }
    for (_, name) in &changed {
        let before = evs.iter().any(|e| matches!(e, BuildEv::Done { off, files, .. } if *off >= marks[k].utils_off && *off < start && files.iter().any(|f| f == name)));
        let after = evs.iter().any(|e| matches!(e, BuildEv::Done { off, files, .. } if *off > start && files.iter().any(|f| f == name)));
        if !before || after {
            return Err(format!(
                "{name} changed in the stage during this build, and the package builder's log does not show it built before {nv} started (and not again after)"
            ));
        }
    }
    Ok(())
}

fn origin(ctx: &KeyCtx) -> String {
    format!("{} run {}", ctx.root_label, ctx.run_label)
}

/// Whether what the unbuilt spec `o` will build may enter the sandbox of
/// `p`, whose closure is `c`: one of its binary names is a member, a
/// requirement, a BuildRequires or a toolchain name; one of its declared
/// Provides is a requirement; it obsoletes or supplements a member; or it
/// declares an output by macro. Outputs rpmbuild generates are not known
/// before the build; the spec's current RPMs, whose names are checked,
/// stand for them.
fn may_enter(o: &SpecPlan, c: &Computed, p: &SpecPlan, tc: &[String]) -> bool {
    o.outs.unknown
        || o.rpms.iter().any(|(n, _)| {
            c.closure_names.contains(n)
                || c.requirements.contains(n)
                || p.brs.contains(n)
                || tc.contains(n)
        })
        || o.outs
            .provides
            .iter()
            .any(|x| c.requirements.contains(x) || p.brs.contains(x) || tc.contains(x))
        || o.outs.obsoletes.iter().any(|x| c.provided.contains(x))
        || o.outs.supplements.iter().any(|x| c.provided.contains(x))
}

/// How long one make's lookups may take before the make builds the rest.
pub const LOOKUP_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);

/// What a stored entry holds for `inp`. Reads the store only.
enum Peek {
    /// the headers of its RPMs
    Hit(Vec<Cand>),
    /// no entry: why not, against the newest one
    Miss(Vec<String>),
    /// an entry whose RPM headers cannot be read
    Unreadable(String),
}

fn peek(s: &mut Session, root: &Path, plan: &SpecPlan, inp: &Inputs) -> Peek {
    let dir = root.join(&inp.shelf).join(&plan.spec).join(&inp.key);
    let Ok(text) = fs::read_to_string(dir.join("manifest.tsv")) else {
        return Peek::Miss(explain_miss(root, &plan.spec, inp));
    };
    let man = parse_manifest(&text);
    let mut v = Vec::new();
    // the binary RPMs: what a sandbox can install (an SRPM never)
    for (rel, _) in man.into_iter().filter(|(r, _)| !r.starts_with("SRPMS/")) {
        let p = dir.join("rpms").join(&rel);
        let hdr = match s.hdr(&p) {
            Ok(h) => h,
            Err(e) => return Peek::Unreadable(format!("{rel}: {e}")),
        };
        v.push(Cand {
            repo: Repo::Local,
            rel,
            hdr,
            sha: None,
            path: Some(p),
        });
    }
    Peek::Hit(v)
}

/// Before a make: every unbuilt spec of `plan` whose closure resolves and
/// that no other unbuilt spec feeds is looked up. Per round, every hit is
/// placed at once, except one whose closure would take in another hit's
/// RPMs (its key would change): it waits for the next round. The candidate
/// pools are built once and grow by what is placed. The rounds repeat until
/// nothing more is placed, within [`LOOKUP_BUDGET`]. Returns the specs reused.
pub fn lookup_all(
    s: &mut Session,
    env: &Env,
    plan: &mut [SpecPlan],
    say: &mut dyn FnMut(&str),
) -> Vec<String> {
    lookup_within(s, env, plan, say, LOOKUP_BUDGET)
}

pub fn lookup_within(
    s: &mut Session,
    env: &Env,
    plan: &mut [SpecPlan],
    say: &mut dyn FnMut(&str),
    budget: std::time::Duration,
) -> Vec<String> {
    let t0 = std::time::Instant::now();
    let mut reused = Vec::new();
    let local = match stage_cands(s, env.stage) {
        Ok(v) => v,
        Err(e) => {
            say(&format!(
                "  package store: the stage's RPMs cannot be read ({e}); no reuse"
            ));
            return reused;
        }
    };
    let mut pools = Pools::new(&local, env.remote);
    let mut settled: BTreeSet<String> = BTreeSet::new();
    let id = |p: &SpecPlan| format!("{}-{}", p.spec, p.version);
    let (mut rounds, mut computed) = (0usize, 0usize);
    let summary = |say: &mut dyn FnMut(&str), rounds: usize, computed: usize, reused: usize| {
        say(&format!(
            "  package store: {computed} key(s) in {rounds} round(s), {reused} reused, in {:.1} s",
            t0.elapsed().as_secs_f64()
        ));
    };
    let view = View {
        stage: env.stage,
        local: &[],
        remote: env.remote,
        tc: env.tc,
        ctx: env.ctx,
    };
    loop {
        rounds += 1;
        let mut waiting: Vec<String> = Vec::new();
        let mut ready: Vec<(usize, Computed)> = Vec::new();
        for i in 0..plan.len() {
            let p = &plan[i];
            if !p.unbuilt || settled.contains(&id(p)) {
                continue;
            }
            if t0.elapsed() > budget {
                say(&format!(
                    "  package store: lookups stopped after {} s (the limit is {} s); the make builds the rest",
                    t0.elapsed().as_secs(),
                    budget.as_secs()
                ));
                summary(say, rounds, computed, reused.len());
                return reused;
            }
            if let Some(why) = env.excluded.get(&p.spec) {
                say(&format!(
                    "  package store: {} is never shared: {why}",
                    p.spec
                ));
                settled.insert(id(p));
                continue;
            }
            computed += 1;
            let c = match compute_in(s, p, &mut pools, &view) {
                Ok(c) => c,
                Err(e) => {
                    say(&format!(
                        "  package store: {}-{} is not shared: {e}",
                        p.spec, p.version
                    ));
                    settled.insert(id(p));
                    continue;
                }
            };
            // A requirement nothing provides yet may be what this make builds
            // under another name: the spec waits, and builds if it still does.
            if !c.unresolved.is_empty() {
                let u: Vec<&str> = c.unresolved.iter().take(3).map(String::as_str).collect();
                waiting.push(format!(
                    "{} (needs {}, which nothing in its build root provides)",
                    p.spec,
                    u.join(", ")
                ));
                continue;
            }
            let feeds: Vec<&str> = plan
                .iter()
                .filter(|o| o.unbuilt && o.spec != p.spec)
                .filter(|o| may_enter(o, &c, p, env.tc))
                .map(|o| o.spec.as_str())
                .collect();
            if !feeds.is_empty() {
                waiting.push(format!("{} (waits for {})", p.spec, feeds.join(", ")));
                continue;
            }
            ready.push((i, c));
        }
        // the entries of the ready specs; a miss is settled
        let mut hits: Vec<(usize, Computed, Vec<Cand>)> = Vec::new();
        for (i, c) in ready {
            settled.insert(id(&plan[i]));
            let p = &plan[i];
            let key = short(&c.inputs.key).to_string();
            match peek(s, env.store, p, &c.inputs) {
                Peek::Hit(cands) => hits.push((i, c, cands)),
                Peek::Miss(why) => {
                    say(&format!("  package store: no {}-{} stored under key {key}; the build makes it, because:", p.spec, p.version));
                    for w in why.iter().take(8) {
                        say(&format!("    - {w}"));
                    }
                    if why.len() > 8 {
                        say(&format!("    - and {} more input(s)", why.len() - 8));
                    }
                }
                Peek::Unreadable(why) => say(&format!(
                    "  package store: {}-{} not reused (key {key}): the stored RPM headers cannot be read ({why}); the build makes it",
                    p.spec, p.version
                )),
            }
        }
        // A hit whose closure, with every hit's RPMs in the stage, would take
        // in another hit's: its key would change, so it waits a round.
        let mut deferred: BTreeSet<usize> = BTreeSet::new();
        if hits.len() > 1 {
            let mut by_repos: BTreeMap<Vec<Repo>, Vec<usize>> = BTreeMap::new();
            for (h, (i, _, _)) in hits.iter().enumerate() {
                by_repos
                    .entry(plan[*i].repos().into_iter().collect())
                    .or_default()
                    .push(h);
            }
            for (repos, members) in by_repos {
                let base = match pools.pool(&repos.iter().copied().collect()) {
                    Ok(p) => p.cands.clone(),
                    Err(_) => continue,
                };
                let first = base.len();
                let mut owner = Vec::new();
                let mut cands = base;
                for (h, (_, _, hc)) in hits.iter().enumerate() {
                    for c in hc {
                        cands.push(Rc::new(c.clone()));
                        owner.push(h);
                    }
                }
                let pool = Pool::new(cands);
                for h in members {
                    let p = &plan[hits[h].0];
                    let mut seeds: Vec<String> = p.brs.clone();
                    seeds.extend(env.tc.iter().cloned());
                    seeds.push("build-essential".into());
                    let own = p.srpm();
                    let cl = closure_skipping(&pool, &seeds, Some(own.as_str()));
                    if cl
                        .members
                        .iter()
                        .any(|&m| m >= first && owner[m - first] != h)
                    {
                        deferred.insert(h);
                    }
                }
            }
            if deferred.len() == hits.len() {
                // each takes in another's: place the first, the rest re-key
                deferred.remove(&0);
            }
        }
        let mut placed_any = false;
        for (h, (i, c, _)) in hits.into_iter().enumerate() {
            if deferred.contains(&h) {
                settled.remove(&id(&plan[i]));
                continue;
            }
            let p = plan[i].clone();
            let key = short(&c.inputs.key).to_string();
            match restore(env.store, &p, &c.inputs, env.stage) {
                Lookup::Reused(rels, from) => {
                    say(&format!("  reused {}-{} from the package store (key {key}, built in {from}): {} RPM(s), every one verified by sha256", p.spec, p.version, rels.len()));
                    let rpms = env.stage.join("RPMS");
                    let mut new = Vec::new();
                    for r in rels.iter().filter(|r| !r.starts_with("SRPMS/")) {
                        let path = rpms.join(r);
                        if let Ok(hdr) = s.hdr(&path) {
                            new.push(Cand {
                                repo: Repo::Local,
                                rel: r.clone(),
                                hdr,
                                sha: None,
                                path: Some(path),
                            });
                        }
                    }
                    pools.add_local(new);
                    plan[i].unbuilt = false;
                    reused.push(p.spec.clone());
                    placed_any = true;
                }
                Lookup::Miss(why) => say(&format!("  package store: {}-{} not reused (key {key}): {}; the build makes it", p.spec, p.version, why.join("; "))),
                Lookup::Refused(why) => say(&format!("  package store: REFUSED the stored {}-{} under key {key}: {why}; the build makes it", p.spec, p.version)),
                Lookup::Blocked(why) => say(&format!(
                    "  package store: {}-{} not reused (key {key}): {why}; the build makes it",
                    p.spec, p.version
                )),
            }
        }
        if !placed_any {
            for w in waiting {
                say(&format!(
                    "  package store: not looked up: {w}; the build makes it"
                ));
            }
            summary(say, rounds, computed, reused.len());
            return reused;
        }
    }
}

/// `version-release`, with `epoch:` when it is not 0: as tdnf prints an Evr.
fn evr_of(h: &Hdr) -> String {
    match h.epoch {
        Some(e) if e > 0 => format!("{e}:{}-{}", h.version, h.release),
        _ => format!("{}-{}", h.version, h.release),
    }
}

fn norm_evr(e: &str) -> &str {
    e.strip_prefix("0:").unwrap_or(e)
}

/// Whether a log line starts a record of the package builder's logger
/// (`YYYY-MM-DD HH:MM:SS,mmm - LEVEL - name - message`).
fn record_start(l: &str) -> Option<&str> {
    let b = l.as_bytes();
    let shaped = b.len() > 26
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b' '
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b','
        && b[..4].iter().all(u8::is_ascii_digit);
    if !shaped {
        return None;
    }
    let rest = l.get(23..)?.strip_prefix(" - ")?;
    let (_, rest) = rest.split_once(" - ")?;
    let (_, msg) = rest.split_once(" - ")?;
    Some(msg)
}

/// The sandbox's installed set for the build of `p`, as the package builder
/// lists it (PackageBuilder: `tdnf list --installed -j`, "Listing final build
/// inputs") and logs it at debug level in `LOGS/<spec>-<version>/build-*.log`:
/// the last JSON array of {Name, Evr, Arch} objects there.
fn sandbox_installed(stage: &Path, p: &SpecPlan) -> Result<Vec<(String, String, String)>, String> {
    let dir = p.logs_dir(stage);
    let own = [format!("{}.log", p.spec), format!("{}-test.log", p.spec)];
    let mut found: Option<Vec<(String, String, String)>> = None;
    let mut logs: Vec<PathBuf> = fs::read_dir(&dir)
        .map_err(|e| format!("its log directory {} cannot be read ({e})", dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|f| {
            let n = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
            n.ends_with(".log") && !own.iter().any(|o| o == n)
        })
        .collect();
    logs.sort();
    for f in logs {
        let text = fs::read(&f).map_err(|e| format!("{}: {e}", f.display()))?;
        let text = String::from_utf8_lossy(&text);
        let mut msgs: Vec<String> = Vec::new();
        for l in text.lines() {
            match record_start(l) {
                Some(m) => msgs.push(m.to_string()),
                None => {
                    if let Some(last) = msgs.last_mut() {
                        last.push('\n');
                        last.push_str(l);
                    }
                }
            }
        }
        for m in msgs {
            let m = m.trim();
            if !m.starts_with('[') {
                continue;
            }
            let Ok(serde_json::Value::Array(v)) = serde_json::from_str::<serde_json::Value>(m)
            else {
                continue;
            };
            let list: Option<Vec<(String, String, String)>> = v
                .iter()
                .map(|o| {
                    Some((
                        o.get("Name")?.as_str()?.to_string(),
                        o.get("Evr")?.as_str()?.to_string(),
                        o.get("Arch")?.as_str()?.to_string(),
                    ))
                })
                .collect();
            if let Some(list) = list.filter(|l| !l.is_empty()) {
                found = Some(list);
            }
        }
    }
    found.ok_or_else(|| {
        format!(
            "the package builder did not record the sandbox's installed set in {} (at info it logs `tdnf list --installed` only with the package-builder-inputs-at-info fixup)",
            dir.display()
        )
    })
}

/// The base sandbox's packages (`stage/images/sandboxBase`, which every
/// build's sandbox overlays): (name, evr, arch) -> header sha256, read by
/// `query` (the builder container's rpm, so its rpm and dbpath are the
/// image's).
fn base_sandbox(
    stage: &Path,
    query: fn(&Path) -> Result<String, String>,
) -> Result<BTreeMap<(String, String, String), String>, String> {
    let root = stage.join("images/sandboxBase");
    if !root.is_dir() {
        return Err(format!("{} is not there", root.display()));
    }
    parse_base(&query(&root)?)
}

fn parse_base(text: &str) -> Result<BTreeMap<(String, String, String), String>, String> {
    let mut m = BTreeMap::new();
    for l in text.lines().filter(|l| !l.trim().is_empty()) {
        let f: Vec<&str> = l.split('\t').collect();
        if f.len() != 4 || f[3].len() != 64 {
            return Err(format!("the base sandbox's rpmdb reads oddly: {l}"));
        }
        m.insert(
            (
                f[0].to_string(),
                norm_evr(f[1]).to_string(),
                f[2].to_string(),
            ),
            f[3].to_string(),
        );
    }
    if m.is_empty() {
        return Err("the base sandbox's rpmdb lists nothing".into());
    }
    Ok(m)
}

fn repo_rank(r: Repo) -> u8 {
    match r {
        Repo::Local => 0,
        Repo::Snapshot | Repo::SnapshotC => 1,
        Repo::Packages | Repo::PackagesC => 2,
    }
}

/// `[epoch:]version-release` compared as rpm does (epoch, then version,
/// then release, each by rpmvercmp).
fn evr_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let split = |s: &str| -> (u64, String, String) {
        let (e, rest) = match s.split_once(':') {
            Some((e, r)) if e.chars().all(|c| c.is_ascii_digit()) => (e.parse().unwrap_or(0), r),
            _ => (0, s),
        };
        let (v, r) = rest.rsplit_once('-').unwrap_or((rest, ""));
        (e, v.to_string(), r.to_string())
    };
    let (ea, va, ra) = split(a);
    let (eb, vb, rb) = split(b);
    ea.cmp(&eb)
        .then_with(|| crate::buildexec::vercmp(&va, &vb))
        .then_with(|| crate::buildexec::vercmp(&ra, &rb))
}

/// The build's real installed set against its key's closure:
/// - every installed package is a member with the same NEVRA;
/// - for its name and arch, the version the key resolves is the one
///   installed: the newest member of that name in the highest-priority
///   repository that has one (local 10, then packages-snapshot 90, then
///   packages 100, as tdnf prefers them). A newer candidate than what was
///   installed, or two that rpm cannot order, and the key does not describe
///   the build;
/// - one the base sandbox holds carries the bytes of the stage RPM of that
///   NEVRA (the base is made once; a stage RPM rebuilt at the same NEVR
///   afterwards is not what the sandbox had).
fn check_installed(
    installed: &[(String, String, String)],
    members: &[Member],
    base: &BTreeMap<(String, String, String), String>,
) -> Result<(), String> {
    for (n, e, a) in installed {
        let e = norm_evr(e);
        let same: Vec<&Member> = members
            .iter()
            .filter(|m| m.name == *n && m.arch == *a)
            .collect();
        let ms: Vec<&&Member> = same.iter().filter(|m| norm_evr(&m.evr) == e).collect();
        if ms.is_empty() {
            return Err(format!(
                "the sandbox installed {n}-{e}.{a}, which its key does not hold"
            ));
        }
        let best = same.iter().map(|m| repo_rank(m.repo)).min().unwrap_or(0);
        let mut top: Vec<&str> = Vec::new();
        for m in same.iter().filter(|m| repo_rank(m.repo) == best) {
            let v = norm_evr(&m.evr);
            match top.first().map(|t| evr_cmp(v, t)) {
                None | Some(std::cmp::Ordering::Greater) => top = vec![v],
                Some(std::cmp::Ordering::Equal) if !top.contains(&v) => top.push(v),
                _ => {}
            }
        }
        if top.len() != 1 || top[0] != e {
            return Err(format!(
                "the sandbox installed {n}-{e}.{a}, but its key resolves {} there (the newest of its {} candidates), so the key does not describe this build",
                top.join(" or "),
                ["local", "snapshot", "published"][best as usize]
            ));
        }
        if let Some(hb) = base.get(&(n.clone(), e.to_string(), a.clone())) {
            let local: Vec<&String> = ms.iter().filter_map(|m| m.header_sha256.as_ref()).collect();
            if !local.is_empty() && !local.iter().any(|h| *h == hb) {
                return Err(format!(
                    "the base sandbox holds {n}-{e}.{a} with other bytes than the stage's (the stage RPM was replaced at the same NEVR after the base was made)"
                ));
            }
        }
    }
    Ok(())
}

/// What the build of `p` wrote, as the package builder itself lists it: the
/// `Wrote:` lines of `LOGS/<spec>-<version>/<spec>.log`, each under the
/// stage's RPMS or SRPMS. Refused unless every one is in the stage, newer
/// than `since`, the binary RPMs the builder looks for are among them, and
/// the SRPM is there exactly when build-src-rpm is on.
fn written(
    stage: &Path,
    p: &SpecPlan,
    ctx: &KeyCtx,
    since: SystemTime,
) -> Result<Vec<PathBuf>, String> {
    let log = p.logs_dir(stage).join(format!("{}.log", p.spec));
    let text = fs::read(&log)
        .map_err(|e| format!("its build log {} cannot be read ({e})", log.display()))?;
    let text = String::from_utf8_lossy(&text);
    let mut rels: BTreeSet<String> = BTreeSet::new();
    for l in text.lines() {
        let Some(w) = l.strip_prefix("Wrote: ") else {
            continue;
        };
        let w = w.trim();
        // the builder's own split: /SRPMS/ first, as /RPMS/ is inside it
        let rel = if let Some(i) = w.rfind("/SRPMS/") {
            format!("SRPMS/{}", &w[i + 7..])
        } else if let Some(i) = w.rfind("/RPMS/") {
            w[i + 6..].to_string()
        } else {
            return Err(format!("its build log names {w}, outside RPMS and SRPMS"));
        };
        if rel.contains("..") || rel.ends_with('/') {
            return Err(format!("its build log names {w}"));
        }
        rels.insert(rel);
    }
    if rels.is_empty() {
        return Err("its build log names no written RPM".into());
    }
    for r in p.rpm_rels() {
        if !rels.contains(&r) {
            return Err(format!(
                "its build log does not name {r}, which the package builder looks for"
            ));
        }
    }
    let (want_srpm, _) = ctx.outputs(&p.spec);
    let srpm = format!("SRPMS/{}", p.srpm());
    let srpms: Vec<&String> = rels.iter().filter(|r| r.starts_with("SRPMS/")).collect();
    if want_srpm && !rels.contains(&srpm) {
        return Err(format!(
            "build-src-rpm is on, but its source RPM {} was not written",
            p.srpm()
        ));
    }
    if let Some(x) = srpms.iter().find(|r| ***r != srpm || !want_srpm) {
        return Err(format!(
            "its build wrote {x}, which the switches in effect do not explain"
        ));
    }
    let mut out = Vec::new();
    for r in &rels {
        let f = stage_path(stage, r);
        match fs::metadata(&f).and_then(|m| m.modified()) {
            Ok(t) if t > since => out.push(f),
            Ok(_) => return Err(format!("{r} in the stage is older than this attempt")),
            Err(_) => return Err(format!("{r}, which its build wrote, is not in the stage")),
        }
    }
    Ok(out)
}

/// After a successful make attempt that began at `since`: file every spec of
/// `plan` it built (every RPM it looks for newer than `since`), in plan order
/// so a dependency's key is recorded before its dependents are keyed. The
/// key must describe the stage the spec's sandbox saw ([`stage_as_seen`])
/// and the packages it installed ([`check_installed`]).
pub fn file_built(
    s: &mut Session,
    env: &Env,
    plan: &[SpecPlan],
    since: SystemTime,
    say: &mut dyn FnMut(&str),
) {
    match env.free_gb {
        Some(g) if g >= MIN_FREE_GB => {}
        Some(g) => {
            say(&format!(
                "  package store: not filing, {g} GB free (below {MIN_FREE_GB} GB)"
            ));
            return;
        }
        None => {
            say("  package store: not filing, the free space of its filesystem cannot be read");
            return;
        }
    }
    let cap = cap_bytes(env.max_gb, env.free_gb.unwrap_or(0));
    let rpms = env.stage.join("RPMS");
    // the stage as the builds left it: nothing below changes its RPMs
    let local = match stage_cands(s, env.stage) {
        Ok(v) => v,
        Err(e) => {
            say(&format!(
                "  package store: the stage's RPMs cannot be read ({e}); nothing stored"
            ));
            return;
        }
    };
    let mut pools = Pools::new(&local, env.remote);
    for p in plan {
        let rels = p.rpm_rels();
        let fresh = !rels.is_empty()
            && rels.iter().all(|r| {
                fs::metadata(rpms.join(r))
                    .and_then(|m| m.modified())
                    .map(|t| t > since)
                    .unwrap_or(false)
            });
        if !fresh {
            continue;
        }
        if let Some(why) = env.excluded.get(&p.spec) {
            say(&format!("  package store: {} not stored: {why}", p.spec));
            continue;
        }
        // every output of this build, as its build log names them
        let files = match written(env.stage, p, env.ctx, since) {
            Ok(f) => f,
            Err(why) => {
                say(&format!(
                    "  package store: {}-{} not stored: {why}",
                    p.spec, p.version
                ));
                continue;
            }
        };
        let view = View {
            stage: env.stage,
            local: &local,
            remote: env.remote,
            tc: env.tc,
            ctx: env.ctx,
        };
        let c = match compute_in(s, p, &mut pools, &view) {
            Ok(c) => c,
            Err(e) => {
                say(&format!(
                    "  package store: {}-{} not stored: {e}",
                    p.spec, p.version
                ));
                continue;
            }
        };
        // the stage the key describes is the one its sandbox saw
        if let Err(why) = stage_as_seen(env.stage, env.makes, p, &c.local_members) {
            say(&format!(
                "  package store: {}-{} not stored: {why}",
                p.spec, p.version
            ));
            continue;
        }
        // what the sandbox really had installed, against the key
        let checked = sandbox_installed(env.stage, p).and_then(|inst| {
            let base = base_sandbox(env.stage, env.base_query)
                .map_err(|e| format!("the base sandbox's packages cannot be read ({e})"))?;
            check_installed(&inst, &c.members, &base)
        });
        if let Err(why) = checked {
            say(&format!(
                "  package store: {}-{} not stored: {why}",
                p.spec, p.version
            ));
            continue;
        }
        if let Err(e) = store(
            env.store,
            p,
            &c.inputs,
            env.stage,
            &files,
            &origin(env.ctx),
            say,
        ) {
            say(&format!(
                "  package store: {}-{} not stored: {e}",
                p.spec, p.version
            ));
        }
    }
    prune_at_open(env.store, cap, say);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpmhdr::testing::{bytes, Spec};

    /// A spec's entries on every shelf, newest first.
    fn spec_entries(root: &Path, spec: &str) -> Vec<PathBuf> {
        let mut v: Vec<(SystemTime, PathBuf)> = shelves(root)
            .iter()
            .flat_map(|sh| super::spec_entries(sh, spec))
            .filter_map(|p| Some((p.join("manifest.tsv").metadata().ok()?.modified().ok()?, p)))
            .collect();
        v.sort_by_key(|e| std::cmp::Reverse(e.0));
        v.into_iter().map(|(_, p)| p).collect()
    }

    struct T(PathBuf);
    impl Drop for T {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn tmp(tag: &str) -> T {
        let d =
            crate::safepath::test_base().join(format!("shk-pkgstore-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        T(d)
    }

    fn rpm(
        stage: &Path,
        name: &str,
        vr: &str,
        srpm: &str,
        req: &[&str],
        payload: &[u8],
    ) -> PathBuf {
        let (v, r) = vr.split_once('-').unwrap();
        let p = stage.join(format!("RPMS/x86_64/{name}-{vr}.x86_64.rpm"));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(
            &p,
            bytes(&Spec {
                name,
                version: v,
                release: r,
                arch: "x86_64",
                sourcerpm: srpm,
                provides: &[],
                requires: req,
                files: &[],
                payload,
            }),
        )
        .unwrap();
        p
    }

    /// A root: a spec dir for `app` (BuildRequires lib-devel) and `lib`
    /// (the toolchain package every sandbox installs), and a stage whose
    /// seeded RPMs are byte-identical between roots (`seed` bytes).
    fn root(base: &Path, name: &str, seed: &[u8]) -> (PathBuf, PathBuf) {
        let r = base.join(name);
        for s in ["app", "lib"] {
            let d = r.join(format!("5.0/SPECS/{s}"));
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join(format!("{s}.spec")), format!("%global build_if %{{photon_subrelease}} >= 91\nName: {s}\nVersion: 1\nRelease: 1%{{?dist}}\n")).unwrap();
            fs::write(d.join("fix.patch"), "patch\n").unwrap();
        }
        let stage = r.join("5.0/stage");
        rpm(
            &stage,
            "gcc",
            "12-1.ph5",
            "gcc-12-1.ph5.src.rpm",
            &["libc.so.6"],
            seed,
        );
        rpm(
            &stage,
            "glibc",
            "2.43-9.ph5",
            "glibc-2.43-9.ph5.src.rpm",
            &[],
            seed,
        );
        rpm(
            &stage,
            "build-essential",
            "0.1-1.ph5",
            "build-essential-0.1-1.ph5.src.rpm",
            &[],
            seed,
        );
        // glibc provides libc.so.6
        let p = stage.join("RPMS/x86_64/glibc-2.43-9.ph5.x86_64.rpm");
        fs::write(
            &p,
            bytes(&Spec {
                name: "glibc",
                version: "2.43",
                release: "9.ph5",
                arch: "x86_64",
                sourcerpm: "glibc-2.43-9.ph5.src.rpm",
                provides: &["libc.so.6"],
                requires: &[],
                files: &["/usr/bin/ldd"],
                payload: seed,
            }),
        )
        .unwrap();
        write_base(&stage);
        (r.join("5.0"), stage)
    }

    /// The base sandbox as made from the stage now (its rpmdb, see
    /// [`base_sandbox`]): gcc, glibc and build-essential.
    fn write_base(stage: &Path) {
        let mut text = String::new();
        for f in [
            "gcc-12-1.ph5",
            "glibc-2.43-9.ph5",
            "build-essential-0.1-1.ph5",
        ] {
            let h =
                crate::rpmhdr::read(&stage.join(format!("RPMS/x86_64/{f}.x86_64.rpm"))).unwrap();
            text.push_str(&format!(
                "{}\t0:{}-{}\t{}\t{}\n",
                h.name, h.version, h.release, h.arch, h.header_sha256
            ));
        }
        fs::create_dir_all(stage.join("images/sandboxBase")).unwrap();
        fs::write(stage.join("images/sandboxBase.tsv"), text).unwrap();
    }

    /// The package builder's own log of a build (info, with the inputs fixup), with the
    /// sandbox's installed set (`tdnf list --installed -j`).
    fn build_log(stage: &Path, p: &SpecPlan, installed: &[(&str, &str)]) {
        fs::create_dir_all(p.logs_dir(stage)).unwrap();
        let list: Vec<serde_json::Value> = installed
            .iter()
            .map(|(n, e)| serde_json::json!({"Name": n, "Arch": "x86_64", "Evr": e, "Repo": "@System"}))
            .collect();
        let name = format!("build-{}-{}", p.spec, p.version);
        let text = format!(
            "2027-01-02 10:00:00,001 - INFO - {name} - Building package : {}\n\
2027-01-02 10:00:01,002 - DEBUG - {name} - Container.runCmd(['tdnf', 'list', '--installed', '--disablerepo=*', '-j'], env={{}})\n\
2027-01-02 10:00:01,500 - INFO - {name} - {}\n\
2027-01-02 10:00:02,000 - DEBUG - {name} - done\n",
            p.spec,
            serde_json::to_string_pretty(&list).unwrap()
        );
        fs::write(p.logs_dir(stage).join(format!("{name}.log")), text).unwrap();
    }

    const INSTALLED: &[(&str, &str)] = &[
        ("gcc", "12-1.ph5"),
        ("glibc", "2.43-9.ph5"),
        ("build-essential", "0.1-1.ph5"),
    ];

    fn plans(tree: &Path) -> Vec<SpecPlan> {
        let mk = |s: &str, brs: Vec<&str>, stage: Stage| SpecPlan {
            spec: s.into(),
            version: "1-1.ph5".into(),
            dir: tree.join(format!("SPECS/{s}")),
            stage,
            strict: false,
            extra: false,
            sans: false,
            brs: brs.into_iter().map(String::from).collect(),
            rpms: vec![
                (s.to_string(), "x86_64".into()),
                (format!("{s}-devel"), "x86_64".into()),
            ],
            unbuilt: true,
            outs: Default::default(),
        };
        vec![
            mk("lib", vec!["gcc", "mpfr"], Stage::CoreToolchain),
            mk("app", vec!["lib-devel", "gcc"], Stage::Packages),
        ]
    }

    /// Every root builds subrelease 91 (baseline-sr91-root and sr91-root,
    /// or two runs of one root) unless a test says otherwise.
    fn ctx(root: &str) -> KeyCtx {
        KeyCtx {
            arch: "x86_64".into(),
            macros: BTreeMap::from([
                ("dist".into(), ".ph5".into()),
                ("photon_release_version".into(), "5.0".into()),
                ("with_check".into(), "0".into()),
                ("KERNEL_VERSION".into(), "6.1.160".into()),
                ("KERNEL_RELEASE".into(), "1.ph5".into()),
                ("kernelsubrelease".into(), ".0601160001".into()),
            ]),
            variant: BTreeMap::from([
                ("photon_subrelease".into(), "91".into()),
                ("photon_build_number".into(), "abc1234".into()),
                ("phvcs".into(), "https://github.com/vmware/photon/commit/abc1234;https://github.com/vmware/photon/commit/def5678".into()),
            ]),
            build_params: "p".into(),
            builder_code: "c".into(),
            builder_image: "sha256:img".into(),
            root_label: root.into(),
            run_label: "59".into(),
            ..Default::default()
        }
    }

    /// The published snapshot: one package the core-toolchain spec lib installs.
    fn snapshot(sha: &str) -> Remote {
        let xml = format!(
            "<metadata><package type=\"rpm\"><name>mpfr</name><arch>x86_64</arch><version epoch=\"0\" ver=\"4.2.1\" rel=\"1.ph5\"/>\
<checksum type=\"sha256\" pkgid=\"YES\">{sha}</checksum><location href=\"x86_64/mpfr-4.2.1-1.ph5.x86_64.rpm\"/>\
<format><rpm:provides><rpm:entry name=\"mpfr\"/></rpm:provides></format></package></metadata>"
        );
        Remote {
            snapshot: parse_primary(&xml, Repo::Snapshot, None),
            packages: Err("not needed".into()),
            stamp: None,
            consume: None,
        }
    }

    /// The fake build: every unbuilt spec of the plan in order, each with a
    /// LOGS dir born before its RPMs, with bytes no other build repeats.
    fn fake_make(stage: &Path, plan: &mut [SpecPlan], calls: &mut Vec<String>) {
        fake_make_as(stage, plan, calls, &KeyCtx::default())
    }

    /// The build log the package builder leaves: a `Wrote:` line for each
    /// file (a path under the stage's RPMS or SRPMS), as the sandbox names it.
    fn wrote_log(stage: &Path, p: &SpecPlan, files: &[PathBuf]) {
        fs::create_dir_all(p.logs_dir(stage)).unwrap();
        let mut text = String::from("+ rpmbuild\n");
        for f in files {
            let rel = stage_rel(stage, f).unwrap();
            let inside = match rel.strip_prefix("SRPMS/") {
                Some(x) => format!("/usr/src/photon/SRPMS/{x}"),
                None => format!("/usr/src/photon/RPMS/{rel}"),
            };
            text.push_str(&format!("Wrote: {inside}\n"));
        }
        fs::write(p.logs_dir(stage).join(format!("{}.log", p.spec)), text).unwrap();
    }

    /// [`wrote_log`] for the binary RPMs the builder looks for.
    fn wrote_plan_log(stage: &Path, p: &SpecPlan) {
        let files: Vec<PathBuf> = p
            .rpm_rels()
            .iter()
            .map(|r| stage.join("RPMS").join(r))
            .collect();
        builder_start(stage, p, 1);
        wrote_log(stage, p, &files);
        build_log(stage, p, INSTALLED);
        builder_done(stage, p, &files);
    }

    fn append(f: &Path, text: &str) {
        use std::io::Write;
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(f)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    /// The package builder's records as a build begins: the scheduler's
    /// status as it hands the spec out (`building` at once), then
    /// PackageUtils' start.
    fn builder_start(stage: &Path, p: &SpecPlan, building: u32) {
        append(&stage.join(MGR_LOG), &format!("2027-01-02 10:00:00,000 - INFO - PackageManager - Package Status: Total: 9 Building: {building} Broken: 0 Pending: 0 Done: 1\n"));
        append(
            &stage.join(UTILS_LOG),
            &format!(
                "2027-01-02 10:00:00,100 - INFO - PackageUtils - Building package: {}-{}\n",
                p.spec, p.version
            ),
        );
    }

    /// PackageUtils' record as a build is done, naming its RPMs.
    fn builder_done(stage: &Path, p: &SpecPlan, files: &[PathBuf]) {
        let names: String = files
            .iter()
            .filter(|f| {
                f.extension().is_some_and(|e| e == "rpm")
                    && !f.to_string_lossy().ends_with(".src.rpm")
            })
            .map(|f| format!("{} ", f.file_name().unwrap().to_string_lossy()))
            .collect();
        append(&stage.join(UTILS_LOG), &format!("2027-01-02 10:00:01,000 - INFO - PackageUtils - {} build done - RPMs: [ {names}]\n\n", p.spec));
    }

    /// The base sandbox's rpmdb for tests: `<root>.tsv` beside it.
    fn tsv_query(root: &Path) -> Result<String, String> {
        let f = root.with_extension("tsv");
        fs::read_to_string(&f).map_err(|e| format!("{}: {e}", f.display()))
    }

    /// [`fake_make`] writing what `ctx`'s switches ask for: each spec's SRPM
    /// and a `<spec>-debuginfo` RPM.
    fn fake_make_as(stage: &Path, plan: &mut [SpecPlan], calls: &mut Vec<String>, ctx: &KeyCtx) {
        for p in plan.iter_mut().filter(|p| p.unbuilt) {
            fs::create_dir_all(p.logs_dir(stage)).unwrap();
            builder_start(stage, p, 1);
            std::thread::sleep(std::time::Duration::from_millis(15));
            let nonce = format!("{}-{:?}", p.spec, SystemTime::now());
            let (want_srpm, want_dbg) = ctx.outputs(&p.spec);
            let mut wrote = Vec::new();
            if want_srpm {
                let f = stage.join("SRPMS").join(p.srpm());
                fs::create_dir_all(f.parent().unwrap()).unwrap();
                fs::write(&f, format!("srpm {nonce}")).unwrap();
                wrote.push(f);
            }
            let mut names: Vec<String> = p.rpms.iter().map(|(n, _)| n.clone()).collect();
            if want_dbg {
                names.push(format!("{}-debuginfo", p.spec));
            }
            for n in &names {
                let provides: Vec<&str> = vec![];
                let req: Vec<&str> = if p.spec == "app" {
                    vec!["lib-devel"]
                } else {
                    vec![]
                };
                let path = stage.join(format!("RPMS/x86_64/{n}-1-1.ph5.x86_64.rpm"));
                fs::write(
                    &path,
                    bytes(&Spec {
                        name: n,
                        version: "1",
                        release: "1.ph5",
                        arch: "x86_64",
                        sourcerpm: &p.srpm(),
                        provides: &provides,
                        requires: &req,
                        files: &[],
                        payload: nonce.as_bytes(),
                    }),
                )
                .unwrap();
                wrote.push(path);
            }
            wrote_log(stage, p, &wrote);
            build_log(stage, p, INSTALLED);
            builder_done(stage, p, &wrote);
            p.unbuilt = false;
            calls.push(p.spec.clone());
            // the builder publishes, then starts the next package: never in one clock tick
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }

    struct Run {
        log: Vec<String>,
        calls: Vec<String>,
        reused: Vec<String>,
    }

    fn run(
        store: &Path,
        tree: &Path,
        stage: &Path,
        ctx: &KeyCtx,
        remote: &Remote,
        excluded: &BTreeMap<String, String>,
        mutate: &dyn Fn(&mut Vec<SpecPlan>),
    ) -> Run {
        run_tc(store, tree, stage, ctx, remote, excluded, mutate, &["gcc"])
    }

    #[allow(clippy::too_many_arguments)]
    fn run_tc(
        store: &Path,
        tree: &Path,
        stage: &Path,
        ctx: &KeyCtx,
        remote: &Remote,
        excluded: &BTreeMap<String, String>,
        mutate: &dyn Fn(&mut Vec<SpecPlan>),
        tc: &[&str],
    ) -> Run {
        let mut s = Session::default();
        let tc: Vec<String> = tc.iter().map(|x| x.to_string()).collect();
        let marks = vec![make_mark(&stage)];
        let env = Env {
            store,
            stage,
            ctx,
            tc: &tc,
            remote,
            excluded,
            free_gb: Some(100),
            max_gb: None,
            makes: &marks,
            base_query: tsv_query,
        };
        let mut plan = plans(tree);
        mutate(&mut plan);
        let mut log = Vec::new();
        let reused = lookup_all(&mut s, &env, &mut plan, &mut |l| log.push(l.to_string()));
        let since = SystemTime::now() - std::time::Duration::from_millis(5);
        std::thread::sleep(std::time::Duration::from_millis(15));
        let mut calls = Vec::new();
        fake_make_as(stage, &mut plan, &mut calls, ctx);
        let mut all = plans(tree);
        mutate(&mut all);
        file_built(&mut s, &env, &all, since, &mut |l| log.push(l.to_string()));
        Run { log, calls, reused }
    }

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn no_change(_: &mut Vec<SpecPlan>) {}

    #[test]
    fn an_identical_toolchain_rebuild_in_two_roots_shares_and_so_do_its_dependents() {
        let t = tmp("share");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "sr91", b"seed");
        let a = run(
            &store,
            &ta,
            &sa,
            &ctx("sr91-root"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        assert_eq!(a.calls, vec!["lib", "app"], "{:?}", a.log);
        assert!(
            a.log
                .iter()
                .any(|l| l.contains("stored 2 RPM(s) of app-1-1.ph5")),
            "{:?}",
            a.log
        );
        // another root of the same subrelease, its stage seeded with the same RPMs
        let (tb, sb) = root(&t.0, "baseline-sr91", b"seed");
        let b = run(
            &store,
            &tb,
            &sb,
            &ctx("baseline-sr91-root"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        assert_eq!(b.reused, vec!["lib", "app"], "{:?}", b.log);
        assert!(b.calls.is_empty(), "no build runs: {:?}", b.calls);
        assert!(
            b.log.iter().any(|l| l
                .starts_with("  reused lib-1-1.ph5 from the package store (key ")
                && l.contains("built in sr91-root run 59")),
            "{:?}",
            b.log
        );
        // the dependent's key holds lib's key, not its bytes
        let prov = read_provenance(&sb);
        assert_eq!(prov.len(), 4, "{prov:?}");
        let app_entry = spec_entries(&store, "app");
        let inputs = fs::read_to_string(app_entry[0].join("inputs.tsv")).unwrap();
        assert!(
            inputs.contains("in:local:lib-devel-1-1.ph5.x86_64.rpm\tkey:"),
            "{inputs}"
        );
        // app reads only the stage, whose RPMs ship no macro mentioning it
        assert!(
            inputs.contains("macro:photon_subrelease\tnot read"),
            "{inputs}"
        );
        // lib installs a published RPM whose payload is not read: keyed by value
        let lib_inputs =
            fs::read_to_string(spec_entries(&store, "lib")[0].join("inputs.tsv")).unwrap();
        assert!(
            lib_inputs.contains("macro:photon_subrelease\t91"),
            "{lib_inputs}"
        );
        // so the same lib for subrelease 93 is another build
        let (tc, sc) = root(&t.0, "sr93", b"seed");
        let mut c93 = ctx("sr93-root");
        c93.variant.insert("photon_subrelease".into(), "93".into());
        let c = run(&store, &tc, &sc, &c93, &snapshot(SHA_A), &none, &no_change);
        assert!(
            c.log
                .iter()
                .any(|l| l.contains("the rpmbuild macro photon_subrelease changed")),
            "{:?}",
            c.log
        );
        assert_eq!(c.calls, vec!["lib", "app"]);
        assert!(fs::read_to_string(app_entry[0].join("origin.tsv"))
            .unwrap()
            .starts_with("sr91-root run 59"));
    }

    #[test]
    fn one_differing_snapshot_checksum_breaks_the_package_and_its_dependents() {
        let t = tmp("snap");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        let (tb, sb) = root(&t.0, "b", b"seed");
        let b = run(
            &store,
            &tb,
            &sb,
            &ctx("b"),
            &snapshot(SHA_B),
            &none,
            &no_change,
        );
        assert!(b.reused.is_empty(), "{:?}", b.log);
        assert_eq!(b.calls, vec!["lib", "app"]);
        assert!(
            b.log
                .iter()
                .any(|l| l
                    .contains("the build root RPM snapshot:mpfr-4.2.1-1.ph5.x86_64.rpm changed")),
            "{:?}",
            b.log
        );
        assert!(
            b.log.iter().any(|l| l.contains(
                "not looked up: app (needs lib-devel, which nothing in its build root provides)"
            )),
            "{:?}",
            b.log
        );
        // app was keyed on B's own lib build, whose key differs: stored apart
        assert_eq!(spec_entries(&store, "app").len(), 2);
    }

    #[test]
    fn a_differing_input_names_itself_and_nothing_is_reused() {
        type Change = Box<dyn Fn(&Path, &Path, &mut KeyCtx)>;
        let cases: Vec<(&str, Change, &str)> = vec![
            (
                "patch",
                Box::new(|tree, _, _| {
                    fs::write(tree.join("SPECS/lib/fix.patch"), "patch!\n").unwrap()
                }),
                "the spec directory content",
            ),
            (
                "subrelease conditional",
                Box::new(|tree, _, _| {
                    fs::write(
                        tree.join("SPECS/lib/lib.spec"),
                        "Name: lib\n%if %{photon_subrelease} >= 93\nPatch0: fix.patch\n%endif\n",
                    )
                    .unwrap()
                }),
                "the spec directory content",
            ),
            (
                "dep bytes",
                Box::new(|_, stage, _| {
                    rpm(
                        stage,
                        "gcc",
                        "12-1.ph5",
                        "gcc-12-1.ph5.src.rpm",
                        &["libc.so.6"],
                        b"other",
                    );
                }),
                "the build root RPM local:gcc-12-1.ph5.x86_64.rpm changed",
            ),
            (
                "dep nevr",
                Box::new(|_, stage, _| {
                    let _ = fs::remove_file(stage.join("RPMS/x86_64/gcc-12-1.ph5.x86_64.rpm"));
                    rpm(
                        stage,
                        "gcc",
                        "12-2.ph5",
                        "gcc-12-2.ph5.src.rpm",
                        &["libc.so.6"],
                        b"seed",
                    );
                }),
                "the build root RPM local:gcc-12-2.ph5.x86_64.rpm is a new input",
            ),
            (
                "macro",
                Box::new(|_, _, c| {
                    c.macros.insert("dist".into(), ".ph6".into());
                }),
                "the rpmbuild macro dist changed",
            ),
            (
                "builder",
                Box::new(|_, _, c| c.builder_image = "sha256:other".into()),
                "the builder image digest changed",
            ),
        ];
        for (tag, change, reason) in cases {
            let t = tmp(&format!("diff-{}", tag.replace(' ', "-")));
            let store = t.0.join("store");
            let none = BTreeMap::new();
            let (ta, sa) = root(&t.0, "a", b"seed");
            run(
                &store,
                &ta,
                &sa,
                &ctx("a"),
                &snapshot(SHA_A),
                &none,
                &no_change,
            );
            let (tb, sb) = root(&t.0, "b", b"seed");
            let mut c = ctx("b");
            change(&tb, &sb, &mut c);
            let b = run(&store, &tb, &sb, &c, &snapshot(SHA_A), &none, &no_change);
            assert!(!b.reused.contains(&"lib".to_string()), "{tag}: {:?}", b.log);
            assert!(b.calls.contains(&"lib".to_string()), "{tag}");
            assert!(
                b.log.iter().any(|l| l.contains(reason)),
                "{tag}: want {reason:?} in {:?}",
                b.log
            );
        }
    }

    #[test]
    fn the_subrelease_is_keyed_when_the_spec_reads_it() {
        let t = tmp("reads");
        let d = t.0.join("x");
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("x.spec"),
            "%global build_if %{photon_subrelease} >= 91\nName: x\n",
        )
        .unwrap();
        assert!(spec_dir_reads(&d).is_empty());
        fs::write(d.join("x.inc"), "%if 0%{?photon_subrelease} > 92\n%endif\n").unwrap();
        assert_eq!(
            spec_dir_reads(&d),
            BTreeSet::from(["photon_subrelease".to_string()])
        );
    }

    #[test]
    fn a_corrupted_stored_rpm_is_refused_and_rebuilt() {
        let t = tmp("corrupt");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        let e = spec_entries(&store, "lib");
        // the stored file is a hard link of root a's stage file: break the link, then corrupt
        let f = e[0].join("rpms/x86_64/lib-1-1.ph5.x86_64.rpm");
        let data = fs::read(&f).unwrap();
        fs::remove_file(&f).unwrap();
        let mut bad = data.clone();
        bad.push(0);
        fs::write(&f, bad).unwrap();
        let (tb, sb) = root(&t.0, "b", b"seed");
        let b = run(
            &store,
            &tb,
            &sb,
            &ctx("b"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        assert!(
            b.log
                .iter()
                .any(|l| l.contains("REFUSED the stored lib-1-1.ph5")),
            "{:?}",
            b.log
        );
        assert!(b.calls.contains(&"lib".to_string()));
    }

    #[test]
    fn an_unresolved_recommends_blocks_the_lookup() {
        let t = tmp("unresolved");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        let (tb, sb) = root(&t.0, "b", b"seed");
        // gcc recommends a virtual name nothing in b's build root provides:
        // this make may build its provider, so lib waits and then builds
        fs::write(
            sb.join("RPMS/x86_64/gcc-12-1.ph5.x86_64.rpm"),
            crate::rpmhdr::testing::bytes_recommending(
                &Spec {
                    name: "gcc",
                    version: "12",
                    release: "1.ph5",
                    arch: "x86_64",
                    sourcerpm: "gcc-12-1.ph5.src.rpm",
                    provides: &[],
                    requires: &["libc.so.6"],
                    files: &[],
                    payload: b"seed",
                },
                &["foo-virtual"],
            ),
        )
        .unwrap();
        let b = run(
            &store,
            &tb,
            &sb,
            &ctx("b"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        assert!(b.reused.is_empty(), "{:?}", b.log);
        assert_eq!(b.calls, vec!["lib", "app"]);
        assert!(
            b.log.iter().any(|l| l.contains(
                "not looked up: lib (needs foo-virtual, which nothing in its build root provides)"
            )),
            "{:?}",
            b.log
        );
        assert!(
            !b.log.iter().any(|l| l.contains("no lib-1-1.ph5 stored")),
            "no lookup at all: {:?}",
            b.log
        );
    }

    #[test]
    fn an_optional_toolchain_rpm_changes_the_key() {
        let t = tmp("opttc");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run_tc(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
            &["gcc"],
        );
        let (tb, sb) = root(&t.0, "b", b"seed");
        // listOptionalToolChainRPMsToInstall gains glibc: already in the
        // closure, so only the toolchain list itself can tell
        let b = run_tc(
            &store,
            &tb,
            &sb,
            &ctx("b"),
            &snapshot(SHA_A),
            &none,
            &no_change,
            &["gcc", "glibc"],
        );
        assert!(b.reused.is_empty(), "{:?}", b.log);
        assert_eq!(b.calls, vec!["lib", "app"]);
        assert!(
            b.log.iter().any(|l| l
                .contains("the toolchain every sandbox installs (builder-pkg-preq.json) changed")),
            "{:?}",
            b.log
        );
    }

    #[test]
    fn a_kernel_release_bump_changes_the_key_of_every_spec() {
        let t = tmp("kernrel");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        // lib reads the kernel's release the way sysdig's spec does
        let spec = ta.join("SPECS/lib/lib.spec");
        let text = fs::read_to_string(&spec).unwrap();
        fs::write(
            &spec,
            format!("{text}Requires: linux = %{{KERNEL_VERSION}}-%{{KERNEL_RELEASE}}\n"),
        )
        .unwrap();
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        let (tb, sb) = root(&t.0, "b", b"seed");
        fs::write(tb.join("SPECS/lib/lib.spec"), fs::read(&spec).unwrap()).unwrap();
        let mut c = ctx("b");
        c.macros.insert("KERNEL_RELEASE".into(), "2.ph5".into());
        c.macros
            .insert("kernelsubrelease".into(), ".0601160002".into());
        let b = run(&store, &tb, &sb, &c, &snapshot(SHA_A), &none, &no_change);
        assert!(b.reused.is_empty(), "{:?}", b.log);
        assert_eq!(b.calls, vec!["lib", "app"]);
        let at = b
            .log
            .iter()
            .position(|l| l.contains("no lib-1-1.ph5 stored"))
            .unwrap_or_else(|| panic!("{:?}", b.log));
        assert!(
            b.log[at + 1..]
                .iter()
                .take_while(|l| l.starts_with("    - "))
                .any(|l| l.contains("the rpmbuild macro KERNEL_RELEASE changed")),
            "{:?}",
            b.log
        );
        // app never reads the kernel's release: its key changes all the same,
        // over the same build root
        let mut s = Session::default();
        let local = stage_cands(&mut s, &sa).unwrap();
        let remote = snapshot(SHA_A);
        let tc = vec!["gcc".to_string()];
        let app = plans(&ta).remove(1);
        let key = |s: &mut Session, c: &KeyCtx| {
            compute(
                s,
                &app,
                &View {
                    stage: &sa,
                    local: &local,
                    remote: &remote,
                    tc: &tc,
                    ctx: c,
                },
            )
            .unwrap()
            .inputs
        };
        let (old, new) = (key(&mut s, &ctx("a")), key(&mut s, &c));
        assert_ne!(old.key, new.key);
        assert!(explain(&old.text, &new.text)
            .contains(&"the rpmbuild macro KERNEL_RELEASE changed".to_string()));
        // and the same kernel again shares
        let (tc, sc) = root(&t.0, "c", b"seed");
        fs::write(tc.join("SPECS/lib/lib.spec"), fs::read(&spec).unwrap()).unwrap();
        let again = run(
            &store,
            &tc,
            &sc,
            &ctx("c"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        assert_eq!(again.reused, vec!["lib", "app"], "{:?}", again.log);
    }

    #[test]
    fn a_stage_file_with_other_bytes_is_never_replaced_by_a_restore() {
        let t = tmp("samename");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        let (tb, sb) = root(&t.0, "b", b"seed");
        // b's stage already has lib's file name, with other bytes (and
        // repodata createrepo --update may keep for it)
        let mine = sb.join("RPMS/x86_64/lib-1-1.ph5.x86_64.rpm");
        fs::write(
            &mine,
            bytes(&Spec {
                name: "lib",
                version: "1",
                release: "1.ph5",
                arch: "x86_64",
                sourcerpm: "lib-1-1.ph5.src.rpm",
                provides: &[],
                requires: &[],
                files: &[],
                payload: b"another lib build",
            }),
        )
        .unwrap();
        let before = fs::read(&mine).unwrap();
        let mut s = Session::default();
        let tc = vec!["gcc".to_string()];
        let remote = snapshot(SHA_A);
        let c = ctx("b");
        let marks = vec![make_mark(&sb)];
        let env = Env {
            store: &store,
            stage: &sb,
            ctx: &c,
            tc: &tc,
            remote: &remote,
            excluded: &none,
            free_gb: Some(100),
            max_gb: None,
            makes: &marks,
            base_query: tsv_query,
        };
        let mut plan = plans(&tb);
        let mut log = Vec::new();
        let reused = lookup_all(&mut s, &env, &mut plan, &mut |l| log.push(l.to_string()));
        assert!(!reused.contains(&"lib".to_string()), "{log:?}");
        assert!(
            log.iter()
                .any(|l| l.contains("lib-1-1.ph5 not reused") && l.contains("other bytes")),
            "{log:?}"
        );
        assert_eq!(
            fs::read(&mine).unwrap(),
            before,
            "untouched: the build replaces it, with a full metadata update"
        );
        assert!(
            !sb.join("RPMS/x86_64/lib-devel-1-1.ph5.x86_64.rpm").exists(),
            "nothing of lib placed"
        );
        assert!(plan[0].unbuilt, "lib is still built");
        // the entry itself is fine and stays
        assert_eq!(spec_entries(&store, "lib").len(), 1);
    }

    /// The snapshot with mpfr at `ver`, and a readable (empty) full repository.
    fn snapshot_v(ver: &str) -> Remote {
        let xml = format!(
            "<metadata><package type=\"rpm\"><name>mpfr</name><arch>x86_64</arch><version epoch=\"0\" ver=\"{ver}\" rel=\"1.ph5\"/>\
<checksum type=\"sha256\" pkgid=\"YES\">{SHA_A}</checksum><location href=\"x86_64/mpfr-{ver}-1.ph5.x86_64.rpm\"/>\
<format><rpm:provides><rpm:entry name=\"mpfr\"/></rpm:provides></format></package></metadata>"
        );
        Remote {
            snapshot: parse_primary(&xml, Repo::Snapshot, None),
            packages: Ok(Vec::new()),
            stamp: None,
            consume: None,
        }
    }

    #[test]
    fn a_changed_snapshot_version_of_an_extra_build_require_changes_the_key() {
        let t = tmp("ebr");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        // app installs mpfr by ExtraBuildRequires (the plan driver lists it
        // among the BuildRequires); lib does not install it
        let ebr = |p: &mut Vec<SpecPlan>| {
            p[0].brs = vec!["gcc".into()];
            p[1].extra = true;
            p[1].brs.push("mpfr".into());
        };
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot_v("4.2.1"),
            &none,
            &ebr,
        );
        let (tb, sb) = root(&t.0, "b", b"seed");
        let b = run(
            &store,
            &tb,
            &sb,
            &ctx("b"),
            &snapshot_v("4.2.2"),
            &none,
            &ebr,
        );
        assert_eq!(b.reused, vec!["lib"], "{:?}", b.log);
        assert_eq!(b.calls, vec!["app"]);
        assert!(
            b.log.iter().any(|l| l.contains(
                "the build root RPM snapshot:mpfr-4.2.2-1.ph5.x86_64.rpm is a new input"
            )),
            "{:?}",
            b.log
        );
        assert!(
            b.log.iter().any(|l| l.contains(
                "the build root RPM snapshot:mpfr-4.2.1-1.ph5.x86_64.rpm is no longer an input"
            )),
            "{:?}",
            b.log
        );
    }

    #[test]
    fn a_failed_provenance_write_leaves_no_placed_rpm() {
        let t = tmp("provfail");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        let (tb, sb) = root(&t.0, "b", b"seed");
        // the record's temp file cannot be written: a directory is in its way
        fs::create_dir_all(sb.join(format!("{PROVENANCE}.tmp"))).unwrap();
        let mut s = Session::default();
        let tc = vec!["gcc".to_string()];
        let remote = snapshot(SHA_A);
        let c = ctx("b");
        let marks = vec![make_mark(&sb)];
        let env = Env {
            store: &store,
            stage: &sb,
            ctx: &c,
            tc: &tc,
            remote: &remote,
            excluded: &none,
            free_gb: Some(100),
            max_gb: None,
            makes: &marks,
            base_query: tsv_query,
        };
        let mut plan = plans(&tb);
        let mut log = Vec::new();
        let reused = lookup_all(&mut s, &env, &mut plan, &mut |l| log.push(l.to_string()));
        assert!(reused.is_empty(), "{log:?}");
        assert!(
            log.iter()
                .any(|l| l.contains("the provenance record cannot be written")),
            "{log:?}"
        );
        for f in ["lib-1-1.ph5.x86_64.rpm", "lib-devel-1-1.ph5.x86_64.rpm"] {
            assert!(
                !sb.join("RPMS/x86_64").join(f).exists(),
                "{f} was left placed"
            );
        }
        assert!(plan[0].unbuilt);
        assert_eq!(
            spec_entries(&store, "lib").len(),
            1,
            "the entry itself is fine and stays"
        );
    }

    #[test]
    fn the_store_is_bounded_by_the_setting_and_the_free_space() {
        assert_eq!(cap_bytes(None, 1000), DEFAULT_MAX_GB << 30);
        assert_eq!(
            cap_bytes(Some(50), 100),
            (100u64 << 30) / 100 * 15,
            "15 % of 100 GB free is below the 50 GB setting"
        );
        assert_eq!(cap_bytes(Some(2), 100), 2 << 30);
        assert_eq!(cap_bytes(None, 0), 0);
    }

    #[test]
    fn under_the_free_space_floor_nothing_is_filed() {
        let t = tmp("lowfree");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        let mut s = Session::default();
        let tc = vec!["gcc".to_string()];
        let remote = snapshot(SHA_A);
        let c = ctx("a");
        for free in [Some(40), None] {
            let marks = vec![make_mark(&sa)];
            let env = Env {
                store: &store,
                stage: &sa,
                ctx: &c,
                tc: &tc,
                remote: &remote,
                excluded: &none,
                free_gb: free,
                max_gb: None,
                makes: &marks,
                base_query: tsv_query,
            };
            let since = SystemTime::now() - std::time::Duration::from_millis(5);
            std::thread::sleep(std::time::Duration::from_millis(15));
            let mut plan = plans(&ta);
            fake_make(&sa, &mut plan, &mut Vec::new());
            let mut log = Vec::new();
            file_built(&mut s, &env, &plans(&ta), since, &mut |l| {
                log.push(l.to_string())
            });
            let want = if free.is_some() {
                "package store: not filing, 40 GB free"
            } else {
                "package store: not filing, the free space"
            };
            assert!(log.iter().any(|l| l.contains(want)), "{log:?}");
            assert!(
                spec_entries(&store, "lib").is_empty() && spec_entries(&store, "app").is_empty()
            );
        }
    }

    #[test]
    fn a_make_prunes_the_store_as_it_opens_it() {
        let t = tmp("pruneopen");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        assert_eq!(spec_entries(&store, "lib").len(), 1);
        // the entries are copies: their bytes count, with or without the
        // stage, beyond a 1-byte bound; and a leftover temp dir goes too
        let mut log = Vec::new();
        fs::create_dir_all(store.join(".tmp/lib-x-1-2")).unwrap();
        prune_at_open(&store, 1, &mut |l| log.push(l.to_string()));
        assert!(
            spec_entries(&store, "lib").is_empty() && spec_entries(&store, "app").is_empty(),
            "{log:?}"
        );
        assert!(log.iter().any(|l| l.contains("pruned")), "{log:?}");
        assert_eq!(fs::read_dir(store.join(".tmp")).unwrap().count(), 0);
        // and an unbounded store is left alone
        let (tb, sb) = root(&t.0, "b", b"seed");
        run(
            &store,
            &tb,
            &sb,
            &ctx("b"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        fs::remove_dir_all(sb.join("RPMS")).unwrap();
        prune_at_open(&store, cap_bytes(None, 1000), &mut |_| {});
        assert_eq!(spec_entries(&store, "lib").len(), 1);
    }

    /// 600 specs in three layers (each on the one below): the lookups of a
    /// second root reuse every one in a few rounds and a few seconds.
    #[test]
    fn six_hundred_specs_are_looked_up_in_few_rounds_and_seconds() {
        let t = tmp("many");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        const N: usize = 200;
        let layer_plans = |tree: &Path| -> Vec<SpecPlan> {
            let mut v = Vec::new();
            for l in 0..3 {
                for i in 0..N {
                    let spec = format!("l{l}n{i}");
                    let brs = if l == 0 {
                        vec!["gcc".to_string()]
                    } else {
                        vec![format!("l{}n{i}-devel", l - 1)]
                    };
                    v.push(SpecPlan {
                        spec: spec.clone(),
                        version: "1-1.ph5".into(),
                        dir: tree.join(format!("SPECS/{spec}")),
                        stage: Stage::Packages,
                        strict: false,
                        extra: false,
                        sans: false,
                        brs,
                        rpms: vec![
                            (spec.clone(), "x86_64".into()),
                            (format!("{spec}-devel"), "x86_64".into()),
                        ],
                        unbuilt: true,
                        outs: Default::default(),
                    });
                }
            }
            v
        };
        let make_root = |name: &str| -> (PathBuf, PathBuf) {
            let (tree, stage) = root(&t.0, name, b"seed");
            for p in layer_plans(&tree) {
                fs::create_dir_all(&p.dir).unwrap();
                fs::write(
                    p.dir.join(format!("{}.spec", p.spec)),
                    format!("Name: {}\n", p.spec),
                )
                .unwrap();
            }
            (tree, stage)
        };
        // root a builds layer by layer: each layer's LOGS born after the one below entered
        let (ta, sa) = make_root("a");
        let since = SystemTime::now() - std::time::Duration::from_millis(5);
        std::thread::sleep(std::time::Duration::from_millis(15));
        let all = layer_plans(&ta);
        for l in 0..3 {
            for p in all.iter().filter(|p| p.spec.starts_with(&format!("l{l}n"))) {
                fs::create_dir_all(p.logs_dir(&sa)).unwrap();
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            for p in all.iter().filter(|p| p.spec.starts_with(&format!("l{l}n"))) {
                let req = if l == 0 {
                    String::new()
                } else {
                    format!("l{}n{}-devel", l - 1, &p.spec[3..])
                };
                let req: Vec<&str> = if req.is_empty() {
                    vec![]
                } else {
                    vec![req.as_str()]
                };
                for (n, _) in &p.rpms {
                    fs::write(
                        sa.join(format!("RPMS/x86_64/{n}-1-1.ph5.x86_64.rpm")),
                        bytes(&Spec {
                            name: n,
                            version: "1",
                            release: "1.ph5",
                            arch: "x86_64",
                            sourcerpm: &p.srpm(),
                            provides: &[],
                            requires: &req,
                            files: &[],
                            payload: b"a",
                        }),
                    )
                    .unwrap();
                }
                wrote_plan_log(&sa, p);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let tc = vec!["gcc".to_string()];
        let remote = snapshot(SHA_A);
        let ca = ctx("a");
        let marks = vec![make_mark(&sa)];
        let env = Env {
            store: &store,
            stage: &sa,
            ctx: &ca,
            tc: &tc,
            remote: &remote,
            excluded: &none,
            free_gb: Some(100),
            max_gb: None,
            makes: &marks,
            base_query: tsv_query,
        };
        let mut s = Session::default();
        let mut log = Vec::new();
        file_built(&mut s, &env, &all, since, &mut |l| log.push(l.to_string()));
        let stored = log
            .iter()
            .filter(|l| l.contains("package store: stored"))
            .count();
        assert_eq!(
            stored,
            3 * N,
            "{:?}",
            log.iter()
                .filter(|l| !l.contains("stored"))
                .take(5)
                .collect::<Vec<_>>()
        );
        // root b looks them up
        let (tb, sb) = make_root("b");
        let cb = ctx("b");
        let marks = vec![make_mark(&sb)];
        let env = Env {
            store: &store,
            stage: &sb,
            ctx: &cb,
            tc: &tc,
            remote: &remote,
            excluded: &none,
            free_gb: Some(100),
            max_gb: None,
            makes: &marks,
            base_query: tsv_query,
        };
        let mut plan = layer_plans(&tb);
        let mut s = Session::default();
        let mut log = Vec::new();
        let t0 = std::time::Instant::now();
        let reused = lookup_all(&mut s, &env, &mut plan, &mut |l| log.push(l.to_string()));
        let took = t0.elapsed();
        assert_eq!(
            reused.len(),
            3 * N,
            "{:?}",
            log.iter()
                .filter(|l| !l.contains("reused"))
                .take(5)
                .collect::<Vec<_>>()
        );
        let summary = log.iter().find(|l| l.contains(" round(s), ")).unwrap();
        let rounds: usize = summary
            .split(" key(s) in ")
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(rounds <= 4, "{summary}");
        assert!(
            took < std::time::Duration::from_secs(10),
            "{summary} ({took:?})"
        );
        eprintln!("{summary} ({took:?})");
        // a budget of nothing: the lookups stop, said so, and the make builds the rest
        let (tc2, sc) = make_root("c");
        let cc = ctx("c");
        let marks = vec![make_mark(&sc)];
        let env = Env {
            store: &store,
            stage: &sc,
            ctx: &cc,
            tc: &tc,
            remote: &remote,
            excluded: &none,
            free_gb: Some(100),
            max_gb: None,
            makes: &marks,
            base_query: tsv_query,
        };
        let mut plan = layer_plans(&tc2);
        let mut log = Vec::new();
        let reused = lookup_within(
            &mut s,
            &env,
            &mut plan,
            &mut |l| log.push(l.to_string()),
            std::time::Duration::ZERO,
        );
        assert!(reused.is_empty());
        assert!(
            log.iter().any(|l| l.contains("lookups stopped after")),
            "{log:?}"
        );
    }

    /// Obstruct the stage-side temp file of `rel`: its copy fails (EISDIR),
    /// as a full disk or an I/O error would.
    fn obstruct(stage: &Path, file: &str) -> PathBuf {
        let p = stage.join(format!("RPMS/x86_64/.{file}.shk-tmp"));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn lookup_b(
        store: &Path,
        tree: &Path,
        stage: &Path,
    ) -> (Vec<String>, Vec<String>, Vec<SpecPlan>) {
        let mut s = Session::default();
        let tc = vec!["gcc".to_string()];
        let remote = snapshot(SHA_A);
        let c = ctx("b");
        let none = BTreeMap::new();
        let marks = vec![make_mark(&stage)];
        let env = Env {
            store,
            stage,
            ctx: &c,
            tc: &tc,
            remote: &remote,
            excluded: &none,
            free_gb: Some(100),
            max_gb: None,
            makes: &marks,
            base_query: tsv_query,
        };
        let mut plan = plans(tree);
        let mut log = Vec::new();
        let reused = lookup_all(&mut s, &env, &mut plan, &mut |l| log.push(l.to_string()));
        (reused, log, plan)
    }

    #[test]
    fn a_stage_side_failure_keeps_the_entry_and_a_later_lookup_hits() {
        let t = tmp("dstfail");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        let (tb, sb) = root(&t.0, "b", b"seed");
        let o = obstruct(&sb, "lib-devel-1-1.ph5.x86_64.rpm");
        let (reused, log, _) = lookup_b(&store, &tb, &sb);
        assert!(reused.is_empty(), "{log:?}");
        assert!(
            log.iter()
                .any(|l| l.contains("lib-1-1.ph5 not reused") && l.contains("placing it failed")),
            "{log:?}"
        );
        assert!(!log.iter().any(|l| l.contains("REFUSED")), "{log:?}");
        assert!(
            !sb.join("RPMS/x86_64/lib-1-1.ph5.x86_64.rpm").exists(),
            "what it created is taken out"
        );
        assert_eq!(
            spec_entries(&store, "lib").len(),
            1,
            "a good entry survives a stage-side failure"
        );
        fs::remove_dir(&o).unwrap();
        let (reused, log, _) = lookup_b(&store, &tb, &sb);
        assert_eq!(reused, vec!["lib", "app"], "{log:?}");
    }

    #[test]
    fn a_failed_restore_keeps_a_file_that_was_already_there() {
        let t = tmp("keepthere");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        let (tb, sb) = root(&t.0, "b", b"seed");
        // b already holds lib's main RPM, with the stored bytes
        let entry = spec_entries(&store, "lib")[0].clone();
        let foo = sb.join("RPMS/x86_64/lib-1-1.ph5.x86_64.rpm");
        fs::copy(entry.join("rpms/x86_64/lib-1-1.ph5.x86_64.rpm"), &foo).unwrap();
        obstruct(&sb, "lib-devel-1-1.ph5.x86_64.rpm");
        let (reused, log, _) = lookup_b(&store, &tb, &sb);
        assert!(reused.is_empty(), "{log:?}");
        assert!(foo.is_file(), "the file that was there stays: {log:?}");
        assert!(!sb.join("RPMS/x86_64/lib-devel-1-1.ph5.x86_64.rpm").exists());
    }

    #[test]
    fn an_entry_whose_headers_cannot_be_read_leaves_the_stage_untouched() {
        let t = tmp("peekbad");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        // the stored RPM is no RPM, but its manifest line matches it
        let entry = spec_entries(&store, "lib")[0].clone();
        let f = entry.join("rpms/x86_64/lib-1-1.ph5.x86_64.rpm");
        fs::remove_file(&f).unwrap();
        fs::write(&f, b"junk").unwrap();
        let man = fs::read_to_string(entry.join("manifest.tsv")).unwrap();
        let man: String = man
            .lines()
            .map(|l| {
                if l.starts_with("x86_64/lib-1-1") {
                    format!(
                        "x86_64/lib-1-1.ph5.x86_64.rpm\t{}\n",
                        sha256::bytes(b"junk")
                    )
                } else {
                    format!("{l}\n")
                }
            })
            .collect();
        fs::write(entry.join("manifest.tsv"), man).unwrap();
        let (tb, sb) = root(&t.0, "b", b"seed");
        let before: Vec<PathBuf> = crate::build::find_files_rec(&sb, "", "");
        let (reused, log, _) = lookup_b(&store, &tb, &sb);
        assert!(reused.is_empty(), "{log:?}");
        assert!(
            log.iter()
                .any(|l| l.contains("the stored RPM headers cannot be read")),
            "{log:?}"
        );
        assert_eq!(
            crate::build::find_files_rec(&sb, "", ""),
            before,
            "the stage is unchanged"
        );
    }

    #[test]
    fn unknown_free_space_at_open_deletes_nothing() {
        let t = tmp("unknownfree");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        fs::remove_dir_all(sa.join("RPMS")).unwrap(); // the entries now hold bytes of their own
        let mut log = Vec::new();
        prune_on_open(&store, None, None, &mut |l| log.push(l.to_string()));
        assert_eq!(spec_entries(&store, "lib").len(), 1, "{log:?}");
        assert_eq!(spec_entries(&store, "app").len(), 1);
        assert!(
            log.iter().any(|l| l.contains("not pruned, the free space")),
            "{log:?}"
        );
        // known and tiny: it prunes
        prune_on_open(&store, Some(0), None, &mut |_| {});
        assert!(spec_entries(&store, "lib").is_empty());
    }

    #[test]
    fn old_primary_metadata_is_pruned_and_the_current_stays() {
        let t = tmp("remote");
        let cache = t.0.join("store/.remote");
        fs::create_dir_all(&cache).unwrap();
        let base = SystemTime::now() - std::time::Duration::from_secs(1000);
        let mut paths = Vec::new();
        for i in 0..6 {
            let p = cache.join(format!("primary-{i:064}.xml.gz"));
            fs::write(&p, vec![0u8; 1000]).unwrap();
            fs::File::options()
                .append(true)
                .open(&p)
                .unwrap()
                .set_modified(base + std::time::Duration::from_secs(i * 10))
                .unwrap();
            paths.push(p);
        }
        let other = cache.join("keep-me.txt");
        fs::write(&other, "x").unwrap();
        // the current one is the oldest
        let cur = format!(
            "https://r.example/a\t{}\n",
            paths[0].file_name().unwrap().to_str().unwrap()
        );
        fs::write(cache.join("current.tsv"), &cur).unwrap();
        prune_remote(&cache);
        let left: Vec<bool> = paths.iter().map(|p| p.exists()).collect();
        assert_eq!(
            left,
            vec![true, false, false, false, true, true],
            "the current one and the 2 newest others"
        );
        assert!(other.exists());
        // and the cache counts against the store's bound: an entry that
        // fits alone goes once the cache is counted
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        fs::remove_dir_all(sa.join("RPMS")).unwrap();
        let own: u64 = ["lib", "app"]
            .iter()
            .flat_map(|s| spec_entries(&store, s))
            .map(|d| own_bytes(&d))
            .sum();
        assert!(own > 0);
        let cache_bytes = 3 * 1000 + 1 + cur.len() as u64;
        let mut log = Vec::new();
        prune_at_open(&store, own + cache_bytes, &mut |l| log.push(l.to_string()));
        assert_eq!(
            spec_entries(&store, "lib").len() + spec_entries(&store, "app").len(),
            2,
            "fits with the cache: {log:?}"
        );
        prune_at_open(&store, own + cache_bytes - 2, &mut |l| {
            log.push(l.to_string())
        });
        assert!(
            spec_entries(&store, "lib").len() + spec_entries(&store, "app").len() < 2,
            "the cache's bytes count: {log:?}"
        );
    }

    #[test]
    fn a_failed_macro_read_keeps_every_variant_macro() {
        let t = tmp("cpio");
        let f = t.0.join("macros");
        fs::write(&f, "%foo %{photon_subrelease}\n").unwrap();
        // both steps succeed: what the text mentions
        assert_eq!(
            macro_text(&f, &["cat"], &["cat"]).as_deref(),
            Some("%foo %{photon_subrelease}\n")
        );
        // the extraction fails (or the unpacking does): nothing is known
        assert_eq!(macro_text(&f, &["cat"], &["false"]), None);
        assert_eq!(macro_text(&f, &["false"], &["cat"]), None);
        // and a real RPM whose payload cpio cannot read reads as every macro
        let (_, stage) = root(&t.0, "a", b"seed");
        let mut s = Session::default();
        let rpm = stage.join("RPMS/x86_64/gcc-12-1.ph5.x86_64.rpm");
        let h = s.sha(&rpm).unwrap();
        let all: BTreeSet<String> = VARIANT_MACROS.iter().map(|m| m.to_string()).collect();
        assert_eq!(s.macros_read_by(&rpm, &h), all);
    }

    #[test]
    fn the_variant_macros_are_the_builders_values_and_an_unreported_one_is_not_shared() {
        let t = tmp("variant");
        let (tree, stage) = root(&t.0, "a", b"seed");
        // lib's spec reads the build number
        let spec = tree.join("SPECS/lib/lib.spec");
        let text = fs::read_to_string(&spec).unwrap();
        fs::write(
            &spec,
            format!("{text}Provides: lib-build = %{{photon_build_number}}\n"),
        )
        .unwrap();
        let mut s = Session::default();
        let local = stage_cands(&mut s, &stage).unwrap();
        let remote = snapshot(SHA_A);
        let tc = vec!["gcc".to_string()];
        let lib = plans(&tree).remove(0);
        let mut key = |c: &KeyCtx| {
            compute(
                &mut s,
                &lib,
                &View {
                    stage: &stage,
                    local: &local,
                    remote: &remote,
                    tc: &tc,
                    ctx: c,
                },
            )
            .map(|c| c.inputs)
        };
        let a = key(&ctx("a")).unwrap();
        let mut other = ctx("a");
        other
            .variant
            .insert("photon_build_number".into(), "0f0f0f0".into());
        let b = key(&other).unwrap();
        assert_ne!(a.key, b.key, "the builder's value is keyed");
        assert!(explain(&a.text, &b.text)
            .contains(&"the rpmbuild macro photon_build_number changed".to_string()));
        let mut unreported = ctx("a");
        unreported.variant.remove("photon_build_number");
        let e = key(&unreported).unwrap_err();
        assert!(
            e.contains("%{photon_build_number}, whose value the package builder does not report"),
            "{e}"
        );
    }

    /// A LOGS directory left from an earlier attempt, deps restaged after
    /// it, and a fresh attempt that builds: the attempt's start is the build
    /// start, and the package is filed.
    #[test]
    fn a_stale_logs_dir_with_a_fresh_attempt_still_files() {
        let t = tmp("attempt");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        let all = plans(&ta);
        // an earlier attempt's LOGS dirs
        for p in &all {
            fs::create_dir_all(p.logs_dir(&sa)).unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        // the deps are restaged after them
        rpm(
            &sa,
            "gcc",
            "12-1.ph5",
            "gcc-12-1.ph5.src.rpm",
            &["libc.so.6"],
            b"seed",
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        let attempt = SystemTime::now();
        // the stage as the attempt's make began
        let marks = vec![make_mark(&sa)];
        std::thread::sleep(std::time::Duration::from_millis(20));
        // this attempt builds lib, then app (their LOGS dirs stay the old ones)
        for p in &all {
            for (n, _) in &p.rpms {
                let req: Vec<&str> = if p.spec == "app" {
                    vec!["lib-devel"]
                } else {
                    vec![]
                };
                fs::write(
                    sa.join(format!("RPMS/x86_64/{n}-1-1.ph5.x86_64.rpm")),
                    bytes(&Spec {
                        name: n,
                        version: "1",
                        release: "1.ph5",
                        arch: "x86_64",
                        sourcerpm: &p.srpm(),
                        provides: &[],
                        requires: &req,
                        files: &[],
                        payload: b"x",
                    }),
                )
                .unwrap();
            }
            wrote_plan_log(&sa, p);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let tc = vec!["gcc".to_string()];
        let remote = snapshot(SHA_A);
        let c = ctx("a");
        let env = Env {
            store: &store,
            stage: &sa,
            ctx: &c,
            tc: &tc,
            remote: &remote,
            excluded: &none,
            free_gb: Some(100),
            max_gb: None,
            makes: &marks,
            base_query: tsv_query,
        };
        let mut s = Session::default();
        let mut log = Vec::new();
        file_built(&mut s, &env, &plans(&ta), attempt, &mut |l| {
            log.push(l.to_string())
        });
        assert_eq!(spec_entries(&store, "lib").len(), 1, "{log:?}");
        // app's member lib-devel changed during the make, and the builder's
        // log shows lib done before app started, one package at a time
        assert_eq!(spec_entries(&store, "app").len(), 1, "{log:?}");
    }

    /// The base sandbox's packages (shadow among them) are in every closure:
    /// a shadow bump changes the key of a spec that never names it.
    #[test]
    fn a_base_sandbox_package_bump_changes_the_key_of_an_unrelated_spec() {
        let t = tmp("base");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let base = ["gcc", "shadow"];
        let (ta, sa) = root(&t.0, "a", b"seed");
        rpm(
            &sa,
            "shadow",
            "4.16-1.ph5",
            "shadow-4.16-1.ph5.src.rpm",
            &[],
            b"seed",
        );
        run_tc(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
            &base,
        );
        let (tb, sb) = root(&t.0, "b", b"seed");
        rpm(
            &sb,
            "shadow",
            "4.16-2.ph5",
            "shadow-4.16-2.ph5.src.rpm",
            &[],
            b"seed",
        );
        let b = run_tc(
            &store,
            &tb,
            &sb,
            &ctx("b"),
            &snapshot(SHA_A),
            &none,
            &no_change,
            &base,
        );
        assert!(b.reused.is_empty(), "{:?}", b.log);
        assert!(
            b.log.iter().any(|l| l
                .contains("the build root RPM local:shadow-4.16-2.ph5.x86_64.rpm is a new input")),
            "{:?}",
            b.log
        );
        // the same shadow again: shared
        let (tc, sc) = root(&t.0, "c", b"seed");
        rpm(
            &sc,
            "shadow",
            "4.16-2.ph5",
            "shadow-4.16-2.ph5.src.rpm",
            &[],
            b"seed",
        );
        let c = run_tc(
            &store,
            &tc,
            &sc,
            &ctx("c"),
            &snapshot(SHA_A),
            &none,
            &no_change,
            &base,
        );
        assert_eq!(c.reused, vec!["lib", "app"], "{:?}", c.log);
    }

    #[test]
    fn kernel_and_canister_packages_never_come_from_the_store() {
        let t = tmp("kernel");
        let store = t.0.join("store");
        let ex = BTreeMap::from([(
            "lib".to_string(),
            "a kernel package (the kernel store keeps its classes apart)".to_string(),
        )]);
        let (ta, sa) = root(&t.0, "a", b"seed");
        let a = run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &ex,
            &no_change,
        );
        assert!(
            a.log
                .iter()
                .any(|l| l.contains("lib not stored: a kernel package")),
            "{:?}",
            a.log
        );
        assert!(spec_entries(&store, "lib").is_empty());
        // even an entry put there by hand is not taken
        let (tb, sb) = root(&t.0, "b", b"seed");
        let b = run(
            &store,
            &tb,
            &sb,
            &ctx("b"),
            &snapshot(SHA_A),
            &ex,
            &no_change,
        );
        assert!(
            b.log.iter().any(|l| l.contains("lib is never shared")),
            "{:?}",
            b.log
        );
        assert!(b.calls.contains(&"lib".to_string()));
    }

    #[test]
    fn an_interrupted_store_write_leaves_no_usable_entry() {
        let t = tmp("interrupt");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        // a write that stopped before its rename: a full temp dir, no entry
        let e = spec_entries(&store, "lib").remove(0);
        let tmpdir = store.join(".tmp").join("lib-half");
        fs::create_dir_all(store.join(".tmp")).unwrap();
        fs::rename(&e, &tmpdir).unwrap();
        // and an entry dir whose manifest never got written
        let half = store.join("lib").join(e.file_name().unwrap());
        fs::create_dir_all(half.join("rpms")).unwrap();
        fs::copy(tmpdir.join("inputs.tsv"), half.join("inputs.tsv")).unwrap();
        let (tb, sb) = root(&t.0, "b", b"seed");
        let b = run(
            &store,
            &tb,
            &sb,
            &ctx("b"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        assert!(b.calls.contains(&"lib".to_string()), "{:?}", b.log);
        assert!(!b.reused.contains(&"lib".to_string()));
        assert!(
            !store.join(".tmp/lib-half").exists(),
            "the next store cleans what an interrupted one left"
        );
    }

    /// Opt-in, read-only: SHARUKHAN_LIVE_BUILD_ROOT names build roots
    /// (comma-separated, e.g. /root/photon-mc/gate/build-root,
    /// /root/photon-mc/gate/work/sr93-root). For each spec in
    /// SHARUKHAN_LIVE_SPECS (default llvm,glibc,docker) the key is computed
    /// over each root's real stage and published snapshot, as if it were built
    /// there now, and the differences to the first root are printed.
    #[test]
    fn live_keys_across_roots() {
        let Ok(roots) = std::env::var("SHARUKHAN_LIVE_BUILD_ROOT") else {
            return;
        };
        let specs =
            std::env::var("SHARUKHAN_LIVE_SPECS").unwrap_or_else(|_| "llvm,glibc,docker".into());
        let t = tmp("live");
        let mut first: BTreeMap<String, String> = BTreeMap::new();
        for r in roots.split(',') {
            let r = PathBuf::from(r);
            let inputs = crate::specdata::Inputs::from_trees(
                &r.join("common"),
                r.join("5.0/build-config.json"),
            );
            let stage = r.join("5.0/stage");
            let cfg: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(r.join("5.0/build-config.json")).unwrap())
                    .unwrap();
            let sub = cfg["photon-build-param"]["photon-subrelease"]
                .as_str()
                .unwrap()
                .to_string();
            let t0 = std::time::Instant::now();
            let names: Vec<String> = specs.split(',').map(String::from).collect();
            let out = crate::specdata::build_plan(
                &inputs,
                &r.join("5.0/SPECS"),
                &stage.join("RPMS"),
                &names,
                false,
                &t.0.join("log"),
            )
            .unwrap();
            let (plan, mut tc) = (out.plans, out.tc);
            tc.extend(out.base.iter().cloned());
            if let Ok(o) = std::env::var("SHARUKHAN_LIVE_OUTS") {
                // these specs as if nothing were built: their declared outputs
                let empty = t.0.join("empty-RPMS");
                fs::create_dir_all(&empty).unwrap();
                let targets: Vec<String> = o.split(',').map(String::from).collect();
                let pl = crate::specdata::build_plan(
                    &inputs,
                    &r.join("5.0/SPECS"),
                    &empty,
                    &targets,
                    false,
                    &t.0.join("log-outs"),
                )
                .unwrap();
                for p in pl.plans.iter().filter(|p| targets.contains(&p.spec)) {
                    eprintln!("LIVE   outs {}-{}: {:?}", p.spec, p.version, p.outs);
                }
            }
            if std::env::var("SHARUKHAN_LIVE_IMAGE").is_ok() {
                // the full ISO's image make, as the make loop plans it
                let t1 = std::time::Instant::now();
                let img = crate::specdata::build_plan(
                    &inputs,
                    &r.join("5.0/SPECS"),
                    &stage.join("RPMS"),
                    &["@image".to_string(), "@all".to_string()],
                    true,
                    &t.0.join("log-image"),
                )
                .unwrap();
                eprintln!(
                    "LIVE image make plan: {} spec version(s), {} unbuilt, in {:?}",
                    img.plans.len(),
                    img.plans.iter().filter(|p| p.unbuilt).count(),
                    t1.elapsed()
                );
                for p in img.plans.iter().filter(|p| p.unbuilt) {
                    eprintln!(
                        "LIVE   unbuilt {}-{}: provides {:?} obsoletes {:?} supplements {:?} unknown {}",
                        p.spec, p.version, p.outs.provides, p.outs.obsoletes, p.outs.supplements, p.outs.unknown
                    );
                }
            }
            let mut s = Session::default();
            let local = stage_cands(&mut s, &stage).unwrap();
            let remote = fetch_remote(
                &t.0.join("remote"),
                "https://packages.broadcom.com/photon/5.0/photon_5.0_x86_64",
                &format!("https://packages.broadcom.com/photon/5.0/photon_snapshots_5.0_x86_64/{sub}/snapshot-{sub}-latest.x86_64.list"),
            );
            let mut c = ctx("live");
            c.variant = VARIANT_MACROS
                .iter()
                .filter_map(|m| out.macros.get(*m).map(|v| (m.to_string(), v.clone())))
                .collect();
            c.macros = out.macros;
            let (fs_, fd, fl) = out
                .flags
                .clone()
                .expect("the plan driver reports the source/debuginfo switches");
            (c.srpm, c.debuginfo, c.debuginfo_list) = (fs_, fd, fl);
            eprintln!(
                "LIVE macros: {:?}; off: {:?}; srpm {} debuginfo {} list {:?}; toolchain: {} name(s); base sandbox: {:?}",
                c.macros,
                out.off,
                c.srpm,
                c.debuginfo,
                c.debuginfo_list,
                tc.len(),
                out.base
            );
            let view = View {
                stage: &stage,
                local: &local,
                remote: &remote,
                tc: &tc,
                ctx: &c,
            };
            eprintln!(
                "LIVE {} (subrelease {sub}): {} stage RPMs, {} published candidates, read in {:?}",
                r.display(),
                local.len(),
                remote.packages.as_ref().map(|v| v.len()).unwrap_or(0),
                t0.elapsed()
            );
            for n in &names {
                let Some(p) = plan.iter().rev().find(|p| &p.spec == n) else {
                    continue;
                };
                let t1 = std::time::Instant::now();
                match compute(&mut s, p, &view) {
                    Ok(k) => {
                        let ins = k
                            .inputs
                            .text
                            .lines()
                            .filter(|l| l.starts_with("in:"))
                            .count();
                        eprintln!(
                            "LIVE   {}-{} [{:?}] key {} over {ins} inputs in {:?}; {}",
                            p.spec,
                            p.version,
                            p.stage,
                            short(&k.inputs.key),
                            t1.elapsed(),
                            k.inputs
                                .text
                                .lines()
                                .find(|l| l.starts_with("outputs"))
                                .unwrap_or("no outputs line")
                        );
                        match first.get(n) {
                            None => {
                                first.insert(n.clone(), k.inputs.text.clone());
                            }
                            Some(f) => {
                                let why = explain(f, &k.inputs.text);
                                eprintln!(
                                    "LIVE     vs the first root: {} difference(s)",
                                    why.len()
                                );
                                for w in why.iter().take(12) {
                                    eprintln!("LIVE       - {w}");
                                }
                            }
                        }
                    }
                    Err(e) => eprintln!("LIVE   {}: no key: {e}", p.spec),
                }
            }
        }
    }

    #[test]
    fn repomd_names_the_primary_metadata() {
        let x = "<repomd><data type=\"other\"><checksum type=\"sha256\">0</checksum></data><data type=\"primary\">\n<checksum type=\"sha256\">abc</checksum>\n<location href=\"repodata/abc-primary.xml.gz\"/></data></repomd>";
        assert_eq!(
            repomd_primary(x),
            Some(("repodata/abc-primary.xml.gz".into(), "abc".into()))
        );
        assert_eq!(repomd_primary(&x.replace("sha256", "sha1")), None);
    }

    #[test]
    fn the_opt_out_turns_it_off() {
        assert!(enabled(None));
        assert!(enabled(Some("on")));
        for v in ["off", "OFF", "0", "no", "false"] {
            assert!(!enabled(Some(v)), "{v}");
        }
    }

    #[test]
    fn a_repository_without_sha256_checksums_is_not_identified() {
        let xml = "<package type=\"rpm\"><name>gmp</name><arch>x86_64</arch><version ver=\"1\" rel=\"1\"/><checksum type=\"sha1\">abc</checksum></package>";
        assert!(parse_primary(xml, Repo::Snapshot, None)
            .unwrap_err()
            .contains("no sha256"));
        let t = tmp("nosha");
        let (tree, stage) = root(&t.0, "a", b"seed");
        let mut s = Session::default();
        let local = stage_cands(&mut s, &stage).unwrap();
        let remote = Remote {
            snapshot: parse_primary(xml, Repo::Snapshot, None),
            packages: Err("x".into()),
            stamp: None,
            consume: None,
        };
        let c = ctx("a");
        let tc: Vec<String> = vec![];
        let view = View {
            stage: &stage,
            local: &local,
            remote: &remote,
            tc: &tc,
            ctx: &c,
        };
        let e = compute(&mut s, &plans(&tree)[0], &view).err().unwrap();
        assert!(
            e.contains("published snapshot repository, which cannot be identified"),
            "{e}"
        );
        // a packages-stage spec reads only the stage: it is keyed
        assert!(compute(&mut s, &plans(&tree)[1], &view).is_ok());
    }

    #[test]
    fn a_snapshot_pin_leaves_out_other_versions_and_the_closure_follows_requires() {
        let xml = "<package type=\"rpm\"><name>a</name><arch>x86_64</arch><version ver=\"1\" rel=\"1\"/><checksum type=\"sha256\" pkgid=\"YES\">aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa</checksum>\
<format><rpm:requires><rpm:entry name=\"/bin/sh\"/><rpm:entry name=\"rpmlib(X)\"/></rpm:requires></format></package>\
<package type=\"rpm\"><name>a</name><arch>x86_64</arch><version ver=\"2\" rel=\"1\"/><checksum type=\"sha256\" pkgid=\"YES\">bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb</checksum></package>\
<package type=\"rpm\"><name>bash</name><arch>x86_64</arch><version ver=\"5\" rel=\"1\"/><checksum type=\"sha256\" pkgid=\"YES\">cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc</checksum><format><file>/bin/sh</file></format></package>\
<package type=\"rpm\"><name>new-a</name><arch>noarch</arch><version ver=\"1\" rel=\"1\"/><checksum type=\"sha256\" pkgid=\"YES\">dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd</checksum><format><rpm:obsoletes><rpm:entry name=\"a\"/></rpm:obsoletes></format></package>";
        let snap = parse_snapshot("# x\na=1-1\n");
        let c = parse_primary(xml, Repo::Snapshot, Some(&snap)).unwrap();
        assert_eq!(c.len(), 3, "a-2 is pinned out");
        let pool = Pool::new(c.into_iter().map(Rc::new).collect());
        let cl = closure(&pool, &["a".to_string()]);
        assert_eq!(
            cl.names,
            BTreeSet::from(["a".to_string(), "bash".to_string(), "new-a".to_string()])
        );
        assert!(cl.unresolved.is_empty(), "{:?}", cl.unresolved);
    }
    // ---- fifth review ----

    /// A restored RPM keeps the stored file's mtime and is listed as placed:
    /// neither makes it look like build output.
    #[test]
    fn a_restored_rpm_keeps_the_stored_mtime_and_is_listed_as_placed() {
        let t = tmp("mtime");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        let (tb, sb) = root(&t.0, "b", b"seed");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let before = SystemTime::now();
        let (reused, log, _) = lookup_b(&store, &tb, &sb);
        assert_eq!(reused, vec!["lib", "app"], "{log:?}");
        let placed = placed_rels(&sb);
        assert_eq!(placed.len(), 4, "{placed:?}");
        for rel in &placed {
            let f = sb.join("RPMS").join(rel);
            let m = fs::metadata(&f).unwrap().modified().unwrap();
            assert!(m < before, "{rel} got a fresh mtime");
        }
        // the ledger's placement time is the restore's
        let prov = read_provenance(&sb);
        assert!(prov
            .values()
            .filter(|v| v.3.is_some())
            .all(|v| v.3.unwrap() >= before));
    }

    /// A stamp for a file:// repository with a primary named by `sha`.
    fn file_repo(dir: &Path, sha: &str) -> (String, String) {
        fs::create_dir_all(dir.join("repodata")).unwrap();
        fs::write(
            dir.join("repodata/repomd.xml"),
            format!("<repomd><data type=\"primary\"><checksum type=\"sha256\">{sha}</checksum><location href=\"repodata/p.xml.gz\"/></data></repomd>"),
        )
        .unwrap();
        fs::write(dir.join("snapshot.list"), "mpfr=4.2.1-1.ph5\n").unwrap();
        (
            format!("file://{}", dir.display()),
            format!("file://{}", dir.join("snapshot.list").display()),
        )
    }

    /// The published metadata changes between a make's lookup and its
    /// filing: nothing of it is filed; unchanged, it is.
    #[test]
    fn metadata_changed_between_lookup_and_filing_files_nothing() {
        for changed in [true, false] {
            let t = tmp(if changed { "md-changed" } else { "md-same" });
            let store = t.0.join("store");
            let none = BTreeMap::new();
            let (ta, sa) = root(&t.0, "a", b"seed");
            let (base, snap) = file_repo(&t.0.join("repo"), SHA_A);
            let cache = store.join(".remote");
            let at_start = remote_stamp(&cache, &base, &snap);
            assert!(at_start.is_ok(), "{at_start:?}");
            let mut s = Session::default();
            let tc = vec!["gcc".to_string()];
            let c = ctx("a");
            let remote = snapshot(SHA_A);
            let marks = vec![make_mark(&sa)];
            let env = Env {
                store: &store,
                stage: &sa,
                ctx: &c,
                tc: &tc,
                remote: &remote,
                excluded: &none,
                free_gb: Some(100),
                max_gb: None,
                makes: &marks,
                base_query: tsv_query,
            };
            let mut plan = plans(&ta);
            let mut log = Vec::new();
            lookup_all(&mut s, &env, &mut plan, &mut |l| log.push(l.to_string()));
            let since = SystemTime::now() - std::time::Duration::from_millis(5);
            std::thread::sleep(std::time::Duration::from_millis(15));
            let mut calls = Vec::new();
            fake_make(&sa, &mut plan, &mut calls);
            if changed {
                file_repo(&t.0.join("repo"), SHA_B);
            }
            let now = remote_stamp(&cache, &base, &snap);
            file_checked(
                &mut s,
                &env,
                &plans(&ta),
                since,
                Some(&at_start),
                &now,
                &mut |l| log.push(l.to_string()),
            );
            let n = spec_entries(&store, "lib").len() + spec_entries(&store, "app").len();
            if changed {
                assert_eq!(n, 0, "{log:?}");
                assert!(
                    log.iter()
                        .any(|l| l.contains("not filing") && l.contains("changed during the make")),
                    "{log:?}"
                );
            } else {
                assert_eq!(n, 2, "{log:?}");
            }
        }
        // unknown at either end is a no
        assert!(filing_allowed(None, &Ok("a".into())).is_err());
        assert!(filing_allowed(Some(&Err("x".into())), &Ok("a".into())).is_err());
        assert!(filing_allowed(Some(&Ok("a".into())), &Err("x".into())).is_err());
    }

    /// An unbuilt spec whose declared Provides names a requirement another
    /// spec's closure already resolves makes that spec wait: its build could
    /// put a second provider into the sandbox.
    #[test]
    fn an_unbuilt_spec_providing_a_resolved_virtual_blocks_the_lookup() {
        let t = tmp("virt");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        for kind in ["provides", "obsoletes", "unknown", "none"] {
            let (tb, sb) = root(&t.0, &format!("b-{kind}"), b"seed");
            let tc = vec!["gcc".to_string()];
            let remote = snapshot(SHA_A);
            let c = ctx("b");
            let marks = vec![make_mark(&sb)];
            let env = Env {
                store: &store,
                stage: &sb,
                ctx: &c,
                tc: &tc,
                remote: &remote,
                excluded: &none,
                free_gb: Some(100),
                max_gb: None,
                makes: &marks,
                base_query: tsv_query,
            };
            let mut plan = plans(&tb);
            let mut virt = plan[0].clone();
            virt.spec = "virt".into();
            virt.dir = tb.join("5.0/SPECS/virt");
            virt.rpms = vec![("virt".into(), "x86_64".into())];
            match kind {
                // mpfr: resolved in lib's closure by the snapshot
                "provides" => virt.outs.provides = vec!["mpfr".into()],
                // gcc: a member of lib's closure
                "obsoletes" => virt.outs.obsoletes = vec!["gcc".into()],
                "unknown" => virt.outs.unknown = true,
                _ => {}
            }
            plan.push(virt);
            let mut s = Session::default();
            let mut log = Vec::new();
            let reused = lookup_all(&mut s, &env, &mut plan, &mut |l| log.push(l.to_string()));
            if kind == "none" {
                assert!(reused.contains(&"lib".to_string()), "{kind}: {log:?}");
            } else {
                assert!(!reused.contains(&"lib".to_string()), "{kind}: {log:?}");
                assert!(
                    log.iter().any(|l| l.contains("lib (waits for virt)")),
                    "{kind}: {log:?}"
                );
            }
        }
    }

    /// A file:// repository with a real gzip primary; returns its baseurl,
    /// snapshot URL and the primary's sha256.
    fn gz_repo(dir: &Path, tag: &str) -> (String, String) {
        fs::create_dir_all(dir.join("repodata")).unwrap();
        let xml = format!(
            "<metadata><package type=\"rpm\"><name>p{tag}</name><arch>x86_64</arch><version epoch=\"0\" ver=\"1\" rel=\"1.ph5\"/>\
<checksum type=\"sha256\" pkgid=\"YES\">{SHA_A}</checksum><location href=\"x86_64/p{tag}-1-1.ph5.x86_64.rpm\"/>\
<format><rpm:provides><rpm:entry name=\"p{tag}\"/></rpm:provides></format></package></metadata>"
        );
        fs::write(dir.join("p.xml"), xml).unwrap();
        let st = std::process::Command::new("gzip")
            .args(["-kf9n"])
            .arg(dir.join("p.xml"))
            .status()
            .unwrap();
        assert!(st.success());
        fs::rename(dir.join("p.xml.gz"), dir.join("repodata/p.xml.gz")).unwrap();
        let sha = sha256::file(&dir.join("repodata/p.xml.gz")).unwrap();
        fs::write(
            dir.join("repodata/repomd.xml"),
            format!("<repomd><data type=\"primary\"><checksum type=\"sha256\">{sha}</checksum><location href=\"repodata/p.xml.gz\"/></data></repomd>"),
        )
        .unwrap();
        fs::write(dir.join("snapshot.list"), "\n").unwrap();
        (
            format!("file://{}", dir.display()),
            format!("file://{}", dir.join("snapshot.list").display()),
        )
    }

    fn primaries(cache: &Path) -> BTreeSet<String> {
        fs::read_dir(cache)
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .filter(|n| n.starts_with("primary-"))
            .collect()
    }

    /// Two repositories used in turn keep each other's current primary
    /// however many other primaries are newer; concurrent fetches and
    /// prunes serialize on the cache lock.
    #[test]
    fn two_repositories_in_turn_keep_each_others_current_primary() {
        let t = tmp("two-repos");
        let cache = t.0.join("store/.remote");
        let (ua, sa) = gz_repo(&t.0.join("ra"), "a");
        let (ub, sb) = gz_repo(&t.0.join("rb"), "b");
        let a = fetch_remote(&cache, &ua, &sa);
        assert!(
            a.packages.as_ref().is_ok_and(|v| v.len() == 1),
            "{:?}",
            a.packages.as_ref().err()
        );
        let b = fetch_remote(&cache, &ub, &sb);
        assert!(b.packages.is_ok());
        let current: BTreeSet<String> = current_primaries(&cache).into_values().collect();
        assert_eq!(current.len(), 2, "{current:?}");
        // newer primaries of other (gone) repositories
        std::thread::sleep(std::time::Duration::from_millis(20));
        for i in 0..4 {
            fs::write(cache.join(format!("primary-{i:064}.xml.gz")), "x").unwrap();
        }
        for (u, s) in [(&ua, &sa), (&ub, &sb), (&ua, &sa)] {
            let r = fetch_remote(&cache, u, s);
            assert!(r.packages.is_ok());
            let have = primaries(&cache);
            assert!(current.is_subset(&have), "{have:?}");
            assert_eq!(have.len(), current.len() + KEEP_REMOTE, "{have:?}");
        }
        // a prune waits for a holder of the lock (a fetch reading its file)
        fs::write(cache.join(format!("primary-{:064}.xml.gz", 9)), "x").unwrap();
        let held = lock(&cache, false).unwrap();
        let c2 = cache.clone();
        let h = std::thread::spawn(move || prune_remote(&c2));
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(
            primaries(&cache).len(),
            current.len() + KEEP_REMOTE + 1,
            "pruned under a held lock"
        );
        drop(held);
        h.join().unwrap();
        assert_eq!(primaries(&cache).len(), current.len() + KEEP_REMOTE);
        // concurrent fetches of both repositories all read whole files
        let hs: Vec<_> = (0..6)
            .map(|i| {
                let (c, u, s) = if i % 2 == 0 {
                    (cache.clone(), ua.clone(), sa.clone())
                } else {
                    (cache.clone(), ub.clone(), sb.clone())
                };
                std::thread::spawn(move || {
                    (0..3).all(|_| {
                        let r = fetch_remote(&c, &u, &s);
                        prune_remote(&c);
                        r.packages.is_ok_and(|v| v.len() == 1)
                    })
                })
            })
            .collect();
        for h in hs {
            assert!(h.join().unwrap());
        }
        assert!(current.is_subset(&primaries(&cache)));
    }

    /// Another link to a stage RPM is made and removed during the make (its
    /// ctime moves): filing is not blocked, arrival is not judged by ctime.
    #[test]
    fn an_unlink_of_another_link_to_a_stage_rpm_does_not_block_filing() {
        let t = tmp("ctime");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        let mut s = Session::default();
        let tc = vec!["gcc".to_string()];
        let c = ctx("a");
        let remote = snapshot(SHA_A);
        let marks = vec![make_mark(&sa)];
        let env = Env {
            store: &store,
            stage: &sa,
            ctx: &c,
            tc: &tc,
            remote: &remote,
            excluded: &none,
            free_gb: Some(100),
            max_gb: None,
            makes: &marks,
            base_query: tsv_query,
        };
        let mut plan = plans(&ta);
        let mut log = Vec::new();
        lookup_all(&mut s, &env, &mut plan, &mut |l| log.push(l.to_string()));
        let since = SystemTime::now() - std::time::Duration::from_millis(5);
        std::thread::sleep(std::time::Duration::from_millis(15));
        let mut calls = Vec::new();
        fake_make(&sa, &mut plan, &mut calls);
        // after app's build began: link and unlink every stage RPM elsewhere
        std::thread::sleep(std::time::Duration::from_millis(15));
        let other = t.0.join("elsewhere");
        fs::create_dir_all(&other).unwrap();
        for f in crate::build::find_files_rec(&sa.join("RPMS"), "", ".rpm") {
            let l = other.join(f.file_name().unwrap());
            fs::hard_link(&f, &l).unwrap();
            fs::remove_file(&l).unwrap();
        }
        file_built(&mut s, &env, &plans(&ta), since, &mut |l| {
            log.push(l.to_string())
        });
        assert_eq!(spec_entries(&store, "lib").len(), 1, "{log:?}");
        assert_eq!(spec_entries(&store, "app").len(), 1, "{log:?}");
        assert!(
            !log.iter().any(|l| l.contains("entered the stage after")),
            "{log:?}"
        );
    }
    // ---- source and debuginfo RPMs ----

    fn ctx_out(root: &str, srpm: bool, list: &[&str]) -> KeyCtx {
        KeyCtx {
            srpm,
            debuginfo_list: list.iter().map(|s| s.to_string()).collect(),
            ..ctx(root)
        }
    }

    fn lookup_with(
        store: &Path,
        tree: &Path,
        stage: &Path,
        c: &KeyCtx,
    ) -> (Vec<String>, Vec<String>) {
        let mut s = Session::default();
        let tc = vec!["gcc".to_string()];
        let remote = snapshot(SHA_A);
        let none = BTreeMap::new();
        let marks = vec![make_mark(&stage)];
        let env = Env {
            store,
            stage,
            ctx: c,
            tc: &tc,
            remote: &remote,
            excluded: &none,
            free_gb: Some(100),
            max_gb: None,
            makes: &marks,
            base_query: tsv_query,
        };
        let mut plan = plans(tree);
        let mut log = Vec::new();
        let reused = lookup_all(&mut s, &env, &mut plan, &mut |l| log.push(l.to_string()));
        (reused, log)
    }

    fn manifest_rels(entry: &Path) -> Vec<String> {
        parse_manifest(&fs::read_to_string(entry.join("manifest.tsv")).unwrap())
            .into_iter()
            .map(|(r, _)| r)
            .collect()
    }

    /// With build-src-rpm on and lib in the debuginfo list: each entry holds
    /// the SRPM, lib's also its debuginfo RPM, and a second root gets all of
    /// them placed, byte for byte, with no build.
    #[test]
    fn srpms_and_debuginfo_rpms_are_filed_and_restored() {
        let t = tmp("srpm");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        let a = run(
            &store,
            &ta,
            &sa,
            &ctx_out("a", true, &["lib"]),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        assert_eq!(a.calls, vec!["lib", "app"], "{:?}", a.log);
        let lib = spec_entries(&store, "lib")[0].clone();
        let app = spec_entries(&store, "app")[0].clone();
        assert_eq!(
            manifest_rels(&lib),
            vec![
                "SRPMS/lib-1-1.ph5.src.rpm",
                "x86_64/lib-1-1.ph5.x86_64.rpm",
                "x86_64/lib-debuginfo-1-1.ph5.x86_64.rpm",
                "x86_64/lib-devel-1-1.ph5.x86_64.rpm"
            ]
        );
        assert!(manifest_rels(&app).contains(&"SRPMS/app-1-1.ph5.src.rpm".to_string()));
        assert!(!manifest_rels(&app).iter().any(|r| r.contains("debuginfo")));
        assert_eq!(
            fs::read_to_string(lib.join("outputs.tsv")).unwrap(),
            outputs_text(true, true)
        );
        assert_eq!(
            fs::read_to_string(app.join("outputs.tsv")).unwrap(),
            outputs_text(true, false)
        );
        let (tb, sb) = root(&t.0, "b", b"seed");
        let b = run(
            &store,
            &tb,
            &sb,
            &ctx_out("b", true, &["lib"]),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        assert_eq!(b.reused, vec!["lib", "app"], "{:?}", b.log);
        assert!(b.calls.is_empty());
        for f in [
            "SRPMS/lib-1-1.ph5.src.rpm",
            "SRPMS/app-1-1.ph5.src.rpm",
            "RPMS/x86_64/lib-debuginfo-1-1.ph5.x86_64.rpm",
        ] {
            assert_eq!(
                fs::read(sb.join(f)).unwrap(),
                fs::read(sa.join(f)).unwrap(),
                "{f}"
            );
        }
        // a placed SRPM is not build progress either
        assert!(placed_rels(&sb).contains("SRPMS/lib-1-1.ph5.src.rpm"));
    }

    /// The debuginfo list reaches only the listed spec's key; the SRPM switch
    /// every spec's.
    #[test]
    fn the_debuginfo_list_keys_only_the_listed_spec() {
        let t = tmp("dbglist");
        let (ta, sa) = root(&t.0, "a", b"seed");
        let plan = plans(&ta);
        let remote = snapshot(SHA_A);
        let tc = vec!["gcc".to_string()];
        let key = |c: &KeyCtx, spec: &str| {
            let mut s = Session::default();
            let view = View {
                stage: &sa,
                local: &[],
                remote: &remote,
                tc: &tc,
                ctx: c,
            };
            compute(&mut s, plan.iter().find(|p| p.spec == spec).unwrap(), &view)
                .unwrap()
                .inputs
        };
        let off = ctx_out("a", false, &[]);
        let listed = ctx_out("a", false, &["lib"]);
        let all = KeyCtx {
            debuginfo: true,
            ..ctx_out("a", false, &[])
        };
        let srpm = ctx_out("a", true, &[]);
        assert!(key(&listed, "lib")
            .text
            .contains("outputs\tsrpm=0 debuginfo=1"));
        assert!(key(&listed, "app")
            .text
            .contains("outputs\tsrpm=0 debuginfo=0"));
        assert_ne!(key(&off, "lib").key, key(&listed, "lib").key);
        assert_eq!(
            key(&off, "app").key,
            key(&listed, "app").key,
            "the list names lib only"
        );
        assert_eq!(
            key(&all, "lib").key,
            key(&listed, "lib").key,
            "debuginfo either way"
        );
        assert_ne!(key(&all, "app").key, key(&off, "app").key);
        assert_ne!(key(&srpm, "app").key, key(&off, "app").key);
    }

    /// An entry that lacks the SRPM the switches require, or was filed with
    /// other outputs, is a miss with its reason, and nothing is placed.
    #[test]
    fn an_entry_without_the_srpm_the_switches_require_is_a_miss() {
        let t = tmp("nosrpm");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx_out("a", true, &[]),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        let lib = spec_entries(&store, "lib")[0].clone();
        // take the SRPM out of the entry, manifest and all
        let man: String = fs::read_to_string(lib.join("manifest.tsv"))
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with("SRPMS/"))
            .map(|l| format!("{l}\n"))
            .collect();
        fs::write(lib.join("manifest.tsv"), man).unwrap();
        fs::remove_file(lib.join("rpms/SRPMS/lib-1-1.ph5.src.rpm")).unwrap();
        let (tb, sb) = root(&t.0, "b", b"seed");
        let (reused, log) = lookup_with(&store, &tb, &sb, &ctx_out("b", true, &[]));
        assert!(!reused.contains(&"lib".to_string()), "{log:?}");
        assert!(
            log.iter().any(|l| l.contains("lib-1-1.ph5 not reused")
                && l.contains("has no source RPM lib-1-1.ph5.src.rpm, and build-src-rpm is on")),
            "{log:?}"
        );
        assert!(
            !sb.join("RPMS/x86_64/lib-1-1.ph5.x86_64.rpm").exists(),
            "never a partial restore"
        );
        assert!(lib.join("manifest.tsv").is_file(), "a miss keeps the entry");
        // an entry whose recorded outputs differ from the switches: a miss
        let store3 = t.0.join("store3");
        let (tf, sf) = root(&t.0, "f", b"seed");
        run(
            &store3,
            &tf,
            &sf,
            &ctx_out("f", true, &[]),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        let lib3 = spec_entries(&store3, "lib")[0].clone();
        fs::write(lib3.join("outputs.tsv"), outputs_text(true, true)).unwrap();
        let (tc_, sc) = root(&t.0, "c", b"seed");
        let (reused, log) = lookup_with(&store3, &tc_, &sc, &ctx_out("c", true, &[]));
        assert!(reused.is_empty(), "{log:?}");
        assert!(
            log.iter().any(|l| l.contains("lib-1-1.ph5 not reused")
                && l.contains("not filed with the source/debuginfo RPMs this build writes")),
            "{log:?}"
        );
        assert!(!sc.join("SRPMS/lib-1-1.ph5.src.rpm").exists());
        // filed with the SRPM switch off, looked up with it on: another key
        let store2 = t.0.join("store2");
        let (td, sd) = root(&t.0, "d", b"seed");
        run(
            &store2,
            &td,
            &sd,
            &ctx_out("d", false, &[]),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        let (te, se) = root(&t.0, "e", b"seed");
        let (reused, log) = lookup_with(&store2, &te, &se, &ctx_out("e", true, &[]));
        assert!(reused.is_empty(), "{log:?}");
        assert!(
            log.iter().any(|l| l.contains("outputs")),
            "the reason names the outputs line: {log:?}"
        );
    }

    /// Build-src-rpm is on but the build wrote no SRPM (or its log names one
    /// that is not in the stage): nothing of that spec is filed.
    #[test]
    fn a_missing_srpm_after_the_build_files_nothing() {
        for case in ["not written", "not in the stage"] {
            let t = tmp(if case == "not written" {
                "srpm-missing"
            } else {
                "srpm-gone"
            });
            let store = t.0.join("store");
            let none = BTreeMap::new();
            let (ta, sa) = root(&t.0, "a", b"seed");
            let on = ctx_out("a", true, &[]);
            let tc = vec!["gcc".to_string()];
            let remote = snapshot(SHA_A);
            let marks = vec![make_mark(&sa)];
            let env = Env {
                store: &store,
                stage: &sa,
                ctx: &on,
                tc: &tc,
                remote: &remote,
                excluded: &none,
                free_gb: Some(100),
                max_gb: None,
                makes: &marks,
                base_query: tsv_query,
            };
            let mut s = Session::default();
            let mut log = Vec::new();
            let mut plan = plans(&ta);
            let since = SystemTime::now() - std::time::Duration::from_millis(5);
            std::thread::sleep(std::time::Duration::from_millis(15));
            let mut calls = Vec::new();
            if case == "not written" {
                // the build ran with the switch off
                fake_make_as(&sa, &mut plan, &mut calls, &ctx_out("a", false, &[]));
            } else {
                fake_make_as(&sa, &mut plan, &mut calls, &on);
                fs::remove_file(sa.join("SRPMS/lib-1-1.ph5.src.rpm")).unwrap();
            }
            file_built(&mut s, &env, &plans(&ta), since, &mut |l| {
                log.push(l.to_string())
            });
            assert!(spec_entries(&store, "lib").is_empty(), "{case}: {log:?}");
            let want = if case == "not written" {
                "build-src-rpm is on, but its source RPM lib-1-1.ph5.src.rpm was not written"
            } else {
                "SRPMS/lib-1-1.ph5.src.rpm, which its build wrote, is not in the stage"
            };
            assert!(
                log.iter()
                    .any(|l| l.contains("lib-1-1.ph5 not stored") && l.contains(want)),
                "{case}: {log:?}"
            );
        }
    }

    /// A restore that fails after placing the SRPM takes the SRPM out too.
    #[test]
    fn a_failed_restore_also_removes_a_placed_srpm() {
        let t = tmp("srpm-undo");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx_out("a", true, &[]),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        let (tb, sb) = root(&t.0, "b", b"seed");
        // the manifest is sorted: SRPMS/ is placed before x86_64/
        obstruct(&sb, "lib-devel-1-1.ph5.x86_64.rpm");
        let (reused, log) = lookup_with(&store, &tb, &sb, &ctx_out("b", true, &[]));
        assert!(reused.is_empty(), "{log:?}");
        assert!(
            log.iter().any(|l| l.contains("placing it failed")),
            "{log:?}"
        );
        assert!(
            !sb.join("SRPMS/lib-1-1.ph5.src.rpm").exists(),
            "the placed SRPM is taken out"
        );
        assert!(!sb.join("RPMS/x86_64/lib-1-1.ph5.x86_64.rpm").exists());
        assert!(spec_entries(&store, "lib").len() == 1, "the entry stays");
    }
    // ---- seventh review ----

    fn ctx_sub(root: &str, sub: &str) -> KeyCtx {
        let mut c = ctx(root);
        c.variant.insert("photon_subrelease".into(), sub.into());
        c
    }

    /// Four subreleases file the same spec: each keeps its own entry on its
    /// own shelf, though a shelf keeps only the newest three per spec.
    #[test]
    fn filing_in_four_subreleases_keeps_each_ones_entry() {
        let t = tmp("shelves");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        for sub in ["90", "91", "92", "93"] {
            let (ta, sa) = root(&t.0, &format!("sr{sub}"), sub.as_bytes());
            let r = run(
                &store,
                &ta,
                &sa,
                &ctx_sub(&format!("sr{sub}-root"), sub),
                &snapshot(SHA_A),
                &none,
                &no_change,
            );
            assert!(
                r.log
                    .iter()
                    .any(|l| l.contains("stored") && l.contains("lib-1-1.ph5")),
                "{sub}: {:?}",
                r.log
            );
        }
        for sub in ["90", "91", "92", "93"] {
            assert_eq!(
                super::spec_entries(&store.join(format!("sr{sub}")), "lib").len(),
                1,
                "sr{sub}"
            );
        }
        assert_eq!(spec_entries(&store, "lib").len(), 4);
        // a fifth filing on one shelf prunes only there
        for i in 0..3 {
            let (ta, sa) = root(&t.0, &format!("more{i}"), format!("m{i}").as_bytes());
            run(
                &store,
                &ta,
                &sa,
                &ctx_sub("more", "93"),
                &snapshot(SHA_A),
                &none,
                &no_change,
            );
        }
        assert_eq!(
            super::spec_entries(&store.join("sr93"), "lib").len(),
            KEEP_PER_SPEC
        );
        for sub in ["90", "91", "92"] {
            assert_eq!(
                super::spec_entries(&store.join(format!("sr{sub}")), "lib").len(),
                1,
                "sr{sub} kept"
            );
        }
    }

    /// A spec built in attempt 1 (which then failed) and skipped by attempt
    /// 2 is filed once attempt 2 succeeds: the horizon is the build's start.
    #[test]
    fn a_package_built_in_a_failed_attempt_is_filed_after_the_next_succeeds() {
        let t = tmp("attempts");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        let c = ctx("a");
        let tc = vec!["gcc".to_string()];
        let remote = snapshot(SHA_A);
        let marks = vec![make_mark(&sa)];
        let env = Env {
            store: &store,
            stage: &sa,
            ctx: &c,
            tc: &tc,
            remote: &remote,
            excluded: &none,
            free_gb: Some(100),
            max_gb: None,
            makes: &marks,
            base_query: tsv_query,
        };
        let build_start = SystemTime::now() - std::time::Duration::from_millis(5);
        std::thread::sleep(std::time::Duration::from_millis(15));
        // attempt 1 builds lib, then fails on app
        let mut plan = plans(&ta);
        let mut calls = Vec::new();
        fake_make(&sa, &mut plan[..1], &mut calls);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let attempt2 = SystemTime::now();
        std::thread::sleep(std::time::Duration::from_millis(15));
        // attempt 2 skips lib (its RPMs are there) and builds app
        fake_make(&sa, &mut plan[1..], &mut calls);
        let mut s = Session::default();
        let mut log = Vec::new();
        // by the attempt's clock lib would not be filed
        file_built(&mut s, &env, &plans(&ta), attempt2, &mut |l| {
            log.push(l.to_string())
        });
        assert!(spec_entries(&store, "lib").is_empty(), "{log:?}");
        file_built(&mut s, &env, &plans(&ta), build_start, &mut |l| {
            log.push(l.to_string())
        });
        assert_eq!(spec_entries(&store, "lib").len(), 1, "{log:?}");
        // app was filed by both passes, once with lib-devel by its bytes and
        // once by lib's key: two valid keys
        assert!(!spec_entries(&store, "app").is_empty(), "{log:?}");
    }

    /// The store holds copies: a stage file rewritten in place after filing
    /// leaves the entry's bytes, and its sha256, as they were.
    #[test]
    fn an_in_place_rewrite_of_the_stage_file_leaves_the_entry_intact() {
        use std::io::Write;
        use std::os::unix::fs::MetadataExt;
        let t = tmp("inplace");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        run(
            &store,
            &ta,
            &sa,
            &ctx("a"),
            &snapshot(SHA_A),
            &none,
            &no_change,
        );
        let entry = spec_entries(&store, "lib")[0].clone();
        let rel = "x86_64/lib-1-1.ph5.x86_64.rpm";
        let stored = entry.join("rpms").join(rel);
        let staged = sa.join("RPMS").join(rel);
        assert_ne!(
            fs::metadata(&stored).unwrap().ino(),
            fs::metadata(&staged).unwrap().ino(),
            "never a hard link"
        );
        assert_eq!(fs::metadata(&stored).unwrap().nlink(), 1);
        let before = fs::read(&stored).unwrap();
        let mut f = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&staged)
            .unwrap();
        f.write_all(b"rewritten in place").unwrap();
        drop(f);
        assert_eq!(fs::read(&stored).unwrap(), before);
        let man = parse_manifest(&fs::read_to_string(entry.join("manifest.tsv")).unwrap());
        let want = &man.iter().find(|(r, _)| r == rel).unwrap().1;
        assert_eq!(&sha256::file(&stored).unwrap(), want);
        // and its bytes count: the entry's own size is the files' size
        assert_eq!(
            own_bytes(&entry),
            crate::build::find_files_rec(&entry.join("rpms"), "", "")
                .iter()
                .map(|f| fs::metadata(f).unwrap().len())
                .sum::<u64>()
        );
        assert!(own_bytes(&entry) > 0);
    }

    /// The sandbox's real installed set decides: a base sandbox made before
    /// the stage's gcc was replaced at the same NEVR holds other bytes, an
    /// installed package outside the key's closure, or no recorded list,
    /// and nothing is filed.
    #[test]
    fn the_sandboxes_installed_set_must_match_the_key() {
        for case in ["replaced", "outside", "unrecorded", "fine"] {
            let t = tmp(&format!("installed-{case}"));
            let store = t.0.join("store");
            let none = BTreeMap::new();
            let (ta, sa) = root(&t.0, "a", b"seed");
            if case == "replaced" {
                // the same NEVR, rebuilt after the base sandbox was made
                fs::write(
                    sa.join("RPMS/x86_64/gcc-12-1.ph5.x86_64.rpm"),
                    bytes(&Spec {
                        name: "gcc",
                        version: "12",
                        release: "1.ph5",
                        arch: "x86_64",
                        sourcerpm: "gcc-12-1.ph5.src.rpm",
                        provides: &["gcc(rebuilt)"],
                        requires: &["libc.so.6"],
                        files: &[],
                        payload: b"seed",
                    }),
                )
                .unwrap();
            }
            let c = ctx("a");
            let tc = vec!["gcc".to_string()];
            let remote = snapshot(SHA_A);
            let marks = vec![make_mark(&sa)];
            let env = Env {
                store: &store,
                stage: &sa,
                ctx: &c,
                tc: &tc,
                remote: &remote,
                excluded: &none,
                free_gb: Some(100),
                max_gb: None,
                makes: &marks,
                base_query: tsv_query,
            };
            let since = SystemTime::now() - std::time::Duration::from_millis(5);
            std::thread::sleep(std::time::Duration::from_millis(15));
            let mut plan = plans(&ta);
            let mut calls = Vec::new();
            fake_make(&sa, &mut plan, &mut calls);
            let lib = &plans(&ta)[0];
            let bl = lib
                .logs_dir(&sa)
                .join(format!("build-{}-{}.log", lib.spec, lib.version));
            match case {
                "outside" => build_log(&sa, lib, &[("gcc", "12-1.ph5"), ("zlib", "1.3-1.ph5")]),
                "unrecorded" => fs::write(
                    &bl,
                    "2027-01-02 10:00:00,001 - INFO - build-lib - Building package : lib\n",
                )
                .unwrap(),
                _ => {}
            }
            let mut s = Session::default();
            let mut log = Vec::new();
            file_built(&mut s, &env, &plans(&ta), since, &mut |l| {
                log.push(l.to_string())
            });
            let want = match case {
                "replaced" => Some(
                    "the base sandbox holds gcc-12-1.ph5.x86_64 with other bytes than the stage's",
                ),
                "outside" => {
                    Some("the sandbox installed zlib-1.3-1.ph5.x86_64, which its key does not hold")
                }
                "unrecorded" => Some("did not record the sandbox's installed set"),
                _ => None,
            };
            match want {
                Some(w) => {
                    assert!(spec_entries(&store, "lib").is_empty(), "{case}: {log:?}");
                    assert!(
                        log.iter()
                            .any(|l| l.contains("lib-1-1.ph5 not stored") && l.contains(w)),
                        "{case}: {log:?}"
                    );
                }
                None => assert_eq!(spec_entries(&store, "lib").len(), 1, "{case}: {log:?}"),
            }
        }
        // the logger's record shape, and an epoch written as tdnf does
        assert_eq!(
            record_start("2027-01-02 10:00:01,500 - DEBUG - build-x - [1]"),
            Some("[1]")
        );
        assert_eq!(record_start("[{\"Name\": \"x\"}]"), None);
        assert_eq!(norm_evr("0:1-2"), "1-2");
    }

    /// ExtraBuildRequires read the repositories with the consumed release's
    /// $releasever; the other uses with the release's own.
    #[test]
    fn extra_build_requires_read_the_consumed_releases_repository() {
        let t = tmp("consume");
        let (ta, sa) = root(&t.0, "a", b"seed");
        let mut plan = plans(&ta);
        plan[1].extra = true;
        plan[1].brs.push("mpfr".into());
        let mut remote = snapshot_v("9.9.9"); // the release's own (6.0)
        remote.consume = Some(Box::new(snapshot_v("4.2.1"))); // the consumed (5.0)
        let tc = vec!["gcc".to_string()];
        let c = ctx("a");
        let view = View {
            stage: &sa,
            local: &[],
            remote: &remote,
            tc: &tc,
            ctx: &c,
        };
        let mut s = Session::default();
        let mut pools = Pools::new(&stage_cands(&mut s, &sa).unwrap(), &remote);
        let app = compute_in(&mut s, &plan[1], &mut pools, &view);
        // app's lib-devel is not built yet: look at the pool instead
        let pool = pools.pool(&plan[1].repos()).unwrap();
        let files: Vec<&str> = pool.cands.iter().map(|c| c.rel.as_str()).collect();
        assert!(
            files.contains(&"x86_64/mpfr-4.2.1-1.ph5.x86_64.rpm"),
            "the consumed release's snapshot: {files:?}"
        );
        let lib_pool = pools.pool(&plan[0].repos()).unwrap();
        let lib_files: Vec<&str> = lib_pool.cands.iter().map(|c| c.rel.as_str()).collect();
        assert!(
            lib_files.contains(&"x86_64/mpfr-9.9.9-1.ph5.x86_64.rpm")
                && !lib_files.contains(&"x86_64/mpfr-4.2.1-1.ph5.x86_64.rpm"),
            "a toolchain stage's own: {lib_files:?}"
        );
        let _ = app;
        // without a separate consumed release, both read the same
        let same = snapshot_v("9.9.9");
        let mut pools = Pools::new(&[], &same);
        let pool = pools.pool(&plan[1].repos()).unwrap();
        assert!(pool
            .cands
            .iter()
            .all(|c| c.rel != "x86_64/mpfr-4.2.1-1.ph5.x86_64.rpm"));
    }
    // ---- ninth review ----

    /// libfoo-1 is in the stage as the make begins and the build of app
    /// installs it; libfoo-2 comes into the stage during the make (written
    /// elsewhere and renamed in: an old mtime). Whatever the times say, the
    /// key computed now holds libfoo-2, which app's sandbox did not see or
    /// did not install: app is not filed. Only the plain make files it.
    #[test]
    fn the_libfoo_1_libfoo_2_scenario_is_refused() {
        for case in [
            "plain",
            "parallel",
            "serial-after",
            "no-logs",
            "newer-at-start",
        ] {
            let t = tmp(&format!("libfoo-{case}"));
            let store = t.0.join("store");
            let none = BTreeMap::new();
            let (ta, sa) = root(&t.0, "a", b"seed");
            // lib is already built; libfoo-1 is there
            for n in ["lib", "lib-devel"] {
                rpm(&sa, n, "1-1.ph5", "lib-1-1.ph5.src.rpm", &[], b"lib");
            }
            rpm(
                &sa,
                "libfoo",
                "1-1.ph5",
                "libfoo-1-1.ph5.src.rpm",
                &[],
                b"foo1",
            );
            let libfoo2 = || {
                let p = rpm(
                    &sa,
                    "libfoo",
                    "2-1.ph5",
                    "libfoo-2-1.ph5.src.rpm",
                    &[],
                    b"foo2",
                );
                fs::File::options()
                    .write(true)
                    .open(&p)
                    .unwrap()
                    .set_modified(SystemTime::now() - std::time::Duration::from_secs(3600))
                    .unwrap();
                p
            };
            if case == "newer-at-start" {
                libfoo2();
            }
            let mut plan = plans(&ta);
            plan[0].unbuilt = false;
            plan[1].brs.push("libfoo".into());
            let marks = vec![make_mark(&sa)];
            let since = SystemTime::now() - std::time::Duration::from_millis(5);
            std::thread::sleep(std::time::Duration::from_millis(15));
            let foo = SpecPlan {
                spec: "libfoo".into(),
                version: "2-1.ph5".into(),
                ..plan[0].clone()
            };
            if case == "parallel" {
                // libfoo-2 builds beside app
                builder_start(&sa, &foo, 2);
            }
            let mut calls = Vec::new();
            fake_make(&sa, &mut plan, &mut calls);
            let app = plan[1].clone();
            build_log(
                &sa,
                &app,
                &[
                    ("gcc", "12-1.ph5"),
                    ("glibc", "2.43-9.ph5"),
                    ("build-essential", "0.1-1.ph5"),
                    ("lib-devel", "1-1.ph5"),
                    ("libfoo", "1-1.ph5"),
                ],
            );
            match case {
                "parallel" => {
                    let f = libfoo2();
                    builder_done(&sa, &foo, &[f]);
                }
                "serial-after" => {
                    builder_start(&sa, &foo, 1);
                    let f = libfoo2();
                    builder_done(&sa, &foo, &[f]);
                }
                "no-logs" => {
                    libfoo2();
                    fs::remove_file(sa.join(UTILS_LOG)).unwrap();
                }
                _ => {}
            }
            let tc = vec!["gcc".to_string()];
            let remote = snapshot(SHA_A);
            let c = ctx("a");
            let env = Env {
                store: &store,
                stage: &sa,
                ctx: &c,
                tc: &tc,
                remote: &remote,
                excluded: &none,
                free_gb: Some(100),
                max_gb: None,
                makes: &marks,
                base_query: tsv_query,
            };
            let mut s = Session::default();
            let mut log = Vec::new();
            let mut p2 = plans(&ta);
            p2[1].brs.push("libfoo".into());
            file_built(&mut s, &env, &p2, since, &mut |l| log.push(l.to_string()));
            let want = match case {
                "plain" => None,
                "parallel" => Some("during a make that built packages in parallel"),
                "serial-after" => Some("libfoo-2-1.ph5.x86_64.rpm changed in the stage during this build, and the package builder's log does not show it built before app-1-1.ph5 started"),
                "no-logs" => Some("does not show when app-1-1.ph5 was built"),
                _ => Some("the sandbox installed libfoo-1-1.ph5.x86_64, but its key resolves 2-1.ph5 there"),
            };
            match want {
                None => assert_eq!(spec_entries(&store, "app").len(), 1, "{case}: {log:?}"),
                Some(w) => {
                    assert!(spec_entries(&store, "app").is_empty(), "{case}: {log:?}");
                    assert!(
                        log.iter()
                            .any(|l| l.contains("app-1-1.ph5 not stored") && l.contains(w)),
                        "{case}: {log:?}"
                    );
                }
            }
        }
    }

    /// The base sandbox is read through the injected query (the builder's
    /// rpm in production): when it fails, nothing is filed, and the log says
    /// why.
    #[test]
    fn a_failing_base_sandbox_query_files_nothing() {
        fn failing(_: &Path) -> Result<String, String> {
            Err("the builder's rpm failed".into())
        }
        let t = tmp("basequery");
        let store = t.0.join("store");
        let none = BTreeMap::new();
        let (ta, sa) = root(&t.0, "a", b"seed");
        let marks = vec![make_mark(&sa)];
        let since = SystemTime::now() - std::time::Duration::from_millis(5);
        std::thread::sleep(std::time::Duration::from_millis(15));
        let mut plan = plans(&ta);
        fake_make(&sa, &mut plan, &mut Vec::new());
        let tc = vec!["gcc".to_string()];
        let remote = snapshot(SHA_A);
        let c = ctx("a");
        let env = Env {
            store: &store,
            stage: &sa,
            ctx: &c,
            tc: &tc,
            remote: &remote,
            excluded: &none,
            free_gb: Some(100),
            max_gb: None,
            makes: &marks,
            base_query: failing,
        };
        let mut s = Session::default();
        let mut log = Vec::new();
        file_built(&mut s, &env, &plans(&ta), since, &mut |l| {
            log.push(l.to_string())
        });
        assert!(
            spec_entries(&store, "lib").is_empty() && spec_entries(&store, "app").is_empty(),
            "{log:?}"
        );
        assert!(
            log.iter().any(|l| l
                .contains("the base sandbox's packages cannot be read (the builder's rpm failed)")),
            "{log:?}"
        );
    }

    #[test]
    fn rpm_orders_evrs_by_epoch_version_release() {
        use std::cmp::Ordering::*;
        assert_eq!(evr_cmp("2-1.ph5", "1-1.ph5"), Greater);
        assert_eq!(evr_cmp("1.10-1", "1.9-1"), Greater);
        assert_eq!(evr_cmp("1:1-1", "2-1"), Greater);
        assert_eq!(evr_cmp("1-2.ph5", "1-10.ph5"), Less);
        assert_eq!(evr_cmp("0:1-1", "1-1"), Equal);
    }
}
