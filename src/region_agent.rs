use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::fs;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use crate::process;
use crate::product_db::{self, GameInstallEntry};
use crate::region::Region;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const AGENT_AUTOCLOSE_DELAY_SECS: u32 = 300;

/// Status & game inventory for one region's isolated Agent sandbox.
#[derive(Debug, Clone, Default)]
pub struct RegionAgentSummary {
    pub has_db: bool,
    pub has_pending_edit: bool,
    pub games: Vec<GameInstallEntry>,
    pub running_pid: Option<u32>,
    pub running_port: Option<u16>,
}

/// Information returned after ensuring a region's dedicated `Agent.exe` is alive and listening.
#[derive(Debug, Clone)]
pub struct RunningRegionAgent {
    pub pid: u32,
    pub port: u16,
    pub reused: bool,
}

/// Returns `%PROGRAMDATA%\Battle.net\Agent`.
pub fn default_system_agent_dir() -> PathBuf {
    let program_data = std::env::var_os("PROGRAMDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    program_data.join("Battle.net").join("Agent")
}

/// Returns `%PROGRAMDATA%\Battle.net\Agent\Agent.dat`.
pub fn system_agent_dat_path(system_agent_dir: &Path) -> PathBuf {
    system_agent_dir.join("Agent.dat")
}

/// Returns `%APPDATA%\BnetAccountSwitcher\region_agents`.
pub fn default_region_agents_dir() -> Result<PathBuf> {
    Ok(crate::storage::default_vault_dir()?.join("region_agents"))
}

pub fn region_sandbox_dir(region_agents_dir: &Path, region: Region) -> PathBuf {
    region_agents_dir.join(region.code())
}

pub fn region_product_db_path(region_agents_dir: &Path, region: Region) -> PathBuf {
    region_sandbox_dir(region_agents_dir, region).join("product.db")
}

pub fn region_pending_db_path(region_agents_dir: &Path, region: Region) -> PathBuf {
    region_sandbox_dir(region_agents_dir, region).join("product.db.pending")
}

pub fn region_agent_dat_path(region_agents_dir: &Path, region: Region) -> PathBuf {
    region_sandbox_dir(region_agents_dir, region).join("Agent.dat")
}

/// Deterministic preferred loopback port per region (falls back to OS-chosen free port if busy).
pub fn preferred_port_for_region(region: Region) -> u16 {
    match region {
        Region::Cn => 57911,
        Region::Kr => 57912,
        Region::Us => 57913,
        Region::Eu => 57914,
    }
}

/// Discovers the highest-build `Agent.<build>\Agent.exe` under `system_agent_dir`.
///
/// Blizzard's `Agent.exe` derives its root data directory (`product.db` & `Agent.dat`) from
/// `parent(dirname(GetModuleFileNameW()))`, so copying this standalone signed binary into
/// `<region_sandbox>\Agent.<build>\Agent.exe` isolates it cleanly without admin privileges.
pub fn find_latest_system_agent_exe(system_agent_dir: &Path) -> Result<(String, PathBuf)> {
    let entries = fs::read_dir(system_agent_dir).with_context(|| {
        format!(
            "读取系统战网 Agent 目录失败: {}",
            system_agent_dir.display()
        )
    })?;

    let mut best: Option<(u64, String, PathBuf)> = None;
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(ver_str) = name.strip_prefix("Agent.") else {
            continue;
        };
        let Ok(ver_num) = ver_str.parse::<u64>() else {
            continue;
        };
        let exe_path = entry.path().join("Agent.exe");
        if exe_path.is_file() {
            if best
                .as_ref()
                .map(|(best_ver, _, _)| ver_num > *best_ver)
                .unwrap_or(true)
            {
                best = Some((ver_num, name, exe_path));
            }
        }
    }

    best.map(|(_, dir_name, exe_path)| (dir_name, exe_path))
        .with_context(|| {
            format!(
                "未在 {} 下找到 Agent.<版本>\\Agent.exe，请先正常启动一次战网完成初始化",
                system_agent_dir.display()
            )
        })
}

/// Reads a port number from an `Agent.dat` file (plain ASCII decimal, e.g. `"57829"`).
pub fn read_agent_dat_port(dat_path: &Path) -> Option<u16> {
    let raw = fs::read_to_string(dat_path).ok()?;
    raw.trim().parse::<u16>().ok().filter(|&p| p > 0)
}

/// Writes an ASCII port number into an `Agent.dat` file atomically.
pub fn write_agent_dat_port(dat_path: &Path, port: u16) -> Result<()> {
    product_db::write_atomic_hidden_safe(dat_path, port.to_string().as_bytes(), false)
        .with_context(|| format!("写入 Agent.dat 端口失败: {}", dat_path.display()))
}

/// Fast loopback TCP reachability check to confirm an `Agent.exe` HTTP server is listening.
pub fn is_agent_port_listening(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(180)).is_ok()
}

/// Picks a free loopback TCP port, preferring `preferred` when it is unoccupied and differs from
/// `avoid_port` (typically the system default `Agent.exe` port).
pub fn choose_free_agent_port(preferred: u16, avoid_port: Option<u16>) -> Result<u16> {
    if Some(preferred) != avoid_port {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", preferred)) {
            let port = listener.local_addr()?.port();
            drop(listener);
            return Ok(port);
        }
    }

    let listener =
        TcpListener::bind(("127.0.0.1", 0)).context("分配独立 Agent 监听端口失败")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

/// Normalizes a Windows path for case-insensitive prefix matching (strips `\\?\` if present).
fn normalize_win_path_for_prefix(path: &Path) -> String {
    let s = path.to_string_lossy().replace('/', "\\");
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    stripped.trim_end_matches('\\').to_ascii_lowercase()
}

/// Returns all running `Agent.exe` PIDs whose executable lives inside `region`'s sandbox folder.
pub fn find_running_region_agent_pids(region_agents_dir: &Path, region: Region) -> Vec<u32> {
    let prefix = format!(
        "{}\\",
        normalize_win_path_for_prefix(&region_sandbox_dir(region_agents_dir, region))
    );
    process::list_agent_processes()
        .into_iter()
        .filter_map(|(pid, path_opt)| {
            let p = path_opt?;
            let norm = normalize_win_path_for_prefix(&p);
            if norm.starts_with(&prefix) {
                Some(pid)
            } else {
                None
            }
        })
        .collect()
}

/// Returns all running `Agent.exe` PIDs mapped to their owning region (if inside `region_agents_dir`).
pub fn find_all_running_region_agents(region_agents_dir: &Path) -> HashMap<Region, u32> {
    let procs = process::list_agent_processes();
    let mut map = HashMap::new();
    for region in Region::ALL {
        let prefix = format!(
            "{}\\",
            normalize_win_path_for_prefix(&region_sandbox_dir(region_agents_dir, region))
        );
        if let Some((pid, _)) = procs.iter().find(|(_, path_opt)| {
            path_opt
                .as_deref()
                .map(|p| normalize_win_path_for_prefix(p).starts_with(&prefix))
                .unwrap_or(false)
        }) {
            map.insert(region, *pid);
        }
    }
    map
}

/// Stops ONLY `region`'s sandbox `Agent.exe` processes without touching system `Agent.exe`
/// or any other region's sandbox `Agent.exe`.
pub fn stop_region_agent(region_agents_dir: &Path, region: Region) -> Result<()> {
    let pids = find_running_region_agent_pids(region_agents_dir, region);
    if pids.is_empty() {
        return Ok(());
    }
    process::close_agent_pids(&pids, Duration::from_millis(1200))
}

/// Migrates any legacy `region_dbs\<REGION>.product.db` snapshots into `region_agents\<REGION>\product.db`
/// so users upgrading from single-Agent snapshot mode keep all configured region game directories.
pub fn migrate_legacy_region_dbs(
    system_agent_dir: &Path,
    region_agents_dir: &Path,
    legacy_region_db_dir: &Path,
) {
    let live_db = system_agent_dir.join("product.db");
    let _ = product_db::ensure_original_backup(&live_db, legacy_region_db_dir);

    for region in Region::ALL {
        let target_db = region_product_db_path(region_agents_dir, region);
        if target_db.is_file() {
            continue;
        }
        let legacy_snap = product_db::region_snapshot_path(legacy_region_db_dir, region);
        if legacy_snap.is_file() {
            if let Ok(bytes) = fs::read(&legacy_snap) {
                if let Ok(refreshed) = product_db::refresh_games_from_dir_sidecars(&bytes) {
                    let _ = product_db::write_atomic_hidden_safe(&target_db, &refreshed, false);
                }
            }
        }
    }
}

/// Ensures `region`'s sandbox `product.db` exists (seeding from legacy snapshot or system `product.db`).
pub fn ensure_region_product_db_exists(
    system_agent_dir: &Path,
    region_agents_dir: &Path,
    legacy_region_db_dir: &Path,
    region: Region,
) -> Result<PathBuf> {
    let live_db = system_agent_dir.join("product.db");
    let _ = product_db::ensure_original_backup(&live_db, legacy_region_db_dir);

    let target_db = region_product_db_path(region_agents_dir, region);
    if target_db.is_file() {
        return Ok(target_db);
    }

    let legacy_snap = product_db::region_snapshot_path(legacy_region_db_dir, region);
    if legacy_snap.is_file() {
        let bytes = fs::read(&legacy_snap)
            .with_context(|| format!("读取旧版大区快照失败: {}", legacy_snap.display()))?;
        let _ = product_db::parse_products(&bytes)?;
        product_db::write_atomic_hidden_safe(&target_db, &bytes, false)?;
        return Ok(target_db);
    }

    if !live_db.is_file() {
        bail!("找不到系统战网游戏数据库: {}", live_db.display());
    }
    let bytes = fs::read(&live_db)
        .with_context(|| format!("读取系统 product.db 失败: {}", live_db.display()))?;
    let _ = product_db::parse_products(&bytes)?;
    product_db::write_atomic_hidden_safe(&target_db, &bytes, false)?;
    Ok(target_db)
}

/// Prepares `region`'s sandbox directory (`Agent.<latest>\Agent.exe`, `.product.db`, `product.db`).
/// Must be called when `region`'s sandbox `Agent.exe` is NOT running.
pub fn prepare_stopped_region_sandbox(
    system_agent_dir: &Path,
    region_agents_dir: &Path,
    legacy_region_db_dir: &Path,
    region: Region,
) -> Result<(PathBuf, PathBuf)> {
    let sandbox_dir = region_sandbox_dir(region_agents_dir, region);
    fs::create_dir_all(&sandbox_dir)
        .with_context(|| format!("创建大区 Agent 沙盒目录失败: {}", sandbox_dir.display()))?;

    // 1. Copy latest signed `Agent.<build>\Agent.exe` into the region sandbox if missing or changed.
    let (build_dir_name, sys_exe) = find_latest_system_agent_exe(system_agent_dir)?;
    let sandbox_build_dir = sandbox_dir.join(&build_dir_name);
    fs::create_dir_all(&sandbox_build_dir).with_context(|| {
        format!(
            "创建大区 Agent 版本目录失败: {}",
            sandbox_build_dir.display()
        )
    })?;
    let sandbox_exe = sandbox_build_dir.join("Agent.exe");
    let needs_copy = match (fs::metadata(&sys_exe), fs::metadata(&sandbox_exe)) {
        (Ok(src_m), Ok(dst_m)) => src_m.len() != dst_m.len(),
        (Ok(_), Err(_)) => true,
        _ => true,
    };
    if needs_copy {
        fs::copy(&sys_exe, &sandbox_exe).with_context(|| {
            format!(
                "复制 Agent.exe 到大区沙盒失败: {} -> {}",
                sys_exe.display(),
                sandbox_exe.display()
            )
        })?;
    }

    // Prune older unused `Agent.<old_build>` subdirectories inside the sandbox.
    if let Ok(entries) = fs::read_dir(&sandbox_dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("Agent.") && name != build_dir_name && entry.path().is_dir() {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    // 2. Sync `.product.db` sidecar if present.
    let sys_dot_db = system_agent_dir.join(".product.db");
    let sandbox_dot_db = sandbox_dir.join(".product.db");
    if sys_dot_db.is_file() {
        let copy_dot = match (fs::metadata(&sys_dot_db), fs::metadata(&sandbox_dot_db)) {
            (Ok(a), Ok(b)) => a.len() != b.len(),
            _ => true,
        };
        if copy_dot {
            if let Ok(bytes) = fs::read(&sys_dot_db) {
                let _ = product_db::write_atomic_hidden_safe(&sandbox_dot_db, &bytes, true);
            }
        }
    }

    // 3. Ensure `product.db`, apply any `.pending` edit, and merge fresh `agent`/`battle.net` entries.
    let db_path = ensure_region_product_db_exists(
        system_agent_dir,
        region_agents_dir,
        legacy_region_db_dir,
        region,
    )?;
    let pending_path = region_pending_db_path(region_agents_dir, region);
    if pending_path.is_file() {
        if let Ok(pending_bytes) = fs::read(&pending_path) {
            if product_db::parse_products(&pending_bytes).is_ok() {
                product_db::write_atomic_hidden_safe(&db_path, &pending_bytes, false)?;
            }
        }
        let _ = fs::remove_file(&pending_path);
    }

    let sys_db = system_agent_dir.join("product.db");
    if sys_db.is_file() {
        if let (Ok(region_bytes), Ok(sys_bytes)) = (fs::read(&db_path), fs::read(&sys_db)) {
            if let Ok(merged) = product_db::merge_system_products(&region_bytes, &sys_bytes) {
                if merged != region_bytes {
                    let _ = product_db::write_atomic_hidden_safe(&db_path, &merged, false);
                }
            }
        }
    }

    Ok((sandbox_exe, db_path))
}

/// Ensures `region`'s dedicated sandbox `Agent.exe` is running and listening on its isolated port.
///
/// If `has_running_bnet_for_region` is `false` and a `.pending` edit exists (or the sandbox Agent
/// is not responding), restarts ONLY `region`'s sandbox `Agent.exe` cleanly so pending edits take
/// effect without ever disturbing system `Agent.exe` or other regions' running instances.
pub fn ensure_region_agent_running(
    system_agent_dir: &Path,
    region_agents_dir: &Path,
    legacy_region_db_dir: &Path,
    region: Region,
    has_running_bnet_for_region: bool,
) -> Result<RunningRegionAgent> {
    let dat_path = region_agent_dat_path(region_agents_dir, region);
    let pending_path = region_pending_db_path(region_agents_dir, region);

    let running_pids = find_running_region_agent_pids(region_agents_dir, region);
    if let Some(&pid) = running_pids.first() {
        let should_restart_for_pending = !has_running_bnet_for_region && pending_path.is_file();
        if !should_restart_for_pending {
            if let Some(port) = read_agent_dat_port(&dat_path) {
                if is_agent_port_listening(port) {
                    return Ok(RunningRegionAgent {
                        pid,
                        port,
                        reused: true,
                    });
                }
            }
        }
        if !has_running_bnet_for_region {
            let _ = process::close_agent_pids(&running_pids, Duration::from_millis(1000));
        } else if let Some(port) = read_agent_dat_port(&dat_path) {
            return Ok(RunningRegionAgent {
                pid,
                port,
                reused: true,
            });
        }
    }

    let (sandbox_exe, _db_path) = prepare_stopped_region_sandbox(
        system_agent_dir,
        region_agents_dir,
        legacy_region_db_dir,
        region,
    )?;

    let sys_port = read_agent_dat_port(&system_agent_dat_path(system_agent_dir));
    let desired_port = choose_free_agent_port(preferred_port_for_region(region), sys_port)?;
    write_agent_dat_port(&dat_path, desired_port)?;

    let mut cmd = Command::new(&sandbox_exe);
    if let Some(dir) = sandbox_exe.parent() {
        cmd.current_dir(dir);
    }
    cmd.arg("--skipupdate")
        .arg(format!("--autoclosedelay={}", AGENT_AUTOCLOSE_DELAY_SECS))
        .creation_flags(CREATE_NO_WINDOW);

    let child = cmd.spawn().with_context(|| {
        format!(
            "启动 [{}] 独立 Agent 进程失败: {}",
            region.short_zh(),
            sandbox_exe.display()
        )
    })?;
    let pid = child.id();

    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        // Re-read sandbox Agent.dat in case Agent picked an ephemeral fallback port.
        let active_port = read_agent_dat_port(&dat_path).unwrap_or(desired_port);
        if is_agent_port_listening(active_port) {
            return Ok(RunningRegionAgent {
                pid,
                port: active_port,
                reused: false,
            });
        }
        if !process::is_any_pid_alive(pid) {
            bail!(
                "[{}] 独立 Agent 进程 (PID {}) 在就绪前意外退出",
                region.short_zh(),
                pid
            );
        }
        thread::sleep(Duration::from_millis(80));
    }

    bail!(
        "等待 [{}] 独立 Agent (PID {}, 端口 {}) 就绪超时",
        region.short_zh(),
        pid,
        desired_port
    )
}

/// RAII guard that temporarily redirects `%PROGRAMDATA%\Battle.net\Agent\Agent.dat` to a region's
/// dedicated sandbox Agent port while a newly spawned `Battle.net.exe` performs its ~1s startup
/// handshake, then deterministically restores the original `Agent.dat` content on `restore_now()`
/// or `Drop`.
pub struct SystemAgentDatRedirectGuard {
    system_dat_path: PathBuf,
    original_bytes: Option<Vec<u8>>,
    restored: bool,
}

impl SystemAgentDatRedirectGuard {
    pub fn redirect(system_dat_path: &Path, target_port: u16) -> Result<Self> {
        let original_bytes = fs::read(system_dat_path).ok();
        write_agent_dat_port(system_dat_path, target_port)?;
        Ok(Self {
            system_dat_path: system_dat_path.to_path_buf(),
            original_bytes,
            restored: false,
        })
    }

    pub fn restore_now(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        if let Some(ref orig) = self.original_bytes {
            let _ = product_db::write_atomic_hidden_safe(&self.system_dat_path, orig, false);
        }
    }
}

impl Drop for SystemAgentDatRedirectGuard {
    fn drop(&mut self) {
        self.restore_now();
    }
}

/// Loads per-region summaries (DB games, pending edits, live sandbox Agent PID & port) for the UI.
pub fn load_all_region_agent_summaries(
    region_agents_dir: &Path,
) -> HashMap<Region, RegionAgentSummary> {
    let running = find_all_running_region_agents(region_agents_dir);
    let mut map = HashMap::new();

    for region in Region::ALL {
        let db_path = region_product_db_path(region_agents_dir, region);
        let pending_path = region_pending_db_path(region_agents_dir, region);
        let has_pending = pending_path.is_file();
        let display_db = if has_pending { &pending_path } else { &db_path };

        let (has_db, games) = if display_db.is_file() {
            (true, product_db::read_games_from_file(display_db).unwrap_or_default())
        } else {
            (false, Vec::new())
        };

        let running_pid = running.get(&region).copied();
        let running_port = running_pid.and_then(|_| {
            read_agent_dat_port(&region_agent_dat_path(region_agents_dir, region))
        });

        map.insert(
            region,
            RegionAgentSummary {
                has_db,
                has_pending_edit: has_pending,
                games,
                running_pid,
                running_port,
            },
        );
    }

    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_highest_numeric_agent_build_directory() {
        let root = std::env::temp_dir().join(format!("bnet_agent_ver_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("Agent.9873")).unwrap();
        fs::create_dir_all(root.join("Agent.9886")).unwrap();
        fs::create_dir_all(root.join("Agent.10002")).unwrap();
        fs::create_dir_all(root.join("Agent.invalid")).unwrap();
        fs::write(root.join("Agent.9873").join("Agent.exe"), b"old").unwrap();
        fs::write(root.join("Agent.9886").join("Agent.exe"), b"mid").unwrap();
        fs::write(root.join("Agent.10002").join("Agent.exe"), b"new").unwrap();
        fs::write(root.join("Agent.invalid").join("Agent.exe"), b"bad").unwrap();

        let (dir_name, exe) = find_latest_system_agent_exe(&root).unwrap();
        assert_eq!(dir_name, "Agent.10002");
        assert_eq!(exe, root.join("Agent.10002").join("Agent.exe"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn system_agent_dat_guard_redirects_and_restores_on_drop() {
        let root = std::env::temp_dir().join(format!("bnet_dat_guard_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let dat = root.join("Agent.dat");
        fs::write(&dat, b"57829").unwrap();

        {
            let _guard = SystemAgentDatRedirectGuard::redirect(&dat, 57912).unwrap();
            assert_eq!(read_agent_dat_port(&dat), Some(57912));
        }

        // Restored automatically on Drop
        assert_eq!(read_agent_dat_port(&dat), Some(57829));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn choose_free_agent_port_avoids_system_port() {
        let port = choose_free_agent_port(57911, Some(57911)).unwrap();
        assert_ne!(port, 57911);
        assert!(port > 0);
    }

    #[test]
    fn prepare_sandbox_migrates_legacy_applies_pending_and_prunes_old_agent_builds() {
        let root = std::env::temp_dir().join(format!("bnet_sandbox_prep_{}", uuid::Uuid::new_v4()));
        let sys_dir = root.join("sys_agent");
        let agents_dir = root.join("region_agents");
        let legacy_dir = root.join("region_dbs");

        fs::create_dir_all(sys_dir.join("Agent.9886")).unwrap();
        fs::write(sys_dir.join("Agent.9886").join("Agent.exe"), b"signed_agent_9886").unwrap();

        // Build minimal valid protobuf product.db (field 1 -> ProductInstall{field 1: uid, field 3: {field 1: path}})
        fn make_entry(uid: &str, path: &str) -> Vec<u8> {
            fn ld(field: u8, payload: &[u8]) -> Vec<u8> {
                let mut v = vec![(field << 3) | 2, payload.len() as u8];
                v.extend_from_slice(payload);
                v
            }
            let mut prod = Vec::new();
            prod.extend_from_slice(&ld(1, uid.as_bytes()));
            prod.extend_from_slice(&ld(3, &ld(1, path.as_bytes())));
            ld(1, &prod)
        }

        let mut sys_db = Vec::new();
        sys_db.extend_from_slice(&make_entry("agent", "C:/ProgramData/Battle.net/Agent"));
        sys_db.extend_from_slice(&make_entry("battle.net", "D:/Battle.net"));
        sys_db.extend_from_slice(&make_entry("prometheus", "D:/Overwatch"));
        fs::write(sys_dir.join("product.db"), &sys_db).unwrap();

        // Legacy KR snapshot with D:/Overwatch-KR
        fs::create_dir_all(&legacy_dir).unwrap();
        let kr_legacy = product_db::patch_product_install_path(&sys_db, "prometheus", "D:/Overwatch-KR").unwrap();
        fs::write(legacy_dir.join("KR.product.db"), &kr_legacy).unwrap();

        // Pre-create an obsolete Agent.9000 build inside KR sandbox to verify cleanup
        let old_dir = region_sandbox_dir(&agents_dir, Region::Kr).join("Agent.9000");
        fs::create_dir_all(&old_dir).unwrap();
        fs::write(old_dir.join("Agent.exe"), b"obsolete").unwrap();

        // Migrate legacy snapshot
        migrate_legacy_region_dbs(&sys_dir, &agents_dir, &legacy_dir);
        let kr_games = product_db::read_games_from_file(&region_product_db_path(&agents_dir, Region::Kr)).unwrap();
        assert_eq!(kr_games.len(), 1);
        assert_eq!(kr_games[0].install_path, "D:/Overwatch-KR");

        // Stage a pending edit to E:/OW-KR2
        let kr_pending = product_db::patch_product_install_path(&kr_legacy, "prometheus", "E:/OW-KR2").unwrap();
        fs::write(region_pending_db_path(&agents_dir, Region::Kr), &kr_pending).unwrap();

        let (exe, db) = prepare_stopped_region_sandbox(&sys_dir, &agents_dir, &legacy_dir, Region::Kr).unwrap();
        assert_eq!(exe, region_sandbox_dir(&agents_dir, Region::Kr).join("Agent.9886").join("Agent.exe"));
        assert!(exe.is_file());
        assert!(!old_dir.exists(), "obsolete Agent.9000 dir should be pruned");
        assert!(!region_pending_db_path(&agents_dir, Region::Kr).exists(), "pending file should be consumed");

        let final_games = product_db::read_games_from_file(&db).unwrap();
        assert_eq!(final_games.len(), 1);
        assert_eq!(final_games[0].install_path, "E:/OW-KR2");

        let _ = fs::remove_dir_all(&root);
    }
}
