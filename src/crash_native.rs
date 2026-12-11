//! 原生崩溃（访问违例这类硬件异常）记录：目前只做 Windows x86_64。
//!
//! # 为什么要有它
//!
//! [`crate::crash`] 的 panic 钩子只管 Rust panic。访问违例、非法指令这类异常根本不是 panic：
//! 进程直接被系统结束，crash.log 里一个字都没有，用户手里只剩一份 WER 转储——而我们发布的 exe
//! 不带 PDB，转储也解析不了。这里在异常发生的那一刻把异常码、出错位置（模块+偏移）、寄存器和
//! 调用栈写进 crash.log，下次启动时恢复弹框会显示它（见 `app::restore`）。
//!
//! # 原则：只记录，绝不「接住」
//!
//! 两个入口都返回 `EXCEPTION_CONTINUE_SEARCH`：异常照常往下走，WER 照常出转储，进程照常结束。
//! 出了访问违例的进程状态已经不可信（2026-12 那批崩溃就是 CPU 把寄存器算错了），继续跑可能把
//! 错的数据写进远端文件或配置，比闪退更糟。
//!
//! # 处理函数里的约束
//!
//! 崩溃现场的堆可能已经坏了，所以处理函数**不分配内存**：输出写进静态缓冲区，日志路径与 exe 的
//! 地址范围在安装时就算好，文件用 Win32 API 直接追加。只记录第一次（之后的异常多半是第一次的
//! 后果，例如窗口回调里的访问违例 4 秒后会再报一次 0xc000041d）。
//!
//! 本文件其余部分（格式化、判定）与平台无关，在 Linux 上也编译、也测。

// 格式化与判定只有 Windows x86_64 的处理函数在用；其它平台上只有测试用到它们。
#![cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]

use core::fmt;

/// 定长输出缓冲：满了就截断（不切开 UTF-8 字符），绝不分配。
pub(crate) struct FixedBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> FixedBuf<N> {
    pub(crate) const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl<const N: usize> fmt::Write for FixedBuf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = N - self.len;
        let mut take = s.len().min(room);
        while take > 0 && !s.is_char_boundary(take) {
            take -= 1;
        }
        self.buf[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
        self.len += take;
        if take < s.len() {
            Err(fmt::Error)
        } else {
            Ok(())
        }
    }
}

/// 异常码的名字（winnt.h / ntstatus.h 里的名字，方便检索）。
pub(crate) fn exception_name(code: u32) -> &'static str {
    match code {
        0xC000_0005 => "EXCEPTION_ACCESS_VIOLATION",
        0xC000_0006 => "EXCEPTION_IN_PAGE_ERROR",
        0xC000_001D => "EXCEPTION_ILLEGAL_INSTRUCTION",
        0xC000_0096 => "EXCEPTION_PRIV_INSTRUCTION",
        0xC000_0094 => "EXCEPTION_INT_DIVIDE_BY_ZERO",
        0xC000_0095 => "EXCEPTION_INT_OVERFLOW",
        0xC000_00FD => "EXCEPTION_STACK_OVERFLOW",
        0x8000_0002 => "EXCEPTION_DATATYPE_MISALIGNMENT",
        0xC000_008C => "EXCEPTION_ARRAY_BOUNDS_EXCEEDED",
        0xC000_041D => "STATUS_FATAL_USER_CALLBACK_EXCEPTION",
        0xC000_0374 => "STATUS_HEAP_CORRUPTION",
        0xC000_0409 => "STATUS_STACK_BUFFER_OVERRUN",
        0xE06D_7363 => "MSVC C++ exception",
        _ => "unknown exception",
    }
}

/// 硬件类致命异常：一旦出现在**我们自己的代码**里，就没有任何处理者会接住它。
///
/// Rust 不用 SEH 的 `__try`，所以 ishell.exe 里的首次访问违例必然是致命的；但别的模块（显卡驱动
/// 之类）可能自己用 `__try` 试探内存、接住后照常运行，所以首次异常只认 exe 自己的地址范围，
/// 见 [`first_chance_is_fatal`]。断点、单步、C++ 异常（Rust panic 的展开就是用它实现的）不在此列。
pub(crate) fn is_fatal_hardware_exception(code: u32) -> bool {
    matches!(
        code,
        0xC000_0005
            | 0xC000_0006
            | 0xC000_001D
            | 0xC000_0096
            | 0xC000_0094
            | 0xC000_0095
            | 0xC000_00FD
            | 0x8000_0002
            | 0xC000_008C
    )
}

/// 向量化异常处理函数（首次异常、先于任何 SEH 处理者）该不该记录这一条。
///
/// 为什么不只靠「未处理异常过滤器」：异常发生在窗口回调里（iShell 在 Windows 上每一帧都跑在
/// WM_PAINT 回调里）时，系统在回调边界把它变成 0xc000041d 直接结束进程，顶层过滤器能不能先
/// 拿到原始的那一次，没有文档保证。首次异常处理函数一定先看到原始异常。
pub(crate) fn first_chance_is_fatal(code: u32, addr: usize, image: (usize, usize)) -> bool {
    let (base, size) = image;
    is_fatal_hardware_exception(code) && addr >= base && addr - base < size
}

/// 一个代码地址落在哪里。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Loc<'a> {
    /// 已知名字的模块 + 偏移（目前只有 exe 自己）。
    Module(&'a str, u64),
    /// 别的已加载模块：只有基址（崩溃现场不去拿加载器锁查名字，见 `win::locate`）。
    Base(u64, u64),
    /// 不属于任何已加载模块。
    Raw(u64),
}

impl fmt::Display for Loc<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Loc::Module(name, off) => write!(f, "{name}+{off:#x}"),
            Loc::Base(base, off) => write!(f, "{base:#x}+{off:#x}"),
            Loc::Raw(pc) => write!(f, "{pc:#x}"),
        }
    }
}

/// 一条原生崩溃记录的头部。
pub(crate) struct NativeHeader<'a> {
    pub version: &'a str,
    pub pid: u32,
    /// UTC：年、月、日、时、分、秒。
    pub time: (u16, u16, u16, u16, u16, u16),
    pub tid: u32,
    pub code: u32,
    /// 访问违例 / 页错误的附加信息：(0 读 / 1 写 / 8 执行, 目标地址)。
    pub fault: Option<(usize, u64)>,
    pub at: Loc<'a>,
    pub via: &'a str,
}

/// 写记录头。格式与 panic 记录对齐（`=== ishell <版本> … ===`、`pid:`、`time:`），
/// 启动时的摘要按同一套字段解析（`crash::summary_in`）。
pub(crate) fn write_native_header(w: &mut impl fmt::Write, h: &NativeHeader<'_>) -> fmt::Result {
    let (y, mo, d, hh, mi, ss) = h.time;
    write!(
        w,
        "\n=== ishell {} native crash ===\npid:      {}\ntime:     {y:04}-{mo:02}-{d:02} {hh:02}:{mi:02}:{ss:02} UTC\nthread:   {}\ncode:     {:#010x} {}",
        h.version,
        h.pid,
        h.tid,
        h.code,
        exception_name(h.code)
    )?;
    if let Some((kind, addr)) = h.fault {
        let what = match kind {
            0 => "read",
            1 => "write",
            8 => "execute",
            _ => "access",
        };
        write!(w, " ({what} {addr:#x})")?;
    }
    write!(w, "\nat:       {}\ncaught:   {}\n", h.at, h.via)
}

/// 写寄存器，每行四个。
pub(crate) fn write_registers(w: &mut impl fmt::Write, regs: &[(&str, u64)]) -> fmt::Result {
    w.write_str("registers:\n")?;
    for row in regs.chunks(4) {
        w.write_str(" ")?;
        for (name, v) in row {
            write!(w, " {name:>3}={v:016x}")?;
        }
        w.write_str("\n")?;
    }
    Ok(())
}

/// 写一帧调用栈。
pub(crate) fn write_frame(w: &mut impl fmt::Write, i: usize, at: Loc<'_>) -> fmt::Result {
    writeln!(w, "  #{i:02} {at}")
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod win;

/// 安装原生崩溃记录。只在 Windows x86_64 上有实际动作；其它平台是空操作。
pub fn install() {
    #[cfg(all(windows, target_arch = "x86_64"))]
    win::install();
}

/// 自检开关：环境变量 `ISHELL_CRASH_TEST=1` 时，在第一帧绘制里故意制造一次访问违例，
/// 用来在真实 Windows 上验证这条记录路径（与 2026-12 那批崩溃一样发生在 WM_PAINT 回调里）。
/// 不设这个变量就什么都不做。
pub fn crash_test_hook() {
    #[cfg(all(windows, target_arch = "x86_64"))]
    win::crash_test_hook();
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::fmt::Write as _;

    #[test]
    fn fixed_buf_truncates_without_splitting_a_character() {
        let mut b = FixedBuf::<5>::new();
        assert!(b.write_str("ab").is_ok());
        // 「中」占 3 字节：剩 3 字节刚好放下
        assert!(b.write_str("中").is_ok());
        assert_eq!(b.as_bytes(), "ab中".as_bytes());
        b.clear();
        // 剩 5 字节：「中文」要 6 字节，只能放下第一个字，不能留半个
        assert!(b.write_str("中文").is_err());
        assert_eq!(std::str::from_utf8(b.as_bytes()).unwrap(), "中");
    }

    /// 门禁：首次异常只在「致命的硬件异常 + 发生在 exe 自己的代码里」时记录。
    /// 别的模块里的首次访问违例可能被它自己的 `__try` 接住、进程照常运行——那时记一条「崩溃」就是误报，
    /// 而且下次启动还会拿它去吓用户。
    #[test]
    fn first_chance_records_only_fatal_faults_in_our_own_code() {
        let image = (0x1_4000_0000usize, 0x00f6_1000usize);
        assert!(first_chance_is_fatal(0xC000_0005, 0x1_4055_7926, image));
        assert!(first_chance_is_fatal(0xC000_001D, 0x1_4000_0000, image), "首字节也算");
        assert!(
            !first_chance_is_fatal(0xC000_0005, 0x1_4000_0000 + 0x00f6_1000, image),
            "映像末尾之后不算"
        );
        assert!(
            !first_chance_is_fatal(0xC000_0005, 0x7fff_6dc8_0000, image),
            "别的模块里的首次访问违例可能会被接住"
        );
        assert!(
            !first_chance_is_fatal(0xE06D_7363, 0x1_4055_7926, image),
            "C++ 异常是 Rust panic 的展开机制，不是崩溃"
        );
        assert!(!first_chance_is_fatal(0x8000_0003, 0x1_4055_7926, image), "断点");
        assert!(!first_chance_is_fatal(0x4001_0006, 0x1_4055_7926, image), "调试输出");
    }

    /// 门禁：处理函数真正写出的那段文字，启动时的摘要读得出来（写、读两头的字段名不能各改各的；
    /// 原生这一路在 Linux 上跑不到，只有这条测试兜着）。
    #[test]
    fn a_written_native_record_is_found_by_the_startup_summary() {
        let mut b = FixedBuf::<4096>::new();
        write_native_header(
            &mut b,
            &NativeHeader {
                version: "0.30.5",
                pid: 4242,
                time: (2026, 12, 11, 8, 1, 24),
                tid: 7,
                code: 0xC000_001D,
                fault: None,
                at: Loc::Module("ishell.exe", 0x1234),
                via: "unhandled-exception filter",
            },
        )
        .unwrap();
        write_registers(&mut b, &[("rax", 1), ("rip", 0x1_4000_1234)]).unwrap();
        b.write_str("stack:\n").unwrap();
        write_frame(&mut b, 0, Loc::Module("ishell.exe", 0x1234)).unwrap();
        let text = std::str::from_utf8(b.as_bytes()).unwrap();
        let started = crate::crash::parse_utc("2026-12-11 08:00:00 UTC").unwrap();
        assert_eq!(
            crate::crash::summary_in(text, 4242, started),
            Some(crate::crash::CrashSummary::Native {
                code: "0xc000001d EXCEPTION_ILLEGAL_INSTRUCTION".into(),
                at: "ishell.exe+0x1234".into(),
            })
        );
        assert_eq!(crate::crash::summary_in(text, 4243, started), None);
    }

    #[test]
    fn a_native_record_reads_like_the_dump_analysis() {
        let mut b = FixedBuf::<4096>::new();
        write_native_header(
            &mut b,
            &NativeHeader {
                version: "0.30.5",
                pid: 36372,
                time: (2026, 12, 11, 8, 1, 24),
                tid: 4242,
                code: 0xC000_0005,
                fault: Some((0, 0xffff_ffff_ffff_ffff)),
                at: Loc::Module("ishell.exe", 0x557926),
                via: "vectored handler",
            },
        )
        .unwrap();
        write_registers(&mut b, &[("rax", 1), ("rcx", 0xae4d_4d9a_2b8c_958d), ("rip", 0x1_4055_7926)])
            .unwrap();
        b.write_str("stack:\n").unwrap();
        write_frame(&mut b, 0, Loc::Module("ishell.exe", 0x557926)).unwrap();
        write_frame(&mut b, 1, Loc::Base(0x7fff_f21d_0000, 0x1234)).unwrap();
        write_frame(&mut b, 2, Loc::Raw(0x10)).unwrap();
        let text = std::str::from_utf8(b.as_bytes()).unwrap();
        assert_eq!(
            text,
            "\n=== ishell 0.30.5 native crash ===\n\
             pid:      36372\n\
             time:     2026-12-11 08:01:24 UTC\n\
             thread:   4242\n\
             code:     0xc0000005 EXCEPTION_ACCESS_VIOLATION (read 0xffffffffffffffff)\n\
             at:       ishell.exe+0x557926\n\
             caught:   vectored handler\n\
             registers:\n\
             \x20 rax=0000000000000001 rcx=ae4d4d9a2b8c958d rip=0000000140557926\n\
             stack:\n\
             \x20 #00 ishell.exe+0x557926\n\
             \x20 #01 0x7ffff21d0000+0x1234\n\
             \x20 #02 0x10\n"
        );
    }
}
