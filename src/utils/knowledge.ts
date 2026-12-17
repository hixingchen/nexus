/**
 * 知识库前端用的常量与「待核实」判定。
 *
 * 后端 `core::knowledge` 是同一套口径（`VERIFY_STALE_DAYS` / `MAX_TITLE_CHARS` /
 * `MAX_CONTENT_CHARS`）；这里是界面侧的镜像：`last_verified_at` 超过阈值 → 标「待核实」，
 * 输入框 `maxLength` 与字符计数也用同一组上限，避免用户写超了才被保存报错。
 */

/** 与后端 `core::knowledge::VERIFY_STALE_DAYS` 一致（30 天） */
export const KNOWLEDGE_VERIFY_STALE_DAYS = 30;
/** 与后端 `MAX_TITLE_CHARS` 一致 */
export const KNOWLEDGE_TITLE_MAX = 120;
/** 与后端 `MAX_CONTENT_CHARS` 一致 */
export const KNOWLEDGE_CONTENT_MAX = 2000;

const DAY_MS = 24 * 60 * 60 * 1000;

/**
 * `last_verified_at`（UTC `YYYY-MM-DD HH:MM:SS`）是否已超期未核实。
 *
 * 空串 / 非法格式按「待核实」处理（宁可不信任）；未来时间（时钟偏差）不算过期。
 * `now` 可注入，便于测试。
 */
export function isKnowledgeStale(lastVerifiedAt: string, now: number = Date.now()): boolean {
  const s = (lastVerifiedAt ?? '').trim();
  if (!s) return true;
  const t = Date.parse(`${s.replace(' ', 'T')}Z`);
  if (Number.isNaN(t)) return true;
  return now - t >= KNOWLEDGE_VERIFY_STALE_DAYS * DAY_MS;
}
