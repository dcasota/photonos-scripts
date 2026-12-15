//! `--baseline`: the media of the release as upstream has it, without any PR.
//!
//! A package PR is needed only while the defect it fixes shows on the
//! release without it. That is a package-lifecycle run on media built from
//! pristine 5.0 and pristine common, compared with the run on the gated
//! media. Building that baseline in the gate's stage would be wrong: the
//! stage holds the PR builds, at higher Releases than the pristine specs
//! declare (they would win on version and ship) and at NEVRs the release
//! later reached with other content (the content ledger knows those).
//!
//! So the baseline builds in a root of its own, whose stage is seeded with
//! hard links to exactly the gate-stage RPMs a pristine spec produces: the
//! one spec that builds at the subrelease declares that package at that
//! Version-Release, and the gate's content ledger records no other content
//! for it. Everything else the build makes itself. The gate's stage is
//! never written. Each variant patch carries the variant's installer branch
//! only, because upstream's own installer cannot build every image: every
//! other package is the pristine spec's, and every expectation (the installer
//! on the media, the kernel) is derived from that tree as it is for a gated
//! build.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::Config;

/// The configuration a `--baseline` build or test runs under.
pub fn effective_cfg(cfg: &Config) -> Config {
    if cfg.baseline.is_some() {
        return cfg.clone();
    }
    let mut b = cfg.clone();
    b.baseline = Some(cfg.photon_tree.join("stage"));
    let root = cfg.work.join("baseline-root");
    b.build_root = root.clone();
    b.photon_tree = root.join(&cfg.release);
    b.variant_patches = cfg.variant_patches.join("baseline");
    b.iso_cache = cfg.iso_cache.join("baseline");
    b
}

/// The variants of the baseline: each variant keeps only its installer
/// branch, and `[common]` is empty. Upstream's own installer cannot build
/// every image of the release (its 2.8 lists ntp for the minimal image, which
/// no spec from subrelease 91 builds), so the baseline is the release with
/// the installer the variant ships and nothing else: every other package is
/// the pristine spec's.
pub fn installer_only(vs: &crate::variants::Variants) -> Result<crate::variants::Variants, String> {
    let mut out = vs.clone();
    out.common.clear();
    for v in &mut out.variants {
        let inst = crate::variants::installer_branch(v).ok_or_else(|| format!("variant {} names no installer branch", v.name))?.to_string();
        v.branches = vec![inst];
    }
    Ok(out)
}

/// The variant patches of the baseline: per variant, the installer branch
/// alone, assembled like a gated variant patch (cherry-picked onto the
/// pristine release, checked with pristine common), and an empty
/// `common-fixes.patch`. Written fresh, so nothing a gated run made can be
/// left in them.
pub fn write_patches(b: &Config, log: &mut dyn FnMut(&str)) -> Result<(), String> {
    let vs = installer_only(&crate::variants::load_file(&b.variants_file)?)?;
    fs::create_dir_all(&b.variant_patches).map_err(|e| format!("{}: {e}", b.variant_patches.display()))?;
    for v in &vs.variants {
        log(&format!("baseline variant poi-{}: the installer branch {} only", v.name, v.branches[0]));
    }
    crate::build::assemble_variant_patches(b, &b.work.join("photon-variants"), &vs, false, log)
}

/// The baseline patches for a command that builds nothing (plan, verify, ...):
/// the ones the last baseline build assembled, or a fresh assembly when there
/// are none yet.
pub fn ensure_patches(b: &Config, log: &mut dyn FnMut(&str)) -> Result<(), String> {
    let vs = crate::variants::load_file(&b.variants_file)?;
    let mut names: Vec<String> = vs.variants.iter().map(|v| format!("poi-{}.patch", v.name)).collect();
    names.push("common-fixes.patch".into());
    let all_there = names.iter().all(|n| b.variant_patches.join(n).is_file())
        && vs.variants.iter().all(|v| !crate::build::is_empty_patch(&b.variant_patches.join(format!("poi-{}.patch", v.name))));
    if all_there {
        return Ok(());
    }
    write_patches(b, log)
}

/// What a spec of the pristine tree produces at the subrelease: each binary
/// package's name -> (Version, Release without dist, spec name, spec dir).
type Produced = BTreeMap<String, (String, String, String, PathBuf)>;

/// Every spec under `<tree>/SPECS` that builds at `sub`, read as that
/// subrelease sees it. A spec that cannot be read without rpm (a Release
/// behind a macro, a missing Name) contributes nothing: its RPMs are not
/// trusted and the build makes them. A package two specs claim at this
/// subrelease is dropped for the same reason.
pub fn produced(tree: &Path, sub: Option<u32>) -> Produced {
    let mut out: Produced = BTreeMap::new();
    let mut doubled = std::collections::BTreeSet::new();
    for (dir, text) in spec_texts(tree, sub) {
        let Some(fams) = crate::buildexec::spec_families_text(&text) else { continue };
        let rel = text
            .lines()
            .find(|l| l.starts_with("Release:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .map(|v| v.split('%').next().unwrap_or("").to_string())
            .unwrap_or_default();
        if rel.is_empty() || !rel.chars().all(|c| c.is_ascii_digit() || c == '.') {
            continue;
        }
        for pkg in &fams.families {
            if out.insert(pkg.clone(), (fams.version.clone(), rel.clone(), fams.name.clone(), dir.clone())).is_some() {
                doubled.insert(pkg.clone());
            }
        }
    }
    for d in doubled {
        out.remove(&d);
    }
    out
}

/// Every spec under `<tree>/SPECS` (and its subrelease directories) that
/// builds at `sub`, as that subrelease reads it: (its directory, its text).
pub fn spec_texts(tree: &Path, sub: Option<u32>) -> Vec<(PathBuf, String)> {
    let specs = tree.join("SPECS");
    let children = |d: &Path| -> Vec<PathBuf> {
        fs::read_dir(d).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default()
    };
    let mut dirs = children(&specs);
    let subdirs: Vec<PathBuf> = dirs
        .iter()
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())))
        .cloned()
        .collect();
    for s in &subdirs {
        dirs.extend(children(s));
    }
    dirs.sort();
    let mut out = Vec::new();
    for dir in dirs.iter().filter(|d| !subdirs.contains(d)) {
        let Ok(rd) = fs::read_dir(dir) else { continue };
        let mut files: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|f| f.ends_with(".spec")).collect();
        files.sort();
        for file in files {
            let Some(text) = crate::specresolve::resolve(&crate::specresolve::dir_reader(dir), &file, sub) else { continue };
            if crate::buildexec::builds_at(&text, sub) {
                out.push((dir.clone(), text));
            }
        }
    }
    out
}

/// How the seeding went.
#[derive(Debug, Default, PartialEq)]
pub struct Seeded {
    pub linked: usize,
    pub present: usize,
    /// RPMs no pristine spec produces at that Version-Release (PR builds,
    /// other subreleases, stale ones).
    pub not_produced: usize,
    /// RPMs at a pristine NEVR the gate's ledger records other content for.
    pub other_content: Vec<String>,
    pub sources: usize,
}

/// Link into `dest` (a stage) the RPMs of `gate` (the gate's stage) that the
/// pristine tree produces, and every source tarball. Never writes `gate`.
pub fn seed(gate: &Path, tree: &Path, sub: Option<u32>, dest: &Path) -> Result<Seeded, String> {
    let made = produced(tree, sub);
    let dist = crate::specresolve::dist_tag_of(tree).ok_or_else(|| format!("{}: no photon-dist-tag", tree.display()))?;
    let ledger = crate::buildexec::parse_ledger(&fs::read_to_string(gate.join(crate::buildexec::BUILT_FROM_LEDGER)).unwrap_or_default());
    let mut hashes: BTreeMap<PathBuf, Option<String>> = BTreeMap::new();
    let mut s = Seeded::default();
    let link = |from: &Path, to: &Path| -> Result<bool, String> {
        if to.exists() {
            return Ok(false);
        }
        fs::hard_link(from, to).map_err(|e| format!("linking {} -> {}: {e}", from.display(), to.display()))?;
        Ok(true)
    };
    let rpms = gate.join("RPMS");
    for arch in fs::read_dir(&rpms).map_err(|e| format!("{}: {e}", rpms.display()))?.flatten() {
        let adir = arch.path();
        if !adir.is_dir() {
            continue;
        }
        let to_dir = dest.join("RPMS").join(arch.file_name());
        fs::create_dir_all(&to_dir).map_err(|e| format!("{}: {e}", to_dir.display()))?;
        for f in fs::read_dir(&adir).map_err(|e| format!("{}: {e}", adir.display()))?.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let Some((pkg, ver, rel)) = crate::buildexec::parse_rpm_name(&name) else { continue };
            let Some((v, r, spec, dir)) = made.get(&pkg) else {
                s.not_produced += 1;
                continue;
            };
            if &ver != v || rel.strip_suffix(dist.as_str()) != Some(r.as_str()) {
                s.not_produced += 1;
                continue;
            }
            let key = format!("{spec}-{v}-{r}");
            if let Some(was) = ledger.get(&key) {
                let now = hashes.entry(dir.clone()).or_insert_with(|| crate::buildexec::spec_dir_hash(dir)).clone();
                if now.as_deref() != Some(was.as_str()) {
                    s.other_content.push(name);
                    continue;
                }
            }
            if link(&f.path(), &to_dir.join(&name))? {
                s.linked += 1;
            } else {
                s.present += 1;
            }
        }
    }
    let src = gate.join("SOURCES");
    if let Ok(rd) = fs::read_dir(&src) {
        let to = dest.join("SOURCES");
        fs::create_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
        for f in rd.flatten() {
            if f.path().is_file() && link(&f.path(), &to.join(f.file_name()))? {
                s.sources += 1;
            }
        }
    }
    s.other_content.sort();
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The seeding links exactly what the pristine specs produce: not a PR's
    /// higher Release, not another subrelease's spec, not a pristine NEVR the
    /// ledger records other content for; and it never writes the gate stage.
    #[test]
    fn the_baseline_stage_holds_only_what_the_pristine_specs_produce() {
        let root = crate::safepath::test_base().join(format!("shk-baseline-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let tree = root.join("5.0");
        let gate = root.join("gate-stage");
        let dest = root.join("baseline-stage");
        fs::create_dir_all(gate.join("RPMS/x86_64")).unwrap();
        fs::create_dir_all(gate.join("RPMS/noarch")).unwrap();
        fs::create_dir_all(gate.join("SOURCES")).unwrap();
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join("build-config.json"), r#"{"photon-build-param": {"photon-dist-tag": ".ph5", "photon-subrelease": "92"}}"#).unwrap();
        let spec = |dir: &str, name: &str, cond: &str, ver: &str, rel: &str, extra: &str| {
            let d = tree.join("SPECS").join(dir);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join(format!("{name}.spec")), format!("%global build_if %{{photon_subrelease}} {cond}\nName: {name}\nVersion: {ver}\nRelease: {rel}%{{?dist}}\n%package devel\nSummary: x\n{extra}")).unwrap();
        };
        spec("foo", "foo", ">= 91", "1.0", "2", "");
        spec("91/foo", "foo", "== 91", "1.0", "1", "");
        spec("bar", "bar", ">= 91", "2.0", "5", "");
        spec("baz", "baz", ">= 91", "3.0", "%{rel}", "");
        let rpm = |a: &str, n: &str| fs::write(gate.join("RPMS").join(a).join(n), n).unwrap();
        for n in [
            "foo-1.0-2.ph5.x86_64.rpm",       // pristine: linked
            "foo-devel-1.0-2.ph5.x86_64.rpm", // pristine subpackage: linked
            "foo-1.0-3.ph5.x86_64.rpm",       // a PR's higher Release: not produced
            "foo-1.0-1.ph5.x86_64.rpm",       // the 91 spec's: not produced at 92
            "bar-2.0-5.ph5.x86_64.rpm",       // pristine NEVR, ledger says other content
            "baz-3.0-1.ph5.x86_64.rpm",       // Release behind a macro: not trusted
            "qux-1-1.ph5.x86_64.rpm",         // no spec at all
        ] {
            rpm("x86_64", n);
        }
        rpm("noarch", "foo-1.0-2.ph5.noarch.rpm");
        fs::write(gate.join("SOURCES/foo-1.0.tar.gz"), "src").unwrap();
        fs::write(gate.join(crate::buildexec::BUILT_FROM_LEDGER), "bar-2.0-5\tpr-content\n").unwrap();
        let before = fs::read_to_string(gate.join(crate::buildexec::BUILT_FROM_LEDGER)).unwrap();

        let s = seed(&gate, &tree, Some(92), &dest).unwrap();
        assert_eq!(s.linked, 3, "{s:?}");
        assert_eq!(s.not_produced, 4, "{s:?}");
        assert_eq!(s.other_content, vec!["bar-2.0-5.ph5.x86_64.rpm".to_string()]);
        assert_eq!(s.sources, 1);
        let mut have: Vec<String> = fs::read_dir(dest.join("RPMS/x86_64")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        have.sort();
        assert_eq!(have, vec!["foo-1.0-2.ph5.x86_64.rpm", "foo-devel-1.0-2.ph5.x86_64.rpm"]);
        assert!(dest.join("RPMS/noarch/foo-1.0-2.ph5.noarch.rpm").exists());
        // hard links: the same file, nothing copied
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(dest.join("RPMS/x86_64/foo-1.0-2.ph5.x86_64.rpm")).unwrap().ino(), fs::metadata(gate.join("RPMS/x86_64/foo-1.0-2.ph5.x86_64.rpm")).unwrap().ino());
        // the gate stage is untouched, and a second seeding links nothing new
        assert_eq!(fs::read_dir(gate.join("RPMS/x86_64")).unwrap().count(), 7);
        assert_eq!(fs::read_to_string(gate.join(crate::buildexec::BUILT_FROM_LEDGER)).unwrap(), before);
        let again = seed(&gate, &tree, Some(92), &dest).unwrap();
        assert_eq!((again.linked, again.present), (0, 3));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_baseline_runs_in_a_root_cache_and_patches_of_its_own() {
        let d = crate::safepath::test_base().join(format!("shk-baseline-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let mut cfg = Config::for_test(&d);
        cfg.work = d.join("work");
        cfg.variant_patches = d.join("vp");
        cfg.release = "5.0".into();
        let b = effective_cfg(&cfg);
        assert_eq!(b.baseline, Some(cfg.photon_tree.join("stage")));
        assert_eq!(b.build_root, d.join("work/baseline-root"));
        assert_eq!(b.photon_tree, d.join("work/baseline-root/5.0"));
        assert_eq!(b.variant_patches, d.join("vp/baseline"));
        assert_eq!(b.iso_cache, cfg.iso_cache.join("baseline"));
        assert_eq!(effective_cfg(&b).build_root, b.build_root, "applied twice, derived once");
        // a pinned subrelease of the baseline builds in its own root, never the gated one
        assert_eq!(b.for_subrelease(Some(91)).build_root, d.join("work/baseline-sr91-root"));
        assert_eq!(cfg.for_subrelease(Some(91)).build_root, d.join("work/sr91-root"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_baseline_variants_keep_only_their_installer_branch() {
        let vs = crate::variants::load_file(&Config::defaults().variants_file).unwrap();
        let b = installer_only(&vs).unwrap();
        assert!(b.common.is_empty());
        assert_eq!(b.variants.len(), vs.variants.len());
        for (v, w) in vs.variants.iter().zip(&b.variants) {
            assert_eq!(v.name, w.name);
            assert_eq!(w.branches.len(), 1, "{}", w.name);
            assert_eq!(Some(w.branches[0].as_str()), crate::variants::installer_branch(v), "{}", w.name);
            assert!(v.branches.len() > 1, "the gated variant {} carries more than its installer", v.name);
        }
        // a variant without an installer branch cannot have a baseline
        let mut broken = vs.clone();
        broken.variants[0].branches.retain(|x| !x.contains("/poi-") && !x.contains("photon-os-installer"));
        assert!(installer_only(&broken).is_err());
    }
}
