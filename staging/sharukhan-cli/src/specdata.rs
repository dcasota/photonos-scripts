//! Parse a SPECS tree the way Photon's package builder does, before a build.
//!
//! Gate 49 lost every ISO build to one line a fix branch added,
//! `Requires: /usr/bin/tar`: the package builder's SpecData resolves each
//! requirement by package name or by a `Provides:` some spec declares, and no
//! spec declares that path, so `make` stopped at
//! "ERROR: What package provides /usr/bin/tar ? Used in 'dovecot' spec."
//! rpm itself would have been happy, and so was every check of the day.
//!
//! The only faithful check is the builder's own code. This runs SpecData
//! (common/support/package-builder) over the common SPECS and the given
//! release SPECS, configured from the release's build-config.json exactly as
//! build.py's initialize_constants configures it for the spec side: the two
//! spec paths, the dist tag, the release and subrelease, the branch. Building
//! `SPECS.getData()` parses every spec and resolves every requirement; any
//! exception it raises is the build's own error, returned verbatim.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The driver, run with the package builder's directory on `sys.path`.
const DRIVER: &str = r#"
import json, os, sys
pb, common_specs, release_specs, cfg, logdir, changed, preq = sys.argv[1:8]
sys.path.insert(0, pb)
from constants import constants
c = json.load(open(cfg))
p = c["photon-build-param"]
constants.addSpecPath(common_specs)
constants.addSpecPath(release_specs)
os.makedirs(logdir, exist_ok=True)
constants.setLogPath(logdir)
constants.setLogLevel("error")
constants.setDist(p["photon-dist-tag"])
constants.setReleaseVersion(p["photon-release-version"])
constants.setSubreleaseVersion(p["photon-subrelease"])
constants.setPhotonBranch(c["photon-branch"])
# build.py's initialize_constants: the toolchain lists and providedBy overrides.
# common since ead463e6c5 reads common/data/builder-pkg-preq.json, always;
# before, the release's data/builder-pkg-preq.json, when there was one.
if hasattr(constants, "setPkgPreqPath"):
    if not preq:
        sys.exit("ERROR: the common tree has no common/data/builder-pkg-preq.json, which its package builder requires")
    constants.setPkgPreqPath(preq)
elif preq:
    constants.setReleasePkgPreqPath(preq)
constants.initialize()
from SpecData import SPECS
d = SPECS.getData()
print("SPECDATA-OK %d" % len(d.mapSpecFileNameToSpecObj))
# build.py's CheckTools.check_spec_files: check_specs over the changed specs
files = [l.strip() for l in open(changed) if l.strip()]
if files:
    sys.path.insert(0, os.path.join(os.path.dirname(pb), "spec-checker"))
    from check_spec import check_specs
    if check_specs(files, p["photon-subrelease"], p.get("photon-mainline")):
        print("SPECCHECK-FAILED")
        sys.exit(3)
print("SPECCHECK-OK %d" % len(files))
"#;

/// The runtime-dependency driver. The package builder skips a requested
/// package whose RPMs are already in the stage before it looks at that
/// package's `Requires:`, so a dependency whose spec moved to a new NEVR since
/// is never built: `minimal` stays built, `docker` 29.8.0-3 never is, and
/// photon-iso-builder's tdnf then fails on the older docker's requirements.
/// This walks the install requirements from the image's package lists with
/// SpecData's own resolution, descending only through packages whose RPMs are
/// all present (an unbuilt one is the builder's to build, with its
/// dependencies), and names every spec reached that way whose RPMs are not.
/// The extra roots (the kernel profile's pre-build, the composer's STIG set)
/// are in no package list the builder builds, so an unbuilt one is named too.
const DEPS_DRIVER: &str = r#"
import json, os, sys
pb, common_specs, release_specs, cfg, logdir, rpmdir, roots_file, preq = sys.argv[1:9]
lists = sys.argv[9:]
sys.path.insert(0, pb)
from constants import constants
c = json.load(open(cfg))
p = c["photon-build-param"]
constants.addSpecPath(common_specs)
constants.addSpecPath(release_specs)
os.makedirs(logdir, exist_ok=True)
constants.setLogPath(logdir)
constants.setLogLevel("error")
constants.setDist(p["photon-dist-tag"])
constants.setReleaseVersion(p["photon-release-version"])
constants.setSubreleaseVersion(p["photon-subrelease"])
constants.setPhotonBranch(c["photon-branch"])
constants.setRpmPath(rpmdir)
# build.py's initialize_constants: the toolchain lists and providedBy overrides.
# common since ead463e6c5 reads common/data/builder-pkg-preq.json, always;
# before, the release's data/builder-pkg-preq.json, when there was one.
if hasattr(constants, "setPkgPreqPath"):
    if not preq:
        sys.exit("ERROR: the common tree has no common/data/builder-pkg-preq.json, which its package builder requires")
    constants.setPkgPreqPath(preq)
elif preq:
    constants.setReleasePkgPreqPath(preq)
constants.initialize()
from SpecData import SPECS
d = SPECS.getData()
arch = constants.buildArch
extra = [l.strip() for l in open(roots_file) if l.strip()]
names = list(extra)
for f in lists:
    j = json.load(open(f))
    names += j["packages"] + j.get("packages_" + arch, [])
def built(spec, ver):
    for r in d.getRPMPackages(spec, ver):
        a = d.getBuildArch(r, ver)
        if not os.path.isfile(os.path.join(rpmdir, a, f"{r}-{ver}.{a}.rpm")):
            return False
    return True
def requires(pkg, ver):
    for obj in d.getSpecObjects(pkg):
        if obj.version == ver:
            for dep in obj.installRequiresPackages.get(pkg, []):
                v = d._getProperVersion(dep)
                if not v:
                    raise Exception(f"Could not find proper version for {dep.package}")
                yield dep.package, v
            return
    raise Exception(f"Invalid package: {pkg}-{ver}")
seen, todo = set(), []
for n in names:
    if not d.isRPMPackage(n):
        raise Exception(f"{n} is listed for the image but no spec builds it")
    for v in d.getVersions(n):
        todo.append((n, v))
cache, reported = {}, set()
while todo:
    pkg, ver = todo.pop()
    if (pkg, ver) in seen:
        continue
    seen.add((pkg, ver))
    spec = d.getSpecNameForVersion(pkg, ver)
    if (spec, ver) not in cache:
        cache[(spec, ver)] = built(spec, ver)
    if not cache[(spec, ver)]:
        # An extra root is built by no package list, so nobody else would.
        if pkg in extra and (spec, ver) not in reported:
            reported.add((spec, ver))
            print(f"UNBUILT {spec} {ver} {pkg}(root)")
        continue
    for dp, dv in requires(pkg, ver):
        ds = d.getSpecNameForVersion(dp, dv)
        if (ds, dv) not in cache:
            cache[(ds, dv)] = built(ds, dv)
        if cache[(ds, dv)]:
            todo.append((dp, dv))
        elif (ds, dv) not in reported:
            reported.add((ds, dv))
            print(f"UNBUILT {ds} {dv} {pkg}-{ver}")
# Specs whose packages every build sandbox installs (rpm among them) change
# what every later package is built with; the caller builds those first.
tc = set(constants.listToolChainRPMsToInstall)
for spec, ver in sorted(reported):
    if any(r in tc for r in d.getRPMPackages(spec, ver)):
        print(f"TOOLCHAIN {spec}")
print("DEPS-OK %d" % len(seen))
"#;

/// The package store's plan driver: what the package builder builds for a
/// `make` of the given targets, read with its own code. `expand` takes the
/// targets' build closure as PackageManager does (PackageBuildDataGenerator
/// over every version of every spec of each target), with the toolchain specs
/// the toolchain steps build first; `describe` only the named specs. Per spec:
/// the version, whether it is built, its builder stage, whether it installs
/// from published repositories (versioned BuildRequires, ExtraBuildRequires,
/// ExtraBuildRequiresSansSnapshot), its BuildRequires names and the binary
/// packages the builder looks for.
pub(crate) const PLAN_DRIVER: &str = r#"
import ast, json, os, subprocess, sys
pb, common_specs, release_specs, cfg, logdir, rpmdir, preq, mode, names_file = sys.argv[1:10]
sys.path.insert(0, pb)
from constants import constants
c = json.load(open(cfg))
# build.py's configdict: the common tree's build-config.json with the
# release's merged over it (its merge_dicts: dicts recursively, anything
# else replaced), then the make variables build.py reads from the environment
def merge_dicts(a, b):
    m = dict(a)
    for k, v in b.items():
        if isinstance(v, dict) and k in m and isinstance(m[k], dict):
            m[k] = merge_dicts(m[k], v)
        else:
            m[k] = v
    return m
common_dir = os.path.normpath(os.path.join(pb, "..", ".."))
common_cfg = os.path.join(common_dir, "build-config.json")
params = json.load(open(common_cfg)).get("photon-build-param", {}) if os.path.isfile(common_cfg) else {}
params = merge_dicts(params, c["photon-build-param"])
# build.py: PHOTON_SUBRELEASE over the config's photon-subrelease, which a
# release (4.0) may not have. A common tree whose build.py stops on an empty
# one cannot build: the store is off. Otherwise none is set, as there.
# (os.environ.get with the config as default: a set but empty one wins)
subrelease = os.environ.get("PHOTON_SUBRELEASE", params.get("photon-subrelease"))
subrelease = "" if subrelease is None else str(subrelease).strip()
if subrelease:
    params["photon-subrelease"] = subrelease
else:
    params.pop("photon-subrelease", None)
    try:
        stops = "photon-subrelease is empty" in open(os.path.join(common_dir, "build.py")).read()
    except Exception:
        stops = True
    if stops:
        # the make fails in build.py: nothing to plan, the store is off
        print("OFF photon-subrelease is empty, and this build.py stops on it")
        print("PLAN-OK 0")
        sys.exit(0)
# build.py set_default_value_of_config: the config's pkg-build-options
# joined onto <cwd>/common/data/ (string concatenation; the Makefile runs
# build.py in the common tree); process_env_build_params then replaces it
# by a non-empty PKG_BUILD_OPTIONS as given, read relative to that cwd
if "pkg-build-options" in params:
    params["pkg-build-options"] = common_dir + "/common/data/" + str(params["pkg-build-options"])
pre = dict(params)
for k, v in {"KAT_BUILD": "kat-build", "CANISTER_BUILD": "canister-build", "ACVP_BUILD": "acvp-build",
             "BUILD_SRC_RPM": "build-src-rpm", "BUILD_DBGINFO_RPM": "build-dbginfo-rpm", "RPMCHECK": "rpm-check-flag",
             "RESUME_BUILD": "resume-build", "REBUILD": "rebuild", "PKG_BUILD_OPTIONS": "pkg-build-options",
             "PACKAGE_REPO_URL": "package-repo-url", "PACKAGE_REPO_PATH": "package-repo-path",
             "PACKAGE_REPO_SNAPSHOT_FILE_URL": "package-repo-snapshot-file-url", "BOOTSTRAP_REPO_PATH": "bootstrap-repo-path",
             "TOOLCHAIN_BOOTSTRAP": "toolchain-bootstrap"}.items():
    if os.environ.get(k):
        params[v] = os.environ[k]
def on(v):
    return str(v).strip().lower() in ("1", "y", "yes", "t", "true", "on", "enable", "enable_stop_on_error")
# what the package store cannot key: it is turned off for this make. The
# builder tests rpm-check-flag by Python truth, and build.py stores any
# non-empty RPMCHECK it does not read as true as that string ("0" included):
# a set RPMCHECK, or a truthy flag, is check mode.
if os.environ.get("RPMCHECK") or params.get("rpm-check-flag", False):
    print("OFF rpm check mode")
for k, why in (("bootstrap-repo-path", "a bootstrap repository is enabled"), ("package-repo-path", "the published repository is a local path"),
               ("resume-build", "resume-build reuses half-built trees"), ("rebuild", "rebuild mode"), ("toolchain-bootstrap", "toolchain bootstrap mode")):
    if params.get(k) and str(params.get(k)).strip().lower() not in ("0", "false", "no", ""):
        print("OFF " + why)
# source and debuginfo RPMs: what every build writes besides its binary
# RPMs, so what an entry must hold. Read as build.py reads them: a
# non-empty make variable through CommandUtils.strtobool, else int() of the
# config value. A value build.py would fail on turns the store off.
def build_py_flag(env, key):
    v = os.environ.get(env)
    if v:
        s = v.lower()
        if s in ("y", "yes", "t", "true", "on", "1", "enable"):
            return 1
        if s in ("n", "no", "f", "false", "off", "0", "disable"):
            return 0
        raise ValueError(v)
    return int(pre[key])
try:
    dlist = pre.get("build-dbginfo-rpm-list", [])
    if not isinstance(dlist, list) or not all(isinstance(x, str) for x in dlist):
        raise ValueError("build-dbginfo-rpm-list")
    print("FLAGS %d %d %s" % (1 if build_py_flag("BUILD_SRC_RPM", "build-src-rpm") else 0,
                              1 if build_py_flag("BUILD_DBGINFO_RPM", "build-dbginfo-rpm") else 0,
                              json.dumps(dlist)))
except Exception:
    print("OFF the source/debuginfo switches cannot be read as build.py reads them")
# build.py drops the snapshot pin when SKIP_SNAPSHOT is set (int() != 0)
try:
    if int(os.environ.get("SKIP_SNAPSHOT", 0)) != 0:
        print("OFF snapshot enforcement is skipped (SKIP_SNAPSHOT)")
except Exception:
    print("OFF SKIP_SNAPSHOT cannot be read as build.py reads it")
if any(k.startswith("srp-signing") for k in params):
    print("OFF signing is configured (signing_* macros)")
for k in sorted(params):
    if k in ("poi-image", "target", "threads", "loglevel", "photon-subrelease", "start-scheduler-server", "pkg-build-options"):
        continue
    print("PARAM %s %s" % (k, json.dumps(params[k], sort_keys=True)))
# the package build options in effect, by content (the file build.py
# reads: see above; relative to the common tree, where build.py runs)
opt = params.get("pkg-build-options")
if opt is None:
    print("OFF the config names no pkg-build-options, which build.py requires")
if opt:
    optf = opt if os.path.isabs(opt) else os.path.join(common_dir, opt)
    try:
        print("OPTS " + json.dumps(json.load(open(optf)), sort_keys=True))
    except Exception:
        print("OFF the package build options file %s cannot be read" % opt)
constants.addSpecPath(common_specs)
constants.addSpecPath(release_specs)
os.makedirs(logdir, exist_ok=True)
constants.setLogPath(logdir)
constants.setLogLevel("error")
constants.setDist(params["photon-dist-tag"])
constants.setReleaseVersion(params["photon-release-version"])
if subrelease and hasattr(constants, "setSubreleaseVersion"):
    constants.setSubreleaseVersion(subrelease)
constants.setPhotonBranch(c["photon-branch"])
constants.setRpmPath(rpmdir)
constants.setRPMCheck(on(params.get("rpm-check-flag", False)))
constants.setKatBuild(on(params.get("kat-build", False)))
constants.setCanisterBuild(on(params.get("canister-build", False)))
constants.setAcvpBuild(on(params.get("acvp-build", False)))
if hasattr(constants, "setCompressionMacro") and params.get("compression-macro"):
    constants.setCompressionMacro(params["compression-macro"])
constants.extraPackagesList = list(params.get("extra-packages-list", []))
# the build numbers, as build.py takes them: `git rev-parse --short HEAD` in
# the common tree (the Makefile runs build.py there) and in the release tree,
# INPUT_PHOTON_BUILD_NUMBER over the latter
def short_head(d):
    try:
        return subprocess.run(["git", "rev-parse", "--short", "HEAD"], cwd=d, capture_output=True, text=True, check=True).stdout.strip() or None
    except Exception:
        return None
bn = os.environ.get("INPUT_PHOTON_BUILD_NUMBER") or short_head(os.path.dirname(os.path.abspath(release_specs)))
cbn = short_head(common_dir)
if bn and hasattr(constants, "setBuildNumber"):
    constants.setBuildNumber(bn)
if cbn and hasattr(constants, "setCommonBuildNumber"):
    constants.setCommonBuildNumber(cbn)
if hasattr(constants, "setPkgPreqPath"):
    if not preq:
        sys.exit("ERROR: the common tree has no common/data/builder-pkg-preq.json, which its package builder requires")
    constants.setPkgPreqPath(preq)
elif preq:
    constants.setReleasePkgPreqPath(preq)
try:
    constants.initialize()
except Exception as e:
    if subrelease:
        raise
    # a package builder that requires a subrelease, with none configured
    print("OFF the package builder cannot start without a subrelease (%s)" % e)
    print("PLAN-OK 0")
    sys.exit(0)
from SpecData import SPECS
from StringUtils import StringUtils
d = SPECS.getData()
names = [l.strip() for l in open(names_file) if l.strip()]
core = set(constants.listCoreToolChainPackages)
tcs = set(constants.listToolChainPackages)
for n in constants.listToolChainRPMsToInstall:
    print("TC " + ("coreutils-selinux" if n == "coreutils" else n))
# builder-pkg-preq.json's optional toolchain, with the rules that add to it
if preq and os.path.isfile(preq):
    pq = json.load(open(preq))
    try:
        sr = int(subrelease) if subrelease else None
    except ValueError:
        sr = None
        print("OFF photon-subrelease %r is not a number the toolchain rules can compare" % subrelease)
    opt = list(pq.get("defaults", pq).get("listOptionalToolChainRPMsToInstall", []))
    for rule in pq.get("rules", []):
        if rule.get("field") != "listOptionalToolChainRPMsToInstall":
            continue
        bounded = rule.get("minSubrelease") or rule.get("maxSubrelease")
        if bounded and sr is None:
            print("OFF a toolchain rule is bounded by subrelease, and there is none")
            continue
        if (rule.get("minSubrelease") and sr < rule["minSubrelease"]) or (rule.get("maxSubrelease") and sr > rule["maxSubrelease"]):
            continue
        opt += rule.get("packages", [])
    for n in opt:
        print("TC " + n)
def built(spec, ver):
    for r in d.getRPMPackages(spec, ver):
        a = d.getBuildArch(r, ver)
        if not os.path.isfile(os.path.join(rpmdir, a, f"{r}-{ver}.{a}.rpm")):
            return False
    return True
def nv(pkgs):
    out = []
    for pkg in pkgs:
        for base in d.getSpecNames(pkg):
            for v in d.getVersions(base):
                if f"{base}-{v}" not in out:
                    out.append(f"{base}-{v}")
    return out
order = []
if mode == "expand":
    from PackageBuildDataGenerator import PackageBuildDataGenerator
    # the toolchain steps first: each builds what of its list is not built
    for lst in (constants.listCoreToolChainPackages, constants.listToolChainPackages):
        for x in nv([n for n in lst if d.isRPMPackage(n)]):
            s, v = StringUtils.splitPackageNameAndVersion(x)
            if not built(s, v) and x not in order:
                order.append(x)
    # the image make (build.py's buildPackagesInJson / ForAllSpecs) leaves the
    # extra packages out; a pre-build `make <pkg>` builds its package even so
    if names[:1] == ["@image"]:
        names = names[1:]
        if names == ["@all"]:
            names = list(d.getListPackages())
        names = [n for n in names if n not in constants.extraPackagesList]
    _, _, srt = PackageBuildDataGenerator(logPath=logdir).getPackageBuildData(nv(names))
    for x in srt:
        if x not in order:
            order.append(x)
else:
    order = nv(names)
for x in order:
    s, v = StringUtils.splitPackageNameAndVersion(x)
    stage = "core" if s in core else ("toolchain" if s in tcs else "packages")
    strict = 1 if d.getStrictBRsForPkg(s, v) else 0
    extra = 1 if d.getExtraBuildRequiresForPackage(s, v) else 0
    sans = 1 if d.getExtraBuildRequiresSansSnapshotForPackage(s, v) else 0
    print(f"PLAN {s} {v} {0 if built(s, v) else 1} {stage} {strict} {extra} {sans} {d.getSpecFile(s, v)}")
    # what the sandbox installs besides the toolchain: BuildRequires, and the
    # ExtraBuildRequires (with or without the snapshot)
    for fld in (lambda o: o.buildRequires, lambda o: o.extraBuildRequires, lambda o: o.extraBuildRequiresSansSnapshot):
        for b in d._getSpecObjField(s, v, field=fld) or []:
            print(f"BR {s} {v} {b.package}")
    for r in d.getRPMPackages(s, v):
        print(f"RPM {s} {v} {r} {d.getBuildArch(r, v)}")
    if not built(s, v):
        # what its build declares it will put into the stage besides its
        # names: Provides (the parser's providedBy), Obsoletes, Supplements
        try:
            mine = set(d.getPackages(s, v))
            provided = [(getattr(c, "package", c), set(p)) for c, p in constants.providedBy.items()]
        except Exception:
            provided = None
            print(f"OUTX {s} {v}")
        for cap, provs in provided or []:
            if mine & provs:
                print(f"OUTP {s} {v} {cap}")
        try:
            text = open(d.getSpecFile(s, v), encoding="utf-8", errors="replace").read()
        except Exception:
            text = None
            print(f"OUTX {s} {v}")
        for line in (text or "").splitlines():
            hd, _, val = line.partition(":")
            tag = {"obsoletes": "OUTO", "supplements": "OUTS"}.get(hd.strip().lower())
            if not tag:
                continue
            for tok in val.replace(",", " ").split():
                if tok[0] in "<>=" or tok[0].isdigit():
                    continue
                if "%" in tok or "(" in tok:
                    print(f"OUTX {s} {v}")
                else:
                    print(f"{tag} {s} {v} {tok}")
# what the base sandbox installs besides the toolchain: the literal list
# PackageManager._createBuildImage passes, read from the builder's own
# source (not imported: it needs the docker module)
try:
    tree = ast.parse(open(os.path.join(pb, "PackageManager.py")).read())
    fn = [n for c in ast.walk(tree) if isinstance(c, ast.ClassDef) and c.name == "PackageManager"
          for n in c.body if isinstance(n, ast.FunctionDef) and n.name == "_createBuildImage"]
    base = None
    for node in (ast.walk(fn[0]) if fn else []):
        if isinstance(node, ast.keyword) and node.arg == "packagesToInstall" and isinstance(node.value, ast.List):
            base = [e.value for e in node.value.elts if isinstance(e, ast.Constant) and isinstance(e.value, str)]
            if len(base) != len(node.value.elts):
                base = None
    if base is None:
        print("OFF the base sandbox's install list cannot be read from PackageManager")
    for n in base or []:
        print("BASE " + n)
except Exception as e:
    print("OFF the base sandbox's install list cannot be read (%s)" % type(e).__name__)
# every macro the builder passes to rpmbuild (SpecData adds the KERNEL_* ones)
for k in sorted(constants.userDefinedMacros):
    print("MACRO %s %s" % (k, constants.userDefinedMacros[k]))
print("PLAN-OK %d" % len(order))
"#;

/// Parse the plan driver's output: the specs in build order, the toolchain
/// every sandbox installs, the builder's macros and parameters, and why the
/// store must stay off, if it must.
pub fn parse_plan(stdout: &str) -> Option<crate::pkgstore::PlanOut> {
    stdout.lines().find(|l| l.starts_with("PLAN-OK "))?;
    let mut out = crate::pkgstore::PlanOut::default();
    for l in stdout.lines() {
        let f: Vec<&str> = l.split(' ').collect();
        match f.first().copied() {
            Some("TC") if f.len() == 2 => out.tc.push(f[1].to_string()),
            Some("OFF") => out.off.push(f[1..].join(" ")),
            Some("FLAGS") if f.len() >= 4 => {
                out.flags = Some((f[1] == "1", f[2] == "1", serde_json::from_str(&f[3..].join(" ")).ok()?));
            }
            Some("PARAM") => out.params.push(f[1..].join(" ")),
            Some("OPTS") => out.opts = Some(f[1..].join(" ")),
            Some("BASE") if f.len() == 2 => out.base.push(f[1].to_string()),
            Some("MACRO") if f.len() >= 2 => {
                out.macros.insert(f[1].to_string(), f[2..].join(" "));
            }
            Some("PLAN") if f.len() >= 9 => out.plans.push(crate::pkgstore::SpecPlan {
                spec: f[1].into(),
                version: f[2].into(),
                unbuilt: f[3] == "1",
                stage: crate::pkgstore::Stage::parse(f[4]),
                strict: f[5] == "1",
                extra: f[6] == "1",
                sans: f[7] == "1",
                dir: Path::new(&f[8..].join(" ")).parent()?.to_path_buf(),
                brs: Vec::new(),
                rpms: Vec::new(),
                outs: Default::default(),
            }),
            Some(t @ ("OUTP" | "OUTO" | "OUTS")) if f.len() >= 4 => {
                let p = out.plans.iter_mut().rev().find(|p| p.spec == f[1] && p.version == f[2])?;
                let v = match t {
                    "OUTP" => &mut p.outs.provides,
                    "OUTO" => &mut p.outs.obsoletes,
                    _ => &mut p.outs.supplements,
                };
                v.push(f[3].to_string());
            }
            Some("OUTX") if f.len() >= 3 => {
                let p = out.plans.iter_mut().rev().find(|p| p.spec == f[1] && p.version == f[2])?;
                p.outs.unknown = true;
            }
            Some(t @ ("BR" | "RPM")) if f.len() >= 4 => {
                let p = out.plans.iter_mut().rev().find(|p| p.spec == f[1] && p.version == f[2])?;
                if t == "BR" {
                    p.brs.push(f[3].to_string());
                } else {
                    p.rpms.push((f[3].to_string(), f.get(4).copied().unwrap_or("x86_64").to_string()));
                }
            }
            _ => {}
        }
    }
    Some(out)
}

/// Run the plan driver (see PLAN_DRIVER) over the release tree and stage.
pub fn build_plan(
    inputs: &Inputs,
    release_specs: &Path,
    rpm_dir: &Path,
    names: &[String],
    expand: bool,
    log_dir: &Path,
) -> Result<crate::pkgstore::PlanOut, String> {
    if let Some(m) = inputs.missing() {
        return Err(format!("cannot run the package builder's spec parser: {m}"));
    }
    std::fs::create_dir_all(log_dir).map_err(|e| format!("{}: {e}", log_dir.display()))?;
    let names_file = log_dir.join("plan-names.txt");
    let text: String = names.iter().map(|r| format!("{r}\n")).collect();
    std::fs::write(&names_file, text).map_err(|e| format!("{}: {e}", names_file.display()))?;
    let args: Vec<OsString> = vec![
        "-c".into(),
        PLAN_DRIVER.into(),
        inputs.package_builder.clone().into(),
        inputs.common_specs.clone().into(),
        release_specs.into(),
        inputs.build_config.clone().into(),
        log_dir.into(),
        rpm_dir.into(),
        preq_arg(inputs, release_specs),
        (if expand { "expand" } else { "describe" }).into(),
        names_file.into(),
    ];
    let out = crate::builder::python_command_with(&inputs.package_builder, &args, &[log_dir.to_path_buf()], &mut |l| eprintln!("{l}"))?
        .output()
        .map_err(|e| format!("running python3: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    match (out.status.success(), parse_plan(&stdout)) {
        (true, Some(p)) => Ok(p),
        _ => Err(builder_error(&stdout, &stderr)),
    }
}

/// A spec an already-built package needs at runtime whose RPMs are missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unbuilt {
    /// The spec's name, which is also its `make` target.
    pub spec: String,
    /// version-release.dist, as SpecData names it
    pub version: String,
    /// The first already-built package found requiring it, with its version.
    pub needed_by: String,
    /// Every build sandbox installs one of its packages (rpm, for one).
    pub toolchain: bool,
}

/// Parse the dependency driver's output.
pub fn parse_unbuilt(stdout: &str) -> Option<Vec<Unbuilt>> {
    stdout.lines().find(|l| l.starts_with("DEPS-OK "))?;
    let toolchain: Vec<&str> = stdout.lines().filter_map(|l| l.strip_prefix("TOOLCHAIN ")).map(str::trim).collect();
    Some(
        stdout
            .lines()
            .filter_map(|l| {
                let mut f = l.strip_prefix("UNBUILT ")?.split_whitespace();
                let (spec, version, needed_by) = (f.next()?, f.next()?, f.next()?);
                f.next().is_none().then(|| Unbuilt {
                    spec: spec.into(),
                    version: version.into(),
                    needed_by: needed_by.into(),
                    toolchain: toolchain.contains(&spec),
                })
            })
            .collect(),
    )
}

/// The specs whose RPMs are missing from `rpm_dir` although an already-built
/// package reachable from `roots` or the package lists `lists` requires them
/// at runtime, resolved by the package builder's SpecData over the common
/// SPECS and `release_specs`. The builder itself never builds these (see
/// DEPS_DRIVER).
pub fn unbuilt_runtime_deps(
    inputs: &Inputs,
    release_specs: &Path,
    rpm_dir: &Path,
    roots: &[String],
    lists: &[PathBuf],
    log_dir: &Path,
) -> Result<Vec<Unbuilt>, String> {
    if let Some(m) = inputs.missing() {
        return Err(format!("cannot run the package builder's spec parser: {m}"));
    }
    for p in lists {
        if !p.is_file() {
            return Err(format!("package list {} does not exist", p.display()));
        }
    }
    std::fs::create_dir_all(log_dir).map_err(|e| format!("{}: {e}", log_dir.display()))?;
    let roots_file = log_dir.join("runtime-roots.txt");
    let text: String = roots.iter().map(|r| format!("{r}\n")).collect();
    std::fs::write(&roots_file, text).map_err(|e| format!("{}: {e}", roots_file.display()))?;
    let mut args: Vec<OsString> = vec![
        "-c".into(),
        DEPS_DRIVER.into(),
        inputs.package_builder.clone().into(),
        inputs.common_specs.clone().into(),
        release_specs.into(),
        inputs.build_config.clone().into(),
        log_dir.into(),
        rpm_dir.into(),
        roots_file.clone().into(),
        preq_arg(inputs, release_specs),
    ];
    args.extend(lists.iter().map(|l| l.clone().into_os_string()));
    // the driver logs into log_dir: the one directory it may write
    let out = crate::builder::python_command_with(&inputs.package_builder, &args, &[log_dir.to_path_buf()], &mut |l| eprintln!("{l}"))?
        .output()
        .map_err(|e| format!("running python3: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    match (out.status.success(), parse_unbuilt(&stdout)) {
        (true, Some(u)) => Ok(u),
        _ => Err(builder_error(&stdout, &stderr)),
    }
}

/// The builder-pkg-preq.json the package builder reads, passed to the drivers
/// by path (so the builder container mounts it), or "" if there is none: the
/// common tree's common/data/builder-pkg-preq.json, where build.py takes it
/// from since common ead463e6c5, else the release's data/builder-pkg-preq.json
/// beside `release_specs`, where the older package builder took it from.
fn preq_arg(inputs: &Inputs, release_specs: &Path) -> OsString {
    let common = inputs.package_builder.parent().and_then(Path::parent).map(|c| c.join("common/data/builder-pkg-preq.json"));
    let release = release_specs.parent().map(|r| r.join("data/builder-pkg-preq.json"));
    match (common, release) {
        (Some(p), _) if p.is_file() => p.into_os_string(),
        (_, Some(p)) if p.is_file() => p.into_os_string(),
        _ => OsString::new(),
    }
}

/// Where the pieces of a build root are.
pub struct Inputs {
    /// common/support/package-builder
    pub package_builder: PathBuf,
    /// common/SPECS
    pub common_specs: PathBuf,
    /// <release>/build-config.json
    pub build_config: PathBuf,
}

impl Inputs {
    pub fn from_build_root(build_root: &Path, common: &str, release: &str) -> Inputs {
        let c = build_root.join(common);
        Inputs {
            package_builder: c.join("support/package-builder"),
            common_specs: c.join("SPECS"),
            build_config: build_root.join(release).join("build-config.json"),
        }
    }

    /// The package builder and common SPECS of `common` (a checked-out common
    /// tree), with the release's `build_config`.
    pub fn from_trees(common: &Path, build_config: PathBuf) -> Inputs {
        Inputs {
            package_builder: common.join("support/package-builder"),
            common_specs: common.join("SPECS"),
            build_config,
        }
    }

    /// What is missing to run the check, if anything.
    pub fn missing(&self) -> Option<String> {
        for p in [
            self.package_builder.join("SpecData.py"),
            self.common_specs.clone(),
            self.build_config.clone(),
        ] {
            if !p.exists() {
                return Some(format!("{} does not exist", p.display()));
            }
        }
        None
    }
}

/// Parse `release_specs` with the package builder's SpecData, then run the
/// spec checker over `changed` (absolute spec paths) exactly as build.py's
/// check_spec_files does before every build. Ok with the number of specs
/// parsed; Err with the builder's or the checker's own words.
pub fn check(
    inputs: &Inputs,
    release_specs: &Path,
    changed: &[PathBuf],
    log_dir: &Path,
) -> Result<(usize, Vec<String>), String> {
    if let Some(m) = inputs.missing() {
        return Err(format!("cannot run the package builder's spec parser: {m}"));
    }
    if !release_specs.is_dir() {
        return Err(format!("{} is not a directory", release_specs.display()));
    }
    std::fs::create_dir_all(log_dir).map_err(|e| format!("{}: {e}", log_dir.display()))?;
    let list = log_dir.join("changed-specs.txt");
    let text: String = changed
        .iter()
        .map(|p| format!("{}\n", p.display()))
        .collect();
    std::fs::write(&list, text).map_err(|e| format!("{}: {e}", list.display()))?;
    let args: Vec<OsString> = vec![
        "-c".into(),
        DRIVER.into(),
        inputs.package_builder.clone().into(),
        inputs.common_specs.clone().into(),
        release_specs.into(),
        inputs.build_config.clone().into(),
        log_dir.into(),
        list.clone().into(),
        preq_arg(inputs, release_specs),
    ];
    // SpecData resolves some paths relative to its own directory
    // the driver logs into log_dir: the one directory it may write
    let out = crate::builder::python_command_with(&inputs.package_builder, &args, &[log_dir.to_path_buf()], &mut |l| eprintln!("{l}"))?
        .output()
        .map_err(|e| format!("running python3: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stdout.contains("SPECCHECK-FAILED") {
        return Err(checker_errors(&format!("{stdout}\n{stderr}")));
    }
    if out.status.success() && stdout.contains("SPECCHECK-OK") {
        if let Some(n) = stdout
            .lines()
            .find_map(|l| l.strip_prefix("SPECDATA-OK "))
            .and_then(|n| n.trim().parse::<usize>().ok())
        {
            return Ok((n, checker_warnings(&format!("{stdout}\n{stderr}"))));
        }
    }
    Err(builder_error(&stdout, &stderr))
}

/// The head of a spec checker command line that checks as build.py does: a
/// checker with the parse matrix (#25) is told its findings are warnings,
/// because build.py's call makes them warnings; an older checker has no such
/// option and is called as before.
pub fn checker_argv(checker: &Path) -> Vec<OsString> {
    let mut v: Vec<OsString> = vec![checker.into()];
    if std::fs::read_to_string(checker).map(|t| t.contains("\"--parse-matrix\"")).unwrap_or(false) {
        v.extend(["--parse-matrix".into(), "warn".into()]);
    }
    v
}

/// The spec checker's advisory lines ("WARNING in <spec>: ..."): findings a
/// build does not stop for, such as a broken branch of a build toggle the
/// build does not use. Reported, never a refusal.
pub fn checker_warnings(out: &str) -> Vec<String> {
    let mut v: Vec<String> = out.lines().map(str::trim).filter(|l| l.starts_with("WARNING in ")).map(str::to_string).collect();
    v.dedup();
    v
}

/// The spec checker's own error lines ("ERROR in <spec>: ...").
pub fn checker_errors(stdout: &str) -> String {
    let errs: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("ERROR in ") || l.starts_with("--- List of errors"))
        .collect();
    if errs.is_empty() {
        "the spec checker failed (build.py's check_spec_files would stop the build)".into()
    } else {
        format!("the spec checker refuses it: {}", errs.join(" | "))
    }
}

/// The line that says what went wrong: the exception message at the end of
/// the traceback, or the last non-empty line when there is none.
pub fn builder_error(stdout: &str, stderr: &str) -> String {
    let all: Vec<&str> = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    all.iter()
        .rev()
        .find(|l| l.starts_with("Exception:") || l.contains("Error:") || l.contains("ERROR"))
        .or(all.last())
        .map(|l| l.to_string())
        .unwrap_or_else(|| "the spec parser failed without a message".into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_plan_output_carries_macros_params_the_optional_toolchain_and_off_reasons() {
        let out = "OFF rpm check mode\nPARAM build-dbginfo-rpm true\nTC gcc\nTC opt-tool\n\
PLAN sysdig 0.1-2.ph5 1 packages 0 0 0 /t/SPECS/sysdig/sysdig.spec\nBR sysdig 0.1-2.ph5 linux-devel\n\
RPM sysdig 0.1-2.ph5 sysdig x86_64\nMACRO KERNEL_RELEASE 2.ph5\nMACRO _binary_payload w19.zstdio\nPLAN-OK 1\n";
        let p = parse_plan(out).unwrap();
        assert_eq!(p.off, vec!["rpm check mode"]);
        assert_eq!(p.tc, vec!["gcc", "opt-tool"]);
        assert_eq!(p.params, vec!["build-dbginfo-rpm true"]);
        assert_eq!(p.macros.get("KERNEL_RELEASE").map(String::as_str), Some("2.ph5"));
        assert_eq!(p.plans[0].brs, vec!["linux-devel"]);
        assert_eq!(p.plans[0].dir, Path::new("/t/SPECS/sysdig"));
        assert!(parse_plan("PLAN x 1 1 packages 0 0 0 /a/b.spec\n").is_none(), "no PLAN-OK: no plan");
    }

    use super::*;
    use std::process::Command;

    #[test]
    fn the_checker_is_called_as_build_py_calls_it() {
        let d = crate::safepath::test_base().join(format!("shk-checker-argv-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let new = d.join("new.py");
        std::fs::write(&new, "parser.add_argument(\n    \"--parse-matrix\",\n").unwrap();
        let old = d.join("old.py");
        std::fs::write(&old, "parser.add_argument(\"--mainline\")\n").unwrap();
        assert_eq!(checker_argv(&new), vec![OsString::from(&new), "--parse-matrix".into(), "warn".into()]);
        assert_eq!(checker_argv(&old), vec![OsString::from(&old)], "an older checker would refuse the option");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn advisory_lines_are_kept_apart_from_errors() {
        // the checker's own output for systemd's broken STIG branch in warn mode
        let out = "Checking spec file: /t/SPECS/systemd/systemd.spec\n--- List of warnings in /t/SPECS/systemd/systemd.spec ---\n\n --- Build toggle parse matrix findings ---\n\
                   WARNING in /t/SPECS/systemd/systemd.spec: build toggle STIG_HARDEN is declared but unreachable\n\
                   WARNING in /t/SPECS/systemd/systemd.spec: rpmspec failed for cell [STIG_HARDEN=1]\nerror: patch 4 defined multiple times\n";
        let w = checker_warnings(out);
        assert_eq!(w.len(), 2);
        assert!(w[1].ends_with("cell [STIG_HARDEN=1]"));
        assert_eq!(checker_errors(out), "the spec checker failed (build.py's check_spec_files would stop the build)", "a warning is not an error");
    }

    #[test]
    fn the_builders_exception_is_what_is_reported() {
        let stderr = "Traceback (most recent call last):\n  File \"x\", line 1\n    raise Exception(...)\nException: ERROR: What package provides /usr/bin/tar ? Used in 'dovecot' spec.\n";
        assert_eq!(
            builder_error("", stderr),
            "Exception: ERROR: What package provides /usr/bin/tar ? Used in 'dovecot' spec."
        );
        assert_eq!(builder_error("", ""), "the spec parser failed without a message");
    }

    #[test]
    fn the_preq_file_is_taken_where_the_package_builder_reads_it() {
        let t = crate::safepath::test_base().join(format!("shk-specdata-preq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let (common, release) = (t.join("common"), t.join("5.0"));
        std::fs::create_dir_all(common.join("support/package-builder")).unwrap();
        std::fs::create_dir_all(release.join("SPECS")).unwrap();
        let i = Inputs::from_trees(&common, release.join("build-config.json"));
        let specs = release.join("SPECS");
        assert_eq!(preq_arg(&i, &specs), OsString::new(), "neither exists");
        let old = release.join("data/builder-pkg-preq.json");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, "{}").unwrap();
        assert_eq!(preq_arg(&i, &specs), OsString::from(&old), "an older common: the release's file");
        let new = common.join("common/data/builder-pkg-preq.json");
        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        std::fs::write(&new, "{}").unwrap();
        assert_eq!(preq_arg(&i, &specs), OsString::from(&new), "common since ead463e6c5: its own file, as build.py");
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn a_build_root_without_the_package_builder_is_an_error_not_a_pass() {
        let t = crate::safepath::test_base().join(format!("shk-specdata-{}", std::process::id()));
        let _ = std::fs::create_dir_all(t.join("SPECS"));
        let i = Inputs::from_build_root(&t, "common", "5.0");
        let r = check(&i, &t.join("SPECS"), &[], &t.join("logs"));
        assert!(r.unwrap_err().contains("cannot run the package builder's spec parser"));
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn the_dependency_drivers_lines_are_read_only_after_it_finished() {
        let out = "UNBUILT docker 29.8.0-3.ph5 minimal-5.0-9.ph5\nDEPS-OK 12\n";
        assert_eq!(
            parse_unbuilt(out).unwrap(),
            vec![Unbuilt {
                spec: "docker".into(),
                version: "29.8.0-3.ph5".into(),
                needed_by: "minimal-5.0-9.ph5".into(),
                toolchain: false,
            }]
        );
        assert!(parse_unbuilt("UNBUILT docker 29.8.0-3.ph5 minimal-5.0-9.ph5\n").is_none());
        assert!(parse_unbuilt("UNBUILT a b c d\nDEPS-OK 1\n").unwrap().is_empty());
        let tc = parse_unbuilt("UNBUILT systemd v x\nUNBUILT rpm v y\nTOOLCHAIN rpm\nDEPS-OK 2\n").unwrap();
        assert_eq!(tc.iter().map(|u| (u.spec.as_str(), u.toolchain)).collect::<Vec<_>>(), vec![("systemd", false), ("rpm", true)]);
    }

    /// Against the real gate build root and 5.0: with no RPM at all, the extra
    /// root itself is named, because no package list builds it (aide reaches
    /// the media only through the installer's STIG set); with only minimal's
    /// RPMs in the stage, the requirements of the already-built minimal are
    /// named (docker among them, the gate-70 failure) and minimal is not.
    /// Live: a real build root and gate repository (SHARUKHAN_LIVE_BUILD_ROOT,
    /// SHARUKHAN_LIVE_REPO); `cargo test live_ -- --ignored`.
    /// `git archive 5.0 <paths> | tar -x -C <dir>` without a shell: two
    /// processes and a pipe, the repository and the directory passed as
    /// arguments, so neither is ever parsed as shell text.
    fn extract_specs(repo: &Path, dir: &Path, paths: &[&str]) {
        use std::process::Stdio;
        let mut git = Command::new("git")
            .arg("--git-dir")
            .arg(repo)
            .args(["archive", "5.0"])
            .args(paths)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let tar = Command::new("tar")
            .arg("-x")
            .arg("-C")
            .arg(dir)
            .args(["--exclude=*.patch", "--exclude=*.tar.*", "--exclude=*.tgz", "--exclude=*.zip"])
            .stdin(git.stdout.take().unwrap())
            .status()
            .unwrap();
        assert!(git.wait().unwrap().success() && tar.success());
    }

    #[test]
    #[ignore = "live: needs SHARUKHAN_LIVE_BUILD_ROOT and SHARUKHAN_LIVE_REPO"]
    fn live_an_already_built_packages_unbuilt_requirement_is_named() {
        let root_env = crate::safepath::env_path("SHARUKHAN_LIVE_BUILD_ROOT").unwrap_or_else(|e| panic!("{e}")).expect("SHARUKHAN_LIVE_BUILD_ROOT=<build root with common and the release>").to_string_lossy().into_owned();
        let repo_env = crate::safepath::env_path("SHARUKHAN_LIVE_REPO").unwrap_or_else(|e| panic!("{e}")).expect("SHARUKHAN_LIVE_REPO=<gate repository>").to_string_lossy().into_owned();
        let (root, repo) = (Path::new(&root_env), Path::new(&repo_env));
        let i = Inputs::from_build_root(root, "common", "5.0");
        assert!(i.missing().is_none() && repo.is_dir(), "{} or {} is incomplete: {:?}", root.display(), repo.display(), i.missing());
        let t = crate::safepath::test_base().join(format!("shk-specdeps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(&t).unwrap();
        extract_specs(repo, &t, &["SPECS", "data"]);
        let spec = std::fs::read_to_string(t.join("SPECS/minimal/minimal.spec")).unwrap();
        let v = crate::specresolve::field(&spec, "Version:").unwrap();
        let r = crate::specresolve::field(&spec, "Release:").unwrap();
        let r = r.trim_end_matches("%{?dist}");
        let cfg: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&i.build_config).unwrap()).unwrap();
        let dist = cfg["photon-build-param"]["photon-dist-tag"].as_str().unwrap();
        let arch = std::env::consts::ARCH;
        let rpms = t.join("RPMS");
        std::fs::create_dir_all(rpms.join(arch)).unwrap();
        let roots = vec!["minimal".to_string()];
        let logs = t.join("logs");
        let root_only = unbuilt_runtime_deps(&i, &t.join("SPECS"), &rpms, &roots, &[], &logs).unwrap();
        assert_eq!(root_only.len(), 1, "{root_only:?}");
        assert_eq!(root_only[0].spec, "minimal");
        assert_eq!(root_only[0].needed_by, "minimal(root)");
        std::fs::write(rpms.join(arch).join(format!("minimal-{v}-{r}{dist}.{arch}.rpm")), "").unwrap();
        let some = unbuilt_runtime_deps(&i, &t.join("SPECS"), &rpms, &roots, &[], &logs).unwrap();
        let docker = some.iter().find(|u| u.spec == "docker").unwrap_or_else(|| panic!("{some:?}"));
        assert_eq!(docker.needed_by, format!("minimal-{v}-{r}{dist}"));
        assert!(!some.iter().any(|u| u.spec == "minimal"), "{some:?}");
        // rpm-build is in builder-pkg-preq.json's sandbox toolchain list
        let rpm = some.iter().find(|u| u.spec == "rpm").unwrap_or_else(|| panic!("{some:?}"));
        assert!(rpm.toolchain, "{rpm:?}");
        let bad = unbuilt_runtime_deps(&i, &t.join("SPECS"), &rpms, &["zz-no-such".into()], &[], &logs)
            .unwrap_err();
        assert!(bad.contains("zz-no-such is listed for the image but no spec builds it"), "{bad}");
        let _ = std::fs::remove_dir_all(&t);
    }

    /// Against the real gate build root and the gate repository's 5.0, when
    /// this host has them: the 5.0 specs plus a probe parse, and the probe
    /// requiring a path no spec provides fails with the builder's own words -
    /// the gate-49 failure, reproduced.
    /// Live: a real build root and gate repository (SHARUKHAN_LIVE_BUILD_ROOT,
    /// SHARUKHAN_LIVE_REPO); `cargo test live_ -- --ignored`.
    #[test]
    #[ignore = "live: needs SHARUKHAN_LIVE_BUILD_ROOT and SHARUKHAN_LIVE_REPO"]
    fn live_the_real_parser_refuses_a_requirement_no_spec_provides() {
        let root_env = crate::safepath::env_path("SHARUKHAN_LIVE_BUILD_ROOT").unwrap_or_else(|e| panic!("{e}")).expect("SHARUKHAN_LIVE_BUILD_ROOT=<build root with common and the release>").to_string_lossy().into_owned();
        let repo_env = crate::safepath::env_path("SHARUKHAN_LIVE_REPO").unwrap_or_else(|e| panic!("{e}")).expect("SHARUKHAN_LIVE_REPO=<gate repository>").to_string_lossy().into_owned();
        let (root, repo) = (Path::new(&root_env), Path::new(&repo_env));
        let i = Inputs::from_build_root(root, "common", "5.0");
        assert!(i.missing().is_none() && repo.is_dir(), "{} or {} is incomplete: {:?}", root.display(), repo.display(), i.missing());
        let t = crate::safepath::test_base().join(format!("shk-specdata-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(&t).unwrap();
        // the spec side of 5.0: everything but patches and archives
        extract_specs(repo, &t, &["SPECS"]);
        let specs = t.join("SPECS/zz-probe");
        std::fs::create_dir_all(&specs).unwrap();
        let spec = |req: &str| {
            format!(
                "Summary: probe\nName: zz-probe\nVersion: 1\nRelease: 1%{{?dist}}\nLicense: MIT\nGroup: x\nVendor: x\nDistribution: x\nURL: http://x\n{req}\n%description\nprobe\n%files\n%changelog\n* Sat Oct 03 2026 x <x@x> 1-1\n- probe\n"
            )
        };
        let logs = t.join("logs");
        std::fs::write(specs.join("zz-probe.spec"), spec("Requires: (tar or toybox)")).unwrap();
        let ok = check(&i, &t.join("SPECS"), &[], &logs);
        assert!(ok.is_ok(), "{ok:?}");
        std::fs::write(
            specs.join("zz-probe.spec"),
            spec("Requires: /usr/bin/zz-no-such-file"),
        )
        .unwrap();
        let bad = check(&i, &t.join("SPECS"), &[], &logs).unwrap_err();
        assert!(
            bad.contains("What package provides /usr/bin/zz-no-such-file"),
            "{bad}"
        );
        // the checker: a real 5.0 spec passes it; one whose license the
        // checker cannot validate stops the build exactly as build.py would
        std::fs::write(specs.join("zz-probe.spec"), spec("Requires: bash")).unwrap();
        let bash = t.join("SPECS/bash/bash.spec");
        let ok = check(&i, &t.join("SPECS"), &[bash], &logs);
        assert!(ok.is_ok(), "{ok:?}");
        let lic = t.join("SPECS/bash/license.txt");
        let text = std::fs::read_to_string(&lic).unwrap_or_default();
        let bad_lic = if text.contains("License:") {
            std::fs::write(&lic, "License: ZZ-Not-A-License-Key\n").unwrap();
            true
        } else {
            false
        };
        if bad_lic {
            let bad = check(&i, &t.join("SPECS"), &[t.join("SPECS/bash/bash.spec")], &logs)
                .unwrap_err();
            assert!(bad.contains("ZZ-Not-A-License-Key"), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&t);
    }
}
