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
//! - `has-session`：会话不存在退出 1、存在退出 0（man page 写明）。
//! - 客户端脱离 / 会话结束时客户端的退出码、没有 server 时 `list-sessions` 的输出：**文档没写**。
//!   本模块不依赖它们：前者只当「tmux 客户端带退出码结束了」（`ShellExited`，不自动重连），后者
//!   一律当「没有可接回的会话」——真有问题，`new-session` 会在终端里把 tmux 的报错原样显示出来。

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

pub fn new_session_cmd(name: &str) -> String {
    format!("tmux new-session -s {}", sh_quote(name))
}

pub fn attach_cmd(name: &str) -> String {
    format!("tmux attach-session -t {}", target(name))
}

/// 强制接入：`-d` 把此刻接着这个会话的其它客户端踢下线。只给用户在选择框里明确点的
/// 「强制接入」用；断线重连走 [`attach_cmd`]。
pub fn force_attach_cmd(name: &str) -> String {
    format!("tmux attach-session -d -t {}", target(name))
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
pub fn probe_verdict(code: i32, stdout: &str, stderr: &str) -> Result<(), String> {
    let zh = matches!(crate::i18n::current(), crate::i18n::Lang::Zh);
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
        VersionCheck::Missing if code == 127 => Err(if zh {
            "远端找不到 tmux。请先在服务器上安装 tmux，或在连接设置里取消「tmux 会话保持」。\
             如果 tmux 装在家目录（如 ~/.local/bin），注意：SSH 执行命令时用的是非登录 shell 的 PATH"
                .to_string()
        } else {
            "tmux was not found on the remote. Install it, or turn off \"tmux session keep-alive\" \
             for this connection. If tmux lives in your home directory (e.g. ~/.local/bin), note that \
             SSH runs commands with a non-login shell's PATH"
                .to_string()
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
    /// 别的失败（tmux 执行出错、退出码不是 0/1）：原样报给用户。
    Failed(String),
}

pub fn reattach_decision(code: i32, stderr: &str) -> Reattach {
    match code {
        0 => Reattach::Attach,
        // man page：「Report an error and exit with 1 if the specified session does not exist」。
        // 没有 server 时同样是 1——server 都不在了，会话自然也不在。
        1 => Reattach::Gone,
        _ => Reattach::Failed(first_line(stderr).to_string()),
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
    /// 一次性的失败（开不了探测通道、超时）：只发 `Disconnected`，自动重连照常。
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
            let mut offered = list(handle).await?;
            loop {
                if offered.is_empty() {
                    let name = generate_name();
                    return Ok((name.clone(), new_session_cmd(&name)));
                }
                sink.send(WorkerEvent::TmuxChoose(offered.clone()));
                let pick = loop {
                    match cmd_rx.recv().await {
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
                        offered = list(handle).await?;
                    }
                    TmuxPick::Attach(name) | TmuxPick::ForceAttach(name) | TmuxPick::Kill(name) => {
                        log::warn!("tmux 选择框发回了不在列表里（或分组不对）的会话名 {name:?}，已忽略");
                    }
                }
            }
        }
    }
}

/// 结束一个会话。`kill-session` 失败但会话本来就不在了，也算成功（目的已经达到）。
pub(super) async fn kill(handle: &Handle<ClientHandler>, name: &str) -> Result<(), String> {
    match tokio::time::timeout(EXEC_TIMEOUT, exec_status(handle, &kill_cmd(name))).await {
        Ok(Ok((0, _))) => Ok(()),
        Ok(Ok((code, err))) => {
            match tokio::time::timeout(EXEC_TIMEOUT, exec_status(handle, &has_session_cmd(name)))
                .await
            {
                Ok(Ok((c, _))) if reattach_decision(c, "") == Reattach::Gone => Ok(()),
                _ => Err(format!("{} ({code})", first_line(&err))),
            }
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(timeout_text()),
    }
}

/// 列出可接回的会话。`list-sessions` 失败（最常见的是根本没有 server——那时的输出与退出码
/// 文档没写）一律当「没有」：接下来走新建，真有问题 `new-session` 会在终端里报出来。
async fn list(handle: &Handle<ClientHandler>) -> Result<Vec<TmuxSessionInfo>, Stop> {
    let (code, out, err) = run(handle, LIST_CMD).await?;
    if code != 0 {
        log::debug!("tmux list-sessions 退出码 {code}：{}", first_line(&err));
        return Ok(Vec::new());
    }
    Ok(parse_list(&String::from_utf8_lossy(&out)))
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
        assert_eq!(new_session_cmd(n), "tmux new-session -s 'ishell-0123abcd'");
    }

    /// **门禁：接回用的命令里绝不能出现 `new-session`**——会话不在时它会悄悄建一个同名空会话，
    /// 用户以为任务还在。反向对照：把 `attach_cmd` 换成 `new-session -A -s`，这条当场挂。
    #[test]
    fn reattach_never_creates_a_session() {
        for cmd in [attach_cmd("ishell-0123abcd"), force_attach_cmd("ishell-0123abcd")] {
            assert!(cmd.starts_with("tmux attach-session "), "{cmd}");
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

    /// **门禁：`has-session` 退出 1 必须判成「不在了」，绝不能变成新建或接回。**
    /// 反向对照：把 `1 => Reattach::Gone` 改成 `Attach`，这条当场挂。
    #[test]
    fn has_session_exit_one_means_gone() {
        assert_eq!(reattach_decision(0, ""), Reattach::Attach);
        assert_eq!(
            reattach_decision(1, "can't find session: =ishell-0123abcd"),
            Reattach::Gone
        );
        assert_eq!(
            reattach_decision(1, "no server running on /tmp/tmux-1000/default"),
            Reattach::Gone
        );
        assert_eq!(
            reattach_decision(127, "sh: tmux: not found\n"),
            Reattach::Failed("sh: tmux: not found".into())
        );
        // 没收到退出码（-1）不是「不在了」
        assert!(matches!(reattach_decision(-1, ""), Reattach::Failed(_)));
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
