//! Proving an ISO carries the packages under test.
//!
//! A verdict from media that does not carry the PRs is worse than no verdict:
//! it reports on code nobody is shipping. This module answers two questions -
//! what SHOULD be on the media, and what IS - and never conflates them.
//!
//! The expected NEVR is derived, never written down. A driver that hardcoded
//! `2.9-2` rejected a perfectly good ISO once the spec moved to `2.9-3`, and
//! could not be corrected in place because bash re-reads a running script.

use std::path::Path;
use std::process::Command;

#[derive(Debug)]
pub struct Gate {
    pub expected: String,
    pub actual: String,
    pub ok: bool,
}

/// The installer NEVR prefix this variant's patch asks for.
///
/// The variant patch touches ~28 spec files, so grepping the whole patch for
/// `+Release:` picks up whichever spec happens to come last rather than the
/// installer's. Isolate the photon-os-installer.spec hunk first.
///
/// `Version:` is only bumped by the `latest` variant; for `2.8` it comes from
/// the PRISTINE tree via `git show origin/5.0:`, never from the working tree,
/// which holds whatever the previous build left patched.
///
/// Which installer spec is the one that matters depends on the subrelease:
/// 5.0 builds SPECS/photon-os-installer (2.8) at `>= 91` and its 2.7 copy in
/// SPECS/90/photon-os-installer at `<= 90`. Gate 57 refused a correct
/// subrelease-90 ISO carrying the variant's 2.7-3.1.2 because only the 2.8
/// hunk was read. `subrelease` None: the tree's own photon-subrelease.
#[cfg(test)]
pub fn expected_installer(variant_patch: &Path, photon_tree: &Path, subrelease: Option<u32>) -> Result<String, String> {
    let spec = installer_spec(photon_tree, variant_patch, subrelease)?;
    expected_installer_of(variant_patch, photon_tree, &spec)
}

/// [`expected_installer`] for an installer spec already chosen.
fn expected_installer_of(variant_patch: &Path, photon_tree: &Path, spec: &str) -> Result<String, String> {
    let text = std::fs::read_to_string(variant_patch)
        .map_err(|e| format!("{}: {e}", variant_patch.display()))?;
    let hunk = format!("+++ b/{spec}");

    let mut in_hunk = false;
    let (mut ver, mut rel) = (String::new(), String::new());
    for line in text.lines() {
        if line == hunk {
            in_hunk = true;
            continue;
        }
        if line.starts_with("+++ b/") {
            in_hunk = false;
            continue;
        }
        if !in_hunk {
            continue;
        }
        if let Some(v) = field(line, "+Version:") {
            if ver.is_empty() {
                ver = v;
            }
        }
        if let Some(v) = field(line, "+Release:") {
            if rel.is_empty() {
                rel = v;
            }
        }
    }

    // Release may legitimately be absent from the diff: `latest` bumps Version
    // to 2.9 and keeps Release 2, and once upstream's 2.8 also sat at Release 2
    // the line was identical on both sides and dropped out of the patch
    // (2026-09-26, both latest groups refused although the media carried
    // 2.9-2). Taking it from pristine is sound only when this patch bumps
    // Version: the NEVR is then distinct from upstream's own installer. A patch
    // that sets neither would let upstream's installer pass the gate.
    if rel.is_empty() && !ver.is_empty() {
        rel = pristine_field(photon_tree, spec, "Release:").ok_or_else(|| {
            format!(
                "{} bumps the installer Version: but keeps its Release:, and origin/<photon-branch> could \
                 not be read from {} to supply it - refusing to guess",
                variant_patch.display(),
                photon_tree.display()
            )
        })?;
    }
    if ver.is_empty() {
        ver = pristine_field(photon_tree, spec, "Version:").ok_or_else(|| {
            format!(
                "{} does not set Version: for the installer, and origin/<photon-branch> could not be read \
                 from {} to supply it - refusing to guess",
                variant_patch.display(),
                photon_tree.display()
            )
        })?;
    }
    if rel.is_empty() {
        return Err(format!(
            "{} does not set Release: for {spec} - the expected NEVR cannot be derived",
            variant_patch.display()
        ));
    }
    Ok(format!("photon-os-installer-{ver}-{rel}"))
}

/// `+Version:       2.9` -> `2.9`; `+Release:  3%{?dist}` -> `3`.
fn field(line: &str, key: &str) -> Option<String> {
    let rest = line.strip_prefix(key)?.trim();
    let v: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// The installer spec a row's media carries, e.g.
/// `SPECS/90/photon-os-installer/photon-os-installer.spec`.
///
/// Read from origin/<photon-branch> with the variant patch applied to a
/// throwaway index, so a variant that adds, moves or deletes a copy is seen
/// as the build will see it. The subrelease is consulted only when the
/// patched tree has more than one copy; with one (4.0, or a tree whose
/// origin ref is not fetched, as in a kernel-profile build root) the answer
/// is the unnumbered spec, as it always was.
fn installer_spec(photon_tree: &Path, variant_patch: &Path, subrelease: Option<u32>) -> Result<String, String> {
    const DEFAULT: &str = "SPECS/photon-os-installer/photon-os-installer.spec";
    let Ok(branch) = crate::specresolve::branch_of(photon_tree) else {
        return Ok(DEFAULT.into());
    };
    let scratch = crate::safepath::private_tmp("shk-poi-index")?;
    let index = scratch.join("index");
    let git = |args: &[&str]| -> Result<(), String> {
        let o = Command::new("git")
            .arg("-C")
            .arg(photon_tree)
            .env("GIT_INDEX_FILE", &index)
            .args(args)
            .output()
            .map_err(|e| format!("git: {e}"))?;
        if o.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
        }
    };
    let result = (|| -> Result<String, String> {
        if git(&["read-tree", &format!("origin/{branch}")]).is_err() {
            // no pristine ref to start from: nothing to choose between
            return Ok(DEFAULT.into());
        }
        if !crate::build::is_empty_patch(variant_patch) {
            git(&["apply", "--cached", &variant_patch.to_string_lossy()]).map_err(|e| {
                format!("{} does not apply to origin/{branch} of {}: {e}", variant_patch.display(), photon_tree.display())
            })?;
        }
        let copies = crate::specresolve::spec_copies_in_index(photon_tree, &index, "photon-os-installer")?;
        let dir = match copies.len() {
            0 => return Ok(DEFAULT.into()),
            1 => copies[0].clone(),
            _ => {
                let sub = subrelease.or_else(|| crate::specresolve::tree_subrelease(photon_tree)).ok_or_else(|| {
                    format!(
                        "{}: {} installer copies ({}) and no photon-subrelease to choose between them",
                        photon_tree.display(),
                        copies.len(),
                        copies.join(", ")
                    )
                })?;
                crate::specresolve::spec_dir_in_index(photon_tree, &index, "installer", "photon-os-installer", Some(sub))?
            }
        };
        Ok(format!("{dir}/photon-os-installer.spec"))
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// A preamble field of the pristine installer spec `spec`, reduced as [`field`] does.
fn pristine_field(photon_tree: &Path, spec: &str, key: &str) -> Option<String> {
    // the branch the tree tracks, from its build-config.json
    let branch = crate::specresolve::branch_of(photon_tree).ok()?;
    let out = Command::new("git")
        .args([
            "-C",
            photon_tree.to_str()?,
            "show",
            &format!("origin/{branch}:{spec}"),
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| field(&format!("+{l}"), &format!("+{key}")))
}

/// What is actually on the media.
///
/// Reads the ISO itself rather than any file written beside it: a sidecar
/// records what a build believed it produced, and the whole point of this gate
/// is that that belief is what needs checking.
pub fn installer_on_media(iso: &Path) -> Result<String, String> {
    let out = Command::new("xorriso")
        .args(["-osirrox", "on", "-indev"])
        .arg(iso)
        .args(["-find", "/RPMS", "-name", "photon-os-installer-*.rpm"])
        .output()
        .map_err(|e| format!("running xorriso: {e}"))?;
    // xorriso writes its banner and progress to stderr and exits 0 for an
    // empty result, so the exit code says nothing; parse stdout.
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some(i) = line.find("photon-os-installer-") {
            let name: String = line[i..]
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '\'' && *c != '"')
                .collect();
            if name.ends_with(".rpm") {
                return Ok(name);
            }
        }
    }
    Err(format!(
        "no photon-os-installer RPM found under /RPMS on {}",
        iso.display()
    ))
}

/// `release_bump`: Release increments applied after the variant patch - a
/// kernel profile's pins append installer patches, each bumping Release once.
/// `release_bump` counts only when the row's installer is the spec the pins
/// edit ([`crate::wrapper::render::INSTALLER_PIN_SPEC`]): a subrelease-90
/// row carries the SPECS/90 2.7 copy, which no pin touches.
pub fn gate(iso: &Path, variant_patch: &Path, photon_tree: &Path, subrelease: Option<u32>, release_bump: u32) -> Result<Gate, String> {
    let spec = installer_spec(photon_tree, variant_patch, subrelease)?;
    let expected = bump_release(&expected_installer_of(variant_patch, photon_tree, &spec)?, pin_bump(&spec, release_bump))?;
    let actual = installer_on_media(iso)?;
    let ok = actual.starts_with(&expected);
    Ok(Gate {
        expected,
        actual,
        ok,
    })
}

/// The Release bumps the kernel profile's installer pins add to `spec`.
fn pin_bump(spec: &str, release_bump: u32) -> u32 {
    if spec == crate::wrapper::render::INSTALLER_PIN_SPEC {
        release_bump
    } else {
        0
    }
}

/// `photon-os-installer-2.9-2` + 2 -> `photon-os-installer-2.9-4`.
pub fn bump_release(nevr: &str, by: u32) -> Result<String, String> {
    if by == 0 {
        return Ok(nevr.to_string());
    }
    let (head, rel) = nevr
        .rsplit_once('-')
        .ok_or_else(|| format!("'{nevr}' has no Release to bump"))?;
    let n: u32 = rel
        .parse()
        .map_err(|_| format!("'{nevr}': Release '{rel}' is not a number"))?;
    Ok(format!("{head}-{}", n + by))
}

/// Age of the ISO in seconds, refusing while it is younger than `min_age` or
/// while its size is still changing.
///
/// Finding #29: k09/k10 were started the same second a 3.9G ISO was moved into
/// the cache. vmrun exited non-zero, three vmware-vmx.exe processes stalled at
/// ~23MB and no VM powered on. Eight minutes later the identical file opened in
/// zero seconds. NTFS over drvfs is still settling; VMware cannot open the file
/// and reports it as a start failure.
///
/// The finding's own mitigation is a settle delay, so a caller may wait out
/// `Unsettled::Young` - announcing the measured age and the remaining seconds,
/// never pausing silently. `Growing` and `Unreadable` are not waited on:
/// something is writing the file, or it cannot be read at all.
pub fn settled(iso: &Path, min_age_secs: u64) -> Result<u64, Unsettled> {
    let meta = std::fs::metadata(iso)
        .map_err(|e| Unsettled::Unreadable(format!("{}: {e}", iso.display())))?;
    let mtime = meta
        .modified()
        .map_err(|e| Unsettled::Unreadable(format!("{}: no mtime: {e}", iso.display())))?;
    let age = std::time::SystemTime::now()
        .duration_since(mtime)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some(remaining) = remaining_settle(age, min_age_secs) {
        return Err(Unsettled::Young {
            path: iso.display().to_string(),
            age,
            remaining,
        });
    }
    let first = meta.len();
    std::thread::sleep(std::time::Duration::from_secs(1));
    let second = std::fs::metadata(iso).map(|m| m.len()).unwrap_or(first);
    if first != second {
        return Err(Unsettled::Growing {
            path: iso.display().to_string(),
            from: first,
            to: second,
        });
    }
    Ok(age)
}

/// Why an ISO is not yet safe to hand to VMware (finding #29).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unsettled {
    /// Written less than the minimum age ago; `remaining` seconds to go.
    Young {
        path: String,
        age: u64,
        remaining: u64,
    },
    /// Its size changed across a one-second sample: something is writing it.
    Growing { path: String, from: u64, to: u64 },
    /// Its metadata could not be read.
    Unreadable(String),
}

impl std::fmt::Display for Unsettled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unsettled::Young { path, age, remaining } => write!(
                f,
                "{path} was written {age}s ago; VMware cannot reliably open an ISO that is still \
                 settling (finding #29). Wait {remaining}s or pass --settle 0 if you know the file is quiet."
            ),
            Unsettled::Growing { path, from, to } => write!(
                f,
                "{path} is still growing ({from} -> {to} bytes in one second) - something is \
                 writing it now"
            ),
            Unsettled::Unreadable(why) => write!(f, "{why}"),
        }
    }
}

/// Seconds still to wait before an ISO of `age` reaches `min_age`, or `None`
/// once it has.
pub fn remaining_settle(age: u64, min_age: u64) -> Option<u64> {
    (age < min_age).then(|| min_age - age)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOP: &str = "SPECS/photon-os-installer/photon-os-installer.spec";
    const SR90: &str = "SPECS/90/photon-os-installer/photon-os-installer.spec";

    fn installer_spec_text(build_if: Option<&str>, ver: &str, rel: &str) -> String {
        let b = build_if.map(|b| format!("%global build_if %{{photon_subrelease}} {b}\n")).unwrap_or_default();
        format!("{b}Name: photon-os-installer\nVersion:       {ver}\nRelease:       {rel}%{{?dist}}\nSummary: installer\n")
    }

    /// A git tree with `files` committed; `origin` sets refs/remotes/origin/5.0
    /// to it (a kernel-profile build root may lack it), `sub` the
    /// build-config's photon-subrelease.
    fn repo(tag: &str, files: &[(&str, String)], origin: bool, sub: Option<&str>) -> std::path::PathBuf {
        let t = crate::safepath::test_base().join(format!("sharukhan-media-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        for (f, text) in files {
            std::fs::create_dir_all(t.join(f).parent().unwrap()).unwrap();
            std::fs::write(t.join(f), text).unwrap();
        }
        let sub = sub.map(|s| format!("\"photon-subrelease\": \"{s}\", ")).unwrap_or_default();
        std::fs::write(t.join("build-config.json"), format!("{{\"photon-branch\": \"5.0\", \"photon-build-param\": {{{sub}\"photon-dist-tag\": \".ph5\"}}}}\n")).unwrap();
        git(&t, &["init", "-q"]);
        git(&t, &["add", "-A"]);
        git(&t, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "base"]);
        if origin {
            git(&t, &["update-ref", "refs/remotes/origin/5.0", "HEAD"]);
        }
        t
    }

    fn git(t: &std::path::Path, a: &[&str]) -> String {
        let o = Command::new("git").arg("-C").arg(t).args(a).output().unwrap();
        assert!(o.status.success(), "{a:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    /// A real variant patch: `edits` (None deletes) as `git diff` writes
    /// them, the tree restored afterwards.
    fn variant(t: &std::path::Path, edits: &[(&str, Option<String>)]) -> std::path::PathBuf {
        for (f, text) in edits {
            match text {
                Some(x) => {
                    std::fs::create_dir_all(t.join(f).parent().unwrap()).unwrap();
                    std::fs::write(t.join(f), x).unwrap();
                }
                None => std::fs::remove_file(t.join(f)).unwrap(),
            }
        }
        git(t, &["add", "-A"]);
        let d = git(t, &["diff", "--cached"]);
        git(t, &["reset", "-q", "--hard"]);
        let p = t.join(".git/variant.patch");
        std::fs::write(&p, d).unwrap();
        p
    }

    /// 5.0's layout: 2.8 for >= 91, the 2.7 copy in SPECS/90 for <= 90.
    fn two_copies(tag: &str, origin: bool) -> std::path::PathBuf {
        repo(
            tag,
            &[(TOP, installer_spec_text(Some(">= 91"), "2.8", "2")), (SR90, installer_spec_text(Some("<= 90"), "2.7", "3.1.1"))],
            origin,
            Some("92"),
        )
    }

    /// 2026-09-26: latest bumped Version to 2.9 and kept Release 2, upstream
    /// 2.8 sat at Release 2 too, the Release line dropped out of the diff and
    /// both latest groups were refused while their media carried 2.9-2.
    #[test]
    fn a_version_bump_takes_an_unchanged_release_from_pristine() {
        let t = repo("verbump", &[(TOP, installer_spec_text(None, "2.8", "2"))], true, None);
        let p = variant(&t, &[(TOP, Some(installer_spec_text(None, "2.9", "2")))]);
        assert_eq!(expected_installer(&p, &t, None).unwrap(), "photon-os-installer-2.9-2");
        assert_eq!(bump_release("photon-os-installer-2.9-2", 2).unwrap(), "photon-os-installer-2.9-4");
        assert_eq!(bump_release("photon-os-installer-2.9-2", 0).unwrap(), "photon-os-installer-2.9-2");
        assert!(bump_release("photon-os-installer-2.9-x", 1).is_err());
        let _ = std::fs::remove_dir_all(&t);
    }

    /// Negative control: a patch that sets neither field would let upstream's
    /// own installer pass the gate, so it is still refused - and another
    /// spec's +Release: is not mistaken for the installer's.
    #[test]
    fn a_patch_that_sets_neither_field_is_still_refused() {
        let other = "SPECS/other/other.spec";
        let t = repo("neither", &[(TOP, installer_spec_text(None, "2.8", "2")), (other, "Release: 8%{?dist}\n".into())], true, None);
        let p = variant(&t, &[(other, Some("Release:       9%{?dist}\n".into()))]);
        assert!(expected_installer(&p, &t, None).unwrap_err().contains("does not set Release"));
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn a_release_bump_takes_version_from_pristine_as_before() {
        let t = repo("relbump", &[(TOP, installer_spec_text(None, "2.8", "2"))], true, None);
        let p = variant(&t, &[(TOP, Some(installer_spec_text(None, "2.8", "4")))]);
        assert_eq!(expected_installer(&p, &t, None).unwrap(), "photon-os-installer-2.8-4");
        let _ = std::fs::remove_dir_all(&t);
    }

    /// Gate 57 refused minimal/2.8/prebuilt/sr90 although its media carried
    /// exactly what the 2.8 variant builds at subrelease 90: the 2.7 copy in
    /// SPECS/90 at 2.7-3.1.2. The expectation follows the installer spec that
    /// builds at the row's subrelease.
    #[test]
    fn the_expected_installer_is_the_one_the_subrelease_builds() {
        let t = two_copies("sr", true);
        let p = variant(
            &t,
            &[(SR90, Some(installer_spec_text(Some("<= 90"), "2.7", "3.1.2"))), (TOP, Some(installer_spec_text(Some(">= 91"), "2.8", "4")))],
        );
        assert_eq!(expected_installer(&p, &t, Some(90)).unwrap(), "photon-os-installer-2.7-3.1.2");
        assert_eq!(expected_installer(&p, &t, Some(91)).unwrap(), "photon-os-installer-2.8-4");
        // no row subrelease: the tree's own (92)
        assert_eq!(expected_installer(&p, &t, None).unwrap(), "photon-os-installer-2.8-4");
        // negative control: a variant that leaves the 2.7 copy alone would let
        // upstream's 2.7 pass at 90, so it is refused rather than read as 2.8
        let only28 = variant(&t, &[(TOP, Some(installer_spec_text(Some(">= 91"), "2.8", "4")))]);
        let e = expected_installer(&only28, &t, Some(90)).unwrap_err();
        assert!(e.contains(SR90), "{e}");
        let _ = std::fs::remove_dir_all(&t);
    }

    /// The copy is chosen in the PATCHED tree: a variant that deletes the
    /// SPECS/90 copy and builds every subrelease from the unnumbered spec is
    /// answered from that spec at 90, not from a copy that no longer exists.
    #[test]
    fn a_variant_that_removes_a_copy_is_seen_as_the_build_sees_it() {
        let t = two_copies("moved", true);
        let p = variant(&t, &[(SR90, None), (TOP, Some(installer_spec_text(None, "2.8", "5")))]);
        assert_eq!(expected_installer(&p, &t, Some(90)).unwrap(), "photon-os-installer-2.8-5");
        // and one that ADDS a subrelease copy is answered from the new copy
        let t2 = repo("added", &[(TOP, installer_spec_text(Some(">= 91"), "2.8", "2"))], true, Some("92"));
        let p2 = variant(&t2, &[(SR90, Some(installer_spec_text(Some("<= 90"), "2.7", "9")))]);
        assert_eq!(expected_installer(&p2, &t2, Some(90)).unwrap(), "photon-os-installer-2.7-9");
        let _ = std::fs::remove_dir_all(&t);
        let _ = std::fs::remove_dir_all(&t2);
    }

    /// A kernel-profile build root without a fetched origin ref, or a
    /// build-config without a subrelease, kept the old answer: the subrelease
    /// is asked for only when it decides between copies.
    #[test]
    fn the_subrelease_is_needed_only_when_it_decides_between_copies() {
        // one copy, no subrelease anywhere: the unnumbered spec, as before
        let t = repo("onecopy", &[(TOP, installer_spec_text(None, "2.8", "2"))], true, None);
        let p = variant(&t, &[(TOP, Some(installer_spec_text(None, "2.8", "4")))]);
        assert_eq!(installer_spec(&t, &p, None).unwrap(), TOP);
        // no origin ref: nothing to choose between, the patch's own hunk answers
        let k = two_copies("noorigin", false);
        let pk = variant(&k, &[(TOP, Some(installer_spec_text(Some(">= 91"), "2.9", "1")))]);
        assert_eq!(expected_installer(&pk, &k, None).unwrap(), "photon-os-installer-2.9-1");
        // two copies and no subrelease known: refused, naming both
        let n = repo(
            "nosub",
            &[(TOP, installer_spec_text(Some(">= 91"), "2.8", "2")), (SR90, installer_spec_text(Some("<= 90"), "2.7", "3"))],
            true,
            None,
        );
        let pn = variant(&n, &[(TOP, Some(installer_spec_text(Some(">= 91"), "2.8", "4")))]);
        let e = installer_spec(&n, &pn, None).unwrap_err();
        assert!(e.contains("no photon-subrelease") && e.contains("SPECS/90/photon-os-installer"), "{e}");
        for d in [t, k, n] {
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    /// A kernel profile's installer pins edit only the unnumbered spec: their
    /// Release bumps do not apply to a subrelease-90 row's 2.7 copy.
    #[test]
    fn pin_bumps_count_only_for_the_spec_the_pins_edit() {
        assert_eq!(pin_bump(crate::wrapper::render::INSTALLER_PIN_SPEC, 2), 2);
        assert_eq!(pin_bump(SR90, 2), 0);
        let t = two_copies("pins", true);
        let p = variant(&t, &[(SR90, Some(installer_spec_text(Some("<= 90"), "2.7", "3.1.2")))]);
        assert_eq!(pin_bump(&installer_spec(&t, &p, Some(90)).unwrap(), 2), 0);
        assert_eq!(pin_bump(&installer_spec(&t, &p, Some(92)).unwrap(), 2), 2);
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn a_young_iso_reports_exactly_the_seconds_left() {
        assert_eq!(remaining_settle(10, 300), Some(290));
        assert_eq!(remaining_settle(0, 320), Some(320));
    }

    #[test]
    fn an_iso_at_or_past_the_minimum_age_needs_no_wait() {
        // negative control: without it a gate that always waits passes the test above
        assert_eq!(remaining_settle(300, 300), None);
        assert_eq!(remaining_settle(4000, 300), None);
        assert_eq!(remaining_settle(5, 0), None);
    }

    #[test]
    fn a_freshly_written_file_is_young_and_says_why() {
        let d = crate::safepath::test_base().join(format!("sk-media-young-{}", std::process::id()));
        std::fs::write(&d, b"iso").unwrap();
        let got = settled(&d, 300);
        let _ = std::fs::remove_file(&d);
        match got {
            Err(Unsettled::Young { age, remaining, .. }) => {
                assert!(age < 60, "age {age}");
                assert_eq!(age + remaining, 300);
            }
            other => panic!("expected Young, got {other:?}"),
        }
    }

    #[test]
    fn the_young_message_keeps_its_wording() {
        let m = Unsettled::Young {
            path: "/x/photon.iso".into(),
            age: 48,
            remaining: 272,
        }
        .to_string();
        assert_eq!(
            m,
            "/x/photon.iso was written 48s ago; VMware cannot reliably open an ISO that is still \
             settling (finding #29). Wait 272s or pass --settle 0 if you know the file is quiet."
        );
    }

    #[test]
    fn a_missing_iso_is_unreadable_not_young() {
        let got = settled(Path::new("/nonexistent/sharukhan/photon.iso"), 300);
        assert!(matches!(got, Err(Unsettled::Unreadable(_))), "{got:?}");
    }
}
