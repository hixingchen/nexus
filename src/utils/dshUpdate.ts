/**
 * AI 引擎（dsh）更新提示的纯判定。
 *
 * 与 Nexus 本体更新（utils/updateNotice.ts）分开：那条链路查 GitHub release，
 * 这条查 npm registry 上 `@deepseek-ai/dsh` 的最新版，由后端 `ai_check_update`
 * 比对（dsh 发的全是 rc/alpha，版本比较必须走语义化规则）。
 */

/** 自动检查间隔：同一会话里面板反复开关不重复联网；应用每次启动仍会查一次 */
export const DSH_UPDATE_CHECK_TTL_MS = 24 * 60 * 60 * 1000;

/**
 * 当前应当提示的版本号；不提示返回 null。
 *
 * 跳过按**版本号精确匹配**：跳过了 v0.1.5-rc.1，下一版 rc.2 发布时仍会提示——
 * 否则一次跳过等于永久静默。
 */
export function dshUpdateVersionToShow(
  latest: string | null | undefined,
  outdated: boolean,
  skippedVersion: string | null | undefined,
): string | null {
  if (!outdated || !latest) return null;
  if (skippedVersion && skippedVersion.trim() === latest.trim()) return null;
  return latest;
}

/** 展示用版本号：后端/npm 给的是 `0.1.5-rc.2` 这种裸版本，统一补一个 `v` */
export function formatDshVersion(version: string): string {
  return /^[vV]/.test(version) ? version : `v${version}`;
}

/** 距上次成功检查是否已超过 TTL（从未查过也算过期）。 */
export function isDshUpdateCheckStale(
  checkedAt: number | null | undefined,
  now: number,
  ttl: number = DSH_UPDATE_CHECK_TTL_MS,
): boolean {
  if (checkedAt == null || !Number.isFinite(checkedAt) || checkedAt <= 0) return true;
  return now - checkedAt >= ttl;
}
