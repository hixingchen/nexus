import { test } from 'node:test';
import assert from 'node:assert/strict';
import { capToolLogLines, tailTextLines } from '../toolLogStore.ts';

test('行数上限：保留最新 2000 行', () => {
  const lines = Array.from({ length: 2500 }, (_, i) => `line-${i}`);
  const out = capToolLogLines(lines);
  assert.equal(out.length, 2000);
  assert.equal(out[0], 'line-500');
  assert.equal(out[out.length - 1], 'line-2499');
});

test('字节上限：长行超 2MB 时丢最旧的行（不再可能拼出 16MB 文本）', () => {
  // 300 行 × 10KB = 3MB > 2MB
  const lines = Array.from({ length: 300 }, (_, i) => `${i}:` + 'x'.repeat(10_000));
  const out = capToolLogLines(lines);
  const bytes = out.reduce((n, l) => n + l.length + 1, 0);
  assert.ok(bytes <= 2 * 1024 * 1024, `裁剪后仍超预算: ${bytes}`);
  assert.ok(out.length < 300, '必须丢掉了旧行');
  assert.ok(out[out.length - 1].startsWith('299:'), '最新输出必须保留');
});

test('未超限时原样保留', () => {
  const lines = ['a', 'b', 'c'];
  assert.deepEqual(capToolLogLines(lines), ['a', 'b', 'c']);
});

test('空数组安全', () => {
  assert.deepEqual(capToolLogLines([]), []);
});

test('tailTextLines：未超限时原样拼接，hidden=0', () => {
  assert.deepEqual(tailTextLines(['a', 'b'], 5), { text: 'a\nb', hidden: 0 });
});

test('tailTextLines：超限时只取最后 max 行并报告折叠行数', () => {
  const out = tailTextLines(['l1', 'l2', 'l3', 'l4', 'l5'], 2);
  assert.equal(out.text, 'l4\nl5');
  assert.equal(out.hidden, 3);
});
