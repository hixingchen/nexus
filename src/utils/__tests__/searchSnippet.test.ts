import { test } from 'node:test';
import assert from 'node:assert/strict';
import { splitSnippet } from '../searchSnippet.ts';

test('无查询词时原样一段', () => {
  assert.deepEqual(splitSnippet('foo bar', ''), [{ text: 'foo bar', hit: false }]);
});

test('多处命中：每一处都高亮且分段文本拼回原串', () => {
  // 审计回归：旧实现从第 2 处起下标错位（"foo bar foo baz foo" 会把 " ba" 标成命中）
  const parts = splitSnippet('foo bar foo baz foo', 'foo');
  assert.deepEqual(parts, [
    { text: 'foo', hit: true },
    { text: ' bar ', hit: false },
    { text: 'foo', hit: true },
    { text: ' baz ', hit: false },
    { text: 'foo', hit: true },
  ]);
  assert.equal(parts.map((p) => p.text).join(''), 'foo bar foo baz foo');
  assert.equal(parts.filter((p) => p.hit).length, 3);
});

test('大小写不敏感，但保留原文大小写', () => {
  const parts = splitSnippet('Foo bar FOO', 'foo');
  assert.deepEqual(parts, [
    { text: 'Foo', hit: true },
    { text: ' bar ', hit: false },
    { text: 'FOO', hit: true },
  ]);
});

test('查询词含正则元字符按字面量匹配', () => {
  assert.deepEqual(splitSnippet('a.b a.b', '.'), [
    { text: 'a', hit: false },
    { text: '.', hit: true },
    { text: 'b a', hit: false },
    { text: '.', hit: true },
    { text: 'b', hit: false },
  ]);
});

test('未命中时单段返回、不丢字符', () => {
  assert.deepEqual(splitSnippet('hello world', 'xyz'), [{ text: 'hello world', hit: false }]);
});
