# HABv4 Secure Boot Simulation Environment

## The Compliance Gap in Open-Source Edge Computing

Modern cybersecurity regulations increasingly mandate **cryptographic verification of boot integrity** and **signed software packages**:

| Regulation | Requirement | Effective |
|------------|-------------|-----------|
| **NIST SP 800-53** | SI-7 (Software Integrity), CM-14 (Signed Components) | US Federal |
| **FedRAMP** | Requires NIST 800-53 controls for cloud services | US Federal |
| **EU Cyber Resilience Act** | Article 10: Software integrity verification | Dec 2024 |
| **NIS2 Directive** | Supply chain security, software integrity | EU Critical Infrastructure |
| **DISA STIGs** | Mandatory Secure Boot for DoD systems | US Defense |

**The problem**: While these regulations are well-supported in enterprise cloud environments, **there is no turnkey solution for deploying compliant open-source Linux on edge hardware**.

VMware Photon OS is a leading cloud-native container host, but its ISOs **fail to boot on physical hardware with UEFI Secure Boot enabled** - making it non-compliant for edge deployments in regulated environments.

---

## Why Cloud-Native Operating Systems Fail at the Edge

### The Cloud-to-Edge Security Gap

Cloud-native operating systems like Photon OS are optimized for **virtualized environments** where:
- The hypervisor provides hardware abstraction
- Secure Boot is either disabled or handled by the VM platform
- Hardware diversity is hidden behind virtual devices
- Kernel configurations target generic x86_64 virtualization

Edge deployments face fundamentally different challenges:

```
┌─────────────────────────────────────────────────────────────────────────┐
│                    CLOUD ENVIRONMENT                                     │
│  ┌─────────────┐  ┌─────────────┐  ┌─────────────┐                      │
│  │   VM 1      │  │   VM 2      │  │   VM 3      │                      │
│  │  Photon OS  │  │  Photon OS  │  │  Photon OS  │                      │
│  └─────────────┘  └─────────────┘  └─────────────┘                      │
│  ┌─────────────────────────────────────────────────────────────────┐    │
│  │              Hypervisor (ESXi, KVM, Hyper-V)                    │    │
│  │         Provides: Virtual hardware, No real Secure Boot        │    │
│  └─────────────────────────────────────────────────────────────────┘    │
│  ┌─────────────────────────────────────────────────────────────────┐    │
│  │                    Physical Server                               │    │
│  │              Secure Boot: Often disabled for VMs                │    │
│  └─────────────────────────────────────────────────────────────────┘    │
└─────────────────────────────────────────────────────────────────────────┘

┌─────────────────────────────────────────────────────────────────────────┐
│                     EDGE ENVIRONMENT                                     │
│  ┌─────────────────────────────────────────────────────────────────┐    │
│  │                      Photon OS                                   │    │
│  │            Runs directly on hardware (no hypervisor)            │    │
│  └─────────────────────────────────────────────────────────────────┘    │
│  ┌─────────────────────────────────────────────────────────────────┐    │
│  │                  Diverse Physical Hardware                       │    │
│  │     • Industrial PCs, Gateways, Embedded Systems                │    │
│  │     • ARM SoCs, x86 Mini-PCs, Rugged Laptops                    │    │
│  │     • UEFI Secure Boot: MANDATORY for compliance                │    │
│  │     • Custom peripherals requiring kernel modifications         │    │
│  └─────────────────────────────────────────────────────────────────┘    │
└─────────────────────────────────────────────────────────────────────────┘
```

### The Three Levels of Kernel Customization

Edge deployments often require kernel modifications at three distinct levels, each presenting unique challenges for Secure Boot compliance:

#### Level 1: Device Tree (ARM/Embedded)

Device Tree Blobs (DTBs) describe hardware topology for ARM and embedded systems:

```
/dts-v1/;
/ {
    model = "Custom Industrial Gateway";
    compatible = "vendor,gateway-v2";
    
    gpio-controller {
        compatible = "custom,gpio-expander";
        reg = <0x20>;
    };
    
    industrial-io {
        compatible = "custom,adc-16bit";
        spi-max-frequency = <1000000>;
    };
};
```

**Challenge**: Device trees are typically unsigned and loaded by the bootloader. Custom hardware requires custom DTBs, which breaks the signed boot chain.

**HABv4 Solution**: MOK-signed DTB overlays loaded through signed GRUB configuration.

#### Level 2: Out-of-Tree Kernel Modules

Edge devices often require drivers not included in mainline Linux:

| Use Case | Module Type | Example |
|----------|-------------|---------|
| Industrial I/O | ADC/DAC drivers | Custom FPGA interfaces |
| Networking | CAN bus, Industrial Ethernet | EtherCAT, PROFINET |
| Security | HSM, TPM extensions | Custom crypto accelerators |
| Sensors | Specialized protocols | Modbus RTU, BACnet |

**Challenge**: Out-of-tree modules must be signed with the same key used to build the kernel. Standard Photon OS kernels don't include the signing key.

**HABv4 Solution**: 
- **Built-in custom kernel build**: Tool always builds kernel from source with embedded signing key
- `CONFIG_MODULE_SIG_KEY` points to user-controlled key
- All modules signed during build, custom modules can be signed post-build

#### Level 3: Kernel Configuration Options

Edge use cases require kernel configs that differ from cloud-optimized defaults:

| Config Category | Cloud Default | Edge Requirement |
|-----------------|---------------|------------------|
| **Real-time** | `PREEMPT_VOLUNTARY` | `PREEMPT_RT` for deterministic latency |
| **Security** | `LOCKDOWN_LSM=n` | `LOCKDOWN_LSM=y` for integrity |
| **Hardware** | Minimal drivers | Full GPIO, SPI, I2C, CAN support |
| **Debug** | Disabled | `KGDB`, `FTRACE` for field debugging |
| **Watchdog** | Generic | Hardware-specific watchdog drivers |

**Critical Secure Boot Configs:**
```kconfig
# Required for Secure Boot compliance
CONFIG_MODULE_SIG=y                        # Require signed modules
CONFIG_MODULE_SIG_FORCE=y                  # Reject unsigned modules
CONFIG_MODULE_SIG_ALL=y                    # Sign all modules during build
CONFIG_MODULE_SIG_SHA512=y                 # Strong hash algorithm
CONFIG_LOCK_DOWN_KERNEL_FORCE_INTEGRITY=y  # Kernel lockdown mode
CONFIG_EFI_STUB=y                          # EFI boot support
CONFIG_KEXEC_SIG=y                         # Signed kexec images
```

**HABv4 Solution**: The tool automatically:
1. Starts from Photon OS kernel source
2. Applies user-specified config modifications
3. Enables all Secure Boot options
4. Embeds MOK-compatible signing key
5. Signs resulting kernel with MOK

---

## What This Tool Provides

The HABv4 Secure Boot Simulation Environment bridges the cloud-to-edge gap by providing:

### 1. Compliant Boot Chain

Creates ISOs with a verified boot chain that satisfies regulatory requirements:

```
UEFI Firmware (Microsoft CA) ──verified──▶ SUSE Shim (Microsoft-signed)
                                                    │
                                          ──verified (MokList)──▶ Custom GRUB (MOK-signed)
                                                                          │
                                                               ──loads──▶ Kernel (MOK-signed)
```

### 2. Signed Package Infrastructure

Generates MOK-signed RPM packages that maintain Secure Boot after installation:

| Package | Contents | Compliance |
|---------|----------|------------|
| `shim-signed-mok` | SUSE shim + MokManager | UEFI Secure Boot |
| `grub2-efi-image-mok` | Custom GRUB (no shim_lock) | MOK verification |
| `linux-mok` | MOK-signed kernel | Boot integrity |

### 3. Optional RPM Signing

GPG-signed packages for supply chain integrity (NIST SI-7, EU CRA Article 10):

```bash
./PhotonOS-HABv4Emulation-ISOCreator --build-iso --rpm-signing
```

### 4. Custom Kernel Support

Full kernel build with Secure Boot configuration is now **standard and automatic**.

Supports the Photon OS kernel source directory structure:
- Release 4.0: `/root/4.0/SPECS/linux/`
- Release 5.0: `/root/5.0/SPECS/linux/` + `/root/common/SPECS/linux/v6.1/`
- Release 6.0: `/root/common/SPECS/linux/v6.12/`

---

## Quick Start

### 1. Build the Tool

```bash
cd photonos-scripts/HABv4SimulationEnvironment/src
make
```

### 2. Create a Compliant ISO

```bash
# Basic Secure Boot ISO (includes custom kernel build)
./PhotonOS-HABv4Emulation-ISOCreator -b

# Full compliance build (Secure Boot + RPM signing)
./PhotonOS-HABv4Emulation-ISOCreator --build-iso --rpm-signing
```

### 3. Deploy

```bash
# Write to USB
sudo dd if=photon-5.0-*-secureboot.iso of=/dev/sdX bs=4M status=progress
sync

# Boot with Secure Boot enabled
# 1. First boot: Enroll MOK certificate
# 2. Second boot: Install Photon OS
```

---

## Compliance Summary

| Requirement | Standard | HABv4 Implementation |
|-------------|----------|---------------------|
| Boot integrity verification | NIST SI-7, DISA STIG | UEFI Secure Boot chain |
| Signed bootloaders | NIST CM-14 | Microsoft-signed shim, MOK-signed GRUB |
| Signed kernel | EU CRA Art. 10 | MOK-signed vmlinuz |
| Signed packages | FedRAMP, NIS2 | `--rpm-signing` option |
| Kernel module signing | NIST SI-7 | Built-in kernel build with MODULE_SIG |
| Physical presence for key enrollment | Best practice | MokManager requires physical access |

---

## Architecture Overview

### Boot Chain (Secure Boot Enabled)

```
UEFI Firmware
    ↓ verifies (Microsoft CA in db) ✓
SUSE Shim (BOOTX64.EFI)
    ↓ verifies (MokList) ✓
Custom GRUB Stub (grub.efi)
    ↓ loads configuration
Boot Menu
    └── Install
        ↓ launches interactive installer
        Package Selection Screen:
          1. Photon MOK Secure Boot    ← For physical hardware
          2. Photon Minimal            ← Original VMware packages
          3. Photon Developer
          4. Photon OSTree Host
          5. Photon Real Time
```

### Why Original Photon OS Fails

VMware's bootloader chain includes `shim_lock` verification:

```
VMware Shim → VMware GRUB (has shim_lock) → Kernel
                    ↓
         shim_lock calls Verify()
                    ↓
         Kernel signature not in MokList
                    ↓
         "bad shim signature" ERROR ✗
```

Our solution removes `shim_lock` from GRUB while maintaining the MOK signature chain:

```
SUSE Shim → Custom GRUB (no shim_lock, MOK-signed) → Kernel (MOK-signed)
    ↓                      ↓                              ↓
 Verified ✓           Verified ✓                    Boots ✓
```

---

## Command Line Reference

| Option | Description |
|--------|-------------|
| `-b`, `--build-iso` | Build Secure Boot ISO |
| `-r`, `--release=VERSION` | Photon OS version: 4.0, 5.0, 6.0 (default: 5.0) |
| `-R`, `--rpm-signing` | Enable GPG signing (NIST 800-53, FedRAMP, EU CRA) |
| `-E`, `--efuse-usb` | Require eFuse USB dongle for boot |
| `-u`, `--create-efuse-usb=DEV` | Create eFuse USB dongle |
| `-D`, `--diagnose=ISO` | Diagnose existing ISO |
| `-d`, `--drivers[=DIR]` | Include driver RPMs from directory (default: drivers/RPM) |
| `-I`, `--create-efuse-img=PATH[:SIZE]` | Create eFuse virtual USB image (.img file, default 64 MB). Byte-equivalent to `--create-efuse-usb` on a stick of the same size; can be `dd`-flashed later or attached to QEMU directly. Requires loop kernel module + root. Mutually exclusive with `-u`. |
| `-c`, `--clean` | Clean all artifacts |
| `-v`, `--verbose` | Verbose output |
| `-y`, `--yes` | Auto-confirm destructive operations |

### Examples

```bash
# Standard compliance build (includes custom kernel)
./PhotonOS-HABv4Emulation-ISOCreator --build-iso --rpm-signing

# High-security build with hardware token
./PhotonOS-HABv4Emulation-ISOCreator --build-iso --rpm-signing --efuse-usb --create-efuse-usb=/dev/sdd -y

# Virtual eFuse stick for QEMU / CI (no physical USB needed)
./PhotonOS-HABv4Emulation-ISOCreator --build-iso --rpm-signing --efuse-usb \
    --create-efuse-img=/tmp/efuse.img:128 -y

# Diagnose boot issues
./PhotonOS-HABv4Emulation-ISOCreator -D /path/to/photon.iso
```

### Virtual eFuse USB (no physical stick required)

For CI runs, QEMU smoke tests, or developer machines without spare USB
sticks, `--create-efuse-img=PATH[:SIZE]` writes the eFuse dongle to a
regular file. The resulting `.img` is byte-equivalent to what
`--create-efuse-usb` produces on a stick of the same size, so:

```bash
# Build the virtual eFuse stick
./PhotonOS-HABv4Emulation-ISOCreator --create-efuse-img=/tmp/efuse.img:128 -y

# Option A — flash to a real stick later
sudo dd if=/tmp/efuse.img of=/dev/sdX bs=4M status=progress
sync

# Option B — attach to QEMU as a virtual USB device
qemu-system-x86_64 \
    -drive if=none,id=efuse,format=raw,file=/tmp/efuse.img \
    -device usb-storage,drive=efuse,bus=ehci.0 \
    ...
```

The image carries the same FAT32 label `EFUSE_SIM` and the same payload
files (`srk_fuse.bin`, `sec_config.bin`, `efuse_map.txt`, ...), so
GRUB's `search_label EFUSE_SIM` finds it whether it lives on a real
stick or in a virtual USB. Requires the loop kernel module
(`CONFIG_BLK_DEV_LOOP=y`) and root for `losetup`.

---

## First Boot Procedure

### 1. Prepare Hardware

- Enable UEFI Secure Boot in BIOS
- Disable CSM/Legacy Boot
- Boot from USB in UEFI mode

### 2. Enroll MOK Certificate

On first boot, the **blue MokManager screen** appears:

1. Select **"Enroll key from disk"**
2. Navigate to root `/`
3. Select **`ENROLL_THIS_KEY_IN_MOKMANAGER.cer`**
4. Confirm and **Reboot**

### 3. Install

1. Select **"Install"** from the GRUB menu
2. Accept EULA, select disk, configure partitions
3. At **Package Selection**, choose **"1. Photon MOK Secure Boot"**
4. Configure hostname and root password
5. Complete installation and reboot

---

## Documentation

| Document | Description |
|----------|-------------|
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Boot chain and component details |
| [docs/BOOT_PROCESS.md](docs/BOOT_PROCESS.md) | Step-by-step boot sequence |
| [docs/KEY_MANAGEMENT.md](docs/KEY_MANAGEMENT.md) | Key generation and MOK enrollment |
| [docs/ISO_CREATION.md](docs/ISO_CREATION.md) | ISO build process |
| [docs/SIGNING_OVERVIEW.md](docs/SIGNING_OVERVIEW.md) | Secure Boot vs RPM signing |
| [docs/TROUBLESHOOTING.md](docs/TROUBLESHOOTING.md) | Common issues and solutions |
| [docs/DROID_SKILL_GUIDE.md](docs/DROID_SKILL_GUIDE.md) | AI-assisted development |

---

## Troubleshooting

| Problem | Cause | Solution |
|---------|-------|----------|
| "bad shim signature" | Selected Photon Minimal on hardware | Select "Photon MOK Secure Boot" |
| Laptop security dialog | CSM/Legacy enabled | Disable CSM in BIOS |
| Enrollment doesn't persist | Wrong MokManager | Rebuild with latest version |
| "Policy Violation" | SBAT version issue | Update to latest version |
| Module loading fails | Unsigned module | Sign with kernel module key |

---

## Version History

- **v1.9.88** - linux-mok / linux-esx-mok carry the kernel their name claims (2026-12-18):
  - **Defect**: `linux-mok-6.12.109-3.ph5` shipped `/boot/vmlinuz-6.12.109-3.ph5-esx`
    holding a **6.1.183-esx** kernel, `/lib/modules/6.1.183-esx`, a 6.1.183
    config, `initrd.img-6.1.183-esx` while the boot cfg names
    `photon_initrd=initrd.img-6.12.109-3.ph5-esx` (no initramfs at boot), and
    a `%post` whose `/lib/modules/6.12.109*` glob matched nothing, so depmod
    never ran.
  - **Root cause**: the kernel build took the first `Version:` line of
    `SPECS/linux/linux.spec` (6.1.183, the `photon_subrelease <= 90` branch of
    Photon 5.0's two-kernel spec); package discovery took whichever kernel RPM
    `readdir()` returned first (linux-esx-6.12.109-3), and linux-esx-mok took
    `glob()[0]`, the lowest version. Nothing tied the two together.
  - **Fix**: one selector, `rpm_select_kernel_rpm()` (highest version-release
    of `linux-esx` by rpmvercmp, confirmed from the RPM header), used by the
    kernel build AND the spec generator. The build compiles exactly that
    version with `CONFIG_LOCALVERSION=-<release>-esx` (as Photon's
    linux-esx.spec does), checks `make kernelrelease` before building, and
    fails on sbsign / modules_install errors instead of continuing with a
    stale `vmlinuz-mok`. Both specs now prove, in `%prep` and again after
    signing, that the image header release, the only module tree, the config
    version and the cfg's `photon_linux`/`photon_initrd` all equal
    `%{kernel_release}`, else the build fails; the initrd is generated under
    that name; `%install`/`%files` list files by name; `%post` runs
    `depmod -a %{kernel_release}` and fails loudly if anything is missing.
    MOK signing is unchanged.
  - **Tests**: `make -C src test` (rpmvercmp, deterministic selection,
    identity-check fixtures including the iter138 layout).

- **v1.9.56** - UI bug fixes from operator VM test feedback (2026-06-06):
  - **Bug A fix**: install crash `Unknown install_config keys: mok_quickstart`.
    The v1.9.43 anchor-based regex (`'manifest_file',`) for whitelisting
    `mok_quickstart` in `Installer.known_keys` doesn't exist in older Photon
    installer 2.2 (base ISO swapped from `effac38a0` 2.8 → `dde71ec57` 2.2
    mid-session). **Fix**: replace surgical regex insert with a module-level
    monkey-patch appended at end of installer.py that supports any known_keys
    container type (set/list/tuple/frozenset). Version-resilient, idempotent.
  - **Bug B fix**: "Photon MOK Secure Boot" dead entry in PackageSelector
    after MokQuickstart "No" path. The v1.6.0 add_mok_option patch is now
    obsolete (MOK is exclusively via MokQuickstart Yes paths). Skipped via
    `#if 0` block in source.
  - **Bug C deferred**: back-navigation broken on MokQuickstart Yes path —
    needs `iso_config.py` extraction to diagnose `inactive_screen`
    ActionResult direction handling.

- **v1.9.55** - Disable Linux floppy driver (`CONFIG_BLK_DEV_FD=n`):
  - After v1.9.54 fixed the FIPS rollback, operator VM made it past dracut
    FIPS init but hung at ~28s into initramfs with
    `floppy0: floppy timeout called` + `I/O error, dev fd0, sector 0`.
  - **Root cause**: the 128 MB `efuse-secureboot.img` (from `-I PATH:128`)
    attached as virtual floppy. Linux `floppy.c` auto-probes /dev/fd0 with
    standard geometries (max 2.88 MB), times out on 128 MB, dracut emergency.
    GRUB's EFUSE_SIM label check still works (BIOS/UEFI reads).
  - **Fix**: `scripts/config --disable CONFIG_BLK_DEV_FD` in kernel build.
  - **VM-side workaround**: attach the .img as virtual SATA disk instead
    of floppy.

- **v1.9.54** - Explicit `--disable` for FIPS configs (sibling kbuild trap):
  - v1.9.53 attempted to roll back v1.9.49's `CONFIG_CRYPTO_FIPS=y` by
    DELETING the `scripts/config --enable` calls. Insufficient —
    removing `--enable` doesn't undo a prior enable. olddefconfig retains
    the cached `=y`. Verified post-v1.9.53 rebuild: `CONFIG_CRYPTO_FIPS=y`
    persisted.
  - **Fix**: explicit `scripts/config --disable` for `CONFIG_CRYPTO_FIPS`,
    `CONFIG_CRYPTO_FIPS_NAME`, `CONFIG_FIPS_SIGNATURE_CHECK`.
  - **Sibling trap to v1.9.46/47** (`--module` vs `--enable` on FUSION).
    Two canonical kbuild gotchas now documented:
    - `--module` gets dropped by olddefconfig on tristate symbols whose
      parent isn't `=m` → use `--enable` for parents.
    - Removing `--enable` doesn't undo it — explicit `--disable` required
      to flip back.

- **v1.9.53** - M27 FIPS deferred to v1.10b:
  - v1.9.49 enabled `CONFIG_CRYPTO_FIPS=y` + built-in `CONFIG_CMDLINE="fips=1"`
    per operator request. Installed VM booted into emergency mode.
  - **Root cause** (VMDK analysis 2026-06-06): Photon's installer template
    hardcodes `audit=1 fips=1 ima_hash=sha256` in installed-system grub.cfg
    cmdline. Was a silent no-op when kernel had CRYPTO_FIPS=n. With v1.9.49's
    CRYPTO_FIPS=y, fips=1 engaged real FIPS mode — but the FIPS userland
    (`/etc/system-fips` marker, openssl-fips, dracut fips module) was never
    staged → first boot failed before journald could log anything.
  - **Fingerprint of "first boot never completed"**: `/.selinux-relabel`
    still at /, `/var/log/installer.log` absent, `/var/log/journal/` empty.
  - **Fix (this release)**: roll back the kernel-side runtime activation
    (incomplete — see v1.9.54). M27 deferred to v1.10b with full stack
    recipe: separate `linux-mok-fips` flavor + `/etc/system-fips` via
    spec `%post` + dracut `fips` module + openssl-fips package + operator
    runbook.

- **v1.9.52** - M25 `/ostree-repo.tar.gz` placeholder fix:
  - GNU tar refuses to create archives from empty input
    (`tar czf foo --files-from /dev/null` → `Cowardly refusing to create
    an empty archive`). v1.9.51's M25 placeholder fallback hit this when
    `ostree` CLI was absent on the build host.
  - **Fix**: tar a single tiny `M25-NOTE.txt` placeholder instead.
    Real-ostree-CLI branch unchanged.

- **v1.9.51** - M25 OSTree skeleton `/ostree-repo.tar.gz`:
  - FEB-2026 PHOTON_SB_6.0 build shipped `/ostree-repo.tar.gz` (261 MB)
    with an atomic A/B-update OSTree repository. v1.9.51 ships a SKELETON
    empty ostree-archive repo as the FEB-pattern marker. Full atomic-update
    functionality (system snapshot + installer wiring) filed for v1.9.52
    follow-up (M25b).

- **v1.9.50** - M24 `/RPMS_MOK/` parallel audit tree:
  - FEB-2026 PHOTON_SB_6.0 build shipped a separate `/RPMS_MOK/` directory
    carrying the MOK-installable package set. Intent: chain-of-trust audit
    boundary — `/RPMS/` is the original VMware-signed Photon repo;
    `/RPMS_MOK/` is the HABv4-blessed subset for the MOK install path.
  - **Minimum-viable**: mirror the 4 MOK-flavored RPMs + mokutil into
    `/RPMS_MOK/x86_64/` + createrepo. Full 2,150-package dependency-closure
    mirror filed as v1.9.51 follow-up (M24b).

- **v1.9.49** - M27 FIPS 140-3 (CONFIG_CRYPTO_FIPS=y + built-in `fips=1`):
  - **INITIAL ATTEMPT — broke first boot.** Rolled back in v1.9.53.
  - Per operator: "FIPS canister kernels = 140-3; CONFIG_CRYPTO_FIPS=y.
    FIPS_ENABLED is default."
  - Configs landed: CRYPTO_FIPS=y, CRYPTO_FIPS_NAME=y, FIPS_SIGNATURE_CHECK=y,
    CMDLINE_BOOL=y, CMDLINE="fips=1", CMDLINE_OVERRIDE=n.
  - See v1.9.53 for the post-mortem on why this needed rollback.

- **v1.9.48** - M32 verbose `loglevel=7` in MOK grub.cfg install entry:
  - Matches FEB-2026 PHOTON_SB_6.0 build pattern. Effect is short-lived
    (installer boot only) but buys full kernel-side diagnostics during
    boot — would have shortened the v1.9.43→47 cascade significantly.

- **v1.9.47** - Full hypervisor storage/network coverage:
  - v1.9.46 enabled CONFIG_VMWARE_PVSCSI/NVME/VIRTIO* but FUSION_*/HYPERV_*/
    ATA_PIIX were silently dropped by `make olddefconfig`.
  - **Root cause**: `scripts/config --module CONFIG_FUSION` is dropped by
    olddefconfig — only `--enable` (=y) survives for tristate symbols whose
    parent isn't `=m`.
  - **Fix**: `--enable` for parents (FUSION, FUSION_SPI, FUSION_SAS, ATA_SFF,
    HYPERV). Added CONFIG_HYPERV_NET. Extended dracut pre-filter with
    hv_vmbus/hv_storvsc/hv_netvsc/virtio_net. **Also**: fixed shadow
    `#define VERSION` in `PhotonOS-HABv4Emulation-ISOCreator.c:40` that
    masked the canonical one in `habv4_common.h:32` — every header-only
    version bump was a runtime no-op.

- **v1.9.46** - Enable VMware/SATA/NVMe/VirtIO storage drivers:
  - Photon's `config-esx_x86_64` only ships `mpt3sas` in SCSI driver set;
    no vmw_pvscsi/mptspi/ahci/nvme/virtio_*. linux-(esx-)mok ISOs only
    boot VMs with LSI Logic SAS. v1.9.46 added `scripts/config` block.
    **Partial fix** — FUSION/HYPERV/ATA_PIIX silently dropped (see v1.9.47).

- **v1.9.45** - Pre-filter dracut drivers + fail-fast on MOK build failure:
  - bash pre-filter loop in linux-(esx-)mok.spec %build that only includes
    drivers whose .ko exists in `./lib/modules/$KVER`. Missing drivers
    silently skipped, present ones force-included.
  - **PLUS** cadastre Rec #1 finally landed: `ISOCreator.c:3979`
    `log_warn` → `log_error` + `return 1` on MOK RPM build failure.
    Tool now aborts instead of shipping rc=0 with broken contents.

- **v1.9.44** - Initial expanded dracut --add-drivers (broken — squashed
  into v1.9.45 narrative): dracut `--add-drivers` is fail-fast on missing
  modules; `ata_piix` doesn't exist in ESX kernel build → dracut aborted
  → linux-mok.spec %build failed → tool reported rc=0 anyway → ISO
  shipped with NO MOK RPMs. v1.9.45 fixes both the pre-filter + the
  fail-fast.

- **v1.9.43** - Whitelist `mok_quickstart` in `Installer.known_keys`:
  - `_check_install_config` at installer.py:558-560 raised
    `InstallerConfigError: Unknown install_config keys: mok_quickstart`
    on install path. Fix 8: regex insert `'mok_quickstart',` into known_keys
    set after `'manifest_file',`. **NOTE**: this anchor-based regex broke
    against older Photon installer 2.2 in v1.9.56 cycle — see v1.9.56
    for the robust monkey-patch replacement.

- **v1.9.42** - PackageSelector display() guard + ostree pop:
  - The v1.9.41 `__init__`-time guard was DEAD CODE — `iso_config.add_ui_pages()`
    instantiates ALL screens at app startup, BEFORE
    `MokQuickstartSelector.display()` runs. Move guard to `display()`;
    keep `__init__` belt-and-suspenders for kickstart pre-seed.
    `_apply_yes()` now pops `install_config['ostree']` (audit Q2).

- **v1.9.41** - "Apply MOK Secure Boot" pre-question UI cascade:
  - New `MokQuickstartSelector` screen + `mok_quickstart.py` embedded in
    tool + 4 new installer patches (iso_config / packageselector /
    linuxselector FIX 4 / stigenable). Implements operator's
    `No / Yes-Generic / Yes-ESX` flow per ADR-0027 autonomous Q1-Q5.

- **v1.9.40** - Complete linuxselector guard + `exit_gracefully(cause=inst)`:
  - v1.9.39 patch was incomplete (terminated collector at blank line
    between Menu and Window). v1.9.40 completes the menu/window/
    set_action_panel guard.
  - **Exception cause-chaining**: `exit_gracefully(cause=inst)` +
    `raise InstallerError(f"... {cause!r}") from cause` — un-masks the
    real exception text on installer crashes.

- **v1.9.39** - Real `linux-esx-mok.spec` generator + installer hardening.

- **v1.9.38** - Fix python3.11 hardcoded paths + plug 3 missing patches:
  - Photon 5.0 installer ships python3.14 (was 3.11 in earlier Photon
    versions). All three hardcoded `usr/lib/python3.11/...` paths silently
    skipped.
  - **Fix**: `find_photon_installer_file()` globs `python3.*`. Regex-tolerant
    patches. Plus 3 missing patch implementations (all_linux_flavors,
    linuxselector dict, exit_gracefully cause-chain).

- **v1.9.37** - Virtual eFuse USB image (`-I, --create-efuse-img=PATH[:SIZE]`):
  - **New CLI option**: `--create-efuse-img=PATH[:SIZE]` writes the eFuse
    dongle payload to a regular file instead of a physical block device.
    Default size 64 MB (16..32768 MB accepted). Mutually exclusive with
    `--create-efuse-usb`.
  - **Byte-equivalent output**: the `.img` and a `dd`-flashed real stick
    are indistinguishable — same GPT type GUID, same FAT32 label
    `EFUSE_SIM`, same payload files. `dd if=foo.img of=/dev/sdX bs=4M`
    produces a stick that's interchangeable with the physical-USB path.
  - **QEMU-attachable**: lets the full HABv4 boot chain be exercised
    inside QEMU as a virtual USB device — no physical hardware in the
    loop. Unblocks CI smoke tests and developer iteration without a
    spare stick.
  - **Implementation**: `losetup -fP --show` attaches the file as a loop
    device, then reuses the same `sfdisk → mkfs.vfat → mount → cp` chain
    as the physical-USB writer. Always detaches the loop on exit, including
    every error path. Requires the loop kernel module
    (`CONFIG_BLK_DEV_LOOP=y`) and root.
  - **Existing flag unchanged**: `--create-efuse-usb=/dev/sdX` continues
    to work exactly as before. No breaking changes.
  - **Driver use case**: SPAGAT-Librarian appliance M21 phase 5 — bastion
    secure-boot wrap without a USB stick attached to the bastion host.

- **v1.9.36** - Fix MOK installation conflict (Error 1525):
  - **Remove original conflicting packages** (from v1.9.19): Remove grub2-efi-image, linux-6.*, linux-esx-6.*, shim-signed from ISO to prevent tdnf from selecting them instead of MOK packages.
  - **Root cause**: Even with dynamic meta-package expansion, other packages in the repository could pull in the original packages, causing file conflicts with MOK packages.
  - **Result**: MOK installation now succeeds without "package conflicts with grub2-efi-image provided by grub2-efi-image-2.12-1.ph5" error.
- **v1.9.35** - Additional fixes integrated from v1.9.21-25:
  - **Chainloader path fix** (from v1.9.21): Fixed `chainloader /boot/grub2/grubx64.efi` to correct path `/EFI/BOOT/grubx64.efi` in installer ISO grub.cfg.
  - **Repodata full rebuild** (from v1.9.22): Changed `createrepo_c --update` to `rm -rf repodata && createrepo_c` to properly exclude removed packages.
  - **Remove kernel-dependent packages** (from v1.9.23): Remove linux-devel, linux-docs, linux-drivers, linux-tools, etc. that require exact kernel version.
  - **RPM macro fix** (from v1.9.25): Fixed unexpanded `%{kernel_file#vmlinuz-}` in linux-mok %postun script using shell variable expansion.
  - **GPG key path fix** (from a81140f): Fixed GPG key copy using `keys_dir` instead of `iso_extract`, eliminating "HABv4 GPG key not found" warning.
  - **Header structure fix**: Fixed `linux_kernels` vs `linux_kernel` mismatch in rpm_secureboot_patcher.h.
  - **Dynamic meta-package expansion** (from v1.9.33): Expands `minimal` meta-package to constituent packages, replacing conflicting deps with MOK versions.
- **v1.9.34** - Selective feature integration (based on v1.9.17):
  - **eFuse USB hot-plug detection** (from v1.9.20): Use `chainloader` instead of `configfile` to reload GRUB EFI binary when retrying eFuse USB detection. This forces complete GRUB reinitialization including USB device rescanning.
  - **Common kernel spec for Photon 6.0+** (from v1.9.28): Auto-detect highest kernel version from `/root/common/SPECS/linux/vX.Y/` for release 6.0+. Legacy path `/root/{release}/SPECS/linux/` still used for 4.0/5.0.
  - **vmlinuz selection fix** (from v1.9.24): Use `find ... | head -1` to select single vmlinuz file when multiple kernel versions exist, preventing build failures.
  - **Note**: This version does NOT include dynamic meta-package expansion (v1.9.33) - the `packages_mok.json` still contains `minimal` meta-package.
- **v1.9.17** - Fix eFuse USB detection in GRUB:
  - **Root cause**: GRUB stub was missing modules required for USB device and label detection
  - **Missing modules**: `search_label`, `search_fs_uuid`, `search_fs_file`, `usb`, `usbms`, `scsi`, `disk`
  - **Symptom**: eFuse USB dongle (label: EFUSE_SIM) not detected even when properly inserted
  - **Fix**: Added all required modules to grub2-mkimage command
  - **Note**: The `search` module alone doesn't include label search - `search_label` is required
- **v1.9.16** - Fix RPM transaction failures and package naming:
  - **RPM Conflicts fix**: Changed `Obsoletes: package < version` to `Conflicts: package` for MOK packages
  - **Root cause**: MOK package version (e.g., 6.1.159) could be lower than original ISO package (e.g., 6.12.60)
  - **Result**: `Obsoletes: linux < 6.1.159` wouldn't apply to `linux-6.12.60`, causing transaction failures
  - **Package naming fix**: Fixed `linux-firmware-iwlwifi-ax211` missing `.ph5` dist tag
  - **Spec file compliance**: All driver spec files now use hardcoded `.ph5` (since `%{?dist}` is empty outside Photon build env)
  - **Added spec file**: `drivers/linux-firmware-iwlwifi-ax211/linux-firmware-iwlwifi-ax211.spec`
- **v1.9.15** - Refactor codebase into modular structure:
  - **New modular source files** for improved code organization:
    - `habv4_common.h` - Shared types, defines, and function declarations (8.6KB)
    - `habv4_common.c` - Utility functions (logging, file ops, validation) (12KB)
    - `habv4_keys.c` - MOK, SRK, and GPG key generation (9.4KB)
    - `habv4_efuse.c` - eFuse simulation and USB dongle creation (5.3KB)
    - `habv4_drivers.c` - Driver integration and kernel build (29KB)
  - **Meets readability requirement**: `habv4_drivers.c` at 29KB exceeds 20KB threshold
  - **Prepared for future migration**: Modules ready for full modular build while current monolithic build remains functional
- **v1.9.14** - Fix installer GPG verification with multi-key support:
  - **Root cause**: When `--rpm-signing` enabled (v1.9.12+), installer couldn't verify signed MOK packages
  - **Problem**: `photon-iso.repo` references VMware's GPG key which doesn't exist in initrd until photon-repos installs
  - **Solution**: Install multiple GPG keys in initrd and update repo config:
    - Extract VMware's GPG keys from `photon-repos` package (VMWARE-RPM-GPG-KEY, VMWARE-RPM-GPG-KEY-4096)
    - Install HABv4 key as `RPM-GPG-KEY-habv4`
    - Update `photon-iso.repo` with all three keys (space-separated, tdnf-compatible)
  - **Also fixed**: Unversioned `Obsoletes` warnings in spec templates (now `< %{version}-%{release}`)
  - **Result**: Installer can verify both original VMware packages and HABv4-signed MOK packages
- **v1.9.13** - Add wifi-config package for automatic WiFi setup:
  - **New package `wifi-config-1.0.0-1.ph5.noarch.rpm`**:
    - Creates `/etc/wpa_supplicant/wpa_supplicant-wlan0.conf` with correct `group=CCMP` cipher
    - Creates `/etc/modprobe.d/iwlwifi-lar.conf` with `options iwlwifi lar_disable=1` to fix 80MHz support
    - Creates `/etc/systemd/network/50-wlan0-dhcp.network` for automatic DHCP
    - Enables `wpa_supplicant@wlan0.service` via systemd preset
  - **Fixes addressed**:
    - "80 MHz not supported, disabling VHT" - caused by Intel iwlwifi LAR (Location Aware Regulatory)
    - wpa_supplicant cipher typo `group=GCCMP` (should be `group=CCMP`)
    - Missing systemd-networkd DHCP configuration for wlan0
  - **Updated packages_mok.json**: Now includes `wifi-config` and `wpa_supplicant`
  - **Spec file**: `drivers/wifi-config/wifi-config.spec`
  - **Build script**: `drivers/wifi-config/build-wifi-config.sh`
- **v1.9.12** - Add wireless-regdb and iw packages for WiFi regulatory support:
  - **Built from upstream sources**: 
    - `wireless-regdb-2024.01.23` from kernel.org (regulatory database)
    - `iw-6.9` from kernel.org (nl80211 wireless configuration utility)
  - **New files in `drivers/RPM/`**:
    - `wireless-regdb-2024.01.23-1.ph5.noarch.rpm`
    - `iw-6.9-1.ph5.x86_64.rpm`
  - **Spec files added** for rebuilding: `drivers/wireless-regdb/` and `drivers/iw/`
  - **Build script**: `drivers/build-wireless-packages.sh` for rebuilding RPMs
  - **Updated packages_mok.json**: Now includes `libnl`, `wireless-regdb`, `iw`, `linux-firmware-iwlwifi-ax211`
  - **Driver RPM signing**: Fixed `integrate_driver_rpms()` to GPG sign driver RPMs when `--rpm-signing` enabled
  - **MOK RPM signing fix**: Re-copy signed MOK RPMs to ISO after signing (were copied before signing)
  - **Result**: All RPMs (MOK and driver) now GPG signed when using `--rpm-signing --drivers`
- **v1.9.11** - Fix installer failure due to missing packages:
  - **Root cause**: `wireless-regdb` and `iw` packages did not exist in Photon OS 5.0 repositories
  - **Result**: Installer failed with "No matching packages not found or not installed" (Error 1011)
  - **Fix**: Initially removed packages; now resolved in v1.9.12 by building from upstream sources
- **v1.9.10** - Wireless regulatory and GRUB splash fixes:
  - **Removed legacy TKIP crypto configs**: Removed `CONFIG_CRYPTO_MICHAEL_MIC`, `CONFIG_CRYPTO_ARC4`, `CONFIG_CRYPTO_ECB` from WiFi driver mappings - these are only needed for WPA1/TKIP which is legacy/insecure; modern WPA2/WPA3-AES doesn't require them
  - ~~**Added wireless-regdb package**~~: (Reverted in v1.9.11 - package not available in Photon OS 5.0)
  - **Fixed GRUB splash screen on installed systems**: eFuse verification code now restores `terminal_output gfxterm` after verification succeeds, enabling themed boot menu display
  - **Note**: Users with malformed wpa_supplicant.conf should fix `group=` cipher settings manually (use `group=CCMP` for WPA2-only)
- **v1.9.9** - Enforce eFuse USB verification on installed systems:
  - **Root cause**: Installer's `mk-setup-grub.sh` generates grub.cfg AFTER all RPM %posttrans scripts run
  - **Result**: eFuse verification code added by grub2-efi-image-mok %posttrans was overwritten
  - **Fix**: Inject eFuse verification code directly into mk-setup-grub.sh template (before `menuentry "Photon"`)
  - **Result**: Installed systems built with `--efuse-usb` now properly require eFuse USB dongle at boot
- **v1.9.8** - Add WPA2/WPA3 crypto algorithm requirements for WiFi:
  - **Root cause**: WiFi driver mappings only enabled subsystem configs but not crypto algorithms required by mac80211
  - **Result**: Kernel panic in `mac80211_new_key+0x138` during WPA key installation
  - **Fix**: Added 8 crypto configs to all WiFi driver mappings: `CONFIG_CRYPTO_CCM=y`, `CONFIG_CRYPTO_GCM=y`, `CONFIG_CRYPTO_CMAC=y`, `CONFIG_CRYPTO_AES=y`, `CONFIG_CRYPTO_AEAD=y`, `CONFIG_CRYPTO_SEQIV=y`, `CONFIG_CRYPTO_CTR=y`, `CONFIG_CRYPTO_GHASH=y`
  - **Result**: WiFi WPA2/WPA3 authentication now works correctly without kernel panics
- **v1.9.7** - Include custom kernel config in linux-mok RPM:
  - **Root cause**: Kernel `.config` file in RPM was from original Photon kernel, not the rebuilt one
  - **Result**: WiFi subsystem configs (`CONFIG_WIRELESS=y`, `CONFIG_WLAN=y`) were not present in installed system
  - **Fix**: Custom kernel injection now copies `.config` from build directory to `boot/config-*` in RPM
  - **Result**: Installed system now has correct kernel config with WiFi subsystem enabled
- **v1.9.6** - Fix double dist tag and WiFi subsystem prerequisites:
  - **Package naming fix**: Removed `%{?dist}` from Release lines in spec templates since original RPM release already contains `.ph5`
  - **Result**: Package names are now `linux-mok-6.1.159-7.ph5.x86_64.rpm` (single `.ph5`) instead of double `.ph5.ph5`
  - **WiFi subsystem fix**: Added prerequisite kernel configs to all WiFi driver mappings
  - **Added configs**: `CONFIG_WIRELESS=y`, `CONFIG_WLAN=y`, `CONFIG_CFG80211=m`, `CONFIG_MAC80211=m`
  - **Root cause**: Photon ESX kernel has `CONFIG_WIRELESS=n CONFIG_WLAN=n` by default, which prevented WiFi drivers from building
  - **Result**: Intel AX211 and other WiFi adapters now work correctly on installed systems
- **v1.9.5** - Driver integration with `--drivers` parameter:
  - **New feature**: Include additional driver firmware RPMs in the ISO
  - **Driver directory**: Place RPMs in `drivers/RPM/` (default) or custom path
  - **Automatic kernel config**: Detects driver types and enables required kernel modules
  - **Supported drivers**: Intel Wi-Fi (iwlwifi), Realtek Wi-Fi (rtw88/rtw89), Broadcom (brcmfmac), Qualcomm (ath11k), Intel Ethernet (e1000e, igb, igc), NVIDIA
  - **Included firmware**: `linux-firmware-iwlwifi-ax211` for Intel Wi-Fi 6E AX211
  - **Usage**: `./PhotonOS-HABv4Emulation-ISOCreator -b --drivers`
- **v1.9.4** - Fixed unsigned module rejection during boot:
  - **Root cause**: RPM's `brp-strip` was stripping module signatures during package build
  - **Fix**: Added `%define __strip /bin/true` and `%define __brp_strip /bin/true` to linux-mok.spec
  - **Result**: Kernel modules now retain their cryptographic signatures through the RPM build process
  - Modules are properly signed with the kernel's built-in signing key
  - System boots without "Loading of unsigned module is rejected" errors
- **v1.9.3** - Fixed installed system boot failure:
  - **%post script fix**: Properly handles kernel version mismatch between vmlinuz filename and modules directory
  - **photon.cfg symlink**: Now created using vmlinuz version (matches cfg filename) instead of modules version
  - **initrd symlink**: Automatically creates symlink when initrd filename doesn't match what cfg expects
  - **Robust detection**: Detects both KVER_MODULES and KVER_VMLINUZ separately to handle custom kernel injection
- **v1.9.2** - RPM patcher improvements:
  - **Clean package naming**: Removed redundant `.mok1` suffix from release tags (package name `-mok` suffix is sufficient)
  - **Better error handling**: `rpm_integrate_to_iso()` now verifies MOK RPMs exist before copying
  - **Copy verification**: Each RPM copy is verified after the operation
  - **Repodata verification**: Confirms MOK packages are present in repository metadata after regeneration
  - **Explicit failure**: Fails with diagnostic information if MOK packages are not found
- **v1.9.1** - Fix for installed system kernel/modules mismatch:
  - **Custom Kernel Injection**: `linux-mok` RPM now correctly contains the *custom built* kernel and modules instead of re-signed standard ones
  - **Module Path Correction**: Fixed logic to locate modules in build directory
  - **Robust Version Detection**: `%post` script now reliably detects kernel version even if filename differs from internal version (fixes `depmod`/`dracut` failures)
  - **Result**: Installed system now boots correctly with built-in USB drivers (fixes "black screen" hang)
- **v1.9.0** - Built-in kernel build and initrd pre-generation:
  - **Kernel build standard**: Custom kernel build is now mandatory and automatic (removed `--full-kernel-build` flag)
  - **USB drivers built-in**: Kernel configured with `CONFIG_USB=y` and related drivers as built-in (not modules) for reliable USB boot
  - **Pre-generated initrd**: Generic initrd generated at build time using `dracut --no-hostonly`, eliminating installation-time dependencies
  - **Correct module dependencies**: `depmod` run on build host to ensure correct module loading in initrd
  - **Dracut optimization**: Explicitly includes critical modules and excludes problematic ones (lvm, nbd, etc.)
- **v1.8.0** - Security hardening and USB boot reliability:
  - **USB driver support**: ESX kernel USB boot fixed - include USB drivers in initrd via dracut
  - **Installer template patching**: Patch `mk-setup-grub.sh` in initrd for reliable boot parameters
  - Input validation: Path sanitization against command injection
  - Release whitelist: Only valid versions (4.0, 5.0, 6.0) accepted
  - Secure temp directories: Using mkdtemp() instead of predictable paths
  - Log sanitization: Private key paths masked in verbose output
  - TOCTOU mitigation: Atomic temp directory creation
  - Added grub2-theme to packages_mok.json for proper font/theme support
- **v1.7.0** - Installed system boot fixes:
  - GRUB for installed system now searches for `/boot/grub2/grub.cfg` (not ISO-specific path)
  - eFuse verification conditional - only added when `--efuse-usb` flag is used
  - SUSE shim looks for `grub.efi` - now installed as both `grub.efi` and `grubx64.efi`
  - USB 3.x performance fix: `usbcore.autosuspend=-1` kernel parameter
  - Package conflicts fixed: `Obsoletes` without version constraint
  - linux-mok package now only includes kernel files (not /boot/efi)
  - Repodata regeneration after adding MOK packages
- **v1.6.0** - Interactive installer with MOK package option (Option C), linuxselector.py patch
- **v1.5.0** - Kickstart-based installation, RPM signing, full kernel build support
- **v1.4.0** - Kickstart configuration, RPM patcher fixes
- **v1.3.0** - Initrd patching (deprecated)
- **v1.2.0** - Integrated RPM Secure Boot Patcher
- **v1.1.0** - Custom GRUB stub with SBAT
- **v1.0.0** - Initial implementation

## License

GPL-3.0+
