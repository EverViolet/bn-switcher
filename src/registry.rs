use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::PathBuf;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_BINARY};
use winreg::{RegKey, RegValue};

/// Registry key where Battle.net stores DPAPI-protected UnifiedAuth tokens.
/// Verified directly from `battle.net.dll` (`0x10265de3`, `0x10266090`, `0x10266366`).
pub const UNIFIED_AUTH_SUBKEY: &str = r"Software\Blizzard Entertainment\Battle.net\UnifiedAuth";

/// Reads a single DPAPI-encrypted `REG_BINARY` UnifiedAuth blob by value name (e.g. `"A1B2C3D4"`).
pub fn read_unified_auth_token(value_name: &str) -> Result<Option<Vec<u8>>> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = match hkcu.open_subkey_with_flags(UNIFIED_AUTH_SUBKEY, KEY_READ) {
        Ok(k) => k,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("打开 UnifiedAuth 注册表项失败"),
    };

    match key.get_raw_value(value_name) {
        Ok(val) if !val.bytes.is_empty() => Ok(Some(val.bytes)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("读取 UnifiedAuth\\{} 失败", value_name)),
    }
}

/// Lists all current `UnifiedAuth` registry entries (`value_name -> raw DPAPI bytes`).
pub fn list_unified_auth_tokens() -> Result<BTreeMap<String, Vec<u8>>> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut map = BTreeMap::new();
    let key = match hkcu.open_subkey_with_flags(UNIFIED_AUTH_SUBKEY, KEY_READ) {
        Ok(k) => k,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(map),
        Err(e) => return Err(e).context("枚举 UnifiedAuth 注册表项失败"),
    };

    for item in key.enum_values() {
        if let Ok((name, val)) = item {
            if !val.bytes.is_empty() {
                map.insert(name, val.bytes);
            }
        }
    }
    Ok(map)
}

/// Restores a previously captured opaque DPAPI-protected `REG_BINARY` blob into `UnifiedAuth`.
pub fn write_unified_auth_token(value_name: &str, bytes: &[u8]) -> Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey(UNIFIED_AUTH_SUBKEY)
        .context("创建/打开 UnifiedAuth 注册表项失败")?;
    let val = RegValue {
        bytes: bytes.to_vec(),
        vtype: REG_BINARY,
    };
    key.set_raw_value(value_name, &val)
        .with_context(|| format!("写入 UnifiedAuth\\{} 失败", value_name))
}

/// Deletes a single value from `UnifiedAuth` (used only when forcing a clean re-login for a specific account).
pub fn delete_unified_auth_token(value_name: &str) -> Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = match hkcu.open_subkey_with_flags(UNIFIED_AUTH_SUBKEY, KEY_WRITE) {
        Ok(k) => k,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context("打开 UnifiedAuth 注册表项以删除值失败"),
    };
    match key.delete_value(value_name) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("删除 UnifiedAuth\\{} 失败", value_name)),
    }
}

/// Auto-discovers `Battle.net.exe` from Windows Uninstall registry keys, `Battle.net.config`, and common paths.
pub fn discover_bnet_exe(config_install_paths: &[String]) -> Option<PathBuf> {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let uninstall_keys = [
        r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\Battle.net",
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Battle.net",
    ];

    for subkey in uninstall_keys {
        if let Ok(k) = hklm.open_subkey_with_flags(subkey, KEY_READ) {
            if let Ok(loc) = k.get_value::<String, _>("InstallLocation") {
                let exe = PathBuf::from(loc.trim()).join("Battle.net.exe");
                if exe.is_file() {
                    return Some(exe);
                }
            }
            if let Ok(icon) = k.get_value::<String, _>("DisplayIcon") {
                let cleaned = icon
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_matches('"');
                let exe = PathBuf::from(cleaned);
                if exe.is_file() {
                    return Some(exe);
                }
            }
        }
    }

    for dir in config_install_paths {
        let exe = PathBuf::from(dir).join("Battle.net.exe");
        if exe.is_file() {
            return Some(exe);
        }
    }

    for env_key in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(base) = std::env::var_os(env_key) {
            let exe = PathBuf::from(base).join("Battle.net").join("Battle.net.exe");
            if exe.is_file() {
                return Some(exe);
            }
        }
    }

    let fallbacks = [
        r"C:\Program Files (x86)\Battle.net\Battle.net.exe",
        r"C:\Program Files\Battle.net\Battle.net.exe",
        r"D:\Battle.net\Battle.net.exe",
        r"D:\Program Files (x86)\Battle.net\Battle.net.exe",
        r"E:\Battle.net\Battle.net.exe",
    ];
    for p in fallbacks {
        let exe = PathBuf::from(p);
        if exe.is_file() {
            return Some(exe);
        }
    }

    None
}
