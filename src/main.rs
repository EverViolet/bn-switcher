#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bnet_cache;
mod bnet_config;
mod bnet_log;
mod murmur2;
mod process;
mod product_db;
mod region;
mod region_agent;
mod registry;
mod storage;
mod switcher;
mod ui;

use anyhow::Result;
use eframe::egui;
use std::env;

use crate::region::Region;
use crate::switcher::SwitcherController;
use crate::ui::SwitcherApp;

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    if !args.is_empty() {
        attach_parent_console();
        return run_cli(&args);
    }

    let controller = SwitcherController::new()?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("暴雪战网账号切换器 · Battle.net Switcher")
            .with_inner_size([920.0, 640.0])
            .with_min_inner_size([740.0, 500.0]),
        ..Default::default()
    };

    eframe::run_native(
        "暴雪战网账号切换器",
        options,
        Box::new(move |cc| Ok(Box::new(SwitcherApp::new(cc, controller)))),
    )
    .map_err(|e| anyhow::anyhow!("启动图形界面失败: {e}"))
}

fn attach_parent_console() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

fn run_cli(args: &[String]) -> Result<()> {
    let cmd = args[0].as_str();
    match cmd {
        "--help" | "-h" => {
            println!("暴雪战网账号切换器 (Rust)");
            println!("用法:");
            println!("  无参数                     启动图形界面");
            println!("  --status                   查看当前战网进程、配置和 UnifiedAuth 状态");
            println!("  --list                     列出已保存账号");
            println!("  --import [备注] [大区]     导入当前已登录战网账号 (大区: CN/KR/US/EU)");
            println!("  --switch <备注或ID前缀>    一键切换至指定账号");
            println!("  --multi <账号1> [账号2...] 使用战网原生多进程模式多开指定账号（支持同服与跨服）");
            Ok(())
        }
        "--status" => {
            let cfg_path = bnet_config::default_config_path()?;
            let live = bnet_config::read_live_state(&cfg_path).ok();
            let mains = process::list_main_bnet_processes();
            let tokens = registry::list_unified_auth_tokens()?;
            let install_paths = live
                .as_ref()
                .map(|c| c.install_paths.as_slice())
                .unwrap_or(&[]);
            let exe = registry::discover_bnet_exe(install_paths);

            println!("Battle.net.exe: {}", exe.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "未找到".into()));
            println!("Battle.net.config: {}", cfg_path.display());
            if let Some(ref c) = live {
                println!(
                    "当前配置大区: {:?} | 原生多开(SingleInstance=false): {:?} | 已记住账号数: {}",
                    c.last_login_region_raw,
                    c.single_instance.map(|v| !v),
                    c.saved_account_names.len()
                );
            }
            println!("运行中战网主进程数: {} ({:?})", mains.len(), mains.iter().map(|p| p.pid).collect::<Vec<_>>());
            if let Ok(ctrl) = SwitcherController::new() {
                let snap = ctrl.snapshot();
                println!("自动识别到已登录账号数: {}", snap.tracked_instances.len());
                for inst in &snap.tracked_instances {
                    if let Some(acct) = snap.vault.find_by_id(&inst.account_id) {
                        println!(
                            "  - PID {} -> [{}] {} (状态: {})",
                            inst.pid,
                            acct.region.code(),
                            acct.display_name,
                            if inst.login_confirmed { "运行中" } else { "启动中" }
                        );
                    }
                }
            }
            println!("UnifiedAuth 注册表令牌键数: {}", tokens.len());
            Ok(())
        }
        "--list" => {
            let vp = storage::default_vault_path()?;
            let vault = storage::load_vault(&vp)?;
            if vault.accounts.is_empty() {
                println!("尚未保存任何账号。");
            } else {
                for a in &vault.accounts {
                    println!(
                        "{} | [{}] {} | {} | key={} | last={}",
                        &a.id[..8.min(a.id.len())],
                        a.region.code(),
                        a.display_name,
                        a.masked_account_name(),
                        a.auth_key_hash,
                        a.last_used_at.as_deref().unwrap_or("-")
                    );
                }
            }
            Ok(())
        }
        "--import" => {
            let ctrl = SwitcherController::new()?;
            let name = args.get(1).cloned().filter(|s| !s.is_empty());
            let region = args.get(2).and_then(|s| Region::from_code(s));
            let saved = switcher::do_import_current(&ctrl.state, name, region)?;
            println!(
                "导入成功: [{}] {} (id={}, key={})",
                saved.region.code(),
                saved.display_name,
                saved.id,
                saved.auth_key_hash
            );
            Ok(())
        }
        "--switch" => {
            let query = args.get(1).ok_or_else(|| anyhow::anyhow!("请指定要切换的账号名称或 ID"))?;
            let ctrl = SwitcherController::new()?;
            let id = resolve_account_id(&ctrl, query)?;
            switcher::do_switch_to(&ctrl.state, &id)?;
            println!("切换完成。");
            Ok(())
        }
        "--multi" => {
            if args.len() < 2 {
                anyhow::bail!("请指定至少一个要多开的账号名称或 ID");
            }
            let ctrl = SwitcherController::new()?;
            let mut ids = Vec::new();
            for q in &args[1..] {
                ids.push(resolve_account_id(&ctrl, q)?);
            }
            switcher::do_multi_launch(&ctrl.state, &ids)?;
            println!("多开启动完成。");
            Ok(())
        }
        other => {
            anyhow::bail!("未知参数: {}，请使用 --help 查看用法", other);
        }
    }
}

fn resolve_account_id(ctrl: &SwitcherController, query: &str) -> Result<String> {
    let snap = ctrl.snapshot();
    let q = query.trim().to_ascii_lowercase();
    let found = snap.vault.accounts.iter().find(|a| {
        a.id.to_ascii_lowercase().starts_with(&q)
            || a.display_name.to_ascii_lowercase() == q
            || a.account_name.to_ascii_lowercase() == q
    });
    found
        .map(|a| a.id.clone())
        .ok_or_else(|| anyhow::anyhow!("未找到匹配的账号: {}", query))
}
