/*
 * rpm_secureboot_patcher.h
 *
 * RPM Secure Boot Patcher - Creates MOK-signed variants of boot packages
 *
 * This subcomponent:
 * 1. Discovers relevant RPM packages (version-agnostic)
 * 2. Generates SPEC files for MOK-signed variants
 * 3. Builds MOK-signed RPMs
 * 4. Integrates them into the ISO alongside originals
 *
 * Copyright 2024 HABv4 Project
 * SPDX-License-Identifier: GPL-3.0+
 */

#ifndef RPM_SECUREBOOT_PATCHER_H
#define RPM_SECUREBOOT_PATCHER_H

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* Package information structure */
typedef struct {
    char *rpm_path;           /* Full path to RPM file */
    char *name;               /* Package name (e.g., "grub2-efi-image") */
    char *version;            /* Version (e.g., "2.12") */
    char *release;            /* Release (e.g., "1.ph5") */
    char *arch;               /* Architecture (e.g., "x86_64") */
    char *spec_path;          /* Path to SPEC file */
    char **files;             /* List of files in package */
    int file_count;
} rpm_package_info_t;

/* Discovered packages structure */
typedef struct {
    /* Original packages */
    rpm_package_info_t *grub_efi;          /* grub2-efi-image */
    rpm_package_info_t *linux_kernel;      /* linux */
    rpm_package_info_t *linux_esx_kernel;  /* linux-esx (v1.9.39+; NULL if only one kernel flavor in repo) */
    rpm_package_info_t *shim_signed;       /* shim-signed */
    rpm_package_info_t *shim;              /* shim (for MokManager source) */

    /* Photon OS release info */
    char *release;                      /* e.g., "5.0" */
    char *dist_tag;                     /* e.g., ".ph5" */
} discovered_packages_t;

/* Build configuration */
typedef struct {
    char *work_dir;           /* Temporary work directory */
    char *specs_dir;          /* Directory for generated SPEC files */
    char *rpmbuild_dir;       /* rpmbuild top directory */
    char *output_dir;         /* Output directory for built RPMs */
    char *source_rpm_dir;     /* Source RPMs directory */
    char *source_specs_dir;   /* Source SPECS directory (e.g., /root/5.0/SPECS) */
    char *mok_key;            /* MOK private key path */
    char *mok_cert;           /* MOK certificate path */
    char *release;            /* Photon OS release (e.g., "5.0") */
    char *keys_dir;           /* Keys directory (for pre-built EFI binaries) */
    char *kernel_build_dir;   /* v1.9.86: <release dir>/kernel-build (custom kernel modules) */
    int verbose;
    int efuse_usb_mode;       /* Enable eFuse USB verification in installed system */
} rpm_build_config_t;

/* Validation result */
typedef struct {
    int signature_valid;      /* sbverify passes */
    int rpm_valid;            /* rpm -K passes */
    int provides_correct;     /* Provides original package */
    int files_present;        /* Expected files exist */
    char *error_message;      /* Error details if any */
} rpm_validation_result_t;

/* Error codes */
typedef enum {
    RPM_PATCH_SUCCESS = 0,
    RPM_PATCH_ERR_DISCOVERY_FAILED = -1,
    RPM_PATCH_ERR_SPEC_NOT_FOUND = -2,
    RPM_PATCH_ERR_SPEC_GENERATION_FAILED = -3,
    RPM_PATCH_ERR_BUILD_FAILED = -4,
    RPM_PATCH_ERR_SIGN_FAILED = -5,
    RPM_PATCH_ERR_VALIDATION_FAILED = -6,
    RPM_PATCH_ERR_INTEGRATION_FAILED = -7,
    RPM_PATCH_ERR_MISSING_DEPENDENCY = -8,
    RPM_PATCH_ERR_OUT_OF_MEMORY = -9,
} rpm_patch_error_t;

/* ============================================================================
 * API Functions
 * ============================================================================ */

/**
 * Discover Secure Boot related packages
 * 
 * Finds packages by the files they provide, not by name patterns.
 * This makes the discovery version-agnostic.
 *
 * @param rpm_dir     Directory containing RPM packages
 * @param specs_dir   Directory containing SPEC files
 * @param release     Photon OS release (e.g., "5.0")
 * @return            Discovered packages structure, or NULL on error
 */
discovered_packages_t* rpm_discover_packages(
    const char *rpm_dir,
    const char *specs_dir,
    const char *release
);

/* ============================================================================
 * Kernel identity (v1.9.88)
 * ============================================================================
 * The custom MOK kernel is built in one step and wrapped into the
 * linux-mok / linux-esx-mok RPMs in another. Both steps must agree on ONE
 * kernel package, and the wrapped image must be the kernel that package's
 * version, release and flavor claim. Before v1.9.88 the build read the
 * first `Version:` line of linux.spec (6.1.183, the photon_subrelease <= 90
 * branch) while discovery took whichever linux* RPM readdir() returned
 * first (linux-esx-6.12.109-3.ph5), so linux-mok-6.12.109-3.ph5 shipped a
 * 6.1.183-esx kernel, an initrd the boot cfg did not name, and a post
 * scriptlet that skipped depmod. */

/** Kernel package the custom kernel is built from and wrapped into. The
 *  kernel build always uses config-esx_<arch>, so the flavor is esx. */
#define HABV4_MOK_KERNEL_PACKAGE "linux-esx"
#define HABV4_MOK_KERNEL_FLAVOR  "esx"

/**
 * Compare two RPM version or release strings (rpmvercmp semantics,
 * including '~' and '^').
 * @return <0, 0 or >0
 */
int rpm_vercmp(const char *a, const char *b);

/**
 * Pick the highest version-release among RPM file names of the form
 * <name>-<version>-<release>.<arch>.rpm. Entries that are not package
 * <name> itself (e.g. <name>-devel-...), source RPMs, and names that do
 * not parse are ignored. Ties keep the first entry.
 *
 * @return index into basenames, or -1 when nothing matched
 */
int rpm_pick_highest_nvr(const char *const *basenames, size_t count,
                         const char *name,
                         char *version, size_t version_size,
                         char *release, size_t release_size);

/**
 * Select the highest version-release RPM of package <name> in rpm_dir
 * (or rpm_dir/x86_64), then confirm NAME/VERSION/RELEASE from the RPM
 * header. Deterministic: does not depend on readdir() order.
 *
 * @return 0 on success, -1 if no matching RPM or the header disagrees
 */
int rpm_select_kernel_rpm(const char *rpm_dir, const char *name,
                          char *rpm_path, size_t rpm_path_size,
                          char *version, size_t version_size,
                          char *release, size_t release_size);

/**
 * POSIX sh fragment defining
 *   habv4_image_release <image>
 *       prints the kernel release embedded in an x86 bzImage setup header
 *       or, for an uncompressed Image, its "Linux version" banner
 *   habv4_check_kernel_identity <root> <kernel_release> <linux_version>
 *       fails unless <root>/boot/vmlinuz-<kernel_release> carries kernel
 *       release <kernel_release>, the only module tree is
 *       <root>/lib/modules/<kernel_release>, config-<kernel_release> is a
 *       Linux <linux_version> config, and linux-<kernel_release>.cfg names
 *       vmlinuz-<kernel_release> and initrd.img-<kernel_release>.
 * Emitted verbatim into the linux-mok / linux-esx-mok specs; it contains
 * no '%', so rpm macro expansion leaves it untouched.
 */
const char *rpm_kernel_identity_check_sh(void);

/**
 * Generate MOK-signed SPEC files
 *
 * Creates new SPEC files for MOK variants of the packages.
 * The generated specs create packages that:
 * - Have "-mok" suffix in name
 * - Provide the same capabilities as originals
 * - Conflict with originals (can't install both)
 *
 * @param config      Build configuration
 * @param packages    Discovered packages
 * @return            0 on success, negative error code on failure
 */
int rpm_generate_mok_specs(
    rpm_build_config_t *config,
    discovered_packages_t *packages
);

/**
 * Build MOK-signed RPM packages
 *
 * Builds the MOK variant packages using rpmbuild.
 * Signs the EFI binaries and kernel with the MOK key.
 *
 * @param config      Build configuration
 * @param packages    Discovered packages
 * @return            0 on success, negative error code on failure
 */
int rpm_build_mok_packages(
    rpm_build_config_t *config,
    discovered_packages_t *packages
);

/**
 * Validate a rebuilt MOK RPM
 *
 * Checks that the RPM is valid and properly signed.
 *
 * @param rpm_path    Path to the rebuilt RPM
 * @param mok_cert    Path to MOK certificate for verification
 * @return            Validation result structure
 */
rpm_validation_result_t* rpm_validate_mok_package(
    const char *rpm_path,
    const char *mok_cert
);

/**
 * Integrate MOK packages into ISO
 *
 * Copies MOK-signed RPMs to the ISO alongside originals.
 * Both sets of packages will be available for installation.
 *
 * @param iso_rpm_dir   ISO's RPMS directory
 * @param config        Build configuration
 * @return              0 on success, negative error code on failure
 */
int rpm_integrate_to_iso(
    const char *iso_rpm_dir,
    rpm_build_config_t *config
);

/**
 * Sign MOK RPM packages with GPG key
 *
 * Signs all MOK-variant RPMs in the output directory using rpmsign.
 * Requires GPG key to be generated first.
 *
 * @param config        Build configuration
 * @param gpg_home      Path to GNUPGHOME directory containing GPG keys
 * @param gpg_key_name  GPG key identifier (Name-Real from key generation)
 * @return              0 on success, negative error code on failure
 */
int rpm_sign_mok_packages(
    rpm_build_config_t *config,
    const char *gpg_home,
    const char *gpg_key_name
);

/**
 * Main entry point - patch and build all Secure Boot RPMs
 *
 * This function:
 * 1. Discovers relevant packages
 * 2. Generates MOK SPEC files
 * 3. Builds MOK-signed RPMs
 * 4. Validates the built packages
 * 5. Integrates them into the ISO
 *
 * @param photon_release_dir   Photon OS release directory (e.g., /root/5.0)
 * @param iso_extract_dir      Extracted ISO directory
 * @param mok_key              Path to MOK private key
 * @param mok_cert             Path to MOK certificate
 * @param verbose              Enable verbose output
 * @param efuse_usb_mode       Enable eFuse USB verification in installed system
 * @param mok_build_dir        v1.9.86: MOK RPM build directory, NULL for the
 *                             documented default /tmp/rpm_mok_build
 * @return                     0 on success, negative error code on failure
 */
int rpm_patch_secureboot_packages(
    const char *photon_release_dir,
    const char *iso_extract_dir,
    const char *mok_key,
    const char *mok_cert,
    int verbose,
    int efuse_usb_mode,
    const char *mok_build_dir   /* v1.9.86: NULL -> /tmp/rpm_mok_build */
);

/* ============================================================================
 * Cleanup Functions
 * ============================================================================ */

/**
 * Free discovered packages structure
 */
void rpm_free_discovered_packages(discovered_packages_t *packages);

/**
 * Free package info structure
 */
void rpm_free_package_info(rpm_package_info_t *pkg);

/**
 * Free validation result structure
 */
void rpm_free_validation_result(rpm_validation_result_t *result);

/**
 * Free build configuration
 */
void rpm_free_build_config(rpm_build_config_t *config);

#endif /* RPM_SECUREBOOT_PATCHER_H */
