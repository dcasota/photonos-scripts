//! Before a cached ISO is reused: are its RPMs still what the stage's
//! records say they are?
//!
//! The input record (`inputs.txt`) names the trees, patches and composer an
//! ISO was built FROM. It cannot see a build that composed the right inputs
//! from a stale stage: on 2026-11-07 the systemd 262.2 port was amended at the
//! same NEVR, the stage kept the RPM built before the amend (the ledger did not
//! cover the port's own specs then), and the cached ISOs carried it under an
//! input record that matched. Two rules close that:
//!
//! 1. An RPM on the ISO whose file the stage still holds must be that build:
//!    byte for byte, or proven to carry the same content (see
//!    [`rpm_content_differs`]). One the stage no longer holds is not judged: a
//!    later build may legitimately have replaced it (phase B of a canister
//!    build swaps the kernels at another NEVR). A kernel RPM the stage holds
//!    for another canister class (the mode ledger says so) is judged against
//!    the copy kept aside for the ISO's own class, never against the other
//!    class's build.
//! 2. On a port build (`--systemd`), every RPM of a spec the port branch
//!    changes needs a ledger record equal to the hash of that spec directory as
//!    committed. No record means nothing proves the port's content was built.

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::config::Config;

/// The cache directory's proof that the file `photon.iso` resolves to was
/// hashed: `<size> <mtime ns> <sha256>` of the file as it was hashed.
pub const VERIFIED: &str = "photon.iso.verified";

/// Is the file `photon.iso` resolves to the ISO this entry recorded?
///
/// The cache links into the ISO store, and the store is a folder people
/// empty. A link whose file was removed dangles; a later build that stores
/// another ISO under the same name revives it with other content (2026-12-15:
/// a baseline ISO under a gated entry's name, tested as the gated media).
/// The recorded sha256 decides. Hashing a 4 GB ISO on drvfs takes a minute,
/// so a file whose size and mtime equal the last verified hash is not hashed
/// again: a file written since has another mtime.
pub fn iso_matches_record(dir: &Path) -> Result<(), String> {
    let rec = fs::read_to_string(dir.join("photon.iso.sha256"))
        .map_err(|e| format!("{}: {e}", dir.join("photon.iso.sha256").display()))?;
    let want = rec.split_whitespace().next().unwrap_or("").to_string();
    if want.len() != 64 {
        return Err(format!("{}/photon.iso.sha256 names no sha256", dir.display()));
    }
    let iso = fs::canonicalize(dir.join("photon.iso")).map_err(|e| format!("{}: {e}", dir.join("photon.iso").display()))?;
    let meta = fs::metadata(&iso).map_err(|e| format!("{}: {e}", iso.display()))?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
    let stamp = format!("{} {mtime}", meta.len());
    if let Ok(v) = fs::read_to_string(dir.join(VERIFIED)) {
        if v.trim() == format!("{stamp} {want}") {
            return Ok(());
        }
    }
    let have = crate::sha256::file(&iso).map_err(|e| format!("{}: {e}", iso.display()))?;
    if have != want {
        return Err(format!("{} is not the ISO this entry recorded (sha256 {}, recorded {})", iso.display(), &have[..16], &want[..16]));
    }
    let _ = fs::write(dir.join(VERIFIED), format!("{stamp} {want}\n"));
    Ok(())
}

/// The cache directory's record of the ISO's RPMs: first line `iso <sha256>`,
/// then `<arch>/<file>\t<sha256>` per RPM.
pub const MANIFEST: &str = "rpms.sha256";

/// The RPMs on `iso` with their sha256, read back from the ISO itself.
fn read_iso_rpms(iso: &Path, scratch: &Path) -> Result<Vec<(String, String)>, String> {
    let tmp = scratch.join(format!(".isorpms.{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let out = Command::new("xorriso")
        .args(["-osirrox", "on", "-indev"])
        .arg(iso)
        .args(["-extract", "/RPMS"])
        .arg(tmp.join("RPMS"))
        .output()
        .map_err(|e| format!("running xorriso: {e}"));
    let r = (|| {
        let out = out?;
        if !out.status.success() {
            return Err(format!("xorriso could not read /RPMS from {}: {}", iso.display(), String::from_utf8_lossy(&out.stderr).trim()));
        }
        let mut v = Vec::new();
        for f in crate::build::find_files_rec(&tmp.join("RPMS"), "", ".rpm") {
            let rel = f.strip_prefix(tmp.join("RPMS")).map_err(|e| e.to_string())?.to_string_lossy().into_owned();
            v.push((rel, crate::sha256::file(&f).map_err(|e| format!("{}: {e}", f.display()))?));
        }
        v.sort();
        if v.is_empty() {
            return Err(format!("{} carries no RPM under /RPMS", iso.display()));
        }
        Ok(v)
    })();
    let _ = fs::remove_dir_all(&tmp);
    r
}

fn parse_manifest(text: &str, iso_sha: &str) -> Option<Vec<(String, String)>> {
    let mut lines = text.lines();
    if lines.next()? != format!("iso {iso_sha}") {
        return None;
    }
    let v: Vec<(String, String)> = lines.filter_map(|l| l.split_once('\t')).map(|(a, b)| (a.to_string(), b.to_string())).collect();
    (!v.is_empty()).then_some(v)
}

/// The manifest of the cached ISO in `dir`, made from the ISO on first use.
fn manifest(dir: &Path, scratch: &Path) -> Result<Vec<(String, String)>, String> {
    let iso_sha = fs::read_to_string(dir.join("photon.iso.sha256"))
        .map_err(|e| format!("{}: {e}", dir.join("photon.iso.sha256").display()))?
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string();
    if iso_sha.len() != 64 {
        return Err(format!("{}/photon.iso.sha256 names no sha256", dir.display()));
    }
    if let Some(v) = fs::read_to_string(dir.join(MANIFEST)).ok().and_then(|t| parse_manifest(&t, &iso_sha)) {
        return Ok(v);
    }
    let iso = fs::canonicalize(dir.join("photon.iso")).map_err(|e| format!("{}: {e}", dir.join("photon.iso").display()))?;
    let v = read_iso_rpms(&iso, scratch)?;
    let mut text = format!("iso {iso_sha}\n");
    for (f, s) in &v {
        text.push_str(&format!("{f}\t{s}\n"));
    }
    fs::write(dir.join(MANIFEST), text).map_err(|e| format!("{}: {e}", dir.join(MANIFEST).display()))?;
    Ok(v)
}

/// Rule 1: the first ISO RPM that differs from the stage's file of that name.
///
/// `judge` is asked about every RPM whose bytes differ from the stage's file:
/// `(relative path, stage file, sha256 on the ISO)`. It returns None when the
/// difference is proven harmless, otherwise why the ISO is stale.
pub fn differs_from_stage(
    rpms: &[(String, String)],
    stage_rpms: &Path,
    judge: &mut dyn FnMut(&str, &Path, &str) -> Result<Option<String>, String>,
) -> Result<Option<String>, String> {
    for (rel, sha) in rpms {
        let s = stage_rpms.join(rel);
        if !s.is_file() {
            continue;
        }
        let now = crate::sha256::file(&s).map_err(|e| format!("{}: {e}", s.display()))?;
        if &now != sha {
            if let Some(why) = judge(rel, &s, sha)? {
                return Ok(Some(why));
            }
        }
    }
    Ok(None)
}

/// The header query that decides whether two builds of one NEVR carry the
/// same content. Left out on purpose: build time and host, signatures and
/// header/payload digests, file mtimes - what every rebuild changes.
const RPM_CONTENT_QUERY: &str = "N %{NAME} %{EPOCH} %{VERSION} %{RELEASE} %{ARCH}\n\
[R %{REQUIREFLAGS} %{REQUIRENAME} %{REQUIREVERSION}\n]\
[P %{PROVIDEFLAGS} %{PROVIDENAME} %{PROVIDEVERSION}\n]\
[C %{CONFLICTFLAGS} %{CONFLICTNAME} %{CONFLICTVERSION}\n]\
[O %{OBSOLETEFLAGS} %{OBSOLETENAME} %{OBSOLETEVERSION}\n]\
[W %{RECOMMENDNAME} %{RECOMMENDVERSION}\n][W %{SUGGESTNAME}\n][W %{SUPPLEMENTNAME}\n][W %{ENHANCENAME}\n]\
S prein %{PREINPROG}\n%{PREIN}\nS postin %{POSTINPROG}\n%{POSTIN}\n\
S preun %{PREUNPROG}\n%{PREUN}\nS postun %{POSTUNPROG}\n%{POSTUN}\n\
S pretrans %{PRETRANS}\nS posttrans %{POSTTRANS}\n\
[T %{TRIGGERFLAGS} %{TRIGGERNAME} %{TRIGGERVERSION}\n][TS %{TRIGGERSCRIPTPROG} %{TRIGGERSCRIPTS}\n]\
[F %{FILENAMES}\t%{FILEMODES}\t%{FILEUSERNAME}\t%{FILEGROUPNAME}\t%{FILEFLAGS}\t%{FILESIZES}\t%{FILELINKTOS}\t%{FILECAPS}\t%{FILEDIGESTS}\n]";

fn rpm_content(rpm: &Path) -> Result<String, String> {
    let o = Command::new("rpm")
        .args(["-qp", "--nosignature", "--nodigest", "--qf", RPM_CONTENT_QUERY])
        .arg(rpm)
        .env("LC_ALL", "C")
        .output()
        .map_err(|e| format!("running rpm: {e}"))?;
    if !o.status.success() {
        return Err(format!("rpm -qp {}: {}", rpm.display(), String::from_utf8_lossy(&o.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// One `F` line of [`RPM_CONTENT_QUERY`]: path, then everything but the
/// digest, then the digest.
fn split_file_line(l: &str) -> Option<(&str, &str, &str)> {
    let body = l.strip_prefix("F ")?;
    let (path, rest) = body.split_once('\t')?;
    let (meta, digest) = rest.rsplit_once('\t')?;
    Some((path, meta, digest))
}

/// Paths whose digest alone differs, or why the two queries differ otherwise.
fn content_diff(a: &str, b: &str) -> Result<Vec<String>, String> {
    let files = |t: &str| -> Vec<String> { t.lines().filter(|l| l.starts_with("F ")).map(str::to_string).collect() };
    let rest = |t: &str| -> Vec<String> { t.lines().filter(|l| !l.starts_with("F ")).map(str::to_string).collect() };
    if rest(a) != rest(b) {
        let first = rest(a).into_iter().zip(rest(b)).find(|(x, y)| x != y).map(|(x, _)| x).unwrap_or_else(|| "header line count".into());
        return Err(format!("the headers differ ({})", first.chars().take(80).collect::<String>()));
    }
    let (fa, fb) = (files(a), files(b));
    if fa.len() != fb.len() {
        return Err(format!("the file lists differ ({} vs {} files)", fa.len(), fb.len()));
    }
    let mut digest_only = Vec::new();
    for (x, y) in fa.iter().zip(&fb) {
        if x == y {
            continue;
        }
        match (split_file_line(x), split_file_line(y)) {
            (Some((px, mx, _)), Some((py, my, _))) if px == py && mx == my => digest_only.push(px.to_string()),
            (Some((px, _, _)), _) => return Err(format!("{px} differs in more than its content")),
            _ => return Err("a file line cannot be read".into()),
        }
    }
    Ok(digest_only)
}

/// Is `path` a CPython bytecode file? Only those may differ in bytes and
/// still be the same build: py_compile writes the source's mtime into them.
fn is_pyc(path: &str) -> bool {
    path.ends_with(".pyc") && path.contains("/__pycache__/")
}

/// Two .pyc files that differ only in the timestamp header carry the same
/// code. PEP 552 header: magic (4), flags (4), then source mtime (4) and
/// source size (4) when flags is 0. A hash-based pyc (flags != 0) stores the
/// source hash there instead, which must not differ, so it is compared whole.
pub fn pyc_same_code(a: &[u8], b: &[u8]) -> bool {
    if a.len() < 16 || b.len() < 16 || a[..8] != b[..8] {
        return false;
    }
    let flags = u32::from_le_bytes([a[4], a[5], a[6], a[7]]);
    if flags != 0 {
        return a == b;
    }
    a[12..16] == b[12..16] && a[16..] == b[16..]
}

/// Extract `paths` from `rpm` into `dest`.
fn extract_files(rpm: &Path, paths: &[String], dest: &Path) -> Result<(), String> {
    for p in paths {
        if p.contains(['*', '?', '[', '\\']) || !p.starts_with('/') {
            return Err(format!("{p}: cannot be extracted by name"));
        }
    }
    fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let mut r2c = Command::new("rpm2cpio").arg(rpm).stdout(std::process::Stdio::piped()).spawn().map_err(|e| format!("running rpm2cpio: {e}"))?;
    let Some(pipe) = r2c.stdout.take() else {
        let _ = r2c.kill();
        let _ = r2c.wait();
        return Err("rpm2cpio has no stdout".into());
    };
    let o = Command::new("cpio")
        .args(["-idm", "--quiet", "--no-absolute-filenames"])
        .args(paths.iter().map(|p| format!(".{p}")))
        .current_dir(dest)
        .stdin(pipe)
        .output();
    // always reaped, whatever cpio did
    let r2c_ok = r2c.wait().map(|s| s.success()).unwrap_or(false);
    let o = o.map_err(|e| format!("running cpio: {e}"))?;
    if !r2c_ok {
        return Err(format!("rpm2cpio could not read {}", rpm.display()));
    }
    if !o.status.success() {
        return Err(format!("cpio from {}: {}", rpm.display(), String::from_utf8_lossy(&o.stderr).trim()));
    }
    Ok(())
}

/// None when two builds of one NEVR carry the same content, otherwise what
/// differs.
///
/// Same content means: every header field a package manager or the ISO acts
/// on (dependencies, scriptlets, triggers, the file list with modes, owners,
/// flags, sizes, link targets, capabilities and digests) is identical, except
/// the digests of .pyc files whose code is identical ([`pyc_same_code`]).
/// A rebuild of an unchanged pure-Python package (photon-os-installer, purged
/// and rebuilt before every ISO build) differs from its predecessor only so;
/// a rebuild from changed sources - the 2026-11-07 systemd amend - changes the
/// digest of a non-.pyc file and stays stale.
pub fn rpm_content_differs(a: &Path, b: &Path, scratch: &Path) -> Result<Option<String>, String> {
    let digest_only = match content_diff(&rpm_content(a)?, &rpm_content(b)?) {
        Ok(v) => v,
        Err(why) => return Ok(Some(why)),
    };
    if let Some(p) = digest_only.iter().find(|p| !is_pyc(p)) {
        return Ok(Some(format!("{p} has other content")));
    }
    if digest_only.is_empty() {
        return Ok(None);
    }
    let tmp = scratch.join(format!(".rpmcmp.{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let r = (|| {
        extract_files(a, &digest_only, &tmp.join("a"))?;
        extract_files(b, &digest_only, &tmp.join("b"))?;
        for p in &digest_only {
            let rd = |side: &str| fs::read(tmp.join(side).join(&p[1..])).map_err(|e| format!("{p} ({side}): {e}"));
            if !pyc_same_code(&rd("a")?, &rd("b")?) {
                return Ok(Some(format!("{p} carries other bytecode")));
            }
        }
        Ok(None)
    })();
    let _ = fs::remove_dir_all(&tmp);
    r
}

/// Extract one RPM from an ISO's /RPMS.
fn extract_iso_rpm(iso: &Path, rel: &str, dest: &Path) -> Result<(), String> {
    let out = Command::new("xorriso")
        .args(["-osirrox", "on", "-indev"])
        .arg(iso)
        .args(["-extract", &format!("/RPMS/{rel}")])
        .arg(dest)
        .output()
        .map_err(|e| format!("running xorriso: {e}"))?;
    if !out.status.success() || !dest.is_file() {
        return Err(format!("xorriso could not read /RPMS/{rel} from {}: {}", iso.display(), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(())
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let o = Command::new("git").args(args).current_dir(dir).output().map_err(|e| format!("running git: {e}"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    } else {
        Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim()))
    }
}

/// The spec directories `tip` changes against `base`, minus those `variant`
/// (a variant patch's text) also changes: their built content is the patched
/// one, which the input record's patch hash already pins.
pub fn port_spec_dirs(tree: &Path, base: &str, tip: &str, variant: &str) -> Result<Vec<String>, String> {
    let mb = git(tree, &["merge-base", base, tip])?;
    let names = git(tree, &["diff", "--name-only", mb.trim(), tip, "--", "SPECS"])?;
    let patched: Vec<String> = variant
        .lines()
        .filter_map(|l| l.strip_prefix("+++ b/").or_else(|| l.strip_prefix("--- a/")))
        .filter_map(|p| p.split_whitespace().next())
        .filter_map(|p| p.rsplit_once('/').map(|(d, _)| d.to_string()))
        .collect();
    let mut dirs: Vec<String> = names
        .lines()
        .filter_map(|p| p.trim().rsplit_once('/').map(|(d, _)| d.to_string()))
        .filter(|d| d != "SPECS" && !patched.contains(d))
        .collect();
    dirs.sort();
    dirs.dedup();
    Ok(dirs)
}

/// Rule 2 for one port spec directory, `dir` holding its committed content:
/// the first ISO RPM of a spec there whose NEVR the ledger does not record as
/// built from exactly this content.
pub fn port_rpm_unrecorded(
    dir: &Path,
    rel_dir: &str,
    sub: Option<u32>,
    rpms: &[(String, String)],
    ledger: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    let now = crate::buildexec::spec_dir_hash(dir)?;
    let mut specs: Vec<String> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".spec"))
        .collect();
    specs.sort();
    for spec in specs {
        let Some(text) = crate::specresolve::resolve(&crate::specresolve::dir_reader(dir), &spec, sub) else { continue };
        let Some(fams) = crate::buildexec::spec_families_text(&text) else { continue };
        let rel = text
            .lines()
            .find(|l| l.starts_with("Release:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .map(|v| v.split('%').next().unwrap_or("").to_string())
            .unwrap_or_default();
        let key = format!("{}-{}-{}", fams.name, fams.version, rel);
        let on_iso = rpms.iter().find(|(f, _)| {
            let file = f.rsplit('/').next().unwrap_or("");
            crate::buildexec::parse_rpm_name(file).is_some_and(|(p, v, r)| fams.families.contains(&p) && v == fams.version && r.split(".ph").next() == Some(rel.as_str()))
        });
        let Some((f, _)) = on_iso else { continue };
        match ledger.get(&key) {
            Some(h) if *h == now => {}
            Some(_) => return Some(format!("{f} on the ISO: the stage's ledger records {key} as built from other content than {rel_dir} has now")),
            None => return Some(format!("{f} on the ISO: the stage's ledger has no record that {key} was built from {rel_dir} as committed")),
        }
    }
    None
}

/// Rule 1's judgement of one ISO RPM whose bytes differ from the stage's file.
///
/// - A kernel the mode ledger records for another canister class is not this
///   ISO's kernel: it is judged against the copy kept aside for `class`
///   ([`crate::kernelslot::kept_aside_sha`]); with none kept aside, it is not
///   judged, as if the stage no longer held it.
/// - Anything else is extracted from the ISO and compared by content.
fn judge_rpm(
    iso: &Path,
    class: &str,
    ledger: &std::collections::BTreeMap<String, (String, String)>,
    store_root: &Path,
    scratch: &Path,
    rel: &str,
    stage_file: &Path,
    iso_sha: &str,
) -> Result<Option<String>, String> {
    if let Some((c, _)) = ledger.get(rel) {
        if crate::kernelslot::class_of(c) != class {
            return Ok(match crate::kernelslot::kept_aside_sha(store_root, class, rel) {
                None => None,
                Some(h) if h == iso_sha => None,
                Some(_) => Some(format!("{rel} on the ISO differs from the {class} kernel kept aside for it (rebuilt since)")),
            });
        }
    }
    let tmp = scratch.join(format!(".isorpm.{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let one = tmp.join("iso.rpm");
    let r = extract_iso_rpm(iso, rel, &one).and_then(|_| {
        let got = crate::sha256::file(&one).map_err(|e| format!("{}: {e}", one.display()))?;
        if got != iso_sha {
            return Err(format!("{rel} read back from the ISO does not match its manifest"));
        }
        rpm_content_differs(&one, stage_file, &tmp)
    });
    let _ = fs::remove_dir_all(&tmp);
    Ok(match r {
        Ok(None) => None,
        Ok(Some(d)) => Some(format!("{rel} on the ISO differs from the stage's (rebuilt at the same NEVR since: {d})")),
        Err(e) => Some(format!("{rel} on the ISO differs from the stage's and cannot be compared by content ({e})")),
    })
}

/// Both rules for the cached ISO in `dir`, built in canister mode `canister`.
/// None: it may be reused.
pub fn cached_rpms_differ(cfg: &Config, variant_patch: &Path, dir: &Path, canister: &str) -> Option<String> {
    let rpms = match manifest(dir, &cfg.work) {
        Ok(v) => v,
        Err(e) => return Some(format!("its RPMs cannot be read back ({e})")),
    };
    let stage = cfg.photon_tree.join("stage");
    let iso = match fs::canonicalize(dir.join("photon.iso")) {
        Ok(p) => p,
        Err(e) => return Some(format!("{}: {e}", dir.join("photon.iso").display())),
    };
    let ledger = crate::kernelslot::parse_ledger(&fs::read_to_string(stage.join(crate::kernelslot::MODE_LEDGER)).unwrap_or_default());
    let store_root = crate::kernelslot::store_root(cfg.photon_tree.parent().unwrap_or(Path::new("/")), &cfg.release);
    let class = crate::kernelslot::class_of(canister).to_string();
    let mut judge = |rel: &str, s: &Path, sha: &str| judge_rpm(&iso, &class, &ledger, &store_root, &cfg.work, rel, s, sha);
    match differs_from_stage(&rpms, &stage.join("RPMS"), &mut judge) {
        Ok(Some(why)) => return Some(why),
        Ok(None) => {}
        Err(e) => return Some(format!("the stage cannot be compared ({e})")),
    }
    let Some(s) = &cfg.systemd else { return None };
    let variant = fs::read_to_string(variant_patch).unwrap_or_default();
    let tip = format!("origin/{}", cfg.release);
    let dirs = match port_spec_dirs(&cfg.photon_tree, &format!("origin/{}", s.base_release), &tip, &variant) {
        Ok(d) => d,
        Err(e) => return Some(format!("the port's own specs cannot be listed ({e})")),
    };
    let ledger = crate::buildexec::parse_ledger(&fs::read_to_string(stage.join(crate::buildexec::BUILT_FROM_LEDGER)).unwrap_or_default());
    let sub = crate::specresolve::tree_subrelease(&cfg.photon_tree);
    for d in dirs {
        let tmp = cfg.work.join(format!(".portspec.{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        if let Err(e) = fs::create_dir_all(&tmp) {
            return Some(format!("{}: {e}", tmp.display()));
        }
        let r = (|| -> Result<Option<String>, String> {
            let ar = Command::new("git")
                .args(["archive", "--format=tar", &tip, "--", &d])
                .current_dir(&cfg.photon_tree)
                .output()
                .map_err(|e| format!("running git archive: {e}"))?;
            if !ar.status.success() {
                return Err(format!("git archive {tip} {d}: {}", String::from_utf8_lossy(&ar.stderr).trim()));
            }
            let mut tar = Command::new("tar")
                .args(["-x", "-C"])
                .arg(&tmp)
                .stdin(std::process::Stdio::piped())
                .spawn()
                .map_err(|e| format!("running tar: {e}"))?;
            {
                use std::io::Write;
                tar.stdin.take().ok_or("tar has no stdin")?.write_all(&ar.stdout).map_err(|e| e.to_string())?;
            }
            if !tar.wait().map_err(|e| e.to_string())?.success() {
                return Err(format!("extracting {d} from {tip} failed"));
            }
            Ok(port_rpm_unrecorded(&tmp.join(&d), &d, sub, &rpms, &ledger))
        })();
        let _ = fs::remove_dir_all(&tmp);
        match r {
            Ok(Some(why)) => return Some(why),
            Ok(None) => {}
            Err(e) => return Some(format!("the port's content of {d} cannot be read ({e})")),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_cache_entry_is_used_only_with_the_iso_it_recorded() {
        use std::os::unix::fs::symlink;
        let d = crate::safepath::test_base().join(format!("shk-isorec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let (entry, store) = (d.join("entry"), d.join("store"));
        fs::create_dir_all(&entry).unwrap();
        fs::create_dir_all(&store).unwrap();
        let iso = store.join("x__a.iso");
        fs::write(&iso, "gated").unwrap();
        symlink(&iso, entry.join("a.iso")).unwrap();
        symlink("a.iso", entry.join("photon.iso")).unwrap();
        fs::write(entry.join("photon.iso.sha256"), format!("{}\n", crate::sha256::bytes(b"gated"))).unwrap();
        iso_matches_record(&entry).unwrap();
        assert!(entry.join(VERIFIED).is_file(), "the hash is remembered");
        iso_matches_record(&entry).unwrap();
        // the store was emptied: the link dangles
        fs::remove_file(&iso).unwrap();
        assert!(iso_matches_record(&entry).is_err());
        // another build revives the name with other content
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&iso, "baseline").unwrap();
        let e = iso_matches_record(&entry).unwrap_err();
        assert!(e.contains("is not the ISO this entry recorded"), "{e}");
        // no record: never trusted
        fs::remove_file(entry.join("photon.iso.sha256")).unwrap();
        assert!(iso_matches_record(&entry).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    use super::*;

    #[test]
    fn a_manifest_belongs_to_one_iso() {
        let t = "iso aaa\nx86_64/a-1-1.ph5.x86_64.rpm\th1\n";
        assert_eq!(parse_manifest(t, "aaa").unwrap(), vec![("x86_64/a-1-1.ph5.x86_64.rpm".to_string(), "h1".to_string())]);
        assert!(parse_manifest(t, "bbb").is_none(), "another ISO's manifest is never reused");
    }

    #[test]
    fn an_iso_rpm_must_be_the_stages_file_where_the_stage_still_has_it() {
        let d = crate::safepath::test_base().join(format!("shk-cachechk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("x86_64")).unwrap();
        fs::write(d.join("x86_64/systemd-262.2-1.ph5.x86_64.rpm"), "new").unwrap();
        let old = crate::sha256::bytes(b"old");
        let new = crate::sha256::bytes(b"new");
        let rpms = |s: &str| vec![("x86_64/systemd-262.2-1.ph5.x86_64.rpm".to_string(), s.to_string()), ("x86_64/linux-6.12.115-2.ph5.x86_64.rpm".to_string(), "k".to_string())];
        let mut stale = |rel: &str, _: &Path, _: &str| Ok(Some(format!("{rel} differs")));
        assert!(differs_from_stage(&rpms(&old), &d, &mut stale).unwrap().unwrap().contains("systemd-262.2-1"));
        assert_eq!(differs_from_stage(&rpms(&new), &d, &mut stale).unwrap(), None, "a kernel the stage replaced is not judged");
        let mut same = |_: &str, _: &Path, _: &str| Ok(None);
        assert_eq!(differs_from_stage(&rpms(&old), &d, &mut same).unwrap(), None, "a difference the judge proves harmless is accepted");
        let _ = fs::remove_dir_all(&d);
    }

    fn pyc(flags: u32, mtime: u32, body: &[u8]) -> Vec<u8> {
        let mut v = vec![0xcb, 0x0d, 0x0d, 0x0a];
        v.extend(flags.to_le_bytes());
        v.extend(mtime.to_le_bytes());
        v.extend(7u32.to_le_bytes());
        v.extend(body);
        v
    }

    #[test]
    fn a_pyc_differing_only_in_its_source_mtime_carries_the_same_code() {
        assert!(pyc_same_code(&pyc(0, 1, b"code"), &pyc(0, 2, b"code")));
        assert!(!pyc_same_code(&pyc(0, 1, b"code"), &pyc(0, 1, b"edoc")), "other bytecode");
        assert!(!pyc_same_code(&pyc(1, 1, b"code"), &pyc(1, 2, b"code")), "a hash-based pyc's header is its source hash");
        assert!(!pyc_same_code(&pyc(0, 1, b"code"), &pyc(1, 1, b"code")), "other flags");
        let mut other_size = pyc(0, 1, b"code");
        other_size[12] = 9;
        assert!(!pyc_same_code(&pyc(0, 1, b"code"), &other_size), "other source size");
        assert!(!pyc_same_code(b"short", b"short"));
    }

    #[test]
    fn only_digests_of_otherwise_equal_files_are_returned() {
        let h = "N a 0 1 1 noarch\nR 0 b \n";
        let f = |d: &str| format!("{h}F /x.py\t33188\troot\troot\t0\t3\t\t\t{d}\n");
        assert_eq!(content_diff(&f("aa"), &f("aa")).unwrap(), Vec::<String>::new());
        assert_eq!(content_diff(&f("aa"), &f("bb")).unwrap(), vec!["/x.py".to_string()]);
        let other_mode = f("aa").replace("33188", "33261");
        assert!(content_diff(&f("aa"), &other_mode).unwrap_err().contains("more than its content"));
        let other_req = f("aa").replace("R 0 b", "R 0 c");
        assert!(content_diff(&f("aa"), &other_req).unwrap_err().contains("headers differ"));
        assert!(content_diff(&f("aa"), h).unwrap_err().contains("file lists differ"));
    }

    /// Builds a noarch RPM shipping `/usr/lib/t/m.py` with `src`, its
    /// bytecode compiled at `mtime`, and a %post of `post`. None without
    /// rpmbuild/python3 on the host.
    fn build_rpm(base: &Path, tag: &str, src: &str, mtime: i64, post: &str) -> Option<std::path::PathBuf> {
        for tool in ["rpmbuild", "python3", "rpm2cpio", "cpio"] {
            if Command::new("sh").args(["-c", &format!("command -v {tool}")]).output().ok()?.stdout.is_empty() {
                return None;
            }
        }
        let top = base.join(tag);
        let _ = fs::remove_dir_all(&top);
        fs::create_dir_all(top.join("SPECS")).unwrap();
        let spec = format!(
            "Name: t\nVersion: 1\nRelease: 1\nSummary: t\nLicense: MIT\nBuildArch: noarch\n\
%description\nt\n%install\nmkdir -p %{{buildroot}}/usr/lib/t\n\
printf '%s' '{src}' > %{{buildroot}}/usr/lib/t/m.py\n\
touch -d @{mtime} %{{buildroot}}/usr/lib/t/m.py\n\
python3 -c 'import py_compile; py_compile.compile(\"%{{buildroot}}/usr/lib/t/m.py\", dfile=\"/usr/lib/t/m.py\", invalidation_mode=py_compile.PycInvalidationMode.TIMESTAMP)'\n\
%post\n{post}\n%files\n/usr/lib/t\n"
        );
        fs::write(top.join("SPECS/t.spec"), spec).unwrap();
        let o = Command::new("rpmbuild")
            .args(["-bb", "--define", &format!("_topdir {}", top.display()), "--define", "__brp_python_bytecompile %{nil}", "--define", "_build_id_links none"])
            .arg(top.join("SPECS/t.spec"))
            .env_remove("SOURCE_DATE_EPOCH")
            .output()
            .unwrap();
        assert!(o.status.success(), "rpmbuild: {}", String::from_utf8_lossy(&o.stderr));
        Some(top.join("RPMS/noarch/t-1-1.noarch.rpm"))
    }

    #[test]
    fn a_rebuild_differing_only_in_bytecode_timestamps_is_the_same_content() {
        let d = crate::safepath::test_base().join(format!("shk-rpmeq-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let Some(a) = build_rpm(&d, "a", "x = 1", 1_000_000, "true") else { return };
        let b = build_rpm(&d, "b", "x = 1", 2_000_000, "true").unwrap();
        assert_ne!(crate::sha256::file(&a).unwrap(), crate::sha256::file(&b).unwrap(), "the rebuild has other bytes");
        assert_eq!(rpm_content_differs(&a, &b, &d).unwrap(), None);
        // the 2026-11-07 case: other source at the same NEVR stays stale
        let c = build_rpm(&d, "c", "x = 2", 1_000_000, "true").unwrap();
        let why = rpm_content_differs(&a, &c, &d).unwrap().unwrap();
        assert!(why.contains("/usr/lib/t/m.py"), "{why}");
        // a scriptlet is content too
        let e = build_rpm(&d, "e", "x = 1", 1_000_000, "echo changed").unwrap();
        assert!(rpm_content_differs(&a, &e, &d).unwrap().unwrap().contains("headers differ"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_kernel_of_another_class_is_judged_against_its_own_class_copy() {
        let d = crate::safepath::test_base().join(format!("shk-kclass-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let rel = "x86_64/linux-6.12.1-1.ph5.x86_64.rpm";
        let root = d.join("store");
        let entry = root.join("equivalent/equivalent-b/k1");
        fs::create_dir_all(entry.join("rpms/x86_64")).unwrap();
        fs::write(entry.join("rpms").join(rel), "eq").unwrap();
        fs::write(entry.join("manifest.tsv"), format!("{rel}\t{}\n", crate::sha256::bytes(b"eq"))).unwrap();
        assert_eq!(crate::kernelslot::kept_aside_sha(&root, "equivalent", rel), Some(crate::sha256::bytes(b"eq")));
        assert_eq!(crate::kernelslot::kept_aside_sha(&root, "prebuilt", rel), None, "nothing parked");
        let mut ledger = std::collections::BTreeMap::new();
        ledger.insert(rel.to_string(), ("prebuilt".to_string(), "-".to_string()));
        let iso = d.join("none.iso");
        let stage_file = d.join("stage.rpm");
        let j = |sha: &str| judge_rpm(&iso, "equivalent", &ledger, &root, &d, rel, &stage_file, sha).unwrap();
        assert_eq!(j(&crate::sha256::bytes(b"eq")), None, "equals its own class's copy");
        assert!(j(&crate::sha256::bytes(b"old")).unwrap().contains("kept aside"));
        // a prebuilt ISO with no parked copy: not judged
        ledger.insert(rel.to_string(), ("equivalent".to_string(), "k1".to_string()));
        assert_eq!(judge_rpm(&iso, "prebuilt", &ledger, &root, &d, rel, &stage_file, "x").unwrap(), None);
        // same class: compared by content; an unreadable ISO is stale, never accepted
        ledger.insert(rel.to_string(), ("prebuilt".to_string(), "-".to_string()));
        assert!(judge_rpm(&iso, "prebuilt", &ledger, &root, &d, rel, &stage_file, "x").unwrap().unwrap().contains("cannot be compared"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_port_rpm_needs_a_record_of_the_committed_content() {
        let d = crate::safepath::test_base().join(format!("shk-portrec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("SPECS/systemd")).unwrap();
        fs::write(d.join("build-config.json"), r#"{"photon-build-param": {"photon-subrelease": "92"}}"#).unwrap();
        let dir = d.join("SPECS/systemd");
        fs::write(dir.join("systemd.spec"), "Name: systemd\nVersion: 262.2\nRelease: 1%{?dist}\n%package udev\nSummary: u\n%description udev\nu\n").unwrap();
        let rpms = vec![("x86_64/systemd-udev-262.2-1.ph5.x86_64.rpm".to_string(), "h".to_string())];
        let mut ledger = std::collections::BTreeMap::new();
        assert!(port_rpm_unrecorded(&dir, "SPECS/systemd", Some(92), &rpms, &ledger).unwrap().contains("no record"));
        ledger.insert("systemd-262.2-1".to_string(), "other".to_string());
        assert!(port_rpm_unrecorded(&dir, "SPECS/systemd", Some(92), &rpms, &ledger).unwrap().contains("other content"));
        ledger.insert("systemd-262.2-1".to_string(), crate::buildexec::spec_dir_hash(&dir).unwrap());
        assert_eq!(port_rpm_unrecorded(&dir, "SPECS/systemd", Some(92), &rpms, &ledger), None);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_spec_the_variant_patch_changes_is_not_a_port_spec_here() {
        let d = crate::safepath::test_base().join(format!("shk-portdirs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("SPECS/systemd")).unwrap();
        fs::create_dir_all(d.join("SPECS/rsyslog")).unwrap();
        let g = |a: &[&str]| assert!(Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(a).current_dir(&d).status().unwrap().success());
        g(&["init", "-q", "-b", "5.0"]);
        fs::write(d.join("SPECS/systemd/systemd.spec"), "a\n").unwrap();
        fs::write(d.join("SPECS/rsyslog/rsyslog.spec"), "a\n").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-qm", "b"]);
        g(&["checkout", "-qb", "port"]);
        fs::write(d.join("SPECS/systemd/systemd.spec"), "b\n").unwrap();
        fs::write(d.join("SPECS/rsyslog/rsyslog.spec"), "b\n").unwrap();
        g(&["commit", "-qam", "p"]);
        let variant = "--- a/SPECS/rsyslog/rsyslog.spec\n+++ b/SPECS/rsyslog/rsyslog.spec\n";
        assert_eq!(port_spec_dirs(&d, "5.0", "port", variant).unwrap(), vec!["SPECS/systemd".to_string()]);
        let _ = fs::remove_dir_all(&d);
    }
}
