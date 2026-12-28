//! ISO groups left out of `run` by owner decision.
//!
//! A group whose ISO cannot be had is refused, and a refused group fails the
//! run - rightly: nobody decided to do without its rows. When the owner HAS
//! decided (the subrelease-90 canister-equivalent group on 2026-12-27: its
//! FIPS canister stops at vmware's FIPS build checks, and no FIPS check is
//! relaxed to pass it), every gate would fail on the same refusal and say
//! nothing new. `[excluded groups]` in the variants file records such a
//! decision (crate::variants::GroupExclusion):
//!
//! - an excluded group is not built and its rows are not run;
//! - the run counts them as neither passed nor failed, and names them, with
//!   the date and reason, wherever a refused group is named;
//! - an exclusion that names no group of the matrix, is malformed or has a
//!   decision date in the future stops `run` and `report` before anything
//!   starts: a stale exclusion must not hide something silently;
//! - an exclusion whose `until` condition no longer holds has ended, and the
//!   group is built and run again, with a notice;
//! - an excluded group whose ISO is cached and current stays excluded, with
//!   a notice: the decision is the owner's to lift, not the cache's.

use crate::config::Config;
use crate::matrix::Permutation;
use crate::variants::{GroupExclusion, Until};

/// Whether a group exclusion applies to this run.
#[derive(Debug, Clone, PartialEq)]
pub enum State {
    InForce,
    /// Its `until` condition no longer holds: the group runs again.
    Expired(String),
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub excl: GroupExclusion,
    pub state: State,
}

/// Check every exclusion against the matrix and decide its `until`.
///
/// `kernel_of` answers the kernel NEVR a row's ISO builds to (`until=kernel:`).
/// Every problem is collected, so one run names them all.
pub fn resolve(
    list: &[GroupExclusion],
    rows: &[Permutation],
    today: &str,
    kernel_of: &mut dyn FnMut(&Permutation) -> Result<String, String>,
) -> Result<Vec<Decision>, String> {
    let mut keys: Vec<String> = rows.iter().map(Permutation::iso_key).collect();
    keys.sort();
    keys.dedup();
    let mut problems = Vec::new();
    let mut out = Vec::new();
    for e in list {
        let Some(row) = rows.iter().find(|p| p.iso_key() == e.key) else {
            problems.push(format!(
                "line {}: excluded group {} is no ISO group of the matrix (its groups: {}); correct or remove the line",
                e.line,
                e.key,
                keys.join(", ")
            ));
            continue;
        };
        if today.len() == 10 && e.decided.as_str() > today {
            problems.push(format!("line {}: excluded group {} was decided={}, after today ({today})", e.line, e.key, e.decided));
            continue;
        }
        let state = match &e.until {
            None => State::InForce,
            Some(Until::Kernel(want)) => match kernel_of(row) {
                Ok(k) if k == *want => State::InForce,
                Ok(k) => State::Expired(format!("its kernel builds to {k} now, not {want} (until=kernel:{want})")),
                Err(why) => {
                    problems.push(format!(
                        "line {}: excluded group {}: until=kernel:{want} cannot be decided: {why}",
                        e.line, e.key
                    ));
                    continue;
                }
            },
        };
        out.push(Decision { excl: e.clone(), state });
    }
    if problems.is_empty() {
        Ok(out)
    } else {
        Err(format!("[excluded groups]: {}", problems.join("; ")))
    }
}

/// The exclusion in force for group `key`, if any.
pub fn in_force<'a>(decisions: &'a [Decision], key: &str) -> Option<&'a GroupExclusion> {
    decisions.iter().find(|d| d.excl.key == key && d.state == State::InForce).map(|d| &d.excl)
}

/// The kernel NEVR the ISO of row `p` builds to: a kernel profile's own, or
/// the release tree's of the row's subrelease with the row's variant patch
/// (and, for an equivalent row, the embedded canister patch) applied.
pub fn row_kernel_nevr(cfg: &Config, p: &Permutation) -> Result<String, String> {
    let c = cfg.for_subrelease(p.subrelease);
    if let Some(k) = &c.kernel {
        return Ok(k.nevr.clone());
    }
    let patch = c.variant_patches.join(format!("poi-{}.patch", p.poi));
    if crate::matrix::canister_mode_of(&p.canister) == "equivalent" {
        crate::build::equivalent_kernel_nevr(&c, &patch)
    } else {
        crate::build::kernel_nevr(&c, &patch)
    }
}

/// The exclusions of `cfg`'s variants file, checked against `rows` (the whole
/// matrix, not a selection: an exclusion of a group outside `--only` is not
/// stale), with each one's state printed.
pub fn load(cfg: &Config, rows: &[Permutation], say: &mut dyn FnMut(&str)) -> Result<Vec<Decision>, String> {
    let vs = crate::variants::load_file(&cfg.variants_file)?;
    let today: String = crate::job::now().chars().take(10).collect();
    let d = resolve(&vs.excluded_groups, rows, &today, &mut |p| row_kernel_nevr(cfg, p))
        .map_err(|e| format!("{}: {e}", cfg.variants_file.label()))?;
    for x in &d {
        match &x.state {
            State::InForce => say(&format!("  excluded {:<24} {}", x.excl.key, x.excl.describe())),
            State::Expired(why) => say(&format!(
                "  notice   {:<24} exclusion of line {} has ended: {why}; the group is built and run again - remove the line",
                x.excl.key, x.excl.line
            )),
        }
    }
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<Permutation> {
        let tsv = "# id iso poi stig fs mode variant doc expect canister net firmware subrelease\n\
                   m01 minimal 2.8 no ext4 ks none pass pass equivalent v4-dhcp-untag efi 90\n\
                   m02 minimal 2.8 yes ext4 ks none pass pass equivalent v4-dhcp-untag efi 90\n\
                   m03 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi 90\n";
        crate::matrix::parse(tsv, "test").unwrap()
    }

    fn excl(key: &str, until: Option<&str>) -> GroupExclusion {
        GroupExclusion {
            key: key.into(),
            decided: "2026-12-27".into(),
            until: until.map(|u| Until::Kernel(u.into())),
            reason: "FIPS checks".into(),
            line: 7,
        }
    }

    #[test]
    fn an_exclusion_of_a_real_group_is_in_force() {
        let r = rows();
        let key = r[0].iso_key();
        assert_eq!(key, "minimal/2.8/equivalent/sr90");
        let d = resolve(&[excl(&key, None)], &r, "2026-12-28", &mut |_| panic!("no until: no kernel asked")).unwrap();
        assert_eq!(d[0].state, State::InForce);
        assert_eq!(in_force(&d, &key).unwrap().describe(), "excluded by decision (2026-12-27): FIPS checks");
        assert!(in_force(&d, "minimal/2.8/prebuilt/sr90").is_none());
    }

    /// A stale line must stop the run, not hide nothing quietly.
    #[test]
    fn an_exclusion_of_no_group_is_an_error() {
        let e = resolve(&[excl("minimal/2.8/equivalent/sr89", None)], &rows(), "2026-12-28", &mut |_| Ok(String::new())).unwrap_err();
        assert!(e.contains("line 7") && e.contains("sr89") && e.contains("no ISO group") && e.contains("minimal/2.8/equivalent/sr90"), "{e}");
    }

    #[test]
    fn a_decision_in_the_future_is_an_error() {
        let e = resolve(&[excl("minimal/2.8/equivalent/sr90", None)], &rows(), "2026-12-26", &mut |_| Ok(String::new())).unwrap_err();
        assert!(e.contains("after today"), "{e}");
    }

    #[test]
    fn until_kernel_holds_while_the_kernel_stays_and_ends_when_it_moves() {
        let r = rows();
        let k = "minimal/2.8/equivalent/sr90";
        let mut asked = Vec::new();
        let d = resolve(&[excl(k, Some("6.1.196-3.ph5"))], &r, "2026-12-28", &mut |p| {
            asked.push(p.id.clone());
            Ok("6.1.196-3.ph5".into())
        })
        .unwrap();
        assert_eq!(d[0].state, State::InForce);
        assert_eq!(asked, vec!["m01"], "the kernel of the group's own row");
        let d = resolve(&[excl(k, Some("6.1.196-3.ph5"))], &r, "2026-12-28", &mut |_| Ok("6.1.197-1.ph5".into())).unwrap();
        match &d[0].state {
            State::Expired(why) => assert!(why.contains("6.1.197-1.ph5") && why.contains("until=kernel:6.1.196-3.ph5"), "{why}"),
            s => panic!("{s:?}"),
        }
        assert!(in_force(&d, k).is_none(), "an ended exclusion excludes nothing");
        // undecidable is an error, never a guess either way
        let e = resolve(&[excl(k, Some("6.1.196-3.ph5"))], &r, "2026-12-28", &mut |_| Err("no tree".into())).unwrap_err();
        assert!(e.contains("cannot be decided: no tree"), "{e}");
    }

    #[test]
    fn every_problem_is_named_at_once() {
        let e = resolve(
            &[excl("minimal/2.8/equivalent/sr89", None), excl("full/2.8/prebuilt", None)],
            &rows(),
            "2026-12-28",
            &mut |_| Ok(String::new()),
        )
        .unwrap_err();
        assert!(e.contains("sr89") && e.contains("full/2.8/prebuilt"), "{e}");
    }
}
