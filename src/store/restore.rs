//! 异常退出后恢复标签：每个运行中的 iShell 在 `restore/` 目录里维护一份「开着哪些标签」的记录。
//!
//! # 怎么认出「上次没有正常退出」
//!
//! 进程启动时建 `<id>.lock` 并**持有排他锁直到进程结束**，紧接着写第一版 `<id>.json`（一个标签
//! 都没有也写：没开标签就崩溃，下次启动照样要能从 crash.log 里把那次崩溃找出来告诉用户）；标签有
//! 变化就原子改写；正常退出（eframe 的 `on_exit`）时先删 json、再删锁。进程不论怎么死——崩溃、被杀、断电、注销时被
//! 系统结束——操作系统都会释放它的锁。所以启动时「json 还在、锁却抢得到」就是一份无主记录。
//!
//! 不拿 pid 判断进程是否还活着：pid 会被复用，崩溃后同号的进程可能正在跑别的程序。
//! 同时开着的另一个 iShell 的记录被它自己锁着、抢不到，所以既不会被当成崩溃，也不会被两个新
//! 实例各恢复一遍：认领方在用户做出决定之前一直攥着锁（[`Orphan`] 持有它）。
//!
//! # 记录里有什么
//!
//! 只有找回连接所需的**名字**：连接名、主机、端口、用户名、tmux 会话名、标签标题。**不写任何
//! 凭据**——恢复时按名字回到已保存连接里取（密码在 connections.json 里加密存放），找不到就不恢复。

use std::fs::File;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 一个标签要恢复成什么。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum TabTarget {
    /// 本机终端。
    Local,
    /// 远端 SSH。四个字段合起来在已保存连接里找对应的那一条。
    Ssh {
        name: String,
        host: String,
        port: u16,
        username: String,
        /// 标签当时接着的 tmux 会话名；没进 tmux（或没开会话保持）为 `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tmux: Option<String>,
    },
}

/// 一个标签的记录。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabRecord {
    pub title: String,
    #[serde(flatten)]
    pub target: TabTarget,
}

/// 一个进程的整份记录。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    /// 写记录的进程号：只用来到 crash.log 里找这个进程留下的那一条，**不**用来判断存活。
    pub pid: u32,
    pub version: String,
    /// 进程启动时刻（Unix 秒），多份无主记录按它排先后。
    pub started: u64,
    pub tabs: Vec<TabRecord>,
}

/// `restore/` 目录（与 connections.json 同在配置目录下）。
pub fn restore_dir() -> Option<PathBuf> {
    Some(super::paths::config_dir()?.join("restore"))
}

fn unix_now() -> std::time::Duration {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
}

fn json_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

fn lock_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.lock"))
}

/// 打开（必要时创建）锁文件。只用它的锁，不往里写内容。
fn open_lock(path: &Path) -> std::io::Result<File> {
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    super::crypto::restrict_perms(path);
    Ok(f)
}

/// 建锁时用的临时名（认领扫描只认 `.json` / `.lock`，看不见它）。
const NEW_LOCK_SUFFIX: &str = ".lock-new";

/// 建锁到改名之间崩溃会留下临时锁文件；多久以前的才算残骸（那两步之间只隔几微秒）。
const STALE_NEW_LOCK: std::time::Duration = std::time::Duration::from_secs(60);

/// 建本进程的锁文件：它以 `<id>.lock` 这个名字出现的那一刻**已经锁上了**。
///
/// 直接 `open(<id>.lock)` 再 `try_lock` 有一个窗口：别的实例恰好这时扫目录，会把它当成「只剩锁的
/// 残骸」抢锁、删掉；我们随后锁住的是一个已经没有名字的文件，之后别人按名字新建的锁文件谁都抢得到——
/// 活着的记录就会被当成无主记录认领。先在临时名下锁好再改名：改名不换文件，锁跟着文件走（Unix 的
/// flock 在打开的文件上；Windows 的锁在句柄上，std 默认带 FILE_SHARE_DELETE，开着也能改名）。
fn create_locked(dir: &Path, id: &str) -> std::io::Result<File> {
    create_locked_with(dir, id, || {})
}

/// `after_create`：文件刚建好、还没上锁的那一刻（测试在这里插一次并发扫描）。
fn create_locked_with(
    dir: &Path,
    id: &str,
    after_create: impl FnOnce(),
) -> std::io::Result<File> {
    let tmp = dir.join(format!("{id}{NEW_LOCK_SUFFIX}"));
    let lock = open_lock(&tmp)?;
    after_create();
    let locked = lock
        .try_lock()
        .map_err(|e| match e {
            std::fs::TryLockError::Error(e) => e,
            std::fs::TryLockError::WouldBlock => std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "restore record id already locked",
            ),
        })
        .and_then(|()| std::fs::rename(&tmp, lock_path(dir, id)));
    if let Err(e) = locked {
        drop(lock);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(lock)
}

/// 清掉建锁时在改名前崩溃留下的临时锁文件：够旧、而且抢得到锁的才删。
fn remove_stale_new_lock(path: &Path) {
    let stale = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age >= STALE_NEW_LOCK);
    if !stale {
        return;
    }
    let Ok(f) = std::fs::OpenOptions::new().write(true).open(path) else {
        return;
    };
    if f.try_lock().is_ok() {
        drop(f);
        let _ = std::fs::remove_file(path);
    }
}

/// 删掉一份记录的全部文件：json、写到一半留下的临时文件、锁文件。
///
/// 调用方必须先放掉锁（`lock` 传进来就是为了在删锁文件之前把它关掉——Windows 上删一个自己还
/// 开着的文件虽然能成功，但要等句柄关闭才真正消失）。
fn remove_record_files(dir: &Path, id: &str, lock: File) {
    let _ = std::fs::remove_file(json_path(dir, id));
    // `write_atomic` 的临时名是 `<id>.ishell-tmp.<pid>.<n>`；写到一半崩溃会留下它。
    let tmp_prefix = format!("{id}.ishell-tmp.");
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with(&tmp_prefix) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    drop(lock);
    let _ = std::fs::remove_file(lock_path(dir, id));
}

/// 本进程自己的记录。活着的时候一直持有锁。
pub struct LiveRecord {
    dir: PathBuf,
    id: String,
    lock: File,
    pid: u32,
    started: u64,
    /// 上一次落盘的标签；与本次相同就不写。
    last: Vec<TabRecord>,
}

impl LiveRecord {
    /// 在默认的 `restore/` 目录建本进程的记录。
    pub fn create() -> std::io::Result<Self> {
        let dir = restore_dir().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "no config directory")
        })?;
        Self::create_in(&dir)
    }

    pub(crate) fn create_in(dir: &Path) -> std::io::Result<Self> {
        crate::crash::create_private_dir(dir);
        let now = unix_now();
        let pid = std::process::id();
        // pid + 启动毫秒：同一个 pid 被复用时也不会撞上前一个进程留下的记录。
        let id = format!("{pid}-{}", now.as_millis());
        let lock = create_locked(dir, &id)?;
        let me = Self {
            dir: dir.to_path_buf(),
            id,
            lock,
            pid,
            started: now.as_secs(),
            last: Vec::new(),
        };
        // 第一版立刻写：从这一刻起，不管进程怎么没的，下次启动都有一份带 pid 与启动时刻的记录。
        // 写不出来就别建了——锁在、json 不在的记录认领时只会被当残骸清掉，等于功能没开。
        if let Err(e) = me.write(&[]) {
            remove_record_files(&me.dir, &me.id, me.lock);
            return Err(e);
        }
        Ok(me)
    }

    fn write(&self, tabs: &[TabRecord]) -> std::io::Result<()> {
        let rec = RunRecord {
            pid: self.pid,
            version: crate::version::VERSION.to_string(),
            started: self.started,
            tabs: tabs.to_vec(),
        };
        let text = serde_json::to_string(&rec).map_err(std::io::Error::other)?;
        super::paths::write_atomic(&json_path(&self.dir, &self.id), &text)
    }

    /// 本进程记录的 id（认领时跳过自己用）。
    pub fn id(&self) -> &str {
        &self.id
    }

    /// 标签有变化才写。每帧调用。
    ///
    /// 返回 `Ok(true)` 表示这次落了盘。写失败时也把这一版记为「已处理」，只在下一次变化时再试——
    /// 否则磁盘满之类的持续故障会让每一帧都去写一遍、每一帧都报一次错。
    /// 标签全关了也照写（空列表）：记录要一直在，崩溃后才找得回 crash.log 里那次的错误。
    pub fn update(&mut self, tabs: Vec<TabRecord>) -> std::io::Result<bool> {
        if self.last == tabs {
            return Ok(false);
        }
        let result = self.write(&tabs);
        self.last = tabs;
        result.map(|()| true)
    }

    /// 正常退出：删掉记录，下次启动就不会被当成异常退出。
    pub fn finish(self) {
        remove_record_files(&self.dir, &self.id, self.lock);
    }
}

/// 一份认领到的无主记录。持有它的锁，直到 [`Orphan::discard`] 或进程退出。
pub struct Orphan {
    pub record: RunRecord,
    dir: PathBuf,
    id: String,
    lock: File,
}

impl Orphan {
    /// 用户已经做了决定（恢复或不恢复）：删掉这份记录。
    pub fn discard(self) {
        remove_record_files(&self.dir, &self.id, self.lock);
    }
}

/// 试着锁住 `id` 的锁文件。锁着的（主人还活着，或别的实例正认领着它）返回 `None`。
fn try_claim_lock(dir: &Path, id: &str) -> Option<File> {
    let lock = match open_lock(&lock_path(dir, id)) {
        Ok(f) => f,
        Err(e) => {
            log::warn!("restore: cannot open lock for {id}: {e}");
            return None;
        }
    };
    match lock.try_lock() {
        Ok(()) => Some(lock),
        Err(std::fs::TryLockError::WouldBlock) => None,
        Err(std::fs::TryLockError::Error(e)) => {
            log::warn!("restore: cannot lock {id}: {e}");
            None
        }
    }
}

/// 认领默认目录里的无主记录（跳过 `own_id`，即本进程自己的那份）。
pub fn claim_orphans(own_id: Option<&str>) -> Vec<Orphan> {
    match restore_dir() {
        Some(dir) => claim_orphans_in(&dir, own_id),
        None => Vec::new(),
    }
}

/// 认领 `dir` 里的无主记录，按进程启动时间排序。
///
/// 认领到的记录可能一个标签都没有（没开标签就崩溃了）：要不要告诉用户由调用方按 crash.log 定。
///
/// 顺带清理三种残骸：读不懂的 json（直接删，没法恢复）、「只有锁、没有 json」的记录（建锁之后、
/// 写第一版之前那几微秒里没了，或者正被正常退出清理），以及建锁改名前崩溃留下的临时锁文件。都只在
/// 抢到锁之后才动。
pub(crate) fn claim_orphans_in(dir: &Path, own_id: Option<&str>) -> Vec<Orphan> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut ids_json = Vec::new();
    let mut ids_lock = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(id) = name.strip_suffix(".json") {
            ids_json.push(id.to_string());
        } else if let Some(id) = name.strip_suffix(".lock") {
            ids_lock.push(id.to_string());
        } else if name.ends_with(NEW_LOCK_SUFFIX) {
            remove_stale_new_lock(&e.path());
        }
    }
    let mut out = Vec::new();
    for id in &ids_json {
        if Some(id.as_str()) == own_id {
            continue;
        }
        let Some(lock) = try_claim_lock(dir, id) else {
            continue;
        };
        let parsed = std::fs::read_to_string(json_path(dir, id))
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str::<RunRecord>(&t).map_err(|e| e.to_string()));
        match parsed {
            Ok(record) => out.push(Orphan {
                record,
                dir: dir.to_path_buf(),
                id: id.clone(),
                lock,
            }),
            Err(e) => {
                log::warn!("restore: discarding unreadable record {id}: {e}");
                remove_record_files(dir, id, lock);
            }
        }
    }
    for id in ids_lock.iter().filter(|id| !ids_json.contains(id)) {
        if Some(id.as_str()) == own_id {
            continue;
        }
        if let Some(lock) = try_claim_lock(dir, id) {
            remove_record_files(dir, id, lock);
        }
    }
    out.sort_by_key(|o| o.record.started);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "ishell-restore-{tag}-{}-{}",
            std::process::id(),
            unix_now().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn ssh(name: &str, tmux: Option<&str>) -> TabRecord {
        TabRecord {
            title: name.into(),
            target: TabTarget::Ssh {
                name: name.into(),
                host: "10.0.0.1".into(),
                port: 22,
                username: "u".into(),
                tmux: tmux.map(str::to_string),
            },
        }
    }

    /// 认领，直到拿到东西或超时（2 秒）。
    ///
    /// 「锁该已经释放了」不等于「此刻一定抢得到」：同一进程里别的测试在起子进程（本机终端测试走
    /// portable-pty，fork 之后要先关一圈文件描述符才 exec），子进程在 fork 到 exec 之间短暂地共享着
    /// 我们的锁文件描述——这是 flock 的语义，生产里也一样（只是那时持锁的 iShell 本来就活着）。
    /// 否定方向的断言（活着的、已被认领的记录绝不能被认领）不用它：短暂的持有者只会让认领失败，
    /// 不会让它成功，所以那些断言照旧严格。
    fn claim_eventually(dir: &Path) -> Vec<Orphan> {
        for _ in 0..100 {
            let got = claim_orphans_in(dir, None);
            if !got.is_empty() {
                return got;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Vec::new()
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    /// 门禁：活着的进程的记录绝不能被认领——否则同时开两个 iShell，后开的那个会把前一个的
    /// 标签当成「崩溃遗留」再开一遍。这里用同一进程里另开一个文件描述去抢锁，等价于另一个进程。
    #[test]
    fn a_live_record_is_never_claimed() {
        let dir = tmp_dir("live");
        let mut live = LiveRecord::create_in(&dir).unwrap();
        live.update(vec![ssh("a", None)]).unwrap();
        assert!(
            claim_orphans_in(&dir, None).is_empty(),
            "活着的记录被当成了无主记录"
        );
        live.finish();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 门禁：进程没走 `finish` 就没了（崩溃）→ 锁随之释放 → 下次启动认领得到，内容原样。
    #[test]
    fn a_record_left_by_a_dead_process_is_claimed_with_its_tabs() {
        let dir = tmp_dir("dead");
        let tabs = vec![
            TabRecord {
                title: "本机".into(),
                target: TabTarget::Local,
            },
            ssh("db", Some("ishell-0123abcd")),
        ];
        {
            let mut live = LiveRecord::create_in(&dir).unwrap();
            live.update(tabs.clone()).unwrap();
            // 模拟崩溃：不调 finish，直接丢掉（文件留下，锁被释放）
            drop(live);
        }
        let orphans = claim_eventually(&dir);
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].record.tabs, tabs);
        assert_eq!(orphans[0].record.pid, std::process::id());
        for o in orphans {
            o.discard();
        }
        assert!(listing(&dir).is_empty(), "discard 后应一个文件不剩：{:?}", listing(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 门禁：正常退出不留任何东西，下次启动不弹框。
    #[test]
    fn a_clean_exit_leaves_nothing_to_restore() {
        let dir = tmp_dir("clean");
        let mut live = LiveRecord::create_in(&dir).unwrap();
        live.update(vec![ssh("a", None)]).unwrap();
        live.finish();
        assert!(claim_orphans_in(&dir, None).is_empty());
        assert!(listing(&dir).is_empty(), "{:?}", listing(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 门禁：两个同时启动的实例不能都认领同一份无主记录（否则标签被开两遍）。
    /// 第一个认领者在用户决定之前一直攥着锁。
    #[test]
    fn an_orphan_is_claimed_by_only_one_instance() {
        let dir = tmp_dir("once");
        {
            let mut live = LiveRecord::create_in(&dir).unwrap();
            live.update(vec![ssh("a", None)]).unwrap();
            drop(live);
        }
        let first = claim_eventually(&dir);
        assert_eq!(first.len(), 1);
        assert!(
            claim_orphans_in(&dir, None).is_empty(),
            "第二个实例又认领了同一份记录"
        );
        // 第一个认领者没处理就退出了（锁释放）→ 下次还能被认领，不会丢
        drop(first);
        let again = claim_eventually(&dir);
        assert_eq!(again.len(), 1);
        for o in again {
            o.discard();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 门禁：一个标签都没开（还没开，或者全关了）就崩溃，记录照样在——下次启动要拿它的 pid 和
    /// 启动时刻去 crash.log 里找那次的错误告诉用户。少了它，第一帧就崩的那种（ISHELL_CRASH_TEST
    /// 正是）下次启动一声不吭。
    #[test]
    fn a_run_without_tabs_still_leaves_its_record() {
        let dir = tmp_dir("empty");
        {
            let live = LiveRecord::create_in(&dir).unwrap();
            drop(live); // 还没开标签就崩了
        }
        let orphans = claim_eventually(&dir);
        assert_eq!(orphans.len(), 1);
        assert!(orphans[0].record.tabs.is_empty());
        assert_eq!(orphans[0].record.pid, std::process::id());
        for o in orphans {
            o.discard();
        }
        {
            let mut live = LiveRecord::create_in(&dir).unwrap();
            assert!(!live.update(Vec::new()).unwrap(), "建的时候已经写过空列表");
            assert!(live.update(vec![ssh("a", None)]).unwrap());
            assert!(!live.update(vec![ssh("a", None)]).unwrap(), "没变化不该重写");
            assert!(live.update(Vec::new()).unwrap(), "标签全关了也要写");
            drop(live); // 全关之后崩了
        }
        let orphans = claim_eventually(&dir);
        assert_eq!(orphans.len(), 1);
        assert!(orphans[0].record.tabs.is_empty());
        for o in orphans {
            o.discard();
        }
        assert!(listing(&dir).is_empty(), "{:?}", listing(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 只剩锁、没有 json（建锁后写第一版前就没了）：静默清掉。
    #[test]
    fn a_lock_without_a_record_is_cleaned_up_silently() {
        let dir = tmp_dir("lockonly");
        crate::crash::create_private_dir(&dir);
        drop(create_locked(&dir, "88-1").unwrap());
        for _ in 0..100 {
            assert!(claim_orphans_in(&dir, None).is_empty());
            if listing(&dir).is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(listing(&dir).is_empty(), "{:?}", listing(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 门禁：锁文件以正式名字出现时已经锁上。在「文件刚建好、还没上锁」那一刻插一次别的实例的
    /// 扫描：若此时文件已经顶着正式名字，扫描会把它当残骸删掉，本进程随后锁住的是一个没有名字的
    /// 文件，等 json 写出来，这份活着的记录就被认领了。
    #[test]
    fn the_lock_file_appears_already_locked() {
        let dir = tmp_dir("atomic");
        crate::crash::create_private_dir(&dir);
        let id = "77-1";
        let lock = create_locked_with(&dir, id, || {
            assert!(claim_orphans_in(&dir, None).is_empty());
        })
        .unwrap();
        assert_eq!(listing(&dir), vec![format!("{id}.lock")], "临时名不该留下");
        let rec = RunRecord {
            pid: 77,
            version: "t".into(),
            started: 1,
            tabs: vec![ssh("a", None)],
        };
        std::fs::write(json_path(&dir, id), serde_json::to_string(&rec).unwrap()).unwrap();
        assert!(
            claim_orphans_in(&dir, None).is_empty(),
            "主人还活着的记录被认领了"
        );
        drop(lock);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 建锁改名前崩溃留下的临时锁文件：够旧的清掉，刚建的（别的实例正在建）不碰。
    #[test]
    fn a_stale_half_created_lock_is_removed_but_a_fresh_one_is_kept() {
        let dir = tmp_dir("newlock");
        crate::crash::create_private_dir(&dir);
        let fresh = dir.join(format!("1-1{NEW_LOCK_SUFFIX}"));
        let stale = dir.join(format!("2-2{NEW_LOCK_SUFFIX}"));
        std::fs::write(&fresh, "").unwrap();
        let f = std::fs::File::options().write(true).create(true).truncate(false).open(&stale).unwrap();
        f.set_modified(std::time::SystemTime::now() - STALE_NEW_LOCK * 2).unwrap();
        drop(f);
        assert!(claim_orphans_in(&dir, None).is_empty());
        assert_eq!(listing(&dir), vec![format!("1-1{NEW_LOCK_SUFFIX}")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 读不懂的记录（例如写坏的文件）直接清掉，不拦启动、不弹框。自己那份永远跳过。
    #[test]
    fn unreadable_records_are_dropped_and_the_own_record_is_skipped() {
        let dir = tmp_dir("junk");
        let mut live = LiveRecord::create_in(&dir).unwrap();
        live.update(vec![ssh("a", None)]).unwrap();
        std::fs::write(dir.join("999-1.json"), "{not json").unwrap();
        assert!(claim_orphans_in(&dir, Some(live.id())).is_empty());
        assert_eq!(
            listing(&dir),
            vec![format!("{}.json", live.id()), format!("{}.lock", live.id())]
        );
        live.finish();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 记录里绝不能出现凭据：字段就这几个。把序列化结果钉住，有人往 `TabTarget` 里加了密码字段会在这里显形。
    #[test]
    fn the_record_format_carries_names_only() {
        let json = serde_json::to_string(&ssh("db", Some("ishell-0123abcd"))).unwrap();
        assert_eq!(
            json,
            r#"{"title":"db","kind":"ssh","name":"db","host":"10.0.0.1","port":22,"username":"u","tmux":"ishell-0123abcd"}"#
        );
        let local = serde_json::to_string(&TabRecord {
            title: "本机".into(),
            target: TabTarget::Local,
        })
        .unwrap();
        assert_eq!(local, r#"{"title":"本机","kind":"local"}"#);
    }
}
