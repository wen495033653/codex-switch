import assert from 'node:assert/strict';
import test from 'node:test';
import { isResetDismissed, resetNoticeExpiry, resetSchedule } from '../renderer/src/utils/resetNotice.js';

function t(text, values) {
  return text.replace(/\{(\w+)\}/g, (_, key) => values[key]);
}

test('a dismissed reset stays hidden across source changes until a newer post arrives', () => {
  const dismissed = { time: '2026-12-29T00:58:05Z', url: 'https://example.com/post/1' };
  const updated = { time: '2026-12-29T00:58:06Z', url: dismissed.url, deadline: '2026-12-30T02:00:00Z' };
  assert.equal(isResetDismissed(updated, null), false);
  assert.equal(isResetDismissed(updated, dismissed), true);
  assert.equal(isResetDismissed({ time: '2026-12-29T08:58:05+08:00' }, dismissed), true);
  assert.equal(isResetDismissed({ time: '2026-12-28T23:03:00Z' }, dismissed), true);
  assert.equal(isResetDismissed({ time: '2026-12-30T08:00:00Z', url: 'https://example.com/post/2' }, dismissed), false);
});

test('an announcement expires at the reset deadline or after two missed checks', () => {
  const checkedAt = '2026-12-28T23:55:00Z';
  const deadline = '2026-12-29T00:00:00Z';
  assert.equal(resetNoticeExpiry({ checkedAt, upcoming: null }), 0);
  assert.equal(resetNoticeExpiry({ checkedAt, upcoming: { deadline } }), Date.parse(deadline));
  const later = { windowEnd: '2026-12-30T08:00:00Z' };
  assert.equal(resetNoticeExpiry({ checkedAt, upcoming: later }), Date.parse(checkedAt) + 600000);
});

test('the account notice keeps the original precision and displays Beijing dates', () => {
  const deadline = '2026-12-28T23:30:00Z';
  assert.equal(resetSchedule({ deadline, timing: 'by' }, t), '预计 12-29 07:30 前');
  assert.equal(resetSchedule({ deadline, timing: 'around' }, t), '预计 12-29 07:30 左右');
  assert.equal(resetSchedule({ deadline, timing: 'at' }, t), '预计 12-29 07:30');
  const day = { windowStart: '2026-12-29T08:00:00Z', windowEnd: '2026-12-30T08:00:00Z' };
  assert.equal(resetSchedule(day, t), '预计 12-29 16:00 至 12-30 16:00');
  assert.equal(resetSchedule({}, t), '具体时间待定');
});
