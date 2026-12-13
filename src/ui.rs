use eframe::egui::{
    self, Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Frame, Layout,
    Margin, RichText, Stroke, Vec2,
};
use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::time::Duration;

use crate::region::Region;
use crate::storage::{AccountProfile, AppSettings};
use crate::switcher::{LogLevel, SharedState, SwitcherController, WorkerCommand};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegionFilter {
    All,
    Region(Region),
}

struct AddAccountModal {
    open: bool,
    region: Region,
    display_name: String,
    close_existing: bool,
}

impl Default for AddAccountModal {
    fn default() -> Self {
        Self {
            open: false,
            region: Region::Cn,
            display_name: String::new(),
            close_existing: true,
        }
    }
}

struct EditAccountModal {
    open: bool,
    account_id: String,
    display_name: String,
    region: Region,
    note: String,
    pinned: bool,
}

impl Default for EditAccountModal {
    fn default() -> Self {
        Self {
            open: false,
            account_id: String::new(),
            display_name: String::new(),
            region: Region::Cn,
            note: String::new(),
            pinned: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    GameDirs,
}

struct SettingsModal {
    open: bool,
    tab: SettingsTab,
    draft_exe: String,
    draft_wait_secs: u64,
    draft_force_setregion: bool,
    draft_auto_sync: bool,
    draft_isolate_game_dirs: bool,
    selected_dir_region: Region,
    /// Per-(Region, game_uid) editable path drafts inside the GameDirs tab.
    draft_game_paths: HashMap<(Region, String), String>,
}

impl Default for SettingsModal {
    fn default() -> Self {
        Self {
            open: false,
            tab: SettingsTab::General,
            draft_exe: String::new(),
            draft_wait_secs: 8,
            draft_force_setregion: false,
            draft_auto_sync: true,
            draft_isolate_game_dirs: false,
            selected_dir_region: Region::Cn,
            draft_game_paths: HashMap::new(),
        }
    }
}

pub struct SwitcherApp {
    controller: SwitcherController,
    region_filter: RegionFilter,
    search_query: String,
    reveal_emails: bool,
    selected_ids: HashSet<String>,
    logs_expanded: bool,
    add_modal: AddAccountModal,
    edit_modal: EditAccountModal,
    settings_modal: SettingsModal,
    confirm_delete: Option<(String, String)>,
}

impl SwitcherApp {
    pub fn new(cc: &eframe::CreationContext<'_>, controller: SwitcherController) -> Self {
        configure_system_fonts(&cc.egui_ctx);
        configure_blizzard_dark_theme(&cc.egui_ctx);

        Self {
            controller,
            region_filter: RegionFilter::All,
            search_query: String::new(),
            reveal_emails: false,
            selected_ids: HashSet::new(),
            logs_expanded: false,
            add_modal: AddAccountModal::default(),
            edit_modal: EditAccountModal::default(),
            settings_modal: SettingsModal::default(),
            confirm_delete: None,
        }
    }

    fn open_settings(&mut self, snap: &SharedState) {
        self.controller.send(WorkerCommand::RefreshRegionDbs);
        let selected_dir_region = snap
            .vault
            .active_game_dir_region
            .or_else(|| snap.live_config.as_ref().and_then(|c| c.last_login_region))
            .unwrap_or(Region::Cn);
        self.settings_modal = SettingsModal {
            open: true,
            tab: SettingsTab::General,
            draft_exe: snap.vault.settings.bnet_exe_path.clone().unwrap_or_default(),
            draft_wait_secs: snap.vault.settings.multi_launch_wait_secs,
            draft_force_setregion: snap.vault.settings.force_setregion_arg,
            draft_auto_sync: snap.vault.settings.auto_sync_tokens,
            draft_isolate_game_dirs: snap.vault.settings.isolate_game_dirs_by_region,
            selected_dir_region,
            draft_game_paths: HashMap::new(),
        };
    }

    fn filtered_accounts<'a>(&self, snap: &'a SharedState) -> Vec<&'a AccountProfile> {
        let q = self.search_query.trim().to_ascii_lowercase();
        let mut items: Vec<&AccountProfile> = snap
            .vault
            .accounts
            .iter()
            .filter(|a| match self.region_filter {
                RegionFilter::All => true,
                RegionFilter::Region(r) => a.region == r,
            })
            .filter(|a| {
                if q.is_empty() {
                    true
                } else {
                    a.display_name.to_ascii_lowercase().contains(&q)
                        || a.account_name.to_ascii_lowercase().contains(&q)
                        || a.battle_tag
                            .as_deref()
                            .map(|t| t.to_ascii_lowercase().contains(&q))
                            .unwrap_or(false)
                        || a.note.to_ascii_lowercase().contains(&q)
                        || a.region.code().to_ascii_lowercase().contains(&q)
                }
            })
            .collect();

        items.sort_by(|a, b| {
            let a_run = snap.tracked_instances.iter().any(|t| t.account_id == a.id);
            let b_run = snap.tracked_instances.iter().any(|t| t.account_id == b.id);
            b.pinned
                .cmp(&a.pinned)
                .then(b_run.cmp(&a_run))
                .then(b.last_used_at.cmp(&a.last_used_at))
                .then(a.region.cmp(&b.region))
                .then(a.display_name.cmp(&b.display_name))
        });

        items
    }
}

impl eframe::App for SwitcherApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let snap = self.controller.snapshot();

        // Keep UI responsive while background tasks, captures, or running Battle.net instances exist.
        let repaint_interval = if snap.busy_message.is_some() || snap.capture_session.is_some() {
            Duration::from_millis(200)
        } else {
            Duration::from_millis(1000)
        };
        ctx.request_repaint_after(repaint_interval);

        // Clean up selected IDs that no longer exist
        let existing_ids: HashSet<&str> = snap
            .vault
            .accounts
            .iter()
            .map(|a| a.id.as_str())
            .collect();
        self.selected_ids.retain(|id| existing_ids.contains(id.as_str()));

        let is_busy = snap.busy_message.is_some();

        // ---------------- TOP HEADER BAR ----------------
        egui::TopBottomPanel::top("header_panel")
            .frame(
                Frame::new()
                    .fill(Color32::from_rgb(16, 21, 31))
                    .inner_margin(Margin::symmetric(18, 12))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(35, 46, 66))),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("战网账号切换器")
                                .size(20.0)
                                .strong()
                                .color(Color32::from_rgb(235, 242, 255)),
                        );

                        ui.horizontal(|ui| {
                            let running_n = snap.running_bnet_pids.len();
                            let (dot_color, status_text) = if running_n > 0 {
                                (
                                    Color32::from_rgb(56, 211, 128),
                                    format!("战网运行中 ({} 个客户端)", running_n),
                                )
                            } else {
                                (Color32::from_rgb(130, 145, 168), "战网未运行".to_string())
                            };
                            ui.label(RichText::new("●").color(dot_color).size(11.0));
                            ui.label(
                                RichText::new(status_text)
                                    .size(12.0)
                                    .color(Color32::from_rgb(184, 200, 224)),
                            );
                        });
                    });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add_enabled(!is_busy, egui::Button::new("设置"))
                            .clicked()
                        {
                            self.open_settings(&snap);
                        }

                        if ui
                            .add_enabled(!is_busy, egui::Button::new("刷新"))
                            .on_hover_text("立即刷新运行中的战网进程状态与配置")
                            .clicked()
                        {
                            self.controller.send(WorkerCommand::Refresh);
                        }

                        if !snap.running_bnet_pids.is_empty()
                            && ui
                                .add_enabled(
                                    !is_busy,
                                    egui::Button::new(
                                        RichText::new("关闭全部战网")
                                            .color(Color32::from_rgb(255, 140, 130)),
                                    ),
                                )
                                .clicked()
                        {
                            self.controller.send(WorkerCommand::CloseAllBnet);
                        }

                        if ui
                            .add_enabled(
                                !is_busy && snap.capture_session.is_none(),
                                egui::Button::new("导入当前账号"),
                            )
                            .on_hover_text("立即读取当前战网配置与 UnifiedAuth 注册表并永久保存")
                            .clicked()
                        {
                            self.controller.send(WorkerCommand::ImportCurrent {
                                display_name: None,
                                region_override: None,
                            });
                        }

                        let add_btn = egui::Button::new(
                            RichText::new("+ 添加新账号").color(Color32::WHITE).strong(),
                        )
                        .fill(Color32::from_rgb(0, 132, 214));
                        if ui
                            .add_enabled(!is_busy && snap.capture_session.is_none(), add_btn)
                            .clicked()
                        {
                            self.add_modal = AddAccountModal {
                                open: true,
                                region: match self.region_filter {
                                    RegionFilter::Region(r) => r,
                                    RegionFilter::All => Region::Cn,
                                },
                                display_name: String::new(),
                                close_existing: snap.running_bnet_pids.is_empty(),
                            };
                        }
                    });
                });
            });

        // ---------------- BOTTOM ACTIVITY LOG BAR ----------------
        egui::TopBottomPanel::bottom("footer_panel")
            .frame(
                Frame::new()
                    .fill(Color32::from_rgb(14, 18, 27))
                    .inner_margin(Margin::symmetric(16, 8))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(35, 46, 66))),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let toggle_lbl = if self.logs_expanded {
                        "▼ 收起操作日志"
                    } else {
                        "▲ 操作日志"
                    };
                    if ui.small_button(toggle_lbl).clicked() {
                        self.logs_expanded = !self.logs_expanded;
                    }
                    ui.add_space(6.0);
                    if let Some(last) = snap.logs.back() {
                        let color = log_level_color(last.level);
                        ui.label(
                            RichText::new(format!("[{}] {}", last.timestamp, last.message))
                                .size(12.0)
                                .color(color),
                        );
                    }
                });

                if self.logs_expanded {
                    ui.add_space(6.0);
                    egui::ScrollArea::vertical()
                        .max_height(150.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for entry in &snap.logs {
                                ui.label(
                                    RichText::new(format!(
                                        "[{}] {}",
                                        entry.timestamp, entry.message
                                    ))
                                    .size(11.5)
                                    .color(log_level_color(entry.level)),
                                );
                            }
                        });
                }
            });

        // ---------------- MAIN CONTENT ----------------
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(Color32::from_rgb(18, 22, 31))
                    .inner_margin(Margin::symmetric(18, 14)),
            )
            .show(ctx, |ui| {
                // 1. Busy progress banner
                if let Some(ref busy) = snap.busy_message {
                    Frame::new()
                        .fill(Color32::from_rgb(24, 42, 68))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(14, 10))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(0, 152, 230)))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.add_space(8.0);
                                ui.label(
                                    RichText::new(busy)
                                        .strong()
                                        .color(Color32::from_rgb(220, 238, 255)),
                                );
                            });
                        });
                    ui.add_space(10.0);
                }

                // 2. Active login-capture banner
                if let Some(ref cap) = snap.capture_session {
                    Frame::new()
                        .fill(Color32::from_rgb(20, 48, 56))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(14, 10))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(38, 198, 218)))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.add_space(8.0);
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "正在等待登录并自动永久捕获令牌 · 目标大区: {} · 已等待 {}s",
                                            cap.target_region.label_zh(),
                                            cap.started_at.elapsed().as_secs()
                                        ))
                                        .strong()
                                        .color(Color32::from_rgb(165, 243, 252)),
                                    );
                                    ui.label(
                                        RichText::new(&cap.status_hint)
                                            .size(12.0)
                                            .color(Color32::from_rgb(205, 228, 238)),
                                    );
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.button("取消").clicked() {
                                        self.controller.send(WorkerCommand::CancelCapture);
                                    }
                                    if ui
                                        .button(
                                            RichText::new("立即捕获")
                                                .color(Color32::from_rgb(120, 245, 190)),
                                        )
                                        .clicked()
                                    {
                                        self.controller.send(WorkerCommand::ManualCaptureNow);
                                    }
                                });
                            });
                        });
                    ui.add_space(10.0);
                }

                // 3. Warning if Battle.net.exe not found
                if snap.resolve_bnet_exe().is_none() {
                    Frame::new()
                        .fill(Color32::from_rgb(66, 36, 26))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(14, 10))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(220, 110, 60)))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(
                                        "未检测到 Battle.net.exe 路径，请在「设置」中指定或点击重新自动检测。",
                                    )
                                    .color(Color32::from_rgb(255, 215, 185)),
                                );
                                if ui.button("打开设置").clicked() {
                                    self.open_settings(&snap);
                                }
                            });
                        });
                    ui.add_space(10.0);
                }

                // 4. Region tabs + Search + Controls
                ui.horizontal_wrapped(|ui| {
                    let total_count = snap.vault.accounts.len();
                    region_tab(
                        ui,
                        &mut self.region_filter,
                        RegionFilter::All,
                        &format!("全部 ({})", total_count),
                        Color32::from_rgb(0, 148, 224),
                    );
                    for r in Region::ALL {
                        let cnt = snap
                            .vault
                            .accounts
                            .iter()
                            .filter(|a| a.region == r)
                            .count();
                        let (cr, cg, cb) = r.badge_rgb();
                        region_tab(
                            ui,
                            &mut self.region_filter,
                            RegionFilter::Region(r),
                            &format!("{} ({})", r.short_zh(), cnt),
                            Color32::from_rgb(cr, cg, cb),
                        );
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.checkbox(&mut self.reveal_emails, "显示完整账号");
                        ui.add_space(6.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.search_query)
                                .desired_width(175.0)
                                .hint_text("搜索备注 / 账号 / 大区..."),
                        );
                    });
                });

                ui.add_space(8.0);

                // 5. Batch Multi-Launch Toolbar (when accounts are checked)
                if !self.selected_ids.is_empty() {
                    let ordered_selected: Vec<String> = snap
                        .vault
                        .accounts
                        .iter()
                        .filter(|a| self.selected_ids.contains(&a.id))
                        .map(|a| a.id.clone())
                        .collect();
                    let distinct_regions: HashSet<Region> = snap
                        .vault
                        .accounts
                        .iter()
                        .filter(|a| self.selected_ids.contains(&a.id))
                        .map(|a| a.region)
                        .collect();

                    Frame::new()
                        .fill(Color32::from_rgb(24, 34, 52))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 8))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(48, 86, 136)))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "已勾选 {} 个账号{}",
                                        ordered_selected.len(),
                                        if distinct_regions.len() > 1 {
                                            "（跨大区多开）"
                                        } else {
                                            "（同大区多开）"
                                        }
                                    ))
                                    .strong()
                                    .color(Color32::from_rgb(190, 222, 255)),
                                );

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.button("取消勾选").clicked() {
                                        self.selected_ids.clear();
                                    }
                                    let batch_btn = egui::Button::new(
                                        RichText::new(format!(
                                            "一键批量多开 ({})",
                                            ordered_selected.len()
                                        ))
                                        .color(Color32::WHITE)
                                        .strong(),
                                    )
                                    .fill(Color32::from_rgb(22, 163, 74));

                                    if ui.add_enabled(!is_busy, batch_btn).clicked() {
                                        self.controller.send(WorkerCommand::MultiLaunch {
                                            account_ids: ordered_selected,
                                        });
                                        self.selected_ids.clear();
                                    }
                                });
                            });
                        });
                    ui.add_space(8.0);
                }

                // 6. Account List or Empty Onboarding State
                let accounts = self.filtered_accounts(&snap);
                if snap.vault.accounts.is_empty() {
                    self.render_empty_onboarding(ui, &snap, is_busy);
                } else if accounts.is_empty() {
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            RichText::new("当前筛选条件下没有匹配的账号。")
                                .size(14.0)
                                .color(Color32::from_rgb(140, 154, 175)),
                        );
                    });
                } else {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for account in accounts {
                                self.render_account_card(ui, &snap, account, is_busy);
                                ui.add_space(8.0);
                            }
                        });
                }
            });

        // ---------------- MODALS ----------------
        self.render_add_modal(ctx, &snap);
        self.render_edit_modal(ctx);
        self.render_settings_modal(ctx, &snap);
        self.render_delete_confirm_modal(ctx);
    }
}

impl SwitcherApp {
    fn render_empty_onboarding(&mut self, ui: &mut egui::Ui, snap: &SharedState, is_busy: bool) {
        ui.add_space(28.0);
        Frame::new()
            .fill(Color32::from_rgb(24, 30, 44))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::same(28))
            .stroke(Stroke::new(1.0, Color32::from_rgb(44, 58, 82)))
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("欢迎使用暴雪战网账号切换器")
                            .size(20.0)
                            .strong()
                            .color(Color32::from_rgb(235, 242, 255)),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(
                            "支持中国 (CN)、亚洲 (KR/TW)、美洲 (US)、欧洲 (EU) 一键切服、同服/跨服原生多开，以及一次登录永久储存令牌。",
                        )
                        .size(13.0)
                        .color(Color32::from_rgb(160, 176, 200)),
                    );
                    ui.add_space(18.0);

                    ui.horizontal(|ui| {
                        ui.add_space(40.0);
                        let import_btn = egui::Button::new(
                            RichText::new("导入当前已登录战网账号")
                                .size(14.0)
                                .color(Color32::WHITE)
                                .strong(),
                        )
                        .min_size(Vec2::new(220.0, 40.0))
                        .fill(Color32::from_rgb(0, 132, 214));
                        if ui.add_enabled(!is_busy, import_btn).clicked() {
                            self.controller.send(WorkerCommand::ImportCurrent {
                                display_name: None,
                                region_override: None,
                            });
                        }

                        ui.add_space(16.0);

                        let add_btn = egui::Button::new(
                            RichText::new("+ 登录并保存新账号").size(14.0).strong(),
                        )
                        .min_size(Vec2::new(200.0, 40.0));
                        if ui.add_enabled(!is_busy, add_btn).clicked() {
                            self.add_modal = AddAccountModal {
                                open: true,
                                region: Region::Cn,
                                display_name: String::new(),
                                close_existing: snap.running_bnet_pids.is_empty(),
                            };
                        }
                    });

                    ui.add_space(18.0);
                    ui.label(
                        RichText::new(
                            "安全说明：本工具仅备份与还原战网自身经 Windows DPAPI 加密后的 UnifiedAuth 注册表密文，不存储也不接触任何明文密码。",
                        )
                        .size(11.5)
                        .color(Color32::from_rgb(164, 182, 208)),
                    );
                });
            });
    }

    fn render_account_card(
        &mut self,
        ui: &mut egui::Ui,
        snap: &SharedState,
        account: &AccountProfile,
        is_busy: bool,
    ) {
        let running_instances: Vec<_> = snap
            .tracked_instances
            .iter()
            .filter(|t| t.account_id == account.id)
            .collect();
        let is_running = !running_instances.is_empty();

        let border_color = if is_running {
            Color32::from_rgb(46, 178, 112)
        } else if self.selected_ids.contains(&account.id) {
            Color32::from_rgb(0, 152, 230)
        } else {
            Color32::from_rgb(40, 52, 72)
        };

        Frame::new()
            .fill(Color32::from_rgb(24, 30, 43))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(14, 11))
            .stroke(Stroke::new(if is_running { 1.4 } else { 1.0 }, border_color))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    // Selection checkbox for batch multi-launch
                    let mut checked = self.selected_ids.contains(&account.id);
                    if ui.checkbox(&mut checked, "").changed() {
                        if checked {
                            self.selected_ids.insert(account.id.clone());
                        } else {
                            self.selected_ids.remove(&account.id);
                        }
                    }

                    // Main info column
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            let (r, g, b) = account.region.badge_rgb();
                            badge(
                                ui,
                                account.region.short_zh(),
                                Color32::from_rgb(r, g, b),
                                Color32::WHITE,
                            );

                            if account.pinned {
                                ui.label(
                                    RichText::new("★")
                                        .color(Color32::from_rgb(250, 204, 21))
                                        .size(14.0),
                                );
                            }

                            ui.label(
                                RichText::new(&account.display_name)
                                    .size(15.5)
                                    .strong()
                                    .color(Color32::from_rgb(236, 243, 255)),
                            );

                            if is_running {
                                for inst in &running_instances {
                                    let txt = if inst.login_confirmed {
                                        format!("运行中 · PID {}", inst.pid)
                                    } else {
                                        format!("启动中 · PID {}", inst.pid)
                                    };
                                    badge(
                                        ui,
                                        &txt,
                                        Color32::from_rgb(22, 132, 78),
                                        Color32::from_rgb(230, 255, 240),
                                    );
                                }
                            }
                        });

                        ui.add_space(3.0);

                        ui.horizontal_wrapped(|ui| {
                            let acct_display = if self.reveal_emails {
                                account.account_name.clone()
                            } else {
                                account.masked_account_name()
                            };
                            ui.label(
                                RichText::new(acct_display)
                                    .size(12.5)
                                    .color(Color32::from_rgb(174, 192, 218)),
                            );

                            if !account.has_token() {
                                ui.label(
                                    RichText::new(" · 凭据缺失（请重新登录）")
                                        .size(11.5)
                                        .color(Color32::from_rgb(245, 130, 120)),
                                );
                            }

                            if let Some(ref last) = account.last_used_at {
                                ui.label(
                                    RichText::new(format!(" · 上次使用 {}", last))
                                        .size(11.5)
                                        .color(Color32::from_rgb(156, 174, 200)),
                                );
                            }

                            if !account.note.is_empty() {
                                ui.label(
                                    RichText::new(format!(" · 备注: {}", account.note))
                                        .size(11.5)
                                        .color(Color32::from_rgb(192, 206, 228)),
                                );
                            }
                        });

                        // Per-instance window quick controls when running
                        if is_running {
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                let multi = running_instances.len() > 1;
                                for (idx, inst) in running_instances.iter().enumerate() {
                                    let focus_label = if multi {
                                        format!("聚焦 #{}", idx + 1)
                                    } else {
                                        "聚焦".to_string()
                                    };
                                    let close_label = if multi {
                                        format!("关闭 #{}", idx + 1)
                                    } else {
                                        "关闭".to_string()
                                    };
                                    if ui
                                        .small_button(focus_label)
                                        .on_hover_text(format!("启动时间: {}", inst.started_at))
                                        .clicked()
                                    {
                                        self.controller.send(WorkerCommand::FocusPid(inst.pid));
                                    }
                                    if ui
                                        .small_button(
                                            RichText::new(close_label)
                                                .color(Color32::from_rgb(255, 148, 138)),
                                        )
                                        .clicked()
                                    {
                                        self.controller.send(WorkerCommand::ClosePid(inst.pid));
                                    }
                                }
                            });
                        }
                    });

                    // Action buttons on right
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        // Overflow secondary menu
                        ui.menu_button("更多", |ui| {
                            if ui
                                .button(if account.pinned {
                                    "取消置顶"
                                } else {
                                    "置顶显示"
                                })
                                .clicked()
                            {
                                self.controller
                                    .send(WorkerCommand::TogglePin(account.id.clone()));
                                ui.close_menu();
                            }
                            if ui.button("编辑备注 / 大区").clicked() {
                                self.edit_modal = EditAccountModal {
                                    open: true,
                                    account_id: account.id.clone(),
                                    display_name: account.display_name.clone(),
                                    region: account.region,
                                    note: account.note.clone(),
                                    pinned: account.pinned,
                                };
                                ui.close_menu();
                            }
                            if ui.button("重新登录更新令牌").clicked() {
                                self.controller.send(WorkerCommand::StartReloginCapture {
                                    account_id: account.id.clone(),
                                    close_existing: false,
                                });
                                ui.close_menu();
                            }
                            ui.separator();
                            if ui
                                .button(
                                    RichText::new("删除账号")
                                        .color(Color32::from_rgb(245, 110, 105)),
                                )
                                .clicked()
                            {
                                self.confirm_delete =
                                    Some((account.id.clone(), account.display_name.clone()));
                                ui.close_menu();
                            }
                        });

                        // Multi-open button (works for same-region AND cross-region!)
                        let multi_btn = egui::Button::new(
                            RichText::new("多开")
                                .color(Color32::from_rgb(225, 255, 238))
                                .strong(),
                        )
                        .min_size(Vec2::new(62.0, 30.0))
                        .fill(Color32::from_rgb(24, 128, 72));
                        if ui
                            .add_enabled(!is_busy, multi_btn)
                            .on_hover_text(
                                "使用战网原生多进程功能启动一个独立新窗口（保留已运行的战网，支持同服及跨服多开）",
                            )
                            .clicked()
                        {
                            self.controller.send(WorkerCommand::MultiLaunch {
                                account_ids: vec![account.id.clone()],
                            });
                        }

                        // Switch button (replaces current Battle.net session)
                        let switch_btn = egui::Button::new(
                            RichText::new("一键切换").color(Color32::WHITE).strong(),
                        )
                        .min_size(Vec2::new(82.0, 30.0))
                        .fill(Color32::from_rgb(0, 132, 214));
                        if ui
                            .add_enabled(!is_busy, switch_btn)
                            .on_hover_text("关闭当前战网进程并一键切换登录至该账号与对应大区")
                            .clicked()
                        {
                            self.controller.send(WorkerCommand::SwitchTo {
                                account_id: account.id.clone(),
                            });
                        }
                    });
                });
            });
    }

    fn render_add_modal(&mut self, ctx: &egui::Context, snap: &SharedState) {
        if !self.add_modal.open {
            return;
        }
        let mut open = self.add_modal.open;
        egui::Window::new("添加新账号（一次登录永久储存）")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(430.0, 260.0))
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("1. 选择该账号所属大服务器：")
                        .strong()
                        .color(Color32::from_rgb(232, 240, 252)),
                );
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    for r in Region::ALL {
                        let selected = self.add_modal.region == r;
                        let (cr, cg, cb) = r.badge_rgb();
                        let btn = egui::Button::new(
                            RichText::new(r.label_zh())
                                .color(if selected {
                                    Color32::WHITE
                                } else {
                                    Color32::from_rgb(220, 232, 248)
                                })
                                .strong(),
                        )
                        .fill(if selected {
                            Color32::from_rgb(cr, cg, cb)
                        } else {
                            Color32::from_rgb(36, 46, 66)
                        })
                        .stroke(Stroke::new(
                            1.0,
                            if selected {
                                Color32::from_rgb(cr, cg, cb)
                            } else {
                                Color32::from_rgb(66, 86, 118)
                            },
                        ));
                        if ui.add(btn).clicked() {
                            self.add_modal.region = r;
                        }
                    }
                });

                ui.add_space(12.0);
                ui.label("2. 备注名称（可选，留空自动使用战网 ID）：");
                ui.add(
                    egui::TextEdit::singleline(&mut self.add_modal.display_name)
                        .desired_width(f32::INFINITY)
                        .hint_text("例如：国服主号 / 留空自动显示 Name#1234"),
                );

                ui.add_space(10.0);
                if !snap.running_bnet_pids.is_empty() {
                    ui.checkbox(
                        &mut self.add_modal.close_existing,
                        "先关闭当前正在运行的战网窗口（推荐；取消勾选则直接多开新窗口登录）",
                    );
                }

                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "提示：启动后请在战网窗口中完成一次登录（确保勾选自动保持登录），切换器将自动捕获并永久储存登录凭据。",
                    )
                    .size(12.0)
                    .color(Color32::from_rgb(176, 194, 218)),
                );

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let start_btn = egui::Button::new(
                            RichText::new("启动战网并自动捕获").color(Color32::WHITE).strong(),
                        )
                        .fill(Color32::from_rgb(0, 132, 214));
                        if ui.add(start_btn).clicked() {
                            self.controller.send(WorkerCommand::StartAddCapture {
                                region: self.add_modal.region,
                                display_name: self.add_modal.display_name.clone(),
                                close_existing: self.add_modal.close_existing,
                            });
                            self.add_modal.open = false;
                        }
                        if ui.button("取消").clicked() {
                            self.add_modal.open = false;
                        }
                    });
                });
            });
        if !open {
            self.add_modal.open = false;
        }
    }

    fn render_edit_modal(&mut self, ctx: &egui::Context) {
        if !self.edit_modal.open {
            return;
        }
        let mut open = self.edit_modal.open;
        egui::Window::new("编辑账号信息")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(400.0, 240.0))
            .show(ctx, |ui| {
                ui.label("备注名称：");
                ui.add(
                    egui::TextEdit::singleline(&mut self.edit_modal.display_name)
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(8.0);

                ui.label("所属大区：");
                ui.horizontal_wrapped(|ui| {
                    for r in Region::ALL {
                        ui.selectable_value(&mut self.edit_modal.region, r, r.label_zh());
                    }
                });
                ui.add_space(8.0);

                ui.label("附加备注：");
                ui.add(
                    egui::TextEdit::singleline(&mut self.edit_modal.note)
                        .desired_width(f32::INFINITY)
                        .hint_text("例如：炉石 / 守望 / 魔兽"),
                );
                ui.add_space(8.0);
                ui.checkbox(&mut self.edit_modal.pinned, "置顶此账号");

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let save_btn = egui::Button::new(
                            RichText::new("保存").color(Color32::WHITE).strong(),
                        )
                        .fill(Color32::from_rgb(0, 132, 214));
                        if ui.add(save_btn).clicked() {
                            self.controller.send(WorkerCommand::UpdateProfile {
                                account_id: self.edit_modal.account_id.clone(),
                                display_name: self.edit_modal.display_name.clone(),
                                region: self.edit_modal.region,
                                note: self.edit_modal.note.clone(),
                                pinned: self.edit_modal.pinned,
                            });
                            self.edit_modal.open = false;
                        }
                        if ui.button("取消").clicked() {
                            self.edit_modal.open = false;
                        }
                    });
                });
            });
        if !open {
            self.edit_modal.open = false;
        }
    }

    fn render_settings_modal(&mut self, ctx: &egui::Context, snap: &SharedState) {
        if !self.settings_modal.open {
            return;
        }
        let mut open = self.settings_modal.open;
        egui::Window::new("切换器设置")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(540.0, 400.0))
            .show(ctx, |ui| {
                // Tab bar: 常规设置 | 大区游戏目录
                ui.horizontal(|ui| {
                    let gen_sel = self.settings_modal.tab == SettingsTab::General;
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("常规设置")
                                    .color(if gen_sel {
                                        Color32::WHITE
                                    } else {
                                        Color32::from_rgb(190, 204, 224)
                                    })
                                    .strong(),
                            )
                            .fill(if gen_sel {
                                Color32::from_rgb(0, 132, 214)
                            } else {
                                Color32::from_rgb(32, 42, 60)
                            }),
                        )
                        .clicked()
                    {
                        self.settings_modal.tab = SettingsTab::General;
                    }

                    let dir_sel = self.settings_modal.tab == SettingsTab::GameDirs;
                    let dir_label = if snap.vault.settings.isolate_game_dirs_by_region {
                        "大区游戏目录（已启用）"
                    } else {
                        "大区游戏目录"
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(dir_label)
                                    .color(if dir_sel {
                                        Color32::WHITE
                                    } else {
                                        Color32::from_rgb(190, 204, 224)
                                    })
                                    .strong(),
                            )
                            .fill(if dir_sel {
                                Color32::from_rgb(0, 132, 214)
                            } else {
                                Color32::from_rgb(32, 42, 60)
                            }),
                        )
                        .clicked()
                    {
                        self.settings_modal.tab = SettingsTab::GameDirs;
                        self.controller.send(WorkerCommand::RefreshRegionDbs);
                    }
                });

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(6.0);

                match self.settings_modal.tab {
                    SettingsTab::General => {
                        ui.label("Battle.net.exe 路径：");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.settings_modal.draft_exe)
                                    .desired_width(390.0)
                                    .hint_text(r"C:\Program Files (x86)\Battle.net\Battle.net.exe"),
                            );
                            if ui.button("自动检测").clicked() {
                                self.controller.send(WorkerCommand::AutoDetectBnetExe);
                                if let Some(p) = snap.resolve_bnet_exe() {
                                    self.settings_modal.draft_exe =
                                        p.to_string_lossy().to_string();
                                }
                            }
                        });

                        ui.add_space(10.0);
                        ui.checkbox(
                            &mut self.settings_modal.draft_auto_sync,
                            "自动保活同步：战网刷新 UnifiedAuth 令牌时自动更新本地仓库备份",
                        );

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label("批量多开单账号最长等待时间（秒）：");
                            ui.add(egui::Slider::new(
                                &mut self.settings_modal.draft_wait_secs,
                                3..=20,
                            ));
                        });

                        ui.add_space(6.0);
                        ui.checkbox(
                            &mut self.settings_modal.draft_force_setregion,
                            "高级：启动时附加 --setregion 参数（默认关闭，推荐保持关闭）",
                        );
                        ui.label(
                            RichText::new(
                                "  说明：通过 Battle.net.config 写入目标大区可避免战网触发 DeleteToken() 清空令牌，同时保持登录页全服区域解锁。",
                            )
                            .size(11.5)
                            .color(Color32::from_rgb(172, 188, 212)),
                        );

                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            if ui.button("立即写入战网原生多开与全服配置").clicked() {
                                self.controller
                                    .send(WorkerCommand::EnableNativeMultiInstance);
                            }
                            if ui.button("打开数据目录").clicked() {
                                if let Some(dir) = snap.vault_path.parent() {
                                    let _ = std::fs::create_dir_all(dir);
                                    let _ = Command::new("explorer").arg(dir).spawn();
                                }
                            }
                        });

                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!("仓库路径: {}", snap.vault_path.display()))
                                .size(11.0)
                                .color(Color32::from_rgb(156, 174, 200)),
                        );

                        ui.add_space(14.0);
                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let save_btn = egui::Button::new(
                                    RichText::new("保存设置").color(Color32::WHITE).strong(),
                                )
                                .fill(Color32::from_rgb(0, 132, 214));
                                if ui.add(save_btn).clicked() {
                                    let exe_opt = {
                                        let t = self.settings_modal.draft_exe.trim();
                                        if t.is_empty() {
                                            None
                                        } else {
                                            Some(t.to_string())
                                        }
                                    };
                                    self.controller.send(WorkerCommand::UpdateSettings(
                                        AppSettings {
                                            bnet_exe_path: exe_opt,
                                            multi_launch_wait_secs: self
                                                .settings_modal
                                                .draft_wait_secs,
                                            force_setregion_arg: self
                                                .settings_modal
                                                .draft_force_setregion,
                                            auto_sync_tokens: self.settings_modal.draft_auto_sync,
                                            isolate_game_dirs_by_region: snap
                                                .vault
                                                .settings
                                                .isolate_game_dirs_by_region,
                                        },
                                    ));
                                    self.settings_modal.open = false;
                                }
                                if ui.button("取消").clicked() {
                                    self.settings_modal.open = false;
                                }
                            });
                        });
                    }
                    SettingsTab::GameDirs => {
                        let mut isolated = snap.vault.settings.isolate_game_dirs_by_region;
                        if ui
                            .checkbox(
                                &mut isolated,
                                RichText::new("启用按大区独立游戏目录（支持一键切服与跨区同时多开）")
                                    .strong(),
                            )
                            .changed()
                        {
                            self.settings_modal.draft_isolate_game_dirs = isolated;
                            self.controller
                                .send(WorkerCommand::SetIsolateGameDirs(isolated));
                        }

                        ui.label(
                            RichText::new(
                                "开启后，每个大区运行独立后台 Agent 实例与独立游戏目录：不仅切服免重下，跨区同时多开国服/外服也不会互相触发版本覆盖更新。",
                            )
                            .size(11.5)
                            .color(Color32::from_rgb(172, 188, 212)),
                        );

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if isolated {
                                badge(
                                    ui,
                                    "已启用",
                                    Color32::from_rgb(22, 132, 78),
                                    Color32::from_rgb(230, 255, 240),
                                );
                                let running_agents: Vec<String> = Region::ALL
                                    .iter()
                                    .filter_map(|&r| {
                                        let s = snap.region_db_summaries.get(&r)?;
                                        s.running_pid.map(|_| {
                                            match s.running_port {
                                                Some(p) => format!("{}(:{})", r.short_zh(), p),
                                                None => r.short_zh().to_string(),
                                            }
                                        })
                                    })
                                    .collect();
                                let status_text = if running_agents.is_empty() {
                                    "独立 Agent 将在启动对应大区战网时自动拉起".to_string()
                                } else {
                                    format!("运行中的独立 Agent: {}", running_agents.join(" / "))
                                };
                                ui.label(
                                    RichText::new(status_text)
                                        .size(12.0)
                                        .color(Color32::from_rgb(110, 214, 162)),
                                );
                            } else {
                                badge(
                                    ui,
                                    "未启用",
                                    Color32::from_rgb(160, 102, 24),
                                    Color32::WHITE,
                                );
                                ui.label(
                                    RichText::new("勾选上方开关或修改任意大区路径将自动启用")
                                        .size(12.0)
                                        .color(Color32::from_rgb(245, 196, 86)),
                                );
                            }
                        });

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            for r in Region::ALL {
                                let sel = self.settings_modal.selected_dir_region == r;
                                let sum = snap.region_db_summaries.get(&r);
                                let has_db = sum.map(|s| s.has_db).unwrap_or(false);
                                let is_running = sum.and_then(|s| s.running_pid).is_some();
                                let (cr, cg, cb) = r.badge_rgb();
                                let label = if is_running {
                                    format!("{} ●", r.short_zh())
                                } else if has_db {
                                    format!("{} ✓", r.short_zh())
                                } else {
                                    r.short_zh().to_string()
                                };
                                let btn = egui::Button::new(
                                    RichText::new(label)
                                        .size(12.0)
                                        .color(if sel {
                                            Color32::WHITE
                                        } else {
                                            Color32::from_rgb(206, 218, 236)
                                        })
                                        .strong(),
                                )
                                .fill(if sel {
                                    Color32::from_rgb(cr, cg, cb)
                                } else {
                                    Color32::from_rgb(34, 44, 62)
                                });
                                if ui.add(btn).clicked() {
                                    self.settings_modal.selected_dir_region = r;
                                }
                            }
                        });

                        ui.add_space(6.0);
                        let reg = self.settings_modal.selected_dir_region;
                        let summary = snap.region_db_summaries.get(&reg);
                        let has_snapshot = summary.map(|s| s.has_db).unwrap_or(false);
                        let has_pending = summary.map(|s| s.has_pending_edit).unwrap_or(false);
                        let games = summary.map(|s| s.games.as_slice()).unwrap_or(&[]);

                        if has_pending {
                            ui.label(
                                RichText::new(format!(
                                    "提示：[{}] 有待生效的目录修改，将在下次重启或切换该大区时自动应用。",
                                    reg.short_zh()
                                ))
                                .size(11.5)
                                .color(Color32::from_rgb(245, 196, 86)),
                            );
                            ui.add_space(4.0);
                        }

                        Frame::new()
                            .fill(Color32::from_rgb(16, 21, 32))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::same(10))
                            .stroke(Stroke::new(1.0, Color32::from_rgb(44, 58, 82)))
                            .show(ui, |ui| {
                                egui::ScrollArea::vertical()
                                    .max_height(150.0)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        if !has_snapshot {
                                            ui.label(
                                                RichText::new(format!(
                                                    "[{}] 尚未建立独立目录配置。首次启动该大区账号时会自动初始化，或点击下方按钮立即从当前战网初始化。",
                                                    reg.label_zh()
                                                ))
                                                .size(12.0)
                                                .color(Color32::from_rgb(174, 190, 214)),
                                            );
                                            if !snap.live_games.is_empty() {
                                                ui.add_space(6.0);
                                                ui.label(
                                                    RichText::new("当前系统战网已识别的游戏目录：")
                                                        .size(11.5)
                                                        .color(Color32::from_rgb(156, 174, 200)),
                                                );
                                                for g in &snap.live_games {
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "  • {}  ({})",
                                                            g.display_title(),
                                                            g.install_path
                                                        ))
                                                        .size(11.5)
                                                        .color(Color32::from_rgb(188, 202, 224)),
                                                    );
                                                }
                                            }
                                        } else if games.is_empty() {
                                            ui.label(
                                                RichText::new("该大区独立库中暂无已安装游戏记录。")
                                                    .size(12.0)
                                                    .color(Color32::from_rgb(174, 190, 214)),
                                            );
                                        } else {
                                            for game in games {
                                                let key = (reg, game.uid.clone());
                                                let draft = self
                                                    .settings_modal
                                                    .draft_game_paths
                                                    .entry(key.clone())
                                                    .or_insert_with(|| game.install_path.clone());

                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        RichText::new(game.display_title())
                                                            .size(12.5)
                                                            .strong()
                                                            .color(Color32::from_rgb(228, 236, 250)),
                                                    );
                                                    if !game.version.is_empty() {
                                                        ui.label(
                                                            RichText::new(format!("v{}", game.version))
                                                                .size(11.0)
                                                                .color(Color32::from_rgb(142, 160, 186)),
                                                        );
                                                    }
                                                });
                                                ui.horizontal(|ui| {
                                                    ui.add(
                                                        egui::TextEdit::singleline(draft)
                                                            .desired_width(420.0),
                                                    );
                                                    let norm_draft =
                                                        crate::product_db::normalize_agent_install_path(draft);
                                                    let norm_cur =
                                                        crate::product_db::normalize_agent_install_path(
                                                            &game.install_path,
                                                        );
                                                    let changed =
                                                        !norm_draft.is_empty() && norm_draft != norm_cur;
                                                    if ui
                                                        .add_enabled(
                                                            changed,
                                                            egui::Button::new("应用"),
                                                        )
                                                        .clicked()
                                                    {
                                                        *draft = norm_draft.clone();
                                                        self.controller.send(
                                                            WorkerCommand::PatchRegionGamePath {
                                                                region: reg,
                                                                uid: game.uid.clone(),
                                                                new_path: norm_draft,
                                                            },
                                                        );
                                                    }
                                                });
                                                ui.add_space(6.0);
                                            }
                                        }
                                    });
                            });

                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            let sync_lbl = if has_snapshot {
                                format!("用系统战网覆盖 [{}] 目录", reg.short_zh())
                            } else {
                                format!("从系统战网初始化 [{}]", reg.short_zh())
                            };
                            if ui.button(sync_lbl).clicked() {
                                self.settings_modal
                                    .draft_game_paths
                                    .retain(|(r, _), _| *r != reg);
                                self.controller
                                    .send(WorkerCommand::SyncLiveDbToRegion(reg));
                            }

                            if snap.has_original_db_backup
                                && ui
                                    .button(
                                        RichText::new("恢复系统初始备份")
                                            .color(Color32::from_rgb(255, 168, 120)),
                                    )
                                    .on_hover_text("将系统战网游戏目录恢复为启用本功能前的原始状态（需先关闭战网）")
                                    .clicked()
                            {
                                self.controller
                                    .send(WorkerCommand::RestoreOriginalProductDb);
                            }

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.button("关闭").clicked() {
                                    self.settings_modal.open = false;
                                }
                            });
                        });
                    }
                }
            });
        if !open {
            self.settings_modal.open = false;
        }
    }

    fn render_delete_confirm_modal(&mut self, ctx: &egui::Context) {
        let Some((id, name)) = self.confirm_delete.clone() else {
            return;
        };
        let mut keep_open = true;
        egui::Window::new("确认删除账号")
            .open(&mut keep_open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(360.0, 130.0))
            .show(ctx, |ui| {
                ui.label(format!(
                    "确定要从切换器中删除「{}」及其本地令牌备份吗？\n（不会影响暴雪服务器上的账号本身）",
                    name
                ));
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let del_btn = egui::Button::new(
                            RichText::new("确认删除").color(Color32::WHITE).strong(),
                        )
                        .fill(Color32::from_rgb(205, 55, 55));
                        if ui.add(del_btn).clicked() {
                            self.controller.send(WorkerCommand::DeleteProfile(id.clone()));
                            self.confirm_delete = None;
                        }
                        if ui.button("取消").clicked() {
                            self.confirm_delete = None;
                        }
                    });
                });
            });
        if !keep_open {
            self.confirm_delete = None;
        }
    }
}

fn region_tab(
    ui: &mut egui::Ui,
    current: &mut RegionFilter,
    value: RegionFilter,
    label: &str,
    accent: Color32,
) {
    let selected = *current == value;
    let btn = egui::Button::new(
        RichText::new(label)
            .size(12.5)
            .color(if selected {
                Color32::WHITE
            } else {
                Color32::from_rgb(176, 190, 214)
            })
            .strong(),
    )
    .corner_radius(CornerRadius::same(6))
    .fill(if selected {
        accent
    } else {
        Color32::from_rgb(28, 36, 50)
    });
    if ui.add(btn).clicked() {
        *current = value;
    }
}

fn badge(ui: &mut egui::Ui, text: &str, bg: Color32, fg: Color32) {
    Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.0).strong().color(fg));
        });
}

fn log_level_color(level: LogLevel) -> Color32 {
    match level {
        LogLevel::Info => Color32::from_rgb(154, 174, 202),
        LogLevel::Success => Color32::from_rgb(86, 214, 146),
        LogLevel::Warn => Color32::from_rgb(245, 190, 75),
        LogLevel::Error => Color32::from_rgb(248, 118, 112),
    }
}

fn build_system_font_definitions(fonts_dir: &std::path::Path) -> FontDefinitions {
    let mut fonts = FontDefinitions::default();

    // Load one font per script family so Chinese (SC/TC), Korean (Hangul), Japanese (Kana/Kanji),
    // and UI symbols all render cleanly without tofu boxes.
    let script_groups: &[(&str, &[&str])] = &[
        (
            "win_zh_sc",
            &["msyh.ttc", "msyhl.ttc", "simhei.ttf", "simsun.ttc", "Deng.ttf"],
        ),
        (
            "win_kr",
            &["malgun.ttf", "malgunsl.ttf", "gulim.ttc", "batang.ttc"],
        ),
        (
            "win_jp",
            &["YuGothM.ttc", "YuGothR.ttc", "meiryo.ttc", "msgothic.ttc"],
        ),
        ("win_zh_tc", &["msjh.ttc", "msjhl.ttc"]),
        ("win_sym", &["seguisym.ttf"]),
    ];

    let mut loaded_names: Vec<String> = Vec::new();
    for &(family_key, candidates) in script_groups {
        for file_name in candidates {
            let p = fonts_dir.join(file_name);
            if let Ok(bytes) = std::fs::read(&p) {
                fonts
                    .font_data
                    .insert(family_key.to_owned(), FontData::from_owned(bytes).into());
                loaded_names.push(family_key.to_owned());
                break;
            }
        }
    }

    if !loaded_names.is_empty() {
        let mut proportional = loaded_names.clone();
        if let Some(existing) = fonts.families.get(&FontFamily::Proportional) {
            proportional.extend(existing.iter().cloned());
        }
        fonts
            .families
            .insert(FontFamily::Proportional, proportional);

        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .extend(loaded_names);
    }

    fonts
}

fn configure_system_fonts(ctx: &egui::Context) {
    let windir = std::env::var_os("WINDIR")
        .or_else(|| std::env::var_os("SystemRoot"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
    let fonts = build_system_font_definitions(&windir.join("Fonts"));
    ctx.set_fonts(fonts);
}

fn configure_blizzard_dark_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = Color32::from_rgb(22, 28, 41);
    visuals.window_stroke = Stroke::new(1.0, Color32::from_rgb(56, 74, 104));
    visuals.panel_fill = Color32::from_rgb(18, 22, 31);
    visuals.faint_bg_color = Color32::from_rgb(26, 33, 48);
    visuals.extreme_bg_color = Color32::from_rgb(13, 17, 25);
    visuals.selection.bg_fill = Color32::from_rgb(0, 128, 210);
    visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);

    // Ensure high-contrast readable text on every dark surface regardless of OS light/dark mode.
    visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(26, 33, 48);
    visuals.widgets.noninteractive.fg_stroke =
        Stroke::new(1.0, Color32::from_rgb(220, 230, 245));
    visuals.widgets.noninteractive.bg_stroke =
        Stroke::new(1.0, Color32::from_rgb(48, 62, 86));

    visuals.widgets.inactive.bg_fill = Color32::from_rgb(35, 45, 64);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(35, 45, 64);
    visuals.widgets.inactive.fg_stroke =
        Stroke::new(1.0, Color32::from_rgb(228, 236, 250));
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(62, 78, 108));
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(46, 60, 86);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(46, 60, 86);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.5, Color32::WHITE);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(92, 124, 168));
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);

    visuals.widgets.active.bg_fill = Color32::from_rgb(0, 132, 214);
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(0, 132, 214);
    visuals.widgets.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::same(6);

    visuals.widgets.open.bg_fill = Color32::from_rgb(40, 52, 74);
    visuals.widgets.open.weak_bg_fill = Color32::from_rgb(40, 52, 74);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.open.corner_radius = CornerRadius::same(6);

    // Lock egui to Dark preference and apply the same visuals to both slots so Windows Light Mode
    // can never switch modals or controls back to dark-on-dark or light-on-light colors.
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, visuals.clone());
    ctx.set_visuals_of(egui::Theme::Light, visuals);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_fonts_render_cjk_and_korean_glyphs_on_windows() {
        let windir = std::env::var_os("WINDIR")
            .or_else(|| std::env::var_os("SystemRoot"))
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
        let fonts_dir = windir.join("Fonts");
        let defs = build_system_font_definitions(&fonts_dir);
        let prop = defs.families.get(&FontFamily::Proportional).unwrap();

        let has_kr_font = fonts_dir.join("malgun.ttf").is_file();
        let has_zh_font = fonts_dir.join("msyh.ttc").is_file();

        if has_kr_font {
            assert!(defs.font_data.contains_key("win_kr"));
            assert!(prop.iter().any(|k| k == "win_kr"));
        }
        if has_zh_font {
            assert!(defs.font_data.contains_key("win_zh_sc"));
            assert_eq!(prop.first().map(String::as_str), Some("win_zh_sc"));
        }

        let fonts = egui::epaint::Fonts::new(1.0, 2048, defs);
        let font_id = egui::FontId::proportional(15.0);
        if has_kr_font {
            assert!(
                fonts.has_glyphs(&font_id, "한글가힣ㄱㅎㅏㅣ#1234"),
                "Korean Hangul glyphs should be covered by fallback fonts"
            );
        }
        if has_zh_font {
            assert!(
                fonts.has_glyphs(&font_id, "暴雪战网账号切换器★●"),
                "Simplified Chinese and UI symbols should be covered"
            );
        }
    }
}
