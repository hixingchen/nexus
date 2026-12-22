import { listen } from '@tauri-apps/api/event';
import { setTreeWatchDirs } from './system';
import { reportError } from '../utils/error';
import {
  createTreeWatchRegistry,
  type TreeDirsChangedEvent,
  type TreeWatchRegistry,
} from '../utils/treeWatch';

/**
 * 文件树的目录监听（Tauri 侧接线）。
 *
 * `utils/treeWatch.ts` 是纯逻辑注册表；这里把后端的 `set_tree_watch_dirs` 与
 * `tree-dir-changed` 事件接进去。监听只在文件树展开期间存在（FileTree 挂载 / 子目录
 * 展开时订阅，收起 / 卸载时退订）。
 */
const registry = createTreeWatchRegistry({
  setDirs: (paths) => setTreeWatchDirs(paths),
  listen: (handler) =>
    listen<TreeDirsChangedEvent>('tree-dir-changed', (event) => handler(event.payload)),
  onError: (op, err) => reportError(op, err, { silent: true, variant: 'warning' }),
});

/** 订阅目录的直接子项变化；返回幂等的退订函数。 */
export const subscribeTreeDir: TreeWatchRegistry['subscribe'] = registry.subscribe;
