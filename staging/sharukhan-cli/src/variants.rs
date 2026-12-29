//! The installer variants and the `common` branches, read from data.
//!
//! Which PR branches make up a variant is project state, not code: it changes
//! whenever a PR opens, merges or is stacked anew, and the reasons a branch is
//! in a variant (a range rule, an alternative) belong next to it. They live in
//! `config/variants.conf` (SHARUKHAN_VARIANTS):
//!
//! ```text
//! # comment
//! [variant 2.8]
//! fix/some-branch      # why it is here
//! [common]
//! fix/a-common-branch
//! [release 4.0]
//! fix/a-4.0-branch     # a PR on another release's line
//! [excluded]
//! fix/an-alternative   # the reason is required
//! [excluded groups]
//! minimal/2.8/equivalent/sr90  decided=2026-12-27  until=kernel:6.1.196-3.ph5  # the reason is required
//! ```
//!
//! The first `[variant ...]` section is the default variant: what `--poi`
//! means when it is not given, and what the fast loop builds.
//!
//! `[excluded groups]` takes ISO groups out of `run` by owner decision: the
//! key is the one `run` prints (`<iso>/<poi>/<canister>[/sr<n>][/rel<r>]`),
//! `decided=` the date of the decision, the comment its reason, and the
//! optional `until=` the condition that ends it (`kernel:<NEVR>`: while the
//! group's kernel builds to exactly that NEVR). An excluded group is neither
//! built nor run, and its rows count as neither passed nor failed
//! (crate::exclusion).
//!
//! A `[release <r>]` section lists the PR branches of another Photon release
//! line (4.0): that release's ISOs are built from its own tree with exactly
//! these branches applied (crate::relbuild). It may be empty: the release's
//! ISOs are then its upstream tree as it is.
//!
//! A missing or malformed file is an error, never an empty list: a variant
//! patch built from nothing would prove nothing. `check` compares the file
//! with the fork's open PRs, so a branch that merged or closed is reported
//! instead of silently fetched from a stale ref.

use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub name: String,
    pub branches: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Variants {
    pub variants: Vec<Variant>,
    pub common: Vec<String>,
    /// Open PRs deliberately in no variant, each with its reason (the
    /// comment on its line is required).
    pub excluded: Vec<(String, String)>,
    /// ISO groups `run` leaves out by owner decision (`[excluded groups]`).
    pub excluded_groups: Vec<GroupExclusion>,
    /// `[release <r>]`: the PR branches of another release line, by release.
    pub releases: Vec<Variant>,
}

/// One `[excluded groups]` line: an ISO group left out by owner decision.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupExclusion {
    /// The group key as `run` prints it (`Permutation::iso_key`).
    pub key: String,
    /// The date of the decision, `YYYY-MM-DD`.
    pub decided: String,
    /// What ends the exclusion; None: only removing the line does.
    pub until: Option<Until>,
    /// Why, from the line's comment; never empty.
    pub reason: String,
    /// The line of the file, for messages.
    pub line: usize,
}

/// The condition that ends a group exclusion.
#[derive(Debug, Clone, PartialEq)]
pub enum Until {
    /// In force while the group's kernel builds to exactly this NEVR
    /// (`6.1.196-3.ph5`); a moved kernel ends it.
    Kernel(String),
}

impl std::fmt::Display for Until {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Until::Kernel(n) => write!(f, "kernel:{n}"),
        }
    }
}

impl GroupExclusion {
    /// How an excluded group and its rows are named wherever a refused or
    /// skipped one is: the run's output, the job log, `report`.
    pub fn describe(&self) -> String {
        format!("excluded by decision ({}): {}", self.decided, self.reason)
    }
}

/// A group key in the form `Permutation::iso_key` writes: three non-empty
/// fields, then an optional `sr<n>` and an optional `rel<r>`, in that order.
fn valid_group_key(k: &str) -> bool {
    let plain = |s: &str, extra: &[char]| {
        s.chars().any(|c| c.is_ascii_alphanumeric()) && s.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
    };
    let parts: Vec<&str> = k.split('/').collect();
    if parts.len() < 3 || parts.len() > 5 {
        return false;
    }
    if !plain(parts[0], &[]) || !plain(parts[1], &['.', '_', '-']) || !plain(parts[2], &['.', '_', '-', '+']) {
        return false;
    }
    let mut rest = parts[3..].iter().peekable();
    if let Some(n) = rest.peek().and_then(|p| p.strip_prefix("sr")) {
        if n.is_empty() || !n.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        rest.next();
    }
    if let Some(p) = rest.next() {
        match p.strip_prefix("rel") {
            Some(r) if plain(r, &['.']) => {}
            _ => return false,
        }
    }
    rest.next().is_none()
}

/// A calendar date `YYYY-MM-DD` (leap years included).
pub(crate) fn valid_date(d: &str) -> bool {
    let b = d.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let num = |s: &str| -> Option<u32> { s.chars().all(|c| c.is_ascii_digit()).then(|| s.parse().ok()).flatten() };
    let (Some(y), Some(m), Some(day)) = (num(&d[0..4]), num(&d[5..7]), num(&d[8..10])) else {
        return false;
    };
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    y >= 2000 && (1..=days).contains(&day)
}

/// An RPM `version-release` (the dist included): two non-empty parts.
fn valid_nevr(n: &str) -> bool {
    n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '~' | '-'))
        && n.split_once('-').map(|(v, r)| !v.is_empty() && !r.is_empty() && !r.contains('-')).unwrap_or(false)
}

/// One `[excluded groups]` line; `line` without its comment, `raw` with it.
fn parse_group_exclusion(n: usize, line: &str, raw: &str) -> Result<GroupExclusion, String> {
    let mut words = line.split_whitespace();
    let key = words.next().unwrap_or_default();
    if !valid_group_key(key) {
        return Err(format!(
            "line {n}: '{key}' is not an ISO group key (<iso>/<poi>/<canister>[/sr<n>][/rel<r>], as `run` prints it)"
        ));
    }
    let (mut decided, mut until) = (None, None);
    for w in words {
        match w.split_once('=') {
            Some(("decided", d)) => {
                if decided.is_some() {
                    return Err(format!("line {n}: {key} has decided= twice"));
                }
                if !valid_date(d) {
                    return Err(format!("line {n}: {key} decided={d} is not a date (YYYY-MM-DD)"));
                }
                decided = Some(d.to_string());
            }
            Some(("until", u)) => {
                if until.is_some() {
                    return Err(format!("line {n}: {key} has until= twice"));
                }
                until = Some(match u.split_once(':') {
                    Some(("kernel", nevr)) if valid_nevr(nevr) => Until::Kernel(nevr.to_string()),
                    Some(("kernel", nevr)) => {
                        return Err(format!("line {n}: {key} until=kernel:{nevr} is not a kernel version-release (6.1.196-3.ph5)"))
                    }
                    _ => return Err(format!("line {n}: {key} until={u}: the only condition is kernel:<version-release>")),
                });
            }
            _ => return Err(format!("line {n}: {key}: '{w}' is neither decided=<YYYY-MM-DD> nor until=kernel:<version-release>")),
        }
    }
    let decided = decided.ok_or_else(|| format!("line {n}: excluded group {key} needs decided=<YYYY-MM-DD>"))?;
    let reason = raw.find('#').map(|p| raw[p + 1..].trim()).unwrap_or("");
    if reason.is_empty() {
        return Err(format!("line {n}: excluded group {key} needs its reason as a comment"));
    }
    Ok(GroupExclusion { key: key.to_string(), decided, until, reason: reason.to_string(), line: n })
}

/// The installer branch of a variant: `fix/poi-*` or
/// `upstream/photon-os-installer-*`; nothing else in a variant names "poi".
pub fn installer_branch(v: &Variant) -> Option<&str> {
    v.branches.iter().find(|b| is_installer(b)).map(String::as_str)
}

fn is_installer(b: &str) -> bool {
    b.contains("/poi-") || b.contains("photon-os-installer")
}

/// A branch name git accepts as a ref component, without the forms that
/// would change what a range or a refspec means.
fn valid_branch(b: &str) -> bool {
    !b.is_empty()
        && b.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'))
        && !b.contains("..")
        && !b.starts_with(['/', '-', '.'])
        && !b.ends_with(['/', '.'])
        && !b.ends_with(".lock")
}

pub fn parse(text: &str) -> Result<Variants, String> {
    enum Sec {
        None,
        Variant(usize),
        Common,
        Excluded,
        ExcludedGroups,
        Release(usize),
    }
    let mut out = Variants {
        variants: Vec::new(),
        common: Vec::new(),
        excluded: Vec::new(),
        excluded_groups: Vec::new(),
        releases: Vec::new(),
    };
    let mut sec = Sec::None;
    let mut seen_common = false;
    for (i, raw) in text.lines().enumerate() {
        let n = i + 1;
        let line = match raw.find('#') {
            Some(p) => &raw[..p],
            None => raw,
        }
        .trim();
        if line.is_empty() {
            continue;
        }
        if let Some(h) = line.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            let h = h.trim();
            if h == "excluded" {
                sec = Sec::Excluded;
            } else if h == "excluded groups" {
                sec = Sec::ExcludedGroups;
            } else if h == "common" {
                if seen_common {
                    return Err(format!("line {n}: a second [common] section"));
                }
                seen_common = true;
                sec = Sec::Common;
            } else if let Some(name) = h.strip_prefix("variant ").map(str::trim) {
                if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
                    return Err(format!("line {n}: variant name '{name}' is not a plain name"));
                }
                if out.variants.iter().any(|v| v.name == name) {
                    return Err(format!("line {n}: variant {name} defined twice"));
                }
                out.variants.push(Variant { name: name.to_string(), branches: Vec::new() });
                sec = Sec::Variant(out.variants.len() - 1);
            } else if let Some(rel) = h.strip_prefix("release ").map(str::trim) {
                // a release is MAJOR.MINOR: it names a branch line (4.0), and
                // a typo must not quietly define a release nothing builds
                let ok = rel.split_once('.').is_some_and(|(a, b)| {
                    !a.is_empty() && !b.is_empty() && a.bytes().all(|c| c.is_ascii_digit()) && b.bytes().all(|c| c.is_ascii_digit())
                });
                if !ok {
                    return Err(format!("line {n}: release '{rel}' is not MAJOR.MINOR"));
                }
                if out.releases.iter().any(|v| v.name == rel) {
                    return Err(format!("line {n}: release {rel} defined twice"));
                }
                out.releases.push(Variant { name: rel.to_string(), branches: Vec::new() });
                sec = Sec::Release(out.releases.len() - 1);
            } else {
                return Err(format!("line {n}: unknown section [{h}]"));
            }
            continue;
        }
        if let Sec::ExcludedGroups = sec {
            let g = parse_group_exclusion(n, line, raw)?;
            if let Some(d) = out.excluded_groups.iter().find(|x| x.key == g.key) {
                return Err(format!("line {n}: group {} excluded twice (first on line {})", g.key, d.line));
            }
            out.excluded_groups.push(g);
            continue;
        }
        if line.split_whitespace().count() != 1 || !valid_branch(line) {
            return Err(format!("line {n}: '{line}' is not one branch name"));
        }
        let list = match sec {
            Sec::None => return Err(format!("line {n}: branch {line} outside a section")),
            Sec::Variant(k) => &mut out.variants[k].branches,
            Sec::Common => &mut out.common,
            // handled above, before the branch-name check
            Sec::ExcludedGroups => continue,
            Sec::Release(k) => &mut out.releases[k].branches,
            Sec::Excluded => {
                let why = raw.find('#').map(|p| raw[p + 1..].trim()).unwrap_or("");
                if why.is_empty() {
                    return Err(format!("line {n}: excluded {line} needs its reason as a comment"));
                }
                if out.excluded.iter().any(|(b, _)| b == line) {
                    return Err(format!("line {n}: {line} excluded twice"));
                }
                out.excluded.push((line.to_string(), why.to_string()));
                continue;
            }
        };
        if list.iter().any(|b| b == line) {
            return Err(format!("line {n}: {line} listed twice in the same section"));
        }
        list.push(line.to_string());
    }
    if out.variants.is_empty() {
        return Err("no [variant ...] section".into());
    }
    if !seen_common {
        return Err("no [common] section (it may be empty, but it must be there)".into());
    }
    for v in &out.variants {
        let hits = v.branches.iter().filter(|b| is_installer(b)).count();
        if hits != 1 {
            return Err(format!("variant {} carries {hits} installer branches; exactly one is required", v.name));
        }
    }
    Ok(out)
}

/// A variants file on disk (tests); everything else goes through [`load_file`].
#[cfg(test)]
pub fn load(path: &std::path::Path) -> Result<Variants, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e} (SHARUKHAN_VARIANTS)", path.display()))?;
    parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// The variants of a configuration file: built in, or the file its setting names.
pub fn load_file(f: &crate::config::DataFile) -> Result<Variants, String> {
    parse(&f.text()?).map_err(|e| format!("{}: {e}", f.label()))
}

impl Variants {
    /// The branches of another release line; None when the file has no
    /// section for it (which is not the same as an empty section: the release
    /// is then not one the file speaks for).
    pub fn release_branches(&self, release: &str) -> Option<&[String]> {
        self.releases.iter().find(|v| v.name == release).map(|v| v.branches.as_slice())
    }

    /// The default variant: the first section of the file.
    pub fn default_variant(&self) -> &Variant {
        &self.variants[0]
    }

    /// Every branch of every variant, in first-seen order, without repeats.
    pub fn all_variant_branches(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for v in &self.variants {
            for b in &v.branches {
                if !out.contains(&b.as_str()) {
                    out.push(b);
                }
            }
        }
        out
    }
}

/// What the file says against what the fork has open: branches no open PR
/// heads (merged, closed or renamed), and open PRs on the release or common
/// line that no section lists.
pub struct Drift {
    pub not_open: Vec<String>,
    pub unlisted: Vec<(u64, String, String)>,
}

/// A PR is covered when a section lists it, when a listed branch is stacked
/// on it (the range rule: the child is listed and carries its parent's
/// commits), or when it is excluded with a reason.
pub fn drift(v: &Variants, open: &[(u64, String, String)], release: &str, common: &str) -> Drift {
    let listed: BTreeSet<&str> = v
        .all_variant_branches()
        .into_iter()
        .chain(v.common.iter().map(String::as_str))
        .chain(v.releases.iter().flat_map(|r| r.branches.iter().map(String::as_str)))
        .collect();
    let excluded: BTreeSet<&str> = v.excluded.iter().map(|(b, _)| b.as_str()).collect();
    let heads: BTreeSet<&str> = open.iter().map(|(_, h, _)| h.as_str()).collect();
    let base_of = |h: &str| open.iter().find(|(_, x, _)| x == h).map(|(_, _, b)| b.as_str());
    let mut covered: BTreeSet<&str> = BTreeSet::new();
    for b in &listed {
        let mut cur = *b;
        for _ in 0..30 {
            covered.insert(cur);
            match base_of(cur) {
                Some(p) if heads.contains(p) => cur = p,
                _ => break,
            }
        }
    }
    // the root an open PR stacks down to: the release and common lines count,
    // and every other release line the file has a section for
    let root_of = |h: &str| {
        let mut cur = h;
        for _ in 0..30 {
            match base_of(cur) {
                Some(p) if heads.contains(p) => cur = p,
                Some(p) => return p.to_string(),
                None => break,
            }
        }
        String::new()
    };
    Drift {
        not_open: listed.iter().chain(excluded.iter()).filter(|b| !heads.contains(**b)).map(|b| b.to_string()).collect(),
        unlisted: open
            .iter()
            .filter(|(_, h, _)| !covered.contains(h.as_str()) && !excluded.contains(h.as_str()))
            .filter(|(_, h, _)| {
                let r = root_of(h);
                r == release || r == common || v.releases.iter().any(|x| x.name == r)
            })
            .cloned()
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = "# head\n[variant 2.8]\nfix/poi-a  # installer\nfix/b\n\n[variant latest]\nfix/poi-c\nfix/b\n[common]\nfix/common-x\n";

    #[test]
    fn a_well_formed_file_parses_with_comments() {
        let v = parse(OK).unwrap();
        assert_eq!(v.variants.len(), 2);
        assert_eq!(v.variants[0].branches, vec!["fix/poi-a", "fix/b"]);
        assert_eq!(installer_branch(&v.variants[1]), Some("fix/poi-c"));
        assert_eq!(v.common, vec!["fix/common-x"]);
        assert_eq!(v.all_variant_branches(), vec!["fix/poi-a", "fix/b", "fix/poi-c"]);
    }

    #[test]
    fn malformed_files_are_refused() {
        for (bad, why) in [
            ("[variant 2.8]\nfix/poi-a\n", "no [common]"),
            ("[common]\n", "no [variant"),
            ("fix/x\n[variant a]\nfix/poi-a\n[common]\n", "outside a section"),
            ("[variant a]\nfix/poi-a\nfix/poi-b\n[common]\n", "2 installer branches"),
            ("[variant a]\nfix/b\n[common]\n", "0 installer branches"),
            ("[variant a]\nfix/poi-a\nfix/poi-a\n[common]\n", "listed twice"),
            ("[variant a]\nfix/poi-a\n[variant a]\nfix/poi-b\n[common]\n", "defined twice"),
            ("[variant a]\nfix/poi-a two\n[common]\n", "not one branch"),
            ("[variant a]\nfix/poi-a\norigin/5.0..x\n[common]\n", "not one branch"),
            ("[variant a]\nfix/poi-a\n[extra]\n[common]\n", "unknown section"),
            ("[variant a]\nfix/poi-a\n[common]\n[excluded]\nfix/x\n", "needs its reason"),
        ] {
            let e = parse(bad).unwrap_err();
            assert!(e.contains(why), "{bad:?}: {e}");
        }
    }

    const G: &str = "[variant a]\nfix/poi-a\n[common]\n[excluded groups]\n";

    #[test]
    fn a_group_exclusion_parses_with_date_reason_and_until() {
        let v = parse(&format!(
            "{G}# a comment line\nminimal/2.8/equivalent/sr90  decided=2026-12-27  until=kernel:6.1.196-3.ph5  # 6.1 FIPS canister; owner decision\n\
             full/latest/prebuilt+hyperv/sr93/rel5.0 decided=2024-02-29 # no until\n"
        ))
        .unwrap();
        assert_eq!(v.excluded_groups.len(), 2);
        let g = &v.excluded_groups[0];
        assert_eq!(g.key, "minimal/2.8/equivalent/sr90");
        assert_eq!(g.decided, "2026-12-27");
        assert_eq!(g.until, Some(Until::Kernel("6.1.196-3.ph5".into())));
        assert_eq!(g.reason, "6.1 FIPS canister; owner decision");
        assert_eq!(g.line, 6);
        assert_eq!(g.describe(), "excluded by decision (2026-12-27): 6.1 FIPS canister; owner decision");
        assert_eq!(v.excluded_groups[1].until, None);
        // the branch sections are untouched by it
        assert!(v.excluded.is_empty() && v.common.is_empty());
    }

    #[test]
    fn malformed_group_exclusions_are_refused() {
        for (bad, why) in [
            ("minimal/2.8/equivalent/sr90 decided=2026-12-27\n", "needs its reason"),
            ("minimal/2.8/equivalent/sr90 decided=2026-12-27 #   \n", "needs its reason"),
            ("minimal/2.8/equivalent/sr90 # why\n", "needs decided="),
            ("minimal/2.8/equivalent/sr90 decided=27.12.2026 # why\n", "not a date"),
            ("minimal/2.8/equivalent/sr90 decided=2026-02-30 # why\n", "not a date"),
            ("minimal/2.8/equivalent/sr90 decided=2025-02-29 # why\n", "not a date"),
            ("minimal/2.8/equivalent/sr90 decided=2026-13-01 # why\n", "not a date"),
            ("minimal/2.8/equivalent/sr90 decided= # why\n", "not a date"),
            ("minimal/2.8/equivalent/sr90 decided=2026-12-27 decided=2026-12-28 # why\n", "decided= twice"),
            ("minimal/2.8/equivalent/sr90 decided=2026-12-27 until=kernel:6.1.196 # why\n", "not a kernel version-release"),
            ("minimal/2.8/equivalent/sr90 decided=2026-12-27 until=kernel: # why\n", "not a kernel version-release"),
            ("minimal/2.8/equivalent/sr90 decided=2026-12-27 until=2027-01-01 # why\n", "the only condition is kernel:"),
            ("minimal/2.8/equivalent/sr90 decided=2026-12-27 until=kernel:6.1.196-3.ph5 until=kernel:6.1.196-4.ph5 # why\n", "until= twice"),
            ("minimal/2.8/equivalent/sr90 decided=2026-12-27 because # why\n", "neither decided="),
            ("minimal/2.8 decided=2026-12-27 # why\n", "not an ISO group key"),
            ("minimal/2.8/equivalent/90 decided=2026-12-27 # why\n", "not an ISO group key"),
            ("minimal/2.8/equivalent/sr/rel5 decided=2026-12-27 # why\n", "not an ISO group key"),
            ("minimal/2.8/equivalent/rel5.0/sr90 decided=2026-12-27 # why\n", "not an ISO group key"),
            ("minimal/../equivalent decided=2026-12-27 # why\n", "not an ISO group key"),
            ("fix/some-branch # a branch is no group\n", "not an ISO group key"),
            (
                "minimal/2.8/equivalent/sr90 decided=2026-12-27 # one\nminimal/2.8/equivalent/sr90 decided=2026-12-27 # two\n",
                "excluded twice (first on line 5)",
            ),
        ] {
            let e = parse(&format!("{G}{bad}")).unwrap_err();
            assert!(e.contains(why), "{bad:?}: {e}");
        }
    }

    #[test]
    fn drift_names_stale_and_unlisted_branches() {
        let v = parse(OK).unwrap();
        let open = vec![
            (1, "fix/poi-a".to_string(), "5.0".to_string()),
            (2, "fix/b".to_string(), "5.0".to_string()),
            (3, "fix/poi-c".to_string(), "5.0".to_string()),
            (4, "fix/new".to_string(), "5.0".to_string()),
            (5, "fix/stacked".to_string(), "fix/b".to_string()),
        ];
        let d = drift(&v, &open, "5.0", "common");
        assert_eq!(d.not_open, vec!["fix/common-x"]);
        assert_eq!(d.unlisted.iter().map(|x| x.0).collect::<Vec<_>>(), vec![4, 5]);
        // a listed child covers its parent; an excluded PR needs no section
        let with = format!("{OK}fix/stacked\n[excluded]\nfix/new  # an alternative of fix/b\n").replace("[common]\nfix/common-x\nfix/stacked", "[common]\nfix/common-x");
        let mut v2 = parse(&with).unwrap();
        v2.variants[0].branches.push("fix/stacked".into());
        let open2: Vec<_> = open.iter().cloned().map(|(n, h, b)| if n == 2 { (n, h, "fix/poi-a".to_string()) } else { (n, h, b) }).collect();
        let d2 = drift(&v2, &open2, "5.0", "common");
        assert!(d2.unlisted.is_empty(), "{:?}", d2.unlisted);
    }

    /// Another release line's section: its branches are listed apart, its PRs
    /// are covered by it, and a malformed release name fails the load.
    #[test]
    fn a_release_section_lists_another_release_line() {
        let v = parse(&format!("{OK}[release 4.0]\nfix/linux-5.10-x  # 4.0 kernel\n")).unwrap();
        assert_eq!(v.release_branches("4.0"), Some(&["fix/linux-5.10-x".to_string()][..]));
        assert_eq!(v.release_branches("6.0"), None, "no section is not an empty one");
        // an empty section is a release built as upstream has it
        assert_eq!(parse(&format!("{OK}[release 4.0]\n")).unwrap().release_branches("4.0"), Some(&[][..]));
        for (bad, why) in [
            (format!("{OK}[release 4]\n"), "MAJOR.MINOR"),
            (format!("{OK}[release 4.x]\n"), "MAJOR.MINOR"),
            (format!("{OK}[release 4.0]\n[release 4.0]\n"), "defined twice"),
            (format!("{OK}[release 4.0]\nfix/a\nfix/a\n"), "listed twice"),
        ] {
            let e = parse(&bad).unwrap_err();
            assert!(e.contains(why), "{bad:?}: {e}");
        }
        // drift: a 4.0 PR is unlisted without the section, covered with it
        let open = vec![(98, "fix/linux-5.10-x".to_string(), "4.0".to_string()), (99, "fix/linux-5.10-y".to_string(), "4.0".to_string())];
        let d = drift(&v, &open, "5.0", "common");
        assert_eq!(d.unlisted.iter().map(|x| x.0).collect::<Vec<_>>(), vec![99]);
        let plain = parse(OK).unwrap();
        assert!(drift(&plain, &open, "5.0", "common").unlisted.is_empty(), "a release the file has no section for is not its business");
    }

    /// The shipped file must parse: a broken edit fails here, not two hours
    /// into a build.
    #[test]
    fn the_shipped_file_parses() {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/variants.conf");
        let v = load(&p).unwrap();
        assert!(v.variants.iter().any(|x| x.name == "2.8"));
    }
}
