// Run with: node --test tests/settings-save.test.cjs
//
// Exercises the production save path — saveSettings, diffLeaves, putConfig,
// fillSettingsFields, applyTariffPreset — against a mock server that applies
// dotted HTTP patches the way the Rust config API does, so a leaf that is
// silently left out of a patch (the omitted preset-share regression) or a
// success shown for a failed save fails here.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../app/src/web/app.js'), 'utf8');
const slice = (from, to) => {
  const a = source.indexOf(from);
  assert.ok(a >= 0, `slice start not found: ${from}`);
  const b = to === undefined ? source.length : source.indexOf(to, a);
  assert.ok(b > a, `slice end not found: ${to}`);
  return source.slice(a, b);
};

const DIFF_PUT_FILL = slice('function diffLeaves(', '// Plan tab: the limits');
const SAVE = slice('const pct100 =', '// Country presets,');
const PRESETS = slice('const TARIFF_PRESETS =', '// Keep what was typed for the planner');
const MONEY = slice('function moneyEur(', '// ---------------------------------------------------------------- saved today');
const WIZARD = slice('const WZ = {', 'function wzShow(') + '\n' + slice('async function wzApply()', 'function wireWizard()');

// A click handler body, extracted the way it is wired in wireDriverSettings().
function clickHandler(button) {
  const start = source.indexOf(`$("${button}").addEventListener("click", async () => {`);
  assert.ok(start >= 0, `handler not found: ${button}`);
  return source.slice(source.indexOf('{', start) + 1, source.indexOf('\n  });', start));
}

const STUBS = ['msg', 'setBrand', 'setFlowStyle', 'setFlowUnit', 'setTheme', 'setShowSavings',
  'refreshSavings', 'renderOcpp', 'loadStatus', 'resetPlanPlannerValues', 'updateDkRow',
  'updateKrHints', 'renderSolarStrings', 'renderEvFuseSummary', 'updateEvTabs',
  'applyOcppUi', 'renderLimitsSummary', 'renderSetupOverview', 'preselectPlan',
  'loadSchedState', 'resetRate', 'openTab', 'wzClose', 'loadConfig', 'updateGridRewardsTab'];

function fixture() {
  const fields = new Map();
  // Any field the form touches comes to life on demand, like the real DOM.
  const field = (id) => {
    if (!fields.has(id)) fields.set(id, { value: '', checked: false, textContent: '', hidden: false, dataset: {}, style: {}, validity: {} });
    return fields.get(id);
  };
  field('wz_area').options = [];  // spread on load ([...$("wz_area").options])
  const calls = [];
  const messages = [];
  let intercept = null;  // (url, body) => a forced response, or falsy
  let stored = {
    policy: { mode: 'optimize', optimizer: {
      planner: 'dp', planner_settings: { dp: { custom: 42 } },
    } },
    unrelated: { preserved: true },
  };
  const clone = (x) => JSON.parse(JSON.stringify(x));
  // The server side of the dotted-key patch: merge each "a.b.c" into the
  // live config, like set_dotted() in web.rs, and apply the server's tariff
  // range check (JSON turns non-finite numbers into null, which is refused).
  const setDotted = (root, key, v) => {
    const keys = key.split('.');
    let o = root;
    for (const k of keys.slice(0, -1)) o = (o[k] = o[k] && typeof o[k] === 'object' ? o[k] : {});
    o[keys[keys.length - 1]] = v;
  };
  const tariffInvalid = (t) => {
    const bounds = { import_markup_eur_kwh: [-5, 5], hourly_extra_eur_kwh: [-5, 5],
      export_fee_eur_kwh: [-5, 5], export_floor_eur_kwh: [-5, 5],
      import_markup_spot_share: [-1, 1], export_markup_spot_share: [-1, 1],
      hourly_grid_share: [-1, 1], vat_rate: [0, 1] };
    return Object.entries(bounds).some(([k, [lo, hi]]) => {
      if (!(k in t)) return false;
      return typeof t[k] !== 'number' || !Number.isFinite(t[k]) || t[k] < lo || t[k] > hi;
    }) || (t.hourly_grid_eur || []).some((v) => typeof v !== 'number' || !Number.isFinite(v) || Math.abs(v) > 5);
  };
  const ctx = vm.createContext({
    CFG: clone(stored), ROLE: 'driver', DEFAULT_BRAND: 'LCE', EUR_SETTINGS: [],
    EMALDO_ENABLED: false,
    OCPP: {}, FX: {}, snap: null, OWNERS: null, sellFromCfg: null,
    SCHED: { active: false, repeat: false, manual: false }, RECOMMENDED: 'dp',
    $: field,
    readSolarStrings: () => [{ name: 'roof', panels: 10, panel_wp: 400 }],
    // Mock server: GET returns the stored document, a POST applies the
    // dotted patch (or a whole {config} document).
    call: async (url, body) => {
      const sent = body === undefined ? undefined : JSON.parse(JSON.stringify(body));
      calls.push({ url, body: sent === undefined ? null : clone(sent) });
      const forced = intercept && intercept(url, body);
      if (forced) return forced;
      if (url === '/api/v1/ocpp') return { ok: true, status: 200, j: {} };
      if (url !== '/api/v1/config') return { ok: false, status: 404, j: null };
      if (body === undefined) return { ok: true, status: 200, j: clone(stored) };
      const next = sent.config ? clone(sent.config) : clone(stored);
      for (const [k, v] of Object.entries(sent)) if (k.includes('.')) setDotted(next, k, clone(v));
      if (tariffInvalid(next.policy?.optimizer?.tariff || {})) {
        return { ok: false, status: 400, j: { error: 'invalid policy.optimizer.tariff' } };
      }
      stored = next;
      return { ok: true, status: 200, j: clone(stored) };
    },
  });
  for (const name of STUBS) ctx[name] = () => {};
  ctx.msg = (...args) => messages.push(args);
  vm.runInContext(DIFF_PUT_FILL, ctx);
  vm.runInContext(SAVE, ctx);
  vm.runInContext(PRESETS, ctx);
  vm.runInContext(MONEY, ctx);
  vm.runInContext(WIZARD, ctx);
  const f = {
    ctx, fields, calls, messages,
    stored: () => clone(stored),
    configPosts: () => calls.filter((c) => c.url === '/api/v1/config' && c.body !== null),
    // Force a response for the requests the predicate matches.
    intercept: (fn) => { intercept = fn; },
    fill: () => ctx.fillSettingsFields(ctx.CFG),
    field,
  };
  f.fill();
  return f;
}

test('external PV defaults to display only and saves a site with two different inverter makes', async () => {
  const f = fixture();
  assert.equal(f.field('cfg_extpv_planning').value, 'off');
  f.field('cfg_extpv_on').checked = true;
  f.field('cfg_extpv_planning').value = 'net';
  f.field('cfg_extpv_kind').value = 'sunspec';
  f.field('cfg_extpv_host').value = 'garage.test';
  f.field('cfg_extpv_unit').value = '126';
  f.field('extpv_add').onclick();
  f.field('cfg_extpv_0_kind').value = 'huawei';
  f.field('cfg_extpv_0_host').value = ' house.test ';
  f.field('cfg_extpv_limit').value = '23000';
  f.field('cfg_extpv_verified').checked = true;
  assert.ok(await f.ctx.saveSettings('solar'));
  assert.deepEqual(f.stored().external_pv, {
    topology_confirmed: true, external_limit_w: 23000,
    enabled: true, planning: 'net', kind: 'sunspec', host: 'garage.test', port: 502, unit_id: 126,
    additional: [{kind: 'huawei', host: 'house.test', port: 502, unit_id: 1}],
  });
  f.fill();
  assert.equal(f.field('cfg_extpv_0_kind').value, 'huawei');
  f.field('cfg_extpv_planning').value = 'gross';
  f.field('cfg_extpv_0_remove').onclick();
  assert.equal(await f.ctx.saveSettings('solar'), false);
  f.field('cfg_extpv_limit').value = '8000';
  f.field('cfg_extpv_verified').checked = true;
  assert.ok(await f.ctx.saveSettings('solar'));
  assert.deepEqual(f.stored().external_pv.additional, []);
  assert.equal(f.stored().external_pv.planning, 'gross');
});

test('planning requires explicit confirmation, a whole watt limit and reconfirmation after edits', async () => {
  const f = fixture();
  f.field('cfg_extpv_on').checked = true;
  f.field('cfg_extpv_host').value = 'garage.test';
  f.field('cfg_extpv_planning').value = 'net';
  for (const limit of ['', '0', '-50', '1000001', '5000.5']) {
    f.field('cfg_extpv_limit').value = limit;
    f.field('cfg_extpv_verified').checked = true;
    assert.equal(await f.ctx.saveSettings('solar'), false);
  }
  f.field('cfg_extpv_limit').value = '8000';
  for (const name of ['limit', 'host', 'kind', 'unit', 'planning', 'port', 'on']) {
    f.field('cfg_extpv_verified').checked = true;
    f.field('cfg_extpv_' + name).oninput();
    assert.equal(await f.ctx.saveSettings('solar'), false);
  }
  assert.equal(f.configPosts().length, 0);
  f.field('cfg_extpv_planning').value = 'off';
  assert.ok(await f.ctx.saveSettings('solar'));
  assert.equal(f.stored().external_pv.topology_confirmed, false);
});

test('a different settings page cannot enable unconfirmed external PV', async () => {
  const f = fixture();
  const before = f.stored().external_pv;
  f.field('cfg_extpv_on').checked = true;
  f.field('cfg_extpv_planning').value = 'gross';
  f.field('cfg_extpv_host').value = 'not-verified.test';
  assert.ok(await f.ctx.saveSettings('ev'));
  assert.deepEqual(f.stored().external_pv, before);
});

test('external PV rejects duplicate endpoints, limits the list and preserves unsaved fields', async () => {
  const f = fixture();
  f.field('cfg_extpv_host').value = 'garage.test';
  f.field('extpv_add').onclick();
  f.field('cfg_extpv_0_host').value = 'GARAGE.TEST.';
  assert.equal(await f.ctx.saveSettings('solar'), false);
  assert.match(f.field('extpv_error').textContent, /duplicate/);
  assert.equal(f.configPosts().length, 0);
  for (let i = 0; i < 8; ++i) f.field('extpv_add').onclick();
  assert.equal(f.field('extpv_extra').dataset.count, '7');
  assert.equal(f.field('extpv_add').disabled, true);
  assert.equal(f.field('cfg_extpv_0_host').value, 'GARAGE.TEST.');
});

const tariffKeys = (body) => Object.keys(body || {}).filter((k) => k.startsWith('policy.optimizer.tariff'));
const TARIFF_FIELD_IDS = ['cfg_tariff_markup', 'cfg_tariff_import_share', 'cfg_tariff_export_share',
  'cfg_tariff_hourly_extra', 'cfg_tariff_vat', 'cfg_tariff_export_fee', 'cfg_tariff_export_floor'];

test('Max charge to SOC saves, reads back, and leaves all other settings unchanged', async () => {
  const f = fixture();
  await f.ctx.saveSettings();
  const before = f.stored();
  f.calls.length = 0;
  f.fields.get('cfg_opt_max').value = '90';
  assert.ok(await f.ctx.saveSettings());
  const expected = structuredClone(before);
  expected.policy.optimizer.max_soc_percent = 90;
  assert.deepEqual(f.stored(), expected);
  assert.equal(f.ctx.CFG.policy.optimizer.max_soc_percent, 90);
  assert.deepEqual(f.stored().policy.optimizer.planner_settings, { dp: { custom: 42 } });
  assert.equal(f.stored().policy.optimizer.planner, 'dp');
  assert.ok(f.messages.some(([id, text]) => id === 'cfg_msg' && text === 'saved'));
  assert.equal(f.configPosts().length, 1);
});

test('an unchanged save sends no patch at all (nothing is re-sent)', async () => {
  const f = fixture();
  await f.ctx.saveSettings();
  f.calls.length = 0;
  assert.ok(await f.ctx.saveSettings());
  assert.deepEqual(f.configPosts(), []);
  assert.ok(f.calls.some((c) => c.url === '/api/v1/config' && c.body === null));  // the read-back GET
});

test('Connect to Emaldo servers checkbox is off by default and patches only vendor_cloud.enabled', async () => {
  const f = fixture();
  const cb = f.field('cfg_emaldo_connect');
  assert.equal(cb.checked, false, 'default is unchecked');
  assert.ok(await f.ctx.saveSettings());
  assert.equal(f.stored().vendor_cloud, undefined, 'untouched checkbox adds no vendor_cloud config');

  cb.checked = true;
  assert.ok(await f.ctx.saveSettings());
  assert.equal(f.stored().vendor_cloud.enabled, true);
  assert.deepEqual(f.configPosts().at(-1).body, { 'vendor_cloud.enabled': true });
  assert.equal(f.ctx.EMALDO_ENABLED, true);

  cb.checked = false;
  assert.ok(await f.ctx.saveSettings());
  assert.equal(f.stored().vendor_cloud.enabled, false);
  assert.deepEqual(f.configPosts().at(-1).body, { 'vendor_cloud.enabled': false });
  assert.equal(f.ctx.EMALDO_ENABLED, false);
});

test('the main Save settings button runs Base saving even though click passes an Event', async () => {
  const f = fixture();
  let click = null;
  f.field('save-settings').addEventListener = (name, fn) => { if (name === 'click') click = fn; };
  vm.runInContext(slice('$("save-settings").addEventListener("click"', '\n'), f.ctx);
  assert.ok(click, 'save-settings click handler registered');
  f.fields.get('cfg_tariff_import_share').value = '6.5';
  assert.ok(await click({ type: 'click' }));
  assert.equal(f.stored().policy.optimizer.tariff.import_markup_spot_share, 0.065);
  // An Event passed straight to saveSettings must also be treated as Base saving.
  f.fields.get('cfg_tariff_export_share').value = '4';
  assert.ok(await f.ctx.saveSettings({ type: 'click' }));
  assert.equal(f.stored().policy.optimizer.tariff.export_markup_spot_share, 0.04);
});

for (const [button, message] of [['save-solar', 'solar_msg'], ['save-evcfg', 'evcfg_msg']]) {
  test(`${button} runs its production handler through config and OCPP saves`, async () => {
    const f = fixture();
    f.fields.get('cfg_solar_enabled').value = 'true';
    f.fields.get('cfg_ev_present').checked = true;
    f.fields.get('cfg_ocpp_on').checked = true;
    f.fields.get('cfg_ocpp_a').value = '12';
    f.fields.get('cfg_ocpp_metered').checked = false;
    vm.runInContext(`async function clickSave() {${clickHandler(button)}\n}`, f.ctx);
    await f.ctx.clickSave();
    assert.equal(f.stored().solar.enabled, true);
    assert.equal(f.stored().solar.strings[0].panels, 10);
    assert.equal(f.stored().hardware.ev_enabled, true);
    const ocpp = f.calls.find((c) => c.url === '/api/v1/ocpp');
    assert.equal(ocpp.body.settings.enabled, true);
    assert.equal(ocpp.body.settings.max_current_a, 12);
    assert.equal(ocpp.body.settings.in_grid_meter, false);
    assert.equal(f.configPosts().length, 1);
    assert.ok(f.messages.some(([id, text]) => id === message && text === 'saved ✓'));
  });
}

// --- the omitted preset-share patch (PR #74 review blocker) -----------------

test('a preset-applied share reaches the dotted patch instead of hiding in a mutated baseline', async () => {
  const f = fixture();
  f.ctx.CFG.policy.optimizer.tariff = {
    preset: 'custom', enabled: false,
    import_markup_spot_share: 0, export_markup_spot_share: 0.1, hourly_grid_share: 0.07,
  };
  f.fill();
  assert.equal(f.fields.get('cfg_tariff_import_share').value, 0);
  assert.equal(f.fields.get('cfg_tariff_export_share').value, 10);
  // The user picks the Swedish preset: its 5 % spot share lands in the field…
  const sel = f.fields.get('cfg_tariff_preset');
  sel.value = 'se';
  sel.selectedOptions = [{ text: 'Sweden' }];
  f.ctx.applyTariffPreset();
  assert.equal(f.fields.get('cfg_tariff_import_share').value, 5);
  assert.equal(f.fields.get('cfg_tariff_export_share').value, 0);
  // …and the live config object stays untouched: it is the diff baseline, so
  // the changed shares must still look changed.
  assert.equal(f.ctx.CFG.policy.optimizer.tariff.import_markup_spot_share, 0);
  assert.equal(f.ctx.CFG.policy.optimizer.tariff.export_markup_spot_share, 0.1);
  assert.equal(f.ctx.CFG.policy.optimizer.tariff.hourly_grid_share, 0.07);
  f.calls.length = 0;
  assert.ok(await f.ctx.saveSettings());
  const post = f.configPosts().at(-1);
  assert.equal(post.body['policy.optimizer.tariff.import_markup_spot_share'], 0.05);
  assert.equal(post.body['policy.optimizer.tariff.export_markup_spot_share'], 0);
  // The preset's hourly grid share has no field; it rides to the patch too.
  assert.equal(post.body['policy.optimizer.tariff.hourly_grid_share'], 0);
  // The server stored what the patch said, and the UI says so.
  assert.equal(f.stored().policy.optimizer.tariff.import_markup_spot_share, 0.05);
  assert.equal(f.stored().policy.optimizer.tariff.export_markup_spot_share, 0);
  assert.equal(f.stored().policy.optimizer.tariff.hourly_grid_share, 0);
  assert.ok(f.messages.some(([id, text]) => id === 'cfg_msg' && text === 'saved'));
});

test('a hand-edited export share is patched, and the refilled field shows the stored value', async () => {
  const f = fixture();
  await f.ctx.saveSettings();  // normalise stored to the form's defaults
  f.fields.get('cfg_tariff_import_share').value = '5.11';
  f.fields.get('cfg_tariff_export_share').value = '7.2';
  f.calls.length = 0;
  assert.ok(await f.ctx.saveSettings());
  const post = f.configPosts().at(-1);
  assert.equal(post.body['policy.optimizer.tariff.import_markup_spot_share'], 0.0511);
  assert.ok(Object.is(post.body['policy.optimizer.tariff.export_markup_spot_share'], 0.072));
  assert.ok(Object.is(f.stored().policy.optimizer.tariff.import_markup_spot_share, 0.0511));
  assert.ok(Object.is(f.stored().policy.optimizer.tariff.export_markup_spot_share, 0.072));
  // The refilled fields show what the server stored, without artifacts like
  // 7.000000000000001 from the percent ⇄ fraction conversion.
  assert.equal(f.fields.get('cfg_tariff_import_share').value, 5.11);
  assert.equal(f.fields.get('cfg_tariff_export_share').value, 7.2);
});

test('percent ⇄ fraction conversion does not patch unchanged shares', async () => {
  const f = fixture();
  f.ctx.CFG.policy.optimizer.tariff = { import_markup_spot_share: 0.07, export_markup_spot_share: 0.072 };
  f.fill();
  assert.equal(f.fields.get('cfg_tariff_import_share').value, 7);
  assert.equal(f.fields.get('cfg_tariff_export_share').value, 7.2);
  f.calls.length = 0;
  assert.ok(await f.ctx.saveSettings());
  const post = f.configPosts().at(-1);
  // 0.07 * 100 used to read 7.000000000000001 and 7.2 / 100 !== 0.072: the
  // shares would turn up as a patch although nothing changed.
  assert.deepEqual(tariffKeys(post.body).filter((k) => k.includes('spot_share')), []);
});

// --- truthful save status ---------------------------------------------------

test('a failed config save reports failure, skips the charger POST, and returns false', async () => {
  const f = fixture();
  f.fields.get('cfg_ocpp_on').checked = true;
  f.intercept((url, body) => (url === '/api/v1/config' && body !== undefined)
    ? { ok: false, status: 400, j: { error: 'invalid policy.optimizer.tariff: import_markup_spot_share must be within -1..=1' } }
    : null);
  assert.equal(await f.ctx.saveSettings(), false);
  assert.ok(f.messages.some(([id, text]) => id === 'cfg_msg' && text.startsWith('failed:')));
  assert.ok(!f.messages.some(([, text]) => text === 'saved'));
  assert.equal(f.calls.filter((c) => c.url === '/api/v1/ocpp').length, 0);
  assert.ok(f.messages.some(([id, text]) => id === 'ocpp_msg' && text.includes('not saved')));
});

test('the Solar button does not claim success when the save failed', async () => {
  const f = fixture();
  f.intercept((url, body) => (url === '/api/v1/config' && body !== undefined)
    ? { ok: false, status: 400, j: { error: 'invalid policy.optimizer.tariff: nope' } }
    : null);
  vm.runInContext(`async function clickSave() {${clickHandler('save-solar')}\n}`, f.ctx);
  await f.ctx.clickSave();
  assert.ok(!f.messages.some(([id, text]) => id === 'solar_msg' && text === 'saved ✓'));
  assert.ok(f.messages.some(([id, text]) => id === 'solar_msg' && text.includes('not all settings saved')));
  assert.equal(f.calls.filter((c) => c.url === '/api/v1/ocpp').length, 0);
});

// --- cross-form saves and the hidden tariff fields --------------------------

for (const [button, message, changeId, changeVal, expectedKey] of [
  ['save-solar', 'solar_msg', 'cfg_solar_pr', '0.9', 'solar.performance_ratio'],
  ['save-evcfg', 'evcfg_msg', 'cfg_opt_max', '88', 'policy.optimizer.max_soc_percent'],
]) {
  test(`${button} saves without reading or patching hidden, invalid tariff fields`, async () => {
    const f = fixture();
    // Store a real tariff through a Base save, the way a user would.
    await f.ctx.saveSettings();  // normalise stored to the form's defaults
    f.fields.get('cfg_tariff_import_share').value = '7';
    f.fields.get('cfg_tariff_export_share').value = '5.11';
    assert.ok(await f.ctx.saveSettings());
    assert.ok(Object.is(f.stored().policy.optimizer.tariff.import_markup_spot_share, 0.07));
    // Blank or bad-input tariff fields on another section must neither fail
    // this save nor zero the stored shares.
    for (const id of TARIFF_FIELD_IDS) f.fields.get(id).value = '';
    f.fields.get('cfg_tariff_export_fee').value = '1e400';
    f.fields.get('cfg_tariff_markup').validity = { badInput: true };
    f.fields.get(changeId).value = changeVal;
    f.calls.length = 0;
    vm.runInContext(`async function clickSave() {${clickHandler(button)}\n}`, f.ctx);
    await f.ctx.clickSave();
    assert.ok(f.messages.some(([id, text]) => id === message && text === 'saved ✓'), JSON.stringify(f.messages));
    const post = f.configPosts().at(-1);
    assert.equal(post.body[expectedKey], Number(changeVal));
    assert.deepEqual(tariffKeys(post.body), []);
    assert.ok(Object.is(f.stored().policy.optimizer.tariff.import_markup_spot_share, 0.07));
    assert.ok(Object.is(f.stored().policy.optimizer.tariff.export_markup_spot_share, 0.0511));
  });
}

// --- input validation -------------------------------------------------------

test('a blank in any tariff numeric field stops the save before any request', async () => {
  for (const id of TARIFF_FIELD_IDS) {
    const f = fixture();
    f.fields.get(id).value = '';
    assert.equal(await f.ctx.saveSettings(), false, id);
    assert.deepEqual(f.calls, [], id);
    assert.ok(f.messages.some(([, text]) => text.includes('blank')), `${id}: ${JSON.stringify(f.messages)}`);
    assert.equal(f.stored().policy.optimizer.tariff, undefined);
  }
  // 0 % is a value and saves; blank never silently became it.
  const f = fixture();
  f.fields.get('cfg_tariff_import_share').value = '0';
  f.fields.get('cfg_tariff_export_share').value = '0';
  assert.ok(await f.ctx.saveSettings());
  assert.equal(f.configPosts().at(-1).body['policy.optimizer.tariff.import_markup_spot_share'], 0);
});

const BAD_TARIFF_VALUES = {
  cfg_tariff_markup: ['-6', '6', '1e300', 'Infinity', 'NaN'],
  cfg_tariff_import_share: ['-100.1', '100.1', '1e300'],
  cfg_tariff_export_share: ['-150', '150', 'Infinity', 'NaN', '1e400'],
  cfg_tariff_hourly_extra: ['-5.01', '5.01', '-1e300'],
  cfg_tariff_vat: ['-0.001', '1.001', '1e300'],
  cfg_tariff_export_fee: ['-6', '6', '1e400'],
  cfg_tariff_export_floor: ['-6', '6', '-1e300'],
};
for (const [id, values] of Object.entries(BAD_TARIFF_VALUES)) {
  test(`${id} refuses non-finite and out-of-range values without a request`, async () => {
    for (const value of values) {
      const f = fixture();
      f.fields.get(id).value = value;
      assert.equal(await f.ctx.saveSettings(), false, value);
      assert.deepEqual(f.calls, [], value);
      assert.ok(f.messages.some(([mid, text]) => mid === 'cfg_msg' && text.includes('must')), `${id}=${value}: ${JSON.stringify(f.messages)}`);
      assert.equal(f.stored().policy.optimizer.tariff, undefined);
    }
  });

  test(`${id} respects browser-reported badInput`, async () => {
    const f = fixture();
    f.fields.get(id).validity = { badInput: true };
    assert.equal(await f.ctx.saveSettings(), false);
    assert.deepEqual(f.calls, []);
  });
}

test('inclusive tariff bounds and currency conversion are applied consistently', async () => {
  const f = fixture();
  f.fields.get('cfg_tariff_import_share').value = '-100';
  f.fields.get('cfg_tariff_export_share').value = '100';
  for (const id of ['cfg_tariff_markup', 'cfg_tariff_hourly_extra', 'cfg_tariff_export_fee', 'cfg_tariff_export_floor']) {
    f.fields.get(id).value = '5';
  }
  f.fields.get('cfg_tariff_markup').value = '-5';
  f.fields.get('cfg_tariff_vat').value = '1';
  assert.ok(await f.ctx.saveSettings());
  const post = f.configPosts().at(-1);
  assert.equal(post.body['policy.optimizer.tariff.import_markup_spot_share'], -1);
  assert.equal(post.body['policy.optimizer.tariff.export_markup_spot_share'], 1);
  assert.equal(post.body['policy.optimizer.tariff.import_markup_eur_kwh'], -5);
  assert.equal(post.body['policy.optimizer.tariff.vat_rate'], 1);

  // In SEK at rate 10, 50 kr = 5 EUR is accepted and 51 kr = 5.1 EUR is not.
  const kr = fixture();
  kr.fields.get('cfg_tariff_export_fee').dataset.rate = 10;
  kr.fields.get('cfg_tariff_export_fee').value = '50';
  assert.ok(await kr.ctx.saveSettings());
  assert.equal(kr.configPosts().at(-1).body['policy.optimizer.tariff.export_fee_eur_kwh'], 5);
  kr.fields.get('cfg_tariff_export_fee').value = '51';
  kr.calls.length = 0;
  assert.equal(await kr.ctx.saveSettings(), false);
  assert.deepEqual(kr.calls, []);
});

test('server-side tariff rejection refuses an out-of-range patch without storing it', async () => {
  const f = fixture();
  const before = f.stored();
  // Simulate a client bypassing form checks and patching an out-of-range share.
  const r = await f.ctx.putConfig({ policy: { optimizer: { tariff: { import_markup_spot_share: 2 } } } },
    { policy: { optimizer: { tariff: { import_markup_spot_share: 0 } } } });
  assert.equal(r.ok, false);
  assert.equal(r.status, 400);
  assert.deepEqual(f.stored(), before);
});

test('a failed charger save does not make Solar or EV report saved ✓', async () => {
  for (const [button, message] of [['save-solar', 'solar_msg'], ['save-evcfg', 'evcfg_msg']]) {
    const f = fixture();
    f.fields.get('cfg_ocpp_on').checked = true;
    f.intercept((url) => (url === '/api/v1/ocpp' ? { ok: false, status: 400, j: { error: 'bad ocpp' } } : null));
    vm.runInContext(`async function clickSave() {${clickHandler(button)}\n}`, f.ctx);
    await f.ctx.clickSave();
    assert.ok(!f.messages.some(([id, text]) => id === message && text === 'saved ✓'));
    assert.ok(f.messages.some(([id, text]) => id === message && text.includes('not all settings saved')));
    assert.ok(f.messages.some(([id, text]) => id === 'ocpp_msg' && text.includes('bad ocpp')));
  }
});

// --- filling and presets ----------------------------------------------------

test('a tariff without the share fields fills 0 %, and old configs round-trip', () => {
  const f = fixture();
  f.ctx.CFG.policy.optimizer.tariff = {};
  f.fill();
  assert.equal(f.fields.get('cfg_tariff_import_share').value, 0);
  assert.equal(f.fields.get('cfg_tariff_export_share').value, 0);
});

test('country presets fill the percentage fields without touching the config', () => {
  const f = fixture();
  f.ctx.CFG.policy.optimizer.tariff = {
    import_markup_spot_share: 0.12, export_markup_spot_share: 0.34, hourly_grid_share: 0.02,
  };
  f.fill();
  assert.equal(f.fields.get('cfg_tariff_import_share').value, 12);
  assert.equal(f.fields.get('cfg_tariff_export_share').value, 34);
  const sel = f.fields.get('cfg_tariff_preset');
  for (const [preset, share] of [['se', 5], ['dk', 0], ['fi', 0]]) {
    sel.value = preset;
    sel.selectedOptions = [{ text: preset }];
    f.ctx.applyTariffPreset();
    assert.equal(f.fields.get('cfg_tariff_import_share').value, share);
    assert.equal(f.fields.get('cfg_tariff_export_share').value, 0);
    assert.equal(vm.runInContext('TARIFF_PRESET_HOURLY_SHARE', f.ctx), 0);
    assert.equal(f.ctx.CFG.policy.optimizer.tariff.import_markup_spot_share, 0.12);
    assert.equal(f.ctx.CFG.policy.optimizer.tariff.export_markup_spot_share, 0.34);
    assert.equal(f.ctx.CFG.policy.optimizer.tariff.hourly_grid_share, 0.02);
  }
  // Switching to a preset that does not set an hourly share (custom) also
  // clears the ride-along, so an old preset's hourly share is never patched.
  sel.value = 'custom';
  sel.selectedOptions = [{ text: 'custom' }];
  f.ctx.applyTariffPreset();
  assert.equal(vm.runInContext('TARIFF_PRESET_HOURLY_SHARE', f.ctx), null);
  // Refilling the form clears the preset's ride-along again.
  sel.value = 'se';
  f.ctx.applyTariffPreset();
  f.fill();
  assert.equal(vm.runInContext('TARIFF_PRESET_HOURLY_SHARE', f.ctx), null);
});

test('applying the Ei flat markup clears a preset import spot share', () => {
  const f = fixture();
  f.fields.get('cfg_tariff_import_share').value = '5';
  const start = source.indexOf('$("use_se_fee").addEventListener("click"');
  assert.ok(start >= 0);
  const body = source.slice(source.indexOf('{', start) + 1, source.indexOf('\n  });', start));
  vm.runInContext(`function clickEi() {
    const c = { ore_kwh: 20 }, SE_TAX_AND_RETAIL_ORE = 40, sekPerEur = () => 10;
    ${body}
  }`, f.ctx);
  f.ctx.clickEi();
  assert.equal(Number(f.fields.get('cfg_tariff_import_share').value), 0);
  assert.ok(f.fields.get('cfg_tariff_markup').dataset.eur > 0);
});

test('the wizard keeps a custom export share and a negative export fee when re-run', async () => {
  const f = fixture();
  // Store a real tariff through a Base save with typed fields, the way a
  // user's fine-tuning reaches the server.
  await f.ctx.saveSettings();  // normalise stored to the form's defaults
  for (const [id, v] of [['cfg_tariff_enabled', 'true'], ['cfg_tariff_markup', '0.04'],
    ['cfg_tariff_import_share', '10'], ['cfg_tariff_export_share', '8'],
    ['cfg_tariff_export_fee', '-0.02'], ['cfg_tariff_vat', '0.25']]) f.fields.get(id).value = v;
  assert.ok(await f.ctx.saveSettings());
  assert.ok(Object.is(f.stored().policy.optimizer.tariff.export_fee_eur_kwh, -0.02));
  f.ctx.wzGoal = () => 'bill';
  f.ctx.wzEv = () => '0';
  for (const [id, v] of [['wz_area', 'SE3'], ['wz_addr', ''], ['wz_owner', ''],
    ['wz_markup', '0.6'], ['wz_vat', '0.25'], ['wz_pv', 'no'],
    ['wz_savings', ''], ['wz_export_fee', '-0.2']]) f.field(id).value = v;
  f.field('wz_sell').checked = true;
  f.ctx.FX = { currency: 'SEK', rate: 10 };
  await f.ctx.wzApply();
  assert.ok(!f.messages.some(([, text]) => text.startsWith('failed:')));
  const t = f.stored().policy.optimizer.tariff;
  assert.equal(t.preset, 'se');
  assert.equal(t.import_markup_eur_kwh, 0.06);  // 0.6 kr / 10
  // The preset would have zeroed both shares and clamped the fee to 0.
  assert.ok(Object.is(t.import_markup_spot_share, 0.10));
  assert.ok(Object.is(t.export_markup_spot_share, 0.08));
  assert.ok(Object.is(t.export_fee_eur_kwh, -0.02));
  // A blank fee field keeps the stored fee instead of clamping it to zero.
  f.field('wz_export_fee').value = '';
  await f.ctx.wzApply();
  assert.ok(Object.is(f.stored().policy.optimizer.tariff.export_fee_eur_kwh, -0.02));
  assert.ok(f.stored().policy.optimizer.tariff.export_fee_eur_kwh < 0);
});
