//! 异常退出后恢复标签（App 侧）：每帧把用户标签同步进本进程的记录；启动时认领上次异常退出留下的
//! 记录，弹框问用户要不要重新打开。记录的落盘与认领见 `store::restore`。
//!
//! 只恢复用户自己开的标签：AI 用 `open_session` 开的窗口属于那个 AI 进程，iShell 一重启它的
//! 身份就作废了（见 MCP 身份不变量），恢复出来也没有主人。

use egui::RichText;

use crate::crash::CrashSummary;
use crate::proto::{ConnectConfig, TmuxMode};
use crate::store::{LiveRecord, Orphan, TabRecord, TabTarget};
use crate::theme::Palette;
use crate::ui::connect::ConnectForm;

use super::widgets::dialog_button;
use super::App;

/// 一个会话该不该进恢复记录、记成什么。AI 的窗口（自己开的，或挂在用户标签下的）一律不记。
pub(super) fn record_of(
    cfg: &ConnectConfig,
    title: &str,
    ai_owned: bool,
    parent_uid: Option<u64>,
) -> Option<TabRecord> {
    if ai_owned || parent_uid.is_some() {
        return None;
    }
    let target = if cfg.is_local() {
        TabTarget::Local
    } else {
        TabTarget::Ssh {
            name: cfg.label.clone(),
            host: cfg.host.clone(),
            port: cfg.port,
            username: cfg.username.clone(),
            // 只有真正进了 tmux 的标签才有会话名（进去之后 UI 把 Choose/New 改写成 Attach）。
            tmux: match &cfg.tmux {
                TmuxMode::Attach(name) => Some(name.clone()),
                _ => None,
            },
        }
    };
    Some(TabRecord {
        title: title.to_string(),
        target,
    })
}

/// 记录 → 连接配置。远端标签回到已保存连接里取凭据（与双击连接同一条路）；记录里有 tmux 会话名
/// 就接回那个会话——它已经不在了，照 tmux 的老规矩停下来告诉用户，绝不悄悄新建。
pub(super) fn config_for(rec: &TabRecord, form: &ConnectForm) -> Result<ConnectConfig, String> {
    match &rec.target {
        TabTarget::Local => Ok(ConnectConfig::local()),
        TabTarget::Ssh {
            name,
            host,
            port,
            username,
            tmux,
        } => {
            let mut cfg = form.config_for_saved(name, host, *port, username)?;
            if let Some(session) = tmux {
                cfg.tmux = TmuxMode::Attach(session.clone());
            }
            Ok(cfg)
        }
    }
}

/// 启动时认领到的无主记录，等用户决定。持有记录的锁，决定之前别的实例认领不到。
pub(super) struct RestoreOffer {
    orphans: Vec<Orphan>,
    /// 每个标签一行 + 是否勾选（默认全选）。
    tabs: Vec<(TabRecord, bool)>,
    /// 那几次运行在 crash.log 里留下的最后一条错误记录（没有就空）。
    crashes: Vec<CrashSummary>,
    /// 点了「重新打开」之后没能恢复的标签及原因；有内容时弹框改为显示结果。
    failures: Vec<String>,
}

impl RestoreOffer {
    fn from_orphans(orphans: Vec<Orphan>) -> Option<Self> {
        Self::from_orphans_with(orphans, crate::crash::summary_for_pid)
    }

    /// 逐份看：有标签的要问恢复；没标签、但 crash.log 里有那次运行的错误记录的，要告诉用户崩过
    /// （没开标签就崩溃也是崩溃）；两样都没有的（例如被强杀、被注销时结束）没什么可说，直接删。
    fn from_orphans_with(
        orphans: Vec<Orphan>,
        summary: impl Fn(u32, u64) -> Option<CrashSummary>,
    ) -> Option<Self> {
        let mut kept = Vec::new();
        let mut tabs = Vec::new();
        let mut crashes = Vec::new();
        for o in orphans {
            let crash = summary(o.record.pid, o.record.started);
            if o.record.tabs.is_empty() && crash.is_none() {
                o.discard();
                continue;
            }
            tabs.extend(o.record.tabs.iter().cloned().map(|t| (t, true)));
            crashes.extend(crash);
            kept.push(o);
        }
        if kept.is_empty() {
            return None;
        }
        Some(Self {
            orphans: kept,
            tabs,
            crashes,
            failures: Vec::new(),
        })
    }

    fn discard(self) {
        for o in self.orphans {
            o.discard();
        }
    }
}

/// 启动后多长时间内继续找无主记录、隔多久找一次。
///
/// 为什么启动时找一次还不够：崩溃的进程不会立刻消失——Windows 要先给它写转储（2026-12 那批崩溃里
/// 两份转储隔了 4 秒），Linux 上 systemd-coredump 也一样，这期间它还攥着记录的锁。用户崩溃后马上
/// 重开 iShell，启动那一下正好认领不到；不再找，这份记录就要等到下一次启动才弹出来，那时早已过时。
const RESCAN_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
const RESCAN_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// App 上的恢复状态。
#[derive(Default)]
pub(super) struct Restore {
    /// 本进程自己的记录；建不起来（例如配置目录不可写）就是 `None`，功能静默关闭并记日志。
    live: Option<LiveRecord>,
    offer: Option<RestoreOffer>,
    /// 启动时刻与下一次补找的时刻（见 [`RESCAN_WINDOW`]）；过了窗口就是 `None`。
    started: Option<std::time::Instant>,
    next_scan: Option<std::time::Instant>,
}

impl Restore {
    /// `enabled = false`：截图 / logo 自检模式。那些标签是假的，而且截图模式用 `process::exit`
    /// 退出、不走 `on_exit`，建了记录下次正常启动就会弹框。
    pub(super) fn start(enabled: bool) -> Self {
        if !enabled {
            return Self::default();
        }
        let live = match LiveRecord::create() {
            Ok(l) => Some(l),
            Err(e) => {
                log::warn!("restore: cannot create the tab record, tab restore is off: {e}");
                None
            }
        };
        let orphans = crate::store::claim_orphans(live.as_ref().map(LiveRecord::id));
        let now = std::time::Instant::now();
        Self {
            offer: RestoreOffer::from_orphans(orphans),
            started: live.is_some().then_some(now),
            next_scan: live.is_some().then(|| now + RESCAN_EVERY),
            live,
        }
    }

    /// 启动后的补找（见 [`RESCAN_WINDOW`]）。到点且眼下没有待决定的提议时再认领一次；返回下一次
    /// 补找还要等多久（调用方据此排一帧重绘——空闲窗口不转帧，不排就永远等不到）。
    fn poll_rescan(
        &mut self,
        now: std::time::Instant,
        claim: impl FnOnce(Option<&str>) -> Vec<Orphan>,
    ) -> Option<std::time::Duration> {
        let (started, due) = (self.started?, self.next_scan?);
        if now.duration_since(started) >= RESCAN_WINDOW {
            self.next_scan = None;
            return None;
        }
        if now < due {
            return Some(due - now);
        }
        if self.offer.is_none() {
            let own = self.live.as_ref().map(LiveRecord::id);
            self.offer = RestoreOffer::from_orphans(claim(own));
        }
        self.next_scan = Some(now + RESCAN_EVERY);
        Some(RESCAN_EVERY)
    }

    /// 有待用户决定的恢复提议（启动时据此不弹连接框）。
    pub(super) fn has_offer(&self) -> bool {
        self.offer.is_some()
    }
}

fn crash_line(c: &CrashSummary) -> String {
    match c {
        CrashSummary::Native { code, at } => match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!("原生崩溃 {code}，位置 {at}"),
            crate::i18n::Lang::En => format!("native crash {code} at {at}"),
        },
        CrashSummary::Panic { location, message } => format!("panic: {message} ({location})"),
    }
}

fn tab_line(t: &TabRecord) -> String {
    match &t.target {
        TabTarget::Local => {
            // 本机标签的默认标题就是「本机」，再缀一遍成了「本机 — 本机」；改过名的才缀上
            let local = crate::i18n::tr("本机", "Local");
            if t.title == local {
                t.title.clone()
            } else {
                format!("{} — {local}", t.title)
            }
        }
        TabTarget::Ssh {
            host,
            port,
            username,
            tmux,
            ..
        } => {
            let mut s = format!("{} — {username}@{host}:{port}", t.title);
            if let Some(name) = tmux {
                s.push_str(&format!("  [tmux {name}]"));
            }
            s
        }
    }
}

impl App {
    /// 每帧：把当前的用户标签同步进本进程的恢复记录（有变化才写盘）；启动后一分钟内顺带补找
    /// 上次异常退出、当时还没释放的记录。
    pub(super) fn sync_restore_record(&mut self, ctx: &egui::Context) {
        let had_offer = self.restore.offer.is_some();
        if let Some(wait) = self
            .restore
            .poll_rescan(std::time::Instant::now(), crate::store::claim_orphans)
        {
            ctx.request_repaint_after(wait);
        }
        if !had_offer && self.restore.offer.is_some() && self.sessions.is_empty() {
            // 补找到了：连接框先让位（不恢复时再弹回来，见 restore_dialog）
            self.connect_form.open = false;
        }
        let Some(live) = self.restore.live.as_mut() else {
            return;
        };
        let tabs: Vec<TabRecord> = self
            .sessions
            .iter()
            .filter_map(|s| record_of(&s.cfg, &s.title, s.ai_owned, s.parent_uid))
            .collect();
        if let Err(e) = live.update(tabs) {
            log::warn!("restore: cannot write the tab record: {e}");
        }
    }

    /// 正常退出：删掉本进程的记录。
    pub(super) fn finish_restore_record(&mut self) {
        if let Some(live) = self.restore.live.take() {
            live.finish();
        }
    }

    /// 「上次没有正常退出」弹框。
    pub(super) fn restore_dialog(&mut self, ctx: &egui::Context) {
        let Some(offer) = self.restore.offer.as_mut() else {
            return;
        };
        enum Choice {
            Reopen,
            Dismiss,
        }
        let mut choice = None;
        egui::Modal::new(egui::Id::new("restore_modal")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.label(
                RichText::new(crate::i18n::tr(
                    "iShell 上次没有正常退出",
                    "iShell did not exit normally last time",
                ))
                .size(16.0)
                .color(Palette::TEXT),
            );
            ui.add_space(6.0);
            if !offer.failures.is_empty() {
                ui.label(crate::i18n::tr(
                    "下面这些标签没能恢复：",
                    "These tabs could not be restored:",
                ));
                for f in &offer.failures {
                    ui.label(RichText::new(f).color(Palette::DANGER));
                }
                ui.add_space(10.0);
                if dialog_button(ui, crate::i18n::tr("知道了", "OK"), None, 88.0) {
                    choice = Some(Choice::Dismiss);
                }
                return;
            }
            if !offer.crashes.is_empty() {
                ui.label(crate::i18n::tr(
                    "crash.log 里那次运行的最后一条错误记录：",
                    "Last error recorded in crash.log for that run:",
                ));
                for c in &offer.crashes {
                    ui.label(RichText::new(crash_line(c)).monospace().color(Palette::TEXT));
                }
                if let Some(p) = crate::store::crash_log_path() {
                    ui.label(
                        RichText::new(match crate::i18n::current() {
                            crate::i18n::Lang::Zh => format!("详细日志：{}", p.display()),
                            crate::i18n::Lang::En => format!("Details: {}", p.display()),
                        })
                        .weak(),
                    );
                }
                ui.add_space(8.0);
            }
            if offer.tabs.is_empty() {
                if dialog_button(ui, crate::i18n::tr("知道了", "OK"), None, 88.0) {
                    choice = Some(Choice::Dismiss);
                }
                return;
            }
            ui.label(match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!(
                    "当时开着 {} 个标签，要重新打开吗？（会照常连接；tmux 标签接回原来的会话）",
                    offer.tabs.len()
                ),
                crate::i18n::Lang::En => format!(
                    "{} tab(s) were open. Reopen them? (They connect as usual; tmux tabs reattach their sessions.)",
                    offer.tabs.len()
                ),
            });
            ui.add_space(4.0);
            egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                for (t, on) in &mut offer.tabs {
                    ui.checkbox(on, tab_line(t));
                }
            });
            ui.add_space(10.0);
            let picked = offer.tabs.iter().filter(|(_, on)| *on).count();
            ui.horizontal(|ui| {
                let label = match crate::i18n::current() {
                    crate::i18n::Lang::Zh => format!("重新打开 {picked} 个"),
                    crate::i18n::Lang::En => format!("Reopen {picked}"),
                };
                if picked > 0 && dialog_button(ui, &label, Some(Palette::ACCENT), 120.0) {
                    choice = Some(Choice::Reopen);
                }
                if dialog_button(ui, crate::i18n::tr("不用了", "No thanks"), None, 88.0) {
                    choice = Some(Choice::Dismiss);
                }
            });
        });
        match choice {
            None => {}
            Some(Choice::Dismiss) => {
                if let Some(offer) = self.restore.offer.take() {
                    offer.discard();
                }
                if self.sessions.is_empty() {
                    // 回到正常启动的样子：没有标签就弹连接框。
                    self.connect_form.open = true;
                }
            }
            Some(Choice::Reopen) => {
                let picks: Vec<TabRecord> = offer
                    .tabs
                    .iter()
                    .filter(|(_, on)| *on)
                    .map(|(t, _)| t.clone())
                    .collect();
                let failures = self.reopen_tabs(picks);
                if failures.is_empty() {
                    if let Some(offer) = self.restore.offer.take() {
                        offer.discard();
                    }
                    if self.sessions.is_empty() {
                        self.connect_form.open = true;
                    }
                } else if let Some(offer) = self.restore.offer.as_mut() {
                    // 弹框留着显示哪几个没恢复、为什么；点「知道了」才删记录并视情况弹连接框。
                    offer.failures = failures;
                }
            }
        }
    }

    /// 按记录重新打开标签，返回没能恢复的（「标题：原因」）。
    fn reopen_tabs(&mut self, picks: Vec<TabRecord>) -> Vec<String> {
        let mut failures = Vec::new();
        for rec in picks {
            match config_for(&rec, &self.connect_form) {
                Ok(cfg) => {
                    self.spawn_session(cfg);
                    if let Some(s) = self.sessions.last_mut() {
                        if !rec.title.is_empty() {
                            s.title = rec.title.clone();
                        }
                    }
                }
                Err(e) => failures.push(format!("{}：{e}", rec.title)),
            }
        }
        failures
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{AuthMethod, Transport};
    use crate::store::SavedConnection;

    fn cfg(label: &str, tmux: TmuxMode) -> ConnectConfig {
        ConnectConfig {
            host: "10.0.0.1".into(),
            port: 2222,
            username: "u".into(),
            auth: AuthMethod::Password("secret".into()),
            label: label.into(),
            jump: None,
            forward_agent: false,
            forward_x11: false,
            transport: Transport::Ssh,
            tmux,
        }
    }

    /// 门禁：AI 的窗口不进恢复记录——它们属于那个 AI 进程，iShell 重启后身份作废，恢复出来没有主人；
    /// 挂在用户标签下的 AI 窗口（parent_uid）同理。
    #[test]
    fn ai_windows_are_never_recorded() {
        let c = cfg("db", TmuxMode::Off);
        assert!(record_of(&c, "db", true, None).is_none(), "AI 自己开的窗口");
        assert!(record_of(&c, "db", false, Some(3)).is_none(), "挂在用户标签下的 AI 窗口");
        assert!(record_of(&c, "db", false, None).is_some(), "用户自己的标签要记");
    }

    /// 门禁：只有真正进了 tmux 的标签才记会话名；记录里没有密码。
    #[test]
    fn only_an_attached_tmux_session_is_recorded() {
        let attached = record_of(&cfg("db", TmuxMode::Attach("ishell-0123abcd".into())), "db", false, None)
            .unwrap();
        assert_eq!(
            attached.target,
            TabTarget::Ssh {
                name: "db".into(),
                host: "10.0.0.1".into(),
                port: 2222,
                username: "u".into(),
                tmux: Some("ishell-0123abcd".into()),
            }
        );
        for m in [TmuxMode::Off, TmuxMode::Choose, TmuxMode::New] {
            let r = record_of(&cfg("db", m.clone()), "db", false, None).unwrap();
            assert!(
                matches!(r.target, TabTarget::Ssh { tmux: None, .. }),
                "{m:?} 不该记会话名"
            );
        }
        assert!(!serde_json::to_string(&attached).unwrap().contains("secret"));
        let local = record_of(&ConnectConfig::local(), "本机", false, None).unwrap();
        assert_eq!(local.target, TabTarget::Local);
    }

    fn saved(name: &str, tmux: bool) -> SavedConnection {
        SavedConnection {
            name: name.into(),
            host: "10.0.0.1".into(),
            port: 2222,
            username: "u".into(),
            auth_kind: "password".into(),
            password: "pw-from-store".into(),
            tmux,
            ..Default::default()
        }
    }

    fn rec(name: &str, tmux: Option<&str>) -> TabRecord {
        TabRecord {
            title: name.into(),
            target: TabTarget::Ssh {
                name: name.into(),
                host: "10.0.0.1".into(),
                port: 2222,
                username: "u".into(),
                tmux: tmux.map(str::to_string),
            },
        }
    }

    /// 门禁：恢复出来的配置与双击那条已保存连接完全一致（凭据来自 connections.json，不来自记录），
    /// 记录里的 tmux 会话名覆盖成「接回」，绝不是「新建」或「选择」。
    #[test]
    fn a_restored_tab_uses_the_saved_credentials_and_reattaches_its_session() {
        let form = ConnectForm::with_saved(vec![saved("db", true)]);
        let c = config_for(&rec("db", Some("ishell-0123abcd")), &form).unwrap();
        assert!(matches!(&c.auth, AuthMethod::Password(p) if p == "pw-from-store"));
        assert_eq!(c.label, "db");
        assert_eq!(c.tmux, TmuxMode::Attach("ishell-0123abcd".into()));
        // 没进过 tmux 的标签：照这条连接的设置来（勾了会话保持就是「选择」）
        let c = config_for(&rec("db", None), &form).unwrap();
        assert_eq!(c.tmux, TmuxMode::Choose);
        let form = ConnectForm::with_saved(vec![saved("db", false)]);
        assert_eq!(config_for(&rec("db", None), &form).unwrap().tmux, TmuxMode::Off);
    }

    /// 门禁：启动后一分钟内每 5 秒补找一次（崩溃的进程写转储期间还攥着锁），过了窗口就停；
    /// 有待决定的提议时不找（不会叠出第二个弹框）。
    #[test]
    fn records_released_after_startup_are_still_found_within_the_window() {
        let t0 = std::time::Instant::now();
        let mut r = Restore {
            live: None,
            offer: None,
            started: Some(t0),
            next_scan: Some(t0 + RESCAN_EVERY),
        };
        let mut calls = 0;
        let mut claim = |_: Option<&str>| {
            calls += 1;
            Vec::new()
        };
        let one = std::time::Duration::from_secs(1);
        assert_eq!(r.poll_rescan(t0 + one, &mut claim), Some(RESCAN_EVERY - one));
        assert_eq!(r.poll_rescan(t0 + RESCAN_EVERY, &mut claim), Some(RESCAN_EVERY));
        assert_eq!(r.poll_rescan(t0 + RESCAN_EVERY * 2, &mut claim), Some(RESCAN_EVERY));
        assert_eq!(r.poll_rescan(t0 + RESCAN_WINDOW, &mut claim), None, "窗口过了就停");
        assert_eq!(r.poll_rescan(t0 + RESCAN_WINDOW * 2, &mut claim), None);
        assert_eq!(calls, 2, "窗口内到点各找一次，不到点不找、过了窗口不找");
    }

    /// 认领 `dir` 里的无主记录（同进程里别的测试 fork 会短暂攥住锁，见 store 测试的同名说明）。
    fn claim_n(dir: &std::path::Path, n: usize) -> Vec<Orphan> {
        for _ in 0..100 {
            let got = crate::store::claim_orphans_in(dir, None);
            if got.len() == n {
                return got;
            }
            drop(got);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("等不到 {n} 份无主记录");
    }

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("ishell-restore-app-{tag}-{}-{nanos}", std::process::id()))
    }

    fn panic_summary() -> CrashSummary {
        CrashSummary::Panic {
            location: "src/a.rs:1:1".into(),
            message: "boom".into(),
        }
    }

    /// 门禁：没开标签就崩溃，也要告诉用户（第一帧就崩的 ISHELL_CRASH_TEST 正是这种）；没标签、
    /// crash.log 里也没有那次记录的（被强杀之类）不打扰，记录直接删；逐份判断，不因为别的记录有
    /// 标签就把它留着。
    #[test]
    fn a_crash_without_tabs_is_still_reported() {
        // 没标签、有摘要 → 要说
        let dir = scratch_dir("crash");
        drop(LiveRecord::create_in(&dir).unwrap());
        let orphans = claim_n(&dir, 1);
        let (pid, started) = (orphans[0].record.pid, orphans[0].record.started);
        let offer = RestoreOffer::from_orphans_with(orphans, |p, s| {
            (p == pid && s == started).then(panic_summary)
        })
        .expect("没开标签就崩溃也要告诉用户");
        assert!(offer.tabs.is_empty());
        assert_eq!(offer.crashes, vec![panic_summary()]);
        offer.discard();
        let _ = std::fs::remove_dir_all(&dir);

        // 没标签、没摘要 → 不打扰，删掉
        let dir = scratch_dir("quiet");
        drop(LiveRecord::create_in(&dir).unwrap());
        assert!(RestoreOffer::from_orphans_with(claim_n(&dir, 1), |_, _| None).is_none());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "没什么可说的记录要删掉");
        let _ = std::fs::remove_dir_all(&dir);

        // 一份有标签、一份没标签也没摘要 → 只留有标签的那份
        let dir = scratch_dir("mixed");
        let mut with_tabs = LiveRecord::create_in(&dir).unwrap();
        with_tabs.update(vec![rec("db", None)]).unwrap();
        let keep = with_tabs.id().to_string();
        drop(with_tabs);
        std::thread::sleep(std::time::Duration::from_millis(2)); // id 带毫秒，错开
        drop(LiveRecord::create_in(&dir).unwrap());
        let offer = RestoreOffer::from_orphans_with(claim_n(&dir, 2), |_, _| None).unwrap();
        assert_eq!(offer.orphans.len(), 1);
        assert_eq!(offer.tabs.len(), 1);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, vec![format!("{keep}.json"), format!("{keep}.lock")]);
        offer.discard();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 门禁：找不到对应的已保存连接（改名、删除、当初就是临时连接）就拒绝，不拿别的连接凑。
    #[test]
    fn a_tab_without_its_saved_connection_is_refused() {
        let form = ConnectForm::with_saved(vec![saved("db", false)]);
        assert!(config_for(&rec("web", None), &form).is_err());
        let mut other_port = rec("db", None);
        if let TabTarget::Ssh { port, .. } = &mut other_port.target {
            *port = 22;
        }
        assert!(config_for(&other_port, &form).is_err(), "同名但端口不同");
        // 密文解不开：与双击一样拒绝（build 自己也挡），而且要说清是哪条连接、为什么——恢复弹框里
        // 只有一行原因，build 那句「请重新填写密码」没头没尾
        let mut broken = saved("db", false);
        broken.password = String::new();
        broken.password_decrypt_failed = true;
        let form = ConnectForm::with_saved(vec![broken]);
        let err = config_for(&rec("db", None), &form).unwrap_err();
        assert!(
            err.contains("db") && err.contains(crate::i18n::tr("解不开", "cannot be decrypted")),
            "{err}"
        );
    }
}
