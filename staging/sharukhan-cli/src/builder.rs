//! The builder container: Photon's build tooling with a pinned userland.
//!
//! `make` (build.py, the package builder, poi.py) and the Python spec tools
//! (SpecData, check_spec) used to run on the host, with whatever python3 and
//! modules the host had. On 2026-10-18 another workload moved the host's
//! python3 to 3.14 without the builder's modules and left python3-xml broken
//! against an older expat; every spec check failed until a venv was patched in.
//!
//! The image is built from inputs that are all local and locked:
//!
//! * the base image `photon:5.0`, accepted only with the image ID below;
//! * RPMs resolved by `sharukhan builder lock` from `packages.txt`, each pinned
//!   to the host's version-release (a package the host lacks follows the host
//!   package built from the same source), all VMware-signed, listed with their
//!   sha256 in `rpms.sha256`;
//! * Python wheels pinned by sha256 in `wheels.lock`.
//!
//! The tag is a hash over all of them, so an unchanged definition reuses its
//! image and any change builds a new one. A new image is proven before use:
//! every tool the build calls is present and every pinned module is installed
//! at its pinned version.
//!
//! Running `make` there has one host requirement. Photon's TDNFSandbox runs
//! tdnf in a sibling container on the host's docker daemon and binds the
//! sandbox's overlay and `--bind` mounts into it, so mounts made inside the
//! builder must reach the host: the shared root must be a mount point with
//! shared propagation (photon-mc-gate-shared.service sets it at every boot),
//! and the builder mounts it with `bind-propagation=rshared`.
//!
//! `MC_BUILDER=host` (the default) keeps everything on the host; `container`
//! routes `make` and the spec tools through the image.
//!
//! **The aarch64 builder.** The same definition on the official arm64 base
//! image (`photon:5.0-arm64`, accepted only with its pinned ID), run under
//! the host's qemu-aarch64 binfmt handler (flag F) with `--platform
//! linux/arm64`: the same package list, resolved by the base image's own tdnf
//! against the aarch64 repositories and pinned to the host's version-release,
//! the same pure wheels, and the aarch64 file of each binary wheel
//! (`wheels-aarch64.lock`). Its context directory is `<context>-aarch64`, its
//! tag `sharukhan/photon-builder-aarch64:<hash>`. It builds aarch64 packages
//! and media on an x86_64 host, about an order of magnitude slower than
//! natively; it never installs anything.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

const DOCKERFILE: &str = include_str!("embedded/builder/Dockerfile");
const SYSTEMCTL: &str = include_str!("embedded/builder/systemctl");
const PACKAGES: &str = include_str!("embedded/builder/packages.txt");
const WHEELS: &str = include_str!("embedded/builder/wheels.lock");
const WHEELS_AARCH64: &str = include_str!("embedded/builder/wheels-aarch64.lock");

/// The official arm64 base image (Docker Hub `photon:5.0-arm64`, build date
/// 20260727) and the only ID accepted for it.
pub const BASE_IMAGE_AARCH64: &str = "photon:5.0-arm64";
pub const BASE_IMAGE_AARCH64_ID: &str =
    "sha256:6ad74c0bc334b809bb920455861661d3fd80bb0c2cc357db9bf6101e663e2cd6";

/// One builder flavour: the host's own architecture, or aarch64 emulated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flavour {
    pub arch: &'static str,
    /// `--platform` for docker; None for the host's own architecture.
    pub platform: Option<&'static str>,
    pub base_image: &'static str,
    pub base_id: &'static str,
    pub repo: &'static str,
}

/// The registration of the qemu-aarch64 binfmt handler.
pub const QEMU_AARCH64_BINFMT: &str = "/proc/sys/fs/binfmt_misc/qemu-aarch64";

/// Whether a binfmt_misc registration can run an emulated builder: it is
/// `enabled`, and its flags carry `F` (the interpreter is opened when the
/// handler is registered, so it works inside a container that does not
/// have it). The one probe both the builder and the matrix use.
pub fn binfmt_ready(registration: &str) -> bool {
    let enabled = registration.lines().any(|l| l.trim() == "enabled");
    let fixed = registration
        .lines()
        .filter_map(|l| l.trim().strip_prefix("flags:"))
        .any(|f| f.trim().contains('F'));
    enabled && fixed
}

/// Whether this host can run an aarch64 builder under emulation.
pub fn qemu_aarch64_ready() -> bool {
    fs::read_to_string(QEMU_AARCH64_BINFMT).map(|s| binfmt_ready(&s)).unwrap_or(false)
}

fn native(arch: &'static str) -> Option<Flavour> {
    match arch {
        "x86_64" => Some(Flavour { arch, platform: None, base_image: BASE_IMAGE, base_id: BASE_IMAGE_ID, repo: "sharukhan/photon-builder" }),
        "aarch64" => Some(Flavour { arch, platform: None, base_image: BASE_IMAGE_AARCH64, base_id: BASE_IMAGE_AARCH64_ID, repo: "sharukhan/photon-builder" }),
        _ => None,
    }
}

/// The flavour building for `arch` on this host.
pub fn flavour(arch: &str) -> Result<Flavour, String> {
    flavour_on(arch, std::env::consts::ARCH, qemu_aarch64_ready)
}

/// [`flavour`] with the host and the emulation probe injected. The host's
/// own architecture builds natively (its own base image, no platform);
/// aarch64 on x86_64 builds under emulation once the handler is ready;
/// nothing else has a builder.
pub fn flavour_on(arch: &str, host: &str, emulator: impl Fn() -> bool) -> Result<Flavour, String> {
    match arch {
        "x86_64" | "aarch64" if arch == host => {
            native(if arch == "x86_64" { "x86_64" } else { "aarch64" }).ok_or_else(|| format!("no builder for {arch}"))
        }
        "aarch64" if host == "x86_64" => {
            if !emulator() {
                return Err(format!(
                    "an aarch64 build on this x86_64 host needs the qemu-aarch64 binfmt handler \
                     registered, enabled and with flag F ({QEMU_AARCH64_BINFMT})"
                ));
            }
            Ok(Flavour { arch: "aarch64", platform: Some("linux/arm64"), base_image: BASE_IMAGE_AARCH64, base_id: BASE_IMAGE_AARCH64_ID, repo: "sharukhan/photon-builder-aarch64" })
        }
        other => Err(format!("no builder for {other} on this {host} host: no emulated path for {other}")),
    }
}

impl Flavour {
    pub fn host() -> Flavour {
        flavour(std::env::consts::ARCH).unwrap_or(Flavour { arch: "x86_64", platform: None, base_image: BASE_IMAGE, base_id: BASE_IMAGE_ID, repo: "sharukhan/photon-builder" })
    }

    pub fn emulated(&self) -> bool {
        self.platform.is_some()
    }

    pub fn context_dir(&self) -> PathBuf {
        let c = context_dir();
        if self.emulated() {
            PathBuf::from(format!("{}-{}", c.display(), self.arch))
        } else {
            c
        }
    }

    /// The wheels of this flavour: wheels.lock as it is on the host
    /// architecture; elsewhere its pure wheels, and each binary wheel
    /// replaced by the same requirement's file for this architecture.
    pub fn wheels(&self) -> Result<String, String> {
        // wheels.lock pins the x86_64 files; any other architecture, native
        // or emulated, takes its own file of each binary wheel
        if self.arch == "x86_64" {
            return Ok(WHEELS.to_string());
        }
        flavour_wheels(WHEELS, WHEELS_AARCH64, self.arch)
    }
}

/// wheels.lock for another architecture: the pure lines, and for every
/// binary line the line of `arch_lock` with the same requirement, whose file
/// must name `arch`. A binary wheel with no counterpart fails.
pub fn flavour_wheels(host_lock: &str, arch_lock: &str, arch: &str) -> Result<String, String> {
    let theirs = wheel_pins(arch_lock)?;
    let mut out = String::new();
    for (req, h, f) in wheel_pins(host_lock)? {
        if f.ends_with("-none-any.whl") {
            out.push_str(&format!("{req} {h} {f}\n"));
            continue;
        }
        let (_, h2, f2) = theirs
            .iter()
            .find(|(r, _, _)| *r == req)
            .ok_or_else(|| format!("{req} is a binary wheel ({f}) with no {arch} file in wheels-{arch}.lock"))?;
        if !f2.contains(arch) {
            return Err(format!("wheels-{arch}.lock: {f2} is not an {arch} wheel"));
        }
        out.push_str(&format!("{req} {h2} {f2}\n"));
    }
    Ok(out)
}

/// The base image and the only image ID accepted for it.
pub const BASE_IMAGE: &str = "photon:5.0";
pub const BASE_IMAGE_ID: &str =
    "sha256:549ea0b6a67da5fd9a4ddc4ddf5d7d479b30b75af9ae3d9c5936b470fb6be323";

/// The pinned base image, found by its ID, never by the tag: `docker pull
/// photon:5.0` (by anyone on the host) moves the tag to a newer image, and a
/// builder made on that would be another builder under the same definition.
/// The image the tag named when the builder was defined is still the base as
/// long as an image with the pinned ID is present, whatever the tag names now.
pub fn pinned_base_of(fl: &Flavour) -> Result<String, String> {
    let (img, id) = (fl.base_image, fl.base_id);
    match run("docker", &["image", "inspect", id, "--format", "{{.Id}}"]) {
        Ok(got) if got.trim() == id => Ok(id.to_string()),
        _ => {
            let now = run("docker", &["image", "inspect", img, "--format", "{{.Id}}"]).map(|s| s.trim().to_string()).unwrap_or_else(|_| "absent".into());
            Err(format!(
                "the pinned base image {id} ({img} when the builder was defined) is not present; {img} is {now} now. Load the pinned image again; the builder is defined on that image only"
            ))
        }
    }
}

/// The Photon release of the pinned base image (its tag), which the
/// package lock resolves against.
fn base_release() -> &'static str {
    BASE_IMAGE.rsplit(':').next().unwrap_or(BASE_IMAGE)
}

/// Commands build.py, the Makefile, the package builder and poi.py call.
/// `mkdosfs` (dosfstools) and `mkisofs` (cdrkit) are a self-contained
/// release's own ISO composition: 4.0's build.py builds the media itself
/// (support/image-builder/iso/mk-install-iso.sh: the EFI image, then the
/// ISO), where the 5.0 cascade composes them in the installer image.
const TOOLS: &[&str] = &[
    "bash", "jq", "g++", "make", "git", "rpm", "rpmbuild", "createrepo_c", "docker", "tdnf", "tar",
    "xz", "zstd", "bzip2", "gzip", "cpio", "patch", "sudo", "find", "sed", "gawk", "mount",
    "systemctl", "mkdosfs", "mkisofs",
];

const REPOS: &[&str] = &[
    "--disablerepo=*",
    "--enablerepo=photon-updates",
    "--enablerepo=photon-release",
    "--enablerepo=photon",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Host,
    Container,
}

pub fn parse_mode(v: Option<&str>) -> Result<Mode, String> {
    match v.map(str::trim) {
        None | Some("") | Some("host") => Ok(Mode::Host),
        Some("container") => Ok(Mode::Container),
        Some(other) => Err(format!("MC_BUILDER={other}: valid values are host and container")),
    }
}

pub fn mode() -> Result<Mode, String> {
    parse_mode(std::env::var("MC_BUILDER").ok().as_deref())
}

pub const DEFAULT_SHARED_ROOT: &str = "/root/photon-mc/gate";

pub fn shared_root() -> PathBuf {
    setting_or("MC_BUILDER_SHARED_ROOT", DEFAULT_SHARED_ROOT)
}

pub fn context_dir() -> PathBuf {
    setting_or("MC_BUILDER_DIR", "/root/photon-mc/gate/builder")
}

/// A path setting of the builder, checked (crate::safepath::env_path): a
/// malformed one stops sharukhan with a configuration error, as Config does.
fn setting_or(key: &str, default: &str) -> PathBuf {
    match crate::safepath::env_path(key) {
        Ok(p) => p.unwrap_or_else(|| PathBuf::from(default)),
        Err(e) => {
            eprintln!("sharukhan: configuration error: {e}");
            std::process::exit(78)
        }
    }
}

fn run(prog: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(prog)
        .args(args)
        .output()
        .map_err(|e| format!("running {prog}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{prog} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

// --- the host mount ---------------------------------------------------------

/// Undo mountinfo's octal escapes (`\040` for a space).
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 4], 8) {
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// The propagation of the mount AT `mount_point` in a mountinfo text: the
/// last entry for that point, which is the one on top of the stack. None
/// when the path is not a mount point.
pub fn propagation(mountinfo: &str, mount_point: &Path) -> Option<String> {
    let want = mount_point.to_string_lossy();
    let mut found = None;
    for line in mountinfo.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        if f.len() < 7 || unescape(f[4]) != want {
            continue;
        }
        let optional: Vec<&str> = f[6..].iter().take_while(|x| **x != "-").copied().collect();
        let kind = if optional.iter().any(|o| o.starts_with("shared:")) {
            "shared"
        } else if optional.iter().any(|o| o.starts_with("master:")) {
            "slave"
        } else if optional.iter().any(|o| *o == "unbindable") {
            "unbindable"
        } else {
            "private"
        };
        found = Some(kind.to_string());
    }
    found
}

/// The shared root must be a shared mount in THIS mount namespace, which for
/// sharukhan is the host's (the gate scripts nsenter into it).
pub fn check_shared(root: &Path) -> Result<(), String> {
    let info = fs::read_to_string("/proc/self/mountinfo").map_err(|e| format!("/proc/self/mountinfo: {e}"))?;
    match propagation(&info, root) {
        Some(p) if p == "shared" => Ok(()),
        p => Err(format!(
            "{} is {} in this mount namespace, but the builder container needs it shared: \
             Photon's tdnf sandbox runs in a sibling container that must see the mounts the build makes there. \
             Run `systemctl start photon-mc-gate-shared` (it runs at every boot), and run sharukhan in the host mount namespace",
            root.display(),
            p.map(|p| format!("a {p} mount")).unwrap_or_else(|| "not a mount point".into())
        )),
    }
}

// --- locked inputs ----------------------------------------------------------

/// `(sha256, file)` entries of a sha256sum-style lock.
pub fn parse_lock(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let mut f = l.split_whitespace();
        let (Some(h), Some(name), None) = (f.next(), f.next(), f.next()) else {
            return Err(format!("malformed lock line: {l}"));
        };
        if h.len() != 64 || !h.bytes().all(|c| c.is_ascii_hexdigit()) || name.contains('/') {
            return Err(format!("malformed lock line: {l}"));
        }
        out.push((h.to_lowercase(), name.to_string()));
    }
    if out.is_empty() {
        return Err("the lock lists nothing".into());
    }
    Ok(out)
}

/// `(requirement, sha256, file)` of wheels.lock.
pub fn wheel_pins(text: &str) -> Result<Vec<(String, String, String)>, String> {
    let mut out = Vec::new();
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() != 3 || !f[0].contains("==") || f[1].len() != 64 {
            return Err(format!("malformed wheels.lock line: {l}"));
        }
        out.push((f[0].to_string(), f[1].to_lowercase(), f[2].to_string()));
    }
    Ok(out)
}

/// Every locked file is present with its hash, and nothing else of `ext` is
/// in `dir`: an extra RPM would be installed by the `*.rpm` glob unverified.
pub fn verify_dir(dir: &Path, lock: &[(String, String)], ext: &str) -> Result<(), String> {
    for (h, name) in lock {
        let p = dir.join(name);
        let got = crate::sha256::file(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        if &got != h {
            return Err(format!("{}: sha256 {got} does not match the lock ({h})", p.display()));
        }
    }
    let rd = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if n.ends_with(ext) && !lock.iter().any(|(_, l)| *l == n) {
            return Err(format!("{}: {n} is not in the lock", dir.display()));
        }
    }
    Ok(())
}

/// What the image is built from, hashed: the tag and the image label.
pub fn inputs_hash(base_id: &str, rpms_lock: &str, wheels_lock: &str) -> String {
    let mut all = String::new();
    for part in [base_id, DOCKERFILE, SYSTEMCTL, PACKAGES, rpms_lock, wheels_lock] {
        all.push_str(&format!("{}\n{}\n", part.len(), part));
    }
    crate::sha256::bytes(all.as_bytes())[..16].to_string()
}

fn write_if_changed(p: &Path, text: &str, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    if fs::read_to_string(p).ok().as_deref() != Some(text) {
        fs::write(p, text).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).map_err(|e| format!("{}: {e}", p.display()))
}

fn wheels_sha256(fl: &Flavour) -> Result<String, String> {
    Ok(wheel_pins(&fl.wheels()?)?
        .iter()
        .map(|(_, h, f)| format!("{h}  {f}\n"))
        .collect())
}

/// Download any pinned wheel that is missing or does not match its hash.
fn fetch_wheels(fl: &Flavour, ctx: &Path, log: &mut dyn FnMut(&str)) -> Result<(), String> {
    let dir = ctx.join("wheels");
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let platform = format!("manylinux_2_17_{}", fl.arch);
    for (req, h, f) in wheel_pins(&fl.wheels()?)? {
        let p = dir.join(&f);
        if crate::sha256::file(&p).ok().as_deref() == Some(h.as_str()) {
            continue;
        }
        let _ = fs::remove_file(&p);
        log(&format!("  fetching {req}"));
        run(
            "python3",
            &["-m", "pip", "download", "--quiet", "--only-binary=:all:", "--no-deps", "--python-version", "3.14",
              "--platform", &platform, "--dest", &dir.to_string_lossy(), &req],
        )?;
        let got = crate::sha256::file(&p).map_err(|e| format!("{req}: expected {f}: {e}"))?;
        if got != h {
            let _ = fs::remove_file(&p);
            return Err(format!("{f}: sha256 {got} does not match wheels.lock ({h})"));
        }
    }
    Ok(())
}

// --- the image --------------------------------------------------------------

static IMAGE: Mutex<Vec<(&'static str, String)>> = Mutex::new(Vec::new());

fn cached_image(arch: &str) -> Result<Option<String>, String> {
    Ok(IMAGE.lock().map_err(|_| "builder image lock poisoned")?.iter().find(|(a, _)| *a == arch).map(|(_, t)| t.clone()))
}

fn cache_image(arch: &'static str, tag: &str) -> Result<(), String> {
    let mut g = IMAGE.lock().map_err(|_| "builder image lock poisoned")?;
    g.retain(|(a, _)| *a != arch);
    g.push((arch, tag.to_string()));
    Ok(())
}

fn label(image: &str) -> Option<String> {
    run("docker", &["image", "inspect", image, "--format", "{{index .Config.Labels \"sharukhan.inputs\"}}"])
        .ok()
        .map(|s| s.trim().to_string())
}

/// The builder image for the current definition and locks, built and proven
/// if it does not exist yet. Cached for the process.
pub fn ensure(log: &mut dyn FnMut(&str)) -> Result<String, String> {
    ensure_for(&Flavour::host(), log)
}

/// The builder image of a flavour (see [`ensure`]).
pub fn ensure_for(fl: &Flavour, log: &mut dyn FnMut(&str)) -> Result<String, String> {
    if let Some(t) = cached_image(fl.arch)? {
        return Ok(t);
    }
    let ctx = fl.context_dir();
    fs::create_dir_all(&ctx).map_err(|e| format!("{}: {e}", ctx.display()))?;
    write_if_changed(&ctx.join("Dockerfile"), DOCKERFILE, 0o644)?;
    write_if_changed(&ctx.join("systemctl"), SYSTEMCTL, 0o755)?;
    let wheels_lock = wheels_sha256(fl)?;
    write_if_changed(&ctx.join("wheels.sha256"), &wheels_lock, 0o644)?;
    let rpms_lock = fs::read_to_string(ctx.join("rpms.sha256")).map_err(|_| {
        format!("{} has no rpms.sha256: run `sharukhan builder lock{}` first", ctx.display(), lock_flag(fl))
    })?;

    let base_id = pinned_base_of(fl)?;
    let hash = inputs_hash(&base_id, &rpms_lock, &wheels_lock);
    let tag = format!("{}:{hash}", fl.repo);
    if label(&tag).as_deref() == Some(hash.as_str()) {
        cache_image(fl.arch, &tag)?;
        return Ok(tag);
    }

    log(&format!("  building the builder image {tag}"));
    verify_dir(&ctx.join("rpms"), &parse_lock(&rpms_lock)?, ".rpm")?;
    fetch_wheels(fl, &ctx, log)?;
    verify_dir(&ctx.join("wheels"), &parse_lock(&wheels_lock)?, ".whl")?;
    let base_tag = format!("sharukhan/photon-base:5.0-{}", &base_id[7..19]);
    run("docker", &["tag", &base_id, &base_tag])?;
    let mut build = Command::new("docker");
    build.arg("build");
    if let Some(p) = fl.platform {
        build.args(["--platform", p]);
    }
    let out = build
        .args(["--network", "none", "--label", &format!("sharukhan.inputs={hash}")])
        .args(["--build-arg", &format!("BASE={base_tag}"), "-t", &tag])
        .arg(&ctx)
        .env("DOCKER_BUILDKIT", "1")
        .output()
        .map_err(|e| format!("running docker build: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "docker build of {tag} failed: {}",
            String::from_utf8_lossy(&out.stderr).lines().rev().take(8).collect::<Vec<_>>().join(" | ")
        ));
    }
    if let Err(e) = prove(fl, &tag) {
        let _ = run("docker", &["rmi", &tag]);
        return Err(format!("{tag} was built but fails its proof, removed: {e}"));
    }
    log(&format!("  {tag}: every tool present, C compiles against glibc and the kernel headers, every pinned module at its version"));
    cache_image(fl.arch, &tag)?;
    Ok(tag)
}

fn lock_flag(fl: &Flavour) -> String {
    if fl.emulated() {
        format!(" --arch {}", fl.arch)
    } else {
        String::new()
    }
}

/// The tag the current definition and locks produce, and whether an image
/// with that tag and label exists - without building anything.
pub fn current_image() -> Result<(String, bool), String> {
    current_image_for(&Flavour::host())
}

pub fn current_image_for(fl: &Flavour) -> Result<(String, bool), String> {
    let ctx = fl.context_dir();
    let rpms_lock = fs::read_to_string(ctx.join("rpms.sha256"))
        .map_err(|_| format!("{} has no rpms.sha256: run `sharukhan builder lock{}`", ctx.display(), lock_flag(fl)))?;
    let base_id = pinned_base_of(fl)?;
    let hash = inputs_hash(&base_id, &rpms_lock, &wheels_sha256(fl)?);
    let tag = format!("{}:{hash}", fl.repo);
    let built = label(&tag).as_deref() == Some(hash.as_str());
    Ok((tag, built))
}

fn normalize(name: &str) -> String {
    name.to_lowercase().replace(['_', '.'], "-")
}

/// A C program the image must compile: what build.py does before every build
/// whose common tree has no `tools/bin/contain_unpriv` yet (a fresh build
/// root). glibc's `<errno.h>` includes the kernel's `<linux/errno.h>`.
const COMPILE_PROBE: &str = "#include <errno.h>\n#include <limits.h>\nint main(void) { return EINVAL == 0 || PATH_MAX == 0; }\n";

/// A new image is used only if every tool is there, it compiles C against
/// glibc and the kernel API headers, and pip reports every pinned module at
/// exactly its pinned version.
fn prove(fl: &Flavour, tag: &str) -> Result<(), String> {
    let script = format!(
        "for t in {}; do command -v $t >/dev/null || echo MISSING $t; done; \
         printf '{}' | gcc -x c -o /tmp/probe - 2>&1 | sed 's/^/COMPILE /'; /tmp/probe 2>/dev/null || echo 'COMPILE probe does not run'; \
         python3 -m pip list --format=freeze 2>/dev/null",
        TOOLS.join(" "),
        COMPILE_PROBE.replace('\n', "\\n")
    );
    let mut a = vec!["run", "--rm", "--pull", "never", "--network", "none"];
    if let Some(p) = fl.platform {
        a.extend(["--platform", p]);
    }
    let head = a.clone();
    a.extend([tag, "sh", "-c", script.as_str()]);
    let out = run("docker", &a)?;
    if fl.emulated() {
        let mut u = head;
        u.extend([tag, "uname", "-m"]);
        let m = run("docker", &u)?;
        if m.trim() != fl.arch {
            return Err(format!("the image runs as {}, not {}", m.trim(), fl.arch));
        }
    }
    let missing: Vec<&str> = out.lines().filter_map(|l| l.strip_prefix("MISSING ")).collect();
    if !missing.is_empty() {
        return Err(format!("missing tools: {}", missing.join(" ")));
    }
    let compile: Vec<&str> = out.lines().filter_map(|l| l.strip_prefix("COMPILE ")).collect();
    if !compile.is_empty() {
        return Err(format!("does not compile C against glibc and the kernel headers: {}", compile.join(" | ")));
    }
    let installed: Vec<(String, String)> = out
        .lines()
        .filter_map(|l| l.split_once("=="))
        .map(|(n, v)| (normalize(n), v.trim().to_string()))
        .collect();
    for (req, _, _) in wheel_pins(&fl.wheels()?)? {
        let (n, v) = req.split_once("==").unwrap_or((&req, ""));
        match installed.iter().find(|(i, _)| *i == normalize(n)) {
            Some((_, got)) if got == v => {}
            Some((_, got)) => return Err(format!("{n} is {got}, pinned {v}")),
            None => return Err(format!("{n} is not installed")),
        }
    }
    Ok(())
}

// --- running ----------------------------------------------------------------

fn under(p: &Path, root: &Path) -> bool {
    p.starts_with(root)
}

/// `make <args>` in `release`: on the host (`sudo make`, as before) or in the
/// builder container.
pub fn make_command(release: &Path, args: &[&str], log: &mut dyn FnMut(&str)) -> Result<Command, String> {
    match mode()? {
        Mode::Host => {
            let mut c = Command::new("sudo");
            c.arg("make").args(args).current_dir(release);
            Ok(c)
        }
        Mode::Container => {
            let root = shared_root();
            if !under(release, &root) {
                return Err(format!(
                    "{} is outside the builder's shared root {}: the container sees only that tree",
                    release.display(),
                    root.display()
                ));
            }
            check_shared(&root)?;
            let image = ensure(log)?;
            Ok(container_make(&image, &root, release, args))
        }
    }
}

/// The label a container of a job carries (SHARUKHAN_JOB, set by the job's
/// driver), so `sharukhan stop` ends the container and not only the
/// `docker run` client: a killed client leaves its container running.
pub const JOB_LABEL: &str = "sharukhan.job";

fn label_job(c: &mut Command) {
    if let Ok(j) = std::env::var("SHARUKHAN_JOB") {
        if !j.is_empty() && j.chars().all(|x| x.is_ascii_digit()) {
            c.args(["--label", &format!("{JOB_LABEL}={j}")]);
        }
    }
}

/// The running containers of job `job`.
pub fn job_containers(job: i64) -> Result<Vec<String>, String> {
    let out = run("docker", &["ps", "-q", "--filter", &format!("label={JOB_LABEL}={job}")])?;
    Ok(out.split_whitespace().map(str::to_string).collect())
}

/// Stop the containers of job `job`; the ones still running afterwards.
pub fn stop_job_containers(job: i64) -> Result<Vec<String>, String> {
    let ids = job_containers(job)?;
    if !ids.is_empty() {
        let mut a = vec!["stop", "-t", "20"];
        a.extend(ids.iter().map(String::as_str));
        let _ = run("docker", &a);
    }
    job_containers(job)
}

pub fn container_make(image: &str, root: &Path, release: &Path, args: &[&str]) -> Command {
    container_run(None, image, root, release, "make", args)
}

/// A build program of a release tree (`make`, or `python3 build.py` for a
/// target the Makefile cannot pass arguments to, such as
/// `pull-stage-rpms <url>`), run the way `make` is: as root, with the
/// network, the docker socket and the shared root. Unlike `tool_command`,
/// this is the build itself, not a reader of specs. An emulated flavour
/// always runs in its container, whatever MC_BUILDER says: the host cannot
/// run its binaries otherwise.
pub fn build_command_for(fl: &Flavour, release: &Path, prog: &str, args: &[&str], log: &mut dyn FnMut(&str)) -> Result<Command, String> {
    let m = if fl.emulated() { Mode::Container } else { mode()? };
    match m {
        Mode::Host => {
            let mut c = Command::new("sudo");
            c.arg(prog).args(args).current_dir(release);
            Ok(c)
        }
        Mode::Container => {
            let root = shared_root();
            if !under(release, &root) {
                return Err(format!(
                    "{} is outside the builder's shared root {}: the container sees only that tree",
                    release.display(),
                    root.display()
                ));
            }
            check_shared(&root)?;
            // the container mounts the shared root only: a path argument
            // outside it (a driver script, a cache) would name a file the
            // build cannot see, or one it would create inside the container
            let outside = outside_root(&root, args);
            if !outside.is_empty() {
                return Err(format!(
                    "{prog}: {} outside the builder's shared root {}: the container sees only that tree",
                    outside.join(", "),
                    root.display()
                ));
            }
            let image = ensure_for(fl, log)?;
            Ok(container_run(fl.platform, &image, &root, release, prog, args))
        }
    }
}

/// The absolute path arguments (also `--opt=/path`) that do not lie under
/// `root`; a path that climbs with `..` counts as outside, whatever it
/// resolves to.
pub fn outside_root(root: &Path, args: &[&str]) -> Vec<String> {
    args.iter()
        .filter_map(|a| {
            let p = match a.split_once('=') {
                Some((k, v)) if k.starts_with('-') => v,
                _ => a,
            };
            p.starts_with('/').then_some(p)
        })
        .filter(|p| {
            let path = Path::new(p);
            path.components().any(|c| c == std::path::Component::ParentDir) || !under(path, root)
        })
        .map(str::to_string)
        .collect()
}

fn container_run(platform: Option<&str>, image: &str, root: &Path, cwd: &Path, prog: &str, args: &[&str]) -> Command {
    let mut c = Command::new("docker");
    c.args(["run", "--rm", "--pull", "never", "--privileged", "--network", "host"]);
    if let Some(p) = platform {
        c.args(["--platform", p]);
    }
    label_job(&mut c);
    c
        .args(["-v", "/var/run/docker.sock:/var/run/docker.sock"])
        .arg("--mount")
        .arg(format!(
            "type=bind,src={r},dst={r},bind-propagation=rshared",
            r = root.display()
        ))
        .arg("-w")
        .arg(cwd)
        .arg(image)
        .arg(prog)
        .args(args);
    c
}

/// The directories a Python tool needs to see: the shared root, `cwd`, and
/// for every absolute path argument outside the root its nearest existing
/// directory. `/` itself is never mounted.
pub fn python_mounts(root: &Path, cwd: &Path, args: &[OsString]) -> Result<Vec<PathBuf>, String> {
    let mut dirs = vec![root.to_path_buf()];
    let mut want = vec![cwd.to_path_buf()];
    want.extend(args.iter().map(PathBuf::from).filter(|p| p.is_absolute()));
    for p in want {
        if under(&p, root) {
            continue;
        }
        let mut d = p.clone();
        while !d.is_dir() {
            match d.parent() {
                Some(up) => d = up.to_path_buf(),
                None => break,
            }
        }
        if d == Path::new("/") || d.as_os_str().is_empty() {
            return Err(format!("{}: refusing to mount / into the builder", p.display()));
        }
        if !dirs.iter().any(|x| d.starts_with(x)) {
            dirs.retain(|x| !x.starts_with(&d));
            dirs.push(d);
        }
    }
    Ok(dirs)
}

/// `python3 <args>` in `cwd`: on the host or in the builder container, with no
/// network and only the directories the call names.
pub fn python_command(cwd: &Path, args: &[OsString], log: &mut dyn FnMut(&str)) -> Result<Command, String> {
    tool_command("python3", cwd, args, log)
}

/// `python3 <args>` with `writable` the only directories it may write.
pub fn python_command_with(cwd: &Path, args: &[OsString], writable: &[PathBuf], log: &mut dyn FnMut(&str)) -> Result<Command, String> {
    tool_command_with("python3", cwd, args, writable, log)
}

/// The `docker run` flags of a reader container (see `tool_command`).
pub fn reader_flags() -> Vec<&'static str> {
    vec![
        "run",
        "--rm",
        "--network",
        "none",
        "--read-only",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev,size=2g",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "-e",
        "HOME=/tmp",
    ]
}

/// Any tool of the builder (`python3`, `rpmspec`, ...) in `cwd`: on the host,
/// or in the builder container with no network and only the directories the
/// call names mounted - read-only.
///
/// These tools read specs, and a spec can run commands: `rpmspec -P` expands
/// `%(...)`. The specs they read include ones an escalation's model proposed,
/// so the container is a reader and nothing else: every mount read-only, the
/// image's filesystem read-only, a private /tmp, no capabilities, no new
/// privileges, no network. A spec that tries to write the gate tree (where the
/// env files the host sources live) fails instead of succeeding as root.
pub fn tool_command(prog: &str, cwd: &Path, args: &[OsString], log: &mut dyn FnMut(&str)) -> Result<Command, String> {
    tool_command_with(prog, cwd, args, &[], log)
}

/// The same with `writable` the only directories mounted read-write (a log
/// directory the tool is given); each must exist.
pub fn tool_command_with(prog: &str, cwd: &Path, args: &[OsString], writable: &[PathBuf], log: &mut dyn FnMut(&str)) -> Result<Command, String> {
    match mode()? {
        Mode::Host => {
            let mut c = Command::new(prog);
            c.args(args).current_dir(cwd);
            Ok(c)
        }
        Mode::Container => {
            let root = shared_root();
            let image = ensure(log)?;
            let mut c = Command::new("docker");
            c.args(reader_flags());
            label_job(&mut c);
            for d in python_mounts(&root, cwd, args)? {
                // a writable directory is mounted once, read-write, below
                if !writable.iter().any(|w| w == &d) {
                    c.arg("-v").arg(format!("{0}:{0}:ro", d.display()));
                }
            }
            for w in writable {
                if !w.is_dir() {
                    return Err(format!("{}: a writable directory of the builder must exist", w.display()));
                }
                c.arg("-v").arg(format!("{0}:{0}:rw", w.display()));
            }
            c.arg("-w").arg(cwd).arg(image).arg(prog).args(args);
            Ok(c)
        }
    }
}

// --- lock -------------------------------------------------------------------

fn host_vr(name: &str) -> Option<(String, String)> {
    let out = Command::new("rpm")
        .args(["-q", "--qf", "%{VERSION}-%{RELEASE} %{SOURCERPM}\n", name])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let l = String::from_utf8_lossy(&out.stdout).lines().next()?.to_string();
    let (vr, src) = l.split_once(' ')?;
    Some((vr.to_string(), src.to_string()))
}

/// The NEVR to request for `name`: the host's when it has the package, else
/// the host's version-release of the package built from the same source,
/// unless that source family was moved to the repo version.
fn pin(name: &str, unpinned: &[String]) -> (String, Option<String>) {
    let mut h = host_vr(name);
    if h.is_none() {
        let mut p = name;
        while let Some((up, _)) = p.rsplit_once('-') {
            p = up;
            if let Some(x) = host_vr(p) {
                h = Some(x);
                break;
            }
        }
    }
    match h {
        Some((vr, src)) if !unpinned.contains(&src) => (format!("{name}-{vr}"), Some(src)),
        _ => (name.to_string(), None),
    }
}

/// Names in tdnf's "Installing:" table.
pub fn transaction_names(text: &str) -> Vec<String> {
    let body = text.split_once("Installing:").map(|(_, b)| b).unwrap_or("");
    let mut out: Vec<String> = body
        .lines()
        .take_while(|l| !l.starts_with("Total"))
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() >= 5 && matches!(f[1], "x86_64" | "aarch64" | "noarch")).then(|| f[0].to_string())
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// tdnf for a flavour: the host's own, or the emulated base image's (its
/// repositories resolve `$basearch` to aarch64), with the context directory
/// mounted at the same path.
fn tdnf(fl: &Flavour, root: &Path, args: &[&str]) -> std::process::Output {
    let mut c = if let Some(p) = fl.platform {
        let ctx = fl.context_dir();
        let mut c = Command::new("docker");
        c.args(["run", "--rm", "--pull", "never", "--network", "host", "--platform", p])
            .arg("-v")
            .arg(format!("{0}:{0}", ctx.display()))
            .arg(fl.base_id)
            .arg("tdnf");
        c
    } else {
        Command::new("tdnf")
    };
    c.arg("--installroot")
        .arg(root)
        .args(["--releasever", base_release()])
        .args(REPOS)
        .args(args)
        .output()
        .unwrap_or_else(|e| std::process::Output {
            status: std::os::unix::process::ExitStatusExt::from_raw(127 << 8),
            stdout: vec![],
            stderr: format!("running tdnf: {e}").into_bytes(),
        })
}

fn scratch(ctx: &Path, prefix: &str) -> Result<PathBuf, String> {
    let p = ctx.join(format!(".{prefix}.{}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(p)
}

/// Resolve packages.txt into a signed, pinned RPM set in `<ctx>/rpms` and
/// write `rpms.sha256`; fetch the pinned wheels.
pub fn lock_for(fl: &Flavour, log: &mut dyn FnMut(&str)) -> Result<(), String> {
    if fl.emulated() {
        pinned_base_of(fl)?;
    }
    let ctx = fl.context_dir();
    fs::create_dir_all(&ctx).map_err(|e| format!("{}: {e}", ctx.display()))?;
    let top: Vec<String> = PACKAGES
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect();
    let mut unpinned: Vec<String> = Vec::new();
    let mut fetched: Option<PathBuf> = None;
    for _ in 0..10 {
        // Resolve without downloading: the repo metadata can name a file the
        // mirror lacks (gdb-minimal-17.1-4 on 2026-10-23); only the pinned set
        // is fetched. --assumeno makes tdnf exit non-zero by design.
        let ir = scratch(&ctx, "ir")?;
        let req: Vec<String> = top.iter().map(|n| pin(n, &unpinned).0).collect();
        let mut a = vec!["--assumeno", "install"];
        a.extend(req.iter().map(String::as_str));
        let o = tdnf(fl, &ir, &a);
        let _ = fs::remove_dir_all(&ir);
        let mut names = transaction_names(&String::from_utf8_lossy(&o.stdout));
        names.extend(top.iter().cloned());
        names.sort();
        names.dedup();
        let pins: Vec<(String, String, Option<String>)> = names
            .iter()
            .map(|n| {
                let (p, src) = pin(n, &unpinned);
                (n.clone(), p, src)
            })
            .collect();
        let ir = scratch(&ctx, "ir")?;
        let dl = scratch(&ctx, "new")?;
        let dls = dl.to_string_lossy().to_string();
        let mut a = vec!["-y", "--downloadonly", "--downloaddir", dls.as_str(), "install"];
        a.extend(pins.iter().map(|(_, p, _)| p.as_str()));
        let o = tdnf(fl, &ir, &a);
        let _ = fs::remove_dir_all(&ir);
        if o.status.success() {
            fetched = Some(dl);
            break;
        }
        let _ = fs::remove_dir_all(&dl);
        let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        let mut moved: Vec<String> = Vec::new();
        for (n, p, src) in &pins {
            let named = text.contains(&format!("Package '{p}' not found"))
                || text.contains(&format!("provided by {n}-"));
            if let (true, Some(s)) = (named, src) {
                if !moved.contains(s) && !unpinned.contains(s) {
                    moved.push(s.clone());
                }
            }
        }
        if moved.is_empty() {
            let tail: Vec<&str> = text.lines().rev().take(4).collect();
            return Err(format!("tdnf could not fetch the pinned set: {}", tail.join(" | ")));
        }
        log(&format!("  moving to the repo version: {}", moved.join(" ")));
        unpinned.extend(moved);
    }
    let dl = fetched.ok_or("no consistent RPM set after 10 attempts")?;
    let mut files: Vec<PathBuf> = fs::read_dir(&dl)
        .map_err(|e| format!("{}: {e}", dl.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "rpm"))
        .collect();
    files.sort();
    let mut seen: Vec<String> = Vec::new();
    for f in &files {
        let fs_ = f.to_string_lossy().to_string();
        let n = run("rpm", &["-qp", "--qf", "%{NAME}", &fs_])?;
        if seen.contains(&n) {
            return Err(format!("several versions of {n} in the set"));
        }
        seen.push(n);
        let k = run("rpm", &["-K", &fs_])?;
        if !k.trim_end().ends_with("digests signatures OK") {
            return Err(format!("{}: no valid VMware signature", f.display()));
        }
    }
    let rpms = ctx.join("rpms");
    fs::create_dir_all(&rpms).map_err(|e| format!("{}: {e}", rpms.display()))?;
    for e in fs::read_dir(&rpms).map_err(|e| format!("{}: {e}", rpms.display()))?.flatten() {
        if e.path().extension().is_some_and(|x| x == "rpm") {
            fs::remove_file(e.path()).map_err(|er| format!("{}: {er}", e.path().display()))?;
        }
    }
    let mut lock = String::new();
    for f in &files {
        let name = f.file_name().unwrap_or_default().to_string_lossy().to_string();
        let h = crate::sha256::file(f)?;
        fs::rename(f, rpms.join(&name)).map_err(|e| format!("{name}: {e}"))?;
        lock.push_str(&format!("{h}  {name}\n"));
    }
    let _ = fs::remove_dir_all(&dl);
    fs::write(ctx.join("rpms.sha256"), &lock).map_err(|e| format!("rpms.sha256: {e}"))?;
    fetch_wheels(fl, &ctx, log)?;
    log(&format!(
        "locked {} RPMs (all VMware-signed) and {} wheels in {}; source families moved to the repo version: {}",
        files.len(),
        wheel_pins(&fl.wheels()?)?.len(),
        ctx.display(),
        if unpinned.is_empty() { "none".to_string() } else { unpinned.join(" ") }
    ));
    Ok(())
}

/// `sharukhan builder lock | ensure | status`
pub fn cli(args: &[String]) -> u8 {
    let mut log = |l: &str| println!("{l}");
    // `--arch aarch64`: the emulated flavour
    let (fl, rest): (Result<Flavour, String>, Vec<&String>) = match args.iter().position(|a| a == "--arch") {
        Some(i) => match args.get(i + 1) {
            Some(a) => (flavour(a), args.iter().enumerate().filter(|(k, _)| *k != i && *k != i + 1).map(|(_, a)| a).collect()),
            None => (Err("--arch needs a value".into()), Vec::new()),
        },
        None => (Ok(Flavour::host()), args.iter().collect()),
    };
    let fl = match fl {
        Ok(f) => f,
        Err(e) => {
            eprintln!("sharukhan builder: {e}");
            return 1;
        }
    };
    let r = match rest.first().map(|s| s.as_str()) {
        Some("lock") => lock_for(&fl, &mut log),
        Some("ensure") => ensure_for(&fl, &mut log).map(|t| println!("{t}")),
        Some("status") => {
            let root = shared_root();
            println!("mode: {:?} (MC_BUILDER)", mode().unwrap_or(Mode::Host));
            println!("shared root: {} - {}", root.display(), match check_shared(&root) {
                Ok(()) => "shared".to_string(),
                Err(e) => e,
            });
            Ok(())
        }
        _ => Err("usage: sharukhan builder [--arch aarch64] lock | ensure | status".into()),
    };
    match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("sharukhan builder: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_binfmt_probe_needs_enabled_and_flag_f() {
        let ok = "enabled\ninterpreter /usr/bin/qemu-aarch64-static\nflags: OCF\noffset 0\n";
        assert!(binfmt_ready(ok));
        assert!(!binfmt_ready("disabled\ninterpreter /x\nflags: OCF\n"));
        assert!(!binfmt_ready("enabled\ninterpreter /x\nflags: OC\n"), "without F the interpreter is not seen in a container");
        assert!(!binfmt_ready(""));
    }

    /// The host's own architecture builds natively, aarch64 included; an
    /// emulated aarch64 flavour only with the handler ready; nothing else.
    #[test]
    fn each_host_builds_its_own_architecture_natively() {
        let a = flavour_on("aarch64", "aarch64", || false).unwrap();
        assert_eq!((a.platform, a.base_id), (None, BASE_IMAGE_AARCH64_ID));
        assert!(a.wheels().unwrap().contains("aarch64"), "a native aarch64 builder takes the aarch64 binary wheels");
        let x = flavour_on("x86_64", "x86_64", || false).unwrap();
        assert_eq!((x.platform, x.base_id), (None, BASE_IMAGE_ID));
        let e = flavour_on("aarch64", "x86_64", || true).unwrap();
        assert_eq!(e.platform, Some("linux/arm64"));
        assert!(flavour_on("aarch64", "x86_64", || false).unwrap_err().contains("flag F"));
        assert!(flavour_on("x86_64", "aarch64", || true).unwrap_err().contains("no emulated path for x86_64"));
    }


    #[test]
    fn a_build_argument_outside_the_shared_root_is_named() {
        let root = Path::new("/r/gate");
        let args = ["/r/gate/work/drv.py", "-c", "cfg.json", "--cache=/var/cache/x", "/r/gate/../etc/x", "/r/gatex/y", "relative/z"];
        assert_eq!(outside_root(root, &args), vec!["/var/cache/x", "/r/gate/../etc/x", "/r/gatex/y"]);
        assert!(outside_root(root, &["/r/gate/a", "-t", "minimal-iso"]).is_empty());
    }

    /// The aarch64 wheels: the pure ones shared, the binary one swapped for
    /// its aarch64 file; a binary wheel without a counterpart fails.
    #[test]
    fn the_aarch64_wheels_share_the_pure_ones_and_swap_each_binary_one() {
        let w = flavour_wheels(WHEELS, WHEELS_AARCH64, "aarch64").unwrap();
        let pins = wheel_pins(&w).unwrap();
        assert_eq!(pins.len(), wheel_pins(WHEELS).unwrap().len());
        assert!(pins.iter().all(|(_, _, f)| f.ends_with("-none-any.whl") || f.contains("aarch64")), "{w}");
        assert!(!w.contains("x86_64"));
        let e = flavour_wheels(WHEELS, "", "aarch64").unwrap_err();
        assert!(e.contains("pyyaml") && e.contains("no aarch64 file"), "{e}");
        let bad = "pyyaml==6.0.3 c458b6d084f9b935061bc36216e8a69a7e293a2f1e68bf956dcd9e6cbcd143f5 pyyaml-x86_64.whl";
        assert!(flavour_wheels(WHEELS, bad, "aarch64").unwrap_err().contains("not an aarch64 wheel"));
    }

    /// The emulated flavour has its own context, tag and platform.
    #[test]
    fn the_aarch64_flavour_is_apart_from_the_host_one() {
        let h = Flavour::host();
        assert_eq!(h.platform, None);
        if std::env::consts::ARCH == "x86_64" && Path::new("/proc/sys/fs/binfmt_misc/qemu-aarch64").exists() {
            let a = flavour("aarch64").unwrap();
            assert_eq!(a.platform, Some("linux/arm64"));
            assert_ne!(a.context_dir(), h.context_dir());
            assert!(a.context_dir().to_string_lossy().ends_with("-aarch64"));
            assert_ne!(a.repo, h.repo);
            assert_ne!(a.base_id, h.base_id);
        }
        assert!(flavour("riscv64").unwrap_err().contains("no builder"));
    }

    /// The probe is a printf format: no `%`, no quote may reach the shell.
    #[test]
    fn the_compile_probe_survives_the_shell() {
        assert!(!COMPILE_PROBE.contains('%') && !COMPILE_PROBE.contains('\''));
    }

    /// glibc's headers include the kernel's (<errno.h> -> <linux/errno.h>):
    /// an image with glibc-devel and without linux-api-headers compiles nothing
    /// that includes errno.h - contain_unpriv in a fresh build root.
    #[test]
    fn the_image_carries_the_kernel_headers_glibcs_need() {
        let pkgs: Vec<&str> = PACKAGES.lines().map(str::trim).collect();
        assert!(pkgs.contains(&"glibc-devel") && pkgs.contains(&"gcc"));
        assert!(pkgs.contains(&"linux-api-headers"), "glibc-devel without linux-api-headers");
        assert!(COMPILE_PROBE.contains("#include <errno.h>"));
    }

    /// Live: a container labelled with a job is found and stopped by its
    /// label. Uses the docker daemon and the builder image.
    #[test]
    #[ignore]
    fn live_a_jobs_container_is_stopped_by_its_label() {
        let (image, _) = current_image().unwrap();
        let job = 900_000_000 + std::process::id() as i64;
        let id = run("docker", &["run", "-d", "--rm", "--network", "none", "--label", &format!("{JOB_LABEL}={job}"), &image, "sleep", "300"]).unwrap();
        assert_eq!(job_containers(job).unwrap(), vec![id[..12].to_string()]);
        assert!(stop_job_containers(job).unwrap().is_empty(), "stopped");
        assert!(job_containers(job + 1).unwrap().is_empty(), "another job's label matches nothing");
    }


    #[test]
    fn a_reader_container_cannot_write_and_has_no_privilege() {
        let f = reader_flags();
        for need in ["--network", "none", "--read-only", "--cap-drop", "ALL", "no-new-privileges"] {
            assert!(f.contains(&need), "{need} missing from {f:?}");
        }
        assert!(f.iter().any(|x| x.starts_with("/tmp:")), "a private /tmp");
        assert!(!f.contains(&"--privileged") && !f.iter().any(|x| x.contains("docker.sock")));
    }

    use super::*;

    #[test]
    fn the_mode_defaults_to_the_host_and_refuses_unknown_values() {
        assert_eq!(parse_mode(None).unwrap(), Mode::Host);
        assert_eq!(parse_mode(Some("host")).unwrap(), Mode::Host);
        assert_eq!(parse_mode(Some("container")).unwrap(), Mode::Container);
        assert!(parse_mode(Some("docker")).unwrap_err().contains("host and container"));
    }

    #[test]
    fn propagation_is_read_from_the_top_mount_at_that_point() {
        let info = "\
22 1 8:32 / / rw,relatime - ext4 /dev/sdc rw
95 22 8:32 /root/photon-mc/gate /root/photon-mc/gate rw,relatime - ext4 /dev/sdc rw
96 22 8:32 /root/photon-mc/gate /root/photon-mc/gate rw,relatime shared:401 - ext4 /dev/sdc rw
97 22 0:50 / /mnt/a\\040b rw master:3 - 9p x rw
";
        assert_eq!(propagation(info, Path::new("/root/photon-mc/gate")).as_deref(), Some("shared"));
        assert_eq!(propagation(info, Path::new("/")).as_deref(), Some("private"));
        assert_eq!(propagation(info, Path::new("/mnt/a b")).as_deref(), Some("slave"));
        assert_eq!(propagation(info, Path::new("/root")), None);
    }

    #[test]
    fn a_lock_is_strict_and_a_directory_must_match_it_exactly() {
        assert!(parse_lock("abc  x.rpm\n").is_err());
        assert!(parse_lock("# only a comment\n").is_err());
        let t = crate::safepath::test_base().join(format!("shk-builder-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        fs::create_dir_all(&t).unwrap();
        fs::write(t.join("a.rpm"), "A").unwrap();
        let lock = parse_lock(&format!("{}  a.rpm\n", crate::sha256::bytes(b"A"))).unwrap();
        assert!(verify_dir(&t, &lock, ".rpm").is_ok());
        fs::write(t.join("b.rpm"), "B").unwrap();
        assert!(verify_dir(&t, &lock, ".rpm").unwrap_err().contains("b.rpm is not in the lock"));
        fs::remove_file(t.join("b.rpm")).unwrap();
        fs::write(t.join("a.rpm"), "changed").unwrap();
        assert!(verify_dir(&t, &lock, ".rpm").unwrap_err().contains("does not match the lock"));
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn the_embedded_wheel_pins_parse_and_the_hash_follows_every_input() {
        let pins = wheel_pins(WHEELS).unwrap();
        assert!(pins.iter().any(|(r, _, _)| r.starts_with("license_expression==")));
        let a = inputs_hash(BASE_IMAGE_ID, "x  a.rpm\n", "y  b.whl\n");
        assert_eq!(a, inputs_hash(BASE_IMAGE_ID, "x  a.rpm\n", "y  b.whl\n"));
        assert_ne!(a, inputs_hash(BASE_IMAGE_ID, "x  c.rpm\n", "y  b.whl\n"));
        assert_ne!(a, inputs_hash("sha256:other", "x  a.rpm\n", "y  b.whl\n"));
        assert_eq!(a.len(), 16);
    }

    #[test]
    fn tdnfs_transaction_table_is_read_for_names_only() {
        let t = "Installing:\ngdb-minimal      x86_64       17.1-4.ph5       photon-updates  10.26M     3.66M\n\
                 ca-certificates  noarch  20260414-2.ph5  photon  1M  1M\nTotal installed size: 1M\n";
        assert_eq!(transaction_names(t), vec!["ca-certificates", "gdb-minimal"]);
        assert!(transaction_names("nothing to do").is_empty());
    }

    #[test]
    fn the_container_make_mounts_the_shared_root_with_propagation_and_the_socket() {
        let c = container_make("img:x", Path::new("/r"), Path::new("/r/5.0"), &["-j8", "tini"]);
        let a: Vec<String> = c.get_args().map(|s| s.to_string_lossy().to_string()).collect();
        let j = a.join(" ");
        assert!(j.contains("--privileged"));
        assert!(j.contains("/var/run/docker.sock:/var/run/docker.sock"));
        assert!(j.contains("type=bind,src=/r,dst=/r,bind-propagation=rshared"));
        assert!(j.ends_with("-w /r/5.0 img:x make -j8 tini"), "{j}");
    }

    #[test]
    fn a_python_call_mounts_only_what_it_names_and_never_root() {
        let t = crate::safepath::test_base().join(format!("shk-builder-py-{}", std::process::id()));
        fs::create_dir_all(t.join("a/b")).unwrap();
        let args: Vec<OsString> = vec![
            "-c".into(),
            t.join("a/b/missing.txt").into(),
            t.join("a").into(),
            "/r/inside".into(),
        ];
        let m = python_mounts(Path::new("/r"), Path::new("/r/x"), &args).unwrap();
        assert_eq!(m, vec![PathBuf::from("/r"), t.join("a")]);
        let bad: Vec<OsString> = vec!["/no-such-top-level-dir/x".into()];
        assert!(python_mounts(Path::new("/r"), Path::new("/r"), &bad).unwrap_err().contains("refusing to mount /"));
        let _ = fs::remove_dir_all(&t);
    }
}
