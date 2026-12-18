/*
 * rpm_secureboot_patcher.c
 *
 * RPM Secure Boot Patcher - Creates MOK-signed variants of boot packages
 *
 * Copyright 2024 HABv4 Project
 * SPDX-License-Identifier: GPL-3.0+
 */

#include "rpm_secureboot_patcher.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdarg.h>
#include <unistd.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <dirent.h>
#include <errno.h>
#include <glob.h>
#include <time.h>
#include <libgen.h>
#include <ctype.h>

/* ANSI colors */
#define RED     "\x1b[31m"
#define GREEN   "\x1b[32m"
#define YELLOW  "\x1b[33m"
#define BLUE    "\x1b[34m"
#define RESET   "\x1b[0m"

static int g_verbose = 0;

/* ============================================================================
 * Utility Functions
 * ============================================================================ */

static void log_info(const char *fmt, ...) {
    va_list args;
    printf(GREEN "[RPM-PATCH]" RESET " ");
    va_start(args, fmt);
    vprintf(fmt, args);
    va_end(args);
    printf("\n");
}

static void log_error(const char *fmt, ...) {
    va_list args;
    fprintf(stderr, RED "[RPM-PATCH ERROR]" RESET " ");
    va_start(args, fmt);
    vfprintf(stderr, fmt, args);
    va_end(args);
    fprintf(stderr, "\n");
}

static void log_warn(const char *fmt, ...) {
    va_list args;
    printf(YELLOW "[RPM-PATCH WARN]" RESET " ");
    va_start(args, fmt);
    vprintf(fmt, args);
    va_end(args);
    printf("\n");
}

static void log_debug(const char *fmt, ...) {
    if (!g_verbose) return;
    va_list args;
    printf(BLUE "[RPM-PATCH DEBUG]" RESET " ");
    va_start(args, fmt);
    vprintf(fmt, args);
    va_end(args);
    printf("\n");
}

/**
 * Sanitize command for logging - mask private key paths.
 * Security: Prevents sensitive path disclosure in logs.
 */
static const char* sanitize_cmd_for_log(const char *cmd) {
    static char sanitized[2048];
    strncpy(sanitized, cmd, sizeof(sanitized) - 1);
    sanitized[sizeof(sanitized) - 1] = '\0';
    
    /* Mask private key references */
    char *key_pos;
    while ((key_pos = strstr(sanitized, ".key")) != NULL) {
        char *path_start = key_pos;
        while (path_start > sanitized && *path_start != ' ' && *path_start != '\'') {
            path_start--;
        }
        if (*path_start == ' ' || *path_start == '\'') path_start++;
        size_t remaining = strlen(key_pos + 4);
        memmove(path_start + 13, key_pos + 4, remaining + 1);
        memcpy(path_start, "[PRIVATE_KEY]", 13);
    }
    
    return sanitized;
}

static int run_cmd(const char *cmd) {
    if (g_verbose) {
        /* Security: Sanitize command output to mask sensitive paths */
        printf("  $ %s\n", sanitize_cmd_for_log(cmd));
    }
    int ret = system(cmd);
    return WEXITSTATUS(ret);
}

static int run_cmd_output(const char *cmd, char *output, size_t output_size) {
    FILE *fp = popen(cmd, "r");
    if (!fp) return -1;
    
    output[0] = '\0';
    size_t total = 0;
    char buf[256];
    while (fgets(buf, sizeof(buf), fp) && total < output_size - 1) {
        size_t len = strlen(buf);
        if (total + len < output_size) {
            strcat(output, buf);
            total += len;
        }
    }
    
    /* Remove trailing newline */
    size_t len = strlen(output);
    if (len > 0 && output[len-1] == '\n') {
        output[len-1] = '\0';
    }
    
    return pclose(fp);
}

/* Run argv[0] with argv directly (no shell) and capture stdout+stderr into
 * output, like `cmd 2>&1`. Returns the exit status, or -1 if it could not be
 * run. Used where an argument comes from package content, so no file name
 * can be interpreted by a shell. */
static int run_argv_output(const char *const argv[], char *output, size_t output_size) {
    int fds[2];
    if (output_size == 0 || pipe(fds) != 0) return -1;
    output[0] = '\0';
    pid_t pid = fork();
    if (pid < 0) {
        close(fds[0]);
        close(fds[1]);
        return -1;
    }
    if (pid == 0) {
        dup2(fds[1], STDOUT_FILENO);
        dup2(fds[1], STDERR_FILENO);
        close(fds[0]);
        close(fds[1]);
        execvp(argv[0], (char *const *)argv);
        _exit(127);
    }
    close(fds[1]);
    size_t total = 0;
    ssize_t n;
    char buf[256];
    while ((n = read(fds[0], buf, sizeof(buf))) > 0 || (n < 0 && errno == EINTR)) {
        if (n < 0) continue;
        /* Keep reading after the buffer is full so the child never blocks
         * on a full pipe; bytes beyond output_size - 1 are dropped. */
        for (ssize_t i = 0; i < n && total + 1 < output_size; i++) {
            output[total++] = buf[i];
        }
    }
    output[total] = '\0';
    close(fds[0]);
    int status;
    while (waitpid(pid, &status, 0) < 0) {
        if (errno != EINTR) return -1;
    }
    if (total > 0 && output[total - 1] == '\n') output[total - 1] = '\0';
    return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
}

static int file_exists(const char *path) {
    struct stat st;
    return stat(path, &st) == 0;
}

/**
 * Create a secure temporary directory using mkdtemp().
 * Security: Prevents symlink attacks and race conditions.
 */
static char* create_secure_tempdir(const char *prefix) {
    char template[512];
    snprintf(template, sizeof(template), "/tmp/%s_XXXXXX", prefix);
    
    char *result = mkdtemp(template);
    if (!result) {
        return NULL;
    }
    
    chmod(result, 0700);
    return strdup(result);
}

static int mkdir_p(const char *path) {
    char tmp[512];
    char *p = NULL;
    size_t len;

    snprintf(tmp, sizeof(tmp), "%s", path);
    len = strlen(tmp);
    if (tmp[len - 1] == '/')
        tmp[len - 1] = 0;
    
    for (p = tmp + 1; *p; p++) {
        if (*p == '/') {
            *p = 0;
            mkdir(tmp, 0755);
            *p = '/';
        }
    }
    return mkdir(tmp, 0755);
}

static char* strdup_safe(const char *s) {
    return s ? strdup(s) : NULL;
}

/* ============================================================================
 * Package Discovery Functions
 * ============================================================================ */

/**
 * Find RPM that provides a specific file
 */
static char* find_rpm_providing_file(const char *rpm_dir, const char *filepath) {
    char cmd[1024];
    char output[4096];
    DIR *dir;
    struct dirent *entry;
    
    dir = opendir(rpm_dir);
    if (!dir) return NULL;
    
    while ((entry = readdir(dir)) != NULL) {
        if (entry->d_type != DT_REG) continue;
        if (strstr(entry->d_name, ".rpm") == NULL) continue;
        if (strstr(entry->d_name, ".src.rpm") != NULL) continue;
        
        char rpm_path[1024];
        snprintf(rpm_path, sizeof(rpm_path), "%s/%s", rpm_dir, entry->d_name);
        
        /* Check if this RPM provides the file */
        snprintf(cmd, sizeof(cmd), 
            "rpm -qpl '%s' 2>/dev/null | grep -q '^%s$' && echo 'found'",
            rpm_path, filepath);
        
        if (run_cmd_output(cmd, output, sizeof(output)) == 0 && 
            strstr(output, "found") != NULL) {
            closedir(dir);
            return strdup(rpm_path);
        }
    }
    
    closedir(dir);
    return NULL;
}

/**
 * Extract package info from RPM file
 */
static rpm_package_info_t* extract_rpm_info(const char *rpm_path) {
    if (!rpm_path || !file_exists(rpm_path)) return NULL;
    
    rpm_package_info_t *pkg = calloc(1, sizeof(rpm_package_info_t));
    if (!pkg) return NULL;
    
    pkg->rpm_path = strdup(rpm_path);
    
    char cmd[1024];
    char output[256];
    
    /* Get package name */
    snprintf(cmd, sizeof(cmd), "rpm -qp --qf '%%{NAME}' '%s' 2>/dev/null", rpm_path);
    if (run_cmd_output(cmd, output, sizeof(output)) == 0) {
        pkg->name = strdup(output);
    }
    
    /* Get version */
    snprintf(cmd, sizeof(cmd), "rpm -qp --qf '%%{VERSION}' '%s' 2>/dev/null", rpm_path);
    if (run_cmd_output(cmd, output, sizeof(output)) == 0) {
        pkg->version = strdup(output);
    }
    
    /* Get release */
    snprintf(cmd, sizeof(cmd), "rpm -qp --qf '%%{RELEASE}' '%s' 2>/dev/null", rpm_path);
    if (run_cmd_output(cmd, output, sizeof(output)) == 0) {
        pkg->release = strdup(output);
    }
    
    /* Get arch */
    snprintf(cmd, sizeof(cmd), "rpm -qp --qf '%%{ARCH}' '%s' 2>/dev/null", rpm_path);
    if (run_cmd_output(cmd, output, sizeof(output)) == 0) {
        pkg->arch = strdup(output);
    }
    
    log_debug("Extracted info: %s-%s-%s.%s", 
              pkg->name ? pkg->name : "?",
              pkg->version ? pkg->version : "?", 
              pkg->release ? pkg->release : "?",
              pkg->arch ? pkg->arch : "?");
    
    return pkg;
}

/**
 * Find SPEC file for a package
 */
static char* find_spec_for_package(const char *specs_dir, const char *pkg_name) {
    char spec_path[1024];
    
    /* Try exact match first: <pkg_name>/<pkg_name>.spec */
    snprintf(spec_path, sizeof(spec_path), "%s/%s/%s.spec", specs_dir, pkg_name, pkg_name);
    if (file_exists(spec_path)) {
        return strdup(spec_path);
    }
    
    /* Try base name for subpackages (e.g., grub2-efi-image -> grub2) */
    char base_name[256];
    strncpy(base_name, pkg_name, sizeof(base_name) - 1);
    
    /* Remove suffixes like -efi-image, -signed, etc. */
    char *dash = strrchr(base_name, '-');
    while (dash) {
        *dash = '\0';
        snprintf(spec_path, sizeof(spec_path), "%s/%s/%s.spec", specs_dir, base_name, base_name);
        if (file_exists(spec_path)) {
            return strdup(spec_path);
        }
        dash = strrchr(base_name, '-');
    }
    
    return NULL;
}

discovered_packages_t* rpm_discover_packages(
    const char *rpm_dir,
    const char *specs_dir,
    const char *release
) {
    log_info("Discovering Secure Boot packages...");
    
    discovered_packages_t *pkgs = calloc(1, sizeof(discovered_packages_t));
    if (!pkgs) return NULL;
    
    pkgs->release = strdup(release);
    
    /* Determine dist tag from release */
    char dist_tag[32];
    snprintf(dist_tag, sizeof(dist_tag), ".ph%c", release[0]);
    pkgs->dist_tag = strdup(dist_tag);
    
    /* Find grub2-efi-image by the file it provides */
    log_debug("Looking for package providing /boot/efi/EFI/BOOT/grubx64.efi");
    char *grub_rpm = find_rpm_providing_file(rpm_dir, "/boot/efi/EFI/BOOT/grubx64.efi");
    if (grub_rpm) {
        pkgs->grub_efi = extract_rpm_info(grub_rpm);
        if (pkgs->grub_efi) {
            pkgs->grub_efi->spec_path = find_spec_for_package(specs_dir, pkgs->grub_efi->name);
        }
        free(grub_rpm);
        log_info("Found grub2-efi-image: %s-%s", 
                 pkgs->grub_efi->name, pkgs->grub_efi->version);
    }
    
    /* v1.9.88: ONE kernel package, chosen deterministically.
     *
     * The custom kernel (build_linux_kernel) is built from config-esx_<arch>,
     * so its release is <version>-<release>-esx: it can only be wrapped by
     * the linux-esx package of the same version-release. Both linux-mok and
     * linux-esx-mok wrap that package (they share the one signed image and
     * differ only in Name/Conflicts). build_linux_kernel calls the same
     * rpm_select_kernel_rpm() on the same directory, so it builds exactly
     * the kernel release wrapped here; the generated specs prove it again
     * against the image header before and after signing.
     *
     * Before: linux_kernel was "the first RPM in readdir() order providing
     * /boot/vmlinuz-*" (it landed on linux-esx-6.12.109-3.ph5, not on the
     * highest version and not on the generic package the comment assumed),
     * and linux_esx_kernel was glob()[0], the LOWEST version. Neither was
     * tied to the kernel version actually built. */
    log_debug("Selecting %s kernel package in %s", HABV4_MOK_KERNEL_PACKAGE, rpm_dir);
    {
        char krpm[1024], kv[128], kr[128];
        if (rpm_select_kernel_rpm(rpm_dir, HABV4_MOK_KERNEL_PACKAGE, krpm, sizeof(krpm),
                                  kv, sizeof(kv), kr, sizeof(kr)) == 0) {
            pkgs->linux_kernel = extract_rpm_info(krpm);
            pkgs->linux_esx_kernel = extract_rpm_info(krpm);
            if (pkgs->linux_kernel)
                pkgs->linux_kernel->spec_path = find_spec_for_package(specs_dir, pkgs->linux_kernel->name);
            if (pkgs->linux_esx_kernel)
                pkgs->linux_esx_kernel->spec_path = find_spec_for_package(specs_dir, pkgs->linux_esx_kernel->name);
            log_info("Found linux kernel: %s-%s-%s (wrapped by linux-mok and linux-esx-mok)",
                     HABV4_MOK_KERNEL_PACKAGE, kv, kr);
        } else {
            log_error("No usable %s-<version>-<release>.<arch>.rpm in %s (or %s/x86_64)",
                      HABV4_MOK_KERNEL_PACKAGE, rpm_dir, rpm_dir);
        }
    }
    
    /* Find shim-signed by the file it provides */
    log_debug("Looking for package providing /boot/efi/EFI/BOOT/bootx64.efi");
    char *shim_signed_rpm = find_rpm_providing_file(rpm_dir, "/boot/efi/EFI/BOOT/bootx64.efi");
    if (shim_signed_rpm) {
        pkgs->shim_signed = extract_rpm_info(shim_signed_rpm);
        if (pkgs->shim_signed) {
            pkgs->shim_signed->spec_path = find_spec_for_package(specs_dir, pkgs->shim_signed->name);
        }
        free(shim_signed_rpm);
        log_info("Found shim-signed: %s-%s", 
                 pkgs->shim_signed->name, pkgs->shim_signed->version);
    }
    
    /* Find shim (for MokManager source) */
    log_debug("Looking for package providing /usr/share/shim/shimx64.efi");
    char *shim_rpm = find_rpm_providing_file(rpm_dir, "/usr/share/shim/shimx64.efi");
    if (shim_rpm) {
        pkgs->shim = extract_rpm_info(shim_rpm);
        if (pkgs->shim) {
            pkgs->shim->spec_path = find_spec_for_package(specs_dir, pkgs->shim->name);
        }
        free(shim_rpm);
        log_info("Found shim: %s-%s", 
                 pkgs->shim->name, pkgs->shim->version);
    }
    
    /* Verify we found the required packages */
    if (!pkgs->grub_efi || !pkgs->linux_kernel || !pkgs->shim_signed) {
        log_error("Failed to discover all required packages");
        rpm_free_discovered_packages(pkgs);
        return NULL;
    }
    
    log_info("Package discovery complete");
    return pkgs;
}

/* ============================================================================
 * SPEC File Generation
 * ============================================================================ */

/**
 * Generate grub2-efi-image-mok.spec
 * 
 * Uses the pre-built custom GRUB stub (without shim_lock) instead of
 * re-signing VMware's GRUB. VMware's GRUB has shim_lock compiled in,
 * which causes policy violations when booted via SUSE shim.
 */
static int generate_grub_mok_spec(rpm_build_config_t *config, rpm_package_info_t *grub_pkg) {
    char spec_path[1024];
    snprintf(spec_path, sizeof(spec_path), "%s/grub2-efi-image-mok.spec", config->specs_dir);

    /* Generate date string for changelog */
    char date_str[64];
    time_t now = time(NULL);
    struct tm *tm_info = localtime(&now);
    strftime(date_str, sizeof(date_str), "%a %b %d %Y", tm_info);

    FILE *f = fopen(spec_path, "w");
    if (!f) {
        log_error("Failed to create %s", spec_path);
        return -1;
    }

    /* v1.9.72 D3 — IA32 ESP propagation.
     *
     * v1.9.67's extract_ia32_components() places 4 Ventoy-extracted IA32
     * binaries in config->keys_dir. The HABv4 ISO build includes them in
     * /EFI/BOOT/ on the live ISO so the installer media is 32-bit-UEFI
     * bootable. But Photon installer's grub-install equivalent only copies
     * x64 binaries to the target ESP, so post-install /boot/efi/EFI/BOOT/
     * is missing BOOTIA32.EFI / grubia32.efi / grubia32_real.efi / mmia32.efi
     * — a 32-bit UEFI laptop can boot the installer but the installed
     * system isn't 32-bit-UEFI bootable.
     *
     * Fix: bundle the IA32 binaries inside the grub2-efi-image-mok RPM
     * payload. The RPM's install step lands them at /boot/efi/EFI/BOOT/
     * on the target as a side effect of regular package install.
     *
     * All-or-nothing semantics: only embed IA32 if all four source files
     * exist. RPM %files MUST match %install — partial inclusion would
     * fail the build. */
    const char *kd = config->keys_dir ? config->keys_dir : "/root/hab_keys";
    char path_shim[1024], path_pre[1024], path_real[1024], path_mokm[1024];
    snprintf(path_shim, sizeof(path_shim), "%s/shim-ia32.efi", kd);
    snprintf(path_pre,  sizeof(path_pre),  "%s/ventoy-preloader-ia32.efi", kd);
    snprintf(path_real, sizeof(path_real), "%s/ventoy-grub-real-ia32.efi", kd);
    snprintf(path_mokm, sizeof(path_mokm), "%s/MokManager-ia32.efi", kd);
    int ia32_ok = file_exists(path_shim) && file_exists(path_pre)
               && file_exists(path_real) && file_exists(path_mokm);
    char ia32_install_buf[2048] = "";
    if (ia32_ok) {
        log_info("v1.9.72 D3: 4 IA32 binaries present in %s — bundling into grub2-efi-image-mok RPM payload", kd);
        snprintf(ia32_install_buf, sizeof(ia32_install_buf),
            "# v1.9.72 D3: Ventoy-signed IA32 binaries (32-bit UEFI laptop boot)\n"
            "# Source = config->keys_dir, populated by v1.9.67 extract_ia32_components()\n"
            "install -m 0644 %s/shim-ia32.efi %%{buildroot}/boot/efi/EFI/BOOT/BOOTIA32.EFI\n"
            "install -m 0644 %s/ventoy-preloader-ia32.efi %%{buildroot}/boot/efi/EFI/BOOT/grubia32.efi\n"
            "install -m 0644 %s/ventoy-grub-real-ia32.efi %%{buildroot}/boot/efi/EFI/BOOT/grubia32_real.efi\n"
            "install -m 0644 %s/MokManager-ia32.efi %%{buildroot}/boot/efi/EFI/BOOT/mmia32.efi\n",
            kd, kd, kd, kd);
    } else {
        log_warn("v1.9.72 D3: not all 4 IA32 binaries present in %s — RPM will be x64-only (target ESP won't have BOOTIA32.EFI)", kd);
    }
    
    fprintf(f,
        "%%define debug_package %%{nil}\n"
        "\n"
        "# Custom GRUB for MOK Secure Boot with eFuse verification (replaces grub2-efi-image %s-%s)\n"
        "# Uses pre-built GRUB for installed system that requires eFuse USB to boot\n"
        "%%define grub_version %s\n"
        "%%define grub_release %s\n"
        "\n"
        "Summary:    Custom GRUB for MOK Secure Boot with eFuse verification\n"
        "Name:       grub2-efi-image-mok\n"
        "Version:    %%{grub_version}\n"
        "Release:    %%{grub_release}\n"
        "Group:      System Environment/Base\n"
        "License:    GPLv3+\n"
        "Vendor:     HABv4 Project\n"
        "Distribution:   Photon\n"
        "\n"
        "# Provides same capability as original and conflicts with it\n"
        "# Using Conflicts ensures MOK package cannot coexist with ANY version of original\n"
        "Provides:   grub2-efi-image = %%{grub_version}-%%{grub_release}\n"
        "Conflicts:  grub2-efi-image\n"
        "\n"
        "BuildRequires:  grub2-efi\n"
        "BuildRequires:  sbsigntools\n"
        "\n"
        "%%description\n"
        "Custom GRUB for MOK Secure Boot with HABv4 eFuse USB verification.\n"
        "This GRUB requires the eFuse USB dongle (label: EFUSE_SIM) to be present\n"
        "before allowing the system to boot. Signed with MOK key.\n"
        "\n"
        "%%prep\n"
        "# Create embedded config for installed system\n"
        "# This config searches for the root partition and loads the main grub.cfg\n"
        "mkdir -p ./boot/efi/EFI/BOOT\n"
        "cat > ./grub_embedded.cfg << 'GRUBCFG'\n"
        "# Embedded config for installed system GRUB\n"
        "# Use text mode initially to avoid garbled graphics on some hardware\n"
        "terminal_output console\n"
        "# Reset graphics state before loading themed config\n"
        "set gfxmode=auto\n"
        "# Search for root partition by looking for /boot/grub2/grub.cfg\n"
        "search --no-floppy --file --set=root /boot/grub2/grub.cfg\n"
        "set prefix=($root)/boot/grub2\n"
        "configfile ($root)/boot/grub2/grub.cfg\n"
        "GRUBCFG\n"
        "\n"
        "# Create SBAT data\n"
        "cat > ./sbat.csv << 'SBAT'\n"
        "sbat,1,SBAT Version,sbat,1,https://github.com/rhboot/shim/blob/main/SBAT.md\n"
        "grub,3,Free Software Foundation,grub,2.06,https://www.gnu.org/software/grub/\n"
        "SBAT\n"
        "\n"
        "%%build\n"
        "# Build GRUB stub for installed system\n"
        "grub2-mkimage -O x86_64-efi -o ./grub_unsigned.efi -c ./grub_embedded.cfg \\\n"
        "    -p /boot/grub2 --sbat ./sbat.csv \\\n"
        "    normal search search_fs_file search_fs_uuid search_label \\\n"
        "    configfile linux chain fat ext2 part_gpt part_msdos \\\n"
        "    boot echo reboot halt test true loadenv read \\\n"
        "    all_video gfxterm font efi_gop gfxmenu png jpeg tga\n"
        "\n"
        "# Sign with MOK key\n"
        "sbsign --key %%{mok_key} --cert %%{mok_cert} \\\n"
        "       --output ./boot/efi/EFI/BOOT/grubx64.efi ./grub_unsigned.efi\n"
        "cp ./boot/efi/EFI/BOOT/grubx64.efi ./boot/efi/EFI/BOOT/grub.efi\n"
        "\n"
        "%%install\n"
        "install -d %%{buildroot}/boot/efi/EFI/BOOT\n"
        "install -m 0644 ./boot/efi/EFI/BOOT/grubx64.efi %%{buildroot}/boot/efi/EFI/BOOT/\n"
        "install -m 0644 ./boot/efi/EFI/BOOT/grub.efi %%{buildroot}/boot/efi/EFI/BOOT/\n"
        "%s"  /* v1.9.72 D3: optional IA32 install block */
        "\n"
        "%%files\n"
        "%%defattr(-,root,root,-)\n"
        "/boot/efi/EFI/BOOT/grubx64.efi\n"
        "/boot/efi/EFI/BOOT/grub.efi\n"
        "%s"  /* v1.9.72 D3: optional IA32 file list */
        "\n"
        "%%changelog\n"
        "* %s HABv4 Project <habv4@local> %%{grub_version}-%%{grub_release}\n"
        "- Custom GRUB for installed system, signed with MOK key\n"
        "- Built with grub-mkimage with proper search modules\n"
        "%s"  /* v1.9.72 D3: changelog entry for IA32 bundling, if enabled */,
        grub_pkg->version, grub_pkg->release,
        grub_pkg->version,
        grub_pkg->release,
        ia32_install_buf,  /* v1.9.72 D3: install commands or "" */
        ia32_ok ?
            "/boot/efi/EFI/BOOT/BOOTIA32.EFI\n"
            "/boot/efi/EFI/BOOT/grubia32.efi\n"
            "/boot/efi/EFI/BOOT/grubia32_real.efi\n"
            "/boot/efi/EFI/BOOT/mmia32.efi\n" :
            "",
        date_str,
        ia32_ok ? "- v1.9.72 D3: bundle Ventoy IA32 binaries for 32-bit UEFI laptop support\n" : ""
    );
    
    /* Use %posttrans to fix boot parameters AFTER all package operations complete
     * This ensures we run after the installer creates/modifies grub.cfg */
    fprintf(f,
        "\n"
        "%%posttrans\n"
        "# Fix grub.cfg for USB boot reliability and FIPS compatibility\n"
        "# Using %%posttrans ensures this runs AFTER installer finishes grub.cfg\n"
        "# These parameters match the installer ISO for consistent behavior\n"
        "GRUB_CFG=/boot/grub2/grub.cfg\n"
        "if [ -f \"$GRUB_CFG\" ]; then\n"
        "    # Backup original\n"
        "    cp \"$GRUB_CFG\" \"$GRUB_CFG.orig\" 2>/dev/null || true\n"
        "    \n"
        "    # 1. Change gfxpayload=keep to gfxpayload=text for reliable console\n"
        "    sed -i 's/gfxpayload=keep/gfxpayload=text/' \"$GRUB_CFG\"\n"
        "    \n"
        "    # 2. Change terminal_output gfxterm to console for text mode\n"
        "    sed -i 's/terminal_output gfxterm/terminal_output console/' \"$GRUB_CFG\"\n"
        "    \n"
        "    # 3. Add rootwait for USB boot reliability (if not already present)\n"
        "    if ! grep -q 'rootwait' \"$GRUB_CFG\"; then\n"
        "        sed -i '/^[[:space:]]*linux.*\\$photon_linux/s/$/ rootwait/' \"$GRUB_CFG\"\n"
        "    fi\n"
        "    \n"
        "    # 4. Add usbcore.autosuspend=-1 for USB performance (matches ISO)\n"
        "    if ! grep -q 'usbcore.autosuspend' \"$GRUB_CFG\"; then\n"
        "        sed -i '/^[[:space:]]*linux.*\\$photon_linux/s/$/ usbcore.autosuspend=-1/' \"$GRUB_CFG\"\n"
        "    fi\n"
        "    \n"
        "    # 5. Add console=tty0 for explicit VGA console output\n"
        "    if ! grep -q 'console=tty0' \"$GRUB_CFG\"; then\n"
        "        sed -i '/^[[:space:]]*linux.*\\$photon_linux/s/$/ console=tty0/' \"$GRUB_CFG\"\n"
        "    fi\n"
        "fi\n"
    );
    
    /* Conditionally add eFuse verification */
    if (config->efuse_usb_mode) {
        fprintf(f,
            "\n"
            "# Add eFuse USB verification to grub.cfg (HABv4 Security)\n"
            "if [ -f \"$GRUB_CFG\" ]; then\n"
            "    if ! grep -q 'EFUSE_SIM' \"$GRUB_CFG\"; then\n"
            "        cp \"$GRUB_CFG\" \"$GRUB_CFG.bak\"\n"
            "        cat > \"$GRUB_CFG.new\" << 'EFUSEGRUB'\n"
            "# HABv4 Secure Boot with eFuse Verification\n"
            "set efuse_verified=0\n"
            "search --no-floppy --label EFUSE_SIM --set=efuse_disk\n"
            "if [ -n \"$efuse_disk\" ]; then\n"
            "    if [ -f ($efuse_disk)/efuse_sim/srk_fuse.bin ]; then\n"
            "        set efuse_verified=1\n"
            "    fi\n"
            "fi\n"
            "if [ \"$efuse_verified\" = \"0\" ]; then\n"
            "    echo \"\"\n"
            "    echo \"=========================================\"\n"
            "    echo \"  HABv4 SECURITY: eFuse USB Required\"\n"
            "    echo \"=========================================\"\n"
            "    echo \"Insert eFuse USB dongle (label: EFUSE_SIM)\"\n"
            "    echo \"and press any key to rescan USB devices.\"\n"
            "    echo \"\"\n"
            "    echo \"NOTE: Chainloader will reload GRUB to detect new USB devices.\"\n"
            "    read -n 1\n"
            "    # Chainloader reloads GRUB EFI binary, forcing USB device rescan\n"
            "    # configfile only reloads config without rescanning devices\n"
            "    chainloader /EFI/BOOT/grubx64.efi\n"
            "fi\n"
            "EFUSEGRUB\n"
            "        sed '1,/^set default/{ /^set default/!d }' \"$GRUB_CFG.bak\" >> \"$GRUB_CFG.new\"\n"
            "        mv \"$GRUB_CFG.new\" \"$GRUB_CFG\"\n"
            "    fi\n"
            "fi\n"
        );
        log_info("eFuse USB verification will be added to installed system grub.cfg");
    }
    
    fclose(f);
    log_info("Generated %s", spec_path);
    return 0;
}

/* ============================================================================
 * Kernel identity (v1.9.88) - see rpm_secureboot_patcher.h
 * ============================================================================ */

int rpm_vercmp(const char *a, const char *b) {
    if (!a) a = "";
    if (!b) b = "";
    if (strcmp(a, b) == 0) return 0;

    const char *one = a, *two = b;
    while (*one || *two) {
        while (*one && !isalnum((unsigned char)*one) && *one != '~' && *one != '^') one++;
        while (*two && !isalnum((unsigned char)*two) && *two != '~' && *two != '^') two++;

        /* '~' sorts before everything, even the end of the string */
        if (*one == '~' || *two == '~') {
            if (*one != '~') return 1;
            if (*two != '~') return -1;
            one++;
            two++;
            continue;
        }
        /* '^' sorts after the end of the string but before anything else */
        if (*one == '^' || *two == '^') {
            if (!*one) return -1;
            if (!*two) return 1;
            if (*one != '^') return 1;
            if (*two != '^') return -1;
            one++;
            two++;
            continue;
        }
        if (!(*one && *two)) break;

        const char *e1 = one, *e2 = two;
        int isnum;
        if (isdigit((unsigned char)*e1)) {
            while (isdigit((unsigned char)*e1)) e1++;
            while (isdigit((unsigned char)*e2)) e2++;
            isnum = 1;
        } else {
            while (isalpha((unsigned char)*e1)) e1++;
            while (isalpha((unsigned char)*e2)) e2++;
            isnum = 0;
        }
        /* segments of different type: numeric is newer than alpha */
        if (e2 == two) return isnum ? 1 : -1;

        if (isnum) {
            while (one < e1 && *one == '0') one++;
            while (two < e2 && *two == '0') two++;
            size_t l1 = (size_t)(e1 - one), l2 = (size_t)(e2 - two);
            if (l1 != l2) return l1 > l2 ? 1 : -1;
        }
        size_t l1 = (size_t)(e1 - one), l2 = (size_t)(e2 - two);
        int rc = strncmp(one, two, l1 < l2 ? l1 : l2);
        if (rc) return rc < 0 ? -1 : 1;
        if (l1 != l2) return l1 > l2 ? 1 : -1;
        one = e1;
        two = e2;
    }
    if (!*one && !*two) return 0;
    return *one ? 1 : -1;
}

/* Split "<name>-<version>-<release>.<arch>.rpm" for a known <name>.
 * Returns 0 and fills version/release, or -1. */
static int split_rpm_basename(const char *base, const char *name,
                              char *version, size_t vsz,
                              char *release, size_t rsz) {
    size_t nlen = strlen(name);
    size_t blen = strlen(base);
    if (blen <= nlen + 1 || strncmp(base, name, nlen) != 0 || base[nlen] != '-') return -1;
    /* <name>-devel-..., <name>-docs-... are other packages */
    if (!isdigit((unsigned char)base[nlen + 1])) return -1;
    if (blen < 4 || strcmp(base + blen - 4, ".rpm") != 0) return -1;
    if (blen >= 8 && strcmp(base + blen - 8, ".src.rpm") == 0) return -1;

    char vra[256];
    size_t vlen = blen - nlen - 1 - 4;              /* "<version>-<release>.<arch>" */
    if (vlen == 0 || vlen >= sizeof(vra)) return -1;
    memcpy(vra, base + nlen + 1, vlen);
    vra[vlen] = '\0';

    char *dot = strrchr(vra, '.');                   /* strip ".<arch>" */
    if (!dot || dot == vra || dot[1] == '\0') return -1;
    *dot = '\0';
    char *dash = strrchr(vra, '-');                  /* <version>-<release> */
    if (!dash || dash == vra || dash[1] == '\0') return -1;
    *dash = '\0';
    if (strchr(vra, '-')) return -1;                 /* version never contains '-' */
    if (strlen(vra) >= vsz || strlen(dash + 1) >= rsz) return -1;
    snprintf(version, vsz, "%s", vra);
    snprintf(release, rsz, "%s", dash + 1);
    return 0;
}

int rpm_pick_highest_nvr(const char *const *basenames, size_t count,
                         const char *name,
                         char *version, size_t version_size,
                         char *release, size_t release_size) {
    int best = -1;
    char best_v[128] = "", best_r[128] = "";
    for (size_t i = 0; i < count; i++) {
        char v[128], r[128];
        if (!basenames[i] || split_rpm_basename(basenames[i], name, v, sizeof(v), r, sizeof(r)) != 0)
            continue;
        int cmp = 1;
        if (best >= 0) {
            cmp = rpm_vercmp(v, best_v);
            if (cmp == 0) cmp = rpm_vercmp(r, best_r);
        }
        if (cmp > 0) {
            best = (int)i;
            snprintf(best_v, sizeof(best_v), "%s", v);
            snprintf(best_r, sizeof(best_r), "%s", r);
        }
    }
    if (best < 0) return -1;
    if (strlen(best_v) >= version_size || strlen(best_r) >= release_size) return -1;
    snprintf(version, version_size, "%s", best_v);
    snprintf(release, release_size, "%s", best_r);
    return best;
}

int rpm_select_kernel_rpm(const char *rpm_dir, const char *name,
                          char *rpm_path, size_t rpm_path_size,
                          char *version, size_t version_size,
                          char *release, size_t release_size) {
    /* rpm_dir is sometimes <stage>/RPMS/x86_64 and sometimes <stage>/RPMS */
    const char *layouts[2] = { "%s/%s-[0-9]*.rpm", "%s/x86_64/%s-[0-9]*.rpm" };
    for (int li = 0; li < 2; li++) {
        char pat[1024];
        snprintf(pat, sizeof(pat), layouts[li], rpm_dir, name);
        glob_t gl;
        memset(&gl, 0, sizeof(gl));
        if (glob(pat, 0, NULL, &gl) != 0 || gl.gl_pathc == 0) {
            globfree(&gl);
            continue;
        }
        const char **bases = calloc(gl.gl_pathc, sizeof(*bases));
        if (!bases) {
            globfree(&gl);
            return -1;
        }
        for (size_t i = 0; i < gl.gl_pathc; i++) {
            const char *slash = strrchr(gl.gl_pathv[i], '/');
            bases[i] = slash ? slash + 1 : gl.gl_pathv[i];
        }
        int idx = rpm_pick_highest_nvr(bases, gl.gl_pathc, name,
                                       version, version_size, release, release_size);
        free(bases);
        if (idx < 0) {
            globfree(&gl);
            continue;
        }
        if (strlen(gl.gl_pathv[idx]) >= rpm_path_size) {
            globfree(&gl);
            return -1;
        }
        snprintf(rpm_path, rpm_path_size, "%s", gl.gl_pathv[idx]);
        globfree(&gl);

        /* The file name chose it; the RPM header must agree. */
        char out[1024];
        const char *const argv[] = {
            "rpm", "-qp", "--nosignature", "--nodigest",
            "--qf", "HABV4NVR %{NAME} %{VERSION} %{RELEASE}\\n",
            rpm_path, NULL
        };
        if (run_argv_output(argv, out, sizeof(out)) != 0) {
            log_error("rpm -qp failed for %s", rpm_path);
            return -1;
        }
        char want[512];
        snprintf(want, sizeof(want), "HABV4NVR %s %s %s", name, version, release);
        const char *line = out;
        int ok = 0;
        while (line && *line) {
            const char *nl = strchr(line, '\n');
            size_t len = nl ? (size_t)(nl - line) : strlen(line);
            if (len == strlen(want) && strncmp(line, want, len) == 0) {
                ok = 1;
                break;
            }
            line = nl ? nl + 1 : NULL;
        }
        if (!ok) {
            log_error("%s: header does not say %s-%s-%s", rpm_path, name, version, release);
            return -1;
        }
        log_info("Selected %s-%s-%s (highest version-release of %s in %s)",
                 name, version, release, name, rpm_dir);
        return 0;
    }
    return -1;
}

/* POSIX sh; no '%' anywhere (it is emitted into rpm spec scriptlets). */
static const char KERNEL_IDENTITY_CHECK_SH[] =
    "# --- HABv4 kernel identity check (v1.9.88) ---\n"
    "habv4_image_release() {\n"
    "    _img=\"$1\"\n"
    "    [ -f \"$_img\" ] || return 1\n"
    "    if [ \"$(dd if=\"$_img\" bs=1 skip=514 count=4 2>/dev/null)\" = \"HdrS\" ]; then\n"
    "        # x86 boot protocol: le16 kernel_version at 0x20e, string at 0x200 + it\n"
    "        _b=$(od -An -v -t u1 -j 526 -N 2 \"$_img\")\n"
    "        _lo=$(echo $_b | cut -d ' ' -f 1)\n"
    "        _hi=$(echo $_b | cut -d ' ' -f 2)\n"
    "        case \"$_lo$_hi\" in ''|*[!0-9]*) return 1 ;; esac\n"
    "        _off=$((_lo + 256 * _hi))\n"
    "        [ \"$_off\" -gt 0 ] || return 1\n"
    "        dd if=\"$_img\" bs=1 skip=$((_off + 512)) count=256 2>/dev/null \\\n"
    "            | tr '\\000' '\\n' | head -n 1 | cut -d ' ' -f 1\n"
    "    else\n"
    "        LC_ALL=C grep -a -o -m 1 'Linux version [^ ]*' \"$_img\" | head -n 1 | cut -d ' ' -f 3\n"
    "    fi\n"
    "}\n"
    "habv4_ki_err() {\n"
    "    echo \"[ERROR] kernel identity: $*\" >&2\n"
    "    _ki_fail=1\n"
    "}\n"
    "habv4_check_kernel_identity() {\n"
    "    _root=\"$1\"\n"
    "    _krel=\"$2\"\n"
    "    _kver=\"$3\"\n"
    "    _ki_fail=0\n"
    "    if [ -z \"$_root\" ] || [ -z \"$_krel\" ] || [ -z \"$_kver\" ]; then\n"
    "        habv4_ki_err \"usage: habv4_check_kernel_identity ROOT KERNEL_RELEASE LINUX_VERSION\"\n"
    "        return 1\n"
    "    fi\n"
    "    case \"$_krel\" in\n"
    "        \"$_kver\"|\"$_kver\"-*) ;;\n"
    "        *) habv4_ki_err \"kernel release $_krel is not a $_kver release\" ;;\n"
    "    esac\n"
    "    _img=\"$_root/boot/vmlinuz-$_krel\"\n"
    "    if [ ! -f \"$_img\" ]; then\n"
    "        habv4_ki_err \"boot/vmlinuz-$_krel missing\"\n"
    "    else\n"
    "        _got=$(habv4_image_release \"$_img\")\n"
    "        [ \"$_got\" = \"$_krel\" ] || habv4_ki_err \"boot/vmlinuz-$_krel holds a '${_got:-unreadable}' kernel, the package claims $_krel\"\n"
    "    fi\n"
    "    for _f in \"$_root\"/boot/vmlinuz-*; do\n"
    "        [ -e \"$_f\" ] || continue\n"
    "        [ \"$_f\" = \"$_img\" ] || habv4_ki_err \"unexpected kernel image ${_f#$_root/}\"\n"
    "    done\n"
    "    for _d in \"$_root\"/lib/modules/*; do\n"
    "        [ -e \"$_d\" ] || continue\n"
    "        [ \"$_d\" = \"$_root/lib/modules/$_krel\" ] || habv4_ki_err \"module tree ${_d#$_root/} does not belong to kernel $_krel\"\n"
    "    done\n"
    "    [ -d \"$_root/lib/modules/$_krel\" ] || habv4_ki_err \"lib/modules/$_krel missing\"\n"
    "    _cfg=\"$_root/boot/config-$_krel\"\n"
    "    if [ ! -f \"$_cfg\" ]; then\n"
    "        habv4_ki_err \"boot/config-$_krel missing\"\n"
    "    else\n"
    "        _cv=$(awk '$1 ~ /^#+$/ && $2 ~ /^Linux\\// && $4 == \"Kernel\" && $5 == \"Configuration\" { print $3; exit }' \"$_cfg\")\n"
    "        [ \"$_cv\" = \"$_kver\" ] || habv4_ki_err \"boot/config-$_krel is a Linux '${_cv:-unknown}' config, the package claims $_kver\"\n"
    "    fi\n"
    "    _bcfg=\"$_root/boot/linux-$_krel.cfg\"\n"
    "    if [ ! -f \"$_bcfg\" ]; then\n"
    "        habv4_ki_err \"boot/linux-$_krel.cfg missing\"\n"
    "    else\n"
    "        grep -qxF \"photon_linux=vmlinuz-$_krel\" \"$_bcfg\" || habv4_ki_err \"linux-$_krel.cfg does not set photon_linux=vmlinuz-$_krel\"\n"
    "        grep -qxF \"photon_initrd=initrd.img-$_krel\" \"$_bcfg\" || habv4_ki_err \"linux-$_krel.cfg does not set photon_initrd=initrd.img-$_krel\"\n"
    "    fi\n"
    "    [ \"$_ki_fail\" -eq 0 ] || return 1\n"
    "    echo \"[INFO] kernel identity OK: vmlinuz, modules, config and boot cfg are all $_krel\"\n"
    "    return 0\n"
    "}\n"
    "# --- end HABv4 kernel identity check ---\n";

const char *rpm_kernel_identity_check_sh(void) {
    return KERNEL_IDENTITY_CHECK_SH;
}

/* Write text, replacing every "@TAG@" with tag. The text goes into the spec
 * verbatim (no printf format processing), so rpm macros are written as
 * %{name}, not %%{name}. */
static void fput_tagged(FILE *f, const char *text, const char *tag) {
    const char *p = text;
    const char *hit;
    while ((hit = strstr(p, "@TAG@")) != NULL) {
        fwrite(p, 1, (size_t)(hit - p), f);
        fputs(tag, f);
        p = hit + 5;
    }
    fputs(p, f);
}

/* %prep body after the rpm2cpio extraction, shared by linux-mok and
 * linux-esx-mok. Replaces the extracted kernel with the custom build and
 * proves that vmlinuz, modules, config and boot cfg are all
 * %{kernel_release}. */
static void emit_kernel_prep(FILE *f, const char *tag) {
    fput_tagged(f,
        "# --- CUSTOM KERNEL INJECTION START (@TAG@) ---\n"
        "# The kernel build (build_linux_kernel) produces ONE signed image at\n"
        "# %{keys_dir}/vmlinuz-mok, built from linux-%{linux_version}.tar.xz with\n"
        "# CONFIG_LOCALVERSION=-%{linux_release}-esx, so its kernel release is exactly\n"
        "# %{kernel_release}. v1.9.88: every file is taken by that release, never\n"
        "# \"the first one found\".\n"
        "CUSTOM_KERNEL_PATH=\"%{keys_dir}/vmlinuz-mok\"\n"
        "KERNEL_BUILD_DIR=\"%{kernel_build_dir}\"\n"
        "KREL=\"%{kernel_release}\"\n"
        "\n"
        "if [ -f \"$CUSTOM_KERNEL_PATH\" ]; then\n"
        "    echo \"[INFO] Found custom built kernel: $CUSTOM_KERNEL_PATH\"\n"
        "    if [ ! -f \"./boot/%{kernel_file}\" ]; then\n"
        "        echo \"[ERROR] ./boot/%{kernel_file} is not in %{linux_name}-%{linux_version}-%{linux_release}\" >&2\n"
        "        exit 1\n"
        "    fi\n"
        "    echo \"[INFO] Overwriting ./boot/%{kernel_file} with custom kernel\"\n"
        "    cp -f \"$CUSTOM_KERNEL_PATH\" \"./boot/%{kernel_file}\"\n"
        "\n"
        "    if [ ! -d \"$KERNEL_BUILD_DIR/modules/lib/modules/$KREL\" ]; then\n"
        "        echo \"[ERROR] custom kernel modules for $KREL not found; the kernel build installed:\" >&2\n"
        "        ls -1 \"$KERNEL_BUILD_DIR/modules/lib/modules\" >&2 || true\n"
        "        exit 1\n"
        "    fi\n"
        "    echo \"[INFO] Using custom modules: $KERNEL_BUILD_DIR/modules/lib/modules/$KREL\"\n"
        "    rm -rf ./lib/modules\n"
        "    mkdir -p ./lib/modules\n"
        "    cp -a \"$KERNEL_BUILD_DIR/modules/lib/modules/$KREL\" ./lib/modules/\n"
        "\n"
        "    # The config (WiFi/USB subsystems) and System.map must describe the\n"
        "    # injected kernel, not the one it replaced.\n"
        "    KSRC=\"\"\n"
        "    for kernel_src in \"$KERNEL_BUILD_DIR\"/linux-*/; do\n"
        "        if [ -f \"${kernel_src}.config\" ]; then\n"
        "            KSRC=\"$kernel_src\"\n"
        "            break\n"
        "        fi\n"
        "    done\n"
        "    if [ -z \"$KSRC\" ] || [ ! -f \"${KSRC}System.map\" ]; then\n"
        "        echo \"[ERROR] custom kernel tree with .config and System.map not found in $KERNEL_BUILD_DIR\" >&2\n"
        "        exit 1\n"
        "    fi\n"
        "    echo \"[INFO] Using config and System.map from $KSRC\"\n"
        "    cp -f \"${KSRC}.config\" \"./boot/config-$KREL\"\n"
        "    cp -f \"${KSRC}System.map\" \"./boot/System.map-$KREL\"\n"
        "fi\n"
        "# --- CUSTOM KERNEL INJECTION END ---\n"
        "\n", tag);
    fputs(KERNEL_IDENTITY_CHECK_SH, f);
    fputs("habv4_check_kernel_identity . \"%{kernel_release}\" \"%{linux_version}\" || exit 1\n"
          "\n", f);
}

/* %build, %install and %files, shared by linux-mok and linux-esx-mok. */
static void emit_kernel_build_install_files(FILE *f) {
    fputs(
        "%build\n"
        "# Sign kernel with MOK key\n"
        "sbsign --key %{mok_key} --cert %{mok_cert} \\\n"
        "       --output ./boot/%{kernel_file}.signed \\\n"
        "       ./boot/%{kernel_file}\n"
        "mv ./boot/%{kernel_file}.signed ./boot/%{kernel_file}\n"
        "\n"
        "# v1.9.88: the initrd is named for the verified kernel release, which is\n"
        "# what photon_initrd in linux-%{kernel_release}.cfg names. Before, KVER was\n"
        "# the first lib/modules/* entry (6.1.183-esx) while the cfg named\n"
        "# initrd.img-6.12.109-3.ph5-esx, so grub booted without an initramfs.\n"
        "KVER=\"%{kernel_release}\"\n"
        "echo \"Generating generic initrd for kernel $KVER...\"\n"
        "# Regenerate module dependencies for the build directory\n"
        "# This is required because we are running dracut on extracted modules\n"
        "if ! /sbin/depmod -a -b . \"$KVER\"; then\n"
        "  echo \"[ERROR] depmod -b . $KVER failed\" >&2\n"
        "  exit 1\n"
        "fi\n"
        "\n"
        "# Generate initrd using dracut with modules from the build directory.\n"
        "# v1.9.45: dynamically build --add-drivers from the union of (USB +\n"
        "# VMware + KVM + bare-metal) targets, but ONLY include drivers whose\n"
        "# .ko files actually exist in this kernel build (config-esx_x86_64\n"
        "# omits some legacy drivers like ata_piix). dracut's --add-drivers\n"
        "# is fail-fast on missing modules.\n"
        "AVAILABLE_DRIVERS=\"\"\n"
        "for drv in xhci_pci ehci_pci uhci_hcd usb_storage sd_mod \\\n"
        "           vmw_pvscsi mpt3sas mptspi ahci ata_piix \\\n"
        "           nvme nvme_core virtio_blk virtio_scsi virtio_pci virtio_net \\\n"
        "           hv_vmbus hv_storvsc hv_netvsc; do\n"
        "  if find ./lib/modules/$KVER -name \"${drv}.ko*\" -print -quit 2>/dev/null | grep -q .; then\n"
        "    AVAILABLE_DRIVERS=\"$AVAILABLE_DRIVERS $drv\"\n"
        "  else\n"
        "    echo \"[INFO] dracut --add-drivers: skipping ${drv} (not in this kernel build)\"\n"
        "  fi\n"
        "done\n"
        "echo \"[INFO] dracut --add-drivers (filtered):$AVAILABLE_DRIVERS\"\n"
        "if ! dracut --force --no-hostonly --kmoddir ./lib/modules/$KVER \\\n"
        "    --omit \"nbd squash memstrack biosdevname\" \\\n"
        "    --add \"bash systemd systemd-initrd kernel-modules kernel-modules-extra lvm dm rootfs-block terminfo udev-rules usrmount base fs-lib shutdown\" \\\n"
        "    --add-drivers \"$AVAILABLE_DRIVERS\" \\\n"
        "    ./boot/initrd.img-$KVER $KVER; then\n"
        "  echo \"[ERROR] dracut failed for $KVER\" >&2\n"
        "  exit 1\n"
        "fi\n"
        "if [ ! -s \"./boot/initrd.img-$KVER\" ]; then\n"
        "  echo \"[ERROR] ./boot/initrd.img-$KVER was not created\" >&2\n"
        "  exit 1\n"
        "fi\n"
        "\n"
        "# Modify kernel .cfg for USB boot reliability and visible console output\n"
        "# Remove 'quiet' and 'systemd.show_status=0', add rootwait and console\n"
        "for cfg in ./boot/linux-*.cfg; do\n"
        "  if [ -f \"$cfg\" ]; then\n"
        "    # Remove quiet\n"
        "    sed -i 's/ quiet / /' \"$cfg\"\n"
        "    sed -i 's/ quiet$//' \"$cfg\"\n"
        "    # Change systemd.show_status=0 to =1\n"
        "    sed -i 's/systemd.show_status=0/systemd.show_status=1/' \"$cfg\"\n"
        "    # Add rootwait for USB reliability\n"
        "    if ! grep -q 'rootwait' \"$cfg\"; then\n"
        "      sed -i 's/cpu_init_udelay=0/cpu_init_udelay=0 rootwait/' \"$cfg\"\n"
        "    fi\n"
        "  fi\n"
        "done\n"
        "\n", f);
    /* Re-check the image that is actually shipped (after sbsign). */
    fputs(KERNEL_IDENTITY_CHECK_SH, f);
    fputs(
        "habv4_check_kernel_identity . \"%{kernel_release}\" \"%{linux_version}\" || exit 1\n"
        "\n"
        "%install\n"
        "# v1.9.88: install exactly the verified kernel set by name. Wildcards\n"
        "# could pick up another kernel's files from a reused BUILD directory.\n"
        "# (/boot/efi stays with grub2-efi-image.)\n"
        "install -d %{buildroot}/boot %{buildroot}/lib/modules\n"
        "install -m 0644 ./boot/%{kernel_file} %{buildroot}/boot/\n"
        "install -m 0644 ./boot/System.map-%{kernel_release} %{buildroot}/boot/\n"
        "install -m 0644 ./boot/config-%{kernel_release} %{buildroot}/boot/\n"
        "install -m 0644 ./boot/linux-%{kernel_release}.cfg %{buildroot}/boot/\n"
        "install -m 0600 ./boot/initrd.img-%{kernel_release} %{buildroot}/boot/\n"
        "cp -a ./lib/modules/%{kernel_release} %{buildroot}/lib/modules/\n"
        "\n"
        "%files\n"
        "%defattr(-,root,root,-)\n"
        "/boot/%{kernel_file}\n"
        "/boot/System.map-%{kernel_release}\n"
        "/boot/config-%{kernel_release}\n"
        "/boot/linux-%{kernel_release}.cfg\n"
        "/boot/initrd.img-%{kernel_release}\n"
        "/lib/modules/%{kernel_release}\n"
        "\n", f);
}

/* %post and %postun, shared by linux-mok and linux-esx-mok. */
static void emit_kernel_post_postun(FILE *f, const char *tag) {
    fput_tagged(f,
        "%post\n"
        "# v1.9.88: the kernel release is fixed at build time and was verified\n"
        "# against the image header, module tree, config and boot cfg. Before, the\n"
        "# module directory was globbed as /lib/modules/%{linux_version}*, which\n"
        "# missed a 6.1.183-esx tree in a 6.12.109 package and silently skipped\n"
        "# depmod.\n"
        "KREL=\"%{kernel_release}\"\n"
        "echo \"@TAG@: kernel release $KREL\"\n"
        "if [ ! -d \"/lib/modules/$KREL\" ]; then\n"
        "  echo \"@TAG@: ERROR: /lib/modules/$KREL missing\" >&2\n"
        "  exit 1\n"
        "fi\n"
        "echo \"@TAG@: Running depmod -a $KREL\"\n"
        "if ! /sbin/depmod -a \"$KREL\"; then\n"
        "  echo \"@TAG@: ERROR: depmod -a $KREL failed\" >&2\n"
        "  exit 1\n"
        "fi\n"
        "if [ ! -f \"/boot/linux-$KREL.cfg\" ]; then\n"
        "  echo \"@TAG@: ERROR: /boot/linux-$KREL.cfg missing\" >&2\n"
        "  exit 1\n"
        "fi\n"
        "ln -sf \"linux-$KREL.cfg\" /boot/photon.cfg\n"
        "echo \"@TAG@: Created /boot/photon.cfg -> linux-$KREL.cfg\"\n"
        "if [ ! -s \"/boot/initrd.img-$KREL\" ]; then\n"
        "  echo \"@TAG@: ERROR: /boot/initrd.img-$KREL (photon_initrd) missing\" >&2\n"
        "  exit 1\n"
        "fi\n"
        "\n"
        "# v1.9.70 D5: touch /.autorelabel on the target so SELinux relabels late-\n"
        "# created files (/etc/group, /etc/hostname) on first boot. Without this,\n"
        "# auditd_t cannot read /etc/group (no SELinux label) -> getgrnam(\"root\")\n"
        "# returns NULL -> auditd fails with \"Group ID is non-numeric and unknown\n"
        "# (root)\". Standard Photon SELinux first-boot relabel.\n"
        "touch /.autorelabel\n"
        "echo \"@TAG@ v1.9.70 D5: touched /.autorelabel for first-boot SELinux relabel\"\n"
        "\n"
        "# v1.9.71 D2: write /etc/dracut.conf.d/usb-boot.conf on the target so the\n"
        "# next dracut regenerate (next kernel update or `dracut -f`) includes\n"
        "# the USB boot driver set as force_drivers. v1.9.64 wrote this into the\n"
        "# installer initrd only; Photon installer does not copy /etc/dracut.conf.d\n"
        "# from installer rootfs to target. Restore commit 7d04098 (Jan 28, 2026).\n"
        "mkdir -p /etc/dracut.conf.d\n"
        "cat > /etc/dracut.conf.d/usb-boot.conf <<'USBBOOT_EOF'\n"
        "# v1.9.71 HABv4 patch (commit 7d04098 restore, Jan 28, 2026):\n"
        "# force_drivers ensures USB modules are unconditionally loaded at early boot.\n"
        "# Without this, kernel may not see USB-attached root devices in time.\n"
        "force_drivers+=\" usbcore usb-common xhci_hcd xhci_pci ehci_hcd ehci_pci uhci_hcd usb_storage \"\n"
        "USBBOOT_EOF\n"
        "echo \"@TAG@ v1.9.71 D2: created /etc/dracut.conf.d/usb-boot.conf on target\"\n"
        "\n"
        "%postun\n"
        "# If photon.cfg symlink is broken, point to newest available kernel config\n"
        "if [ ! -e /boot/photon.cfg ]; then\n"
        "  list=\"$(basename \"$(ls -1 -tu /boot/linux-*.cfg 2>/dev/null | head -n1)\")\"\n"
        "  test -n \"$list\" && ln -sf \"$list\" /boot/photon.cfg\n"
        "fi\n"
        "# Clean up initrd if kernel config is removed\n"
        "KVER_FILE=\"%{kernel_release}\"\n"
        "if [ ! -s \"/boot/linux-${KVER_FILE}.cfg\" ]; then\n"
        "  rm -f \"/var/lib/rpm-state/initramfs/pending/${KVER_FILE}\" \\\n"
        "        \"/boot/initrd.img-${KVER_FILE}\"\n"
        "fi\n"
        "\n", tag);
}

/* "<version>-<release>[-<flavor>]" for a Photon kernel package; this is the
 * package's %{uname_r}: its vmlinuz, config, System.map, cfg, initrd and
 * module tree are all named for it. */
static int kernel_release_of(const rpm_package_info_t *pkg, char *out, size_t out_size) {
    if (!pkg || !pkg->name || !pkg->version || !pkg->release ||
        !pkg->version[0] || !pkg->release[0])
        return -1;
    const char *flavor = "";
    if (strncmp(pkg->name, "linux-", 6) == 0 && pkg->name[6])
        flavor = pkg->name + 6;
    int n = flavor[0]
        ? snprintf(out, out_size, "%s-%s-%s", pkg->version, pkg->release, flavor)
        : snprintf(out, out_size, "%s-%s", pkg->version, pkg->release);
    return (n > 0 && (size_t)n < out_size) ? 0 : -1;
}

/**
 * Generate linux-mok.spec
 */
static int generate_linux_mok_spec(rpm_build_config_t *config, rpm_package_info_t *linux_pkg) {
    char spec_path[1024];
    snprintf(spec_path, sizeof(spec_path), "%s/linux-mok.spec", config->specs_dir);

    /* Generate date string for changelog */
    char date_str[64];
    time_t now = time(NULL);
    struct tm *tm_info = localtime(&now);
    strftime(date_str, sizeof(date_str), "%a %b %d %Y", tm_info);

    /* v1.9.88: the kernel release (uname -r) is <version>-<release>-<flavor>
     * of the wrapped package, e.g. 6.12.111-3.ph5-esx for linux-esx; the
     * kernel file is vmlinuz-<that>. The spec proves the image matches. */
    char kernel_release[256], kernel_filename[300];
    if (kernel_release_of(linux_pkg, kernel_release, sizeof(kernel_release)) != 0) {
        log_error("Cannot derive the kernel release of %s", linux_pkg && linux_pkg->name ? linux_pkg->name : "?");
        return -1;
    }
    snprintf(kernel_filename, sizeof(kernel_filename), "vmlinuz-%s", kernel_release);

    FILE *f = fopen(spec_path, "w");
    if (!f) {
        log_error("Failed to create %s", spec_path);
        return -1;
    }

    fprintf(f,
        "%%define debug_package %%{nil}\n"
        "\n"
        "# CRITICAL: Disable stripping of binaries - strip removes module signatures!\n"
        "# Without this, RPM's brp-strip will remove the cryptographic signatures from\n"
        "# kernel modules, causing \"Loading of unsigned module is rejected\" errors.\n"
        "%%define __strip /bin/true\n"
        "%%define __brp_strip /bin/true\n"
        "\n"
        "# Derived from %s %s-%s\n"
        "%%define linux_name %s\n"
        "%%define linux_version %s\n"
        "%%define linux_release %s\n"
        "%%define kernel_file %s\n"
        "%%define kernel_release %s\n"
        "\n"
        "Summary:    Linux kernel signed with MOK key\n"
        "Name:       linux-mok\n"
        "Version:    %%{linux_version}\n"
        "Release:    %%{linux_release}\n"
        "Group:      System Environment/Kernel\n"
        "License:    GPLv2\n"
        "Vendor:     VMware, Inc.\n"
        "Distribution:   Photon\n"
        "\n"
        "# Provides same capability as original and conflicts with it\n"
        "# Using Conflicts instead of versioned Obsoletes ensures MOK package\n"
        "# cannot be installed alongside ANY version of the original packages.\n"
        "Provides:   %%{linux_name} = %%{linux_version}-%%{linux_release}\n"
        "Provides:   linux = %%{linux_version}-%%{linux_release}\n"
        "Provides:   linux-esx = %%{linux_version}-%%{linux_release}\n"
        "Provides:   linux-secure\n"
        "Conflicts:  linux\n"
        "Conflicts:  linux-esx\n"
        "Conflicts:  linux-esx-mok\n"
        "\n"
        "BuildRequires:  sbsigntools\n"
        "\n"
        "%%description\n"
        "Linux kernel signed with Machine Owner Key (MOK) for Secure Boot.\n"
        "This package provides the same kernel release as the standard %%{linux_name}\n"
        "package (%%{kernel_release}), built with the HABv4 Secure Boot options and\n"
        "with the vmlinuz binary signed using a custom MOK key.\n"
        "\n"
        "%%prep\n"
        "# v1.9.88: start from an empty tree; rpmbuild may reuse BUILD/\n"
        "rm -rf ./boot ./lib\n"
        "# Extract only kernel boot files from original package (not /boot/efi)\n"
        "# release already contains dist tag\n"
        "rpm2cpio %%{source_rpm_dir}/%%{linux_name}-%%{linux_version}-%%{linux_release}.%%{_arch}.rpm | cpio -idmv './boot/vmlinuz-*' './boot/System.map-*' './boot/config-*' './boot/*.cfg' './lib/modules/*'\n"
        "\n",
        linux_pkg->name, linux_pkg->version, linux_pkg->release,
        linux_pkg->name,
        linux_pkg->version,
        linux_pkg->release,
        kernel_filename,
        kernel_release
    );
    emit_kernel_prep(f, "linux-mok");
    emit_kernel_build_install_files(f);
    emit_kernel_post_postun(f, "linux-mok");
    fprintf(f,
        "%%changelog\n"
        "* %s HABv4 Project <habv4@local> %%{linux_version}-%%{linux_release}\n"
        "- MOK-signed variant of %%{linux_name} kernel %%{kernel_release}\n",
        date_str
    );

    if (fclose(f) != 0) {
        log_error("Failed to write %s", spec_path);
        return -1;
    }
    log_info("Generated %s (kernel release %s)", spec_path, kernel_release);
    return 0;
}

/**
 * Generate linux-esx-mok.spec (v1.9.39+)
 *
 * Companion to generate_linux_mok_spec. Both wrap the same linux-esx source
 * RPM and the same custom-built signed vmlinuz (one kernel, built with
 * config-esx_x86_64); the differentiation is at the RPM identity layer
 * (Name/Provides/Conflicts), which is what the installer's flavor-selection
 * logic and tdnf resolution need. v1.9.88: everything below %prep is
 * emitted by the same helpers as linux-mok, so the two cannot drift.
 *
 * Provides set is intentionally identical to linux-mok's: both packages
 * advertise Provides: linux + linux-esx + linux-secure so either can
 * satisfy generic linux-* deps. The Name + Conflicts make them mutually
 * exclusive at install time.
 */
static int generate_linux_esx_mok_spec(rpm_build_config_t *config,
                                        rpm_package_info_t *linux_esx_pkg) {
    char spec_path[1024];
    snprintf(spec_path, sizeof(spec_path), "%s/linux-esx-mok.spec", config->specs_dir);

    char date_str[64];
    time_t now = time(NULL);
    struct tm *tm_info = localtime(&now);
    strftime(date_str, sizeof(date_str), "%a %b %d %Y", tm_info);

    char kernel_release[256], kernel_filename[300];
    if (kernel_release_of(linux_esx_pkg, kernel_release, sizeof(kernel_release)) != 0) {
        log_error("Cannot derive the kernel release of %s", linux_esx_pkg && linux_esx_pkg->name ? linux_esx_pkg->name : "?");
        return -1;
    }
    snprintf(kernel_filename, sizeof(kernel_filename), "vmlinuz-%s", kernel_release);

    FILE *f = fopen(spec_path, "w");
    if (!f) {
        log_error("Failed to create %s", spec_path);
        return -1;
    }

    fprintf(f,
        "%%define debug_package %%{nil}\n"
        "\n"
        "%%define __strip /bin/true\n"
        "%%define __brp_strip /bin/true\n"
        "\n"
        "# Derived from %s %s-%s (v1.9.39+ ESX-flavored MOK kernel)\n"
        "%%define linux_name %s\n"
        "%%define linux_version %s\n"
        "%%define linux_release %s\n"
        "%%define kernel_file %s\n"
        "%%define kernel_release %s\n"
        "\n"
        "Summary:    Linux ESX kernel signed with MOK key\n"
        "Name:       linux-esx-mok\n"
        "Version:    %%{linux_version}\n"
        "Release:    %%{linux_release}\n"
        "Group:      System Environment/Kernel\n"
        "License:    GPLv2\n"
        "Vendor:     VMware, Inc.\n"
        "Distribution:   Photon\n"
        "\n"
        "# Provides linux/linux-esx so other packages depending on either name resolve.\n"
        "# Conflicts with both unsigned originals AND linux-mok so only one MOK kernel\n"
        "# can be in a given install transaction (symmetric with linux-mok.spec).\n"
        "Provides:   %%{linux_name} = %%{linux_version}-%%{linux_release}\n"
        "Provides:   linux = %%{linux_version}-%%{linux_release}\n"
        "Provides:   linux-esx = %%{linux_version}-%%{linux_release}\n"
        "Provides:   linux-secure\n"
        "Conflicts:  linux\n"
        "Conflicts:  linux-esx\n"
        "Conflicts:  linux-mok\n"
        "\n"
        "BuildRequires:  sbsigntools\n"
        "\n"
        "%%description\n"
        "Linux ESX kernel signed with Machine Owner Key (MOK) for Secure Boot.\n"
        "This package provides the same kernel release and module set as the\n"
        "standard %%{linux_name} package (%%{kernel_release}) but with the vmlinuz\n"
        "binary signed using a custom MOK key. Mutually exclusive with linux-mok\n"
        "(Conflicts).\n"
        "\n"
        "%%prep\n"
        "# v1.9.88: start from an empty tree; rpmbuild may reuse BUILD/\n"
        "rm -rf ./boot ./lib\n"
        "# Extract kernel boot files from the linux-esx source RPM\n"
        "rpm2cpio %%{source_rpm_dir}/%%{linux_name}-%%{linux_version}-%%{linux_release}.%%{_arch}.rpm | cpio -idmv './boot/vmlinuz-*' './boot/System.map-*' './boot/config-*' './boot/*.cfg' './lib/modules/*'\n"
        "\n",
        linux_esx_pkg->name, linux_esx_pkg->version, linux_esx_pkg->release,
        linux_esx_pkg->name,
        linux_esx_pkg->version,
        linux_esx_pkg->release,
        kernel_filename,
        kernel_release
    );
    emit_kernel_prep(f, "linux-esx-mok");
    emit_kernel_build_install_files(f);
    emit_kernel_post_postun(f, "linux-esx-mok");
    fprintf(f,
        "%%changelog\n"
        "* %s HABv4 Project <habv4@local> %%{linux_version}-%%{linux_release}\n"
        "- MOK-signed variant of %%{linux_name} kernel %%{kernel_release} (v1.9.39+)\n",
        date_str
    );

    if (fclose(f) != 0) {
        log_error("Failed to write %s", spec_path);
        return -1;
    }
    log_info("Generated %s (kernel release %s)", spec_path, kernel_release);
    return 0;
}

/**
 * Generate shim-signed-mok.spec
 */
static int generate_shim_mok_spec(rpm_build_config_t *config,
                                   rpm_package_info_t *shim_signed_pkg,
                                   rpm_package_info_t *shim_pkg) {
    char spec_path[1024];
    snprintf(spec_path, sizeof(spec_path), "%s/shim-signed-mok.spec", config->specs_dir);
    
    /* Generate date string for changelog */
    char date_str[64];
    time_t now = time(NULL);
    struct tm *tm_info = localtime(&now);
    strftime(date_str, sizeof(date_str), "%a %b %d %Y", tm_info);
    
    FILE *f = fopen(spec_path, "w");
    if (!f) {
        log_error("Failed to create %s", spec_path);
        return -1;
    }
    
    fprintf(f,
        "%%define debug_package %%{nil}\n"
        "\n"
        "# SUSE shim for MOK Secure Boot (replaces VMware shim-signed %s-%s)\n"
        "# Uses SUSE's Microsoft-signed shim which properly supports MOK keys\n"
        "%%define shim_version %s\n"
        "%%define shim_release %s\n"
        "\n"
        "Summary:    SUSE shim for MOK Secure Boot chain\n"
        "Name:       shim-signed-mok\n"
        "Version:    %%{shim_version}\n"
        "Release:    %%{shim_release}\n"
        "Group:      System Environment/Base\n"
        "License:    BSD\n"
        "Vendor:     HABv4 Project\n"
        "Distribution:   Photon\n"
        "\n"
        "# Provides same capability as original and conflicts with it\n"
        "# Using Conflicts ensures MOK package cannot coexist with ANY version of original\n"
        "Provides:   shim-signed = %%{shim_version}-%%{shim_release}\n"
        "Conflicts:  shim-signed\n"
        "\n"
        "%%description\n"
        "SUSE shim (Microsoft-signed) for MOK Secure Boot chain.\n"
        "This package provides the SUSE shim which properly handles MOK keys\n"
        "for launching MOK-signed GRUB binaries.\n"
        "\n"
        "VMware's shim has strict shim_lock behavior that prevents launching\n"
        "MOK-signed binaries. The SUSE shim correctly implements MOK verification\n"
        "and is required for the HABv4 Secure Boot chain to work.\n"
        "\n"
        "%%prep\n"
        "# Use pre-built SUSE shim from keys directory\n"
        "mkdir -p ./boot/efi/EFI/BOOT\n"
        "cp %%{keys_dir}/shim-suse.efi ./boot/efi/EFI/BOOT/bootx64.efi\n"
        "cp %%{keys_dir}/MokManager-suse.efi ./boot/efi/EFI/BOOT/MokManager.efi\n"
        "\n"
        "%%build\n"
        "# No build needed - SUSE shim is already Microsoft-signed\n"
        "\n"
        "%%install\n"
        "install -d %%{buildroot}/boot/efi/EFI/BOOT\n"
        "install -m 0644 ./boot/efi/EFI/BOOT/bootx64.efi %%{buildroot}/boot/efi/EFI/BOOT/\n"
        "install -m 0644 ./boot/efi/EFI/BOOT/MokManager.efi %%{buildroot}/boot/efi/EFI/BOOT/\n"
        "\n"
        "%%files\n"
        "%%defattr(-,root,root,-)\n"
        "/boot/efi/EFI/BOOT/bootx64.efi\n"
        "/boot/efi/EFI/BOOT/MokManager.efi\n"
        "\n"
        "%%changelog\n"
        "* %s HABv4 Project <habv4@local> %%{shim_version}-%%{shim_release}\n"
        "- SUSE shim for MOK Secure Boot chain\n"
        "- Replaces VMware shim which has shim_lock issues\n",
        shim_signed_pkg->version, shim_signed_pkg->release,
        shim_signed_pkg->version,
        shim_signed_pkg->release,
        date_str
    );
    
    fclose(f);
    log_info("Generated %s", spec_path);
    return 0;
}

int rpm_generate_mok_specs(
    rpm_build_config_t *config,
    discovered_packages_t *packages
) {
    log_info("Generating MOK variant SPEC files...");
    
    /* Create specs directory */
    mkdir_p(config->specs_dir);
    
    /* Generate SPEC files */
    if (packages->grub_efi) {
        if (generate_grub_mok_spec(config, packages->grub_efi) != 0) {
            return RPM_PATCH_ERR_SPEC_GENERATION_FAILED;
        }
    }
    
    if (packages->linux_kernel) {
        if (generate_linux_mok_spec(config, packages->linux_kernel) != 0) {
            return RPM_PATCH_ERR_SPEC_GENERATION_FAILED;
        }
    }

    /* v1.9.39+: also generate linux-esx-mok.spec if a linux-esx source RPM
     * was discovered. Without this the UI offers "MOK Secure Boot (ESX)" but
     * tdnf fails late at install time. */
    if (packages->linux_esx_kernel) {
        if (generate_linux_esx_mok_spec(config, packages->linux_esx_kernel) != 0) {
            return RPM_PATCH_ERR_SPEC_GENERATION_FAILED;
        }
    }

    if (packages->shim_signed) {
        if (generate_shim_mok_spec(config, packages->shim_signed, packages->shim) != 0) {
            return RPM_PATCH_ERR_SPEC_GENERATION_FAILED;
        }
    }
    
    log_info("SPEC file generation complete");
    return RPM_PATCH_SUCCESS;
}

/* ============================================================================
 * RPM Build Functions
 * ============================================================================ */

/**
 * Build a single MOK RPM
 */
static int build_single_rpm(rpm_build_config_t *config, const char *spec_name, 
                            const char *dist_tag) {
    char cmd[2048];
    char spec_path[1024];
    
    snprintf(spec_path, sizeof(spec_path), "%s/%s", config->specs_dir, spec_name);
    
    if (!file_exists(spec_path)) {
        log_error("SPEC file not found: %s", spec_path);
        return -1;
    }
    
    log_info("Building %s...", spec_name);
    
    /* Build the RPM */
    snprintf(cmd, sizeof(cmd),
        "rpmbuild -bb --define '_topdir %s' "
        "--define 'dist %s' "
        "--define 'mok_key %s' "
        "--define 'mok_cert %s' "
        "--define 'source_rpm_dir %s' "
        "--define 'keys_dir %s' "
        "--define 'photon_release_ver %s' "
        "--define 'kernel_build_dir %s' "
        "'%s' 2>&1",
        config->rpmbuild_dir,
        dist_tag,
        config->mok_key,
        config->mok_cert,
        config->source_rpm_dir,
        config->keys_dir ? config->keys_dir : "/root/hab_keys",
        config->release,
        config->kernel_build_dir,
        spec_path);
    
    if (g_verbose) {
        printf("  $ %s\n", cmd);
    }
    
    int ret = run_cmd(cmd);
    if (ret != 0) {
        log_error("Failed to build %s (exit code: %d)", spec_name, ret);
        return -1;
    }
    
    log_info("Successfully built %s", spec_name);
    return 0;
}

int rpm_build_mok_packages(
    rpm_build_config_t *config,
    discovered_packages_t *packages
) {
    log_info("Building MOK-signed RPM packages...");
    
    /* Create rpmbuild directory structure */
    char path[1024];
    snprintf(path, sizeof(path), "%s/BUILD", config->rpmbuild_dir);
    mkdir_p(path);
    snprintf(path, sizeof(path), "%s/RPMS", config->rpmbuild_dir);
    mkdir_p(path);
    snprintf(path, sizeof(path), "%s/SRPMS", config->rpmbuild_dir);
    mkdir_p(path);
    snprintf(path, sizeof(path), "%s/SOURCES", config->rpmbuild_dir);
    mkdir_p(path);
    snprintf(path, sizeof(path), "%s/SPECS", config->rpmbuild_dir);
    mkdir_p(path);
    
    /* Build order: shim-signed-mok, grub2-efi-image-mok, linux-mok, linux-esx-mok */

    /* 1. Build shim-signed-mok (includes MokManager) */
    if (build_single_rpm(config, "shim-signed-mok.spec", packages->dist_tag) != 0) {
        return RPM_PATCH_ERR_BUILD_FAILED;
    }

    /* 2. Build grub2-efi-image-mok */
    if (build_single_rpm(config, "grub2-efi-image-mok.spec", packages->dist_tag) != 0) {
        return RPM_PATCH_ERR_BUILD_FAILED;
    }

    /* 3. Build linux-mok */
    if (build_single_rpm(config, "linux-mok.spec", packages->dist_tag) != 0) {
        return RPM_PATCH_ERR_BUILD_FAILED;
    }

    /* 4. v1.9.39+: build linux-esx-mok if the spec was generated (only when
     * discovery found a linux-esx source RPM). Treated as conditional so a
     * generic-only-build environment still produces a working ISO. */
    {
        char esx_spec_path[1024];
        snprintf(esx_spec_path, sizeof(esx_spec_path),
                 "%s/linux-esx-mok.spec", config->specs_dir);
        if (file_exists(esx_spec_path)) {
            if (build_single_rpm(config, "linux-esx-mok.spec", packages->dist_tag) != 0) {
                return RPM_PATCH_ERR_BUILD_FAILED;
            }
        } else {
            log_info("Skipping linux-esx-mok.spec build (no linux-esx source RPM was discovered)");
        }
    }
    
    /* Move built RPMs to output directory */
    mkdir_p(config->output_dir);
    char cmd[1024];
    snprintf(cmd, sizeof(cmd), "cp %s/RPMS/*/*.rpm '%s/' 2>/dev/null", 
             config->rpmbuild_dir, config->output_dir);
    run_cmd(cmd);
    
    log_info("MOK package build complete");
    return RPM_PATCH_SUCCESS;
}

/* ============================================================================
 * Validation Functions
 * ============================================================================ */

rpm_validation_result_t* rpm_validate_mok_package(
    const char *rpm_path,
    const char *mok_cert
) {
    rpm_validation_result_t *result = calloc(1, sizeof(rpm_validation_result_t));
    if (!result) return NULL;
    
    char cmd[1024];
    char output[4096];
    
    /* Check RPM integrity */
    snprintf(cmd, sizeof(cmd), "rpm -K '%s' 2>&1", rpm_path);
    if (run_cmd_output(cmd, output, sizeof(output)) == 0) {
        result->rpm_valid = (strstr(output, "OK") != NULL || 
                            strstr(output, "digests OK") != NULL);
    }
    
    /* Security: Use mkdtemp for secure temp directory */
    char *tmp_dir = create_secure_tempdir("rpm_validate");
    if (!tmp_dir) {
        result->error_message = strdup("Failed to create secure temp directory");
        return result;
    }
    
    snprintf(cmd, sizeof(cmd), "cd '%s' && rpm2cpio '%s' | cpio -idm --no-absolute-filenames 2>/dev/null", 
             tmp_dir, rpm_path);
    run_cmd(cmd);
    
    /* Check for EFI files and verify signatures */
    result->signature_valid = 1;
    const char *efi_files[] = {
        "boot/efi/EFI/BOOT/grubx64.efi",
        "boot/efi/EFI/BOOT/mmx64.efi",
        NULL
    };
    
    for (int i = 0; efi_files[i]; i++) {
        char file_path[512];
        snprintf(file_path, sizeof(file_path), "%s/%s", tmp_dir, efi_files[i]);
        
        if (file_exists(file_path)) {
            const char *sbv[] = {"sbverify", "--cert", mok_cert, file_path, NULL};
            if (run_argv_output(sbv, output, sizeof(output)) != 0 ||
                strstr(output, "Signature verification OK") == NULL) {
                result->signature_valid = 0;
                result->error_message = strdup(output);
                break;
            }
        }
    }
    
    /* Also check kernel. The file name comes from the package payload, so
     * it is found with glob() and handed to sbverify as an argv element,
     * never through a shell. */
    char kernel_glob[600];
    snprintf(kernel_glob, sizeof(kernel_glob), "%s/boot/vmlinuz-*", tmp_dir);
    glob_t kg;
    if (glob(kernel_glob, GLOB_NOSORT, NULL, &kg) == 0) {
        for (size_t k = 0; k < kg.gl_pathc; k++) {
            struct stat kst;
            if (lstat(kg.gl_pathv[k], &kst) != 0 || !S_ISREG(kst.st_mode)) continue;
            const char *sbv[] = {"sbverify", "--cert", mok_cert, kg.gl_pathv[k], NULL};
            char verify_output[4096];
            if (run_argv_output(sbv, verify_output, sizeof(verify_output)) != 0 ||
                strstr(verify_output, "Signature verification OK") == NULL) {
                result->signature_valid = 0;
                if (!result->error_message) {
                    result->error_message = strdup(verify_output);
                }
            }
            break;  /* first regular vmlinuz-*, as before */
        }
        globfree(&kg);
    }
    
    /* Cleanup */
    snprintf(cmd, sizeof(cmd), "rm -rf '%s'", tmp_dir);
    run_cmd(cmd);
    free(tmp_dir);
    
    return result;
}

/* ============================================================================
 * RPM GPG Signing Functions
 * ============================================================================ */

int rpm_sign_mok_packages(
    rpm_build_config_t *config,
    const char *gpg_home,
    const char *gpg_key_name
) {
    char cmd[2048];
    char pattern[512];
    glob_t glob_result;
    int signed_count = 0;
    
    log_info("Signing MOK RPM packages with GPG key...");
    
    /* RPM's rpmsign uses /usr/bin/gpg2 by default, but Photon OS only has /usr/bin/gpg.
     * Create symlink if needed to fix "Could not exec gpg" error */
    if (access("/usr/bin/gpg2", X_OK) != 0 && access("/usr/bin/gpg", X_OK) == 0) {
        log_info("Creating /usr/bin/gpg2 symlink for rpmsign compatibility");
        if (symlink("/usr/bin/gpg", "/usr/bin/gpg2") != 0 && errno != EEXIST) {
            log_warn("Failed to create gpg2 symlink: %s", strerror(errno));
        }
    }
    
    /* Build pattern to find MOK RPMs */
    snprintf(pattern, sizeof(pattern), "%s/*-mok-*.rpm", config->output_dir);
    
    if (glob(pattern, 0, NULL, &glob_result) != 0) {
        log_warn("No MOK RPMs found to sign in %s", config->output_dir);
        return 0;  /* Not an error if no packages found */
    }
    
    /* Sign each RPM */
    for (size_t i = 0; i < glob_result.gl_pathc; i++) {
        const char *rpm_path = glob_result.gl_pathv[i];
        
        log_debug("Signing: %s", rpm_path);
        
        /* Use rpmsign with GNUPGHOME set */
        snprintf(cmd, sizeof(cmd),
            "GNUPGHOME='%s' rpmsign "
            "--define '_gpg_name %s' "
            "--addsign '%s' 2>&1",
            gpg_home,
            gpg_key_name,
            rpm_path);
        
        if (run_cmd(cmd) != 0) {
            log_error("Failed to sign: %s", rpm_path);
            globfree(&glob_result);
            return RPM_PATCH_ERR_SIGN_FAILED;
        }
        
        signed_count++;
        log_info("Signed: %s", basename((char*)rpm_path));
    }
    
    globfree(&glob_result);
    
    if (signed_count > 0) {
        /* Verify signatures */
        log_info("Verifying RPM signatures...");
        snprintf(cmd, sizeof(cmd), 
            "rpm --checksig %s/*-mok-*.rpm 2>&1 | grep -v 'NOT OK' || true", 
            config->output_dir);
        run_cmd(cmd);
        
        log_info("Successfully signed %d MOK RPM package(s)", signed_count);
    }
    
    return RPM_PATCH_SUCCESS;
}

/* ============================================================================
 * ISO Integration Functions
 * ============================================================================ */

int rpm_integrate_to_iso(
    const char *iso_rpm_dir,
    rpm_build_config_t *config
) {
    log_info("Integrating MOK packages into ISO...");
    log_debug("Output dir: %s", config->output_dir);
    log_debug("ISO RPM dir: %s", iso_rpm_dir);
    
    char cmd[1024];
    glob_t glob_result;
    char pattern[512];
    int copied_count = 0;
    
    /* First, verify that MOK RPMs exist in the output directory */
    snprintf(pattern, sizeof(pattern), "%s/*-mok-*.rpm", config->output_dir);
    
    if (glob(pattern, 0, NULL, &glob_result) != 0 || glob_result.gl_pathc == 0) {
        log_error("No MOK RPMs found in output directory: %s", config->output_dir);
        log_error("Pattern searched: %s", pattern);
        
        /* List what's actually in the output directory for debugging */
        snprintf(cmd, sizeof(cmd), "ls -la '%s/' 2>&1 || echo 'Directory empty or not found'", 
                 config->output_dir);
        log_error("Contents of output directory:");
        run_cmd(cmd);
        
        /* Also check rpmbuild RPMS directory */
        snprintf(cmd, sizeof(cmd), "find '%s/RPMS' -name '*.rpm' 2>/dev/null || echo 'No RPMs in rpmbuild'", 
                 config->rpmbuild_dir);
        log_error("Contents of rpmbuild RPMS:");
        run_cmd(cmd);
        
        return RPM_PATCH_ERR_BUILD_FAILED;
    }
    
    log_info("Found %zu MOK RPM(s) to integrate", glob_result.gl_pathc);
    
    /* Copy each RPM individually with error checking */
    for (size_t i = 0; i < glob_result.gl_pathc; i++) {
        const char *rpm_path = glob_result.gl_pathv[i];
        const char *rpm_name = strrchr(rpm_path, '/');
        rpm_name = rpm_name ? rpm_name + 1 : rpm_path;
        
        snprintf(cmd, sizeof(cmd), "cp '%s' '%s/'", rpm_path, iso_rpm_dir);
        
        if (run_cmd(cmd) != 0) {
            log_error("Failed to copy %s to %s", rpm_name, iso_rpm_dir);
            globfree(&glob_result);
            return RPM_PATCH_ERR_BUILD_FAILED;
        }
        
        /* Verify the file was actually copied */
        char dest_path[1024];
        snprintf(dest_path, sizeof(dest_path), "%s/%s", iso_rpm_dir, rpm_name);
        if (!file_exists(dest_path)) {
            log_error("Copy verification failed: %s not found in %s", rpm_name, iso_rpm_dir);
            globfree(&glob_result);
            return RPM_PATCH_ERR_BUILD_FAILED;
        }
        
        log_info("Copied: %s", rpm_name);
        copied_count++;
    }
    
    globfree(&glob_result);
    
    if (copied_count == 0) {
        log_error("No MOK RPMs were copied to ISO");
        return RPM_PATCH_ERR_BUILD_FAILED;
    }
    
    log_info("Successfully copied %d MOK RPM(s) to ISO", copied_count);
    
    /* Regenerate repodata to include the new MOK packages
     * Without this, tdnf won't find the MOK packages during installation */
    log_info("Regenerating repository metadata...");
    
    /* Get the parent RPMS directory (iso_rpm_dir is RPMS/x86_64, we need RPMS) */
    char repo_dir[512];
    strncpy(repo_dir, iso_rpm_dir, sizeof(repo_dir) - 1);
    repo_dir[sizeof(repo_dir) - 1] = '\0';
    char *last_slash = strrchr(repo_dir, '/');
    if (last_slash) *last_slash = '\0';
    
    log_debug("Repository dir for repodata: %s", repo_dir);
    
    /* Remove original packages that conflict with MOK packages.
     * The MOK packages have Conflicts: directives, but tdnf still tries to install
     * the original packages when resolving dependencies from other packages.
     * Removing the originals ensures only MOK packages can be selected. */
    log_info("Removing original packages replaced by MOK packages...");
    snprintf(cmd, sizeof(cmd), 
        "rm -f '%s/x86_64/grub2-efi-image-2'*.rpm "
        "'%s/x86_64/shim-signed-1'*.rpm "
        "'%s/x86_64/linux-6.'*.rpm "
        "'%s/x86_64/linux-esx-6.'*.rpm "
        "'%s/x86_64/linux-rt-6.'*.rpm "
        "2>/dev/null || true",
        repo_dir, repo_dir, repo_dir, repo_dir, repo_dir);
    run_cmd(cmd);
    
    /* Remove packages that require exact kernel version (linux = 6.12.60-14.ph5)
     * because linux-mok provides a different version (linux = 6.1.159-7.ph5).
     * These packages have unsatisfiable dependencies and will cause tdnf to fail. */
    log_info("Removing packages with exact kernel version dependencies...");
    snprintf(cmd, sizeof(cmd), 
        "rm -f '%s/x86_64/linux-devel-'*.rpm "
        "'%s/x86_64/linux-docs-'*.rpm "
        "'%s/x86_64/linux-drivers-'*.rpm "
        "'%s/x86_64/linux-tools-'*.rpm "
        "'%s/x86_64/linux-python3-perf-'*.rpm "
        "'%s/x86_64/linux-esx-devel-'*.rpm "
        "'%s/x86_64/linux-esx-docs-'*.rpm "
        "'%s/x86_64/linux-esx-drivers-'*.rpm "
        "2>/dev/null || true",
        repo_dir, repo_dir, repo_dir, repo_dir,
        repo_dir, repo_dir, repo_dir, repo_dir);
    run_cmd(cmd);
    
    /* Remove old repodata and regenerate */
    snprintf(cmd, sizeof(cmd), "rm -rf '%s/repodata'", repo_dir);
    run_cmd(cmd);
    
    snprintf(cmd, sizeof(cmd), "createrepo_c '%s' 2>&1", repo_dir);
    if (run_cmd(cmd) != 0) {
        /* Try createrepo if createrepo_c not available */
        snprintf(cmd, sizeof(cmd), "createrepo '%s' 2>&1", repo_dir);
        if (run_cmd(cmd) != 0) {
            log_error("Failed to regenerate repodata - MOK packages may not be installable");
            log_error("Please ensure createrepo or createrepo_c is installed");
            return RPM_PATCH_ERR_BUILD_FAILED;
        }
    }
    
    /* Verify MOK packages are in repodata */
    snprintf(cmd, sizeof(cmd), 
        "zgrep -l 'grub2-efi-image-mok' '%s/repodata/'*primary.xml.gz 2>/dev/null | head -1",
        repo_dir);
    char output[512];
    if (run_cmd_output(cmd, output, sizeof(output)) != 0 || strlen(output) == 0) {
        log_warn("Could not verify grub2-efi-image-mok in repodata - installation may fail");
    } else {
        log_info("Verified: MOK packages present in repository metadata");
    }
    
    log_info("Repository metadata regenerated");
    log_info("MOK packages integrated into ISO");
    return RPM_PATCH_SUCCESS;
}

/* ============================================================================
 * Main Entry Point
 * ============================================================================ */

int rpm_patch_secureboot_packages(
    const char *photon_release_dir,
    const char *iso_extract_dir,
    const char *mok_key,
    const char *mok_cert,
    int verbose,
    int efuse_usb_mode,
    const char *mok_build_dir
) {
    g_verbose = verbose;
    
    log_info("=== RPM Secure Boot Patcher ===");
    log_info("Photon release dir: %s", photon_release_dir);
    log_info("ISO extract dir: %s", iso_extract_dir);
    
    /* Construct paths */
    char rpm_dir[512], specs_dir[512], iso_rpm_dir[512];
    snprintf(rpm_dir, sizeof(rpm_dir), "%s/stage/RPMS/x86_64", photon_release_dir);
    snprintf(specs_dir, sizeof(specs_dir), "%s/SPECS", photon_release_dir);
    snprintf(iso_rpm_dir, sizeof(iso_rpm_dir), "%s/RPMS/x86_64", iso_extract_dir);
    
    /* Extract release from path (e.g., /root/5.0 -> 5.0) */
    const char *release = strrchr(photon_release_dir, '/');
    release = release ? release + 1 : photon_release_dir;
    
    /* Step 1: Discover packages */
    discovered_packages_t *packages = rpm_discover_packages(rpm_dir, specs_dir, release);
    if (!packages) {
        log_error("Package discovery failed");
        return RPM_PATCH_ERR_DISCOVERY_FAILED;
    }
    
    /* Step 2: Set up build configuration */
    rpm_build_config_t config = {0};
    /* v1.9.86: the build directory is the caller's (--work-dir), defaulting
     * to the documented /tmp/rpm_mok_build; the custom kernel's modules are
     * read from the release dir actually in use, not from /root/<release>. */
    const char *mb = (mok_build_dir && mok_build_dir[0]) ? mok_build_dir : "/tmp/rpm_mok_build";
    char mbp[1024];
    config.work_dir = strdup(mb);
    snprintf(mbp, sizeof(mbp), "%s/SPECS", mb);
    config.specs_dir = strdup(mbp);
    snprintf(mbp, sizeof(mbp), "%s/rpmbuild", mb);
    config.rpmbuild_dir = strdup(mbp);
    snprintf(mbp, sizeof(mbp), "%s/output", mb);
    config.output_dir = strdup(mbp);
    snprintf(mbp, sizeof(mbp), "%s/kernel-build", photon_release_dir);
    config.kernel_build_dir = strdup(mbp);
    config.source_rpm_dir = strdup(rpm_dir);
    config.source_specs_dir = strdup(specs_dir);
    config.mok_key = strdup(mok_key);
    config.mok_cert = strdup(mok_cert);
    config.release = strdup(release);
    config.verbose = verbose;
    config.efuse_usb_mode = efuse_usb_mode;
    
    /* Get keys_dir from mok_key path (e.g., /root/hab_keys/MOK.key -> /root/hab_keys) */
    char keys_dir[512];
    strncpy(keys_dir, mok_key, sizeof(keys_dir) - 1);
    char *last_slash = strrchr(keys_dir, '/');
    if (last_slash) *last_slash = '\0';
    config.keys_dir = strdup(keys_dir);
    
    /* Create work directories */
    mkdir_p(config.work_dir);
    mkdir_p(config.specs_dir);
    mkdir_p(config.rpmbuild_dir);
    mkdir_p(config.output_dir);
    
    /* Step 3: Generate SPEC files */
    int ret = rpm_generate_mok_specs(&config, packages);
    if (ret != RPM_PATCH_SUCCESS) {
        log_error("SPEC generation failed");
        rpm_free_discovered_packages(packages);
        return ret;
    }
    
    /* Step 4: Build packages */
    ret = rpm_build_mok_packages(&config, packages);
    if (ret != RPM_PATCH_SUCCESS) {
        log_error("Package build failed");
        rpm_free_discovered_packages(packages);
        return ret;
    }
    
    /* Step 5: Validate packages */
    log_info("Validating built packages...");
    glob_t glob_result;
    char pattern[512];
    snprintf(pattern, sizeof(pattern), "%s/*-mok-*.rpm", config.output_dir);
    
    if (glob(pattern, 0, NULL, &glob_result) == 0) {
        for (size_t i = 0; i < glob_result.gl_pathc; i++) {
            rpm_validation_result_t *vr = rpm_validate_mok_package(
                glob_result.gl_pathv[i], mok_cert);
            
            if (vr) {
                if (!vr->signature_valid) {
                    log_error("Signature validation failed for %s: %s", 
                              glob_result.gl_pathv[i],
                              vr->error_message ? vr->error_message : "unknown error");
                } else {
                    log_info("Validated: %s", glob_result.gl_pathv[i]);
                }
                rpm_free_validation_result(vr);
            }
        }
        globfree(&glob_result);
    }
    
    /* Step 6: Integrate into ISO */
    ret = rpm_integrate_to_iso(iso_rpm_dir, &config);
    if (ret != RPM_PATCH_SUCCESS) {
        log_error("ISO integration failed");
        rpm_free_discovered_packages(packages);
        return ret;
    }
    
    /* Cleanup */
    rpm_free_discovered_packages(packages);
    
    log_info("=== RPM Secure Boot Patcher Complete ===");
    return RPM_PATCH_SUCCESS;
}

/* ============================================================================
 * Cleanup Functions
 * ============================================================================ */

void rpm_free_package_info(rpm_package_info_t *pkg) {
    if (!pkg) return;
    free(pkg->rpm_path);
    free(pkg->name);
    free(pkg->version);
    free(pkg->release);
    free(pkg->arch);
    free(pkg->spec_path);
    if (pkg->files) {
        for (int i = 0; i < pkg->file_count; i++) {
            free(pkg->files[i]);
        }
        free(pkg->files);
    }
    free(pkg);
}

void rpm_free_discovered_packages(discovered_packages_t *packages) {
    if (!packages) return;
    rpm_free_package_info(packages->grub_efi);
    rpm_free_package_info(packages->linux_kernel);
    rpm_free_package_info(packages->linux_esx_kernel);
    rpm_free_package_info(packages->shim_signed);
    rpm_free_package_info(packages->shim);
    free(packages->release);
    free(packages->dist_tag);
    free(packages);
}

void rpm_free_validation_result(rpm_validation_result_t *result) {
    if (!result) return;
    free(result->error_message);
    free(result);
}

void rpm_free_build_config(rpm_build_config_t *config) {
    if (!config) return;
    free(config->kernel_build_dir);
    free(config->work_dir);
    free(config->specs_dir);
    free(config->rpmbuild_dir);
    free(config->output_dir);
    free(config->source_rpm_dir);
    free(config->source_specs_dir);
    free(config->mok_key);
    free(config->mok_cert);
    free(config->release);
}
