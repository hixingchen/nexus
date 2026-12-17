import type { RunningService } from '../services/service';
import type { AiSessionEntry, AiSessionStatus } from './aiSessionEntries';

/** 项目卡片「运行中」徽标的汇总（按 project_id 聚合） */
export interface ProjectRunningSummary {
  /** 运行中的服务数（含开机启动器拉起的） */
  count: number;
  /** 是否含开机启动器拉起的服务（RunningService.source === 'boot'） */
  fromBoot: boolean;
}

/**
 * 按项目汇总运行中的服务（项目卡片「运行中」徽标 / 左缘绿条）。
 *
 * 输入必须是 `runningStore.running`（后端 `get_running` 的结果）：它已把**开机启动器**
 * 拉起的服务并入（`source: 'boot'`，只要进程活着就并入、不以 runner 心跳为门槛）——
 * 项目卡片的运行态因此天然覆盖「开机自启」的项目。**不要只筛 source==='local'**，
 * 那会把开机自启拉起的项目显示成未运行。
 */
export function summarizeProjectRunning(
  running: readonly Pick<RunningService, 'project_id' | 'source'>[],
): Map<string, ProjectRunningSummary> {
  const map = new Map<string, ProjectRunningSummary>();
  for (const r of running) {
    const cur = map.get(r.project_id) ?? { count: 0, fromBoot: false };
    cur.count += 1;
    if (r.source === 'boot') cur.fromBoot = true;
    map.set(r.project_id, cur);
  }
  return map;
}

/**
 * 项目 id → AI 状态（undefined = 没开 AI）。
 *
 * 与「切换 AI 会话」下拉同一份 `buildAiSessionEntries` 的结果——
 * 卡片上的机器人图标和下拉列表不会各说各话（running/starting/error/stopped 同口径）。
 */
export function mapAiStatusByProjectId(
  entries: readonly Pick<AiSessionEntry, 'id' | 'status'>[],
): Map<string, AiSessionStatus> {
  return new Map(entries.map((e) => [e.id, e.status]));
}
