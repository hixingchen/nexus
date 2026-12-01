import { invoke } from '@tauri-apps/api/core';

/**
 * AI 规则（全局、数据库管理）。
 *
 * 数据库是唯一事实源；启动 dsh 会话前由后端同步到 `$DSH_HOME/AGENTS.md` 的管理块，
 * 块外内容（用户自有全局规则）原样保留。
 */
export interface AiRulesView {
  content: string;
  /** AI 自动追加经验规则时是否免确认（仍记历史，可回滚） */
  auto_optimize: boolean;
  updated_at: string;
  /** 运行时同步目标（~/.dsh/AGENTS.md）；定位不到时为 null */
  effective_path: string | null;
  last_synced_at: string;
  /** 空串 = 最近一次同步成功；否则是失败原因（设置页必须展示） */
  last_sync_error: string;
}

export interface AiRulesHistoryItem {
  id: number;
  reason: string;
  /** default | user | ai | restore */
  source: string;
  created_at: string;
  preview: string;
}

/** 单个历史版本的全文（设置页「查看」用，Markdown 预览）。 */
export interface AiRulesHistoryDetail {
  id: number;
  reason: string;
  source: string;
  created_at: string;
  content: string;
}

export const aiRulesService = {
  get: () => invoke<AiRulesView>('get_ai_rules'),
  save: (content: string, reason?: string) =>
    invoke<AiRulesView>('save_ai_rules', { content, reason }),
  setAutoOptimize: (enabled: boolean) =>
    invoke<AiRulesView>('set_ai_rules_auto_optimize', { enabled }),
  reset: () => invoke<AiRulesView>('reset_ai_rules'),
  history: (limit = 30) =>
    invoke<AiRulesHistoryItem[]>('list_ai_rules_history', { limit }),
  historyItem: (id: number) =>
    invoke<AiRulesHistoryDetail>('get_ai_rules_history_item', { id }),
  restore: (id: number) => invoke<AiRulesView>('restore_ai_rules', { id }),
};
