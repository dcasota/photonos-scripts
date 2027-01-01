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
//! - a malformed line, a missing reason or date, a decision date in the
//!   future or a key no group of the matrix has is a configuration error:
//!   it stops every `run` before anything starts, so a stale exclusion
//!   cannot hide something silently;
//! - `until` is decided only for groups among the selected rows, since it
//!   needs the group's tree and patch; a run whose selection has an
//!   undecidable one stops, any other run carries on;
//! - `report` never stops on an exclusion: it warns, shows an undecidable
//!   exclusion as in force with a flag, and renders the table;
//! - an exclusion whose `until` condition no longer holds has ended, and the
//!   group is built and run again, with a notice;
//! - an excluded group whose ISO is cached and current stays excluded, with
//!   a notice: the decision is the owner's to lift, not the cache's.

use crate::config::Config;
use crate::matrix::Permutation;
use crate::variants::{GroupExclusion, Until};

/// Whether a group exclusion applies.
#[derive(Debug, Clone, PartialEq)]
pub enum State {
    InForce,
    /// Its `until` condition no longer holds: the group runs again.
    Expired(String),
    /// Its `until` could not be decided (why); a run that selects the group
    /// stops, a report shows it in force with a flag.
    Undecided(String),
    /// The group is outside the selection, so its `until` was not decided.
    Unchecked,
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub excl: GroupExclusion,
    pub state: State,
}

impl Decision {
    /// Excluded: in force, or not decided either way (never silently lifted).
    pub fn excludes(&self) -> bool {
        !matches!(self.state, State::Expired(_))
    }

    /// How the excluded group reads: the decision, flagged when its `until`
    /// is undecided.
    pub fn label(&self) -> String {
        match &self.state {
            State::Undecided(why) => format!("{} [until={} undecidable, treated as in force: {why}]", self.excl.describe(), until_text(&self.excl)),
            _ => self.excl.describe(),
        }
    }
}

fn until_text(e: &GroupExclusion) -> String {
    e.until.as_ref().map(|u| u.to_string()).unwrap_or_default()
}

/// The exclusions with their states, and the configuration errors among
/// them (one message each, every one collected).
#[derive(Debug, Default)]
pub struct Resolved {
    pub decisions: Vec<Decision>,
    pub problems: Vec<String>,
}

/// Check every exclusion against the matrix, and decide the `until` of
/// those whose group `evaluate` names (the selection).
///
/// `kernel_of` answers the kernel NEVR a row's ISO builds to (`until=kernel:`).
pub fn resolve(
    list: &[GroupExclusion],
    rows: &[Permutation],
    today: &str,
    evaluate: &dyn Fn(&str) -> bool,
    kernel_of: &mut dyn FnMut(&Permutation) -> Result<String, String>,
) -> Resolved {
    let mut keys: Vec<String> = rows.iter().map(Permutation::iso_key).collect();
    keys.sort();
    keys.dedup();
    let mut out = Resolved::default();
    for e in list {
        let Some(row) = rows.iter().find(|p| p.iso_key() == e.key) else {
            out.problems.push(format!(
                "line {}: excluded group {} is no ISO group of the matrix (its groups: {}); correct or remove the line",
                e.line,
                e.key,
                keys.join(", ")
            ));
            continue;
        };
        if today.len() == 10 && e.decided.as_str() > today {
            out.problems.push(format!("line {}: excluded group {} was decided={}, after today ({today})", e.line, e.key, e.decided));
            continue;
        }
        let state = match &e.until {
            None => State::InForce,
            Some(_) if !evaluate(&e.key) => State::Unchecked,
            Some(Until::Kernel(want)) => match kernel_of(row) {
                Ok(k) if k == *want => State::InForce,
                Ok(k) => State::Expired(format!("its kernel builds to {k} now, not {want} (until=kernel:{want})")),
                Err(why) => State::Undecided(why),
            },
        };
        out.decisions.push(Decision { excl: e.clone(), state });
    }
    out
}

/// What `run` makes of the exclusions: a configuration error, or an
/// undecidable `until` of a selected group, stops it; the rest is printed.
pub fn for_run(r: Resolved, label: &str, say: &mut dyn FnMut(&str)) -> Result<Vec<Decision>, String> {
    let mut problems = r.problems;
    for d in &r.decisions {
        if let State::Undecided(why) = &d.state {
            problems.push(format!(
                "line {}: excluded group {} is selected and its until={} cannot be decided: {why}",
                d.excl.line,
                d.excl.key,
                until_text(&d.excl)
            ));
        }
    }
    if !problems.is_empty() {
        return Err(format!("{label}: [excluded groups]: {}", problems.join("; ")));
    }
    for x in &r.decisions {
        match &x.state {
            State::InForce => say(&format!("  excluded {:<24} {}", x.excl.key, x.excl.describe())),
            State::Expired(why) => say(&format!(
                "  notice   {:<24} exclusion of line {} has ended: {why}; the group is built and run again - remove the line",
                x.excl.key, x.excl.line
            )),
            State::Unchecked => say(&format!(
                "  notice   {:<24} not selected: its until={} was not decided",
                x.excl.key,
                until_text(&x.excl)
            )),
            State::Undecided(_) => {}
        }
    }
    Ok(r.decisions)
}

/// What `report` makes of them: every problem is a warning, never a stop.
/// The warnings are returned to be listed in the report itself.
pub fn for_report(r: Resolved, label: &str) -> (Vec<Decision>, Vec<String>) {
    let mut warnings: Vec<String> =
        r.problems.iter().map(|p| format!("warning: {label}: [excluded groups]: {p}; the line is ignored in this report")).collect();
    for d in &r.decisions {
        if let State::Undecided(why) = &d.state {
            warnings.push(format!(
                "warning: {label}: line {}: until={} of excluded group {} cannot be decided ({why}); shown as in force",
                d.excl.line,
                until_text(&d.excl),
                d.excl.key
            ));
        }
    }
    (r.decisions, warnings)
}

/// The exclusion that excludes group `key`, if any.
pub fn in_force<'a>(decisions: &'a [Decision], key: &str) -> Option<&'a Decision> {
    decisions.iter().find(|d| d.excl.key == key && d.excludes())
}

/// The configuration the exclusion decisions of row `p` read its tree from:
/// the row's subrelease root, with a generic equivalent row's canister
/// flavour. `run`'s entry refresh fetches this tree too (runner::origin_refs_of).
pub fn decision_cfg(cfg: &Config, p: &Permutation) -> Config {
    let mut c = cfg.for_subrelease(p.subrelease);
    // a generic equivalent row's kernel is the generic canister kernel (r13: 7.3.9)
    if let Some(f) = p.canister_flavour() {
        c.canister_flavour = f.to_string();
    }
    c
}

/// The kernel NEVR the ISO of row `p` builds to: a kernel profile's own, or
/// the release tree's of the row's subrelease with the row's variant patch
/// (and, for an equivalent row, the embedded canister patch) applied.
pub fn row_kernel_nevr(cfg: &Config, p: &Permutation) -> Result<String, String> {
    let c = decision_cfg(cfg, p);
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

/// The configuration checks of `run`, before any selection: the variants
/// file parses, and no exclusion names an unknown group or a future date.
pub fn check_config(cfg: &Config, all: &[Permutation]) -> Result<(), String> {
    let vs = crate::variants::load_file(&cfg.variants_file)?;
    let today: String = crate::job::now().chars().take(10).collect();
    let r = resolve(&vs.excluded_groups, all, &today, &|_| false, &mut |_| Err("not decided".into()));
    if r.problems.is_empty() {
        Ok(())
    } else {
        Err(format!("{}: [excluded groups]: {}", cfg.variants_file.label(), r.problems.join("; ")))
    }
}

/// The exclusions of `cfg`'s variants file for `run`: checked against `all`
/// (the whole matrix: an exclusion of a group outside `--only` is not
/// stale), with `until` decided for the groups of `selected` only - the
/// rows the run would drive, after the host's own refusals.
pub fn load_for_run(cfg: &Config, all: &[Permutation], selected: &[Permutation], say: &mut dyn FnMut(&str)) -> Result<Vec<Decision>, String> {
    let vs = crate::variants::load_file(&cfg.variants_file)?;
    let today: String = crate::job::now().chars().take(10).collect();
    let keys: Vec<String> = selected.iter().map(Permutation::iso_key).collect();
    let r = resolve(&vs.excluded_groups, all, &today, &|k| keys.iter().any(|x| x == k), &mut |p| row_kernel_nevr(cfg, p));
    for_run(r, &cfg.variants_file.label(), say)
}

/// The decision trees (and their release branch) of the exclusions with an
/// `until` whose group is among `selected`: the trees that must be current
/// before `until` is decided.
pub fn until_trees(cfg: &Config, all: &[Permutation], selected: &[Permutation]) -> Result<Vec<(std::path::PathBuf, String)>, String> {
    let vs = crate::variants::load_file(&cfg.variants_file)?;
    let keys: Vec<String> = selected.iter().map(Permutation::iso_key).collect();
    let mut out = Vec::new();
    for e in vs.excluded_groups.iter().filter(|e| e.until.is_some() && keys.contains(&e.key)) {
        if let Some(p) = all.iter().find(|p| p.iso_key() == e.key) {
            let c = decision_cfg(cfg, p);
            let r = (c.photon_tree, c.release);
            if !out.contains(&r) {
                out.push(r);
            }
        }
    }
    Ok(out)
}

/// The decision trees of the `until`s phase 1 deferred (left undecided in
/// `decisions`, the result of [`precheck_for_run`]): their remote head was
/// known to differ from the local ref.
pub fn deferred_trees(cfg: &Config, all: &[Permutation], decisions: &[Decision]) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for d in decisions.iter().filter(|d| matches!(d.state, State::Undecided(_))) {
        if let Some(p) = all.iter().find(|p| p.iso_key() == d.excl.key) {
            let t = decision_cfg(cfg, p).photon_tree;
            if !out.contains(&t) {
                out.push(t);
            }
        }
    }
    out
}

/// The decision tree and release of row `p`, and its local `origin/<release>`
/// (None: absent), when a fetch could change its undecidable `until`: the
/// tree is a git tree. Whatever the read's error (the read-tree of a missing
/// ref, a kernel directory the stale base lacks, a patch made for a newer
/// base), a refresh of that tree may repair it. No tree: no fetch helps.
fn fetchable(cfg: &Config, p: &Permutation) -> Option<(std::path::PathBuf, String, Option<String>)> {
    let c = decision_cfg(cfg, p);
    if !c.photon_tree.join(".git").exists() {
        return None;
    }
    Some((c.photon_tree.clone(), c.release.clone(), crate::build::origin_sha(&c.photon_tree, &c.release)))
}

/// `run`'s first, local pass over the exclusions: the same as
/// [`load_for_run`], on the trees as they are (nothing fetched). Any problem
/// stops the run, except an undecidable `until` that a fetch can change
/// ([`fetchable`]: any failed read on an existing git tree whose
/// `origin/<release>` is absent or differs from its remote's known head):
/// it is named, kept as undecided (in force) and left to the
/// authoritative [`load_for_run`] after the refresh. It says only the
/// deferrals; the verdicts are the authoritative pass's to print.
pub fn precheck_for_run(cfg: &Config, all: &[Permutation], selected: &[Permutation], say: &mut dyn FnMut(&str)) -> Result<Vec<Decision>, String> {
    let vs = crate::variants::load_file(&cfg.variants_file)?;
    let today: String = crate::job::now().chars().take(10).collect();
    let keys: Vec<String> = selected.iter().map(Permutation::iso_key).collect();
    let r = resolve(&vs.excluded_groups, all, &today, &|k| keys.iter().any(|x| x == k), &mut |p| row_kernel_nevr(cfg, p));
    // the candidates: any failed read on an existing git tree
    let cands: Vec<Option<(std::path::PathBuf, String, Option<String>)>> = r
        .decisions
        .iter()
        .map(|d| match &d.state {
            State::Undecided(_) => all.iter().find(|p| p.iso_key() == d.excl.key).and_then(|p| fetchable(cfg, p)),
            _ => None,
        })
        .collect();
    // ...deferred only if that ref is known to move: its remote's head is
    // known and differs from it (an absent local ref differs). A current ref,
    // or a remote that did not answer, fails now.
    let refs: Vec<(std::path::PathBuf, String)> = cands.iter().flatten().map(|(t, b, _)| (t.clone(), b.clone())).collect();
    let mut heads = crate::build::remote_heads(&refs).into_iter();
    let mut undecided = Vec::new();
    let mut decided = Vec::new();
    for (mut d, c) in r.decisions.into_iter().zip(cands) {
        match c {
            Some((tree, branch, local)) => match heads.next().flatten() {
                Some(head) if local.as_deref() != Some(head.as_str()) => undecided.push(d),
                head => {
                    if let State::Undecided(why) = &d.state {
                        let more = match head {
                            Some(_) if why.starts_with("git apply --cached ") => format!("origin/{branch} is current; the patch itself does not apply"),
                            Some(_) => format!("origin/{branch} is current; a fetch cannot change this"),
                            None => format!("the remote of {} did not answer, so a refresh cannot help now", tree.display()),
                        };
                        d.state = State::Undecided(format!("{why}; {more}"));
                    }
                    decided.push(d);
                }
            },
            None => decided.push(d),
        }
    }
    // problems stop the run; the verdicts (in force, ended, not selected)
    // are phase 2's to print, from the refreshed trees - not said here
    let mut out = for_run(Resolved { decisions: decided, problems: r.problems }, &cfg.variants_file.label(), &mut |_| {})?;
    for d in &undecided {
        if let State::Undecided(why) = &d.state {
            say(&format!(
                "  deferred {:<23} until={} cannot be decided from the local trees ({why}); decided again once they are refreshed",
                d.excl.key,
                until_text(&d.excl)
            ));
        }
    }
    out.extend(undecided);
    Ok(out)
}

/// The exclusions for `report`, with its warnings. A variants file that
/// does not parse stops it, as every command that reads the file; any other
/// problem is a warning.
pub fn load_for_report(cfg: &Config, all: &[Permutation], selected: &[Permutation]) -> Result<(Vec<Decision>, Vec<String>), String> {
    let vs = crate::variants::load_file(&cfg.variants_file)?;
    let today: String = crate::job::now().chars().take(10).collect();
    let keys: Vec<String> = selected.iter().map(Permutation::iso_key).collect();
    let r = resolve(&vs.excluded_groups, all, &today, &|k| keys.iter().any(|x| x == k), &mut |p| row_kernel_nevr(cfg, p));
    Ok(for_report(r, &cfg.variants_file.label()))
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

    /// verify takes a pinned row's expected kernel from the row's subrelease
    /// tree, as its build did. From the mainline configuration (92) the
    /// generic linux is SPECS/92/linux; r13 (gate job 178) expected that
    /// 6.12.123-7 against the 7.3.9-2 it built from SPECS/93/linux and booted.
    #[test]
    fn a_pinned_row_reads_its_kernel_from_its_subrelease_tree() {
        let all = crate::matrix::parse(include_str!("../config/permutations.tsv"), "builtin").unwrap();
        let row = |id: &str| all.iter().find(|p| p.id == id).unwrap().clone();
        let spec93 = "%global build_if %{photon_subrelease} >= 93\nName: linux\nVersion: 7.3.9\nRelease: 2%{?dist}\n\
                      %if 0%{?canister73_equivalent}\n%define fips_canister_version %{fips_canister73_override}\n%endif\n";
        let main = crate::specresolve::test_sr93_tree("rowk-main", false, 92);
        let sr = crate::specresolve::test_sr93_tree("rowk-sr93", false, 93);
        for t in [&main, &sr] {
            std::fs::write(t.join("SPECS/93/linux/linux.spec"), spec93).unwrap();
        }
        let mut cfg = Config::for_test(&main);
        cfg.work = crate::safepath::test_base().join(format!("shk-rowk-work-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cfg.work);
        let root = cfg.work.join("sr93-root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::rename(&sr, root.join(&cfg.release)).unwrap();

        let patch = cfg.variant_patches.join("poi-2.8.patch");
        assert_eq!(row_kernel_nevr(&cfg, &row("r13")).unwrap(), "7.3.9-2.ph5");
        // what the mainline configuration alone answers for r13: the mistake
        let mut generic = cfg.clone();
        generic.canister_flavour = "linux".into();
        assert_eq!(crate::build::equivalent_kernel_nevr(&generic, &patch).unwrap(), "6.12.123-6.ph5");
        // a linux-esx row at 93 (r11) is on SPECS/92/linux either way
        assert_eq!(
            row_kernel_nevr(&cfg, &row("r11")).unwrap(),
            crate::build::equivalent_kernel_nevr(&cfg, &patch).unwrap(),
            "r11 unchanged"
        );

        let _ = std::fs::remove_dir_all(&cfg.work);
        let _ = std::fs::remove_dir_all(&main);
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

    const K: &str = "minimal/2.8/equivalent/sr90";
    fn all(_: &str) -> bool {
        true
    }

    #[test]
    fn an_exclusion_of_a_real_group_is_in_force() {
        let r = rows();
        assert_eq!(r[0].iso_key(), K);
        let d = for_run(resolve(&[excl(K, None)], &r, "2026-12-28", &all, &mut |_| panic!("no until: no kernel asked")), "v", &mut |_| {}).unwrap();
        assert_eq!(d[0].state, State::InForce);
        assert_eq!(in_force(&d, K).unwrap().label(), "excluded by decision (2026-12-27): FIPS checks");
        assert!(in_force(&d, "minimal/2.8/prebuilt/sr90").is_none());
    }

    /// A stale line must stop the run, not hide nothing quietly.
    #[test]
    fn an_exclusion_of_no_group_stops_every_run() {
        let r = resolve(&[excl("minimal/2.8/equivalent/sr89", None)], &rows(), "2026-12-28", &|_| false, &mut |_| Ok(String::new()));
        let e = for_run(r, "v", &mut |_| {}).unwrap_err();
        assert!(e.contains("line 7") && e.contains("sr89") && e.contains("no ISO group") && e.contains(K), "{e}");
    }

    #[test]
    fn a_decision_in_the_future_stops_every_run() {
        let r = resolve(&[excl(K, None)], &rows(), "2026-12-26", &|_| false, &mut |_| Ok(String::new()));
        assert!(for_run(r, "v", &mut |_| {}).unwrap_err().contains("after today"));
    }

    #[test]
    fn until_kernel_holds_while_the_kernel_stays_and_ends_when_it_moves() {
        let r = rows();
        let mut asked = Vec::new();
        let d = resolve(&[excl(K, Some("6.1.196-3.ph5"))], &r, "2026-12-28", &all, &mut |p| {
            asked.push(p.id.clone());
            Ok("6.1.196-3.ph5".into())
        });
        assert_eq!(d.decisions[0].state, State::InForce);
        assert_eq!(asked, vec!["m01"], "the kernel of the group's own row");
        let d = for_run(resolve(&[excl(K, Some("6.1.196-3.ph5"))], &r, "2026-12-28", &all, &mut |_| Ok("6.1.197-1.ph5".into())), "v", &mut |_| {}).unwrap();
        match &d[0].state {
            State::Expired(why) => assert!(why.contains("6.1.197-1.ph5") && why.contains("until=kernel:6.1.196-3.ph5"), "{why}"),
            s => panic!("{s:?}"),
        }
        assert!(in_force(&d, K).is_none(), "an ended exclusion excludes nothing");
    }

    /// A selected group whose until cannot be decided stops the run: never a
    /// guess either way.
    #[test]
    fn an_undecidable_until_of_a_selected_group_stops_the_run() {
        let r = resolve(&[excl(K, Some("6.1.196-3.ph5"))], &rows(), "2026-12-28", &all, &mut |_| Err("no tree".into()));
        let e = for_run(r, "v", &mut |_| {}).unwrap_err();
        assert!(e.contains("is selected") && e.contains("cannot be decided: no tree"), "{e}");
    }

    /// `run --only k16`: the sr90 group is not selected, so its until is not
    /// decided at all - even where it could not be - and the run goes on.
    #[test]
    fn a_run_that_does_not_select_the_group_never_decides_its_until() {
        let mut asked = 0;
        let selected = |k: &str| k == "full/latest/prebuilt";
        let r = resolve(&[excl(K, Some("6.1.196-3.ph5"))], &rows(), "2026-12-28", &selected, &mut |_| {
            asked += 1;
            Err("no tree".into())
        });
        let mut said = Vec::new();
        let d = for_run(r, "v", &mut |m| said.push(m.to_string())).unwrap();
        assert_eq!(asked, 0, "no tree or patch is read for it");
        assert_eq!(d[0].state, State::Unchecked);
        assert!(in_force(&d, K).is_some(), "still excluded, never silently lifted");
        assert!(said.iter().any(|m| m.contains("not selected") && m.contains("until=kernel:6.1.196-3.ph5")), "{said:?}");
        // a configuration error still stops that run
        let r = resolve(&[excl("full/9.9/prebuilt", None)], &rows(), "2026-12-28", &selected, &mut |_| Ok(String::new()));
        assert!(for_run(r, "v", &mut |_| {}).is_err());
    }

    /// `report` warns and goes on: an undecidable until reads as in force,
    /// flagged; a stale line is ignored with a warning.
    #[test]
    fn a_report_warns_and_never_stops() {
        let r = resolve(
            &[excl(K, Some("6.1.196-3.ph5")), excl("minimal/2.8/equivalent/sr89", None)],
            &rows(),
            "2026-12-28",
            &all,
            &mut |_| Err("no tree".into()),
        );
        let (d, warned) = for_report(r, "v");
        let x = in_force(&d, K).expect("in force");
        assert!(x.label().starts_with("excluded by decision (2026-12-27): FIPS checks [until=kernel:6.1.196-3.ph5 undecidable"), "{}", x.label());
        assert!(warned.iter().any(|w| w.contains("sr89") && w.contains("ignored")), "{warned:?}");
        assert!(warned.iter().any(|w| w.contains("cannot be decided (no tree)")), "{warned:?}");
    }

    #[test]
    fn every_problem_is_named_at_once() {
        let r = resolve(&[excl("minimal/2.8/equivalent/sr89", None), excl("full/2.8/prebuilt", None)], &rows(), "2026-12-28", &all, &mut |_| Ok(String::new()));
        let e = for_run(r, "v", &mut |_| {}).unwrap_err();
        assert!(e.contains("sr89") && e.contains("full/2.8/prebuilt"), "{e}");
    }
}
