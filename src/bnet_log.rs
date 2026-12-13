use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::region::Region;

/// Parsed startup/login milestones extracted from a `battle.net-*.log` file.
#[derive(Debug, Clone, Default)]
pub struct BnetLogStatus {
    pub config_loaded: bool,
    pub agent_connected: bool,
    pub multi_instance_authoritative: Option<bool>,
    pub region_configured: Option<Region>,
    pub login_triggered: bool,
    pub entity_id: Option<String>,
    pub account_site_region: Option<Region>,
    pub token_received: bool,
}

/// Returns `%LOCALAPPDATA%\Battle.net\Logs`.
pub fn bnet_logs_dir() -> Result<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")
        .context("未能读取 LOCALAPPDATA 环境变量")?;
    Ok(PathBuf::from(local).join("Battle.net").join("Logs"))
}

/// Lists all current `battle.net-*.log` filenames in `%LOCALAPPDATA%\Battle.net\Logs`.
pub fn snapshot_log_files() -> HashSet<PathBuf> {
    let Ok(dir) = bnet_logs_dir() else {
        return HashSet::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return HashSet::new();
    };
    entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| is_bnet_main_log(p))
        .collect()
}

/// Finds the newest `battle.net-*.log` file that was NOT in `before_snapshot`.
pub fn find_new_log_file(before_snapshot: &HashSet<PathBuf>) -> Option<PathBuf> {
    let dir = bnet_logs_dir().ok()?;
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| is_bnet_main_log(p) && !before_snapshot.contains(p))
        .filter_map(|p| {
            let mtime = fs::metadata(&p).ok()?.modified().ok()?;
            Some((mtime, p))
        })
        .collect();
    candidates.sort_by_key(|(t, _)| *t);
    candidates.pop().map(|(_, p)| p)
}

/// Finds the most recently modified `battle.net-*.log` file overall.
pub fn find_latest_log_file() -> Option<PathBuf> {
    let dir = bnet_logs_dir().ok()?;
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| is_bnet_main_log(p))
        .filter_map(|p| {
            let mtime = fs::metadata(&p).ok()?.modified().ok()?;
            Some((mtime, p))
        })
        .collect();
    candidates.sort_by_key(|(t, _)| *t);
    candidates.pop().map(|(_, p)| p)
}

fn is_bnet_main_log(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.starts_with("battle.net-") && name.ends_with(".log")
}

/// Parses key startup, region, multi-instance, and login milestones from a `battle.net-*.log` file.
///
/// Battle.net logs may contain localized Windows OS error messages encoded in the system ANSI
/// codepage (e.g. GBK/CP936 when a 2nd+ multi-opened instance fails to bind WebServer port 22885).
/// Reading raw bytes with lossy UTF-8 decoding ensures ASCII milestone markers are always parsed.
pub fn inspect_log_file(path: &Path) -> Option<BnetLogStatus> {
    let bytes = fs::read(path).ok()?;
    Some(parse_log_bytes(&bytes))
}

pub fn parse_log_bytes(bytes: &[u8]) -> BnetLogStatus {
    let content = String::from_utf8_lossy(bytes);
    parse_log_content(&content)
}

pub fn parse_log_content(content: &str) -> BnetLogStatus {
    let mut st = BnetLogStatus::default();

    for line in content.lines() {
        if line.contains("User Configuration File:") {
            st.config_loaded = true;
        }
        if line.contains("Agent Version is now:") || line.contains("AgentManager is now initialized")
        {
            st.agent_connected = true;
        }
        if let Some(rest) = line.split("Running in multiple-instance mode (authoritative=").nth(1) {
            if rest.starts_with("true") {
                st.multi_instance_authoritative = Some(true);
            } else if rest.starts_with("false") {
                st.multi_instance_authoritative = Some(false);
            }
        }
        if let Some(rest) = line.split("Login parameters changed:").nth(1) {
            if let Some(reg_part) = rest.split("region=").nth(1) {
                let token = reg_part.split_whitespace().next().unwrap_or("");
                if let Some(r) = Region::from_code(token) {
                    st.region_configured = Some(r);
                }
            }
        }
        if line.contains("UAuth: status changed: ReceivedToken") {
            st.token_received = true;
        }
        if let Some(rest) = line.split("Login triggered. entityId=").nth(1) {
            st.login_triggered = true;
            let eid = rest.split_whitespace().next().unwrap_or("").trim();
            if !eid.is_empty() {
                st.entity_id = Some(eid.to_string());
            }
        }
        if let Some(rest) = line.split("Account site region code changed:").nth(1) {
            let token = rest.split_whitespace().next().unwrap_or("");
            if let Some(r) = Region::from_code(token) {
                st.account_site_region = Some(r);
            }
        }
    }

    st
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_bnet_log_milestones() {
        let sample = "\
D 2026-12-08 11:25:00.794955 [Configuration] {Main} User Configuration File: C:\\Users\\test\\AppData\\Roaming\\Battle.net\\Battle.net.config\n\
I 2026-12-08 11:25:00.796605 [Main] {Main} Running in multiple-instance mode (authoritative=false)\n\
I 2026-12-08 11:25:01.100000 [Agent] {Agent} Agent Version is now: 2.42.1.9886 (retail)\n\
I 2026-12-08 11:25:02.727121 [EnvironmentManager] {Main} Login parameters changed: address=kr.actual.battle.net:1119 region=KR\n\
D 2026-12-08 11:25:05.602000 [UnifiedAuth] {Main} UAuth: status changed: ReceivedToken\n\
I 2026-12-08 11:25:05.996776 [GSAccountProvider] {Main} Login triggered. entityId=1:0:1234abcd\n\
I 2026-12-08 11:25:06.003899 [AccountManager] {Main} Account site region code changed: KR\n";

        let st = parse_log_content(sample);
        assert!(st.config_loaded);
        assert!(st.agent_connected);
        assert_eq!(st.multi_instance_authoritative, Some(false));
        assert_eq!(st.region_configured, Some(Region::Kr));
        assert!(st.token_received);
        assert!(st.login_triggered);
        assert_eq!(st.entity_id.as_deref(), Some("1:0:1234abcd"));
        assert_eq!(st.account_site_region, Some(Region::Kr));
    }

    #[test]
    fn parses_log_with_gbk_winsock_error_bytes() {
        let mut raw = Vec::new();
        raw.extend_from_slice(
            b"I 2026-12-09 02:23:21.292155 [Main] {Main} Running in multiple-instance mode (authoritative=true)\n",
        );
        raw.extend_from_slice(
            b"I 2026-12-09 02:23:22.768456 [EnvironmentManager] {Main} Login parameters changed: address=cn.actual.battlenet.com.cn:1119 region=CN\n",
        );
        // Raw GBK bytes for "通常" (0xCD 0xA8 0xB3 0xA3) from Winsock port 22885 conflict on 2nd+ instance
        raw.extend_from_slice(
            b"E 2026-12-09 02:23:22.775000 [WebServer] {Backend:0} Failed to create acceptor, failed to bind endpoint: port=22885 ec=",
        );
        raw.extend_from_slice(&[0xCD, 0xA8, 0xB3, 0xA3, b'\n']);
        raw.extend_from_slice(
            b"I 2026-12-09 02:23:24.892248 [GSAccountProvider] {Main} Login triggered. entityId=1:0:5678ef90\n",
        );

        let st = parse_log_bytes(&raw);
        assert_eq!(st.multi_instance_authoritative, Some(true));
        assert_eq!(st.region_configured, Some(Region::Cn));
        assert!(st.login_triggered);
        assert_eq!(st.entity_id.as_deref(), Some("1:0:5678ef90"));
    }
}
