//! The parts of an RPM header the package store resolves dependencies with.
//!
//! Only the header is read (lead, signature header, main header), never the
//! payload: name, epoch, version, release, arch, the source RPM, and the
//! dependency tags tdnf's solver reads - provides, requires, obsoletes,
//! recommends, supplements - plus the file paths a repository's primary
//! metadata carries (createrepo's rule: under `/etc/`, containing `bin/`, or
//! `/usr/lib/sendmail`). The package builder's repositories are configured
//! with `skip_md_filelists=1`, so a file requirement resolves against those
//! paths only, in the sandbox exactly as here.

use std::fs::File;
use std::io::Read;
use std::path::Path;

const TAG_NAME: u32 = 1000;
const TAG_VERSION: u32 = 1001;
const TAG_RELEASE: u32 = 1002;
const TAG_EPOCH: u32 = 1003;
const TAG_OLDFILENAMES: u32 = 1027;
const TAG_ARCH: u32 = 1022;
const TAG_SOURCERPM: u32 = 1044;
const TAG_PROVIDENAME: u32 = 1047;
const TAG_REQUIRENAME: u32 = 1049;
const TAG_OBSOLETENAME: u32 = 1090;
const TAG_DIRINDEXES: u32 = 1116;
const TAG_BASENAMES: u32 = 1117;
const TAG_DIRNAMES: u32 = 1118;
const TAG_RECOMMENDNAME: u32 = 5046;
const TAG_SUPPLEMENTNAME: u32 = 5052;

const TYPE_INT32: u32 = 4;
const TYPE_STRING: u32 = 6;
const TYPE_STRING_ARRAY: u32 = 8;
const TYPE_I18NSTRING: u32 = 9;

const MAGIC: [u8; 3] = [0x8e, 0xad, 0xe8];
/// A header larger than this is refused rather than read.
const MAX_HEADER: usize = 256 << 20;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hdr {
    pub name: String,
    pub epoch: Option<u32>,
    pub version: String,
    pub release: String,
    pub arch: String,
    /// None for a source RPM.
    pub sourcerpm: Option<String>,
    pub provides: Vec<String>,
    pub requires: Vec<String>,
    pub obsoletes: Vec<String>,
    pub recommends: Vec<String>,
    pub supplements: Vec<String>,
    /// Only the paths primary metadata carries (see the module doc).
    pub files: Vec<String>,
    /// Whether the package ships rpm macro files (`/usr/lib/rpm/**macros*`,
    /// `/etc/rpm/*`): what it may define can reach every later rpmbuild.
    pub ships_macros: bool,
    /// sha256 of the main header as stored (rpm's SHA256HEADER): what an
    /// rpmdb records for an installed package
    pub header_sha256: String,
}

impl Hdr {
    /// `version-release`, with `epoch:` in front when there is one.
    #[cfg(test)]
    pub fn evr(&self) -> String {
        match self.epoch {
            Some(e) if e > 0 => format!("{e}:{}-{}", self.version, self.release),
            _ => format!("{}-{}", self.version, self.release),
        }
    }
}

/// The path rule createrepo uses for the files listed in primary metadata.
pub fn primary_file(path: &str) -> bool {
    path.starts_with("/etc/") || path.contains("bin/") || path == "/usr/lib/sendmail"
}

fn macro_file(path: &str) -> bool {
    (path.starts_with("/usr/lib/rpm/")
        && path
            .rsplit('/')
            .next()
            .is_some_and(|b| b.contains("macros")))
        || path.starts_with("/etc/rpm/")
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4)
        .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

/// One index entry: (tag, type, offset, count).
type Entry = (u32, u32, u32, u32);

/// Read one header structure at the reader's position: (index, store).
fn read_header(r: &mut dyn Read) -> Result<(Vec<Entry>, Vec<u8>), String> {
    read_header_raw(r).map(|(e, s, _)| (e, s))
}

/// [`read_header`], with the header's own bytes (intro, index, store).
fn read_header_raw(r: &mut dyn Read) -> Result<(Vec<Entry>, Vec<u8>, Vec<u8>), String> {
    let mut intro = [0u8; 16];
    r.read_exact(&mut intro)
        .map_err(|e| format!("header intro: {e}"))?;
    if intro[..3] != MAGIC {
        return Err("no header magic".into());
    }
    let n = be32(&intro, 8).unwrap_or(0) as usize;
    let size = be32(&intro, 12).unwrap_or(0) as usize;
    if n.saturating_mul(16).saturating_add(size) > MAX_HEADER {
        return Err(format!(
            "header of {n} entries and {size} bytes is implausible"
        ));
    }
    let mut idx = vec![0u8; n * 16];
    r.read_exact(&mut idx)
        .map_err(|e| format!("header index: {e}"))?;
    let mut store = vec![0u8; size];
    r.read_exact(&mut store)
        .map_err(|e| format!("header store: {e}"))?;
    let entries = (0..n)
        .filter_map(|i| {
            let b = &idx[i * 16..i * 16 + 16];
            Some((be32(b, 0)?, be32(b, 4)?, be32(b, 8)?, be32(b, 12)?))
        })
        .collect();
    let mut raw = Vec::with_capacity(16 + idx.len() + store.len());
    raw.extend_from_slice(&intro);
    raw.extend_from_slice(&idx);
    raw.extend_from_slice(&store);
    Ok((entries, store, raw))
}

fn strings(store: &[u8], ty: u32, off: u32, count: u32) -> Vec<String> {
    if !matches!(ty, TYPE_STRING | TYPE_STRING_ARRAY | TYPE_I18NSTRING) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut at = off as usize;
    let n = if ty == TYPE_STRING { 1 } else { count };
    for _ in 0..n {
        let Some(rest) = store.get(at..) else { break };
        let end = rest.iter().position(|&c| c == 0).unwrap_or(rest.len());
        out.push(String::from_utf8_lossy(&rest[..end]).into_owned());
        at += end + 1;
    }
    out
}

fn ints(store: &[u8], ty: u32, off: u32, count: u32) -> Vec<u32> {
    if ty != TYPE_INT32 {
        return Vec::new();
    }
    (0..count as usize)
        .filter_map(|i| be32(store, off as usize + i * 4))
        .collect()
}

/// Parse an RPM file's header.
pub fn read(path: &Path) -> Result<Hdr, String> {
    let f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut r = std::io::BufReader::with_capacity(1 << 16, f);
    parse(&mut r).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn parse(r: &mut dyn Read) -> Result<Hdr, String> {
    let mut lead = [0u8; 96];
    r.read_exact(&mut lead).map_err(|e| format!("lead: {e}"))?;
    if lead[..4] != [0xed, 0xab, 0xee, 0xdb] {
        return Err("not an RPM (no lead magic)".into());
    }
    let (_, sig) = read_header(r)?;
    // the signature header's store is padded to a multiple of 8
    let pad = (8 - (sig.len() % 8)) % 8;
    let mut skip = vec![0u8; pad];
    r.read_exact(&mut skip)
        .map_err(|e| format!("signature padding: {e}"))?;
    let (entries, store, raw) = read_header_raw(r)?;
    let mut h = Hdr {
        header_sha256: crate::sha256::bytes(&raw),
        ..Default::default()
    };
    let (mut dirs, mut bases, mut dix): (Vec<String>, Vec<String>, Vec<u32>) = Default::default();
    let mut old_files = Vec::new();
    for (tag, ty, off, count) in entries {
        let s = || strings(&store, ty, off, count);
        match tag {
            TAG_NAME => h.name = s().into_iter().next().unwrap_or_default(),
            TAG_VERSION => h.version = s().into_iter().next().unwrap_or_default(),
            TAG_RELEASE => h.release = s().into_iter().next().unwrap_or_default(),
            TAG_EPOCH => h.epoch = ints(&store, ty, off, count).first().copied(),
            TAG_ARCH => h.arch = s().into_iter().next().unwrap_or_default(),
            TAG_SOURCERPM => h.sourcerpm = s().into_iter().next().filter(|x| !x.is_empty()),
            TAG_PROVIDENAME => h.provides = s(),
            TAG_REQUIRENAME => h.requires = s(),
            TAG_OBSOLETENAME => h.obsoletes = s(),
            TAG_RECOMMENDNAME => h.recommends = s(),
            TAG_SUPPLEMENTNAME => h.supplements = s(),
            TAG_DIRNAMES => dirs = s(),
            TAG_BASENAMES => bases = s(),
            TAG_DIRINDEXES => dix = ints(&store, ty, off, count),
            TAG_OLDFILENAMES => old_files = s(),
            _ => {}
        }
    }
    if h.name.is_empty() || h.version.is_empty() {
        return Err("the header has no name or version".into());
    }
    let mut all: Vec<String> = old_files;
    for (i, b) in bases.iter().enumerate() {
        if let Some(d) = dix.get(i).and_then(|&x| dirs.get(x as usize)) {
            all.push(format!("{d}{b}"));
        }
    }
    h.ships_macros = all.iter().any(|p| macro_file(p));
    h.files = all.into_iter().filter(|p| primary_file(p)).collect();
    Ok(h)
}

/// Test support: write a minimal RPM (lead, empty signature, header, a
/// payload of `payload` bytes) that [`read`] parses back.
#[cfg(test)]
pub mod testing {
    use super::*;

    pub struct Spec<'a> {
        pub name: &'a str,
        pub version: &'a str,
        pub release: &'a str,
        pub arch: &'a str,
        pub sourcerpm: &'a str,
        pub provides: &'a [&'a str],
        pub requires: &'a [&'a str],
        pub files: &'a [&'a str],
        pub payload: &'a [u8],
    }

    fn header(entries: &[(u32, u32, Vec<u8>, u32)]) -> Vec<u8> {
        let mut idx = Vec::new();
        let mut store = Vec::new();
        for (tag, ty, data, count) in entries {
            if *ty == TYPE_INT32 {
                while store.len() % 4 != 0 {
                    store.push(0);
                }
            }
            idx.extend_from_slice(&tag.to_be_bytes());
            idx.extend_from_slice(&ty.to_be_bytes());
            idx.extend_from_slice(&(store.len() as u32).to_be_bytes());
            idx.extend_from_slice(&count.to_be_bytes());
            store.extend_from_slice(data);
        }
        let mut out = vec![0x8e, 0xad, 0xe8, 0x01, 0, 0, 0, 0];
        out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        out.extend_from_slice(&(store.len() as u32).to_be_bytes());
        out.extend(idx);
        out.extend(store);
        out
    }

    fn strs(v: &[&str]) -> (Vec<u8>, u32) {
        let mut b = Vec::new();
        for s in v {
            b.extend_from_slice(s.as_bytes());
            b.push(0);
        }
        (b, v.len() as u32)
    }

    pub fn bytes(s: &Spec) -> Vec<u8> {
        bytes_recommending(s, &[])
    }

    /// [`bytes`], with weak dependencies (Recommends).
    pub fn bytes_recommending(s: &Spec, recommends: &[&str]) -> Vec<u8> {
        let mut lead = vec![0u8; 96];
        lead[..4].copy_from_slice(&[0xed, 0xab, 0xee, 0xdb]);
        let mut out = lead;
        out.extend(header(&[]));
        let one = |v: &str| strs(&[v]);
        let mut e: Vec<(u32, u32, Vec<u8>, u32)> = Vec::new();
        for (tag, v) in [
            (TAG_NAME, s.name),
            (TAG_VERSION, s.version),
            (TAG_RELEASE, s.release),
            (TAG_ARCH, s.arch),
            (TAG_SOURCERPM, s.sourcerpm),
        ] {
            let (b, _) = one(v);
            e.push((tag, TYPE_STRING, b, 1));
        }
        let mut prov: Vec<&str> = vec![s.name];
        prov.extend_from_slice(s.provides);
        for (tag, v) in [
            (TAG_PROVIDENAME, &prov[..]),
            (TAG_REQUIRENAME, s.requires),
            (TAG_RECOMMENDNAME, recommends),
        ] {
            let (b, n) = strs(v);
            if n > 0 {
                e.push((tag, TYPE_STRING_ARRAY, b, n));
            }
        }
        if !s.files.is_empty() {
            let (b, n) = strs(s.files);
            e.push((TAG_OLDFILENAMES, TYPE_STRING_ARRAY, b, n));
        }
        out.extend(header(&e));
        out.extend_from_slice(s.payload);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    #[test]
    fn a_written_header_reads_back() {
        let b = bytes(&Spec {
            name: "llvm",
            version: "22.1.0",
            release: "7.ph5",
            arch: "x86_64",
            sourcerpm: "llvm-22.1.0-7.ph5.src.rpm",
            provides: &["libLLVM.so.22()(64bit)"],
            requires: &["/bin/sh", "libc.so.6()(64bit)"],
            files: &[
                "/usr/bin/llc",
                "/usr/lib/libLLVM.so.22",
                "/usr/lib/rpm/macros.d/macros.llvm",
            ],
            payload: b"xyz",
        });
        let h = parse(&mut &b[..]).unwrap();
        assert_eq!(h.name, "llvm");
        assert_eq!(h.evr(), "22.1.0-7.ph5");
        assert_eq!(h.sourcerpm.as_deref(), Some("llvm-22.1.0-7.ph5.src.rpm"));
        assert_eq!(h.provides, vec!["llvm", "libLLVM.so.22()(64bit)"]);
        assert_eq!(h.requires, vec!["/bin/sh", "libc.so.6()(64bit)"]);
        assert_eq!(h.files, vec!["/usr/bin/llc"], "only primary paths are kept");
        assert!(h.ships_macros);
    }

    #[test]
    fn garbage_is_refused() {
        assert!(parse(&mut &b"not an rpm at all, not even close to a lead of 96 bytes..........................................."[..]).is_err());
    }

    /// Opt-in: SHK_RPM_A names a real RPM to parse.
    #[test]
    fn a_real_rpm_parses_when_named() {
        let Ok(p) = std::env::var("SHK_RPM_A") else {
            return;
        };
        let h = read(Path::new(&p)).unwrap();
        assert!(!h.name.is_empty() && !h.provides.is_empty(), "{h:?}");
    }
}
