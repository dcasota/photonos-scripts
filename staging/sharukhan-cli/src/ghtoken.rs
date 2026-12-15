//! The GitHub token, decrypted at start from the Windows DPAPI store.
//!
//! `MC_GITHUB_TOKEN_DPAPI` names a file holding the hex of a DPAPI
//! CurrentUser blob of the token (what PowerShell's ConvertFrom-SecureString
//! writes). When it is set, sharukhan decrypts it once at start and exports
//! it as `GH_TOKEN` to itself and everything it runs: gh prefers `GH_TOKEN`
//! over `GITHUB_TOKEN` and over its stored login, and git pushes through gh's
//! credential helper. So the services and every job see the token in the
//! store, never a stale one inherited from a shell or left in hosts.yml, and
//! no plaintext copy is written anywhere.
//!
//! Decryption runs in Windows (DPAPI is bound to the Windows user), through
//! WSL interop; the blob goes in on stdin and the token comes back on stdout,
//! never through an argv, a log or an error message. A WSL interop outage is
//! waited out like any other Windows call ([`crate::vm::INTEROP_PAUSE`]).

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

pub const POINTER: &str = "MC_GITHUB_TOKEN_DPAPI";

const POWERSHELL: &str = "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe";

/// Decrypts stdin (hex of a DPAPI CurrentUser blob of a UTF-16 string) and
/// writes the string to stdout. The security cmdlets do not load under WSL
/// interop; ProtectedData does.
const SCRIPT: &str = "$ErrorActionPreference='Stop';$ProgressPreference='SilentlyContinue';\
Add-Type -AssemblyName System.Security;$hex=[Console]::In.ReadToEnd().Trim();\
$b=[byte[]]::new($hex.Length/2);for($i=0;$i -lt $b.Length;$i++){$b[$i]=[Convert]::ToByte($hex.Substring(2*$i,2),16)};\
[Console]::Out.Write([Text.Encoding]::Unicode.GetString([System.Security.Cryptography.ProtectedData]::Unprotect($b,$null,'CurrentUser')).Trim())";

/// A GitHub token as GitHub issues them: classic or fine-grained.
pub fn is_token(t: &str) -> bool {
    let tail = |p: &str, n: usize, extra: bool| {
        t.strip_prefix(p).is_some_and(|r| r.len() == n && r.chars().all(|c| c.is_ascii_alphanumeric() || (extra && c == '_')))
    };
    tail("ghp_", 36, false) || tail("github_pat_", 82, true)
}

/// The stored blob: hex digits only, an even number of them.
fn blob(text: &str) -> Result<String, String> {
    let h = text.trim();
    if h.is_empty() || h.len() % 2 != 0 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("is not the hex of a DPAPI blob".into());
    }
    Ok(h.to_string())
}

fn encoded_script() -> String {
    let utf16: Vec<u8> = SCRIPT.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    crate::b64::encode(&utf16)
}

/// The token in the store `MC_GITHUB_TOKEN_DPAPI` names; None when unset.
pub fn load() -> Result<Option<String>, String> {
    let Some(file) = crate::safepath::env_path(POINTER)? else { return Ok(None) };
    let hex = std::fs::read_to_string(&file)
        .map_err(|e| format!("{POINTER}={}: {e}", file.display()))
        .and_then(|t| blob(&t).map_err(|e| format!("{POINTER}={}: {e}", file.display())))?;
    let enc = encoded_script();
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut child = Command::new(POWERSHELL)
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &enc])
            .current_dir(if Path::new("/mnt/c/Windows").is_dir() { "/mnt/c/Windows" } else { "/" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{POINTER}: running PowerShell: {e}"))?;
        if let Some(mut i) = child.stdin.take() {
            i.write_all(hex.as_bytes()).map_err(|e| format!("{POINTER}: writing to PowerShell: {e}"))?;
        }
        let out = child.wait_with_output().map_err(|e| format!("{POINTER}: PowerShell: {e}"))?;
        if crate::vm::interop_unavailable(&out.stderr) && attempt < crate::vm::INTEROP_ATTEMPTS {
            eprintln!(
                "[mc] {POINTER}: WSL interop to Windows did not answer (attempt {attempt}/{}); retrying in {}s",
                crate::vm::INTEROP_ATTEMPTS,
                crate::vm::INTEROP_PAUSE.as_secs()
            );
            std::thread::sleep(crate::vm::INTEROP_PAUSE);
            continue;
        }
        let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() || !is_token(&t) {
            // the stderr is PowerShell's; it never carries the plaintext
            return Err(format!(
                "{POINTER}={}: could not be decrypted into a GitHub token (PowerShell exit {:?})",
                file.display(),
                out.status.code()
            ));
        }
        return Ok(Some(t));
    }
}

/// Export the stored token as GH_TOKEN for this process and its children.
/// Ok(true) when exported, Ok(false) when no store is configured.
pub fn export() -> Result<bool, String> {
    match load()? {
        Some(t) => {
            std::env::set_var("GH_TOKEN", t);
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Commands that reach GitHub and must not fall back to another credential.
pub fn required_by(cmd: &str) -> bool {
    matches!(cmd, "sync" | "watch" | "health")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_github_shaped_tokens_pass() {
        assert!(is_token(&format!("ghp_{}", "a1".repeat(18))));
        assert!(is_token(&format!("github_pat_{}", "A_b2".repeat(20) + "xy")));
        assert!(!is_token(&format!("ghp_{}", "a".repeat(35))));
        assert!(!is_token(&format!("gho_{}", "a".repeat(36))));
        assert!(!is_token(&format!("ghp_{} ", "a".repeat(36))));
        assert!(!is_token(""));
    }

    #[test]
    fn the_store_must_hold_a_hex_blob() {
        assert_eq!(blob(" 01000000d08c9ddf\r\n").unwrap(), "01000000d08c9ddf");
        assert!(blob("0100000").is_err());
        assert!(blob("zz").is_err());
        assert!(blob("").is_err());
    }

    #[test]
    fn the_script_reads_stdin_and_names_no_secret() {
        assert!(SCRIPT.contains("[Console]::In.ReadToEnd()"));
        assert!(SCRIPT.contains("'CurrentUser'"));
        assert!(!encoded_script().is_empty());
    }
}
