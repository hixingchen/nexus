import { test } from 'node:test';
import assert from 'node:assert/strict';

import {
  useEditorStore,
  selectMdPreviewOnActiveTab,
  loadAndOpenFile,
  locateFile,
  saveActiveFile,
  commitReloadedContent,
  flushPendingEdits,
  setPendingEditSource,
  clearPendingEditSource,
  unsavedDraftCount,
} from '../editor.ts';
import type { FileTab } from '../../types/editor.ts';

/**
 * 编辑器 store 的草稿/未保存状态机。
 *
 * 这组用例集中在**一处失败模式**上：内容读旧了。它会同时毁掉两个方向——
 * 保存时把旧内容写进磁盘（丢用户的编辑），关窗判定时看不见未保存的改动（丢草稿）。
 * 尤其是 PERF-13 引入的"大文档合帧"：编辑在 200ms 窗口里还没写回 store 时，
 * 任何按旧值读取的路径都是数据丢失。
 *
 * 本文件能跑是因为 `test/ts-hooks.mjs` 给 Node 补了无扩展名 import 的解析
 * （见 package.json 的 test 脚本）。
 */

let seq = 0;
/** 每个用例用独立 id，避免共享的模块级 Map（baselines/drafts）互相干扰 */
function freshTab(path: string): FileTab {
  seq += 1;
  return { id: `t${seq}`, name: path.split('/').pop() ?? path, path };
}

/**
 * 重置 store 的可变状态。模块级的 baselines/drafts 不在这里清——它们按 tab id 索引，
 * 而每个用例的 id 都不同（freshTab），不会互相干扰；会跨用例串的是 store 里的
 * tabs/activeTabId/dirtyIds（`updateDraft` 按活动标签判定，残留的活动标签会让断言错位）。
 */
function resetStore(): void {
  useEditorStore.setState({ tabs: [], activeTabId: null, fileContent: null, dirtyIds: [], locate: null });
}

function openTab(path: string, content: string): FileTab {
  const tab = freshTab(path);
  useEditorStore.getState().openTab(tab, content);
  return tab;
}

test('新打开的标签内容即基线：没有未保存改动', () => {
  resetStore();
  openTab('/p/a.ts', 'const a = 1;\n');
  assert.equal(useEditorStore.getState().dirtyIds.length, 0);
  assert.equal(unsavedDraftCount(), 0);
});

test('编辑后标记未保存，且内容回写到 fileContent（活动标签）', () => {
  resetStore();
  const tab = openTab('/p/b.ts', 'x');
  useEditorStore.getState().updateDraft('x1');
  const st = useEditorStore.getState();
  assert.equal(st.fileContent, 'x1');
  assert.deepEqual(st.dirtyIds, [tab.id]);
});

test('改回原内容即不再算未保存（与基线比较，不是"改过就一直脏"）', () => {
  resetStore();
  const tab = openTab('/p/c.ts', 'abc');
  useEditorStore.getState().updateDraft('abcd');
  assert.deepEqual(useEditorStore.getState().dirtyIds, [tab.id]);
  useEditorStore.getState().updateDraft('abc');
  assert.deepEqual(useEditorStore.getState().dirtyIds, [], '回到基线内容应清掉未保存标记');
});

test('CRLF 归一化后与基线一致 → 不算未保存（Windows 文件撤销回原样不该显示已改）', () => {
  resetStore();
  const tab = openTab('/p/d.ts', 'a\nb');
  useEditorStore.getState().updateDraft('a\r\nb');
  assert.deepEqual(useEditorStore.getState().dirtyIds, [], `CRLF 与 LF 应视为同一内容：${tab.id}`);
});

// ── 文档内嵌预览的分流 ──────────────────────────────────────────

test('PDF / DOCX / .doc 在 hex 分支之前分流到各自查看器，且都是只读', async () => {
  resetStore();
  await loadAndOpenFile('/p/manual.pdf', 'manual.pdf');
  await loadAndOpenFile('/p/report.DOCX', 'report.DOCX');
  await loadAndOpenFile('/p/legacy.doc', 'legacy.doc');

  const tabs = useEditorStore.getState().tabs;
  const pdf = tabs.find(t => t.path === '/p/manual.pdf');
  const docx = tabs.find(t => t.path === '/p/report.DOCX');
  const doc = tabs.find(t => t.path === '/p/legacy.doc');

  assert.equal(pdf?.viewerType, 'pdf', 'PDF 不能落进 hex 分支');
  assert.equal(docx?.viewerType, 'docx', '扩展名大小写不影响分流');
  assert.equal(doc?.viewerType, 'doc-fallback', '.doc 只给兜底说明页');
  for (const tab of [pdf, docx, doc]) {
    assert.equal(tab?.readonly, true, `${tab?.name} 必须是只读`);
  }
  // 内容由查看器自管理：store 里不能是二进制嗅探后的文本/空占位之外的东西
  assert.equal(useEditorStore.getState().fileContent, '');
});

// ── 甲-①：无改动时 Ctrl+S 不写盘 ──────────────────────────────

test('没有未保存改动时 Ctrl+S 直接返回，不去写盘（甲-①）', async () => {
  resetStore();
  openTab('/p/clean.ts', 'const a = 1;\n');
  // 干净标签：必须在不触碰 IPC 的情况下返回 true。
  // 若哪天有人把这道跳过删了，这个测试会因为"没有 Tauri 环境却去调 invoke"而失败——
  // 它守的正是"打开文件 → 别的工具改了它 → 按 Ctrl+S 却弹冲突"那个困惑。
  assert.equal(await saveActiveFile(), true, '干净标签应直接返回成功');
  assert.deepEqual(useEditorStore.getState().dirtyIds, [], '不该因此产生未保存标记');
});

// ── 甲-②：重新加载的落地不变量 ────────────────────────────────

test('重载后必须是「干净 + 新内容 + 新会话」（用户实测抓到过：重载后标签仍是未保存）', () => {
  resetStore();
  const tab = openTab('/p/reload.ts', 'V1');
  useEditorStore.getState().updateDraft('V1-改过的东西'); // 模拟：重载前有未保存改动
  assert.deepEqual(useEditorStore.getState().dirtyIds, [tab.id], '前提：重载前是脏的');
  const seqBefore = useEditorStore.getState().fileOpenSeq[tab.path] ?? 0;

  commitReloadedContent(tab.id, 'V2');

  const st = useEditorStore.getState();
  assert.deepEqual(st.dirtyIds, [], '重载后不能还挂着未保存标记（那正是用户看到圆点的原因）');
  assert.equal(st.fileContent, 'V2', '内容槽要换成磁盘上的新内容');
  assert.ok(st.fileOpenSeq[tab.path] > seqBefore, '要换会话序号：编辑器据此重建并清撤销历史');

  // 编辑器随后的"回声"（重建/同步那一拍会把同样的内容再报一次）不该把它重新标脏
  useEditorStore.getState().updateDraft('V2');
  assert.deepEqual(useEditorStore.getState().dirtyIds, [], '重载后编辑器自己的回声不该重新标脏');
});

test('重载会丢掉未保存改动（这就是它必须是显式动作、且提示里要说"请先复制"的原因）', () => {
  resetStore();
  const tab = openTab('/p/reload2.ts', 'V1');
  useEditorStore.getState().updateDraft('未保存的新内容');
  commitReloadedContent(tab.id, 'V2');
  useEditorStore.getState().updateDraft('V2'); // 回声
  // 回不到"未保存的新内容"——草稿已在提交时清掉（撤销历史也随之清空，见会话序号）
  assert.equal(useEditorStore.getState().fileContent, 'V2');
});

// ── PERF-13：未合帧编辑（大文档）的结算契约 ────────────────────

test('未合帧的编辑必须先被结算，关窗守卫才数得到它（否则"改一下立刻关窗"丢编辑）', () => {
  resetStore();
  const tab = openTab('/p/big.ts', 'A'.repeat(10));
  // 模拟大文档路径：编辑器登记了"取最新内容"的入口，但还没写回 store
  setPendingEditSource(tab.id, () => 'A'.repeat(10) + 'B');
  assert.deepEqual(useEditorStore.getState().dirtyIds, [], '登记本身不该改状态（还没结算）');

  assert.equal(unsavedDraftCount(), 1, '关窗判定必须先结算再计数');
  assert.deepEqual(useEditorStore.getState().dirtyIds, [tab.id]);
  assert.equal(useEditorStore.getState().fileContent, 'A'.repeat(10) + 'B', '内容要落到 store');
  clearPendingEditSource();
});

test('结算按登记的 tabId 落库，不认当时的活动标签（切走后再结算不会串标签）', () => {
  resetStore();
  const tabA = openTab('/p/one.ts', 'one');
  setPendingEditSource(tabA.id, () => 'one-edited');
  // 用户切到另一个标签：此刻 activeTabId 已不是 tabA
  const tabB = openTab('/p/two.ts', 'two');
  assert.equal(useEditorStore.getState().activeTabId, tabB.id);

  flushPendingEdits();

  const st = useEditorStore.getState();
  assert.deepEqual(st.dirtyIds, [tabA.id], `改动必须记在 tabA 名下，实际：${JSON.stringify(st.dirtyIds)}`);
  assert.equal(st.fileContent, 'two', 'tabB 的内容不得被 tabA 的编辑覆盖');
});

test('没有待结算内容时结算与计数都是 no-op（登记槽为空）', () => {
  resetStore();
  openTab('/p/e.ts', 'e');
  clearPendingEditSource();
  const before = useEditorStore.getState().dirtyIds.length;
  flushPendingEdits();
  assert.equal(useEditorStore.getState().dirtyIds.length, before);
  assert.equal(unsavedDraftCount(), before);
});

test('端口保留后，take 返回 null 就不会重复结算（同一份内容只落库一次）', () => {
  resetStore();
  const tab = openTab('/p/f.ts', 'f');
  let calls = 0;
  let pending: string | null = 'f-edited';
  setPendingEditSource(tab.id, () => {
    calls += 1;
    const t = pending;
    pending = null;
    return t;
  });

  flushPendingEdits();
  flushPendingEdits();
  // 端口保留（P0 修复）：第二次 flush 仍会问一次 take，但拿不到内容 → no-op，不会重复记改动
  assert.equal(calls, 2, '端口不再被第一次 flush 吃掉');
  assert.equal(useEditorStore.getState().fileContent, 'f-edited');

  // 再改回基线内容：未保存标记按基线比较自动清掉
  useEditorStore.getState().updateDraft('f');
  assert.deepEqual(useEditorStore.getState().dirtyIds, []);
  clearPendingEditSource();
});

/**
 * P0（2026-12-15 全量审计）：大文档合帧编辑的端口在第一次 flush 之后不得作废。
 *
 * `setPendingEditSource` 全仓只在 CodeViewer 挂载 effect 里调用一次；旧实现 `take()` 取到
 * 内容后没有把端口放回，之后的 200ms 合帧定时器对空槽 no-op —— 第二次起的编辑永远进不了
 * store（Ctrl+S 用旧内容覆盖磁盘）。这里钉住「两次编辑 → 两次 flush → 两次都落库」。
 */
test('连续两次编辑、两次 flush 都要落库（端口在第一次成功后仍有效）', () => {
  resetStore();
  const tab = openTab('/p/big2.ts', 'BASE');
  let pending: string | null = null;
  setPendingEditSource(tab.id, () => {
    const t = pending;
    pending = null;
    return t;
  });

  pending = 'EDIT-1';
  flushPendingEdits();
  assert.equal(useEditorStore.getState().fileContent, 'EDIT-1', '第一次编辑落库');

  pending = 'EDIT-2';
  flushPendingEdits();
  assert.equal(useEditorStore.getState().fileContent, 'EDIT-2', '第二次编辑也必须落库（端口被吃掉时这里仍是 EDIT-1）');
  assert.equal(unsavedDraftCount(), 1);

  // 注销（编辑器销毁）之后不得再落库
  clearPendingEditSource();
  pending = 'EDIT-3';
  flushPendingEdits();
  assert.equal(useEditorStore.getState().fileContent, 'EDIT-2', '注销后的残留内容不得再进 store');
});

test('取到的内容是空串也照常落库（清空文件的编辑不能被当成"没有待结算内容"）', () => {
  resetStore();
  const tab = openTab('/p/g.ts', 'g');
  setPendingEditSource(tab.id, () => '');
  flushPendingEdits();
  const st = useEditorStore.getState();
  assert.equal(st.fileContent, '');
  assert.deepEqual(st.dirtyIds, [tab.id], '清空文件同样是未保存改动');
  clearPendingEditSource();
});

/**
 * P0-6：**空结算不得销毁端口**。
 *
 * 症状是静默丢内容，且三个出口同时失效。编辑器挂载那一拍 `pendingStateRef` 必然是 null，
 * 紧随其后的同步 effect 就会调一次 `flushPendingEdits()`（切 Markdown 预览同理）——
 * 那次空结算若把端口吃掉，之后**再没有任何代码重新登记**：大文档（>256KB，走合帧路径）
 * 的编辑从此拿不回来，`dirtyIds` 恒不含该标签 ⇒ Ctrl+S 静默无效且提示"成功"、
 * 标签不显示未保存圆点、关窗不弹确认直接丢弃。
 */
test('空结算不销毁端口：其后的编辑仍能被结算落库（P0-6）', () => {
  resetStore();
  const tab = openTab('/p/big-empty.ts', 'A'.repeat(10));
  // 编辑器挂载时登记的端口：此刻还没有任何未合帧内容
  let pending: string | null = null;
  setPendingEditSource(tab.id, () => {
    const t = pending;
    pending = null;
    return t;
  });

  // 挂载那一拍的同步 effect（无内容可物化）
  assert.equal(unsavedDraftCount(), 0, '空结算不该凭空造出未保存改动');

  // 用户在合帧窗口里敲了一个字，还没写回 store
  pending = 'A'.repeat(10) + 'B';
  assert.equal(unsavedDraftCount(), 1, '端口被空结算吃掉的话这里数到 0 → 关窗直接丢编辑');
  assert.deepEqual(useEditorStore.getState().dirtyIds, [tab.id]);
  assert.equal(useEditorStore.getState().fileContent, 'A'.repeat(10) + 'B', '内容必须落到 store');

  // 取到内容之后端口才作废：再模拟一次新的未合帧编辑需要重新登记（编辑器只会登记一次，
  // 但这里顺手钉住"取过就不再重复取"的语义没有被放回去的端口破坏）
  assert.equal(pending, null, '内容已被取走');
  clearPendingEditSource();
});

/**
 * 打开请求信号（`openRequestSeq`）：日志面板靠它判断"用户刚请求看了某个文件"。
 *
 * 守的是一个具体症状——点文件树里**当前已经打开的那个文件**时，活动标签 id 保持不变
 * （`setActiveTabId` 设的是同一个值），拿它当信号的那段逻辑就完全不动作，
 * 表现为"日志面板要点别的文件才收"（用户报的就是这个）。信号因此改成数请求次数。
 */
test('重开当前已激活的文件也算一次打开请求（活动标签 id 没变，但请求发生了）', async () => {
  resetStore();
  const tab = openTab('/p/again.ts', 'x');
  useEditorStore.getState().setActiveTabId(tab.id);
  const before = useEditorStore.getState().openRequestSeq;

  // 读盘在测试进程里必然失败（没有 Tauri IPC），但信号在函数入口就递增了；
  // 断言紧跟在调用之后 = 断言"递增发生在任何 await 之前"
  const p = loadAndOpenFile(tab.path, tab.name);
  assert.equal(useEditorStore.getState().openRequestSeq, before + 1);
  await p.catch(() => {});
});

test('jar 条目也算打开请求：信号必须挂在提前返回之前', async () => {
  resetStore();
  const before = useEditorStore.getState().openRequestSeq;

  const p = loadAndOpenFile('jar://D:/p/app.jar!/a/B.class', 'B.class');
  assert.equal(useEditorStore.getState().openRequestSeq, before + 1);
  await p.catch(() => {});
});

/**
 * Markdown 的默认视图与"按标签各记"。
 *
 * 守的是两件事：
 * 1. **默认是渲染预览**（用户明确要求的默认行为：md 绝大多数是拿来读的）；
 * 2. 视图模式**不属于别的文件**——原实现是一个全局布尔，用户把某个 md 切成源码后，
 *    之后打开的每个 md 都跟着变源码，"默认预览"于是只在第一次点开时成立。
 *    这里第 3、5 两条断言就是钉这个的。
 */
test('md 默认走渲染预览，且视图模式按标签各记（不被别的文件带跑）', () => {
  resetStore();

  const a = openTab('/p/doc-a.md', '# A');
  assert.equal(selectMdPreviewOnActiveTab(useEditorStore.getState()), true, '刚打开的 md 应当默认预览');

  // 切成源码（用户要改内容）
  useEditorStore.getState().toggleMdPreview();
  assert.equal(selectMdPreviewOnActiveTab(useEditorStore.getState()), false);

  // 打开**另一个** md：不受上一个文件影响，仍是默认预览
  const b = openTab('/p/doc-b.md', '# B');
  assert.equal(
    selectMdPreviewOnActiveTab(useEditorStore.getState()),
    true,
    '另一个文件被上一个文件的切换带跑了——视图模式必须按标签各记',
  );

  // 切回 a：它自己那份"源码"记着
  useEditorStore.getState().setActiveTabId(a.id);
  assert.equal(selectMdPreviewOnActiveTab(useEditorStore.getState()), false);

  // 再切回 b：它的预览模式也还在
  useEditorStore.getState().setActiveTabId(b.id);
  assert.equal(selectMdPreviewOnActiveTab(useEditorStore.getState()), true);
});

/**
 * 搜索结果定位：md 必须切到源码模式，否则 locate 没人消费。
 *
 * 守的是一次实测到的缺口：md 默认打开渲染预览，而"滚到第 N 行 + 高亮命中词"只有
 * CodeViewer 能做；预览没有行锚点 → locate 请求被静默丢弃（点了搜索结果，文件停在
 * 第一屏）。这组用例走"标签已打开 + 内容已缓存"的路径，不需要 IPC。
 */
test('locateFile：md 标签切到源码模式，并写入 locate 请求', async () => {
  resetStore();
  const tab = openTab('/p/doc.md', '# A\n\nneedle here');
  assert.equal(selectMdPreviewOnActiveTab(useEditorStore.getState()), true, '前置：md 默认预览');

  await locateFile(tab.path, tab.name, 3, 'needle');

  const st = useEditorStore.getState();
  assert.equal(
    selectMdPreviewOnActiveTab(st),
    false,
    '定位后该标签应切到源码（预览不挂 CodeViewer，locate 会被丢掉）',
  );
  assert.deepEqual(st.locate, { path: tab.path, line: 3, query: 'needle' });
});

test('locateFile：非 md 标签不动视图模式，只写 locate', async () => {
  resetStore();
  const tab = openTab('/p/x.ts', 'const x = 1;');
  await locateFile(tab.path, tab.name, 1, 'x');
  assert.equal(useEditorStore.getState().tabs[0]?.preview, undefined, '非 md 不该被写入 preview');
  assert.deepEqual(useEditorStore.getState().locate, { path: tab.path, line: 1, query: 'x' });
});

test('非 Markdown 标签的判据恒为 false（预览按钮不显示，切换也不生效）', () => {
  resetStore();
  openTab('/p/code.ts', 'const a = 1;');
  assert.equal(selectMdPreviewOnActiveTab(useEditorStore.getState()), false);

  // 即便切了一次（界面里这个按钮根本不会渲染），判据也不该被带成 true
  useEditorStore.getState().toggleMdPreview();
  assert.equal(selectMdPreviewOnActiveTab(useEditorStore.getState()), false);
});

test('没有活动标签时判据为 false（不抛错）', () => {
  resetStore();
  assert.equal(selectMdPreviewOnActiveTab(useEditorStore.getState()), false);
});

test('关闭标签后清理 fileOpenSeq（按路径的记录不能随历史无界增长）', () => {
  resetStore();
  const tab = openTab('/p/closed.ts', 'x');
  // 直接构造“已打开过”的序号（openTab 是同步测试入口，不走 loadAndOpenFile 的递增）
  useEditorStore.setState({ fileOpenSeq: { [tab.path]: 42 } });
  useEditorStore.getState().closeTab(tab.id);
  assert.equal(useEditorStore.getState().fileOpenSeq[tab.path], undefined, '关闭后必须删除该路径的记录');
});

// ── 重命名后的标签/缓存路径迁移 ──────────────────────────────

test('重命名目录：标签、fileOpenSeq、定位请求一起迁到新前缀', () => {
  resetStore();
  const fileTab = freshTab('/p/src/a.ts');
  const jarTab = {
    ...freshTab('/p/src/app.jar'),
    path: 'jar:///p/src/app.jar!/com/A.class',
    name: 'A.class',
  };
  useEditorStore.setState({
    tabs: [fileTab, jarTab],
    activeTabId: fileTab.id,
    fileOpenSeq: { '/p/src/a.ts': 7, '/p/src/app.jar': 2, '/p/other.ts': 1 },
    locate: { path: '/p/src/a.ts', line: 12, query: 'foo' },
    revealPath: '/p/src/a.ts',
  });

  useEditorStore.getState().remapPaths('/p/src', '/p/lib', true);
  const s = useEditorStore.getState();

  assert.deepEqual(s.tabs.map(t => t.path), [
    '/p/lib/a.ts',
    'jar:///p/lib/app.jar!/com/A.class',
  ]);
  assert.equal(s.tabs[0].id, fileTab.id, 'id 不变：草稿/基线按 id 存');
  assert.equal(s.tabs[0].name, 'a.ts');
  assert.equal(s.tabs[1].name, 'A.class', 'jar 条目名不变');
  assert.deepEqual(s.fileOpenSeq, { '/p/lib/a.ts': 7, '/p/lib/app.jar': 2, '/p/other.ts': 1 });
  assert.deepEqual(s.locate, { path: '/p/lib/a.ts', line: 12, query: 'foo' });
  assert.equal(s.revealPath, '/p/lib/a.ts');
});

test('重命名文件：只迁移命中的标签与序号', () => {
  resetStore();
  const tab = freshTab('/p/a.ts');
  useEditorStore.setState({
    tabs: [tab],
    activeTabId: tab.id,
    fileOpenSeq: { '/p/a.ts': 1 },
    revealPath: null,
  });
  useEditorStore.getState().remapPaths('/p/a.ts', '/p/b.ts', false);
  const s = useEditorStore.getState();
  assert.equal(s.tabs[0].path, '/p/b.ts');
  assert.equal(s.tabs[0].name, 'b.ts');
  assert.deepEqual(s.fileOpenSeq, { '/p/b.ts': 1 });
});
