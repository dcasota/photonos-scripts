//! Running one install. Ported from mc-install.sh.
//!
//! vm-lab delegates this to spagat-vm-orchestrator, a cargo artifact of a repo
//! we do not have. Everything it did is reachable with vmrun plus VMX edits;
//! the only genuinely non-trivial piece is deciding when an install has
//! FINISHED, which is done here by watching the boot source change in the
//! serial log.

use crate::config::Config;
use crate::vm::Vm;
use crate::{leases, serial, vm, vmware, winpath};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Kickstart via guestinfo; nobody at the console.
    Auto,
    /// A human drives the curses configurator. The STIG menu is reachable
    /// ONLY from there - stigenable.py is not callable from a kickstart - so
    /// the mode=ui rows cannot be automated at all.
    Interactive,
}

/// What the install phase PROVED, written beside the VM as mc-facts.env.
///
/// mc-verify used to re-derive both facts from scratch and got them wrong: the
/// installed system is serial-silent unless the kickstart's grub edit takes,
/// so `root=PARTUUID=` never appears, and re-querying the guest IP races
/// against first boot. That produced a false k01 FAIL(2). Evidence observed
/// here is authoritative; a later phase must not overturn it by failing to
/// reproduce it.
#[derive(Debug, Default, Clone)]
pub struct Facts {
    pub install_result: String,
    pub guest_ip: String,
    /// What answering the boot menu came to: `autoboot` when the VMX has no
    /// console because the menu boots on its own, else
    /// [`crate::console::Outcome::fact`].
    pub boot_menu: String,
    /// Seconds the boot wait spent with WSL interop down (written only when
    /// non-zero): the cause a `timeout-interop` result names.
    pub interop_down: u64,
}

pub const INSTALLED: &str = "installed";
pub const ERROR_1011: &str = "error1011";
pub const TIMEOUT: &str = "timeout";
/// The wait reached its wall-clock ceiling while WSL interop to Windows was
/// down: nothing about the guest is known, which is not a failed install.
pub const TIMEOUT_INTEROP: &str = "timeout-interop";

pub fn facts_path(dir: &Path) -> PathBuf {
    dir.join("mc-facts.env")
}

/// Kept as KEY=VALUE lines under the name the bash used. The file is the
/// contract between two phases, and an operator reads it with `cat`.
pub fn write_facts(dir: &Path, f: &Facts) -> Result<(), String> {
    let p = facts_path(dir);
    let down = if f.interop_down > 0 { format!("MC_INTEROP_DOWN={}\n", f.interop_down) } else { String::new() };
    fs::write(
        &p,
        format!(
            "MC_INSTALL_RESULT={}\nMC_GUEST_IP={}\nMC_BOOT_MENU={}\n{down}",
            f.install_result, f.guest_ip, f.boot_menu
        ),
    )
    .map_err(|e| format!("{}: {e}", p.display()))
}

pub fn read_facts(dir: &Path) -> Option<Facts> {
    let text = fs::read_to_string(facts_path(dir)).ok()?;
    let mut f = Facts::default();
    for line in text.lines() {
        match line.split_once('=') {
            Some(("MC_INSTALL_RESULT", v)) => f.install_result = v.trim().to_string(),
            Some(("MC_GUEST_IP", v)) => f.guest_ip = v.trim().to_string(),
            Some(("MC_BOOT_MENU", v)) => f.boot_menu = v.trim().to_string(),
            Some(("MC_INTEROP_DOWN", v)) => f.interop_down = v.trim().parse().unwrap_or(0),
            _ => {}
        }
    }
    Some(f)
}

pub struct Opts {
    pub mode: Mode,
    pub timeout_sec: u64,
    /// Leave the VM running for a human to drive and return immediately. Used
    /// for the UI rows, where blocking would hide the operator instructions
    /// behind a poll loop.
    pub no_wait: bool,
    /// Whether this row's VMX carries a second NIC (the network axis's
    /// management interface for an IPv6-only guest).
    ///
    /// Carried only so a power-on failure can say so. No VM on this host has
    /// ever had two NICs, so if such a row refuses to start, the two-NIC VMX is
    /// by far the likeliest cause - and a run that reported it as a plain
    /// power-on failure would send someone hunting through POI for a defect
    /// that is not there.
    pub second_nic: bool,
}

/// Does this row need a console, or can it run on a host with nobody logged in?
///
/// Only the operator-driven rows do. The STIG menu is reachable only from the
/// curses configurator, so a mode=ui row must have a visible console; a
/// mode=ks row is driven entirely by a kickstart over guestinfo and needs no
/// operator. Where its medium's boot menu waits for a key, the harness answers
/// it over the VM's VNC console ([`crate::console`]), which works headless.
///
/// This is a policy, not a detail: 27 of the 43 rows are mode=ks, and starting
/// them with `gui` makes every one of them depend on somebody being logged
/// into Windows. On a host without a session vmrun exits 255 and the row fails
/// as "never appeared in the inventory - check for a modal dialog", naming a
/// dialog that does not exist.
pub fn needs_console(mode: Mode) -> bool {
    matches!(mode, Mode::Interactive)
}

/// Does an SSH server answer at `ip`?
///
/// The fourth completion signal, and the only one that works for a row with a
/// STATIC address. Such a guest takes no DHCP lease once installed, so the
/// lease signal cannot fire for it: on n01-n04 the last lease stays
/// `photon-installer` for the whole run. n01 was rescued by the tools probe
/// after ~20 minutes and n02 was not rescued at all, timing out on an install
/// that had in fact finished - the same false timeout the lease signal was
/// added to end, on the rows it could not reach.
///
/// The row's reserved address is the discriminator. It sits BELOW the DHCP
/// floor, so the pool never hands it out, and the installer live environment
/// takes a pool lease rather than the static address - so nothing answers here
/// until the installed system has configured its own network. A DHCP row never
/// configures it at all, so this simply never fires there.
///
/// The banner is checked, not just the connection: a listener on port 22 that
/// is not SSH is not a booted guest, and accepting a bare TCP handshake as
/// proof of boot is how a detector starts lying again.
fn ssh_answers(ip: &str, timeout: std::time::Duration) -> bool {
    use std::io::Read;
    let Ok(addr) = format!("{ip}:22").parse::<std::net::SocketAddr>() else {
        return false;
    };
    let Ok(mut sock) = std::net::TcpStream::connect_timeout(&addr, timeout) else {
        return false;
    };
    let _ = sock.set_read_timeout(Some(timeout));
    let mut buf = [0u8; 64];
    match sock.read(&mut buf) {
        Ok(n) => is_ssh_banner(&buf[..n]),
        Err(_) => false,
    }
}

/// An SSH server announces itself before anything else, per RFC 4253.
fn is_ssh_banner(b: &[u8]) -> bool {
    b.starts_with(b"SSH-")
}

/// What one look at an installing guest found.
#[derive(Debug, Clone, PartialEq)]
enum Seen {
    /// The installed system is up; its address when the signal named one.
    Installed(String),
    Error1011,
    Nothing,
    /// The wall-clock ceiling passed: WSL interop was down for so long that
    /// discounting it any further would wait without end.
    InteropCeiling,
}

/// The wall-clock ceiling of a boot wait of `budget`: the budget plus the
/// longest one Windows call already waits for interop before it gives up
/// (crate::vm::INTEROP_ATTEMPTS pauses of crate::vm::interop_pause, 24 h).
/// An outage the harness would sit out within a single call is discounted
/// in full; one that outlasts even that has made every Windows call give up
/// already, and waiting longer cannot learn anything.
fn interop_ceiling(budget: std::time::Duration) -> std::time::Duration {
    budget + crate::vm::interop_pause() * crate::vm::INTEROP_ATTEMPTS
}

/// What the boot wait reads about WSL interop: this thread's running total
/// of outage (crate::vm::interop_outage), and whether its latest Windows
/// call gave up with interop down (crate::vm::interop_down).
struct Interop<'a> {
    outage: &'a dyn Fn() -> std::time::Duration,
    down: &'a dyn Fn() -> bool,
}

/// One look at the guest, logging what it found.
type Look<'a> = dyn FnMut(&mut dyn FnMut(&str)) -> Seen + 'a;

/// How often the boot-from-disk wait looks.
const POLL: std::time::Duration = std::time::Duration::from_secs(15);

/// The boot-from-disk wait: `look` every `poll` until it sees an outcome or
/// `budget` is spent. Returns what it saw and the interop outage it did not
/// count.
///
/// Time WSL interop to Windows was down (`outage`: this thread's running
/// total, crate::vm::interop_outage) does not count against `budget`. The
/// guest goes on booting while the host cannot ask it, and on 2026-12-27 k16
/// installed in 3 minutes and booted off disk, while two vmrun retries of
/// 1200s each inside ONE look spent the whole 2400s: the wait ended without
/// looking again and recorded an install timeout. For the same reason a
/// spent budget is looked at once more before it is called a timeout - the
/// last look may have sat through an outage and ended past it.
///
/// The discount is bounded by `ceiling`, a wall-clock limit: an outage that
/// never ends would otherwise book every look as outage and wait forever.
/// Past it the wait looks once more only if interop is back (`down` false:
/// the latest Windows call ran), so that look cannot block for another
/// outage, and returns what it sees. While interop is still down it ends
/// without a look and reports [`Seen::InteropCeiling`].
// The clock, the outage total, the sleep and the look are separate seams on
// purpose: each is what a test replaces.
#[allow(clippy::too_many_arguments)]
fn wait_for_boot(
    budget: std::time::Duration,
    ceiling: std::time::Duration,
    poll: std::time::Duration,
    elapsed: &dyn Fn() -> std::time::Duration,
    interop: &Interop,
    sleep: &mut dyn FnMut(std::time::Duration),
    look: &mut Look,
    log: &mut dyn FnMut(&str),
) -> (Seen, std::time::Duration) {
    let outage = interop.outage;
    let out0 = outage();
    let mut reported = std::time::Duration::ZERO;
    // Budget spent and the latest look ended with interop still down: that
    // look learnt nothing, and another would only sit through the outage.
    let gave_up = |log: &mut dyn FnMut(&str), total: std::time::Duration| {
        log(&format!(
            "stopped waiting after {}s: the {}s budget is spent ({}s of WSL interop outage not counted) and interop is still down",
            elapsed().as_secs(),
            budget.as_secs(),
            total.as_secs()
        ));
        (Seen::InteropCeiling, total)
    };
    loop {
        let down = outage().saturating_sub(out0);
        if down > reported {
            log(&format!(
                "WSL interop was down for {}s so far; the boot wait does not count it ({}s of {}s spent)",
                down.as_secs(),
                elapsed().saturating_sub(down).as_secs(),
                budget.as_secs()
            ));
            reported = down;
        }
        if elapsed().saturating_sub(down) >= budget {
            if (interop.down)() {
                return gave_up(log, down);
            }
            // one look more: the last one may have sat through an outage
            let seen = look(log);
            let total = outage().saturating_sub(out0);
            return match seen {
                Seen::Nothing if (interop.down)() => gave_up(log, total),
                seen => (seen, total),
            };
        }
        if elapsed() >= ceiling {
            if (interop.down)() {
                log(&format!(
                    "stopped waiting after {}s: WSL interop was down for {}s of them and still is, past the ceiling of {}s",
                    elapsed().as_secs(),
                    down.as_secs(),
                    ceiling.as_secs()
                ));
                return (Seen::InteropCeiling, down);
            }
            // interop came back during the latest look: one last look
            // cannot block on it, and says what the guest really did
            log(&format!(
                "past the ceiling of {}s after {}s of WSL interop outage; interop answers again, looking once more",
                ceiling.as_secs(),
                down.as_secs()
            ));
            let seen = look(log);
            let total = outage().saturating_sub(out0);
            return match seen {
                Seen::Nothing if (interop.down)() => (Seen::InteropCeiling, total),
                seen => (seen, total),
            };
        }
        sleep(poll);
        match look(log) {
            Seen::Nothing => {}
            seen => return (seen, outage().saturating_sub(out0)),
        }
    }
}

pub fn run(cfg: &Config, vmrow: &Vm, o: &Opts, log: &mut dyn FnMut(&str)) -> Result<Facts, String> {
    if !vmrow.vmx.is_file() {
        return Err(format!(
            "no VMX at {} - create the VM first",
            vmrow.vmx.display()
        ));
    }
    let vmx_win =
        winpath::win_path_checked(&vmrow.vmx.to_string_lossy()).map_err(|e| e.to_string())?;

    if let Some(to) = vm::stash_nvram(vmrow) {
        log(&format!(
            "stashed NVRAM as {} so UEFI cannot fall back to a previous image",
            to.file_name().unwrap_or_default().to_string_lossy()
        ));
    }

    // Read before power-on: the VMX is the one place the console's password
    // is kept, and VMware rewrites the file while the VM runs.
    let console = fs::read_to_string(&vmrow.vmx)
        .map_err(|e| format!("{}: {e}", vmrow.vmx.display()))
        .and_then(|t| crate::console::Console::from_vmx(&t))?;

    // Truncate: the growth of this file from here is the liveness instrument.
    let _ = fs::write(&vmrow.serial, b"");

    // Only an Interactive row needs a console; an Auto row starts headless so
    // it does not depend on somebody being logged into Windows.
    let powered_on = std::time::Instant::now();
    let (waited, rc) = vmware::start_verified(
        &cfg.vmrun,
        &vmx_win,
        &vmrow.name,
        cfg.start_timeout_sec,
        needs_console(o.mode),
    )
    .map_err(|e| {
        if o.second_nic {
            format!(
                "{e}\n       This row's VMX carries a SECOND NIC (network axis: an \n\
                 IPv6-only guest has no other path this harness can reach it by), and no \n\
                 VM on this host has ever had two. Treat the row as unrunnable here on the \n\
                 c02 precedent rather than as a POI defect."
            )
        } else {
            e
        }
    })?;
    log(&format!(
        "{} confirmed running after {waited}s (vmrun rc={rc}, which is not evidence either way)",
        vmrow.name
    ));

    if o.mode == Mode::Interactive {
        log("interactive permutation: the console is up and waiting for the operator");
        log("`sharukhan card --id <id>` prints exactly what to enter");
    }
    let boot_menu = match (&console, o.mode) {
        (Some(c), Mode::Auto) => {
            log("kickstart supplied via guestinfo; the boot menu waits for a key, answering it");
            let out = crate::console::leave_menu(c, &vmrow.name, powered_on, log);
            if let crate::console::Outcome::Stuck(why) = &out {
                log(&format!("boot menu NOT answered: {why}"));
            }
            out.fact()
        }
        (_, Mode::Interactive) => "operator".to_string(),
        (None, Mode::Auto) => {
            log("kickstart supplied via guestinfo; the boot menu boots on its own");
            "autoboot".to_string()
        }
    };

    if o.no_wait {
        log("--no-wait: leaving the VM up for the operator, recording no facts yet");
        return Ok(Facts {
            install_result: "waiting".into(),
            guest_ip: String::new(),
            boot_menu,
            interop_down: 0,
        });
    }

    // --- completion detection -------------------------------------------
    // root=/dev/ram0 is the installer live environment; root=PARTUUID= is the
    // installed system. That transition is the only unambiguous "the install
    // finished and the machine came back on its own" signal.
    log(&format!(
        "waiting up to {}s for the guest to boot off disk",
        o.timeout_sec
    ));
    // Bound for the lease signal. Taken BEFORE the guest can lease anything,
    // so a lease left in the file by a previous run of this row - same MAC,
    // same hostname - can never be read as this install finishing.
    let started_at = leases::now_utc();
    let mut last_size = 0u64;
    let mut stalled = 0u32;
    let mut facts = Facts {
        install_result: TIMEOUT.into(),
        guest_ip: String::new(),
        boot_menu,
        interop_down: 0,
    };
    let mut look = |log: &mut dyn FnMut(&str)| -> Seen {
        let size = fs::metadata(&vmrow.serial).map(|m| m.len()).unwrap_or(0);
        if size == last_size {
            stalled += 1;
        } else {
            stalled = 0;
        }
        last_size = size;

        let text = serial::read_clean(&vmrow.serial);
        // Independent completion signals, because each alone is fragile. The
        // ones that need no Windows tool come first: they still read while
        // WSL interop is down, and vmrun then answers nothing for minutes.
        //  (c) the host's DHCP server hands this row's MAC a lease under the
        //      VM's own hostname. The live installer leases under
        //      `photon-installer`, so the two boot sources are distinguishable,
        //      and the installed system leases within seconds of the kernel
        //      coming up. Checked FIRST because it is a local file read, and
        //      because (a) cannot fire on a serial-silent target while (b) has
        //      taken anywhere from 11 minutes to longer than this timeout.
        if let Ok(text) = fs::read_to_string(&cfg.dhcp_leases) {
            let macs = [vmrow.mac.clone(), vmrow.mac2.clone()];
            if let Some(ip) = leases::installed_ip(&text, &macs, &vmrow.name, &started_at) {
                log(&format!(
                    "{} leased {ip} under its own hostname: the installed system is up",
                    vmrow.name
                ));
                return Seen::Installed(ip);
            }
        }
        //  (d) the row's reserved address answers SSH. Static rows take no
        //      lease, so (c) cannot reach them; this is the signal that can.
        if !vmrow.reserved_ip.is_empty()
            && ssh_answers(&vmrow.reserved_ip, std::time::Duration::from_secs(2))
        {
            log(&format!(
                "{} answers SSH at its reserved address {}: the installed system is up",
                vmrow.name, vmrow.reserved_ip
            ));
            return Seen::Installed(vmrow.reserved_ip.clone());
        }
        //  (a) the boot source moves from the installer live env to the disk.
        //      Only visible if the INSTALLED system also has a serial console,
        //      which the kickstart arranges - a stock target is silent here.
        if serial::count(&text, "root=PARTUUID=") > 0 {
            return Seen::Installed(String::new());
        }
        //  (e) the installed system's own login prompt on the console: its
        //      hostname, not the installer's. A quiet kernel line keeps (a)
        //      off the console; the getty still prints (k16, gate 57).
        if serial::login_prompt(&text, &vmrow.name) {
            log(&format!("{} shows its own login prompt on the serial console: the installed system is up", vmrow.name));
            return Seen::Installed(String::new());
        }
        //  (b) the guest answers as a booted machine. open-vm-tools is in the
        //      minimal package set, so a reachable IP means the install
        //      finished and the target came up on its own.
        if let Some(ip) = vmware::guest_ip(&cfg.vmrun, &vmx_win, false) {
            log(&format!("guest reachable at {ip}"));
            return Seen::Installed(ip);
        }
        if serial::count(&text, "Error(1011)") > 0 {
            return Seen::Error1011;
        }
        // A long quiet stretch is not proof of a stall - no growth is not by
        // itself a hang - so this only reports, never aborts.
        if stalled % 20 == 19 {
            // Say what each signal reports, not just that nothing happened.
            // The 09:13Z c03 timeout printed six identical quiet lines over 40
            // minutes while the guest was up and leased the whole time, and
            // the log gave a reader nothing to tell those two cases apart.
            let leased = fs::read_to_string(&cfg.dhcp_leases)
                .map(|t| {
                    leases::parse(&t)
                        .into_iter()
                        .filter(|l| {
                            l.mac.eq_ignore_ascii_case(&vmrow.mac)
                                || l.mac.eq_ignore_ascii_case(&vmrow.mac2)
                        })
                        .map(|l| format!("{}@{} {}", l.hostname, l.starts, l.ip))
                        .next_back()
                        .unwrap_or_else(|| "no lease for this MAC".into())
                })
                .unwrap_or_else(|e| format!("lease file unreadable: {e}"));
            log(&format!(
                "still waiting: serial size={size}, tools ip={}, ssh at {} {}, last lease {leased}",
                vmware::guest_ip(&cfg.vmrun, &vmx_win, false).unwrap_or_else(|| "none".into()),
                vmrow.reserved_ip,
                if ssh_answers(&vmrow.reserved_ip, std::time::Duration::from_secs(2)) {
                    "answers"
                } else {
                    "silent"
                },
            ));
        }
        Seen::Nothing
    };
    let base = std::time::Instant::now();
    let budget = std::time::Duration::from_secs(o.timeout_sec);
    let (seen, outage) = wait_for_boot(
        budget,
        interop_ceiling(budget),
        POLL,
        &|| base.elapsed(),
        &Interop { outage: &vm::interop_outage, down: &vm::interop_down },
        &mut |d| std::thread::sleep(d),
        &mut look,
        log,
    );
    match seen {
        Seen::Installed(ip) => {
            facts.install_result = INSTALLED.into();
            facts.guest_ip = ip;
        }
        Seen::Error1011 => facts.install_result = ERROR_1011.into(),
        Seen::InteropCeiling => facts.install_result = TIMEOUT_INTEROP.into(),
        Seen::Nothing => {}
    }
    facts.interop_down = outage.as_secs();

    match facts.install_result.as_str() {
        INSTALLED => log("install completed: guest is booting from disk"),
        ERROR_1011 => log(
            "install FAILED with Error(1011) - a package the installer requested is not on the media",
        ),
        TIMEOUT_INTEROP => log(&format!(
            "timed out because WSL interop to Windows was down: {}s of outage against a {}s wait; \
             the guest's state is unknown, this is no verdict on the install",
            outage.as_secs(),
            o.timeout_sec
        )),
        _ if outage.is_zero() => log(&format!(
            "timed out after {}s with no boot-from-disk transition",
            o.timeout_sec
        )),
        _ => log(&format!(
            "timed out after {}s with no boot-from-disk transition (and {}s more while WSL interop was down, not counted)",
            o.timeout_sec,
            outage.as_secs()
        )),
    }

    write_facts(&vmrow.dir, &facts)?;
    if let Err(e) = vm::detach_cdrom(&vmrow.vmx) {
        log(&format!("could not detach the CDROM: {e}"));
    }
    Ok(facts)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake clock: `sleep` and an interop outage inside a look move it.
    struct Clock {
        now: std::cell::Cell<std::time::Duration>,
        outage: std::cell::Cell<std::time::Duration>,
        /// the latest Windows call gave up on interop
        down: std::cell::Cell<bool>,
    }

    impl Clock {
        fn new() -> Clock {
            Clock { now: Default::default(), outage: Default::default(), down: Default::default() }
        }
        /// `d` passes; `down`: as interop outage, after which the call ran.
        fn pass(&self, d: std::time::Duration, down: bool) {
            self.now.set(self.now.get() + d);
            if down {
                self.outage.set(self.outage.get() + d);
            }
        }
        /// An outage of `d` that the call gave up on: interop still down.
        fn give_up(&self, d: std::time::Duration) {
            self.pass(d, true);
            self.down.set(true);
        }
    }

    const S: fn(u64) -> std::time::Duration = std::time::Duration::from_secs;

    /// k16, gate 57: installed and booted 3 minutes in, while the first look
    /// that asks vmrun sat through two 1200s interop retries. The outage
    /// does not count, so the wait goes on looking and sees the guest.
    #[test]
    fn an_interop_outage_does_not_spend_the_boot_wait() {
        let c = Clock::new();
        let mut looks = 0;
        let mut lines = Vec::new();
        let (seen, outage) = wait_for_boot(
            S(2400),
            S(2400 + 73 * 1200),
            S(15),
            &|| c.now.get(),
            &Interop { outage: &|| c.outage.get(), down: &|| c.down.get() },
            &mut |d| c.pass(d, false),
            &mut |_| {
                looks += 1;
                if looks == 1 {
                    // vmrun getGuestIPAddress: interop down, 2 x 1200s
                    c.pass(S(2410), true);
                    return Seen::Nothing;
                }
                // the guest booted at 3 minutes; the lease is in the file
                if c.now.get() >= S(180) {
                    Seen::Installed("192.168.225.72".into())
                } else {
                    Seen::Nothing
                }
            },
            &mut |m| lines.push(m.to_string()),
        );
        assert_eq!(seen, Seen::Installed("192.168.225.72".into()));
        assert_eq!(outage, S(2410));
        assert_eq!(looks, 2, "it looked again right after interop came back");
        assert!(lines.iter().any(|l| l.contains("WSL interop was down for 2410s") && l.contains("does not count it")), "{lines:?}");
    }

    /// The negative control: without an outage the budget still ends the
    /// wait, after one last look, and a guest that never boots times out.
    #[test]
    fn without_an_outage_the_budget_holds_and_is_looked_at_once_more() {
        let c = Clock::new();
        let mut looks = 0u32;
        let (seen, outage) = wait_for_boot(
            S(60),
            S(60 + 73 * 1200),
            S(15),
            &|| c.now.get(),
            &Interop { outage: &|| c.outage.get(), down: &|| c.down.get() },
            &mut |d| c.pass(d, false),
            &mut |_| {
                looks += 1;
                Seen::Nothing
            },
            &mut |_| {},
        );
        assert_eq!((seen, outage), (Seen::Nothing, S(0)));
        assert_eq!(looks, 5, "four polls in 60s, then the last look");
        assert_eq!(c.now.get(), S(60), "no time beyond the budget was waited");
    }

    /// The budget is spent during a look that also sat through an outage,
    /// and the guest booted meanwhile: the last look sees it.
    #[test]
    fn a_budget_spent_is_looked_at_once_more() {
        let c = Clock::new();
        let mut looks = 0u32;
        let (seen, _) = wait_for_boot(
            S(30),
            S(30 + 73 * 1200),
            S(15),
            &|| c.now.get(),
            &Interop { outage: &|| c.outage.get(), down: &|| c.down.get() },
            &mut |d| c.pass(d, false),
            &mut |_| {
                looks += 1;
                match looks {
                    // spends the budget for real (a slow look, not an outage)
                    1 => {
                        c.pass(S(40), false);
                        Seen::Nothing
                    }
                    _ => Seen::Installed(String::new()),
                }
            },
            &mut |_| {},
        );
        assert_eq!(seen, Seen::Installed(String::new()));
        assert_eq!(looks, 2);
    }

    /// Interop never comes back: every look books its 24 h of retries as
    /// outage, so the discounted budget never runs out. The ceiling ends the
    /// wait, without another look, and names the outage as the cause.
    #[test]
    fn a_permanent_outage_ends_at_the_ceiling_with_that_reason() {
        let c = Clock::new();
        let mut looks = 0u32;
        let mut lines = Vec::new();
        let ceiling = S(2400 + 73 * 1200);
        let (seen, outage) = wait_for_boot(
            S(2400),
            ceiling,
            S(15),
            &|| c.now.get(),
            &Interop { outage: &|| c.outage.get(), down: &|| c.down.get() },
            &mut |d| c.pass(d, false),
            &mut |_| {
                looks += 1;
                // one Windows call that gives up after 73 x 1200s
                c.give_up(S(73 * 1200));
                Seen::Nothing
            },
            &mut |m| lines.push(m.to_string()),
        );
        assert_eq!(seen, Seen::InteropCeiling);
        assert!(c.now.get() >= ceiling && c.now.get() < ceiling + S(73 * 1200 + 15), "{:?}", c.now.get());
        assert!(outage >= S(73 * 1200), "{outage:?}");
        assert_eq!(looks, 2, "no final look while interop is still down");
        assert!(lines.iter().any(|l| l.contains("WSL interop was down") && l.contains("past the ceiling")), "{lines:?}");
        // the ceiling is the budget plus one full interop give-up
        assert_eq!(interop_ceiling(S(2400)), S(2400) + crate::vm::INTEROP_PAUSE * crate::vm::INTEROP_ATTEMPTS);
    }

    /// The outage lasted past the ceiling, but interop came back at the end
    /// of the latest look (the call ran): exactly one final look, and its
    /// real state is returned.
    #[test]
    fn interop_back_at_the_ceiling_gets_one_final_look() {
        for booted in [true, false] {
            let c = Clock::new();
            let mut looks = 0u32;
            let (seen, outage) = wait_for_boot(
                S(2400),
                S(100),
                S(15),
                &|| c.now.get(),
                &Interop { outage: &|| c.outage.get(), down: &|| c.down.get() },
                &mut |d| c.pass(d, false),
                &mut |_| {
                    looks += 1;
                    if looks == 1 {
                        // retried through 110s of outage, then the call ran
                        c.pass(S(110), true);
                        return Seen::Nothing;
                    }
                    if booted {
                        Seen::Installed("192.168.225.72".into())
                    } else {
                        Seen::Nothing
                    }
                },
                &mut |_| {},
            );
            assert_eq!(looks, 2, "booted={booted}: one look, then exactly one final one");
            assert_eq!(outage, S(110));
            if booted {
                assert_eq!(seen, Seen::Installed("192.168.225.72".into()));
            } else {
                assert_eq!(seen, Seen::Nothing, "interop is up: a plain timeout, not an interop one");
            }
        }
    }

    /// Interop still down at the ceiling: no final look; down again during
    /// the final look: the outage is the cause after all.
    #[test]
    fn interop_still_or_again_down_at_the_ceiling_is_the_interop_ceiling() {
        let c = Clock::new();
        let mut looks = 0u32;
        let (seen, _) = wait_for_boot(S(2400), S(100), S(15), &|| c.now.get(), &Interop { outage: &|| c.outage.get(), down: &|| c.down.get() }, &mut |d| c.pass(d, false), &mut |_| {
            looks += 1;
            c.give_up(S(110));
            Seen::Nothing
        }, &mut |_| {});
        assert_eq!((seen, looks), (Seen::InteropCeiling, 1), "still down: no look that could block");
        let c = Clock::new();
        let mut looks = 0u32;
        let (seen, _) = wait_for_boot(S(2400), S(100), S(15), &|| c.now.get(), &Interop { outage: &|| c.outage.get(), down: &|| c.down.get() }, &mut |d| c.pass(d, false), &mut |_| {
            looks += 1;
            match looks {
                1 => c.pass(S(110), true),
                _ => c.give_up(S(1200)),
            }
            Seen::Nothing
        }, &mut |_| {});
        assert_eq!((seen, looks), (Seen::InteropCeiling, 2));
    }

    /// The budget is spent by a look that ended with interop still down
    /// (the call gave up): that look learnt nothing, so the wait ends as an
    /// interop outcome without another look - never as a plain timeout.
    #[test]
    fn a_spent_budget_with_interop_down_is_an_interop_outcome() {
        let c = Clock::new();
        let mut looks = 0u32;
        let mut lines = Vec::new();
        let (seen, outage) = wait_for_boot(S(30), S(30 + 73 * 1200), S(15), &|| c.now.get(), &Interop { outage: &|| c.outage.get(), down: &|| c.down.get() }, &mut |d| c.pass(d, false), &mut |_| {
            looks += 1;
            c.pass(S(40), false);
            c.give_up(S(100));
            Seen::Nothing
        }, &mut |m| lines.push(m.to_string()));
        assert_eq!((seen, outage, looks), (Seen::InteropCeiling, S(100), 1));
        assert!(lines.iter().any(|l| l.contains("budget is spent") && l.contains("interop is still down")), "{lines:?}");
    }

    /// The post-budget final look gives up on interop: an interop outcome,
    /// so the row is inconclusive (oracle::row_verdict), not failed.
    #[test]
    fn the_final_look_giving_up_on_interop_is_an_interop_outcome() {
        let c = Clock::new();
        let mut looks = 0u32;
        let (seen, outage) = wait_for_boot(S(30), S(30 + 73 * 1200), S(15), &|| c.now.get(), &Interop { outage: &|| c.outage.get(), down: &|| c.down.get() }, &mut |d| c.pass(d, false), &mut |_| {
            looks += 1;
            match looks {
                // spends the budget for real, interop up
                1 => c.pass(S(40), false),
                // the final look: interop down, the call gives up
                _ => c.give_up(S(1200)),
            }
            Seen::Nothing
        }, &mut |_| {});
        assert_eq!((seen, outage, looks), (Seen::InteropCeiling, S(1200), 2));
        // and what that makes of the row
        let d = crate::safepath::test_base().join(format!("sharukhan-inst-fl-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let serial = d.join("serial0.log");
        std::fs::write(&serial, "linux root=/dev/ram0 quiet\nInstaller finished\n").unwrap();
        let mut ck = crate::evidence::Checks::init(&d, "k16", "20261228T000000Z").unwrap();
        ck.echo = false;
        crate::oracle::install(&serial, Some(TIMEOUT_INTEROP), &mut ck);
        assert_eq!(ck.fail, 0);
        assert_eq!(
            crate::oracle::row_verdict(ck.inconclusive.as_deref(), ck.fail, false),
            crate::oracle::RowVerdict::Inconclusive("interop".into())
        );
        std::fs::remove_dir_all(&d).ok();
    }

    /// An outcome ends the wait at once, and Error(1011) is an outcome.
    #[test]
    fn an_error_1011_ends_the_wait() {
        let c = Clock::new();
        let (seen, _) = wait_for_boot(S(2400), S(2400 + 73 * 1200), S(15), &|| c.now.get(), &Interop { outage: &|| c.outage.get(), down: &|| c.down.get() }, &mut |d| c.pass(d, false), &mut |_| Seen::Error1011, &mut |_| {});
        assert_eq!(seen, Seen::Error1011);
        assert_eq!(c.now.get(), S(15));
    }

    /// A bare TCP handshake is not proof of a booted guest. Accepting one
    /// would let any listener on port 22 - a forwarder, a scanner, a stale
    /// tunnel - end the wait and report an install that never finished.
    #[test]
    fn only_a_real_ssh_banner_counts() {
        assert!(is_ssh_banner(b"SSH-2.0-OpenSSH_9.6\r\n"));
        assert!(is_ssh_banner(b"SSH-1.99-Something"));
        assert!(!is_ssh_banner(b""));
        assert!(!is_ssh_banner(b"HTTP/1.1 200 OK"));
        assert!(!is_ssh_banner(b"220 ftp ready"));
        // truncated to less than the prefix
        assert!(!is_ssh_banner(b"SS"));
    }

    /// An unreachable address must answer false quickly rather than block the
    /// wait loop. 192.0.2.0/24 is TEST-NET-1 and is guaranteed unroutable.
    #[test]
    fn an_unreachable_address_does_not_answer() {
        let t = std::time::Instant::now();
        assert!(!ssh_answers(
            "192.0.2.1",
            std::time::Duration::from_millis(300)
        ));
        assert!(
            t.elapsed() < std::time::Duration::from_secs(5),
            "must not hang the loop"
        );
    }

    /// A DHCP row still has a reserved address recorded, and nothing is
    /// listening on it. The probe must be inert there, not a false positive.
    #[test]
    fn an_empty_address_is_never_probed() {
        assert!(!ssh_answers("", std::time::Duration::from_millis(100)));
    }

    #[test]
    fn facts_round_trip_in_the_format_the_operator_reads() {
        let d = crate::safepath::test_base().join(format!("sharukhan-facts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        write_facts(
            &d,
            &Facts {
                install_result: INSTALLED.into(),
                guest_ip: "192.168.225.43".into(),
                boot_menu: "left|Enter x1, the screen left the menu 21s after power-on".into(),
                interop_down: 0,
            },
        )
        .unwrap();
        let text = fs::read_to_string(facts_path(&d)).unwrap();
        assert_eq!(
            text,
            "MC_INSTALL_RESULT=installed\nMC_GUEST_IP=192.168.225.43\n\
             MC_BOOT_MENU=left|Enter x1, the screen left the menu 21s after power-on\n"
        );
        let f = read_facts(&d).unwrap();
        assert_eq!(f.install_result, "installed");
        assert_eq!(f.guest_ip, "192.168.225.43");
        assert!(f.boot_menu.starts_with("left|Enter x1"));
        fs::remove_dir_all(&d).ok();
    }

    /// An install that never found an address still records the result. The
    /// empty IP is a fact too: verify must fall back to asking vmrun, not
    /// assume the phase failed.
    #[test]
    fn an_empty_ip_is_still_a_recorded_fact() {
        let d = crate::safepath::test_base().join(format!("sharukhan-facts2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        write_facts(
            &d,
            &Facts {
                install_result: TIMEOUT.into(),
                guest_ip: String::new(),
                boot_menu: "autoboot".into(),
                interop_down: 2410,
            },
        )
        .unwrap();
        let f = read_facts(&d).unwrap();
        assert_eq!(f.install_result, "timeout");
        assert_eq!(f.interop_down, 2410, "the outage is a recorded fact too");
        assert!(f.guest_ip.is_empty());
        assert!(read_facts(Path::new("/no/such/vm")).is_none());
        fs::remove_dir_all(&d).ok();
    }
}

#[cfg(test)]
mod start_mode_tests {
    use super::*;

    /// 27 unattended rows must not require a Windows desktop session.
    #[test]
    fn only_the_operator_driven_rows_need_a_console() {
        assert!(
            needs_console(Mode::Interactive),
            "mode=ui drives the curses configurator"
        );
        assert!(
            !needs_console(Mode::Auto),
            "mode=ks is kickstart over guestinfo"
        );
        assert_eq!(crate::vmware::start_how(needs_console(Mode::Auto)), "nogui");
        assert_eq!(
            crate::vmware::start_how(needs_console(Mode::Interactive)),
            "gui"
        );
    }
}
