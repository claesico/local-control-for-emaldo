// Run with: node --test tests/vendor-protection.test.cjs
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../app/src/web/app.js'), 'utf8');
const html = fs.readFileSync(path.join(__dirname, '../app/src/web/index.html'), 'utf8');
const start = source.indexOf('function vendorProtectionWarning(protection) {');
const end = source.indexOf('async function boot() {', start);
assert.ok(start >= 0 && end > start, 'vendor protection helpers found');
const fnSrc = source.slice(start, end);

function fixture(role = 'driver') {
  const banner = {
    hidden: true,
    _text: '',
    get textContent() { return this._text; },
    set textContent(v) { this._text = v; },
  };
  const textEl = { _text: '', set textContent(v) { this._text = v; }, get textContent() { return this._text; } };
  for (const el of [banner, textEl]) {
    Object.defineProperty(el, 'innerHTML', {
      set() { throw new Error('vendor banner must not use innerHTML'); },
    });
  }
  const elements = { vendor_protection_banner: banner, vendor_protection_text: textEl };
  const ctx = vm.createContext({
    ROLE: role,
    $: (id) => elements[id] || null,
    call: async () => ({ ok: true, j: {} }),
  });
  vm.runInContext(`"use strict";\n${fnSrc}`, ctx);
  return { ctx, banner, textEl };
}

test('vendorProtectionWarning returns empty string for missing or protected input', () => {
  const { ctx } = fixture();
  assert.equal(ctx.vendorProtectionWarning(null), '');
  assert.equal(ctx.vendorProtectionWarning(undefined), '');
  assert.equal(ctx.vendorProtectionWarning({}), '');
  assert.equal(ctx.vendorProtectionWarning({
    protected: true, mcu_module_on_disk_different: false, warnings: [],
  }), '');
});

test('vendorProtectionWarning reports apt/update drift and mentions lockout', () => {
  const { ctx } = fixture();
  const text = ctx.vendorProtectionWarning({
    protected: false,
    emaldo_apt_source: true,
    rootfsd_update_present: true,
    mcu_module_on_disk_different: false,
    warnings: ['first warning', 'second warning', 'third warning', 'fourth warning'],
  });
  assert.ok(text.length > 0);
  assert.match(text, /lockout/i);
  assert.match(text, /first warning/);
  assert.match(text, /third warning/);
  assert.ok(!text.includes('fourth warning'), 'at most 3 warning details shown');
});

test('vendorProtectionWarning reports module mismatch with reboot/module even without warnings list', () => {
  const { ctx } = fixture();
  const text = ctx.vendorProtectionWarning({
    protected: true,
    mcu_module_on_disk_different: true,
    loaded_mcu_module_version: '1.0.4',
    disk_mcu_module_version: '1.0.5',
  });
  assert.ok(text.length > 0);
  assert.match(text, /module/i);
  assert.match(text, /reboot/i);
  assert.ok(text.includes('1.0.4') && text.includes('1.0.5'));
});

test('renderVendorProtectionBanner reuses one container, gates on driver role and clears when clean', () => {
  const f = fixture('driver');
  const roleData = {
    role: 'driver',
    vendor_protection: {
      protected: false,
      emaldo_apt_source: true,
      warnings: ['Emaldo apt repo is active'],
    },
  };
  f.ctx.renderVendorProtectionBanner(roleData);
  assert.equal(f.banner.hidden, false);
  assert.match(f.textEl.textContent, /lockout/i);

  // Older backend response without vendor_protection hides and clears it.
  f.ctx.renderVendorProtectionBanner({ role: 'driver' });
  assert.equal(f.banner.hidden, true);
  assert.equal(f.textEl.textContent, '');

  f.ctx.renderVendorProtectionBanner(roleData);
  f.ctx.ROLE = 'bridge';
  f.ctx.renderVendorProtectionBanner(roleData);
  assert.equal(f.banner.hidden, true);
});

test('index.html ships a hidden banner with a safe external lockout link', () => {
  assert.ok(html.includes('id="vendor_protection_banner"'));
  assert.ok(html.includes('id="vendor_protection_text"'));
  assert.match(html, /id="vendor_protection_link"[^>]*target="_blank"[^>]*rel="noopener noreferrer"/);
  assert.ok(html.includes('https://github.com/local-control-for-emaldo/local-control-for-emaldo/blob/main/docs/takeover/INSTALL.md#step-5a-vendor-lockout-and-debian-apt-sources'));
});
