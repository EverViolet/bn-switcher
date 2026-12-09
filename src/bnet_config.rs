use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use crate::region::{Region, ALL_ALLOWED_LOCALES, ALL_ALLOWED_REGIONS};

/// Snapshot of relevant fields currently persisted in `%APPDATA%\Battle.net\Battle.net.config`.
#[derive(Debug, Clone, Default)]
pub struct LiveConfigState {
    pub saved_account_names: Vec<String>,
    pub primary_account_name: Option<String>,
    pub last_login_region: Option<Region>,
    pub last_login_region_raw: Option<String>,
    pub single_instance: Option<bool>,
    pub auto_login: Option<bool>,
    pub auto_login_cn: Option<bool>,
    pub allowed_regions: Option<String>,
    pub install_paths: Vec<String>,
}

/// Returns `%APPDATA%\Battle.net\Battle.net.config`.
pub fn default_config_path() -> Result<PathBuf> {
    let appdata = std::env::var_os("APPDATA")
        .context("未能读取 APPDATA 环境变量")?;
    Ok(PathBuf::from(appdata).join("Battle.net").join("Battle.net.config"))
}

/// Reads and parses `Battle.net.config` into a `LiveConfigState`.
pub fn read_live_state(path: &Path) -> Result<LiveConfigState> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("读取 Battle.net.config 失败: {}", path.display()))?;
    let root: Value = serde_json::from_str(&text)
        .with_context(|| format!("解析 Battle.net.config JSON 失败: {}", path.display()))?;
    Ok(parse_live_state(&root))
}

pub fn parse_live_state(root: &Value) -> LiveConfigState {
    let mut state = LiveConfigState::default();

    if let Some(obj) = root.as_object() {
        if let Some(client) = obj.get("Client").and_then(Value::as_object) {
            if let Some(saved) = client.get("SavedAccountNames").and_then(Value::as_str) {
                let names: Vec<String> = saved
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect();
                state.primary_account_name = names.first().cloned();
                state.saved_account_names = names;
            }
            state.single_instance = parse_bnet_bool(client.get("SingleInstance"));
            state.auto_login = parse_bnet_bool(client.get("AutoLogin"));
            state.auto_login_cn = parse_bnet_bool(client.get("AutoLoginCN"));
            state.allowed_regions = client
                .get("LoginSettings")
                .and_then(Value::as_object)
                .and_then(|ls| ls.get("AllowedRegions"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
        }

        // Top-level Services.LastLoginRegion
        let top_region = obj
            .get("Services")
            .and_then(Value::as_object)
            .and_then(|s| s.get("LastLoginRegion"))
            .and_then(Value::as_str)
            .map(ToString::to_string);

        // Per-install-path sections (e.g. "<install_hash>": { "Path": "C:\\Program Files (x86)\\Battle.net", ... })
        let mut install_region: Option<String> = None;
        for val in obj.values() {
            if let Some(section) = val.as_object() {
                if let Some(p) = section.get("Path").and_then(Value::as_str) {
                    state.install_paths.push(p.to_string());
                    if install_region.is_none() {
                        install_region = section
                            .get("Services")
                            .and_then(Value::as_object)
                            .and_then(|s| s.get("LastLoginRegion"))
                            .and_then(Value::as_str)
                            .map(ToString::to_string);
                    }
                }
            }
        }

        let effective_region = install_region.or(top_region);
        state.last_login_region = effective_region.as_deref().and_then(Region::from_code);
        state.last_login_region_raw = effective_region;
    }

    state
}

fn parse_bnet_bool(val: Option<&Value>) -> Option<bool> {
    match val? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// Applies all Battle.net config settings required for one-click auto-login
/// into `(region, account_name)` with native multi-instance enabled.
///
/// NOTE: Every leaf value in `Battle.net.config` is stored as a JSON string (`"true"`/`"false"`).
pub fn apply_account_launch_to_json(root: &mut Value, region: Region, account_name: &str) {
    let obj = ensure_object(root);

    // 1. Top-level Client settings
    {
        let client = ensure_child_object(obj, "Client");
        client.insert("SingleInstance".into(), Value::String("false".into()));
        client.insert("AutoLogin".into(), Value::String("true".into()));
        client.insert("AutoLoginCN".into(), Value::String("true".into()));
        client.insert("RememberAccountName".into(), Value::String("true".into()));
        client.insert(
            "SavedAccountNames".into(),
            Value::String(account_name.trim().to_string()),
        );

        let login_settings = ensure_child_object(client, "LoginSettings");
        login_settings.insert(
            "AllowedRegions".into(),
            Value::String(ALL_ALLOWED_REGIONS.into()),
        );
        login_settings.insert(
            "AllowedLocales".into(),
            Value::String(ALL_ALLOWED_LOCALES.into()),
        );
    }

    // 2. Top-level Services settings
    apply_region_services(ensure_child_object(obj, "Services"), region);

    // 3. Every per-installation section (any top-level object with a "Path" field)
    let install_keys: Vec<String> = obj
        .iter()
        .filter_map(|(k, v)| {
            if v.as_object().and_then(|o| o.get("Path")).is_some() {
                Some(k.clone())
            } else {
                None
            }
        })
        .collect();

    for key in install_keys {
        if let Some(section) = obj.get_mut(&key).and_then(Value::as_object_mut) {
            let client = ensure_child_object(section, "Client");
            let login_settings = ensure_child_object(client, "LoginSettings");
            login_settings.insert(
                "AllowedRegions".into(),
                Value::String(ALL_ALLOWED_REGIONS.into()),
            );
            login_settings.insert(
                "AllowedLocales".into(),
                Value::String(ALL_ALLOWED_LOCALES.into()),
            );
            apply_region_services(ensure_child_object(section, "Services"), region);
        }
    }
}

/// Applies clean-login settings for adding/capturing a brand-new account on `region`.
/// Clears `SavedAccountNames` so Battle.net displays the login screen on `region`,
/// while keeping `AutoLogin`, `AutoLoginCN`, `RememberAccountName`, and `SingleInstance=false`
/// enabled so the newly signed-in token is written to `UnifiedAuth` immediately.
pub fn apply_clean_login_to_json(root: &mut Value, region: Region) {
    apply_account_launch_to_json(root, region, "");
}

/// Ensures `Client.SingleInstance = "false"` and unlocked `AllowedRegions` without altering current account.
pub fn ensure_multi_instance_and_regions_to_json(root: &mut Value) {
    let obj = ensure_object(root);
    {
        let client = ensure_child_object(obj, "Client");
        client.insert("SingleInstance".into(), Value::String("false".into()));
        let login_settings = ensure_child_object(client, "LoginSettings");
        login_settings.insert(
            "AllowedRegions".into(),
            Value::String(ALL_ALLOWED_REGIONS.into()),
        );
        login_settings.insert(
            "AllowedLocales".into(),
            Value::String(ALL_ALLOWED_LOCALES.into()),
        );
    }

    let install_keys: Vec<String> = obj
        .iter()
        .filter_map(|(k, v)| {
            if v.as_object().and_then(|o| o.get("Path")).is_some() {
                Some(k.clone())
            } else {
                None
            }
        })
        .collect();

    for key in install_keys {
        if let Some(section) = obj.get_mut(&key).and_then(Value::as_object_mut) {
            let client = ensure_child_object(section, "Client");
            let login_settings = ensure_child_object(client, "LoginSettings");
            login_settings.insert(
                "AllowedRegions".into(),
                Value::String(ALL_ALLOWED_REGIONS.into()),
            );
            login_settings.insert(
                "AllowedLocales".into(),
                Value::String(ALL_ALLOWED_LOCALES.into()),
            );
        }
    }
}

fn apply_region_services(services: &mut Map<String, Value>, region: Region) {
    services.insert(
        "LastLoginRegion".into(),
        Value::String(region.code().into()),
    );
    services.insert(
        "LastLoginAddress".into(),
        Value::String(region.bgs_address().into()),
    );
    services.insert(
        "LastLoginTassadar".into(),
        Value::String(region.tassadar_host().into()),
    );
}

fn ensure_object(val: &mut Value) -> &mut Map<String, Value> {
    if !val.is_object() {
        *val = Value::Object(Map::new());
    }
    val.as_object_mut().unwrap()
}

fn ensure_child_object<'a>(
    parent: &'a mut Map<String, Value>,
    key: &str,
) -> &'a mut Map<String, Value> {
    let entry = parent
        .entry(key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    entry.as_object_mut().unwrap()
}

/// Reads `Battle.net.config` (or creates a clean root JSON object if absent), applies `mutator`,
/// creates a one-time `.switcher.bak` backup if needed, and atomically writes the updated file.
pub fn update_config_file<F>(path: &Path, mutator: F) -> Result<()>
where
    F: FnOnce(&mut Value),
{
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建配置目录失败: {}", parent.display()))?;
    }

    let mut root: Value = if path.exists() {
        // Keep one-time original backup before our first edit.
        let backup_path = path.with_extension("config.switcher.bak");
        if !backup_path.exists() {
            let _ = fs::copy(path, &backup_path);
        }

        let content = fs::read_to_string(path)
            .with_context(|| format!("读取 Battle.net.config 失败: {}", path.display()))?;
        serde_json::from_str(&content)
            .with_context(|| format!("解析 Battle.net.config JSON 失败: {}", path.display()))?
    } else {
        Value::Object(Map::new())
    };

    mutator(&mut root);

    let pretty = serde_json::to_string_pretty(&root).context("序列化 Battle.net.config 失败")?;
    write_atomic_with_retry(path, pretty.as_bytes())
}

fn write_atomic_with_retry(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp_path = path.with_extension("config.switcher.tmp");
    let mut last_err = None;

    for attempt in 0..8 {
        match fs::write(&tmp_path, bytes).and_then(|_| {
            // On Windows, `rename` fails if destination exists; use replace-safe remove+rename or direct write fallback.
            if path.exists() {
                if let Err(_) = fs::rename(&tmp_path, path) {
                    // Fallback: copy directly into target and remove tmp
                    fs::write(path, bytes)?;
                    let _ = fs::remove_file(&tmp_path);
                }
            } else {
                fs::rename(&tmp_path, path)?;
            }
            Ok(())
        }) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                thread::sleep(Duration::from_millis(60 * (attempt + 1)));
            }
        }
    }

    Err(anyhow::anyhow!(
        "写入 {} 失败 (多次重试后仍被占用): {}",
        path.display(),
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preserves_unrelated_fields_and_updates_install_sections() {
        let mut cfg = json!({
            "Client": {
                "AutoLogin": "false",
                "SingleInstance": "true",
                "SavedAccountNames": "old@example.com",
                "GaClientId": "KEEP-ME",
                "LoginSettings": {
                    "AllowedRegions": "CN",
                    "AllowedLocales": "zhCN"
                }
            },
            "Services": {
                "LastLoginRegion": "CN",
                "LastLoginAddress": "cn.actual.battlenet.com.cn",
                "LastLoginTassadar": "account.battlenet.com.cn"
            },
            "0123456789abcdef": {
                "Path": "C:\\Program Files (x86)\\Battle.net",
                "Client": {
                    "Language": "zhCN",
                    "LoginSettings": {
                        "AllowedRegions": "CN",
                        "AllowedLocales": "zhCN"
                    }
                },
                "Services": {
                    "LastLoginRegion": "CN"
                }
            },
            "Games": {
                "hs_beta": { "ServerUid": "hs_beta" }
            }
        });

        apply_account_launch_to_json(&mut cfg, Region::Kr, "asia@example.com");

        assert_eq!(cfg["Client"]["SingleInstance"], "false");
        assert_eq!(cfg["Client"]["AutoLogin"], "true");
        assert_eq!(cfg["Client"]["AutoLoginCN"], "true");
        assert_eq!(cfg["Client"]["SavedAccountNames"], "asia@example.com");
        assert_eq!(cfg["Client"]["GaClientId"], "KEEP-ME");
        assert_eq!(cfg["Client"]["LoginSettings"]["AllowedRegions"], ALL_ALLOWED_REGIONS);
        assert_eq!(cfg["Services"]["LastLoginRegion"], "KR");
        assert_eq!(cfg["Services"]["LastLoginAddress"], "kr.actual.battle.net");
        assert_eq!(cfg["Services"]["LastLoginTassadar"], "account.battle.net");

        // Install-path section updated while keeping Language & Path
        assert_eq!(
            cfg["0123456789abcdef"]["Path"],
            "C:\\Program Files (x86)\\Battle.net"
        );
        assert_eq!(cfg["0123456789abcdef"]["Client"]["Language"], "zhCN");
        assert_eq!(
            cfg["0123456789abcdef"]["Client"]["LoginSettings"]["AllowedRegions"],
            ALL_ALLOWED_REGIONS
        );
        assert_eq!(cfg["0123456789abcdef"]["Services"]["LastLoginRegion"], "KR");
        assert_eq!(
            cfg["0123456789abcdef"]["Services"]["LastLoginAddress"],
            "kr.actual.battle.net"
        );
        assert_eq!(cfg["Games"]["hs_beta"]["ServerUid"], "hs_beta");

        let parsed = parse_live_state(&cfg);
        assert_eq!(parsed.last_login_region, Some(Region::Kr));
        assert_eq!(parsed.primary_account_name.as_deref(), Some("asia@example.com"));
        assert_eq!(parsed.single_instance, Some(false));
    }

    #[test]
    fn round_trip_config_file_update_creates_backup_and_writes_strings() {
        let dir = std::env::temp_dir().join(format!("bnet_cfg_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("Battle.net.config");
        fs::write(
            &cfg_path,
            r#"{"Client":{"SingleInstance":"true","GaClientId":"ID-1"},"Services":{"LastLoginRegion":"CN"}}"#,
        )
        .unwrap();

        update_config_file(&cfg_path, |root| {
            apply_account_launch_to_json(root, Region::Us, "us_user@example.com");
        })
        .unwrap();

        assert!(cfg_path.with_extension("config.switcher.bak").exists());
        let live = read_live_state(&cfg_path).unwrap();
        assert_eq!(live.last_login_region, Some(Region::Us));
        assert_eq!(live.primary_account_name.as_deref(), Some("us_user@example.com"));
        assert_eq!(live.single_instance, Some(false));
        assert_eq!(live.auto_login, Some(true));
        assert_eq!(live.auto_login_cn, Some(true));

        let _ = fs::remove_dir_all(&dir);
    }
}
