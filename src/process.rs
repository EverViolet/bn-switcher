use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::Path;
use std::process::Command;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, BOOL, DUPLICATE_CLOSE_SOURCE, DUPLICATE_SAME_ACCESS, HANDLE,
    HWND, INVALID_HANDLE_VALUE, LPARAM, NTSTATUS,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_DUP_HANDLE,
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

fn snapshot_bnet_entries() -> Vec<(u32, u32)> {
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
                if exe.eq_ignore_ascii_case("Battle.net.exe") {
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
    if target_pids.is_empty() {
        return Ok(0);
    }

    // 1. Query system extended handle table.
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
                anyhow::bail!("系统句柄表过大，无法枚举 Battle.net IPC 句柄");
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
        return Ok(0);
    }
    let handle_count = unsafe { *(buf.as_ptr() as *const usize) };

    // Group handle values by target Battle.net PID.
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
}
