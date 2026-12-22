/**
 * 文件树实时刷新：目录订阅注册表（纯逻辑，不依赖 Tauri，便于测试）。
 *
 * 监听目录集合 = 所有已订阅目录的并集（树根 + 已展开子目录）。订阅 / 退订后把并集
 * 同步给后端 `set_tree_watch_dirs`；后端只对当前集合做 **非递归** notify 监听，
 * 事件只带「哪些已监听目录发生了变化」，这里按归一化 key 找订阅者回调。
 *
 * 收起目录 / 卸载树 = 退订 → 下一次同步会把该目录从监听集合里去掉（后端立即 unwatch），
 * 所以不展开的目录不会被监听，也不会因为它们的内部变化做无谓刷新。
 */

export interface TreeDirsChangedEvent {
  /** 发生直接子项变化的已监听目录（归一化 key：normalizeTreeDirKey） */
  dirs: string[];
  /** true = 后端事件过载/遇到未知路径：刷新所有已订阅目录 */
  resync: boolean;
}

export interface TreeWatchDeps {
  /** 把当前需要监听的目录集合交给后端（替换式） */
  setDirs: (paths: string[]) => Promise<unknown>;
  /** 订阅后端事件；resolve 为取消订阅函数 */
  listen: (handler: (event: TreeDirsChangedEvent) => void) => Promise<() => void>;
  /** 上报低频错误（实时刷新是增强能力，失败不能打断文件树本身的展开 / 刷新） */
  onError?: (op: string, err: unknown) => void;
}

/** 与 Rust `normalized_dir_key` 同口径：\→/、去尾 /、小写（Windows 大小写不敏感） */
export function normalizeTreeDirKey(path: string): string {
  return path.trim().replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase();
}

export interface TreeWatchRegistry {
  /** 订阅一个目录（树根 / 已展开子目录）的变化；返回幂等的退订函数 */
  subscribe: (path: string, onChange: () => void) => () => void;
  /** 当前已订阅的目录数（测试 / 诊断用） */
  readonly size: number;
}

export function createTreeWatchRegistry(deps: TreeWatchDeps): TreeWatchRegistry {
  const entries = new Map<string, { path: string; listeners: Set<() => void> }>();
  let listening: Promise<void> | null = null;
  let lastKey: string | null = null;
  let queued = false;
  let chain: Promise<void> = Promise.resolve();

  const ensureListening = () => {
    if (listening) return;
    listening = deps.listen((event) => {
      if (event.resync) {
        for (const entry of [...entries.values()]) {
          for (const cb of [...entry.listeners]) cb();
        }
        return;
      }
      for (const dir of event.dirs ?? []) {
        const entry = entries.get(normalizeTreeDirKey(dir));
        if (!entry) continue;
        for (const cb of [...entry.listeners]) cb();
      }
    }).then(() => undefined, (err) => {
      // 订阅失败：下次有新的订阅时重试（不能把 listening 永久卡在 rejected 状态）
      listening = null;
      deps.onError?.('订阅文件树变化事件失败', err);
    });
  };

  const scheduleSync = () => {
    if (queued) return;
    queued = true;
    chain = chain.then(async () => {
      queued = false;
      // 在真正执行时再取当前集合并集：排队期间发生的订阅/退订不会丢
      const paths = [...entries.values()].map((e) => e.path);
      const key = paths.map(normalizeTreeDirKey).sort().join('\n');
      if (key === lastKey) return;
      const prev = lastKey;
      lastKey = key;
      try {
        await deps.setDirs(paths);
      } catch (err) {
        lastKey = prev; // 同步失败：下次集合适配时重试，不假装已同步
        deps.onError?.('更新文件树监听目录失败', err);
      }
    });
  };

  const subscribe = (path: string, onChange: () => void): (() => void) => {
    const key = normalizeTreeDirKey(path);
    let entry = entries.get(key);
    if (!entry) {
      entry = { path, listeners: new Set() };
      entries.set(key, entry);
    }
    entry.listeners.add(onChange);
    ensureListening();
    scheduleSync();
    let active = true;
    return () => {
      if (!active) return;
      active = false;
      const cur = entries.get(key);
      if (!cur) return;
      cur.listeners.delete(onChange);
      if (cur.listeners.size === 0) {
        entries.delete(key);
        scheduleSync();
      }
    };
  };

  return {
    subscribe,
    get size() {
      return entries.size;
    },
  };
}
