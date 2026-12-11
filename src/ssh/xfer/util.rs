//! 传输共用工具：路径、退避、tar 解压、冲突重命名。

use std::time::Duration;

use super::super::sftp::{is_sftp_not_found, join_remote};
use super::super::sh_quote;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ExtractReport {
    pub skipped_symlinks: usize,
    pub skipped_special: usize,
}

impl ExtractReport {
    pub(super) fn skipped_total(self) -> usize {
        self.skipped_symlinks + self.skipped_special
    }
}

pub(super) fn extract_tar_gz(
    path: &std::path::Path,
    dest: &std::path::Path,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> anyhow::Result<ExtractReport> {
    let f = std::fs::File::open(path)?;
    let gz = flate2::read::GzDecoder::new(f);
    let mut ar = tar::Archive::new(gz);
    std::fs::create_dir_all(dest)?;
    let dest = dest.canonicalize().unwrap_or_else(|_| dest.to_path_buf());
    let mut report = ExtractReport::default();
    // 归档根条目 `./` 的 mode，全部条目解完后再补到 `dest` 上（见循环内与循环后的说明）。
    let mut root_mode: Option<u32> = None;
    // 其余目录条目的 (落地路径, mode)，同样等全部条目解完再设（见循环内 `unpack_in` 之后的说明）。
    #[cfg(unix)]
    let mut dir_modes: Vec<(std::path::PathBuf, u32)> = Vec::new();
    for entry in ar.entries()? {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            anyhow::bail!("{}", crate::i18n::tr("已取消", "Canceled"));
        }
        let mut entry = entry?;
        let entry_type = entry.header().entry_type();
        let entry_path = entry.path()?.into_owned();
        if !tar_entry_path_safe(&entry_path) {
            anyhow::bail!(
                "{}",
                match crate::i18n::current() {
                    crate::i18n::Lang::Zh =>
                        format!("拒绝不安全的归档路径：{}", entry_path.display()),
                    crate::i18n::Lang::En =>
                        format!("Refusing unsafe archive path: {}", entry_path.display()),
                }
            );
        }
        // 拒绝任何经由已解压符号链接作为祖先目录的条目（堵住 `sub/up -> ..` + `sub/up/escape -> ..`
        // 这类链式符号链接绕过词法深度校验，也防止后续文件借前置软链写穿目录）。
        if tar_ancestor_has_symlink(&dest, &entry_path) {
            anyhow::bail!(
                "{}",
                match crate::i18n::current() {
                    crate::i18n::Lang::Zh =>
                        format!("拒绝穿越符号链接祖先的归档条目：{}", entry_path.display()),
                    crate::i18n::Lang::En => format!(
                        "Refusing archive entry traversing a symlink ancestor: {}",
                        entry_path.display()
                    ),
                }
            );
        }
        // 归档根条目（`tar -C dir -- .` 打出的 `./`）：tar-rs 的 `unpack_in` 对只含 `.` 的路径
        // 直接 `return Ok(true)`、什么都不写（tar 0.4.46 `entry.rs`："Skip cases where only
        // slashes or '.' parts were seen"），远端目录自身的权限因此丢失，`dest` 停在
        // `create_dir_all` 的 umask 默认值——0700 的私有目录下载下来成了 0755。
        // 这里只记下 mode，等全部条目解完再补（`entry_path` 已由 `tar_entry_path_safe` 保证非空）。
        if entry_type.is_dir()
            && entry_path
                .components()
                .all(|c| matches!(c, std::path::Component::CurDir))
        {
            root_mode = entry.header().mode().ok();
            continue;
        }
        // 符号链接：仅保留目标严格停留在归档根内的相对软链；指向外部/绝对路径的软链只跳过该条目
        // 并计入报告（不让单条外部软链拖垮整个压缩下载并退回到丢弃全部软链的逐文件下载）。
        if entry_type.is_symlink() {
            let link_ok = entry
                .link_name()
                .ok()
                .flatten()
                .is_some_and(|target| tar_symlink_target_safe(&entry_path, &target));
            if !link_ok {
                report.skipped_symlinks += 1;
                continue;
            }
        } else if entry_type.is_hard_link() {
            // 硬链接（pnpm node_modules / 备份目录中常见）：校验目标路径安全、无软链祖先、
            // 已存在且为非软链且规范路径严格落在 dest 内，再正常还原，绝不静默跳过导致少文件。
            let target = entry
                .link_name()?
                .map(|c| c.into_owned())
                .ok_or_else(|| {
                    anyhow::anyhow!(match crate::i18n::current() {
                        crate::i18n::Lang::Zh =>
                            format!("硬链接缺少目标路径：{}", entry_path.display()),
                        crate::i18n::Lang::En =>
                            format!("Hard link missing target: {}", entry_path.display()),
                    })
                })?;
            let target_full = dest.join(&target);
            let target_ok = tar_entry_path_safe(&target)
                && !tar_ancestor_has_symlink(&dest, &target)
                && std::fs::symlink_metadata(&target_full)
                    .map(|m| !m.file_type().is_symlink())
                    .unwrap_or(false)
                && target_full
                    .canonicalize()
                    .map(|c| c.starts_with(&dest))
                    .unwrap_or(false);
            if !target_ok {
                anyhow::bail!(
                    "{}",
                    match crate::i18n::current() {
                        crate::i18n::Lang::Zh => format!(
                            "拒绝不安全的硬链接条目：{} -> {}",
                            entry_path.display(),
                            target.display()
                        ),
                        crate::i18n::Lang::En => format!(
                            "Refusing unsafe hard link entry: {} -> {}",
                            entry_path.display(),
                            target.display()
                        ),
                    }
                );
            }
        } else if entry_type.is_character_special()
            || entry_type.is_block_special()
            || entry_type.is_fifo()
        {
            report.skipped_special += 1;
            continue;
        }
        // unpack_in 将相对路径落在 dest 下；返回 false 表示被跳过（含 ..）
        if !entry.unpack_in(&dest)? {
            anyhow::bail!(
                "{}",
                match crate::i18n::current() {
                    crate::i18n::Lang::Zh =>
                        format!("归档条目无法安全解压：{}", entry_path.display()),
                    crate::i18n::Lang::En => format!(
                        "Archive entry could not be unpacked safely: {}",
                        entry_path.display()
                    ),
                }
            );
        }
        // 目录条目：`unpack_in` 一建好目录就按归档设上权限（tar 0.4.46 `entry.rs`），而 tar-rs 自己的
        // `Archive::unpack` 正是为此把目录推迟到最后（`archive.rs`："Delay any directory entries until
        // the end … to ensure that directory permissions do not interfere with descendant
        // extraction"）。这里是逐条解包：只读子目录（如 Go module cache 的 0555）会让紧随其后的子项
        // 写不进去（非 root 用户）。所以当场先补上 u+rwx，记下归档里的 mode，全部解完再设回去。
        #[cfg(unix)]
        if entry_type.is_dir() {
            if let Ok(mode) = entry.header().mode() {
                use std::os::unix::fs::PermissionsExt;
                let on_disk = dest.join(&entry_path);
                std::fs::set_permissions(
                    &on_disk,
                    std::fs::Permissions::from_mode((mode & 0o777) | 0o700),
                )?;
                dir_modes.push((on_disk, mode & 0o777));
            }
        }
    }
    // 目录权限全部解完再设：由深到浅（父目录若连 x 都没有，先设它就进不去子目录了），根目录最后。
    // 只取 rwx 位（`& 0o777`，不带 suid/sgid/sticky）——与 tar-rs 不保留权限时的口径一致。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        dir_modes.sort_by_key(|(p, _)| std::cmp::Reverse(p.components().count()));
        for (p, mode) in &dir_modes {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(*mode))?;
        }
        if let Some(mode) = root_mode {
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(mode & 0o777))?;
        }
    }
    #[cfg(not(unix))]
    let _ = root_mode;
    Ok(report)
}

/// 删除 iShell 自己建的解包 / 暂存 / 备份目录树。按远端还原出来的只读目录（0500 的根、0555 的子目录）
/// 会让 `remove_dir_all` 删不掉里面的东西——非 root 用户删子项要对父目录有写权限，删不掉的整份数据
/// 就悄悄留在用户的目录里。先直接删；删不掉再给树里的真实目录补上 u+rwx、重试一次。
/// 不跟随符号链接：只改这棵树里目录本身的权限。
pub(super) fn remove_own_tree(path: &std::path::Path) -> std::io::Result<()> {
    if std::fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    #[cfg(unix)]
    make_dirs_writable(path);
    std::fs::remove_dir_all(path)
}

/// 给 `root` 及其下所有真实目录补上 u+rwx（迭代遍历，不递归调用，深树不爆栈）。
#[cfg(unix)]
fn make_dirs_writable(root: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        // symlink_metadata：符号链接不算目录，不跟过去改别处的权限。
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700 {
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode | 0o700));
        }
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(e.path());
                }
            }
        }
    }
}

/// 检查 `entry_path` 在 `dest` 下的所有已存在祖先组件是否包含符号链接。
pub(super) fn tar_ancestor_has_symlink(
    dest: &std::path::Path,
    entry_path: &std::path::Path,
) -> bool {
    use std::path::Component;
    let Some(parent) = entry_path.parent() else {
        return false;
    };
    let mut cur = dest.to_path_buf();
    for c in parent.components() {
        if let Component::Normal(seg) = c {
            cur.push(seg);
            if let Ok(m) = std::fs::symlink_metadata(&cur) {
                if m.file_type().is_symlink() {
                    return true;
                }
            }
        }
    }
    false
}

/// 归档内符号链接的目标是否严格停留在解压根目录下（必须为相对路径且相对 `entry_path`
/// 父目录规整后不出现向上越界）。
pub(super) fn tar_symlink_target_safe(
    entry_path: &std::path::Path,
    link_target: &std::path::Path,
) -> bool {
    use std::path::Component;
    if link_target.as_os_str().is_empty() || link_target.is_absolute() {
        return false;
    }
    let mut depth: isize = 0;
    if let Some(parent) = entry_path.parent() {
        for c in parent.components() {
            match c {
                Component::Normal(_) => depth += 1,
                Component::CurDir => {}
                _ => return false,
            }
        }
    }
    for c in link_target.components() {
        match c {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

/// 归档条目路径是否可安全解压到目标目录内（相对路径、无 `..`、非绝对）。
pub(super) fn tar_entry_path_safe(p: &std::path::Path) -> bool {
    use std::path::Component;
    if p.as_os_str().is_empty() || p.is_absolute() {
        return false;
    }
    for c in p.components() {
        match c {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}
/// 下载（单文件或整个目录）并上报进度。大文件用多个并发分段读取流水线化，
/// 抵消 SFTP「单请求等一个往返」的吞吐瓶颈（高延迟链路上提速明显）。
/// 压缩下载一个目录：远端 tar.gz 打包到临时文件 → 单文件并发下载 → 本地解包。
/// 进度按压缩包字节上报。返回 Err 表示不支持/失败（上层回退到逐文件）。
pub(super) fn join_quoted(items: &[String]) -> String {
    let mut s = String::new();
    for p in items {
        s.push_str(&sh_quote(p));
        s.push(' ');
    }
    s
}

/// 直传临时私钥目录的清理守卫：无论正常返回、`?` 早退，还是被取消（future 被 drop），
/// Drop 时都异步清除源主机上的临时私钥目录——避免目标主机私钥残留在源主机（凭据泄露）。
/// 取消路径下本函数栈已被展开，无法 `.await`，故 detach 一个清理任务到当前运行时。
/// 这个本地路径「被占了没有」。
///
/// 用 `symlink_metadata` 而**不是** `Path::exists()`：后者跟随符号链接，一条**断链**会被判成
/// 「不存在」，于是 `local_nonexistent` 把这个坏链接原样当作可用名字返回——调用方随后
/// `fs::copy` 过去会**写穿到链接指向的位置**（很可能在完全另一个目录里），既没重命名、也没
/// 落在目标目录里；走 `rename` 则直接把那条链接毁掉。断链同样是「这个名字被占了」。
fn local_path_taken(p: &std::path::Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

pub(crate) fn local_nonexistent(path: &str) -> String {
    let p = std::path::Path::new(path);
    if !local_path_taken(p) {
        return path.to_string();
    }
    let is_dir = p.is_dir();
    let parent = p.parent();
    let fname = p
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, ext) = split_name(&fname, is_dir);
    for n in 1..10000u32 {
        let cand_name = match &ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let cand = match parent {
            Some(d) => d.join(&cand_name),
            None => std::path::PathBuf::from(&cand_name),
        };
        if !local_path_taken(&cand) {
            return cand.to_string_lossy().into_owned();
        }
    }
    // 1..10000 全部被占时退回随机后缀，绝不静默返回已存在的原路径导致覆盖。
    let fallback_name = match &ext {
        Some(e) => format!("{stem} ({}).{e}", super::rand_hex(6)),
        None => format!("{stem} ({})", super::rand_hex(6)),
    };
    match parent {
        Some(d) => d.join(fallback_name).to_string_lossy().into_owned(),
        None => fallback_name,
    }
}

/// 给远端目录里的名字找一个不冲突的变体。
/// 找一个远端不存在的候选名（"name (1)"、"name (2)" ...）。metadata 探测遇到明确的
/// "不存在"（NoSuchFile）才当作候选可用；权限不足、网络超时、SFTP 会话异常等其它错误
/// 不能被当成"不存在"直接放行——那样可能把一个探测失败、但其实已经存在的候选名
/// 错误地当成安全目标，交给上层决定要不要重试/放弃（返回错误，而不是悄悄继续猜下一个）。
pub(in crate::ssh) async fn remote_nonexistent(
    sftp: &russh_sftp::client::SftpSession,
    dir: &str,
    name: &str,
    is_dir: bool,
) -> anyhow::Result<String> {
    remote_nonexistent_excluding(sftp, dir, name, is_dir, &std::collections::HashSet::new()).await
}

/// 同 [`remote_nonexistent`]，但额外把 `reserved` 里的名字也当成「已被占用」。
///
/// 批量复制/移动时必须这样：整个计划是在**一条命令都还没执行**的时候一次算完的，服务器上
/// 还看不到本批次即将创建的那些名字。少了这一层，「目标已有 a.txt，用户把 a.txt 和
/// a (1).txt 一起移过去」就会算出 a.txt→`a (1).txt`、而 a (1).txt→原名直入，脚本跑起来后
/// 一条覆盖另一条——在一个存在意义就是「绝不覆盖」的策略下。
pub(in crate::ssh) async fn remote_nonexistent_excluding(
    sftp: &russh_sftp::client::SftpSession,
    dir: &str,
    name: &str,
    is_dir: bool,
    reserved: &std::collections::HashSet<String>,
) -> anyhow::Result<String> {
    let (stem, ext) = split_name(name, is_dir);
    for n in 1..10000u32 {
        let cand = match &ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        if reserved.contains(&cand) {
            continue; // 本批次前面某一项已经预定了这个名字
        }
        match sftp.symlink_metadata(&join_remote(dir, &cand)).await {
            Ok(_) => continue, // 候选已存在（含断链），试下一个
            Err(e) if is_sftp_not_found(&e) => return Ok(cand),
            Err(e) => anyhow::bail!("探测远端候选名失败：{e}"),
        }
    }
    let fallback = match &ext {
        Some(e) => format!("{stem} ({}).{e}", super::rand_hex(6)),
        None => format!("{stem} ({})", super::rand_hex(6)),
    };
    Ok(fallback)
}

/// 一项复制/移动在冲突策略下的归宿。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ssh) enum CopyDest {
    /// 照常「移入目标目录」，即命令写成 `cp/mv 源 目标目录/`。
    ///
    /// **不能**为了省事改写成显式的 `目标目录/同名`：源是目录、且目标目录里已有同名目录时，
    /// `cp -a 源 目标/名` 的语义是「把源放进那个已存在的目录里面」（得到 `目标/名/名`），
    /// 而 `cp -a 源 目标/` 才是「合并进去」。两者差一个层级，是实打实的行为变化。
    Into,
    /// 换一个不冲突的新名字。此时目标必然不存在，写显式全路径没有上面那个歧义。
    Renamed(String),
    /// 跳过这一项（冲突策略为「跳过」）。
    Skip,
}

/// 按冲突策略给一批 复制/移动 定归宿。
///
/// 策略是「覆盖」时**直接返回、一次探测都不做**：那既是默认值也是原来的行为，多打 N 个
/// SFTP 往返只会让最常见的路径变慢，还平白多出「探测瞬时失败该怎么办」的分支。
///
/// 「跳过 / 重命名」才需要知道目标在不在。探测失败（既不是成功、也不是明确的
/// NoSuchFile）一律向上报错，**不退化成覆盖**：用户特意选了别覆盖，拿一次探测失败当
/// "那就覆盖吧"是把设置反过来执行。
pub(in crate::ssh) async fn plan_copy_move(
    sftp: &russh_sftp::client::SftpSession,
    srcs: &[String],
    dest_dir: &str,
    policy: crate::proto::ConflictPolicy,
) -> anyhow::Result<Vec<(String, CopyDest)>> {
    use crate::proto::ConflictPolicy as P;
    if matches!(policy, P::Overwrite) {
        return Ok(srcs.iter().map(|p| (p.clone(), CopyDest::Into)).collect());
    }
    let mut out = Vec::with_capacity(srcs.len());
    // 本批次即将在目标目录里创建的名字。计划是在一条命令都还没执行时一次算完的，服务器上
    // 还看不到它们；不自己记着，同一批里的两项就会算到同一个目标上、互相覆盖。
    let mut reserved: std::collections::HashSet<String> = std::collections::HashSet::new();
    for src in srcs {
        let name = basename(src);
        let taken = reserved.contains(&name)
            || match sftp.symlink_metadata(&join_remote(dest_dir, &name)).await {
            Ok(_) => true,
            Err(e) if is_sftp_not_found(&e) => false,
            Err(e) => anyhow::bail!(
                "{}",
                match crate::i18n::current() {
                    crate::i18n::Lang::Zh =>
                        format!("检查目标是否已存在失败（{name}）：{e}；已中止，未改动任何文件"),
                    crate::i18n::Lang::En => format!(
                        "failed to check whether the target exists ({name}): {e}; aborted, nothing changed"
                    ),
                }
            ),
        };
        if !taken {
            reserved.insert(name);
            out.push((src.clone(), CopyDest::Into));
            continue;
        }
        match policy {
            P::Skip => out.push((src.clone(), CopyDest::Skip)),
            P::Rename => {
                // 源是不是目录，决定 split_name 要不要拆后缀（目录名里的点不是扩展名）。
                // 探测失败就报错、不猜：上面判「目标在不在」时刚刚坚持过同一条原则，
                // 这里 `unwrap_or(false)` 会把一个目录当成文件，`my.dir` 被拆成
                // `my (1).dir`，名字都对不上。
                let is_dir = sftp
                    .symlink_metadata(src)
                    .await
                    .map(|m| m.is_dir())
                    .map_err(|e| {
                    anyhow::anyhow!(
                        "{}",
                        match crate::i18n::current() {
                            crate::i18n::Lang::Zh =>
                                format!("读取源的类型失败（{name}）：{e}；已中止，未改动任何文件"),
                            crate::i18n::Lang::En => format!(
                                "failed to stat the source ({name}): {e}; aborted, nothing changed"
                            ),
                        }
                    )
                })?;
                let fresh =
                    remote_nonexistent_excluding(sftp, dest_dir, &name, is_dir, &reserved).await?;
                reserved.insert(fresh.clone());
                out.push((src.clone(), CopyDest::Renamed(fresh)));
            }
            P::Overwrite => unreachable!("上面已提前返回"),
        }
    }
    Ok(out)
}

/// 把归宿表拼成一条 shell 脚本；全部跳过时返回 None（调用方据此连命令都不用发）。
///
/// 用 `rc=0; … || rc=1; exit $rc` 而不是 `&&`/`;` 直接串：既要「有一项失败也把其余项做完」
/// （这是原来一条 `cp -a -- 全部源 目标/` 的行为），又要能从退出码看出整体成没成——`;` 串起来
/// 只剩最后一条的退出码，前面失败了会被报成成功。
pub(in crate::ssh) fn copy_move_script(
    plan: &[(String, CopyDest)],
    dest_dir: &str,
    do_move: bool,
) -> Option<String> {
    let tool = if do_move { "mv -f" } else { "cp -a" };
    let mut lines = String::from("rc=0");
    let mut any = false;
    for (src, dest) in plan {
        let target = match dest {
            CopyDest::Skip => continue,
            // 目标强制以 "/" 结尾，令 mv/cp 必须把源「移入目录」：目标不是已存在目录时报错，
            // 而不是把单个文件重命名成目标名——杜绝「拖到目录树后文件被改名、两个目录都找不到」。
            CopyDest::Into => format!("{}/", sh_quote(dest_dir)),
            CopyDest::Renamed(n) => sh_quote(&join_remote(dest_dir, n)),
        };
        any = true;
        // `--` 终止选项解析，避免以 - 开头的文件名被当作开关
        lines.push_str(&format!("\n{tool} -- {} {target} || rc=1", sh_quote(src)));
    }
    any.then(|| {
        lines.push_str("\nexit $rc");
        lines
    })
}

/// 拆分文件名为 (主名, 扩展)；目录或无扩展时扩展为 None（首字符的点不算扩展）。
pub(super) fn split_name(fname: &str, is_dir: bool) -> (String, Option<String>) {
    if is_dir {
        return (fname.to_string(), None);
    }
    match fname.rfind('.') {
        Some(d) if d > 0 => (fname[..d].to_string(), Some(fname[d + 1..].to_string())),
        _ => (fname.to_string(), None),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) const DL_PARALLEL: u64 = 8;
/// 每个分段一次抢占的字节数。
pub(super) const DL_CHUNK: u64 = 1024 * 1024;
/// 单个文件传输遇到瞬时错误时的最大额外重试次数（配合断点续传）。
pub(super) const XFER_RETRIES: u32 = 3;

/// 第 attempt 次重试前的退避时长（300ms·2^n，封顶约 4.8s）。
pub(super) fn xfer_backoff(attempt: u32) -> Duration {
    Duration::from_millis(300u64 * (1u64 << attempt.min(4)))
}

/// 断点信息 sidecar 路径：`<local>.ishellpart`。
pub(super) fn part_path(lpath: &std::path::Path) -> std::path::PathBuf {
    let mut p = lpath.as_os_str().to_os_string();
    p.push(".ishellpart");
    std::path::PathBuf::from(p)
}

/// 下载数据的临时文件路径：`<local>.ishellpart.data`。
/// 数据先写这里，全部完成后 rename 到目标——成功前绝不动目标文件；
/// 取消/失败只留 part 文件，目标（若原本存在）保持完好。
pub(super) fn data_part_path(lpath: &std::path::Path) -> std::path::PathBuf {
    let mut p = lpath.as_os_str().to_os_string();
    p.push(".ishellpart.data");
    std::path::PathBuf::from(p)
}

/// 容纳 n 个分段标志位所需的字节数。
pub(super) fn bitmap_len(n_chunks: u64) -> usize {
    n_chunks.div_ceil(8) as usize
}

/// 下载单个文件：大文件按偏移并发分段读取，定位写入本地，显著提升高延迟链路吞吐。
/// 数据全程写 `<local>.ishellpart.data`，完整后原子 rename 到目标——成功前不动目标文件。
/// `remote_mtime` 参与断点校验（0 = 不允许跨次续传，如临时打包文件）。
pub(super) fn basename(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .to_string()
}

/// 取「本地」路径的文件名：同时按 `/` 和 `\` 切分，正确处理 Windows 路径
/// （否则 `C:\Users\x\a.txt` 会被当成整体文件名上传，远端文件名也带上盘符路径）。
pub(super) fn local_basename(path: &str) -> String {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_string()
}

/// 把解压出来的目录 `extracted` 移到 `target`，做**镜像覆盖**（目标最终只含这次传输的内容，
/// 不残留旧目录里源端已删除的文件），并保证不管压缩包顶层目录名与调用方要求的目标名是否一致，
/// 最终都落在 `target` 这个确切路径上。
///
/// **不先删旧目标再换新的**：那样一旦「删成功、换新失败」就两头皆空、旧数据不可恢复。改为
/// 先把旧目标 rename 到同目录的备份名（原子、可回滚），换上新目录成功后才删备份，失败则把
/// 备份换回——「成功前不破坏原目标」。备份与目标同目录、故同文件系统内 rename，不涉及跨盘拷贝。
pub(super) fn place_extracted_dir(
    extracted: &std::path::Path,
    target: &std::path::Path,
) -> std::io::Result<()> {
    // 确认待换入的确实是真实目录（而不是软链或普通文件）
    let em = std::fs::symlink_metadata(extracted)?;
    if em.file_type().is_symlink() || !em.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "extracted archive root is not a directory",
        ));
    }
    // 剥离尾部路径分隔符（保留根路径），避免 backup 拼接到 target 目录内部触发 EINVAL
    let target_clean = strip_trailing_sep(target);
    let target = target_clean.as_path();
    // 目标不存在：直接换上即可。
    if std::fs::symlink_metadata(target).is_err() {
        return std::fs::rename(extracted, target);
    }
    // 目标存在：旧目标 → 备份（原子）。
    let mut backup = target.as_os_str().to_os_string();
    backup.push(format!(".ishelldl-bak-{}", super::rand_hex(6)));
    let backup = std::path::PathBuf::from(backup);
    std::fs::rename(target, &backup)?;
    match std::fs::rename(extracted, target) {
        Ok(()) => {
            // 换上成功：清理备份（失败忽略）。旧目标可能是只读目录（例如上次下载按远端还原的
            // 0500），所以走 `remove_own_tree`：否则每覆盖一次就多留一份完整的旧副本。
            let is_dir = std::fs::symlink_metadata(&backup)
                .map(|m| m.is_dir())
                .unwrap_or(false);
            let _ = if is_dir {
                remove_own_tree(&backup)
            } else {
                std::fs::remove_file(&backup)
            };
            Ok(())
        }
        Err(e) => {
            // 换上失败：把备份换回原位，尽量恢复原状后再上报错误。
            let _ = std::fs::rename(&backup, target);
            Err(e)
        }
    }
}

pub(super) fn strip_trailing_sep(p: &std::path::Path) -> std::path::PathBuf {
    let s = p.to_string_lossy();
    let trimmed = if cfg!(windows) {
        let t = s.trim_end_matches(['/', '\\']);
        if t.is_empty() || (t.len() == 2 && t.as_bytes()[1] == b':') {
            s.as_ref()
        } else {
            t
        }
    } else {
        let t = s.trim_end_matches('/');
        if t.is_empty() { "/" } else { t }
    };
    std::path::PathBuf::from(trimmed)
}

#[cfg(test)]
mod copy_move_script_tests {
    use super::{copy_move_script, CopyDest};

    fn plan(items: &[(&str, CopyDest)]) -> Vec<(String, CopyDest)> {
        items
            .iter()
            .map(|(s, d)| (s.to_string(), d.clone()))
            .collect()
    }

    /// **层级守门人**：不冲突/覆盖的那一项必须写成 `目标目录/`，**不能**写成显式的
    /// `目标目录/同名`。
    ///
    /// 源是目录、且目标目录里已有同名目录时：`cp -a 源 目标/` 是「合并进去」，
    /// 而 `cp -a 源 目标/名` 是「放进那个已存在的目录里面」，会多出一层 `目标/名/名`。
    /// 为了「顺手把目标写全」而改掉这里，就是一次静默的行为变化。
    #[test]
    fn non_conflicting_items_keep_the_trailing_slash_form() {
        let cmd =
            copy_move_script(&plan(&[("/a/proj", CopyDest::Into)]), "/b", false).expect("有活要干");
        assert!(
            cmd.contains("cp -a -- '/a/proj' '/b'/"),
            "应当是「移入目录」形式：\n{cmd}"
        );
        assert!(
            !cmd.contains("'/b/proj'"),
            "不得写成显式的目标全路径：\n{cmd}"
        );
    }

    /// 重命名的那一项目标必然不存在，写显式全路径没有歧义。
    #[test]
    fn renamed_items_use_the_explicit_full_path() {
        let cmd = copy_move_script(
            &plan(&[("/a/r.pdf", CopyDest::Renamed("r (1).pdf".into()))]),
            "/b",
            false,
        )
        .expect("有活要干");
        assert!(
            cmd.contains("'/b/r (1).pdf'"),
            "重命名应落到显式全路径：\n{cmd}"
        );
    }

    /// 一项失败不能让其余项不做（原来一条 `cp -a -- 全部源 目标/` 就是这个行为），
    /// 但整体退出码要能反映"有东西失败了"——`;` 直接串只剩最后一条的退出码。
    #[test]
    fn one_failure_does_not_stop_the_rest_but_still_shows_up_in_the_exit_code() {
        let cmd = copy_move_script(
            &plan(&[("/a/x", CopyDest::Into), ("/a/y", CopyDest::Into)]),
            "/b",
            false,
        )
        .expect("有活要干");
        assert!(cmd.starts_with("rc=0"), "缺少 rc 初始化：\n{cmd}");
        assert_eq!(
            cmd.matches("|| rc=1").count(),
            2,
            "每一项都要记失败：\n{cmd}"
        );
        assert!(cmd.ends_with("exit $rc"), "缺少整体退出码：\n{cmd}");
        assert!(
            !cmd.contains("&&"),
            "不得用 && 串联（一项失败就不做后面的了）：\n{cmd}"
        );
    }

    /// 跳过的项一条命令都不该出现；全部跳过时连脚本都不用发。
    #[test]
    fn skipped_items_emit_nothing() {
        let cmd = copy_move_script(
            &plan(&[("/a/x", CopyDest::Skip), ("/a/y", CopyDest::Into)]),
            "/b",
            false,
        )
        .expect("还有一项要干");
        assert!(!cmd.contains("/a/x"), "跳过项不该进命令：\n{cmd}");
        assert!(cmd.contains("/a/y"));
        assert!(
            copy_move_script(&plan(&[("/a/x", CopyDest::Skip)]), "/b", false).is_none(),
            "全部跳过时不该产出任何命令"
        );
    }

    /// 移动走 `mv -f`，复制走 `cp -a`；两者都带 `--` 终止选项解析。
    #[test]
    fn move_and_copy_use_their_own_tool_and_terminate_options() {
        let mv = copy_move_script(&plan(&[("/a/-weird", CopyDest::Into)]), "/b", true)
            .expect("有活要干");
        assert!(mv.contains("mv -f -- '/a/-weird'"), "{mv}");
        let cp = copy_move_script(&plan(&[("/a/-weird", CopyDest::Into)]), "/b", false)
            .expect("有活要干");
        assert!(cp.contains("cp -a -- '/a/-weird'"), "{cp}");
    }

    /// 带引号/空格的路径要靠 sh_quote escape，不能破坏命令结构。
    #[test]
    fn paths_are_shell_quoted() {
        let cmd = copy_move_script(
            &plan(&[("/a/it's here.txt", CopyDest::Into)]),
            "/b/my dir",
            false,
        )
        .expect("有活要干");
        assert!(cmd.contains(r#"'/a/it'\''s here.txt'"#), "{cmd}");
        assert!(cmd.contains("'/b/my dir'/"), "{cmd}");
    }
}

#[cfg(test)]
mod tests {
    use super::{place_extracted_dir, tar_entry_path_safe, tar_symlink_target_safe};
    use std::path::Path;

    #[test]
    fn tar_paths_reject_traversal() {
        assert!(tar_entry_path_safe(Path::new("ok/file.txt")));
        assert!(tar_entry_path_safe(Path::new("./nested/a")));
        assert!(!tar_entry_path_safe(Path::new("../escape")));
        assert!(!tar_entry_path_safe(Path::new("a/../../b")));
        assert!(!tar_entry_path_safe(Path::new("/abs/path")));
        assert!(!tar_entry_path_safe(Path::new("")));
    }

    #[test]
    fn tar_symlinks_reject_escape_and_absolute_targets() {
        assert!(tar_symlink_target_safe(
            Path::new("dir/link"),
            Path::new("sibling.txt")
        ));
        assert!(tar_symlink_target_safe(
            Path::new("dir/sub/link"),
            Path::new("../ok.txt")
        ));
        assert!(!tar_symlink_target_safe(
            Path::new("dir/link"),
            Path::new("/etc/passwd")
        ));
        assert!(!tar_symlink_target_safe(
            Path::new("dir/link"),
            Path::new("../../escape")
        ));
        assert!(!tar_symlink_target_safe(
            Path::new("link"),
            Path::new("../outside")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn place_extracted_dir_rejects_symlink_root_and_strips_trailing_sep() {
        let tmp = std::env::temp_dir().join(format!("ishell-test-place-sym-{}", rand_suffix()));
        std::fs::create_dir_all(&tmp).unwrap();
        let real = tmp.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let sym = tmp.join("sym");
        std::os::unix::fs::symlink(&real, &sym).unwrap();
        let target = tmp.join("target");
        assert!(place_extracted_dir(&sym, &target).is_err());

        // 末尾带 '/' 的目标路径也能正确覆盖而不报 EINVAL
        let extracted = tmp.join("ext");
        std::fs::create_dir_all(&extracted).unwrap();
        std::fs::write(extracted.join("ok.txt"), b"ok").unwrap();
        std::fs::create_dir_all(&target).unwrap();
        let target_slash = std::path::PathBuf::from(format!("{}/", target.display()));
        place_extracted_dir(&extracted, &target_slash).unwrap();
        assert!(target.join("ok.txt").exists());

        // 链式符号链接祖先检测：sub/up -> .. 后，sub/up/escape 必须被拒
        let dest = tmp.join("tar-dest");
        std::fs::create_dir_all(dest.join("sub")).unwrap();
        std::os::unix::fs::symlink("..", dest.join("sub/up")).unwrap();
        assert!(super::tar_ancestor_has_symlink(
            &dest,
            Path::new("sub/up/escape")
        ));
        assert!(!super::tar_ancestor_has_symlink(
            &dest,
            Path::new("sub/normal.txt")
        ));
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn place_extracted_dir_renames_into_place_when_target_absent() {
        let tmp = std::env::temp_dir().join(format!("ishell-test-place-{}", rand_suffix()));
        std::fs::create_dir_all(&tmp).unwrap();
        let extracted = tmp.join("old_name");
        std::fs::create_dir_all(&extracted).unwrap();
        std::fs::write(extracted.join("a.txt"), b"hello").unwrap();
        let target = tmp.join("new_name");

        place_extracted_dir(&extracted, &target).unwrap();

        assert!(!extracted.exists());
        assert!(target.join("a.txt").exists());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn place_extracted_dir_mirrors_over_existing_target_dropping_stale_files() {
        let tmp = std::env::temp_dir().join(format!("ishell-test-place-{}", rand_suffix()));
        std::fs::create_dir_all(&tmp).unwrap();
        let extracted = tmp.join("old_name");
        std::fs::create_dir_all(&extracted).unwrap();
        std::fs::write(extracted.join("fresh.txt"), b"fresh").unwrap();
        let target = tmp.join("new_name");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("stale.txt"), b"stale").unwrap();

        place_extracted_dir(&extracted, &target).unwrap();

        // 镜像覆盖：旧目录里源端已不存在的文件不应该被保留下来。
        assert!(!target.join("stale.txt").exists());
        assert!(target.join("fresh.txt").exists());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn place_extracted_dir_replaces_existing_target_file() {
        let tmp = std::env::temp_dir().join(format!("ishell-test-place-{}", rand_suffix()));
        std::fs::create_dir_all(&tmp).unwrap();
        let extracted = tmp.join("old_name");
        std::fs::create_dir_all(&extracted).unwrap();
        let target = tmp.join("new_name");
        std::fs::write(&target, b"i used to be a file").unwrap();

        place_extracted_dir(&extracted, &target).unwrap();

        assert!(target.is_dir());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn extract_tar_gz_restores_hardlinks_and_skips_only_external_symlinks() {
        let tmp = std::env::temp_dir().join(format!("ishell-test-tar-hl-{}", rand_suffix()));
        std::fs::create_dir_all(&tmp).unwrap();
        let tgz = tmp.join("a.tar.gz");
        {
            let f = std::fs::File::create(&tgz).unwrap();
            let gz = flate2::write::GzEncoder::new(f, flate2::Compression::fast());
            let mut ar = tar::Builder::new(gz);
            // 普通文件
            let data = b"hello hardlink";
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            ar.append_data(&mut h, "orig.txt", &data[..]).unwrap();
            // 安全硬链接 -> orig.txt
            let mut hl = tar::Header::new_gnu();
            hl.set_entry_type(tar::EntryType::Link);
            hl.set_size(0);
            hl.set_mode(0o644);
            ar.append_link(&mut hl, "hard.txt", "orig.txt").unwrap();
            // 归档内相对软链 -> orig.txt（应保留）
            let mut sl_in = tar::Header::new_gnu();
            sl_in.set_entry_type(tar::EntryType::Symlink);
            sl_in.set_size(0);
            sl_in.set_mode(0o777);
            ar.append_link(&mut sl_in, "in_link", "orig.txt").unwrap();
            // 指向外部的软链 -> /etc/passwd（应跳过并计数，但不拖垮整个解压）
            let mut sl_out = tar::Header::new_gnu();
            sl_out.set_entry_type(tar::EntryType::Symlink);
            sl_out.set_size(0);
            sl_out.set_mode(0o777);
            ar.append_link(&mut sl_out, "out_link", "/etc/passwd").unwrap();
            ar.into_inner().unwrap().finish().unwrap();
        }
        let dest = tmp.join("out");
        let rep = super::extract_tar_gz(&tgz, &dest, None).unwrap();
        assert_eq!(rep.skipped_symlinks, 1);
        assert_eq!(std::fs::read(dest.join("orig.txt")).unwrap(), b"hello hardlink");
        assert_eq!(std::fs::read(dest.join("hard.txt")).unwrap(), b"hello hardlink");
        assert!(std::fs::symlink_metadata(dest.join("in_link")).is_ok());
        assert!(std::fs::symlink_metadata(dest.join("out_link")).is_err());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// 门禁：压缩下载改成 `tar -C dir -- .` 后，根条目 `./` 被 tar-rs `unpack_in` 整条跳过，
    /// 远端目录自身的权限丢失（0700 的私有目录下载下来成了 umask 默认的 0755）。
    ///
    /// 用 0500 一条测两件事：① 根权限被还原（修复前 `dest` 是 `create_dir_all` 的默认值，
    /// 断言失败）；② 根权限在全部条目解完**之后**才设（提前设上的话非 root 用户写不进 `a.txt`，
    /// 解包直接报错）。② 在 root 下跑测不出来——root 无视权限位，① 照样有效。
    #[cfg(unix)]
    #[test]
    fn extract_tar_gz_restores_root_dir_mode_after_children() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("ishell-test-tar-root-{}", rand_suffix()));
        std::fs::create_dir_all(&tmp).unwrap();
        let tgz = tmp.join("a.tar.gz");
        {
            let f = std::fs::File::create(&tgz).unwrap();
            let gz = flate2::write::GzEncoder::new(f, flate2::Compression::fast());
            let mut ar = tar::Builder::new(gz);
            // 根条目 `./`：直接写进 name 字段并用 `append` 原样落盘，与 GNU tar `-C dir .`
            // 的第一条一致，也不依赖 tar-rs `set_path` 对 `.` 的规整规则。
            let mut root = tar::Header::new_gnu();
            root.as_old_mut().name[..2].copy_from_slice(b"./");
            root.set_entry_type(tar::EntryType::Directory);
            root.set_size(0);
            root.set_mode(0o500);
            root.set_cksum();
            ar.append(&root, std::io::empty()).unwrap();
            let data = b"inside";
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            ar.append_data(&mut h, "a.txt", &data[..]).unwrap();
            ar.into_inner().unwrap().finish().unwrap();
        }
        let dest = tmp.join("out");
        let res = super::extract_tar_gz(&tgz, &dest, None);
        let mode = std::fs::metadata(&dest).map(|m| m.permissions().mode() & 0o777);
        let content = std::fs::read(dest.join("a.txt"));
        // 先放开权限再断言，免得断言失败时留下删不掉的临时目录。
        let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755));
        let cleanup = std::fs::remove_dir_all(&tmp);
        res.unwrap();
        assert_eq!(mode.unwrap(), 0o500, "根目录应还原为归档里 `./` 的权限");
        assert_eq!(content.unwrap(), b"inside");
        cleanup.unwrap();
    }

    /// 写一个目录条目（`path` 不带结尾 `/`，tar-rs 会按目录类型补上）。
    #[cfg(unix)]
    fn append_dir<W: std::io::Write>(ar: &mut tar::Builder<W>, path: &str, mode: u32) {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_size(0);
        h.set_mode(mode);
        h.set_cksum();
        ar.append_data(&mut h, path, std::io::empty()).unwrap();
    }

    #[cfg(unix)]
    fn append_file<W: std::io::Write>(ar: &mut tar::Builder<W>, path: &str, data: &[u8]) {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        ar.append_data(&mut h, path, data).unwrap();
    }

    /// 门禁（**只在非 root 下有效**，root 无视权限位；e5 上以普通用户跑）：归档里的只读子目录
    /// （0555 / 0500）不能挡住紧随其后的子项。修复前逐条 `unpack_in` 在建好 `ro/` 时就设成 0555，
    /// 写 `ro/f.txt` 报 EACCES，压缩下载整体失败、退回逐文件下载。同时钉住最终权限与归档一致。
    /// 反向对照：去掉循环里「当场补 u+rwx」那一步，解包报错；去掉循环后「设回 mode」那一步，
    /// 权限断言挂（目录停在 0755 / 0700）。
    #[cfg(unix)]
    #[test]
    fn extract_tar_gz_defers_read_only_subdir_modes_until_children_are_in() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("ishell-test-tar-rosub-{}", rand_suffix()));
        std::fs::create_dir_all(&tmp).unwrap();
        let tgz = tmp.join("a.tar.gz");
        {
            let f = std::fs::File::create(&tgz).unwrap();
            let gz = flate2::write::GzEncoder::new(f, flate2::Compression::fast());
            let mut ar = tar::Builder::new(gz);
            append_dir(&mut ar, "ro", 0o555);
            append_file(&mut ar, "ro/f.txt", b"F");
            append_dir(&mut ar, "ro/deep", 0o500);
            append_file(&mut ar, "ro/deep/g.txt", b"G");
            ar.into_inner().unwrap().finish().unwrap();
        }
        let dest = tmp.join("out");
        let res = super::extract_tar_gz(&tgz, &dest, None);
        let mode = |p: &std::path::Path| {
            std::fs::symlink_metadata(p).map(|m| m.permissions().mode() & 0o777).ok()
        };
        let (ro, deep) = (mode(&dest.join("ro")), mode(&dest.join("ro/deep")));
        let f = std::fs::read(dest.join("ro/f.txt"));
        let g = std::fs::read(dest.join("ro/deep/g.txt"));
        // 先放开权限再断言，免得断言失败时留下删不掉的临时目录（父目录先放开，才进得去子目录）。
        for p in [dest.join("ro"), dest.join("ro/deep")] {
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755));
        }
        let cleanup = std::fs::remove_dir_all(&tmp);
        res.unwrap();
        assert_eq!(ro, Some(0o555), "子目录权限应与归档一致");
        assert_eq!(deep, Some(0o500), "子目录权限应与归档一致");
        assert_eq!(f.unwrap(), b"F");
        assert_eq!(g.unwrap(), b"G");
        cleanup.unwrap();
    }

    /// 门禁（**只在非 root 下有效**）：「覆盖」下载到一个只读的旧目录（例如上次按远端还原成 0500）
    /// 之后，旧目录的备份必须删干净。修复前 `remove_dir_all(备份)` 因备份根不可写而失败、错误被
    /// 忽略，每覆盖一次就在用户目录里多留一份完整的 `.ishelldl-bak-*`。
    /// 反向对照：把备份清理改回 `std::fs::remove_dir_all`，这条当场挂。
    #[cfg(unix)]
    #[test]
    fn an_overwrite_onto_a_read_only_dir_leaves_no_backup_behind() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("ishell-test-place-ro-{}", rand_suffix()));
        let target = tmp.join("data");
        let extracted = tmp.join(".ishelldl-extract-x");
        std::fs::create_dir_all(target.join("sub")).unwrap();
        std::fs::write(target.join("sub/old.txt"), b"OLD").unwrap();
        std::fs::set_permissions(target.join("sub"), std::fs::Permissions::from_mode(0o555))
            .unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o500)).unwrap();
        std::fs::create_dir_all(&extracted).unwrap();
        std::fs::write(extracted.join("new.txt"), b"NEW").unwrap();

        let placed = super::place_extracted_dir(&extracted, &target);
        let leftovers: Vec<std::path::PathBuf> = std::fs::read_dir(&tmp)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().contains(".ishelldl-bak-"))
            .collect();
        let new = std::fs::read(target.join("new.txt"));
        // 断言前先放开残留备份的权限，免得失败时留下删不掉的临时目录。
        for b in &leftovers {
            super::make_dirs_writable(b);
        }
        let cleanup = std::fs::remove_dir_all(&tmp);
        placed.unwrap();
        assert!(leftovers.is_empty(), "残留了旧目录的备份：{leftovers:?}");
        assert_eq!(new.unwrap(), b"NEW");
        cleanup.unwrap();
    }

    /// 钉子不是门禁（修复前没有这个函数）：`remove_own_tree` 补权限时绝不跟随符号链接——树里一条
    /// 指向外部只读目录的链接，删完之后外部目录的权限和内容都必须原样。
    /// 反向对照：把 `make_dirs_writable` 里的 `symlink_metadata` 换成 `metadata`、`file_type` 换成
    /// 跟随链接的判断，外部目录被改成 0700，这条当场挂。
    #[cfg(unix)]
    #[test]
    fn remove_own_tree_never_touches_what_a_symlink_points_to() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("ishell-test-rmtree-{}", rand_suffix()));
        let tree = tmp.join("tree");
        let outside = tmp.join("outside");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep.txt"), b"KEEP").unwrap();
        std::os::unix::fs::symlink(&outside, tree.join("link")).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o500)).unwrap();
        std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o500)).unwrap();

        let removed = super::remove_own_tree(&tree);
        let outside_mode =
            std::fs::symlink_metadata(&outside).map(|m| m.permissions().mode() & 0o777);
        let keep = std::fs::read(outside.join("keep.txt"));
        let _ = std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o755));
        let cleanup = std::fs::remove_dir_all(&tmp);
        removed.unwrap();
        assert!(std::fs::symlink_metadata(&tree).is_err(), "树应已删除");
        assert_eq!(outside_mode.unwrap(), 0o500, "链接指向的外部目录权限被改了");
        assert_eq!(keep.unwrap(), b"KEEP");
        cleanup.unwrap();
    }

    fn rand_suffix() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static CTR: AtomicU64 = AtomicU64::new(0);
        (std::process::id() as u64) ^ CTR.fetch_add(1, Ordering::Relaxed)
    }
}
