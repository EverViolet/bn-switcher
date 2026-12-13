use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, BOOL, DUPLICATE_CLOSE_SOURCE, DUPLICATE_SAME_ACCESS, FILETIME,
    HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, NTSTATUS,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileType, GetFinalPathNameByHandleW, FILE_TYPE_DISK,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
    TerminateProcess, WaitForSingleObject, PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, SetForegroundWindow,
    ShowWindow, SW_RESTORE, WM_CLOSE,
};

use crate::region::Region;

/// Information about a main Battle.net desktop process (excluding CEF child processes).
#[derive(Debug, Clone)]
pub struct BnetProcessInfo {
    pub pid: u32,
}

/// Enumerates all running `Battle.net.exe` processes and separates top-level main instances
/// from CEF helper subprocesses (`--type=gpu-process` / `--type=renderer` / `--type=utility`).
///
/// Every CEF helper spawned by a Battle.net instance has that main instance's PID as its
/// `th32ParentProcessID`. Therefore, a `Battle.net.exe` whose parent is NOT another `Battle.net.exe`
/// is a top-level Battle.net client window instance.
pub fn list_main_bnet_processes() -> Vec<BnetProcessInfo> {
    let all = snapshot_bnet_entries();
    let all_pids: HashSet<u32> = all.iter().map(|(pid, _)| *pid).collect();

    let mut mains: Vec<BnetProcessInfo> = all
        .into_iter()
        .filter(|(_, ppid)| !all_pids.contains(ppid))
        .map(|(pid, _)| BnetProcessInfo { pid })
        .collect();
    mains.sort_by_key(|p| p.pid);
    mains
}

/// Returns all `Battle.net.exe` PIDs (both main instances and CEF helpers).
pub fn list_all_bnet_pids() -> Vec<u32> {
    snapshot_bnet_entries().into_iter().map(|(pid, _)| pid).collect()
}

/// Returns all running `Agent.exe` (Battle.net Update Agent) PIDs.
pub fn list_agent_pids() -> Vec<u32> {
    snapshot_process_entries_by_name("Agent.exe")
        .into_iter()
        .map(|(pid, _)| pid)
        .collect()
}

/// Returns all running `Agent.exe` processes along with their full executable image path.
pub fn list_agent_processes() -> Vec<(u32, Option<PathBuf>)> {
    list_agent_pids()
        .into_iter()
        .map(|pid| (pid, query_process_image_path(pid)))
        .collect()
}

/// Queries the full Win32 executable path of `pid` without requiring admin privileges.
pub fn query_process_image_path(pid: u32) -> Option<PathBuf> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }
}

/// Returns whether any Windows process with `pid` is still running.
pub fn is_any_pid_alive(pid: u32) -> bool {
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return false;
        }
        let wait = WaitForSingleObject(handle, 0);
        CloseHandle(handle);
        // WAIT_TIMEOUT (0x102) means the process has not exited yet.
        wait == 0x0000_0102
    }
}

fn snapshot_bnet_entries() -> Vec<(u32, u32)> {
    snapshot_process_entries_by_name("Battle.net.exe")
}

fn snapshot_process_entries_by_name(target_exe: &str) -> Vec<(u32, u32)> {
    let mut results = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return results;
        }

        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let exe = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if exe.eq_ignore_ascii_case(target_exe) {
                    results.push((entry.th32ProcessID, entry.th32ParentProcessID));
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    results
}

/// Returns whether a specific PID is still running.
pub fn is_pid_alive(pid: u32) -> bool {
    snapshot_bnet_entries().iter().any(|&(p, _)| p == pid)
}

/// Brings the visible top-level window of `pid` to the foreground.
pub fn focus_bnet_pid(pid: u32) -> bool {
    let hwnds = find_top_level_windows(pid, true);
    if let Some(&hwnd) = hwnds.first() {
        unsafe {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
        true
    } else {
        // Retry including hidden/tray windows
        let all = find_top_level_windows(pid, false);
        if let Some(&hwnd) = all.first() {
            unsafe {
                ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
            }
            true
        } else {
            false
        }
    }
}

/// Gracefully closes a single Battle.net instance (via `WM_CLOSE`, then `TerminateProcess` fallback
/// on the main PID and its child CEF processes).
pub fn close_bnet_pid(pid: u32, graceful_timeout: Duration) -> Result<()> {
    for hwnd in find_top_level_windows(pid, false) {
        unsafe {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
    }

    let deadline = Instant::now() + graceful_timeout;
    while Instant::now() < deadline {
        if !is_pid_alive(pid) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(120));
    }

    // Collect the main PID and any direct Battle.net CEF children and terminate cleanly.
    let all = snapshot_bnet_entries();
    let targets: Vec<u32> = all
        .into_iter()
        .filter(|&(p, pp)| p == pid || pp == pid)
        .map(|(p, _)| p)
        .collect();

    for target_pid in targets {
        terminate_pid(target_pid);
    }

    // Wait briefly so OS releases file locks (especially `Battle.net.config`).
    let wait_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < wait_deadline && is_pid_alive(pid) {
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Gracefully closes ALL running Battle.net instances and waits until every `Battle.net.exe` exits
/// so no exiting process can overwrite `Battle.net.config` after we modify it.
pub fn close_all_bnet(graceful_timeout: Duration) -> Result<()> {
    let mains = list_main_bnet_processes();
    if mains.is_empty() {
        return Ok(());
    }

    for proc_info in &mains {
        for hwnd in find_top_level_windows(proc_info.pid, false) {
            unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
    }

    let deadline = Instant::now() + graceful_timeout;
    while Instant::now() < deadline {
        if list_all_bnet_pids().is_empty() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(120));
    }

    // Force-terminate remaining Battle.net.exe processes
    for pid in list_all_bnet_pids() {
        terminate_pid(pid);
    }

    let wait_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < wait_deadline && !list_all_bnet_pids().is_empty() {
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Closes all running `Agent.exe` (Battle.net Update Agent) processes so `product.db`
/// is flushed and safe to swap across regions. Should only be called when no `Battle.net.exe`
/// is running.
pub fn close_all_agent(graceful_timeout: Duration) -> Result<()> {
    let pids = list_agent_pids();
    close_agent_pids(&pids, graceful_timeout)
}

/// Closes only the specified `Agent.exe` PIDs without affecting other running `Agent.exe` instances.
pub fn close_agent_pids(target_pids: &[u32], graceful_timeout: Duration) -> Result<()> {
    if target_pids.is_empty() {
        return Ok(());
    }
    let alive_targets = || -> Vec<u32> {
        target_pids
            .iter()
            .copied()
            .filter(|&pid| is_any_pid_alive(pid))
            .collect()
    };

    let current = alive_targets();
    if current.is_empty() {
        return Ok(());
    }

    let mut posted_close = false;
    for &pid in &current {
        for hwnd in find_top_level_windows(pid, false) {
            unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
            posted_close = true;
        }
    }

    let wait_budget = if posted_close {
        graceful_timeout
    } else {
        graceful_timeout.min(Duration::from_millis(250))
    };
    let deadline = Instant::now() + wait_budget;
    while Instant::now() < deadline {
        if alive_targets().is_empty() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(80));
    }

    for pid in alive_targets() {
        terminate_pid(pid);
    }

    let wait_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < wait_deadline && !alive_targets().is_empty() {
        thread::sleep(Duration::from_millis(100));
    }

    let remaining = alive_targets();
    if !remaining.is_empty() {
        anyhow::bail!(
            "未能关闭 Battle.net Update Agent (PID {:?})，可能是权限不足（请尝试以与战网相同权限运行切换器）",
            remaining
        );
    }
    Ok(())
}

fn terminate_pid(pid: u32) {
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
        if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
            TerminateProcess(handle, 0);
            WaitForSingleObject(handle, 1500);
            CloseHandle(handle);
        }
    }
}

struct EnumData {
    target_pid: u32,
    visible_only: bool,
    hwnds: Vec<HWND>,
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let data = &mut *(lparam as *mut EnumData);
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == data.target_pid {
        if !data.visible_only || IsWindowVisible(hwnd) != 0 {
            data.hwnds.push(hwnd);
        }
    }
    1
}

fn find_top_level_windows(pid: u32, visible_only: bool) -> Vec<HWND> {
    let mut data = EnumData {
        target_pid: pid,
        visible_only,
        hwnds: Vec::new(),
    };
    unsafe {
        EnumWindows(Some(enum_windows_proc), &mut data as *mut EnumData as LPARAM);
    }
    data.hwnds
}

/// Spawns `Battle.net.exe` directly and returns the launched main process PID.
///
/// When `force_setregion_arg` is `false` (recommended default), Battle.net reads
/// `Services.LastLoginRegion` / `LastLoginAddress` / `LastLoginTassadar` directly from
/// `Battle.net.config` (`EnvironmentManagerImpl::SetInitialized @ 0x101fad21`), which avoids
/// triggering `DeleteToken()` (`0x101facce`) and preserves `AllowedRegions = CN;US;EU;KR`.
pub fn spawn_bnet(
    exe_path: &Path,
    region: Region,
    force_setregion_arg: bool,
) -> Result<u32> {
    if !exe_path.is_file() {
        anyhow::bail!("找不到战网可执行文件: {}", exe_path.display());
    }

    let mut cmd = Command::new(exe_path);
    if let Some(dir) = exe_path.parent() {
        cmd.current_dir(dir);
    }
    if force_setregion_arg {
        cmd.arg(format!("--setregion={}", region.code()));
    }

    let child = cmd
        .spawn()
        .with_context(|| format!("启动战网失败: {}", exe_path.display()))?;
    Ok(child.id())
}

// ============================================================================
// Battle.net IPC Authority Lock Release (Enables Auto-Login in Multi-Instance)
// ============================================================================
//
// Reverse-engineered from `battle.net.dll` (2.54.0.18074):
// - `BattleNetLogin::HasToken()` (`0x102bac64`) calls `Backend::IsAuthoritative()` BEFORE
//   reading `HKCU\...\UnifiedAuth`. When `authoritative == false` (every 2nd+ multi-instance
//   process), `HasToken()` returns false and `LoginController::PerformLoginUI()` (`0x104bb7e6`)
//   deletes the registry token and pops up the password / NetEase login screen.
// - `authoritative == true` is granted iff a newly started Battle.net creates BOTH:
//     1) Mutant  `...\User:<user>:Battle.net IPC Queue Lock`   (`0x10586491`, CreateMutexW)
//     2) Section `...\User:<user>:Battle.net IPC Queue`        (`0x101dd788`, CreateFileMappingA)
//   without `ERROR_ALREADY_EXISTS`.
// - Existing Battle.net instances keep their mapped memory view alive even after their named
//   handle to the Section and Mutex are closed via `DuplicateHandle(DUPLICATE_CLOSE_SOURCE)`.
//   Closing only those two IPC authority lock handles across running `Battle.net.exe` processes
//   allows the next launched Battle.net instance to acquire `authoritative = true` and perform
//   automatic one-click `UnifiedAuth` login (for both same-region and cross-region multi-open).

const SYSTEM_EXTENDED_HANDLE_INFORMATION: u32 = 64;
const OBJECT_NAME_INFORMATION: u32 = 1;
const OBJECT_TYPE_INFORMATION: u32 = 2;
const STATUS_INFO_LENGTH_MISMATCH: NTSTATUS = 0xC000_0004u32 as i32;

#[repr(C)]
struct SystemHandleTableEntryInfoEx {
    object: *mut c_void,
    unique_process_id: usize,
    handle_value: usize,
    granted_access: u32,
    creator_back_trace_index: u16,
    object_type_index: u16,
    handle_attributes: u32,
    reserved: u32,
}

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

#[link(name = "ntdll")]
extern "system" {
    fn NtQuerySystemInformation(
        system_information_class: u32,
        system_information: *mut c_void,
        system_information_length: u32,
        return_length: *mut u32,
    ) -> NTSTATUS;

    fn NtQueryObject(
        handle: HANDLE,
        object_information_class: u32,
        object_information: *mut c_void,
        object_information_length: u32,
        return_length: *mut u32,
    ) -> NTSTATUS;
}

/// Checks whether a `(kernel_type_name, kernel_object_name)` pair is one of Battle.net's two
/// IPC authority lock objects that block secondary instances from auto-logging in.
pub fn is_bnet_ipc_authority_handle(type_name: &str, object_name: &str) -> bool {
    match type_name {
        "Mutant" => object_name.ends_with(":Battle.net IPC Queue Lock"),
        "Section" => object_name.ends_with(":Battle.net IPC Queue"),
        _ => false,
    }
}

/// Queries the system extended handle table and returns handle values grouped by PID
/// for the requested set of target PIDs.
fn query_handles_for_pids(target_pids: &HashSet<usize>) -> Result<HashMap<u32, Vec<usize>>> {
    if target_pids.is_empty() {
        return Ok(HashMap::new());
    }

    let mut buf_len: usize = 4 * 1024 * 1024;
    let mut buf: Vec<u8>;
    loop {
        buf = vec![0u8; buf_len];
        let mut ret_len: u32 = 0;
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_EXTENDED_HANDLE_INFORMATION,
                buf.as_mut_ptr() as *mut c_void,
                buf_len as u32,
                &mut ret_len,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH {
            buf_len = (buf_len * 2).max(ret_len as usize + 65536);
            if buf_len > 256 * 1024 * 1024 {
                anyhow::bail!("系统句柄表过大，无法枚举 Battle.net 句柄");
            }
            continue;
        }
        if status != 0 {
            anyhow::bail!(
                "NtQuerySystemInformation 失败: NTSTATUS 0x{:08X}",
                status as u32
            );
        }
        break;
    }

    let header_size = std::mem::size_of::<usize>() * 2;
    let entry_size = std::mem::size_of::<SystemHandleTableEntryInfoEx>();
    if buf.len() < header_size {
        return Ok(HashMap::new());
    }
    let handle_count = unsafe { *(buf.as_ptr() as *const usize) };

    let mut handles_by_pid: HashMap<u32, Vec<usize>> = HashMap::new();
    let max_entries = (buf.len() - header_size) / entry_size;
    let count = handle_count.min(max_entries);
    let entries_ptr = unsafe { buf.as_ptr().add(header_size) as *const SystemHandleTableEntryInfoEx };

    for i in 0..count {
        let entry = unsafe { &*entries_ptr.add(i) };
        if target_pids.contains(&entry.unique_process_id) {
            handles_by_pid
                .entry(entry.unique_process_id as u32)
                .or_default()
                .push(entry.handle_value);
        }
    }

    Ok(handles_by_pid)
}

/// Closes Battle.net's IPC authority lock handles (`Battle.net IPC Queue Lock` Mutant and
/// `Battle.net IPC Queue` Section) in all currently running `Battle.net.exe` processes so the
/// next spawned instance can obtain `authoritative = true` and auto-login via `UnifiedAuth`.
///
/// Returns the number of handles closed.
pub fn release_bnet_ipc_authority_locks() -> Result<usize> {
    let target_pids: HashSet<usize> = list_all_bnet_pids()
        .into_iter()
        .map(|p| p as usize)
        .collect();
    let handles_by_pid = query_handles_for_pids(&target_pids)?;
    if handles_by_pid.is_empty() {
        return Ok(0);
    }

    let cur_proc = unsafe { GetCurrentProcess() };
    let mut closed_count = 0usize;

    for (pid, handles) in handles_by_pid {
        let hproc = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, pid) };
        if hproc.is_null() || hproc == INVALID_HANDLE_VALUE {
            continue;
        }

        for hval in handles {
            let mut dup: HANDLE = ptr::null_mut();
            let ok = unsafe {
                DuplicateHandle(
                    hproc,
                    hval as HANDLE,
                    cur_proc,
                    &mut dup,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            };
            if ok == 0 || dup.is_null() {
                continue;
            }

            // Always inspect ObjectTypeInformation FIRST; never query ObjectNameInformation
            // on File/NamedPipe handles because pending pipe I/O can block NtQueryObject.
            let is_match = if let Some(type_name) = query_object_unicode_string(dup, OBJECT_TYPE_INFORMATION) {
                if type_name == "Mutant" || type_name == "Section" {
                    query_object_unicode_string(dup, OBJECT_NAME_INFORMATION)
                        .map(|obj_name| is_bnet_ipc_authority_handle(&type_name, &obj_name))
                        .unwrap_or(false)
                } else {
                    false
                }
            } else {
                false
            };

            unsafe {
                CloseHandle(dup);
            }

            if is_match {
                let mut closed_dup: HANDLE = ptr::null_mut();
                let close_ok = unsafe {
                    DuplicateHandle(
                        hproc,
                        hval as HANDLE,
                        cur_proc,
                        &mut closed_dup,
                        0,
                        0,
                        DUPLICATE_CLOSE_SOURCE,
                    )
                };
                if close_ok != 0 {
                    if !closed_dup.is_null() {
                        unsafe {
                            CloseHandle(closed_dup);
                        }
                    }
                    closed_count += 1;
                }
            }
        }

        unsafe {
            CloseHandle(hproc);
        }
    }

    Ok(closed_count)
}

// ============================================================================
// Running Battle.net Instance Discovery (Survives Switcher Restart)
// ============================================================================

/// Runtime identity metadata discovered from an already-running `Battle.net.exe` main process.
#[derive(Debug, Clone)]
pub struct DiscoveredBnetProcess {
    pub pid: u32,
    /// Decimal `account_id_lo` parsed from open `Account\<id>\account.db` (or `BrowserCaches\<id>`).
    pub account_id_lo: Option<i64>,
    /// True if `Account\<id>\account.db` itself is open (confirms login has completed).
    pub has_open_account_db: bool,
    /// Exact open `battle.net-*.log` file owned by this process.
    pub log_file: Option<PathBuf>,
    /// Process creation timestamp in local time (`%Y-%m-%d %H:%M:%S`).
    pub started_at: Option<String>,
}

/// Inspects open disk file handles of the specified main `Battle.net.exe` PIDs to identify
/// each instance's open `account.db` (`account_id_lo`) and `battle.net-*.log` file.
///
/// Uses a dedicated helper thread with `CancelSynchronousIo` timeout protection so that
/// synchronous named-pipe `File` handles can never hang the caller.
pub fn inspect_bnet_processes(target_pids: &[u32]) -> Result<Vec<DiscoveredBnetProcess>> {
    if target_pids.is_empty() {
        return Ok(Vec::new());
    }

    let pid_set: HashSet<usize> = target_pids.iter().map(|&p| p as usize).collect();
    let handles_by_pid = query_handles_for_pids(&pid_set)?;
    let cur_proc = unsafe { GetCurrentProcess() };
    let mut prober = DiskPathProber::spawn();
    let mut results = Vec::with_capacity(target_pids.len());

    for &pid in target_pids {
        let mut info = DiscoveredBnetProcess {
            pid,
            account_id_lo: None,
            has_open_account_db: false,
            log_file: None,
            started_at: get_process_start_time_string(pid),
        };

        let Some(handles) = handles_by_pid.get(&pid) else {
            results.push(info);
            continue;
        };

        let hproc = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, pid) };
        if hproc.is_null() || hproc == INVALID_HANDLE_VALUE {
            results.push(info);
            continue;
        }

        for &hval in handles {
            let mut dup: HANDLE = ptr::null_mut();
            let ok = unsafe {
                DuplicateHandle(
                    hproc,
                    hval as HANDLE,
                    cur_proc,
                    &mut dup,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            };
            if ok == 0 || dup.is_null() {
                continue;
            }

            let is_file = query_object_unicode_string(dup, OBJECT_TYPE_INFORMATION)
                .map(|t| t == "File")
                .unwrap_or(false);
            if !is_file {
                unsafe {
                    CloseHandle(dup);
                }
                continue;
            }

            // Transfers ownership of `dup` to the prober worker (which closes it after querying).
            if let Some(raw_path) = prober.query_disk_path_and_close(dup) {
                let clean = strip_extended_path_prefix(&raw_path);
                if !info.has_open_account_db {
                    if let Some((acct_id, is_db)) = extract_bnet_account_id_from_path(&clean) {
                        if is_db || info.account_id_lo.is_none() {
                            info.account_id_lo = Some(acct_id);
                            if is_db {
                                info.has_open_account_db = true;
                            }
                        }
                    }
                }
                if info.log_file.is_none() && is_bnet_main_log_path(&clean) {
                    info.log_file = Some(PathBuf::from(&clean));
                }
            }

            if info.has_open_account_db && info.log_file.is_some() {
                break;
            }
        }

        unsafe {
            CloseHandle(hproc);
        }
        results.push(info);
    }

    Ok(results)
}

/// Single reusable worker thread that queries `GetFileType` + `GetFinalPathNameByHandleW`
/// with a bounded timeout and `CancelSynchronousIo` escape hatch.
struct DiskPathProber {
    req_tx: Option<mpsc::Sender<usize>>,
    resp_rx: mpsc::Receiver<Option<String>>,
    worker_thread_handle: HANDLE,
    join_handle: Option<thread::JoinHandle<()>>,
}

impl DiskPathProber {
    fn spawn() -> Self {
        let (req_tx, req_rx) = mpsc::channel::<usize>();
        let (resp_tx, resp_rx) = mpsc::channel::<Option<String>>();
        let (th_tx, th_rx) = mpsc::channel::<usize>();

        let join_handle = thread::Builder::new()
            .name("bnet-handle-prober".into())
            .spawn(move || {
                let mut real_thread: HANDLE = ptr::null_mut();
                unsafe {
                    let cur_proc = GetCurrentProcess();
                    let cur_thread = GetCurrentThread();
                    DuplicateHandle(
                        cur_proc,
                        cur_thread,
                        cur_proc,
                        &mut real_thread,
                        0,
                        0,
                        DUPLICATE_SAME_ACCESS,
                    );
                }
                let _ = th_tx.send(real_thread as usize);

                while let Ok(hval) = req_rx.recv() {
                    let h = hval as HANDLE;
                    let result = unsafe {
                        if GetFileType(h) == FILE_TYPE_DISK {
                            let mut wbuf = vec![0u16; 1024];
                            let n =
                                GetFinalPathNameByHandleW(h, wbuf.as_mut_ptr(), wbuf.len() as u32, 0);
                            if n > 0 && (n as usize) < wbuf.len() {
                                Some(String::from_utf16_lossy(&wbuf[..n as usize]))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    };
                    unsafe {
                        CloseHandle(h);
                    }
                    if resp_tx.send(result).is_err() {
                        break;
                    }
                }
            })
            .ok();

        let worker_thread_handle = th_rx
            .recv_timeout(Duration::from_millis(500))
            .map(|v| v as HANDLE)
            .unwrap_or(ptr::null_mut());

        Self {
            req_tx: Some(req_tx),
            resp_rx,
            worker_thread_handle,
            join_handle,
        }
    }

    fn query_disk_path_and_close(&mut self, handle: HANDLE) -> Option<String> {
        let Some(ref tx) = self.req_tx else {
            unsafe {
                CloseHandle(handle);
            }
            return None;
        };
        if tx.send(handle as usize).is_err() {
            unsafe {
                CloseHandle(handle);
            }
            return None;
        }
        match self.resp_rx.recv_timeout(Duration::from_millis(60)) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !self.worker_thread_handle.is_null() {
                    unsafe {
                        CancelSynchronousIo(self.worker_thread_handle);
                    }
                }
                match self.resp_rx.recv_timeout(Duration::from_millis(40)) {
                    Ok(res) => res,
                    Err(_) => {
                        // Detach stuck worker and spawn a fresh one so caller never blocks.
                        let _ = self.req_tx.take();
                        let _ = self.join_handle.take();
                        if !self.worker_thread_handle.is_null() {
                            unsafe {
                                CloseHandle(self.worker_thread_handle);
                            }
                            self.worker_thread_handle = ptr::null_mut();
                        }
                        *self = Self::spawn();
                        None
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
        }
    }
}

impl Drop for DiskPathProber {
    fn drop(&mut self) {
        self.req_tx.take();
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.join();
        }
        if !self.worker_thread_handle.is_null() {
            unsafe {
                CloseHandle(self.worker_thread_handle);
            }
            self.worker_thread_handle = ptr::null_mut();
        }
    }
}

/// Strips Win32 extended-length path prefixes returned by `GetFinalPathNameByHandleW`.
pub fn strip_extended_path_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", rest)
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

/// Extracts `(account_id_lo, is_account_db)` from a Battle.net open file path.
///
/// Matches:
/// - `...\Battle.net\Account\<digits>\account.db` -> `Some((id, true))`
/// - `...\Battle.net\BrowserCaches\<digits>\...`  -> `Some((id, false))`
pub fn extract_bnet_account_id_from_path(path: &str) -> Option<(i64, bool)> {
    let parts: Vec<&str> = path.split(['\\', '/']).filter(|s| !s.is_empty()).collect();
    for i in 0..parts.len() {
        if parts[i].eq_ignore_ascii_case("Battle.net") && i + 2 < parts.len() {
            if parts[i + 1].eq_ignore_ascii_case("Account")
                && i + 3 < parts.len()
                && parts[i + 3].eq_ignore_ascii_case("account.db")
            {
                if let Ok(id) = parts[i + 2].parse::<i64>() {
                    if id > 0 {
                        return Some((id, true));
                    }
                }
            } else if parts[i + 1].eq_ignore_ascii_case("BrowserCaches") {
                if let Ok(id) = parts[i + 2].parse::<i64>() {
                    if id > 0 {
                        return Some((id, false));
                    }
                }
            }
        }
    }
    None
}

/// Returns true if `path` points to a Battle.net main log file (`...\Battle.net\Logs\battle.net-*.log`).
pub fn is_bnet_main_log_path(path: &str) -> bool {
    let parts: Vec<&str> = path.split(['\\', '/']).filter(|s| !s.is_empty()).collect();
    if parts.len() < 3 {
        return false;
    }
    let file = parts[parts.len() - 1].to_ascii_lowercase();
    let logs = parts[parts.len() - 2];
    let bnet = parts[parts.len() - 3];
    bnet.eq_ignore_ascii_case("Battle.net")
        && logs.eq_ignore_ascii_case("Logs")
        && file.starts_with("battle.net-")
        && file.ends_with(".log")
}

fn get_process_start_time_string(pid: u32) -> Option<String> {
    unsafe {
        let hproc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if hproc.is_null() || hproc == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut creation: FILETIME = std::mem::zeroed();
        let mut exit: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let ok = GetProcessTimes(hproc, &mut creation, &mut exit, &mut kernel, &mut user);
        CloseHandle(hproc);
        if ok == 0 {
            return None;
        }
        filetime_to_local_string(creation.dwHighDateTime, creation.dwLowDateTime)
    }
}

fn filetime_to_local_string(high: u32, low: u32) -> Option<String> {
    const WINDOWS_TO_UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;
    let ticks = ((high as u64) << 32) | (low as u64);
    if ticks < WINDOWS_TO_UNIX_EPOCH_100NS {
        return None;
    }
    let unix_100ns = ticks - WINDOWS_TO_UNIX_EPOCH_100NS;
    let secs = (unix_100ns / 10_000_000) as i64;
    let nanos = ((unix_100ns % 10_000_000) * 100) as u32;
    let dt_utc = DateTime::from_timestamp(secs, nanos)?;
    let dt_local: DateTime<Local> = dt_utc.into();
    Some(dt_local.format("%Y-%m-%d %H:%M:%S").to_string())
}

fn query_object_unicode_string(handle: HANDLE, info_class: u32) -> Option<String> {
    let mut buf = vec![0u8; 4096];
    let mut ret_len: u32 = 0;
    let status = unsafe {
        NtQueryObject(
            handle,
            info_class,
            buf.as_mut_ptr() as *mut c_void,
            buf.len() as u32,
            &mut ret_len,
        )
    };
    if status != 0 {
        return None;
    }
    let us = unsafe { &*(buf.as_ptr() as *const UnicodeString) };
    if us.length == 0 || us.buffer.is_null() {
        return Some(String::new());
    }
    let slice = unsafe { std::slice::from_raw_parts(us.buffer, (us.length / 2) as usize) };
    Some(String::from_utf16_lossy(slice))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_bnet_ipc_authority_locks() {
        assert!(is_bnet_ipc_authority_handle(
            "Mutant",
            r"\BaseNamedObjects\User:alice:Battle.net IPC Queue Lock"
        ));
        assert!(is_bnet_ipc_authority_handle(
            "Section",
            r"\Sessions\1\BaseNamedObjects\User:alice:Battle.net IPC Queue"
        ));
        // Secondary Client(<PID>) locks, ShMem, and unrelated objects must NOT be matched
        assert!(!is_bnet_ipc_authority_handle(
            "Mutant",
            r"\BaseNamedObjects\User:alice:Battle.net IPC Client(12345) Lock"
        ));
        assert!(!is_bnet_ipc_authority_handle(
            "Section",
            r"\Sessions\1\BaseNamedObjects\User:alice:Battle.net IPC ShMem"
        ));
        assert!(!is_bnet_ipc_authority_handle(
            "Semaphore",
            r"\Sessions\1\BaseNamedObjects\User:alice:Battle.net IPC Queue"
        ));
    }

    #[test]
    fn extracts_account_id_and_log_paths_from_open_files() {
        assert_eq!(
            strip_extended_path_prefix(r"\\?\C:\Users\alice\AppData\Local\Battle.net\Logs\battle.net-1.log"),
            r"C:\Users\alice\AppData\Local\Battle.net\Logs\battle.net-1.log"
        );
        assert_eq!(
            extract_bnet_account_id_from_path(
                r"C:\Users\alice\AppData\Local\Battle.net\Account\219836678\account.db"
            ),
            Some((219_836_678, true))
        );
        assert_eq!(
            extract_bnet_account_id_from_path(
                r"C:\Users\alice\AppData\Local\Battle.net\BrowserCaches\686471522\LOCK"
            ),
            Some((686_471_522, false))
        );
        assert_eq!(
            extract_bnet_account_id_from_path(
                r"C:\Users\alice\AppData\Local\Battle.net\BrowserCaches\common\LOCK"
            ),
            None
        );
        assert!(is_bnet_main_log_path(
            r"C:\Users\alice\AppData\Local\Battle.net\Logs\battle.net-20261209T022933.108588.log"
        ));
        assert!(!is_bnet_main_log_path(
            r"C:\Users\alice\AppData\Local\Battle.net\Logs\libcef-20261209T022933.108588.log"
        ));
    }
}
