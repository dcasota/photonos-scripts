//! sharukhan - permutation-matrix harness for Photon OS ISO/PR verification.
//!
//! Every subcommand here reports only what it actually observed. Where a fact
//! cannot be established it says so rather than guessing, because a harness
//! that reports a confident wrong answer is worse than one that reports none.

mod author;
mod azure;
mod b64;
mod ghtoken;
mod branchguard;
mod build;
mod tslog;
mod reuse;
mod rpmhdr;
mod pkgstore;
mod safepath;
mod sdver;
mod specswitch;
mod baseline;
mod bootstrap;
mod cachecheck;
mod isocontent;
mod buildexec;
mod builder;
mod buildmode;
mod canister;
mod caneq;
mod dbrender;
mod doccheck;
mod card;
mod config;
mod console;
mod des;
mod disk;
mod exclusion;
mod escalate;
mod secret;
mod service;
mod evidence;
mod guest;
mod health;
mod identity;
mod ingest;
mod isoboot;
mod install;
mod job;
mod kbuild;
mod kconfig;
mod kernelslot;
mod kickstart;
mod leases;
mod matrix;
mod mcp;
mod media;
mod memory;
mod net;
mod oracle;
mod phases;
mod pkglife;
mod poiimage;
mod preligible;
mod prbody;
mod proc;
mod remaster;
mod report;
mod runner;
mod serial;
mod sha512;
mod sha256;
mod specdata;
mod specparity;
mod specresolve;
mod subvault;
mod subrel;
mod sync;
mod variants;
mod syncrun;
mod verify;
mod vm;
mod vmware;
mod vmx;
mod vnc;
mod watch;
mod winpath;
mod wrapper;

use std::process::ExitCode;

const USAGE: &str = "\
sharukhan - Photon OS permutation-matrix harness

USAGE:
    sharukhan <COMMAND> [OPTIONS]

INSPECT
    doctor              check the environment before anything is built or run
    plan                show which permutations would run, and which ISOs they need
    status              running VMs, disk headroom, and the parallelism that allows
    findings            findings recorded in the memory database
    report              per-permutation results from the last run of each
    card                what a human must enter for one interactive permutation

DRIVE
    run                 drive permutations end to end, sequentially
    stop                end a recorded job and its process tree
    watch               follow a job, or show every job, VM and free space

PHASES (the same code `run` calls, one step at a time)
    kickstart           print the kickstart JSON for one permutation
    create-vm           disk, VMX and kickstart injection for one permutation
    install             power on and wait for the guest to boot off disk
    verify              run the oracle against an installed guest, harvest logs;
                        --package-lifecycle then installs, tests and removes
                        every package on the row's own media (see below)
    teardown            return one permutation's VM to a fresh-disk state
    build-iso           resolve a build-axis tuple to an ISO (see --allow-build)
    build               run the build cascade directly (replaces the run*.sh scripts);
                        --dry-run prints every phase without touching anything
    azure-console       give an existing ISO's installed system the Azure serial
                        console (ttyS0 on x86_64, ttyAMA0 on aarch64): --in, --out
    remaster            make an Azure variant of an ISO that already exists, by
                        rebuilding only the kernel spec (--in, --out, --hyperv)
    variant-patches     rebuild the installer variant patches from the PR branches
    pkg-lifecycle       every package of one row's ISO (--id, --iso, --pkg-*): when a
                        package takes the guest down, the rest continue on a freshly
                        installed guest (--pkg-segments, default 10); one merged file
    pkg-compare         two package-lifecycle runs of one row, package by package:
                        fails on a regression, a new failure, a missing or an
                        unreached package (--base, --new: pkglife-*.jsonl; --json)
    pkg-report          every failing package of one or more lifecycle runs, per ISO,
                        as Markdown (--runs <label>=<pkglife-*.jsonl>,...; --out file)
    pkg-rejudge         replay the recorded CLI probes of a lifecycle file under the
                        current (or --pkg-policy) policy, without a guest; prints what
                        changes, --out writes the re-judged file (--new <pkglife-*.jsonl>)
    iso-content         what every ISO of a directory carries, as <iso>.md beside it and
                        README.md: base commit, key packages, each RPM that differs from the
                        base with its PR or branch (--dir, default the ISO store; --out)
    iso-boot            how an ISO boots, read from its El Torito catalogue: BIOS
                        image and loader (syslinux or GRUB), EFI image, and the
                        mkisofs boot options that reproduce it (--iso, --json)
    composer            build and prove the installer image that composes a
                        variant's media (--poi); `build-iso` does this itself
    canister            which canister this kernel can have (--rebase-check to prove it)
    branch-check        guard a PR branch against a base that has moved: the
                        %changelog version it adds must not be one the target
                        already publishes, dates must descend, and a replay of
                        its commits must not silently drop renamed files
    spec-parity         does a reworked SPECS tree build what a reference tree builds?
                        per subrelease x spec x arch x mode: packages, deps,
                        changelog and every Source/Patch by content (--base,
                        --new roots; --prep compares the %prep trees too)
    mirrors             are the SPECS copies of POI PR commits still current with the fork?
    variants            does config/variants.conf match the fork's open PRs?
    canister-equivalent regenerate the embedded canister-equivalent patch (--check | --out <file>)
    switch-check        every build switch guarding a patch turned on, its %prep applied at fuzz 0 (--package <n>... | --all)
    pr-eligibility      is each PR still needed: its defects probed in every copy of its package (--pr <n> --rev <base> --out <file.md>)
    db render           MEMORY.md as a view of the memory database ([<memory.db>] <out>)
    mcp                 stdio MCP server of one sync run and PR (--run --pr [--profile escalation|readonly])
    sync                a fork sync as a resumable state machine (start | resume | status | approve | abort | auto |
                        decide | body | lint | approve-upstream | reset-trees: the build trees back to the
                        gate repository's branches)
    service             install | status | remove the host services, their settings and secret files
    settings            the effective path and repository settings as shell assignments
                        for a script to eval; never a secret
    escalate            hand a refused PR to Claude under budgets (preflight | queue | ledger | --run --pr)
    wrapper             derive, check and verify build wrappers for any kernel.org
                        release (sharukhan wrapper --help)
    systemd             verify a systemd release, start its port branch, check the
                        port before a --systemd build (sharukhan systemd --help)
    ingest              fold the evidence files into the memory database (idempotent)

OPTIONS:
    --id <perm>         one permutation (card, kickstart, create-vm, install,
                        verify, teardown)
    --only <ids>        comma-separated permutation ids (plan, report, run)
    --all               every permutation in the matrix (run); every running job (stop)
    --allow-build       permit an ISO build; OFF by default, because a build takes
                        hours and shares $PHOTON_TREE/stage with everything else
    --iso <path>        ISO to attach (create-vm) or under test (verify: media checks
                        and package lifecycle); default is the row's cached one
    --kickstart <file>  kickstart to inject (create-vm); default is generated
    --recreate          stash the VM directory's contents first (create-vm)
    --mode <m>          auto | interactive (install)
    --no-wait           leave the VM up for an operator and return (install)
    --timeout <sec>     install timeout; default MC_INSTALL_TIMEOUT_SEC
    --ip <addr>         guest address (verify), when the facts file has none
    --package-lifecycle after verify, for every package the row's ISO offers:
                        install it from that ISO (reconnected to the guest),
                        test it by what it ships - daemons are enabled,
                        started, must stay up, stopped, disabled, with no
                        err-level journal entry in that window; CLIs must
                        print a version in a sandbox; libraries must be in the
                        linker cache; rpm -V must be clean - then remove it and
                        prove files, units and processes are gone and the
                        package set is back at baseline. Preinstalled packages
                        are tested in place and never removed. (verify, run)
    --packages <a,b>    only these packages (package lifecycle; build: build
                        just these at --subrelease, no image, prebuilt canister)
    --pkg-limit <n>     only the first n candidates, by name (package lifecycle)
    --pkg-budget <sec>  wall-clock bound; later packages are recorded as not
                        reached; default 14400 (package lifecycle)
    --pkg-resume        keep the final verdicts of the last lifecycle run on
                        the same guest (machine-id) and policy (package lifecycle)
    --pkg-policy <file> safety policy to use instead of the embedded
                        schema/package-lifecycle-policy.json (package lifecycle)
    --pkg-force-unverified  run the lifecycle although verify failed checks
    --purge             delete old stashes as well (teardown)
    --release <r>       4.0 | 5.0 | 6.0 (build); default 5.0
    --subrelease <s>    mainline | 90 | 91 | 93 (build, build-iso); default mainline.
                        build-iso builds a pinned ISO in its own root
                        (work/sr<n>-root), cached as <iso>-sr<n>
    --img <t>           iso | minimal-iso | basic-iso | rt-iso (build)
    --out <dir>         where the finished ISO is delivered (build)
    --iso-type <t>      minimal | full (build-iso)
    --poi <v>           a variant of config/variants.conf (build-iso); default: its first
    --canister <c>      prebuilt | build | acvp | kat | equivalent (build-iso)
    --kernel <release>  build-iso, variant-patches: a kernel wrapper profile
                        (profiles/kernel/<release>.json, e.g. 7.3). The build
                        runs in its own root under $MC_WORK/kbuild/<release>;
                        canister equivalent or build only
                        equivalent = build a canister from the kernel under
                        test, then relink both flavours against it (two builds;
                        phase A is skipped, and the result stays CMVP certified,
                        when one is already published at that kernel NEVR).
                        The matrix uses prebuilt and equivalent only.
    --systemd <release> build-iso, variant-patches, and the test commands (plan,
                        run, install, verify, ...): a systemd release other than
                        the tree's own (profiles/systemd/<release>.json, e.g.
                        262.2 or v262.2), ported on experimental/systemd-<release>
                        (`sharukhan systemd profile-new|check`). The build runs
                        in its own root under $MC_WORK/sbuild/<release>, PRs that
                        change SPECS/systemd are left out of its variant patches,
                        and the guest must run that systemd. Mainline only; not
                        together with --kernel
    --baseline          build-iso and the test commands (plan, run, install, verify,
                        pkg-lifecycle, ...): the release and common trees as
                        upstream has them, without any PR, in a build root,
                        stage, ISO cache and variant patches of their own. The
                        stage is seeded with the gate stage's RPMs that the
                        pristine specs produce, never its PR builds. The
                        reference a package PR is judged against
    --force             rebuild even on a cache hit (build-iso)
    --compose-only      compose the image from the phase-B kernels already in
                        the stage, proven to be phase B's, instead of purging
                        and rebuilding them (build; build-iso with canister
                        equivalent once its canister is built)
    --hyperv            build Hyper-V guest support IN (=y) rather than as
                        modules, so an Azure guest's installer kernel finds
                        VMBus storage and network without initrd modules
                        (build, build-iso, remaster). Refused for acvp/kat.
    --hyperv-flavours <f>  linux[,linux-esx]; default linux only, because
                        linux-esx would need PTP_1588_CLOCK raised on a
                        VMware-tuned kernel for no gain on Azure
    --flavour <f>       linux-esx (default) | linux (build-iso, equivalent only):
                        the kernel whose canister is built; from 5.0
                        subrelease 93 on linux is 7.3.9 (canister73)
    --in <iso>          input ISO (remaster); never modified
    --arch <a>          x86_64 | aarch64 (remaster, build); default host arch
    --photon-tree <dir> SPECS checkout AT THE COMMIT THAT BUILT --in (remaster)
    --sources <dir>     declared kernel source tarballs (remaster)
    --builddir <dir>    scratch; tens of gigabytes (remaster)
    --builder-image <i> container image used to bootstrap the build root
    --stage <s>         run only these remaster stages, comma separated:
                        bootstrap, gen-config, build-kernel, initrd, repo,
                        iso, verify
    --no-accel          do not use a native cross cc1 even if one is built
                        and passes the byte-identity gate (remaster)
    --target <ref>      branch the PR merges INTO, e.g. vmware/5.0 (branch-check)
    --branch <ref>      the PR branch under test (branch-check)
    --pkg-dir <d>       SPECS/<d> and SPECS/<NN>/<d> hold the spec (spec-parity); default linux
    --specs <a,b>       spec file names (spec-parity); default linux.spec,linux-esx.spec
    --subreleases <l>   e.g. 90,91,92,93 (spec-parity; default)
    --modes <l>         default,canister_build,acvp_build,kat_build (spec-parity; default)
    --suffixes <l>      name suffixes the new tree adds on purpose, e.g. 6.1 (spec-parity)
    --prep              also run %prep at fuzz 0 on both sides and compare the trees (spec-parity)
    --normalize-release compare with each side's own Version-Release replaced by a token,
                        so a Release bump does not hide the rest of a change (spec-parity)
    --neutralize <l>    staged .inc name prefixes replaced by a no-op on both sides for
                        --prep, for host-toolchain checks (spec-parity)
    --severity <level>  filter findings by severity
    --jobs <n>          proposed parallel VM count (status); default is cpus/4
    --job <id>          a job table row id (stop, watch) - NOT --jobs
    --dry-run           run every gate, change nothing (run, stop)
    --record-reuse      verify: when the row passes, record the fingerprint of its ISO
                        (sha256), row, kickstart and sharukhan binary for --reuse-since
    --reuse-since <stamp>
                        run: a row with a passed result recorded at or after <stamp>
                        (YYYYMMDDTHHMMSSZ) whose fingerprint is identical now is not
                        installed again; its evidence is reported
    --keep              keep each VM after verifying (run); an installed one stays up,
                        one whose install did not finish is powered off with its disk kept
    --settle <sec>      minimum ISO age before the first VM (run); default 300
    --wait-idle <sec>   wait this long for foreign builds/installs (run, build, build-iso); default 0
    --log <path>        run log path (run)
    --interval <sec>    poll interval (watch); default 15
    --once              one snapshot instead of following (watch)
    -h, --help          this text

MC_GUEST_PASSWORD is REQUIRED for anything that installs or configures a guest.
It is the root password of every VM this harness creates, so it has no default.
";

struct Args {
    cmd: String,
    id: Option<String>,
    only: Option<String>,
    iso: Option<String>,
    kickstart: Option<String>,
    mode: Option<String>,
    ip: Option<String>,
    iso_type: Option<String>,
    release: Option<String>,
    subrelease: Option<String>,
    flavour: Option<String>,
    img: Option<String>,
    out: Option<String>,
    poi: Option<String>,
    canister: Option<String>,
    kernel: Option<String>,
    systemd: Option<String>,
    baseline: bool,
    timeout: Option<u64>,
    allow_build: bool,
    rebase_check: bool,
    recreate: bool,
    no_wait: bool,
    purge: bool,
    force: bool,
    severity: Option<String>,
    jobs: Option<u64>,
    all: bool,
    job: Option<i64>,
    dry_run: bool,
    deliver_only: bool,
    compose_only: bool,
    keep: bool,
    record_reuse: bool,
    reuse_since: Option<String>,
    once: bool,
    json: bool,
    base: Option<String>,
    pkg_segments: Option<usize>,
    new: Option<String>,
    runs: Option<String>,
    settle: u64,
    wait_idle: u64,
    interval: u64,
    log: Option<String>,
    // ---- remaster / --hyperv ----
    input: Option<String>,
    arch: Option<String>,
    hyperv: bool,
    hyperv_flavours: Option<String>,
    builder_image: Option<String>,
    builddir: Option<String>,
    photon_tree: Option<String>,
    sources: Option<String>,
    // ---- branch-check ----
    target: Option<String>,
    branch: Option<String>,
    // ---- spec-parity ----
    pkg_dir: Option<String>,
    specs: Option<String>,
    subreleases: Option<String>,
    modes: Option<String>,
    suffixes: Option<String>,
    neutralize: Option<String>,
    prep: bool,
    normalize_release: bool,
    stage: Option<String>,
    no_accel: bool,
    // ---- package lifecycle ----
    package_lifecycle: bool,
    packages: Option<String>,
    pkg_limit: Option<usize>,
    pkg_budget: Option<u64>,
    pkg_resume: bool,
    pkg_policy: Option<String>,
    pkg_force_unverified: bool,
}

impl Args {
    /// The lifecycle options, validated; None when --package-lifecycle is
    /// off. A --pkg-* option without it is an error, not silently ignored.
    fn lifecycle(&self) -> Result<Option<pkglife::Opts>, String> {
        // `build --packages` is the build's own package list, not a lifecycle one.
        let any_sub = (self.packages.is_some() && self.cmd != "build")
            || self.pkg_limit.is_some()
            || self.pkg_budget.is_some()
            || self.pkg_resume
            // `pkg-rejudge --pkg-policy` replays a record under that policy, without a guest
            || (self.pkg_policy.is_some() && self.cmd != "pkg-rejudge")
            || self.pkg_force_unverified;
        if !self.package_lifecycle {
            if any_sub {
                return Err("--packages/--pkg-* options need --package-lifecycle".into());
            }
            return Ok(None);
        }
        let packages = match &self.packages {
            Some(l) => Some(pkglife::Opts::parse_packages(l)?),
            None => None,
        };
        if self.pkg_limit == Some(0) {
            return Err("--pkg-limit 0 would test nothing".into());
        }
        if self.pkg_budget == Some(0) {
            return Err("--pkg-budget 0 would test nothing".into());
        }
        Ok(Some(pkglife::Opts {
            packages,
            limit: self.pkg_limit,
            budget_secs: self.pkg_budget.unwrap_or(pkglife::DEFAULT_BUDGET_SECS),
            resume: self.pkg_resume,
            policy: self.pkg_policy.as_ref().map(std::path::PathBuf::from),
            force_unverified: self.pkg_force_unverified,
        }))
    }
}

fn parse() -> Result<Args, String> {
    parse_from(std::env::args().skip(1))
}

fn parse_from(mut a: impl Iterator<Item = String>) -> Result<Args, String> {
    // `sharukhan --help` puts the flag where the command goes; treat it as the
    // command rather than reporting it as an unknown one.
    let cmd = match a.next() {
        Some(c) if c == "-h" || c == "--help" => "help".to_string(),
        Some(c) => c,
        None => "help".to_string(),
    };
    let mut out = Args {
        cmd,
        id: None,
        only: None,
        iso: None,
        kickstart: None,
        mode: None,
        ip: None,
        iso_type: None,
        release: None,
        subrelease: None,
        flavour: None,
        img: None,
        out: None,
        poi: None,
        canister: None,
        kernel: None,
        systemd: None,
        baseline: false,
        timeout: None,
        allow_build: false,
        rebase_check: false,
        recreate: false,
        no_wait: false,
        purge: false,
        force: false,
        severity: None,
        jobs: None,
        all: false,
        job: None,
        dry_run: false,
        deliver_only: false,
        compose_only: false,
        keep: false,
        record_reuse: false,
        reuse_since: None,
        once: false,
        json: false,
        base: None,
        pkg_segments: None,
        new: None,
        runs: None,
        settle: 300,
        wait_idle: 0,
        interval: 15,
        input: None,
        arch: None,
        hyperv: false,
        hyperv_flavours: None,
        builder_image: None,
        builddir: None,
        photon_tree: None,
        sources: None,
        target: None,
        branch: None,
        pkg_dir: None,
        specs: None,
        subreleases: None,
        modes: None,
        suffixes: None,
        neutralize: None,
        prep: false,
        normalize_release: false,
        stage: None,
        no_accel: false,
        log: None,
        package_lifecycle: false,
        packages: None,
        pkg_limit: None,
        pkg_budget: None,
        pkg_resume: false,
        pkg_policy: None,
        pkg_force_unverified: false,
    };
    while let Some(f) = a.next() {
        match f.as_str() {
            "--id" => out.id = Some(a.next().ok_or("--id needs a value")?),
            "--only" => out.only = Some(a.next().ok_or("--only needs a value")?),
            "--iso" => out.iso = Some(a.next().ok_or("--iso needs a value")?),
            "--deliver-only" => out.deliver_only = true,
            "--compose-only" => out.compose_only = true,
            "--kickstart" => out.kickstart = Some(a.next().ok_or("--kickstart needs a value")?),
            "--mode" => out.mode = Some(a.next().ok_or("--mode needs a value")?),
            "--ip" => out.ip = Some(a.next().ok_or("--ip needs a value")?),
            "--iso-type" => out.iso_type = Some(a.next().ok_or("--iso-type needs a value")?),
            "--release" => out.release = Some(a.next().ok_or("--release needs a value")?),
            "--subrelease" => out.subrelease = Some(a.next().ok_or("--subrelease needs a value")?),
            "--flavour" => out.flavour = Some(a.next().ok_or("--flavour needs a value")?),
            "--img" => out.img = Some(a.next().ok_or("--img needs a value")?),
            "--out" => out.out = Some(a.next().ok_or("--out needs a value")?),
            "--poi" => out.poi = Some(a.next().ok_or("--poi needs a value")?),
            "--canister" => out.canister = Some(a.next().ok_or("--canister needs a value")?),
            "--kernel" => out.kernel = Some(a.next().ok_or("--kernel needs a value")?),
            "--baseline" => out.baseline = true,
            "--systemd" => {
                let v = a.next().ok_or("--systemd needs a value")?;
                // checked here, so a typo is refused before any profile is looked for
                let r = crate::sdver::SystemdRelease::parse(&v)?;
                out.systemd = Some(r.version());
            }
            "--timeout" => {
                let v = a.next().ok_or("--timeout needs a value")?;
                out.timeout = Some(
                    v.parse()
                        .map_err(|_| format!("--timeout: not a number: {v}"))?,
                );
            }
            "--allow-build" => out.allow_build = true,
            "--rebase-check" => out.rebase_check = true,
            "--recreate" => out.recreate = true,
            "--no-wait" => out.no_wait = true,
            "--purge" => out.purge = true,
            "--force" => out.force = true,
            "--severity" => out.severity = Some(a.next().ok_or("--severity needs a value")?),
            "--jobs" => {
                let v = a.next().ok_or("--jobs needs a value")?;
                out.jobs = Some(
                    v.parse()
                        .map_err(|_| format!("--jobs: not a number: {v}"))?,
                );
            }
            "--job" => {
                let v = a.next().ok_or("--job needs a value")?;
                out.job = Some(v.parse().map_err(|_| format!("--job: not a number: {v}"))?);
            }
            "--all" => out.all = true,
            "--dry-run" => out.dry_run = true,
            "--keep" => out.keep = true,
            "--record-reuse" => out.record_reuse = true,
            "--reuse-since" => {
                let v = a.next().ok_or("--reuse-since needs a value")?;
                if !crate::reuse::valid_stamp(&v) {
                    return Err(format!("--reuse-since: {v} is not a YYYYMMDDTHHMMSSZ stamp"));
                }
                out.reuse_since = Some(v);
            }
            "--once" => out.once = true,
            "--json" => out.json = true,
            "--base" => out.base = Some(a.next().ok_or("--base needs a value")?),
            "--new" => out.new = Some(a.next().ok_or("--new needs a value")?),
            "--runs" => out.runs = Some(a.next().ok_or("--runs needs a value")?),
            "--log" => out.log = Some(a.next().ok_or("--log needs a value")?),
            "--in" => out.input = Some(a.next().ok_or("--in needs a value")?),
            "--arch" => out.arch = Some(a.next().ok_or("--arch needs a value")?),
            "--hyperv" => out.hyperv = true,
            "--hyperv-flavours" => {
                out.hyperv_flavours = Some(a.next().ok_or("--hyperv-flavours needs a value")?)
            }
            "--builder-image" => {
                out.builder_image = Some(a.next().ok_or("--builder-image needs a value")?)
            }
            "--builddir" => out.builddir = Some(a.next().ok_or("--builddir needs a value")?),
            "--photon-tree" => {
                out.photon_tree = Some(a.next().ok_or("--photon-tree needs a value")?)
            }
            "--sources" => out.sources = Some(a.next().ok_or("--sources needs a value")?),
            "--target" => out.target = Some(a.next().ok_or("--target needs a value")?),
            "--branch" => out.branch = Some(a.next().ok_or("--branch needs a value")?),
            "--pkg-dir" => out.pkg_dir = Some(a.next().ok_or("--pkg-dir needs a value")?),
            "--specs" => out.specs = Some(a.next().ok_or("--specs needs a value")?),
            "--subreleases" => out.subreleases = Some(a.next().ok_or("--subreleases needs a value")?),
            "--modes" => out.modes = Some(a.next().ok_or("--modes needs a value")?),
            "--suffixes" => out.suffixes = Some(a.next().ok_or("--suffixes needs a value")?),
            "--neutralize" => out.neutralize = Some(a.next().ok_or("--neutralize needs a value")?),
            "--prep" => out.prep = true,
            "--normalize-release" => out.normalize_release = true,
            "--stage" => out.stage = Some(a.next().ok_or("--stage needs a value")?),
            "--no-accel" => out.no_accel = true,
            "--package-lifecycle" => out.package_lifecycle = true,
            "--packages" => out.packages = Some(a.next().ok_or("--packages needs a value")?),
            "--pkg-limit" => {
                let v = a.next().ok_or("--pkg-limit needs a value")?;
                out.pkg_limit = Some(
                    v.parse()
                        .map_err(|_| format!("--pkg-limit: not a number: {v}"))?,
                );
            }
            "--pkg-segments" => {
                let v = a.next().ok_or("--pkg-segments needs a value")?;
                out.pkg_segments = Some(
                    v.parse()
                        .map_err(|_| format!("--pkg-segments: not a number: {v}"))?,
                );
            }
            "--pkg-budget" => {
                let v = a.next().ok_or("--pkg-budget needs a value")?;
                out.pkg_budget = Some(
                    v.parse()
                        .map_err(|_| format!("--pkg-budget: not a number: {v}"))?,
                );
            }
            "--pkg-resume" => out.pkg_resume = true,
            "--pkg-policy" => out.pkg_policy = Some(a.next().ok_or("--pkg-policy needs a value")?),
            "--pkg-force-unverified" => out.pkg_force_unverified = true,
            "--settle" => {
                let v = a.next().ok_or("--settle needs a value")?;
                out.settle = v
                    .parse()
                    .map_err(|_| format!("--settle: not a number: {v}"))?;
            }
            "--wait-idle" => {
                let v = a.next().ok_or("--wait-idle needs a value")?;
                out.wait_idle = v
                    .parse()
                    .map_err(|_| format!("--wait-idle: not a number: {v}"))?;
            }
            "--interval" => {
                let v = a.next().ok_or("--interval needs a value")?;
                out.interval = v
                    .parse()
                    .map_err(|_| format!("--interval: not a number: {v}"))?;
            }
            "-h" | "--help" => out.cmd = "help".into(),
            other => return Err(format!("unknown option: {other}")),
        }
    }
    // pkg-lifecycle IS the package lifecycle: its --pkg-* options apply.
    if out.cmd == "pkg-lifecycle" {
        out.package_lifecycle = true;
    }
    Ok(out)
}

// Rust ignores SIGPIPE, so `sharukhan findings | head` panics with "failed
// printing to stdout: Broken pipe" instead of exiting quietly. Restore the
// default disposition: piping into head or less is normal use of a CLI.
fn restore_sigpipe() {
    const SIGPIPE: i32 = 13;
    const SIG_DFL: usize = 0;
    extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    unsafe {
        signal(SIGPIPE, SIG_DFL);
    }
}

fn main() -> ExitCode {
    restore_sigpipe();
    // `sharukhan wrapper ...` has its own option set; dispatch before the
    // permutation-matrix parser, which would reject its options.
    let argv: Vec<String> = std::env::args().skip(1).collect();
    // The GitHub token from the DPAPI store, as GH_TOKEN for everything that
    // follows: no stale token from a shell or from gh's stored login.
    if let Err(e) = ghtoken::export() {
        let cmd = argv.first().map(String::as_str).unwrap_or("");
        if ghtoken::required_by(cmd) {
            eprintln!("sharukhan: {e}");
            return ExitCode::from(70);
        }
        eprintln!("sharukhan: [warn] {e}; GitHub calls use the credential already in the environment");
    }
    if argv.first().map(String::as_str) == Some("wrapper") {
        return ExitCode::from(wrapper::cli::main(&argv[1..]));
    }
    if argv.first().map(String::as_str) == Some("systemd") {
        return ExitCode::from(sdver::cli(&argv[1..]));
    }
    if argv.first().map(String::as_str) == Some("iso-content") {
        return ExitCode::from(isocontent::cli(&argv[1..]));
    }
    if argv.first().map(String::as_str) == Some("builder") {
        return ExitCode::from(builder::cli(&argv[1..]));
    }
    if argv.first().map(String::as_str) == Some("sync") {
        if let Some(rc) = syncrun::cli(&argv[1..]) {
            return ExitCode::from(rc);
        }
        return ExitCode::from(sync::cli(&argv[1..]));
    }
    // `watch --job <id>` follows a job (runner::cmd_watch); any other `watch` is the upstream watcher
    let follows_job = argv.first().map(String::as_str) == Some("watch") && argv.iter().any(|a| a == "--job");
    if let Some(c @ ("watch" | "events")) = argv.first().map(String::as_str).filter(|_| !follows_job) {
        return ExitCode::from(watch::cli(c, &argv[1..]));
    }
    if argv.first().map(String::as_str) == Some("settings") {
        // the effective settings, sourceable: `eval "$(sharukhan settings)"`
        print!("{}", config::Config::load().effective_shell());
        return ExitCode::SUCCESS;
    }
    if argv.first().map(String::as_str) == Some("service") {
        return match service::cli(&config::Config::load(), &argv[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("sharukhan service: {e}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.first().map(String::as_str) == Some("escalate") {
        return match escalate::cli(&config::Config::load(), &argv[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("sharukhan escalate: {e}");
                ExitCode::from(1)
            }
        };
    }
    if argv.first().map(String::as_str) == Some("mcp") {
        return match mcp::cli(&config::Config::load(), &argv[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("sharukhan mcp: {e}");
                ExitCode::from(1)
            }
        };
    }
    if argv.first().map(String::as_str) == Some("db") {
        return match dbrender::cli(&config::Config::load(), &argv[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("sharukhan db: {e}");
                ExitCode::from(1)
            }
        };
    }
    if argv.first().map(String::as_str) == Some("switch-check") {
        return match preligible::switch_cli(&config::Config::load(), &argv[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("sharukhan switch-check: {e}");
                ExitCode::from(1)
            }
        };
    }
    if argv.first().map(String::as_str) == Some("pr-eligibility") {
        return match preligible::cli(&config::Config::load(), &argv[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("sharukhan pr-eligibility: {e}");
                ExitCode::from(1)
            }
        };
    }
    if argv.first().map(String::as_str) == Some("canister-equivalent") {
        return match caneq::cli(&config::Config::load(), &argv[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("sharukhan canister-equivalent: {e}");
                ExitCode::from(1)
            }
        };
    }
    let args = match parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("sharukhan: {e}");
            return ExitCode::from(64);
        }
    };
    let cfg = config::Config::load();
    // build-iso and variant-patches take --kernel themselves (a build request);
    // every other command that accepts it runs rows against that kernel.
    // --baseline: the pristine release, for a build and for the rows run on it
    let cfg = if args.baseline {
        if args.kernel.is_some() || args.systemd.is_some() {
            eprintln!("sharukhan: --baseline is the release as upstream has it; not with --kernel or --systemd");
            return ExitCode::from(64);
        }
        if !matches!(args.cmd.as_str(), "build-iso" | "plan" | "run" | "install" | "verify" | "create-vm" | "kickstart" | "teardown" | "report" | "pkg-lifecycle") {
            eprintln!("sharukhan: --baseline does not apply to {}", args.cmd);
            return ExitCode::from(64);
        }
        let b = baseline::effective_cfg(&cfg);
        // the installer-only variant patches, so plan and the media gate see the baseline tree
        if let Err(e) = baseline::ensure_patches(&b, &mut |l| eprintln!("{l}")) {
            eprintln!("sharukhan: --baseline: {e}");
            return ExitCode::from(64);
        }
        b
    } else {
        cfg
    };
    // --systemd likewise: a build request for build-iso and variant-patches,
    // the rows' media and expected systemd for the test commands
    let cfg = match (&args.systemd, args.cmd.as_str()) {
        (Some(_), "build-iso" | "variant-patches") | (None, _) => cfg,
        (Some(s), "plan" | "run" | "install" | "verify" | "create-vm" | "kickstart" | "teardown" | "report") => {
            if let Some(k) = &args.kernel {
                eprintln!("sharukhan: --systemd {s} with --kernel {k}: each runs against media of its own");
                return ExitCode::from(64);
            }
            match sdver::apply(&cfg, s) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("sharukhan: --systemd {s}: {e}");
                    return ExitCode::from(64);
                }
            }
        }
        (Some(_), other) => {
            eprintln!("sharukhan: --systemd does not apply to {other}");
            return ExitCode::from(64);
        }
    };
    let cfg = match (&args.kernel, args.cmd.as_str()) {
        (Some(_), "build-iso" | "variant-patches") | (None, _) => cfg,
        (Some(k), "plan" | "run" | "install" | "verify" | "create-vm" | "kickstart" | "teardown" | "report") => {
            match kbuild::apply(&cfg, k) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("sharukhan: --kernel {k}: {e}");
                    return ExitCode::from(64);
                }
            }
        }
        (Some(_), other) => {
            eprintln!("sharukhan: --kernel does not apply to {other}");
            return ExitCode::from(64);
        }
    };
    let lifecycle = match args.lifecycle() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("sharukhan: {e}");
            return ExitCode::from(64);
        }
    };
    if lifecycle.is_some() && !matches!(args.cmd.as_str(), "verify" | "run" | "pkg-lifecycle") {
        eprintln!("sharukhan: --package-lifecycle applies to verify, run and pkg-lifecycle only");
        return ExitCode::from(64);
    }
    let r = match args.cmd.as_str() {
        "doctor" => cmd_doctor(&cfg),
        "plan" => cmd_plan(&cfg, args.only.as_deref()),
        "status" => cmd_status(&cfg, args.jobs),
        "findings" => cmd_findings(&cfg, args.severity.as_deref()),
        "report" => cmd_report(&cfg, args.only.as_deref()),
        "run" => runner::cmd_run(
            &cfg,
            &runner::RunOpts {
                only: args.only.clone(),
                all: args.all,
                dry_run: args.dry_run,
                keep: args.keep,
                settle: args.settle,
                wait_idle: args.wait_idle,
                log: args.log.clone(),
                allow_build: args.allow_build,
                lifecycle: lifecycle.clone(),
                reuse_since: args.reuse_since.clone(),
            },
        ),
        "card" => need_id(&args).and_then(|id| phases::cmd_card(&cfg, id)),
        "kickstart" => need_id(&args).and_then(|id| phases::cmd_kickstart(&cfg, id)),
        "create-vm" => need_id(&args).and_then(|id| {
            phases::cmd_create_vm(
                &cfg,
                id,
                args.iso.as_deref(),
                args.kickstart.as_deref(),
                args.recreate,
                args.allow_build,
            )
        }),
        "install" => need_id(&args).and_then(|id| {
            phases::cmd_install(&cfg, id, args.mode.as_deref(), args.timeout, args.no_wait)
        }),
        "verify" => need_id(&args)
            .and_then(|id| {
                phases::cmd_verify(&cfg, id, args.ip.as_deref(), lifecycle.as_ref(), args.iso.as_deref(), args.record_reuse)
            }),
        "teardown" => need_id(&args).and_then(|id| phases::cmd_teardown(&cfg, id, args.purge)),
        "build-iso" => args.poi.clone().map(Ok).unwrap_or_else(|| default_poi(&cfg)).and_then(|poi| {
            // --hyperv-flavours without --hyperv would be ignored: refuse it instead
            let hyperv = match (args.hyperv, args.hyperv_flavours.as_deref()) {
                (false, None) => Vec::new(),
                (false, Some(_)) => return Err("--hyperv-flavours needs --hyperv".to_string()),
                (true, Some(s)) => remaster::parse_flavours(s)?,
                (true, None) => remaster::flavours_default(),
            };
            phases::cmd_build_iso(
                &cfg,
                args.iso_type.as_deref().unwrap_or("minimal"),
                &poi,
                args.canister.as_deref().unwrap_or("prebuilt"),
                args.kernel.as_deref(),
                args.systemd.as_deref(),
                args.force,
                args.allow_build,
                args.compose_only,
                args.wait_idle,
                hyperv,
                matrix::parse_subrelease(args.subrelease.as_deref().unwrap_or("-"))?,
                // linux-esx is every build's default: no flavour on the request
                match args.flavour.as_deref() {
                    None => None,
                    Some(f) => Some(matrix::parse_flavour(f)?).filter(|f| f != "linux-esx"),
                },
            )
        }),
        "build" => cmd_build(&args, &cfg),
        "remaster" => cmd_remaster(&args),
        "azure-console" => azure::cli(args.input.as_deref(), args.out.as_deref(), args.arch.as_deref()),
        "variant-patches" => phases::cmd_variant_patches(&cfg, args.kernel.as_deref(), args.systemd.as_deref()),
        "pkg-lifecycle" => need_id(&args).and_then(|id| {
            cmd_pkg_lifecycle(&cfg, id, args.iso.as_deref(), lifecycle.as_ref(), args.pkg_segments)
        }),
        "pkg-compare" => cmd_pkg_compare(args.base.as_deref(), args.new.as_deref(), args.json),
        "pkg-report" => cmd_pkg_report(args.runs.as_deref(), args.out.as_deref()),
        "pkg-rejudge" => cmd_pkg_rejudge(args.new.as_deref(), args.pkg_policy.as_deref(), args.out.as_deref()),
        "iso-boot" => cmd_iso_boot(args.iso.as_deref(), args.json),
        "composer" => args.poi.clone().map(Ok).unwrap_or_else(|| default_poi(&cfg)).and_then(|p| cmd_composer(&cfg, &p)),
        "canister" => cmd_canister(&cfg, args.rebase_check),
        "branch-check" => cmd_branch_check(&args),
        "spec-parity" => cmd_spec_parity(&args),
        "mirrors" => cmd_mirrors(&cfg),
        "variants" => cmd_variants(&cfg),
        "ingest" => cmd_ingest(&cfg),
        "stop" => runner::cmd_stop(&cfg, args.job, args.all, args.dry_run),
        "watch" => runner::cmd_watch(&cfg, args.job, args.once, args.interval),
        "help" => {
            print!("{USAGE}");
            Ok(())
        }
        other => Err(format!("unknown command: {other}\n\n{USAGE}")),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sharukhan: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `sharukhan pkg-lifecycle --id <row> [--iso <path>] [--pkg-* ...]`
fn cmd_pkg_lifecycle(
    cfg: &config::Config,
    id: &str,
    iso: Option<&str>,
    lifecycle: Option<&pkglife::Opts>,
    segments: Option<usize>,
) -> Result<(), String> {
    let o = lifecycle.ok_or("pkg-lifecycle: lifecycle options missing")?;
    if segments == Some(0) {
        return Err("--pkg-segments 0 would test nothing".into());
    }
    let p = matrix::rows(cfg)?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| format!("no permutation {id}"))?;
    let iso = match iso {
        Some(i) => std::path::PathBuf::from(i),
        None => crate::build::IsoRequest::for_row(&p, cfg).dir(cfg).join("photon.iso"),
    };
    let iso = std::fs::canonicalize(&iso).map_err(|e| format!("{}: {e}", iso.display()))?;
    let out = pkglife::segments::run(cfg, id, &iso, o, segments.unwrap_or(10), &mut |l| {
        println!("[mc] {l}")
    })?;
    println!("merged: {} ({} segment(s))", out.merged.display(), out.segments);
    if out.unreached.is_empty() {
        Ok(())
    } else {
        Err(format!("{} package(s) still not reached after {} segment(s)", out.unreached.len(), out.segments))
    }
}

/// `sharukhan pkg-report --runs <label>=<jsonl>,... [--out <file>]`
fn cmd_pkg_report(runs: Option<&str>, out: Option<&str>) -> Result<(), String> {
    use pkglife::report;
    let runs = runs.ok_or("pkg-report needs --runs <label>=<pkglife-*.jsonl>,...")?;
    let mut v = Vec::new();
    let mut labels = std::collections::BTreeSet::new();
    for item in runs.split(',').map(str::trim).filter(|x| !x.is_empty()) {
        let (label, path) = item
            .split_once('=')
            .filter(|(l, p)| !l.is_empty() && !p.is_empty())
            .ok_or_else(|| format!("--runs: {item:?} is not <label>=<file>"))?;
        if !labels.insert(label.to_string()) {
            return Err(format!("--runs: label {label:?} given twice"));
        }
        let recs = pkglife::record::read(std::path::Path::new(path))?;
        if recs.is_empty() {
            return Err(format!("{path}: an empty lifecycle file proves nothing"));
        }
        v.push((label.to_string(), path.to_string(), report::summarize(&recs)));
    }
    if v.is_empty() {
        return Err("--runs names no run".into());
    }
    let md = report::markdown(&v);
    match out {
        Some(f) => {
            std::fs::write(f, &md).map_err(|e| format!("{f}: {e}"))?;
            println!("written: {f}");
        }
        None => print!("{md}"),
    }
    Ok(())
}

/// `sharukhan pkg-rejudge --new <jsonl> [--pkg-policy <file>] [--out <jsonl>]`
///
/// The probes a run recorded are evidence that does not change with the
/// policy; the conclusion drawn from them does. Replaying them answers "what
/// would this policy change make of the last run" before spending hours of
/// guest time - and the live run still decides.
fn cmd_pkg_rejudge(file: Option<&str>, policy: Option<&str>, out: Option<&str>) -> Result<(), String> {
    use pkglife::record::{FAIL, PASS};
    let file = file.ok_or("pkg-rejudge needs --new <pkglife-*.jsonl>")?;
    let pol = pkglife::policy::Policy::load(policy.map(std::path::Path::new))?;
    let recs = pkglife::record::read(std::path::Path::new(file))?;
    if recs.is_empty() {
        return Err(format!("{file}: an empty lifecycle file proves nothing"));
    }
    let (mut changed, mut verdicts) = (0usize, std::collections::BTreeMap::<String, usize>::new());
    let mut rewritten = Vec::new();
    for mut r in recs {
        let version = r.evr.split('-').next().unwrap_or("").to_string();
        let before = r.verdict.clone();
        let mut any = false;
        for c in r.clis.iter_mut() {
            let n = pkglife::probe::rejudge(&pol, c, &version);
            if n.status != c.status || n.reason != c.reason {
                println!(
                    "{} {}: {} -> {}: {}",
                    r.package,
                    c.path,
                    c.status,
                    n.status,
                    pkglife::record::clip(&n.reason)
                );
                any = true;
                *c = n;
            }
        }
        if any && [PASS, FAIL].contains(&before.as_str()) {
            r.verdict.clear();
            r.reason.clear();
            r.settle();
            r.policy_sha256 = pol.sha256.clone();
            changed += 1;
        }
        *verdicts.entry(r.verdict.clone()).or_default() += 1;
        rewritten.push(r);
    }
    println!("{changed} package verdict(s) re-settled; now {verdicts:?}");
    if let Some(o) = out {
        let text: String = rewritten
            .iter()
            .map(|r| serde_json::to_string(r).map(|l| l + "\n"))
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        std::fs::write(o, text).map_err(|e| format!("{o}: {e}"))?;
        println!("written: {o}");
    }
    Ok(())
}

/// `sharukhan pkg-compare --base <jsonl> --new <jsonl> [--json]`
fn cmd_pkg_compare(base: Option<&str>, new: Option<&str>, json: bool) -> Result<(), String> {
    use pkglife::compare;
    let base = base.ok_or("pkg-compare needs --base <pkglife-*.jsonl>")?;
    let new = new.ok_or("pkg-compare needs --new <pkglife-*.jsonl>")?;
    let b = pkglife::record::read(std::path::Path::new(base))?;
    let n = pkglife::record::read(std::path::Path::new(new))?;
    if b.is_empty() || n.is_empty() {
        return Err(format!(
            "an empty lifecycle file proves nothing ({} base, {} new records)",
            b.len(),
            n.len()
        ));
    }
    let rows = compare::compare(&b, &n);
    let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for r in &rows {
        *counts.entry(r.change.as_str()).or_default() += 1;
    }
    let blocking: Vec<&compare::Row> = rows.iter().filter(|r| r.change.blocks()).collect();
    if json {
        let v: Vec<serde_json::Value> = rows
            .iter()
            .map(|r| {
                let side = |x: &Option<(String, String, String)>| {
                    x.as_ref().map(|(v, e, why)| serde_json::json!({"verdict": v, "evr": e, "reason": why}))
                };
                serde_json::json!({"package": r.package, "change": r.change.as_str(),
                                   "base": side(&r.base), "new": side(&r.new)})
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?);
    } else {
        println!("base {base}: {} packages", b.len());
        println!("new  {new}: {} packages", n.len());
        for (k, c) in &counts {
            println!("  {c:>5}  {k}");
        }
        let show = |r: &compare::Row| {
            let fmt = |x: &Option<(String, String, String)>| {
                x.as_ref()
                    .map(|(v, e, why)| format!("{v} {e}{}", if why.is_empty() { String::new() } else { format!(" ({why})") }))
                    .unwrap_or_else(|| "absent".into())
            };
            println!("  [{}] {}\n      base: {}\n      new:  {}", r.change.as_str(), r.package, fmt(&r.base), fmt(&r.new));
        };
        for r in &blocking {
            show(r);
        }
        for r in rows.iter().filter(|r| r.change == compare::Change::UnchangedFailure) {
            if r.base.as_ref().map(|x| &x.2) != r.new.as_ref().map(|x| &x.2) {
                show(r);
            }
        }
    }
    if blocking.is_empty() {
        println!("no package is worse than in the baseline");
        Ok(())
    } else {
        Err(format!("{} package(s) worse than in the baseline", blocking.len()))
    }
}

/// `sharukhan iso-boot --iso <path> [--json]`
fn cmd_iso_boot(iso: Option<&str>, json: bool) -> Result<(), String> {
    let iso = iso.ok_or("iso-boot needs --iso <path>")?;
    let l = isoboot::read(std::path::Path::new(iso))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&l.to_json()).map_err(|e| e.to_string())?);
        return Ok(());
    }
    let img = |i: &Option<isoboot::BootImage>| {
        i.as_ref().map(|i| format!("{} ({} sectors)", i.path, i.load_size.map(|n| n.to_string()).unwrap_or("?".into())))
            .unwrap_or_else(|| "none".into())
    };
    println!("catalog   {}", l.catalog.as_deref().unwrap_or("none"));
    println!("bios      {}", img(&l.bios));
    println!("loader    {}", l.bios_loader.as_ref().map(|b| b.as_str()).unwrap_or("-"));
    println!("efi       {}", img(&l.efi));
    println!("hybrid    {}", if l.hybrid { "MBR/GPT system area present" } else { "none (plain El Torito)" });
    println!("mkisofs   {}", l.mkisofs_boot_args().join(" "));
    for fw in ["bios", "efi"] {
        let m = isoboot::boot_menu(std::path::Path::new(iso), &l, fw)
            .map(|m| m.describe())
            .unwrap_or_else(|e| format!("unreadable: {e}"));
        println!("menu {fw:<4} {m}");
    }
    Ok(())
}

/// `sharukhan composer --poi <v>`: the image `build-iso` would compose that
/// variant's media with, built if needed and proven either way.
/// `--poi` when it is not given: the default variant of the variants file.
fn default_poi(cfg: &config::Config) -> Result<String, String> {
    Ok(variants::load_file(&cfg.variants_file)?.default_variant().name.clone())
}

fn cmd_composer(cfg: &config::Config, poi: &str) -> Result<(), String> {
    let patch = cfg.variant_patches.join(format!("poi-{poi}.patch"));
    if !patch.is_file() {
        return Err(format!("{} does not exist; run `sharukhan variant-patches`", patch.display()));
    }
    let c = poiimage::for_variant(cfg, &patch, &mut |l| println!("  {l}"))?;
    println!("composer  {}", c.tag);
    println!("installer {} ({} package file(s) proven identical)", c.version, c.files);
    println!("base      {}", c.base_id);
    Ok(())
}

/// A phase command without --id must say so rather than picking a row.
fn need_id(a: &Args) -> Result<&str, String> {
    a.id.as_deref()
        .ok_or_else(|| format!("{} needs --id <permutation>", a.cmd))
}

fn mark(ok: bool) -> &'static str {
    if ok {
        "ok  "
    } else {
        "FAIL"
    }
}

/// doctor answers mc-preflight.sh's question: can this host run the matrix?
///
/// It prints MEASURED values, never a bare OK/FAIL. "tool missing" and "tool
/// present but not executable by this user" need different fixes and are
/// indistinguishable in a boolean.
/// Doctor's `[info]` line on origin/<release> of the release tree. Not a
/// `check`: it never counts towards doctor's failures.
fn release_ref_line(cfg: &config::Config) -> String {
    let stale = build::stale_origin_notices(&[(cfg.photon_tree.clone(), cfg.release.clone())]);
    let detail = stale
        .first()
        .map(|(_, l)| l.clone())
        .unwrap_or_else(|| format!("origin/{} matches its remote (or it cannot be asked)", cfg.release));
    format!("  [info] {:<22} {}", "release ref current", detail)
}

fn cmd_doctor(cfg: &config::Config) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mut bad = 0;
    let mut check = |label: &str, ok: bool, detail: String| {
        if !ok {
            bad += 1;
        }
        println!("  [{}] {:<22} {}", mark(ok), label, detail);
    };

    println!("environment");
    let t = cfg.photon_tree.exists();
    check("photon tree", t, cfg.photon_tree.display().to_string());
    // parsed, not only present: an unreadable override is as broken as a missing one
    match matrix::load_file(&cfg.matrix_tsv) {
        Ok(rows) => check("matrix", true, format!("{} ({} rows)", cfg.matrix_tsv.label(), rows.len())),
        Err(e) => check("matrix", false, e),
    }
    // Required, no default: it is the root password of every VM installed.
    match cfg.guest_password() {
        Ok(_) => check("MC_GUEST_PASSWORD", true, "set in the environment".into()),
        Err(e) => check("MC_GUEST_PASSWORD", false, e),
    }

    println!("vmware tooling");
    for tool in [&cfg.vmrun, &cfg.vdiskmanager] {
        let name = tool
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| tool.display().to_string());
        match std::fs::metadata(tool) {
            Err(_) => check(&name, false, format!("not found at {}", tool.display())),
            Ok(md) if md.permissions().mode() & 0o111 == 0 => check(
                &name,
                false,
                format!(
                    "present but not executable by this user: {}",
                    tool.display()
                ),
            ),
            Ok(_) => check(&name, true, "executable".into()),
        }
    }
    match vmware::running(&cfg.vmrun) {
        // Never blanket-stop VMs: other VMs on this host may be live CI
        // runners, so the count is reported and nothing is touched.
        Ok(v) => check(
            "VMs already running",
            true,
            format!("{} (this harness only ever touches its own)", v.len()),
        ),
        Err(e) => check("vmrun list", false, e),
    }

    println!("capacity");
    for (label, path, need) in [
        ("/ (build stage)", "/", disk::ISO_BUILD.root_gb),
        (
            "VM store",
            cfg.vm_root.to_str().unwrap_or("/"),
            disk::VM_RUN.vmstore_gb,
        ),
    ] {
        match disk::space(path) {
            Some(s) => check(
                label,
                s.avail_gb >= need,
                format!(
                    "{}G free ({}% used), needs {}G",
                    s.avail_gb, s.use_pct, need
                ),
            ),
            None => check(label, false, format!("cannot read free space on {path}")),
        }
    }
    for d in [&cfg.iso_cache, &cfg.results_dir] {
        let ok = std::fs::create_dir_all(d).is_ok();
        check(
            &format!(
                "{}",
                d.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default()
            ),
            ok,
            d.display().to_string(),
        );
    }

    println!("iso build tree");
    let head = std::process::Command::new("git")
        .arg("-C")
        .arg(&cfg.photon_tree)
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "not a repo".into());
    check(
        "photon tree HEAD",
        t,
        format!("{} ({head})", cfg.photon_tree.display()),
    );
    // The checks below read origin/<release>, the base the next build merges;
    // doctor only reads, so a ref behind its remote is named - informational,
    // never a failure: a real run refreshes it before it decides anything.
    if t {
        println!("{}", release_ref_line(cfg));
    }
    // What a build actually applies is a PER-VARIANT patch: the cascade
    // injects variant-patches/poi-<variant>.patch into the release tree.
    //
    // So checking the standing /root/photonos-patches/downstream-fixes.patch
    // validates a file no build has read since the variant mechanism landed.
    // It reported a FAIL for a stale Aug-31 copy while both live variant
    // patches applied cleanly - a false alarm on the one check whose whole job
    // is to catch a stale patch. Its companion "build resolves patch" compared
    // the scripts directory's photonos-patches/downstream-fixes.patch
    // against cfg.downstream_patch, which is the same path, so it could never
    // fail. Between them they proved nothing about the patch a build would use.
    let mut variants: Vec<std::path::PathBuf> = std::fs::read_dir(&cfg.variant_patches)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.extension().is_some_and(|x| x == "patch")
                        && p.file_name()
                            .is_some_and(|n| n.to_string_lossy().starts_with("poi-"))
                })
                .collect()
        })
        .unwrap_or_default();
    variants.sort();
    if variants.is_empty() {
        check(
            "variant patches apply",
            false,
            format!("no poi-*.patch in {}", cfg.variant_patches.display()),
        );
    } else {
        for vp in &variants {
            let name = vp
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            // Against the pristine release ref, not the tree: a build leaves
            // SPECS patched, and checking there reported both variants as not
            // applying after every build (2026-09-13).
            let base = format!("origin/{}", cfg.release);
            let (applies, detail) = if t {
                build::applies_to_pristine(&cfg.photon_tree, &base, vp)
            } else {
                (
                    false,
                    format!("{} does not exist", cfg.photon_tree.display()),
                )
            };
            check(&format!("{name} applies"), applies, detail);
        }
    }

    // The embedded canister-equivalent patch LAYERS on a variant patch, so its
    // context carries whatever kernel Release that patch produces. Every time
    // the kernel moves it stops applying, and until this check existed the only
    // way to find out was to start an equivalent build and watch it die four
    // seconds in at [inject:embedded[release]:canister-equivalent] - which on
    // 2026-09-11 happened twice, after the four prebuilt ISOs had already been
    // rebuilt and with `run --all` queued behind it. Check it here, where it
    // costs one `git apply --check` against a throwaway worktree.
    //
    // It can only be checked ON TOP of a variant patch, never against the
    // pristine tree, which is why this is not simply another loop iteration
    // above.
    {
        let dflt = default_poi(cfg).unwrap_or_default();
        let vp = variants.iter().find(|p| {
            !dflt.is_empty() && p.file_name().is_some_and(|n| n.to_string_lossy() == format!("poi-{dflt}.patch"))
        });
        match vp {
            None => check(
                "canister-equivalent applies",
                false,
                format!("no variant patch of the default variant ({}) to layer it on", if dflt.is_empty() { "unreadable variants file" } else { dflt.as_str() }),
            ),
            Some(vp) => {
                let (ok, detail) = build::embedded_applies_over(cfg, vp);
                check("canister-equivalent applies", ok, detail);
            }
        }
    }

    println!("external tools");
    // python3, base64, jq and sshpass are deliberately absent from this list:
    // they were absorbed. ssh is here because it is the instrument, not an
    // implementation detail - see src/guest.rs.
    for tool in ["xorriso", "ssh", "ssh-keygen", "git"] {
        let found = std::env::var("PATH")
            .unwrap_or_default()
            .split(':')
            .map(|d| std::path::Path::new(d).join(tool))
            .find(|p| p.is_file());
        match found {
            Some(p) => check(tool, true, p.display().to_string()),
            None => check(tool, false, "not installed".into()),
        }
    }

    println!("inputs");
    match variants::load_file(&cfg.variants_file) {
        Ok(vs) => {
            let missing: Vec<String> = vs
                .variants
                .iter()
                .map(|v| format!("poi-{}.patch", v.name))
                .filter(|f| !cfg.variant_patches.join(f).exists())
                .collect();
            check(
                "variant patches",
                missing.is_empty(),
                if missing.is_empty() { cfg.variant_patches.display().to_string() } else { format!("missing in {}: {}", cfg.variant_patches.display(), missing.join(" ")) },
            );
        }
        Err(e) => check("variant patches", false, e),
    }
    let isos: Vec<String> = std::fs::read_dir(&cfg.iso_cache)
        .map(|d| {
            d.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    check(
        "iso cache",
        !isos.is_empty(),
        if isos.is_empty() {
            "empty - an ISO must be built first".into()
        } else {
            isos.join(", ")
        },
    );
    let key = cfg.ssh_key();
    check(
        "lab keypair",
        true,
        if key.exists() {
            key.display().to_string()
        } else {
            format!("{} absent - `run` will create it", key.display())
        },
    );

    println!("memory");
    match memory::open(&cfg.memory_db) {
        Ok(c) => check(
            "database",
            true,
            format!("{} finding(s)", memory::count(&c, "finding")),
        ),
        Err(e) => check("database", false, e),
    }

    println!("automation");
    for i in health::automation(&cfg, 900) {
        match i.level {
            health::Level::Ok => check(&i.label, true, i.detail),
            health::Level::Fail => check(&i.label, false, i.detail),
            health::Level::Warn => println!("  [warn] {:<22} {}", i.label, i.detail),
        }
    }

    if bad > 0 {
        return Err(format!("{bad} check(s) failed"));
    }
    println!("\nall checks passed");
    Ok(())
}

fn cmd_plan(cfg: &config::Config, only: Option<&str>) -> Result<(), String> {
    let all = matrix::rows(cfg)?;
    let sel = matrix::select(&all, only)?;
    let mut isos: Vec<String> = sel.iter().map(|p| p.iso_key()).collect();
    isos.sort();
    isos.dedup();

    println!("ISOs required ({}):", isos.len());
    for k in &isos {
        // The request of the first row this ISO serves: every row with this
        // key has the same build-time axes, so any of them names the ISO.
        let row = sel.iter().find(|r| &r.iso_key() == k).ok_or_else(|| format!("ISO key {k}: no row"))?;
        let req = build::IsoRequest::for_row(row, cfg);
        // The same decision `run` takes: present AND built from today's inputs.
        let stale = match build::plan_explained(cfg, &req, false, true) {
            Ok((build::Plan::Cached(_), _)) => None,
            Ok((build::Plan::Build(iso), why)) if iso.exists() => Some(format!(
                "stale ({}), rebuilt by `run --allow-build`",
                why.unwrap_or_else(|| "built from other inputs".to_string())
            )),
            Ok((build::Plan::Build(_), _)) => None,
            Err(why) => Some(format!("cannot be built here: {why}")),
        };
        // the request's own directory: a pinned subrelease's ISO is another
        // file than the mainline one of the same type, variant and canister
        let have = req.dir(cfg).join("photon.iso").exists();
        // "must be built" is an invitation to spend hours, so it must not be
        // printed for an ISO no row on this host can use: every row behind
        // full/2.8/fips0-aarch64 is unrunnable on x86_64, and building it would
        // produce media nothing here can boot.
        let usable = sel
            .iter()
            .any(|r| &r.iso_key() == k && !r.is_unrunnable_here());
        let build_only = sel.iter().filter(|r| &r.iso_key() == k).all(|r| r.is_build_only());
        let state = match (have, usable, &stale) {
            (_, false, _) if !have && build_only => {
                "build-only; not buildable on this host yet (reason under build-only below)".to_string()
            }
            (_, false, _) if !have => {
                "not needed here (every row using it is unrunnable on this host)".to_string()
            }
            (true, _, None) => "cached".to_string(),
            (_, _, Some(why)) => why.clone(),
            (false, _, None) => "must be built".to_string(),
        };
        println!("  {:<34} {}", k, state);
    }

    let (auto, oper): (Vec<_>, Vec<_>) = sel.iter().partition(|p| !p.needs_operator());
    // Build-only rows are listed apart: their verdict is the ISO build, and
    // the reason says whether this host can build it at all.
    let (build_only, blocked): (Vec<_>, Vec<_>) =
        sel.iter().filter(|p| p.is_unrunnable_here()).partition(|p| p.is_build_only());
    println!(
        "\npermutations: {} ({} autonomous, {} need an operator)",
        sel.len(),
        auto.len(),
        oper.len()
    );
    if !build_only.is_empty() {
        println!(
            "  {} build-only (the ISO is built and its contents checked, never installed):",
            build_only.len()
        );
        for p in &build_only {
            println!("    {:<5} {}", p.id, p.unrunnable_reason().unwrap_or_default());
        }
    }
    if !blocked.is_empty() {
        println!("  {} cannot run on this host:", blocked.len());
        for p in &blocked {
            println!(
                "    {:<5} {}",
                p.id,
                p.unrunnable_reason().unwrap_or_default()
            );
        }
    }
    println!(
        "  {:<5} {:<8} {:<7} {:<5} {:<6} {:<5} {:<10} {:<14} {:<18} {:<4} {:<4} {}",
        "ID", "ISO", "POI", "STIG", "FS", "MODE", "VARIANT", "CANISTER", "NET", "SR", "REL", "DOC"
    );
    for p in &sel {
        // The default token is what every row did before the axis existed, so
        // printing it on 36 rows would bury the five that actually vary it.
        let net = if p.net.is_default() {
            "-"
        } else {
            p.net.token.as_str()
        };
        let sr = p.subrelease.map(|n| n.to_string()).unwrap_or_else(|| "-".into());
        let rel = p.release.clone().unwrap_or_else(|| "-".into());
        let doc = if p.is_build_only() { format!("{} (build-only)", p.doc) } else { p.doc.clone() };
        println!(
            "  {:<5} {:<8} {:<7} {:<5} {:<6} {:<5} {:<10} {:<14} {:<18} {:<4} {:<4} {}",
            p.id, p.iso_type, p.poi, p.stig, p.fs, p.mode, p.variant, p.canister, net, sr, rel, doc
        );
    }
    Ok(())
}

fn cmd_status(cfg: &config::Config, jobs: Option<u64>) -> Result<(), String> {
    println!("running VMs");
    match vmware::running(&cfg.vmrun) {
        Ok(v) if v.is_empty() => println!("  (none)"),
        Ok(v) => v.iter().for_each(|l| println!("  {l}")),
        Err(e) => println!("  unavailable: {e}"),
    }

    println!("\ndisk");
    for (label, path) in [
        ("/", "/"),
        ("VM store", cfg.vm_root.to_str().unwrap_or("/")),
    ] {
        match disk::space(path) {
            Some(s) => println!("  {:<10} {}G free ({}% used)", label, s.avail_gb, s.use_pct),
            None => println!("  {:<10} unreadable", label),
        }
    }

    if let Ok(all) = matrix::rows(cfg) {
        let up: Vec<&str> = all
            .iter()
            .filter(|p| vmware::is_running(&cfg.vmrun, &format!("mc-{}", p.id)))
            .map(|p| p.id.as_str())
            .collect();
        if !up.is_empty() {
            println!("\nmatrix VMs up: {}", up.join(", "));
        }
    }

    let vmstore = cfg.vm_root.to_str().unwrap_or("/");
    let (n, why) = disk::max_parallel(vmstore, jobs);
    println!("\nparallel VMs allowed: {n}");
    println!("  {why}");
    match disk::admit(&disk::ISO_BUILD, "/", vmstore) {
        disk::Verdict::Admit => println!("  an ISO build would be admitted"),
        disk::Verdict::Refuse(r) => println!("  an ISO build would be REFUSED: {r}"),
    }
    Ok(())
}

fn cmd_findings(cfg: &config::Config, severity: Option<&str>) -> Result<(), String> {
    let conn = memory::open(&cfg.memory_db)?;
    let f = memory::findings(&conn, severity)?;
    if f.is_empty() {
        println!(
            "no findings{}",
            severity
                .map(|s| format!(" with severity {s}"))
                .unwrap_or_default()
        );
        return Ok(());
    }
    println!("{} finding(s)\n", f.len());
    for x in &f {
        let sev = if x.severity.is_empty() {
            "-".into()
        } else {
            x.severity.clone()
        };
        let st = if x.status.is_empty() {
            "-".into()
        } else {
            x.status.clone()
        };
        println!("  #{:<3} {:<10} {:<10} {}", x.id, sev, st, x.slug);
        if !x.summary.is_empty() {
            let s: String = x.summary.chars().take(100).collect();
            println!("        {s}");
        }
    }
    Ok(())
}

/// Prints the report AND keeps a copy.
///
/// mc-run.sh wrote results/reports/report-<stamp>.txt and pointed
/// report-latest.txt at it, so two runs could be diffed. The port printed to
/// stdout and kept nothing, which makes a regression between runs invisible -
/// the whole point of a matrix is comparing today against yesterday.
fn cmd_report(cfg: &config::Config, only: Option<&str>) -> Result<(), String> {
    let all = matrix::rows(cfg)?;
    let sel = matrix::select(&all, only)?;
    // the exclusions `run` applies; a problem with one (other than a file
    // that does not parse) is a warning, listed under the table
    let (exclusions, warnings) = exclusion::load_for_report(cfg, &all, &sel)?;
    for w in &warnings {
        eprintln!("sharukhan: {w}");
    }
    let out = report::render(
        &sel,
        &|id| report::read(&cfg.results_dir, id),
        &|p| exclusion::in_force(&exclusions, &p.iso_key()).map(|d| d.label()),
        &warnings,
    );
    print!("{out}");

    // Timestamped, so a report never overwrites the one it should be compared
    // against; report-latest.txt is the moving pointer.
    let dir = cfg.results_dir.join("reports");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("sharukhan: could not create {}: {e}", dir.display());
        return Ok(());
    }
    let stamp = job::stamp();
    let file = dir.join(format!("report-{stamp}.txt"));
    match std::fs::write(&file, &out) {
        Ok(()) => {
            let latest = dir.join("report-latest.txt");
            let _ = std::fs::remove_file(&latest);
            let _ = std::fs::write(&latest, &out);
            println!("\nwritten: {}", file.display());
        }
        Err(e) => eprintln!("sharukhan: could not write {}: {e}", file.display()),
    }
    Ok(())
}

/// `sharukhan canister [--rebase-check]`
///
/// Reports which of the three canister states this kernel is in, and with
/// --rebase-check proves whether a canister could actually be created for it.
///
/// The proof matters because rpm cannot give it: %prep applies at --fuzz=0 and
/// stops at the first rejected hunk, so a build reports "a patch broke" and
/// nothing about how far the series has diverged. Running the whole series and
/// forcing through failures is the difference between an afternoon and a
/// project - and it costs seconds against a build's hours.
/// `sharukhan build` - the cascade that replaces runPh4/runPh5*/runPh6.
///
/// The five scripts are one build with different accretions; see buildmode.rs
/// for the table of which fixup landed in which script and why that is a bug
/// rather than a decision. Everything they varied is a flag here.
fn cmd_build(args: &Args, cfg: &config::Config) -> Result<(), String> {
    let release = args.release.clone().unwrap_or_else(|| cfg.release.clone());
    let img = args.img.clone().unwrap_or_else(|| "minimal-iso".into());
    let canister = args.canister.clone().unwrap_or_else(|| "prebuilt".into());
    // where the ISO goes: --out, else the configured ISO store; no guess
    let out = match (&args.out, &cfg.iso_store) {
        (Some(o), _) => o.clone(),
        (None, Some(s)) => s.to_string_lossy().to_string(),
        (None, None) => return Err("sharukhan build needs --out <dir> or MC_ISO_STORE".into()),
    };
    let common = cfg.build_common.clone();
    let nevr = std::env::var("MC_CANISTER_NEVR").ok();

    let patches = cfg.variant_patches.to_string_lossy().to_string();
    let poi = args.poi.clone().map(Ok).unwrap_or_else(|| default_poi(cfg))?;
    // The subrelease pin was two entire scripts differing in one integer.
    let subrelease = match args.subrelease.as_deref() {
        None | Some("mainline") => None,
        Some(sr) => Some(
            sr.parse::<u32>()
                .map_err(|_| format!("--subrelease takes mainline or a two-digit subrelease such as 90, 91 or 93 (got '{sr}')"))?,
        ),
    };
    // a pinned build builds in that subrelease's own root, never in the
    // mainline stage (Config::for_subrelease), as build-iso does
    let base = cfg.for_subrelease(subrelease).build_root.to_string_lossy().to_string();

    // Assembled by `buildmode::spec_for`, which `build::resolve` also calls.
    // Two copies of this list is how the cascade and the legacy path became
    // different builds under one name.
    let mut spec = buildmode::spec_for(
        &base, &common, &release, &out, &img, &canister, nevr, &poi, &patches, subrelease, None,
    )?;
    spec.remote = Some(cfg.photon_remote.clone());

    // Rebuild the image from a stage whose phase-B kernels are already proven,
    // rather than purging and rebuilding them. The purge phase verifies that
    // claim against the RPMs and refuses if it does not hold.
    spec.compose_only = args.compose_only;
    if let Some(l) = &args.packages {
        spec.packages = pkglife::Opts::parse_packages(l)?;
    }
    buildmode::check_packages(&spec)?;

    // Opt-in Hyper-V support. Inserted into the injection list rather than
    // bolted on afterwards, so `--dry-run` shows it in the cascade and the
    // acvp/kat refusal happens at resolve time instead of hours in.
    if args.hyperv {
        let arch = args
            .arch
            .clone()
            .unwrap_or_else(|| std::env::consts::ARCH.to_string());
        let flavours = match args.hyperv_flavours.as_deref() {
            Some(s) => remaster::parse_flavours(s)?,
            None => remaster::flavours_default(),
        };
        buildmode::add_hyperv(&mut spec, &arch, &flavours)?;
    }

    print!("{}", buildmode::render(&spec));
    if args.dry_run {
        println!("\n(dry run: nothing was touched)");
    } else if !args.deliver_only {
        // The cascade runs build.py against the common tree, the stage and
        // fixed-name sandbox containers that every other Photon build uses.
        crate::runner::wait_for_idle(args.wait_idle)?;
        build::refuse_foreign_common_edits(&config::Config::load())?;
    }
    // --deliver-only installs an ISO that already exists into --out, writing
    // the cache side-cars, without running a single build phase. Re-running
    // the cascade to move a file would cost a kernel rebuild, because purge
    // removes both flavours before make by design.
    let produced = if args.deliver_only {
        buildexec::deliver_existing(
            &spec,
            args.iso.as_deref().map(std::path::Path::new),
            &mut |l| println!("{l}"),
        )?
    } else {
        buildexec::execute(&spec, args.dry_run, &mut |l| println!("{l}"))?
    };
    if !args.dry_run {
        println!("{}", produced.display());
    }
    Ok(())
}

/// Make an Azure variant of an ISO that already exists.
///
/// A full aarch64 Photon build on an x86_64 host is hundreds of packages under
/// emulation - days. An Azure variant changes exactly one thing, the kernel
/// config, so this rebuilds the kernel spec alone in a build root bootstrapped
/// from the input ISO's own RPMs and swaps the results into the medium.
fn cmd_remaster(args: &Args) -> Result<(), String> {
    let input = args.input.as_deref().ok_or("remaster needs --in <iso>")?;
    let output = args.out.as_deref().ok_or("remaster needs --out <iso>")?;
    if !args.hyperv {
        return Err(
            "remaster needs --hyperv: it is the only variant implemented, and an \
             unqualified remaster would rewrite an ISO to no effect"
                .to_string(),
        );
    }
    if input == output {
        return Err("--in and --out are the same file; the input must stay intact".to_string());
    }
    let arch = remaster::Arch::parse(args.arch.as_deref().unwrap_or(std::env::consts::ARCH))?;
    let flavours = match args.hyperv_flavours.as_deref() {
        Some(s) => remaster::parse_flavours(s)?,
        None => remaster::flavours_default(),
    };
    // The SPECS checkout has to be the one that BUILT THE INPUT. The live tree
    // has moved on - 5.0 took this kernel through three Releases in a week - and
    // building from it would produce a different kernel under the same name.
    let tree = args
        .photon_tree
        .clone()
        .or(crate::safepath::env_path("MC_REMASTER_PHOTON_TREE")?.map(|p| p.to_string_lossy().into_owned()))
        .ok_or(
            "remaster needs --photon-tree <dir>: a Photon checkout at the commit that built \
             the input ISO. The live tree has moved on, so building from it would produce a \
             different kernel carrying the same name.",
        )?;
    let sources = args
        .sources
        .clone()
        .or(crate::safepath::env_path("MC_REMASTER_SOURCES")?.map(|p| p.to_string_lossy().into_owned()))
        .ok_or("remaster needs --sources <dir>: the declared kernel source tarballs")?;
    let workdir = args
        .builddir
        .clone()
        .or(crate::safepath::env_path("MC_REMASTER_WORKDIR")?.map(|p| p.to_string_lossy().into_owned()))
        .ok_or("remaster needs --builddir <dir>: tens of gigabytes of scratch space")?;
    let only = match args.stage.as_deref() {
        None => vec![],
        Some(s) => s
            .split(',')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(remaster::Stage::parse)
            .collect::<Result<Vec<_>, String>>()?,
    };
    let builder_image = args.builder_image.clone().unwrap_or_else(|| match arch {
        remaster::Arch::Aarch64 => "photon:5.0-arm64".to_string(),
        remaster::Arch::X86_64 => "photon:5.0".to_string(),
    });
    let jobs = args.jobs.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get() as u64)
            .unwrap_or(4)
    }) as usize;

    let spec = remaster::RemasterSpec {
        input: input.into(),
        output: output.into(),
        arch,
        flavours,
        photon_tree: tree.into(),
        sources: sources.into(),
        workdir: workdir.into(),
        builder_image,
        jobs,
        dry: args.dry_run,
        only,
        accel: !args.no_accel,
    };
    println!(
        "remaster {} -> {}",
        spec.input.display(),
        spec.output.display()
    );
    println!(
        "  arch {} / flavours {} / jobs {} / tree {}",
        spec.arch.rpm(),
        spec.flavours.join(","),
        spec.jobs,
        spec.photon_tree.display()
    );
    if spec.arch.emulated_here() {
        println!(
            "  {} on a {} host: the kernel compiles under qemu-user emulation, which is \
             hours rather than minutes",
            spec.arch.rpm(),
            std::env::consts::ARCH
        );
    }
    if args.dry_run {
        println!("  (dry run: nothing is touched)");
    }
    let produced = remaster::execute(&spec, &mut |l| println!("{l}"))?;
    if !args.dry_run {
        println!("{}", spec.output.display());
        if !produced.sha256.is_empty() {
            println!("sha256 {}", produced.sha256);
        }
    }
    Ok(())
}

fn cmd_canister(cfg: &config::Config, rebase_check: bool) -> Result<(), String> {
    let arch = std::env::consts::ARCH;

    // The kernel that will actually be COMPILED, not the one sitting in the
    // tree: the variant patch sets Release, so a decision taken from the
    // pristine spec is a decision about a different kernel. Fall back to the
    // tree only when no variant patch exists yet, and say so.
    // Every variant is read, not just the default. They set the same linux
    // Release today, so any answers - but this command's whole job is to say
    // which canister a kernel can have, and silently answering for one
    // variant when they disagree would be the wrong kind of confident.
    let vs = variants::load_file(&cfg.variants_file)?;
    let dflt = vs.default_variant().name.clone();
    let patch = cfg.variant_patches.join(format!("poi-{dflt}.patch"));
    let kernels: Vec<(String, String)> = vs
        .variants
        .iter()
        .filter_map(|v| {
            let p = cfg.variant_patches.join(format!("poi-{}.patch", v.name));
            p.is_file().then(|| build::kernel_nevr(cfg, &p).ok().map(|k| (v.name.clone(), k))).flatten()
        })
        .collect();
    if kernels.iter().any(|(_, k)| Some(k) != kernels.first().map(|x| &x.1)) {
        let list: Vec<String> = kernels.iter().map(|(v, k)| format!("{v} -> {k}")).collect();
        println!("warning: the installer variants build DIFFERENT kernels ({}); this answers for {dflt}", list.join(", "));
    }
    // The equivalent kernel, because that is what this command is about: the
    // embedded canister patch bumps Release on top of the variant patch, so
    // reading the variant patch alone answers for a kernel that never gets
    // built in this mode.
    let effective = if patch.is_file() {
        build::equivalent_kernel_nevr(cfg, &patch)?
    } else {
        println!("note: no variant patch yet, reading the pristine tree");
        canister::detect(cfg, arch)
            .ok()
            .and_then(|s| match s {
                canister::State::Certified { version } => Some(version),
                canister::State::Equivalent { kernel, .. } => Some(kernel),
                canister::State::Unknown { kernel, .. } => Some(kernel),
                canister::State::Absent { .. } => None,
            })
            .unwrap_or_default()
    };

    let prov = canister::provenance(cfg, effective.clone());
    println!("kernel to be used: {}", prov.effective);
    println!(
        "  fork      origin/{}   {}",
        cfg.release,
        prov.fork.clone().unwrap_or_else(|| "unreadable".into())
    );
    println!(
        "  reference vmware/{}   {}",
        cfg.release,
        prov.upstream.clone().unwrap_or_else(|| "unreadable".into())
    );
    if prov.fork_differs() {
        println!(
            "  WARNING: the fork's kernel differs from the reference. Carrying patches\n  is what a fork is for, but a canister verdict taken here is about the\n  FORK's kernel and does not automatically hold for vmware/{}.",
            cfg.release
        );
    }
    if !prov.unread.is_empty() {
        println!(
            "  WARNING: could not read {} - fetch it before trusting this comparison",
            prov.unread.join(", ")
        );
    }
    if prov.fork.as_deref() != Some(prov.effective.as_str()) && prov.fork.is_some() {
        println!(
            "  note: the build applies a variant patch, so the kernel under test\n  ({}) is ahead of the fork branch ({}) - expected while a PR is open",
            prov.effective,
            prov.fork.clone().unwrap_or_default()
        );
    }
    println!();

    let state = canister::detect_for(cfg, arch, Some(&prov.effective))?;
    println!("state: {}", state.label());
    match &state {
        canister::State::Certified { version } => {
            println!("  an official canister matches this kernel: {version}");
            println!("  this is the only state that carries a CMVP certificate");
        }
        canister::State::Equivalent { kernel, certified } => {
            println!("  kernel under test        {kernel}");
            println!("  newest published         {certified}");
            println!("  no official canister exists at this kernel level, so same-version");
            println!("  coverage needs one built locally: functionally equivalent, NOT validated");
        }
        canister::State::Absent { arch, reason } => {
            println!("  arch {arch}: {reason}");
            println!("  this is a correct outcome, not a failure");
        }
        canister::State::Unknown { kernel, reason } => {
            println!("  kernel under test        {kernel}");
            println!("  the published canister list could not be read: {reason}");
            println!("  no plan is offered - \"build one locally\" and \"we could not look\"");
            println!("  are different claims, and only the first justifies the build");
        }
    }

    // The same three-way question the build asks, or this command would report
    // a decision the build does not take.
    let local = canister::local_canister(&cfg.photon_tree.join("stage/RPMS"), &effective);
    let local_ref = local.as_ref().map(|(n, p)| (n.as_str(), p.as_str()));
    println!("\nplan: {}", match canister::plan_with_local(&state, local_ref) {
        canister::Plan::LinkPublished { version } =>
            format!("link the published canister {version} - no phase A, stays certified"),
        canister::Plan::LinkLocalEquivalent { version, path } =>
            format!("link the equivalent canister already built at {path} ({version}) - no phase A, NOT CMVP validated"),
        canister::Plan::BuildThenLink { version } =>
            format!("phase A: build a canister from {version}; \
phase B: relink linux and linux-esx against it"),
        canister::Plan::Nothing { .. } => "nothing to do on this architecture".to_string(),
        canister::Plan::Refuse { .. } => "REFUSED until the published list can be read".to_string(),
    });
    if !state.is_validated() {
        println!("\nany FIPS verdict taken in this state must be recorded as NOT CMVP validated");
    }
    if !rebase_check {
        if matches!(state, canister::State::Equivalent { .. }) {
            println!("\nrun with --rebase-check to prove the canister series still applies");
        }
        return Ok(());
    }

    // The series must be applied cumulatively for later patches to see earlier
    // ones, on a prepared copy of the kernel tree, never the tree a build uses.
    println!("\nrebase-check runs on the unpacked kernel tree PHOTON_KERNEL_TREE names (not yet wired to unpack the source tarball)");
    let tree = crate::safepath::env_path("PHOTON_KERNEL_TREE")?.ok_or("set PHOTON_KERNEL_TREE to a prepared kernel tree")?;
    if !tree.is_dir() {
        return Err(format!("PHOTON_KERNEL_TREE {} is not a directory", tree.display()));
    }
    let applied = canister::rebase_check(cfg, &tree)?;
    let (mut ok, mut bad) = (0, 0);
    for a in &applied {
        if a.ok {
            ok += 1;
        } else {
            bad += 1;
            println!("  FAILED  {}", a.name);
            for r in &a.rejects {
                println!("            {r}");
            }
        }
    }
    println!(
        "\n{ok} of {} applied clean at --fuzz=0, {bad} failed",
        applied.len()
    );
    if bad > 0 {
        println!("rejects are listed above; %prep would have shown you only the first");
    }
    Ok(())
}

/// `sharukhan mirrors`
///
/// Several SPECS/photon-os-installer patches are COPIES of commits on
/// photon-os-installer PR branches. A copy goes stale silently: a reviewer's
/// change lands on the POI branch, the spec keeps the old text, and the matrix
/// then proves the old text - which is indistinguishable from proving the new
/// one. This compares each copy against what the PUBLISHED branch produces.
///
/// Everything comes from remote-tracking refs after a fetch, deliberately: the
/// point is to prove that what is on the fork is what gets built, not whatever
/// a local working tree happens to hold.
/// `sharukhan branch-check --photon-tree <dir> --target <ref> --branch <ref>`
///
/// Runs the two guards in `branchguard` against a real repository. They exist
/// because both failures were shipped: a changelog entry duplicating one the
/// target had since published, and a replay that kept 136 files a commit had
/// renamed away. Both survived the checks of the day because those checks
/// measured the wrong thing - so this prints WHAT IT MEASURED, never a bare OK.
fn cmd_spec_parity(args: &Args) -> Result<(), String> {
    let list = |v: &Option<String>, d: &[&str]| -> Vec<String> {
        match v {
            Some(s) => s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
            None => d.iter().map(|x| x.to_string()).collect(),
        }
    };
    let base = args.base.as_deref().ok_or("spec-parity needs --base <dir>, the reference tree's root")?;
    let new = args.new.as_deref().ok_or("spec-parity needs --new <dir>, the reworked tree's root")?;
    // without --subreleases: every subrelease the reference tree distinguishes
    let subreleases = match &args.subreleases {
        Some(_) => list(&args.subreleases, &[])
            .iter()
            .map(|s| s.parse::<u32>().map_err(|_| format!("--subreleases: {s} is not a number")))
            .collect::<Result<Vec<_>, _>>()?,
        None => subrel::in_dir(std::path::Path::new(base))?.all,
    };
    let work = std::path::PathBuf::from(args.out.as_deref().ok_or("spec-parity needs --out <dir> for staging and %prep trees")?);
    std::fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
    let plan = specparity::Plan {
        base_root: base.into(),
        new_root: new.into(),
        pkg_dir: args.pkg_dir.clone().unwrap_or_else(|| "linux".into()),
        specs: list(&args.specs, &["linux.spec", "linux-esx.spec"]),
        subreleases,
        arches: list(&args.arch, specparity::DEFAULT_ARCHES),
        modes: list(&args.modes, specparity::DEFAULT_MODES),
        suffixes: list(&args.suffixes, &[]),
        normalize_release: args.normalize_release,
        work,
    };
    println!("spec-parity: base={base} new={new} pkg={} specs={:?}", plan.pkg_dir, plan.specs);
    let bad = specparity::run(&plan, args.prep, &list(&args.neutralize, &[]))?;
    if bad > 0 {
        return Err(format!("{bad} cell(s) differ"));
    }
    Ok(())
}

fn cmd_branch_check(args: &Args) -> Result<(), String> {
    let dir = args
        .photon_tree
        .as_deref()
        .ok_or("branch-check needs --photon-tree <dir>")?;
    let target = args
        .target
        .as_deref()
        .ok_or("branch-check needs --target <ref>, the branch the PR merges into")?;
    let branch = args
        .branch
        .as_deref()
        .ok_or("branch-check needs --branch <ref>, the PR branch under test")?;
    let dir = std::path::Path::new(dir);
    let who = author::resolve(Some(dir))?.line();

    println!(
        "branch-check: target={target} branch={branch} repo={}",
        dir.display()
    );
    let mut bad = 0;

    // The merge-base says what the branch ADDED; the target says whether that
    // version is free. Selecting files by `diff target branch` instead reported
    // every spec the target had moved ahead on as this branch's duplicate.
    let base = branchguard::merge_base(dir, target, branch)?;
    for f in branchguard::changed_spec_files(dir, &base, branch)? {
        let (bt, tt, b) = branchguard::three_texts(dir, &base, target, branch, &f);
        match branchguard::changelog_version_is_new(&bt, &tt, &b) {
            branchguard::Changelog::New { version } => {
                println!("  [ok   ] {f}: adds {version}, not present on {target}")
            }
            branchguard::Changelog::NoneAdded => {
                println!("  [ok   ] {f}: adds no entry (a stacked child extends its parent)")
            }
            branchguard::Changelog::Duplicate {
                version,
                target_date,
            } => {
                bad += 1;
                let when = target_date
                    .map(|d| d.to_string())
                    .unwrap_or_else(|| "an unparseable date".to_string());
                println!(
                    "  [FAIL ] {f}: adds {version}, which {target} already publishes (dated {when}). Renumber."
                );
            }
        }
        if let Err(e) = branchguard::top_entry_is_not_older(&b) {
            bad += 1;
            println!("  [FAIL ] {f}: {e}");
        }
        // One entry per PR and spec, one change line of at most 10 words
        // (memory.db rule changelog-one-entry-one-line).
        // Only a changelog the branch still has: a deleted or moved file, or
        // an include without one, adds no entry here.
        let mine = branchguard::file_at(dir, branch, &f);
        let is_changelog = mine.contains("%changelog")
            || (f.ends_with(".inc") && f.rsplit('/').next().is_some_and(|n| n.contains("changelog")));
        if !is_changelog {
            // a spec whose changelog moved into included files must still
            // carry every entry it had, there
            if f.ends_with(".spec") && !mine.is_empty() {
                let before = branchguard::file_at(dir, &base, &f);
                let dropped = branchguard::dropped_entries(&before, &branchguard::package_changelogs(dir, branch, &f), &who);
                if dropped.is_empty() && before.contains("%changelog") {
                    println!("  [ok   ] {f}: every entry of the base's changelog is kept in the included changelogs");
                }
                for p in dropped {
                    bad += 1;
                    println!("  [FAIL ] {f}: {p}");
                }
            }
            continue;
        }
        let reference = branchguard::package_changelogs(dir, &base, &f);
        let before = branchguard::file_at(dir, &base, &f);
        let problems = branchguard::single_entry_problems(
            &reference,
            &before,
            &mine,
            &who,
            10,
        );
        if problems.is_empty() {
            println!("  [ok   ] {f}: at most one added %changelog entry, one change line of at most 10 words");
        }
        for p in problems {
            bad += 1;
            println!("  [FAIL ] {f}: {p}");
        }
    }

    for rev in branchguard::commits_between(dir, target, branch)? {
        let missed = branchguard::renames_would_be_missed(dir, &rev)?;
        if missed.is_empty() {
            println!(
                "  [ok   ] {}: no renames a replay could drop",
                &rev[..9.min(rev.len())]
            );
        } else {
            println!(
                "  [warn ] {}: {} path(s) a rename-collapsing replay would silently keep, e.g. {}",
                &rev[..9.min(rev.len())],
                missed.len(),
                missed.first().map(String::as_str).unwrap_or("-")
            );
        }
    }

    // The package builder must parse the branch's tree. Gate 49 lost every
    // ISO to `Requires: /usr/bin/tar`, which the builder's SpecData cannot
    // resolve (no spec declares that path in Provides:). The branch is
    // checked out into a temporary worktree and parsed with the builder's
    // own code from the configured build root.
    {
        let cfg = config::Config::load();
        // The common tree a build runs with (common + every common PR), the same
        // one `variant-patches` checks with; the build root's shared common tree
        // only when no variant clone exists yet, and then said so.
        let clone = cfg.work.join("photon-variants");
        let inputs = match clone
            .join(".git")
            .is_dir()
            .then(|| build::common_check_tree(&cfg, &clone, false))
        {
            Some(Ok(tree)) => specdata::Inputs::from_trees(
                &tree,
                cfg.build_root.join(&cfg.release).join("build-config.json"),
            ),
            other => {
                if let Some(Err(e)) = other {
                    println!("  [note ] {e}");
                }
                println!(
                    "  [note ] no variant clone under {}: the package builder of the build root's common tree is used as found",
                    cfg.work.display()
                );
                specdata::Inputs::from_build_root(&cfg.build_root, &cfg.build_common, &cfg.release)
            }
        };
        if let Some(m) = inputs.missing() {
            bad += 1;
            println!("  [FAIL ] package builder parse: cannot run it ({m})");
        } else {
            // one private directory holds both worktrees and the logs
            let scratch = crate::safepath::private_tmp("shk-branch-check")?;
            let wt = scratch.join("branch");
            let added = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["worktree", "add", "--detach", "-q"])
                .arg(&wt)
                .arg(branch)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !added {
                bad += 1;
                println!("  [FAIL ] package builder parse: could not check out {branch}");
            } else {
                let changed: Vec<std::path::PathBuf> =
                    branchguard::changed_spec_files(dir, &base, branch)?
                        .iter()
                        .map(|f| wt.join(f))
                        .collect();
                // A common-line branch IS the package builder and spec checker:
                // it is checked by building the release's specs with its own
                // code, against a pristine checkout of the release branch - not
                // by treating its common SPECS as release specs.
                let rel_wt = scratch.join("release");
                let kind = specresolve::is_common_tree(&wt);
                if kind == Some(true) {
                    // a run that died leaves a stale worktree registration
                    let _ = std::process::Command::new("git")
                        .arg("-C")
                        .arg(dir)
                        .args(["worktree", "prune"])
                        .status();
                }
                let common_ready = kind != Some(true)
                    || std::process::Command::new("git")
                        .arg("-C")
                        .arg(dir)
                        .args(["worktree", "add", "--detach", "-q"])
                        .arg(&rel_wt)
                        .arg(format!("refs/heads/{}", cfg.release))
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                let plan = match (kind, common_ready) {
                    (Some(false), _) => Ok((inputs, wt.join("SPECS"))),
                    (Some(true), true) => {
                        println!(
                            "  [info ] {branch} is a common tree: the release specs of refs/heads/{} are built with its package builder and checked with its spec checker",
                            cfg.release
                        );
                        Ok((
                            specdata::Inputs::from_trees(&wt, rel_wt.join("build-config.json")),
                            rel_wt.join("SPECS"),
                        ))
                    }
                    (Some(true), false) => Err(format!(
                        "{branch} is a common tree, and refs/heads/{} could not be checked out of {} to check it against",
                        cfg.release,
                        dir.display()
                    )),
                    (None, _) => Err(format!(
                        "{branch}: build-config.json names neither a common tree nor a release tree"
                    )),
                };
                match plan.and_then(|(inputs, release_specs)| {
                    specdata::check(
                        &inputs,
                        &release_specs,
                        &changed,
                        &scratch.join("logs"),
                    )
                }) {
                    Ok((n, warnings)) => {
                        println!(
                            "  [ok   ] the package builder parses all {n} specs of {branch} and resolves every requirement; the spec checker accepts its {} changed spec(s)",
                            changed.len()
                        );
                        for w in &warnings {
                            println!("  [warn ] {w}");
                        }
                    }
                    Err(e) => {
                        bad += 1;
                        println!("  [FAIL ] the package builder refuses {branch}: {e}");
                    }
                }
                if kind == Some(true) {
                    let _ = std::process::Command::new("git")
                        .arg("-C")
                        .arg(dir)
                        .args(["worktree", "remove", "--force"])
                        .arg(&rel_wt)
                        .status();
                }
                let _ = std::process::Command::new("git")
                    .arg("-C")
                    .arg(dir)
                    .args(["worktree", "remove", "--force"])
                    .arg(&wt)
                    .status();
                let _ = std::fs::remove_dir_all(&scratch);
            }
        }
    }

    let te = branchguard::executable_paths(dir, target)?;
    let be = branchguard::executable_paths(dir, branch)?;
    println!(
        "  [info ] executable files: {} on {target}, {} on {branch}",
        te.len(),
        be.len()
    );

    if bad > 0 {
        return Err(format!("{bad} problem(s); see above"));
    }
    println!("\nthe branch numbers cleanly against {target}");
    Ok(())
}

/// The variants file against the fork: a listed branch no open PR heads, or
/// an open PR on the release or common line that no section lists.
fn cmd_variants(cfg: &config::Config) -> Result<(), String> {
    let vs = variants::load_file(&cfg.variants_file)?;
    for v in &vs.variants {
        println!("variant {}: {} branch(es), installer {}", v.name, v.branches.len(), variants::installer_branch(v).unwrap_or("-"));
    }
    println!("common: {} branch(es)", vs.common.len());
    let open: Vec<(u64, String, String)> =
        sync::open_prs(&cfg.fork)?.into_iter().map(|p| (p.number, p.head_ref, p.base)).collect();
    let d = variants::drift(&vs, &open, &cfg.release, &cfg.build_common);
    for b in &d.not_open {
        println!("  [STALE] {b}: no open PR on {} has this head (merged, closed or renamed)", cfg.fork);
    }
    for (n, h, base) in &d.unlisted {
        println!("  [NEW  ] #{n} {h} (on {base}) is in no section of {}", cfg.variants_file.label());
    }
    if d.not_open.is_empty() && d.unlisted.is_empty() {
        println!("every listed branch is an open PR head, and every open PR on {} or {} is listed", cfg.release, cfg.build_common);
        Ok(())
    } else {
        Err(format!("{} stale, {} unlisted", d.not_open.len(), d.unlisted.len()))
    }
}

fn cmd_mirrors(cfg: &config::Config) -> Result<(), String> {
    let mut stale = 0;
    let vs = variants::load_file(&cfg.variants_file)?;
    for variant in vs.variants.iter() {
        let branch = build::installer_branch(variant)
            .ok_or_else(|| format!("variant {} has no installer branch", variant.name))?;
        println!("variant {} (installer branch {branch})", variant.name);
        for m in build::verify_mirrors(cfg, branch)? {
            let mark = if m.current { "ok  " } else { "STALE" };
            if !m.current {
                stale += 1;
            }
            println!("  [{mark}] {:<62} {}", m.spec_patch, m.detail);
            if !m.current {
                println!("           tracks {}", m.branch);
            }
        }
    }
    if stale > 0 {
        println!("\n{stale} spec patch copy(ies) are behind the fork.");
        println!(
            "Regenerate them before building: a row built from a stale copy proves the old change."
        );
        return Err("stale mirrors".into());
    }
    println!("\nevery spec copy matches its published photon-os-installer branch");
    Ok(())
}

/// `sharukhan ingest`
///
/// The evidence files are the source of truth; the database is an index derived
/// from them. It had never been derived from anything - 1,111 check records on
/// disk against zero rows in `run`, `permutation` and `check_result`. Idempotent
/// and re-runnable over the whole tree, so keeping the database current is a
/// command rather than a discipline.
fn cmd_ingest(cfg: &config::Config) -> Result<(), String> {
    let s = ingest::all(cfg)?;
    println!(
        "ingested {} run(s), {} permutation result(s), {} check(s), {} package lifecycle record(s)",
        s.runs, s.permutations, s.checks, s.packages
    );
    Ok(())
}

#[cfg(test)]
mod tests {

    /// A release ref behind its remote is an `[info]` line, never a FAIL:
    /// doctor's result does not depend on it.
    #[test]
    fn a_stale_release_ref_is_information_not_a_doctor_failure() {
        use crate::build::tests::{rm_all, stale_origin_root};
        let (tmp, remote, other) = stale_origin_root("doctor");
        let cfg = config::Config::for_test(&tmp);
        let line = release_ref_line(&cfg);
        assert!(line.starts_with("  [info] ") && line.contains("is behind its remote"), "{line}");
        assert!(!line.contains("FAIL"), "{line}");
        let mut fresh = cfg.clone();
        fresh.build_root = tmp.join("no-build-root");
        build::refresh_trees(&build::origin_refs(&fresh), &mut |_| {});
        assert!(release_ref_line(&cfg).starts_with("  [info] "));
        assert!(release_ref_line(&cfg).contains("matches its remote"));
        rm_all(&[&tmp, &remote, &other]);
    }
    use super::*;

    fn args(v: &[&str]) -> Args {
        parse_from(v.iter().map(|s| s.to_string())).unwrap()
    }

    #[test]
    fn build_takes_packages_without_the_lifecycle() {
        let a = args(&["build", "--packages", "linux,linux-esx", "--subrelease", "91"]);
        assert!(a.lifecycle().unwrap().is_none());
        assert_eq!(a.packages.as_deref(), Some("linux,linux-esx"));
    }

    #[test]
    fn packages_elsewhere_still_need_the_lifecycle() {
        let e = args(&["verify", "--id", "k03", "--packages", "bash"]).lifecycle().unwrap_err();
        assert!(e.contains("need --package-lifecycle"), "{e}");
        let ok = args(&["verify", "--id", "k03", "--package-lifecycle", "--packages", "bash"]);
        assert!(ok.lifecycle().unwrap().is_some());
        // pkg-rejudge takes --pkg-policy on its own: it replays a record, it runs no lifecycle
        let r = args(&["pkg-rejudge", "--new", "x.jsonl", "--pkg-policy", "p.json"]);
        assert!(r.lifecycle().unwrap().is_none());
        assert!(args(&["verify", "--id", "k03", "--pkg-policy", "p.json"]).lifecycle().is_err());
    }
}
