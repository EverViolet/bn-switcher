use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::bnet_cache;
use crate::bnet_config::{
    self, apply_account_launch_to_json, apply_clean_login_to_json,
    ensure_multi_instance_and_regions_to_json, LiveConfigState,
};
use crate::bnet_log::{self, BnetLogStatus};
use crate::murmur2::{unified_auth_candidates, unified_auth_value_name};
use crate::process::{self, BnetProcessInfo};
use crate::product_db::{self, GameInstallEntry};
use crate::region::Region;
use crate::region_agent::{self, RegionAgentSummary};
use crate::registry;
use crate::storage::{self, AccountProfile, AppSettings, VaultData};

const MAX_LOG_ENTRIES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Success,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub struct ActivityLogEntry {
    pub timestamp: String,
    pub level: LogLevel,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct TrackedInstance {
    pub pid: u32,
    pub account_id: String,
    pub auth_key_hash: String,
    pub started_at: String,
    pub log_file: Option<PathBuf>,
    pub login_confirmed: bool,
    pub authoritative: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct CaptureSession {
    pub target_region: Region,
    pub desired_display_name: String,
    pub relogin_account_id: Option<String>,
    pub spawned_pid: u32,
    pub baseline_tokens: BTreeMap<String, Vec<u8>>,
    pub baseline_logs: HashSet<PathBuf>,
    pub detected_log_file: Option<PathBuf>,
    pub started_at: Instant,
    pub status_hint: String,
}

#[derive(Debug, Clone)]
pub struct SharedState {
    pub vault: VaultData,
    pub vault_path: PathBuf,
    pub config_path: PathBuf,
    pub system_agent_dir: PathBuf,
    pub product_db_path: PathBuf,
    pub region_db_dir: PathBuf,
    pub region_agents_dir: PathBuf,
    pub live_config: Option<LiveConfigState>,
    pub live_games: Vec<GameInstallEntry>,
    pub region_db_summaries: HashMap<Region, RegionAgentSummary>,
    pub has_original_db_backup: bool,
    pub running_bnet_pids: Vec<BnetProcessInfo>,
    pub tracked_instances: Vec<TrackedInstance>,
    pub busy_message: Option<String>,
    pub capture_session: Option<CaptureSession>,
    pub logs: VecDeque<ActivityLogEntry>,
    /// Tracks which profile ID was most recently launched for a given `UnifiedAuth` hash,
    /// so auto-sync never mixes tokens when two profiles share the same email across regions.
    pub last_launched_by_hash: HashMap<String, String>,
    /// Throttles repeated handle scans for untracked PIDs that haven't logged in yet.
    pub last_probe_by_pid: HashMap<u32, Instant>,
    /// Throttles periodic refresh of per-region sandbox Agent status & game lists.
    pub last_region_summary_refresh: Option<Instant>,
}

impl SharedState {
    pub fn push_log(&mut self, level: LogLevel, msg: impl Into<String>) {
        if self.logs.len() >= MAX_LOG_ENTRIES {
            self.logs.pop_front();
        }
        self.logs.push_back(ActivityLogEntry {
            timestamp: storage::now_string(),
            level,
            message: msg.into(),
        });
    }

    pub fn resolve_bnet_exe(&self) -> Option<PathBuf> {
        if let Some(p) = self.vault.settings.bnet_exe_path.as_deref() {
            let trimmed = p.trim();
            if !trimmed.is_empty() {
                let pb = PathBuf::from(trimmed);
                if pb.is_file() {
                    return Some(pb);
                }
            }
        }
        let install_paths = self
            .live_config
            .as_ref()
            .map(|c| c.install_paths.as_slice())
            .unwrap_or(&[]);
        registry::discover_bnet_exe(install_paths)
    }
}

#[derive(Debug)]
pub enum WorkerCommand {
    Refresh,
    SwitchTo {
        account_id: String,
    },
    MultiLaunch {
        account_ids: Vec<String>,
    },
    ImportCurrent {
        display_name: Option<String>,
        region_override: Option<Region>,
    },
    StartAddCapture {
        region: Region,
        display_name: String,
        close_existing: bool,
    },
    StartReloginCapture {
        account_id: String,
        close_existing: bool,
    },
    ManualCaptureNow,
    CancelCapture,
    FocusPid(u32),
    ClosePid(u32),
    CloseAllBnet,
    EnableNativeMultiInstance,
    UpdateProfile {
        account_id: String,
        display_name: String,
        region: Region,
        note: String,
        pinned: bool,
    },
    TogglePin(String),
    DeleteProfile(String),
    UpdateSettings(AppSettings),
    AutoDetectBnetExe,
    SetIsolateGameDirs(bool),
    SyncLiveDbToRegion(Region),
    PatchRegionGamePath {
        region: Region,
        uid: String,
        new_path: String,
    },
    RestoreOriginalProductDb,
    RefreshRegionDbs,
}

/// Handle held by the UI to read state and send non-blocking commands to the worker thread.
pub struct SwitcherController {
    pub state: Arc<Mutex<SharedState>>,
    tx: Sender<WorkerCommand>,
}

impl SwitcherController {
    pub fn new() -> Result<Self> {
        let vault_path = storage::default_vault_path()?;
        let config_path = bnet_config::default_config_path()?;
        let system_agent_dir = region_agent::default_system_agent_dir();
        let product_db_path = product_db::default_product_db_path();
        let region_db_dir = product_db::default_region_db_dir()?;
        let region_agents_dir = region_agent::default_region_agents_dir()?;

        // Seamlessly migrate any legacy `region_dbs\<REGION>.product.db` snapshots into
        // `region_agents\<REGION>\product.db` without disturbing running processes.
        region_agent::migrate_legacy_region_dbs(
            &system_agent_dir,
            &region_agents_dir,
            &region_db_dir,
        );

        let mut vault = storage::load_vault(&vault_path)?;
        let live_config = bnet_config::read_live_state(&config_path).ok();
        let live_games = product_db::read_games_from_file(&product_db_path).unwrap_or_default();
        let region_db_summaries =
            region_agent::load_all_region_agent_summaries(&region_agents_dir);
        let has_original_db_backup = product_db::original_backup_path(&region_db_dir).is_file();

        // Auto-populate Battle.net.exe path on first run if discoverable.
        let mut vault_dirty = false;
        if vault.settings.bnet_exe_path.is_none() {
            let install_paths = live_config
                .as_ref()
                .map(|c| c.install_paths.as_slice())
                .unwrap_or(&[]);
            if let Some(exe) = registry::discover_bnet_exe(install_paths) {
                vault.settings.bnet_exe_path = Some(exe.to_string_lossy().to_string());
                vault_dirty = true;
            }
        }

        // Backfill BattleTag (Name#1234) from CachedData.db for existing auto-named profiles.
        if backfill_battle_tags(&mut vault) {
            vault_dirty = true;
        }
        if vault_dirty {
            let _ = storage::save_vault(&vault_path, &vault);
        }

        let running_bnet_pids = process::list_main_bnet_processes();
        let mut initial = SharedState {
            vault,
            vault_path,
            config_path,
            system_agent_dir,
            product_db_path,
            region_db_dir,
            region_agents_dir,
            live_config,
            live_games,
            region_db_summaries,
            has_original_db_backup,
            running_bnet_pids,
            tracked_instances: Vec::new(),
            busy_message: None,
            capture_session: None,
            logs: VecDeque::with_capacity(MAX_LOG_ENTRIES),
            last_launched_by_hash: HashMap::new(),
            last_probe_by_pid: HashMap::new(),
            last_region_summary_refresh: Some(Instant::now()),
        };

        // Immediately recognize already-logged-in Battle.net instances (survives switcher restarts).
        let recognized = reconcile_running_instances_locked(&mut initial, true);

        initial.push_log(
            LogLevel::Info,
            if recognized > 0 {
                format!(
                    "已就绪：已载入 {} 个账号，当前检测到 {} 个运行中的战网客户端（已自动识别 {} 个已登录账号）。",
                    initial.vault.accounts.len(),
                    initial.running_bnet_pids.len(),
                    recognized
                )
            } else {
                format!(
                    "已就绪：已载入 {} 个账号，当前检测到 {} 个运行中的战网客户端。",
                    initial.vault.accounts.len(),
                    initial.running_bnet_pids.len()
                )
            },
        );

        let state = Arc::new(Mutex::new(initial));
        let (tx, rx) = mpsc::channel();

        let worker_state = Arc::clone(&state);
        thread::Builder::new()
            .name("bnet-switcher-worker".into())
            .spawn(move || worker_loop(worker_state, rx))
            .context("启动后台工作线程失败")?;

        Ok(Self { state, tx })
    }

    pub fn send(&self, cmd: WorkerCommand) {
        let _ = self.tx.send(cmd);
    }

    pub fn snapshot(&self) -> SharedState {
        self.state.lock().unwrap().clone()
    }
}

fn worker_loop(state: Arc<Mutex<SharedState>>, rx: Receiver<WorkerCommand>) {
    let mut last_poll = Instant::now();
    loop {
        let wait_ms = {
            let s = state.lock().unwrap();
            if s.capture_session.is_some() {
                450
            } else {
                1200
            }
        };

        match rx.recv_timeout(Duration::from_millis(wait_ms)) {
            Ok(cmd) => handle_command(&state, cmd),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if last_poll.elapsed() >= Duration::from_millis(400) {
            poll_background(&state);
            last_poll = Instant::now();
        }
    }
}

fn handle_command(state: &Arc<Mutex<SharedState>>, cmd: WorkerCommand) {
    match cmd {
        WorkerCommand::Refresh => {
            {
                let mut s = state.lock().unwrap();
                s.last_probe_by_pid.clear();
            }
            poll_background_with_rescan(state, true);
        }
        WorkerCommand::SwitchTo { account_id } => {
            if let Err(e) = do_switch_to(state, &account_id) {
                let mut s = state.lock().unwrap();
                s.busy_message = None;
                s.push_log(LogLevel::Error, format!("切换账号失败: {e:#}"));
            }
        }
        WorkerCommand::MultiLaunch { account_ids } => {
            if let Err(e) = do_multi_launch(state, &account_ids) {
                let mut s = state.lock().unwrap();
                s.busy_message = None;
                s.push_log(LogLevel::Error, format!("多开账号失败: {e:#}"));
            }
        }
        WorkerCommand::ImportCurrent {
            display_name,
            region_override,
        } => {
            if let Err(e) = do_import_current(state, display_name, region_override) {
                let mut s = state.lock().unwrap();
                s.push_log(LogLevel::Error, format!("导入当前账号失败: {e:#}"));
            }
        }
        WorkerCommand::StartAddCapture {
            region,
            display_name,
            close_existing,
        } => {
            if let Err(e) = do_start_capture(state, region, display_name, None, close_existing) {
                let mut s = state.lock().unwrap();
                s.busy_message = None;
                s.push_log(LogLevel::Error, format!("启动新账号登录捕获失败: {e:#}"));
            }
        }
        WorkerCommand::StartReloginCapture {
            account_id,
            close_existing,
        } => {
            let info = {
                let s = state.lock().unwrap();
                s.vault
                    .find_by_id(&account_id)
                    .map(|p| (p.region, p.display_name.clone()))
            };
            if let Some((region, display_name)) = info {
                if let Err(e) = do_start_capture(
                    state,
                    region,
                    display_name,
                    Some(account_id),
                    close_existing,
                ) {
                    let mut s = state.lock().unwrap();
                    s.busy_message = None;
                    s.push_log(LogLevel::Error, format!("启动重新登录失败: {e:#}"));
                }
            }
        }
        WorkerCommand::ManualCaptureNow => {
            if let Err(e) = try_finish_capture(state, true) {
                let mut s = state.lock().unwrap();
                s.push_log(LogLevel::Warn, format!("手动捕获未完成: {e:#}"));
            }
        }
        WorkerCommand::CancelCapture => {
            let mut s = state.lock().unwrap();
            if s.capture_session.take().is_some() {
                s.push_log(LogLevel::Info, "已取消账号登录捕获。");
            }
        }
        WorkerCommand::FocusPid(pid) => {
            let ok = process::focus_bnet_pid(pid);
            let mut s = state.lock().unwrap();
            if !ok {
                s.push_log(
                    LogLevel::Warn,
                    format!("未能聚焦 PID {} 的窗口（可能已最小化到系统托盘或已退出）。", pid),
                );
            }
        }
        WorkerCommand::ClosePid(pid) => {
            sync_tracked_tokens(state);
            let _ = process::close_bnet_pid(pid, Duration::from_secs(4));
            poll_background(state);
            let mut s = state.lock().unwrap();
            s.push_log(LogLevel::Info, format!("已关闭战网进程 PID {}。", pid));
        }
        WorkerCommand::CloseAllBnet => {
            sync_tracked_tokens(state);
            set_busy(state, Some("正在关闭全部战网进程...".into()));
            let _ = process::close_all_bnet(Duration::from_secs(4));
            set_busy(state, None);
            poll_background(state);
            let mut s = state.lock().unwrap();
            s.push_log(LogLevel::Info, "已关闭所有运行中的战网实例。");
        }
        WorkerCommand::EnableNativeMultiInstance => {
            let cfg_path = state.lock().unwrap().config_path.clone();
            match bnet_config::update_config_file(&cfg_path, |root| {
                ensure_multi_instance_and_regions_to_json(root);
            }) {
                Ok(()) => {
                    poll_background(state);
                    let mut s = state.lock().unwrap();
                    s.push_log(
                        LogLevel::Success,
                        "已在 Battle.net.config 中启用战网原生多进程模式 (SingleInstance=false) 并解锁全服区域。",
                    );
                }
                Err(e) => {
                    let mut s = state.lock().unwrap();
                    s.push_log(LogLevel::Error, format!("更新 Battle.net.config 失败: {e:#}"));
                }
            }
        }
        WorkerCommand::UpdateProfile {
            account_id,
            display_name,
            region,
            note,
            pinned,
        } => {
            let mut s = state.lock().unwrap();
            if let Some(p) = s.vault.find_by_id_mut(&account_id) {
                p.display_name = display_name.trim().to_string();
                p.region = region;
                p.note = note.trim().to_string();
                p.pinned = pinned;
                let vp = s.vault_path.clone();
                if let Err(e) = storage::save_vault(&vp, &s.vault) {
                    s.push_log(LogLevel::Error, format!("保存账号修改失败: {e:#}"));
                } else {
                    s.push_log(LogLevel::Success, "账号信息已更新。");
                }
            }
        }
        WorkerCommand::TogglePin(account_id) => {
            let mut s = state.lock().unwrap();
            if let Some(p) = s.vault.find_by_id_mut(&account_id) {
                p.pinned = !p.pinned;
                let vp = s.vault_path.clone();
                let _ = storage::save_vault(&vp, &s.vault);
            }
        }
        WorkerCommand::DeleteProfile(account_id) => {
            let mut s = state.lock().unwrap();
            let before = s.vault.accounts.len();
            let removed_name = s
                .vault
                .find_by_id(&account_id)
                .map(|p| p.display_name.clone());
            s.vault.accounts.retain(|a| a.id != account_id);
            s.tracked_instances.retain(|t| t.account_id != account_id);
            if s.vault.accounts.len() != before {
                let vp = s.vault_path.clone();
                if let Err(e) = storage::save_vault(&vp, &s.vault) {
                    s.push_log(LogLevel::Error, format!("保存仓库失败: {e:#}"));
                } else if let Some(name) = removed_name {
                    s.push_log(LogLevel::Info, format!("已从切换器移除账号「{}」。", name));
                }
            }
        }
        WorkerCommand::UpdateSettings(new_settings) => {
            let mut s = state.lock().unwrap();
            // Keep `isolate_game_dirs_by_region` governed exclusively by SetIsolateGameDirs
            // and the GameDirs actions so saving General settings never accidentally disables it.
            let prev_isolate = s.vault.settings.isolate_game_dirs_by_region;
            s.vault.settings = new_settings;
            s.vault.settings.isolate_game_dirs_by_region = prev_isolate;
            let vp = s.vault_path.clone();
            if let Err(e) = storage::save_vault(&vp, &s.vault) {
                s.push_log(LogLevel::Error, format!("保存设置失败: {e:#}"));
            } else {
                s.push_log(LogLevel::Success, "设置已保存。");
            }
        }
        WorkerCommand::AutoDetectBnetExe => {
            let install_paths = {
                let s = state.lock().unwrap();
                s.live_config
                    .as_ref()
                    .map(|c| c.install_paths.clone())
                    .unwrap_or_default()
            };
            let found = registry::discover_bnet_exe(&install_paths);
            let mut s = state.lock().unwrap();
            if let Some(exe) = found {
                let p = exe.to_string_lossy().to_string();
                s.vault.settings.bnet_exe_path = Some(p.clone());
                let vp = s.vault_path.clone();
                let _ = storage::save_vault(&vp, &s.vault);
                s.push_log(LogLevel::Success, format!("已自动检测到战网路径: {}", p));
            } else {
                s.push_log(
                    LogLevel::Warn,
                    "未能自动检测到 Battle.net.exe，请在设置中手动填写完整路径。",
                );
            }
        }
        WorkerCommand::SetIsolateGameDirs(enabled) => {
            {
                let mut s = state.lock().unwrap();
                s.vault.settings.isolate_game_dirs_by_region = enabled;
                let vp = s.vault_path.clone();
                if let Err(e) = storage::save_vault(&vp, &s.vault) {
                    s.push_log(LogLevel::Error, format!("保存大区目录隔离开关失败: {e:#}"));
                    return;
                }
            }
            if enabled {
                if let Err(e) = initialize_region_db_isolation(state) {
                    let mut s = state.lock().unwrap();
                    s.push_log(LogLevel::Error, format!("初始化大区游戏目录隔离失败: {e:#}"));
                }
            } else {
                let mut s = state.lock().unwrap();
                s.push_log(
                    LogLevel::Info,
                    "已关闭按大区隔离游戏目录（已保存的大区快照与初始备份仍保留在本地）。",
                );
            }
        }
        WorkerCommand::SyncLiveDbToRegion(region) => {
            if let Err(e) = do_sync_live_db_to_region(state, region) {
                let mut s = state.lock().unwrap();
                s.push_log(LogLevel::Error, format!("同步当前目录到 [{}] 失败: {e:#}", region.short_zh()));
            }
        }
        WorkerCommand::PatchRegionGamePath {
            region,
            uid,
            new_path,
        } => {
            if let Err(e) = do_patch_region_game_path(state, region, &uid, &new_path) {
                let mut s = state.lock().unwrap();
                s.push_log(LogLevel::Error, format!("修改游戏目录失败: {e:#}"));
            }
        }
        WorkerCommand::RestoreOriginalProductDb => {
            if let Err(e) = do_restore_original_product_db(state) {
                let mut s = state.lock().unwrap();
                s.push_log(LogLevel::Error, format!("恢复原始游戏目录备份失败: {e:#}"));
            }
        }
        WorkerCommand::RefreshRegionDbs => {
            refresh_region_db_state(state);
        }
    }
}

fn set_busy(state: &Arc<Mutex<SharedState>>, msg: Option<String>) {
    let mut s = state.lock().unwrap();
    s.busy_message = msg;
}

/// Switches Battle.net to `account_id`: syncs running tokens -> closes all existing instances ->
/// writes `UnifiedAuth` blob & `Battle.net.config` -> spawns Battle.net and confirms login.
pub fn do_switch_to(state: &Arc<Mutex<SharedState>>, account_id: &str) -> Result<()> {
    sync_tracked_tokens(state);

    let (profile, exe_path, config_path, force_setregion) = {
        let s = state.lock().unwrap();
        let profile = s
            .vault
            .find_by_id(account_id)
            .cloned()
            .context("未找到指定账号")?;
        let exe_path = s
            .resolve_bnet_exe()
            .context("未找到 Battle.net.exe，请先在设置中配置战网路径")?;
        (
            profile,
            exe_path,
            s.config_path.clone(),
            s.vault.settings.force_setregion_arg,
        )
    };

    set_busy(
        state,
        Some(format!(
            "正在切换到 [{}] {}（关闭当前战网并写入凭据）...",
            profile.region.short_zh(),
            profile.display_name
        )),
    );

    // Close existing instances cleanly and wait for exit so Battle.net won't overwrite config on shutdown.
    process::close_all_bnet(Duration::from_secs(4))?;

    {
        let mut s = state.lock().unwrap();
        s.tracked_instances.clear();
        s.capture_session = None;
    }

    let inst = launch_profile_once(
        state,
        &profile,
        &exe_path,
        &config_path,
        force_setregion,
        false,
        Duration::from_secs(6),
    )?;

    set_busy(state, None);
    poll_background(state);

    let mut s = state.lock().unwrap();
    s.push_log(
        LogLevel::Success,
        format!(
            "已切换至 [{}] {} (PID {}{})",
            profile.region.short_zh(),
            profile.display_name,
            inst.pid,
            if inst.login_confirmed {
                "，已确认自动登录"
            } else {
                "，正在登录中"
            }
        ),
    );
    Ok(())
}

/// Multi-opens one or more accounts (same-region OR cross-region) using Battle.net's built-in
/// multi-process mode (`Client.SingleInstance = "false"`).
///
/// Multiple accounts are launched sequentially through a log-based readiness gate so each
/// Battle.net process finishes loading its own `Battle.net.config` + `UnifiedAuth` token into
/// memory before the next instance overwrites the shared launch config.
pub fn do_multi_launch(state: &Arc<Mutex<SharedState>>, account_ids: &[String]) -> Result<()> {
    if account_ids.is_empty() {
        return Ok(());
    }
    sync_tracked_tokens(state);

    let (profiles, exe_path, config_path, force_setregion, wait_secs) = {
        let s = state.lock().unwrap();
        let exe_path = s
            .resolve_bnet_exe()
            .context("未找到 Battle.net.exe，请先在设置中配置战网路径")?;
        let mut list = Vec::new();
        for id in account_ids {
            if let Some(p) = s.vault.find_by_id(id) {
                list.push(p.clone());
            }
        }
        (
            list,
            exe_path,
            s.config_path.clone(),
            s.vault.settings.force_setregion_arg,
            s.vault.settings.multi_launch_wait_secs.clamp(3, 25),
        )
    };

    if profiles.is_empty() {
        anyhow::bail!("所选账号列表为空");
    }

    let total = profiles.len();
    for (idx, profile) in profiles.iter().enumerate() {
        set_busy(
            state,
            Some(format!(
                "正在多开 ({}/{}) [{}] {}...",
                idx + 1,
                total,
                profile.region.short_zh(),
                profile.display_name
            )),
        );

        let is_last = idx + 1 == total;
        let wait_budget = if is_last {
            Duration::from_secs(6)
        } else {
            Duration::from_secs(wait_secs)
        };

        let inst = launch_profile_once(
            state,
            profile,
            &exe_path,
            &config_path,
            force_setregion,
            true,
            wait_budget,
        )?;

        {
            let mut s = state.lock().unwrap();
            let mode_note = match inst.authoritative {
                Some(true) => "独立权威多开进程",
                Some(false) => "多开副进程",
                None => "战网进程",
            };
            s.push_log(
                LogLevel::Success,
                format!(
                    "已启动 [{}] {} ({} PID {}{})",
                    profile.region.short_zh(),
                    profile.display_name,
                    mode_note,
                    inst.pid,
                    if inst.login_confirmed {
                        "，已确认自动登录"
                    } else {
                        ""
                    }
                ),
            );
        }

        // Brief buffer before switching config for the next account in a batch.
        if !is_last {
            thread::sleep(Duration::from_millis(600));
        }
    }

    set_busy(state, None);
    poll_background(state);
    Ok(())
}

fn launch_profile_once(
    state: &Arc<Mutex<SharedState>>,
    profile: &AccountProfile,
    exe_path: &PathBuf,
    config_path: &PathBuf,
    force_setregion: bool,
    release_ipc_locks: bool,
    readiness_budget: Duration,
) -> Result<TrackedInstance> {
    let token_bytes = profile.token_bytes()?;
    if token_bytes.is_empty() {
        anyhow::bail!(
            "账号「{}」缺少有效令牌，请点击「重登刷新」重新登录一次",
            profile.display_name
        );
    }

    // 0. If per-region game directory isolation is enabled, ensure this region's dedicated
    //    sandbox `Agent.exe` is running on its isolated port and temporarily redirect system
    //    `Agent.dat` ONLY for the ~1s Battle.net startup handshake (RAII restored automatically).
    let (isolate_dirs, system_agent_dir, region_agents_dir, legacy_region_db_dir, has_running_same_region) = {
        let s = state.lock().unwrap();
        let has_same = is_region_bnet_running_locked(&s, profile.region);
        (
            s.vault.settings.isolate_game_dirs_by_region,
            s.system_agent_dir.clone(),
            s.region_agents_dir.clone(),
            s.region_db_dir.clone(),
            has_same,
        )
    };

    let mut agent_dat_guard: Option<region_agent::SystemAgentDatRedirectGuard> = None;
    if isolate_dirs {
        let running_agent = region_agent::ensure_region_agent_running(
            &system_agent_dir,
            &region_agents_dir,
            &legacy_region_db_dir,
            profile.region,
            has_running_same_region,
        )?;
        let sys_dat = region_agent::system_agent_dat_path(&system_agent_dir);
        agent_dat_guard = Some(region_agent::SystemAgentDatRedirectGuard::redirect(
            &sys_dat,
            running_agent.port,
        )?);
        let mut s = state.lock().unwrap();
        s.vault.active_game_dir_region = Some(profile.region);
        s.vault.pending_game_dir_apply = false;
        let vp = s.vault_path.clone();
        let _ = storage::save_vault(&vp, &s.vault);
        s.push_log(
            LogLevel::Info,
            format!(
                "{} [{}] 独立 Agent（端口 {}，PID {}），该大区游戏目录已完全隔离。",
                if running_agent.reused {
                    "已复用"
                } else {
                    "已启动"
                },
                profile.region.short_zh(),
                running_agent.port,
                running_agent.pid
            ),
        );
    }

    // 1. For multi-open launches, release existing Battle.net instances' IPC authority lock handles
    //    (`Battle.net IPC Queue Lock` Mutant + `Battle.net IPC Queue` Section) so the new process
    //    acquires `authoritative = true` and `BattleNetLogin::HasToken()` reads `UnifiedAuth`
    //    instead of calling `DeleteToken()` and showing the password / NetEase login screen.
    if release_ipc_locks {
        match process::release_bnet_ipc_authority_locks() {
            Ok(released) if released > 0 => {
                let mut s = state.lock().unwrap();
                s.push_log(
                    LogLevel::Info,
                    format!(
                        "已释放 {} 个战网 IPC 权威锁句柄，允许新多开实例直接读取 UnifiedAuth 自动登录。",
                        released
                    ),
                );
            }
            Ok(_) => {}
            Err(e) => {
                let mut s = state.lock().unwrap();
                s.push_log(
                    LogLevel::Warn,
                    format!("释放 IPC 权威锁句柄时出现警告（仍将继续启动）: {e:#}"),
                );
            }
        }
    }

    // 2. Restore DPAPI-protected UnifiedAuth token blob into HKCU registry.
    let hash_name = if profile.auth_key_hash.trim().is_empty() {
        unified_auth_value_name(&profile.account_name)
    } else {
        profile.auth_key_hash.clone()
    };
    registry::write_unified_auth_token(&hash_name, &token_bytes)?;

    // 3. Atomically update Battle.net.config (SingleInstance="false", AutoLogin="true",
    //    AutoLoginCN="true", SavedAccountNames, AllowedRegions, Services.LastLogin*).
    let target_region = profile.region;
    let target_account = profile.account_name.clone();
    bnet_config::update_config_file(config_path, |root| {
        apply_account_launch_to_json(root, target_region, &target_account);
    })?;

    // 4. Snapshot existing log files so we can bind the new Battle.net instance's exact log.
    let before_logs = bnet_log::snapshot_log_files();

    // 5. Spawn Battle.net.exe directly (without Launcher trampoline) to get exact main PID.
    let pid = process::spawn_bnet(exe_path, target_region, force_setregion)?;

    // 6. Wait for startup milestones via the newly created battle.net-*.log so config, Agent port,
    //    and region are safely bound in process memory before restoring `Agent.dat` or launching
    //    any subsequent multi-open account.
    let deadline = Instant::now() + readiness_budget;
    let mut matched_log: Option<PathBuf> = None;
    let mut login_confirmed = false;
    let mut agent_connected = agent_dat_guard.is_none();
    let mut authoritative: Option<bool> = None;
    let mut region_seen_at: Option<Instant> = None;

    while Instant::now() < deadline {
        if matched_log.is_none() {
            matched_log = bnet_log::find_new_log_file(&before_logs);
        }
        if let Some(ref lp) = matched_log {
            if let Some(st) = bnet_log::inspect_log_file(lp) {
                authoritative = st.multi_instance_authoritative;
                if st.agent_connected && !agent_connected {
                    agent_connected = true;
                    if let Some(ref mut guard) = agent_dat_guard {
                        guard.restore_now();
                    }
                }
                if st.region_configured.is_some() && region_seen_at.is_none() {
                    region_seen_at = Some(Instant::now());
                }
                if st.login_triggered && agent_connected {
                    login_confirmed = true;
                    // Give Battle.net 300ms to finish writing refreshed token/state if any.
                    thread::sleep(Duration::from_millis(300));
                    break;
                }
            }
        }
        if !process::is_pid_alive(pid) {
            break;
        }
        // If Battle.net already loaded config, connected to Agent, and 2.5s elapsed since region
        // init, its UnifiedAuth read has already been dispatched.
        if agent_connected {
            if let Some(t) = region_seen_at {
                if t.elapsed() >= Duration::from_millis(2500) {
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(180));
    }

    if let Some(ref mut guard) = agent_dat_guard {
        guard.restore_now();
    }

    let inst = TrackedInstance {
        pid,
        account_id: profile.id.clone(),
        auth_key_hash: hash_name.clone(),
        started_at: storage::now_string(),
        log_file: matched_log,
        login_confirmed,
        authoritative,
    };

    {
        let mut s = state.lock().unwrap();
        s.last_launched_by_hash
            .insert(hash_name, profile.id.clone());
        s.tracked_instances.retain(|t| t.pid != pid);
        s.tracked_instances.push(inst.clone());
        if let Some(p) = s.vault.find_by_id_mut(&profile.id) {
            p.last_used_at = Some(storage::now_string());
        }
        let vp = s.vault_path.clone();
        let _ = storage::save_vault(&vp, &s.vault);
    }

    Ok(inst)
}

/// Immediately imports the currently active Battle.net account from `Battle.net.config` + `UnifiedAuth`.
pub fn do_import_current(
    state: &Arc<Mutex<SharedState>>,
    display_name: Option<String>,
    region_override: Option<Region>,
) -> Result<AccountProfile> {
    let config_path = state.lock().unwrap().config_path.clone();
    let live = bnet_config::read_live_state(&config_path)?;
    let account_name = live
        .primary_account_name
        .clone()
        .context("Battle.net.config 中未检测到已记住的账号 (Client.SavedAccountNames 为空)。请先在战网勾选「保持登录状态」登录一次，或使用「添加新账号」。")?;

    let latest_log = bnet_log::find_latest_log_file()
        .and_then(|p| bnet_log::inspect_log_file(&p));

    let region = region_override
        .or(live.last_login_region)
        .or_else(|| latest_log.as_ref().and_then(|l| l.region_configured))
        .unwrap_or(Region::Cn);

    let (auth_hash, token_bytes) = find_live_token_for_account(&account_name)?
        .with_context(|| {
            format!(
                "在注册表 UnifiedAuth 中未找到账号 {} 对应的持久令牌。请确认在战网登录时已启用自动保持登录。",
                storage::mask_account_identifier(&account_name)
            )
        })?;

    let entity_id = latest_log.and_then(|l| l.entity_id);
    let battle_tag =
        bnet_cache::find_battle_tag_for_account(&account_name, region, entity_id.as_deref());

    let mut s = state.lock().unwrap();
    let (id, updated) = s.vault.upsert_account(
        display_name,
        account_name.clone(),
        region,
        auth_hash.clone(),
        &token_bytes,
        entity_id,
        battle_tag,
    );
    let vp = s.vault_path.clone();
    storage::save_vault(&vp, &s.vault)?;
    let saved = s.vault.find_by_id(&id).cloned().unwrap();

    // If a single Battle.net instance is currently running and untracked, bind it!
    let mains = process::list_main_bnet_processes();
    if mains.len() == 1 && !s.tracked_instances.iter().any(|t| t.pid == mains[0].pid) {
        s.tracked_instances.push(TrackedInstance {
            pid: mains[0].pid,
            account_id: saved.id.clone(),
            auth_key_hash: saved.auth_key_hash.clone(),
            started_at: storage::now_string(),
            log_file: bnet_log::find_latest_log_file(),
            login_confirmed: true,
            authoritative: Some(true),
        });
        s.last_launched_by_hash
            .insert(saved.auth_key_hash.clone(), saved.id.clone());
    }

    s.push_log(
        LogLevel::Success,
        format!(
            "{} [{}] {}（令牌键 {}，{} 字节 DPAPI 密文）",
            if updated {
                "已更新当前账号令牌:"
            } else {
                "已永久保存当前战网账号:"
            },
            saved.region.short_zh(),
            saved.display_name,
            auth_hash,
            token_bytes.len()
        ),
    );
    Ok(saved)
}

fn do_start_capture(
    state: &Arc<Mutex<SharedState>>,
    region: Region,
    display_name: String,
    relogin_account_id: Option<String>,
    close_existing: bool,
) -> Result<()> {
    sync_tracked_tokens(state);

    let (exe_path, config_path, force_setregion, relogin_hash) = {
        let s = state.lock().unwrap();
        let exe = s
            .resolve_bnet_exe()
            .context("未找到 Battle.net.exe，请先在设置中配置战网路径")?;
        let rh = relogin_account_id
            .as_deref()
            .and_then(|id| s.vault.find_by_id(id))
            .map(|p| p.auth_key_hash.clone());
        (
            exe,
            s.config_path.clone(),
            s.vault.settings.force_setregion_arg,
            rh,
        )
    };

    set_busy(
        state,
        Some(format!("正在准备 [{}] 登录环境...", region.short_zh())),
    );

    if close_existing {
        process::close_all_bnet(Duration::from_secs(4))?;
        state.lock().unwrap().tracked_instances.clear();
    } else {
        // Release IPC authority locks so a multi-opened capture window also runs as authoritative
        // and cleanly saves the newly signed-in UnifiedAuth token.
        let _ = process::release_bnet_ipc_authority_locks();
    }

    // If per-region game directory isolation is enabled, bind the capture window to `region`'s
    // dedicated sandbox Agent as well.
    let (isolate_dirs, system_agent_dir, region_agents_dir, legacy_region_db_dir, has_running_same_region) = {
        let s = state.lock().unwrap();
        let has_same = !close_existing && is_region_bnet_running_locked(&s, region);
        (
            s.vault.settings.isolate_game_dirs_by_region,
            s.system_agent_dir.clone(),
            s.region_agents_dir.clone(),
            s.region_db_dir.clone(),
            has_same,
        )
    };
    let mut agent_dat_guard = if isolate_dirs {
        let running_agent = region_agent::ensure_region_agent_running(
            &system_agent_dir,
            &region_agents_dir,
            &legacy_region_db_dir,
            region,
            has_running_same_region,
        )?;
        let sys_dat = region_agent::system_agent_dat_path(&system_agent_dir);
        Some(region_agent::SystemAgentDatRedirectGuard::redirect(
            &sys_dat,
            running_agent.port,
        )?)
    } else {
        None
    };

    // If re-logging in an existing account, remove ONLY its live registry value so Battle.net
    // prompts for fresh login (our vault still keeps the previous backup until capture succeeds).
    if let Some(ref hash) = relogin_hash {
        let _ = registry::delete_unified_auth_token(hash);
    }

    // Snapshot baseline registry tokens & log files BEFORE launching Battle.net.
    let baseline_tokens = registry::list_unified_auth_tokens()?;
    let baseline_logs = bnet_log::snapshot_log_files();

    // Configure clean login on target region with AutoLogin & AutoLoginCN & SingleInstance=false.
    bnet_config::update_config_file(&config_path, |root| {
        apply_clean_login_to_json(root, region);
    })?;

    let spawned_pid = process::spawn_bnet(&exe_path, region, force_setregion)?;

    // Briefly wait (~1s) for the newly launched capture window to finish connecting to its
    // dedicated region Agent before restoring system `Agent.dat`.
    let mut detected_log_file = None;
    if let Some(ref mut guard) = agent_dat_guard {
        let wait_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < wait_deadline {
            if detected_log_file.is_none() {
                detected_log_file = bnet_log::find_new_log_file(&baseline_logs);
            }
            if let Some(ref lp) = detected_log_file {
                if let Some(st) = bnet_log::inspect_log_file(lp) {
                    if st.agent_connected {
                        break;
                    }
                }
            }
            if !process::is_pid_alive(spawned_pid) {
                break;
            }
            thread::sleep(Duration::from_millis(150));
        }
        guard.restore_now();
    }

    let session = CaptureSession {
        target_region: region,
        desired_display_name: display_name.trim().to_string(),
        relogin_account_id,
        spawned_pid,
        baseline_tokens,
        baseline_logs,
        detected_log_file,
        started_at: Instant::now(),
        status_hint: format!(
            "已启动战网 (PID {})，请在战网窗口选择 [{}] 完成一次登录（保持自动登录开启），成功后将自动永久储存。",
            spawned_pid,
            region.label_zh()
        ),
    };

    let mut s = state.lock().unwrap();
    s.busy_message = None;
    s.capture_session = Some(session);
    s.push_log(
        LogLevel::Info,
        format!(
            "进入账号捕获模式：目标大区 [{}]，等待战网 PID {} 完成登录...",
            region.short_zh(),
            spawned_pid
        ),
    );
    Ok(())
}

fn poll_background(state: &Arc<Mutex<SharedState>>) {
    poll_background_with_rescan(state, false);
}

fn poll_background_with_rescan(state: &Arc<Mutex<SharedState>>, force_rescan: bool) {
    let live_pids = process::list_main_bnet_processes();
    let alive_set: HashSet<u32> = live_pids.iter().map(|p| p.pid).collect();
    let cfg_path = state.lock().unwrap().config_path.clone();
    let live_cfg = bnet_config::read_live_state(&cfg_path).ok();

    let (has_capture, auto_sync, pids_to_probe) = {
        let mut s = state.lock().unwrap();
        s.running_bnet_pids = live_pids;
        s.live_config = live_cfg;

        // Prune exited tracked instances & probe timestamps, and update log login confirmations
        s.tracked_instances.retain(|t| alive_set.contains(&t.pid));
        s.last_probe_by_pid.retain(|pid, _| alive_set.contains(pid));
        for inst in &mut s.tracked_instances {
            if !inst.login_confirmed {
                if let Some(ref lp) = inst.log_file {
                    if let Some(st) = bnet_log::inspect_log_file(lp) {
                        if st.login_triggered {
                            inst.login_confirmed = true;
                        }
                        if st.multi_instance_authoritative.is_some() {
                            inst.authoritative = st.multi_instance_authoritative;
                        }
                    }
                }
            }
        }

        let probe_pids = collect_pids_needing_probe(&s, force_rescan);
        (
            s.capture_session.is_some(),
            s.vault.settings.auto_sync_tokens,
            probe_pids,
        )
    };

    if !pids_to_probe.is_empty() {
        reconcile_pids(state, &pids_to_probe, force_rescan);
    }

    if has_capture {
        let _ = try_finish_capture(state, false);
    } else if auto_sync {
        sync_tracked_tokens(state);
    }

    sync_missing_battle_tags(state);
    maybe_refresh_region_db_state(state, force_rescan);
}

/// Checks whether an active `CaptureSession` has observed a completed Battle.net login and
/// permanently saves the captured DPAPI `UnifiedAuth` token blob into `vault.json`.
fn try_finish_capture(state: &Arc<Mutex<SharedState>>, manual_force: bool) -> Result<bool> {
    let (mut capture, config_path) = {
        let s = state.lock().unwrap();
        let Some(c) = s.capture_session.clone() else {
            return Ok(false);
        };
        (c, s.config_path.clone())
    };

    // Detect the newly created log file for the spawned Battle.net process.
    if capture.detected_log_file.is_none() {
        capture.detected_log_file = bnet_log::find_new_log_file(&capture.baseline_logs);
    }
    let log_status: Option<BnetLogStatus> = capture
        .detected_log_file
        .as_deref()
        .and_then(bnet_log::inspect_log_file);

    let live_cfg = bnet_config::read_live_state(&config_path).ok();
    let live_tokens = registry::list_unified_auth_tokens()?;

    // Check if Battle.net has written a saved account name.
    let candidate_account = live_cfg
        .as_ref()
        .and_then(|c| c.primary_account_name.clone())
        .filter(|s| !s.trim().is_empty());

    let mut matched: Option<(String, String, Vec<u8>)> = None;

    if let Some(ref acct) = candidate_account {
        for cand_hash in unified_auth_candidates(acct) {
            if let Some(bytes) = live_tokens.get(&cand_hash) {
                let changed_from_baseline = capture
                    .baseline_tokens
                    .get(&cand_hash)
                    .map(|old| old != bytes)
                    .unwrap_or(true);
                let log_logged_in = log_status
                    .as_ref()
                    .map(|l| l.login_triggered)
                    .unwrap_or(false);

                if changed_from_baseline || log_logged_in || manual_force {
                    matched = Some((acct.clone(), cand_hash, bytes.clone()));
                    break;
                }
            }
        }
    }

    // Fallback: if user manually clicked "立即捕获" or a single new/modified UnifiedAuth entry
    // appeared alongside a known SavedAccountName.
    if matched.is_none() && manual_force {
        if let Some(acct) = candidate_account {
            if let Some((h, b)) = find_live_token_for_account(&acct)? {
                matched = Some((acct, h, b));
            }
        }
    }

    let Some((account_name, auth_hash, token_bytes)) = matched else {
        // Update capture status hint & detect premature exit.
        let mut s = state.lock().unwrap();
        if let Some(ref mut cs) = s.capture_session {
            cs.detected_log_file = capture.detected_log_file;
            if !process::is_pid_alive(cs.spawned_pid) && !manual_force {
                cs.status_hint = "战网进程已关闭，尚未检测到新的持久令牌。可重新发起添加或点击取消。".into();
            } else if let Some(ref st) = log_status {
                if st.login_triggered {
                    cs.status_hint =
                        "检测到登录已完成，正在等待战网写入 UnifiedAuth 持久令牌...".into();
                } else if let Some(r) = st.region_configured {
                    cs.status_hint = format!(
                        "战网已就绪 (当前区域 {})，请在窗口中完成登录...",
                        r.label_zh()
                    );
                }
            }
        }
        if manual_force {
            anyhow::bail!("尚未在 Battle.net.config 和 UnifiedAuth 注册表中检测到新的有效登录令牌，请确认已完成登录并勾选了自动保持登录。");
        }
        return Ok(false);
    };

    // Determine effective server region (prefer EnvironmentManager's connected BGS region from log).
    let effective_region = log_status
        .as_ref()
        .and_then(|l| l.region_configured)
        .or_else(|| live_cfg.as_ref().and_then(|c| c.last_login_region))
        .unwrap_or(capture.target_region);
    let entity_id = log_status.as_ref().and_then(|l| l.entity_id.clone());
    let battle_tag = bnet_cache::find_battle_tag_for_account(
        &account_name,
        effective_region,
        entity_id.as_deref(),
    );

    let mut s = state.lock().unwrap();
    let profile_id = if let Some(ref existing_id) = capture.relogin_account_id {
        if let Some(existing) = s.vault.find_by_id_mut(existing_id) {
            existing.account_name = account_name.clone();
            existing.region = effective_region;
            existing.auth_key_hash = auth_hash.clone();
            existing.set_token_bytes(&token_bytes);
            if entity_id.is_some() {
                existing.entity_id = entity_id.clone();
            }
            if let Some(ref tag) = battle_tag {
                existing.apply_battle_tag(tag);
            }
            existing.id.clone()
        } else {
            let (id, _) = s.vault.upsert_account(
                Some(capture.desired_display_name.clone()),
                account_name.clone(),
                effective_region,
                auth_hash.clone(),
                &token_bytes,
                entity_id,
                battle_tag,
            );
            id
        }
    } else {
        let desired = if capture.desired_display_name.is_empty() {
            None
        } else {
            Some(capture.desired_display_name.clone())
        };
        let (id, _) = s.vault.upsert_account(
            desired,
            account_name.clone(),
            effective_region,
            auth_hash.clone(),
            &token_bytes,
            entity_id,
            battle_tag,
        );
        id
    };

    let vp = s.vault_path.clone();
    storage::save_vault(&vp, &s.vault)?;
    let saved_name = s
        .vault
        .find_by_id(&profile_id)
        .map(|p| p.display_name.clone())
        .unwrap_or_default();

    // Track the live PID we spawned for this capture!
    if process::is_pid_alive(capture.spawned_pid) {
        s.tracked_instances.retain(|t| t.pid != capture.spawned_pid);
        s.tracked_instances.push(TrackedInstance {
            pid: capture.spawned_pid,
            account_id: profile_id.clone(),
            auth_key_hash: auth_hash.clone(),
            started_at: storage::now_string(),
            log_file: capture.detected_log_file,
            login_confirmed: true,
            authoritative: log_status.and_then(|l| l.multi_instance_authoritative),
        });
    }
    s.last_launched_by_hash.insert(auth_hash.clone(), profile_id);
    s.capture_session = None;
    s.push_log(
        LogLevel::Success,
        format!(
            "已自动捕获并永久储存账号 [{}] {}（令牌键 {}，{} 字节）！",
            effective_region.short_zh(),
            saved_name,
            auth_hash,
            token_bytes.len()
        ),
    );
    Ok(true)
}

/// Automatically syncs any refreshed DPAPI `UnifiedAuth` token written by Battle.net back into
/// our local vault when a tracked running instance uniquely owns that `auth_key_hash`.
fn sync_tracked_tokens(state: &Arc<Mutex<SharedState>>) {
    let candidates: Vec<(String, String)> = {
        let s = state.lock().unwrap();
        if s.capture_session.is_some() || !s.vault.settings.auto_sync_tokens {
            return;
        }
        // Count how many running instances currently share each hash; only sync unambiguous hashes.
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for inst in &s.tracked_instances {
            *counts.entry(inst.auth_key_hash.as_str()).or_insert(0) += 1;
        }
        s.tracked_instances
            .iter()
            .filter(|inst| counts.get(inst.auth_key_hash.as_str()).copied() == Some(1))
            .filter(|inst| {
                s.last_launched_by_hash
                    .get(&inst.auth_key_hash)
                    .map(|id| id == &inst.account_id)
                    .unwrap_or(true)
            })
            .map(|inst| (inst.account_id.clone(), inst.auth_key_hash.clone()))
            .collect()
    };

    if candidates.is_empty() {
        return;
    }

    let mut updates: Vec<(String, Vec<u8>)> = Vec::new();
    for (account_id, hash) in candidates {
        if let Ok(Some(live_bytes)) = registry::read_unified_auth_token(&hash) {
            if !live_bytes.is_empty() {
                updates.push((account_id, live_bytes));
            }
        }
    }

    if updates.is_empty() {
        return;
    }

    let mut s = state.lock().unwrap();
    let mut dirty = false;
    for (account_id, live_bytes) in updates {
        if let Some(profile) = s.vault.find_by_id_mut(&account_id) {
            let differs = profile
                .token_bytes()
                .map(|old| old != live_bytes)
                .unwrap_or(true);
            if differs {
                let name = profile.display_name.clone();
                profile.set_token_bytes(&live_bytes);
                dirty = true;
                s.push_log(
                    LogLevel::Info,
                    format!("已自动同步账号「{}」刷新后的最新持久令牌。", name),
                );
            }
        }
    }
    if dirty {
        let vp = s.vault_path.clone();
        let _ = storage::save_vault(&vp, &s.vault);
    }
}

fn find_live_token_for_account(account_name: &str) -> Result<Option<(String, Vec<u8>)>> {
    for hash in unified_auth_candidates(account_name) {
        if let Some(bytes) = registry::read_unified_auth_token(&hash)? {
            return Ok(Some((hash, bytes)));
        }
    }
    Ok(None)
}

fn backfill_battle_tags(vault: &mut VaultData) -> bool {
    let needs_check = vault
        .accounts
        .iter()
        .any(|a| a.battle_tag.is_none() || a.is_using_fallback_display_name());
    if !needs_check {
        return false;
    }

    let entries = bnet_cache::load_live_login_cache();
    if entries.is_empty() {
        return false;
    }

    let mut changed = false;
    for acct in &mut vault.accounts {
        if let Some(tag) = bnet_cache::lookup_battle_tag(
            &entries,
            &acct.account_name,
            acct.region,
            acct.entity_id.as_deref(),
        ) {
            if acct.apply_battle_tag(&tag) {
                changed = true;
            }
        }
    }
    changed
}

fn sync_missing_battle_tags(state: &Arc<Mutex<SharedState>>) {
    let needs_check = {
        let s = state.lock().unwrap();
        s.vault
            .accounts
            .iter()
            .any(|a| a.battle_tag.is_none() || a.is_using_fallback_display_name())
    };
    if !needs_check {
        return;
    }

    let entries = bnet_cache::load_live_login_cache();
    if entries.is_empty() {
        return;
    }

    let mut s = state.lock().unwrap();
    let mut changed = false;
    for acct in &mut s.vault.accounts {
        if let Some(tag) = bnet_cache::lookup_battle_tag(
            &entries,
            &acct.account_name,
            acct.region,
            acct.entity_id.as_deref(),
        ) {
            if acct.apply_battle_tag(&tag) {
                changed = true;
            }
        }
    }
    if changed {
        let vp = s.vault_path.clone();
        let _ = storage::save_vault(&vp, &s.vault);
    }
}

fn collect_pids_needing_probe(s: &SharedState, force_rescan: bool) -> Vec<u32> {
    if s.vault.accounts.is_empty() || s.capture_session.is_some() {
        return Vec::new();
    }
    let now = Instant::now();
    let mut pids = Vec::new();
    for proc_info in &s.running_bnet_pids {
        let pid = proc_info.pid;
        let already_confirmed = s
            .tracked_instances
            .iter()
            .any(|t| t.pid == pid && t.login_confirmed);
        if already_confirmed && !force_rescan {
            continue;
        }
        if !force_rescan {
            if let Some(last) = s.last_probe_by_pid.get(&pid) {
                if now.duration_since(*last) < Duration::from_secs(3) {
                    continue;
                }
            }
        }
        pids.push(pid);
    }
    pids
}

fn reconcile_running_instances_locked(s: &mut SharedState, force_rescan: bool) -> usize {
    let pids = collect_pids_needing_probe(s, force_rescan);
    if pids.is_empty() {
        return 0;
    }
    let Ok(discovered) = process::inspect_bnet_processes(&pids) else {
        return 0;
    };
    apply_discovered_instances(s, discovered)
}

fn reconcile_pids(state: &Arc<Mutex<SharedState>>, pids: &[u32], _force_rescan: bool) {
    let Ok(discovered) = process::inspect_bnet_processes(pids) else {
        return;
    };
    let mut s = state.lock().unwrap();
    apply_discovered_instances(&mut s, discovered);
}

fn apply_discovered_instances(
    s: &mut SharedState,
    discovered: Vec<process::DiscoveredBnetProcess>,
) -> usize {
    let now = Instant::now();
    for d in &discovered {
        s.last_probe_by_pid.insert(d.pid, now);
    }

    let extra_logs: Vec<PathBuf> = discovered
        .iter()
        .filter_map(|d| d.log_file.clone())
        .collect();
    let cache_entries = bnet_cache::load_login_cache_with_extra(&extra_logs);

    let mut vault_dirty = false;
    let mut recognized = 0usize;

    for d in discovered {
        let log_status = d.log_file.as_deref().and_then(bnet_log::inspect_log_file);
        let region = log_status
            .as_ref()
            .and_then(|st| st.region_configured.or(st.account_site_region));
        let log_entity_lo = log_status
            .as_ref()
            .and_then(|st| st.entity_id.as_deref())
            .and_then(bnet_cache::parse_entity_account_id_lo);
        let account_id_lo = d.account_id_lo.or(log_entity_lo);

        let Some(lo) = account_id_lo else {
            // Update log file on an existing tracked instance if it was missing.
            if let Some(inst) = s.tracked_instances.iter_mut().find(|t| t.pid == d.pid) {
                if inst.log_file.is_none() {
                    inst.log_file = d.log_file;
                }
            }
            continue;
        };

        let Some(acct_idx) = match_account_for_running_instance(
            &s.vault.accounts,
            &cache_entries,
            lo,
            region,
        ) else {
            continue;
        };

        // Backfill entity_id / battle_tag if discovered and not yet saved.
        {
            let acct = &mut s.vault.accounts[acct_idx];
            if acct.entity_id.is_none() {
                acct.entity_id = Some(
                    log_status
                        .as_ref()
                        .and_then(|st| st.entity_id.clone())
                        .unwrap_or_else(|| format!("1:0:{:x}", lo)),
                );
                vault_dirty = true;
            }
            if let Some(tag) = bnet_cache::lookup_battle_tag(
                &cache_entries,
                &acct.account_name,
                acct.region,
                acct.entity_id.as_deref(),
            ) {
                if acct.apply_battle_tag(&tag) {
                    vault_dirty = true;
                }
            }
        }

        let acct = &s.vault.accounts[acct_idx];
        let login_confirmed = d.has_open_account_db
            || log_status
                .as_ref()
                .map(|st| st.login_triggered)
                .unwrap_or(false);
        let authoritative = log_status
            .as_ref()
            .and_then(|st| st.multi_instance_authoritative);

        if let Some(existing) = s.tracked_instances.iter_mut().find(|t| t.pid == d.pid) {
            existing.account_id = acct.id.clone();
            existing.auth_key_hash = acct.auth_key_hash.clone();
            if existing.log_file.is_none() {
                existing.log_file = d.log_file;
            }
            if login_confirmed {
                existing.login_confirmed = true;
            }
            if authoritative.is_some() {
                existing.authoritative = authoritative;
            }
        } else {
            s.tracked_instances.push(TrackedInstance {
                pid: d.pid,
                account_id: acct.id.clone(),
                auth_key_hash: acct.auth_key_hash.clone(),
                started_at: d.started_at.unwrap_or_else(storage::now_string),
                log_file: d.log_file,
                login_confirmed,
                authoritative,
            });
            recognized += 1;
        }
    }

    if vault_dirty {
        let vp = s.vault_path.clone();
        let _ = storage::save_vault(&vp, &s.vault);
    }

    recognized
}

/// Maps a running Battle.net instance's `(account_id_lo, region)` back to an index in `accounts`.
pub fn match_account_for_running_instance(
    accounts: &[AccountProfile],
    cache_entries: &[bnet_cache::CachedLoginEntry],
    account_id_lo: i64,
    region: Option<Region>,
) -> Option<usize> {
    // 1. Exact match via stored `entity_id` + region
    if let Some(reg) = region {
        if let Some(idx) = accounts.iter().position(|a| {
            a.region == reg
                && a.entity_id
                    .as_deref()
                    .and_then(bnet_cache::parse_entity_account_id_lo)
                    == Some(account_id_lo)
        }) {
            return Some(idx);
        }
    }

    // 2. Match via CachedData.db `login_cache` (account_id_lo -> name_hash) + region
    let matching_hashes: HashSet<&str> = cache_entries
        .iter()
        .filter(|e| e.account_id_lo == account_id_lo)
        .map(|e| e.name_hash.as_str())
        .collect();

    if let Some(reg) = region {
        if !matching_hashes.is_empty() {
            if let Some(idx) = accounts.iter().position(|a| {
                a.region == reg
                    && matching_hashes
                        .contains(bnet_cache::login_cache_name_hash(&a.account_name).as_str())
            }) {
                return Some(idx);
            }
        }
    }

    // 3. Fallback: unambiguous match via stored `entity_id` alone
    let by_entity: Vec<usize> = accounts
        .iter()
        .enumerate()
        .filter(|(_, a)| {
            a.entity_id
                .as_deref()
                .and_then(bnet_cache::parse_entity_account_id_lo)
                == Some(account_id_lo)
        })
        .map(|(i, _)| i)
        .collect();
    if by_entity.len() == 1 {
        return Some(by_entity[0]);
    }

    // 4. Fallback: match via CachedData.db `name_hash` (preferring cache entry's environment region)
    if !matching_hashes.is_empty() {
        let by_hash: Vec<usize> = accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| {
                matching_hashes
                    .contains(bnet_cache::login_cache_name_hash(&a.account_name).as_str())
            })
            .map(|(i, _)| i)
            .collect();
        if by_hash.len() == 1 {
            return Some(by_hash[0]);
        }
        if by_hash.len() > 1 {
            if let Some(cache_env) = cache_entries
                .iter()
                .find(|e| e.account_id_lo == account_id_lo)
                .map(|e| e.environment.as_str())
            {
                if let Some(&idx) = by_hash
                    .iter()
                    .find(|&&i| accounts[i].region.bgs_address().eq_ignore_ascii_case(cache_env))
                {
                    return Some(idx);
                }
            }
        }
    }

    None
}

// ============================================================================
// Per-Region Isolated Agent & Game Directory (`region_agents\<REGION>\`) Lifecycle
// ============================================================================

fn is_region_bnet_running_locked(s: &SharedState, region: Region) -> bool {
    let tracked_same = s.tracked_instances.iter().any(|inst| {
        s.vault
            .find_by_id(&inst.account_id)
            .map(|a| a.region == region)
            .unwrap_or(false)
    });
    if tracked_same {
        return true;
    }
    // Conservative guard: if there is an untracked Battle.net process alive AND this region's
    // sandbox Agent is currently running, treat this region as active to avoid interrupting it.
    let has_untracked = s
        .running_bnet_pids
        .iter()
        .any(|p| !s.tracked_instances.iter().any(|t| t.pid == p.pid));
    if has_untracked {
        let agent_alive = !region_agent::find_running_region_agent_pids(&s.region_agents_dir, region)
            .is_empty();
        if agent_alive {
            return true;
        }
    }
    false
}

/// Initializes per-region isolated Agent sandboxes without touching any running processes:
/// creates a one-time backup of the system `product.db`, migrates any legacy `region_dbs`,
/// and ensures all 4 regions' databases can be configured independently.
fn initialize_region_db_isolation(state: &Arc<Mutex<SharedState>>) -> Result<()> {
    let (system_agent_dir, product_db_path, region_agents_dir, legacy_region_db_dir) = {
        let s = state.lock().unwrap();
        (
            s.system_agent_dir.clone(),
            s.product_db_path.clone(),
            s.region_agents_dir.clone(),
            s.region_db_dir.clone(),
        )
    };

    if !product_db_path.is_file() {
        let mut s = state.lock().unwrap();
        s.push_log(
            LogLevel::Warn,
            format!(
                "已启用按大区独立 Agent 与游戏目录，但暂未检测到 {}（待战网生成后将自动接管）。",
                product_db_path.display()
            ),
        );
        return Ok(());
    }

    region_agent::migrate_legacy_region_dbs(
        &system_agent_dir,
        &region_agents_dir,
        &legacy_region_db_dir,
    );

    // Seed CN & KR (or current region) if no region DB exists yet so the user immediately sees entries.
    let any_exists = Region::ALL
        .iter()
        .any(|&r| region_agent::region_product_db_path(&region_agents_dir, r).is_file());
    if !any_exists {
        let current_region = {
            let s = state.lock().unwrap();
            s.live_config
                .as_ref()
                .and_then(|c| c.last_login_region)
                .unwrap_or(Region::Cn)
        };
        let _ = region_agent::ensure_region_product_db_exists(
            &system_agent_dir,
            &region_agents_dir,
            &legacy_region_db_dir,
            current_region,
        );
    }

    refresh_region_db_state(state);

    let mut s = state.lock().unwrap();
    let vp = s.vault_path.clone();
    storage::save_vault(&vp, &s.vault)?;
    s.push_log(
        LogLevel::Success,
        "已启用按大区独立 Agent 与游戏目录（支持一键切服与跨服同时多开，各区独立端口互不干扰）。",
    );
    Ok(())
}

fn do_sync_live_db_to_region(state: &Arc<Mutex<SharedState>>, region: Region) -> Result<()> {
    let (system_agent_dir, product_db_path, region_agents_dir, legacy_region_db_dir, region_running) = {
        let s = state.lock().unwrap();
        (
            s.system_agent_dir.clone(),
            s.product_db_path.clone(),
            s.region_agents_dir.clone(),
            s.region_db_dir.clone(),
            is_region_bnet_running_locked(&s, region),
        )
    };

    if !product_db_path.is_file() {
        anyhow::bail!("找不到系统战网游戏数据库: {}", product_db_path.display());
    }
    product_db::ensure_original_backup(&product_db_path, &legacy_region_db_dir)?;
    let bytes = std::fs::read(&product_db_path)
        .with_context(|| format!("读取系统 product.db 失败: {}", product_db_path.display()))?;
    let _ = product_db::parse_products(&bytes)?;

    let db_path = region_agent::region_product_db_path(&region_agents_dir, region);
    let pending_path = region_agent::region_pending_db_path(&region_agents_dir, region);

    if region_running {
        product_db::write_atomic_hidden_safe(&pending_path, &bytes, false)?;
    } else {
        region_agent::stop_region_agent(&region_agents_dir, region)?;
        product_db::write_atomic_hidden_safe(&db_path, &bytes, false)?;
        let _ = std::fs::remove_file(&pending_path);
        // Also prepare/refresh sandbox metadata lazily when stopped.
        let _ = region_agent::ensure_region_product_db_exists(
            &system_agent_dir,
            &region_agents_dir,
            &legacy_region_db_dir,
            region,
        );
    }

    refresh_region_db_state(state);

    let mut s = state.lock().unwrap();
    let auto_enabled = !s.vault.settings.isolate_game_dirs_by_region;
    s.vault.settings.isolate_game_dirs_by_region = true;
    let vp = s.vault_path.clone();
    let _ = storage::save_vault(&vp, &s.vault);
    s.push_log(
        LogLevel::Success,
        format!(
            "已将系统战网游戏目录同步到 [{}] 独立库{}{}。",
            region.short_zh(),
            if region_running {
                "（该区战网运行中，将在下次启动该区时生效）"
            } else {
                ""
            },
            if auto_enabled {
                "（已自动启用按大区独立游戏目录）"
            } else {
                ""
            }
        ),
    );
    Ok(())
}

fn do_patch_region_game_path(
    state: &Arc<Mutex<SharedState>>,
    region: Region,
    uid: &str,
    new_path: &str,
) -> Result<()> {
    let normalized = product_db::normalize_agent_install_path(new_path);
    if normalized.is_empty() {
        anyhow::bail!("游戏目录不能为空");
    }

    let (
        system_agent_dir,
        region_agents_dir,
        legacy_region_db_dir,
        was_isolated,
        region_running,
    ) = {
        let s = state.lock().unwrap();
        (
            s.system_agent_dir.clone(),
            s.region_agents_dir.clone(),
            s.region_db_dir.clone(),
            s.vault.settings.isolate_game_dirs_by_region,
            is_region_bnet_running_locked(&s, region),
        )
    };

    if !was_isolated {
        region_agent::migrate_legacy_region_dbs(
            &system_agent_dir,
            &region_agents_dir,
            &legacy_region_db_dir,
        );
        let mut s = state.lock().unwrap();
        s.vault.settings.isolate_game_dirs_by_region = true;
        let vp = s.vault_path.clone();
        let _ = storage::save_vault(&vp, &s.vault);
    }

    let db_path = region_agent::ensure_region_product_db_exists(
        &system_agent_dir,
        &region_agents_dir,
        &legacy_region_db_dir,
        region,
    )?;
    let pending_path = region_agent::region_pending_db_path(&region_agents_dir, region);
    let source_path = if pending_path.is_file() {
        &pending_path
    } else {
        &db_path
    };

    let source_bytes = std::fs::read(source_path)
        .with_context(|| format!("读取 [{}] 游戏库失败: {}", region.short_zh(), source_path.display()))?;
    let patched = product_db::patch_product_install_path(&source_bytes, uid, &normalized)?;
    let auto_note = if !was_isolated {
        "（已自动启用按大区独立游戏目录）"
    } else {
        ""
    };

    if region_running {
        // Never interrupt a running Battle.net or game in this region; apply cleanly on next launch.
        product_db::write_atomic_hidden_safe(&pending_path, &patched, false)?;
        let mut s = state.lock().unwrap();
        s.push_log(
            LogLevel::Info,
            format!(
                "已保存 [{}] 游戏 {} 的独立目录为 {}{}；该大区战网正在运行，将在下次切换或重启该大区时生效（不影响其他大区）。",
                region.short_zh(),
                uid,
                normalized,
                auto_note
            ),
        );
    } else {
        // Stop ONLY this region's idle sandbox Agent (never touches system Agent or other regions).
        region_agent::stop_region_agent(&region_agents_dir, region)?;
        product_db::write_atomic_hidden_safe(&db_path, &patched, false)?;
        let _ = std::fs::remove_file(&pending_path);
        let mut s = state.lock().unwrap();
        s.push_log(
            LogLevel::Success,
            format!(
                "已更新 [{}] 游戏 {} 的独立目录为 {} 并立即生效{}。",
                region.short_zh(),
                uid,
                normalized,
                auto_note
            ),
        );
    }

    refresh_region_db_state(state);
    Ok(())
}

fn do_restore_original_product_db(state: &Arc<Mutex<SharedState>>) -> Result<()> {
    if !process::list_main_bnet_processes().is_empty() {
        anyhow::bail!("检测到战网客户端正在运行，请先关闭战网后再恢复系统原始游戏目录备份");
    }

    let (live_db_path, region_db_dir) = {
        let s = state.lock().unwrap();
        (s.product_db_path.clone(), s.region_db_dir.clone())
    };

    process::close_all_agent(Duration::from_millis(1500))?;
    product_db::restore_original_backup(&live_db_path, &region_db_dir)?;

    {
        let mut s = state.lock().unwrap();
        s.vault.pending_game_dir_apply = false;
        let vp = s.vault_path.clone();
        let _ = storage::save_vault(&vp, &s.vault);
        s.push_log(LogLevel::Success, "已恢复系统原始战网 product.db 备份。");
    }

    refresh_region_db_state(state);
    Ok(())
}

fn refresh_region_db_state(state: &Arc<Mutex<SharedState>>) {
    let (live_db_path, region_agents_dir, legacy_region_db_dir) = {
        let s = state.lock().unwrap();
        (
            s.product_db_path.clone(),
            s.region_agents_dir.clone(),
            s.region_db_dir.clone(),
        )
    };
    let summaries = region_agent::load_all_region_agent_summaries(&region_agents_dir);
    let live_games = product_db::read_games_from_file(&live_db_path).unwrap_or_default();
    let has_bak = product_db::original_backup_path(&legacy_region_db_dir).is_file();

    let mut s = state.lock().unwrap();
    s.region_db_summaries = summaries;
    s.live_games = live_games;
    s.has_original_db_backup = has_bak;
    s.last_region_summary_refresh = Some(Instant::now());
}

fn maybe_refresh_region_db_state(state: &Arc<Mutex<SharedState>>, force: bool) {
    let should_refresh = {
        let s = state.lock().unwrap();
        force
            || s.last_region_summary_refresh
                .map(|t| t.elapsed() >= Duration::from_secs(5))
                .unwrap_or(true)
    };
    if should_refresh {
        refresh_region_db_state(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bnet_cache::CachedLoginEntry;

    #[test]
    fn matches_running_instance_by_entity_id_and_region_and_cache() {
        let mut vault = VaultData::default();
        vault.upsert_account(
            Some("CNMain#1001".into()),
            "user@example.com".into(),
            Region::Cn,
            "11111111".into(),
            b"t1",
            Some("1:0:d1a7106".into()),
            Some("CNMain#1001".into()),
        );
        vault.upsert_account(
            Some("KRAlt#2002".into()),
            "global@example.com".into(),
            Region::Kr,
            "22222222".into(),
            b"t2",
            None, // entity_id missing -> should match via CachedData.db
            Some("KRAlt#2002".into()),
        );
        vault.upsert_account(
            Some("USAlt#2002".into()),
            "global@example.com".into(),
            Region::Us,
            "22222222".into(),
            b"t3",
            None,
            Some("USAlt#2002".into()),
        );

        let cache = vec![CachedLoginEntry {
            name_hash: bnet_cache::login_cache_name_hash("global@example.com"),
            environment: "kr.actual.battle.net".into(),
            battle_tag: "KRAlt#2002".into(),
            account_id_lo: 1_516_396_952,
            connected_environments: "EU,KR,US,XX".into(),
        }];

        // Direct entity_id match
        assert_eq!(
            match_account_for_running_instance(&vault.accounts, &cache, 0x0d1a_7106, Some(Region::Cn)),
            Some(0)
        );
        // Same global account disambiguated by region KR vs US via CachedData.db
        assert_eq!(
            match_account_for_running_instance(&vault.accounts, &cache, 1_516_396_952, Some(Region::Kr)),
            Some(1)
        );
        assert_eq!(
            match_account_for_running_instance(&vault.accounts, &cache, 1_516_396_952, Some(Region::Us)),
            Some(2)
        );
        // Unknown account returns None
        assert_eq!(
            match_account_for_running_instance(&vault.accounts, &cache, 999_999_999, Some(Region::Cn)),
            None
        );
    }
}
