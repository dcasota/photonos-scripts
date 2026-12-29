//! The permutation matrix.
//!
//! permutations.tsv is whitespace-aligned, not tab-separated, despite the name.
//! Splitting on '\t' silently yields zero rows, so split on whitespace.

use crate::net::NetSpec;
use std::str::FromStr;

#[derive(Debug, Clone)]
pub struct Permutation {
    pub id: String,
    pub iso_type: String,
    pub poi: String,
    pub stig: String,
    pub fs: String,
    pub mode: String,
    pub variant: String,
    pub doc: String,
    /// What mission control expects WITH all the PRs applied. `doc` vs
    /// `expect` is the whole point of the matrix: where they differ, the PRs
    /// are doing work, and a run that reproduces `doc` instead of `expect` is
    /// a PR regression.
    pub expect: String,
    /// Build-time axis, like iso_type and poi: which FIPS crypto canister the ISO
    /// carries. Rows written before this column existed default to "prebuilt",
    /// which is the x86_64 default (fips=1, canister_usage=1).
    pub canister: String,
    /// INSTALL-TIME axis: IP family, address assignment and VLAN tagging, all
    /// in one column. Rows written before this column existed default to
    /// `net::DEFAULT`, which is exactly what they already did - the column
    /// documents the status quo rather than changing it.
    ///
    /// Parsed here rather than carried as a string, so a typo fails `load`
    /// in milliseconds. It has to: POI validates only the TOP-LEVEL keys of a
    /// kickstart, so a misspelt key inside `network` is silently ignored and
    /// produces a guest with no address and no error anywhere.
    pub net: NetSpec,
    /// INSTALL-TIME axis: the VM's firmware, `efi` or `bios`. Rows written
    /// before this column existed default to `efi`, which is what every VM
    /// has always been. A `bios` row's kickstart names NO bootmode, so the
    /// installer's own media default is what gets tested: photon-os-installer
    /// 2.9 defaulted x86_64 to `efi` and left a BIOS VM with no bootable disk
    /// (dcasota/photon #90, #91). Not a build-time axis: one ISO serves both.
    pub firmware: String,
    /// BUILD-TIME axis: the photon-subrelease the row's ISO is built for. None
    /// (`-` or `mainline`, the default) is the release tree's own; a number
    /// builds the ISO in that subrelease's own root (Config::for_subrelease).
    pub subrelease: Option<u32>,
    /// BUILD-TIME axis: a Photon release other than the tree's own (`4.0`),
    /// None (`-`) for the tree's own release. Its ISO comes from that
    /// release's own tree, installer and canister, so it is cached apart
    /// (`/rel<r>` in the ISO key).
    pub release: Option<String>,
}

/// The release column: `-` is the tree's own release, else another Photon
/// release. Only releases with a tree of their own are accepted: a typo must
/// not quietly test the 5.0 ISO under a row that claims 4.0.
pub fn parse_release(tok: &str) -> Result<Option<String>, String> {
    match tok {
        "-" => Ok(None),
        "4.0" | "6.0" => Ok(Some(tok.to_string())),
        other => Err(format!("unknown release '{other}' (- for the tree's own, or 4.0 | 6.0)")),
    }
}

/// The firmware column: `efi`, `bios`, or absent/`-` for the default.
/// The subrelease column: `-` or `mainline` is the tree's own, else a
/// two-digit photon-subrelease. Anything else fails the load: a typo must not
/// quietly test the mainline ISO under a row that claims another subrelease.
pub fn parse_subrelease(tok: &str) -> Result<Option<u32>, String> {
    match tok {
        "-" | "mainline" => Ok(None),
        t if t.len() == 2 && t.bytes().all(|b| b.is_ascii_digit()) => Ok(Some(t.parse().map_err(|_| format!("subrelease '{t}'"))?)),
        other => Err(format!("unknown subrelease '{other}' (mainline | a two-digit subrelease such as 91)")),
    }
}

pub fn parse_firmware(tok: &str) -> Result<String, String> {
    match tok {
        "-" | "efi" => Ok("efi".into()),
        "bios" => Ok("bios".into()),
        other => Err(format!("unknown firmware '{other}' (efi | bios)")),
    }
}

impl Permutation {
    /// True when this row needs a human at the installer console.
    pub fn needs_operator(&self) -> bool {
        self.mode == "ui"
    }
    /// Build-time axes decide which ISO serves the row. The canister is one of
    /// them, so two rows differing only by canister need two different ISOs.
    ///
    /// `net` is DELIBERATELY EXCLUDED, and that exclusion is the whole economy
    /// of the network axis. The network config reaches the guest as
    /// `guestinfo.kickstart.data` in the VMX and is consumed by a
    /// `_setup_network()` call against an already-installed root; it never
    /// touches the media, the package set or the installer. So five network
    /// rows cost five installs and ZERO ISO builds, where a build-time axis
    /// would have cost five multi-hour builds. Adding `net` here would silently
    /// fan the ISO cache out fivefold for no difference in the artefact.
    ///
    /// `poi` is excluded from the network axis for a related reason, recorded
    /// here because it is the kind of thing that gets re-litigated:
    /// `git diff v2.8 master -- photon_installer/networkmanager.py` is EMPTY.
    /// The network code is byte-identical across the poi axis, so crossing the
    /// two would re-test the same file at the price of a second ISO.
    pub fn iso_key(&self) -> String {
        let mut k = format!("{}/{}/{}", self.iso_type, self.poi, self.canister);
        if let Some(n) = self.subrelease {
            k.push_str(&format!("/sr{n}"));
        }
        if let Some(r) = &self.release {
            k.push_str(&format!("/rel{r}"));
        }
        k
    }

    /// The row's verdict is about building its ISO, never about installing
    /// it: an aarch64 row on a host whose VMware cannot run an aarch64 guest.
    /// `plan` says "build-only"; such a row builds its media and checks what
    /// the ISO carries once a build path for its architecture exists.
    pub fn is_build_only(&self) -> bool {
        self.arch() != std::env::consts::ARCH
    }

    /// The canister column carries the canister mode and any BUILD VARIANTS
    /// joined with `+`: `prebuilt+hyperv`, `fips0-aarch64+hyperv`.
    ///
    /// A `+`-joined list rather than a new column, so the TSV keeps its shape
    /// and every row written before variants existed still parses. `iso_key`
    /// deliberately keeps the WHOLE string, so a `+hyperv` row caches as a
    /// separate ISO - it is a different artefact, and reusing the plain one
    /// would report a verdict about media that was never built.
    #[cfg(test)]
    pub fn build_variants(&self) -> Vec<&str> {
        self.canister
            .split('+')
            .skip(1)
            .filter(|s| !s.is_empty())
            .collect()
    }

    /// The canister part alone, which is what `CanisterMode::parse` accepts.
    #[cfg(test)]
    pub fn canister_mode(&self) -> &str {
        canister_mode_of(&self.canister)
    }

    /// The architecture this row's ISO is for.
    pub fn arch(&self) -> &str {
        canister_arch(&self.canister)
    }

    #[cfg(test)]
    pub fn wants_hyperv(&self) -> bool {
        self.build_variants().contains(&"hyperv")
    }
    /// The row cannot run on this host.
    ///
    /// Two independent reasons, both environmental rather than defects: the
    /// canister axis can name aarch64-only configurations, and the network axis
    /// can name combinations this host provides no server for. Either way the
    /// row is recorded and skipped rather than run and failed - a row that
    /// fails for the harness's own reason teaches nothing.
    pub fn is_unrunnable_here(&self) -> bool {
        self.unrunnable_reason().is_some()
    }

    /// Whether this host can build an aarch64 image at all: a registered
    /// qemu-aarch64 binfmt handler. Without one, an aarch64 row needs aarch64
    /// hardware; with one, it is merely slow.
    pub fn arm64_builder_available() -> bool {
        crate::builder::qemu_aarch64_ready()
    }

    /// Why, in words. `plan` prints it: a year from now the reason is the only
    /// part that is hard to reconstruct.
    pub fn unrunnable_reason(&self) -> Option<String> {
        self.unrunnable_reason_with(Permutation::arm64_builder_available())
    }

    /// The same decision with the emulation probe INJECTED, so both wordings
    /// can be tested on either kind of host.
    ///
    /// A row is not a build: it installs and boots its ISO in VMware, and
    /// VMware Workstation on x86_64 cannot run an aarch64 guest. So an aarch64
    /// row needs an aarch64 host, full stop. On 2026-09-16 a registered
    /// qemu-aarch64 binfmt handler was allowed to make the row runnable - true
    /// for BUILDING its media (slowly), which is what the Hyper-V/Azure path
    /// needs, but not for running it - and on 2026-09-26 `run --all` offered
    /// c02 on this x86_64 host, which would have spent hours building an ISO
    /// that nothing here can boot. The probe now only decides what the reason
    /// says about building.
    pub fn unrunnable_reason_with(&self, arm64_builder: bool) -> Option<String> {
        self.unrunnable_reason_on(std::env::consts::ARCH, arm64_builder)
    }

    /// [`Self::unrunnable_reason_with`] with the host injected. The only
    /// emulated path is aarch64 media on an x86_64 host; a row of any other
    /// architecture than the host's is skipped with that reason.
    pub fn unrunnable_reason_on(&self, host: &str, arm64_builder: bool) -> Option<String> {
        if self.arch() != host && !(self.arch() == "aarch64" && host == "x86_64") {
            return Some(format!(
                "build-only: canister={} is an {} row, and this {host} host has no emulated path for {}",
                self.canister,
                self.arch(),
                self.arch()
            ));
        }
        if self.arch() != host {
            // Build-only: VMware on this host cannot run the guest, so the
            // verdict is the ISO build and its media checks alone. Only a
            // release that builds itself (crate::relbuild) has an emulated
            // build path; the configured release's cascade is native.
            let not_built = |why: String| {
                Some(format!(
                    "build-only: canister={} is an {} row; VMware on this {} host cannot run its \
                     guest, and {why}",
                    self.canister,
                    self.arch(),
                    host
                ))
            };
            if !arm64_builder {
                return not_built("this host has no qemu-aarch64 binfmt handler to build it under emulation".into());
            }
            match &self.release {
                None => {
                    return not_built(crate::relbuild::NO_CASCADE_ARCH.replace("{arch}", self.arch()).replace("{release}", "5.0"));
                }
                Some(r) => {
                    if let Some(why) = crate::relbuild::unsupported(r) {
                        return Some(format!("release={r}: {why}"));
                    }
                    if let Some(why) = release_canister_unsupported(r, &self.canister, self.arch()) {
                        return Some(why);
                    }
                    // built and checked, never installed: runnable as
                    // build-only. The variant (kickstart keys) and the net
                    // are install axes, which a build-only row never reaches.
                    return None;
                }
            }
        }
        if let Some(r) = &self.release {
            // Another release's ISO comes from that release's own tree
            // (crate::relbuild); a release without such a path is skipped
            // with the reason, never built as this release's media.
            if let Some(why) = crate::relbuild::unsupported(r) {
                return Some(format!("release={r}: {why}"));
            }
            if let Some(why) = release_canister_unsupported(r, &self.canister, self.arch()) {
                return Some(why);
            }
            if let Some(why) = crate::relbuild::variant_unsupported(r, &self.variant) {
                return Some(format!("release={r}: {why}"));
            }
        }
        self.net
            .unrunnable_reason()
            .map(|r| format!("net={}: {r}", self.net))
    }
}

/// The architecture a canister axis builds media for (`fips0-aarch64`:
/// aarch64; any other: x86_64). A matrix row and a build request
/// (relbuild::req_arch) both read it here, so they never disagree.
pub fn canister_arch(canister: &str) -> &'static str {
    if canister.split('+').next().unwrap_or("").contains("aarch64") {
        "aarch64"
    } else {
        "x86_64"
    }
}

/// Another release's row asks for a canister its build path refuses
/// (relbuild::canister_ok, the check build-iso applies): skipped with the
/// reason here rather than offered and refused at the build.
fn release_canister_unsupported(r: &str, canister: &str, arch: &str) -> Option<String> {
    (!crate::relbuild::canister_ok(canister, arch)).then(|| {
        format!(
            "release={r}: canister={canister} has no {r} path (prebuilt on x86_64, fips0-<arch> on \
             another architecture; Hyper-V variants are 5.0 axes)"
        )
    })
}

/// The rows as a command sees them. Under a kernel profile (`--kernel`) every
/// row takes the canister axis `equivalent`: no canister of that kernel is
/// published, so the media can only carry one built from its own tree.
pub fn rows(cfg: &crate::config::Config) -> Result<Vec<Permutation>, String> {
    let mut all = load_file(&cfg.matrix_tsv)?;
    if cfg.kernel.is_some() {
        // another release's rows keep their axes: a profile does not apply
        // to them, and they are skipped (`profile_skip`)
        for p in all.iter_mut().filter(|p| profile_skip(cfg, p).is_none()) {
            p.canister = "equivalent".into();
        }
    }
    Ok(all)
}

/// Why a row is skipped under a kernel or systemd profile: the profile is an
/// axis of the configured release, and another release's row (a 4.0 row of
/// a 5.0 build root) has no such axis. Skipped with this reason, not
/// refused: the run's outcome is the configured release's rows.
///
/// A row names a release only when it is another one (`-` is the tree's
/// own, `parse_release`); the configured release is not compared, since a
/// profile's build root names its own tree (experimental/linux-7.3-rc4).
pub fn profile_skip(cfg: &crate::config::Config, p: &Permutation) -> Option<String> {
    let r = p.release.as_deref()?;
    let (profile, base) = match (&cfg.kernel, &cfg.systemd) {
        (Some(k), _) => (format!("kernel profile {}", k.name), k.userland.as_str()),
        (None, Some(s)) => (format!("systemd profile {}", s.name), s.base_release.as_str()),
        (None, None) => return None,
    };
    Some(format!(
        "release={r}: the {profile} is configured; it is a {base} axis and does not apply to a {r} ISO"
    ))
}

/// A matrix file on disk (tests); everything else goes through [`load_file`].
#[cfg(test)]
pub fn load(path: &std::path::Path) -> Result<Vec<Permutation>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse(&text, &path.display().to_string())
}

/// The matrix of a configuration file: built in, or the file its setting names.
pub fn load_file(f: &crate::config::DataFile) -> Result<Vec<Permutation>, String> {
    parse(&f.text()?, &f.label())
}

/// The permutations of a matrix text; `source` names it in errors.
pub fn parse(text: &str, source: &str) -> Result<Vec<Permutation>, String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = t.split_whitespace().collect();
        if f.len() < 8 {
            continue;
        }
        out.push(Permutation {
            id: f[0].into(),
            iso_type: f[1].into(),
            poi: f[2].into(),
            stig: f[3].into(),
            fs: f[4].into(),
            mode: f[5].into(),
            variant: f[6].into(),
            doc: f[7].into(),
            expect: f.get(8).copied().unwrap_or("-").into(),
            canister: f.get(9).copied().unwrap_or("prebuilt").into(),
            // An unknown token fails the whole load, naming the row. Silently
            // defaulting would run the row as plain DHCP and report a pass for
            // an axis that was never exercised.
            net: NetSpec::from_str(f.get(10).copied().unwrap_or(crate::net::DEFAULT))
                .map_err(|e| format!("{}: row '{}': {e}", source, f[0]))?,
            firmware: parse_firmware(f.get(11).copied().unwrap_or("efi"))
                .map_err(|e| format!("{}: row '{}': {e}", source, f[0]))?,
            subrelease: parse_subrelease(f.get(12).copied().unwrap_or("-"))
                .map_err(|e| format!("{}: row '{}': {e}", source, f[0]))?,
            release: parse_release(f.get(13).copied().unwrap_or("-"))
                .map_err(|e| format!("{}: row '{}': {e}", source, f[0]))?,
        });
    }
    if out.is_empty() {
        return Err(format!("no permutations parsed from {}", source));
    }
    Ok(out)
}

/// Filter by a comma-separated id list. Unknown ids are an error rather than a
/// silent no-op: asking for a row that does not exist should never look like a
/// clean run.
pub fn select(all: &[Permutation], only: Option<&str>) -> Result<Vec<Permutation>, String> {
    let Some(spec) = only else {
        return Ok(all.to_vec());
    };
    let want: Vec<&str> = spec
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let mut out = Vec::new();
    let mut missing = Vec::new();
    for id in &want {
        match all.iter().find(|p| p.id == *id) {
            Some(p) => out.push(p.clone()),
            None => missing.push(id.to_string()),
        }
    }
    if !missing.is_empty() {
        return Err(format!("unknown permutation id(s): {}", missing.join(", ")));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_subrelease_column_is_a_build_time_axis_and_typos_fail_the_load() {
        let m = parse("a01 minimal 2.8 no ext4 ks none - pass prebuilt\nr01 minimal 2.8 no ext4 ks none - pass prebuilt - - 91\nr02 minimal 2.8 no ext4 ks none - pass prebuilt - - mainline\n", "t").unwrap();
        assert_eq!(m[0].subrelease, None);
        assert_eq!(m[1].subrelease, Some(91));
        assert_eq!(m[2].subrelease, None);
        assert_eq!(m[0].iso_key(), "minimal/2.8/prebuilt");
        assert_eq!(m[1].iso_key(), "minimal/2.8/prebuilt/sr91", "another ISO than the mainline one");
        for bad in ["9", "091", "sr91", "x1"] {
            let e = parse(&format!("r09 minimal 2.8 no ext4 ks none - pass prebuilt - - {bad}\n"), "t").unwrap_err();
            assert!(e.contains("r09") && e.contains("subrelease"), "{bad}: {e}");
        }
    }

    /// Which rows pin a subrelease, and to what: r01-r03 at 91, r04-r06 at 90
    /// (6.1 kernel, prebuilt and equivalent canister), r07-r12 at 93, and the
    /// aarch64 build-only rows a02-a07. 93 builds linux 7.3.9 (SPECS/93/linux,
    /// no canister) beside linux and linux-esx 6.12 (SPECS/92/linux, the 6.12
    /// FIPS canister), and the kickstart rows boot linux-esx, so the canister
    /// axis applies there: r11 builds the equivalent canister, r12 links the
    /// prebuilt one, each with fips; r09/r10 are the POI latest pair.
    #[test]
    fn the_shipped_matrix_pins_its_subrelease_rows_and_93_carries_the_6_12_canister_rows() {
        let m = parse(include_str!("../config/permutations.tsv"), "builtin").unwrap();
        let at = |n: u32| -> Vec<&str> { m.iter().filter(|p| p.subrelease == Some(n)).map(|p| p.id.as_str()).collect() };
        assert_eq!(at(91), vec!["r01", "r02", "r03", "a02", "a03"]);
        assert_eq!(at(90), vec!["r04", "r05", "r06", "a04", "a05"]);
        assert_eq!(at(93), vec!["r07", "r08", "a06", "a07", "r09", "r10", "r11", "r12"]);
        // appended, never inserted: the rows before them keep their ordinal,
        // and with it their MAC, UUID and IP
        let tsv = include_str!("../config/permutations.tsv");
        for (id, n) in [("r08", 53), ("v01", 54), ("a09", 65), ("r09", 66), ("r12", 69)] {
            assert_eq!(crate::identity::perm_index(tsv, id), Ok(n), "{id}");
        }
        assert!(m.iter().all(|p| matches!(p.subrelease, None | Some(90) | Some(91) | Some(93))));
        let row = |id: &str| m.iter().find(|p| p.id == id).unwrap();
        let keys: Vec<(String, String, String)> = ["r09", "r10", "r11", "r12"]
            .iter()
            .map(|id| (id.to_string(), row(id).variant.clone(), row(id).iso_key()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("r09".into(), "none".into(), "minimal/latest/prebuilt/sr93".into()),
                ("r10".into(), "none".into(), "full/latest/prebuilt/sr93".into()),
                ("r11".into(), "fips".into(), "minimal/2.8/equivalent/sr93".into()),
                ("r12".into(), "fips".into(), "minimal/2.8/prebuilt/sr93".into()),
            ]
        );
        // r12 is s02 at 93 and shares r07's ISO; r11 is r03/r06 at 93
        assert_eq!(row("r12").iso_key(), row("r07").iso_key());
        for (a, b) in [("r09", "k05"), ("r10", "k13"), ("r11", "r03"), ("r12", "s02")] {
            let (a, b) = (row(a), row(b));
            assert_eq!(
                (&a.iso_type, &a.poi, &a.stig, &a.fs, &a.mode, &a.variant, &a.expect, &a.canister, &a.net, &a.firmware, &a.release),
                (&b.iso_type, &b.poi, &b.stig, &b.fs, &b.mode, &b.variant, &b.expect, &b.canister, &b.net, &b.firmware, &b.release),
                "{} mirrors {}",
                a.id,
                b.id
            );
        }
        // ids are unique: perm_index derives MAC, UUID and IP from them
        let mut ids: Vec<&str> = m.iter().map(|p| p.id.as_str()).collect();
        ids.sort();
        let n = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), n, "duplicate permutation id");
    }

    /// Another release's row with a canister its build path refuses
    /// (relbuild::canister_ok) is skipped with the reason, never offered and
    /// then refused at the build; the canisters the path takes are offered.
    #[test]
    fn a_release_row_with_a_canister_its_path_refuses_is_skipped() {
        let m = parse(
            "x01 minimal 2.7 no ext4 ks none - pass prebuilt+hyperv - - - 4.0\n\
             x02 minimal 2.7 no ext4 ks none - pass equivalent - - - 4.0\n\
             x03 minimal 2.7 no ext4 ks none - pass prebuilt - - - 4.0\n\
             x04 minimal 2.7 no ext4 ks none - pass fips0-aarch64+hyperv - - - 4.0\n\
             x05 minimal 2.7 no ext4 ks none - pass fips0-aarch64 - - - 4.0",
            "t",
        )
        .unwrap();
        for p in &m[..2] {
            let why = p.unrunnable_reason_on("x86_64", true).unwrap_or_default();
            assert!(why.contains("has no 4.0 path"), "{}: {why}", p.id);
        }
        assert_eq!(m[2].unrunnable_reason_on("x86_64", true), None);
        assert!(m[3].unrunnable_reason_on("x86_64", true).unwrap_or_default().contains("has no 4.0 path"));
        assert_eq!(m[4].unrunnable_reason_on("x86_64", true), None, "emulated, build-only");
        assert_eq!(m[4].unrunnable_reason_on("aarch64", true), None, "native on an aarch64 host");
        assert_eq!(canister_arch("fips0-aarch64+hyperv"), "aarch64");
        assert_eq!(canister_arch("prebuilt"), "x86_64");
    }

    /// The release axis: `-` is the tree's own, 4.0 is another ISO with its
    /// own cache key, a typo fails the load, and a 4.0 row is recorded and
    /// skipped with the reason rather than built as 5.0 media.
    #[test]
    fn the_release_column_is_a_build_time_axis_and_only_a_release_with_a_build_path_runs() {
        let m = parse(
            "x01 minimal 2.7 no ext4 ks none - pass prebuilt - - - 4.0\nx02 minimal 2.8 no ext4 ks none - pass prebuilt",
            "t",
        )
        .unwrap();
        assert_eq!(m[0].release.as_deref(), Some("4.0"));
        assert_eq!(m[1].release, None);
        assert_eq!(m[0].iso_key(), "minimal/2.7/prebuilt/rel4.0");
        assert_eq!(m[1].iso_key(), "minimal/2.8/prebuilt");
        assert_eq!(m[0].unrunnable_reason_with(false), None, "4.0 builds from its own tree (relbuild)");
        let six = parse("x03 minimal 2.7 no ext4 ks none - pass prebuilt - - - 6.0", "t").unwrap();
        let why = six[0].unrunnable_reason_with(false).expect("6.0 has no build path");
        assert!(why.contains("release=6.0") && why.contains("no build path"), "{why}");
        assert!(!m[0].is_build_only(), "4.0 x86_64 media would be installable once built");
        for bad in ["4", "5.1", "four"] {
            let e = parse(&format!("x01 minimal 2.7 no ext4 ks none - pass prebuilt - - - {bad}"), "t").unwrap_err();
            assert!(e.contains("x01") && e.contains("release"), "{bad}: {e}");
        }
        let shipped = parse(include_str!("../config/permutations.tsv"), "builtin").unwrap();
        let rel: Vec<&str> = shipped.iter().filter(|p| p.release.is_some()).map(|p| p.id.as_str()).collect();
        // v03 asks for FIPS through a kickstart key 4.0's installer lacks
        let v03 = shipped.iter().find(|p| p.id == "v03").unwrap();
        assert!(v03.unrunnable_reason_with(false).unwrap().contains("security"));
        for id in ["v01", "v02"] {
            assert_eq!(shipped.iter().find(|p| p.id == id).unwrap().unrunnable_reason_with(false), None, "{id}");
        }
        assert_eq!(rel, vec!["v01", "v02", "v03", "a08", "a09"]);
    }

    /// Every aarch64 row is build-only on x86_64 and listed with a reason, so
    /// `run --all` (the sync gate) records it instead of failing a refused build.
    #[test]
    fn the_shipped_aarch64_rows_are_build_only_and_never_reach_a_run_on_x86_64() {
        if std::env::consts::ARCH != "x86_64" {
            return;
        }
        let m = parse(include_str!("../config/permutations.tsv"), "builtin").unwrap();
        let bo: Vec<&str> = m.iter().filter(|p| p.is_build_only()).map(|p| p.id.as_str()).collect();
        assert_eq!(bo, vec!["c02", "a01", "a02", "a03", "a04", "a05", "a06", "a07", "a08", "a09"]);
        for p in m.iter().filter(|p| p.is_build_only()) {
            // without an emulation handler none of them can even be built
            assert!(p.unrunnable_reason_with(false).is_some_and(|w| w.starts_with("build-only")), "{}", p.id);
            // with one, the 4.0 rows are built (relbuild) and the 5.0 rows are
            // not: the 5.0 cascade is native
            let with = p.unrunnable_reason_with(true);
            if p.release.is_some() {
                assert_eq!(with, None, "{} builds under emulation", p.id);
            } else {
                let w = with.unwrap_or_default();
                assert!(w.starts_with("build-only") && w.contains("cascade"), "{}: {w}", p.id);
            }
        }
    }

    /// The one emulated path is aarch64 media on x86_64: on an aarch64 host
    /// an x86_64 row is skipped with its reason, never built as aarch64 media.
    #[test]
    fn only_aarch64_on_x86_64_is_built_under_emulation() {
        let m = parse(include_str!("../config/permutations.tsv"), "builtin").unwrap();
        let row = |id: &str| m.iter().find(|p| p.id == id).unwrap().clone();
        let why = row("v01").unrunnable_reason_on("aarch64", true).unwrap();
        assert!(why.contains("no emulated path for x86_64"), "{why}");
        assert_eq!(row("a08").unrunnable_reason_on("x86_64", true), None);
        assert!(row("a08").unrunnable_reason_on("x86_64", false).unwrap().contains("binfmt"));
        assert_eq!(row("v01").unrunnable_reason_on("x86_64", false), None);
        assert!(row("a08").unrunnable_reason_on("riscv64", true).unwrap().contains("no emulated path for aarch64"));
    }

    fn row_with(canister: &str, net: &str) -> Permutation {
        Permutation {
            id: "x".into(),
            iso_type: "full".into(),
            poi: "2.8".into(),
            stig: "no".into(),
            fs: "ext4".into(),
            mode: "ks".into(),
            variant: "none".into(),
            doc: "untested".into(),
            expect: "pass".into(),
            canister: canister.into(),
            net: NetSpec::from_str(net).unwrap(),
            firmware: "efi".into(),
            subrelease: None,
            release: None,
        }
    }

    /// A row with no firmware column is the EFI VM every row has always been;
    /// a `bios` token is carried; anything else fails the load naming the row,
    /// for the same reason a bad net token does. The firmware never reaches
    /// the ISO cache: the same medium serves both firmwares.
    #[test]
    fn the_firmware_column_defaults_to_efi_accepts_bios_and_rejects_typos() {
        let d = crate::safepath::test_base().join(format!("sk-matrix-fw-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("permutations.tsv");
        std::fs::write(
            &f,
            "k09      full      2.8     no    ext4   ks    none        untested   pass   prebuilt\n\
             b01      minimal   2.8     no    ext4   ks    none        works      pass   prebuilt    v4-dhcp-untag    bios\n\
             b02      minimal   latest  no    ext4   ks    none        fails      pass   prebuilt    -                efi\n",
        )
        .unwrap();
        let rows = load(&f).unwrap();
        assert_eq!(rows[0].firmware, "efi");
        assert_eq!(rows[1].firmware, "bios");
        assert_eq!(rows[2].firmware, "efi");
        assert!(rows[2].net.is_default());
        assert_eq!(rows[1].iso_key(), "minimal/2.8/prebuilt");
        std::fs::write(
            &f,
            "b99      minimal   2.8     no    ext4   ks    none        works      pass   prebuilt    v4-dhcp-untag    uefi\n",
        )
        .unwrap();
        let e = load(&f).unwrap_err();
        std::fs::remove_dir_all(&d).ok();
        assert!(e.contains("b99") && e.contains("uefi"), "{e}");
    }

    /// The file is whitespace-aligned despite the .tsv name. Splitting on '\t'
    /// yields zero rows and `load` would then have to invent an error, so the
    /// separator is the property to pin.
    #[test]
    fn a_whitespace_aligned_row_parses_including_the_canister_column() {
        let d = crate::safepath::test_base().join(format!("sk-matrix-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("permutations.tsv");
        std::fs::write(
            &f,
            "# comment\n\
             k09      full      2.8     no    ext4   ks    none        untested   pass   prebuilt\n\
             c01      full      2.8     no    ext4   ks    none        untested   pass    equivalent\n\
             n04      minimal   2.8     no    ext4   ks    none        untested   pass    prebuilt    v4-static-vlan100\n",
        )
        .unwrap();
        let rows = load(&f).unwrap();
        std::fs::remove_dir_all(&d).ok();

        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].id, "c01");
        assert_eq!(rows[1].canister, "equivalent");
        // A row with no net column parses, and lands on the token every
        // pre-existing row has always used.
        assert!(rows[1].net.is_default(), "{}", rows[1].net);
        assert_eq!(rows[2].net.vlan, Some(100));
        assert_eq!(rows[2].net.schema(), crate::net::Schema::V2);
    }

    /// The parser is the only place a typo in this axis can be caught: POI
    /// validates only the top-level keys of a kickstart, so a misspelt key
    /// inside `network` is silently ignored and yields a guest with no address
    /// and no error. A bad token must therefore fail the LOAD, naming the row,
    /// rather than quietly running as plain DHCP and reporting a pass for an
    /// axis nothing exercised.
    #[test]
    fn a_bad_net_token_fails_the_load_and_names_the_row() {
        let d = crate::safepath::test_base().join(format!("sk-matrix-net-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("permutations.tsv");
        std::fs::write(
            &f,
            "n99      minimal   2.8     no    ext4   ks    none        untested   pass    prebuilt    v4-dhpc-untag\n",
        )
        .unwrap();
        let e = load(&f).unwrap_err();
        std::fs::remove_dir_all(&d).ok();
        assert!(e.contains("n99"), "{e}");
        assert!(e.contains("v4-dhpc-untag"), "{e}");
    }

    /// Five network rows must cost five installs and no ISO builds. If `net`
    /// ever reached iso_key, the cache would fan out fivefold and each row
    /// would demand a multi-hour build for media identical to k01's.
    #[test]
    fn the_network_axis_never_reaches_the_iso_cache() {
        let base = row_with("prebuilt", "v4-dhcp-untag");
        for token in [
            "v4-static-untag",
            "dual-static-untag",
            "v6-static-untag",
            "v4-static-vlan100",
            "v4-dhcp-vlan100",
        ] {
            assert_eq!(
                row_with("prebuilt", token).iso_key(),
                base.iso_key(),
                "net={token} must not create a new ISO"
            );
        }
    }

    /// A DHCPv6 row has no server to lease from on this host - VMnetDHCP.exe is
    /// IPv4-only - so it is recorded as unrunnable rather than run and failed,
    /// on the c02 precedent. The REASON is what plan prints.
    #[test]
    fn an_environmentally_impossible_net_row_is_unrunnable_with_a_reason() {
        let r = row_with("prebuilt", "v6-dhcp-untag");
        assert!(r.is_unrunnable_here());
        let why = r.unrunnable_reason().unwrap();
        assert!(why.contains("DHCPv6"), "{why}");
        assert!(!row_with("prebuilt", "v6-static-untag").is_unrunnable_here());
    }

    /// c01 and k09 differ in exactly one axis, and that axis is build-time. If
    /// the canister ever dropped out of iso_key the equivalent row would reuse
    /// the cached prebuilt ISO and report a verdict about the wrong artefact -
    /// which is the same class of silent no-op canister=build turned out to be.
    #[test]
    fn the_equivalent_row_cannot_reuse_the_prebuilt_iso() {
        let row = |canister: &str| row_with(canister, crate::net::DEFAULT);
        assert_ne!(row("prebuilt").iso_key(), row("equivalent").iso_key());
        assert_eq!(row("equivalent").iso_key(), "full/2.8/equivalent");
        // and an equivalent row is autonomous: mode=ks needs no operator.
        assert!(!row("equivalent").needs_operator());
        // fips0-aarch64 is the only value that gates on the host arch.
        assert!(!row("equivalent").is_unrunnable_here());
        assert_eq!(
            row("fips0-aarch64").unrunnable_reason_with(false).is_some(),
            std::env::consts::ARCH != "aarch64"
        );
    }

    /// The canister column carries the mode and any build variants joined with
    /// `+`, so the TSV keeps its shape and every pre-existing row still parses.
    /// `fips0-aarch64` was previously unparseable as a canister mode at all.
    #[test]
    fn a_plus_joined_canister_column_splits_into_canister_and_variants() {
        let hv = row_with("prebuilt+hyperv", crate::net::DEFAULT);
        assert_eq!(hv.canister_mode(), "prebuilt");
        assert_eq!(hv.build_variants(), vec!["hyperv"]);
        assert!(hv.wants_hyperv());

        let plain = row_with("prebuilt", crate::net::DEFAULT);
        assert!(
            plain.build_variants().is_empty(),
            "a bare column has no variants"
        );
        assert!(!plain.wants_hyperv());
        assert_eq!(plain.arch(), "x86_64");

        // fips0-aarch64 names an ARCH as well as a mode; the remainder is a
        // plain prebuilt build, which is what makes it parseable at last.
        let a = row_with("fips0-aarch64+hyperv", crate::net::DEFAULT);
        assert_eq!(a.canister_mode(), "prebuilt");
        assert_eq!(a.arch(), "aarch64");
        assert!(a.wants_hyperv());

        // Whatever comes out of canister_mode must be something the build
        // layer actually accepts, or the split is decorative.
        for r in [&hv, &plain, &a] {
            assert!(
                crate::buildmode::CanisterMode::parse(r.canister_mode()).is_ok(),
                "canister_mode() gave {:?}, which CanisterMode::parse rejects",
                r.canister_mode()
            );
        }
    }

    /// A `+hyperv` ISO is a DIFFERENT artefact. If it shared an iso_key with
    /// the plain row it would reuse the cached non-Hyper-V media and report a
    /// verdict about an ISO that was never built.
    #[test]
    fn iso_key_distinguishes_hyperv_isos() {
        let plain = row_with("prebuilt", crate::net::DEFAULT);
        let hv = row_with("prebuilt+hyperv", crate::net::DEFAULT);
        assert_ne!(plain.iso_key(), hv.iso_key());
        assert_eq!(hv.iso_key(), "full/2.8/prebuilt+hyperv");
        assert_eq!(plain.iso_key(), "full/2.8/prebuilt");
    }

    /// Building is not running. A 5.0 aarch64 row cannot be installed and
    /// booted by VMware on x86_64, and with or without a qemu-aarch64 handler
    /// it is not built either: the reason says which of the two stops it.
    #[test]
    fn a_5_0_aarch64_row_is_unrunnable_on_x86_64_even_with_an_arm64_builder() {
        let r = row_with("fips0-aarch64+hyperv", crate::net::DEFAULT);
        if std::env::consts::ARCH == "aarch64" {
            assert!(r.unrunnable_reason_with(true).is_none());
            assert!(r.unrunnable_reason_with(false).is_none());
            return;
        }
        let with = r.unrunnable_reason_with(true).expect("unrunnable even with a builder");
        let without = r.unrunnable_reason_with(false).expect("unrunnable without a builder");
        for why in [&with, &without] {
            assert!(why.contains("cannot run its guest") && why.starts_with("build-only"), "{why}");
        }
        assert!(with.contains("5.0 cascade") && with.contains("no build path"), "{with}");
        assert!(without.contains("no qemu-aarch64 binfmt handler"), "{without}");
        assert!(r.is_build_only());
    }
    /// A kernel or systemd profile is a 5.0 axis: another release's rows are
    /// skipped with the reason and keep their own axes; the 5.0 rows take it.
    #[test]
    fn a_profile_skips_another_releases_rows_with_a_reason() {
        let mut cfg = crate::config::Config::defaults();
        let all = rows(&cfg).unwrap();
        let other: Vec<&Permutation> = all.iter().filter(|p| p.release.is_some()).collect();
        assert!(!other.is_empty(), "the matrix has rows of another release");
        assert!(all.iter().all(|p| profile_skip(&cfg, p).is_none()), "no profile: nothing skipped");
        cfg.systemd = Some(crate::config::SystemdAxis {
            name: "262.2".into(),
            nevr: "262.2-1.ph5".into(),
            profile_sha256: String::new(),
            base_release: cfg.release.clone(),
            gate_stage: std::path::PathBuf::new(),
        });
        for p in &all {
            let why = profile_skip(&cfg, p);
            if other.iter().any(|o| o.id == p.id) {
                let why = why.unwrap();
                assert!(why.contains("systemd profile 262.2") && why.contains(&format!("a {} axis", cfg.release)) && why.contains("does not apply"), "{why}");
            } else {
                assert!(why.is_none(), "{} is a {} row", p.id, cfg.release);
            }
        }
        cfg.systemd = None;
        cfg.kernel = Some(crate::config::KernelAxis { name: "7.3".into(), nevr: "7.3.9-1.ph5".into(), userland: "5.0".into(), installer_release_bump: 0 });
        let under = rows(&cfg).unwrap();
        for p in &under {
            if other.iter().any(|o| o.id == p.id) {
                let before = all.iter().find(|q| q.id == p.id).unwrap();
                assert_eq!(p.canister, before.canister, "{} keeps its canister", p.id);
                assert!(profile_skip(&cfg, p).unwrap().contains("kernel profile 7.3"));
            } else {
                assert_eq!(p.canister, "equivalent", "{}", p.id);
            }
        }
    }

}

/// The canister mode of a matrix canister value: `prebuilt+hyperv` ->
/// `prebuilt`. `fips0-aarch64` names an ARCH as well as a mode; the arch half
/// is consumed by `arch()` and the remainder is a plain prebuilt build.
pub fn canister_mode_of(canister: &str) -> &str {
    let head = canister.split('+').next().unwrap_or("prebuilt");
    match head {
        "fips0-aarch64" => "prebuilt",
        other => other,
    }
}
