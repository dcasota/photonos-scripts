# Another release's ISO (4.0)

[← sharukhan overview](../../README.md)

**Who this is for:** Someone running the 4.0 rows of the matrix, or building a
4.0 ISO with or without the fork's 4.0 PRs.

## A release that builds itself

The 5.0 cascade ([Build mode](build-mode.md)) builds the `5.0` tree together
with `common`, where the package builder, the spec checker and build.py live,
and composes the media with an installer image. 4.0 has neither split: its
tree carries its own `build.py`, `support/package-builder`, spec checker and
image builder, its `build-config.json` names no `common-branch-path`, and its
build.py composes the ISO itself with the installer it installs at the tree's
own photon-os-installer version (2.7). A matrix row whose `release` column is
`4.0` (v01-v03) is therefore built by its own path, `relbuild`, and never by
the 5.0 build root's configuration.

| step | what happens |
|---|---|
| tree | `work/rel4.0-root/4.0`, cloned from the gate repository; the fork (`MC_FORK`) is its `fork` remote. A baseline (`--baseline`) has `work/baseline-rel4.0-root`. |
| PRs | the `[release 4.0]` section of `config/variants.conf`. Their commits are cherry-picked onto `fork/4.0`, each commit once; a conflict fails the build and names the branch. An empty section builds the tree as it is. |
| published RPMs | build.py's `pull-stage-rpms` seeds the stage with every RPM the tree's specs produce that Broadcom publishes (`photon_release_4.0_<arch>`, then `photon_updates_4.0_<arch>`; `MC_PUBLISHED_REPOS` replaces the list). Every RPM of a spec the PRs change is removed before and after the seeding, so the PRs' packages are always built from the PRs. |
| stage | only the files the last seeding recorded (`stage/RPMS/.sharukhan-published`) survive into the next build; a local build of an earlier run never does. |
| host fixups | the fixups the 5.0 cascade applies to its trees (`buildmode::HOST_FIXUPS`), on the one tree: `--build=<arch>-unknown-linux-gnu` for OpenJDK's configure on a WSL2 host, python3's PGO training without `test_generators`, sssd's serial `make install`, run-in-chroot.sh keeping fd 255. They run after the stage is seeded and the PRs' changes are read, so a fixed spec is never taken for a changed one, and the next build's checkout resets them. An OpenJDK spec without the line the flag is appended to stops the build before it starts only when the build compiles it: a PR changes it, or a package of it is not in the stage at the spec's version-release. A spec whose packages are published is only reported. The triplet is the media's architecture (aarch64 under emulation: see below). `SPECS/openjdk8` (jdk8u) has no WSL check in its configure and is left as it is. |
| build | `build.py -t minimal-iso` or `-t iso` in the builder container, at the host's thread count. |
| media | the ISO must carry each changed spec's packages at the spec's own version-release, and the installer the tree's spec builds; it is then delivered like any other ISO (cache, `photon.iso`, sha256, `MC_ISO_STORE`). `inputs.txt` records the fork's 4.0 commit, each PR branch's commit (one `pr:<branch>` line each), the image type, the installer version, the builder image and the repositories. |

The canister of a 4.0 ISO is the one its kernel spec links (the prebuilt 5.10
canister). `canister=equivalent`, kernel and systemd profiles, pinned
subreleases and Hyper-V variants are 5.0 axes and are refused for 4.0. A
request's installer (`poi`) must be the one the tree's photon-os-installer
spec builds (2.7 on 4.0); another one is refused, since build.py composes the
media with the tree's own installer only.

A PR changes a package when it changes any file under its `SPECS/<pkg>`
directory: a spec builds from what lies beside it, such as the kernel's
`kernel_cve_patches.inc`, its patches and its configs. Every spec of that
directory is then built from the PR, never taken from a repository. A PR
branch whose commits an earlier branch already brought (a stacked parent
listed after its child) is noted as already applied; only a branch with
nothing over the base is refused as stale.

## Which checks apply to 4.0

The media gate of a 4.0 ISO compares the installer on the media with the one
its build recorded from the tree's spec; the 5.0 variant patches say nothing
about 4.0.

`v03` (`variant=fips`) is skipped with its reason: FIPS and SELinux are set
through the kickstart key `security`, which photon-os-installer 2.7 does not
know (`Installer.known_keys` at v2.7). The installer refuses a kickstart with
an unknown key, so the row could only ever stall in the installer.

## Downloads are shared, builds run one at a time

relbuild runs each build.py call under a small driver that routes build.py's
fetches through caches under the work directory and hard-links the file into
the stage:

- `work/published-cache/<release>-<arch>/RPMS`, published RPMs. Each
  repository's own index (repodata primary) is read once, and every RPM is
  checked against it, cached or not: an RPM it does not list is refused
  without a request; a cached one is used only when it has the sha256 the
  index gives, which its marker (`<file>.sha256`, bound to the file's size,
  mtime and inode) records so an unchanged file is not hashed again, and is
  evicted otherwise; a missing one is downloaded through `<file>.part` and
  enters the cache only with that sha256.
- `work/published-cache/SOURCES/<algo>/<checksum>/<file>`, source archives,
  keyed by the checksum the spec names. A file name another release pins to
  other bytes never meets this one; a cached file that fails its checksum is
  evicted and fetched again.

build.py still decides which files the tree needs. The build runs in the
builder container, which mounts the shared root only; a path argument outside
it is refused before the build starts. A second root of the same release, such as the baseline
beside the gate's, downloads only what the first did not have. Only a
downloaded file enters a cache, so a cache holds published content alone.

A run builds its ISO groups one after another, never two build roots at once,
and in this order:

1. the mainline 5.0 root, because its `stage/SOURCES` is the source cache
   every subrelease root restores from;
2. the pinned subrelease roots, from the lowest subrelease to the highest;
3. another release (4.0), whose published RPMs and sources fill the shared
   caches;
4. the emulated architecture, last: its builds are the slowest, and nothing
   else on this host reuses what they produce.

Within a root, groups keep the matrix's row order. A build starts only when
the work filesystem has at least `MC_MIN_FREE_GB` (default 60) GB free. Below
that the run stops with the free and the required space, rather than start a
root of 40-50 GB that would fill the disk part-way through.

## aarch64 media, built under emulation

A row whose canister is `fips0-aarch64` asks for aarch64 media. VMware on this
x86_64 host cannot run an aarch64 guest, so such a row is **build-only**: its
verdict is the ISO build, the media gate and the media checks
(`oracle::media`), recorded as evidence like any row's, with `install`
recorded as skipped. `build.iso` passes only for media of the row's
architecture: every RPM is aarch64 or noarch, every EFI loader (in
`efiboot.img` and under `EFI/BOOT`) is an aarch64 PE image, and so is every
kernel with an EFI stub.

The one emulated path is aarch64 media on an x86_64 host. It needs the
qemu-aarch64 binfmt handler registered, `enabled` and with flag `F`; the
builder and the matrix read that one probe. On an aarch64 host, aarch64
media build natively (the same base image, no `--platform`), and a row of
any other architecture is skipped with "no emulated path".

A 4.0 aarch64 row (a08, a09) is built by the same relbuild path, in its own
root (`work/rel4.0-root-aarch64`), by the aarch64 builder under the host's
qemu-aarch64 binfmt handler:

- the aarch64 builder is the builder's definition on the official
  `photon:5.0-arm64` image, accepted only with its pinned ID. Its packages are
  resolved by that image's own tdnf against the aarch64 repositories,
  pinned to the host's version-release, and VMware-signed. The pure wheels are
  shared, and each binary wheel is the same requirement's aarch64 file
  (`wheels-aarch64.lock`). Make its lock with
  `sharukhan builder --arch aarch64 lock`;
- the stage is seeded from `photon_release_4.0_aarch64` and
  `photon_updates_4.0_aarch64`, through `work/published-cache/4.0-aarch64`;
- only the packages the PRs change are compiled under emulation;
- the host fixups use the media's architecture: under qemu-user, uname(2) is
  answered by the host kernel, so an emulated build reports `uname -m`
  aarch64 with the host's WSL2 release, OpenJDK's config.guess (17, 21, 25)
  turns that into `aarch64-pc-wsl`, and its configure stops with "Incorrect
  wsl1 installation" unless the spec names `--build=aarch64-unknown-linux-gnu`.

The 5.0 aarch64 rows (a01-a07, c02) have no build path. The 5.0 cascade
drives build.py natively and composes its media with the installer image
sharukhan builds for this host (`poiimage`). An emulated 5.0 build would need
that image for aarch64 on a base image whose provenance is recorded, and the
cascade's stages run in the aarch64 builder. The rows are listed with that
reason and skipped.

## Running it

```
sharukhan build-iso --release 4.0 --iso-type minimal --poi 2.7 --allow-build
sharukhan run --only v01,v02 --allow-build
sharukhan builder --arch aarch64 lock
sharukhan run --only a08 --allow-build
```

`run --all` includes the 4.0 rows; `run --all --own-release` leaves them
out, and a sync's gate runs exactly that: it decides on the configured
release's PRs. Syncing the 4.0 PRs onto vmware's 4.0 is not part of
`sharukhan sync`, which rebases the `5.0` and `common` lines only.

The ISO carries the base commit's name (`photon-minimal-4.0-<commit>.<arch>.iso`):
the PRs are applied on top of `fork/4.0` with HEAD left at the base, so
`sharukhan iso-content` compares the media with the 4.0 line and attributes
every package that differs to the PR that changes it.
