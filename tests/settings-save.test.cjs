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

function fillTariff(f, tariff) {
  const start = source.indexOf('  const tf = op.tariff || {};');
  const end = source.indexOf('  resetPlanPlannerValues();', start);
  f.ctx.op = { tariff };
  vm.runInContext(source.slice(start, end).replace('const tf =', 'var tf ='), f.ctx);
}

test('spot percentages roundtrip as fractions without currency conversion or changing other tariff fields', async () => {
  const f = fixture();
  await f.ctx.saveSettings();
  const tariff = { ...f.stored().policy.optimizer.tariff,
    preset: 'custom', import_markup_spot_share: 0.0511, export_markup_spot_share: 0.072,
    hourly_grid_share: 0.09, hourly_grid_eur: Array(24).fill(0.03),
    vat_on_export: true, custom: 'preserved' };
  f.ctx.CFG.policy.optimizer.tariff = structuredClone(tariff);
  fillTariff(f, tariff);
  assert.equal(f.fields.get('cfg_tariff_import_share').value, 5.11);
  assert.ok(Math.abs(f.fields.get('cfg_tariff_export_share').value - 7.2) < 1e-12);
  await f.ctx.saveSettings();
  const saved = f.stored().policy.optimizer.tariff;
  assert.ok(Math.abs(saved.import_markup_spot_share - tariff.import_markup_spot_share) < 1e-15);
  assert.ok(Math.abs(saved.export_markup_spot_share - tariff.export_markup_spot_share) < 1e-15);
  assert.deepEqual({ ...saved, import_markup_spot_share: 0, export_markup_spot_share: 0 },
    { ...tariff, import_markup_spot_share: 0, export_markup_spot_share: 0 });
  f.fields.get('cfg_tariff_import_share').value = '-5';
  f.fields.get('cfg_tariff_export_share').value = '0';
  await f.ctx.saveSettings();
  assert.equal(f.stored().policy.optimizer.tariff.import_markup_spot_share, -0.05);
  assert.equal(f.stored().policy.optimizer.tariff.export_markup_spot_share, 0);
});

test('old tariff defaults percentages to zero', () => {
  const f = fixture();
  fillTariff(f, {});
  assert.equal(f.fields.get('cfg_tariff_import_share').value, 0);
  assert.equal(f.fields.get('cfg_tariff_export_share').value, 0);
});

for (const value of ['Infinity', 'NaN', 'not a number']) {
  test(`invalid spot percentage ${value} does not save`, async () => {
    const f = fixture();
    f.fields.get('cfg_tariff_export_share').value = value;
    await f.ctx.saveSettings();
    assert.equal(f.calls.filter(c => c.url === 'putConfig').length, 0);
    assert.ok(f.messages.some(([, text]) => text.includes('finite percentage')));
  });
}

test('country presets populate both percentage fields and preserve existing default shares', () => {
  const f = fixture();
  f.ctx.updateKrHints = f.ctx.updateDkRow = () => {};
  for (const field of f.fields.values()) field.dataset = {};
  const start = source.indexOf('const TARIFF_PRESETS =');
  const end = source.indexOf('// Keep what was typed for the planner', start);
  vm.runInContext(source.slice(start, end), f.ctx);
  for (const [preset, share] of [['se', 5], ['dk', 0], ['fi', 0]]) {
    const field = f.fields.get('cfg_tariff_preset');
    field.value = preset;
    field.selectedOptions = [{ text: preset }];
    f.ctx.CFG.policy.optimizer.tariff = { import_markup_spot_share: 0.12, export_markup_spot_share: 0.34 };
    f.fields.get('cfg_tariff_export_share').value = 34;
    f.ctx.applyTariffPreset();
    assert.equal(f.fields.get('cfg_tariff_import_share').value, share);
    assert.equal(f.fields.get('cfg_tariff_export_share').value, 0);
    assert.equal(f.ctx.CFG.policy.optimizer.tariff.import_markup_spot_share, share / 100);
    assert.equal(f.ctx.CFG.policy.optimizer.tariff.export_markup_spot_share, 0);
  }
});

test('browser-reported invalid numeric input does not save', async () => {
  const f = fixture();
  f.fields.get('cfg_tariff_import_share').validity = { badInput: true };
  await f.ctx.saveSettings();
  assert.equal(f.calls.filter(c => c.url === 'putConfig').length, 0);
});
