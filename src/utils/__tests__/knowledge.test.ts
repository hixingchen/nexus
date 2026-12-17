import { test } from 'node:test';
import assert from 'node:assert/strict';

import {
  isKnowledgeStale,
  KNOWLEDGE_VERIFY_STALE_DAYS,
  KNOWLEDGE_TITLE_MAX,
  KNOWLEDGE_CONTENT_MAX,
} from '../knowledge.ts';

const NOW = Date.parse('2026-12-17T00:00:00Z');

test('刚核实的条目不算待核实；接近阈值（29 天 23 小时）仍不算', () => {
  assert.equal(isKnowledgeStale('2026-12-16 00:00:00', NOW), false);
  assert.equal(isKnowledgeStale('2026-11-17 00:00:01', NOW), false);
});

test('满 30 天（与后端 VERIFY_STALE_DAYS 一致）就标待核实', () => {
  assert.equal(isKnowledgeStale('2026-11-17 00:00:00', NOW), true);
  assert.equal(isKnowledgeStale('2020-01-01 00:00:00', NOW), true);
  assert.equal(KNOWLEDGE_VERIFY_STALE_DAYS, 30);
});

test('空串 / 非法格式按待核实（宁可不信任），未来时间不算过期', () => {
  assert.equal(isKnowledgeStale('', NOW), true);
  assert.equal(isKnowledgeStale('not a date', NOW), true);
  assert.equal(isKnowledgeStale('2026-12-18 00:00:00', NOW), false);
});

test('界面输入上限与后端校验一致（标题 120 / 内容 2000）', () => {
  assert.equal(KNOWLEDGE_TITLE_MAX, 120);
  assert.equal(KNOWLEDGE_CONTENT_MAX, 2000);
});
