use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use windows_sys::Win32::Storage::FileSystem::{
    MoveFileExW, SetFileAttributesW, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN,
    FILE_ATTRIBUTE_NORMAL, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};

use crate::region::Region;

/// Summary of one game installation stored in `C:\ProgramData\Battle.net\Agent\product.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameInstallEntry {
    pub uid: String,
    pub product_code: String,
    pub install_path: String,
    pub play_region: String,
    pub version: String,
    pub shared_subpath: String,
}

impl GameInstallEntry {
    /// Returns true for Blizzard's internal runtime entries (`agent`, `battle.net`)
    /// rather than user-installed games.
    pub fn is_system_product(&self) -> bool {
        is_system_uid(&self.uid)
    }

    /// Friendly Chinese display name for well-known Battle.net product UIDs.
    pub fn display_title(&self) -> String {
        match self.uid.to_ascii_lowercase().as_str() {
            "prometheus" | "pro" => "守望先锋 (Overwatch)".into(),
            "hs_beta" | "hsb" => "炉石传说 (Hearthstone)".into(),
            "wow" => "魔兽世界 (WoW 正式服)".into(),
            "wow_classic" => "魔兽世界 怀旧服".into(),
            "wow_classic_era" => "魔兽世界 经典旧世".into(),
            "wow_classic_titan" => "魔兽世界 怀旧服 (Titan)".into(),
            "s2" => "星际争霸 II (国际服)".into(),
            "s2_cn" => "星际争霸 II (国服)".into(),
            "s1" => "星际争霸 重制版".into(),
            "w3" => "魔兽争霸 III 重制版".into(),
            "diablo3" | "d3" => "暗黑破坏神 III (国际服)".into(),
            "d3cn" => "暗黑破坏神 III (国服)".into(),
            "fenris" | "fen" => "暗黑破坏神 IV".into(),
            "osi" | "osic" => "暗黑破坏神 II 重制版".into(),
            "heroes" | "hero" => "风暴英雄".into(),
            "anbs" | "anbs_cn" => "暗黑破坏神：不朽".into(),
            _ => self.uid.clone(),
        }
    }
}

pub fn is_system_uid(uid: &str) -> bool {
    uid.eq_ignore_ascii_case("agent") || uid.eq_ignore_ascii_case("battle.net")
}

/// Returns `%PROGRAMDATA%\Battle.net\Agent\product.db`.
pub fn default_product_db_path() -> PathBuf {
    let program_data = std::env::var_os("PROGRAMDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    program_data
        .join("Battle.net")
        .join("Agent")
        .join("product.db")
}

/// Returns `%APPDATA%\BnetAccountSwitcher\region_dbs`.
pub fn default_region_db_dir() -> Result<PathBuf> {
    Ok(crate::storage::default_vault_dir()?.join("region_dbs"))
}

pub fn region_snapshot_path(region_db_dir: &Path, region: Region) -> PathBuf {
    region_db_dir.join(format!("{}.product.db", region.code()))
}

pub fn original_backup_path(region_db_dir: &Path) -> PathBuf {
    region_db_dir.join("original.product.db.bak")
}

// ============================================================================
// Lossless Protobuf Wire-Format Reader & Rebuilder
// ============================================================================

#[derive(Debug, Clone)]
struct RawField<'a> {
    field_number: u32,
    wire_type: u8,
    /// Exact original bytes including tag + payload (so unknown fields survive verbatim).
    raw_with_tag: &'a [u8],
    /// For wire_type == 2 (length-delimited), the inner payload slice without tag or length prefix.
    length_delimited_payload: Option<&'a [u8]>,
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut val: u64 = 0;
    let mut shift = 0u32;
    while *pos < buf.len() {
        let b = buf[*pos];
        *pos += 1;
        val |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(val);
        }
        shift += 7;
        if shift >= 64 {
            bail!("protobuf varint 溢出");
        }
    }
    bail!("protobuf varint 被截断")
}

fn write_varint(out: &mut Vec<u8>, mut val: u64) {
    loop {
        let mut byte = (val & 0x7f) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
            out.push(byte);
        } else {
            out.push(byte);
            break;
        }
    }
}

fn encode_length_delimited(out: &mut Vec<u8>, field_number: u32, payload: &[u8]) {
    let tag = ((field_number as u64) << 3) | 2;
    write_varint(out, tag);
    write_varint(out, payload.len() as u64);
    out.extend_from_slice(payload);
}

fn parse_raw_fields(buf: &[u8]) -> Result<Vec<RawField<'_>>> {
    let mut fields = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let start = pos;
        let tag = read_varint(buf, &mut pos)?;
        let field_number = (tag >> 3) as u32;
        let wire_type = (tag & 0x07) as u8;
        if field_number == 0 {
            bail!("非法的 protobuf 字段编号 0");
        }

        let payload = match wire_type {
            0 => {
                let _ = read_varint(buf, &mut pos)?;
                None
            }
            1 => {
                if pos + 8 > buf.len() {
                    bail!("protobuf 64-bit 字段越界");
                }
                pos += 8;
                None
            }
            2 => {
                let len = read_varint(buf, &mut pos)? as usize;
                if pos + len > buf.len() {
                    bail!("protobuf length-delimited 字段越界");
                }
                let slice = &buf[pos..pos + len];
                pos += len;
                Some(slice)
            }
            5 => {
                if pos + 4 > buf.len() {
                    bail!("protobuf 32-bit 字段越界");
                }
                pos += 4;
                None
            }
            other => bail!("不支持的 protobuf wire type: {}", other),
        };

        fields.push(RawField {
            field_number,
            wire_type,
            raw_with_tag: &buf[start..pos],
            length_delimited_payload: payload,
        });
    }
    Ok(fields)
}

fn payload_as_utf8(field: &RawField<'_>) -> Option<String> {
    let bytes = field.length_delimited_payload?;
    std::str::from_utf8(bytes).ok().map(ToString::to_string)
}

fn extract_product_uid(product_msg: &[u8]) -> Option<String> {
    let fields = parse_raw_fields(product_msg).ok()?;
    fields
        .iter()
        .find(|f| f.field_number == 1 && f.wire_type == 2)
        .and_then(payload_as_utf8)
}

fn parse_product_install(product_msg: &[u8]) -> Option<GameInstallEntry> {
    let fields = parse_raw_fields(product_msg).ok()?;
    let mut uid = String::new();
    let mut product_code = String::new();
    let mut install_path = String::new();
    let mut play_region = String::new();
    let mut shared_subpath = String::new();
    let mut version = String::new();

    for f in &fields {
        match (f.field_number, f.wire_type) {
            (1, 2) => {
                if let Some(s) = payload_as_utf8(f) {
                    uid = s;
                }
            }
            (2, 2) => {
                if let Some(s) = payload_as_utf8(f) {
                    product_code = s;
                }
            }
            (3, 2) => {
                if let Some(sub) = f.length_delimited_payload {
                    if let Ok(settings_fields) = parse_raw_fields(sub) {
                        for sf in &settings_fields {
                            match (sf.field_number, sf.wire_type) {
                                (1, 2) => {
                                    if let Some(s) = payload_as_utf8(sf) {
                                        install_path = s;
                                    }
                                }
                                (2, 2) => {
                                    if let Some(s) = payload_as_utf8(sf) {
                                        play_region = s;
                                    }
                                }
                                (13, 2) => {
                                    if let Some(s) = payload_as_utf8(sf) {
                                        shared_subpath = s;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            (4, 2) => {
                if let Some(sub) = f.length_delimited_payload {
                    if let Ok(state_fields) = parse_raw_fields(sub) {
                        if let Some(base_bytes) = state_fields
                            .iter()
                            .find(|sf| sf.field_number == 1 && sf.wire_type == 2)
                            .and_then(|sf| sf.length_delimited_payload)
                        {
                            if let Ok(base_fields) = parse_raw_fields(base_bytes) {
                                if let Some(v) = base_fields
                                    .iter()
                                    .find(|bf| bf.field_number == 7 && bf.wire_type == 2)
                                    .and_then(payload_as_utf8)
                                {
                                    version = v;
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if uid.is_empty() {
        return None;
    }

    Some(GameInstallEntry {
        uid,
        product_code,
        install_path,
        play_region,
        version,
        shared_subpath,
    })
}

/// Parses all `ProductInstall` entries from raw `product.db` bytes.
pub fn parse_products(db_bytes: &[u8]) -> Result<Vec<GameInstallEntry>> {
    let fields = parse_raw_fields(db_bytes).context("解析 product.db protobuf 结构失败")?;
    let mut entries = Vec::new();
    for f in fields {
        if f.field_number == 1 && f.wire_type == 2 {
            if let Some(payload) = f.length_delimited_payload {
                if let Some(entry) = parse_product_install(payload) {
                    entries.push(entry);
                }
            }
        }
    }
    Ok(entries)
}

/// Parses only user game entries (excluding `agent` and `battle.net`) from a `product.db` file.
pub fn read_games_from_file(path: &Path) -> Result<Vec<GameInstallEntry>> {
    let bytes = fs::read(path)
        .with_context(|| format!("读取 product.db 失败: {}", path.display()))?;
    let all = parse_products(&bytes)?;
    Ok(all
        .into_iter()
        .filter(|g| !g.is_system_product())
        .collect())
}

/// Merges the latest `agent` and `battle.net` system entries from `live_db` into `target_db`
/// while preserving all game entries and unknown top-level fields in `target_db` losslessly.
///
/// This guarantees Battle.net / Agent self-updates are never rolled back when switching back
/// to an older region's `product.db` snapshot.
pub fn merge_system_products(target_db: &[u8], live_db: &[u8]) -> Result<Vec<u8>> {
    let target_fields = parse_raw_fields(target_db).context("解析目标大区 product.db 失败")?;
    let live_fields = parse_raw_fields(live_db).context("解析当前 product.db 失败")?;

    let mut live_system: HashMap<String, &[u8]> = HashMap::new();
    for f in &live_fields {
        if f.field_number == 1 && f.wire_type == 2 {
            if let Some(payload) = f.length_delimited_payload {
                if let Some(uid) = extract_product_uid(payload) {
                    if is_system_uid(&uid) {
                        live_system.insert(uid.to_ascii_lowercase(), f.raw_with_tag);
                    }
                }
            }
        }
    }

    let mut out = Vec::with_capacity(target_db.len() + 256);
    let mut emitted_system: HashMap<String, bool> = HashMap::new();

    for f in &target_fields {
        if f.field_number == 1 && f.wire_type == 2 {
            if let Some(payload) = f.length_delimited_payload {
                if let Some(uid) = extract_product_uid(payload) {
                    let key = uid.to_ascii_lowercase();
                    if is_system_uid(&key) {
                        if let Some(live_raw) = live_system.get(&key) {
                            out.extend_from_slice(live_raw);
                        } else {
                            out.extend_from_slice(f.raw_with_tag);
                        }
                        emitted_system.insert(key, true);
                        continue;
                    }
                }
            }
        }
        out.extend_from_slice(f.raw_with_tag);
    }

    // Ensure any system entries present in live_db but absent from target_db are preserved.
    for key in ["agent", "battle.net"] {
        if !emitted_system.contains_key(key) {
            if let Some(live_raw) = live_system.get(key) {
                let mut prefix = Vec::with_capacity(live_raw.len() + out.len());
                prefix.extend_from_slice(live_raw);
                prefix.extend_from_slice(&out);
                out = prefix;
            }
        }
    }

    Ok(out)
}

/// Normalizes a Windows game path into Blizzard Agent's forward-slash convention (e.g. `D:/Overwatch`).
pub fn normalize_agent_install_path(input: &str) -> String {
    let mut s = input.trim().trim_matches('"').replace('\\', "/");
    while s.len() > 3 && s.ends_with('/') {
        s.pop();
    }
    s
}

/// Losslessly patches `UserSettings.install_path` (field 3 -> field 1) for `target_uid`
/// inside raw `product.db` protobuf bytes.
///
/// If `<new_install_path>\.product.db` exists on disk and contains a valid `ProductInstall`
/// entry for the same `target_uid`, imports that directory's full `ProductInstall` metadata
/// (ensuring `install_path` matches `new_install_path`) so version/branch/config keys stay
/// consistent with `<new_install_path>\.build.info`.
pub fn patch_product_install_path(
    db_bytes: &[u8],
    target_uid: &str,
    new_install_path: &str,
) -> Result<Vec<u8>> {
    let normalized = normalize_agent_install_path(new_install_path);
    if normalized.is_empty() {
        bail!("游戏安装目录不能为空");
    }

    // Check if target directory already has a matching `.product.db` sidecar created by Agent.
    let dir_product_entry = read_matching_dir_product_db(Path::new(&normalized), target_uid, &normalized);

    let root_fields = parse_raw_fields(db_bytes).context("解析 product.db 失败")?;
    let mut out = Vec::with_capacity(db_bytes.len() + normalized.len() + 256);
    let mut found = false;

    for f in &root_fields {
        if f.field_number == 1 && f.wire_type == 2 {
            if let Some(prod_payload) = f.length_delimited_payload {
                if let Some(uid) = extract_product_uid(prod_payload) {
                    if uid.eq_ignore_ascii_case(target_uid) {
                        let replacement = if let Some(ref imported) = dir_product_entry {
                            imported.clone()
                        } else {
                            patch_single_product(prod_payload, &normalized)?
                        };
                        encode_length_delimited(&mut out, 1, &replacement);
                        found = true;
                        continue;
                    }
                }
            }
        }
        out.extend_from_slice(f.raw_with_tag);
    }

    if !found {
        bail!("未在 product.db 中找到游戏条目: {}", target_uid);
    }

    Ok(out)
}

fn read_matching_dir_product_db(
    dir: &Path,
    target_uid: &str,
    normalized_path: &str,
) -> Option<Vec<u8>> {
    let sidecar = dir.join(".product.db");
    if !sidecar.is_file() {
        return None;
    }
    let bytes = fs::read(&sidecar).ok()?;
    let uid = extract_product_uid(&bytes)?;
    if !uid.eq_ignore_ascii_case(target_uid) {
        return None;
    }
    patch_single_product(&bytes, normalized_path).ok()
}

fn patch_single_product(prod_payload: &[u8], normalized_path: &str) -> Result<Vec<u8>> {
    let fields = parse_raw_fields(prod_payload)?;
    let mut out = Vec::with_capacity(prod_payload.len() + normalized_path.len());
    let mut settings_patched = false;

    for f in &fields {
        if f.field_number == 3 && f.wire_type == 2 {
            if let Some(settings_payload) = f.length_delimited_payload {
                let patched_settings = patch_user_settings(settings_payload, normalized_path)?;
                encode_length_delimited(&mut out, 3, &patched_settings);
                settings_patched = true;
                continue;
            }
        }
        out.extend_from_slice(f.raw_with_tag);
    }

    if !settings_patched {
        let mut settings_buf = Vec::new();
        encode_length_delimited(&mut settings_buf, 1, normalized_path.as_bytes());
        encode_length_delimited(&mut out, 3, &settings_buf);
    }

    Ok(out)
}

fn patch_user_settings(settings_payload: &[u8], normalized_path: &str) -> Result<Vec<u8>> {
    let fields = parse_raw_fields(settings_payload)?;
    let mut out = Vec::with_capacity(settings_payload.len() + normalized_path.len());
    let mut replaced = false;

    for f in &fields {
        if f.field_number == 1 && f.wire_type == 2 {
            encode_length_delimited(&mut out, 1, normalized_path.as_bytes());
            replaced = true;
        } else {
            out.extend_from_slice(f.raw_with_tag);
        }
    }

    if !replaced {
        let mut prefix = Vec::with_capacity(out.len() + normalized_path.len() + 8);
        encode_length_delimited(&mut prefix, 1, normalized_path.as_bytes());
        prefix.extend_from_slice(&out);
        out = prefix;
    }

    Ok(out)
}

// ============================================================================
// Hidden-File-Safe Atomic Replacement & Per-Region Snapshot Lifecycle
// ============================================================================

fn to_wide_null(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Atomically replaces `target_path` even when it carries `FILE_ATTRIBUTE_HIDDEN`
/// (which causes plain `std::fs::write` / `CreateFileW(CREATE_ALWAYS)` to fail with
/// `ERROR_ACCESS_DENIED` on Windows), and optionally restores the Hidden attribute.
pub fn write_atomic_hidden_safe(
    target_path: &Path,
    bytes: &[u8],
    preserve_hidden: bool,
) -> Result<()> {
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建目录失败: {}", parent.display()))?;
    }

    let tmp_path = target_path.with_extension(format!(
        "db.switcher.{}.tmp",
        std::process::id()
    ));
    let mut last_err: Option<String> = None;

    for attempt in 0..8 {
        if let Err(e) = fs::write(&tmp_path, bytes) {
            last_err = Some(e.to_string());
            thread::sleep(Duration::from_millis(60 * (attempt + 1)));
            continue;
        }

        let src_w = to_wide_null(&tmp_path);
        let dst_w = to_wide_null(target_path);

        // Clear read-only/hidden before replace as extra safety if destination exists.
        if target_path.exists() {
            unsafe {
                SetFileAttributesW(dst_w.as_ptr(), FILE_ATTRIBUTE_NORMAL);
            }
        }

        let moved = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };

        if moved != 0 {
            if preserve_hidden {
                unsafe {
                    SetFileAttributesW(
                        dst_w.as_ptr(),
                        FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_ARCHIVE,
                    );
                }
            }
            return Ok(());
        }

        let err = std::io::Error::last_os_error();
        last_err = Some(err.to_string());
        let _ = fs::remove_file(&tmp_path);
        thread::sleep(Duration::from_millis(80 * (attempt + 1)));
    }

    bail!(
        "替换 {} 失败（多次重试后仍被占用）: {}",
        target_path.display(),
        last_err.unwrap_or_default()
    )
}

/// Creates a one-time backup of the user's original `product.db` before any region switch.
pub fn ensure_original_backup(live_db_path: &Path, region_db_dir: &Path) -> Result<()> {
    if !live_db_path.is_file() {
        return Ok(());
    }
    fs::create_dir_all(region_db_dir)
        .with_context(|| format!("创建大区目录配置文件夹失败: {}", region_db_dir.display()))?;
    let bak = original_backup_path(region_db_dir);
    if !bak.exists() {
        fs::copy(live_db_path, &bak).with_context(|| {
            format!(
                "创建原始 product.db 备份失败: {} -> {}",
                live_db_path.display(),
                bak.display()
            )
        })?;
    }
    Ok(())
}

/// Refreshes each user game entry in `db_bytes` from its `<install_path>\.product.db` sidecar
/// when present on disk, so version/branch metadata matches the directory's latest `.build.info`.
pub fn refresh_games_from_dir_sidecars(db_bytes: &[u8]) -> Result<Vec<u8>> {
    let games = parse_products(db_bytes)?;
    let mut current = db_bytes.to_vec();
    for g in games {
        if g.is_system_product() || g.install_path.trim().is_empty() {
            continue;
        }
        if let Ok(updated) = patch_product_install_path(&current, &g.uid, &g.install_path) {
            current = updated;
        }
    }
    Ok(current)
}

/// Restores `original.product.db.bak` back to the live `product.db` (merging latest system versions).
/// Caller MUST ensure `Battle.net.exe` and `Agent.exe` are stopped.
pub fn restore_original_backup(live_db_path: &Path, region_db_dir: &Path) -> Result<()> {
    let bak = original_backup_path(region_db_dir);
    if !bak.is_file() {
        bail!("尚未找到原始 product.db 备份文件");
    }
    let bak_bytes = fs::read(&bak).context("读取原始 product.db 备份失败")?;
    let merged = if live_db_path.is_file() {
        let live_bytes = fs::read(live_db_path).context("读取当前 product.db 失败")?;
        merge_system_products(&bak_bytes, &live_bytes)?
    } else {
        bak_bytes
    };
    write_atomic_hidden_safe(live_db_path, &merged, true)
}

#[cfg(test)]
fn switch_region_product_db(
    live_db_path: &Path,
    region_db_dir: &Path,
    previous_region: Option<Region>,
    target_region: Region,
    save_previous: bool,
) -> Result<bool> {
    if !live_db_path.is_file() {
        return Ok(false);
    }

    ensure_original_backup(live_db_path, region_db_dir)?;
    let live_bytes = fs::read(live_db_path)
        .with_context(|| format!("读取当前 product.db 失败: {}", live_db_path.display()))?;
    let _ = parse_products(&live_bytes)?;

    if save_previous {
        if let Some(prev) = previous_region {
            if prev != target_region {
                let prev_snap = region_snapshot_path(region_db_dir, prev);
                write_atomic_hidden_safe(&prev_snap, &live_bytes, false)?;
            }
        }
    }

    let target_snap = region_snapshot_path(region_db_dir, target_region);
    if target_snap.is_file() {
        let target_bytes = fs::read(&target_snap)
            .with_context(|| format!("读取大区快照失败: {}", target_snap.display()))?;
        let merged = merge_system_products(&target_bytes, &live_bytes)?;
        write_atomic_hidden_safe(live_db_path, &merged, true)?;
        let _ = write_atomic_hidden_safe(&target_snap, &merged, false);
        Ok(true)
    } else {
        write_atomic_hidden_safe(&target_snap, &live_bytes, false)?;
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_product_entry(
        uid: &str,
        code: &str,
        install_path: &str,
        play_region: &str,
        version: &str,
        subpath: Option<&str>,
    ) -> Vec<u8> {
        let mut settings = Vec::new();
        encode_length_delimited(&mut settings, 1, install_path.as_bytes());
        encode_length_delimited(&mut settings, 2, play_region.as_bytes());
        // Include a varint field (field 3 = 2) to verify non-string fields survive intact
        write_varint(&mut settings, (3 << 3) | 0);
        write_varint(&mut settings, 2);
        if let Some(sp) = subpath {
            encode_length_delimited(&mut settings, 13, sp.as_bytes());
        }

        let mut base_state = Vec::new();
        encode_length_delimited(&mut base_state, 7, version.as_bytes());
        let mut cached_state = Vec::new();
        encode_length_delimited(&mut cached_state, 1, &base_state);

        let mut prod = Vec::new();
        encode_length_delimited(&mut prod, 1, uid.as_bytes());
        encode_length_delimited(&mut prod, 2, code.as_bytes());
        encode_length_delimited(&mut prod, 3, &settings);
        encode_length_delimited(&mut prod, 4, &cached_state);
        prod
    }

    fn build_db(entries: &[Vec<u8>], extra_trailing_field_7: Option<&str>) -> Vec<u8> {
        let mut db = Vec::new();
        for e in entries {
            encode_length_delimited(&mut db, 1, e);
        }
        if let Some(f7) = extra_trailing_field_7 {
            encode_length_delimited(&mut db, 7, f7.as_bytes());
        }
        db
    }

    #[test]
    fn parses_products_and_patches_install_path_losslessly() {
        let db = build_db(
            &[
                build_product_entry("agent", "agent", "C:/ProgramData/Battle.net/Agent", "cn", "2.42.1.9886", None),
                build_product_entry("battle.net", "bna", "D:/Battle.net", "cn", "2.54.1.18107", None),
                build_product_entry("prometheus", "pro", "D:/Overwatch", "cn", "2.26.0.0.155905", Some("_retail_")),
            ],
            Some("prometheus"),
        );

        let parsed = parse_products(&db).unwrap();
        assert_eq!(parsed.len(), 3);
        assert!(parsed[0].is_system_product());
        assert!(parsed[1].is_system_product());
        assert!(!parsed[2].is_system_product());
        assert_eq!(parsed[2].uid, "prometheus");
        assert_eq!(parsed[2].install_path, "D:/Overwatch");
        assert_eq!(parsed[2].shared_subpath, "_retail_");
        assert_eq!(parsed[2].version, "2.26.0.0.155905");

        let patched = patch_product_install_path(&db, "prometheus", r"E:\Games\Overwatch_KR\").unwrap();
        let after = parse_products(&patched).unwrap();
        assert_eq!(after.len(), 3);
        assert_eq!(after[2].install_path, "E:/Games/Overwatch_KR");
        assert_eq!(after[2].play_region, "cn");
        assert_eq!(after[2].shared_subpath, "_retail_");
        assert_eq!(after[2].version, "2.26.0.0.155905");
        // Verify trailing unknown field 7 survived
        let root_fields = parse_raw_fields(&patched).unwrap();
        assert!(root_fields.iter().any(|f| f.field_number == 7 && payload_as_utf8(f).as_deref() == Some("prometheus")));
    }

    #[test]
    fn merge_system_products_upgrades_bnet_and_agent_without_touching_region_games() {
        let old_kr_snapshot = build_db(
            &[
                build_product_entry("agent", "agent", "C:/ProgramData/Battle.net/Agent", "kr", "2.40.0.9000", None),
                build_product_entry("battle.net", "bna", "D:/Battle.net", "kr", "2.50.0.17000", None),
                build_product_entry("prometheus", "pro", "D:/Overwatch_KR", "kr", "2.26.0.0.155905", Some("_retail_")),
            ],
            None,
        );

        let newer_cn_live = build_db(
            &[
                build_product_entry("agent", "agent", "C:/ProgramData/Battle.net/Agent", "cn", "2.42.1.9886", None),
                build_product_entry("battle.net", "bna", "D:/Battle.net", "cn", "2.54.1.18107", None),
                build_product_entry("prometheus", "pro", "D:/Overwatch_CN", "cn", "2.26.0.0.155905", Some("_retail_")),
                build_product_entry("s2_cn", "s2c", "D:/StarCraft II", "cn", "5.0.17.98370", None),
            ],
            None,
        );

        let merged = merge_system_products(&old_kr_snapshot, &newer_cn_live).unwrap();
        let entries = parse_products(&merged).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].uid, "agent");
        assert_eq!(entries[0].version, "2.42.1.9886");
        assert_eq!(entries[1].uid, "battle.net");
        assert_eq!(entries[1].version, "2.54.1.18107");
        assert_eq!(entries[2].uid, "prometheus");
        assert_eq!(entries[2].install_path, "D:/Overwatch_KR");
    }

    #[test]
    fn atomic_replace_overwrites_hidden_file_and_switches_regions_end_to_end() {
        let root = std::env::temp_dir().join(format!("bnet_pdb_test_{}", uuid::Uuid::new_v4()));
        let live_path = root.join("Agent").join("product.db");
        let snap_dir = root.join("region_dbs");

        let cn_db = build_db(
            &[
                build_product_entry("agent", "agent", "C:/ProgramData/Battle.net/Agent", "cn", "2.42.1.9886", None),
                build_product_entry("battle.net", "bna", "D:/Battle.net", "cn", "2.54.1.18107", None),
                build_product_entry("prometheus", "pro", "D:/Overwatch_CN", "cn", "2.26.0.0.155905", Some("_retail_")),
            ],
            None,
        );

        // Create initial live product.db WITH Hidden attribute (matching real Windows Battle.net Agent)
        write_atomic_hidden_safe(&live_path, &cn_db, true).unwrap();

        // 1. Switch CN -> KR (first time: saves CN snapshot, seeds KR baseline)
        let swapped = switch_region_product_db(&live_path, &snap_dir, Some(Region::Cn), Region::Kr, true).unwrap();
        assert!(!swapped);
        assert!(original_backup_path(&snap_dir).is_file());
        assert!(region_snapshot_path(&snap_dir, Region::Cn).is_file());
        assert!(region_snapshot_path(&snap_dir, Region::Kr).is_file());

        // 2. Simulate user relocating Overwatch in KR Battle.net client to D:/Overwatch_KR
        let kr_modified = patch_product_install_path(&cn_db, "prometheus", "D:/Overwatch_KR").unwrap();
        write_atomic_hidden_safe(&live_path, &kr_modified, true).unwrap();

        // 3. Switch KR -> CN (saves KR snapshot with D:/Overwatch_KR, restores CN snapshot with D:/Overwatch_CN)
        let swapped_back = switch_region_product_db(&live_path, &snap_dir, Some(Region::Kr), Region::Cn, true).unwrap();
        assert!(swapped_back);
        let live_now = read_games_from_file(&live_path).unwrap();
        assert_eq!(live_now[0].install_path, "D:/Overwatch_CN");

        // 4. Switch CN -> KR again -> D:/Overwatch_KR comes back automatically!
        let swapped_kr = switch_region_product_db(&live_path, &snap_dir, Some(Region::Cn), Region::Kr, true).unwrap();
        assert!(swapped_kr);
        let live_kr = read_games_from_file(&live_path).unwrap();
        assert_eq!(live_kr[0].install_path, "D:/Overwatch_KR");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn patching_path_imports_matching_dir_dot_product_db_metadata() {
        let root = std::env::temp_dir().join(format!("bnet_sidecar_test_{}", uuid::Uuid::new_v4()));
        let kr_dir = root.join("Overwatch-KR");
        fs::create_dir_all(&kr_dir).unwrap();

        // Sidecar .product.db inside target folder has KR version & play_region
        let kr_sidecar = build_product_entry(
            "prometheus",
            "pro",
            "D:/OldCopyPath",
            "kr",
            "2.26.0.0.155905KB",
            Some("_retail_"),
        );
        fs::write(kr_dir.join(".product.db"), &kr_sidecar).unwrap();

        let cn_db = build_db(
            &[build_product_entry(
                "prometheus",
                "pro",
                "D:/Overwatch",
                "cn",
                "2.26.0.0.155905CN",
                Some("_retail_"),
            )],
            None,
        );

        let patched =
            patch_product_install_path(&cn_db, "prometheus", kr_dir.to_str().unwrap()).unwrap();
        let entries = parse_products(&patched).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].install_path, normalize_agent_install_path(kr_dir.to_str().unwrap()));
        assert_eq!(entries[0].play_region, "kr");
        assert_eq!(entries[0].version, "2.26.0.0.155905KB");

        let _ = fs::remove_dir_all(&root);
    }
}
