use anyhow::{Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::region::Region;

/// Persisted account profile.
///
/// The token blob stored in `token_blob_b64` is the exact Windows DPAPI-protected `REG_BINARY`
/// ciphertext produced by Battle.net itself; this application never decrypts or handles plaintext
/// passwords or tokens.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountProfile {
    pub id: String,
    pub display_name: String,
    pub account_name: String,
    pub region: Region,
    pub auth_key_hash: String,
    pub token_blob_b64: String,
    #[serde(default)]
    pub battle_tag: Option<String>,
    #[serde(default)]
    pub entity_id: Option<String>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub pinned: bool,
    pub created_at: String,
    #[serde(default)]
    pub last_used_at: Option<String>,
    #[serde(default)]
    pub token_updated_at: Option<String>,
}

impl AccountProfile {
    pub fn new(
        display_name: String,
        account_name: String,
        region: Region,
        auth_key_hash: String,
        token_blob: &[u8],
        entity_id: Option<String>,
        battle_tag: Option<String>,
    ) -> Self {
        let now = now_string();
        Self {
            id: Uuid::new_v4().to_string(),
            display_name,
            account_name,
            region,
            auth_key_hash,
            token_blob_b64: BASE64.encode(token_blob),
            battle_tag,
            entity_id,
            note: String::new(),
            pinned: false,
            created_at: now.clone(),
            last_used_at: None,
            token_updated_at: Some(now),
        }
    }

    /// Returns true if `display_name` is still the auto-generated fallback `<prefix> (<REGION>)`.
    pub fn is_using_fallback_display_name(&self) -> bool {
        self.display_name.trim() == default_display_name(&self.account_name, self.region)
    }

    /// Records the discovered BattleTag (`Name#1234`) and upgrades `display_name` automatically
    /// if the user has not customized it.
    pub fn apply_battle_tag(&mut self, tag: &str) -> bool {
        let clean = tag.trim();
        if clean.is_empty() {
            return false;
        }
        let mut changed = false;
        if self.battle_tag.as_deref() != Some(clean) {
            self.battle_tag = Some(clean.to_string());
            changed = true;
        }
        if self.is_using_fallback_display_name() && self.display_name != clean {
            self.display_name = clean.to_string();
            changed = true;
        }
        changed
    }

    pub fn token_bytes(&self) -> Result<Vec<u8>> {
        BASE64
            .decode(self.token_blob_b64.trim())
            .with_context(|| format!("解码账号 {} 的令牌数据失败", self.display_name))
    }

    pub fn set_token_bytes(&mut self, bytes: &[u8]) {
        self.token_blob_b64 = BASE64.encode(bytes);
        self.token_updated_at = Some(now_string());
    }

    pub fn has_token(&self) -> bool {
        !self.token_blob_b64.trim().is_empty()
    }

    pub fn masked_account_name(&self) -> String {
        mask_account_identifier(&self.account_name)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub bnet_exe_path: Option<String>,
    #[serde(default = "default_batch_timeout")]
    pub multi_launch_wait_secs: u64,
    #[serde(default)]
    pub force_setregion_arg: bool,
    #[serde(default = "default_true")]
    pub auto_sync_tokens: bool,
    #[serde(default)]
    pub isolate_game_dirs_by_region: bool,
}

fn default_batch_timeout() -> u64 {
    8
}

fn default_true() -> bool {
    true
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            bnet_exe_path: None,
            multi_launch_wait_secs: default_batch_timeout(),
            force_setregion_arg: false,
            auto_sync_tokens: true,
            isolate_game_dirs_by_region: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VaultData {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub settings: AppSettings,
    #[serde(default)]
    pub active_game_dir_region: Option<Region>,
    #[serde(default)]
    pub pending_game_dir_apply: bool,
    #[serde(default)]
    pub accounts: Vec<AccountProfile>,
}

fn default_schema_version() -> u32 {
    1
}

impl VaultData {
    /// Finds an existing account matching `(region, account_name)` case-insensitively.
    pub fn find_by_region_and_account_mut(
        &mut self,
        region: Region,
        account_name: &str,
    ) -> Option<&mut AccountProfile> {
        let target = account_name.trim().to_ascii_lowercase();
        self.accounts
            .iter_mut()
            .find(|a| a.region == region && a.account_name.trim().to_ascii_lowercase() == target)
    }

    pub fn find_by_id(&self, id: &str) -> Option<&AccountProfile> {
        self.accounts.iter().find(|a| a.id == id)
    }

    pub fn find_by_id_mut(&mut self, id: &str) -> Option<&mut AccountProfile> {
        self.accounts.iter_mut().find(|a| a.id == id)
    }

    /// Upserts an account profile by `(region, account_name)`, returning `(profile_id, was_updated)`.
    pub fn upsert_account(
        &mut self,
        display_name: Option<String>,
        account_name: String,
        region: Region,
        auth_key_hash: String,
        token_blob: &[u8],
        entity_id: Option<String>,
        battle_tag: Option<String>,
    ) -> (String, bool) {
        let clean_account = account_name.trim().to_string();
        let clean_tag = battle_tag
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if let Some(existing) = self.find_by_region_and_account_mut(region, &clean_account) {
            existing.auth_key_hash = auth_key_hash;
            existing.set_token_bytes(token_blob);
            if let Some(dn) = display_name {
                if !dn.trim().is_empty() {
                    existing.display_name = dn.trim().to_string();
                }
            }
            if entity_id.is_some() {
                existing.entity_id = entity_id;
            }
            if let Some(ref tag) = clean_tag {
                existing.apply_battle_tag(tag);
            }
            return (existing.id.clone(), true);
        }

        let name = display_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| clean_tag.clone())
            .unwrap_or_else(|| default_display_name(&clean_account, region));
        let profile = AccountProfile::new(
            name,
            clean_account,
            region,
            auth_key_hash,
            token_blob,
            entity_id,
            clean_tag,
        );
        let id = profile.id.clone();
        self.accounts.push(profile);
        (id, false)
    }
}

pub fn default_vault_dir() -> Result<PathBuf> {
    let appdata = std::env::var_os("APPDATA")
        .context("未能读取 APPDATA 环境变量")?;
    Ok(PathBuf::from(appdata).join("BnetAccountSwitcher"))
}

pub fn default_vault_path() -> Result<PathBuf> {
    Ok(default_vault_dir()?.join("vault.json"))
}

pub fn load_vault(path: &Path) -> Result<VaultData> {
    if !path.exists() {
        return Ok(VaultData {
            schema_version: 1,
            ..Default::default()
        });
    }
    let text = fs::read_to_string(path)
        .with_context(|| format!("读取账号仓库失败: {}", path.display()))?;
    let vault: VaultData = serde_json::from_str(&text)
        .with_context(|| format!("解析账号仓库失败: {}", path.display()))?;
    Ok(vault)
}

pub fn save_vault(path: &Path, vault: &VaultData) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建仓库目录失败: {}", parent.display()))?;
    }
    if path.exists() {
        let bak = path.with_extension("json.bak");
        let _ = fs::copy(path, bak);
    }
    let json = serde_json::to_string_pretty(vault).context("序列化账号仓库失败")?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json.as_bytes())
        .with_context(|| format!("写入临时仓库文件失败: {}", tmp.display()))?;
    if fs::rename(&tmp, path).is_err() {
        fs::write(path, json.as_bytes())
            .with_context(|| format!("保存账号仓库失败: {}", path.display()))?;
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

pub fn now_string() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

pub fn default_display_name(account_name: &str, region: Region) -> String {
    let prefix = account_name.split('@').next().unwrap_or(account_name);
    if prefix.is_empty() {
        format!("{}账号", region.short_zh())
    } else {
        format!("{} ({})", prefix, region.code())
    }
}

pub fn mask_account_identifier(s: &str) -> String {
    let trimmed = s.trim();
    if let Some((user, domain)) = trimmed.split_once('@') {
        let chars: Vec<char> = user.chars().collect();
        let masked_user = match chars.len() {
            0 => String::new(),
            1 => "*".into(),
            2 => format!("{}*", chars[0]),
            3..=5 => format!("{}***{}", chars[0], chars[chars.len() - 1]),
            _ => format!(
                "{}{}***{}{}",
                chars[0],
                chars[1],
                chars[chars.len() - 2],
                chars[chars.len() - 1]
            ),
        };
        format!("{}@{}", masked_user, domain)
    } else {
        let chars: Vec<char> = trimmed.chars().collect();
        if chars.len() <= 4 {
            "****".into()
        } else {
            format!(
                "{}{}****{}{}",
                chars[0],
                chars[1],
                chars[chars.len() - 2],
                chars[chars.len() - 1]
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_deduplicates_same_region_and_email_but_separates_cross_region() {
        let mut vault = VaultData::default();
        let (id_cn, upd1) = vault.upsert_account(
            Some("国服主号".into()),
            "player@example.com".into(),
            Region::Cn,
            "11111111".into(),
            b"cn-dpapi-v1",
            None,
            None,
        );
        assert!(!upd1);
        assert_eq!(vault.accounts.len(), 1);

        // Same email on KR must remain a distinct profile!
        let (id_kr, upd2) = vault.upsert_account(
            Some("亚服主号".into()),
            "player@example.com".into(),
            Region::Kr,
            "11111111".into(),
            b"kr-dpapi-v1",
            None,
            Some("GlobalTag#1234".into()),
        );
        assert!(!upd2);
        assert_ne!(id_cn, id_kr);
        assert_eq!(vault.accounts.len(), 2);

        // Re-capturing CN email updates token in place without overwriting custom display name
        let (id_cn2, upd3) = vault.upsert_account(
            None,
            "PLAYER@example.com".into(),
            Region::Cn,
            "11111111".into(),
            b"cn-dpapi-v2",
            Some("1:0:abc".into()),
            Some("CnTag#5678".into()),
        );
        assert!(upd3);
        assert_eq!(id_cn, id_cn2);
        assert_eq!(vault.accounts.len(), 2);
        let cn = vault.find_by_id(&id_cn).unwrap();
        assert_eq!(cn.display_name, "国服主号");
        assert_eq!(cn.battle_tag.as_deref(), Some("CnTag#5678"));
        assert_eq!(cn.token_bytes().unwrap(), b"cn-dpapi-v2");
        assert_eq!(vault.find_by_id(&id_kr).unwrap().token_bytes().unwrap(), b"kr-dpapi-v1");
    }

    #[test]
    fn defaults_display_name_to_battle_tag_and_upgrades_fallback() {
        let mut vault = VaultData::default();
        // Direct BattleTag on creation
        let (id1, _) = vault.upsert_account(
            None,
            "alice@example.com".into(),
            Region::Cn,
            "AAAAAAAA".into(),
            b"tok1",
            None,
            Some("Alice#1234".into()),
        );
        assert_eq!(vault.find_by_id(&id1).unwrap().display_name, "Alice#1234");

        // Fallback name created first, then upgraded once BattleTag becomes available
        let (id2, _) = vault.upsert_account(
            None,
            "bob@example.com".into(),
            Region::Kr,
            "BBBBBBBB".into(),
            b"tok2",
            None,
            None,
        );
        assert_eq!(vault.find_by_id(&id2).unwrap().display_name, "bob (KR)");
        assert!(vault.find_by_id_mut(&id2).unwrap().apply_battle_tag("Bob#5678"));
        assert_eq!(vault.find_by_id(&id2).unwrap().display_name, "Bob#5678");
    }

    #[test]
    fn mask_account_hides_middle() {
        assert_eq!(mask_account_identifier("abcdefg@example.com"), "ab***fg@example.com");
        assert_eq!(mask_account_identifier("13800138000"), "13****00");
    }
}
