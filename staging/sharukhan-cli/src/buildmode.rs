//! Build mode: one parameterised cascade in place of five drifting scripts.
//!
//! `runPh4.sh`, `runPh5_normal.sh`, `runPh5_pinned90.sh`, `runPh5_pinned91.sh`
//! and `runPh6.sh` are the same build with different accretions. Their fixups
//! diverge in a way that is not a decision:
//!
//! | fixup | Ph4 | Ph5n | Ph5p90 | Ph5p91 | Ph6 |
//! |---|---|---|---|---|---|
//! | openjdk / python3 / sssd | y | y | y | y | y |
//! | libcap stale-RPM | - | y | y | y | y |
//! | rpm 6.x removal | - | y | y | y | - |
//! | run-in-chroot fd 255 | - | y | y | - | - |
//! | createrepo_c repair | - | y | - | - | y |
//!
//! Every one of those is a property of the HOST or the TREE, not of the
//! release: `run-in-chroot.sh` closing fd 255 breaks a 4.0 build exactly as it
//! breaks a 5.0 one. The table is a record of which file someone was editing
//! that day.
//!
//! So a phase here never asks "which release is this". It asks "is the thing I
//! fix present on this host, in this tree" - and says so when the answer is no.
//! That is the property that stops the table above from growing back.
//!
//! The axes that genuinely vary are two: release (4.0|5.0|6.0) and subrelease
//! (mainline|90|91). `pinned90` and `pinned91` already differ only in a
//! variable.

use std::fmt;
use std::path::PathBuf;

/// Which tree a modification applies to.
///
/// The distinction is the whole reason this module exists. Photon keeps
/// per-release SPECS on `5.0`/`4.0`/`6.0` and shared build tooling on `common`,
/// and those histories never meet - `common` has no `SPECS/`, `5.0` has no
/// `support/package-builder/`. The variant-patch mechanism diffs
/// `origin/<release>..branch` and applies to `SPECS`, so it cannot carry a
/// change to the package builder at all. That is why the sans-snapshot fix
/// reaches a build only as a file that happens to be on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tree {
    Release,
    Common,
}

impl Tree {
    pub fn as_str(&self) -> &'static str {
        match self {
            Tree::Release => "release",
            Tree::Common => "common",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subrelease {
    Mainline,
    Pinned(u32),
}

impl fmt::Display for Subrelease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Subrelease::Mainline => write!(f, "mainline"),
            Subrelease::Pinned(n) => write!(f, "{n}"),
        }
    }
}

/// `make image IMG_NAME=<this>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImgType {
    Iso,
    MinimalIso,
    BasicIso,
    RtIso,
}

impl ImgType {
    pub fn parse(s: &str) -> Result<Self, String> {
        Ok(match s {
            "iso" => ImgType::Iso,
            "minimal-iso" => ImgType::MinimalIso,
            "basic-iso" => ImgType::BasicIso,
            "rt-iso" => ImgType::RtIso,
            other => {
                return Err(format!(
                    "unsupported image type '{other}'; valid: iso (full), \
                     minimal-iso, basic-iso, rt-iso"
                ))
            }
        })
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            ImgType::Iso => "iso",
            ImgType::MinimalIso => "minimal-iso",
            ImgType::BasicIso => "basic-iso",
            ImgType::RtIso => "rt-iso",
        }
    }
}

/// The canister modes runPh5 accepts. `equivalent-a`/`-b` are the two phases of
/// a locally built canister and both require the NEVR it will carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanisterMode {
    Prebuilt,
    Build,
    Acvp,
    Kat,
    EquivalentA,
    EquivalentB,
}

impl CanisterMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        Ok(match s {
            "prebuilt" => CanisterMode::Prebuilt,
            "build" => CanisterMode::Build,
            "acvp" => CanisterMode::Acvp,
            "kat" => CanisterMode::Kat,
            "equivalent-a" => CanisterMode::EquivalentA,
            "equivalent-b" => CanisterMode::EquivalentB,
            other => {
                return Err(format!(
                    "unsupported canister mode '{other}'; valid: prebuilt \
                     (default), build, acvp, kat, equivalent-a, equivalent-b"
                ))
            }
        })
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            CanisterMode::Prebuilt => "prebuilt",
            CanisterMode::Build => "build",
            CanisterMode::Acvp => "acvp",
            CanisterMode::Kat => "kat",
            CanisterMode::EquivalentA => "equivalent-a",
            CanisterMode::EquivalentB => "equivalent-b",
        }
    }
    /// Phase A creates a canister and phase B links it; both have to be told
    /// which NEVR, because neither can derive it from a tree that has not been
    /// patched yet.
    pub fn needs_nevr(&self) -> bool {
        matches!(self, CanisterMode::EquivalentA | CanisterMode::EquivalentB)
    }
    /// `make linux` for phase A - one package, not an image. Phase A exists to
    /// produce `linux-fips-canister-<nevr>`, and building 700 packages to get
    /// it would be hours wasted.
    pub fn make_target(&self) -> &'static str {
        match self {
            CanisterMode::EquivalentA => "linux",
            _ => "image",
        }
    }
}

/// A modification sharukhan OWNS, compiled into the binary.
///
/// These are test-only: they have no destination in vmware/photon and are not
/// waiting on anyone's review. `canister_equivalent` exists so a kernel with no
/// published canister can be covered at all; upstream has no reason to carry a
/// switch whose only consumer is this harness. Keeping them here rather than on
/// a branch is what makes the tool monolithic - a fresh clone of
/// photonos-scripts can build an equivalent-canister ISO with no other
/// repository checked out at any particular revision.
///
/// They apply AFTER the variant patch, because they build on what the
/// upstream-bound PRs change. The variant patches carry only work that is
/// genuinely destined upstream; nothing test-only leaks into a PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Embedded {
    /// linux/linux-esx: make the linked canister version selectable, so a
    /// build can link one built from the kernel under test.
    CanisterEquivalent,
    /// package-builder: let a sans-snapshot BuildRequires resolve against the
    /// local repo, without which phase B cannot find the canister phase A just
    /// built.
    SansSnapshotLocalCanister,
}

impl Embedded {
    pub fn as_str(&self) -> &'static str {
        match self {
            Embedded::CanisterEquivalent => "canister-equivalent",
            Embedded::SansSnapshotLocalCanister => "sans-snapshot-local-canister",
        }
    }
    pub fn tree(&self) -> Tree {
        match self {
            Embedded::CanisterEquivalent => Tree::Release,
            Embedded::SansSnapshotLocalCanister => Tree::Common,
        }
    }
    /// The patch text, compiled in. No file to go missing, no branch to be on
    /// the wrong revision.
    pub fn patch(&self) -> &'static str {
        match self {
            Embedded::CanisterEquivalent => include_str!("embedded/canister-equivalent.patch"),
            Embedded::SansSnapshotLocalCanister => {
                include_str!("embedded/sans-snapshot-local-canister.patch")
            }
        }
    }
    /// Which canister modes need it. `prebuilt` links the published canister
    /// and needs neither, so a normal build is untouched by any of this.
    pub fn needed_for(mode: CanisterMode) -> Vec<Embedded> {
        match mode {
            CanisterMode::EquivalentA | CanisterMode::EquivalentB => {
                vec![
                    Embedded::CanisterEquivalent,
                    Embedded::SansSnapshotLocalCanister,
                ]
            }
            _ => vec![],
        }
    }
}

/// A tree modification applied before `make`, as data rather than as another
/// branch in a shell script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Injection {
    /// Apply a patch to one of the two trees. `Tree::Common` is the case the
    /// old mechanism could not express at all.
    TreePatch { tree: Tree, patch: PathBuf },
    /// A modification compiled into sharukhan itself.
    Embed(Embedded),
    /// Pin `photon-subrelease` in the build config - the pinned90/91 behaviour,
    /// which was a whole separate script per value.
    PinSubrelease(u32),
    /// Canister macros into `pkg-build-options`.
    PkgBuildOptions {
        mode: CanisterMode,
        nevr: Option<String>,
    },
    /// One of the host workarounds. Each carries its own precondition.
    SpecFixup(Fixup),
    /// Build Hyper-V guest support into a kernel flavour's config.
    ///
    /// `arch` is a plain string rather than a typed arch so this layer does not
    /// depend on the remaster module: the injection describes WHAT to change,
    /// and the executor decides how.
    KernelConfig { arch: String, flavour: String },
    /// Run a derived kernel wrapper's pin script (`sharukhan wrapper derive`)
    /// in the release tree: it turns the 5.0 kernel specs into the profile's
    /// kernel and, for a canister build, enables the profile's FIPS series.
    /// The same text the wrapper itself sources, so the two cannot drift.
    KernelPins { kernel: String, script: String },
    /// Make the resulting kernel distinguishable by NEVR. A config change with
    /// no Release change produces an RPM that rpm considers identical to the
    /// stock one, which breaks the repo metadata, the predicted names and the
    /// verify oracle all at once.
    ReleaseBump { flavour: String },
}

/// The workarounds the five scripts accumulated. Named after what they fix, so
/// a skipped one says something useful.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fixup {
    /// openjdk needs `--build` under WSL2 or configure misdetects the host.
    OpenJdkWsl2,
    /// python3 PGO training runs test_generators, which hangs on WSL2.
    Python3PgoTestGenerators,
    /// sssd's parallel %make_install races with itself.
    SssdSerialMakeInstall,
    /// run-in-chroot.sh closes fd 255, which is bash's own terminal fd.
    RunInChrootFd255,
    /// Consecutive blank lines make Photon's spec checker fail.
    SpecBlankLines,
    /// PackageBuilder collects each build's installed set ("Listing final
    /// build inputs") but logs it only at debug; the package store needs
    /// it at the default info level. Logging only.
    PackageBuilderInputsAtInfo,
}

impl Fixup {
    pub fn as_str(&self) -> &'static str {
        match self {
            Fixup::OpenJdkWsl2 => "openjdk-wsl2-build-flag",
            Fixup::Python3PgoTestGenerators => "python3-pgo-test-generators",
            Fixup::SssdSerialMakeInstall => "sssd-serial-make-install",
            Fixup::RunInChrootFd255 => "run-in-chroot-fd-255",
            Fixup::SpecBlankLines => "spec-consecutive-blank-lines",
            Fixup::PackageBuilderInputsAtInfo => "package-builder-inputs-at-info",
        }
    }
    /// Which tree it edits. `RunInChrootFd255` is in the package builder, so it
    /// is a `common` edit - the same class as the sans-snapshot fix, and
    /// another thing the release-tree patch mechanism could never have carried.
    pub fn tree(&self) -> Tree {
        match self {
            Fixup::RunInChrootFd255 | Fixup::PackageBuilderInputsAtInfo => Tree::Common,
            _ => Tree::Release,
        }
    }
}

/// Everything a build needs, resolved once, before anything is touched.
#[derive(Debug, Clone)]
pub struct BuildSpec {
    pub base_dir: PathBuf,
    pub common_branch: String,
    pub release: String,
    pub subrelease: Subrelease,
    pub output_dir: PathBuf,
    pub img: ImgType,
    pub canister: CanisterMode,
    pub canister_nevr: Option<String>,
    /// The flavour whose canister an equivalent build makes
    /// (`Config::canister_flavour`): `linux-esx`, or `linux` for the generic
    /// kernel - from 5.0 subrelease 93 on the 7.3.9 one, with its own macros.
    pub canister_flavour: String,
    /// Phase B links a canister an earlier phase A left in the stage, with no
    /// phase A in this build: the purge may still remove it (built from other
    /// content at the same NEVR, or set aside for another subrelease), which
    /// the cascade then reports as LOCAL_CANISTER_GONE before make.
    pub canister_from_stage: bool,
    /// Compose an image from a stage whose phase-B kernels are already proven,
    /// instead of purging and rebuilding them. Never set by default: it is
    /// only safe when the kernels in the stage postdate the canister, which
    /// `assert_phase_b_kernels` checks against the RPMs themselves.
    pub compose_only: bool,
    pub injections: Vec<Injection>,
    /// Packages built before `make image`, in their own make run (a kernel
    /// profile's wrapper pre-build). Empty for a plain 5.0 build.
    pub prebuild: Vec<String>,
    /// Build only these packages instead of an image (`--packages`), one make
    /// run per package, each judged by an RPM of it the run produced. Empty:
    /// the image. Only for a prebuilt-canister build, see `check_packages`.
    pub packages: Vec<String>,
    /// The image that composes the media (`poiimage.rs`). None: preflight
    /// builds it from the tree's own installer spec, after the injections.
    pub poi_image: Option<String>,
    /// Where a missing tree is cloned from (MC_PHOTON_REMOTE). None: a
    /// missing tree is an error, never a guess.
    pub remote: Option<String>,
    /// Where make's output goes, every line stamped with its UTC time. None:
    /// make writes to this process's own stdout and stderr.
    pub make_log: Option<PathBuf>,
    /// A build in a root of its own (a baseline, a systemd port): the gate's
    /// stage, whose RPMs seed this build's stage right before the purge -
    /// after every patch and fixup, so the ledger compares the spec content
    /// that is built. None: the stage is the tree's own.
    pub seed_from: Option<PathBuf>,
    /// The release branch is a reviewed port branch (`experimental/systemd-*`)
    /// that is amended in review: the release clone follows a rewritten
    /// branch with `reset --keep` instead of refusing the merge. sharukhan
    /// never commits there, so the branch, not a merge, is the content.
    pub release_follows_rewrites: bool,
    /// The ref the release branch was ported from (`origin/5.0` for a systemd
    /// port): the specs the branch changes against it are the build's own
    /// content, and the stage's ledger judges them like patched ones.
    pub port_base: Option<String>,
}

impl BuildSpec {
    /// The positional contract the scripts share:
    /// `<base> <common> <release> <out> <img> <canister>`. Kept identical so a
    /// cascade invocation and a script invocation can be compared field by
    /// field during the parity stage.
    pub fn from_args(
        base_dir: &str,
        common_branch: &str,
        release: &str,
        output_dir: &str,
        img: &str,
        canister: &str,
        nevr: Option<String>,
    ) -> Result<Self, String> {
        let canister = CanisterMode::parse(canister)?;
        if canister.needs_nevr() && nevr.as_deref().unwrap_or("").is_empty() {
            return Err(format!(
                "{} needs MC_CANISTER_NEVR (the NEVR the locally built canister carries)",
                canister.as_str()
            ));
        }
        Ok(BuildSpec {
            base_dir: PathBuf::from(base_dir),
            common_branch: common_branch.to_string(),
            release: release.to_string(),
            subrelease: Subrelease::Mainline,
            output_dir: PathBuf::from(output_dir),
            img: ImgType::parse(img)?,
            canister,
            canister_nevr: nevr,
            canister_flavour: "linux-esx".into(),
            canister_from_stage: false,
            compose_only: false,
            injections: Vec::new(),
            prebuild: Vec::new(),
            packages: Vec::new(),
            poi_image: None,
            remote: None,
            make_log: None,
            seed_from: None,
            release_follows_rewrites: false,
            port_base: None,
        })
    }

    pub fn tree(&self, t: Tree) -> PathBuf {
        match t {
            Tree::Release => self.base_dir.join(&self.release),
            Tree::Common => self.base_dir.join(&self.common_branch),
        }
    }

    /// The cascade this spec implies, in execution order.
    ///
    /// Built from the spec rather than hardcoded per release: that is the
    /// difference between one implementation and five that drift.
    pub fn cascade(&self) -> Vec<Stage> {
        let mut v = vec![Stage::Resolve, Stage::Sync, Stage::Reset];
        let _ = &v;
        for inj in &self.injections {
            v.push(Stage::Inject(inj.clone()));
        }
        v.push(Stage::Sources);
        v.push(Stage::Preflight);
        v.push(Stage::Purge);
        v.push(Stage::Make);
        v.push(Stage::Post);
        v
    }
}

/// One step of the cascade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    Resolve,
    Sync,
    Reset,
    Inject(Injection),
    /// Verify every declared source archive, fetching what is missing. After
    /// the injections, because a patch can add a source.
    Sources,
    Preflight,
    Purge,
    Make,
    Post,
}

impl Stage {
    pub fn name(&self) -> String {
        match self {
            Stage::Resolve => "resolve".into(),
            Stage::Sync => "sync".into(),
            Stage::Reset => "reset-specs".into(),
            Stage::Sources => "sources".into(),
            Stage::Preflight => "preflight".into(),
            Stage::Purge => "purge".into(),
            Stage::Make => "make".into(),
            Stage::Post => "post".into(),
            Stage::Inject(i) => match i {
                Injection::TreePatch { tree, patch } => format!(
                    "inject:patch[{}]:{}",
                    tree.as_str(),
                    patch.file_name().and_then(|s| s.to_str()).unwrap_or("?")
                ),
                Injection::Embed(e) => {
                    format!("inject:embedded[{}]:{}", e.tree().as_str(), e.as_str())
                }
                Injection::PinSubrelease(n) => format!("inject:subrelease[{n}]"),
                Injection::PkgBuildOptions { mode, .. } => {
                    format!("inject:pkg-build-options[{}]", mode.as_str())
                }
                Injection::SpecFixup(f) => {
                    format!("inject:fixup[{}]:{}", f.tree().as_str(), f.as_str())
                }
                Injection::KernelConfig { arch, flavour } => {
                    format!("inject:kernel-config[{arch}]:{flavour}:hyperv")
                }
                Injection::ReleaseBump { flavour } => {
                    format!("inject:release-bump[{flavour}]:azure")
                }
                Injection::KernelPins { kernel, .. } => format!("inject:kernel-pins[{kernel}]"),
            },
        }
    }
}

/// Render the cascade without touching anything.
///
/// A build takes hours and mutates two shared trees, so being able to read what
/// it WOULD do is not a convenience. The scripts had no equivalent: the only
/// way to learn the order was to run one.
/// The spec a build of this tuple implies, injections and all.
///
/// Both entry points build from this. They used to assemble it separately -
/// `cmd_build` here and `build::resolve` by staging a script directory for
/// runPh5 - and the two drifted until they were different builds under one
/// name. The visible half was the phase-B purge: the cascade learned the
/// per-flavour NEVRs in 364a6f4 and the legacy path did not.
///
/// The half that could not be fixed by sharing a predicate is the embedded
/// canister-equivalent patch. It is compiled in and applied as an injection,
/// so only the cascade applies it - yet `resolve` computed the kernel NEVR
/// with `equivalent_kernel_nevr`, which READS it. The legacy path therefore
/// expected linux at Release 4 while runPh5 would build Release 3, and purged
/// on a NEVR that its own build could never produce.
pub fn spec_for(
    base_dir: &str,
    common_branch: &str,
    release: &str,
    output_dir: &str,
    img: &str,
    canister: &str,
    nevr: Option<String>,
    poi: &str,
    patch_dir: &str,
    subrelease: Option<u32>,
    kernel: Option<&crate::kbuild::KernelBuild>,
) -> Result<BuildSpec, String> {
    let mut spec = BuildSpec::from_args(
        base_dir,
        common_branch,
        release,
        output_dir,
        img,
        canister,
        nevr,
    )?;

    if let Some(n) = subrelease {
        spec.subrelease = Subrelease::Pinned(n);
        spec.injections.push(Injection::PinSubrelease(n));
    }

    // In the order they must land: release tree, then common tree, then the
    // canister macros, then the host workarounds.
    spec.injections.push(Injection::TreePatch {
        tree: Tree::Release,
        patch: PathBuf::from(patch_dir).join(format!("poi-{poi}.patch")),
    });
    // The common PRs (package builder, spec checker, spec generator), which
    // the release tree's specs can depend on: the kernel single-source spec is
    // unreadable to the upstream kernel-deps generator. Without this a cascade
    // build used whatever the shared common tree held - a leftover from the
    // last build-iso made it pass, a clean common tree made `make systemd`
    // fail in the generator before anything was built.
    let common = PathBuf::from(patch_dir).join("common-fixes.patch");
    if common.is_file() {
        spec.injections.push(Injection::TreePatch {
            tree: Tree::Common,
            patch: common,
        });
    }
    // Test-only modifications sharukhan owns, applied ON TOP of the variant
    // patch. They are compiled in, so an equivalent-canister build needs no
    // branch checked out anywhere and nothing waiting on review.
    for e in Embedded::needed_for(spec.canister) {
        // A kernel profile brings its own canister series and the override
        // macros with it (the wrapper's FIPS editor); the 6.12 patch would
        // edit files the profile's kernel specs do not have.
        if kernel.is_some() && e == Embedded::CanisterEquivalent {
            continue;
        }
        spec.injections.push(Injection::Embed(e));
    }
    if let Some(kb) = kernel {
        spec.injections.push(Injection::KernelPins {
            kernel: kb.name.clone(),
            script: kb.pins.clone(),
        });
        spec.prebuild = kb.prebuild.clone();
    }
    spec.injections.push(Injection::PkgBuildOptions {
        mode: spec.canister,
        nevr: spec.canister_nevr.clone(),
    });
    // All of them, unconditionally. Each evaluates its own precondition
    // against this host and tree and skips with a reason - which is the whole
    // point: the five scripts each carried a different subset, and that subset
    // was never a decision about the release.
    for f in [
        Fixup::SpecBlankLines,
        Fixup::OpenJdkWsl2,
        Fixup::Python3PgoTestGenerators,
        Fixup::SssdSerialMakeInstall,
        Fixup::RunInChrootFd255,
        Fixup::PackageBuilderInputsAtInfo,
    ] {
        spec.injections.push(Injection::SpecFixup(f));
    }
    Ok(spec)
}

/// Add the Hyper-V config injection and its Release bump to a resolved spec.
///
/// Inserted after the patch/embed/pkg-build-options group and before the host
/// fixups, so it lands on a tree that already carries the variant patch and any
/// embedded patch - the config it edits must be the one those produced.
///
/// **ACVP and KAT builds are refused.** Those configs are FIPS certification
/// artefacts: changing one does not produce a Hyper-V kernel, it invalidates a
/// certification submission. Refusing here means the operator learns at resolve
/// time rather than after a multi-hour build.
pub fn add_hyperv(spec: &mut BuildSpec, arch: &str, flavours: &[String]) -> Result<(), String> {
    if matches!(spec.canister, CanisterMode::Acvp | CanisterMode::Kat) {
        return Err(format!(
            "--hyperv cannot be combined with canister mode '{}': ACVP and KAT builds are \
             FIPS certification artefacts and their configs must not be modified",
            spec.canister.as_str()
        ));
    }
    if flavours.is_empty() {
        return Err("--hyperv needs at least one kernel flavour".to_string());
    }
    // After the last of the patch/embed/macro injections, before the fixups.
    let at = spec
        .injections
        .iter()
        .rposition(|i| {
            matches!(
                i,
                Injection::TreePatch { .. }
                    | Injection::Embed(_)
                    | Injection::PkgBuildOptions { .. }
            )
        })
        .map(|i| i + 1)
        .unwrap_or(spec.injections.len());
    let mut add = Vec::new();
    for f in flavours {
        add.push(Injection::KernelConfig {
            arch: arch.to_string(),
            flavour: f.clone(),
        });
        add.push(Injection::ReleaseBump { flavour: f.clone() });
    }
    for (k, inj) in add.into_iter().enumerate() {
        spec.injections.insert(at + k, inj);
    }
    Ok(())
}

pub fn render(spec: &BuildSpec) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "build {} / subrelease {} / img {} / canister {}\n",
        spec.release,
        spec.subrelease,
        spec.img.as_str(),
        spec.canister.as_str()
    ));
    if let Some(n) = &spec.canister_nevr {
        out.push_str(&format!("  canister NEVR {n}\n"));
    }
    out.push_str(&format!(
        "  release tree {}\n",
        spec.tree(Tree::Release).display()
    ));
    out.push_str(&format!(
        "  common tree  {}\n",
        spec.tree(Tree::Common).display()
    ));
    if spec.packages.is_empty() {
        out.push_str(&format!(
            "  make target  {}\n\n",
            spec.canister.make_target()
        ));
    } else {
        out.push_str(&format!(
            "  make target  {} (one make per package, no image)\n\n",
            spec.packages.join(", ")
        ));
    }
    for (i, st) in spec.cascade().iter().enumerate() {
        out.push_str(&format!("  {:>2}. {}\n", i + 1, st.name()));
    }
    out
}

/// `--packages` builds single packages instead of an image, and only where
/// that means one thing. Phase A already narrows itself to `linux` and phase B
/// exists to rebuild both kernels against phase A's canister; acvp/kat/build
/// change what the kernel IS. A package list on top of those would either be
/// ignored or produce a stage no later build can classify. --compose-only
/// composes an image and builds nothing, so it contradicts a package list.
pub fn check_packages(spec: &BuildSpec) -> Result<(), String> {
    if spec.packages.is_empty() {
        return Ok(());
    }
    if spec.canister != CanisterMode::Prebuilt {
        return Err(format!(
            "--packages builds against the published canister only; canister {} has its own make target",
            spec.canister.as_str()
        ));
    }
    if spec.compose_only {
        return Err("--packages and --compose-only contradict each other: one builds packages, the other builds none".into());
    }
    Ok(())
}

/// Is `file` a binary RPM of package `pkg` - and not of a package whose name
/// merely starts with it? `linux-esx-6.12.112-6.ph5.x86_64.rpm` must not count
/// for `linux`, nor `linux-devel-...`: after `<pkg>-` the version follows, and
/// a version starts with a digit. Source RPMs are not what a build delivers.
pub fn is_binary_rpm_of(file: &str, pkg: &str) -> bool {
    let Some(rest) = file.strip_prefix(pkg).and_then(|r| r.strip_prefix('-')) else {
        return false;
    };
    rest.starts_with(|ch: char| ch.is_ascii_digit())
        && file.ends_with(".rpm")
        && !file.ends_with(".src.rpm")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> BuildSpec {
        BuildSpec::from_args(
            "/root",
            "common",
            "5.0",
            "/out",
            "minimal-iso",
            "prebuilt",
            None,
        )
        .unwrap()
    }

    #[test]
    fn an_unknown_image_type_is_refused_by_name() {
        let e = BuildSpec::from_args("/root", "common", "5.0", "/out", "dvd", "prebuilt", None)
            .unwrap_err();
        assert!(
            e.contains("dvd"),
            "the error must name what was rejected: {e}"
        );
        assert!(e.contains("minimal-iso"), "and list the valid ones: {e}");
    }

    #[test]
    fn an_unknown_canister_mode_is_refused_by_name() {
        let e = BuildSpec::from_args("/root", "common", "5.0", "/out", "iso", "sideways", None)
            .unwrap_err();
        assert!(e.contains("sideways"), "{e}");
    }

    /// Phase A and B cannot derive the NEVR from a tree that has not been
    /// patched yet, so it has to be supplied. Failing at resolve is the whole
    /// point: the alternative is discovering it hours in.
    #[test]
    fn an_equivalent_phase_without_a_nevr_fails_at_resolve() {
        for m in ["equivalent-a", "equivalent-b"] {
            let e =
                BuildSpec::from_args("/root", "common", "5.0", "/out", "iso", m, None).unwrap_err();
            assert!(e.contains("MC_CANISTER_NEVR"), "{m}: {e}");
            assert!(
                BuildSpec::from_args(
                    "/root",
                    "common",
                    "5.0",
                    "/out",
                    "iso",
                    m,
                    Some("6.12.103-14.ph5".into())
                )
                .is_ok(),
                "{m} must resolve once the NEVR is supplied"
            );
        }
        // An empty string is not a NEVR. It arrives that way from an unset
        // environment variable, which is exactly the case being guarded.
        assert!(BuildSpec::from_args(
            "/root",
            "common",
            "5.0",
            "/out",
            "iso",
            "equivalent-a",
            Some(String::new())
        )
        .is_err());
    }

    /// Phase A builds one package. The scripts express this as MC_MAKE_TARGET;
    /// getting it wrong means 700 packages to produce one canister.
    #[test]
    fn only_phase_a_narrows_the_make_target() {
        assert_eq!(CanisterMode::EquivalentA.make_target(), "linux");
        for m in [
            CanisterMode::Prebuilt,
            CanisterMode::Build,
            CanisterMode::Acvp,
            CanisterMode::Kat,
            CanisterMode::EquivalentB,
        ] {
            assert_eq!(
                m.make_target(),
                "image",
                "{} must build an image",
                m.as_str()
            );
        }
    }

    /// The two trees are separate repositories' branch lines. A fixup that
    /// edits the package builder is a `common` edit no matter which release is
    /// being built, and the release-tree patch mechanism cannot carry it.
    #[test]
    fn a_package_builder_fixup_targets_the_common_tree() {
        assert_eq!(Fixup::RunInChrootFd255.tree(), Tree::Common);
        assert_eq!(Fixup::PackageBuilderInputsAtInfo.tree(), Tree::Common);
        for f in [
            Fixup::OpenJdkWsl2,
            Fixup::Python3PgoTestGenerators,
            Fixup::SssdSerialMakeInstall,
            Fixup::SpecBlankLines,
        ] {
            assert_eq!(f.tree(), Tree::Release, "{} edits SPECS", f.as_str());
        }
    }

    /// What `build-iso` was missing, expressed as the injection list.
    ///
    /// The embedded canister-equivalent patch is what bumps linux 3 -> 4 and
    /// linux-esx 2 -> 3. It is compiled in and applied as an injection, so a
    /// build that does not carry it produces different kernels than the ones
    /// `equivalent_kernel_nevr` predicts - which is exactly what the legacy
    /// script path did, while purging on the predicted NEVR. Both entry points
    /// now assemble the spec here, so the list cannot differ between them.
    #[test]
    fn an_equivalent_spec_carries_the_embedded_patch_and_a_prebuilt_one_does_not() {
        let mk = |canister: &str, nevr: Option<String>| {
            spec_for(
                "/root",
                "common",
                "5.0",
                "/out",
                "iso",
                canister,
                nevr,
                "2.8",
                "/root/photon-mc/variant-patches",
                None,
                None,
            )
            .unwrap()
        };

        let eq = mk("equivalent-b", Some("6.12.107-4.ph5".into()));
        assert!(
            eq.injections
                .contains(&Injection::Embed(Embedded::CanisterEquivalent)),
            "an equivalent build without the embedded patch builds the wrong Release"
        );
        assert!(
            eq.injections
                .contains(&Injection::Embed(Embedded::SansSnapshotLocalCanister)),
            "phase B cannot resolve the canister phase A built without this"
        );
        assert!(eq.injections.iter().any(|i| matches!(
            i,
            Injection::PkgBuildOptions { nevr: Some(n), .. } if n == "6.12.107-4.ph5"
        )));

        let pre = mk("prebuilt", None);
        assert!(
            !pre.injections
                .iter()
                .any(|i| matches!(i, Injection::Embed(_))),
            "a prebuilt build links the published canister and must not be patched"
        );

        // Both variants still get the POI patch, and the same one.
        for s in [&eq, &pre] {
            assert!(s.injections.iter().any(|i| matches!(
                i,
                Injection::TreePatch { tree: Tree::Release, patch } if patch.ends_with("poi-2.8.patch")
            )));
        }
    }

    #[test]
    fn the_two_trees_resolve_to_different_directories() {
        let s = spec();
        assert!(s.tree(Tree::Release).ends_with("5.0"));
        assert!(s.tree(Tree::Common).ends_with("common"));
        assert_ne!(s.tree(Tree::Release), s.tree(Tree::Common));
    }

    /// Injections run after the tree is reset and before make - that ordering
    /// is the reason the mode exists. A patch applied after `make` has started
    /// changes nothing about the ISO.
    #[test]
    fn injections_land_between_reset_and_make() {
        let mut s = spec();
        s.injections = vec![
            Injection::TreePatch {
                tree: Tree::Release,
                patch: "poi-2.8.patch".into(),
            },
            Injection::TreePatch {
                tree: Tree::Common,
                patch: "common-fixes.patch".into(),
            },
        ];
        let c = s.cascade();
        let pos = |st: &Stage| c.iter().position(|x| x == st).unwrap();
        let reset = pos(&Stage::Reset);
        let make = pos(&Stage::Make);
        let injects: Vec<usize> = c
            .iter()
            .enumerate()
            .filter(|(_, s)| matches!(s, Stage::Inject(_)))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(injects.len(), 2);
        assert!(
            injects.iter().all(|&i| i > reset && i < make),
            "cascade: {c:?}"
        );
    }

    /// The common-tree patch is the case the old mechanism could not express.
    /// If this stops appearing in the cascade, `--canister equivalent` silently
    /// goes back to depending on whatever is on disk.
    #[test]
    fn a_common_tree_patch_is_expressible_at_all() {
        let mut s = spec();
        s.injections = vec![Injection::TreePatch {
            tree: Tree::Common,
            patch: "common-fixes.patch".into(),
        }];
        let names: Vec<String> = s.cascade().iter().map(|x| x.name()).collect();
        assert!(
            names.iter().any(|n| n.contains("patch[common]")),
            "the common tree must be a patch target: {names:?}"
        );
    }

    #[test]
    fn the_rendered_cascade_states_what_it_would_do() {
        let mut s = spec();
        s.subrelease = Subrelease::Pinned(91);
        s.injections = vec![Injection::PinSubrelease(91)];
        let r = render(&s);
        assert!(r.contains("subrelease 91"), "{r}");
        assert!(r.contains("inject:subrelease[91]"), "{r}");
        assert!(r.contains("make target  image"), "{r}");
    }

    /// pinned90 and pinned91 were two scripts differing in one integer.
    #[test]
    fn the_pinned_variants_differ_only_in_a_number() {
        let mut a = spec();
        a.subrelease = Subrelease::Pinned(90);
        a.injections = vec![Injection::PinSubrelease(90)];
        let mut b = spec();
        b.subrelease = Subrelease::Pinned(91);
        b.injections = vec![Injection::PinSubrelease(91)];
        let na: Vec<String> = a.cascade().iter().map(|s| s.name()).collect();
        let nb: Vec<String> = b.cascade().iter().map(|s| s.name()).collect();
        assert_eq!(na.len(), nb.len());
        let diff: Vec<_> = na.iter().zip(&nb).filter(|(x, y)| x != y).collect();
        assert_eq!(diff.len(), 1, "exactly one stage may differ: {diff:?}");
    }

    fn hyperv_spec(canister: &str, nevr: Option<String>) -> BuildSpec {
        spec_for(
            "/root",
            "common",
            "5.0",
            "/out",
            "iso",
            canister,
            nevr,
            "2.8",
            "/root/photon-mc/variant-patches",
            None,
            None,
        )
        .unwrap()
    }

    /// The pair lands AFTER the variant patch, the embedded patch and the
    /// canister macros - the config it edits is the one THOSE produced - and
    /// before the host fixups.
    #[test]
    fn a_hyperv_build_spec_carries_kernel_config_and_release_bump_after_embed() {
        let mut s = hyperv_spec("equivalent-b", Some("6.12.109-4.ph5".into()));
        add_hyperv(&mut s, "aarch64", &["linux".to_string()]).unwrap();
        let names: Vec<String> = s.cascade().iter().map(|x| x.name()).collect();
        let pos = |needle: &str| {
            names
                .iter()
                .position(|n| n.contains(needle))
                .unwrap_or_else(|| panic!("no stage matching {needle} in {names:?}"))
        };
        assert!(
            pos("kernel-config") > pos("embedded[release]:canister-equivalent"),
            "{names:?}"
        );
        assert!(pos("kernel-config") > pos("pkg-build-options"), "{names:?}");
        assert!(pos("kernel-config") < pos("fixup"), "{names:?}");
        assert!(pos("release-bump") > pos("kernel-config"), "{names:?}");
        // The stage names the arch and the flavour: a cascade that says only
        // "kernel-config" cannot be reviewed.
        assert!(
            names
                .iter()
                .any(|n| n.contains("kernel-config[aarch64]:linux:hyperv")),
            "{names:?}"
        );
    }

    #[test]
    fn a_non_hyperv_spec_does_not() {
        let s = hyperv_spec("prebuilt", None);
        assert!(
            !s.injections.iter().any(|i| matches!(
                i,
                Injection::KernelConfig { .. } | Injection::ReleaseBump { .. }
            )),
            "a build nobody asked to change must not change the kernel config"
        );
    }

    /// ACVP and KAT configs are FIPS certification artefacts. Refusing at
    /// resolve time is the difference between a clear error and discovering it
    /// after a multi-hour build.
    #[test]
    fn acvp_and_kat_reject_hyperv() {
        for m in ["acvp", "kat"] {
            let mut s = hyperv_spec(m, None);
            let e = add_hyperv(&mut s, "x86_64", &["linux".to_string()]).unwrap_err();
            assert!(e.contains(m), "the error must name the mode: {e}");
            assert!(e.contains("FIPS"), "and why it is refused: {e}");
            assert!(
                !s.injections
                    .iter()
                    .any(|i| matches!(i, Injection::KernelConfig { .. })),
                "a refused add_hyperv must leave the spec untouched"
            );
        }
        // The modes that ARE allowed still work, or the guard is too broad.
        for m in ["prebuilt", "build"] {
            let mut s = hyperv_spec(m, None);
            assert!(
                add_hyperv(&mut s, "x86_64", &["linux".to_string()]).is_ok(),
                "{m}"
            );
        }
    }

    /// Both flavours produce both injections, because the ISO repo carries
    /// `Requires: linux = V-R` on the subpackages of each.
    #[test]
    fn selecting_both_flavours_bumps_both_specs() {
        let mut s = hyperv_spec("prebuilt", None);
        add_hyperv(
            &mut s,
            "x86_64",
            &["linux".to_string(), "linux-esx".to_string()],
        )
        .unwrap();
        let names: Vec<String> = s.cascade().iter().map(|x| x.name()).collect();
        for f in ["linux", "linux-esx"] {
            assert!(
                names
                    .iter()
                    .any(|n| n.contains(&format!("kernel-config[x86_64]:{f}:hyperv"))),
                "{f} config missing: {names:?}"
            );
            assert!(
                names
                    .iter()
                    .any(|n| n.contains(&format!("release-bump[{f}]"))),
                "{f} release bump missing: {names:?}"
            );
        }
    }

    #[test]
    fn a_package_rpm_is_told_apart_from_its_namesakes() {
        assert!(is_binary_rpm_of("linux-6.12.111-5.ph5.x86_64.rpm", "linux"));
        assert!(!is_binary_rpm_of("linux-esx-6.12.111-5.ph5.x86_64.rpm", "linux"));
        assert!(!is_binary_rpm_of("linux-devel-6.12.111-5.ph5.x86_64.rpm", "linux"));
        assert!(!is_binary_rpm_of("linux-6.12.111-5.ph5.src.rpm", "linux"));
        assert!(!is_binary_rpm_of("linuxptp-4.4-1.ph5.x86_64.rpm", "linux"));
        assert!(is_binary_rpm_of("linux-esx-6.12.111-5.ph5.x86_64.rpm", "linux-esx"));
        assert!(!is_binary_rpm_of("linux-6.12.111-5.ph5.x86_64.rpm.part", "linux"));
    }

    #[test]
    fn packages_are_only_built_against_the_published_canister() {
        let mut s = spec();
        assert!(check_packages(&s).is_ok());
        s.packages = vec!["linux".into(), "linux-esx".into()];
        assert!(check_packages(&s).is_ok());
        s.canister = CanisterMode::EquivalentB;
        assert!(check_packages(&s).unwrap_err().contains("own make target"));
        s.canister = CanisterMode::Prebuilt;
        s.compose_only = true;
        assert!(check_packages(&s).unwrap_err().contains("contradict"));
    }

    #[test]
    fn the_plan_names_the_packages_instead_of_an_image() {
        let mut s = spec();
        assert!(render(&s).contains("make target  image"));
        s.packages = vec!["linux".into(), "linux-esx".into()];
        let r = render(&s);
        assert!(r.contains("make target  linux, linux-esx (one make per package, no image)"), "{r}");
    }

    #[test]
    fn the_common_prs_are_applied_when_the_variant_dir_has_them() {
        use std::fs;
        let d = crate::safepath::test_base().join(format!("shk-commonpatch-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let pd = d.to_string_lossy().to_string();
        let names = |s: &BuildSpec| -> Vec<String> {
            s.injections.iter().map(|i| match i {
                Injection::TreePatch { tree, patch } => format!("{}:{}", tree.as_str(), patch.file_name().unwrap().to_string_lossy()),
                _ => String::new(),
            }).filter(|x| !x.is_empty()).collect()
        };
        let s = spec_for("/root", "common", "5.0", "/out", "minimal-iso", "prebuilt", None, "2.8", &pd, Some(90), None).unwrap();
        assert_eq!(names(&s), vec!["release:poi-2.8.patch".to_string()]);
        fs::write(d.join("common-fixes.patch"), "x").unwrap();
        let s = spec_for("/root", "common", "5.0", "/out", "minimal-iso", "prebuilt", None, "2.8", &pd, Some(90), None).unwrap();
        assert_eq!(names(&s), vec!["release:poi-2.8.patch".to_string(), "common:common-fixes.patch".to_string()]);
        let _ = fs::remove_dir_all(&d);
    }
}
