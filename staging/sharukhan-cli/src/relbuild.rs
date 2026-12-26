//! ISOs of another Photon release line (4.0), built from that release's own
//! tree.
//!
//! The 5.0 cascade (buildexec) builds a release tree together with the
//! `common` branch: the package builder, the spec checker and build.py live
//! there, and the media are composed by an installer image. 4.0 predates that
//! split. Its tree carries its own build.py, package builder and spec checker,
//! has no `common-branch-path`, and build.py composes the ISO itself with the
//! installer it pip-installs at the tree's own photon-os-installer version
//! (2.7 on 4.0). None of the 5.0 cascade's stages fits that tree, so this is
//! its own, deliberately small path, and it runs Photon's own tools for every
//! step that decides content:
//!
//! 1. **The tree.** `work/rel<r>-root/<r>` (a baseline: `baseline-rel<r>-root`),
//!    cloned from the gate repository, with the fork as a second remote. The
//!    base is the fork's `<r>` branch, the PRs are the `[release <r>]` section
//!    of the variants file; their commits are cherry-picked onto the base,
//!    each commit once (`--cherry-pick` drops what a stacked branch repeats).
//!    A conflict fails the build and names the branch.
//! 2. **Published RPMs.** A from-source 4.0 build is a thousand packages. What
//!    the PRs do not change is exactly what vmware publishes, at the same
//!    NEVR, so the stage is seeded with build.py's own `pull-stage-rpms`
//!    target: it lists every RPM file name the tree's specs produce and
//!    downloads the ones a published repository has. Only the rest is built.
//! 3. **What must never come from a repository.** A spec the PRs change must
//!    be built from the PR, never satisfied by a published RPM of the same
//!    file name (a PR's Release is the target's next one, which vmware may
//!    publish later with its own change). Every RPM of a changed spec, by
//!    name and any version, is removed before and after the seeding.
//! 4. **Stage hygiene.** RPMs built locally by an earlier run are not
//!    published: the manifest of what the seeding left (`.sharukhan-published`)
//!    is the only thing a later run keeps. Anything else in the stage, an
//!    earlier PR's build or a baseline's, is removed first, so every build
//!    starts from published RPMs alone and the ISO cache (inputs.txt) is what
//!    saves a rebuild.
//! 5. **The build** is `python3 build.py -t <minimal-iso|iso>` in the builder,
//!    with the tree's build-config.json and the host's thread count.
//! 7. **Downloads are shared.** Each build.py call runs under a small driver
//!    ([`DRIVER`]) that routes build.py's fetches through caches under the
//!    work directory and hard-links the file into the stage. Published RPMs
//!    (PullSources.downloadFile) are cached per release and architecture,
//!    checked against the repository's own index and its sha256 on every
//!    use (a verified marker spares the hash of an unchanged file). Sources
//!    (PullSources.get) are cached by the checksum the spec names
//!    (`SOURCES/<algo>/<hex>/<file>`), so a file name that another release
//!    pins to other bytes never meets this one; a cached file that fails its
//!    checksum is evicted. A second root of the same release (the baseline
//!    beside the gate's) downloads nothing it already has; build.py still
//!    decides which files the tree needs.
//! 8. **Disk.** A build starts only with MC_MIN_FREE_GB (60) free on the work
//!    filesystem (crate::disk::build_floor).
//! 6. **The media** must carry each changed spec's packages at the spec's own
//!    version-release (where the image carries them at all), and the
//!    installer the tree's spec builds; otherwise the ISO is refused and no
//!    cache entry is written.
//!
//! The canister is the release's default (4.0: the prebuilt 5.10 canister its
//! linux spec links); an `equivalent` canister has no 4.0 path and is refused.
//!
//! **aarch64.** A request whose canister is `fips0-aarch64` (the matrix's
//! aarch64 rows) is the same path for aarch64, on this x86_64 host under
//! qemu-aarch64 emulation: its own root (`rel<r>-root-aarch64`), the aarch64
//! builder (crate::builder::Flavour), the `_aarch64` repositories and caches.
//! Only what the PRs change is compiled under emulation; everything else is
//! published. Its verdict is the build and the media checks, never an
//! install: VMware on x86_64 cannot run an aarch64 guest.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::build::{IsoRequest, Plan, INPUTS_FILE};
use crate::config::Config;

/// Releases whose tree builds itself: their own build.py, no common branch.
/// A release is added here only once its tree has been checked to have that
/// shape (`check_tree` re-checks it on every build).
pub const SELF_CONTAINED: &[&str] = &["4.0"];

/// The repositories the stage is seeded from, `{r}` and `{arch}` substituted.
/// MC_PUBLISHED_REPOS (comma-separated, same placeholders) replaces them.
const PUBLISHED_REPOS: &str = "https://packages.broadcom.com/photon/{r}/photon_release_{r}_{arch},https://packages.broadcom.com/photon/{r}/photon_updates_{r}_{arch}";

/// What the seeding left in stage/RPMS: the only files a later run keeps.
pub const MANIFEST: &str = ".sharukhan-published";

/// Runs the tree's build.py with PullSources.downloadFile routed through the
/// shared caches. argv: tree, rpm cache, source cache, then build.py's own
/// arguments. Every RPM is checked against the repository's own index: one
/// the index does not list is refused without a request; a cached one is
/// used only with a verified marker (the index's sha256, bound to the file's
/// size, mtime and inode) or after hashing to that sha256, and is evicted
/// otherwise; a missing one is downloaded through `.part` and enters the
/// cache only with the index's sha256. A cached file is hard-linked into the
/// stage (copied across filesystems). So a cache holds published content alone.
pub const DRIVER: &str = r#"
import gzip, hashlib, os, shutil, sys
import xml.etree.ElementTree as ET
tree, rpm_cache, src_cache = (os.path.abspath(a) for a in sys.argv[1:4])
sys.argv = ["build.py"] + sys.argv[4:]
os.chdir(tree)
sys.path.insert(0, tree)
import build
orig = build.downloader.downloadFile
stage_rpms = os.path.join(tree, "stage", "RPMS") + os.sep
# a published repository's own index (repodata primary): pull-stage-rpms
# asks for every RPM the tree's specs name, most of which a given repository
# does not hold; the index answers those without a request each, and gives
# the sha256 a fetched RPM must have
indexes = {}
def index(base):
    """The repository's index (href -> sha256), or None when `base` is not
    a repository (no index there); remembered either way."""
    if base not in indexes:
        ns = {"r": "http://linux.duke.edu/metadata/repo", "c": "http://linux.duke.edu/metadata/common"}
        tmp = os.path.join(rpm_cache, ".index")
        os.makedirs(tmp, exist_ok=True)
        try:
            repomd = orig(base + "/repodata/repomd.xml", os.path.join(tmp, "repomd.xml"))
            href = next(d.find("r:location", ns).get("href") for d in ET.parse(repomd).getroot().findall("r:data", ns) if d.get("type") == "primary")
            primary = orig(base + "/" + href, os.path.join(tmp, "primary.xml.gz"))
            with gzip.open(primary) as f:
                root = ET.parse(f).getroot()
        except Exception:
            indexes[base] = None
            return None
        finally:
            for x in ("repomd.xml", "primary.xml.gz"):
                if os.path.exists(os.path.join(tmp, x)):
                    os.remove(os.path.join(tmp, x))
        idx = {}
        for pkg in root.findall("c:package", ns):
            ck = pkg.find("c:checksum", ns)
            if ck is not None and ck.get("type") == "sha256":
                idx[pkg.find("c:location", ns).get("href")] = ck.text.strip()
        if not idx:
            raise SystemExit("sharukhan-cache: %s lists no packages" % base)
        print("sharukhan-cache: %s lists %d packages" % (base, len(idx)))
        indexes[base] = idx
    return indexes[base]
def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()
def link(src, dst):
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    tmp = dst + ".sharukhan-link"
    if os.path.lexists(tmp):
        os.remove(tmp)
    try:
        os.link(src, tmp)
    except OSError:
        shutil.copy2(src, tmp)
    os.replace(tmp, dst)
def published_sha256(url):
    """The sha256 the repository's index gives the file `url` names: the
    repository is the url without its last two segments (<arch>/<file>),
    else without its last one. None when no index lists it."""
    parts = url.split("/")
    for n in (2, 1):
        if len(parts) <= n + 3:
            continue
        idx = index("/".join(parts[:-n]))
        if idx is not None and "/".join(parts[-n:]) in idx:
            return idx["/".join(parts[-n:])]
    return None
# a cached RPM is trusted only through its marker: the index's sha256 it was
# checked against, bound to the file's size, mtime and inode; anything else
# (no marker, another checksum, the file changed) is hashed again
def marker_of(c, want):
    st = os.stat(c)
    return "%s %d %d %d\n" % (want, st.st_size, st.st_mtime_ns, st.st_ino)
def verified(c, want):
    m = c + ".sha256"
    if os.path.isfile(m) and open(m).read() == marker_of(c, want):
        return True
    if sha256(c) != want:
        return False
    open(m, "w").write(marker_of(c, want))
    return True
def cached(url, dst):
    d = os.path.abspath(dst)
    if not d.startswith(stage_rpms):
        return orig(url, dst)
    rel = d[len(stage_rpms):]
    c = os.path.join(rpm_cache, rel)
    want = published_sha256(url)
    if want is None:
        raise FileNotFoundError("%s: not in the repository's index" % rel)
    if os.path.isfile(c) and not verified(c, want):
        for x in (c, c + ".sha256"):
            if os.path.exists(x):
                os.remove(x)
        print("sharukhan-cache: evicted %s (not the index's sha256)" % os.path.basename(c))
    if not os.path.isfile(c):
        tmp = c + ".part"
        os.makedirs(os.path.dirname(c), exist_ok=True)
        if os.path.lexists(tmp):
            os.remove(tmp)
        orig(url, tmp)
        got = sha256(tmp)
        if got != want:
            os.remove(tmp)
            raise SystemExit("sharukhan-cache: %s has sha256 %s, the index says %s" % (rel, got, want))
        os.replace(tmp, c)
        open(c + ".sha256", "w").write(marker_of(c, want))
        print("sharukhan-cache: fetched %s" % os.path.basename(c))
    if not (os.path.exists(d) and os.path.samefile(c, d)):
        link(c, d)
    return dst
build.downloader.downloadFile = cached
# sources: keyed by the checksum the spec names (<algo>/<hex>/<file>), so a
# file name another release or spec pins to other bytes never meets it; a
# cached file that fails its checksum is evicted, a stage copy that fails
# it is replaced, and only a file that passes enters the cache
orig_get = build.downloader.get
ALGOS = ("sha512", "sha256", "sha1", "md5")
def cached_get(package, source, checksum, sourcesPath, URLs, logger):
    algo = next((a for a in ALGOS if a in checksum), None)
    if algo is None or os.sep in source:
        return orig_get(package, source, checksum, sourcesPath, URLs, logger)
    want = {algo: checksum[algo]}
    ok = lambda p: build.downloader.isFileHashOkay(p, want)
    c = os.path.join(src_cache, algo, checksum[algo], source)
    d = os.path.join(sourcesPath, source)
    if os.path.isfile(c) and not ok(c):
        os.remove(c)
        print("sharukhan-cache: evicted %s (fails its %s)" % (source, algo))
    if os.path.lexists(d) and not (os.path.isfile(d) and ok(d)):
        os.remove(d)
    if os.path.isfile(c):
        if not os.path.exists(d):
            link(c, d)
        return
    orig_get(package, source, checksum, sourcesPath, URLs, logger)
    if os.path.isfile(d) and ok(d):
        link(d, c)
        print("sharukhan-cache: fetched %s" % source)
build.downloader.get = cached_get
build.main()
"#;

/// The shared caches: published RPMs by release and architecture, sources
/// for every release (an archive's name carries its version, and build.py
/// verifies its sha512 whichever root it lands in).
pub fn rpm_cache(cfg: &Config, r: &str, arch: &str) -> PathBuf {
    cfg.work.join("published-cache").join(format!("{r}-{arch}")).join("RPMS")
}

pub fn source_cache(cfg: &Config) -> PathBuf {
    cfg.work.join("published-cache").join("SOURCES")
}

/// The request is for another release than the configured tree's.
pub fn other_release<'a>(cfg: &Config, req: &'a IsoRequest) -> Option<&'a str> {
    req.release.as_deref().filter(|r| *r != cfg.release)
}

/// Why the configured release's cascade cannot build for an emulated
/// architecture: it composes its media with the installer image sharukhan
/// builds for the host (crate::poiimage), from the release and common trees
/// together, and drives build.py natively. An emulated {release} build needs
/// that image for {arch} and the cascade's stages in the {arch} builder;
/// neither exists. Another release that builds itself (relbuild) does have
/// a {arch} path.
pub const NO_CASCADE_ARCH: &str = "{release} {arch}: no build path - the {release} cascade composes \
    its media with the installer image built for this host and drives build.py natively, and has \
    neither an {arch} installer image nor {arch} stages; only a release that builds itself \
    (relbuild: 4.0) builds {arch} media here";

/// The architecture a request's media are for: its canister axis names it
/// (`fips0-aarch64`), as a matrix row's does (Permutation::arch).
pub fn req_arch(req: &IsoRequest) -> &'static str {
    if req.canister.split('+').next().unwrap_or("").contains("aarch64") {
        "aarch64"
    } else {
        std::env::consts::ARCH
    }
}

/// The canister a request may ask for on `arch`: the release's own prebuilt
/// one on the host's architecture, `fips0-<arch>` (no FIPS canister is
/// published for it) on an emulated one.
pub fn canister_ok(canister: &str, arch: &str) -> bool {
    if arch == std::env::consts::ARCH {
        canister == "prebuilt"
    } else {
        canister == format!("fips0-{arch}")
    }
}

/// Why this host cannot build release `r`, or None when it can.
pub fn unsupported(r: &str) -> Option<String> {
    if SELF_CONTAINED.contains(&r) {
        None
    } else {
        Some(format!(
            "release {r} has no build path here: only {} build from their own tree (their own \
             build.py, no common branch)",
            SELF_CONTAINED.join(", ")
        ))
    }
}

/// The kickstart keys a release's installer does not know, by the row
/// variant that needs them: release, variant, key, why. Its installer
/// refuses an unknown key outright ("Unknown install_config keys"), and the
/// guest then waits in the installer for an answer nothing gives.
///
/// 4.0 ships photon-os-installer 2.7, whose `Installer.known_keys`
/// (photon_installer/installer.py at v2.7) has no `security`: the FIPS and
/// SELinux switches came with 2.8. On 4.0, FIPS is not an installer option.
const MISSING_KS_KEYS: &[(&str, &str, &str)] = &[("4.0", "fips", "security"), ("4.0", "selinux", "security")];

/// Why a row of release `r` with `variant` cannot be installed, if it cannot.
pub fn variant_unsupported(r: &str, variant: &str) -> Option<String> {
    MISSING_KS_KEYS.iter().find(|(rel, v, _)| *rel == r && *v == variant).map(|(_, v, key)| {
        format!(
            "variant={v} needs the kickstart key `{key}`, which release {r}'s installer does not \
             know (photon-os-installer 2.7, Installer.known_keys) - it refuses the kickstart"
        )
    })
}

/// The build root of release `r`: its own, never the configured release's;
/// a baseline's apart from the gate's.
pub fn root(cfg: &Config, r: &str, arch: &str) -> PathBuf {
    let a = if arch == std::env::consts::ARCH { String::new() } else { format!("-{arch}") };
    match cfg.baseline {
        Some(_) => cfg.work.join(format!("baseline-rel{r}-root{a}")),
        None => cfg.work.join(format!("rel{r}-root{a}")),
    }
}

pub fn tree(cfg: &Config, r: &str, arch: &str) -> PathBuf {
    root(cfg, r, arch).join(r)
}

fn fork_url(cfg: &Config) -> String {
    if cfg.fork.contains("://") || cfg.fork.starts_with('/') {
        cfg.fork.clone()
    } else {
        format!("https://github.com/{}.git", cfg.fork)
    }
}

/// The PR branches of release `r`: its `[release <r>]` section, or none for
/// a baseline. A variants file without the section is refused: it does not
/// speak for that release, and building it bare would report the upstream
/// tree as if it carried the PRs.
pub fn branches(cfg: &Config, r: &str) -> Result<Vec<String>, String> {
    if cfg.baseline.is_some() {
        return Ok(Vec::new());
    }
    let vs = crate::variants::load_file(&cfg.variants_file)?;
    vs.release_branches(r).map(<[String]>::to_vec).ok_or_else(|| {
        format!(
            "{} has no [release {r}] section: it does not say which PRs a {r} ISO carries \
             (an empty section builds the {r} tree as it is)",
            cfg.variants_file.label()
        )
    })
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=sharukhan", "-c", "user.email=sharukhan@localhost"])
        .args(args)
        .output()
        .map_err(|e| format!("running git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn rev(dir: &Path, r: &str) -> Result<String, String> {
    git(dir, &["rev-parse", "--verify", &format!("{r}^{{commit}}")]).map(|s| s.trim().to_string())
}

/// The fork's ref of a branch in the release tree.
fn fork_ref(b: &str) -> String {
    format!("refs/remotes/fork/{b}")
}

/// Refuse a request this path cannot serve, before anything is touched.
pub fn check_request(cfg: &Config, req: &IsoRequest, r: &str) -> Result<(), String> {
    if let Some(why) = unsupported(r) {
        return Err(why);
    }
    let arch = req_arch(req);
    if !canister_ok(&req.canister, arch) {
        return Err(format!(
            "release {r}: canister={} has no path here; a {r} ISO links the canister its \
             tree's kernel spec names (prebuilt; fips0-<arch> for an emulated architecture)",
            req.canister
        ));
    }
    crate::builder::flavour(arch)?;
    if req.kernel.is_some() || req.systemd.is_some() || req.subrelease.is_some() || !req.hyperv.is_empty() || req.compose_only {
        return Err(format!(
            "release {r}: kernel and systemd profiles, pinned subreleases, Hyper-V variants and \
             --compose-only are 5.0 axes; none applies to a {r} ISO"
        ));
    }
    if cfg.kernel.is_some() || cfg.systemd.is_some() {
        return Err(format!("release {r}: a kernel or systemd profile is configured; it does not apply to {r}"));
    }
    req.img()?;
    Ok(())
}

/// The tree must build itself: a build.py of its own and no common branch.
/// The 5.0 tree has neither, and building it here would produce media this
/// path does not understand.
fn check_tree(tree: &Path, r: &str) -> Result<serde_json::Value, String> {
    if !tree.join("build.py").is_file() {
        return Err(format!("{}: no build.py - release {r} does not build from its own tree", tree.display()));
    }
    let p = tree.join("build-config.json");
    let cfg: serde_json::Value = serde_json::from_str(&fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    if cfg.get("common-branch-path").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty()) {
        return Err(format!("{}: names a common-branch-path; release {r} is not self-contained", p.display()));
    }
    let v = cfg["photon-build-param"]["photon-release-version"].as_str().unwrap_or("");
    if v != r {
        return Err(format!("{}: photon-release-version is {v:?}, not {r}", p.display()));
    }
    Ok(cfg)
}

/// Clone the tree on first use; fetch the fork's base and PR branches.
fn ensure_tree(cfg: &Config, r: &str, arch: &str, branches: &[String], fetch: bool, log: &mut dyn FnMut(&str)) -> Result<PathBuf, String> {
    let t = tree(cfg, r, arch);
    if !t.join(".git").exists() {
        if let Some(p) = t.parent() {
            fs::create_dir_all(p).map_err(|e| format!("{}: {e}", p.display()))?;
        }
        log(&format!("cloning {} -> {}", cfg.gate_repo.display(), t.display()));
        let ok = Command::new("git")
            .args(["clone", "--quiet", "--no-checkout"])
            .arg(&cfg.gate_repo)
            .arg(&t)
            .status()
            .map_err(|e| format!("git clone: {e}"))?;
        if !ok.success() {
            return Err(format!("cloning {} failed", cfg.gate_repo.display()));
        }
    }
    let url = fork_url(cfg);
    match git(&t, &["remote", "get-url", "fork"]) {
        Ok(u) if u.trim() == url => {}
        Ok(_) => {
            git(&t, &["remote", "set-url", "fork", &url])?;
        }
        Err(_) => {
            git(&t, &["remote", "add", "fork", &url])?;
        }
    }
    if fetch {
        // one ref per fetch: a fetch naming many refs has failed against
        // GitHub (build::assemble_variant_patches), and one at a time names
        // the ref that could not be fetched
        for b in std::iter::once(r.to_string()).chain(branches.iter().cloned()) {
            git(&t, &["fetch", "-q", "fork", &format!("+refs/heads/{b}:{}", fork_ref(&b))])
                .map_err(|e| format!("fetching {b} from {url}: {e}"))?;
        }
    }
    Ok(t)
}

/// The inputs a build of this request records, from the tree's refs as they
/// are (the build fetches first). Everything that decides the media: the
/// base, each PR branch, the image type, the builder, the repositories the
/// stage is seeded from.
pub fn inputs(cfg: &Config, req: &IsoRequest, r: &str, t: &Path, branches: &[String]) -> Result<String, String> {
    let mut out = format!("release {r}\nrelease-base {}\n", rev(t, &fork_ref(r))?);
    for b in branches {
        out.push_str(&pr_line(b, &rev(t, &fork_ref(b))?));
    }
    let arch = req_arch(req);
    out.push_str(&format!("img {}\npoi {}\ncanister {}\n{}", req.img()?, req.poi, req.canister, arch_line(arch, std::env::consts::ARCH)));
    let fl = crate::builder::flavour(arch)?;
    match (crate::builder::mode()?, fl.platform) {
        (crate::builder::Mode::Host, None) => out.push_str("builder host\n"),
        _ => out.push_str(&format!("builder {}\n", crate::builder::current_image_for(&fl)?.0)),
    }
    out.push_str(&format!("published {}\n", repos(r, arch)?.join(" ")));
    if cfg.baseline.is_some() {
        out.push_str("baseline the release tree without any PR\n");
    }
    Ok(out)
}

/// The `arch` input line: only for media of another architecture than the
/// host's. A host-architecture build records none, as every one did before
/// the emulated path existed, so their records stay current.
pub fn arch_line(arch: &str, host: &str) -> String {
    if arch == host {
        String::new()
    } else {
        format!("arch {arch}\n")
    }
}

/// One input line per PR branch. The record is compared key by key (the
/// key is the text before the first space), so the branch is part of the
/// key: with one shared `pr` key, two branches would read as one key whose
/// value moved, and every ISO of two or more PRs would always be stale.
pub fn pr_line(branch: &str, sha: &str) -> String {
    format!("pr:{branch} {sha}\n")
}

/// The published repositories for release `r` on `arch`.
pub fn repos(r: &str, arch: &str) -> Result<Vec<String>, String> {
    let tmpl = std::env::var("MC_PUBLISHED_REPOS").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| PUBLISHED_REPOS.to_string());
    let v: Vec<String> = tmpl
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.replace("{r}", r).replace("{arch}", arch))
        .collect();
    if v.is_empty() {
        return Err("MC_PUBLISHED_REPOS names no repository".into());
    }
    for u in &v {
        if !u.starts_with("https://") || u.contains(char::is_whitespace) || u.contains('{') {
            return Err(format!("published repository {u:?}: an https URL with {{r}}/{{arch}} substituted is required"));
        }
    }
    Ok(v)
}

/// The cache decision: present AND built from the inputs a build would use
/// now. Reads the refs as they are; `resolve` fetches before deciding.
pub fn plan(cfg: &Config, req: &IsoRequest, force: bool, allow_build: bool) -> Result<Plan, String> {
    let r = other_release(cfg, req).ok_or("not another release's request")?;
    check_request(cfg, req, r)?;
    let iso = req.dir(cfg).join("photon.iso");
    let mut stale = None;
    if !force && iso.exists() {
        let dir = iso.parent().unwrap_or(Path::new("/"));
        let t = tree(cfg, r, req_arch(req));
        let now = branches(cfg, r).and_then(|b| inputs(cfg, req, r, &t, &b));
        match (fs::read_to_string(dir.join(INPUTS_FILE)), now) {
            (Ok(rec), Ok(now)) => match crate::build::inputs_diff_pub(&rec, &now) {
                None => match crate::cachecheck::iso_matches_record(dir) {
                    Ok(()) => return Ok(Plan::Cached(iso)),
                    Err(e) => stale = Some(e),
                },
                Some(why) => stale = Some(why),
            },
            (Err(_), _) => stale = Some(format!("it has no {INPUTS_FILE}, so what it was built from is unknown")),
            (_, Err(e)) => stale = Some(format!("the current inputs cannot be determined ({e})")),
        }
    }
    if let (Some(why), false) = (&stale, allow_build) {
        return Err(format!("the cached {r} ISO at {} is stale: {why}. Rebuild it with --allow-build.", iso.display()));
    }
    if !allow_build {
        return Err(format!(
            "no {r} ISO at {} and building is off by default (a {r} build takes hours). \
             Run with --allow-build when you mean it.",
            iso.display()
        ));
    }
    Ok(Plan::Build(iso))
}

/// The commits of `branch` not yet on HEAD, oldest first, each once: a
/// stacked branch repeats its parent's commits, and `--cherry-pick` drops a
/// commit whose patch HEAD already carries.
fn commits_to_pick(t: &Path, base: &str, branch: &str) -> Result<Vec<String>, String> {
    let range = format!("HEAD...{branch}");
    let not_base = format!("^{base}");
    let out = git(t, &["rev-list", "--reverse", "--right-only", "--cherry-pick", "--no-merges", &range, &not_base])?;
    Ok(out.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())
}

/// The branch has no commit over the base that the base does not already
/// carry (by patch, `--cherry-pick`).
fn adds_nothing(t: &Path, base: &str, branch: &str) -> Result<bool, String> {
    let range = format!("{base}...{branch}");
    let out = git(t, &["rev-list", "--right-only", "--cherry-pick", "--no-merges", &range])?;
    Ok(out.trim().is_empty())
}

/// Check out the base and cherry-pick every PR branch onto it. The working
/// tree is reset to the base first (the stage, untracked, stays).
///
/// The picks are then soft-reset onto the base: HEAD stays the base commit,
/// with the PRs' changes in the index and the working tree. build.py names
/// the ISO after `git rev-parse --short HEAD`, so the media carry the base
/// commit's name, as a 5.0 ISO does, and `iso-content` attributes every
/// package that differs from it to the PR that changes it. Returns the tree
/// id of the applied state.
fn assemble(t: &Path, r: &str, branches: &[String], log: &mut dyn FnMut(&str)) -> Result<String, String> {
    let base = fork_ref(r);
    git(t, &["checkout", "-q", "-f", "-B", &format!("sharukhan-rel{r}"), &base])?;
    git(t, &["clean", "-fdq", "-e", "/stage"])?;
    for b in branches {
        let picks = commits_to_pick(t, &base, &fork_ref(b))?;
        if picks.is_empty() {
            // nothing left to pick: either every commit of the branch is
            // already applied (a stacked parent listed after its child), or
            // the branch adds nothing over the base at all - only that is stale
            if adds_nothing(t, &base, &fork_ref(b))? {
                return Err(format!("{b} adds nothing to {r}: a listed PR branch with no commits of its own is stale"));
            }
            log(&format!("  {b}: already applied (its commits came with an earlier branch)"));
            continue;
        }
        for c in &picks {
            if let Err(e) = git(t, &["cherry-pick", "-x", c]) {
                let _ = git(t, &["cherry-pick", "--abort"]);
                return Err(format!("CONFLICT applying {b} ({c}) onto {r}: {e}"));
            }
        }
        log(&format!("  {b}: {} commit(s) applied", picks.len()));
    }
    git(t, &["reset", "-q", "--soft", &base])?;
    git(t, &["write-tree"]).map(|s| s.trim().to_string())
}

/// The specs the PRs change, relative to the tree: every spec of each
/// package directory (`SPECS/<pkg>`) in which the PRs change any file. A
/// spec builds from what lies beside it - an `%include` such as the kernel's
/// kernel_cve_patches.inc, its patches, its configs - so a PR that changes
/// only such a file changes what the directory's specs build, and those
/// specs must be built from the PR, never taken as published.
fn changed_specs(t: &Path, r: &str) -> Result<Vec<String>, String> {
    let out = git(t, &["diff", "--name-only", &fork_ref(r), "--", "SPECS"])?;
    Ok(specs_of_changes(t, out.lines().map(str::trim).filter(|l| !l.is_empty())))
}

/// The specs under the package directory of each changed path (see
/// [`changed_specs`]); a directory the PRs removed has none.
pub fn specs_of_changes<'a>(t: &Path, changed: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    for c in changed {
        let mut parts = c.split('/');
        if let (Some("SPECS"), Some(pkg), Some(_)) = (parts.next(), parts.next(), parts.next()) {
            dirs.insert(format!("SPECS/{pkg}"));
        }
    }
    let mut specs = BTreeSet::new();
    for d in dirs {
        let mut stack = vec![t.join(&d)];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "spec") {
                    if let Ok(rel) = p.strip_prefix(t) {
                        specs.insert(rel.to_string_lossy().to_string());
                    }
                }
            }
        }
    }
    specs.into_iter().collect()
}

/// `name version-release` (release without the dist tag) of every binary
/// package a spec builds, by rpmspec in the builder (a reader: no network,
/// read-only).
fn spec_packages(t: &Path, spec: &str, dist: &str, arch: &str, log: &mut dyn FnMut(&str)) -> Result<Vec<(String, String)>, String> {
    // a spec's %include and %{SOURCEn} name files beside it, as the package
    // builder lays them out (`_sourcedir` = the spec's directory): the 4.0
    // kernel specs include kernel_cve_patches.inc
    let dir = t.join(spec).parent().map(|d| d.display().to_string()).ok_or_else(|| format!("{spec}: no directory"))?;
    let sourcedir = format!("_sourcedir {dir}");
    let args: Vec<std::ffi::OsString> = [
        "--define",
        &sourcedir,
        "-q",
        "--qf",
        "%{NAME} %{VERSION} %{RELEASE}\\n",
        "--define",
        &format!("dist {dist}"),
        "--define",
        "with_check 0",
        "--target",
        arch,
        spec,
    ]
    .iter()
    .map(Into::into)
    .collect();
    let out = crate::builder::tool_command("rpmspec", t, &args, log)?.output().map_err(|e| format!("rpmspec {spec}: {e}"))?;
    if !out.status.success() {
        return Err(format!("rpmspec {spec}: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    parse_spec_packages(&String::from_utf8_lossy(&out.stdout), dist)
        .ok_or_else(|| format!("rpmspec {spec}: no package lines in its output"))
}

/// rpmspec's `NAME VERSION RELEASE` lines, the dist tag cut off the release.
pub fn parse_spec_packages(text: &str, dist: &str) -> Option<Vec<(String, String)>> {
    let v: Vec<(String, String)> = text
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let (n, ver, rel) = (it.next()?, it.next()?, it.next()?);
            let rel = rel.strip_suffix(dist).unwrap_or(rel);
            Some((n.to_string(), format!("{ver}-{rel}")))
        })
        .collect();
    (!v.is_empty()).then_some(v)
}

/// Every RPM under `rpms` (relative paths), sorted.
fn stage_rpms(rpms: &Path) -> Vec<String> {
    let mut v: Vec<String> = crate::build::find_files_rec(rpms, "", ".rpm")
        .into_iter()
        .filter_map(|p| p.strip_prefix(rpms).ok().map(|q| q.to_string_lossy().to_string()))
        .collect();
    v.sort();
    v
}

/// Whether an RPM file belongs to one of `names` (its debuginfo included),
/// at any version.
pub fn rpm_of(file: &str, names: &BTreeSet<String>) -> bool {
    let base = file.rsplit('/').next().unwrap_or(file);
    match crate::buildexec::parse_rpm_name(base) {
        Some((n, _, _)) => {
            names.contains(&n)
                || n.strip_suffix("-debuginfo").is_some_and(|s| names.contains(s))
                || n.strip_suffix("-debugsource").is_some_and(|s| names.contains(s))
        }
        None => false,
    }
}

/// The host fixups' context for a request's build: its one tree as both
/// trees, the request's media architecture (`req_arch`: aarch64 for an
/// emulated row), the tree's subrelease (None on 4.0), this host's WSL.
pub fn fixups_for<'a>(t: &Path, req: &IsoRequest, log: &'a mut dyn FnMut(&str)) -> crate::buildexec::Fx<'a> {
    crate::buildexec::Fx {
        release: t.to_path_buf(),
        common: t.to_path_buf(),
        arch: req_arch(req).to_string(),
        sub: crate::specresolve::tree_subrelease(t),
        wsl: crate::buildexec::host_is_wsl(),
        building: None,
        dry: false,
        log,
    }
}

/// Every package of a spec (`name`, `version-release` without the dist tag)
/// is in the stage at exactly that version-release: the build takes them
/// from the published repositories and compiles nothing of the spec.
pub fn seeded(pkgs: &[(String, String)], stage: &[String], dist: &str) -> bool {
    let have: BTreeSet<(String, String)> = stage
        .iter()
        .filter_map(|f| crate::buildexec::parse_rpm_name(f.rsplit('/').next().unwrap_or(f)))
        .filter_map(|(n, v, r)| r.strip_suffix(dist).map(|r| (n, format!("{v}-{r}"))))
        .collect();
    !pkgs.is_empty() && pkgs.iter().all(|p| have.contains(p))
}

/// The files of `present` a run must remove: everything the manifest does
/// not list (a local build of an earlier run), and every RPM of a changed
/// spec. Without a manifest nothing in the stage is known to be published.
pub fn to_remove(present: &[String], manifest: Option<&BTreeSet<String>>, changed: &BTreeSet<String>) -> Vec<String> {
    present
        .iter()
        .filter(|f| manifest.map(|m| !m.contains(*f)).unwrap_or(true) || rpm_of(f, changed))
        .cloned()
        .collect()
}

fn remove_all(rpms: &Path, files: &[String]) -> Result<(), String> {
    for f in files {
        let p = rpms.join(f);
        fs::remove_file(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    Ok(())
}

fn read_manifest(rpms: &Path) -> Option<BTreeSet<String>> {
    fs::read_to_string(rpms.join(MANIFEST)).ok().map(|t| t.lines().map(str::to_string).filter(|l| !l.is_empty()).collect())
}

/// The newest ISO under the stage written after `since`, not `photon.iso`.
fn produced_iso(stage: &Path, since: std::time::SystemTime) -> Option<PathBuf> {
    crate::build::find_files_rec(stage, "", ".iso")
        .into_iter()
        .filter(|p| p.file_name().is_some_and(|n| n != "photon.iso"))
        .filter(|p| fs::metadata(p).and_then(|m| m.modified()).map(|m| m >= since).unwrap_or(false))
        .max_by_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
}

/// `photon-minimal-4.0-<commit>.iso` -> `photon-minimal-4.0-<commit>.<arch>.iso`;
/// None when the name already carries an architecture.
pub fn with_arch(iso: &Path, arch: &str) -> Option<PathBuf> {
    let name = iso.file_name()?.to_str()?;
    let stem = name.strip_suffix(".iso")?;
    if stem.ends_with(".x86_64") || stem.ends_with(".aarch64") {
        return None;
    }
    Some(iso.with_file_name(format!("{stem}.{arch}.iso")))
}

/// The installer the tree's own spec builds, `photon-os-installer-<v>-<r>`.
fn expected_installer(t: &Path, dist: &str, arch: &str, log: &mut dyn FnMut(&str)) -> Result<String, String> {
    let spec = "SPECS/photon-os-installer/photon-os-installer.spec";
    let pk = spec_packages(t, spec, dist, arch, log)?;
    pk.iter()
        .find(|(n, _)| n == "photon-os-installer")
        .map(|(n, vr)| format!("{n}-{vr}"))
        .ok_or_else(|| format!("{spec} builds no photon-os-installer package"))
}

/// A request's installer (`poi`) against the one the tree builds
/// (`photon-os-installer-<v>-<r>`): a release tree composes its media with
/// its own installer only, so a request for another one cannot be served.
pub fn poi_mismatch(poi: &str, installer: &str) -> Option<String> {
    let v = installer.strip_prefix("photon-os-installer-").and_then(|s| s.split('-').next()).unwrap_or("");
    if poi == v {
        None
    } else {
        Some(format!("poi={poi} asked for, but the tree's photon-os-installer spec builds {v} ({installer}); its media can carry only that one"))
    }
}

/// The media carry each changed spec's packages at the spec's own
/// version-release, wherever the image carries them at all.
pub fn media_mismatches(on_iso: &[crate::isocontent::IsoRpm], want: &[(String, String)]) -> (Vec<String>, Vec<String>) {
    let (mut bad, mut absent) = (Vec::new(), Vec::new());
    for (n, vr) in want {
        let hits: Vec<_> = on_iso.iter().filter(|x| &x.name == n).collect();
        if hits.is_empty() {
            absent.push(n.clone());
        }
        for h in hits {
            let got = format!("{}-{}", h.version, h.release);
            if &got != vr {
                bad.push(format!("{n}: media {got}, the PR's spec {vr}"));
            }
        }
    }
    (bad, absent)
}

/// The installer line the runner's media gate reads: what this build
/// expected, recorded beside the ISO.
pub fn recorded_installer(dir: &Path) -> Option<String> {
    fs::read_to_string(dir.join(INPUTS_FILE))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("# installer ").map(|s| s.trim().to_string()))
}

/// The image tags build.py imports the release's rootfs as: sharukhan's own,
/// per release and architecture.
pub fn isolated_image_tags(r: &str, arch: &str) -> [(&'static str, String); 2] {
    [
        ("photon-docker-image", format!("sharukhan/photon-rootfs:{r}-{arch}")),
        ("ph-builder-tag", format!("sharukhan/photon-rootfs-builder:{r}-{arch}")),
    ]
}

/// The media gate of another release's ISO: the installer on the media is
/// the one its build expected from the tree's spec, as recorded.
pub fn gate(iso: &Path) -> Result<crate::media::Gate, String> {
    let dir = iso.parent().ok_or("an ISO path without a directory")?;
    let expected = recorded_installer(dir)
        .ok_or_else(|| format!("{}: no recorded installer; the ISO was not built by this path", dir.join(INPUTS_FILE).display()))?;
    let actual = crate::media::installer_on_media(iso)?;
    Ok(crate::media::Gate { ok: actual.starts_with(&expected), expected, actual })
}

/// Run build.py of the tree in the builder under [`DRIVER`], its output
/// appended to `log_file`.
struct Caches {
    driver: PathBuf,
    rpms: PathBuf,
    sources: PathBuf,
}

fn build_py(fl: &crate::builder::Flavour, t: &Path, caches: &Caches, cfg_file: &str, target: &str, extra: &[&str], log_file: &Path, log: &mut dyn FnMut(&str)) -> Result<i32, String> {
    let (d, rp, sp, tt) = (
        caches.driver.to_string_lossy().to_string(),
        caches.rpms.to_string_lossy().to_string(),
        caches.sources.to_string_lossy().to_string(),
        t.to_string_lossy().to_string(),
    );
    let mut args = vec![d.as_str(), tt.as_str(), rp.as_str(), sp.as_str(), "-c", cfg_file, "-t", target];
    args.extend_from_slice(extra);
    let mut cmd = crate::builder::build_command_for(fl, t, "python3", &args, log)?;
    let st = crate::tslog::run_to_log(&mut cmd, log_file).map_err(|e| format!("running build.py -t {target}: {e}"))?;
    Ok(st.code().unwrap_or(-1))
}

const ATTEMPTS: u32 = 3;

pub fn resolve(cfg: &Config, req: &IsoRequest, force: bool, allow_build: bool, log: &mut dyn FnMut(&str)) -> Result<PathBuf, String> {
    let r = other_release(cfg, req).ok_or("not another release's request")?.to_string();
    let r = r.as_str();
    check_request(cfg, req, r)?;
    let br = branches(cfg, r)?;
    let arch = req_arch(req);
    let fl = crate::builder::flavour(arch)?;
    let t = ensure_tree(cfg, r, arch, &br, true, log)?;
    // the decision after the fetch: the record must name what is built
    let iso_link = match plan(cfg, req, force, allow_build)? {
        Plan::Cached(iso) => {
            log(&format!("cache hit: {} -> {}", req.key(), iso.display()));
            return Ok(iso);
        }
        Plan::Build(iso) => iso,
    };
    crate::disk::build_floor(&cfg.work, &format!("the {r} build of {}", req.key()))?;
    let mut rec = inputs(cfg, req, r, &t, &br)?;
    let dest = req.dir(cfg);
    log(&format!("release {r} {arch}: tree {} on fork/{r} with {} PR branch(es){}", t.display(), br.len(), if fl.platform.is_some() { " (emulated)" } else { "" }));
    let head = assemble(&t, r, &br, log)?;
    let bc = check_tree(&t, r)?;
    let dist = bc["photon-build-param"]["photon-dist-tag"].as_str().ok_or("build-config.json has no photon-dist-tag")?.to_string();

    // what the PRs change, by package name, with the version-release each must have
    let specs = changed_specs(&t, r)?;
    let mut want: Vec<(String, String)> = Vec::new();
    for s in &specs {
        want.extend(spec_packages(&t, s, &dist, arch, log)?);
    }
    let changed: BTreeSet<String> = want.iter().map(|(n, _)| n.clone()).collect();
    log(&format!("  {} changed spec(s), {} package(s) to build from the PRs", specs.len(), changed.len()));
    let installer = expected_installer(&t, &dist, arch, log)?;
    if let Some(why) = poi_mismatch(&req.poi, &installer) {
        return Err(format!("release {r}: {why}"));
    }


    let stage = t.join("stage");
    let rpms = stage.join("RPMS");
    fs::create_dir_all(&rpms).map_err(|e| format!("{}: {e}", rpms.display()))?;
    let manifest = read_manifest(&rpms);
    let gone = to_remove(&stage_rpms(&rpms), manifest.as_ref(), &changed);
    remove_all(&rpms, &gone)?;
    log(&format!(
        "  stage: removed {} RPM(s) that are not published or belong to a changed spec{}",
        gone.len(),
        if manifest.is_none() { " (no manifest yet: nothing in the stage was known to be published)" } else { "" }
    ));

    // the configuration build.py runs with: the tree's own, at this host's thread count
    let mut bcfg = bc.clone();
    bcfg["photon-build-param"]["threads"] = serde_json::json!(crate::buildexec::build_threads());
    // build.py imports the release's rootfs under these two tags and removes
    // whatever image holds them first when its origin differs
    // (tools/scripts/ph4-docker-img-import.sh): tags of sharukhan's own, per
    // architecture, so no image of anyone else's is ever removed
    for (k, v) in isolated_image_tags(r, arch) {
        bcfg["photon-build-param"][k] = serde_json::json!(v);
    }
    let cfg_file = "build-config.sharukhan.json";
    fs::write(t.join(cfg_file), serde_json::to_string_pretty(&bcfg).map_err(|e| e.to_string())? + "\n")
        .map_err(|e| format!("{cfg_file}: {e}"))?;

    let caches = Caches {
        driver: root(cfg, r, arch).join("sharukhan-build-driver.py"),
        rpms: rpm_cache(cfg, r, arch),
        sources: source_cache(cfg),
    };
    for d in [&caches.rpms, &caches.sources] {
        fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    fs::write(&caches.driver, DRIVER).map_err(|e| format!("{}: {e}", caches.driver.display()))?;
    fs::create_dir_all(&cfg.build_log_dir).map_err(|e| format!("{}: {e}", cfg.build_log_dir.display()))?;
    let build_log = cfg.build_log_dir.join(format!("{}-{}.log", req.key(), crate::job::stamp()));
    log(&format!("  build.py output -> {}", build_log.display()));
    for url in repos(r, arch)? {
        log(&format!("  seeding the stage from {url}"));
        let rc = build_py(&fl, &t, &caches, cfg_file, "pull-stage-rpms", &[&url], &build_log, log)?;
        if rc != 0 {
            return Err(format!("build.py -t pull-stage-rpms {url} exited {rc} (see {})", build_log.display()));
        }
    }
    let seeded_changed: Vec<String> = stage_rpms(&rpms).into_iter().filter(|f| rpm_of(f, &changed)).collect();
    if !seeded_changed.is_empty() {
        log(&format!("  a repository publishes {} RPM(s) of a changed spec; removed, the PRs' own are built", seeded_changed.len()));
        remove_all(&rpms, &seeded_changed)?;
    }
    let published = stage_rpms(&rpms);
    fs::write(rpms.join(MANIFEST), published.join("\n") + "\n").map_err(|e| format!("{MANIFEST}: {e}"))?;
    log(&format!("  stage: {} published RPM(s)", published.len()));

    // the host fixups the 5.0 cascade applies (buildmode::HOST_FIXUPS), on
    // this tree, for the media's architecture: an emulated aarch64 build runs
    // on this host's kernel (qemu-user answers uname(2) from it), so OpenJDK's
    // configure detects WSL there as natively and needs
    // --build=aarch64-unknown-linux-gnu. 4.0 has no
    // subrelease. After the seeding: a spec a fixup cannot fix stops the
    // build only when the build compiles it - a PR changes it, or a package
    // of it is not in the stage - not when its packages are published. And
    // after changed_specs (a diff of the working tree against the base), so
    // a fixed spec is never taken for a PR's change; `assemble` resets the
    // tree for the next build.
    let mut fx = fixups_for(&t, req, &mut *log);
    let mut building = BTreeSet::new();
    for p in crate::buildexec::openjdk_specs_without_anchor(&fx) {
        let rel = p.strip_prefix(&t).map(|r| r.to_string_lossy().to_string()).unwrap_or_default();
        if specs.contains(&rel) || !seeded(&spec_packages(&t, &rel, &dist, arch, fx.log)?, &published, &dist) {
            building.insert(p);
        }
    }
    fx.building = Some(building);
    crate::buildexec::host_fixups(&mut fx)?;

    let target = req.img()?;
    let mut produced = None;
    for attempt in 1..=ATTEMPTS {
        let t0 = std::time::SystemTime::now();
        log(&format!("  attempt {attempt}/{ATTEMPTS}: build.py -t {target}"));
        let rc = build_py(&fl, &t, &caches, cfg_file, target, &[], &build_log, log)?;
        let secs = t0.elapsed().map(|d| d.as_secs()).unwrap_or(0);
        log(&format!("  attempt {attempt}: build.py exited {rc} after {}m{:02}s", secs / 60, secs % 60));
        if rc == 0 {
            produced = produced_iso(&stage, t0);
            if produced.is_none() {
                return Err(format!("build.py -t {target} succeeded but wrote no ISO under {}", stage.display()));
            }
            break;
        }
    }
    let iso = produced.ok_or_else(|| format!("build.py -t {target} failed {ATTEMPTS} times (see {})", build_log.display()))?;
    // 4.0's build.py leaves the architecture out of the name
    // (photon-minimal-4.0-<commit>.iso); every other ISO here carries it
    let iso = match with_arch(&iso, arch) {
        Some(named) => {
            fs::rename(&iso, &named).map_err(|e| format!("{} -> {}: {e}", iso.display(), named.display()))?;
            named
        }
        None => iso,
    };
    log(&format!("  built {}", iso.display()));

    // the media must carry the PRs' packages and the tree's installer
    let on_iso = crate::isocontent::iso_rpms(&iso)?;
    let (bad, absent) = media_mismatches(&on_iso, &want);
    if !bad.is_empty() {
        return Err(format!("the ISO does not carry the PRs' packages: {}", bad.join("; ")));
    }
    if !absent.is_empty() {
        log(&format!("  not on this image (by its package list): {}", absent.join(", ")));
    }
    let shipped = crate::media::installer_on_media(&iso)?;
    if !shipped.starts_with(&installer) {
        return Err(format!("the ISO carries {shipped}, the tree's spec builds {installer}"));
    }
    log(&format!("  media: {} PR package(s) at the PRs' version-release, installer {shipped}", want.len() - absent.len()));

    // deliver like every other ISO (cache directory, photon.iso, sha256, the store)
    let spec = crate::buildmode::BuildSpec::from_args(
        &root(cfg, r, arch).to_string_lossy(),
        "",
        r,
        &dest.to_string_lossy(),
        target,
        "prebuilt",
        None,
    )?;
    let delivered = crate::buildexec::deliver_existing(&spec, Some(&iso), log)?;
    let _ = fs::remove_file(&iso);
    rec.push_str(&format!("# applied-tree {head}\n# installer {installer}\n"));
    fs::write(dest.join(INPUTS_FILE), &rec).map_err(|e| format!("{}: {e}", dest.join(INPUTS_FILE).display()))?;
    log(&format!("  delivered {}", delivered.display()));
    Ok(iso_link)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn only_self_contained_releases_have_a_path() {
        assert!(unsupported("4.0").is_none());
        let e = unsupported("6.0").unwrap();
        assert!(e.contains("6.0") && e.contains("4.0"), "{e}");
    }

    /// The driver against a stand-in build.py: a stage file comes from the
    /// cache (no second download), a missing one is fetched into the cache
    /// and linked, and a path outside the stage goes to the downloader as is.
    #[test]
    fn the_driver_routes_stage_downloads_through_the_shared_caches() {
        if Command::new("python3").arg("-c").arg("pass").status().map(|s| !s.success()).unwrap_or(true) {
            eprintln!("no python3 on this host; skipped");
            return;
        }
        let d = std::env::temp_dir().join(format!("relbuild-driver-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let (tree, rc, sc) = (d.join("tree"), d.join("rpmcache"), d.join("srccache"));
        fs::create_dir_all(tree.join("stage/RPMS/x86_64")).unwrap();
        fs::create_dir_all(rc.join("x86_64")).unwrap();
        fs::create_dir_all(&sc).unwrap();
        fs::write(rc.join("x86_64/cached-1-1.ph4.x86_64.rpm"), "from-cache").unwrap();
        // a cached file whose bytes are not the index's: evicted, fetched again
        fs::write(rc.join("x86_64/stale-1-1.ph4.x86_64.rpm"), "corrupt").unwrap();
        // the repository: its index lists cached-1-1, new-1-1 and stale-1-1
        // (with the sha256 of the published bytes) and not absent-1-1
        let served = d.join("served/RPMS");
        fs::create_dir_all(served.join("repodata")).unwrap();
        fs::create_dir_all(served.join("x86_64")).unwrap();
        fs::write(served.join("x86_64/new-1-1.ph4.x86_64.rpm"), "new-rpm").unwrap();
        fs::write(served.join("x86_64/stale-1-1.ph4.x86_64.rpm"), "stale-rpm").unwrap();
        let sha256_of = |s: &str| {
            let o = Command::new("sh").arg("-c").arg(format!("printf '%s' '{s}' | sha256sum")).output().unwrap();
            String::from_utf8(o.stdout).unwrap().split_whitespace().next().unwrap().to_string()
        };
        fs::write(
            served.join("repodata/repomd.xml"),
            r#"<repomd xmlns="http://linux.duke.edu/metadata/repo"><data type="primary"><location href="repodata/p-primary.xml.gz"/></data></repomd>"#,
        )
        .unwrap();
        let pkg = |file: &str, bytes: &str| {
            format!(r#"<package><checksum type="sha256" pkgid="YES">{}</checksum><location href="x86_64/{file}"/></package>"#, sha256_of(bytes))
        };
        let primary = format!(
            r#"<metadata xmlns="http://linux.duke.edu/metadata/common">{}{}{}</metadata>"#,
            pkg("cached-1-1.ph4.x86_64.rpm", "from-cache"),
            pkg("new-1-1.ph4.x86_64.rpm", "new-rpm"),
            pkg("stale-1-1.ph4.x86_64.rpm", "stale-rpm")
        );
        let gz = Command::new("sh").arg("-c").arg(format!("printf '%s' '{primary}' | gzip -c > {}", served.join("repodata/p-primary.xml.gz").display())).status().unwrap();
        assert!(gz.success());
        // the stand-in: downloads write the URL into the file and are counted
        fs::write(
            tree.join("build.py"),
            r#"
import hashlib, os, shutil, sys, types
calls = []
served = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "served")
def downloadFile(url, dst):
    calls.append(url)
    p = os.path.join(served, url[len("https://repo/"):])
    if url.startswith("https://repo/") and os.path.isfile(p):
        shutil.copy(p, dst)
    else:
        open(dst, "w").write(url)
    return dst
def isFileHashOkay(path, checksum):
    return hashlib.sha512(open(path, "rb").read()).hexdigest() == checksum["sha512"]
def get(package, source, checksum, sourcesPath, URLs, logger):
    # as PullSources.get: a stage copy that passes is used, else downloaded
    d = os.path.join(sourcesPath, source)
    if os.path.isfile(d) and isFileHashOkay(d, checksum):
        return
    os.makedirs(sourcesPath, exist_ok=True)
    downloader.downloadFile(URLs[0] + "/" + source, d)
    if not isFileHashOkay(d, checksum):
        raise Exception("Invalid checksum for " + source)
def sha(url):
    return hashlib.sha512(url.encode()).hexdigest()
downloader = types.SimpleNamespace(downloadFile=downloadFile, get=get, isFileHashOkay=isFileHashOkay)
def main():
    s = os.path.join(os.getcwd(), "stage")
    src = os.path.join(s, "SOURCES")
    for f in ["a-1.tar.gz", "bad-1.tar.gz", "good-1.tar.gz"]:
        downloader.get("p", f, {"sha512": sha("https://src/" + f)}, src, ["https://src"], None)
    for f in ["RPMS/x86_64/cached-1-1.ph4.x86_64.rpm", "RPMS/x86_64/new-1-1.ph4.x86_64.rpm", "RPMS/x86_64/stale-1-1.ph4.x86_64.rpm", "RPMS/x86_64/absent-1-1.ph4.x86_64.rpm"]:
        try:
            downloader.downloadFile("https://repo/" + f, os.path.join(s, f))
        except Exception as e:
            calls.append("refused " + f)
    downloader.downloadFile("https://elsewhere/x", os.path.join(os.getcwd(), "other"))
    open(os.path.join(os.getcwd(), "calls"), "w").write("\n".join(calls) + "\n" + " ".join(sys.argv))
    sys.exit(0)
"#,
        )
        .unwrap();
        // sources: one cached under its checksum with the right bytes, one
        // under its checksum with wrong bytes, one under the other bytes'
        // checksum of the same name (another release's)
        let sha = |s: &str| {
            let o = Command::new("sh").arg("-c").arg(format!("printf '%s' '{s}' | sha512sum")).output().unwrap();
            String::from_utf8(o.stdout).unwrap().split_whitespace().next().unwrap().to_string()
        };
        let put = |h: &str, f: &str, body: &str| {
            fs::create_dir_all(sc.join("sha512").join(h)).unwrap();
            fs::write(sc.join("sha512").join(h).join(f), body).unwrap();
        };
        put(&sha("https://src/good-1.tar.gz"), "good-1.tar.gz", "https://src/good-1.tar.gz");
        put(&sha("https://src/bad-1.tar.gz"), "bad-1.tar.gz", "corrupt");
        put(&sha("other-release-bytes"), "a-1.tar.gz", "other-release-bytes");
        let drv = d.join("driver.py");
        fs::write(&drv, DRIVER).unwrap();
        let st = Command::new("python3").arg(&drv).arg(&tree).arg(&rc).arg(&sc).args(["-c", "cfg.json", "-t", "minimal-iso"]).status().unwrap();
        assert!(st.success());
        let calls = fs::read_to_string(tree.join("calls")).unwrap();
        assert!(!calls.contains("cached-1-1"), "a cached file is not downloaded again: {calls}");
        assert!(calls.contains("new-1-1") && calls.contains("https://src/a-1.tar.gz") && calls.contains("elsewhere/x"), "{calls}");
        assert!(!calls.contains("https://src/good-1"), "a cached source that passes its checksum is not fetched: {calls}");
        assert!(calls.contains("https://src/bad-1"), "a cached source that fails its checksum is evicted and fetched: {calls}");
        assert_eq!(fs::read_to_string(sc.join("sha512").join(sha("https://src/bad-1.tar.gz")).join("bad-1.tar.gz")).unwrap(), "https://src/bad-1.tar.gz");
        assert_eq!(fs::read_to_string(sc.join("sha512").join(sha("other-release-bytes")).join("a-1.tar.gz")).unwrap(), "other-release-bytes", "another checksum's file of the same name is left alone");
        assert_eq!(fs::read_to_string(sc.join("sha512").join(sha("https://src/a-1.tar.gz")).join("a-1.tar.gz")).unwrap(), "https://src/a-1.tar.gz");
        assert_eq!(fs::read_to_string(tree.join("stage/SOURCES/good-1.tar.gz")).unwrap(), "https://src/good-1.tar.gz");
        assert!(calls.contains("https://repo/RPMS/repodata/repomd.xml"), "the index is read: {calls}");
        assert!(!calls.contains("https://repo/RPMS/x86_64/absent") && calls.contains("refused RPMS/x86_64/absent-1-1"), "an RPM the index lacks is refused without a request: {calls}");
        assert_eq!(fs::read_to_string(rc.join("x86_64/new-1-1.ph4.x86_64.rpm")).unwrap(), "new-rpm");
        assert!(!rc.join(".index/repomd.xml").exists());
        assert!(calls.ends_with("build.py -c cfg.json -t minimal-iso"), "{calls}");
        assert_eq!(fs::read_to_string(tree.join("stage/RPMS/x86_64/cached-1-1.ph4.x86_64.rpm")).unwrap(), "from-cache");
        assert!(rc.join("x86_64/new-1-1.ph4.x86_64.rpm").is_file(), "fetched into the cache");
        assert!(!sc.join("a-1.tar.gz").exists(), "sources are never cached by name alone");
        assert!(tree.join("stage/SOURCES/a-1.tar.gz").is_file());
        assert!(!rc.join("other").exists() && tree.join("other").is_file());
        // the stale cache entry: evicted, fetched from the repository
        assert!(calls.contains("https://repo/RPMS/x86_64/stale-1-1"), "{calls}");
        assert_eq!(fs::read_to_string(rc.join("x86_64/stale-1-1.ph4.x86_64.rpm")).unwrap(), "stale-rpm");
        assert_eq!(fs::read_to_string(tree.join("stage/RPMS/x86_64/stale-1-1.ph4.x86_64.rpm")).unwrap(), "stale-rpm");
        // every cached RPM carries its marker, bound to the index's sha256
        for (f, b) in [("cached", "from-cache"), ("new", "new-rpm"), ("stale", "stale-rpm")] {
            let m = fs::read_to_string(rc.join(format!("x86_64/{f}-1-1.ph4.x86_64.rpm.sha256"))).unwrap();
            assert!(m.starts_with(&format!("{} ", sha256_of(b))), "{f}: {m}");
        }
        assert!(fs::read_dir(rc.join("x86_64")).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().ends_with(".part")));
        let run = || Command::new("python3").arg(&drv).arg(&tree).arg(&rc).arg(&sc).args(["-c", "cfg.json", "-t", "minimal-iso"]).output().unwrap();
        // again, nothing changed: no RPM is downloaded
        for f in ["cached", "new", "stale"] {
            fs::remove_file(tree.join(format!("stage/RPMS/x86_64/{f}-1-1.ph4.x86_64.rpm"))).unwrap();
        }
        assert!(run().status.success());
        let calls = fs::read_to_string(tree.join("calls")).unwrap();
        assert!(!calls.contains("x86_64/cached-1-1") && !calls.contains("x86_64/new-1-1") && !calls.contains("x86_64/stale-1-1"), "{calls}");
        assert_eq!(fs::read_to_string(tree.join("stage/RPMS/x86_64/new-1-1.ph4.x86_64.rpm")).unwrap(), "new-rpm");
        // a cached file changed behind the marker (same size): hashed, evicted;
        // the repository does not serve it, so the fetch fails its sha256
        fs::write(rc.join("x86_64/cached-1-1.ph4.x86_64.rpm"), "from-cachX").unwrap();
        let o = run();
        assert!(!o.status.success());
        let err = String::from_utf8_lossy(&o.stderr).to_string() + &String::from_utf8_lossy(&o.stdout);
        assert!(err.contains("evicted cached-1-1") && err.contains("the index says"), "{err}");
        assert!(!rc.join("x86_64/cached-1-1.ph4.x86_64.rpm").exists() && !rc.join("x86_64/cached-1-1.ph4.x86_64.rpm.part").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn build_py_imports_its_rootfs_under_tags_of_sharukhans_own() {
        let t = isolated_image_tags("4.0", "aarch64");
        assert_eq!(t[0].0, "photon-docker-image");
        assert!(t.iter().all(|(_, v)| v.starts_with("sharukhan/") && v.ends_with("4.0-aarch64")));
        assert_ne!(t[0].1, isolated_image_tags("4.0", "x86_64")[0].1);
    }

    #[test]
    fn a_4_0_iso_gets_the_architecture_into_its_name() {
        assert_eq!(with_arch(Path::new("/s/photon-minimal-4.0-cc903f4d6.iso"), "aarch64").unwrap(), PathBuf::from("/s/photon-minimal-4.0-cc903f4d6.aarch64.iso"));
        assert_eq!(with_arch(Path::new("/s/photon-5.0-abc.x86_64.iso"), "x86_64"), None);
        let n = crate::isocontent::parse_name(&format!("x__{}", with_arch(Path::new("photon-4.0-cc903f4d6.iso"), "x86_64").unwrap().display()));
        assert_eq!((n.release.as_str(), n.commit.as_str(), n.arch.as_str()), ("4.0", "cc903f4d6", "x86_64"));
    }

    #[test]
    fn a_variant_whose_kickstart_key_the_installer_lacks_is_named() {
        let e = variant_unsupported("4.0", "fips").unwrap();
        assert!(e.contains("security") && e.contains("2.7"), "{e}");
        assert!(variant_unsupported("4.0", "none").is_none());
        assert!(variant_unsupported("5.0", "fips").is_none());
    }

    /// A spec is taken from the repositories only when the stage holds every
    /// package of it at the spec's own version-release (dist tag included).
    #[test]
    fn a_spec_counts_as_seeded_only_with_every_package_at_its_version_release() {
        let pk = vec![("openjdk21".to_string(), "21.0.13.1-1".to_string()), ("openjdk21-doc".to_string(), "21.0.13.1-1".to_string())];
        let stage = vec![
            "x86_64/openjdk21-21.0.13.1-1.ph4.x86_64.rpm".to_string(),
            "x86_64/openjdk21-doc-21.0.13.1-1.ph4.x86_64.rpm".to_string(),
        ];
        assert!(seeded(&pk, &stage, ".ph4"));
        assert!(!seeded(&pk, &stage[..1], ".ph4"), "a package missing: compiled");
        let older = vec!["x86_64/openjdk21-21.0.12-1.ph4.x86_64.rpm".to_string(), stage[1].clone()];
        assert!(!seeded(&pk, &older, ".ph4"), "another version: compiled");
        assert!(!seeded(&pk, &stage, ".ph5"), "another dist");
        assert!(!seeded(&[], &stage, ".ph4"), "a spec without packages is not known to be published");
    }

    /// The fixups of an emulated row's build write the media's triplet, a
    /// native row's the host's: the request's architecture reaches them.
    #[test]
    fn an_emulated_rows_fixups_name_the_media_arch() {
        let d = std::env::temp_dir().join(format!("relbuild-fx-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("SPECS/openjdk")).unwrap();
        let spec = d.join("SPECS/openjdk/openjdk21.spec");
        for (canister, arch) in [("fips0-aarch64", "aarch64"), ("prebuilt", std::env::consts::ARCH)] {
            fs::write(&spec, "sh ./configure \\\n    --disable-warnings-as-errors\n").unwrap();
            let mut log = |_: &str| {};
            let mut fx = fixups_for(&d, &req(canister), &mut log);
            assert_eq!(fx.arch, arch);
            assert_eq!(fx.spec_trees_for_test(), vec![d.clone()]);
            assert_eq!(fx.sub, None, "4.0 has no subrelease");
            fx.wsl = true;
            fx.building = Some(Default::default());
            crate::buildexec::host_fixups(&mut fx).unwrap();
            let text = fs::read_to_string(&spec).unwrap();
            assert!(text.contains(&format!("--build={arch}-unknown-linux-gnu\n")), "{canister}: {text}");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_changed_specs_rpms_are_matched_by_name_at_any_version_debuginfo_included() {
        let c = names(&["linux", "linux-devel"]);
        assert!(rpm_of("x86_64/linux-5.10.240-2.ph4.x86_64.rpm", &c));
        assert!(rpm_of("x86_64/linux-5.10.1-1.ph4.x86_64.rpm", &c), "any version");
        assert!(rpm_of("x86_64/linux-debuginfo-5.10.240-2.ph4.x86_64.rpm", &c));
        assert!(rpm_of("x86_64/linux-devel-5.10.240-2.ph4.x86_64.rpm", &c));
        assert!(!rpm_of("x86_64/linux-esx-5.10.240-2.ph4.x86_64.rpm", &c), "another spec's package");
        assert!(!rpm_of("noarch/linux-firmware-20240101-1.ph4.noarch.rpm", &c));
        assert!(!rpm_of("not-an-rpm", &c));
    }

    /// The stage keeps only what the last seeding published, minus anything
    /// of a changed spec; without a manifest nothing is known to be published.
    #[test]
    fn the_stage_keeps_only_published_rpms_that_no_pr_changes() {
        let present = vec![
            "x86_64/bash-5.1-1.ph4.x86_64.rpm".to_string(),
            "x86_64/linux-5.10.240-1.ph4.x86_64.rpm".to_string(),
            "x86_64/linux-5.10.240-2.ph4.x86_64.rpm".to_string(),
            "x86_64/zlib-1.3-1.ph4.x86_64.rpm".to_string(),
        ];
        let manifest = names(&["x86_64/bash-5.1-1.ph4.x86_64.rpm", "x86_64/linux-5.10.240-1.ph4.x86_64.rpm"]);
        let gone = to_remove(&present, Some(&manifest), &names(&["linux"]));
        assert_eq!(
            gone,
            vec![
                "x86_64/linux-5.10.240-1.ph4.x86_64.rpm".to_string(),
                "x86_64/linux-5.10.240-2.ph4.x86_64.rpm".to_string(),
                "x86_64/zlib-1.3-1.ph4.x86_64.rpm".to_string(),
            ],
            "published but changed, a local build, and an unlisted file go; published bash stays"
        );
        assert_eq!(to_remove(&present, None, &BTreeSet::new()).len(), present.len());
        assert!(to_remove(&present, Some(&names(&present.iter().map(String::as_str).collect::<Vec<_>>())), &BTreeSet::new()).is_empty());
    }

    #[test]
    fn rpmspec_lines_lose_the_dist_tag() {
        let v = parse_spec_packages("linux 5.10.240 2.ph4\nlinux-devel 5.10.240 2.ph4\n", ".ph4").unwrap();
        assert_eq!(v, vec![("linux".into(), "5.10.240-2".into()), ("linux-devel".into(), "5.10.240-2".into())]);
        assert!(parse_spec_packages("", ".ph4").is_none());
    }

    #[test]
    fn the_media_must_carry_each_pr_package_at_its_specs_version_release() {
        let rpm = |n: &str, v: &str, r: &str| crate::isocontent::IsoRpm {
            arch: "x86_64".into(),
            file: format!("{n}-{v}-{r}.ph4.x86_64.rpm"),
            name: n.into(),
            version: v.into(),
            release: r.into(),
        };
        let iso = vec![rpm("linux", "5.10.240", "2"), rpm("bash", "5.1", "1")];
        let want = vec![("linux".to_string(), "5.10.240-2".to_string()), ("linux-devel".to_string(), "5.10.240-2".to_string())];
        let (bad, absent) = media_mismatches(&iso, &want);
        assert!(bad.is_empty());
        assert_eq!(absent, vec!["linux-devel".to_string()]);
        let stale = vec![rpm("linux", "5.10.240", "1")];
        let (bad, _) = media_mismatches(&stale, &want[..1]);
        assert_eq!(bad.len(), 1);
        assert!(bad[0].contains("media 5.10.240-1") && bad[0].contains("5.10.240-2"), "{}", bad[0]);
    }

    #[test]
    fn published_repositories_are_https_with_their_placeholders_filled() {
        let v = repos("4.0", "x86_64").unwrap();
        assert_eq!(v.len(), 2);
        assert!(v.iter().all(|u| u.starts_with("https://") && u.contains("4.0") && u.contains("x86_64") && !u.contains('{')));
        assert!(v[0].ends_with("photon_release_4.0_x86_64") && v[1].ends_with("photon_updates_4.0_x86_64"));
    }

    /// The build roots are per release, and a baseline's apart.
    #[test]
    fn each_release_has_its_own_root_and_a_baseline_another() {
        let mut cfg = Config::load();
        let h = std::env::consts::ARCH;
        let gate = root(&cfg, "4.0", h);
        assert!(gate.ends_with("rel4.0-root"), "{}", gate.display());
        assert_ne!(gate, cfg.build_root);
        assert!(tree(&cfg, "4.0", h).ends_with("rel4.0-root/4.0"));
        if h == "x86_64" {
            assert!(root(&cfg, "4.0", "aarch64").ends_with("rel4.0-root-aarch64"));
        }
        cfg.baseline = Some(PathBuf::from("/x"));
        assert!(root(&cfg, "4.0", h).ends_with("baseline-rel4.0-root"));
    }

    fn req(canister: &str) -> IsoRequest {
        IsoRequest {
            iso_type: "minimal".into(),
            poi: "2.7".into(),
            canister: canister.into(),
            kernel: None,
            systemd: None,
            compose_only: false,
            hyperv: Vec::new(),
            subrelease: None,
            release: Some("4.0".into()),
        }
    }

    #[test]
    fn an_aarch64_request_is_named_by_its_canister_and_takes_fips0() {
        assert_eq!(req_arch(&req("fips0-aarch64")), "aarch64");
        assert_eq!(req_arch(&req("prebuilt")), std::env::consts::ARCH);
        assert!(canister_ok("prebuilt", std::env::consts::ARCH));
        if std::env::consts::ARCH == "x86_64" {
            assert!(canister_ok("fips0-aarch64", "aarch64"));
            assert!(!canister_ok("prebuilt", "aarch64"), "no prebuilt FIPS canister for aarch64");
            assert!(!canister_ok("fips0-aarch64", "x86_64"));
        }
    }

    #[test]
    fn only_a_prebuilt_request_without_5_0_axes_is_served() {
        let cfg = Config::load();
        assert!(check_request(&cfg, &req("prebuilt"), "4.0").is_ok());
        assert!(check_request(&cfg, &req("equivalent"), "4.0").unwrap_err().contains("canister=equivalent"));
        let pinned = IsoRequest { subrelease: Some(91), ..req("prebuilt") };
        assert!(check_request(&cfg, &pinned, "4.0").unwrap_err().contains("5.0 axes"));
        assert!(check_request(&cfg, &req("prebuilt"), "6.0").unwrap_err().contains("no build path"));
        assert!(check_request(&cfg, &req("prebuilt+x"), "4.0").unwrap_err().contains("has no path here"));
    }

    /// The shipped 4.0 aarch64 rows: offered exactly when the 4.0 path
    /// takes their request (a qemu-aarch64 handler is registered), and that
    /// request is built apart - its own root, aarch64 repositories, cache and
    /// image tags. Without a handler the row is skipped with its reason, and
    /// the path refuses it too.
    #[test]
    fn the_4_0_aarch64_rows_are_offered_only_when_the_path_takes_them() {
        if std::env::consts::ARCH != "x86_64" {
            return;
        }
        let m = crate::matrix::parse(include_str!("../config/permutations.tsv"), "builtin").unwrap();
        let cfg = Config::load();
        let emu = crate::matrix::Permutation::arm64_builder_available();
        for id in ["a08", "a09"] {
            let p = m.iter().find(|p| p.id == id).unwrap();
            let rq = crate::build::IsoRequest::for_row(p, &cfg);
            assert_eq!(req_arch(&rq), "aarch64", "{id}");
            assert_eq!(p.unrunnable_reason_with(emu).is_none(), emu, "{id}: {:?}", p.unrunnable_reason_with(emu));
            assert_eq!(check_request(&cfg, &rq, "4.0").is_ok(), emu, "{id}: the row is offered exactly when the path takes it");
            assert!(p.unrunnable_reason_with(false).is_some(), "{id}: without a handler it is skipped");
        }
        assert!(root(&cfg, "4.0", "aarch64").ends_with("rel4.0-root-aarch64"));
        assert!(rpm_cache(&cfg, "4.0", "aarch64").ends_with("4.0-aarch64/RPMS"));
        assert!(repos("4.0", "aarch64").unwrap().iter().all(|u| u.ends_with("_4.0_aarch64")));
        assert!(isolated_image_tags("4.0", "aarch64").iter().all(|(_, v)| v.ends_with("4.0-aarch64")));
    }

    /// A git fixture: base, a PR on it, and a PR stacked on that one. Each
    /// commit is picked once, oldest first, and a conflict names its branch.
    #[test]
    fn pr_branches_are_cherry_picked_onto_the_base_each_commit_once() {
        let d = std::env::temp_dir().join(format!("relbuild-git-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let g = |args: &[&str]| git(&d, args).unwrap();
        g(&["init", "-q", "-b", "4.0"]);
        fs::write(d.join("a"), "1\n").unwrap();
        g(&["add", "a"]);
        g(&["commit", "-q", "-m", "base"]);
        g(&["checkout", "-q", "-b", "p1"]);
        fs::write(d.join("b"), "1\n").unwrap();
        g(&["add", "b"]);
        g(&["commit", "-q", "-m", "p1"]);
        g(&["checkout", "-q", "-b", "p2"]);
        fs::write(d.join("c"), "1\n").unwrap();
        g(&["add", "c"]);
        g(&["commit", "-q", "-m", "p2"]);
        for b in ["4.0", "p1", "p2"] {
            g(&["update-ref", &fork_ref(b), b]);
        }
        let mut lines = Vec::new();
        let tree = assemble(&d, "4.0", &["p1".to_string(), "p2".to_string()], &mut |l| lines.push(l.to_string())).unwrap();
        // HEAD is the base; the PRs are applied in the index and the tree
        assert_eq!(rev(&d, "HEAD").unwrap(), rev(&d, &fork_ref("4.0")).unwrap());
        assert_eq!(g(&["rev-parse", "p2^{tree}"]).trim(), tree, "the applied state is p2's tree: p1 once although p2 carries it");
        assert!(d.join("b").is_file() && d.join("c").is_file());
        assert_eq!(g(&["diff", "--name-only", &fork_ref("4.0")]).lines().collect::<Vec<_>>(), vec!["b", "c"]);
        assert!(lines.iter().any(|l| l.contains("p1: 1 commit")) && lines.iter().any(|l| l.contains("p2: 1 commit")), "{lines:?}");
        // a branch that conflicts with the base is refused by name
        g(&["checkout", "-q", "-b", "bad", "4.0"]);
        fs::write(d.join("a"), "2\n").unwrap();
        g(&["commit", "-q", "-am", "bad"]);
        g(&["checkout", "-q", "4.0"]);
        fs::write(d.join("a"), "3\n").unwrap();
        g(&["commit", "-q", "-am", "moved"]);
        g(&["update-ref", &fork_ref("4.0"), "4.0"]);
        g(&["update-ref", &fork_ref("bad"), "bad"]);
        let e = assemble(&d, "4.0", &["bad".to_string()], &mut |_| {}).unwrap_err();
        assert!(e.contains("CONFLICT applying bad"), "{e}");
        let _ = fs::remove_dir_all(&d);
    }

    /// A host-architecture record without `arch` is current; an emulated
    /// build records its architecture, so the two never share a record.
    #[test]
    fn only_media_of_another_architecture_record_it() {
        assert_eq!(arch_line("x86_64", "x86_64"), "");
        assert_eq!(arch_line("aarch64", "x86_64"), "arch aarch64\n");
        let host = "release 4.0\nimg minimal-iso\ncanister prebuilt\n";
        let now = format!("release 4.0\nimg minimal-iso\ncanister prebuilt\n{}", arch_line("x86_64", "x86_64"));
        assert_eq!(crate::build::inputs_diff_pub(host, &now), None, "an x86_64 4.0 record stays current");
        let emu = format!("release 4.0\nimg minimal-iso\ncanister prebuilt\n{}", arch_line("aarch64", "x86_64"));
        assert!(crate::build::inputs_diff_pub(host, &emu).unwrap().contains("arch"));
    }

    /// Two PR branches: each has its own key, so an unchanged record is
    /// not stale, and moving one branch names that one.
    #[test]
    fn each_pr_branch_is_its_own_input_key() {
        let rec = format!("release 4.0\n{}{}img minimal-iso\n", pr_line("fix/a", "111"), pr_line("fix/b", "222"));
        assert_eq!(crate::build::inputs_diff_pub(&rec, &rec), None, "two branches recorded as they are now are not stale");
        let moved = format!("release 4.0\n{}{}img minimal-iso\n", pr_line("fix/a", "111"), pr_line("fix/b", "333"));
        let why = crate::build::inputs_diff_pub(&rec, &moved).unwrap();
        assert!(why.contains("pr:fix/b") && !why.contains("pr:fix/a"), "{why}");
        let fewer = format!("release 4.0\n{}img minimal-iso\n", pr_line("fix/a", "111"));
        assert!(crate::build::inputs_diff_pub(&rec, &fewer).unwrap().contains("pr:fix/b"));
    }

    /// A PR that changes only a file beside the specs (the kernel CVE
    /// include, a patch) changes every spec of that package directory.
    #[test]
    fn a_change_beside_a_spec_rebuilds_the_specs_of_its_directory() {
        let d = std::env::temp_dir().join(format!("relbuild-specs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        for f in ["SPECS/linux/linux.spec", "SPECS/linux/linux-esx.spec", "SPECS/linux/kernel_cve_patches.inc", "SPECS/linux/CVE/0001.patch", "SPECS/bash/bash.spec"] {
            fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            fs::write(d.join(f), "").unwrap();
        }
        let got = specs_of_changes(&d, ["SPECS/linux/kernel_cve_patches.inc"].into_iter());
        assert_eq!(got, vec!["SPECS/linux/linux-esx.spec", "SPECS/linux/linux.spec"]);
        let got = specs_of_changes(&d, ["SPECS/linux/CVE/0001.patch", "SPECS/bash/bash.spec", "SPECS/gone/gone.spec", "SPECS/README", "README"].into_iter());
        assert_eq!(got, vec!["SPECS/bash/bash.spec", "SPECS/linux/linux-esx.spec", "SPECS/linux/linux.spec"]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_request_for_another_installer_than_the_trees_is_refused() {
        assert_eq!(poi_mismatch("2.7", "photon-os-installer-2.7-4"), None);
        let e = poi_mismatch("2.8", "photon-os-installer-2.7-4").unwrap();
        assert!(e.contains("poi=2.8") && e.contains("2.7"), "{e}");
        assert!(poi_mismatch("latest", "photon-os-installer-2.7-4").is_some());
    }

    /// A stacked parent listed after its child is already applied; only a
    /// branch with nothing over the base is stale.
    #[test]
    fn a_branch_already_applied_by_an_earlier_one_is_not_stale() {
        let d = std::env::temp_dir().join(format!("relbuild-stack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let g = |args: &[&str]| git(&d, args).unwrap();
        g(&["init", "-q", "-b", "4.0"]);
        fs::write(d.join("a"), "1\n").unwrap();
        g(&["add", "a"]);
        g(&["commit", "-q", "-m", "base"]);
        g(&["checkout", "-q", "-b", "parent"]);
        fs::write(d.join("b"), "1\n").unwrap();
        g(&["add", "b"]);
        g(&["commit", "-q", "-m", "parent"]);
        g(&["checkout", "-q", "-b", "child"]);
        fs::write(d.join("c"), "1\n").unwrap();
        g(&["add", "c"]);
        g(&["commit", "-q", "-m", "child"]);
        g(&["branch", "-q", "empty", "4.0"]);
        for b in ["4.0", "parent", "child", "empty"] {
            g(&["update-ref", &fork_ref(b), b]);
        }
        let mut lines = Vec::new();
        let tree = assemble(&d, "4.0", &["child".to_string(), "parent".to_string()], &mut |l| lines.push(l.to_string())).unwrap();
        assert_eq!(g(&["rev-parse", "child^{tree}"]).trim(), tree);
        assert!(lines.iter().any(|l| l.contains("parent: already applied")), "{lines:?}");
        let e = assemble(&d, "4.0", &["empty".to_string()], &mut |_| {}).unwrap_err();
        assert!(e.contains("empty adds nothing"), "{e}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_tree_that_needs_a_common_branch_is_not_self_contained() {
        let d = std::env::temp_dir().join(format!("relbuild-tree-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        assert!(check_tree(&d, "4.0").unwrap_err().contains("no build.py"));
        fs::write(d.join("build.py"), "").unwrap();
        fs::write(d.join("build-config.json"), r#"{"photon-build-param":{"photon-release-version":"4.0"},"common-branch-path":"../common"}"#).unwrap();
        assert!(check_tree(&d, "4.0").unwrap_err().contains("common-branch-path"));
        fs::write(d.join("build-config.json"), r#"{"photon-build-param":{"photon-release-version":"5.0"}}"#).unwrap();
        assert!(check_tree(&d, "4.0").unwrap_err().contains("not 4.0"));
        fs::write(d.join("build-config.json"), r#"{"photon-build-param":{"photon-release-version":"4.0","photon-dist-tag":".ph4"}}"#).unwrap();
        assert!(check_tree(&d, "4.0").is_ok());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_installer_the_build_expected_is_read_back_from_its_record() {
        let d = std::env::temp_dir().join(format!("relbuild-rec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        assert_eq!(recorded_installer(&d), None);
        fs::write(d.join(INPUTS_FILE), "release 4.0\n# installer photon-os-installer-2.7-4\n").unwrap();
        assert_eq!(recorded_installer(&d).as_deref(), Some("photon-os-installer-2.7-4"));
        let _ = fs::remove_dir_all(&d);
    }
}
