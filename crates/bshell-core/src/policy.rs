//! Best-effort command filtering.
//!
//! **This is a guard rail, not a security boundary.** The only real security
//! boundary is the shared token plus Bluetooth pairing/authentication: anyone
//! who authenticates gets a shell. The deny list exists to stop a fat-fingered
//! client from wiping the machine, and it works by case-insensitive substring
//! matching, so it is trivially bypassable by an attacker and can also produce
//! false positives (`echo shutdown` is denied because it contains `shutdown`).

/// Commands that are refused before a process is ever created.
#[derive(Clone, Debug, Default)]
pub struct Policy {
    deny: Vec<String>,
}

/// Curated list of destructive or reconnaissance commands, used by
/// `--deny-preset dangerous`.
pub const DANGEROUS_PRESET: &[&str] = &[
    // destructive disk / boot operations
    "diskpart",
    "format ",
    "format.com",
    "bcdedit",
    "bootrec",
    "chkdsk /f",
    "fsutil",
    "vssadmin delete",
    "wbadmin delete",
    "cipher /w",
    "cleanmgr",
    // account and permission tampering
    "net user",
    "net localgroup",
    "net accounts",
    "takeown",
    "icacls",
    // service / policy tampering
    "sc delete",
    "sc stop",
    "reg delete",
    "reg add",
    "netsh advfirewall set",
    "netsh firewall set",
    "netsh winhttp set",
    "schtasks /create",
    "schtasks /delete",
    // logging / audit evasion
    "wevtutil cl",
    "logman stop",
    // data loss
    "rd /s /q c:\\",
    "rmdir /s /q c:\\",
    "del /f /s /q c:\\",
    // remote execution aid
    "powershell -enc",
    "-encodedcommand",
    "certutil -urlcache",
    "bitsadmin /transfer",
    "mimikatz",
    // power
    "shutdown",
    "logoff",
];

impl Policy {
    /// Build from explicit patterns plus optional presets.
    pub fn new(patterns: &[String], dangerous_preset: bool) -> Self {
        let mut deny: Vec<String> = Vec::new();
        if dangerous_preset {
            deny.extend(DANGEROUS_PRESET.iter().map(|s| s.to_ascii_lowercase()));
        }
        deny.extend(patterns.iter().map(|s| s.trim().to_ascii_lowercase()));
        deny.retain(|s| !s.is_empty());
        Policy { deny }
    }

    pub fn is_empty(&self) -> bool {
        self.deny.is_empty()
    }

    pub fn patterns(&self) -> &[String] {
        &self.deny
    }

    /// `Err(reason)` when the command line must not run.
    pub fn check(&self, cmd: &str) -> Result<(), String> {
        if self.deny.is_empty() {
            return Ok(());
        }
        let lower = cmd.to_ascii_lowercase();
        for pat in &self.deny {
            if lower.contains(pat.as_str()) {
                return Err(format!("command blocked by local policy (matched {pat:?})"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_policy_allows_everything() {
        let p = Policy::default();
        assert!(p.is_empty());
        assert!(p.check("format c: /y").is_ok());
    }

    #[test]
    fn matching_is_case_insensitive_substring() {
        let p = Policy::new(&["rm -rf".to_string()], false);
        assert!(p.check("rm -rf /").is_err());
        assert!(p.check("RM -RF /").is_err());
        assert!(p.check("echo ok").is_ok());
    }

    #[test]
    fn preset_blocks_destructive_commands() {
        let p = Policy::new(&[], true);
        assert!(!p.is_empty());
        assert!(p.check("diskpart").is_err());
        assert!(p.check("SHUTDOWN /S /T 0").is_err());
        assert!(p.check("vssadmin delete shadows /all").is_err());
        assert!(p.check("dir").is_ok());
    }

    #[test]
    fn preset_fails_open_for_unrelated_commands() {
        let p = Policy::new(&[], true);
        assert!(p.check("ipconfig /all").is_ok());
        assert!(p.check("cargo test").is_ok());
        assert!(p.check("echo hello world").is_ok());
    }

    #[test]
    fn blank_patterns_are_dropped() {
        let p = Policy::new(&[String::new(), "   ".to_string(), " mkfs ".to_string()], false);
        assert_eq!(p.patterns(), &["mkfs".to_string()]);
        assert!(p.check("mkfs.ext4 /dev/sda1").is_err());
        assert!(p.check("anything").is_ok());
    }
}
