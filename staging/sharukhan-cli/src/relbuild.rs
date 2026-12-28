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
//! 6. **Downloads are shared.** Each build.py call runs under a small driver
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
//! 7. **Disk.** A build starts only with MC_MIN_FREE_GB (60) free on the work
//!    filesystem (crate::disk::build_floor).
//! 8. **The media** must carry each changed spec's packages at the spec's own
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
/// otherwise; a missing one is downloaded through a `.part` file of the
/// process's own (retried; one that keeps failing stops the build) and enters
/// the cache only with the index's sha256. A cached file is hard-linked into the
/// stage (copied across filesystems). So a cache holds published content alone.
pub const DRIVER: &str = r#"
import gzip, hashlib, logging, os, shutil, sys, time
import xml.etree.ElementTree as ET
tree, rpm_cache, src_cache = (os.path.abspath(a) for a in sys.argv[1:4])
sys.argv = ["build.py"] + sys.argv[4:]
# the Python tools build.py starts write as they go, as this one does (-u)
os.environ["PYTHONUNBUFFERED"] = "1"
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
# the HTTP answers that say `base` is no repository; any other failure is
# retried, and one that persists stops the build (a repository that could
# not be read is not a repository without the file: remembering it as such
# would build hundreds of published packages from source)
NOT_A_REPOSITORY = (403, 404, 410)
# a read from a published repository (its index, an RPM): attempts, and the
# wait before retry n is RETRY_WAIT * 2**(n-1) (15, 30, 60, 120, 240 s: 7.75
# min in all). packages.broadcom.com fails whole runs of requests for
# minutes at a time (2026-12-28: 177 of 1054 updates RPMs in 17:37 and
# 18:19-18:22, every one listed by the index and served again afterwards);
# a few seconds of retry would stop the seeding at the first such outage
ATTEMPTS = 6
RETRY_WAIT = 15
def retry_wait(attempt):
    time.sleep(RETRY_WAIT * 2 ** (attempt - 1))
def http_status(e):
    r = getattr(e, "response", None)
    return getattr(r, "status_code", None)
def index(base):
    """The repository's index (href -> sha256), or None when `base` is not
    a repository (its server answers 403/404/410 for the index); remembered
    either way."""
    if base not in indexes:
        ns = {"r": "http://linux.duke.edu/metadata/repo", "c": "http://linux.duke.edu/metadata/common"}
        tmp = os.path.join(rpm_cache, ".index")
        os.makedirs(tmp, exist_ok=True)
        # this process's own names: another root's build may read an index
        # through the same cache at the same time
        mine = (os.path.join(tmp, "repomd.xml.%d" % os.getpid()), os.path.join(tmp, "primary.xml.gz.%d" % os.getpid()))
        root = None
        for attempt in range(1, ATTEMPTS + 1):
            try:
                repomd = orig(base + "/repodata/repomd.xml", mine[0])
                href = next(d.find("r:location", ns).get("href") for d in ET.parse(repomd).getroot().findall("r:data", ns) if d.get("type") == "primary")
                primary = orig(base + "/" + href, mine[1])
                with gzip.open(primary) as f:
                    root = ET.parse(f).getroot()
                break
            except Exception as e:
                if http_status(e) in NOT_A_REPOSITORY:
                    indexes[base] = None
                    return None
                if attempt == ATTEMPTS:
                    raise SystemExit("sharukhan-cache: the index of %s cannot be read (%d attempts; %s)" % (base, attempt, e))
                print("sharukhan-cache: index of %s, attempt %d: %s; retrying" % (base, attempt, e))
                retry_wait(attempt)
            finally:
                for x in mine:
                    if os.path.exists(x):
                        os.remove(x)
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
    """The repository `url` is asked of and the sha256 its index gives the
    file: the repository is the url without its last two segments
    (<arch>/<file>), else without its last one; the first of them with an
    index is the one asked (else the first). The sha256 is None when no
    index lists the file."""
    parts = url.split("/")
    first = None
    for n in (2, 1):
        if len(parts) <= n + 3:
            continue
        base = "/".join(parts[:-n])
        idx = index(base)
        if idx is not None and "/".join(parts[-n:]) in idx:
            return base, idx["/".join(parts[-n:])]
        if first is None or (idx is not None and indexes.get(first) is None):
            first = base
    return first, None
# pull-stage-rpms asks one repository for every RPM the specs name and logs
# a bare "Not found" for each it cannot get: for one the index does not list
# (most of them, by design: a release repository lacks what only the updates
# repository holds) that line says nothing, so it is dropped here, and the
# misses are counted per repository and summed up once; any other record
# stays, and a download of a listed file that fails stops the build with
# its name and reason. The seeding's misses go to stage/MISSES, a section
# per pass, for the list of files no repository holds.
MISSES = os.path.join(tree, "stage", ".sharukhan-index-misses")
asked = {}
missed = {}
last_miss = [False]
class IndexMiss(logging.Filter):
    def filter(self, rec):
        if last_miss[0] and rec.name == "SpecDeps" and rec.funcName == "pull_stage_rpms" and rec.getMessage() == "Not found":
            last_miss[0] = False
            return False
        return True
logging.getLogger("SpecDeps").addFilter(IndexMiss())
def summary():
    for base in asked:
        n = len(missed.get(base, ()))
        where = "" if indexes.get(base) is not None else "; no repository there"
        print("sharukhan-cache: %s: %d of %d not in the index (the next repository is tried, if any)%s" % (base, n, asked[base], where))
    if "pull-stage-rpms" in sys.argv:
        # one section for the run, whichever repositories it asked
        with open(MISSES, "a") as f:
            f.write("pass %s\n" % (" ".join(asked) or "-"))
            for base in asked:
                for rel in missed.get(base, ()):
                    f.write(rel + "\n")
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
    last_miss[0] = False
    base, want = published_sha256(url)
    if base is not None:
        asked[base] = asked.get(base, 0) + 1
    if want is None:
        if base is not None:
            missed.setdefault(base, []).append(rel)
        last_miss[0] = True
        raise FileNotFoundError("%s: not in the repository's index" % rel)
    if os.path.isfile(c) and not verified(c, want):
        for x in (c, c + ".sha256"):
            if os.path.exists(x):
                os.remove(x)
        print("sharukhan-cache: evicted %s (not the index's sha256)" % os.path.basename(c))
    if not os.path.isfile(c):
        # this process's own name: another root's build may fetch the same
        # file into the same cache at the same time
        tmp = "%s.part.%d" % (c, os.getpid())
        os.makedirs(os.path.dirname(c), exist_ok=True)
        if os.path.lexists(tmp):
            os.remove(tmp)
        # the index lists the file: a failed download, or a body that is not
        # the index's sha256 (an outage may answer with a short or error
        # body), is retried, and one that persists stops the build (build.py
        # would take it for "Not found" and build a published package from
        # source)
        for attempt in range(1, ATTEMPTS + 1):
            try:
                orig(url, tmp)
                got = sha256(tmp)
                if got == want:
                    break
                why = "sha256 %s, the index says %s" % (got, want)
                if attempt == ATTEMPTS:
                    os.remove(tmp)
                    raise SystemExit("sharukhan-cache: %s has %s (%d attempts)" % (rel, why, attempt))
            except Exception as e:
                why = "the download failed (%s)" % e
                if attempt == ATTEMPTS:
                    if os.path.lexists(tmp):
                        os.remove(tmp)
                    raise SystemExit("sharukhan-cache: %s: the index lists it, %s %d times" % (rel, why, attempt))
            if os.path.lexists(tmp):
                os.remove(tmp)
            print("sharukhan-cache: %s: download attempt %d: %s; retrying" % (rel, attempt, why))
            retry_wait(attempt)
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
try:
    build.main()
finally:
    summary()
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
    crate::matrix::canister_arch(&req.canister)
}

/// The canister a request may ask for on media of `arch`, decided by the
/// media, not by whether the build is emulated: the release's own prebuilt
/// one on x86_64, `fips0-<arch>` (no FIPS canister is published for it) on
/// any other architecture, natively built or not.
pub fn canister_ok(canister: &str, arch: &str) -> bool {
    if arch == "x86_64" {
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
    let fl = crate::builder::flavour(arch)?;
    // an emulated build always runs in the builder container, which sees
    // only the builder's shared root: the root and the caches (under the
    // work directory) must lie below it, or the first build.py call fails
    if fl.emulated() {
        let shared = crate::builder::shared_root();
        if !root(cfg, r, arch).starts_with(&shared) || !cfg.work.starts_with(&shared) {
            return Err(format!(
                "release {r} {arch}: an emulated build runs in the builder container, which sees only \
                 the shared root {} (MC_BUILDER_SHARED_ROOT); the work directory {} (MC_WORK) is \
                 outside it",
                shared.display(),
                cfg.work.display()
            ));
        }
    }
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
///
/// The 5.0 cascade's content check of a cached ISO against its stage
/// (crate::cachecheck::cached_rpms_differ) does not apply here: this stage
/// keeps only published RPMs between builds (stage hygiene) and every build
/// compiles the changed specs again, so no local RPM outlives the inputs it
/// was built from. Those inputs name each PR branch by commit (an amend at
/// the same NEVR moves them) and the tree, whose linux spec pins the
/// prebuilt canister; what the ISO links to is still checked against its
/// record (iso_matches_record).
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
        if force && iso.exists() {
            return Err(format!(
                "a rebuild of the {r} ISO at {} was forced, and building is off by default (a {r} build takes hours). \
                 Run with --allow-build when you mean it.",
                iso.display()
            ));
        }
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
        // a merge's own resolution is not picked, and the commits it brought
        // in would be picked as the PR's: such a branch is refused
        let merges = git(t, &["rev-list", "--merges", &format!("{base}..{}", fork_ref(b))])?;
        if let Some(m) = merges.lines().map(str::trim).find(|l| !l.is_empty()) {
            return Err(format!("{b} carries merge commit {m} over {r}: a PR branch is applied by its commits; rebase it onto {r} instead of merging"));
        }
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
    // the package builder defines kernelsubrelease from the tree's linux
    // spec (SpecData.py); a kernel-bound spec (falco, sysdig) carries it
    // in its Release
    let mut defines: Vec<String> = Vec::new();
    if spec != LINUX_SPEC {
        if let Some(k) = tree_kernelsubrelease(t, dist, arch, log)? {
            defines.extend(["--define".to_string(), format!("kernelsubrelease {k}")]);
        }
    }
    let mut args: Vec<std::ffi::OsString> = defines.iter().map(Into::into).collect();
    args.extend([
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
    .map(Into::into));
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

/// Where the driver records the seeding's index misses (under stage/): a
/// `pass <repository>` line per pull-stage-rpms run, then the files that
/// repository's index does not list.
pub const MISSES: &str = ".sharukhan-index-misses";

/// The files no repository holds: missed by every one of `passes` seeding
/// passes (a pass asks only for what the earlier ones did not seed). None
/// when the record does not hold `passes` passes.
pub fn in_no_repository(record: &str, passes: usize) -> Option<Vec<String>> {
    let mut sections: Vec<BTreeSet<String>> = Vec::new();
    for l in record.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if l.starts_with("pass ") {
            sections.push(BTreeSet::new());
        } else {
            sections.last_mut()?.insert(l.to_string());
        }
    }
    if passes == 0 || sections.len() != passes {
        return None;
    }
    let (first, rest) = sections.split_first()?;
    Some(first.iter().filter(|f| rest.iter().all(|s| s.contains(*f))).cloned().collect())
}

/// The spec 4.0's package builder takes the kernel version from.
const LINUX_SPEC: &str = "SPECS/linux/linux.spec";

/// The tree's kernelsubrelease (see [`kernelsubrelease`]); None when the
/// tree has no linux spec.
fn tree_kernelsubrelease(t: &Path, dist: &str, arch: &str, log: &mut dyn FnMut(&str)) -> Result<Option<String>, String> {
    if !t.join(LINUX_SPEC).is_file() {
        return Ok(None);
    }
    let pk = spec_packages(t, LINUX_SPEC, dist, arch, log)?;
    kernelsubrelease(&pk).map(Some).ok_or_else(|| format!("{LINUX_SPEC}: no linux package with a version a.b.c and a numeric release"))
}

/// The kernelsubrelease 4.0's package builder gives kernel-bound specs
/// (SpecData.py: `.%02d%02d%03d%03d` of the linux spec's version and the
/// first field of its release, an `rcN` field skipped), from the linux
/// spec's packages (`linux`'s version-release); None without one.
pub fn kernelsubrelease(want: &[(String, String)]) -> Option<String> {
    let vr = want.iter().find(|(n, _)| n == "linux").map(|(_, vr)| vr)?;
    let (v, r) = vr.split_once('-')?;
    let mut nums = v.split('.').map(|x| x.parse::<u32>().ok());
    let (a, b, c) = (nums.next()??, nums.next()??, nums.next()??);
    if nums.next().is_some() {
        return None;
    }
    let mut rf = r.split('.');
    let mut first = rf.next()?;
    if first.strip_prefix("rc").is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())) {
        first = rf.next()?;
    }
    let rel: u32 = first.parse().ok()?;
    Some(format!(".{a:02}{b:02}{c:03}{rel:03}"))
}

/// The files in no repository, grouped: built from the changed specs (the
/// expected ones); kernel-bound, renamed by the PRs' kernel Release change
/// (their release carries `ksub`, the changed linux spec's
/// kernelsubrelease); and every other one.
pub fn group_missing(files: &[String], changed: &BTreeSet<String>, ksub: Option<&str>, dist: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let (mut own, mut kernel, mut other) = (Vec::new(), Vec::new(), Vec::new());
    for f in files {
        let base = f.rsplit('/').next().unwrap_or(f).to_string();
        let release = crate::buildexec::parse_rpm_name(&base).map(|(_, _, r)| r).unwrap_or_default();
        let release = release.strip_suffix(dist).unwrap_or(&release);
        if rpm_of(f, changed) {
            own.push(base);
        } else if ksub.is_some_and(|k| release.ends_with(k)) {
            kernel.push(base);
        } else {
            other.push(base);
        }
    }
    (own, kernel, other)
}

/// The log lines for the files in no repository (see [`group_missing`]).
pub fn missing_report(own: &[String], kernel: &[String], other: &[String]) -> Vec<String> {
    let n = own.len() + kernel.len() + other.len();
    let mut v = vec![format!("  in no repository: {n} file(s)")];
    if !own.is_empty() {
        v.push(format!("    built from the changed specs (expected): {}", own.len()));
    }
    if !kernel.is_empty() {
        v.push(format!("    kernel-bound, renamed by a kernel Release change: {}: {}", kernel.len(), kernel.join(", ")));
    }
    if !other.is_empty() {
        v.push(format!("    other: {}: {}", other.len(), other.join(", ")));
    }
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

/// The installer RPM on the media (`photon-os-installer-2.7-1.ph4.x86_64.rpm`)
/// is exactly `expected` (`photon-os-installer-<v>-<r>`, no dist tag): the
/// file name continues with the dist tag's dot, so release 10 is not 1.
pub fn installer_matches(on_media: &str, expected: &str) -> bool {
    on_media.strip_prefix(expected).is_some_and(|rest| rest.starts_with('.'))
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
    Ok(crate::media::Gate { ok: installer_matches(&actual, &expected), expected, actual })
}

/// Run build.py of the tree in the builder under [`DRIVER`], its output
/// appended to `log_file`.
struct Caches {
    driver: PathBuf,
    rpms: PathBuf,
    sources: PathBuf,
}

/// python3's arguments for build.py under the driver. `-u`: build.py's
/// prints (stdout) and its log lines (stderr) reach the log as they are
/// written, in their order, not when a pipe buffer fills.
fn driver_args(t: &Path, caches: &Caches, cfg_file: &str, target: &str, extra: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = vec!["-u".into()];
    for p in [&caches.driver, &t.to_path_buf(), &caches.rpms, &caches.sources] {
        args.push(p.to_string_lossy().to_string());
    }
    args.extend(["-c", cfg_file, "-t", target].iter().map(|s| s.to_string()));
    args.extend(extra.iter().map(|s| s.to_string()));
    args
}

fn build_py(fl: &crate::builder::Flavour, t: &Path, caches: &Caches, cfg_file: &str, target: &str, extra: &[&str], log_file: &Path, log: &mut dyn FnMut(&str)) -> Result<i32, String> {
    let owned = driver_args(t, caches, cfg_file, target, extra);
    let args: Vec<&str> = owned.iter().map(String::as_str).collect();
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
    let misses = stage.join(MISSES);
    match fs::remove_file(&misses) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("{}: {e}", misses.display())),
        _ => {}
    }
    let urls = repos(r, arch)?;
    for url in &urls {
        log(&format!("  seeding the stage from {url}"));
        let rc = build_py(&fl, &t, &caches, cfg_file, "pull-stage-rpms", &[url], &build_log, log)?;
        if rc != 0 {
            return Err(format!("build.py -t pull-stage-rpms {url} exited {rc} (see {})", build_log.display()));
        }
    }
    match fs::read_to_string(&misses).ok().and_then(|m| in_no_repository(&m, urls.len())) {
        Some(none) => {
            // renamed by the PRs only when they change the linux spec
            let ksub = if changed.contains("linux") { kernelsubrelease(&want) } else { None };
            let (own, kernel, other) = group_missing(&none, &changed, ksub.as_deref(), &dist);
            for l in missing_report(&own, &kernel, &other) {
                log(&l);
            }
        }
        None => log(&format!("  {}: no record of {} seeding pass(es); the files in no repository are not known", misses.display(), urls.len())),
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
    if !installer_matches(&shipped, &installer) {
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
class HTTPError(Exception):
    # as requests' raise_for_status: the answer rides on the exception
    def __init__(self, code):
        Exception.__init__(self, "HTTP %d" % code)
        self.response = types.SimpleNamespace(status_code=code)
# the repository's index fails once (a dropped connection), then answers
flaky = {"https://repo/RPMS/repodata/repomd.xml": 1}
def downloadFile(url, dst):
    calls.append(url)
    if flaky.get(url, 0) > 0:
        flaky[url] -= 1
        raise ConnectionError("connection reset by peer")
    p = os.path.join(served, url[len("https://repo/"):])
    if url.startswith("https://repo/") and os.path.isfile(p):
        shutil.copy(p, dst)
    elif "/repodata/" in url:
        raise HTTPError(404)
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
        fs::write(&drv, DRIVER.replace("RETRY_WAIT = 15", "RETRY_WAIT = 0")).unwrap();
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
        assert_eq!(calls.matches("https://repo/RPMS/repodata/repomd.xml").count(), 2, "a failed index read is retried, not taken for no repository: {calls}");
        assert_eq!(calls.matches("https://repo/RPMS/x86_64/repodata/repomd.xml").count(), 1, "a 404 is no repository, remembered: {calls}");
        assert!(!calls.contains("https://repo/RPMS/x86_64/absent") && calls.contains("refused RPMS/x86_64/absent-1-1"), "an RPM the index lacks is refused without a request: {calls}");
        assert_eq!(fs::read_to_string(rc.join("x86_64/new-1-1.ph4.x86_64.rpm")).unwrap(), "new-rpm");
        assert_eq!(fs::read_dir(rc.join(".index")).unwrap().count(), 0, "the index files are removed after use");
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
        assert!(fs::read_dir(rc.join("x86_64")).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains(".part")));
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
        // a body that is not the index's sha256 is retried like a failed download
        assert!(err.contains("cached-1-1.ph4.x86_64.rpm: download attempt 1: sha256 ") && err.contains("(6 attempts)"), "{err}");
        assert!(!rc.join("x86_64/cached-1-1.ph4.x86_64.rpm").exists());
        assert!(fs::read_dir(rc.join("x86_64")).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains(".part")));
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
        assert_eq!(req_arch(&req("prebuilt")), "x86_64", "the matrix's answer (Permutation::arch), whatever the host");
        // by the media's architecture, on any host (an aarch64 host builds a08 natively)
        assert!(canister_ok("prebuilt", "x86_64"));
        assert!(canister_ok("fips0-aarch64", "aarch64"));
        assert!(!canister_ok("prebuilt", "aarch64"), "no prebuilt FIPS canister for aarch64");
        assert!(!canister_ok("fips0-aarch64", "x86_64"));
        assert!(!canister_ok("fips0-aarch64+hyperv", "aarch64"), "a Hyper-V variant is a 5.0 axis");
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
        let mut cfg = Config::load();
        // the deployed layout: the work directory below the builder's shared root
        cfg.work = crate::builder::shared_root().join("work");
        let emu = crate::matrix::Permutation::arm64_builder_available();
        for id in ["a08", "a09"] {
            let p = m.iter().find(|p| p.id == id).unwrap();
            let rq = crate::build::IsoRequest::for_row(p, &cfg);
            assert_eq!(req_arch(&rq), "aarch64", "{id}");
            assert_eq!(p.unrunnable_reason_with(emu).is_none(), emu, "{id}: {:?}", p.unrunnable_reason_with(emu));
            assert_eq!(check_request(&cfg, &rq, "4.0").is_ok(), emu, "{id}: the row is offered exactly when the path takes it");
            assert!(p.unrunnable_reason_with(false).is_some(), "{id}: without a handler it is skipped");
            if emu {
                // a work directory the builder container cannot see is refused
                // before anything is cloned, with the setting to change
                let mut outside = cfg.clone();
                outside.work = std::path::PathBuf::from("/nonexistent-shk-work");
                let e = check_request(&outside, &rq, "4.0").unwrap_err();
                assert!(e.contains("MC_WORK") && e.contains("shared root"), "{e}");
            }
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
        // a branch that merges another line into itself is refused by name
        g(&["checkout", "-q", "-b", "side", "4.0"]);
        fs::write(d.join("s"), "1\n").unwrap();
        g(&["add", "s"]);
        g(&["commit", "-q", "-m", "side"]);
        g(&["checkout", "-q", "-b", "merged", "4.0"]);
        fs::write(d.join("m"), "1\n").unwrap();
        g(&["add", "m"]);
        g(&["commit", "-q", "-m", "merged"]);
        g(&["merge", "-q", "--no-ff", "--no-edit", "side"]);
        g(&["update-ref", &fork_ref("merged"), "merged"]);
        let e = assemble(&d, "4.0", &["merged".to_string()], &mut |_| {}).unwrap_err();
        assert!(e.contains("merged carries merge commit") && e.contains("rebase it onto 4.0"), "{e}");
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
        assert!(installer_matches("photon-os-installer-2.7-4.ph4.x86_64.rpm", "photon-os-installer-2.7-4"));
        assert!(!installer_matches("photon-os-installer-2.7-40.ph4.x86_64.rpm", "photon-os-installer-2.7-4"), "release 40 is not 4");
        assert!(!installer_matches("photon-os-installer-2.7-4", "photon-os-installer-2.7-4"), "no file name");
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

    /// The seeding's log, from the driver against a stand-in build.py whose
    /// pull_stage_rpms is 4.0's (a bare "Not found" for every file it cannot
    /// get): two passes (release, then updates). The bare line is dropped
    /// for an index miss only; a failed download keeps it and is printed
    /// with name and reason; each pass sums its misses up once; the record
    /// gives the files in no repository; and prints and log lines arrive in
    /// their order (-u).
    #[test]
    fn the_seeding_log_sums_up_index_misses_and_keeps_real_errors() {
        if Command::new("python3").arg("-c").arg("pass").status().map(|s| !s.success()).unwrap_or(true) {
            eprintln!("no python3 on this host; skipped");
            return;
        }
        let d = crate::safepath::test_base().join("relbuild-seeding-log");
        let (tree, rc, sc) = (d.join("tree"), d.join("rpmcache"), d.join("srccache"));
        for x in [tree.join("stage/RPMS"), rc.clone(), sc.clone()] {
            fs::create_dir_all(x).unwrap();
        }
        let sha256_of = |s: &str| {
            let o = Command::new("sh").arg("-c").arg(format!("printf '%s' '{s}' | sha256sum")).output().unwrap();
            String::from_utf8(o.stdout).unwrap().split_whitespace().next().unwrap().to_string()
        };
        // release holds a-1-1; updates holds b-1-1 and broken-1-1 (whose
        // download fails with HTTP 500); linux (a changed spec), falco
        // (kernel-bound) and chromium are in neither
        let repo = |name: &str, files: &[&str]| {
            let r = d.join("served").join(name);
            fs::create_dir_all(r.join("repodata")).unwrap();
            fs::create_dir_all(r.join("x86_64")).unwrap();
            fs::write(
                r.join("repodata/repomd.xml"),
                r#"<repomd xmlns="http://linux.duke.edu/metadata/repo"><data type="primary"><location href="repodata/p-primary.xml.gz"/></data></repomd>"#,
            )
            .unwrap();
            let mut pkgs = String::new();
            for f in files {
                fs::write(r.join("x86_64").join(f), f).unwrap();
                pkgs.push_str(&format!(r#"<package><checksum type="sha256">{}</checksum><location href="x86_64/{f}"/></package>"#, sha256_of(f)));
            }
            let primary = format!(r#"<metadata xmlns="http://linux.duke.edu/metadata/common">{pkgs}</metadata>"#);
            let gz = Command::new("sh").arg("-c").arg(format!("printf '%s' '{primary}' | gzip -c > {}", r.join("repodata/p-primary.xml.gz").display())).status().unwrap();
            assert!(gz.success());
        };
        repo("release", &["a-1-1.ph4.x86_64.rpm"]);
        repo("updates", &["b-1-1.ph4.x86_64.rpm", "broken-1-1.ph4.x86_64.rpm"]);
        fs::write(
            tree.join("build.py"),
            r#"
import logging, os, shutil, sys, types
served = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "served")
class HTTPError(Exception):
    def __init__(self, code):
        Exception.__init__(self, "HTTP %d" % code)
        self.response = types.SimpleNamespace(status_code=code)
def downloadFile(url, dst):
    if "broken" in url:
        raise HTTPError(500)
    p = os.path.join(served, url[len("https://repo/"):])
    if not os.path.isfile(p):
        raise HTTPError(404)
    shutil.copy(p, dst)
    return dst
downloader = types.SimpleNamespace(downloadFile=downloadFile, get=None, isFileHashOkay=None)
def logger_for(name):
    l = logging.getLogger(name)
    h = logging.StreamHandler()
    h.setFormatter(logging.Formatter("%(message)s"))
    l.addHandler(h)
    l.setLevel(logging.INFO)
    return l
FILES = ["x86_64/a-1-1.ph4.x86_64.rpm", "x86_64/b-1-1.ph4.x86_64.rpm", "x86_64/broken-1-1.ph4.x86_64.rpm",
         "x86_64/linux-5.10.276-2.ph4.x86_64.rpm", "x86_64/falco-0.36.2-3.0510276002.ph4.x86_64.rpm",
         "x86_64/chromium-142.0.7444.175-1.ph4.x86_64.rpm"]
# the file whose download fails, only when asked for
if not os.path.exists("with-broken"):
    FILES.remove("x86_64/broken-1-1.ph4.x86_64.rpm")
class SpecDependencyGenerator:
    def __init__(self):
        self.logger = logger_for("SpecDeps")
    # as 4.0's build.py
    def pull_stage_rpms(self, url):
        notFound = []
        for f in FILES:
            dst = os.path.join("stage", "RPMS", f)
            if os.path.exists(dst):
                continue
            src = f"{url}/{f}"
            print(f"Downloading {f}")
            try:
                downloader.downloadFile(src, dst)
            except Exception:
                self.logger.info("Not found")
                notFound.append(f)
        if notFound:
            self.logger.info("List of missing files: " + str(notFound))
    def other(self):
        self.logger.info("Not found")
def main():
    a = sys.argv
    g = SpecDependencyGenerator()
    if "pull-stage-rpms" in a:
        g.pull_stage_rpms(a[a.index("pull-stage-rpms") + 1])
    # negative controls: the same text from another function, another logger
    g.other()
    logger_for("Other").info("Not found")
"#,
        )
        .unwrap();
        let drv = d.join("driver.py");
        // no waits between download attempts here
        fs::write(&drv, DRIVER.replace("RETRY_WAIT = 15", "RETRY_WAIT = 0")).unwrap();
        let caches = Caches { driver: drv.clone(), rpms: rc.clone(), sources: sc.clone() };
        // one pass, stdout and stderr into one file as the build log has them
        let pass = |url: &str| {
            let o = d.join("pass.log");
            let f = fs::File::create(&o).unwrap();
            let st = Command::new("python3")
                .args(driver_args(&tree, &caches, "cfg.json", "pull-stage-rpms", &[url]))
                .stdout(f.try_clone().unwrap())
                .stderr(f)
                .status()
                .unwrap();
            (st.success(), fs::read_to_string(&o).unwrap())
        };
        let mut out = String::new();
        for url in ["https://repo/release", "https://repo/updates"] {
            let (ok, o) = pass(url);
            assert!(ok, "{o}");
            out.push_str(&o);
        }
        eprintln!("{out}");
        // only the controls' (2 per pass): every bare line of a miss is dropped
        assert_eq!(out.lines().filter(|l| *l == "Not found").count(), 4, "{out}");
        assert!(out.contains("sharukhan-cache: https://repo/release: 4 of 5 not in the index (the next repository is tried, if any)\n"), "{out}");
        assert!(out.contains("sharukhan-cache: https://repo/updates: 3 of 4 not in the index (the next repository is tried, if any)\n"), "{out}");
        assert!(out.contains("List of missing files: ['x86_64/b-1-1"), "build.py's own list stays: {out}");
        // prints and log lines in their order (-u): each pass's list
        // (stderr) comes after its last download line (stdout)
        let updates = out.find("https://repo/updates lists 2 packages").expect(&out);
        let at = |s: &str| out[updates..].find(s).map(|i| i + updates).unwrap_or_else(|| panic!("{s}: {out}"));
        assert!(at("Downloading x86_64/chromium") < at("List of missing files") && at("List of missing files") < at("sharukhan-cache: https://repo/updates: 3"), "{out}");
        assert_eq!(fs::read_to_string(tree.join("stage/RPMS/x86_64/b-1-1.ph4.x86_64.rpm")).unwrap(), "b-1-1.ph4.x86_64.rpm");
        // the files in no repository, grouped
        let rec = fs::read_to_string(tree.join("stage").join(MISSES)).unwrap();
        let none = in_no_repository(&rec, 2).unwrap();
        assert_eq!(
            none,
            ["x86_64/chromium-142.0.7444.175-1.ph4.x86_64.rpm", "x86_64/falco-0.36.2-3.0510276002.ph4.x86_64.rpm", "x86_64/linux-5.10.276-2.ph4.x86_64.rpm"]
        );
        assert_eq!(in_no_repository(&rec, 3), None, "a pass short: no list");
        let want = vec![("linux".to_string(), "5.10.276-2".to_string()), ("linux-esx".to_string(), "5.10.276-2".to_string())];
        let ksub = kernelsubrelease(&want);
        assert_eq!(ksub.as_deref(), Some(".0510276002"));
        let (own, kernel, other) = group_missing(&none, &names(&["linux", "linux-esx"]), ksub.as_deref(), ".ph4");
        let report = missing_report(&own, &kernel, &other).join("\n");
        eprintln!("{report}");
        assert_eq!(
            report,
            "  in no repository: 3 file(s)\n    built from the changed specs (expected): 1\n    kernel-bound, renamed by a kernel Release change: 1: falco-0.36.2-3.0510276002.ph4.x86_64.rpm\n    other: 1: chromium-142.0.7444.175-1.ph4.x86_64.rpm"
        );
        // without a changed linux spec nothing is taken for kernel-bound
        let (own, kernel, other) = group_missing(&none, &names(&["openssl"]), None, ".ph4");
        assert!(own.is_empty() && kernel.is_empty() && other.len() == 3, "{other:?}");
        // a file the index lists whose download keeps failing: retried,
        // then the seeding stops with its name and reason (build.py would
        // log a bare "Not found" and the file would be built from source)
        fs::write(tree.join("with-broken"), "").unwrap();
        let (ok, o) = pass("https://repo/updates");
        eprintln!("{o}");
        assert!(!ok, "{o}");
        assert!(o.contains("sharukhan-cache: x86_64/broken-1-1.ph4.x86_64.rpm: download attempt 1: the download failed (HTTP 500); retrying\n"), "{o}");
        assert!(o.contains("sharukhan-cache: x86_64/broken-1-1.ph4.x86_64.rpm: download attempt 5: the download failed (HTTP 500); retrying\n"), "{o}");
        assert!(o.contains("sharukhan-cache: x86_64/broken-1-1.ph4.x86_64.rpm: the index lists it, the download failed (HTTP 500) 6 times"), "{o}");
        assert!(!o.lines().any(|l| l == "Not found") && !o.contains("Downloading x86_64/linux"), "{o}");
        assert!(fs::read_dir(rc.join("x86_64")).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains(".part")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn kernelsubrelease_is_the_package_builders() {
        let w = |vr: &str| vec![("linux".to_string(), vr.to_string())];
        assert_eq!(kernelsubrelease(&w("5.10.276-2")).as_deref(), Some(".0510276002"));
        assert_eq!(kernelsubrelease(&w("5.10.1-rc3.12")).as_deref(), Some(".0510001012"));
        assert_eq!(kernelsubrelease(&w("5.10-1")), None);
        assert_eq!(kernelsubrelease(&[("linux-esx".to_string(), "5.10.276-2".to_string())]), None);
    }

    #[test]
    fn files_in_no_repository_are_those_every_pass_missed() {
        let rec = "pass https://r\nx86_64/a.rpm\nx86_64/b.rpm\npass https://u\nx86_64/b.rpm\n";
        assert_eq!(in_no_repository(rec, 2).unwrap(), ["x86_64/b.rpm"]);
        assert_eq!(in_no_repository("pass https://r\npass https://u\n", 2).unwrap(), Vec::<String>::new());
        assert_eq!(in_no_repository("x86_64/a.rpm\n", 1), None, "a file before any pass");
        assert_eq!(in_no_repository("", 0), None);
    }
}
