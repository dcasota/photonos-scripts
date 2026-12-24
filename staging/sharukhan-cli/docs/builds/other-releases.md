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
| build | `build.py -t minimal-iso` or `-t iso` in the builder container, at the host's thread count. |
| media | the ISO must carry each changed spec's packages at the spec's own version-release, and the installer the tree's spec builds; it is then delivered like any other ISO (cache, `photon.iso`, sha256, `MC_ISO_STORE`). `inputs.txt` records the fork's 4.0 commit, each PR branch commit, the image type, the builder image and the repositories. |

The canister of a 4.0 ISO is the one its kernel spec links (the prebuilt 5.10
canister). `canister=equivalent`, kernel and systemd profiles, pinned
subreleases and Hyper-V variants are 5.0 axes and are refused for 4.0.

## Which checks apply to 4.0

The media gate of a 4.0 ISO compares the installer on the media with the one
its build recorded from the tree's spec; the 5.0 variant patches say nothing
about 4.0.

`v03` (`variant=fips`) is skipped with its reason: FIPS and SELinux are set
through the kickstart key `security`, which photon-os-installer 2.7 does not
know (`Installer.known_keys` at v2.7). The installer refuses a kickstart with
an unknown key, so the row could only ever stall in the installer.

## Downloads are shared, builds run one at a time

build.py fetches every published RPM and every source archive through one
function (`PullSources.downloadFile`). relbuild runs each build.py call under
a small driver that routes those fetches through caches under the work
directory and hard-links the file into the stage:

- `work/published-cache/<release>-<arch>/RPMS`, published RPMs;
- `work/published-cache/SOURCES`, source archives of every release.

build.py still decides which files the tree needs, and still verifies each
source's sha512. A second root of the same release, such as the baseline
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

## Running it

```
sharukhan build-iso --release 4.0 --iso-type minimal --poi 2.7 --allow-build
sharukhan run --only v01,v02 --allow-build
```

`run --all` includes the 4.0 rows; `run --all --own-release` leaves them
out, and a sync's gate runs exactly that: it decides on the configured
release's PRs. Syncing the 4.0 PRs onto vmware's 4.0 is not part of
`sharukhan sync`, which rebases the `5.0` and `common` lines only.

The ISO carries the base commit's name (`photon-minimal-4.0-<commit>.<arch>.iso`):
the PRs are applied on top of `fork/4.0` with HEAD left at the base, so
`sharukhan iso-content` compares the media with the 4.0 line and attributes
every package that differs to the PR that changes it.
