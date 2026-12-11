//! Windows x86_64：向量化异常处理函数 + 未处理异常过滤器，把原生崩溃写进 crash.log。
//!
//! 约束见上级模块文档：处理函数里不分配内存、只记录第一次、永远返回 `EXCEPTION_CONTINUE_SEARCH`。

use core::cell::UnsafeCell;
use core::fmt::Write as _;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, SYSTEMTIME};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DeleteFileW, GetFileSizeEx, WriteFile, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_ALWAYS,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, RtlLookupFunctionEntry, RtlVirtualUnwind,
    SetUnhandledExceptionFilter, CONTEXT, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
    LPTOP_LEVEL_EXCEPTION_FILTER, UNW_FLAG_NHANDLER,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows_sys::Win32::System::SystemInformation::GetSystemTime;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, GetCurrentThreadStackLimits,
};

use super::{write_frame, write_native_header, write_registers, FixedBuf, Loc, NativeHeader};

/// 调用栈最多记多少帧。
const MAX_FRAMES: usize = 64;

/// exe 自己的映像范围与文件名（安装时算好，处理函数里只读）。
struct Exe {
    base: usize,
    size: usize,
    name: String,
}

static EXE: OnceLock<Exe> = OnceLock::new();
/// crash.log 的宽字符路径（NUL 结尾）。
static LOG_PATH: OnceLock<Vec<u16>> = OnceLock::new();
/// 安装前已有的顶层过滤器：记录完照常交给它。
static PREV_FILTER: OnceLock<LPTOP_LEVEL_EXCEPTION_FILTER> = OnceLock::new();
/// 已经记录过一次。
static FIRED: AtomicBool = AtomicBool::new(false);

/// 输出缓冲。只有把 [`FIRED`] 从 false 换成 true 的那一个线程会碰它，所以不会有并发访问。
struct Scratch(UnsafeCell<FixedBuf<16384>>);
// SAFETY: 访问由 FIRED 的原子交换串行化，见上。
unsafe impl Sync for Scratch {}
static SCRATCH: Scratch = Scratch(UnsafeCell::new(FixedBuf::new()));

pub(super) fn install() {
    if let Some(path) = crate::store::crash_log_path() {
        if let Some(dir) = path.parent() {
            crate::crash::create_private_dir(dir);
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let _ = LOG_PATH.set(wide);
    }
    // SAFETY: 传 NULL 取的是本进程 exe 的模块句柄（即映像基址），一直有效、无需释放。
    let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    if base != 0 {
        // SAFETY: base 是已加载的 PE 映像，头部可读。
        let size = unsafe { image_size(base) };
        let _ = EXE.set(Exe {
            base,
            size,
            name: exe_file_name(base).unwrap_or_else(|| "ishell.exe".into()),
        });
    }
    // SAFETY: 两个回调都是 'static 的 extern "system" 函数，签名与 windows-sys 的声明一致。
    unsafe {
        // first = 1：排在其它向量化处理函数（例如 Rust 标准库的栈溢出提示）前面，先看到原始异常。
        AddVectoredExceptionHandler(1, Some(vectored));
        let prev = SetUnhandledExceptionFilter(Some(unhandled));
        let _ = PREV_FILTER.set(prev);
    }
}

/// 读 PE 头里的 SizeOfImage：`e_lfanew` 在 DOS 头 0x3c 处；NT 头 = 签名 4 字节 + 文件头 20 字节 +
/// 可选头（PE32+ 里 SizeOfImage 在偏移 56）。
unsafe fn image_size(base: usize) -> usize {
    let e_lfanew = core::ptr::read_unaligned((base + 0x3c) as *const u32) as usize;
    core::ptr::read_unaligned((base + e_lfanew + 4 + 20 + 56) as *const u32) as usize
}

fn exe_file_name(base: usize) -> Option<String> {
    let mut buf = [0u16; 1024];
    // SAFETY: buf 可写、长度如实传入。
    let n = unsafe { GetModuleFileNameW(base as _, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..n]);
    Some(full.rsplit(['\\', '/']).next().unwrap_or(&full).to_string())
}

/// 首次异常：只记录发生在 exe 自己代码里的致命硬件异常（见 `first_chance_is_fatal`）。
unsafe extern "system" fn vectored(ep: *mut EXCEPTION_POINTERS) -> i32 {
    if let (Some(exe), false) = (EXE.get(), ep.is_null()) {
        let rec_ptr = (*ep).ExceptionRecord;
        if !rec_ptr.is_null() {
            let rec = &*rec_ptr;
            if super::first_chance_is_fatal(
                rec.ExceptionCode as u32,
                rec.ExceptionAddress as usize,
                (exe.base, exe.size),
            ) {
                record(ep, "vectored handler (first chance, in iShell code)");
            }
        }
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// 没有任何处理者接住的异常（不论在哪个模块）。
unsafe extern "system" fn unhandled(ep: *const EXCEPTION_POINTERS) -> i32 {
    if !ep.is_null() {
        record(ep, "unhandled exception filter");
    }
    match PREV_FILTER.get().copied().flatten() {
        Some(prev) => prev(ep),
        None => EXCEPTION_CONTINUE_SEARCH,
    }
}

/// 代码地址 → 位置。exe 自己的帧用安装时记下的名字；别的模块只给基址：查模块名要拿加载器锁，
/// 崩溃现场万一那把锁正被别的线程攥着，进程就从「崩溃」变成「卡死」，转储也出不来。
/// `RtlLookupFunctionEntry` 不在此列——系统随后分派这个异常时自己也要逐帧调用它。
unsafe fn locate(pc: u64) -> Loc<'static> {
    if let Some(exe) = EXE.get() {
        let off = (pc as usize).wrapping_sub(exe.base);
        if off < exe.size {
            return Loc::Module(exe.name.as_str(), off as u64);
        }
    }
    let mut base = 0u64;
    RtlLookupFunctionEntry(pc, &mut base, std::ptr::null_mut());
    if let Some(off) = (base != 0).then(|| pc.checked_sub(base)).flatten() {
        Loc::Base(base, off)
    } else {
        Loc::Raw(pc)
    }
}

unsafe fn record(ep: *const EXCEPTION_POINTERS, via: &str) {
    if FIRED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(path) = LOG_PATH.get() else {
        return;
    };
    let (rec_ptr, ctx_ptr) = ((*ep).ExceptionRecord, (*ep).ContextRecord);
    if rec_ptr.is_null() || ctx_ptr.is_null() {
        return;
    }
    let rec = &*rec_ptr;
    let ctx = &*ctx_ptr;
    let code = rec.ExceptionCode as u32;
    let mut st: SYSTEMTIME = core::mem::zeroed();
    GetSystemTime(&mut st);
    let fault = ((code == 0xC000_0005 || code == 0xC000_0006) && rec.NumberParameters >= 2)
        .then(|| (rec.ExceptionInformation[0], rec.ExceptionInformation[1] as u64));
    let buf = &mut *SCRATCH.0.get();
    buf.clear();
    let _ = write_native_header(
        buf,
        &NativeHeader {
            version: crate::version::VERSION,
            pid: GetCurrentProcessId(),
            time: (st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond),
            tid: GetCurrentThreadId(),
            code,
            fault,
            at: locate(ctx.Rip),
            via,
        },
    );
    let _ = write_registers(
        buf,
        &[
            ("rax", ctx.Rax),
            ("rbx", ctx.Rbx),
            ("rcx", ctx.Rcx),
            ("rdx", ctx.Rdx),
            ("rsi", ctx.Rsi),
            ("rdi", ctx.Rdi),
            ("rbp", ctx.Rbp),
            ("rsp", ctx.Rsp),
            ("r8", ctx.R8),
            ("r9", ctx.R9),
            ("r10", ctx.R10),
            ("r11", ctx.R11),
            ("r12", ctx.R12),
            ("r13", ctx.R13),
            ("r14", ctx.R14),
            ("r15", ctx.R15),
            ("rip", ctx.Rip),
            ("efl", ctx.EFlags as u64),
        ],
    );
    // 先把头和寄存器落盘：下面走栈万一又出错，至少这部分已经在文件里了。
    append_to_log(path, buf.as_bytes(), true);
    buf.clear();
    let _ = buf.write_str("stack:\n");
    walk_stack(ctx, |i, pc| {
        let _ = write_frame(buf, i, locate(pc));
    });
    append_to_log(path, buf.as_bytes(), false);
}

/// 从异常现场的 CONTEXT 逐帧回溯（x64 的 .pdata 展开信息）。只读当前线程栈范围内的内存。
unsafe fn walk_stack(start: &CONTEXT, mut emit: impl FnMut(usize, u64)) {
    let mut c: CONTEXT = *start;
    let (mut lo, mut hi) = (0usize, 0usize);
    GetCurrentThreadStackLimits(&mut lo, &mut hi);
    let in_stack = |sp: u64| sp >= lo as u64 && sp.saturating_add(8) <= hi as u64;
    for i in 0..MAX_FRAMES {
        let pc = c.Rip;
        if pc == 0 {
            break;
        }
        emit(i, pc);
        if !in_stack(c.Rsp) {
            break;
        }
        let mut image_base = 0u64;
        let entry = RtlLookupFunctionEntry(pc, &mut image_base, std::ptr::null_mut());
        if entry.is_null() {
            // 叶子函数（没有展开信息）：返回地址就在栈顶。崩溃现场 Rsp 未必 8 字节对齐，用 unaligned 读。
            c.Rip = core::ptr::read_unaligned(c.Rsp as *const u64);
            c.Rsp += 8;
        } else {
            let mut handler_data = std::ptr::null_mut();
            let mut establisher = 0u64;
            RtlVirtualUnwind(
                UNW_FLAG_NHANDLER,
                image_base,
                pc,
                entry,
                &mut c,
                &mut handler_data,
                &mut establisher,
                std::ptr::null_mut(),
            );
        }
    }
}

unsafe fn open_append(path: &[u16]) -> HANDLE {
    CreateFileW(
        path.as_ptr(),
        FILE_APPEND_DATA,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        std::ptr::null(),
        OPEN_ALWAYS,
        FILE_ATTRIBUTE_NORMAL,
        std::ptr::null_mut(),
    )
}

/// 追加写 crash.log。`check_cap` 只在一条记录的第一段为真：超过上限就先删掉重来（与 panic 记录同一条
/// 规矩），第二段不再检查，免得把刚写进去的第一段删掉。
unsafe fn append_to_log(path: &[u16], bytes: &[u8], check_cap: bool) {
    let mut h = open_append(path);
    if h == INVALID_HANDLE_VALUE {
        return;
    }
    let mut size = 0i64;
    if check_cap && GetFileSizeEx(h, &mut size) != 0 && size as u64 > crate::crash::MAX_CRASH_LOG {
        CloseHandle(h);
        DeleteFileW(path.as_ptr());
        h = open_append(path);
        if h == INVALID_HANDLE_VALUE {
            return;
        }
    }
    let mut off = 0usize;
    while off < bytes.len() {
        let mut n = 0u32;
        let ok = WriteFile(
            h,
            bytes[off..].as_ptr(),
            (bytes.len() - off) as u32,
            &mut n,
            std::ptr::null_mut(),
        );
        if ok == 0 || n == 0 {
            break;
        }
        off += n as usize;
    }
    CloseHandle(h);
}

/// 见上级模块的 `crash_test_hook`。
pub(super) fn crash_test_hook() {
    static ARMED: OnceLock<bool> = OnceLock::new();
    static DONE: AtomicBool = AtomicBool::new(false);
    let armed = *ARMED.get_or_init(|| std::env::var("ISHELL_CRASH_TEST").as_deref() == Ok("1"));
    if armed && !DONE.swap(true, Ordering::Relaxed) {
        log::error!("ISHELL_CRASH_TEST=1: raising an access violation on purpose");
        // 一个肯定没有映射的低地址；black_box 让编译器无法把它当成已知的空指针优化成别的指令。
        let p = std::hint::black_box(0x10usize) as *const u8;
        // SAFETY: 不安全是故意的——这里就是要触发访问违例。
        let _ = unsafe { core::ptr::read_volatile(p) };
    }
}
