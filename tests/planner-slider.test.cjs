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
