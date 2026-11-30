import { useEffect, useRef } from 'react';
import { aiService } from '../services/aiService';
import { useAiStore } from '../stores/aiStore';
import { useDshUpdateStore } from '../stores/dshUpdateStore';
import { useLayoutStore } from '../stores/layoutStore';
import { isDshUpdateCheckStale } from '../utils/dshUpdate';

/**
 * AI 引擎（dsh）更新提示：静默检查 + 红点 + 面板内横幅（A+B 方案）。
 *
 * 与 `useUpdateNotice`（Nexus 本体，查 GitHub release）是两条独立链路：
 * 这里查 npm 上 `@deepseek-ai/dsh` 的最新版。规则：
 * - **每次启动查一次**（缓存可能已被用户在别处升级掉）；
 * - 同一会话里面板反复打开，只在超过 24h TTL 后重查；
 * - 安装/升级刚结束时补查一次；
 * - 失败一律静默（离线/镜像不通是常态，不能因此打扰；手动点按钮仍能看到错误）。
 */
let started = false;
let hydrated = false;
let inflight: Promise<void> | null = null;

function runCheck(): Promise<void> {
  if (inflight) return inflight;
  // 运行时正在被改写：此刻探测会得到半成品状态
  if (useAiStore.getState().installing) return Promise.resolve();
  inflight = (async () => {
    try {
      const info = await aiService.checkUpdate();
      useDshUpdateStore.getState().setResult(info, Date.now());
    } catch (e) {
      console.warn('dsh 更新自动检查失败（不影响使用）:', e);
    } finally {
      inflight = null;
    }
  })();
  return inflight;
}

export function useDshUpdateNotice(): void {
  const panelOpen = useAiStore((s) => s.panelOpen);
  const installing = useAiStore((s) => s.installing);
  const prevInstalling = useRef(installing);

  // 启动：恢复上次结果（先渲染）→ 无条件后台查一次（校验缓存是否过时）
  useEffect(() => {
    if (started) return;
    started = true;
    void (async () => {
      try {
        const values = await useLayoutStore.getState().ensureLoaded();
        useDshUpdateStore.getState().hydrate(values);
      } catch (e) {
        console.warn('读取 dsh 更新缓存失败（不影响使用）:', e);
      } finally {
        hydrated = true;
      }
      await runCheck();
    })();
  }, []);

  // 面板重新打开：缓存超过 TTL 才重查（避免每次开关面板都联网）
  useEffect(() => {
    if (!panelOpen || !hydrated) return;
    if (!isDshUpdateCheckStale(useDshUpdateStore.getState().checkedAt, Date.now())) return;
    void runCheck();
  }, [panelOpen]);

  // 安装/升级结束（true → false）：补查一次，让红点/横幅立刻反映新版本
  useEffect(() => {
    const was = prevInstalling.current;
    prevInstalling.current = installing;
    if (was && !installing) void runCheck();
  }, [installing]);
}
