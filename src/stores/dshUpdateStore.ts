import { create } from 'zustand';
import type { DshVersionInfo, RuntimeSource } from '../services/aiService';
import { LAYOUT_KEYS, flushLayoutWrites, saveLayout } from './layoutStore';
import { dshUpdateVersionToShow } from '../utils/dshUpdate';

/**
 * AI 引擎（dsh）更新状态（面板红点 / 顶部横幅 / 检查更新弹窗共用）。
 *
 * 为什么放在全局 store 而不是 AiPanel 的局部 state：
 * - 红点要挂在项目服务区的 AI 开关上——面板收起时也得显示；
 * - 结果要跨启动展示（先渲染上次查到的状态，再等本次后台检查刷新），否则每次
 *   启动都会先"消失一下"再出现，用户会以为是通知抖动。
 *
 * 持久化键见 `LAYOUT_KEYS.dshUpdate*`；`reset_layout` 不清它们（用户偏好 + 缓存，
 * 不是面板几何）。
 */
export interface DshUpdateState {
  latest: string | null;
  current: string | null;
  outdated: boolean;
  checkedAt: number | null;
  skippedVersion: string | null;
  /** 当前生效运行时来源；null = 还没检查过/运行时未准备 */
  source: RuntimeSource | null;
  /** 应用一次检查结果并落库；dsh 未安装时清空旧提示 */
  setResult: (info: DshVersionInfo, checkedAt: number) => void;
  /** 从布局 KV 恢复上次结果（先于网络检查渲染，避免红点闪烁） */
  hydrate: (values: Record<string, string>) => void;
  /** 用户点「跳过此版本」：持久化，只对这一版生效 */
  skip: (version: string) => void;
  /** 升级成功：立即撤掉提示（不等下一次联网检查） */
  clearOutdated: () => void;
}

const trimmed = (v: string | undefined): string | null => {
  const s = (v ?? '').trim();
  return s ? s : null;
};

export const useDshUpdateStore = create<DshUpdateState>((set, get) => ({
  latest: null,
  current: null,
  outdated: false,
  checkedAt: null,
  skippedVersion: null,
  source: null,

  setResult: (info, checkedAt) => {
    if (!info.dsh_found) {
      // 运行时都没装：没有可升级对象。不写 checkedAt——装好后下一次打开面板会立刻重查。
      set({ latest: null, current: null, outdated: false, checkedAt: null, source: null });
      saveLayout({
        [LAYOUT_KEYS.dshUpdateLatest]: '',
        [LAYOUT_KEYS.dshUpdateCurrent]: '',
        [LAYOUT_KEYS.dshUpdateOutdated]: '0',
        [LAYOUT_KEYS.dshUpdateSource]: '',
        [LAYOUT_KEYS.dshUpdateCheckedAt]: '',
      });
      return;
    }
    const latest = trimmed(info.latest ?? undefined);
    const current = trimmed(info.current ?? undefined);
    const outdated = info.outdated && !!latest;
    set({ latest, current, outdated, checkedAt, source: info.source });
    saveLayout({
      [LAYOUT_KEYS.dshUpdateLatest]: latest ?? '',
      [LAYOUT_KEYS.dshUpdateCurrent]: current ?? '',
      [LAYOUT_KEYS.dshUpdateOutdated]: outdated ? '1' : '0',
      [LAYOUT_KEYS.dshUpdateSource]: info.source ?? '',
      [LAYOUT_KEYS.dshUpdateCheckedAt]: String(checkedAt),
    });
  },

  hydrate: (values) => {
    const latest = trimmed(values[LAYOUT_KEYS.dshUpdateLatest]);
    const checkedAtRaw = Number(values[LAYOUT_KEYS.dshUpdateCheckedAt]);
    const checkedAt = Number.isFinite(checkedAtRaw) && checkedAtRaw > 0 ? checkedAtRaw : null;
    const sourceRaw = trimmed(values[LAYOUT_KEYS.dshUpdateSource]);
    const source: RuntimeSource | null =
      sourceRaw === 'manual' || sourceRaw === 'private' ? sourceRaw : null;
    set({
      latest,
      current: trimmed(values[LAYOUT_KEYS.dshUpdateCurrent]),
      // 没有版本号就不可能提示，避免脏数据让红点常亮
      outdated: values[LAYOUT_KEYS.dshUpdateOutdated] === '1' && !!latest,
      checkedAt,
      skippedVersion: trimmed(values[LAYOUT_KEYS.dshUpdateSkippedVersion]),
      source,
    });
  },

  skip: (version) => {
    set({ skippedVersion: version });
    saveLayout({ [LAYOUT_KEYS.dshUpdateSkippedVersion]: version });
    // 用户明确点了跳过：立刻落库，别让 500ms 防抖窗口内的退出把它丢掉
    void flushLayoutWrites();
  },

  clearOutdated: () => {
    const { latest } = get();
    if (!latest) return;
    const at = Date.now();
    set({ outdated: false, current: latest, checkedAt: at });
    saveLayout({
      [LAYOUT_KEYS.dshUpdateCurrent]: latest,
      [LAYOUT_KEYS.dshUpdateOutdated]: '0',
      [LAYOUT_KEYS.dshUpdateCheckedAt]: String(at),
    });
  },
}));

/** 红点/横幅展示的版本号（跳过该版本后为 null） */
export const selectDshUpdateVersion = (s: DshUpdateState): string | null =>
  dshUpdateVersionToShow(s.latest, s.outdated, s.skippedVersion);
