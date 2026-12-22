//! 文件树「实时刷新」：只监听**当前展开的目录**（非递归）。
//!
//! 为什么不递归监听项目根：`target`、`node_modules`、`.git` 这类目录在构建 / 安装时会在
//! 极短时间内产生海量事件。即使用防抖合并，Windows 的 `ReadDirectoryChangesW` 还要为整棵
//! 子树维护变更缓冲，一个构建目录就能把缓冲打满（事件静默丢失），CPU / 内存都被无关目录
//! 拖累。所以这里只注册用户**实际展开**的目录（`RecursiveMode::NonRecursive`）：
//! - 未展开的目录不监听；展开时首帧照常 `list_directory` 拉一次；
//! - 前端每次把「当前挂载的树根 + 已展开子目录」的并集传进 [`TreeWatcher::set_dirs`]，
//!   diff 后立刻 unwatch 被移除的目录（收起目录 = 停止它的监听）；
//! - 事件按目录归并、防抖后只发 `{ dirs, resync }`，前端只重列命中的目录；事件过载或
//!   遇到未知路径时 `resync=true`，让前端重列全部已订阅目录，不会静默丢更新。

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const EVENT_BUFFER: usize = 1024;
const DEBOUNCE: Duration = Duration::from_millis(160);
const MAX_WAIT: Duration = Duration::from_millis(600);
const POLL_SLICE: Duration = Duration::from_millis(80);

/// 文件树监听的变更事件（emit 给前端）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TreeDirsChanged {
    /// 发生直接子项变化的已监听目录（归一化 key，见 [`normalized_dir_key`]）。
    pub dirs: Vec<String>,
    /// true = 事件过载/未知路径：前端应刷新**所有**已订阅目录。
    pub resync: bool,
}

pub type TreeChangeSink = Arc<dyn Fn(TreeDirsChanged) + Send + Sync + 'static>;

/// 归一化目录 key（前后端同一口径）：`\`→`/`、去尾 `/`、小写（Windows 大小写不敏感）。
pub fn normalized_dir_key(path: &str) -> String {
    path.trim().replace('\\', "/").trim_end_matches('/').to_lowercase()
}

struct Inner {
    watcher: Option<RecommendedWatcher>,
    watched: Arc<Mutex<HashMap<String, PathBuf>>>,
    sink: Arc<Mutex<Option<TreeChangeSink>>>,
    stop_tx: Option<Sender<()>>,
    listener: Option<JoinHandle<()>>,
}

/// 目录树监听器：一个 notify watcher 同时看多个**非递归**目录。
pub struct TreeWatcher {
    inner: Mutex<Inner>,
}

impl Default for TreeWatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl TreeWatcher {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                watcher: None,
                watched: Arc::new(Mutex::new(HashMap::new())),
                sink: Arc::new(Mutex::new(None)),
                stop_tx: None,
                listener: None,
            }),
        }
    }

    /// 用 `paths` 替换当前监听的目录集合（只保留真实存在的目录）。
    ///
    /// `sink` 在事件 flush 时被调用（生产 = `app.emit`，测试 = channel）。
    /// 返回实际在监听的目录数。
    pub fn set_dirs(&self, paths: &[String], sink: TreeChangeSink) -> Result<usize, String> {
        let mut desired: HashMap<String, PathBuf> = HashMap::new();
        for raw in paths {
            let p = Path::new(raw);
            if !p.is_dir() {
                continue;
            }
            desired.entry(normalized_dir_key(raw)).or_insert_with(|| p.to_path_buf());
        }
        let mut inner = self.inner.lock().map_err(|e| format!("TreeWatcher 锁获取失败: {}", e))?;
        if let Ok(mut slot) = inner.sink.lock() {
            *slot = Some(sink);
        }
        if desired.is_empty() {
            stop_listener(&mut inner);
            return Ok(0);
        }
        if inner.watcher.is_none() {
            start_listener(&mut inner)?;
        }
        let old: HashMap<String, PathBuf> = inner
            .watched
            .lock()
            .map_err(|e| format!("TreeWatcher watched 锁获取失败: {}", e))?
            .clone();

        let watched_shared = Arc::clone(&inner.watched);
        let w = inner.watcher.as_mut().ok_or("TreeWatcher 未初始化")?;
        for (key, path) in &old {
            if !desired.contains_key(key) {
                if let Err(e) = w.unwatch(path) {
                    log::warn!("[nexus] 文件树取消监听失败 {}: {}", path.display(), e);
                }
            }
        }
        let mut next: HashMap<String, PathBuf> = HashMap::new();
        for (key, path) in &desired {
            // 同一个目录（归一化 key 相同）：复用已有 watch，不重复注册
            next.insert(key.clone(), old.get(key).cloned().unwrap_or_else(|| path.clone()));
        }
        // 先把新映射发布出去，再 watch 新增目录：notify 可能在 watch() 返回前就投递事件
        // （实测 Windows 上注册子目录后会马上收到一条 Modify(sub)）；若映射还是旧的，
        // 这条事件会被归到父目录 → 刷新错对象，真正变化的目录反而不刷新。
        *watched_shared
            .lock()
            .map_err(|e| format!("TreeWatcher watched 锁获取失败: {}", e))? = next.clone();
        let mut failed: Vec<String> = Vec::new();
        for (key, path) in &desired {
            if old.contains_key(key) {
                continue;
            }
            match w.watch(path, RecursiveMode::NonRecursive) {
                Ok(()) => {}
                Err(e) => {
                    log::warn!("[nexus] 文件树监听失败 {}: {}", path.display(), e);
                    failed.push(key.clone());
                }
            }
        }
        if !failed.is_empty() {
            let mut map = watched_shared
                .lock()
                .map_err(|e| format!("TreeWatcher watched 锁获取失败: {}", e))?;
            for key in failed {
                map.remove(&key);
            }
        }
        let count = watched_shared
            .lock()
            .map_err(|e| format!("TreeWatcher watched 锁获取失败: {}", e))?
            .len();
        Ok(count)
    }

    /// 停止监听并回收线程（应用退出时调用；幂等）。
    pub fn stop_all(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            stop_listener(&mut inner);
        }
    }
}

impl Drop for TreeWatcher {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn start_listener(inner: &mut Inner) -> Result<(), String> {
    let (event_tx, event_rx) = mpsc::sync_channel::<notify::Result<Event>>(EVENT_BUFFER);
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let dropped = Arc::new(AtomicUsize::new(0));
    let dropped_cb = Arc::clone(&dropped);
    // 同 file_watcher：同步通道满时不能阻塞 notify 的回调线程（否则 watch/unwatch 会被卡住）
    let watcher = notify::recommended_watcher(move |res| {
        if event_tx.try_send(res).is_err() {
            dropped_cb.fetch_add(1, Ordering::Relaxed);
        }
    })
    .map_err(|e| format!("创建文件树监听器失败: {}", e))?;
    // 先不 watch 任何路径：紧随其后的 set_dirs 会逐个注册（失败只跳过该目录）
    let watched = Arc::clone(&inner.watched);
    let sink = Arc::clone(&inner.sink);
    let handle = std::thread::Builder::new()
        .name("nexus-tree-watch".into())
        .spawn(move || listen_loop(event_rx, stop_rx, watched, sink, dropped))
        .map_err(|e| format!("创建文件树监听线程失败: {}", e))?;
    inner.watcher = Some(watcher);
    inner.stop_tx = Some(stop_tx);
    inner.listener = Some(handle);
    Ok(())
}

fn stop_listener(inner: &mut Inner) {
    if let Some(tx) = inner.stop_tx.take() {
        let _ = tx.send(());
    }
    if let Some(handle) = inner.listener.take() {
        let _ = handle.join();
    }
    inner.watcher = None;
    if let Ok(mut w) = inner.watched.lock() {
        w.clear();
    }
}

fn listen_loop(
    event_rx: mpsc::Receiver<notify::Result<Event>>,
    stop_rx: mpsc::Receiver<()>,
    watched: Arc<Mutex<HashMap<String, PathBuf>>>,
    sink: Arc<Mutex<Option<TreeChangeSink>>>,
    dropped: Arc<AtomicUsize>,
) {
    let mut pending: HashSet<String> = HashSet::new();
    let mut resync = false;
    let mut first_pending: Option<Instant> = None;
    let mut last_event = Instant::now();

    loop {
        if stop_rx.try_recv().is_ok() {
            break;
        }
        // 有积压时用短超时及时 flush；空闲时多睡一会省 CPU
        let wait = if pending.is_empty() && !resync { Duration::from_millis(200) } else { POLL_SLICE };
        match event_rx.recv_timeout(wait) {
            Ok(Ok(event)) => {
                if stop_rx.try_recv().is_ok() {
                    break;
                }
                last_event = Instant::now();
                let map = watched.lock().ok().map(|w| w.keys().cloned().collect::<Vec<_>>());
                let Some(map) = map else {
                    resync = true;
                    if first_pending.is_none() {
                        first_pending = Some(last_event);
                    }
                    continue;
                };
                if !map.is_empty() {
                    let known: HashSet<&str> = map.iter().map(String::as_str).collect();
                    for p in &event.paths {
                        let key = normalized_dir_key(&p.to_string_lossy());
                        let mut hit = false;
                        if known.contains(key.as_str()) {
                            pending.insert(key.clone());
                            hit = true;
                        }
                        // 子项变化也要刷新父目录（子目录被删 / 改名 / 元数据变化时，只刷新
                        // 子目录本身是不够的：listDirectory(子) 失败，父列表里的旧行还在）
                        if let Some((parent, _)) = key.rsplit_once('/') {
                            if known.contains(parent) {
                                pending.insert(parent.to_string());
                                hit = true;
                            }
                        }
                        if !hit {
                            resync = true;
                        }
                    }
                    if dropped.swap(0, Ordering::Relaxed) > 0 {
                        resync = true;
                    }
                }
                if (resync || !pending.is_empty()) && first_pending.is_none() {
                    first_pending = Some(last_event);
                }
            }
            Ok(Err(e)) => {
                log::debug!("[nexus] 文件树监听收到错误: {}", e);
                resync = true;
                if first_pending.is_none() {
                    first_pending = Some(Instant::now());
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        let ready = (resync || !pending.is_empty())
            && (last_event.elapsed() >= DEBOUNCE
                || first_pending.is_some_and(|t| t.elapsed() >= MAX_WAIT));
        if ready {
            let mut dirs: Vec<String> = pending.drain().collect();
            dirs.sort();
            let rs = resync;
            resync = false;
            first_pending = None;
            let cb = sink.lock().ok().and_then(|g| g.as_ref().map(Arc::clone));
            if let Some(cb) = cb {
                cb(TreeDirsChanged { dirs, resync: rs });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    fn temp_tree(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nexus-tree-watch-{}-{}", tag, uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("watched").join("sub")).unwrap();
        std::fs::create_dir_all(dir.join("other")).unwrap();
        dir
    }

    fn make_sink() -> (TreeChangeSink, Receiver<TreeDirsChanged>) {
        let (tx, rx) = mpsc::channel::<TreeDirsChanged>();
        let sink: TreeChangeSink = Arc::new(move |ev| {
            let _ = tx.send(ev);
        });
        (sink, rx)
    }

    #[test]
    fn normalized_key_unifies_separators_case_and_trailing_slash() {
        assert_eq!(normalized_dir_key(r"D:\Work\Proj\src\"), "d:/work/proj/src");
        assert_eq!(normalized_dir_key("D:/Work/Proj/src"), "d:/work/proj/src");
        assert_eq!(normalized_dir_key("/a/b//"), "/a/b");
    }

    /// 只监听传入的目录（非递归）：直接子项变化会报告；未监听/未展开的子目录不报告。
    /// 收起（从集合移除）后立刻停止报告；重新加入后恢复。
    #[test]
    fn watches_only_registered_directories_and_stops_after_removal() {
        let root = temp_tree("live");
        let watched = root.join("watched");
        let sub = watched.join("sub");
        let other = root.join("other");
        let w_key = normalized_dir_key(&watched.to_string_lossy());
        let sub_key = normalized_dir_key(&sub.to_string_lossy());
        let other_key = normalized_dir_key(&other.to_string_lossy());

        let watcher = TreeWatcher::new();
        let (sink, rx) = make_sink();
        let watched_arg = vec![watched.to_string_lossy().to_string()];
        assert_eq!(watcher.set_dirs(&watched_arg, Arc::clone(&sink)).unwrap(), 1);
        std::thread::sleep(Duration::from_millis(250));

        // ① 已监听目录的直接子项变化 → 报告这个目录 key
        std::fs::write(watched.join("a.txt"), "a").unwrap();
        let ev = rx.recv_timeout(Duration::from_secs(6)).expect("应收到 watched 的变更事件");
        assert!(ev.dirs.contains(&w_key), "应包含 watched key: {:?}", ev);
        assert!(!ev.resync, "正常事件不该要求 resync: {:?}", ev);

        // ② 未展开的子目录内部变化 → 不报告（非递归）；同时验证未监听的 sibling 不报告
        std::thread::sleep(Duration::from_millis(200));
        while rx.try_recv().is_ok() {}
        std::fs::write(sub.join("b.txt"), "b").unwrap();
        std::fs::write(other.join("c.txt"), "c").unwrap();
        match rx.recv_timeout(Duration::from_millis(900)) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            other => panic!("未展开/未监听的目录变化不应触发事件: {:?}", other),
        }

        // ③ 展开子目录（加入集合）后，它的直接子项变化才报告
        let watched_and_sub = vec![watched.to_string_lossy().to_string(), sub.to_string_lossy().to_string()];
        assert_eq!(watcher.set_dirs(&watched_and_sub, Arc::clone(&sink)).unwrap(), 2);
        std::thread::sleep(Duration::from_millis(250));
        std::fs::write(sub.join("d.txt"), "d").unwrap();
        let ev = rx.recv_timeout(Duration::from_secs(6)).expect("展开后应收到 sub 的变更事件");
        assert!(ev.dirs.contains(&sub_key), "应包含 sub key: {:?}", ev);

        // ④ 全部收起 → 停止监听：之后的变化不再报告
        assert_eq!(watcher.set_dirs(&[], Arc::clone(&sink)).unwrap(), 0);
        std::thread::sleep(Duration::from_millis(200));
        while rx.try_recv().is_ok() {}
        std::fs::write(watched.join("e.txt"), "e").unwrap();
        match rx.recv_timeout(Duration::from_millis(900)) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            other => panic!("取消监听后不应再收到事件: {:?}", other),
        }
        // 没被监听的 other 也不该出现（key 仅用于诊断信息）
        assert!(!other_key.is_empty());

        watcher.stop_all();
        std::fs::remove_dir_all(&root).ok();
    }
}
