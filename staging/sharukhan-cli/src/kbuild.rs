//! ISO builds with a kernel from a wrapper profile (`--kernel 7.3`).
//!
//! A derived wrapper (`sharukhan wrapper derive`) turns Photon 5.0 into a tree
//! for another kernel: its pin script rewrites the kernel specs, enables the
//! rebased patch sets and, for a canister build, the FIPS series its profile
//! names. The cascade runs that same pin script as one injection instead of
//! the wrapper's own driver, so a kernel build gets everything the cascade
//! does (purge between phases, verified sources, retries) and nothing is
//! re-implemented.
//!
//! Such a build never touches the trees of other builds: it runs in its own
//! root (`$MC_WORK/kbuild/<kernel>`), with its own ISO cache and variant
//! patch directories. `/root/common` and `/root/experimental/*` belong to
//! whoever else builds on this host.

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::config::Config;
use crate::wrapper::base::Base;
use crate::wrapper::derive;
use crate::wrapper::profile::Profile;

/// Everything a kernel-profile build needs, resolved from the profile.
#[derive(Debug, Clone)]
pub struct KernelBuild {
    /// The profile's release, e.g. `7.3`.
    pub name: String,
    /// Where the profile came from (a file, or built in), and its text.
    pub profile_source: String,
    pub profile_text: String,
    pub profile: Profile,
    /// The release branch the profile's patches live on.
    pub branch: String,
    /// The NEVR `linux` builds to - and the canister it builds carries.
    pub nevr: String,
    /// The derived wrapper's pin script (its EMBEDPIN heredoc).
    pub pins: String,
    /// Packages the derived wrapper builds before `make image`.
    pub prebuild: Vec<String>,
    /// The Photon release whose userland the build keeps (e.g. `5.0`): where
    /// a published canister would be.
    pub userland: String,
}


/// The heredoc body between `cat > "$PINOUT" << 'EMBEDPIN'` and `EMBEDPIN`.
pub fn pin_script(wrapper: &str) -> Result<String, String> {
    const OPEN: &str = "cat > \"$PINOUT\" << 'EMBEDPIN'\n";
    const CLOSE: &str = "\nEMBEDPIN\n";
    let start = wrapper
        .find(OPEN)
        .ok_or("the derived wrapper has no EMBEDPIN pin script")?
        + OPEN.len();
    let len = wrapper[start..]
        .find(CLOSE)
        .ok_or("the derived wrapper's pin script is never closed")?;
    if wrapper[start + len + CLOSE.len()..].contains(OPEN) {
        return Err("the derived wrapper has two pin scripts".into());
    }
    let body = &wrapper[start..start + len + 1];
    if !body.contains("\nworktree_now\n") {
        return Err("the pin script does not run worktree_now".into());
    }
    Ok(body.to_string())
}

/// The `pkgs="..."` list of the wrapper's pre-build, in its order.
pub fn prebuild_packages(wrapper: &str) -> Result<Vec<String>, String> {
    derive::pkgs_list(wrapper).map_err(|e| format!("the wrapper's pre-build list: {e}"))
}

pub fn load(name: &str) -> Result<KernelBuild, String> {
    // A profile directory given explicitly is the one under review; otherwise
    // the profile compiled into the binary.
    let file = format!("{name}.json");
    crate::safepath::check_name("a kernel profile", &file)?;
    let (profile_source, profile_text) = match crate::safepath::env_path("SHARUKHAN_WRAPPER_PROFILES")? {
        Some(d) => {
            let p = d.join(&file);
            let t = fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            (p.display().to_string(), t)
        }
        None => {
            let t = crate::wrapper::embedded::profile(&file)
                .ok_or_else(|| format!("no kernel profile {file} is built in (set SHARUKHAN_WRAPPER_PROFILES for one on disk)"))?;
            (format!("built-in profiles/kernel/{file}"), t.to_string())
        }
    };
    let profile = Profile::parse(&profile_text, &profile_source).map_err(|e| e.to_string())?;
    let target = profile.release().map_err(|e| e.to_string())?;
    if target.ksrc() != name {
        return Err(format!("{profile_source} is the profile of {}, not {name}", target.ksrc()));
    }
    // Likewise the base wrapper: a directory given explicitly, else built in.
    // the base wrapper's name comes from the profile file: one plain name
    crate::safepath::check_name("the profile's base wrapper", &profile.base.script)?;
    let base_text = match crate::safepath::env_path("SHARUKHAN_WRAPPERS")? {
        Some(d) => {
            let p = d.join(&profile.base.script);
            fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?
        }
        None => crate::wrapper::embedded::base(&profile.base.script)
            .ok_or_else(|| format!("the base wrapper {} is not built in (set SHARUKHAN_WRAPPERS for one on disk)", profile.base.script))?
            .to_string(),
    };
    let base = Base::parse(&base_text).map_err(|e| e.to_string())?;
    let derived = derive::derive_text(&base_text, &profile).map_err(|e| e.to_string())?;
    let pins = pin_script(&derived.script)?;
    let prebuild = prebuild_packages(&derived.script)?;
    let nevr = format!(
        "{}-{}{}",
        target.rpm_version(),
        target.rpm_release(profile.rpm_release_iteration),
        base.userland.dist()
    );
    Ok(KernelBuild {
        name: name.to_string(),
        profile_source,
        profile_text,
        branch: target.branch(),
        profile,
        nevr,
        pins,
        prebuild,
        userland: base.userland.full(),
    })
}

/// The configuration a kernel build runs under: its own build root, release
/// tree, ISO cache and variant patches. Nothing else changes.
pub fn effective_cfg(cfg: &Config, kb: &KernelBuild) -> Config {
    // Already this kernel's configuration (a test command applied it): the
    // paths are derived once, never nested.
    if cfg.kernel.as_ref().map(|k| k.name == kb.name).unwrap_or(false) {
        return cfg.clone();
    }
    let mut k = cfg.clone();
    k.kernel = Some(crate::config::KernelAxis {
        name: kb.name.clone(),
        nevr: kb.nevr.clone(),
        userland: kb.userland.clone(),
        installer_release_bump: kb
            .profile
            .installer_patches
            .as_ref()
            .map(|ip| ip.patches.len() as u32)
            .unwrap_or(0),
    });
    let root = cfg.work.join("kbuild").join(&kb.name);
    k.build_root = root.clone();
    k.release = kb.branch.clone();
    k.photon_tree = root.join(&kb.branch);
    k.variant_patches = cfg.variant_patches.join(format!("k{}", kb.name));
    k.iso_cache = cfg.iso_cache.join(format!("k{}", kb.name));
    k
}

/// `--kernel <release>` on a test command (plan, run, install, verify ...):
/// the rows are run against that kernel profile's media, in its own ISO
/// cache and variant patches, and verified against its kernel.
pub fn apply(cfg: &Config, name: &str) -> Result<Config, String> {
    let kb = load(name)?;
    Ok(effective_cfg(cfg, &kb))
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Clone (or fetch) the isolated release tree and verify its branch carries
/// what the profile names - the tarball manifest, every patch file and, for
/// a FIPS profile, every file of the series manifest. Refused before hours
/// are spent, not discovered in %prep.
pub fn prepare_release_tree(
    kc: &Config,
    kb: &KernelBuild,
    log: &mut dyn FnMut(&str),
) -> Result<(), String> {
    // The isolated common tree too: the build's input record names its
    // commit before the cascade runs.
    let common = kc.build_root.join(&kc.build_common);
    if !common.join(".git").exists() {
        fs::create_dir_all(&kc.build_root).map_err(|e| format!("{}: {e}", kc.build_root.display()))?;
        log(&format!("cloning {} ({}) -> {}", kc.photon_remote, kc.build_common, common.display()));
        let ok = Command::new("git")
            .args(["clone", "--quiet", "-b", &kc.build_common, &kc.photon_remote])
            .arg(&common)
            .status()
            .map_err(|e| format!("git clone: {e}"))?;
        if !ok.success() {
            return Err(format!("cloning {} failed", kc.build_common));
        }
    } else {
        git(&common, &["fetch", "-q", "origin", &kc.build_common])?;
    }
    let tree = &kc.photon_tree;
    let parent = tree.parent().ok_or("release tree has no parent")?;
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    if !tree.join(".git").exists() {
        log(&format!("cloning {} ({}) -> {}", kc.photon_remote, kb.branch, tree.display()));
        let ok = Command::new("git")
            .args(["clone", "--quiet", "-b", &kb.branch, &kc.photon_remote])
            .arg(tree)
            .status()
            .map_err(|e| format!("git clone: {e}"))?;
        if !ok.success() {
            return Err(format!("cloning {} failed", kb.branch));
        }
    } else {
        git(tree, &["fetch", "-q", "origin", &kb.branch])?;
    }
    let report = crate::wrapper::branch::verify(tree, &kb.profile).map_err(|e| e.to_string())?;
    log(&format!(
        "branch {} at {} carries the profile ({} checks)",
        kb.branch,
        &report.commit[..12.min(report.commit.len())],
        report.checked.len()
    ));
    for c in &report.checked {
        log(&format!("  {c}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_committed_profile_yields_its_pin_script_and_nevr() {
        let kb = load("7.3-rc4").unwrap();
        assert_eq!(kb.branch, "experimental/linux-7.3-rc4");
        assert_eq!(kb.nevr, "7.3.0-0.rc4.1.ph5");
        assert!(kb.pins.contains("pin_73rc4 \"$KDIR/linux.spec\""));
        assert!(kb.pins.contains("enable_fips_73rc4 \"$KDIR_ESX/linux-esx.spec\""));
        assert!(!kb.pins.contains("SPECS/linux/linux"), "no kernel path written into the pins");
        assert!(kb.pins.trim_end().ends_with("worktree_now"));
        assert!(kb.prebuild.contains(&"photon-os-installer".to_string()), "{:?}", kb.prebuild);
    }

    #[test]
    fn a_wrapper_without_or_with_two_pin_scripts_is_refused() {
        assert!(pin_script("#!/bin/sh\necho hi\n").is_err());
        let one = "cat > \"$PINOUT\" << 'EMBEDPIN'\nx\nworktree_now\nEMBEDPIN\n";
        assert_eq!(pin_script(one).unwrap(), "x\nworktree_now\n");
        assert!(pin_script(&format!("{one}{one}")).is_err());
        assert!(pin_script("cat > \"$PINOUT\" << 'EMBEDPIN'\nx\n").is_err());
    }

    #[test]
    fn the_prebuild_list_is_parsed_and_validated() {
        let w = "x sudo make -j8 pkgs=\"audit,rsyslog\" THREADS=8";
        assert_eq!(prebuild_packages(w).unwrap(), vec!["audit", "rsyslog"]);
        let split = "'sudo make -j8 pkgs=\"audit,rsyslog,'\n            'aide,sudo\" THREADS=8'";
        assert_eq!(prebuild_packages(split).unwrap(), vec!["audit", "rsyslog", "aide", "sudo"]);
        assert!(prebuild_packages("x sudo make -j8 pkgs=\"a;rm\" y").is_err());
        assert!(prebuild_packages("nothing").unwrap().is_empty());
    }

    #[test]
    fn rows_under_a_kernel_take_the_equivalent_canister_and_paths_are_not_nested() {
        let cfg = Config::load();
        let k = apply(&cfg, "7.3-rc4").unwrap();
        assert_eq!(k.kernel.as_ref().unwrap().nevr, "7.3.0-0.rc4.1.ph5");
        // applying again (build-iso under a test command) must not nest paths
        let kb = load("7.3-rc4").unwrap();
        let again = effective_cfg(&k, &kb);
        assert_eq!(again.iso_cache, k.iso_cache);
        assert_eq!(again.build_root, k.build_root);
        if let Ok(rows) = crate::matrix::rows(&k) {
            // the tree's own rows take it; another release's are skipped
            // with their reason and keep their axes
            assert!(rows.iter().filter(|p| p.release.is_none()).all(|p| p.canister == "equivalent"));
            assert!(rows.iter().filter(|p| p.release.is_some()).all(|p| p.canister != "equivalent" && crate::matrix::profile_skip(&k, p).is_some()));
        }
    }

    #[test]
    fn a_kernel_build_runs_in_its_own_root() {
        let kb = load("7.3-rc4").unwrap();
        let cfg = Config::load();
        let k = effective_cfg(&cfg, &kb);
        assert!(k.build_root.ends_with("kbuild/7.3-rc4"));
        assert_eq!(k.photon_tree, k.build_root.join("experimental/linux-7.3-rc4"));
        assert_eq!(k.release, "experimental/linux-7.3-rc4");
        assert_ne!(k.iso_cache, cfg.iso_cache);
        assert_ne!(k.variant_patches, cfg.variant_patches);
        assert!(!k.build_root.starts_with("/root/common") && k.build_root != PathBuf::from("/root"));
    }
}
