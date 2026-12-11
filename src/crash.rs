//! 崩溃诊断与「一帧 panic 不带走整个应用」的兜底。
//!
//! # 背景
//!
//! iShell 是 GUI 程序，绝大多数用户从桌面项启动，stderr 没人看得到。以前一旦 UI 线程
//! panic，用户能提供的全部信息就是「它崩了」「有时候卡死」——既没有栈、也没有位置，
//! 只能靠猜。这个模块做两件事：
//!
//! 1. [`install_panic_hook`]：把每次 panic 的位置、消息、线程名、版本号和栈追加写到
//!    `~/.config/ishell/crash.log`（同时照常走 log 和默认 hook，不改变原有行为）。
//! 2. [`on_frame_panic`] / [`on_frame_ok`]：配合 `App::ui` 里的 `catch_unwind`，让**一帧
//!    绘制中的 panic** 不再终止进程——对 SSH 客户端来说，崩一次意味着所有会话断开、
//!    编辑器里没保存的内容全丢，代价远大于「这一帧少画了点东西」。
//!
//! # 这个兜底不是万能的，别把它当成不用修 bug 的理由
//!
//! `catch_unwind` 只能接住**能展开**的 panic，接不住 abort（`panic=abort`、双重 panic、
//! OOM），也修不了「卡死」——挂起不是 panic。而且被接住的那一帧状态是半截的，界面可能
//! 短暂错乱。它的定位是「把一次崩溃降级成一次闪烁 + 一条日志」，真正的修法永远是让
//! 那段代码不 panic（例如 IME 偏移一律走 `crate::ui::ime_safe`）。
//!
//! 依赖 `Cargo.toml` 里的 `panic = "unwind"`（那里已有注释说明不要改成 abort）。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// 连续多少帧都 panic 就不再兜底。
///
/// 一次性事故值得接住；连着几十帧都崩说明是稳定复现的坏状态，再接下去只是让一个
/// 画不出东西的窗口空转烧 CPU（用户看到的正是「卡死」），不如按原样崩掉，留下正常的
/// 退出路径和一份完整日志。
const GIVE_UP_AFTER: u32 = 30;

/// 累计多少次就不再兜底——**不管是否连续**。
///
/// 只看连续次数会漏掉最难受的一种：隔帧崩（panic → 恢复 → panic → …）。它每次都把
/// 连续计数清零，永远够不到 [`GIVE_UP_AFTER`]，于是应用带着一个半截界面无限空转烧 CPU，
/// 正是用户口中的「卡死」。累计上限把这条路一并封死。
const GIVE_UP_TOTAL: u32 = 100;

// 编译期守住两条上限的形状：兜底必须有限，且两条都得在——只留连续上限会被「隔帧崩」
// 绕过（每次恢复都把连续计数清零），应用就带着半截界面无限空转。
const _: () = assert!(GIVE_UP_AFTER >= 1 && GIVE_UP_AFTER <= 100);
const _: () = assert!(GIVE_UP_TOTAL >= GIVE_UP_AFTER && GIVE_UP_TOTAL <= 1000);

static CONSECUTIVE: AtomicU32 = AtomicU32::new(0);
static TOTAL: AtomicU32 = AtomicU32::new(0);
/// 本帧已经有地方 panic 过了。
///
/// 一帧现在有**两个**被 `catch_unwind` 罩住的入口：`App::logic`（每帧的后台推进，窗口不可见
/// 时也跑）和 `App::ui`（绘制）。少了这个标记，`logic` 里的 panic 会被紧接着成功返回的 `ui`
/// 调用 [`on_frame_ok`] 清零，[`GIVE_UP_AFTER`] 那条「连续崩就别兜了」永远够不到——退化成
/// 本文件开头明确点名的最难受的一种：每帧崩一次、每帧又"恢复"，应用带着一个半截状态无限
/// 空转（`on_frame_panic` 还会 `request_repaint`，于是是满速空转）。
static PANICKED_THIS_FRAME: AtomicBool = AtomicBool::new(false);
/// 用户点「知道了」时的累计次数。存计数而不是 bool：bool 是单向开关，点掉一次之后
/// 后续 99 次恢复都悄无声息，然后在累计上限那一刻毫无预兆地把整个进程带走。存计数就能在
/// 又崩了之后重新弹出来——每一次都是「状态可能已经不一致」的新警告，用户有机会先存盘。
static DISMISSED_AT: AtomicU32 = AtomicU32::new(0);

/// 安装 panic 钩子：日志 + 落盘，并保留默认行为（stderr 输出）。
///
/// 钩子自身绝不能 panic——里面所有 IO 错误一律忽略，不 unwrap。
pub fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".into());
        let msg = payload_str(info.payload());
        let thread = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_string();
        log::error!("panic at {loc} [thread {thread}]: {msg}");
        append_crash_log(&loc, &thread, &msg);
        default_hook(info);
    }));
}

/// 建配置目录，unix 上强制 0700——目录默认 0755，而里面装的是 crash.log 和已有的密钥/连接。
pub(crate) fn create_private_dir(dir: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let _ = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir);
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::create_dir_all(dir);
    }
}

/// 以 0600 打开（必要时创建）追加写文件。
///
/// 两步都要：`mode()` 只在**创建那一刻**生效，保证没有 0644 窗口；`set_permissions` 兜住
/// 「文件已经存在」的情况——比如旧版本或别的 umask 下留下的一份 0644 crash.log。
pub(crate) fn open_private_append(path: &std::path::Path) -> Option<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let f = opts.open(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Some(f)
}

/// 取 panic 载荷里的可读消息（`panic!` 的两种常见载荷类型）。
fn payload_str(p: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// 追加一条崩溃记录。超过 [`MAX_CRASH_LOG`] 就先截断重来——这份文件是给人看的诊断，
/// 不是审计日志，不能因为反复崩溃把用户磁盘吃满。
///
/// **权限必须是 0600**：panic 消息里可能带用户数据。本模块要处理的正是切片越界那一类，
/// 而 Rust 的 `str::slice_error_fail` 会把出错的字符串片段原样嵌进消息里——那可能是正在
/// 编辑的远端文件内容，或远端路径/文件名。多用户机器上落一个 0644 的文件等于把它们
/// 送给同机所有人。同 `store::crypto` 的既有约定（见 commit d0b9e3b「权限位显式掩码」）。
pub(crate) const MAX_CRASH_LOG: u64 = 256 * 1024;

fn append_crash_log(loc: &str, thread: &str, msg: &str) {
    use std::io::Write;

    let Some(path) = crate::store::crash_log_path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        create_private_dir(dir);
    }
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > MAX_CRASH_LOG {
        let _ = std::fs::remove_file(&path);
    }
    let bt = std::backtrace::Backtrace::force_capture();
    let Some(mut f) = open_private_append(&path) else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = f.write_all(panic_entry(std::process::id(), now, loc, thread, msg, &bt).as_bytes());
}

/// 一条 panic 记录的全文。pid + time：下次启动时按「哪个进程、在它启动之后」把这条记录对回那次
/// 异常退出（见 [`summary_in`]；两边的字段名靠往返测试钉住）。
fn panic_entry(
    pid: u32,
    now: u64,
    loc: &str,
    thread: &str,
    msg: &str,
    bt: &dyn std::fmt::Display,
) -> String {
    format!(
        "\n=== ishell {} panic ===\npid:      {pid}\ntime:     {}\nlocation: {loc}\nthread:   {thread}\nmessage:  {msg}\n{bt}\n",
        crate::version::VERSION,
        utc_string(now),
    )
}

/// 公历日期 ↔ 自 1970-01-01 起的天数（Howard Hinnant 的 days_from_civil / civil_from_days）。
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = (y - era * 400) as u64;
    let mp = u64::from(if m > 2 { m - 3 } else { m + 9 });
    let doy = (153 * mp + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = yoe as i64 + era * 400;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Unix 秒 → `YYYY-MM-DD hh:mm:ss UTC`（与原生崩溃记录的 `time:` 同一格式）。
pub(crate) fn utc_string(secs: u64) -> String {
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// [`utc_string`] 的逆运算。格式不对返回 `None`。
pub(crate) fn parse_utc(s: &str) -> Option<u64> {
    let s = s.trim().strip_suffix(" UTC")?;
    let (date, time) = s.split_once(' ')?;
    let mut dp = date.split('-').map(str::parse::<u32>);
    let (y, m, d) = (dp.next()?.ok()?, dp.next()?.ok()?, dp.next()?.ok()?);
    let mut tp = time.split(':').map(str::parse::<u64>);
    let (hh, mi, ss) = (tp.next()?.ok()?, tp.next()?.ok()?, tp.next()?.ok()?);
    if dp.next().is_some() || tp.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(i64::from(y), m, d);
    u64::try_from(days).ok().map(|days| days * 86_400 + hh * 3600 + mi * 60 + ss)
}

/// crash.log 里某次运行留下的最后一条记录（给「上次没有正常退出」的弹框用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CrashSummary {
    /// 原生崩溃：`code` 是异常码那一行（含名字与访问地址），`at` 是出错位置（模块+偏移）。
    Native { code: String, at: String },
    /// Rust panic：位置与消息首行（截断）。被 `catch_unwind` 接住的 panic 也在这里——它不一定是
    /// 那次退出的原因，所以界面上的措辞是「这次运行的最后一条错误记录」。
    Panic { location: String, message: String },
}

/// 在 crash.log 文本里找 `pid` 这个进程在 `since`（它的启动时刻，Unix 秒）之后写下的最后一条。
///
/// 两个条件缺一不可：Windows 的 pid 很快就会被复用，只认 pid 会把好几天前另一次运行的记录
/// 安到这次头上。旧版写的记录没有 `pid:`/`time:`，一律不认。
pub(crate) fn summary_in(log: &str, pid: u32, since: u64) -> Option<CrashSummary> {
    let mut found = None;
    for entry in log.split("\n=== ishell ").skip(1) {
        let mut lines = entry.lines();
        let head = lines.next().unwrap_or_default();
        let native = head.ends_with(" native crash ===");
        if !native && !head.ends_with(" panic ===") {
            continue;
        }
        let field = |name: &str| {
            entry
                .lines()
                .find_map(|l| l.strip_prefix(name))
                .map(|v| v.trim().to_string())
        };
        let pid_ok = field("pid:").and_then(|v| v.parse::<u32>().ok()) == Some(pid);
        let time_ok = field("time:").and_then(|v| parse_utc(&v)).is_some_and(|t| t >= since);
        if !(pid_ok && time_ok) {
            continue;
        }
        found = Some(if native {
            CrashSummary::Native {
                code: field("code:").unwrap_or_default(),
                at: field("at:").unwrap_or_default(),
            }
        } else {
            let message: String = field("message:").unwrap_or_default().chars().take(200).collect();
            CrashSummary::Panic {
                location: field("location:").unwrap_or_default(),
                message,
            }
        });
    }
    found
}

/// 读 crash.log，见 [`summary_in`]。
pub fn summary_for_pid(pid: u32, since: u64) -> Option<CrashSummary> {
    let path = crate::store::crash_log_path()?;
    let text = std::fs::read(&path).ok()?;
    summary_in(&String::from_utf8_lossy(&text), pid, since)
}

/// 新一帧起点（`App::logic` 开头调用）：清空上一帧遗留的 `PANICKED_THIS_FRAME`，
/// 避免前一帧 `ui()` 偶发 panic 的标记拖延到下一帧吞掉恢复计数。
pub fn begin_frame() {
    PANICKED_THIS_FRAME.store(false, Ordering::Relaxed);
}

/// 本帧绘制正常结束：清零连续计数——**但本帧另一半（`App::logic`）没崩过才算数**。
pub fn on_frame_ok() {
    if PANICKED_THIS_FRAME.swap(false, Ordering::Relaxed) {
        return; // 这一帧是「logic 崩了、ui 没崩」，不能当成干净的一帧
    }
    CONSECUTIVE.store(0, Ordering::Relaxed);
}

/// 本帧绘制 panic 且已被接住。连续崩太多次则不再兜底，让它照常崩。
pub fn on_frame_panic(ctx: &egui::Context) {
    PANICKED_THIS_FRAME.store(true, Ordering::Relaxed);
    let n = CONSECUTIVE.fetch_add(1, Ordering::Relaxed) + 1;
    let total = TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
    if n >= GIVE_UP_AFTER {
        panic!("连续 {n} 帧绘制都 panic，停止兜底（详见 crash.log）");
    }
    if total >= GIVE_UP_TOTAL {
        panic!("累计 {total} 帧绘制 panic，停止兜底（详见 crash.log）");
    }
    // 这一帧的界面是半截的，必须马上重画一帧把它补完整
    ctx.request_repaint();
}

/// 恢复提示这一帧该不该显示：崩过、且崩的次数比用户点「知道了」那一刻更多。
///
/// 单独成函数是为了能被测到——写在 `recovery_notice` 里就只能靠测试重抄一遍判断条件，
/// 那种测试永远为真，把条件写反了也照样通过。
fn notice_visible(total: u32, dismissed_at: u32) -> bool {
    total > 0 && total > dismissed_at
}

/// 发生过被接住的 panic 时，在界面上说明情况——否则用户只会看到「偶尔闪一下」，
/// 既不知道该保存退出，也不知道有日志可交。
pub fn recovery_notice(ctx: &egui::Context) {
    let total = TOTAL.load(Ordering::Relaxed);
    if !notice_visible(total, DISMISSED_AT.load(Ordering::Relaxed)) {
        return;
    }
    let path = crate::store::crash_log_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/.config/ishell/crash.log".into());
    egui::Window::new(crate::i18n::tr("内部错误已恢复", "Recovered from an internal error"))
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 16.0))
        .show(ctx, |ui| {
            // `i18n::tr` 只收 &'static str，这里要插值，故按语言分支各自 format
            ui.label(match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!(
                    "界面绘制发生了 {total} 次内部错误并已自动恢复。当前状态可能不完全正确，建议保存重要内容后重启 iShell。"
                ),
                crate::i18n::Lang::En => format!(
                    "The UI hit {total} internal error(s) and recovered automatically. State may be inconsistent — save your work and restart iShell."
                ),
            });
            ui.label(
                egui::RichText::new(match crate::i18n::current() {
                    crate::i18n::Lang::Zh => format!("详细日志：{path}"),
                    crate::i18n::Lang::En => format!("Details: {path}"),
                })
                .weak(),
            );
            ui.add_space(6.0);
            if ui.button(crate::i18n::tr("知道了", "Dismiss")).clicked() {
                DISMISSED_AT.store(total, Ordering::Relaxed);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_reads_both_common_panic_shapes() {
        let a: Box<dyn std::any::Any + Send> = Box::new("boom");
        let b: Box<dyn std::any::Any + Send> = Box::new(String::from("boom2"));
        let c: Box<dyn std::any::Any + Send> = Box::new(42u32);
        assert_eq!(payload_str(&*a), "boom");
        assert_eq!(payload_str(&*b), "boom2");
        assert_eq!(payload_str(&*c), "<non-string panic payload>");
    }

    /// crash.log 里可能有正在编辑的远端文件片段和路径（`str::slice_error_fail` 会把出错的
    /// 字符串嵌进 panic 消息），多用户机器上绝不能是 0644。已存在的旧文件也要被收紧。
    #[cfg(unix)]
    #[test]
    fn crash_log_is_created_and_repaired_as_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ishell-crashperm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        create_private_dir(&dir);
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700,
            "配置目录必须 0700"
        );

        let p = dir.join("crash.log");
        assert!(open_private_append(&p).is_some());
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600,
            "新建时必须 0600"
        );

        // 旧版本/别的 umask 留下的 0644 文件，再次打开时要被收紧
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(open_private_append(&p).is_some());
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600,
            "已存在的宽权限文件必须被收紧"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 一帧的两半：`App::logic` 崩了、`App::ui` 没崩，**不能**算作干净的一帧。
    /// 算干净的话连续计数每帧被清零，`GIVE_UP_AFTER` 永远够不到，只剩满速空转。
    #[test]
    fn a_panic_in_the_logic_half_is_not_erased_by_a_clean_ui_half() {
        CONSECUTIVE.store(0, Ordering::Relaxed);
        PANICKED_THIS_FRAME.store(false, Ordering::Relaxed);
        // 模拟：logic 崩 → ui 正常
        PANICKED_THIS_FRAME.store(true, Ordering::Relaxed);
        CONSECUTIVE.store(1, Ordering::Relaxed);
        on_frame_ok();
        assert_eq!(
            CONSECUTIVE.load(Ordering::Relaxed),
            1,
            "logic 崩过的那一帧被 ui 的成功清零了——连续崩判定就此失效"
        );
        // 下一帧两半都干净 → 才允许清零
        on_frame_ok();
        assert_eq!(CONSECUTIVE.load(Ordering::Relaxed), 0);
        CONSECUTIVE.store(0, Ordering::Relaxed);
    }

    #[test]
    fn utc_round_trips_and_matches_known_dates() {
        assert_eq!(utc_string(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc_string(951_782_400), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc_string(1_700_000_000), "2023-11-14 22:13:20 UTC");
        for t in [0u64, 59, 86_399, 951_782_400, 1_700_000_000, 4_102_444_800] {
            assert_eq!(parse_utc(&utc_string(t)), Some(t), "{t}");
        }
        assert_eq!(parse_utc("2026-13-01 00:00:00 UTC"), None);
        assert_eq!(parse_utc("2026-12-11 08:01:24"), None, "缺 UTC 后缀");
    }

    const LOG: &str = "\n=== ishell 0.30.4 panic ===\nlocation: src/a.rs:1:1\nthread:   main\nmessage:  old format\n\
\n=== ishell 0.30.5 panic ===\npid:      36372\ntime:     2026-12-01 01:00:00 UTC\nlocation: src/old.rs:9:9\nthread:   main\nmessage:  same pid, days earlier\n\
\n=== ishell 0.30.5 panic ===\npid:      36372\ntime:     2026-12-11 08:00:30 UTC\nlocation: src/ui.rs:7:3\nthread:   main\nmessage:  byte index 5 is not a char boundary\nsecond line\n\
\n=== ishell 0.30.5 native crash ===\npid:      36372\ntime:     2026-12-11 08:01:24 UTC\nthread:   4242\ncode:     0xc0000005 EXCEPTION_ACCESS_VIOLATION (read 0xffffffffffffffff)\nat:       ishell.exe+0x557926\ncaught:   vectored handler\nstack:\n  #00 ishell.exe+0x557926\n\
\n=== ishell 0.30.5 panic ===\npid:      777\ntime:     2026-12-11 09:00:00 UTC\nlocation: src/b.rs:2:2\nthread:   main\nmessage:  another process\n";

    /// 门禁：按「pid + 在那次启动之后」找最后一条。只认 pid 会把几天前同号进程的记录安到这次头上。
    #[test]
    fn the_summary_is_the_last_entry_of_that_run_only() {
        let started = parse_utc("2026-12-11 08:00:00 UTC").unwrap();
        assert_eq!(
            summary_in(LOG, 36372, started),
            Some(CrashSummary::Native {
                code: "0xc0000005 EXCEPTION_ACCESS_VIOLATION (read 0xffffffffffffffff)".into(),
                at: "ishell.exe+0x557926".into(),
            })
        );
        // 同一个 pid，但那次运行是 12-01 启动的、只崩过一次 panic：不能拿到 12-11 的原生崩溃
        let earlier = parse_utc("2026-12-01 00:59:00 UTC").unwrap();
        let only_old = LOG.split("\n=== ishell 0.30.5 panic ===\npid:      36372\ntime:     2026-12-11").next().unwrap();
        assert_eq!(
            summary_in(only_old, 36372, earlier),
            Some(CrashSummary::Panic {
                location: "src/old.rs:9:9".into(),
                message: "same pid, days earlier".into(),
            })
        );
        // 这次运行（12-11 08:00 启动）之后同 pid 没有记录 → 没有摘要，哪怕更早有同号记录
        let after = parse_utc("2026-12-11 08:05:00 UTC").unwrap();
        assert_eq!(summary_in(LOG, 36372, after), None);
        assert_eq!(summary_in(LOG, 1, 0), None);
        // panic 记录取消息首行
        let only_panic = LOG.split("\n=== ishell 0.30.5 native crash").next().unwrap();
        assert_eq!(
            summary_in(only_panic, 36372, started),
            Some(CrashSummary::Panic {
                location: "src/ui.rs:7:3".into(),
                message: "byte index 5 is not a char boundary".into(),
            })
        );
    }

    /// 门禁：panic 钩子真正写出的那段文字，启动时的摘要读得出来（写、读两头的字段名不能各改各的）。
    #[test]
    fn a_written_panic_entry_is_found_by_the_startup_summary() {
        let now = parse_utc("2026-12-11 08:30:00 UTC").unwrap();
        let text = panic_entry(
            4242,
            now,
            "src/app/frame.rs:42:9",
            "main",
            "index out of bounds\nsecond line",
            &"stack backtrace:\n   0: ishell::main",
        );
        assert_eq!(
            summary_in(&text, 4242, now - 60),
            Some(CrashSummary::Panic {
                location: "src/app/frame.rs:42:9".into(),
                message: "index out of bounds".into(),
            })
        );
        assert_eq!(summary_in(&text, 4242, now + 1), None, "那次运行启动之前的记录不算");
    }

    /// 「知道了」记的是当时的累计次数，不是一个单向开关：再崩就得再弹。
    /// 存 bool 的话，点掉一次之后剩下 99 次恢复全程无声，然后在累计上限那一刻
    /// 毫无预兆地把进程带走。
    #[test]
    fn dismissal_is_rearmed_by_a_later_panic() {
        assert!(!notice_visible(0, 0), "没崩过就不该显示");
        assert!(notice_visible(1, 0), "崩过且没点掉，必须显示");
        assert!(!notice_visible(3, 3), "点掉那一刻不该再显示");
        assert!(notice_visible(4, 3), "之后又崩了必须重新弹出来");
    }
}
