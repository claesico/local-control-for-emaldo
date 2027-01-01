// Run with: node --test tests/planner-slider.test.cjs
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../app/src/web/app.js'), 'utf8');
const start = source.indexOf('// Keep what was typed for the planner on show when switching or saving.');
const end = source.indexOf('// ---------------------------------------------------------------- setup guide', start);
assert.ok(start >= 0 && end > start, 'planner box markers found');
const fnSrc = source.slice(start, end);

function makeEl(tag) {
  const el = {
    tagName: String(tag || 'div').toUpperCase(),
    children: [],
    dataset: {},
    style: {},
    className: '',
    textContent: '',
    value: '',
    type: '',
    checked: false,
    min: undefined,
    max: undefined,
    step: undefined,
    attrs: {},
    handlers: {},
    setAttribute(k, v) { this.attrs[k] = String(v); },
    addEventListener(ev, fn) { (this.handlers[ev] = this.handlers[ev] || []).push(fn); },
    fire(ev) { for (const fn of this.handlers[ev] || []) fn({ target: this }); },
    append(...kids) { for (const k of kids) this.children.push(k); },
    add(opt) { this.children.push(opt); },
    querySelectorAll(sel) {
      const out = [];
      const walk = (n) => {
        if (!n || typeof n !== 'object') return;
        if (sel === '[data-key]' && n.dataset && n.dataset.key !== undefined) out.push(n);
        for (const c of (n.children || [])) walk(c);
      };
      walk(this);
      return out;
    },
  };
  let html = '';
  Object.defineProperty(el, 'innerHTML', {
    get() { return html; },
    set(v) { html = v; if (v === '') el.children = []; },
  });
  return el;
}

function fixture() {
  const box = makeEl('div');
  const ctx = vm.createContext({
    document: { createElement: (tag) => makeEl(tag) },
    Option: function (label, value) { return { label, value, text: label }; },
    plannerSpecs: () => [
      {
        key: 'throughput_kwh',
        label: 'Daily throughput',
        help: 'Slider help',
        kind: 'number',
        default: 25,
        unit: 'kWh/day',
        min: 3,
        max: 25,
        step: 1,
      },
      {
        key: 'unbounded_num',
        label: 'Unbounded',
        kind: 'number',
        default: 5,
        min: null,
        max: null,
        unit: '',
      },
      {
        key: 'toggle',
        label: 'Toggle',
        kind: 'bool',
        default: false,
        unit: '',
      },
    ],
  });
  vm.runInContext(`"use strict";\n${fnSrc}`, ctx);
  return { box, ctx };
}

test('bounded number planner setting renders a slider with readout and numeric values', () => {
  const { box, ctx } = fixture();
  let lastVals = null;
  const changes = [];
  vm.runInContext('fillPlannerBox', ctx); // ensure defined
  ctx.__onChange = (pid, vals) => { changes.push({ pid, vals }); lastVals = vals; };
  vm.runInContext('fillPlannerBox(box, "phone", {}, __onChange)', Object.assign(ctx, { box }));
  assert.equal(box.dataset.planner, 'phone');
  assert.equal(box.children.length, 3);
  const firstRow = box.children[0];
  const fieldDiv = firstRow.children[1];
  const range = fieldDiv.children[0];
  const readout = fieldDiv.children[1];
  assert.equal(range.type, 'range');
  assert.equal(Number(range.min), 3);
  assert.equal(Number(range.max), 25);
  assert.equal(Number(range.step), 1);
  assert.equal(Number(range.value), 25);
  assert.equal(range.dataset.key, 'throughput_kwh');
  assert.ok(String(readout.textContent).includes('25'));
  assert.ok(String(readout.textContent).includes('kWh/day'));

  // Second setting (unbounded Number) stays a number input, third is checkbox.
  assert.equal(box.children[1].children[1].children[0].type, 'number');
  assert.equal(box.children[2].children[1].children[0].type, 'checkbox');

  // Slide to 12: readout updates and onChange receives numeric 12 (not string).
  range.value = '12';
  range.fire('input');
  assert.ok(String(readout.textContent).includes('12'));
  assert.ok(changes.length >= 1);
  assert.equal(changes[changes.length - 1].pid, 'phone');
  assert.strictEqual(changes[changes.length - 1].vals.throughput_kwh, 12);
  assert.equal(typeof lastVals.throughput_kwh, 'number');

  // collectPlannerBox also parses range inputs numerically.
  const collected = vm.runInContext('collectPlannerBox(box)', ctx);
  assert.strictEqual(collected.throughput_kwh, 12);
});


test('Phone choice settings render radio buttons with single-value collection', () => {
  const { box, ctx } = fixture();
  ctx.plannerSpecs = () => [
    {
      key: 'threshold_source',
      label: 'Threshold source',
      help: 'Choose source',
      kind: 'choice',
      default: 'cached_template',
      unit: '',
      options: [
        { value: 'cached_template', label: 'Published by vendor' },
        { value: 'local_econ', label: 'Calculated locally' },
        { value: 'settings', label: 'Manual thresholds' },
      ],
    },
    {
      key: 'charge_threshold',
      label: 'Manual charge cutoff',
      help: '',
      kind: 'number',
      default: -30,
      unit: '%',
      min: -100,
      max: 100,
      step: 1,
    },
  ];
  const changes = [];
  ctx.__onChange = (pid, vals) => changes.push({ pid, vals });
  vm.runInContext('fillPlannerBox(box, "phone", {}, __onChange)', Object.assign(ctx, { box }));
  assert.equal(box.dataset.planner, 'phone');
  assert.equal(box.children.length, 2);

  const radios = box.querySelectorAll('[data-key]').filter((e) => e.type === 'radio');
  assert.equal(radios.length, 3, '3 radio inputs rendered for 3 options');
  for (const r of radios) assert.equal(r.name, 'p_planner_threshold_source');
  assert.equal(radios.filter((r) => r.checked).length, 1);
  assert.equal(radios.find((r) => r.checked).value, 'cached_template');

  const initial = vm.runInContext('collectPlannerBox(box)', ctx);
  assert.equal(initial.threshold_source, 'cached_template');
  assert.strictEqual(initial.charge_threshold, -30);

  // Select "local_econ": emulate native radio-group unchecking of siblings.
  for (const r of radios) r.checked = (r.value === 'local_econ');
  radios.find((r) => r.value === 'local_econ').fire('change');
  assert.equal(changes.length, 1);
  assert.equal(changes[0].pid, 'phone');
  assert.equal(changes[0].vals.threshold_source, 'local_econ');
  const after = vm.runInContext('collectPlannerBox(box)', ctx);
  assert.equal(after.threshold_source, 'local_econ');
});

test('Non-Phone choice settings still render a select dropdown', () => {
  const { box, ctx } = fixture();
  ctx.plannerSpecs = () => [
    {
      key: 'threshold_source',
      label: 'Threshold source',
      help: '',
      kind: 'choice',
      default: 'cached_template',
      unit: '',
      options: [
        { value: 'cached_template', label: 'Cached' },
        { value: 'settings', label: 'Settings' },
      ],
    },
  ];
  const vbox = makeEl('div');
  vm.runInContext('fillPlannerBox(vbox, "vendor", {}, null)', Object.assign(ctx, { vbox }));
  const fields = vbox.querySelectorAll('[data-key]');
  assert.equal(fields.length, 1);
  assert.equal(fields[0].tagName, 'SELECT');
  assert.equal(fields[0].type, '');
});
