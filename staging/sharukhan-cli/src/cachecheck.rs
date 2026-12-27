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

/// Rule 1's question about one RPM: `(relative path, stage file, sha256 on
/// the ISO)` -> None when proven harmless, otherwise why the ISO is stale.
pub type Judge<'a> = dyn FnMut(&str, &Path, &str) -> Result<Option<String>, String> + 'a;

/// Rule 1: the first ISO RPM that differs from the stage's file of that name.
///
/// `judge` is asked about every RPM whose bytes differ from the stage's file:
/// `(relative path, stage file, sha256 on the ISO)`. It returns None when the
/// difference is proven harmless, otherwise why the ISO is stale.
pub fn differs_from_stage(
    rpms: &[(String, String)],
    stage_rpms: &Path,
    judge: &mut Judge,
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

/// Header tags every rebuild of unchanged sources changes, left out of the
/// comparison. Everything else rpm stores - dependencies of every kind and
/// their flags, scriptlets with their programs and flags, triggers and file
/// triggers, the file list with modes, owners, sizes, inodes (hard links),
/// rdevs, flags, verify flags, langs, caps, colours, classes and digests - must
/// be identical. File mtimes are left out as a whole: a rebuild stamps every
/// file anew (121 of 171 files of photon-os-installer 2.8-3 between two
/// builds), and rpm acts on them only to report them in `rpm -V`.
const REBUILD_TAGS: &[&str] = &[
    "Buildtime", "Buildhost", "Cookie", "Filemtimes",
    "Sigsize", "Longsigsize", "Sigmd5", "Sha1header", "Sha256header", "Sha3_256header",
    "Rsaheader", "Dsaheader", "Siggpg", "Sigpgp", "Openpgp",
    // the SRPM's digest (tag 1146): rpm 6 names it Sourcesigmd5, rpm 4
    // Sourcepkgid; every rpmbuild -ba makes a new SRPM
    "Sourcesigmd5", "Sourcepkgid",
    "Payloaddigest", "Payloaddigestalt", "Payloaddigestalgo",
    "Payloadsha256", "Payloadsha256alt", "Payloadsha256algo", "Payloadsha512", "Payloadsha512alt",
    "Payloadsha3_256", "Payloadsha3_256alt", "Headerimmutable", "Headersignatures",
    // rpm v6: digests over the whole package, and the compressed payload's
    // size, which moves with any byte of it (a .pyc mtime included)
    "Packagedigests", "Payloadsize", "Payloadsizealt",
];

/// Per-file tags compared index by index: they may differ only for .pyc
/// files whose code is identical (each is a digest or signature of the
/// file's bytes).
const PER_FILE_TAGS: &[&str] = &["Filedigests", "Filesignatures", "Veritysignatures"];

/// None when every digest of `rpm` (header and payload) verifies; else why
/// not. The header is trusted only after this: `--nodigest` below would
/// otherwise accept a truncated or corrupt payload under an intact header.
fn rpm_digests_fail(rpm: &Path) -> Result<Option<String>, String> {
    let o = Command::new("rpm")
        .args(["-K", "--nosignature"])
        .arg(rpm)
        .env("LC_ALL", "C")
        .output()
        .map_err(|e| format!("running rpm -K: {e}"))?;
    let (out, err) = (String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    Ok(digest_check_failed(o.status.success(), &out, &err).map(|d| format!("{} fails its digest check ({d})", rpm.display())))
}

/// `rpm -K` failed when it exited non-zero or printed NOT OK anywhere
/// (wording of the OK line differs between rpm versions).
fn digest_check_failed(success: bool, out: &str, err: &str) -> Option<String> {
    if success && !out.contains("NOT OK") && !err.contains("NOT OK") {
        return None;
    }
    Some(format!("{} {}", out.trim(), err.trim()).trim().to_string())
}

/// The header of `rpm` as tag -> values, from `rpm -qp --xml`.
fn rpm_header(rpm: &Path) -> Result<std::collections::BTreeMap<String, Vec<String>>, String> {
    let o = Command::new("rpm")
        .args(["-qp", "--nosignature", "--nodigest", "--xml"])
        .arg(rpm)
        .env("LC_ALL", "C")
        .output()
        .map_err(|e| format!("running rpm: {e}"))?;
    if !o.status.success() {
        return Err(format!("rpm -qp --xml {}: {}", rpm.display(), String::from_utf8_lossy(&o.stderr).trim()));
    }
    parse_header_xml(&String::from_utf8_lossy(&o.stdout))
}

/// `<rpmTag name="X"><type>v</type>...</rpmTag>` -> X -> [v, ...].
pub fn parse_header_xml(xml: &str) -> Result<std::collections::BTreeMap<String, Vec<String>>, String> {
    let mut out = std::collections::BTreeMap::new();
    let mut rest = xml;
    while let Some(i) = rest.find("<rpmTag name=\"") {
        rest = &rest[i + 14..];
        let q = rest.find('"').ok_or("an rpmTag name is not closed")?;
        let name = rest[..q].to_string();
        let gt = rest.find('>').ok_or("an rpmTag is not closed")?;
        let end = rest.find("</rpmTag>").ok_or_else(|| format!("rpmTag {name} has no end"))?;
        if gt > end {
            return Err(format!("rpmTag {name} is malformed"));
        }
        let mut body = &rest[gt + 1..end];
        let mut vals = Vec::new();
        while let Some(lt) = body.find('<') {
            body = &body[lt + 1..];
            let close = body.find('>').ok_or_else(|| format!("rpmTag {name}: a value is not closed"))?;
            let el = &body[..close];
            if let Some(el) = el.strip_suffix('/') {
                vals.push(format!("<{}/>", el.trim()));
                body = &body[close + 1..];
                continue;
            }
            let endtag = format!("</{el}>");
            let v_end = body.find(&endtag).ok_or_else(|| format!("rpmTag {name}: <{el}> has no end"))?;
            vals.push(format!("{el}:{}", &body[close + 1..v_end]));
            body = &body[v_end + endtag.len()..];
        }
        out.insert(name, vals);
        rest = &rest[end + 9..];
    }
    if out.is_empty() {
        return Err("rpm printed no header".into());
    }
    Ok(out)
}

/// Paths whose digest alone differs, or why the two headers differ otherwise.
pub fn content_diff(
    a: &std::collections::BTreeMap<String, Vec<String>>,
    b: &std::collections::BTreeMap<String, Vec<String>>,
) -> Result<Vec<String>, String> {
    let names: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    for n in names {
        if REBUILD_TAGS.contains(&n.as_str()) || PER_FILE_TAGS.contains(&n.as_str()) {
            continue;
        }
        if a.get(n) != b.get(n) {
            return Err(format!("the headers differ in {n}"));
        }
    }
    let empty = Vec::new();
    let strip = |v: &String| v.split_once(':').map(|(_, s)| s.to_string()).unwrap_or_default();
    let base: Vec<String> = a.get("Basenames").unwrap_or(&empty).iter().map(strip).collect();
    let dirs: Vec<String> = a.get("Dirnames").unwrap_or(&empty).iter().map(strip).collect();
    let idx: Vec<String> = a.get("Dirindexes").unwrap_or(&empty).iter().map(strip).collect();
    let mut differ = std::collections::BTreeSet::new();
    for tag in PER_FILE_TAGS {
        let (da, db) = (a.get(*tag).unwrap_or(&empty), b.get(*tag).unwrap_or(&empty));
        if da.len() != db.len() {
            return Err(format!("the headers differ in {tag}"));
        }
        differ.extend(da.iter().zip(db).enumerate().filter(|(_, (x, y))| x != y).map(|(i, _)| i));
    }
    let mut digest_only = Vec::new();
    for i in differ {
        let path = base
            .get(i)
            .zip(idx.get(i).and_then(|d| d.trim().parse::<usize>().ok()).and_then(|d| dirs.get(d)))
            .map(|(b, d)| format!("{d}{b}"))
            .ok_or_else(|| format!("file {i} whose digest differs has no path"))?;
        digest_only.push(path);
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

/// Where absolute package path `p` lands below `dest`, refusing anything
/// that could name another place: no glob characters (cpio patterns), no
/// `.`/`..` components, and the joined path must stay under `dest`.
fn safe_member(dest: &Path, p: &str) -> Result<std::path::PathBuf, String> {
    use std::path::Component;
    let bad = || format!("{p}: cannot be extracted by name");
    if p.contains(['*', '?', '[', '\\']) || !p.starts_with('/') {
        return Err(bad());
    }
    // the raw segments: Path::components() drops interior `.` silently
    if p[1..].split('/').any(|s| s.is_empty() || s == "." || s == "..") {
        return Err(bad());
    }
    let rel = Path::new(&p[1..]);
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(bad());
    }
    let joined = dest.join(rel);
    if !joined.starts_with(dest) {
        return Err(bad());
    }
    Ok(joined)
}

/// Extract `paths` from `rpm` into `dest`.
fn extract_files(rpm: &Path, paths: &[String], dest: &Path) -> Result<(), String> {
    for p in paths {
        safe_member(dest, p)?;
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
/// Same content means: the whole header is identical except the tags every
/// rebuild changes ([`REBUILD_TAGS`]), and file digests differ only for .pyc
/// files whose code is identical ([`pyc_same_code`]).
/// A rebuild of an unchanged pure-Python package (photon-os-installer, purged
/// and rebuilt before every ISO build) differs from its predecessor only so;
/// a rebuild from changed sources - the 2026-11-07 systemd amend - changes the
/// digest of a non-.pyc file and stays stale.
pub fn rpm_content_differs(a: &Path, b: &Path, scratch: &Path) -> Result<Option<String>, String> {
    for f in [a, b] {
        if let Some(why) = rpm_digests_fail(f)? {
            return Ok(Some(why));
        }
    }
    let digest_only = match content_diff(&rpm_header(a)?, &rpm_header(b)?) {
        Ok(v) => v,
        Err(why) => return Ok(Some(why)),
    };
    if let Some(p) = digest_only.iter().find(|p| !is_pyc(p)) {
        return Ok(Some(format!("{p} has other content")));
    }
    if digest_only.is_empty() {
        return Ok(None);
    }
    let tmp = crate::safepath::private_dir_in(scratch, ".rpmcmp")?;
    let r = (|| {
        extract_files(a, &digest_only, &tmp.join("a"))?;
        extract_files(b, &digest_only, &tmp.join("b"))?;
        for p in &digest_only {
            let rd = |side: &str| -> Result<Vec<u8>, String> {
                let f = safe_member(&tmp.join(side), p)?;
                fs::read(&f).map_err(|e| format!("{p} ({side}): {e}"))
            };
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

/// What [`judge_rpm`] needs to know about the ISO and the stage's kernels.
struct JudgeCtx<'a> {
    iso: &'a Path,
    /// the ISO's kernel class ([`iso_class`])
    class: &'a str,
    /// the stage's mode ledger
    ledger: &'a std::collections::BTreeMap<String, (String, String)>,
    /// every package the kernel specs build, as the canister swap reads them
    /// (`kernelslot::kernel_families`); Err when the specs cannot be read
    families: &'a Result<std::collections::BTreeSet<String>, String>,
    store_root: &'a Path,
    scratch: &'a Path,
}

/// Rule 1's judgement of one ISO RPM whose bytes differ from the stage's file.
///
/// - A kernel (the mode ledger records it) of an equivalent ISO is stale, as
///   it always was. Which keyed equivalent build is current is known only
///   inside a build: the key (`kernelslot::inputs`, via `buildexec::slot_inputs`)
///   hashes the patched kernel spec directories (`kernel_dirs_checked` of the
///   build's `Ctx`), the canister NEVR the build's canister plan decides, the
///   macros derived from it, and the stage's toolchain RPMs after that
///   build's own purges. None of that exists at cache-check time, so no
///   kept copy can be proven current.
/// - A kernel the stage holds for another class than a prebuilt ISO's must be
///   the copy parked for the ISO's class ([`crate::kernelslot::parked_sha`]),
///   which a build of that class puts back verified; with none parked it
///   cannot be proven and the ISO is stale.
/// - Anything else - a prebuilt kernel the stage holds for prebuilt included -
///   is extracted from the ISO and compared by content.
fn judge_rpm(cx: &JudgeCtx, rel: &str, stage_file: &Path, iso_sha: &str) -> Result<Option<String>, String> {
    let JudgeCtx { iso, class, ledger, families, store_root, scratch } = *cx;
    if class == crate::kernelslot::EQUIVALENT {
        // a kernel by the ledger, or by name whatever the ledger says
        let name = crate::buildexec::parse_rpm_name(rel.rsplit('/').next().unwrap_or(rel)).map(|(n, _, _)| n);
        // without readable kernel specs, a `linux*` name may be a kernel and
        // is not proven; any other name goes to the content compare
        let kernel = ledger.contains_key(rel)
            || match families {
                Ok(f) => name.as_deref().is_some_and(|n| f.contains(n)),
                Err(_) => name.as_deref().is_none_or(|n| n.starts_with("linux")),
            };
        if kernel {
            return Ok(Some(format!(
                "{rel} on the ISO is an equivalent kernel whose bytes differ from the stage's; which keyed build is current is known only inside a build, so it cannot be proven"
            )));
        }
    }
    if let Some((c, _)) = ledger.get(rel) {
        if crate::kernelslot::class_of(c) != class {
            return Ok(match crate::kernelslot::parked_sha(store_root, class, rel) {
                Some(h) if h == iso_sha => None,
                Some(_) => Some(format!("{rel} on the ISO differs from the {class} copy parked for it (rebuilt since)")),
                None => Some(format!("{rel} on the ISO: the stage holds another class's build and no {class} copy is parked, so it cannot be proven")),
            });
        }
    }
    let tmp = crate::safepath::private_dir_in(scratch, ".isorpm")?;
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

/// The kernel store of the release built in `build_root`: the same path the
/// build resolves (`kernelslot::store_root(base_dir, release)`, where
/// build.rs hands the build `cfg.build_root` as `base_dir`), also for a port
/// release of two components such as `experimental/systemd-262.2`.
fn kernel_store_root(build_root: &Path, release: &str) -> std::path::PathBuf {
    crate::kernelslot::store_root(build_root, release)
}

/// Every package the kernel specs build at the subrelease this build is for:
/// the pin, else the tree's own (`Config::build_subrelease`). PREPARE resets
/// a pinned sr<n>-root tree to mainline, so the tree's build-config can name
/// another subrelease than the one built there.
fn iso_kernel_families(cfg: &Config) -> Result<std::collections::BTreeSet<String>, String> {
    let sub = cfg.build_subrelease();
    crate::specresolve::kernel_dirs(&cfg.photon_tree, sub).map(|d| crate::kernelslot::kernel_families(&d, sub))
}

/// The kernel class an ISO of matrix canister value `canister` was built in:
/// `prebuilt+hyperv` and `fips0-aarch64` are prebuilt builds.
fn iso_class(canister: &str) -> String {
    crate::kernelslot::class_of(crate::matrix::canister_mode_of(canister)).to_string()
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
    // absent means no kernel has been recorded yet; unreadable means the
    // stage's kernels cannot be told apart, and nothing is proven
    let ledger = match fs::read_to_string(stage.join(crate::kernelslot::MODE_LEDGER)) {
        Ok(text) => crate::kernelslot::parse_ledger(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
        Err(e) => return Some(format!("the stage's kernel mode ledger cannot be read ({e})")),
    };
    let store_root = kernel_store_root(&cfg.build_root, &cfg.release);
    let class = iso_class(canister);
    let families = iso_kernel_families(cfg);
    let cx = JudgeCtx { iso: &iso, class: &class, ledger: &ledger, families: &families, store_root: &store_root, scratch: &cfg.work };
    let mut judge = |rel: &str, s: &Path, sha: &str| judge_rpm(&cx, rel, s, sha);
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

    fn hdr(digests: &[&str], mtimes: &[&str], extra: &str) -> std::collections::BTreeMap<String, Vec<String>> {
        let arr = |name: &str, ty: &str, v: &[&str]| -> String {
            format!("<rpmTag name=\"{name}\">{}</rpmTag>\n", v.iter().map(|x| format!("<{ty}>{x}</{ty}>")).collect::<String>())
        };
        let xml = format!(
            "<rpmHeader>\n{}{}{}{}{}{}{}{extra}</rpmHeader>\n",
            arr("Name", "string", &["t"]),
            arr("Buildtime", "integer", &[mtimes[0]]),
            arr("Dirnames", "string", &["/usr/lib/t/", "/usr/lib/t/__pycache__/"]),
            arr("Dirindexes", "integer", &["0", "1"]),
            arr("Basenames", "string", &["m.py", "m.cpython-314.pyc"]),
            arr("Filedigests", "string", digests),
            arr("Filemtimes", "integer", mtimes),
        );
        parse_header_xml(&xml).unwrap()
    }

    #[test]
    fn only_digests_of_otherwise_equal_files_are_returned() {
        let a = hdr(&["d1", "p1"], &["1", "1"], "");
        assert_eq!(content_diff(&a, &hdr(&["d1", "p1"], &["5", "6"], "")).unwrap(), Vec::<String>::new(), "build time and mtimes are rebuild noise");
        assert_eq!(content_diff(&a, &hdr(&["d1", "p2"], &["1", "1"], "")).unwrap(), vec!["/usr/lib/t/__pycache__/m.cpython-314.pyc".to_string()]);
        let trig = "<rpmTag name=\"Filetriggername\"><string>/usr/lib</string></rpmTag>\n";
        assert!(content_diff(&a, &hdr(&["d1", "p1"], &["1", "1"], trig)).unwrap_err().contains("Filetriggername"), "a tag only one side has");
        let empty = "<rpmTag name=\"Verifyscript\"><string/></rpmTag>\n<rpmTag name=\"Prein\"><string>x</string></rpmTag>\n";
        let h = hdr(&["d1", "p1"], &["1", "1"], empty);
        assert_eq!(h["Verifyscript"], vec!["<string/>".to_string()]);
        assert!(content_diff(&h, &hdr(&["d1", "p1"], &["1", "1"], &empty.replace(">x<", ">y<"))).unwrap_err().contains("Prein"));
    }

    /// Builds a noarch RPM shipping `/usr/lib/t/m.py` with `src`, its
    /// bytecode compiled at `mtime`, and a %post of `post`. None without
    /// rpmbuild/python3 on the host.
    fn build_rpm(base: &Path, tag: &str, src: &str, mtime: i64, post: &str) -> Option<std::path::PathBuf> {
        build_rpm_with(base, tag, src, mtime, post, "")
    }

    fn build_rpm_with(base: &Path, tag: &str, src: &str, mtime: i64, post: &str, extra: &str) -> Option<std::path::PathBuf> {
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
%post\n{post}\n{extra}%files\n/usr/lib/t\n"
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
        // a trigger alone is content too
        let g = build_rpm_with(&d, "g", "x = 1", 1_000_000, "true", "%triggerin -- bash\ntrue\n").unwrap();
        let why = rpm_content_differs(&a, &g, &d).unwrap().unwrap();
        assert!(why.contains("the headers differ"), "{why}");
        // and a file trigger
        let h = build_rpm_with(&d, "h", "x = 1", 1_000_000, "true", "%filetriggerin -- /usr/lib\ntrue\n").unwrap();
        let why = rpm_content_differs(&a, &h, &d).unwrap().unwrap();
        assert!(why.contains("the headers differ"), "{why}");
        // a truncated payload under an intact header: stale, never trusted
        let cut = d.join("cut.rpm");
        fs::copy(&b, &cut).unwrap();
        let len = fs::metadata(&cut).unwrap().len();
        fs::OpenOptions::new().write(true).open(&cut).unwrap().set_len(len - 64).unwrap();
        let why = rpm_content_differs(&a, &cut, &d).unwrap().unwrap();
        assert!(why.contains("fails its digest check"), "{why}");
        let _ = fs::remove_dir_all(&d);
    }

    /// Opt-in: `SHK_RPM_A=... SHK_RPM_B=... cargo test --release real_rpm_pair -- --ignored --nocapture`
    /// prints the verdict for two real builds of one NEVR.
    #[test]
    #[ignore]
    fn real_rpm_pair() {
        let (Ok(a), Ok(b)) = (std::env::var("SHK_RPM_A"), std::env::var("SHK_RPM_B")) else { return };
        let d = crate::safepath::test_base().join(format!("shk-realpair-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        println!("verdict: {:?}", rpm_content_differs(Path::new(&a), Path::new(&b), &d));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_variant_canister_is_judged_as_its_mode() {
        assert_eq!(iso_class("prebuilt+hyperv"), "prebuilt");
        assert_eq!(iso_class("fips0-aarch64"), "prebuilt");
        assert_eq!(iso_class("fips0-aarch64+hyperv"), "prebuilt");
        assert_eq!(iso_class("equivalent"), "equivalent");
        assert_eq!(iso_class("equivalent+hyperv"), "equivalent");
        assert_eq!(iso_class("prebuilt"), "prebuilt");
    }

    #[test]
    fn an_equivalent_kernel_differing_from_the_stage_is_never_proven() {
        let d = crate::safepath::test_base().join(format!("shk-kclass-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let rel = "x86_64/linux-6.12.1-1.ph5.x86_64.rpm";
        let root = d.join("store");
        // kept entries in both phases, one of them byte-equal to the ISO's
        // kernel: still not proof that it is what the current inputs produce
        for (phase, key) in [("equivalent-a", "a".repeat(64)), ("equivalent-b", "b".repeat(64))] {
            let e = root.join("equivalent").join(phase).join(key);
            fs::create_dir_all(e.join("rpms/x86_64")).unwrap();
            fs::write(e.join("rpms").join(rel), b"iso-kernel").unwrap();
            fs::write(e.join("manifest.tsv"), format!("{rel}\t{}\n", crate::sha256::bytes(b"iso-kernel"))).unwrap();
        }
        let iso = d.join("none.iso");
        let stage_file = d.join("stage.rpm");
        let fams: Result<std::collections::BTreeSet<String>, String> = Ok(["linux".to_string()].into());
        let sha = crate::sha256::bytes(b"iso-kernel");
        let j = |class: &str, stage_class: &str| {
            let mut l = std::collections::BTreeMap::new();
            l.insert(rel.to_string(), (stage_class.to_string(), "-".to_string()));
            let cx = JudgeCtx { iso: &iso, class, ledger: &l, families: &fams, store_root: &root, scratch: &d };
            judge_rpm(&cx, rel, &stage_file, &sha).unwrap()
        };
        // inputs moved without a build, a phase-A-only match, a key nobody can
        // compute here: all the same verdict - stale
        assert!(j("equivalent", "prebuilt").unwrap().contains("cannot be proven"));
        assert!(j("equivalent", "equivalent").unwrap().contains("cannot be proven"));
        // an equivalent kernel byte-equal to the stage is never asked about
        fs::write(&stage_file, b"iso-kernel").unwrap();
        let mut ask = |_: &str, _: &Path, _: &str| -> Result<Option<String>, String> { panic!("byte-equal RPMs are not judged") };
        let sd = d.join("stage");
        fs::create_dir_all(sd.join("x86_64")).unwrap();
        fs::write(sd.join(rel), b"iso-kernel").unwrap();
        assert_eq!(differs_from_stage(&[(rel.to_string(), sha.clone())], &sd, &mut ask).unwrap(), None);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn an_equivalent_isos_kernel_package_is_a_kernel_without_the_ledger() {
        let d = crate::safepath::test_base().join(format!("shk-kfam-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let rel = "noarch/linux-docs-6.12.1-1.ph5.noarch.rpm";
        let none = std::collections::BTreeMap::new();
        let iso = d.join("none.iso");
        let j = |fams: &Result<std::collections::BTreeSet<String>, String>, class: &str| {
            let cx = JudgeCtx { iso: &iso, class, ledger: &none, families: fams, store_root: &d, scratch: &d };
            judge_rpm(&cx, rel, &d.join("stage.rpm"), "x").unwrap().unwrap()
        };
        let fams: Result<std::collections::BTreeSet<String>, String> = Ok(["linux".to_string(), "linux-docs".to_string()].into());
        assert!(j(&fams, "equivalent").contains("equivalent kernel"), "no ledger, a kernel family by name: stale");
        assert!(j(&Err("no specs".into()), "equivalent").contains("equivalent kernel"), "unknown families, a linux name: stale");
        // a prebuilt ISO's package goes to the content compare (here: unreadable ISO)
        assert!(j(&fams, "prebuilt").contains("cannot be compared"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn without_kernel_specs_only_linux_names_count_as_kernels() {
        let d = crate::safepath::test_base().join(format!("shk-kfam2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let none = std::collections::BTreeMap::new();
        let iso = d.join("none.iso");
        let fams: Result<std::collections::BTreeSet<String>, String> = Err("no specs".into());
        let j = |rel: &str| {
            let cx = JudgeCtx { iso: &iso, class: "equivalent", ledger: &none, families: &fams, store_root: &d, scratch: &d };
            judge_rpm(&cx, rel, &d.join("stage.rpm"), "x").unwrap().unwrap()
        };
        assert!(j("x86_64/linux-esx-6.12.1-1.ph5.x86_64.rpm").contains("equivalent kernel"));
        assert!(j("x86_64/photon-os-installer-2.8-3.ph5.x86_64.rpm").contains("cannot be compared"), "compared by content, not refused by name");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_kernel_families_follow_the_pinned_subrelease() {
        let d = crate::safepath::test_base().join(format!("shk-kpin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let put = |rel: &str, text: &str| {
            let f = d.join(rel);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, text).unwrap();
        };
        // PREPARE reset the tree to mainline: its build-config says 92
        put("build-config.json", r#"{"photon-build-param": {"photon-subrelease": "92"}}"#);
        put("SPECS/90/linux/linux.spec", "%global build_if %{photon_subrelease} <= 90\nName: linux\nVersion: 6.1.196\nRelease: 1%{?dist}\n%package sr90only\nSummary: s\n%description sr90only\ns\n");
        put("SPECS/92/linux/linux.spec", "%global build_if %{photon_subrelease} >= 92\nName: linux\nVersion: 6.12.1\nRelease: 1%{?dist}\n%package sr92only\nSummary: s\n%description sr92only\ns\n");
        let mut cfg = Config::for_test(&d);
        cfg.subrelease = Some(90);
        let f = iso_kernel_families(&cfg).unwrap();
        assert!(f.contains("linux-sr90only") && !f.contains("linux-sr92only"), "{f:?}");
        cfg.subrelease = None;
        let f = iso_kernel_families(&cfg).unwrap();
        assert!(f.contains("linux-sr92only") && !f.contains("linux-sr90only"), "the tree's own without a pin: {f:?}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_digest_check_fails_on_exit_status_or_not_ok_in_any_wording() {
        assert_eq!(digest_check_failed(true, "/x.rpm: digests OK\n", ""), None);
        assert_eq!(digest_check_failed(true, "/x.rpm: sha256 md5 OK\n", ""), None, "another rpm's OK wording");
        assert!(digest_check_failed(true, "/x.rpm: DIGESTS NOT OK\n", "").is_some());
        assert!(digest_check_failed(true, "/x.rpm: sha256 MD5 NOT OK\n", "").is_some());
        assert!(digest_check_failed(false, "/x.rpm: digests OK\n", "").is_some(), "a non-zero exit is a failure whatever it printed");
    }

    #[test]
    fn the_kernel_store_resolves_like_the_build_for_a_port_release() {
        let b = Path::new("/build-root");
        for rel in ["5.0", "experimental/systemd-262.2"] {
            // build.rs hands the build cfg.build_root as BuildSpec::base_dir
            assert_eq!(kernel_store_root(b, rel), crate::kernelslot::store_root(b, rel));
        }
        assert_eq!(kernel_store_root(b, "experimental/systemd-262.2"), b.join(".sharukhan-kernel-store/experimental/systemd-262.2"));
    }

    #[test]
    fn file_signatures_may_differ_only_where_digests_may() {
        let a = hdr(&["d1", "p1"], &["1", "1"], "<rpmTag name=\"Filesignatures\"><string>s1</string><string>s2</string></rpmTag>\n");
        let b = hdr(&["d1", "p1"], &["1", "1"], "<rpmTag name=\"Filesignatures\"><string>s1</string><string>sX</string></rpmTag>\n");
        assert_eq!(content_diff(&a, &b).unwrap(), vec!["/usr/lib/t/__pycache__/m.cpython-314.pyc".to_string()]);
        let c = hdr(&["d1", "p1"], &["1", "1"], "<rpmTag name=\"Filesignatures\"><string>sX</string><string>s2</string></rpmTag>\n");
        assert_eq!(content_diff(&a, &c).unwrap(), vec!["/usr/lib/t/m.py".to_string()], "a non-.pyc index is returned, and rpm_content_differs refuses it");
        let p = hdr(&["d1", "p1"], &["1", "1"], "<rpmTag name=\"Packagedigests\"><string>a</string></rpmTag><rpmTag name=\"Payloadsizealt\"><integer>1</integer></rpmTag>\n");
        let q = hdr(&["d1", "p1"], &["1", "1"], "<rpmTag name=\"Packagedigests\"><string>b</string></rpmTag><rpmTag name=\"Payloadsizealt\"><integer>2</integer></rpmTag>\n");
        assert_eq!(content_diff(&p, &q).unwrap(), Vec::<String>::new(), "v6 per-rebuild tags");
    }

    #[test]
    fn a_prebuilt_kernel_under_another_class_needs_its_parked_copy() {
        let d = crate::safepath::test_base().join(format!("shk-parked-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let rel = "x86_64/linux-6.12.1-1.ph5.x86_64.rpm";
        let root = d.join("store");
        let iso = d.join("none.iso");
        let fams: Result<std::collections::BTreeSet<String>, String> = Ok(["linux".to_string()].into());
        let stage_file = d.join("stage.rpm");
        let j = |stage_class: &str, sha: &str| {
            let mut l = std::collections::BTreeMap::new();
            l.insert(rel.to_string(), (stage_class.to_string(), "-".to_string()));
            let cx = JudgeCtx { iso: &iso, class: "prebuilt", ledger: &l, families: &fams, store_root: &root, scratch: &d };
            judge_rpm(&cx, rel, &stage_file, sha).unwrap()
        };
        assert!(j("equivalent", "x").unwrap().contains("no prebuilt copy is parked"));
        let parked = root.join("parked/prebuilt");
        fs::create_dir_all(parked.join("rpms/x86_64")).unwrap();
        fs::write(parked.join("rpms").join(rel), b"pb").unwrap();
        fs::write(parked.join("manifest.tsv"), format!("{rel}\t{}\n", crate::sha256::bytes(b"pb"))).unwrap();
        assert_eq!(j("equivalent", &crate::sha256::bytes(b"pb")), None);
        assert!(j("equivalent", &crate::sha256::bytes(b"old")).unwrap().contains("parked for it"));
        // the stage holds prebuilt: compared by content; an unreadable ISO is stale
        assert!(j("prebuilt", "x").unwrap().contains("cannot be compared"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_package_path_cannot_leave_the_scratch_directory() {
        let d = Path::new("/scratch/x");
        assert_eq!(safe_member(d, "/usr/lib/a.pyc").unwrap(), d.join("usr/lib/a.pyc"));
        for bad in ["/usr/../../etc/passwd", "/../x", "/usr/./a", "/usr//a", "/usr/a/", "usr/a", "/", "/a*", "/a\\\\b"] {
            assert!(safe_member(d, bad).is_err(), "{bad}");
        }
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
