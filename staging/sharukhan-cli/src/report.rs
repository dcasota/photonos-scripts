//! Per-permutation results harvested by the run phase.
//!
//! Result files are timestamped (checks-<UTC>.jsonl) with a checks-latest.jsonl
//! symlink, so a re-run never overwrites the evidence of the previous one.

use std::fs;
use std::path::Path;

#[derive(Default)]
pub struct Outcome {
    pub pass: usize,
    pub fail: usize,
    pub info: usize,
    pub stamp: String,
    pub failed_checks: Vec<String>,
    /// Neither passed nor failed, with the cause (oracle::INCONCLUSIVE_CHECK).
    pub inconclusive: Option<String>,
}

/// Minimal field extraction. The result files are one JSON object per line with
/// flat string values, so a tiny scanner avoids a serde dependency for what is
/// really a log format.
fn field(line: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let i = line.find(&pat)? + pat.len();
    let rest = &line[i..];
    let c = rest.find(':')? + 1;
    let rest = rest[c..].trim_start();
    if let Some(stripped) = rest.strip_prefix('"') {
        let end = stripped.find('"')?;
        Some(stripped[..end].to_string())
    } else {
        let end = rest.find([',', '}']).unwrap_or(rest.len());
        Some(rest[..end].trim().to_string())
    }
}

pub fn read(results_dir: &Path, id: &str) -> Option<Outcome> {
    let dir = results_dir.join(id);
    let latest = dir.join("checks-latest.jsonl");
    let path = if latest.exists() {
        latest
    } else {
        let mut cands: Vec<_> = fs::read_dir(&dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("checks") && n.ends_with(".jsonl"))
                    .unwrap_or(false)
            })
            .collect();
        cands.sort();
        cands.pop()?
    };
    let text = fs::read_to_string(&path).ok()?;
    let mut o = Outcome {
        stamp: fs::canonicalize(&path)
            .ok()
            .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
            .unwrap_or_default(),
        ..Default::default()
    };
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let status = field(line, "status")
            .or_else(|| field(line, "result"))
            .unwrap_or_default();
        let name = field(line, "check")
            .or_else(|| field(line, "name"))
            .unwrap_or_default();
        if name == crate::oracle::INCONCLUSIVE_CHECK {
            o.inconclusive = Some(field(line, "actual").unwrap_or_default());
        }
        match status.as_str() {
            "pass" => o.pass += 1,
            "fail" => {
                o.fail += 1;
                o.failed_checks.push(name);
            }
            _ => o.info += 1,
        }
    }
    Some(o)
}

/// The report table: one line per row, then the totals.
///
/// A row of a group excluded by owner decision (`excluded`) reads
/// `excluded` with the decision in place of its checks, whatever result it
/// has on disk: a result from before the decision is not this run's verdict,
/// and an excluded row is neither passed nor failed, so it counts in neither.
/// An inconclusive row (the boot wait ended with WSL interop down) reads
/// `inconclusive (<cause>)` and is not counted as failing. `notes` - the
/// exclusion problems `report` warns about - are listed under the table, so
/// the saved report carries them too.
pub fn render(
    rows: &[crate::matrix::Permutation],
    outcome: &dyn Fn(&str) -> Option<Outcome>,
    excluded: &dyn Fn(&crate::matrix::Permutation) -> Option<String>,
    notes: &[String],
) -> String {
    let mut out = String::new();
    let mut line = |cols: [&str; 9]| {
        out.push_str(&format!(
            "  {:<5} {:<8} {:<7} {:<5} {:<6} {:<10} {:<8} {:<28} {}\n",
            cols[0], cols[1], cols[2], cols[3], cols[4], cols[5], cols[6], cols[7], cols[8]
        ));
    };
    line(["ID", "ISO", "POI", "STIG", "FS", "DOC", "RESULT", "EVIDENCE", "FAILED CHECKS"]);
    let (mut run, mut failing, mut left_out, mut unsure) = (0, 0, 0, 0);
    for p in rows {
        let o = outcome(&p.id);
        let stamp = o.as_ref().map(|o| o.stamp.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into());
        let head = [p.id.as_str(), &p.iso_type, &p.poi, &p.stig, &p.fs, &p.doc];
        let (verdict, detail) = if let Some(why) = excluded(p) {
            left_out += 1;
            ("excluded".to_string(), why)
        } else if let Some(o) = &o {
            run += 1;
            // the rule `run` judged the row by; the checks file has no
            // install result, so it judges by the checks alone
            match crate::oracle::row_verdict(o.inconclusive.as_deref(), o.fail, true) {
                crate::oracle::RowVerdict::Inconclusive(cause) => {
                    unsure += 1;
                    (format!("inconclusive ({cause})"), String::new())
                }
                crate::oracle::RowVerdict::Failed => {
                    failing += 1;
                    (format!("{} FAIL", o.fail), o.failed_checks.join(", "))
                }
                crate::oracle::RowVerdict::Passed => (format!("{} pass", o.pass), String::new()),
            }
        } else {
            ("not run".to_string(), "-".to_string())
        };
        line([head[0], head[1], head[2], head[3], head[4], head[5], &verdict, &stamp, &detail]);
    }
    out.push_str(&format!("\n{run} of {} permutation(s) have results; {failing} with failing checks", rows.len()));
    if unsure > 0 {
        out.push_str(&format!("; {unsure} inconclusive, neither passed nor failed"));
    }
    if left_out > 0 {
        out.push_str(&format!("; {left_out} excluded by decision, neither passed nor failed"));
    }
    out.push('\n');
    for n in notes {
        out.push_str(&format!("  ! {n}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<crate::matrix::Permutation> {
        crate::matrix::parse(
            "k01 minimal 2.8 no ext4 ks none pass pass prebuilt v4-dhcp-untag efi 90\n\
             e01 minimal 2.8 no ext4 ks none pass pass equivalent v4-dhcp-untag efi 90\n\
             k02 minimal 2.8 yes ext4 ks none pass pass prebuilt v4-dhcp-untag efi 90\n\
             k03 full 2.8 yes ext4 ks none pass pass prebuilt v4-dhcp-untag efi 90\n",
            "test",
        )
        .unwrap()
    }

    fn outcomes(id: &str) -> Option<Outcome> {
        match id {
            "k01" => Some(Outcome { pass: 22, stamp: "checks-20261227T221337Z.jsonl".into(), ..Default::default() }),
            // an excluded row with an old passed result on disk
            "e01" => Some(Outcome { pass: 20, stamp: "checks-20261101T000000Z.jsonl".into(), ..Default::default() }),
            "k02" => Some(Outcome { pass: 21, fail: 1, stamp: "checks-x.jsonl".into(), failed_checks: vec!["install.result".into()], ..Default::default() }),
            _ => None,
        }
    }

    #[test]
    fn an_excluded_row_reads_excluded_with_its_decision_and_counts_nowhere() {
        let r = rows();
        let text = render(
            &r,
            &outcomes,
            &|p| (p.iso_key() == "minimal/2.8/equivalent/sr90").then(|| "excluded by decision (2026-12-27): FIPS checks".to_string()),
            &["exclusion line 9: group full/9.9/x is no ISO group of the matrix; the line is ignored in this report".to_string()],
        );
        let line = |id: &str| text.lines().find(|l| l.split_whitespace().next() == Some(id)).unwrap().to_string();
        let e = line("e01");
        assert!(e.contains(" excluded ") && e.ends_with("excluded by decision (2026-12-27): FIPS checks"), "{e}");
        assert_eq!(e.split_whitespace().nth(6), Some("excluded"), "an excluded row never reads as passed: {e}");
        assert!(!e.contains("20 pass"), "{e}");
        assert!(e.contains("checks-20261101T000000Z.jsonl"), "its last evidence stays findable: {e}");
        assert!(line("k01").contains("22 pass"));
        assert!(line("k02").contains("1 FAIL") && line("k02").ends_with("install.result"));
        assert!(line("k03").contains("not run"));
        assert!(
            text.contains("2 of 4 permutation(s) have results; 1 with failing checks; 1 excluded by decision, neither passed nor failed"),
            "{text}"
        );
        assert!(
            text.ends_with("  ! exclusion line 9: group full/9.9/x is no ISO group of the matrix; the line is ignored in this report\n"),
            "the warning is in the table, not only on stderr: {text}"
        );
    }

    /// The boot wait ended with WSL interop down and no check failed:
    /// inconclusive, not FAIL. The same outage beside a really failed check
    /// is FAIL: the rule is oracle::row_verdict, the one `run` applies.
    #[test]
    fn an_inconclusive_row_reads_inconclusive_and_is_not_failing() {
        let r = rows();
        let marked = |fail: usize| Outcome {
            pass: 3,
            fail,
            stamp: "checks-y.jsonl".into(),
            failed_checks: (0..fail).map(|_| "install.ansible_no_assert".to_string()).collect(),
            inconclusive: Some("interop".into()),
            ..Default::default()
        };
        let text = render(
            &r,
            &|id| match id {
                "k03" => Some(marked(0)),
                other => outcomes(other),
            },
            &|_| None,
            &[],
        );
        let k03 = text.lines().find(|l| l.split_whitespace().next() == Some("k03")).unwrap();
        assert!(k03.contains("inconclusive (interop)") && !k03.contains("FAIL"), "{k03}");
        assert!(text.contains("4 of 4 permutation(s) have results; 1 with failing checks; 1 inconclusive, neither passed nor failed"), "{text}");
        let text = render(
            &r,
            &|id| match id {
                "k03" => Some(marked(1)),
                other => outcomes(other),
            },
            &|_| None,
            &[],
        );
        let k03 = text.lines().find(|l| l.split_whitespace().next() == Some("k03")).unwrap();
        assert!(k03.contains("1 FAIL") && k03.ends_with("install.ansible_no_assert") && !k03.contains("inconclusive"), "{k03}");
        assert!(text.contains("2 with failing checks") && !text.contains("inconclusive, neither"), "{text}");
        // read from a checks file as verify writes it
        let d = crate::safepath::test_base().join(format!("shk-report-inc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("k16")).unwrap();
        fs::write(
            d.join("k16/checks-latest.jsonl"),
            "{\"perm\":\"k16\",\"check\":\"install.booted_from_disk\",\"pr\":\"-\",\"status\":\"info\",\"expected\":\"yes\",\"actual\":\"unknown\",\"detail\":\"x\"}\n\
             {\"perm\":\"k16\",\"check\":\"install.inconclusive\",\"pr\":\"-\",\"status\":\"info\",\"expected\":\"\",\"actual\":\"interop\",\"detail\":\"y\"}\n",
        )
        .unwrap();
        assert_eq!(read(&d, "k16").unwrap().inconclusive.as_deref(), Some("interop"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn without_exclusions_the_report_is_as_before() {
        let text = render(&rows(), &outcomes, &|_| None, &[]);
        assert!(text.contains("3 of 4 permutation(s) have results; 1 with failing checks\n"), "{text}");
        assert!(!text.contains("excluded"), "{text}");
    }
}
