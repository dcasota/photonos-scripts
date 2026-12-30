//! Running the oracle against one installed permutation and harvesting its
//! logs. Ported from mc-verify.sh.
//!
//! This phase CONSUMES what the install phase proved (mc-facts.env) and does
//! not re-derive it. Re-deriving is what produced a false k01 FAIL(2): the
//! installed system is serial-silent unless the kickstart's grub edit takes,
//! and re-querying the guest IP races first boot.

use crate::config::Config;
use crate::evidence::{Checks, Status};
use crate::guest::{self, Guest};
use crate::matrix::Permutation;
use crate::{install, oracle, vmware, winpath};
use std::fs;
use std::path::PathBuf;

/// How long verification waits for sshd once the install declared the guest
/// up. That signal is a DHCP lease under the guest's own hostname, which comes
/// before sshd listens. On 2026-09-13 every other STIG row answered 15-20s
/// after its lease; k16 was probed once at 12s and scored a false FAIL.
const SSH_READY_BUDGET_SECS: u64 = 120;
const SSH_RETRY_INTERVAL_SECS: u64 = 5;

/// systemd-networkd-wait-online's default --timeout (man page: 120 s); the
/// image's unit passes none. sshd is ordered after cloud-init.service, which
/// waits for network-online.target, so on a row whose stranded link makes
/// wait-online fail (NetSpec::expects_wait_online_failure) sshd listens only
/// after this timeout: n05 measured sshd at 2 min 11 s into userspace with
/// wait-online at "2min 193ms" (2026-10-25), and failed the plain budget
/// twice that day.
const WAIT_ONLINE_DEFAULT_TIMEOUT_SECS: u64 = 120;

/// How long to wait for sshd on this row.
pub fn ssh_ready_budget(p: &Permutation) -> u64 {
    SSH_READY_BUDGET_SECS + if p.net.expects_wait_online_failure() { WAIT_ONLINE_DEFAULT_TIMEOUT_SECS } else { 0 }
}

pub struct Verified {
    pub checks: Checks,
    pub harvest: PathBuf,
}

/// The configuration a row's kernel and canister are read with: the row's
/// subrelease build root (`Config::for_subrelease`), as its build read them,
/// or - when that root is absent (a cached ISO verified on another host, a
/// cleaned root) - the given tree pinned to the row's subrelease. `true` when
/// the row's own root was used.
pub(crate) fn row_tree_cfg(cfg: &Config, p: &Permutation) -> (Config, bool) {
    let own = cfg.for_subrelease(p.subrelease);
    if own.photon_tree.join("build-config.json").is_file() {
        return (own, true);
    }
    let mut c = cfg.clone();
    if p.subrelease.is_some() {
        c.subrelease = p.subrelease;
    }
    (c, false)
}

pub fn run(
    cfg: &Config,
    p: &Permutation,
    ip_override: Option<&str>,
    stamp: &str,
    lifecycle: Option<&crate::pkglife::Opts>,
    iso_override: Option<&std::path::Path>,
    log: &mut dyn FnMut(&str),
) -> Result<Verified, String> {
    // a generic equivalent row's canister is the generic kernel's
    // (Config::canister_flavour), as its build made it
    let row_cfg;
    let cfg = if let Some(f) = p.canister_flavour() {
        row_cfg = {
            let mut c = cfg.clone();
            c.canister_flavour = f.to_string();
            c
        };
        &row_cfg
    } else {
        cfg
    };
    let dir = cfg.vm_dir(&p.id);
    let serial = cfg.serial_log(&p.id);

    let mut c = Checks::init(&cfg.results_dir, &p.id, stamp)?;
    c.attribution = crate::evidence::load_attribution_file(&cfg.check_prs)?;
    // Reports are versioned too: harvested logs live beside the checks file
    // that names them, and logs-latest is a pointer, never storage.
    let harvest = cfg.results_dir.join(&p.id).join(format!("logs-{stamp}"));
    fs::create_dir_all(&harvest).map_err(|e| format!("{}: {e}", harvest.display()))?;
    let link = cfg.results_dir.join(&p.id).join("logs-latest");
    let _ = fs::remove_file(&link);
    let _ = std::os::unix::fs::symlink(format!("logs-{stamp}"), &link);

    log(&format!(
        "== {}  iso={} poi={} stig={} fs={} mode={} ==",
        p.id, p.iso_type, p.poi, p.stig, p.fs, p.mode
    ));
    c.check(
        "meta.doc_verdict",
        Status::Info,
        "",
        &p.doc,
        "what ISO-PERMUTATION-MATRIX.md records",
    );
    c.check(
        "meta.expected",
        Status::Info,
        "",
        &p.expect,
        "expected with all PRs applied",
    );
    // Provenance for every FIPS verdict in this file. A canister built locally
    // is functionally equivalent and carries NO CMVP certificate, so a result
    // taken against one must never be read as a compliance claim. Recording it
    // here means the evidence carries the caveat, not just the report that
    // cites it.
    //
    // The kernel NEVR is read from this row's VARIANT PATCH, not from the
    // pristine spec: the patch is what sets Release, and `resolve` resets SPECS
    // to pristine between builds, so a detection taken from the tree answers
    // for a kernel nobody built. That is the same mistake `detect_for` exists
    // to prevent, and it reached here too.
    //
    // An `equivalent` row must ask for the nevr the EMBEDDED patch produces.
    // That patch is applied on top of the variant patch and bumps Release
    // again (linux 3 -> 4), so `kernel_nevr` - which deliberately does not
    // read it - answers for a kernel this row never booted. The build path
    // already uses `equivalent_kernel_nevr` for exactly this reason, and its
    // own doc comment predicts the consequence of getting it wrong here:
    // "the guest-side assertion would then correctly fail". It did: c03 read
    // expected=6.12.107-3.ph5 against an actual of 6.12.107-4.ph5, marking a
    // correctly linked canister as a failure.
    //
    // And from the tree of the row's SUBRELEASE, as its build read it: `cfg`
    // is the mainline one, whose generic linux at 92 is SPECS/92/linux, while
    // a row pinned to 93 boots SPECS/93/linux. r13 (gate job 178) read
    // expected=6.12.123-7.ph5 against the 7.3.9-2.ph5 it had built and
    // booted. A kernel profile names its NEVR itself.
    let (tree_cfg, own_root) = row_tree_cfg(cfg, p);
    if !own_root {
        c.check(
            "meta.subrelease_tree",
            Status::Info,
            "",
            &format!("{} at subrelease {}", tree_cfg.photon_tree.display(), p.subrelease.map_or("-".into(), |n| n.to_string())),
            "the row's own build root is absent: its kernel and canister are read from the mainline tree at the row's subrelease",
        );
    }
    let patch = tree_cfg.variant_patches.join(format!("poi-{}.patch", p.poi));
    let kernel = match &tree_cfg.kernel {
        Some(k) => Ok(k.nevr.clone()),
        None if p.canister == "equivalent" => crate::build::equivalent_kernel_nevr(&tree_cfg, &patch),
        None => crate::build::kernel_nevr(&tree_cfg, &patch),
    };
    if let Some(k) = &cfg.kernel {
        c.check(
            "meta.kernel",
            Status::Info,
            "",
            &format!("{} ({})", k.name, k.nevr),
            "kernel profile these media were built with (sharukhan --kernel)",
        );
    }
    // A prebuilt row links the PINNED published canister, exactly as 5.0
    // ships - it never asks for one matched to its kernel level. detect_for
    // asks precisely that, so with a locally built 6.12.111 canister in the
    // stage it labelled k03 (prebuilt, canister 6.12.60-18) "equivalent (NOT
    // CMVP validated)" on 2026-09-27: a false caveat on a certified row, and
    // the same wording that must stay trustworthy on the rows it is true for.
    let origin = if p.canister == "prebuilt" {
        match crate::build::spec_canister_pin(&tree_cfg) {
            Some(pin) => format!("certified (the published linux-fips-canister-{pin}, linked as 5.0 ships it)"),
            None => "unknown (no fips_canister_version pin in the kernel spec)".to_string(),
        }
    } else {
        let lookup = match &cfg.kernel {
            // published canisters live in the userland release's repo
            Some(k) => {
                let mut q = cfg.clone();
                q.release = k.userland.clone();
                q
            }
            None => tree_cfg.clone(),
        };
        crate::canister::detect_for(&lookup, std::env::consts::ARCH, kernel.as_deref().ok())
        .map(|st| {
            let label = st.label();
            if st.is_validated() {
                label.to_string()
            } else {
                format!("{label} (NOT CMVP validated)")
            }
        })
        .unwrap_or_else(|e| format!("unknown ({e})"))
    };
    c.check(
        "meta.canister_origin",
        Status::Info,
        "",
        &origin,
        &format!(
            "which canister this kernel carries with canister={}; only 'certified' \
             may be reported as compliant",
            p.canister
        ),
    );
    // What guest.canister_based_on must read. Decided from the row's axis, not
    // from what the guest happens to say: an equivalent build that fell back to
    // the certified canister has to FAIL, and it can only do that against an
    // expectation formed before the answer is seen.
    // A generic equivalent row boots linux itself: uname -r is exactly the
    // NEVR its canister was built from, nothing appended (an RPM build adds
    // no "+" of a dirty git tree, no flavour suffix).
    let exact_kernel = if p.canister_flavour() == Some("linux") { kernel.as_ref().ok().cloned() } else { None };
    let want = oracle::canister_expectation(&p.canister, kernel);

    // --- media -----------------------------------------------------------
    // Do not hardcode the canister mode: an ISO built with --canister
    // build|acvp|kat lives under a different cache key, and silently reading
    // the prebuilt one would verify an artefact the permutation never used.
    // The ISO the VM was created with (`create-vm --iso`) when given: media
    // checks and the package lifecycle must read the medium under test, and
    // the lifecycle still proves the VMX holds exactly this file.
    let iso = match iso_override {
        Some(i) => {
            if !i.is_file() {
                return Err(format!("--iso {}: not a file", i.display()));
            }
            i.to_path_buf()
        }
        None => crate::build::IsoRequest::for_row(&p, cfg).dir(cfg).join("photon.iso"),
    };
    if iso.is_file() {
        // Both ISO types. This was `if p.iso_type == "minimal"`, inherited from
        // the bash with no reason recorded, and it dropped four checks from
        // every full row SILENTLY - the count fell from 37 to 33 with not even
        // a Skip to say why. Among them media.poi_rpm, which is what caught a
        // 2.9-4 installer shipping on an ISO built for the 2.8 variant, and
        // media.negative_control, which exists so a broken extraction cannot
        // make every presence check vacuously pass. The full media carries
        // 1927 RPMs against the minimal's 290: it is the likelier place for a
        // stale one to hide, not the safer one.
        //
        // Only the STIG set was ever minimal-specific - its list is documented
        // as what the matrix records ABSENT from minimal media - and it is
        // satisfied on the full media too, verified against the built ISO.
        oracle::media(&iso, &p.iso_type, &mut c);
    } else {
        c.check(
            "media.iso",
            Status::Skip,
            "",
            "",
            &format!("no cached ISO at {}", iso.display()),
        );
    }

    // --- what the install phase established -------------------------------
    let facts = install::read_facts(&dir);
    let install_result = facts.as_ref().map(|f| f.install_result.clone());
    let mut ip = ip_override.map(str::to_string).unwrap_or_default();
    if ip.is_empty() {
        if let Some(f) = &facts {
            if !f.guest_ip.is_empty() {
                ip = f.guest_ip.clone();
            }
        }
    }

    // --- install phase ----------------------------------------------------
    let _ = fs::copy(&serial, harvest.join("serial.log"));
    oracle::install(&serial, install_result.as_deref(), &mut c);
    oracle::boot_menu(facts.as_ref().map(|f| f.boot_menu.as_str()), &mut c);

    // --- guest ------------------------------------------------------------
    // Discover the address rather than assuming it: an interactive install may
    // have taken a DHCP lease the kickstart never pinned. vmrun.exe is a
    // Windows binary, so it is asked with the WINDOWS path - handed a
    // /mnt/c/... argument it names a file it cannot open and answers nothing,
    // which is indistinguishable from a guest that has not booted.
    // The boot wait ended with WSL interop down and nothing seen (the oracle
    // marked the row inconclusive): while interop is still down vmrun cannot
    // answer - asking it would only sit through another outage - and an
    // address nobody could ask for is unknown, not missing.
    if ip.is_empty() && c.inconclusive.is_some() && crate::vm::interop_down() {
        c.check(
            "guest.ip",
            Status::Info,
            "discovered",
            "unknown",
            "not asked: WSL interop to Windows is down, vmrun cannot answer",
        );
        log(&c.summary());
        return Ok(Verified { checks: c, harvest });
    }
    if ip.is_empty() {
        if let Ok(vmx_win) = winpath::win_path_checked(&cfg.vmx_path(&p.id).to_string_lossy()) {
            if let Some(found) = vmware::guest_ip(&cfg.vmrun, &vmx_win, true) {
                ip = found;
            }
        }
    }

    if ip.is_empty() {
        c.check(
            "guest.ip",
            Status::Fail,
            "discovered",
            "none",
            "vmrun getGuestIPAddress returned nothing and the install recorded no address",
        );
        log(&c.summary());
        return Ok(Verified { checks: c, harvest });
    }

    c.check("guest.ip", Status::Info, "", &ip, "");
    let g = Guest::new(&cfg.ssh_user, &ip, &cfg.ssh_key(), 10);
    let started = std::time::Instant::now();
    let budget = ssh_ready_budget(p);
    let mut attempts = 1;
    let mut probe = g.reachable();
    while !probe.ok
        && guest::transport_not_ready(&probe.stderr)
        && started.elapsed().as_secs() + SSH_RETRY_INTERVAL_SECS < budget
    {
        log(&format!(
            "ssh to {ip} not ready {}s in (attempt {attempts}): {}; retrying in {SSH_RETRY_INTERVAL_SECS}s",
            started.elapsed().as_secs(),
            probe.stderr.trim()
        ));
        std::thread::sleep(std::time::Duration::from_secs(SSH_RETRY_INTERVAL_SECS));
        attempts += 1;
        probe = g.reachable();
    }
    if probe.ok {
        oracle::guest(
            &g,
            &p.stig,
            &p.fs,
            &want,
            &p.net,
            &p.firmware,
            cfg.kernel.as_ref().map(|k| k.nevr.as_str()),
            exact_kernel.as_deref(),
            cfg.systemd.as_ref().map(|s| s.nevr.as_str()),
            &mut c,
        );
        oracle::harvest(&g, &harvest, cfg.guest_password().ok(), &mut c);
        // Opt-in, and deliberately AFTER the read-only oracle: this phase
        // mutates the guest (ADR-0008), so everything verify asserts about the
        // installed system is recorded before the first package touches it.
        if let Some(o) = lifecycle {
            if !iso.is_file() {
                c.check(
                    "pkg.media_attached",
                    Status::Fail,
                    "the row's ISO",
                    "absent",
                    &format!(
                        "no cached ISO at {}: the package source is the row's own media",
                        iso.display()
                    ),
                );
            } else {
                let before = c.fail;
                let t = crate::pkglife::Target {
                    cfg,
                    perm: p,
                    iso: &iso,
                    ip: &ip,
                    stamp,
                };
                match crate::pkglife::run(&t, &mut c, before, o, log) {
                    Ok(s) => log(&format!(
                        "package lifecycle: {} pass, {} fail, {} skip, {} not reached{}",
                        s.pass,
                        s.fail,
                        s.skip,
                        s.not_reached,
                        s.aborted
                            .map(|a| format!(" (stopped: {a})"))
                            .unwrap_or_default()
                    )),
                    Err(e) => {
                        if c.fail == before {
                            c.check(
                                "pkg.lifecycle",
                                Status::Fail,
                                "completed",
                                "aborted",
                                &e,
                            );
                        }
                        log(&format!("package lifecycle aborted: {e}"));
                    }
                }
            }
        }
    } else {
        // ssh's own words are the finding, not a footnote to it: s02 is
        // unreachable because FIPS-constrained crypto refuses the algorithms
        // sshd advertised, and the ONLY thing that says so is this text.
        let why = probe.stderr.trim();
        let _ = fs::write(harvest.join("ssh-error.txt"), &probe.stderr);
        c.check(
            "guest.ssh",
            Status::Fail,
            "reachable",
            "unreachable",
            &format!(
                "no ssh to {ip} as {} after {attempts} attempt(s) over {}s: {why}",
                cfg.ssh_user,
                started.elapsed().as_secs()
            ),
        );
    }

    log(&c.summary());
    Ok(Verified { checks: c, harvest })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_row_with_a_stranded_link_waits_for_wait_online_too() {
        let m = crate::matrix::load(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/permutations.tsv")).unwrap();
        let longer: Vec<&str> = m.iter().filter(|p| ssh_ready_budget(p) > SSH_READY_BUDGET_SECS).map(|p| p.id.as_str()).collect();
        assert_eq!(longer, ["n05"], "the legacy VLAN row is the one whose wait-online cannot succeed here");
        let n05 = m.iter().find(|p| p.id == "n05").unwrap();
        assert_eq!(ssh_ready_budget(n05), 240);
        assert!(m.iter().filter(|p| p.id != "n05").all(|p| ssh_ready_budget(p) == 120));
    }

    /// A pinned row's kernel and canister are read at its subrelease: from
    /// its own build root, or from the mainline tree pinned to it when that
    /// root is absent - never from the mainline tree at the mainline
    /// subrelease (r13, gate job 178: expected 6.12.123-7 for the 7.3.9-2 it
    /// booted).
    #[test]
    fn a_pinned_row_is_verified_at_its_subrelease() {
        let all = crate::matrix::parse(include_str!("../config/permutations.tsv"), "builtin").unwrap();
        let mut r13 = all.iter().find(|p| p.id == "r13").unwrap().clone();
        let spec93 = "%global build_if %{photon_subrelease} >= 93\nName: linux\nVersion: 7.3.9\nRelease: 2%{?dist}\n\
                      %if 0%{?canister73_equivalent}\n%define fips_canister_version %{fips_canister73_override}\n%endif\n";
        let main = crate::specresolve::test_sr93_tree("vsub-main", false, 92);
        std::fs::write(main.join("SPECS/93/linux/linux.spec"), spec93).unwrap();
        let mut cfg = Config::for_test(&main);
        cfg.canister_flavour = "linux".into();
        cfg.work = crate::safepath::test_base().join(format!("shk-vsub-work-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cfg.work);
        let patch = cfg.variant_patches.join("poi-2.8.patch");

        // no sr93-root: the mainline tree, pinned to 93
        let (t, own) = row_tree_cfg(&cfg, &r13);
        assert!(!own);
        assert_eq!(t.photon_tree, main);
        assert_eq!(crate::build::equivalent_kernel_nevr(&t, &patch).unwrap(), "7.3.9-2.ph5");
        let specs = crate::canister::Specs::under_for_sub(&t.photon_tree, t.build_subrelease(), &t.canister_flavour).unwrap();
        assert!(specs.linux.ends_with("SPECS/93/linux/linux.spec"), "{}", specs.linux.display());
        // the mainline tree at its own subrelease answers for the 6.12 kernel
        assert_eq!(crate::build::equivalent_kernel_nevr(&cfg, &patch).unwrap(), "6.12.123-6.ph5");
        let specs92 = crate::canister::Specs::under_for(&main, "linux").unwrap();
        assert!(specs92.linux.ends_with("SPECS/92/linux/linux.spec"), "{}", specs92.linux.display());

        // the row's own root, when it exists
        let sr = crate::specresolve::test_sr93_tree("vsub-sr93", false, 93);
        std::fs::write(sr.join("SPECS/93/linux/linux.spec"), spec93).unwrap();
        std::fs::create_dir_all(cfg.work.join("sr93-root")).unwrap();
        let own_tree = cfg.work.join("sr93-root").join(&cfg.release);
        std::fs::rename(&sr, &own_tree).unwrap();
        let (t, own) = row_tree_cfg(&cfg, &r13);
        assert!(own);
        assert_eq!(t.photon_tree, own_tree);
        assert_eq!(crate::build::equivalent_kernel_nevr(&t, &patch).unwrap(), "7.3.9-2.ph5");

        // an unpinned row stays on the given tree
        r13.subrelease = None;
        let (t, own) = row_tree_cfg(&cfg, &r13);
        assert!(own);
        assert_eq!(t.photon_tree, main);

        let _ = std::fs::remove_dir_all(&cfg.work);
        let _ = std::fs::remove_dir_all(&main);
    }
}
