const { test } = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const vm = require('node:vm');
const source = readFileSync(require.resolve('./renderer-inject/96-daily-ui.js'), 'utf8');
const context = vm.createContext({});
vm.runInContext(source, context);
const now = 1700000000000;
const query = (data, updated = now) => ({ queryKey: ['rate-limit-status'], state: { data, dataUpdatedAt: updated, status: 'success' }, isActive: () => true });
const usage = { account_id: 'first', rate_limit: {
  primary_window: { limit_window_seconds: 604800, used_percent: 80, reset_at: now / 1000 + 3600 },
  secondary_window: { limit_window_seconds: 18000, used_percent: 12.5, reset_after_seconds: 600 },
} };

test('额度按窗口时长排序；不依赖套餐名或主副窗口的位置', () => {
  const rows = context.dailyUiQuotaReading(query(usage), 'first', now);
  assert.deepEqual(JSON.parse(JSON.stringify(rows)), [
    { seconds: 18000, left: 87.5, reset: now + 600000 },
    { seconds: 604800, left: 20, reset: now + 3600000 },
  ]);
  assert.equal(context.dailyUiQuotaReading(query({ data: usage }), 'first', now)[0].left, 87.5);
});

test('切换账号、图片额度、旧数据、未知或已重置的窗口不展示剩余额度', () => {
  assert.equal(context.dailyUiQuotaReading(query(usage), 'second', now).length, 0);
  assert.equal(context.dailyUiQuotaReading(query(usage, now - 600001), 'first', now).length, 0);
  assert.equal(context.dailyUiQuotaReading({ ...query(usage), queryKey: ['rate-limit-status', 'image-generation'] }, 'first', now).length, 0);
  assert.equal(context.dailyUiQuotaReading(query(usage), 'first', now + 600000).length, 1);
  for (const bad of [-1, 101, null, '4', NaN]) {
    const data = { ...usage, rate_limit: { primary_window: { limit_window_seconds: 18000, used_percent: bad } } };
    assert.equal(context.dailyUiQuotaReading(query(data), 'first', now).length, 0);
  }
});

test('只使用单一活动账号，退出登录或多个工作区重叠时清空', () => {
  const account = (id, active = true) => ({ queryKey: ['accounts', 'optimized', id], isActive: () => active });
  const current = (...rows) => context.dailyUiCurrentAccount({ findAll: () => rows });
  assert.equal(current(account('old', false), account('first')), 'first');
  assert.equal(current(account('old'), account('first')), '');
  assert.equal(current(account('acc-local')), '');
  assert.equal(current(account(null)), '');
});
