//! Which photon-os-installer an ISO carries in its installer initrd.
//!
//! 4.0's minimal ISO ships photon-os-installer only inside
//! `isolinux/initrd.img` (packages_installer_initrd.json installs it there);
//! its `/RPMS` carries the minimal install's packages, not the installer.
//! mk-install-iso.sh deletes the initrd's rpm database before packing it, so
//! the initrd itself names no package: what proves which installer it carries
//! is its files. An installer RPM is the one in the initrd when every regular
//! file of its payload is in the initrd with the digest its header records.
//!
//! The build records the matching RPM's name and payload digests beside the
//! ISO ([`PAYLOAD_FILE`]); the media gate later reads the same files out of
//! the delivered ISO's initrd and compares them with that record.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The record beside an ISO whose installer is in the initrd only.
pub const PAYLOAD_FILE: &str = "installer-payload.txt";

/// Where the initrd is on every ISO mk-install-iso.sh writes.
pub const INITRD: &str = "/isolinux/initrd.img";

/// An installer RPM's NEVRA and its regular files with their sha256.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    pub nevra: String,
    pub files: Vec<(String, String)>,
}

/// rpm's digest algorithm number for sha256 (rpmpgp.h PGPHASHALGO_SHA256).
const SHA256_ALGO: &str = "8";

/// rpm's query of a payload's files, one [`parse_files`] line each.
const FILES_QF: &str = "[%{FILEFLAGS:fflags}\t%{FILEMODES:perms}\t%{FILEDIGESTS}\t%{FILENAMES}\n]";

/// The regular files of a [`FILES_QF`] listing: directories, symlinks and
/// `%ghost` entries (the package owns them, ships no content) carry nothing
/// to compare.
pub fn parse_files(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut v = Vec::new();
    for l in text.lines().filter(|l| !l.is_empty()) {
        let mut f = l.splitn(4, '\t');
        let (Some(flags), Some(perms), Some(digest), Some(path)) = (f.next(), f.next(), f.next(), f.next()) else {
            return Err(format!("unreadable rpm file line: {l:?}"));
        };
        if !perms.starts_with('-') || flags.contains('g') {
            continue;
        }
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("{path}: digest {digest:?} is not a sha256"));
        }
        if !path.starts_with('/') || path.split('/').any(|c| c == "..") {
            return Err(format!("{path}: not an absolute path inside the image"));
        }
        v.push((path.to_string(), digest.to_ascii_lowercase()));
    }
    v.sort();
    Ok(v)
}

/// The payload of one installer RPM, from its header.
pub fn rpm_payload(rpm: &Path) -> Result<Payload, String> {
    let q = |fmt: &str| -> Result<String, String> {
        let o = Command::new("rpm")
            .args(["-qp", "--nosignature", "--nodigest", "--qf", fmt])
            .arg(rpm)
            .output()
            .map_err(|e| format!("running rpm: {e}"))?;
        if !o.status.success() {
            return Err(format!("rpm -qp {}: {}", rpm.display(), String::from_utf8_lossy(&o.stderr).trim()));
        }
        Ok(String::from_utf8_lossy(&o.stdout).to_string())
    };
    let head = q("%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}\t%{FILEDIGESTALGO}")?;
    let (nevra, algo) = head.split_once('\t').ok_or_else(|| format!("{}: unreadable header {head:?}", rpm.display()))?;
    if algo != SHA256_ALGO {
        return Err(format!("{}: file digests use algorithm {algo}, not sha256 ({SHA256_ALGO})", rpm.display()));
    }
    let files = parse_files(&q(FILES_QF)?)?;
    if files.is_empty() {
        return Err(format!("{}: no regular file in the payload", rpm.display()));
    }
    Ok(Payload { nevra: nevra.to_string(), files })
}

/// The record's text: `# nevra <nevra>`, then `<sha256>  <path>` per file.
pub fn render(p: &Payload) -> String {
    let mut s = format!("# nevra {}\n", p.nevra);
    for (path, digest) in &p.files {
        s.push_str(&format!("{digest}  {path}\n"));
    }
    s
}

pub fn parse(text: &str) -> Result<Payload, String> {
    let mut nevra = None;
    let mut files = Vec::new();
    for l in text.lines().filter(|l| !l.is_empty()) {
        if let Some(n) = l.strip_prefix("# nevra ") {
            nevra = Some(n.trim().to_string());
            continue;
        }
        let (digest, path) = l.split_once("  ").ok_or_else(|| format!("unreadable record line: {l:?}"))?;
        // the same rules as a header's listing
        files.extend(parse_files(&format!("\t-\t{digest}\t{path}"))?);
    }
    let nevra = nevra.ok_or("the record names no installer (# nevra)")?;
    if files.is_empty() {
        return Err("the record lists no file".into());
    }
    files.sort();
    Ok(Payload { nevra, files })
}

/// A cpio `-E` pattern matching exactly `path` (cpio matches with fnmatch,
/// and stores the names without the leading slash).
pub fn cpio_pattern(path: &str) -> String {
    let mut s = String::new();
    for c in path.trim_start_matches('/').chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\') {
            s.push('\\');
        }
        s.push(c);
    }
    s
}

/// The files of `want` that the initrd does not carry with the RPM's digest:
/// `path: absent` or `path: <initrd digest>, the RPM <digest>`.
pub fn mismatches(want: &[(String, String)], got: &BTreeMap<String, Option<String>>) -> Vec<String> {
    let mut bad = Vec::new();
    for (path, digest) in want {
        match got.get(path) {
            Some(Some(d)) if d == digest => {}
            Some(Some(d)) => bad.push(format!("{path}: {d}, the RPM {digest}")),
            _ => bad.push(format!("{path}: absent")),
        }
    }
    bad
}

/// Removes the scratch directory however the reading ends.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The sha256 of each of `paths` in the ISO's initrd, `None` where the
/// initrd has no regular file there. The initrd is read from a copy in a
/// private scratch directory; only the asked-for names are unpacked, the
/// ISO is opened read-only.
pub fn initrd_digests(iso: &Path, paths: &[String]) -> Result<BTreeMap<String, Option<String>>, String> {
    // cpio unpacks every member when given no pattern at all
    if paths.is_empty() {
        return Err("no file to read from the initrd".into());
    }
    let scratch = Scratch(crate::safepath::private_tmp("shk-initrd")?);
    let img = scratch.0.join("initrd.img");
    let o = Command::new("xorriso")
        .args(["-osirrox", "on", "-indev"])
        .arg(iso)
        .args(["-extract", INITRD])
        .arg(&img)
        .output()
        .map_err(|e| format!("running xorriso: {e}"))?;
    if !o.status.success() || !img.is_file() {
        return Err(format!("xorriso could not read {INITRD} of {}: {}", iso.display(), String::from_utf8_lossy(&o.stderr).trim()));
    }
    let root = scratch.0.join("root");
    fs::create_dir(&root).map_err(|e| format!("{}: {e}", root.display()))?;
    let list = scratch.0.join("patterns");
    let mut pf = fs::File::create(&list).map_err(|e| format!("{}: {e}", list.display()))?;
    for p in paths {
        writeln!(pf, "{}", cpio_pattern(p)).map_err(|e| format!("{}: {e}", list.display()))?;
    }
    drop(pf);

    let mut gz = Command::new("gzip")
        .arg("-dc")
        .arg(&img)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("running gzip: {e}"))?;
    let out = gz.stdout.take().ok_or("gzip without stdout")?;
    let cpio = Command::new("cpio")
        .args(["-i", "-d", "--quiet", "--no-absolute-filenames", "-E"])
        .arg(&list)
        .current_dir(&root)
        .stdin(Stdio::from(out))
        .output()
        .map_err(|e| format!("running cpio: {e}"))?;
    let gzo = gz.wait_with_output().map_err(|e| format!("gzip: {e}"))?;
    if !gzo.status.success() {
        return Err(format!("{INITRD} of {} is not gzip data: {}", iso.display(), String::from_utf8_lossy(&gzo.stderr).trim()));
    }
    if !cpio.status.success() {
        return Err(format!("cpio could not unpack {INITRD} of {}: {}", iso.display(), String::from_utf8_lossy(&cpio.stderr).trim()));
    }

    let mut got = BTreeMap::new();
    for p in paths {
        let f = root.join(p.trim_start_matches('/'));
        // a symlink in the initrd would lead out of the scratch directory
        let d = match fs::symlink_metadata(&f) {
            Ok(m) if m.file_type().is_file() => Some(crate::sha256::file(&f)?),
            _ => None,
        };
        got.insert(p.clone(), d);
    }
    Ok(got)
}

/// Which of `candidates` (installer RPMs) the ISO's initrd carries: the one
/// whose whole payload is in it. A candidate whose header cannot be compared
/// is passed over with its reason; none matching, or two different ones
/// matching, is an error naming what was compared.
pub fn installer_in_initrd(iso: &Path, candidates: &[PathBuf]) -> Result<Payload, String> {
    if candidates.is_empty() {
        return Err(format!("no photon-os-installer under /RPMS of {}, and no installer RPM to compare its {INITRD} with", iso.display()));
    }
    let mut payloads = Vec::new();
    let mut why = Vec::new();
    for c in candidates {
        match rpm_payload(c) {
            Ok(p) => payloads.push(p),
            Err(e) => why.push(e),
        }
    }
    if payloads.is_empty() {
        return Err(format!("no installer RPM to compare {INITRD} of {} with: {}", iso.display(), why.join("; ")));
    }
    let mut paths: Vec<String> = payloads.iter().flat_map(|p| p.files.iter().map(|(f, _)| f.clone())).collect();
    paths.sort();
    paths.dedup();
    let got = initrd_digests(iso, &paths)?;
    let mut hits: Vec<&Payload> = Vec::new();
    for p in &payloads {
        let bad = mismatches(&p.files, &got);
        if bad.is_empty() {
            hits.push(p);
        } else {
            why.push(format!("{} ({} of {} files differ, e.g. {})", p.nevra, bad.len(), p.files.len(), bad[0]));
        }
    }
    hits.dedup_by(|a, b| a.nevra == b.nevra);
    match hits.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(format!("{INITRD} of {} carries none of the installer RPMs: {}", iso.display(), why.join("; "))),
        many => Err(format!(
            "{INITRD} of {} matches {} installer RPMs alike: {}",
            iso.display(),
            many.len(),
            many.iter().map(|p| p.nevra.as_str()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// The recorded installer still is in the ISO's initrd, file for file.
pub fn verify_recorded(iso: &Path, record: &Payload) -> Result<(), String> {
    let paths: Vec<String> = record.files.iter().map(|(f, _)| f.clone()).collect();
    let bad = mismatches(&record.files, &initrd_digests(iso, &paths)?);
    if bad.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{INITRD} of {} no longer carries the recorded {}: {} of {} files differ, e.g. {}",
            iso.display(),
            record.nevra,
            bad.len(),
            record.files.len(),
            bad[0]
        ))
    }
}

/// Test media: an ISO at `iso` whose `/isolinux/initrd.img` carries
/// `initrd` (gzip'd newc, as mk-install-iso.sh packs it) and whose tree
/// carries `on_iso`, both `(path, content)`. None without the tools.
#[cfg(test)]
pub fn test_iso(dir: &Path, iso: &Path, initrd: &[(&str, &[u8])], on_iso: &[(&str, &[u8])]) -> Option<()> {
    for t in ["xorriso", "cpio", "gzip"] {
        if Command::new(t).arg("--version").output().is_err() {
            eprintln!("skipped: no {t}");
            return None;
        }
    }
    let _ = fs::remove_dir_all(dir);
    let tree = dir.join("initrd");
    let iso_tree = dir.join("iso");
    fs::create_dir_all(&tree).unwrap();
    fs::create_dir_all(iso_tree.join("isolinux")).unwrap();
    for (root, files) in [(&tree, initrd), (&iso_tree, on_iso)] {
        for (p, c) in files {
            let f = root.join(p.trim_start_matches('/'));
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(&f, c).unwrap();
        }
    }
    std::os::unix::fs::symlink("/etc/hostname", tree.join("link")).unwrap();
    let st = Command::new("sh")
        .arg("-c")
        .arg("cd \"$1\" && find . | cpio -o -H newc --quiet | gzip -9 > \"$2\"")
        .arg("sh")
        .arg(&tree)
        .arg(iso_tree.join("isolinux/initrd.img"))
        .status()
        .unwrap();
    assert!(st.success());
    let st = Command::new("xorriso")
        .args(["-as", "mkisofs", "-quiet", "-R", "-o"])
        .arg(iso)
        .arg(&iso_tree)
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(st.success());
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "1bc5435c16bb63c003915f193c9a20ba8d62e66878e79a34f875bf20ffcfcaf5";
    const B: &str = "682ea97b7a7a970ec3e0ff1fa194b0eb821974961dce25eedfbed5ba1db67804";

    #[test]
    fn only_regular_files_with_a_sha256_are_compared() {
        let text = format!(
            "\tdrwxr-xr-x\t\t/usr/lib/python3.10/site-packages/photon_installer\n\
             \t-rwxr-xr-x\t{A}\t/usr/bin/photon-installer\n\
             \tlrwxrwxrwx\t\t/usr/bin/link\n\
             g\t-rw-r--r--\t\t/var/log/installer.log\n\
             d\t-rw-r--r--\t{B}\t/usr/lib/a file\n"
        );
        let v = parse_files(&text).unwrap();
        assert_eq!(v, vec![("/usr/bin/photon-installer".to_string(), A.to_string()), ("/usr/lib/a file".to_string(), B.to_string())]);
        assert!(parse_files("\t-rw-r--r--\tabc\t/x\n").is_err());
        assert!(parse_files(&format!("\t-rw-r--r--\t{A}\trelative\n")).is_err());
        assert!(parse_files(&format!("\t-rw-r--r--\t{A}\t/a/../../etc/passwd\n")).is_err());
    }

    #[test]
    fn the_record_reads_back_what_was_written() {
        let p = Payload {
            nevra: "photon-os-installer-2.7-4.ph4.x86_64".into(),
            files: vec![("/usr/bin/photon-installer".into(), A.into()), ("/usr/lib/a file".into(), B.into())],
        };
        assert_eq!(parse(&render(&p)).unwrap(), p);
        assert!(parse(&format!("{A}  /x\n")).is_err(), "a record without its installer name");
        assert!(parse("# nevra photon-os-installer-2.7-4.ph4.x86_64\n").is_err(), "a record without files");
    }

    #[test]
    fn a_pattern_matches_its_own_name_only() {
        assert_eq!(cpio_pattern("/usr/bin/photon-installer"), "usr/bin/photon-installer");
        assert_eq!(cpio_pattern("/a/[x]*?.py"), "a/\\[x\\]\\*\\?.py");
    }

    #[test]
    fn every_file_must_be_there_with_the_rpms_digest() {
        let want = vec![("/a".to_string(), A.to_string()), ("/b".to_string(), B.to_string())];
        let mut got = BTreeMap::new();
        got.insert("/a".to_string(), Some(A.to_string()));
        got.insert("/b".to_string(), Some(B.to_string()));
        assert!(mismatches(&want, &got).is_empty());
        got.insert("/b".to_string(), Some(A.to_string()));
        assert_eq!(mismatches(&want, &got), vec![format!("/b: {A}, the RPM {B}")]);
        got.insert("/b".to_string(), None);
        assert_eq!(mismatches(&want, &got), vec!["/b: absent".to_string()]);
        got.remove("/b");
        assert_eq!(mismatches(&want, &got), vec!["/b: absent".to_string()]);
    }

    #[test]
    fn the_initrd_of_an_iso_is_read_file_by_file() {
        let d = crate::safepath::test_base().join("initrd-read");
        let iso = d.join("t.iso");
        if test_iso(&d, &iso, &[("/usr/bin/photon-installer", b"installer\n")], &[]).is_none() {
            return;
        }
        let want = crate::sha256::bytes(b"installer\n");
        let got = initrd_digests(&iso, &["/usr/bin/photon-installer".into(), "/link".into(), "/usr/bin/none".into()]).unwrap();
        assert_eq!(got["/usr/bin/photon-installer"].as_deref(), Some(want.as_str()));
        assert_eq!(got["/link"], None, "a symlink is not followed out of the scratch directory");
        assert_eq!(got["/usr/bin/none"], None);
        let rec = Payload { nevra: "photon-os-installer-2.7-4.ph4.x86_64".into(), files: vec![("/usr/bin/photon-installer".into(), want)] };
        assert!(verify_recorded(&iso, &rec).is_ok());
        let other = Payload { files: vec![("/usr/bin/photon-installer".into(), A.into())], ..rec };
        assert!(verify_recorded(&iso, &other).unwrap_err().contains("1 of 1 files differ"));
        let _ = fs::remove_dir_all(&d);
    }
}
