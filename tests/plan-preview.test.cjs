// Run with: node --test tests/plan-preview.test.cjs
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../app/src/web/app.js'), 'utf8');
const start = source.indexOf('async function refreshPlanView() {');
const end = source.indexOf('// After the user applies a policy the engine picks it up', start);
assert.ok(start >= 0 && end > start, 'refreshPlanView markers found');
const fnSrc = source.slice(start, end);

function fixture(responses) {
  const pMode = { value: 'optimize:pendulum' };
  const calls = [];
  const timers = [];
  const rendered = [];
  const messages = [];
  let cfgSettings = { option_step_bins: 10 };
  const ctx = vm.createContext({
    $: (id) => (id === 'p_mode' ? pMode : null),
    snap: null,
    CFG: { policy: { optimizer: { planner_settings: {} } } },
    setTimeout: (fn, ms) => { timers.push({ fn, ms }); return timers.length; },
    planOptMode: (opt) => (opt.startsWith('optimize:') ? 'optimize' : opt),
    planOptPlanner: (opt) => (opt.startsWith('optimize:') ? opt.slice('optimize:'.length) : ''),
    appliedPlanner: () => 'dp',
    planSettings: () => ({ ...cfgSettings }),
    resolvePlannerVals: (_id, stored) => ({ option_step_bins: 10, ...(stored || {}) }),
    savedPlannerSettings: () => ({}),
    syncPlanPlannerSettings: () => {},
    planLabel: (id) => (id === 'pendulum' ? 'Pendulum (DP + sleep)' : id),
    renderPlanner: (p) => rendered.push(p),
    setPlanNote: (t) => messages.push(t),
    showPlanMessage: (t) => messages.push(t),
    call: async (url, body) => {
      calls.push({ url, body });
      assert.ok(responses.length > 0, 'unexpected extra preview HTTP call');
      return responses.shift();
    },
  });
  vm.runInContext(`"use strict";\nlet previewPlan = null, previewKey = "", previewInFlight = "", previewBusyRetries = 0;\n${fnSrc}`, ctx);
  return {
    ctx, pMode, calls, timers, rendered, messages,
    setSettings: (s) => { cfgSettings = { ...s }; },
    flushTimers: async () => {
      const batch = timers.splice(0);
      for (const t of batch) t.fn();
      await new Promise((r) => setImmediate(r));
    },
  };
}

test('HTTP 409 busy preview retries only while still selected and never caches greedy under pendulum', async () => {
  const realPlan = { slots: [{ power_w: -800 }], reason: '[pendulum] pendulum dp: ok' };
  const f = fixture([
    { ok: false, status: 409, j: { ok: false, busy: true, error: 'busy' } },
    { ok: true, status: 200, j: { plannable: true, plan: realPlan } },
  ]);
  await f.ctx.refreshPlanView();
  assert.equal(f.calls.length, 1);
  assert.equal(f.timers.length, 1, 'one retry scheduled');
  assert.equal(f.rendered.length, 0, 'nothing drawn from busy response');

  await f.flushTimers();
  assert.equal(f.calls.length, 2, 'retried preview once');
  assert.equal(f.rendered.length, 1);
  assert.equal(f.rendered[0].policy.plan.reason, '[pendulum] pendulum dp: ok');

  // A further status tick serves the cached real Pendulum preview (no new HTTP).
  await f.ctx.refreshPlanView();
  assert.equal(f.calls.length, 2, 'cached real preview reused');
  assert.equal(f.rendered.length, 2);
});

test('stale busy retry is dropped when the user changes model or settings before timer fires', async () => {
  for (const change of ['model', 'settings']) {
    const f = fixture([{ ok: false, status: 409, j: { ok: false, busy: true } }]);
    await f.ctx.refreshPlanView();
    assert.equal(f.timers.length, 1);
    if (change === 'model') f.pMode.value = 'optimize:dp';
    else f.setSettings({ option_step_bins: 5 });
    await f.flushTimers();
    assert.equal(f.calls.length, 1, `no retry after ${change} change`);
    assert.equal(f.rendered.length, 0);
  }
});

test('non-busy HTTP failure still reports failure without retrying forever', async () => {
  const f = fixture([{ ok: false, status: 500, j: { error: 'boom' } }]);
  await f.ctx.refreshPlanView();
  assert.equal(f.timers.length, 0);
  assert.ok(f.messages.some((m) => m.includes('Preview failed: boom')));
});
