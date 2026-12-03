//! Build switches of a spec: macros that are off by default and turn on a
//! variant (`STIG_HARDEN`, `with_x`), tested in a spec's conditionals.
//!
//! Two kinds:
//! - overridable: `%{!?NAME: %global NAME 0}` - `rpmbuild -D 'NAME 1'` turns it on;
//! - fixed: a plain `%define NAME 0` / `%global NAME 0` line. A definition in
//!   the spec body is made after the command line's, so it wins over `-D`
//!   and the variant can only be built by editing the spec. That is how a
//!   variant goes stale unnoticed: no build, no CI and no `-D` ever applies
//!   its patches. To test one, `set` rewrites that line in a scratch copy of
//!   the spec - never in the tree.
//!
//! A fixed definition counts as a switch only when a conditional tests it
//! (`%if 0%{?NAME}`, `%if %{NAME}`, `%elif ...`), so a plain `%global foo 0`
//! that is a value, not a switch, is left alone.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Overridable,
    /// the 0-based line index of the one plain definition
    Fixed(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switch {
    pub name: String,
    pub kind: Kind,
}

impl Switch {
    pub fn describe(&self) -> &'static str {
        match self.kind {
            Kind::Overridable => "overridable",
            Kind::Fixed(_) => "fixed in the spec (plain %define)",
        }
    }
}

fn is_macro_name(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') && !s.as_bytes()[0].is_ascii_digit()
}

/// `%{!?NAME: %global NAME 0}` -> NAME
fn overridable(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix("%{!?")?;
    let (name, body) = rest.split_once(':')?;
    let body = body.trim().strip_suffix('}')?.trim();
    let mut w = body.split_whitespace();
    let (kw, n, val) = (w.next()?, w.next()?, w.next()?);
    ((kw == "%global" || kw == "%define") && n == name && val == "0" && w.next().is_none() && is_macro_name(n)).then(|| n.to_string())
}

/// `%define NAME 0` -> NAME
fn plain(line: &str) -> Option<String> {
    let t = line.trim();
    let mut w = t.split_whitespace();
    let (kw, n, val) = (w.next()?, w.next()?, w.next()?);
    ((kw == "%global" || kw == "%define") && val == "0" && w.next().is_none() && is_macro_name(n)).then(|| n.to_string())
}

/// Does a conditional of the spec test NAME?
fn tested(spec: &str, name: &str) -> bool {
    let forms = [format!("%{{?{name}}}"), format!("%{{{name}}}"), format!("%{{?{name}:")];
    spec.lines().map(str::trim_start).filter(|l| l.starts_with("%if") || l.starts_with("%elif")).any(|l| forms.iter().any(|f| l.contains(f.as_str())))
}

/// Every switch of the spec, in the order they are defined. A name defined
/// plainly more than once is no switch one edit could turn on, and is left out.
pub fn switches(spec: &str) -> Vec<Switch> {
    let mut v: Vec<Switch> = Vec::new();
    let mut plain_lines: Vec<(String, usize)> = Vec::new();
    for (i, l) in spec.lines().enumerate() {
        if let Some(n) = overridable(l) {
            if !v.iter().any(|s| s.name == n) {
                v.push(Switch { name: n, kind: Kind::Overridable });
            }
        } else if let Some(n) = plain(l) {
            plain_lines.push((n, i));
        }
    }
    for (n, i) in &plain_lines {
        let once = plain_lines.iter().filter(|(m, _)| m == n).count() == 1;
        if once && !v.iter().any(|s| &s.name == n) && tested(spec, n) {
            v.push(Switch { name: n.clone(), kind: Kind::Fixed(*i) });
        }
    }
    v.sort_by_key(|s| match s.kind {
        Kind::Fixed(i) => i,
        Kind::Overridable => spec.lines().position(|l| overridable(l).as_deref() == Some(s.name.as_str())).unwrap_or(0),
    });
    v
}

/// The spec with a fixed switch's definition set to `value` (a scratch copy's
/// text); an overridable switch needs no edit and gets none. Refused when the
/// line is no longer the definition `switches` found.
pub fn set(spec: &str, sw: &Switch, value: &str) -> Result<String, String> {
    let Kind::Fixed(i) = sw.kind else { return Ok(spec.to_string()) };
    if !is_macro_name(&sw.name) || value.is_empty() || value.contains(char::is_whitespace) {
        return Err(format!("{}: refusing to set it to {value:?}", sw.name));
    }
    let mut out = String::with_capacity(spec.len() + 2);
    let mut done = false;
    for (n, l) in spec.split_inclusive('\n').enumerate() {
        if n == i {
            if plain(l).as_deref() != Some(sw.name.as_str()) {
                return Err(format!("line {} is not the definition of {}", i + 1, sw.name));
            }
            let kw = l.trim().split_whitespace().next().unwrap_or("%define");
            let indent: String = l.chars().take_while(|c| c.is_whitespace() && *c != '\n').collect();
            let nl = if l.ends_with('\n') { "\n" } else { "" };
            out.push_str(&format!("{indent}{kw} {} {value}{nl}", sw.name));
            done = true;
        } else {
            out.push_str(l);
        }
    }
    if !done {
        return Err(format!("{}: the spec has no line {}", sw.name, i + 1));
    }
    Ok(out)
}

/// The switches of a spec together with the files it includes: a name
/// overridable in any of them is overridable; a fixed one is defined plainly
/// once in each file that defines it (the single-source kernel spec includes
/// one preamble per kernel, each with its own definition) and tested in any.
/// With each switch, the (file index, line) of every plain definition.
pub fn switches_in(files: &[(String, String)]) -> Vec<(Switch, Vec<(usize, usize)>)> {
    let all: String = files.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join("\n");
    let mut out: Vec<(Switch, Vec<(usize, usize)>)> = Vec::new();
    for (_, t) in files {
        for l in t.lines() {
            if let Some(n) = overridable(l) {
                if !out.iter().any(|(s, _)| s.name == n) {
                    out.push((Switch { name: n, kind: Kind::Overridable }, Vec::new()));
                }
            }
        }
    }
    let mut plain_at: Vec<(String, usize, usize)> = Vec::new();
    for (f, (_, t)) in files.iter().enumerate() {
        for (i, l) in t.lines().enumerate() {
            if overridable(l).is_none() {
                if let Some(n) = plain(l) {
                    plain_at.push((n, f, i));
                }
            }
        }
    }
    let mut names: Vec<String> = plain_at.iter().map(|(n, _, _)| n.clone()).collect();
    names.dedup();
    let mut seen = std::collections::BTreeSet::new();
    for n in names {
        if !seen.insert(n.clone()) || out.iter().any(|(s, _)| s.name == n) || !tested(&all, &n) {
            continue;
        }
        let at: Vec<(usize, usize)> = plain_at.iter().filter(|(m, _, _)| *m == n).map(|(_, f, i)| (*f, *i)).collect();
        let once_per_file = at.iter().all(|(f, _)| at.iter().filter(|(g, _)| g == f).count() == 1);
        if once_per_file {
            let first = at[0].1;
            out.push((Switch { name: n, kind: Kind::Fixed(first) }, at));
        }
    }
    out
}

/// Every plain definition of the fixed switch `name` set to `value`, in the
/// files they are in (scratch copies). Refused when the name is not a fixed
/// switch of the set.
pub fn set_in(files: &mut [(String, String)], name: &str, value: &str) -> Result<(), String> {
    let found = switches_in(files);
    let Some((_, at)) = found.iter().find(|(s, _)| s.name == name && matches!(s.kind, Kind::Fixed(_))) else {
        return Err(format!("{name} is not a fixed switch of {}", files.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")));
    };
    for (f, i) in at.clone() {
        let sw = Switch { name: name.to_string(), kind: Kind::Fixed(i) };
        files[f].1 = set(&files[f].1, &sw, value)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: &str = "%define STIG_HARDEN 0\n%{!?with_x: %global with_x 0}\n%{!?on: %global on 1}\n%global plainvalue 0\n%global twice 0\n%global twice 0\nName: s\n%if 0%{?STIG_HARDEN}\nPatch5: a.patch\n%endif\n%if %{twice}\n%endif\n%if 0%{?with_x}\n%endif\n";

    #[test]
    fn a_switch_defined_in_included_preambles_is_found_and_set_in_each() {
        let spec = ("linux.spec".to_string(), "%if 0%{?photon_subrelease} <= 90\n%include %{SOURCE990}\n%else\n%include %{SOURCE991}\n%endif\n%if 0%{?canister_build}\nPatch11000: 1000.patch\n%endif\n".to_string());
        let a = ("linux-6.1.inc".to_string(), "%global canister_build 0\n".to_string());
        let b = ("linux-6.12.inc".to_string(), "%global canister_build 0\n%global canister_build 0\n".to_string());
        let c = ("linux-6.12.inc".to_string(), "%if 0%{?acvp_build}\n%global canister_build 1\n%else\n%global canister_build 0\n%endif\n".to_string());
        let found = switches_in(&[spec.clone(), a.clone(), c.clone()]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0.name, "canister_build");
        assert_eq!(found[0].1, vec![(1, 0), (2, 3)]);
        let mut files = vec![spec.clone(), a.clone(), c.clone()];
        set_in(&mut files, "canister_build", "1").unwrap();
        assert_eq!(files[1].1, "%global canister_build 1\n");
        assert!(files[2].1.contains("%else\n%global canister_build 1\n"));
        assert_eq!(files[0].1, spec.1, "the spec itself defines nothing");
        // twice in one file (b): not a switch one edit turns on
        assert!(switches_in(&[spec.clone(), b]).is_empty());
        // untested anywhere: a value, not a switch
        assert!(switches_in(&[("x.spec".into(), "%global foo 0\n".into())]).is_empty());
        assert!(set_in(&mut files, "nope", "1").is_err());
    }

    #[test]
    fn both_kinds_are_found_and_values_are_not_switches() {
        let s = switches(SPEC);
        assert_eq!(s, vec![Switch { name: "STIG_HARDEN".into(), kind: Kind::Fixed(0) }, Switch { name: "with_x".into(), kind: Kind::Overridable }]);
        // `plainvalue` is never tested, `twice` is defined twice, `on` is on by default
    }

    #[test]
    fn a_fixed_switch_is_set_in_the_copy_and_nowhere_else() {
        let s = switches(SPEC);
        let on = set(SPEC, &s[0], "1").unwrap();
        assert!(on.starts_with("%define STIG_HARDEN 1\n"));
        assert_eq!(on.lines().count(), SPEC.lines().count());
        assert_eq!(on.replacen("%define STIG_HARDEN 1", "%define STIG_HARDEN 0", 1), SPEC);
        // an overridable one is left to -D
        assert_eq!(set(SPEC, &s[1], "1").unwrap(), SPEC);
        // the line moved: refused, not guessed
        let moved = format!("# x\n{SPEC}");
        assert!(set(&moved, &s[0], "1").is_err());
        assert!(set(SPEC, &s[0], "1 2").is_err());
    }

    #[test]
    fn elif_and_value_forms_count_as_tests() {
        assert_eq!(switches("%global a 0\n%if 1\n%elif %{a}\n%endif\n").len(), 1);
        assert_eq!(switches("%global a 0\n%if 0%{?a:1}\n%endif\n").len(), 1);
        assert!(switches("%global a 0\nRequires: %{a}\n").is_empty());
        assert!(switches("%global 9a 0\n%if %{9a}\n%endif\n").is_empty());
    }
}
