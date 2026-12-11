//! App 的编辑器独立窗口渲染与标签关闭确认（`impl App` 方法，行为不变）。

use egui::RichText;

use crate::theme::Palette;

use super::widgets::*;
use super::App;

impl App {
    /// 关闭活动标签前的二次确认（会话仍连接时）。
    pub(super) fn close_tab_dialog(&mut self, ctx: &egui::Context) {
        // 单个窗口（标签菜单里点 AI 窗口的 ×）优先；否则确认的是整个标签。
        let (uid, single) = match (self.pending_close_one, self.pending_close_tab) {
            (Some(u), _) => (u, true),
            (None, Some(u)) => (u, false),
            (None, None) => return,
        };
        let Some(idx) = self.session_idx_by_uid(uid) else {
            // 会话已不在
            self.pending_close_one = None;
            self.pending_close_tab = None;
            return;
        };
        // 整个标签：根会话，以及折在它里面的 AI 窗口。单个窗口：只有它自己。
        let (root_uid, members) = if single {
            (uid, vec![idx])
        } else {
            let root_uid = super::session::tab_root_uid(&self.sessions, self.sessions[idx].uid);
            (
                root_uid,
                super::session::group_member_indices(&self.sessions, root_uid),
            )
        };
        let mut title = String::new();
        let mut ai_owned = false;
        let mut root_connected = false;
        // 根会话正连着一个 tmux 会话：关闭只是脱离；另给一个「关闭并结束」。
        // 单个 AI 窗口（single）不会是 tmux 会话（AI 开的会话不走 tmux）。
        let mut root_tmux: Option<String> = None;
        let mut dirty = 0usize;
        let mut ai_kids = 0usize;
        for &i in &members {
            let s = &self.sessions[i];
            if s.uid == root_uid {
                title = s.title.clone();
                ai_owned = s.ai_owned;
                root_connected = s.connected;
                if let crate::proto::TmuxMode::Attach(name) = &s.cfg.tmux {
                    if !single && s.connected && !s.tmux_kill_pending {
                        root_tmux = Some(name.clone());
                    }
                }
            }
            if s.ai_owned {
                ai_kids += 1;
            }
            dirty += super::util::lock_mutex(&self.editor_state).dirty_tabs_for_session(s.uid);
        }
        // 根会话自己也是 AI 开的时，ai_kids 把根算进去了；提示里说的是「另外打开的」。
        if ai_owned {
            ai_kids = ai_kids.saturating_sub(1);
        }
        let needs = members.iter().any(|&i| {
            let s = &self.sessions[i];
            let d = super::util::lock_mutex(&self.editor_state).dirty_tabs_for_session(s.uid);
            super::session::session_close_needs_confirm(s.connected, s.ai_owned, d)
        });
        if !needs {
            self.pending_close_one = None;
            self.pending_close_tab = None;
            return;
        }
        let mut decision: Option<bool> = None;
        let mut kill_tmux = false;
        egui::Modal::new(egui::Id::new("close_tab_modal")).show(ctx, |ui| {
            ui.set_width(if root_tmux.is_some() { 400.0 } else { 320.0 });
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(crate::i18n::tr("关闭会话", "Close session"))
                        .size(16.0)
                        .strong(),
                );
                ui.add_space(6.0);
                ui.label(if ai_owned {
                    match crate::i18n::current() {
                        crate::i18n::Lang::Zh => format!(
                            "「{title}」是 AI 正在使用的终端，关闭会立即终止这条连接——\
                             AI 之后对它的操作都会失败。确定关闭吗？"
                        ),
                        crate::i18n::Lang::En => format!(
                            "\"{title}\" is a terminal AI is currently using. Closing it \
                             immediately terminates that connection — any further AI action \
                             on it will fail. Close it?"
                        ),
                    }
                } else if let Some(name) = &root_tmux {
                    match crate::i18n::current() {
                        crate::i18n::Lang::Zh => format!(
                            "「{title}」仍在连接中。关闭只是脱离：tmux 会话 {name} 留在服务器上，\
                             里面的程序继续运行，下次打开这个连接可以接回。"
                        ),
                        crate::i18n::Lang::En => format!(
                            "\"{title}\" is still connected. Closing only detaches: tmux session \
                             {name} stays on the server with its programs running, and you can \
                             reattach next time you open this connection."
                        ),
                    }
                } else if root_connected {
                    match crate::i18n::current() {
                        crate::i18n::Lang::Zh => format!("「{title}」仍在连接中，确定关闭吗？"),
                        crate::i18n::Lang::En => {
                            format!("\"{title}\" is still connected. Close it?")
                        }
                    }
                } else {
                    match crate::i18n::current() {
                        crate::i18n::Lang::Zh => format!("确定关闭「{title}」吗？"),
                        crate::i18n::Lang::En => format!("Close \"{title}\"?"),
                    }
                });
                // 关会话会连同它打开的编辑器标签一起关掉：有没保存的修改必须说出来
                if ai_kids > 0 {
                    ui.add_space(6.0);
                    ui.label(match crate::i18n::current() {
                        crate::i18n::Lang::Zh => {
                            format!("其中 AI 打开的 {ai_kids} 个终端会一起关闭。")
                        }
                        crate::i18n::Lang::En => format!(
                            "{ai_kids} terminal(s) opened by AI in this tab will close too."
                        ),
                    });
                }
                if dirty > 0 {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(match crate::i18n::current() {
                            crate::i18n::Lang::Zh => format!(
                                "编辑器里有 {dirty} 个文件的修改尚未保存，关闭后这些修改会丢失。"
                            ),
                            crate::i18n::Lang::En => format!(
                                "{dirty} file(s) in the editor have unsaved changes that will be lost."
                            ),
                        })
                        .color(Palette::DANGER),
                    );
                }
            });
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if root_tmux.is_some() {
                    let (bw, kw) = (72.0, 150.0);
                    let total = bw * 2.0 + kw + ui.spacing().item_spacing.x * 2.0;
                    ui.add_space(((ui.available_width() - total) / 2.0).max(0.0));
                    if dialog_button(ui, crate::i18n::tr("关闭", "Close"), Some(Palette::ACCENT), bw) {
                        decision = Some(true);
                    }
                    if dialog_button(
                        ui,
                        crate::i18n::tr("关闭并结束 tmux 会话", "Close & end tmux session"),
                        Some(Palette::DANGER),
                        kw,
                    ) {
                        kill_tmux = true;
                    }
                    if dialog_button(ui, crate::i18n::tr("取消", "Cancel"), None, bw) {
                        decision = Some(false);
                    }
                    return;
                }
                let bw = 72.0;
                let total = bw * 2.0 + ui.spacing().item_spacing.x;
                ui.add_space(((ui.available_width() - total) / 2.0).max(0.0));
                if dialog_button(
                    ui,
                    crate::i18n::tr("关闭", "Close"),
                    Some(Palette::DANGER),
                    bw,
                ) {
                    decision = Some(true);
                }
                if dialog_button(ui, crate::i18n::tr("取消", "Cancel"), None, bw) {
                    decision = Some(false);
                }
            });
        });
        if kill_tmux {
            // 先让 worker 结束会话，等它回报成功（`TmuxKilled(Ok)`）再由 `pump_background` 关标签；
            // 失败则标签留着、报出原因。
            if let Some(i) = self.session_idx_by_uid(root_uid) {
                let s = &mut self.sessions[i];
                s.tmux_kill_pending = true;
                s.status = crate::i18n::tr("正在结束 tmux 会话 …", "Ending tmux session …").into();
                let _ = s.cmd_tx.send(crate::proto::UiCommand::TmuxKill);
            }
            self.pending_close_one = None;
            self.pending_close_tab = None;
            return;
        }
        match decision {
            Some(true) => {
                if single {
                    // 确认框开着时下标可能变过，按 uid 重新找
                    if let Some(i) = self.session_idx_by_uid(uid) {
                        self.close_session(i);
                    }
                } else {
                    self.close_session_group(root_uid);
                }
                self.pending_close_one = None;
                self.pending_close_tab = None;
            }
            Some(false) => {
                self.pending_close_one = None;
                self.pending_close_tab = None;
            }
            None => {}
        }
    }
}
