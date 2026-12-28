//! The VM on disk: directory, thin boot disk, VMX, and taking it all back to a
//! fresh-disk state. Ported from mc-create-vm.sh and mc-teardown.sh.
//!
//! vm-lab splits this across a .ps1 because vmware-vdiskmanager wants Windows
//! paths. That split costs a whole second language with its own CRLF and
//! ASCII-only-for-PowerShell-5.1 constraints, and cannot be tested from the
//! Linux side at all. The .exe runs fine from WSL, so the only thing needed is
//! the path conversion - see [`crate::winpath`].

use crate::config::Config;
use crate::matrix::Permutation;
use crate::{identity, job, vmware, vmx, winpath};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Vm {
    pub name: String,
    pub dir: PathBuf,
    pub vmx: PathBuf,
    pub vmdk: PathBuf,
    pub serial: PathBuf,
    /// Ordinal in permutations.tsv - the whole of this VM's identity.
    pub index: usize,
    pub mac: String,
    /// The management NIC's address. Computed for every row; written into the
    /// VMX only where the network axis needs a second interface.
    pub mac2: String,
    pub uuid: String,
    /// The address the matrix reserves for this row. Not necessarily the
    /// address the guest took: an interactive install may have taken a DHCP
    /// lease the kickstart never pinned.
    pub reserved_ip: String,
}

/// Names and addresses for one row, computed and never guessed.
pub fn plan(cfg: &Config, id: &str) -> Result<Vm, String> {
    let tsv = cfg.matrix_tsv.text()?;
    let index = identity::perm_index(&tsv, id).map_err(|e| e.to_string())?;
    let name = cfg.vm_name(id);
    let dir = cfg.vm_dir(id);
    Ok(Vm {
        vmx: dir.join(format!("{name}.vmx")),
        vmdk: dir.join(format!("{name}.vmdk")),
        serial: cfg.serial_log(id),
        mac: identity::mac_for(index),
        mac2: identity::mac2_for(index),
        uuid: identity::uuid_for(index),
        reserved_ip: identity::ip_for(&cfg.net_prefix, cfg.ip_base, index),
        index,
        name,
        dir,
    })
}

/// Resolve the ISO to something VMware can actually open.
///
/// photon.iso is a symlink, and a WSL symlink on drvfs is not reliably
/// followable by a Windows process, so the concrete filename goes in the VMX.
/// A path outside /mnt/<drive>/ is refused here rather than written: VMware
/// would report only "Error: The operation was canceled", which names nothing.
pub fn iso_for_vmx(iso: &Path) -> Result<String, String> {
    if !iso.is_file() {
        return Err(format!(
            "--iso must name an existing file: {}",
            iso.display()
        ));
    }
    let real = fs::canonicalize(iso).map_err(|e| format!("{}: {e}", iso.display()))?;
    winpath::win_path_checked(&real.to_string_lossy())
        .map_err(|e| format!("{e}\n       (MC_ISO_CACHE must be under /mnt/<drive>/)"))
}

/// Create or re-create one permutation's VM. Returns the VMX path.
pub fn create(
    cfg: &Config,
    p: &Permutation,
    iso: &Path,
    kickstart_json: Option<String>,
    recreate: bool,
    log: &mut dyn FnMut(&str),
) -> Result<Vm, String> {
    let vm = plan(cfg, &p.id)?;
    let iso_win = iso_for_vmx(iso)?;
    let dir_win = winpath::win_path_checked(&vm.dir.to_string_lossy())
        .map_err(|e| format!("{e}\n       (MC_VM_ROOT_WSL must be under /mnt/<drive>/)"))?;

    if vm.dir.is_dir() && recreate {
        // A VM that is still running keeps its VMX open; stashing its files
        // from under it once left VMware running a VM whose VMX was gone (k02,
        // 2026-10-04). Stop it first, and refuse when its state is unknown.
        let vmx_win = winpath::win_path(&vm.dir.join(format!("{}.vmx", vm.name)).to_string_lossy());
        match vmware::ensure_stopped(&cfg.vmrun, &vmx_win, &vm.name) {
            Ok(true) => log(&format!("recreate: {} was running; stopped it first", vm.name)),
            Ok(false) => {}
            Err(e) => {
                return Err(format!(
                    "recreate: refusing to move the files of {}: {e}",
                    vm.name
                ))
            }
        }
        let stash = stash_contents(&vm.dir)?;
        log(&format!(
            "recreate: stashed {} file(s), path kept stable for VMware",
            stash.moved
        ));
        for (name, why) in &stash.failed {
            log(&format!("recreate: could not stash {name}: {why}"));
        }
    }
    fs::create_dir_all(&vm.dir).map_err(|e| format!("{}: {e}", vm.dir.display()))?;

    if vm.vmdk.exists() {
        if recreate {
            // Reusing it is how c03 passed on 2026-09-13 on an installation that
            // predated the ISO under test: the stash could not move a disk
            // VMware still held open, and this branch used to keep it.
            let lock = vm.dir.join(format!("{}.vmdk.lck", vm.name)).exists();
            return Err(format!(
                "{} survived recreate (VMware lock present: {}); refusing to reuse a disk \
                 from an earlier install. Run `sharukhan teardown --id {}` and retry.",
                vm.vmdk.display(),
                if lock { "yes" } else { "no" },
                p.id
            ));
        }
        let age = fs::metadata(&vm.vmdk)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| std::time::SystemTime::now().duration_since(t).ok())
            .map(|d| d.as_secs());
        match age {
            Some(a) => log(&format!(
                "disk already present, written {a}s ago; keeping it (no --recreate)"
            )),
            None => log("disk already present, age unreadable; keeping it (no --recreate)"),
        }
    } else {
        create_disk(cfg, &dir_win, &vm.name)?;
        let size = fs::metadata(&vm.vmdk).map(|m| m.len()).unwrap_or(0);
        log(&format!(
            "created thin disk: {} MB of {} (monolithicSparse, grows as the guest writes)",
            size / 1_048_576,
            cfg.boot_disk_size
        ));
    }

    let ks = match kickstart_json {
        Some(json) => {
            log(&format!(
                "kickstart injected via guestinfo ({} bytes)",
                json.len()
            ));
            Some(vmx::Kickstart { json })
        }
        None => {
            log("no kickstart - interactive permutation, the installer falls through to curses");
            None
        }
    };
    let serial_win =
        winpath::win_path_checked(&vm.serial.to_string_lossy()).map_err(|e| e.to_string())?;
    // An unattended row reaches its kickstart only if the boot menu boots on
    // its own; read whether it does from the medium, under this row's firmware.
    let unattended = ks.is_some();
    let mut spec = vmx::VmSpec::for_permutation(
        cfg,
        p,
        vm.mac.clone(),
        vm.mac2.clone(),
        vm.uuid.clone(),
        iso_win,
        serial_win,
        ks,
    );
    let layout = crate::isoboot::read(iso)?;
    let menu = crate::isoboot::boot_menu(iso, &layout, &p.firmware)?;
    spec.boot_menu = menu.describe();
    log(&format!("boot menu ({}): {}", p.firmware, spec.boot_menu));
    if unattended && menu.waits_forever() {
        let c = crate::console::Console::for_row(vm.index)?;
        log(&format!(
            "the menu waits for a key: console at {}:{} to press Enter on evidence",
            c.ip, c.port
        ));
        spec.console = Some(c);
    }
    let text = vmx::render(&spec)?;
    fs::write(&vm.vmx, text).map_err(|e| format!("{}: {e}", vm.vmx.display()))?;

    log(&format!(
        "vm={} ip={} mac={} vmx={}",
        vm.name,
        vm.reserved_ip,
        vm.mac,
        vm.vmx.display()
    ));
    Ok(vm)
}

/// -t 0 is monolithicSparse: one file, thin. A fresh 32 GB disk is a few MB
/// and grows only as the guest writes. The hand-made test VM on this host is
/// monolithicFlat and commits its full size up front; 34 of those would not
/// fit in the free space on C:.
fn create_disk(cfg: &Config, dir_win: &str, name: &str) -> Result<(), String> {
    if !cfg.vdiskmanager.exists() {
        return Err(format!(
            "vmware-vdiskmanager not found at {}",
            cfg.vdiskmanager.display()
        ));
    }
    let target = format!("{dir_win}\\{name}.vmdk");
    // WSL interop to Windows drops for seconds to minutes on this host; the
    // tool then never starts and only WSL's own line reaches stderr. That and
    // nothing else is retried, with a pause; any other failure is immediate.
    let mut attempt = 0;
    let out = loop {
        attempt += 1;
        let out = Command::new(&cfg.vdiskmanager)
            .args([
                "-c",
                "-s",
                &cfg.boot_disk_size,
                "-a",
                &cfg.boot_disk_adapter,
                "-t",
                &cfg.boot_disk_type,
            ])
            .arg(&target)
            .output()
            .map_err(|e| format!("running vmware-vdiskmanager: {e}"))?;
        if out.status.success()
            || !interop_unavailable(&out.stderr)
            || attempt >= INTEROP_ATTEMPTS
        {
            break out;
        }
        eprintln!(
            "[mc] {name}: WSL interop to Windows did not answer (attempt {attempt}/{INTEROP_ATTEMPTS}); retrying in {}s",
            INTEROP_PAUSE.as_secs()
        );
        std::thread::sleep(INTEROP_PAUSE);
    };
    if !out.status.success() {
        // stdout carries vdiskmanager's own messages; stderr carries what
        // happened before it ran - a WSL interop failure ("UtilAcceptVsock:
        // accept4 failed 110") leaves stdout empty and is only visible there.
        return Err(format!(
            "vmware-vdiskmanager failed for {name} (rc={}): {}",
            out.status.code().unwrap_or(-1),
            tool_output(&out.stdout, &out.stderr)
        ));
    }
    Ok(())
}

/// How often, and how far apart, a Windows tool is retried while WSL interop
/// does not answer: every 20 minutes, for up to 24 hours. The outage passes
/// on its own; waiting costs nothing, giving up costs the row.
pub const INTEROP_ATTEMPTS: u32 = 73;
pub const INTEROP_PAUSE: std::time::Duration = std::time::Duration::from_secs(20 * 60);

thread_local! {
    /// How long this thread has waited for WSL interop to come back, in
    /// total (see [`interop_outage`]).
    static INTEROP_OUTAGE: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(std::time::Duration::ZERO) };
    /// Whether the latest Windows call of this thread gave up with interop
    /// still down (see [`interop_down`]).
    static INTEROP_DOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests only: a short [`interop_pause`].
    #[cfg(test)]
    static TEST_PAUSE: std::cell::Cell<Option<std::time::Duration>> = const { std::cell::Cell::new(None) };
}

/// How long this thread has spent, in total, in calls to a Windows tool that
/// WSL interop did not let run: from the first failed attempt to the start of
/// the attempt that ran. Only ever grows. A wait on the guest takes the
/// difference across its polls and does not count it against its own
/// timeout: the guest went on booting while the host could not ask (k16,
/// gate 57: two 1200s retries spent the whole 2400s boot wait).
pub fn interop_outage() -> std::time::Duration {
    INTEROP_OUTAGE.with(|o| o.get())
}

/// Whether WSL interop was down at the end of this thread's latest call to a
/// Windows tool: it gave up without the tool running. False once one ran.
pub fn interop_down() -> bool {
    INTEROP_DOWN.with(|d| d.get())
}

/// Record whether the latest Windows call ran (false) or gave up on
/// interop (true).
pub fn set_interop_down(down: bool) {
    INTEROP_DOWN.with(|d| d.set(down));
}

/// Count `d` as time spent waiting for WSL interop.
pub fn add_interop_outage(d: std::time::Duration) {
    INTEROP_OUTAGE.with(|o| o.set(o.get() + d));
}

/// The pause between two attempts while WSL interop does not answer.
pub fn interop_pause() -> std::time::Duration {
    #[cfg(test)]
    if let Some(d) = TEST_PAUSE.with(|p| p.get()) {
        return d;
    }
    INTEROP_PAUSE
}

/// Tests only: pause `d` between interop retries on this thread.
#[cfg(test)]
pub fn set_test_interop_pause(d: Option<std::time::Duration>) {
    TEST_PAUSE.with(|p| p.set(d));
}

/// Whether a Windows tool never ran because WSL interop did not answer:
/// WSL's own error line, not anything the tool printed.
pub fn interop_unavailable(stderr: &[u8]) -> bool {
    let e = String::from_utf8_lossy(stderr);
    e.contains("UtilAcceptVsock") && e.contains("accept4 failed")
}

/// What a Windows tool said, stdout first, then stderr, each trimmed; the
/// two joined with " | " when both have text.
pub fn tool_output(stdout: &[u8], stderr: &[u8]) -> String {
    let clean = |b: &[u8]| {
        String::from_utf8_lossy(b)
            .replace('\r', "")
            .trim()
            .to_string()
    };
    let (o, e) = (clean(stdout), clean(stderr));
    match (o.is_empty(), e.is_empty()) {
        (false, false) => format!("{o} | {e}"),
        (false, true) => o,
        (true, false) => e,
        (true, true) => "(no output on stdout or stderr)".into(),
    }
}

/// Stash the CONTENTS, never the directory itself.
///
/// Because headless start does not work on this host, VMs are started with
/// "gui", which leaves VMware Workstation holding the VM open in its
/// inventory. Moving the whole directory away pulls the .vmx out from under
/// it, and VMware raises a modal:
///   "An error occurred while opening configuration file ...: Could not find
///    the file."
/// That modal then blocks the NEXT power-on request, so the run waits on a VM
/// that never started. msg.autoAnswer=TRUE does not cover it - it answers VM
/// questions, not inventory-level file errors.
///
/// Keeping the path stable means VMware's open reference stays valid.
struct Stash {
    moved: usize,
    /// Entries that could not be moved, with the reason. A disk VMware holds
    /// open is the case that matters; it used to vanish from the count silently.
    failed: Vec<(String, String)>,
}

fn stash_contents(dir: &Path) -> Result<Stash, String> {
    let stash = dir.join(format!("stash-{}", job::stamp()));
    fs::create_dir_all(&stash).map_err(|e| format!("{}: {e}", stash.display()))?;
    let mut moved = 0;
    let mut failed = Vec::new();
    for e in fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
    {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with("stash-") {
            continue;
        }
        match fs::rename(e.path(), stash.join(&name)) {
            Ok(()) => moved += 1,
            Err(err) => failed.push((name, err.to_string())),
        }
    }
    Ok(Stash { moved, failed })
}

/// UEFI ignores bios.bootOrder, so the only way to stop the firmware booting
/// the PREVIOUS image out of the old ESP is to remove the NVRAM. Deleting the
/// disk alone does not help, because UEFI re-detects.
pub fn stash_nvram(vm: &Vm) -> Option<PathBuf> {
    let nvram = vm.dir.join(format!("{}.nvram", vm.name));
    if !nvram.exists() {
        return None;
    }
    let to = vm
        .dir
        .join(format!("{}.nvram.stashed-{}", vm.name, job::stamp()));
    fs::rename(&nvram, &to).ok().map(|_| to)
}

/// Detach the CDROM so a later boot cannot re-enter the installer.
pub fn detach_cdrom(vmx: &Path) -> Result<(), String> {
    let text = fs::read_to_string(vmx).map_err(|e| format!("{}: {e}", vmx.display()))?;
    let out = text.replace(
        "sata0:1.startConnected = \"TRUE\"",
        "sata0:1.startConnected = \"FALSE\"",
    );
    fs::write(vmx, out).map_err(|e| format!("{}: {e}", vmx.display()))
}

pub struct TeardownReport {
    pub stashed: usize,
    pub serial_logs_kept: usize,
    pub purged_files: usize,
    pub purged_stash_dirs: usize,
    pub was_running: bool,
}

/// Return one permutation's VM to a fresh-disk state.
///
/// Nothing is deleted; files are renamed .stashed-<ts> and recovery is a
/// rename back. The whole disk chain goes, not just the disk: if any piece
/// survives, UEFI's removable-media fallback finds the old ESP and boots the
/// PREVIOUS image - and bios.bootOrder is ignored on EFI VMs, so that is the
/// only control there is.
///
/// The serial log and the results directory are always preserved: they are the
/// evidence the run produced.
/// Power one of OUR VMs off and leave every file where it is.
///
/// Teardown stashes the disk chain; this does not, so a kept VM's disk stays
/// at its VMX path, ready to be read. Only ever touches `mc-<id>`.
pub fn power_off_keep(cfg: &Config, id: &str) -> bool {
    let name = cfg.vm_name(id);
    if !vmware::is_running(&cfg.vmrun, &name) {
        return false;
    }
    let vmx_win = winpath::win_path(&cfg.vm_dir(id).join(format!("{name}.vmx")).to_string_lossy());
    vmware::stop_hard(&cfg.vmrun, &vmx_win);
    true
}

pub fn teardown(
    cfg: &Config,
    id: &str,
    purge: bool,
    log: &mut dyn FnMut(&str),
) -> Result<TeardownReport, String> {
    let name = cfg.vm_name(id);
    let dir = cfg.vm_dir(id);
    let mut r = TeardownReport {
        stashed: 0,
        serial_logs_kept: 0,
        purged_files: 0,
        purged_stash_dirs: 0,
        was_running: false,
    };
    if !dir.is_dir() {
        log(&format!(
            "{} does not exist, nothing to tear down",
            dir.display()
        ));
        return Ok(r);
    }

    // Only ever stop our own VM. Other VMs on this host may be live CI runners.
    // Its files move only once it is proven stopped: an unknown state is not
    // "stopped".
    let vmx_win = winpath::win_path(&dir.join(format!("{name}.vmx")).to_string_lossy());
    match vmware::ensure_stopped(&cfg.vmrun, &vmx_win, &name) {
        Ok(true) => {
            r.was_running = true;
            log(&format!("stopped {name}"));
        }
        Ok(false) => {}
        Err(e) => return Err(format!("teardown: refusing to move the files of {name}: {e}")),
    }

    let ts = job::stamp();
    // Globbed by extension, not enumerated: a fixed list of two snapshot
    // deltas silently leaves an orphan on a VM that reached -000003.vmdk.
    const CHAIN: [&str; 5] = ["vmdk", "vmsn", "vmsd", "nvram", "vmss"];
    for e in fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
    {
        let path = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if name.contains(".stashed-") {
            continue;
        }
        let ext = path
            .extension()
            .map(|x| x.to_string_lossy().to_string())
            .unwrap_or_default();
        if path.is_file() && CHAIN.contains(&ext.as_str()) {
            let to = dir.join(format!("{name}.stashed-{ts}"));
            match fs::rename(&path, &to) {
                Ok(()) => r.stashed += 1,
                Err(e) => log(&format!(
                    "could not stash {name}: {e} (a VM still holding it open keeps its disk)"
                )),
            }
        }
        if ext == "lck" || path.is_dir() && name.ends_with(".lck") {
            let _ = fs::remove_dir_all(&path);
            let _ = fs::remove_file(&path);
        }
    }
    log(&format!(
        "stashed {} file(s) with suffix .stashed-{ts}",
        r.stashed
    ));

    r.serial_logs_kept = fs::read_dir(&dir)
        .map(|d| {
            d.flatten()
                .filter(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    n.starts_with(&cfg.serial_log_prefix) && n.ends_with(".log")
                })
                .count()
        })
        .unwrap_or(0);
    log(&format!(
        "preserved {} serial log(s) - they are this run's evidence",
        r.serial_logs_kept
    ));

    if purge {
        for e in fs::read_dir(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .flatten()
        {
            let name = e.file_name().to_string_lossy().to_string();
            let path = e.path();
            if name.contains(".stashed-") && path.is_file() {
                if fs::remove_file(&path).is_ok() {
                    r.purged_files += 1;
                }
            } else if name.starts_with("stash-") && path.is_dir() {
                // The in-place stashes mc-create-vm --recreate leaves behind.
                // Nine of them accumulated during one debugging session, and a
                // disk that fills is indistinguishable from a hypervisor that
                // refuses to start a VM.
                if fs::remove_dir_all(&path).is_ok() {
                    r.purged_stash_dirs += 1;
                }
            }
        }
        // Legacy sibling directories from the old move-the-whole-dir
        // behaviour, which the file-level purge above never sees.
        if let Ok(rd) = fs::read_dir(&cfg.vm_root) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if n.starts_with(&format!("{name}.stashed-")) && e.path().is_dir() {
                    if fs::remove_dir_all(e.path()).is_ok() {
                        r.purged_stash_dirs += 1;
                    }
                }
            }
        }
        log(&format!(
            "purged {} stashed file(s) and {} stash director(ies) to reclaim space",
            r.purged_files, r.purged_stash_dirs
        ));
    }
    Ok(r)
}

#[cfg(test)]
mod tests {

    #[test]
    fn only_wsls_own_interop_error_counts_as_interop_unavailable() {
        assert!(interop_unavailable(b"<3>WSL (27640 - ) ERROR: UtilAcceptVsock:273: accept4 failed 110\r\n"));
        // an interop outage is waited out: a try every 20 minutes, for a day
        assert_eq!(INTEROP_PAUSE, std::time::Duration::from_secs(20 * 60));
        assert!(INTEROP_PAUSE * (INTEROP_ATTEMPTS - 1) >= std::time::Duration::from_secs(24 * 3600));
        // negative controls: the tool's own failure, and nothing at all
        assert!(!interop_unavailable(b"Failed to create the virtual disk: insufficient permission"));
        assert!(!interop_unavailable(b""));
    }

    #[test]
    fn a_windows_tools_stderr_is_reported_when_stdout_is_empty() {
        let e = b"<3>WSL (27640 - ) ERROR: UtilAcceptVsock:273: accept4 failed 110\r\n";
        assert_eq!(
            tool_output(b"", e),
            "<3>WSL (27640 - ) ERROR: UtilAcceptVsock:273: accept4 failed 110"
        );
        assert_eq!(tool_output(b"Virtual disk creation failed.\r\n", b""), "Virtual disk creation failed.");
        assert_eq!(tool_output(b"a\r\n", b"b\n"), "a | b");
        assert_eq!(tool_output(b"", b""), "(no output on stdout or stderr)");
    }

    use super::*;

    #[test]
    fn a_wsl_iso_is_refused_with_the_reason() {
        // The file must exist for the path check to be the thing that fails,
        // so use one that always does.
        let e = iso_for_vmx(Path::new("/etc/hostname")).unwrap_err();
        assert!(e.contains("Windows-visible"), "{e}");
        assert!(iso_for_vmx(Path::new("/no/such/photon.iso"))
            .unwrap_err()
            .contains("existing file"));
    }

    #[test]
    fn detaching_the_cdrom_rewrites_only_that_line() {
        let dir = crate::safepath::test_base().join(format!("sharukhan-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let vmx = dir.join("t.vmx");
        fs::write(
            &vmx,
            "sata0:1.startConnected = \"TRUE\"\nethernet0.startConnected = \"TRUE\"\n",
        )
        .unwrap();
        detach_cdrom(&vmx).unwrap();
        let out = fs::read_to_string(&vmx).unwrap();
        assert!(out.contains("sata0:1.startConnected = \"FALSE\""));
        assert!(out.contains("ethernet0.startConnected = \"TRUE\""));
        fs::remove_dir_all(&dir).ok();
    }
}
