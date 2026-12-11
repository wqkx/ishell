//! tmux 会话保持：标签的交互通道仍然申请 PTY、设好环境变量，但最后一步不开登录 shell，
//! 而是在这个 PTY 里直接执行 tmux 客户端（`new-session` / `attach-session`）。断网时远端的
//! tmux 会话连同里面的程序都还在，重连时接回同一个会话即可。
//!
//! 前半部分是纯函数（拼命令、解析输出、做决定），都在本文件末尾测；后半部分 [`resolve`] 是开
//! PTY 之前那一段流程，由 `ssh::run` 调用。
//!
//! 依据（tmux 官方 CHANGES 与 man page，2026-12-11 核对）：
//!
//! - `-t =名字` 只接受**精确**匹配，2.1 起才有。不带 `=` 时 tmux 依次按精确名、**名字前缀**、
//!   glob 去匹配——自己的会话不在时，`kill-session -t ishell-1a` 可能结束掉别人的 `ishell-1a2b…`。
//!   所以每个 `-t` 都带 `=`（[`target`] 是唯一出口）。
//! - 低于 2.1 的 tmux 会把 `=名字` 当成字面名字，`has-session` 于是永远说「不在」——活着的
//!   会话会被误报成已不存在、诱导用户新建，旧会话成了孤儿。所以版本不够直接拒绝。
//! - `has-session`：会话不存在退出 1、存在退出 0（man page 写明）。但 tmux 客户端出**任何**错都
//!   退出 1——实测 3.2a：socket 目录权限不安全时会话明明活着，`has-session` 照样退 1。所以「不在了」
//!   还要看 tmux 的原话（[`says_no_such_session`]），`list-sessions` / `kill-session` 同理。
//! - 客户端脱离 / 会话结束时客户端的退出码：**文档没写**。本模块不依赖它：只当「tmux 客户端带退出码
//!   结束了」（`ShellExited`，不自动重连）。
//! - 客户端靠自己环境里的 `LC_ALL` / `LC_CTYPE` / `LANG` 判断终端是不是 UTF-8，判不出就把所有非 ASCII
//!   字符画成 `_`（3.2a `tty_check_codeset`，实测）。所以进客户端的命令一律带 `-u`（见 [`CLIENT`]）。

use std::collections::VecDeque;
use std::time::Duration;

use russh::client::Handle;
use tokio::sync::mpsc::UnboundedReceiver;

use super::auth::{exec_capture_bytes, exec_status, ClientHandler};
use super::{sh_quote, UiSink};
use crate::proto::{TmuxMode, TmuxPick, TmuxSessionInfo, UiCommand, WorkerEvent};

/// iShell 建的会话都叫 `ishell-<8 位小写十六进制>`。选择框只列这种名字的会话，结束也只认这种名字。
pub const NAME_PREFIX: &str = "ishell-";
const NAME_HEX_LEN: usize = 8;

/// `-t =名字` 精确匹配所需的最低版本（CHANGES「FROM 2.0 TO 2.1」）。
const MIN_VERSION: (u32, u32) = (2, 1);

pub const VERSION_CMD: &str = "tmux -V";

/// [`LIST_CMD`] 的字段分隔符。必须是可打印字符：**实测 tmux 3.2a 会把 `-F` 输出里的控制字符
/// （包括制表符）换成 `_`**，用制表符分隔时整行认不出、选择框永远是空的（端到端实测踩到）。
/// 会话名受 [`is_ishell_name`] 约束、两个数字字段都不含 `|`；路径放最后、按 `splitn` 切，
/// 路径里真有 `|` 也只会落在最后一段里。
const LIST_SEP: char = '|';

/// 列出会话（字段顺序与 [`parse_list`] 一致，分隔符见 [`LIST_SEP`]）。
const LIST_CMD: &str = "tmux list-sessions -F '#{session_name}|#{session_attached}|#{session_created}|#{pane_current_command}|#{pane_current_path}'";

/// 远端一条探测命令的上限：远端卡住时不能让整个连接无限挂在「连接中」。
const EXEC_TIMEOUT: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------- 纯函数

/// 是不是 iShell 建的会话名。
pub fn is_ishell_name(name: &str) -> bool {
    name.strip_prefix(NAME_PREFIX).is_some_and(|h| {
        h.len() == NAME_HEX_LEN && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// 新会话名。名字只求不撞、不求不可猜（谁能看到它，谁就已经能以这个账号登录这台服务器），
/// 所以本机熵源不可用时退回时间戳——这不是安全判据，退回不降低任何保护。
pub fn generate_name() -> String {
    let hex = crate::mcp_protocol::random_hex(NAME_HEX_LEN / 2).unwrap_or_else(|| {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32))
            .unwrap_or(0);
        format!("{n:08x}")
    });
    format!("{NAME_PREFIX}{hex}")
}

/// `-t` 的取值：一律 `=名字`（精确匹配），并做 shell 引用。所有带 `-t` 的命令都必须经过这里。
fn target(name: &str) -> String {
    sh_quote(&format!("={name}"))
}

/// 在 PTY 里运行 tmux 客户端（新建 / 接回 / 强制接入）的命令前缀。`-u` 告诉 tmux 终端是 UTF-8
/// （iShell 的终端恒为 UTF-8）。不带时 tmux 看 `LC_ALL` / `LC_CTYPE` / `LANG`，而 exec 通道里它们
/// 常常是空的：iShell 的 `LANG` / `LC_ALL` 要 sshd 配了 `AcceptEnv` 才收，非登录 shell 又不读
/// profile——**实测 3.2a 此时中文全画成 `_`，加 `-u` 正常**。`-u` 是 tmux 的全局参数（2.1 起就有），
/// 必须紧跟在 `tmux` 后面、子命令前面。
const CLIENT: &str = "tmux -u";

pub fn new_session_cmd(name: &str) -> String {
    format!("{CLIENT} new-session -s {}", sh_quote(name))
}

pub fn attach_cmd(name: &str) -> String {
    format!("{CLIENT} attach-session -t {}", target(name))
}

/// 强制接入：`-d` 把此刻接着这个会话的其它客户端踢下线。只给用户在选择框里明确点的
/// 「强制接入」用；断线重连走 [`attach_cmd`]。
pub fn force_attach_cmd(name: &str) -> String {
    format!("{CLIENT} attach-session -d -t {}", target(name))
}

pub fn has_session_cmd(name: &str) -> String {
    format!("tmux has-session -t {}", target(name))
}

pub fn kill_cmd(name: &str) -> String {
    format!("tmux kill-session -t {}", target(name))
}

/// `tmux -V` 的结论。
#[derive(Debug, PartialEq, Eq)]
pub enum VersionCheck {
    Ok,
    /// 版本号认得、但低于 [`MIN_VERSION`]。带原始版本串。
    TooOld(String),
    /// 有 `tmux …` 这一行，但版本串认不出。带原始版本串。
    Unrecognized(String),
    /// 输出里没有 `tmux …` 这一行（没装、跑不起来）。
    Missing,
}

/// 解析 `tmux -V`。取**最后一行**以 `tmux ` 开头的输出：sshd 跑命令时 bash 仍会读 `.bashrc`，
/// 有的 `.bashrc` 会往 stdout 打字。
///
/// 认得的形式：`3.3a`、`2.1`、`next-3.4`、`3.0-rc5`（取开头的「主.次」）；以及 `master`（源码
/// 构建）和 `openbsd-*`（OpenBSD 系统自带）这两种不带数字版本、但都是新代码的写法。其它一律
/// 认不出——认不出就拒绝，因为放行一个其实低于 2.1 的 tmux 会把活着的会话误报成已不存在。
pub fn check_version(stdout: &str) -> VersionCheck {
    let Some(raw) = stdout
        .lines()
        .rev()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("tmux "))
    else {
        return VersionCheck::Missing;
    };
    let raw = raw.trim();
    if raw == "master" || raw.starts_with("openbsd-") {
        return VersionCheck::Ok;
    }
    let v = raw.strip_prefix("next-").unwrap_or(raw);
    let Some((major, rest)) = v.split_once('.') else {
        return VersionCheck::Unrecognized(raw.to_string());
    };
    let minor: String = rest.chars().take_while(char::is_ascii_digit).collect();
    match (major.parse::<u32>(), minor.parse::<u32>()) {
        (Ok(ma), Ok(mi)) if (ma, mi) >= MIN_VERSION => VersionCheck::Ok,
        (Ok(_), Ok(_)) => VersionCheck::TooOld(raw.to_string()),
        _ => VersionCheck::Unrecognized(raw.to_string()),
    }
}

/// 版本探测的结论：能用就 `Ok`，否则是给用户看的原因（连接随即断开、不自动重连）。
///
/// 必须先看退出码再信 stdout：远端没装 tmux（127）或运行失败（非 0）时，`.bashrc` 往 stdout
/// 打的字如果碰巧以 `tmux ` 开头，不能把失败误判成「版本认不出」甚至「可用」。
pub fn probe_verdict(code: i32, stdout: &str, stderr: &str) -> Result<(), String> {
    let zh = matches!(crate::i18n::current(), crate::i18n::Lang::Zh);
    if code == 127 {
        return Err(if zh {
            "远端找不到 tmux。请先在服务器上安装 tmux，或在连接设置里取消「tmux 会话保持」。\
             如果 tmux 装在家目录（如 ~/.local/bin），注意：SSH 执行命令时用的是非登录 shell 的 PATH"
                .to_string()
        } else {
            "tmux was not found on the remote. Install it, or turn off \"tmux session keep-alive\" \
             for this connection. If tmux lives in your home directory (e.g. ~/.local/bin), note that \
             SSH runs commands with a non-login shell's PATH"
                .to_string()
        });
    }
    if code != 0 {
        let detail = first_line(stderr);
        return Err(if zh {
            format!("远端无法运行 tmux（退出码 {code}）：{detail}")
        } else {
            format!("Could not run tmux on the remote (exit {code}): {detail}")
        });
    }
    match check_version(stdout) {
        VersionCheck::Ok => Ok(()),
        VersionCheck::TooOld(v) => Err(if zh {
            format!("远端 tmux 版本 {v} 过低，需要 2.1 或更新（接回会话要用精确匹配 `-t =名字`）。请升级 tmux，或在连接设置里取消「tmux 会话保持」")
        } else {
            format!("Remote tmux {v} is too old; 2.1 or newer is required (exact-match `-t =name`). Upgrade tmux, or turn off \"tmux session keep-alive\" for this connection")
        }),
        VersionCheck::Unrecognized(v) => Err(if zh {
            format!("认不出远端 tmux 的版本「{v}」，为避免接错会话已拒绝连接。请在连接设置里取消「tmux 会话保持」")
        } else {
            format!("Unrecognized remote tmux version \"{v}\"; refusing so as not to attach the wrong session. Turn off \"tmux session keep-alive\" for this connection")
        }),
        VersionCheck::Missing => {
            let detail = first_line(stderr);
            Err(if zh {
                format!("远端无法运行 tmux（退出码 {code}）：{detail}")
            } else {
                format!("Could not run tmux on the remote (exit {code}): {detail}")
            })
        }
    }
}

fn first_line(s: &str) -> &str {
    s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("")
}

/// 从 `LIST_CMD` 的输出里挑出 iShell 建的会话，带上各自接着的客户端数；新的排前面。
/// 没人接着的可以接入/结束；有客户端接着的只能强制接入（选择框分两组显示，见 [`pick_allowed`]）。
///
/// 认不出的行（`.bashrc` 的输出、别人的会话、字段不全或 `session_attached` 不是数字）一律跳过：
/// 选择框里少一行没关系，多出一个别人的会话可能被用户点「结束」。
pub fn parse_list(stdout: &str) -> Vec<TmuxSessionInfo> {
    let mut out: Vec<TmuxSessionInfo> = stdout
        .lines()
        .filter_map(|line| {
            let mut f = line.splitn(5, LIST_SEP);
            let name = f.next()?;
            let attached: u32 = f.next()?.trim().parse().ok()?;
            let created = f.next()?.trim().parse().unwrap_or(0);
            let command = f.next()?.to_string();
            let path = f.next().unwrap_or("").to_string();
            is_ishell_name(name).then(|| TmuxSessionInfo {
                name: name.to_string(),
                clients: attached,
                created,
                command,
                path,
            })
        })
        .collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.created));
    out
}

/// 重连时 `has-session -t =名字` 的结论。
#[derive(Debug, PartialEq, Eq)]
pub enum Reattach {
    /// 会话还在：接回。
    Attach,
    /// 会话不在了：停下来告诉用户。**绝不**在这里新建——用户会以为任务还在。
    Gone,
    /// 别的失败（tmux 报的不是「不存在」、退出码不是 0/1）：原样报给用户。
    Failed(String),
}

pub fn reattach_decision(code: i32, stderr: &str) -> Reattach {
    match code {
        0 => Reattach::Attach,
        // man page：「Report an error and exit with 1 if the specified session does not exist」。
        // 但反过来不成立：tmux 出任何错都退 1。只有 tmux 明说不存在才算不在了。
        1 if says_no_such_session(stderr) => Reattach::Gone,
        _ => Reattach::Failed(first_line(stderr).to_string()),
    }
}

/// tmux 的报错是不是在说「会话 / server 不存在」。tmux 客户端出任何错都退出 1，光看退出码分不出
/// 「会话不在了」和「会话活着、只是这次 tmux 自己出了错」，必须看原话。认这几种（tmux 3.2a 实测；
/// 2.1 / 2.9 / 3.0 / 3.5a 源码核对）：
///
/// - `can't find session: 名字`：server 在、会话不在（2.1 的写法没有冒号）；
/// - `no current target`：server 在、一个会话都没有（`exit-empty off` 时；2.1 写作 `no current session`）；
/// - `no server running on <socket>`：server 已经不在、socket 文件残留；
/// - `error connecting to <socket> (No such file or directory)`：socket 不存在——从没起过 server，
///   或服务器重启过（/tmp 清空）。**已知局限**：server 活着、只是 socket 文件被删了（例如 /tmp 被定期
///   清理）时，tmux 报的是同一句话，客户端这边分不出来（实测 3.2a；给 server 发 SIGUSR1 会重建 socket）。
/// - `failed to connect to server: No such file or directory` / `Connection refused`：tmux 2.1 在没有
///   server 或残留死 socket 时的写法（2.2 起才改用 `no server running on` / `error connecting to`）。
///
/// 其它一律不算，例如实测的 `directory … has unsafe permissions`（会话照样活着）。认不出的原话只会让
/// 调用方报「检查失败」并原样显示 tmux 的报错，不会把活着的会话说成不在了。
pub fn says_no_such_session(stderr: &str) -> bool {
    stderr.lines().map(str::trim).any(|l| {
        l.starts_with("can't find session")
            || l == "no current target"
            || l == "no current session"
            || l.starts_with("no server running on ")
            || (l.starts_with("error connecting to ") && l.ends_with("(No such file or directory)"))
            || (l.starts_with("failed to connect to server: ")
                && (l.ends_with("No such file or directory") || l.ends_with("Connection refused")))
    })
}

/// `exec_status` / `exec_capture_bytes` 在通道结束、却没收到退出码时给的值（见 `ssh::auth`）。
const NO_EXIT_STATUS: i32 = -1;

/// 一条 tmux 命令没给出退出码，是不是因为整条 SSH 连接断了（`closed` 取 `Handle::is_closed()`）。
/// 是：这次检查不算数，按一次性失败处理、自动重连照常——绝不能当成「远端用不了 tmux」或「会话检查
/// 失败」停掉重连，断网正是这个功能要扛的场合。连接还在却没有退出码（命令被信号杀掉）不算：那是
/// 远端真出了问题。
///
/// russh 0.61.2 在连接结束时先关 `Handle` 的接收端（`client::Session::run`），之后才丢弃各通道，
/// 所以通道因断线结束、`wait()` 返回 `None` 时，`is_closed()` 已经为真。
pub fn connection_lost(code: i32, closed: bool) -> bool {
    code == NO_EXIT_STATUS && closed
}

/// `kill-session` 的结论。会话本来就不在了也算成功（目的已经达到），但只认 tmux 明说不存在：别的
/// 失败里会话可能还活着（实测 3.2a：socket 目录权限不安全时 `kill-session` 退 1、会话照旧）。当成
/// 成功的话标签会被关掉，用户以为结束了，里面的程序却还在跑。
pub fn kill_verdict(code: i32, stderr: &str) -> Result<(), String> {
    match code {
        0 => Ok(()),
        1 if says_no_such_session(stderr) => Ok(()),
        _ => {
            let detail = first_line(stderr);
            Err(if detail.is_empty() {
                format!("exit {code}")
            } else {
                format!("{detail} ({code})")
            })
        }
    }
}

/// `list-sessions` 的结论：退 0 就解析；退 1 且 tmux 明说没有 server（[`says_no_such_session`]）就是
/// 「没有可接回的会话」；其它失败原样报错。**不能**当成空列表直接新建：用户会以为旧会话都没了，
/// 其实只是这次没列出来（实测 3.2a：socket 目录权限不安全时 `list-sessions` 退 1，会话都还活着）。
pub fn list_verdict(code: i32, stdout: &str, stderr: &str) -> Result<Vec<TmuxSessionInfo>, String> {
    match code {
        0 => Ok(parse_list(stdout)),
        1 if says_no_such_session(stderr) => Ok(Vec::new()),
        _ => {
            let detail = first_line(stderr);
            Err(match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("列出 tmux 会话失败（退出码 {code}）：{detail}"),
                crate::i18n::Lang::En => {
                    format!("Listing tmux sessions failed (exit {code}): {detail}")
                }
            })
        }
    }
}

/// 选择框发回来的名字能不能照办：必须是刚才列给用户的那几个之一、是 iShell 的会话名，而且分组
/// 对得上——「接入」「结束」只认没人接着的（`busy = false`），「强制接入」只认有客户端接着的
/// （`busy = true`）。「结束」毁掉会话里的程序，「强制接入」把别的终端踢下线：宁可拒绝一个合法
/// 请求，也不能执行一个列表外、或换了分组的名字。
pub fn pick_allowed(name: &str, offered: &[TmuxSessionInfo], busy: bool) -> bool {
    is_ishell_name(name) && offered.iter().any(|s| s.name == name && (s.clients > 0) == busy)
}

/// 进入 tmux 之前，把排队的键盘输入全部丢掉。
///
/// 标签显示「重连中」或选择框开着时，用户敲的键照样发给 worker，在开通道之前排在 prelude 里，
/// 开通道后原样回放。普通 shell 无所谓；tmux 接回的却是一个**正在运行**的会话，那些字节会落进
/// 它此刻的前台程序——vim、REPL、某个密码提示符。尺寸、端口转发等其它指令照常保留。
pub fn drop_typeahead(prelude: VecDeque<UiCommand>) -> VecDeque<UiCommand> {
    prelude
        .into_iter()
        .filter(|c| !matches!(c, UiCommand::TerminalInput(_)))
        .collect()
}

// ---------------------------------------------------------------- 流程

/// [`resolve`] 没能给出一条要执行的 tmux 命令。
pub(super) enum Stop {
    /// 重连也没用（会话不在了 / 远端用不了 tmux）。已经向 UI 发过 `TmuxGone` / `TmuxUnavailable`；
    /// 带的是 `Disconnected` 的文案。
    Halt(String),
    /// 一次性的失败（开不了探测通道、超时、执行中途连接断了）：只发 `Disconnected`，自动重连照常。
    Transient(String),
    /// 用户在选择框里取消，或 UI 侧通道已关闭。
    Cancelled,
}

/// 开 PTY 之前的 tmux 这一步：探测版本 → 按 `mode` 决定接回哪个会话 / 新建 / 让用户挑。
/// 返回 `(会话名, 要在 PTY 通道里执行的命令)`。
///
/// 等用户挑选期间收到的 `Resize` 更新 `size`，键盘输入丢弃（见 [`drop_typeahead`]），其它指令
/// 留进 `prelude` 由主循环消化。
pub(super) async fn resolve(
    handle: &Handle<ClientHandler>,
    mode: &TmuxMode,
    sink: &UiSink,
    cmd_rx: &mut UnboundedReceiver<UiCommand>,
    prelude: &mut VecDeque<UiCommand>,
    size: &mut (u16, u16),
) -> Result<(String, String), Stop> {
    *prelude = drop_typeahead(std::mem::take(prelude));
    let zh = matches!(crate::i18n::current(), crate::i18n::Lang::Zh);

    sink.send(WorkerEvent::Status(
        crate::i18n::tr("正在检查远端 tmux …", "Checking remote tmux …").into(),
    ));
    let (code, out, err) = run(handle, VERSION_CMD).await?;
    if connection_lost(code, handle.is_closed()) {
        return Err(Stop::Transient(lost_text()));
    }
    if let Err(why) = probe_verdict(code, &String::from_utf8_lossy(&out), &err) {
        sink.send(WorkerEvent::TmuxUnavailable(why.clone()));
        return Err(Stop::Halt(why));
    }

    match mode {
        // 调用方只在 tmux 开着时调用；真走到这里是状态坏了，断开而不是 panic 掉整个 worker。
        TmuxMode::Off => Err(Stop::Transient("tmux mode is Off".into())),
        TmuxMode::New => {
            let name = generate_name();
            Ok((name.clone(), new_session_cmd(&name)))
        }
        TmuxMode::Attach(name) => {
            // 名字只来自本模块生成或选择框（都校验过）。不合法说明状态坏了：拒绝，不猜。
            if !is_ishell_name(name) {
                let why = if zh {
                    format!("要接回的 tmux 会话名不合法：{name}")
                } else {
                    format!("Invalid tmux session name to reattach: {name}")
                };
                sink.send(WorkerEvent::TmuxUnavailable(why.clone()));
                return Err(Stop::Halt(why));
            }
            let (code, err) = match tokio::time::timeout(
                EXEC_TIMEOUT,
                exec_status(handle, &has_session_cmd(name)),
            )
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return Err(Stop::Transient(e.to_string())),
                Err(_) => return Err(Stop::Transient(timeout_text())),
            };
            if connection_lost(code, handle.is_closed()) {
                return Err(Stop::Transient(lost_text()));
            }
            match reattach_decision(code, &err) {
                Reattach::Attach => Ok((name.clone(), attach_cmd(name))),
                Reattach::Gone => {
                    let detail = first_line(&err);
                    let why = if zh {
                        format!("tmux 会话 {name} 已不存在（服务器重启过，或会话被结束了）。tmux：{detail}")
                    } else {
                        format!("tmux session {name} no longer exists (server rebooted, or the session was ended). tmux: {detail}")
                    };
                    sink.send(WorkerEvent::TmuxGone(name.clone()));
                    Err(Stop::Halt(why))
                }
                Reattach::Failed(detail) => {
                    let why = if zh {
                        format!("检查 tmux 会话 {name} 失败（退出码 {code}）：{detail}")
                    } else {
                        format!("Checking tmux session {name} failed (exit {code}): {detail}")
                    };
                    sink.send(WorkerEvent::TmuxUnavailable(why.clone()));
                    Err(Stop::Halt(why))
                }
            }
        }
        TmuxMode::Choose => {
            let mut offered = list(handle, sink).await?;
            loop {
                if offered.is_empty() {
                    let name = generate_name();
                    return Ok((name.clone(), new_session_cmd(&name)));
                }
                sink.send(WorkerEvent::TmuxChoose(offered.clone()));
                let pick = loop {
                    // 边等用户挑选边盯着连接：选择框开着时断网，要马上报出来，而不是等用户点了
                    // 选项、开 PTY 失败才发现。
                    let msg = tokio::select! {
                        m = cmd_rx.recv() => m,
                        () = until_closed(handle) => return Err(Stop::Transient(lost_text())),
                    };
                    match msg {
                        Some(UiCommand::TmuxPick(p)) => break p,
                        Some(UiCommand::Disconnect) | None => return Err(Stop::Cancelled),
                        Some(UiCommand::Resize { cols, rows }) if cols > 0 && rows > 0 => {
                            *size = (cols, rows);
                        }
                        Some(UiCommand::Resize { .. }) | Some(UiCommand::TerminalInput(_)) => {}
                        Some(other) => prelude.push_back(other),
                    }
                };
                match pick {
                    TmuxPick::New => {
                        let name = generate_name();
                        return Ok((name.clone(), new_session_cmd(&name)));
                    }
                    TmuxPick::Attach(name) if pick_allowed(&name, &offered, false) => {
                        let cmd = attach_cmd(&name);
                        return Ok((name, cmd));
                    }
                    TmuxPick::ForceAttach(name) if pick_allowed(&name, &offered, true) => {
                        let cmd = force_attach_cmd(&name);
                        return Ok((name, cmd));
                    }
                    TmuxPick::Kill(name) if pick_allowed(&name, &offered, false) => {
                        if let Err(why) = kill(handle, &name).await {
                            sink.send(WorkerEvent::Status(if zh {
                                format!("⚠ 结束 tmux 会话 {name} 失败：{why}")
                            } else {
                                format!("⚠ Ending tmux session {name} failed: {why}")
                            }));
                        }
                        offered = list(handle, sink).await?;
                    }
                    TmuxPick::Attach(name) | TmuxPick::ForceAttach(name) | TmuxPick::Kill(name) => {
                        log::warn!("tmux 选择框发回了不在列表里（或分组不对）的会话名 {name:?}，已忽略");
                    }
                }
            }
        }
    }
}

/// 结束一个会话。结论见 [`kill_verdict`]：会话本来就不在了也算成功，其它失败原样报错。
pub(super) async fn kill(handle: &Handle<ClientHandler>, name: &str) -> Result<(), String> {
    match tokio::time::timeout(EXEC_TIMEOUT, exec_status(handle, &kill_cmd(name))).await {
        Ok(Ok((code, _))) if connection_lost(code, handle.is_closed()) => Err(lost_text()),
        Ok(Ok((code, err))) => kill_verdict(code, &err),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(timeout_text()),
    }
}

/// 列出可接回的会话（结论见 [`list_verdict`]）。列不出来就停下报错，不当成「没有」去新建。
async fn list(handle: &Handle<ClientHandler>, sink: &UiSink) -> Result<Vec<TmuxSessionInfo>, Stop> {
    let (code, out, err) = run(handle, LIST_CMD).await?;
    if connection_lost(code, handle.is_closed()) {
        return Err(Stop::Transient(lost_text()));
    }
    list_verdict(code, &String::from_utf8_lossy(&out), &err).map_err(|why| {
        sink.send(WorkerEvent::TmuxUnavailable(why.clone()));
        Stop::Halt(why)
    })
}

/// [`resolve`] 返回之后、在 PTY 里执行 tmux 命令之前，把这段时间 UI 发来的指令收一遍。返回 `true`：
/// 用户已经断开（关了标签 / 点了断开）或 UI 侧通道已关闭，调用方应直接断开、**不再**执行 tmux 命令。
///
/// 只有选择框那一段边等边读 `cmd_rx`；接回 / 新建（包括列表为空时的自动新建）期间没人读它。用户在
/// 「正在检查远端 tmux」时关掉标签，`Disconnect` 就排在队里，要等 `new-session` 在远端建好会话才被
/// 主循环处理——服务器上平白多出一个没人要的会话。期间敲的键照样丢掉（见 [`drop_typeahead`]），
/// 其它指令留进 `prelude`。此后到 exec 发出之间仍有极短的窗口，那里不再处理。
pub(super) fn ui_cancelled_before_shell(
    cmd_rx: &mut UnboundedReceiver<UiCommand>,
    prelude: &mut VecDeque<UiCommand>,
) -> bool {
    use tokio::sync::mpsc::error::TryRecvError;
    loop {
        match cmd_rx.try_recv() {
            Ok(UiCommand::Disconnect) | Err(TryRecvError::Disconnected) => return true,
            Ok(UiCommand::TerminalInput(_)) => {}
            Ok(other) => prelude.push_back(other),
            Err(TryRecvError::Empty) => return false,
        }
    }
}

/// 等到 SSH 连接断开。russh 的 `Handle` 没有可以 await 的关闭信号，只能轮询 `is_closed()`。
async fn until_closed(handle: &Handle<ClientHandler>) {
    while !handle.is_closed() {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn lost_text() -> String {
    crate::i18n::tr("SSH 连接已断开", "SSH connection lost").into()
}

async fn run(handle: &Handle<ClientHandler>, cmd: &str) -> Result<(i32, Vec<u8>, String), Stop> {
    match tokio::time::timeout(EXEC_TIMEOUT, exec_capture_bytes(handle, cmd)).await {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(e)) => Err(Stop::Transient(e.to_string())),
        Err(_) => Err(Stop::Transient(timeout_text())),
    }
}

fn timeout_text() -> String {
    crate::i18n::tr(
        "远端执行 tmux 命令超时（15 秒无响应）",
        "Remote tmux command timed out (no response in 15s)",
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str) -> TmuxSessionInfo {
        TmuxSessionInfo {
            name: name.into(),
            clients: 0,
            created: 0,
            command: String::new(),
            path: String::new(),
        }
    }

    #[test]
    fn generated_names_are_ishell_names() {
        for _ in 0..50 {
            let n = generate_name();
            assert!(is_ishell_name(&n), "{n}");
        }
        assert_ne!(generate_name(), generate_name());
    }

    #[test]
    fn ishell_name_shape_is_strict() {
        assert!(is_ishell_name("ishell-0123abcd"));
        for bad in [
            "ishell-0123abc",    // 短
            "ishell-0123abcde",  // 长
            "ishell-0123ABCD",   // 大写
            "ishell-0123abcg",   // 非十六进制
            "ishell-0123abc'",   // 引号
            "xshell-0123abcd",
            "0123abcd",
            "",
        ] {
            assert!(!is_ishell_name(bad), "{bad}");
        }
    }

    /// **门禁：每个 `-t` 都带 `=`。** 不带时 tmux 会退到前缀/glob 匹配，自己的会话不在时
    /// `kill-session` 可能结束掉另一个名字以它开头的会话。
    /// 反向对照：把 `target` 里的 `=` 去掉，这条当场挂。
    #[test]
    fn every_target_is_an_exact_match() {
        let n = "ishell-0123abcd";
        for cmd in [attach_cmd(n), force_attach_cmd(n), has_session_cmd(n), kill_cmd(n)] {
            assert!(cmd.contains("-t '=ishell-0123abcd'"), "{cmd}");
        }
        // new-session 用 -s 起名，不是目标查找，不带 `=`（带了会建出一个名叫「=…」的会话）
        assert_eq!(new_session_cmd(n), "tmux -u new-session -s 'ishell-0123abcd'");
    }

    /// **门禁：在 PTY 里跑 tmux 客户端的命令都带 `-u`，而且紧跟在 `tmux` 后面**（它是全局参数，
    /// 放到子命令后面就成了子命令的参数）。不带时，远端 exec 环境里没有 UTF-8 的 `LANG` 就会把中文
    /// 全画成 `_`（e5 上 tmux 3.2a 实测，带 `-u` 正常）。
    /// 反向对照：去掉 [`CLIENT`] 里的 `-u`，或把它挪到子命令后面，这条当场挂。
    #[test]
    fn every_client_command_forces_utf8() {
        let n = "ishell-0123abcd";
        for cmd in [new_session_cmd(n), attach_cmd(n), force_attach_cmd(n)] {
            assert!(cmd.starts_with("tmux -u "), "{cmd}");
        }
    }

    /// **门禁：接回用的命令里绝不能出现 `new-session`**——会话不在时它会悄悄建一个同名空会话，
    /// 用户以为任务还在。反向对照：把 `attach_cmd` 换成 `new-session -A -s`，这条当场挂。
    #[test]
    fn reattach_never_creates_a_session() {
        for cmd in [attach_cmd("ishell-0123abcd"), force_attach_cmd("ishell-0123abcd")] {
            assert!(cmd.starts_with("tmux -u attach-session "), "{cmd}");
            assert!(!cmd.contains("new-session"), "{cmd}");
            assert!(!cmd.contains(" -A"), "{cmd}");
        }
    }

    /// **门禁：断线重连接回时绝不踢人**——`-d` 只属于用户在选择框里明确点的「强制接入」。重连踢掉的
    /// 可能是用户在别的终端里正开着的同一个会话。反向对照：给 `attach_cmd` 加上 `-d`，这条当场挂。
    #[test]
    fn plain_reattach_never_detaches_other_clients() {
        let plain = attach_cmd("ishell-0123abcd");
        assert!(!plain.split_whitespace().any(|w| w == "-d"), "{plain}");
        let force = force_attach_cmd("ishell-0123abcd");
        assert!(force.split_whitespace().any(|w| w == "-d"), "{force}");
    }

    /// tmux 3.2a 在 e5 上的原话（2026-12-11 实测，只把 socket 路径换成了常见的默认值）。
    const GONE_3_2A: [&str; 4] = [
        // server 在、会话不在（kill-session 之后）
        "can't find session: ishell-0123abcd",
        // server 被 kill -9，socket 残留
        "no server running on /tmp/tmux-1000/default",
        // 从没起过 server / 服务器重启过
        "error connecting to /tmp/tmux-1000/default (No such file or directory)",
        // exit-empty off，server 在但一个会话都没有
        "no current target",
    ];
    /// 同上，会话**活着**时 tmux 照样退 1 的原话：socket 目录权限被改成 0777。
    const ALIVE_BUT_EXIT_1_3_2A: &str = "directory /tmp/tmux-1000 has unsafe permissions";

    /// **门禁：`has-session` 退 1 只有在 tmux 明说「不存在」时才判成不在了；绝不能变成新建或接回。**
    /// tmux 出任何错都退 1：会话活着、tmux 自己出错时说成「已不存在」，用户会以为任务丢了、点「新建」。
    /// 反向对照：把 `1 if says_no_such_session(..)` 改回 `1 =>`，ALIVE_BUT_EXIT_1 那条当场挂；
    /// 把 `Gone` 改成 `Attach`，前面几条当场挂。
    #[test]
    fn has_session_is_gone_only_when_tmux_says_so() {
        assert_eq!(reattach_decision(0, ""), Reattach::Attach);
        for err in GONE_3_2A {
            assert_eq!(reattach_decision(1, err), Reattach::Gone, "{err}");
        }
        // 只有源码依据、没有实测的旧写法（tmux 2.1）
        assert_eq!(reattach_decision(1, "can't find session ishell-0123abcd"), Reattach::Gone);
        assert_eq!(reattach_decision(1, "no current session"), Reattach::Gone);
        assert_eq!(
            reattach_decision(1, "failed to connect to server: No such file or directory"),
            Reattach::Gone
        );
        assert_eq!(
            reattach_decision(1, "failed to connect to server: Connection refused"),
            Reattach::Gone
        );
        assert!(matches!(
            reattach_decision(1, "failed to connect to server: Permission denied"),
            Reattach::Failed(_)
        ));
        // .bashrc 往 stderr 打了别的字也不影响
        assert_eq!(
            reattach_decision(1, "bashrc: warning\ncan't find session: ishell-0123abcd\n"),
            Reattach::Gone
        );
        assert_eq!(
            reattach_decision(1, ALIVE_BUT_EXIT_1_3_2A),
            Reattach::Failed(ALIVE_BUT_EXIT_1_3_2A.into())
        );
        // 连得上 socket 却被拒（权限）不是「不在」
        assert!(matches!(
            reattach_decision(1, "error connecting to /tmp/tmux-1000/default (Permission denied)"),
            Reattach::Failed(_)
        ));
        assert!(matches!(reattach_decision(1, ""), Reattach::Failed(_)));
        assert_eq!(
            reattach_decision(127, "sh: tmux: not found\n"),
            Reattach::Failed("sh: tmux: not found".into())
        );
        // 没收到退出码（-1）不是「不在了」。连接断了的情形由调用方先用 `connection_lost` 截走。
        assert!(matches!(reattach_decision(-1, ""), Reattach::Failed(_)));
    }

    /// **门禁：没有退出码、且 SSH 连接已断，才算「连接断了」**（按一次性失败处理，自动重连照常）。
    /// 断网发生在版本探测或 `has-session` 执行中途时，修复前会被判成「远端无法运行 tmux（退出码 -1）」
    /// 并停掉自动重连。连接还在却没有退出码（命令被信号杀掉）不算；有退出码就以退出码为准。
    /// 反向对照：只看 `code == -1`（不看连接），或只看 `closed`，这条当场挂。
    #[test]
    fn connection_lost_needs_both_no_exit_status_and_a_closed_link() {
        assert!(connection_lost(-1, true));
        assert!(!connection_lost(-1, false), "连接还在：命令被信号杀掉，是远端的问题");
        assert!(!connection_lost(1, true), "已经拿到退出码，以它为准");
        assert!(!connection_lost(0, true));
    }

    /// **门禁：「关闭并结束」只在 tmux 确实结束了会话、或明说会话不存在时才算成功**——成功之后
    /// 标签会被关掉。修复前 `kill-session` 失败后用 `has-session` 兜底、还不看原话：会话活着、tmux
    /// 自己出错（实测：socket 目录权限不安全）时两条都退 1，标签被关掉，里面的程序照旧在跑。
    /// 反向对照：把 `kill_verdict` 的 `1 if says_no_such_session(..)` 改成 `1 =>`，这条当场挂。
    #[test]
    fn kill_succeeds_only_when_the_session_is_really_gone() {
        assert_eq!(kill_verdict(0, ""), Ok(()));
        for err in GONE_3_2A {
            assert_eq!(kill_verdict(1, err), Ok(()), "{err}");
        }
        let e = kill_verdict(1, ALIVE_BUT_EXIT_1_3_2A).unwrap_err();
        assert!(e.contains("unsafe permissions"), "{e}");
        assert_eq!(kill_verdict(1, "").unwrap_err(), "exit 1");
        assert!(kill_verdict(-1, "").is_err());
    }

    /// **门禁：列不出会话时，只有 tmux 明说没有 server 才当成「没有可接回的会话」（随后直接新建）；**
    /// 其它失败报错停下。当成空列表的话，用户以为旧会话都没了，其实只是这次没列出来。
    /// 反向对照：把 `list_verdict` 的 `1 if says_no_such_session(..)` 改成 `_ =>` 返回空列表，这条当场挂。
    #[test]
    fn listing_failure_is_empty_only_without_a_server() {
        let ok = list_verdict(0, "ishell-0123abcd|0|1796970063|bash|/home/u\n", "").unwrap();
        assert_eq!(ok.len(), 1);
        for err in GONE_3_2A {
            assert_eq!(list_verdict(1, "", err).unwrap(), Vec::new(), "{err}");
        }
        assert_eq!(
            list_verdict(1, "", "failed to connect to server: No such file or directory").unwrap(),
            Vec::new(),
            "tmux 2.1 没起 server 时应视为没有可接回会话（随后新建），不能报错停住"
        );
        assert!(
            list_verdict(1, "", "failed to connect to server: Permission denied").is_err(),
            "权限被拒不是没有 server"
        );
        let e = list_verdict(1, "", ALIVE_BUT_EXIT_1_3_2A).unwrap_err();
        assert!(e.contains("unsafe permissions"), "{e}");
        assert!(list_verdict(127, "", "sh: tmux: not found").is_err());
    }

    /// **门禁：resolve 之后、执行 tmux 命令之前，UI 已断开就不再执行**——否则 `new-session` 照样在
    /// 远端建出会话，随即被丢下，服务器上多出一个没人要的会话。期间敲的键丢掉，其它指令留给主循环。
    /// 反向对照：让 `ui_cancelled_before_shell` 恒返回 `false`，这条当场挂。
    #[test]
    fn a_tab_closed_during_the_tmux_check_never_reaches_the_shell() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut prelude = VecDeque::new();
        tx.send(UiCommand::TerminalInput(b"ls\r".to_vec())).unwrap();
        tx.send(UiCommand::Resize { cols: 100, rows: 30 }).unwrap();
        assert!(!ui_cancelled_before_shell(&mut rx, &mut prelude), "没断开就照常继续");
        assert_eq!(prelude.len(), 1, "键盘输入丢掉，尺寸留给主循环");
        assert!(matches!(prelude[0], UiCommand::Resize { cols: 100, rows: 30 }));

        tx.send(UiCommand::Disconnect).unwrap();
        assert!(ui_cancelled_before_shell(&mut rx, &mut prelude), "点了断开 / 关了标签");

        drop(tx);
        assert!(ui_cancelled_before_shell(&mut rx, &mut VecDeque::new()), "UI 侧通道已关闭");
    }

    /// **门禁：版本门槛。** 低于 2.1 或认不出的都拒绝——放行一个其实低于 2.1 的 tmux，
    /// `=名字` 会被当成字面名字，活着的会话被误报成已不存在。
    /// 反向对照：把 `Unrecognized` 分支改成 `Ok`（「认不出就放行」），这条当场挂。
    #[test]
    fn version_gate_table() {
        use VersionCheck::*;
        let cases: &[(&str, VersionCheck)] = &[
            ("tmux 3.3a\n", Ok),
            ("tmux 2.1\n", Ok),
            ("tmux 2.10\n", Ok),
            ("tmux 3.0-rc5\n", Ok),
            ("tmux next-3.4\n", Ok),
            ("tmux master\n", Ok),
            ("tmux openbsd-7.5\n", Ok),
            ("welcome from .bashrc\ntmux 3.2\n", Ok),
            ("tmux 2.0\n", TooOld("2.0".into())),
            ("tmux 1.8\n", TooOld("1.8".into())),
            ("tmux 3\n", Unrecognized("3".into())),
            ("tmux weird-build\n", Unrecognized("weird-build".into())),
            ("tmux next\n", Unrecognized("next".into())),
            ("", Missing),
            ("bash: tmux: command not found\n", Missing),
        ];
        for (input, want) in cases {
            assert_eq!(&check_version(input), want, "{input:?}");
        }
    }

    #[test]
    fn probe_verdict_refuses_everything_but_a_good_version() {
        assert!(probe_verdict(0, "tmux 3.4\n", "").is_ok());
        let missing = probe_verdict(127, "", "bash: tmux: command not found").unwrap_err();
        assert!(missing.contains("tmux"), "{missing}");
        let old = probe_verdict(0, "tmux 1.8\n", "").unwrap_err();
        assert!(old.contains("1.8"), "{old}");
        let odd = probe_verdict(0, "tmux weird\n", "").unwrap_err();
        assert!(odd.contains("weird"), "原始版本串要原样给用户看：{odd}");
        let broken = probe_verdict(1, "", "error while loading shared libraries\n").unwrap_err();
        assert!(broken.contains("shared libraries"), "{broken}");
        // 退出码非 0 时，.bashrc 往 stdout 打出的「tmux …」绝不能盖过未安装/运行失败
        let missing_noisy = probe_verdict(127, "tmux 3.4\n", "bash: tmux: command not found").unwrap_err();
        assert!(
            missing_noisy.contains("找不到") || missing_noisy.contains("not found"),
            "127 即使 stdout 有 tmux 字样也必须是找不到：{missing_noisy}"
        );
        let broken_noisy = probe_verdict(1, "tmux 3.4\n", "libevent missing\n").unwrap_err();
        assert!(broken_noisy.contains("libevent"), "非 0 退出不能放行：{broken_noisy}");
    }

    #[test]
    fn list_keeps_ishell_sessions_with_client_counts_newest_first() {
        let out = "\
banner from bashrc
ishell-00000001|0|100|bash|/home/u
ishell-00000002|1|200|vim|/srv
work|0|300|bash|/home/u
ishell-00000003|0|300|python3|/tmp/a|b
ishell-00000004|x|400|bash|/
ishell-00000005|0|not-a-time|top|/var
";
        let got = parse_list(out);
        let names: Vec<&str> = got.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["ishell-00000003", "ishell-00000002", "ishell-00000001", "ishell-00000005"],
            "别人的（work）、attached 不是数字的（00000004）都不列"
        );
        assert_eq!(got[1].clients, 1, "有客户端接着的也列，记下客户端数");
        assert_eq!(got[0].clients, 0);
        assert_eq!(got[0].path, "/tmp/a|b", "路径在最后一段，自带分隔符也完整保留");
        assert_eq!(got[0].command, "python3");
        assert_eq!(got[3].created, 0, "创建时间认不出就记 0，不丢这一行");
    }

    /// **门禁：列表命令的分隔符经得起 tmux 的输出清洗。** tmux 3.2a 把 `-F` 输出里的控制字符
    /// 换成 `_`，所以格式串里只许有可打印字符，且恰好用 [`LIST_SEP`] 分出 [`parse_list`] 要的五段。
    /// 反向对照：把分隔符改回制表符，这条当场挂。
    #[test]
    fn list_format_survives_tmux_output_sanitizing() {
        let fmt = LIST_CMD.split('\'').nth(1).expect("格式串在单引号里");
        assert!(fmt.chars().all(|c| !c.is_control()), "格式串里不许有控制字符：{fmt:?}");
        assert_eq!(fmt.matches(LIST_SEP).count(), 4, "五个字段、四个分隔符：{fmt:?}");
        assert!(fmt.starts_with("#{session_name}") && fmt.ends_with("#{pane_current_path}"));
    }

    /// **钉子（真实输出）**：e5 上 tmux 3.2a 对 [`LIST_CMD`] 的原样输出（2026-12-11 端到端实测抓取）。
    /// 别人的 `foo` 不列；已接入的 `ishell-402e9bfc` 列出并记下 1 个客户端；新的在前（同一秒的保持原序）。
    #[test]
    fn real_tmux_3_2a_list_output_parses() {
        let out = "\
foo|0|1796970063|bash|/home/e5-1
ishell-402e9bfc|1|1796970063|bash|/home/e5-1
ishell-aaaaaaaa|0|1796970061|sleep|/tmp
ishell-bbbbbbbb|0|1796970063|bash|/home/e5-1
";
        let got = parse_list(out);
        let names: Vec<&str> = got.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["ishell-402e9bfc", "ishell-bbbbbbbb", "ishell-aaaaaaaa"]);
        let clients: Vec<u32> = got.iter().map(|s| s.clients).collect();
        assert_eq!(clients, [1, 0, 0]);
        assert_eq!((got[2].command.as_str(), got[2].path.as_str()), ("sleep", "/tmp"));
    }

    /// **门禁：选择框的「结束」「接入」「强制接入」只认刚列出来的 iShell 会话名，而且分组要对。**
    /// 反向对照：把 `pick_allowed` 改成只看 `is_ishell_name`，或去掉分组比较，这条当场挂。
    #[test]
    fn picks_outside_the_offered_list_are_refused() {
        let busy = TmuxSessionInfo { clients: 2, ..info("ishell-00000002") };
        let offered = [info("ishell-00000001"), busy];
        assert!(pick_allowed("ishell-00000001", &offered, false), "空闲的可以接入/结束");
        assert!(pick_allowed("ishell-00000002", &offered, true), "有人接着的可以强制接入");
        assert!(
            !pick_allowed("ishell-00000002", &offered, false),
            "有人接着的不能普通接入（两边互为镜像），也不能直接结束"
        );
        assert!(
            !pick_allowed("ishell-00000001", &offered, true),
            "空闲的用不着踢人，强制接入不照办"
        );
        assert!(
            !pick_allowed("ishell-00000003", &offered, false),
            "名字形状合法但不在列表里"
        );
        assert!(!pick_allowed("work", &offered, false));
        let odd = [info("work")];
        assert!(
            !pick_allowed("work", &odd, false),
            "列表里混进了非 iShell 名字也不照办"
        );
    }

    /// **门禁：进 tmux 前，排队的键盘输入一个字节都不能留。**
    /// 反向对照：把过滤条件改成只丢第一条输入，这条当场挂。
    #[test]
    fn typeahead_is_dropped_but_other_commands_survive() {
        let mut q = VecDeque::new();
        q.push_back(UiCommand::TerminalInput(b"rm -rf build\r".to_vec()));
        q.push_back(UiCommand::Resize { cols: 100, rows: 30 });
        q.push_back(UiCommand::TerminalInput(b":wq\r".to_vec()));
        q.push_back(UiCommand::RemoveForward(7));
        let out = drop_typeahead(q);
        assert_eq!(out.len(), 2);
        assert!(out
            .iter()
            .all(|c| !matches!(c, UiCommand::TerminalInput(_))));
        assert!(matches!(out[0], UiCommand::Resize { cols: 100, rows: 30 }));
        assert!(matches!(out[1], UiCommand::RemoveForward(7)));
    }
}
