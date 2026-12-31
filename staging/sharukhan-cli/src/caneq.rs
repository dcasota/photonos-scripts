//! `sharukhan canister-equivalent [--check]`: regenerate the embedded
//! canister-equivalent patch against the current tree (it replaced the
//! Python tools/regen-canister-equivalent.py, with identical output).
//!
//! The embedded patch layers on top of the installer variant patch, so its
//! context lines carry whatever kernel Release the variant patch produces.
//! Every time the kernel moves the patch stops applying, and hand-editing a
//! diff is how you get context that applies but means something else - so it
//! is regenerated from the real tree, never edited.
//!
//! What the patch expresses: `fips_canister_version` and
//! `fips_certified_kernel_version` become overridable (canister_equivalent=1
//! plus fips_canister_override=<NEVR>, canister_stamp_real=1 plus
//! fips_certified_override=<NEVR>), each as a 0/1 flag plus a value macro in
//! an %if, because Photon's SpecParser only sees definitions that start a line
//! and eval()s %if text; a Release bump and one changelog entry per flavour.
//!
//! Everything it writes is read from the tree: the kernel directory, the
//! subrelease, Version and Release, the published canister and certified
//! versions the overrides default to, the author. Each block it rewrites must
//! occur exactly once; a spec of another shape stops it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn cmp(op: &str, a: u32, b: u32) -> bool {
    match op {
        "==" => a == b,
        "!=" => a != b,
        ">=" => a >= b,
        "<=" => a <= b,
        ">" => a > b,
        "<" => a < b,
        _ => false,
    }
}

/// `%if 0%{?photon_subrelease} >= 92` and its spellings: (op, number).
fn subrel_if(line: &str) -> Option<(String, u32)> {
    let rest = line.trim().strip_prefix("%if")?.trim();
    let rest = rest.strip_prefix('0').unwrap_or(rest);
    let rest = rest.strip_prefix("%{?photon_subrelease}").or_else(|| rest.strip_prefix("%{photon_subrelease}"))?.trim();
    let op = ["==", "!=", ">=", "<=", ">", "<"].into_iter().find(|o| rest.starts_with(o))?;
    let n = rest[op.len()..].trim().parse().ok()?;
    Some((op.to_string(), n))
}

/// Line indices that subrelease `sub` keeps: plain photon_subrelease
/// conditionals are decided, every other conditional line is kept (the rule
/// check_spec applies).
fn kept(lines: &[&str], sub: u32) -> Vec<usize> {
    // Some(taken) for a decided %if, None for any other
    let mut stack: Vec<Option<bool>> = Vec::new();
    let open = |s: &[Option<bool>]| s.iter().all(|f| f.unwrap_or(true));
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let s = line.trim();
        if let Some((op, n)) = subrel_if(s) {
            stack.push(Some(cmp(&op, sub, n)));
            continue;
        }
        if s.starts_with("%if") {
            if open(&stack) {
                out.push(i);
            }
            stack.push(None);
            continue;
        }
        if s.starts_with("%else") && !stack.is_empty() {
            match stack.last_mut() {
                Some(Some(t)) => *t = !*t,
                _ => {
                    if open(&stack) {
                        out.push(i);
                    }
                }
            }
            continue;
        }
        if s.starts_with("%endif") && !stack.is_empty() {
            if stack.pop().flatten().is_none() && open(&stack) {
                out.push(i);
            }
            continue;
        }
        if open(&stack) {
            out.push(i);
        }
    }
    out
}

pub fn resolved_lines(text: &str, sub: u32) -> Vec<String> {
    let lines: Vec<&str> = text.split('\n').collect();
    kept(&lines, sub).into_iter().map(|i| lines[i].to_string()).collect()
}

pub fn version_of(text: &str, sub: u32) -> Result<String, String> {
    resolved_lines(text, sub)
        .iter()
        .find_map(|l| l.strip_prefix("Version:").map(|v| v.trim().to_string()))
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "no Version:".into())
}

/// The numeric Release subrelease `sub` builds, without conditionals or dist.
pub fn release_of(text: &str, sub: u32) -> Result<u32, String> {
    resolved_lines(text, sub)
        .iter()
        .find_map(|l| l.strip_prefix("Release:"))
        .and_then(|r| r.trim().chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok())
        .ok_or_else(|| format!("no numeric Release: for subrelease {sub}"))
}

/// Bump the one Release: line subrelease `sub` builds, found by position, so
/// another subrelease's Release: is never touched even at the same number.
pub fn set_release(text: &str, sub: u32, old: u32, new: u32) -> Result<String, String> {
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let refs: Vec<&str> = text.split('\n').collect();
    let i = kept(&refs, sub)
        .into_iter()
        .find(|&i| refs[i].starts_with("Release:"))
        .ok_or_else(|| format!("no Release: for subrelease {sub}"))?;
    let rest = &refs[i]["Release:".len()..];
    let ws: String = rest.chars().take_while(|c| c.is_whitespace()).collect();
    let num: String = rest[ws.len()..].chars().take_while(char::is_ascii_digit).collect();
    if num.parse::<u32>().ok() != Some(old) {
        return Err(format!("Release for subrelease {sub} is {num}, expected {old}"));
    }
    lines[i] = format!("Release:{ws}{new}{}", &rest[ws.len() + num.len()..]);
    Ok(lines.join("\n"))
}

/// Exactly one line `%define <name> <value>` starting a line: (line index, value).
fn one_define(text: &str, name: &str) -> Result<(usize, String), String> {
    let hits: Vec<(usize, String)> = text
        .split('\n')
        .enumerate()
        .filter_map(|(i, l)| {
            let v = l.strip_prefix("%define ")?.trim_start().strip_prefix(name)?;
            v.starts_with(char::is_whitespace).then(|| (i, v.trim().to_string()))
        })
        .collect();
    match hits.len() {
        1 => Ok(hits.into_iter().next().unwrap_or_default()),
        n => Err(format!("{n} '%define {name}' lines where exactly one was expected: the spec changed shape upstream and this must be updated, not worked around")),
    }
}

const CANISTER_BLOCK: &str = "# Which canister this build links.
#
# Default: the published, certified one. A build that has just created an
# equivalent canister from the kernel under test overrides it with
# canister_equivalent=1 plus fips_canister_override=<NEVR>.
#
# Two macros rather than one, and an %%if rather than a bang-question guard,
# because Photon's own SpecParser is stricter than rpm:
#   - _isDefinition() matches only a line STARTING with %%define/%%global, so
#     a guard of the bang-question form never reaches self.defs and
#     ExtraBuildRequiresSansSnapshot keeps the macro literal;
#   - _isConditionTrue() eval()s the expanded text after lstrip(\"0\"), which is
#     fine for a 0/1 flag and a NameError for a version string.
# So the flag is what %%if tests, and the version rides in a second macro.
%if 0%{?canister_equivalent}
%define fips_canister_version %{fips_canister_override}
%else
%define fips_canister_version @PUBLISHED@
%endif";

const CERT_OLD: [&str; 2] = ["# This is the last certified canister version", "# Remove below line when building a new canister"];

const CERT_BLOCK: &str = "# This is the last certified canister version, stamped into fips_integrity.c.
# A build that creates a NEW canister must stamp the kernel it was really built
# from rather than inherit a certification it does not carry, so
# canister_stamp_real=1 plus fips_certified_override=<NEVR> replaces it. Same
# two-macro shape as fips_canister_version below, for the same parser reasons.
%if 0%{?canister_stamp_real}
%define fips_certified_kernel_version %{fips_certified_override}
%else
%define fips_certified_kernel_version @CERTIFIED@
%endif";

/// `fips_canister_version` overridable, defaulting to the version the spec pins.
pub fn overridable_canister(text: &str) -> Result<String, String> {
    let (i, published) = one_define(text, "fips_canister_version")?;
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    lines[i] = CANISTER_BLOCK.replace("@PUBLISHED@", &published);
    Ok(lines.join("\n"))
}

/// `fips_certified_kernel_version` overridable, with the two comment lines
/// upstream writes above it replaced.
pub fn overridable_certified(text: &str) -> Result<String, String> {
    let (i, certified) = one_define(text, "fips_certified_kernel_version")?;
    let lines: Vec<&str> = text.split('\n').collect();
    if i < 2 || lines[i - 2] != CERT_OLD[0] || lines[i - 1] != CERT_OLD[1] {
        return Err("the fips_certified_kernel_version block is not where it is expected (its two comment lines are missing)".into());
    }
    let mut out: Vec<String> = lines[..i - 2].iter().map(|l| l.to_string()).collect();
    out.push(CERT_BLOCK.replace("@CERTIFIED@", &certified));
    out.extend(lines[i + 1..].iter().map(|l| l.to_string()));
    Ok(out.join("\n"))
}

pub fn linux_entry(date: &str, author: &str, vr: &str) -> String {
    format!(
        "* {date} {author} {vr}
- Let a build link a canister other than the published one, so a kernel with no
  official canister at its own level can be covered by an equivalent one built
  locally. canister_equivalent=1 plus fips_canister_override=<NEVR> selects it;
  with neither set the published pin is used and nothing changes.
- Same for fips_certified_kernel_version via canister_stamp_real=1 plus
  fips_certified_override=<NEVR>, so a newly created canister stamps the kernel
  it was really built from instead of inheriting a certification it does not
  carry.
- Both wrap a plain definition in a conditional on a 0/1 flag, rather than
  using the bang-question guard form. rpm expands that guard correctly, but
  Photon's SpecParser._isDefinition() matches only a line STARTING with a
  definition directive, so the guard never reaches self.defs and
  ExtraBuildRequiresSansSnapshot keeps the macro unexpanded - the build then
  asks tdnf for a package whose name still contains the macro reference. The
  version cannot be tested by the conditional either: _isConditionTrue() runs
  eval() on the expanded text after lstrip(\"0\"), which is a NameError for a
  version string. Hence a 0/1 flag plus a separate value macro.
- With canister_equivalent=1, undo the struct-mismatch annotations that describe
  the published canister only; the equivalent one is built from this tree.
"
    )
}

pub fn esx_entry(date: &str, author: &str, vr: &str) -> String {
    format!(
        "* {date} {author} {vr}
- Accept the same canister_equivalent / fips_canister_override pair as
  linux.spec, so this flavour - the one the ISO actually boots - can link a
  locally built canister too. It never builds one; it only links.
- With canister_equivalent=1, undo the struct-mismatch annotations that describe
  the published canister only; the equivalent one is built from this tree.
"
    )
}

/// One `CANISTER_MISMATCH` annotation a patch adds that holds only for the
/// published canister: (file in the kernel tree, annotated line, original line).
#[derive(Debug, Clone, PartialEq)]
pub struct StaleMismatch {
    pub file: String,
    pub annotated: String,
    pub original: String,
}

/// The annotations of `patch` that an equivalent canister contradicts.
///
/// A `CANISTER_MISMATCH(kernel, canister)` annotation tells the struct-matching
/// plugin that a field differs between the kernel and the canister it links.
/// Inside an `#ifdef FIPS_CANISTER` alternative the difference is made by the
/// source itself (the canister is compiled with FIPS_CANISTER), so it holds for
/// any canister built from this tree. Outside one it records how the published
/// canister, built from older sources, differs - and an equivalent canister,
/// built from this tree, does not differ: vmware's 0008 marks aead_request's
/// internal_iv as u8 in the canister, which 0007 of the same tree makes u64.
/// Each such added line is returned with the line it replaced.
pub fn stale_mismatches(patch: &str) -> Result<Vec<StaleMismatch>, String> {
    let mut out = Vec::new();
    let mut file: Option<String> = None;
    let mut in_hunk = false;
    let mut stack: Vec<bool> = Vec::new();
    let mut last_minus: Option<String> = None;
    for l in patch.lines() {
        if let Some(f) = l.strip_prefix("+++ ") {
            file = (f != "/dev/null").then(|| f.trim_start_matches("b/").to_string());
            in_hunk = false;
            continue;
        }
        if l.starts_with("--- ") || l.starts_with("diff ") {
            in_hunk = false;
            continue;
        }
        if l.starts_with("@@ ") {
            in_hunk = true;
            stack.clear();
            last_minus = None;
            continue;
        }
        if !in_hunk {
            continue;
        }
        let (tag, body) = match l.chars().next() {
            Some(c @ (' ' | '+' | '-')) => (c, &l[1..]),
            _ => continue,
        };
        if tag == '-' {
            last_minus = Some(body.to_string());
            continue;
        }
        // the post-image: track #if nesting, true where FIPS_CANISTER decides
        let d = body.trim_start();
        if let Some(rest) = d.strip_prefix('#') {
            let rest = rest.trim_start();
            if rest.starts_with("if") {
                stack.push(rest.contains("FIPS_CANISTER"));
            } else if rest.starts_with("endif") {
                stack.pop();
            }
        }
        if tag == '+' && body.contains("CANISTER_MISMATCH(") && !d.starts_with('#') && !stack.iter().any(|x| *x) {
            let file = file.clone().ok_or_else(|| format!("an annotation outside a file diff: {body}"))?;
            let original = last_minus.take().ok_or_else(|| format!("{file}: the annotated line `{}` replaces no line", body.trim()))?;
            out.push(StaleMismatch { file, annotated: body.to_string(), original });
        } else if tag == ' ' {
            last_minus = None;
        }
    }
    Ok(out)
}

/// A command substitution that yields `s` exactly, written without a tab or a
/// bare `%` (check_spec refuses a tab in a spec, rpm expands `%`): printf %b
/// with backslashes doubled and tabs as \t, in single quotes.
fn spec_quote(s: &str) -> String {
    let esc = s.replace('\\', "\\\\").replace('\t', "\\t").replace('\'', "'\\''").replace('%', "%%");
    format!("\"$(printf '%%b' '{esc}')\"")
}

/// The %prep lines that undo `m` in an equivalent build, each checked to
/// match exactly one line before it is replaced.
pub fn mismatch_prep(m: &[StaleMismatch], patch_name: &str) -> String {
    let mut s = String::from("%if 0%{?canister_equivalent}\n");
    s.push_str(&format!("# The canister linked here is built from this tree, so the {patch_name}\n"));
    s.push_str("# annotations that describe the published canister do not hold for it.\n");
    for x in m {
        s.push_str(&format!(
            "A={} B={} F={}\ntest \"$(grep -cxF -- \"$A\" \"$F\")\" = 1\nA=\"$A\" B=\"$B\" awk '$0 == ENVIRON[\"A\"] {{ $0 = ENVIRON[\"B\"] }} {{ print }}' \"$F\" > \"$F.equivalent\"\nmv \"$F.equivalent\" \"$F\"\n",
            spec_quote(&x.annotated),
            spec_quote(&x.original),
            spec_quote(&x.file)
        ));
    }
    s.push_str("%endif\n");
    s
}

/// The spec with the undo of every stale annotation inserted after the
/// %autopatch that applies the annotating patch. `tags` holds the Patch tags
/// (the preamble), `read` gives a patch file by name. Unchanged when no
/// listed patch adds a stale annotation.
pub fn equivalent_mismatches(spec: &str, tags: &str, read: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = spec.to_string();
    for l in tags.lines() {
        let Some((tag, val)) = l.split_once(':') else { continue };
        let Some(num) = tag.trim().strip_prefix("Patch") else { continue };
        let Ok(n) = num.parse::<u32>() else { continue };
        let name = val.trim();
        let Some(text) = read(name) else { continue };
        if !text.contains("CANISTER_MISMATCH(") {
            continue;
        }
        let stale = stale_mismatches(&text)?;
        if stale.is_empty() {
            continue;
        }
        let range = |l: &str| -> Option<(u32, u32)> {
            let w: Vec<&str> = l.split_whitespace().collect();
            if w.first() != Some(&"%autopatch") {
                return None;
            }
            let get = |f: &str| w.iter().find_map(|x| x.strip_prefix(f)).and_then(|v| v.parse::<u32>().ok());
            Some((get("-m")?, get("-M")?))
        };
        let hits: Vec<usize> = out.lines().enumerate().filter(|(_, l)| range(l).is_some_and(|(a, b)| a <= n && n <= b)).map(|(i, _)| i).collect();
        let [at] = hits.as_slice() else {
            return Err(format!("Patch{n} ({name}) adds an annotation an equivalent canister contradicts, and {} %autopatch line(s) apply it; expected one", hits.len()));
        };
        let block = mismatch_prep(&stale, name);
        let mut lines: Vec<String> = out.lines().map(str::to_string).collect();
        lines.insert(at + 1, block.trim_end().to_string());
        out = lines.join("\n") + "\n";
    }
    Ok(out)
}

pub fn insert_changelog(text: &str, entry: &str) -> Result<String, String> {
    if !text.contains("%changelog\n") {
        return Err("no %changelog".into());
    }
    Ok(text.replacen("%changelog\n", &format!("%changelog\n{entry}"), 1))
}

// --- the 6.1 kernel (subrelease 90) ------------------------------------------

/// The 6.1 canister patches vmware's 6.1 kernel no longer applies (context
/// drift of upstream stable; vmware keeps canister_build disabled for 6.1, so
/// nothing rebuilt them): (file name, sha256 of the version refreshed,
/// refreshed text). A tree whose file is neither stops the regeneration:
/// refresh it again. The refreshes apply to the kernel REFRESHED_61_KERNEL
/// names, proven by `rpmbuild -bp` with canister_build on.
///
/// Phase A keeps fips on, so the kernel side's 0001-canister-Change-spinlock_t-
/// lock-to-void-reserved (Patch511) has already turned aead_geniv_ctx's
/// `spinlock_t lock` into `void *reserved` when 0008 applies. 0008's geniv.h
/// hunk keeps its own shape on top of that: `void *lock` under FIPS_CANISTER
/// (the field 0008's geniv.c sets with fcw_spin_lock_init(), as in the
/// published canister), `void *reserved` for the rest of the kernel, the same
/// pointer at offset 0 either way.
///
/// The 6.1 wrapper declares `int fcw_warn_on(int cond)` (6.12's takes a
/// bool), so 0005 hands pkcs1pad_verify's `req->dst` over as `!!req->dst`:
/// a pointer is -Werror=int-conversion with CONFIG_WERROR=y.
pub const REFRESHED_61: &[(&str, &str, &str)] = &[
    (
        "0002-FIPS-canister-creation.patch",
        "e925e18bb606bd7f2ee15bde3a7f403b89eb1e54adc81b4cb99373810f7775e5",
        include_str!("embedded/canister61/0002-FIPS-canister-creation.patch"),
    ),
    (
        "0005-Move-__bug_table-section-to-fips_canister_wrapper.patch",
        "b20e7c55ef40b6db04355be3c49efaf3286e4d75b6960b0a1c79a887d64e14cf",
        include_str!("embedded/canister61/0005-Move-__bug_table-section-to-fips_canister_wrapper.patch"),
    ),
    (
        "0008-Move-kernel-structures-usage.patch",
        "a740e378a582bd927dd2f6b4ba39571526e03f6e551ffb39417c1c43c647a91d",
        include_str!("embedded/canister61/0008-Move-kernel-structures-usage.patch"),
    ),
];

/// The 6.1 kernel version whose sources the REFRESHED_61 patches were
/// refreshed against and proven to apply to with `rpmbuild -bp`
/// (canister_build=1, canister_stamp_real=1). Upstream stable changes the
/// canister's sources without vmware's patches changing (6.1.193's
/// f04c94bb5f, "crypto: ecc - Handle exceptional points in Shamir
/// multiplication", rewrote test_akcipher_one's error check that 0008
/// converts), so a sha256 match on the patches alone does not say they still
/// apply: another 6.1 version stops the regeneration before a build fails
/// hours in, in phase A.
pub const REFRESHED_61_KERNEL: &str = "6.1.196";

/// Refuses a 6.1 kernel the refreshed canister patches were not proven on.
pub fn refreshed_61_for(version: &str) -> Result<(), String> {
    if version == REFRESHED_61_KERNEL {
        return Ok(());
    }
    Err(format!(
        "subrelease 90: the tree builds linux {version}, but the refreshed 6.1 canister patches (src/embedded/canister61/) \
         were proven against {REFRESHED_61_KERNEL}: refresh them against {version}'s sources (rpmbuild -bp with \
         canister_build=1 canister_stamp_real=1 photon_subrelease=90), then set REFRESHED_61_KERNEL"
    ))
}

const FORCED_OFF_61: &str = "# Disable canister_build always\n%if 0%{?canister_build}\n%global canister_build 0\n%endif\n";
const FORCED_OFF_61_EQUIVALENT: &str = "# Disable canister_build always, except where a canister is built to be the\n\
# equivalent of this kernel: phase A of a canister-equivalent build passes\n\
# canister_stamp_real=1 with canister_build=1.\n\
%if 0%{?canister_build}\n\
%if 0%{?canister_stamp_real}\n\
%else\n\
%global canister_build 0\n\
%endif\n\
%endif\n";

/// Phase A of the 6.1 equivalent canister: canister_build kept on under
/// canister_stamp_real (vmware disables it always), and the Patch tags of the
/// canister_build block that name a file a Patch tag outside it already
/// applies dropped (0001-FIPS-canister-binary-usage and the kallsyms patch
/// were listed twice, so the second application failed).
pub fn canister_build_61(pre: &str) -> Result<String, String> {
    if pre.matches(FORCED_OFF_61).count() != 1 {
        return Err("the 6.1 preamble has no single \"Disable canister_build always\" block".into());
    }
    let t = pre.replacen(FORCED_OFF_61, FORCED_OFF_61_EQUIVALENT, 1);
    let lines: Vec<&str> = t.split('\n').collect();
    let tag = |l: &str| -> Option<(String, String)> {
        let (k, v) = l.split_once(':')?;
        let n = k.trim().strip_prefix("Patch")?;
        (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| (n.to_string(), v.trim().to_string()))
    };
    // which lines sit inside `%if 0%{?canister_build}`
    let mut depth: Vec<bool> = Vec::new();
    let mut inside = vec![false; lines.len()];
    for (i, l) in lines.iter().enumerate() {
        let s = l.trim_start();
        if s.starts_with("%if") {
            depth.push(s.contains("%{?canister_build}"));
        } else if s.starts_with("%endif") {
            depth.pop();
        }
        inside[i] = depth.iter().any(|b| *b);
    }
    let outside: Vec<String> = lines.iter().enumerate().filter(|(i, _)| !inside[*i]).filter_map(|(_, l)| tag(l)).map(|(_, f)| f).collect();
    let mut dropped = Vec::new();
    let kept: Vec<&str> = lines
        .iter()
        .enumerate()
        .filter(|(i, l)| match tag(l) {
            Some((n, f)) if inside[*i] && outside.contains(&f) => {
                dropped.push(format!("Patch{n} ({f})"));
                false
            }
            _ => true,
        })
        .map(|(_, l)| *l)
        .collect();
    if dropped.is_empty() {
        return Err("no Patch tag of the 6.1 canister_build block duplicates one outside it: the layout changed".into());
    }
    Ok(kept.join("\n"))
}

/// Phase B of the 6.1 equivalent canister: with canister_equivalent=1 and
/// fips_canister_override=<NEVR> the kernel links the canister phase A built,
/// installed by its linux-fips-canister RPM (`<lkcm>-<NEVR>`, phase A's own
/// tarball name), instead of the published one. Source16 keeps naming the
/// published tarball: the sources step checks every Source against
/// config.yaml, and %prep does not unpack it in this mode.
pub fn overridable_canister_61(pre: &str, lkcm: &str) -> Result<String, String> {
    let (i, published) = one_define(pre, "fips_canister_version")?;
    if !published.starts_with(&format!("{lkcm}-")) {
        return Err(format!("the published 6.1 canister {published} does not start with its lkcm version {lkcm}"));
    }
    let lines: Vec<&str> = pre.split('\n').collect();
    let src = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.trim_start().starts_with("Source16:") && l.contains("fips-canister-%{fips_canister_version}.tar.bz2"))
        .map(|(j, _)| j)
        .collect::<Vec<_>>();
    let [s] = src.as_slice() else {
        return Err(format!("{} Source16 line(s) name fips-canister-%{{fips_canister_version}}.tar.bz2; expected one", src.len()));
    };
    let mut out: Vec<String> = Vec::new();
    for (j, l) in lines.iter().enumerate() {
        if j == i {
            out.push(format!("%define fips_canister_source_version {published}"));
            out.push("%if 0%{?canister_equivalent}".into());
            out.push(format!("%define fips_canister_version {lkcm}-%{{fips_canister_override}}"));
            out.push("%define ExtraBuildRequiresSansSnapshot linux-fips-canister = %{fips_canister_override}".into());
            out.push("BuildRequires:       linux-fips-canister = %{fips_canister_override}".into());
            out.push("%else".into());
            out.push(format!("%define fips_canister_version {published}"));
            out.push("%endif".into());
        } else if j == *s {
            out.push(l.replace("fips-canister-%{fips_canister_version}.tar.bz2", "fips-canister-%{fips_canister_source_version}.tar.bz2"));
        } else {
            out.push(l.to_string());
        }
    }
    Ok(out.join("\n"))
}

/// The spec's `%setup ... -b 16` (the published 6.1 canister tarball) made
/// conditional: with canister_equivalent=1 the canister phase A built is
/// unpacked from its RPM beside the kernel tree, where Source16's would be.
pub fn canister_setup_61(spec: &str) -> Result<String, String> {
    let lines: Vec<&str> = spec.split('\n').collect();
    let hits: Vec<usize> = lines.iter().enumerate().filter(|(_, l)| l.trim() == "%setup -q -T -D -b 16 -n linux-%{version}").map(|(i, _)| i).collect();
    let [i] = hits.as_slice() else {
        return Err(format!("{} `%setup -q -T -D -b 16` line(s) unpack the 6.1 canister; expected one", hits.len()));
    };
    // the comment check_spec wants right above every %setup moves with it
    const NOTE: &str = "# Using autosetup is not feasible";
    let start = if *i > 0 && lines[*i - 1].trim() == NOTE { *i - 1 } else { *i };
    let mut out: Vec<String> = lines[..start].iter().map(|l| l.to_string()).collect();
    out.push("%if 0%{?canister_equivalent}".into());
    out.push("# the canister phase A of this canister-equivalent build made, from its RPM".into());
    out.push("tar -C .. -xf %{_libdir}/fips-canister/fips-canister-%{fips_canister_version}.tar.bz2".into());
    out.push("%else".into());
    out.push(NOTE.into());
    out.push(lines[*i].to_string());
    out.push("%endif".into());
    out.extend(lines[i + 1..].iter().map(|l| l.to_string()));
    Ok(out.join("\n"))
}

pub fn linux61_entry(date: &str, author: &str, vr: &str) -> String {
    format!(
        "* {date} {author} {vr}
- Let a build create and link a canister equivalent to this kernel, as for
  6.12: phase A (canister_build=1 with canister_stamp_real=1) keeps
  canister_build on, drops the Patch tags listed twice and takes the refreshed
  0002, 0005 and 0008; phase B (canister_equivalent=1 plus
  fips_canister_override=<NEVR>) links the canister phase A built. With
  neither set the published canister is used and nothing changes.
"
    )
}

pub fn esx61_entry(date: &str, author: &str, vr: &str) -> String {
    format!(
        "* {date} {author} {vr}
- Accept canister_equivalent / fips_canister_override as linux does, so this
  flavour links the equivalent 6.1 canister too.
"
    )
}

/// The refreshed 6.1 canister patches written over the tree's copies, which
/// must be exactly the versions they were refreshed from (or already them).
fn refresh_61_patches(kroot: &Path) -> Result<usize, String> {
    let mut n = 0;
    for (name, orig, text) in REFRESHED_61 {
        let hits: Vec<PathBuf> = crate::build::find_files_rec(kroot, "", name).into_iter().filter(|p| p.file_name().is_some_and(|f| f == *name)).collect();
        let [p] = hits.as_slice() else {
            return Err(format!("{name}: {} copies under {}; expected one", hits.len(), kroot.display()));
        };
        let have = fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
        let sum = crate::sha256::bytes(&have);
        if sum == crate::sha256::bytes(text.as_bytes()) {
            continue;
        }
        if sum != *orig {
            return Err(format!("{}: not the version the embedded refresh was made from (sha256 {sum}): refresh it again", p.display()));
        }
        fs::write(p, text).map_err(|e| format!("{}: {e}", p.display()))?;
        n += 1;
    }
    Ok(n)
}

/// (spec, preamble, changelog) of one flavour, relative to the tree: the
/// single-source spec keeps Release, the pins and the changelog of each kernel
/// in included files it picks by subrelease; otherwise all three are the spec.
pub fn kernel_files(tree: &Path, kdir: &str, flavour: &str, sub: u32) -> Result<(String, String, String), String> {
    let spec = format!("{kdir}/{flavour}.spec");
    let text = fs::read_to_string(tree.join(&spec)).map_err(|e| format!("{spec}: {e}"))?;
    let mut sources = std::collections::BTreeMap::new();
    let (mut pre, mut clog) = (spec.clone(), spec.clone());
    for l in resolved_lines(&text, sub) {
        if let Some(rest) = l.strip_prefix("Source") {
            let (n, v) = rest.split_once(':').unwrap_or(("", ""));
            if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
                sources.insert(n.to_string(), v.trim().to_string());
            }
            continue;
        }
        let Some(n) = l.trim().strip_prefix("%include %{SOURCE").and_then(|r| r.strip_suffix('}')) else { continue };
        let Some(name) = sources.get(n) else { continue };
        let mid = name.strip_prefix(&format!("{flavour}-")).unwrap_or("");
        let numeric = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit() || c == '.');
        if name == &format!("{flavour}-changelog.inc") || mid.strip_suffix("-changelog.inc").is_some_and(numeric) {
            clog = format!("{kdir}/{name}");
        } else if mid.strip_suffix(".inc").is_some_and(numeric) {
            pre = format!("{kdir}/{name}");
        }
    }
    Ok((spec, pre, clog))
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let o = Command::new("git").arg("-C").arg(dir).args(args).output().map_err(|e| format!("git: {e}"))?;
    if !o.status.success() {
        return Err(format!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&o.stdout).to_string())
}

/// A `%changelog` entry header, `* Tue Oct 27 2026 <author> <version-release>`:
/// (the date, the rest). None for any other line.
pub(crate) fn changelog_header(line: &str) -> Option<(&str, &str)> {
    let body = line.strip_prefix("* ")?;
    // weekday, month, day, year: letters, letters, digits, digits
    let shape: [(usize, fn(char) -> bool); 4] =
        [(3, |c| c.is_ascii_alphabetic()), (3, |c| c.is_ascii_alphabetic()), (2, |c| c.is_ascii_digit()), (4, |c| c.is_ascii_digit())];
    let mut end = 0;
    for (len, ok) in shape {
        let field = body.get(end..end + len)?;
        if !field.chars().all(ok) || body.as_bytes().get(end + len) != Some(&b' ') {
            return None;
        }
        end += len + 1;
    }
    Some((&body[..end - 1], &body[end..]))
}

/// `Tue Oct 27 2026` as (year, month, day); None for anything else.
pub(crate) fn date_key(d: &str) -> Option<(u32, u32, u32)> {
    let w: Vec<&str> = d.split_whitespace().collect();
    let [_, mon, day, year] = w.as_slice() else { return None };
    let m = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
        .iter()
        .position(|x| x == mon)? as u32
        + 1;
    Some((year.parse().ok()?, m, day.parse().ok()?))
}

/// The newest changelog date in a file, as written there.
pub(crate) fn newest_date(text: &str) -> Option<&str> {
    text.lines()
        .filter_map(|l| changelog_header(l).map(|(d, _)| d))
        .filter(|d| date_key(d).is_some())
        .max_by_key(|d| date_key(d))
}

/// The author of a changelog header's rest, `<author> <version-release>`.
fn entry_author(rest: &str) -> &str {
    rest.rsplit_once(' ').map_or(rest, |(a, _)| a)
}

/// The change lines of the entry whose header is `header` in `text`: the
/// lines under it up to the next entry header.
fn entry_lines<'a>(text: &'a str, header: &str) -> Option<Vec<&'a str>> {
    let mut lines = text.lines().skip_while(|l| *l != header);
    lines.next()?;
    Some(lines.take_while(|l| changelog_header(l).is_none()).collect())
}

/// `new` is the change line `old` as a stacked PR amends it: unchanged, or
/// `old` extended by `; <addition>`. Anything else is a rewrite.
fn amended_line(old: &str, new: &str) -> bool {
    new == old || new.strip_prefix(old).and_then(|r| r.strip_prefix("; ")).is_some_and(|a| !a.trim().is_empty())
}

/// The embedded patch with each changelog header in its context (and in its
/// removed lines) re-dated to the header the target tree carries for the same
/// author and version-release. A sync re-dates the kernel stack's own entry on
/// every rebase, and the compiled-in patch kept the old date as context, so an
/// equivalent build stopped at the inject stage after each sync. Only the date
/// moves: a header whose author or version-release differs is left alone, so a
/// kernel that really moved still makes the patch fail to apply, as it must.
///
/// The change lines of the stack's shared entry follow the target too: a PR
/// stacked on the kernel stack amends that entry's one line and keeps its
/// Release (sync's rebase_changelog_include), so the line the compiled-in
/// patch carries as context goes stale without the kernel moving. Aligned are
/// only the context lines under a header whose author also wrote an entry this
/// patch adds to the same file, only when the target's entry has exactly as
/// many lines, and only where each target line is the compiled-in line itself
/// or that line extended by `; <addition>` (amended_line). A rewrite of the
/// line, a moved Release or another author's entry still stops the patch.
/// `read` returns a file of the target tree by its path in the patch.
pub fn align_changelog_context(patch: &str, read: &dyn Fn(&str) -> Option<String>) -> String {
    let lines: Vec<&str> = patch.split_inclusive('\n').collect();
    let mut out = String::with_capacity(patch.len());
    let mut target: Option<String> = None;
    // the authors of the entries this patch adds to the current file
    let mut own: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some(path) = line.strip_prefix("+++ b/") {
            target = read(path.trim_end());
            own.clear();
            out.push_str(line);
            continue;
        }
        // the patch's own entry: never older than the newest entry under it,
        // which a rebase re-dates (an older one fails check_spec's date order)
        if let (Some(text), Some(added)) = (target.as_deref(), line.strip_prefix('+')) {
            let content = added.trim_end_matches('\n');
            if let Some((date, rest)) = changelog_header(content) {
                own.push(entry_author(rest).to_string());
                if let Some(newest) = newest_date(text) {
                    if date_key(newest).is_some_and(|n| date_key(date).is_some_and(|d| d < n)) {
                        out.push_str(&format!("+* {newest} {rest}\n"));
                        continue;
                    }
                }
            }
            out.push_str(line);
            continue;
        }
        let (Some(text), Some(prefix @ (' ' | '-'))) = (target.as_deref(), line.chars().next()) else {
            out.push_str(line);
            continue;
        };
        let content = line[1..].trim_end_matches('\n');
        let Some((date, rest)) = changelog_header(content) else {
            out.push_str(line);
            continue;
        };
        let found: Vec<&str> = text
            .lines()
            .filter(|l| changelog_header(l).is_some_and(|(d, r)| r == rest && d != date))
            .collect();
        // the header as the target carries it, when it carries it once
        let header: Option<&str> = match found.as_slice() {
            [one] if !text.lines().any(|l| l == content) => {
                out.push(prefix);
                out.push_str(one);
                out.push('\n');
                Some(one)
            }
            _ => {
                out.push_str(line);
                text.lines().any(|l| l == content).then_some(content)
            }
        };
        if prefix != ' ' || !own.iter().any(|a| a == entry_author(rest)) {
            continue;
        }
        let Some(want) = header.and_then(|h| entry_lines(text, h)) else { continue };
        // the context lines under the header, up to the next header or the hunk's end
        let run = lines[i..]
            .iter()
            .take_while(|l| l.strip_prefix(' ').is_some_and(|c| changelog_header(c.trim_end_matches('\n')).is_none()))
            .count();
        let have: Vec<&str> = lines[i..i + run].iter().map(|l| l[1..].trim_end_matches('\n')).collect();
        if run == want.len() && have.iter().zip(&want).all(|(h, w)| amended_line(h, w)) {
            for w in &want {
                out.push(' ');
                out.push_str(w);
                out.push('\n');
            }
            i += run;
        }
    }
    out
}

/// The context lines in which `a` and `b`, two patches of the same shape,
/// differ, header dates aside: `<embedded> -> <regenerated>`.
fn context_differences(a: &str, b: &str) -> Vec<String> {
    let al: Vec<&str> = a.lines().collect();
    let bl: Vec<&str> = b.lines().collect();
    if al.len() != bl.len() {
        return vec![format!("{} lines -> {} lines", al.len(), bl.len())];
    }
    let undated = |l: &str| match changelog_header(l.get(1..).unwrap_or("")) {
        Some((_, rest)) => format!("{}* {rest}", l.get(..1).unwrap_or("")),
        None => l.to_string(),
    };
    al.iter().zip(&bl).filter(|(x, y)| x.starts_with(' ') && undated(x) != undated(y)).map(|(x, y)| format!("'{}' -> '{}'", &x[1..], y.get(1..).unwrap_or(""))).collect()
}

/// Per file of `patch`, the lines of its old side (context and removed lines,
/// hunk by hunk): what the files it was made from read where it touches them.
fn old_side(patch: &str) -> std::collections::BTreeMap<String, String> {
    let mut files = std::collections::BTreeMap::new();
    let mut cur: Option<String> = None;
    let mut lines = patch.lines().peekable();
    while let Some(l) = lines.next() {
        if l.starts_with("--- ") && lines.peek().is_some_and(|n| n.starts_with("+++ b/")) {
            cur = lines.next().and_then(|n| n.strip_prefix("+++ b/")).map(str::to_string);
            continue;
        }
        let (Some(f), Some(c)) = (cur.as_ref(), l.strip_prefix(' ').or_else(|| l.strip_prefix('-'))) else { continue };
        let text: &mut String = files.entry(f.clone()).or_default();
        text.push_str(c);
        text.push('\n');
    }
    files
}

pub struct Request<'a> {
    pub repo: &'a Path,
    pub base: &'a str,
    pub variant: &'a Path,
    pub common: &'a Path,
    pub date: &'a str,
    pub author: &'a crate::author::Author,
}

/// The regenerated patch, checked with check_spec in the builder.
pub fn regenerate(r: &Request, log: &mut dyn FnMut(&str)) -> Result<String, String> {
    if !r.variant.is_file() {
        return Err(format!("{}: not found - run `sharukhan variant-patches` first", r.variant.display()));
    }
    let checker = r.common.join("support/spec-checker/check_spec.py");
    if !checker.is_file() {
        return Err(format!("{}: the spec checker is required", checker.display()));
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // under the builder's shared root, so the checker container sees it
    let tree: PathBuf = crate::builder::shared_root().join(format!("work/caneq-{}-{n}", std::process::id()));
    let _ = git(r.repo, &["worktree", "remove", "--force", &tree.to_string_lossy()]);
    git(r.repo, &["worktree", "add", "-f", "-q", "--detach", &tree.to_string_lossy(), r.base])?;
    let result = (|| {
        git(&tree, &["apply", &r.variant.to_string_lossy()])?;
        // the variant state as a commit, so the diff below is the embedded delta alone
        git(&tree, &["add", "-A"])?;
        git(&tree, &["-c", &format!("user.name={}", r.author.name), "-c", &format!("user.email={}", r.author.email), "commit", "-q", "-m", "variant baseline"])?;
        let sub = crate::specresolve::tree_subrelease(&tree).ok_or("the tree has no photon-subrelease")?;
        let read = |p: &str| fs::read_to_string(tree.join(p)).map_err(|e| format!("{p}: {e}"));
        let mut edited = Vec::new();
        let mut kdirs: Vec<String> = Vec::new();
        for flavour in ["linux", "linux-esx"] {
            // each flavour from the directory it is built from; linux from
            // the one that builds the canister (6.12 from subrelease 93 on)
            let kdir = if flavour == "linux" {
                crate::specresolve::canister_kernel_dir(&tree, Some(sub))?
            } else {
                crate::specresolve::kernel_dir_for(&tree, Some(sub), flavour)?
            };
            if !kdirs.contains(&kdir) {
                kdirs.push(kdir.clone());
            }
            let (spec, pre, clog) = kernel_files(&tree, &kdir, flavour, sub)?;
            let ver = version_of(&read(&spec)?, sub).map_err(|e| format!("{spec}: {e}"))?;
            let mut p = read(&pre)?;
            let old = release_of(&p, sub).map_err(|e| format!("{pre}: {e}"))?;
            log(&format!("  subrelease {sub}: the variant patch leaves {flavour} at {ver}-{old}"));
            if flavour == "linux" {
                p = overridable_certified(&p).map_err(|e| format!("{pre}: {e}"))?;
            }
            p = overridable_canister(&p).map_err(|e| format!("{pre}: {e}"))?;
            p = set_release(&p, sub, old, old + 1).map_err(|e| format!("{pre}: {e}"))?;
            let vr = format!("{ver}-{}", old + 1);
            let entry = if flavour == "linux" { linux_entry(r.date, &r.author.line(), &vr) } else { esx_entry(r.date, &r.author.line(), &vr) };
            if clog == pre {
                p = insert_changelog(&p, &entry).map_err(|e| format!("{pre}: {e}"))?;
                fs::write(tree.join(&pre), &p).map_err(|e| format!("{pre}: {e}"))?;
            } else {
                fs::write(tree.join(&pre), &p).map_err(|e| format!("{pre}: {e}"))?;
                let c = insert_changelog(&read(&clog)?, &entry).map_err(|e| format!("{clog}: {e}"))?;
                fs::write(tree.join(&clog), c).map_err(|e| format!("{clog}: {e}"))?;
            }
            let kroot = tree.join(&kdir);
            let find = |name: &str| -> Option<String> {
                let mut hits = Vec::new();
                let mut stack = vec![kroot.clone()];
                while let Some(d) = stack.pop() {
                    for e in fs::read_dir(&d).ok()?.flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            stack.push(p);
                        } else if p.file_name().is_some_and(|f| f == name) {
                            hits.push(p);
                        }
                    }
                }
                let texts: Vec<String> = hits.iter().filter_map(|p| fs::read_to_string(p).ok()).collect();
                (texts.len() == hits.len() && !texts.is_empty() && texts.iter().all(|x| x == &texts[0])).then(|| texts[0].clone())
            };
            let tags = read(&pre)?;
            let s = read(&spec)?;
            let s2 = equivalent_mismatches(&s, &format!("{tags}\n{s}"), &find).map_err(|e| format!("{spec}: {e}"))?;
            if s2 != s {
                fs::write(tree.join(&spec), &s2).map_err(|e| format!("{spec}: {e}"))?;
                log(&format!("  {flavour}: an equivalent build undoes the annotations that describe the published canister only"));
            }
            log(&format!("  the embedded patch takes {flavour} to {vr}"));
            edited.push(tree.join(&spec));
        }
        // the 6.1 kernel, when the tree builds one at subrelease 90: its
        // preamble takes the published canister as Source16 (the 6.1 shape)
        let mut subs = vec![sub];
        if let Ok(kdir61) = crate::specresolve::kernel_dir(&tree, Some(90)) {
            let (_, pre61, _) = kernel_files(&tree, &kdir61, "linux", 90)?;
            let pre_text = read(&pre61)?;
            if pre_text.lines().any(|l| l.trim_start().starts_with("Source16:") && l.contains("fips-canister-")) {
                let lkcm = pre_text
                    .lines()
                    .find_map(|l| l.trim().strip_prefix("%global lkcm_version").map(|v| v.trim().to_string()))
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| format!("{pre61}: no %global lkcm_version"))?;
                let (spec61, _, _) = kernel_files(&tree, &kdir61, "linux", 90)?;
                let ver61 = version_of(&read(&spec61)?, 90).map_err(|e| format!("{spec61}: {e}"))?;
                refreshed_61_for(&ver61)?;
                let n = refresh_61_patches(&tree.join(&kdir61))?;
                log(&format!("  subrelease 90: {n} refreshed 6.1 canister patch(es) written"));
                for flavour in ["linux", "linux-esx"] {
                    let (spec, pre, clog) = kernel_files(&tree, &kdir61, flavour, 90)?;
                    let ver = version_of(&read(&spec)?, 90).map_err(|e| format!("{spec}: {e}"))?;
                    let mut p = read(&pre)?;
                    let old = release_of(&p, 90).map_err(|e| format!("{pre}: {e}"))?;
                    log(&format!("  subrelease 90: the variant patch leaves {flavour} at {ver}-{old}"));
                    if flavour == "linux" {
                        p = canister_build_61(&p).map_err(|e| format!("{pre}: {e}"))?;
                    }
                    p = overridable_canister_61(&p, &lkcm).map_err(|e| format!("{pre}: {e}"))?;
                    p = set_release(&p, 90, old, old + 1).map_err(|e| format!("{pre}: {e}"))?;
                    let vr = format!("{ver}-{}", old + 1);
                    let entry = if flavour == "linux" { linux61_entry(r.date, &r.author.line(), &vr) } else { esx61_entry(r.date, &r.author.line(), &vr) };
                    if clog == pre {
                        p = insert_changelog(&p, &entry).map_err(|e| format!("{pre}: {e}"))?;
                        fs::write(tree.join(&pre), &p).map_err(|e| format!("{pre}: {e}"))?;
                    } else {
                        fs::write(tree.join(&pre), &p).map_err(|e| format!("{pre}: {e}"))?;
                        let c = insert_changelog(&read(&clog)?, &entry).map_err(|e| format!("{clog}: {e}"))?;
                        fs::write(tree.join(&clog), c).map_err(|e| format!("{clog}: {e}"))?;
                    }
                    let s = canister_setup_61(&read(&spec)?).map_err(|e| format!("{spec}: {e}"))?;
                    fs::write(tree.join(&spec), s).map_err(|e| format!("{spec}: {e}"))?;
                    log(&format!("  the embedded patch takes {flavour} to {vr} (subrelease 90)"));
                    if !edited.contains(&tree.join(&spec)) {
                        edited.push(tree.join(&spec));
                    }
                }
                subs.push(90);
            }
        }
        // the specs as build.py checks them, at every subrelease edited
        for s in &subs {
            let mut args: Vec<std::ffi::OsString> = crate::specdata::checker_argv(&checker);
            args.extend(["--subrelease".into(), s.to_string().into()]);
            args.extend(edited.iter().map(|p| p.clone().into_os_string()));
            let o = crate::builder::python_command(r.common, &args, log)?.output().map_err(|e| format!("check_spec: {e}"))?;
            if !o.status.success() {
                return Err(format!(
                    "the regenerated specs do not pass check_spec at subrelease {s}:\n{}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                ));
            }
            for w in crate::specdata::checker_warnings(&format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))) {
                log(&format!("  check_spec advisory (subrelease {s}): {w}"));
            }
        }
        log(&format!("  check_spec: exit 0 at subrelease(s) {}", subs.iter().map(|s| s.to_string()).collect::<Vec<_>>().join(", ")));
        // index lines carry blob hashes that churn on every base move
        let paths: Vec<String> = kdirs.iter().map(|d| format!("{d}/")).collect();
        let mut args: Vec<&str> = vec!["diff", "--"];
        args.extend(paths.iter().map(String::as_str));
        let diff = git(&tree, &args)?;
        Ok(diff.lines().filter(|l| !l.starts_with("index ") && !l.starts_with("diff --git")).map(|l| format!("{l}\n")).collect())
    })();
    let _ = git(r.repo, &["worktree", "remove", "--force", &tree.to_string_lossy()]);
    result
}

/// `canister-equivalent --check`: does the compiled-in patch equal the
/// regeneration `patch`, header dates aside? Ok when it does. Otherwise STALE,
/// with the differing context lines named when a build would still align them
/// (an amended stack entry): a stale compiled-in copy is never reported up to date.
fn check_embedded(patch: &str, embedded: &str) -> Result<(), String> {
    // context and numbers, not the date nor the dates of context headers
    let same = |a: &str| {
        a.lines()
            .filter(|l| !l.starts_with("+* "))
            .map(|l| match (l.chars().next(), changelog_header(l.get(1..).unwrap_or(""))) {
                (Some(p @ (' ' | '-')), Some((_, rest))) => format!("{p}* {rest}"),
                _ => l.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    if same(patch) == same(embedded) {
        return Ok(());
    }
    let tree = old_side(patch);
    let aligned = align_changelog_context(embedded, &|f: &str| tree.get(f).cloned());
    if same(patch) == same(&aligned) {
        let differ = context_differences(embedded, patch);
        return Err(format!(
            "STALE: the embedded patch differs from a regeneration only in {} amended stack changelog line(s), which a build aligns; regenerate it so the compiled-in copy matches:\n  {}",
            differ.len(),
            differ.join("\n  ")
        ));
    }
    Err("STALE: the embedded patch does not match a regeneration".into())
}

pub fn cli(cfg: &crate::config::Config, args: &[String]) -> Result<(), String> {
    let flag = |n: &str| args.iter().position(|a| a == n).and_then(|i| args.get(i + 1)).cloned();
    let check = args.iter().any(|a| a == "--check");
    let repo = flag("--repo").map(PathBuf::from).unwrap_or_else(|| cfg.photon_tree.clone());
    // the commit the photon tree is at: the sync checks the synced base out
    // there by commit and never moves the tree's origin/<branch>, which can
    // name an older base the variant patch does not apply to
    let base = match flag("--base") {
        Some(b) => b,
        None => {
            let head = git(&repo, &["rev-parse", "--verify", "HEAD^{commit}"])?.trim().to_string();
            println!("  base: {} at {}", repo.display(), &head[..head.len().min(12)]);
            head
        }
    };
    let dflt = crate::variants::load_file(&cfg.variants_file)?.default_variant().name.clone();
    let variant = flag("--variant").map(PathBuf::from).unwrap_or_else(|| cfg.variant_patches.join(format!("poi-{dflt}.patch")));
    let common = flag("--common").map(PathBuf::from).unwrap_or_else(|| crate::builder::shared_root().join("work/common-check"));
    let date = match flag("--date") {
        Some(d) => d,
        None => {
            let o = Command::new("date").args(["-u", "+%a %b %d %Y"]).output().map_err(|e| format!("date: {e}"))?;
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        }
    };
    let author = crate::author::resolve(Some(&repo))?;
    let req = Request { repo: &repo, base: &base, variant: &variant, common: &common, date: &date, author: &author };
    let patch = regenerate(&req, &mut |l| println!("{l}"))?;
    if check {
        check_embedded(&patch, crate::buildmode::Embedded::CanisterEquivalent.patch())?;
        println!("  up to date");
        return Ok(());
    }
    let out = flag("--out").ok_or("--out <file> (the source tree's src/embedded/canister-equivalent.patch), or --check")?;
    fs::write(&out, &patch).map_err(|e| format!("{out}: {e}"))?;
    println!("  wrote {out} ({} lines)", patch.lines().count());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLOG_OLD: &str = "%changelog\n* Fri Oct 23 2026 A B <a@b> 6.12.113-6\n- Share the config\n* Fri Oct 23 2026 C D <c@d> 6.12.113-5\n- CVE fixes\n";
    const EMB: &str = "--- a/SPECS/92/linux/linux-6.12-changelog.inc\n+++ b/SPECS/92/linux/linux-6.12-changelog.inc\n@@ -1,4 +1,6 @@\n %changelog\n+* Wed Oct 28 2026 A B <a@b> 6.12.113-7\n+- Overridable canister\n * Fri Oct 23 2026 A B <a@b> 6.12.113-6\n - Share the config\n * Fri Oct 23 2026 C D <c@d> 6.12.113-5\n";

    #[test]
    fn only_an_annotation_outside_fips_canister_is_stale() {
        let p = "--- a/include/crypto/aead.h\n+++ b/include/crypto/aead.h\n@@ -99,7 +100,7 @@ struct aead_request {\n \tstruct scatterlist *dst;\n \n-\tu64 internal_iv;\n+\tu64 internal_iv CANISTER_MISMATCH(\"u64\", \"u8\");\n \n \tvoid *__ctx[] CRYPTO_MINALIGN_ATTR;\n--- a/include/linux/swait.h\n+++ b/include/linux/swait.h\n@@ -41,7 +42,11 @@\n struct swait_queue_head {\n-\traw_spinlock_t\t\tlock;\n+#ifdef FIPS_CANISTER\n+\tunsigned char\t\tlock[sizeof(raw_spinlock_t)];\n+#else\n+\traw_spinlock_t\t\tlock CANISTER_MISMATCH(\"struct raw_spinlock_t\", \"unsigned char[4]\");\n+#endif\n \tstruct list_head\ttask_list;\n+#define X CANISTER_MISMATCH(a, b)\n";
        let s = stale_mismatches(p).unwrap();
        assert_eq!(s, vec![StaleMismatch { file: "include/crypto/aead.h".into(), annotated: "\tu64 internal_iv CANISTER_MISMATCH(\"u64\", \"u8\");".into(), original: "\tu64 internal_iv;".into() }]);
    }

    #[test]
    fn the_undo_runs_after_the_autopatch_that_applies_the_annotation_and_only_then() {
        let patch = "+++ b/include/crypto/aead.h\n@@ -1,1 +1,1 @@\n-\tu64 internal_iv;\n+\tu64 internal_iv CANISTER_MISMATCH(\"u64\", \"u8\");\n";
        let read = |n: &str| (n == "0008-x.patch").then(|| patch.to_string());
        let tags = "Patch10107: 0007-y.patch\nPatch10108: 0008-x.patch\n";
        let spec = "%prep\n%autopatch -p1 -m10001 -M10004\n%autopatch -p1 -m10101 -M10118\n%build\n";
        let out = equivalent_mismatches(spec, tags, &read).unwrap();
        let l: Vec<&str> = out.lines().collect();
        assert_eq!(l[2], "%autopatch -p1 -m10101 -M10118");
        assert_eq!(l[3], "%if 0%{?canister_equivalent}");
        assert!(out.contains("test \"$(grep -cxF -- \"$A\" \"$F\")\" = 1"), "{out}");
        assert!(out.contains("A=\"$(printf '%%b' '\\tu64 internal_iv CANISTER_MISMATCH(\"u64\", \"u8\");')\" B=\"$(printf '%%b' '\\tu64 internal_iv;')\""), "{out}");
        assert!(!out.contains('\t'), "no tab in the spec: {out}");
        assert_eq!(equivalent_mismatches("%autopatch -p1 -m1 -M2\n", tags, &|_| None).unwrap(), "%autopatch -p1 -m1 -M2\n");
        assert!(equivalent_mismatches("%autopatch -p1 -m1 -M2\n", tags, &read).unwrap_err().contains("0 %autopatch"));
    }

    #[test]
    fn the_undo_replaces_exactly_the_annotated_line_and_refuses_anything_else() {
        let d = crate::safepath::private_dir_in(&crate::safepath::test_base(), "mism").unwrap();
        let m = vec![StaleMismatch { file: "a.h".into(), annotated: "\tu64 x CANISTER_MISMATCH(\"u64\", \"u8\"); /* 100% it's \\n */".into(), original: "\tu64 x;".into() }];
        let block = mismatch_prep(&m, "0008-x.patch");
        // what rpm hands the shell: %% back to %
        let sh: String = block.lines().filter(|l| !l.starts_with('%') && !l.starts_with('#')).map(|l| l.replace("%%", "%") + "\n").collect();
        assert!(!block.contains('\t'), "{block}");
        fs::write(d.join("a.h"), "struct s {\n\tu64 x CANISTER_MISMATCH(\"u64\", \"u8\"); /* 100% it's \\n */\n};\n").unwrap();
        let st = std::process::Command::new("sh").arg("-ec").arg(&sh).current_dir(&d).status().unwrap();
        assert!(st.success());
        assert_eq!(fs::read_to_string(d.join("a.h")).unwrap(), "struct s {\n\tu64 x;\n};\n");
        // a second run finds no annotated line: the build stops
        assert!(!std::process::Command::new("sh").arg("-ec").arg(&sh).current_dir(&d).status().unwrap().success());
        fs::remove_dir_all(&d).unwrap();
    }

    const PRE61: &str = "%global lkcm_version 5.0.0\n# Disable canister_build always\n%if 0%{?canister_build}\n%global canister_build 0\n%endif\n%define fips_canister_version 5.0.0-6.1.75-2%{?dist}-secure\nSource16:       fips-canister-%{fips_canister_version}.tar.bz2\n%if 0%{?fips}\nPatch508: 0001-FIPS-canister-binary-usage-6.1.patch\nPatch509: 0001-scripts-kallsyms-Extra-kallsyms-parsing.patch\n%endif\n%if 0%{?canister_build}\nPatch10000: 0001-FIPS-canister-binary-usage-6.1.patch\nPatch10001: 0001-scripts-kallsyms-Extra-kallsyms-parsing.patch\nPatch10003: 0002-FIPS-canister-creation.patch\n%endif\n";

    #[test]
    fn phase_a_of_61_keeps_canister_build_for_the_equivalent_and_drops_the_double_patches() {
        let a = canister_build_61(PRE61).unwrap();
        assert!(a.contains("%if 0%{?canister_stamp_real}\n%else\n%global canister_build 0\n%endif"), "{a}");
        assert!(!a.contains("Patch10000:") && !a.contains("Patch10001:"), "{a}");
        assert!(a.contains("Patch508:") && a.contains("Patch509:") && a.contains("Patch10003:"), "{a}");
        assert!(canister_build_61("%define x 1\n").unwrap_err().contains("Disable canister_build always"));
        let no_dup = PRE61.replace("Patch10000: 0001-FIPS-canister-binary-usage-6.1.patch\nPatch10001: 0001-scripts-kallsyms-Extra-kallsyms-parsing.patch\n", "");
        assert!(canister_build_61(&no_dup).unwrap_err().contains("layout changed"));
    }

    #[test]
    fn phase_b_of_61_links_the_canister_phase_a_built_and_keeps_source16_on_the_published_one() {
        let b = overridable_canister_61(PRE61, "5.0.0").unwrap();
        assert!(b.contains("%define fips_canister_source_version 5.0.0-6.1.75-2%{?dist}-secure"), "{b}");
        assert!(b.contains("%if 0%{?canister_equivalent}\n%define fips_canister_version 5.0.0-%{fips_canister_override}"), "{b}");
        assert!(b.contains("BuildRequires:       linux-fips-canister = %{fips_canister_override}"), "{b}");
        assert!(b.contains("%else\n%define fips_canister_version 5.0.0-6.1.75-2%{?dist}-secure\n%endif"), "{b}");
        assert!(b.contains("Source16:       fips-canister-%{fips_canister_source_version}.tar.bz2"), "{b}");
        assert!(overridable_canister_61(PRE61, "4.0.0").unwrap_err().contains("does not start with"));
        let spec = "%prep\n# Using autosetup is not feasible\n%setup -q -T -D -b 16 -n linux-%{version}\n%endif\n";
        let s = canister_setup_61(spec).unwrap();
        assert!(s.contains("%if 0%{?canister_equivalent}\n# the canister phase A of this canister-equivalent build made, from its RPM\ntar -C .. -xf %{_libdir}/fips-canister/fips-canister-%{fips_canister_version}.tar.bz2\n%else\n# Using autosetup is not feasible\n%setup -q -T -D -b 16 -n linux-%{version}\n%endif"), "{s}");
        assert_eq!(s.matches("# Using autosetup is not feasible").count(), 1, "the comment moves, it is not doubled: {s}");
        assert!(canister_setup_61("%prep\n").unwrap_err().contains("0 `%setup"));
    }

    #[test]
    fn the_61_refreshes_hold_only_for_the_kernel_they_were_proven_on() {
        assert!(refreshed_61_for(REFRESHED_61_KERNEL).is_ok());
        let e = refreshed_61_for("6.1.197").unwrap_err();
        assert!(e.contains("6.1.197") && e.contains(REFRESHED_61_KERNEL) && e.contains("rpmbuild -bp"), "{e}");
        assert!(refreshed_61_for("6.1.19").is_err());
    }

    #[test]
    fn the_refreshed_0008_converts_the_akcipher_check_of_6_1_193() {
        let (_, _, text) = REFRESHED_61.iter().find(|(n, _, _)| *n == "0008-Move-kernel-structures-usage.patch").unwrap();
        // the hunk as vmware's 6.12 1006 converts the same code: the check and
        // its message unchanged, only the printk routed through the wrapper
        let hunk = "@@ -4166,21 +3866,21 @@ static int test_akcipher_one(struct crypto_akcipher *tfm,\n \t\t\t      /* Run asymmetric encrypt */\n \t\t\t      crypto_akcipher_encrypt(req), &wait);\n \tif (err != vecs->verify_error) {\n-\t\tpr_err(\"alg: akcipher: %s test failed: expected %d, got %d\\n\",\n+\t\tfcw_printk(KERN_ERR pr_fmt() \"alg: akcipher: %s test failed: expected %d, got %d\\n\",\n \t\t       op, vecs->verify_error, err);\n \t\terr = err ?: -EINVAL;\n \t\tgoto free_all;\n";
        assert!(text.contains(hunk));
        // the encrypt check of 6.1.191 and older is gone; the decrypt one keeps `if (err)`
        assert!(!text.contains("crypto_akcipher_encrypt(req), &wait);\n \tif (err) {"));
    }

    #[test]
    fn the_refreshed_0008_gives_the_canister_the_geniv_lock_its_geniv_c_sets() {
        let (_, _, text) = REFRESHED_61.iter().find(|(n, _, _)| *n == "0008-Move-kernel-structures-usage.patch").unwrap();
        // geniv.c inside the canister sets ctx->lock ...
        assert!(text.contains("-\tspin_lock_init(&ctx->lock);\n+\tctx->lock = fcw_spin_lock_init();\n"));
        // ... so geniv.h, as Patch511 leaves it (`void *reserved`), gets the
        // canister's `void *lock` beside it, the same pointer at offset 0
        let hunk = "--- a/include/crypto/internal/geniv.h\n+++ b/include/crypto/internal/geniv.h\n@@ -13,7 +13,11 @@\n #include <linux/types.h>\n \n struct aead_geniv_ctx {\n+#ifdef FIPS_CANISTER\n+\tvoid *lock;\n+#else\n \tvoid *reserved;\n+#endif\n \tstruct crypto_aead *child;\n";
        assert!(text.contains(hunk));
        // negative control: the original hunk's context (`spinlock_t lock`,
        // gone once Patch511 applied) is not what it expects
        assert!(!text.contains(" \tspinlock_t lock;\n"));
    }

    #[test]
    fn the_refreshed_0005_hands_fcw_warn_on_an_int_not_a_pointer() {
        let (_, _, text) = REFRESHED_61.iter().find(|(n, _, _)| *n == "0005-Move-__bug_table-section-to-fips_canister_wrapper.patch").unwrap();
        // the 6.1 wrapper declares `int fcw_warn_on(int cond)`; a pointer
        // argument is -Werror=int-conversion under CONFIG_WERROR=y. WARN_ON's
        // own `!!(condition)`, written out
        assert!(text.contains("-\tif (WARN_ON(req->dst) || !digest_size ||\n+\tif (fcw_warn_on(!!req->dst) || !digest_size ||\n"));
        assert!(!text.contains("fcw_warn_on(req->dst)"));
    }

    #[test]
    fn the_embedded_61_refreshes_are_not_the_originals() {
        for (name, orig, text) in REFRESHED_61 {
            assert_ne!(crate::sha256::bytes(text.as_bytes()), *orig, "{name}");
            assert!(text.contains("diff --git"), "{name}");
        }
    }

    #[test]
    fn the_patchs_own_entry_is_never_older_than_the_rebased_one_under_it() {
        let target = "%changelog\n* Sat Oct 31 2026 A B <a@b> 6.12.114-2\n- Share\n* Wed Oct 28 2026 C D <c@d> 6.12.114-1\n- Update\n";
        let patch = "--- a/SPECS/92/linux/linux-6.12-changelog.inc\n+++ b/SPECS/92/linux/linux-6.12-changelog.inc\n@@ -1,3 +1,5 @@\n %changelog\n+* Fri Oct 30 2026 A B <a@b> 6.12.114-3\n+- Overridable canister\n * Sat Oct 31 2026 A B <a@b> 6.12.114-2\n";
        let out = align_changelog_context(patch, &|_: &str| Some(target.to_string()));
        assert!(out.contains("+* Sat Oct 31 2026 A B <a@b> 6.12.114-3\n"), "{out}");
        // a newer own date stays; so does everything that is not a header
        let newer = patch.replace("Fri Oct 30 2026", "Mon Nov 02 2026");
        let out = align_changelog_context(&newer, &|_: &str| Some(target.to_string()));
        assert!(out.contains("+* Mon Nov 02 2026 A B <a@b> 6.12.114-3\n") && out.contains("+- Overridable canister\n"), "{out}");
        assert_eq!(date_key("Sat Oct 31 2026"), Some((2026, 10, 31)));
        assert!(date_key("Sat Okt 31 2026").is_none());
    }

    #[test]
    fn a_changelog_header_is_read_and_anything_else_is_not() {
        assert_eq!(changelog_header("* Tue Oct 27 2026 A B <a@b> 6.12.113-6"), Some(("Tue Oct 27 2026", "A B <a@b> 6.12.113-6")));
        for no in ["- Share the config", "* Tue Oct 7 2026 A 1-1", "*Tue Oct 27 2026 A 1-1", "%changelog", "* Tue Oct 27 2026"] {
            assert_eq!(changelog_header(no), None, "{no}");
        }
    }

    #[test]
    fn only_the_date_of_a_context_header_follows_the_target_tree() {
        let rebased = CLOG_OLD.replace("* Fri Oct 23 2026 A B <a@b> 6.12.113-6", "* Tue Oct 27 2026 A B <a@b> 6.12.113-6");
        let read = |_: &str| Some(rebased.clone());
        let out = align_changelog_context(EMB, &read);
        assert!(out.contains("\n * Tue Oct 27 2026 A B <a@b> 6.12.113-6\n"), "{out}");
        // the added entry, the unchanged vmware header and the rest stay as they are
        assert!(out.contains("+* Wed Oct 28 2026 A B <a@b> 6.12.113-7") && out.contains(" * Fri Oct 23 2026 C D <c@d> 6.12.113-5"), "{out}");
        assert_eq!(out.lines().count(), EMB.lines().count());
        // an exact match, a moved Release, or an unreadable file: untouched
        assert_eq!(align_changelog_context(EMB, &|_: &str| Some(CLOG_OLD.to_string())), EMB);
        let bumped = rebased.replace("6.12.113-6", "6.12.113-8");
        assert_eq!(align_changelog_context(EMB, &|_: &str| Some(bumped.clone())), EMB);
        assert_eq!(align_changelog_context(EMB, &|_: &str| None), EMB);
    }

    #[test]
    fn the_aligned_patch_applies_where_the_compiled_one_does_not() {
        let d = crate::safepath::test_base().join(format!("shk-caneq-align-{}-{}", std::process::id(), crate::job::stamp()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("SPECS/92/linux")).unwrap();
        let rebased = CLOG_OLD.replace("* Fri Oct 23 2026 A B <a@b> 6.12.113-6", "* Tue Oct 27 2026 A B <a@b> 6.12.113-6");
        fs::write(d.join("SPECS/92/linux/linux-6.12-changelog.inc"), &rebased).unwrap();
        let apply = |patch: &str| {
            fs::write(d.join("p.patch"), patch).unwrap();
            Command::new("git").arg("apply").arg("--check").arg(d.join("p.patch")).current_dir(&d).status().unwrap().success()
        };
        let _ = Command::new("git").args(["init", "-q"]).current_dir(&d).status();
        assert!(!apply(EMB), "the compiled-in context must not apply to the re-dated tree");
        let aligned = align_changelog_context(EMB, &|f: &str| fs::read_to_string(d.join(f)).ok());
        assert!(apply(&aligned), "{aligned}");
        let _ = fs::remove_dir_all(&d);
    }

    /// The stack's shared entry as a PR stacked on the kernel stack leaves it:
    /// its one line amended, re-dated, the same Release.
    fn amended() -> String {
        CLOG_OLD
            .replace("* Fri Oct 23 2026 A B <a@b> 6.12.113-6", "* Thu Dec 31 2026 A B <a@b> 6.12.113-6")
            .replace("- Share the config\n", "- Share the config; fix nested loops\n")
    }

    #[test]
    fn the_line_of_the_stacks_shared_entry_follows_a_stacked_amend() {
        let target = amended();
        let out = align_changelog_context(EMB, &|_: &str| Some(target.clone()));
        assert!(out.contains("\n * Thu Dec 31 2026 A B <a@b> 6.12.113-6\n - Share the config; fix nested loops\n * Fri Oct 23 2026 C D <c@d> 6.12.113-5\n"), "{out}");
        assert_eq!(out.lines().count(), EMB.lines().count());
        // negative controls: a moved Release, an entry that grew a line, and
        // an entry this patch's author did not write keep the compiled-in context
        let bumped = target.replace("6.12.113-6", "6.12.113-8");
        assert!(align_changelog_context(EMB, &|_: &str| Some(bumped.clone())).contains("\n - Share the config\n"));
        let grown = target.replace("- Share the config; fix nested loops\n", "- Share the config\n- Fix nested loops\n");
        assert!(align_changelog_context(EMB, &|_: &str| Some(grown.clone())).contains("\n - Share the config\n * Fri Oct 23 2026 C D"));
        let foreign = EMB.replace("+* Wed Oct 28 2026 A B <a@b> 6.12.113-7", "+* Wed Oct 28 2026 E F <e@f> 6.12.113-7");
        assert!(align_changelog_context(&foreign, &|_: &str| Some(target.clone())).contains("\n - Share the config\n"));
    }

    #[test]
    fn the_aligned_patch_applies_after_a_stacked_amend() {
        let d = crate::safepath::test_base().join(format!("shk-caneq-amend-{}-{}", std::process::id(), crate::job::stamp()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("SPECS/92/linux")).unwrap();
        fs::write(d.join("SPECS/92/linux/linux-6.12-changelog.inc"), amended()).unwrap();
        let apply = |patch: &str| {
            fs::write(d.join("p.patch"), patch).unwrap();
            Command::new("git").arg("apply").arg("--check").arg(d.join("p.patch")).current_dir(&d).status().unwrap().success()
        };
        let _ = Command::new("git").args(["init", "-q"]).current_dir(&d).status();
        assert!(!apply(EMB), "the compiled-in context must not apply to the amended entry");
        let aligned = align_changelog_context(EMB, &|f: &str| fs::read_to_string(d.join(f)).ok());
        assert!(apply(&aligned), "{aligned}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_rewrite_of_the_shared_line_is_not_aligned() {
        // same author, same Release, same line count, but not `old; <addition>`
        for line in ["- Something else entirely\n", "- Share the config differently\n", "- Share the config; \n", "- Share\n"] {
            let target = amended().replace("- Share the config; fix nested loops\n", line);
            let out = align_changelog_context(EMB, &|_: &str| Some(target.clone()));
            assert!(out.contains("\n - Share the config\n * Fri Oct 23 2026 C D"), "{line:?} must keep the compiled-in line: {out}");
        }
        assert!(amended_line("- a", "- a") && amended_line("- a", "- a; b"));
        assert!(!amended_line("- a", "- ab") && !amended_line("- a", "- a; ") && !amended_line("- a", "- b; a"));
    }

    #[test]
    fn check_reports_a_differing_context_line_as_stale() {
        let regen = EMB.replace(" * Fri Oct 23 2026 A B <a@b> 6.12.113-6\n - Share the config\n", " * Thu Dec 31 2026 A B <a@b> 6.12.113-6\n - Share the config; fix nested loops\n");
        assert!(check_embedded(EMB, EMB).is_ok());
        // only the header date differs: up to date
        let redated = EMB.replace(" * Fri Oct 23 2026 A B <a@b> 6.12.113-6", " * Thu Dec 31 2026 A B <a@b> 6.12.113-6");
        assert!(check_embedded(&redated, EMB).is_ok());
        // an amend a build would align: still STALE, naming the line
        let e = check_embedded(&regen, EMB).unwrap_err();
        assert!(e.starts_with("STALE") && e.contains("1 amended") && e.contains("'- Share the config' -> '- Share the config; fix nested loops'"), "{e}");
        // a rewrite: plain STALE
        let rewrite = EMB.replace(" - Share the config\n", " - Something else entirely\n");
        assert_eq!(check_embedded(&rewrite, EMB).unwrap_err(), "STALE: the embedded patch does not match a regeneration");
    }

    #[test]
    fn the_old_side_of_a_patch_is_what_it_was_made_from() {
        let old = old_side(EMB);
        assert_eq!(old.len(), 1);
        assert_eq!(old["SPECS/92/linux/linux-6.12-changelog.inc"], "%changelog\n* Fri Oct 23 2026 A B <a@b> 6.12.113-6\n- Share the config\n* Fri Oct 23 2026 C D <c@d> 6.12.113-5\n");
        // a regeneration on the amended tree: the compiled-in patch aligned to it is the regeneration
        let regen = EMB.replace(" * Fri Oct 23 2026 A B <a@b> 6.12.113-6\n - Share the config\n", " * Thu Dec 31 2026 A B <a@b> 6.12.113-6\n - Share the config; fix nested loops\n");
        let tree = old_side(&regen);
        let aligned = align_changelog_context(EMB, &|f: &str| tree.get(f).cloned());
        assert_eq!(aligned.replace("+* Thu Dec 31 2026", "+* Wed Oct 28 2026"), regen);
        assert_ne!(EMB, regen, "negative control: the compiled-in patch itself differs");
    }

    const PRE: &str = "%if 0%{?photon_subrelease} == 91\nRelease:        4%{?dist}\n%else\nRelease:        6%{?dist}\n%endif\n\
%global fips 1\n# This is the last certified canister version\n# Remove below line when building a new canister\n\
%define fips_certified_kernel_version 6.12.60-18.ph5\n%if 0%{?canister_usage}\n%define fips_canister_version 6.12.60-18.2.ph5\n%endif\n";

    #[test]
    fn the_release_of_the_subrelease_is_read_and_bumped_in_place() {
        assert_eq!(release_of(PRE, 92).unwrap(), 6);
        assert_eq!(release_of(PRE, 91).unwrap(), 4);
        let s = set_release(PRE, 92, 6, 7).unwrap();
        assert!(s.contains("Release:        4%{?dist}\n%else\nRelease:        7%{?dist}"), "{s}");
        assert!(set_release(PRE, 92, 5, 6).unwrap_err().contains("expected 5"));
    }

    #[test]
    fn the_overrides_keep_the_versions_the_spec_pins() {
        let s = overridable_canister(&overridable_certified(PRE).unwrap()).unwrap();
        assert!(s.contains("%define fips_certified_kernel_version 6.12.60-18.ph5\n%endif"), "{s}");
        assert!(s.contains("%define fips_canister_version 6.12.60-18.2.ph5\n%endif"), "{s}");
        assert!(s.contains("%if 0%{?canister_equivalent}") && s.contains("%if 0%{?canister_stamp_real}"));
        assert!(!s.contains("# Remove below line when building a new canister"));
    }

    #[test]
    fn a_spec_of_another_shape_stops_it() {
        let two = format!("{PRE}%define fips_canister_version 1\n");
        assert!(overridable_canister(&two).unwrap_err().contains("2 '%define fips_canister_version'"));
        let bare = PRE.replace("# Remove below line when building a new canister\n", "");
        assert!(overridable_certified(&bare).unwrap_err().contains("comment lines"));
    }

    #[test]
    fn the_entry_names_the_configured_author() {
        let e = linux_entry("Sat Oct 24 2026", "Ada Lovelace <ada@example.org>", "6.12.113-7");
        assert!(e.starts_with("* Sat Oct 24 2026 Ada Lovelace <ada@example.org> 6.12.113-7\n- Let a build"));
        let c = insert_changelog("x\n%changelog\n* old\n", &esx_entry("D", "A <a@b>", "1-2")).unwrap();
        assert!(c.starts_with("x\n%changelog\n* D A <a@b> 1-2\n"));
    }

    #[test]
    fn included_preamble_and_changelog_are_found_by_subrelease() {
        let d = crate::safepath::test_base().join(format!("shk-caneq-{}", std::process::id()));
        fs::create_dir_all(d.join("SPECS/92/linux")).unwrap();
        fs::write(
            d.join("SPECS/92/linux/linux.spec"),
            "Source990: linux-6.1.inc\nSource991: linux-6.12.inc\nSource993: linux-6.12-changelog.inc\n\
%if 0%{?photon_subrelease} <= 90\n%include %{SOURCE990}\n%else\n%include %{SOURCE991}\n%endif\n%changelog\n%include %{SOURCE993}\n",
        )
        .unwrap();
        let (s, p, c) = kernel_files(&d, "SPECS/92/linux", "linux", 92).unwrap();
        assert_eq!((s.as_str(), p.as_str(), c.as_str()), ("SPECS/92/linux/linux.spec", "SPECS/92/linux/linux-6.12.inc", "SPECS/92/linux/linux-6.12-changelog.inc"));
        let (_, p90, _) = kernel_files(&d, "SPECS/92/linux", "linux", 90).unwrap();
        assert_eq!(p90, "SPECS/92/linux/linux-6.1.inc");
        let _ = fs::remove_dir_all(&d);
    }
}

