use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::region::Region;

/// Cached login metadata stored by Battle.net in `%LOCALAPPDATA%\Battle.net\CachedData.db` (`login_cache`).
#[derive(Debug, Clone)]
pub struct CachedLoginEntry {
    pub name_hash: String,
    pub environment: String,
    pub battle_tag: String,
    pub account_id_lo: i64,
    pub connected_environments: String,
}

/// Computes the 64-bit FNV-1a hash used by Battle.net for `CachedData.db` `login_cache.name`.
pub fn fnv1a_64(data: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut hash = OFFSET_BASIS;
    for &b in data {
        hash ^= b as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Formats the 16-character lowercase hex key stored in `login_cache.name`.
/// Battle.net uppercases the account identifier before hashing.
pub fn login_cache_name_hash(account_name: &str) -> String {
    format!(
        "{:016x}",
        fnv1a_64(account_name.trim().to_ascii_uppercase().as_bytes())
    )
}

/// Parses the decimal `account_id_lo` from a Battle.net `entityId` string such as `"1:0:1234abcd"`.
pub fn parse_entity_account_id_lo(entity_id: &str) -> Option<i64> {
    let hex_part = entity_id.trim().rsplit(':').next()?;
    let val = u64::from_str_radix(hex_part, 16).ok()?;
    i64::try_from(val).ok()
}

/// Returns `%LOCALAPPDATA%\Battle.net\CachedData.db`.
pub fn default_cached_data_path() -> Result<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")
        .context("未能读取 LOCALAPPDATA 环境变量")?;
    Ok(PathBuf::from(local).join("Battle.net").join("CachedData.db"))
}

/// Reads all non-empty BattleTag rows from Battle.net's `CachedData.db` `login_cache` table.
pub fn read_login_cache(db_path: &Path) -> Result<Vec<CachedLoginEntry>> {
    if !db_path.is_file() {
        return Ok(Vec::new());
    }

    match query_login_cache_from_path(db_path) {
        Ok(entries) => Ok(entries),
        Err(_) => {
            // If Battle.net temporarily holds an exclusive lock on CachedData.db, read a transient copy.
            let tmp_path = std::env::temp_dir().join(format!(
                "bnet_cached_data_{}.db",
                uuid::Uuid::new_v4()
            ));
            fs::copy(db_path, &tmp_path).with_context(|| {
                format!("复制 CachedData.db 临时副本失败: {}", db_path.display())
            })?;
            let res = query_login_cache_from_path(&tmp_path);
            let _ = fs::remove_file(&tmp_path);
            res
        }
    }
}

fn query_login_cache_from_path(path: &Path) -> Result<Vec<CachedLoginEntry>> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("只读打开 CachedData.db 失败: {}", path.display()))?;
    let _ = conn.busy_timeout(Duration::from_millis(300));

    let mut stmt = conn.prepare(
        "SELECT name, environment, battle_tag, account_id_lo, connected_environments FROM login_cache",
    )?;

    let rows = stmt.query_map([], |row| {
        let name: String = row.get::<_, Option<String>>(0)?.unwrap_or_default();
        let environment: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
        let battle_tag: String = row.get::<_, Option<String>>(2)?.unwrap_or_default();
        let account_id_lo: i64 = row.get::<_, Option<i64>>(3)?.unwrap_or(0);
        let connected_environments: String = row.get::<_, Option<String>>(4)?.unwrap_or_default();
        Ok(CachedLoginEntry {
            name_hash: name.trim().to_ascii_lowercase(),
            environment: environment.trim().to_ascii_lowercase(),
            battle_tag: battle_tag.trim().to_string(),
            account_id_lo,
            connected_environments: connected_environments.trim().to_ascii_uppercase(),
        })
    })?;

    let mut out = Vec::new();
    for item in rows {
        if let Ok(entry) = item {
            if !entry.battle_tag.is_empty() {
                out.push(entry);
            }
        }
    }
    Ok(out)
}

/// Resolves the BattleTag (`Name#1234`) for an account from `login_cache` entries.
pub fn lookup_battle_tag(
    entries: &[CachedLoginEntry],
    account_name: &str,
    region: Region,
    entity_id: Option<&str>,
) -> Option<String> {
    let trimmed = account_name.trim();
    let hash_upper = login_cache_name_hash(trimmed);
    let hash_raw = format!("{:016x}", fnv1a_64(trimmed.as_bytes()));
    let hash_lower = format!("{:016x}", fnv1a_64(trimmed.to_ascii_lowercase().as_bytes()));
    let name_matches = |e: &CachedLoginEntry| {
        e.name_hash == hash_upper || e.name_hash == hash_raw || e.name_hash == hash_lower
    };

    let target_env = region.bgs_address().to_ascii_lowercase();
    let region_code = region.code();
    let region_matches = |e: &CachedLoginEntry| {
        e.environment == target_env
            || e.connected_environments
                .split(',')
                .any(|c| c.trim() == region_code)
    };

    // 1. Exact match on hashed account name + exact BGS environment
    if let Some(e) = entries
        .iter()
        .find(|e| name_matches(e) && e.environment == target_env)
    {
        return Some(e.battle_tag.clone());
    }

    // 2. Match on hashed account name + connected region group (e.g. EU/KR/US shared global account)
    if let Some(e) = entries
        .iter()
        .find(|e| name_matches(e) && region_matches(e))
    {
        return Some(e.battle_tag.clone());
    }

    // 3. Match on Battle.net entityId low account ID + region
    if let Some(lo) = entity_id.and_then(parse_entity_account_id_lo) {
        if let Some(e) = entries
            .iter()
            .find(|e| e.account_id_lo == lo && region_matches(e))
        {
            return Some(e.battle_tag.clone());
        }
        if let Some(e) = entries.iter().find(|e| e.account_id_lo == lo) {
            return Some(e.battle_tag.clone());
        }
    }

    // 4. Fallback: hashed account name alone (only if unambiguous across regions)
    let by_name: Vec<&CachedLoginEntry> = entries.iter().filter(|e| name_matches(e)).collect();
    if by_name.len() == 1 {
        return Some(by_name[0].battle_tag.clone());
    }

    None
}

/// Convenience helper reading the live `%LOCALAPPDATA%\Battle.net\CachedData.db`.
pub fn load_live_login_cache() -> Vec<CachedLoginEntry> {
    default_cached_data_path()
        .ok()
        .and_then(|p| read_login_cache(&p).ok())
        .unwrap_or_default()
}

/// Loads `login_cache` entries from the default `%LOCALAPPDATA%\Battle.net\CachedData.db`
/// plus any sibling `CachedData.db` adjacent to discovered Battle.net log files.
pub fn load_login_cache_with_extra(extra_log_paths: &[PathBuf]) -> Vec<CachedLoginEntry> {
    let mut seen_db_paths: Vec<PathBuf> = Vec::new();
    let mut entries = Vec::new();

    if let Ok(default_db) = default_cached_data_path() {
        if let Ok(list) = read_login_cache(&default_db) {
            entries.extend(list);
        }
        seen_db_paths.push(default_db);
    }

    for log_path in extra_log_paths {
        if let Some(candidate_db) = log_path
            .parent()
            .and_then(|p| p.parent())
            .map(|root| root.join("CachedData.db"))
        {
            if !seen_db_paths.iter().any(|p| p == &candidate_db) {
                if let Ok(list) = read_login_cache(&candidate_db) {
                    for row in list {
                        let dup = entries.iter().any(|e| {
                            e.account_id_lo == row.account_id_lo
                                && e.name_hash == row.name_hash
                                && e.environment == row.environment
                        });
                        if !dup {
                            entries.push(row);
                        }
                    }
                }
                seen_db_paths.push(candidate_db);
            }
        }
    }

    entries
}

pub fn find_battle_tag_for_account(
    account_name: &str,
    region: Region,
    entity_id: Option<&str>,
) -> Option<String> {
    let entries = load_live_login_cache();
    lookup_battle_tag(&entries, account_name, region, entity_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a_64_matches_reference_vectors() {
        assert_eq!(fnv1a_64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a_64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a_64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn parses_entity_id_hex_suffix() {
        assert_eq!(parse_entity_account_id_lo("1:0:1234abcd"), Some(0x1234_abcd));
        assert_eq!(parse_entity_account_id_lo("invalid"), None);
    }

    #[test]
    fn lookup_separates_same_email_across_cn_and_global_regions() {
        let hash = login_cache_name_hash("player@example.com");
        let entries = vec![
            CachedLoginEntry {
                name_hash: hash.clone(),
                environment: "cn.actual.battlenet.com.cn".into(),
                battle_tag: "国服玩家#5678".into(),
                account_id_lo: 1001,
                connected_environments: "CN".into(),
            },
            CachedLoginEntry {
                name_hash: hash,
                environment: "kr.actual.battle.net".into(),
                battle_tag: "GlobalPlayer#1234".into(),
                account_id_lo: 2002,
                connected_environments: "EU,KR,US,XX".into(),
            },
        ];

        assert_eq!(
            lookup_battle_tag(&entries, "player@example.com", Region::Cn, None).as_deref(),
            Some("国服玩家#5678")
        );
        assert_eq!(
            lookup_battle_tag(&entries, "player@example.com", Region::Kr, None).as_deref(),
            Some("GlobalPlayer#1234")
        );
        // US shares the global account via connected_environments
        assert_eq!(
            lookup_battle_tag(&entries, "player@example.com", Region::Us, None).as_deref(),
            Some("GlobalPlayer#1234")
        );
    }

    #[test]
    fn reads_sqlite_login_cache_table() {
        let dir = std::env::temp_dir().join(format!("bnet_cache_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("CachedData.db");

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "CREATE TABLE login_cache (name TEXT, environment TEXT, battle_tag TEXT, account_id_hi INTEGER, account_id_lo INTEGER, connected_environments TEXT)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO login_cache VALUES (?1, ?2, ?3, 0, ?4, ?5)",
                rusqlite::params![
                    login_cache_name_hash("hero@example.com"),
                    "cn.actual.battlenet.com.cn",
                    "暴雪玩家#9988",
                    0x1234_abcd_i64,
                    "CN"
                ],
            )
            .unwrap();
        }

        let entries = read_login_cache(&db_path).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            lookup_battle_tag(&entries, "hero@example.com", Region::Cn, Some("1:0:1234abcd"))
                .as_deref(),
            Some("暴雪玩家#9988")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
