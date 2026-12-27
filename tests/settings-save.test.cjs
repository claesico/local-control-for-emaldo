// Run with: node --test tests/settings-save.test.cjs
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../app/src/web/app.js'), 'utf8');
const save = source.slice(source.indexOf('async function saveSettings()'),
  source.indexOf('// Country presets,'));

function fixture() {
  const fields = new Map();
  // All fields touched by the production save path, including optional ones.
  for (const match of save.matchAll(/(?:\$|n|b|moneyEur)\("([^"]+)"/g)) {
    fields.set(match[1], { value: '', checked: false, textContent: '' });
  }
  fields.get('cfg_phasebal_map').value = '1,2,3';
  fields.get('cfg_opt_max').value = '80';
  fields.get('cfg_solar_mppts').value = '1,2';
  const calls = [];
  const messages = [];
  let stored = {
    policy: { mode: 'optimize', optimizer: {
      planner: 'dp', planner_settings: { dp: { custom: 42 } },
    } },
    unrelated: { preserved: true },
  };
  const clone = (x) => JSON.parse(JSON.stringify(x));
  const ctx = vm.createContext({
    CFG: clone(stored), ROLE: 'driver', DEFAULT_BRAND: 'LCE', EUR_SETTINGS: [],
    OCPP: {}, $: (id) => fields.get(id),
    moneyEur: (id, fallback) => parseFloat(fields.get(id).value) || fallback,
    readSolarStrings: () => [{ name: 'roof', panels: 10, panel_wp: 400 }],
    call: async (url, body) => {
      calls.push({ url, body: clone(body ?? null) });
      return { ok: true, status: 200, j: clone(stored) };
    },
    putConfig: async (body) => {
      stored = clone(body);
      calls.push({ url: 'putConfig', body: clone(body) });
      return { ok: true, j: clone(stored) };
    },
  });
  for (const name of ['msg', 'setBrand', 'setFlowStyle', 'setFlowUnit', 'setTheme',
    'setShowSavings', 'refreshSavings', 'renderOcpp', 'fillSettingsFields', 'loadStatus']) {
    ctx[name] = () => {};
  }
  ctx.msg = (...args) => messages.push(args);
  vm.runInContext(save, ctx);
  return { ctx, fields, calls, messages, stored: () => clone(stored) };
}

test('Max charge to SOC saves, reads back, and leaves all other settings unchanged', async () => {
  const f = fixture();
  await f.ctx.saveSettings();
  const before = f.stored();
  f.calls.length = 0;
  f.fields.get('cfg_opt_max').value = '90';
  await f.ctx.saveSettings();
  const expected = structuredClone(before);
  expected.policy.optimizer.max_soc_percent = 90;
  assert.deepEqual(f.stored(), expected);
  assert.equal(f.ctx.CFG.policy.optimizer.max_soc_percent, 90);
  assert.deepEqual(f.stored().policy.optimizer.planner_settings, { dp: { custom: 42 } });
  assert.equal(f.stored().policy.optimizer.planner, 'dp');
  assert.ok(f.messages.some(([id, text]) => id === 'cfg_msg' && text === 'saved'));
  assert.equal(f.calls.filter((c) => c.url === 'putConfig').length, 1);
});

for (const [button, message] of [['save-solar', 'solar_msg'], ['save-evcfg', 'evcfg_msg']]) {
  test(`${button} runs its production handler through config and OCPP saves`, async () => {
    const f = fixture();
    f.fields.get('cfg_solar_enabled').value = 'true';
    f.fields.get('cfg_ev_present').checked = true;
    f.fields.get('cfg_ocpp_on').checked = true;
    f.fields.get('cfg_ocpp_a').value = '12';
    f.fields.get('cfg_ocpp_metered').checked = false;
    const start = source.indexOf(`$("${button}").addEventListener("click", async () => {`);
    assert.ok(start >= 0);
    const body = source.slice(source.indexOf('{', start) + 1, source.indexOf('\n  });', start));
    vm.runInContext(`async function clickSave() {${body}\n}`, f.ctx);
    await f.ctx.clickSave();
    assert.equal(f.stored().solar.enabled, true);
    assert.equal(f.stored().solar.strings[0].panels, 10);
    assert.equal(f.stored().hardware.ev_enabled, true);
    const ocpp = f.calls.find((c) => c.url === '/api/v1/ocpp');
    assert.equal(ocpp.body.settings.enabled, true);
    assert.equal(ocpp.body.settings.max_current_a, 12);
    assert.equal(ocpp.body.settings.in_grid_meter, false);
    assert.equal(f.calls.filter((c) => c.url === 'putConfig').length, 1);
    assert.ok(body.includes(message));
  });
}
