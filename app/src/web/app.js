// local-control-for-emaldo operator UI. One page for both roles: the backend says what it
// is (`api/role`) and the panes marked data-pane=bridge|driver appear only for
// the role that can actually serve them. No external assets.
"use strict";

const H = { "content-type": "application/json", "x-emaldo-local": "1" };
const $ = (id) => document.getElementById(id);
const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));
function nz(value, fallback) { return value === undefined || value === null ? fallback : value; }

let ROLE = "";
let ACCESS = "admin";
let EMALDO_ENABLED = false; // single Emaldo cloud + Grid rewards switch, from /api/v1/role
let snap = null;
let es = null;
let timer = null;
let HIST = [];
// History chart cache for this tab: raw samples, daily roll-ups and the
// current range/view. Reset on reload and on sign-out.
let HIST2 = null;
let planInited = false;
// The mode this page last saved (Apply). Until the status confirms it, the
// applied-mode helpers and the selector use it, so the page never flashes the
// previous mode for a tick.
let lastAppliedMode = null;
let lastAppliedPlanner = null;
// Sending-to-grid checkbox state last filled from the saved config; used to
// stop a stale loadConfig() from undoing a click the user just made.
let sellFromCfg = null;
// True from Apply until the save lands: the selector keeps the user's choice
// (declared up here so renderPolicy can read it).
let planAppying = false;

const app = {};
let CFG = null;
let PLANNERS = [];        // GET /api/v1/planners: id, label, declared settings
// The planner to mark "(recommended)": web.recommended_planner, sent with
// /api/v1/planners. "dp" (its default) until that answer arrives.
let RECOMMENDED = "dp";
let PLAN_PLANNER_VALUES = {};  // draft planner settings on the Plan page

// ---------------------------------------------------------------- plumbing

/// Raw fetch for both APIs: bridge answers `{ok}`, driver answers the object
/// itself, so the shape is decided by the caller.
async function get(path, body) {
  const opt = body === undefined ? {} : { method: "POST", headers: H, body: JSON.stringify(body) };
  return fetch(path, opt);
}

/// JSON call with the status kept; never throws on auth so both roles can
/// send the user to the sign-in card.
async function call(path, body) {
  const opt = body === undefined ? {} : { method: "POST", headers: H, body: JSON.stringify(body) };
  const r = await fetch(path, opt);
  let j = null;
  try { j = await r.json(); } catch (e) { j = null; }
  return { status: r.status, ok: r.ok, j };
}

// Success and informational messages clear themselves after a few seconds,
// so saving a second time is visibly acknowledged again — a "saved" that
// stays forever reads as if the new click did nothing. Warnings and
// failures ("warn") stay until the next message replaces them.
const MSG_TIMERS = new WeakMap();
function msg(id, text, cls) {
  const e = $(id);
  if (!e) return;
  e.textContent = text;
  e.className = "small " + (cls || "muted");
  if (MSG_TIMERS.has(e)) { clearTimeout(MSG_TIMERS.get(e)); MSG_TIMERS.delete(e); }
  if (text && cls !== "warn") {
    MSG_TIMERS.set(e, setTimeout(() => { e.textContent = ""; }, 5000));
  }
}

function kv(pairs) {
  return pairs.filter((p) => p[1] !== undefined && p[1] !== null)
    .map(([k, v]) => `<div class="kv"><span>${esc(k)}</span><b>${esc(v)}</b></div>`).join("");
}

function kw(w) {
  if (w === undefined || w === null) return "–";
  const a = Math.abs(w);
  return (a >= 1000 ? (w / 1000).toFixed(2) + " kW" : Math.round(w) + " W");
}
function fmtkW(w) {
  if (w === undefined || w === null) return "–";
  const k = w / 1000;
  return (k >= 0 ? "" : "−") + Math.abs(k).toFixed(2) + " kW";
}
function fmtW(w) { return (w === undefined || w === null) ? "–" : Math.round(w) + " W"; }
function ago(ts, now) {
  if (!ts) return "never";
  const d = now - ts;
  return d < 60 ? d + " s ago" : Math.round(d / 60) + " min ago";
}

// ---------------------------------------------------------------- hero

function setArc(id, active, rev) {
  const el = document.getElementById(id);
  if (el) {
    el.classList.toggle("active", !!active);
    // Arcs are drawn node -> centre; `rev` flips the animation for the
    // flows that can run the other way (battery charging, grid export).
    el.classList.toggle("rev", !!active && !!rev);
  }
}

/// Drive the flow diagram. Same element ids as the original driver page:
/// v_pv / v_grid / v_bat / v_load / v_soc, bat_fill, soc_bar, s_meta, v_keepon.
function renderHero(pv, grid, bat, load, soc, meta, keepon) {
  if (!$("v_pv")) return;
  HERO_LAST = [pv, grid, bat, load, soc, meta, keepon];
  // The configured unit — watts, amps or cost per hour — with the sign kept.
  const f = (w) => fiVal(w, true);
  const houseW = Math.max(0, (load || 0) - (HERO_EV.on && HERO_EV.inLoad ? HERO_EV.w : 0));
  $("v_pv").textContent = f(pv);
  $("v_grid").textContent = FLOW_UNIT === "ampere" ? fiGridVal(grid) : f(grid);
  $("v_bat").textContent = f(bat);
  $("v_load").textContent = FLOW_UNIT === "ampere" ? fiHouseVal(houseW, pv, bat) : f(load);
  if ($("v_keepon")) $("v_keepon").textContent = f(keepon || 0);
  $("v_soc").textContent = soc == null ? "–" : soc.toFixed(0) + " % charged";
  $("v_bat").setAttribute("class", "node-val " + (bat > 50 ? "charge" : bat < -50 ? "draw" : "node-val"));

  const top = 152, bot = 208, h = bot - top;
  const frac = Math.max(0, Math.min(1, (soc || 0) / 100));
  $("bat_fill").setAttribute("y", String(bot - h * frac));
  $("bat_fill").setAttribute("height", String(Math.max(0, h * frac)));
  const bar = $("soc_bar");
  if (bar) bar.style.width = Math.max(0, Math.min(100, soc || 0)) + "%";

  setArc("a_pv", HERO_DEVICES.solar && pv > 20);
  // grid > 0 = import (grid -> centre, as drawn); grid < 0 = export (reverse).
  setArc("a_grid", Math.abs(grid) > 20, grid < 0);
  // bat > 0 = charging (centre -> battery, reversed); bat < 0 = discharging.
  setArc("a_bat", Math.abs(bat) > 20, bat > 0);
  setArc("a_load", load > 20);
  setArc("a_keepon", HERO_DEVICES.keepon && Math.abs(keepon || 0) > 20, (keepon || 0) < 0);
  const m = $("s_meta");
  if (m) m.textContent = meta || "";
  if (FLOW_STYLE === "illustrated") renderIllustrated(pv, grid, bat, load, soc, keepon);
  flowPopRefresh();
}

// ---------------------------------------------------------------- illustrated hero
// Same figures as renderHero, drawn as pictures on a fixed 1000x660 scene.
// Sources feed the hub, sinks draw from it; a pulse runs along each live
// flow, faster for more power. Built once, then only updated.

let FLOW_STYLE = "illustrated";
let FLOW_UNIT = "watt";                           // "watt" (default), "ampere" or "cost"
let HERO_PRICE = null;                            // current slot: { eur_kwh, currency }, market currency
let HERO_EV = { on: false, w: 0, inLoad: false, phaseA: null, phases: 3, inMeter: true }; // set by the role renderers
let TODAY_TOTALS = null; // today's kWh breakdown from /api/v1/history/rollups (today field)
let HERO_GRID = { phaseA: null, phaseW: null }; // meter per-phase readings, when present
let HERO_DEVICES = { solar: true, ev: false, keepon: false }; // set from status/live `devices`
let HERO_LAST = null;                               // last renderHero figures
const FI = {};                                      // element refs once built

const FI_HUB = { x: 500, y: 350 };
// Grid and house sit as far from the right edge as the battery from the left;
// the EV lines up with the battery's left edge and the house's lower edge.
// Keep-On sits at the bottom middle, under the hub's status pill.
const FI_AT = { solar: { x: 500, y: 190 }, grid: { x: 776, y: 274 }, battery: { x: 254, y: 290 },
  ev: { x: 272, y: 516 }, load: { x: 728, y: 550 }, keepon: { x: 500, y: 548 } };
// [id, from, to, bend, colour]
const FI_PATHS = [
  ["sol_in", "solar", "hub", 0, "#FACC15"],
  ["grid_in", "grid", "hub", 0.12, "#F59E0B"],
  ["bat_in", "battery", "hub", -0.06, "#10B981"],
  ["bat_out", "hub", "battery", 0.09, "#38BDF8"],
  ["grid_out", "hub", "grid", -0.18, "#FB7185"],
  ["ev_out", "hub", "ev", -0.06, "#38BDF8"],
  ["load_out", "hub", "load", 0.06, "#10B981"],
  ["keepon_out", "hub", "keepon", 0, "#F472B6"],
];
// The battery art is 744x496; the liquid is placed in its pixel coordinates.
const FI_BAT = { x: -50, y: 130, w: 372, h: 248 };
const FI_SOC_THEME = {
  red: { fill: "#ff1a53", glow: [0.95, 0.25, 0.37], stops: ["#ff1a53", "#dc2626", "#450a0a"] },
  orange: { fill: "#ff4500", glow: [0.96, 0.62, 0.04], stops: ["#ff4500", "#d35400", "#2f0b00"] },
  green: { fill: "#00ff88", glow: [0.06, 0.85, 0.58], stops: ["#00ff88", "#10b981", "#022c22"] },
};

function fiCurve(from, to, bend) {
  const a = from === "hub" ? FI_HUB : FI_AT[from], b = to === "hub" ? FI_HUB : FI_AT[to];
  const cx = (a.x + b.x) / 2 - (b.y - a.y) * bend, cy = (a.y + b.y) / 2 + (b.x - a.x) * bend;
  return `M ${a.x} ${a.y} Q ${cx} ${cy} ${b.x} ${b.y}`;
}
function fiBx(px) { return FI_BAT.x + FI_BAT.w * (px / 744); }
function fiBy(py) { return FI_BAT.y + FI_BAT.h * (py / 496); }

function buildIllustrated(svg) {
  const glow = (name, [r, g, b]) => `<filter id="fi-${name}-glow" x="-60%" y="-60%" width="220%" height="220%">
      <feGaussianBlur stdDeviation="5" result="blur"/>
      <feColorMatrix in="blur" type="matrix" values="0 0 0 0 ${r} 0 0 0 0 ${g} 0 0 0 0 ${b} 0 0 0 0.85 0" result="glow"/>
      <feMerge><feMergeNode in="glow"/><feMergeNode in="SourceGraphic"/></feMerge></filter>`;
  const grads = Object.entries(FI_SOC_THEME).map(([n, t]) => `
    <linearGradient id="fi-fluid-${n}" x1="0" y1="0" x2="0" y2="1"><stop offset="0%" stop-color="${t.stops[0]}"/>
      <stop offset="50%" stop-color="${t.stops[1]}"/><stop offset="100%" stop-color="${t.stops[2]}" stop-opacity="0.8"/></linearGradient>
    <radialGradient id="fi-surface-${n}" cx="50%" cy="50%" r="50%"><stop offset="0%" stop-color="#fff" stop-opacity="0.95"/>
      <stop offset="25%" stop-color="${t.stops[0]}" stop-opacity="0.85"/><stop offset="70%" stop-color="${t.stops[1]}" stop-opacity="0.5"/>
      <stop offset="100%" stop-color="${t.stops[2]}" stop-opacity="0.1"/></radialGradient>
    ${glow(n, t.glow)}`).join("");

  const fl = fiBx(306), fr = fiBx(438), top = fiBy(126), bot = fiBy(322);
  const clip = `M ${fl} ${top} C ${fl + 6} ${fiBy(86)}, ${fr - 6} ${fiBy(86)}, ${fr} ${top} L ${fr} ${bot}
    C ${fr - 6} ${fiBy(366)}, ${fl + 6} ${fiBy(366)}, ${fl} ${bot} Z`;
  const track = 'stroke="rgba(203,213,225,0.3)" stroke-width="2" fill="none" stroke-linecap="round"';
  const paths = FI_PATHS.map(([id, a, b, bend, col]) => {
    const d = fiCurve(a, b, bend);
    return `<g id="fi_g_${id}"><path d="${d}" ${track}/><path id="fi_${id}" class="plasma" d="${d}" stroke="${col}"
      style="filter:drop-shadow(0 0 5px ${col}) drop-shadow(0 0 2px ${col})" display="none"/></g>`;
  }).join("");
  const img = (id, file, x, y, w, h, flow) => `<image id="${id}" class="fnode" data-flow="${flow}" tabindex="0" role="button"
    aria-label="${FLOW_POP_TITLES[flow] || flow} details" href="/flow/${file}.webp" x="${x}" y="${y}" width="${w}" height="${h}"
    preserveAspectRatio="xMidYMid meet" style="filter:drop-shadow(0 24px 34px rgba(0,0,0,0.38))"/>`;
  const val = (id, x, y, weight) => `<text id="${id}" x="${x}" y="${y}" text-anchor="middle" font-size="36"
    font-weight="${weight}" filter="url(#fi-text-shadow)" fill="rgba(255,255,255,0.35)">–</text>`;
  const { x: hx, y: hy } = FI_HUB;

  svg.innerHTML = `<defs>${grads}
    <filter id="fi-text-shadow" x="-40%" y="-40%" width="180%" height="180%">
      <feDropShadow dx="0" dy="3" stdDeviation="3" flood-color="#020617" flood-opacity="0.85"/></filter>
    <filter id="fi-hub-glow" x="-70%" y="-70%" width="240%" height="240%">
      <feDropShadow id="fi_hub_shadow" dx="0" dy="0" stdDeviation="9" flood-color="#FB7185" flood-opacity="0.55"/></filter>
    <radialGradient id="fi-scene" cx="50%" cy="42%" r="66%"><stop offset="0%" stop-color="#10B981" stop-opacity="0.28"/>
      <stop offset="36%" stop-color="#0EA5E9" stop-opacity="0.12"/><stop offset="100%" stop-color="#020617" stop-opacity="0"/></radialGradient>
    <linearGradient id="fi-glass" x1="0" y1="0" x2="1" y2="0"><stop offset="0%" stop-color="#fff" stop-opacity="0.32"/>
      <stop offset="30%" stop-color="#fff" stop-opacity="0.08"/><stop offset="70%" stop-color="#fff" stop-opacity="0"/>
      <stop offset="100%" stop-color="#fff" stop-opacity="0.16"/></linearGradient>
    <clipPath id="fi-bat-clip"><path d="${clip}"/></clipPath>
  </defs>
  <rect x="0" y="0" width="1000" height="660" rx="46" fill="rgba(2,6,23,0.08)"/>
  <rect x="4" y="10" width="992" height="640" rx="70" fill="url(#fi-scene)"/>
  ${paths}
  <g filter="url(#fi-hub-glow)">
    <path d="M ${hx} ${hy - 64} C ${hx + 19} ${hy - 28}, ${hx + 33} ${hy - 19}, ${hx + 72} ${hy} C ${hx + 34} ${hy + 18}, ${hx + 20} ${hy + 28}, ${hx} ${hy + 64}
      C ${hx - 20} ${hy + 28}, ${hx - 34} ${hy + 18}, ${hx - 72} ${hy} C ${hx - 34} ${hy - 19}, ${hx - 20} ${hy - 28}, ${hx} ${hy - 64} Z"
      fill="rgba(15,23,42,0.38)" stroke="rgba(148,163,184,0.16)" stroke-width="2"/>
    <circle id="fi_hub_ring" cx="${hx}" cy="${hy}" r="48" fill="rgba(15,23,42,0.84)" stroke-opacity="0.88" stroke-width="4"/>
    <circle id="fi_hub_core" cx="${hx}" cy="${hy}" r="34" opacity="0.12"/>
    <path id="fi_hub_bolt" d="M ${hx + 2} ${hy - 27} L ${hx - 20} ${hy + 5} L ${hx - 2} ${hy + 5} L ${hx - 9} ${hy + 29} L ${hx + 23} ${hy - 10} L ${hx + 3} ${hy - 10} Z" opacity="0.9"/>
  </g>
  <g id="fi_battery" class="fnode" data-flow="bat" tabindex="0" role="button" aria-label="Battery details">
    <ellipse cx="${FI_BAT.x + FI_BAT.w * 0.5}" cy="${FI_BAT.y + FI_BAT.h * 0.92}" rx="${FI_BAT.w * 0.29}" ry="${FI_BAT.h * 0.08}" fill="#020617" opacity="0.48"/>
    <image href="/flow/battery.webp" x="${FI_BAT.x}" y="${FI_BAT.y}" width="${FI_BAT.w}" height="${FI_BAT.h}"
      preserveAspectRatio="xMidYMid meet" style="filter:drop-shadow(0 24px 44px rgba(0,0,0,0.48))"/>
    <g id="fi_fluid">
      <g clip-path="url(#fi-bat-clip)" style="mix-blend-mode:color">
        <rect id="fi_tint" x="${fl - 2}" width="${fr - fl + 4}"/>
        <ellipse id="fi_tint_top" cx="${fiBx(372)}" rx="${(fr - fl) / 2 + 2}" ry="${FI_BAT.w * 31 / 744}"/>
      </g>
      <g clip-path="url(#fi-bat-clip)" style="mix-blend-mode:screen">
        <rect id="fi_aura" x="${fl}" width="${fr - fl}" opacity="0.3"/>
        <rect id="fi_core" x="${fl}" width="${fr - fl}" opacity="0.65"/>
        <ellipse id="fi_surface" cx="${fiBx(372)}" rx="${(fr - fl) / 2}" ry="${FI_BAT.w * 31 / 744}" opacity="0.9"/>
        <rect x="${fl}" y="${top}" width="${fr - fl}" height="${bot - top}" fill="url(#fi-glass)" style="mix-blend-mode:screen"/>
        <rect x="${fl + 2}" y="${top}" width="10" height="${bot - top}" fill="#fff" opacity="0.25" style="mix-blend-mode:screen"/>
      </g>
      <ellipse id="fi_bloom" cx="${fiBx(372)}" rx="${(fr - fl) / 2}" ry="${FI_BAT.w * 31 / 744}" opacity="0.25"/>
    </g>
    <text id="fi_soc" x="${FI_BAT.x + FI_BAT.w * 0.5}" y="${FI_BAT.y + FI_BAT.h * 0.53}" text-anchor="middle" font-size="34"
      font-weight="900" fill="#fff" filter="url(#fi-text-shadow)">–</text>
    <text x="${FI_BAT.x + FI_BAT.w * 0.5}" y="${FI_BAT.y + FI_BAT.h * 0.64}" text-anchor="middle" font-size="13"
      font-weight="800" fill="rgba(255,255,255,0.84)" filter="url(#fi-text-shadow)">SoC</text>
  </g>
  ${img("fi_img_solar", "solar", 360, 10, 280, 235, "pv")}
  ${img("fi_img_grid", "grid", 728, 66, 260, 276, "grid")}
  ${img("fi_img_ev", "ev_charger", 37, 406, 280, 229, "ev")}
  ${img("fi_img_load", "house", 693, 415, 270, 228, "load")}
  ${val("fi_v_bat", 290, 330, 900)}${val("fi_v_grid", 688, 335, 800)}${val("fi_v_pv", 545, 235, 800)}
  ${val("fi_v_ev", 362, 580, 900)}${val("fi_v_load", 638, 580, 900)}
  <g id="fi_keepon" class="fnode" data-flow="keepon" tabindex="0" role="button" aria-label="Keep-On details" hidden>
    <ellipse cx="500" cy="618" rx="48" ry="8" fill="#020617" opacity="0.45"/>
    <rect x="456" y="552" width="88" height="62" rx="14" fill="rgba(15,23,42,0.88)" stroke="#F472B6" stroke-width="2.5"
      style="filter:drop-shadow(0 12px 22px rgba(0,0,0,0.42)) drop-shadow(0 0 8px rgba(244,114,182,0.35))"/>
    <rect x="482" y="545" width="36" height="8" rx="3" fill="#F472B6" opacity="0.85"/>
    <path d="M504 560 L486 586 L499 586 L494 606 L515 578 L502 578 Z" fill="#F472B6"
      style="filter:drop-shadow(0 0 6px rgba(244,114,182,0.8))"/>
    <text x="556" y="590" font-size="14" font-weight="700" fill="rgba(255,255,255,0.72)" filter="url(#fi-text-shadow)">Keep-On</text>
  </g>
  ${val("fi_v_keepon", 500, 646, 800)}
  <rect id="fi_pill" x="415" y="455" width="170" height="40" rx="20" stroke-opacity="0.45"/>
  <text id="fi_state" x="500" y="481" text-anchor="middle" font-size="17" font-weight="800" letter-spacing="1.8"></text>
  <text id="fi_copy" x="500" y="524" text-anchor="middle" font-size="19" fill="rgba(255,255,255,0.8)"
    filter="url(#fi-text-shadow)"></text>`;
  svg.querySelectorAll("[id]").forEach((e) => { FI[e.id] = e; });
}

// No sign: the flows show the direction. Watts below 1 kW, as renderHero.
function fiKw(w) {
  if (w === undefined || w === null) return "–";
  const a = Math.abs(w);
  return a < 1000 ? Math.round(a) + " W" : (a / 1000).toFixed(1).replace(/\.0$/, "") + " kW";
}

// Watts -> per-phase AC amps on the 3-phase system; below 10 A two decimals
// keep the small flows readable that whole amps would flatten.
const FLOW_VOLTAGE = 230;
const FLOW_PHASES = 3;
function fiFormatAmp(a) {
  return (a >= 10 ? Math.round(a) : +a.toFixed(2)) + " A";
}
function fiAmp(w) {
  return fiFormatAmp(Math.abs(w) / (FLOW_VOLTAGE * FLOW_PHASES));
}

// The diagram's current price, in the shown currency; converted once the
// exchange rate is known, in the market currency until then, as the rest
// of the page. null when there are no prices at all.
function flowPrice() {
  if (!HERO_PRICE || HERO_PRICE.eur_kwh === null || HERO_PRICE.eur_kwh === undefined) return null;
  if (!converting()) return { value: HERO_PRICE.eur_kwh, currency: HERO_PRICE.currency || "EUR" };
  return { value: HERO_PRICE.eur_kwh * FX.rate, currency: FX.currency };
}
function costUnit(currency) {
  if (currency === "EUR") return "€/h";
  if (currency === "SEK" || currency === "DKK" || currency === "NOK") return "kr/h";
  return currency + "/h";
}
// What the flow costs (or earns, at a negative price) per hour; null with
// no price known, so the caller falls back to watts.
function fiCost(w, signed) {
  const p = flowPrice();
  if (!p) return null;
  let c = (Math.abs(w) / 1000) * p.value;
  if (signed && w < 0) c = -c;
  const mag = Math.abs(c);
  return (c < 0 ? "−" : "") + (mag >= 100 ? Math.round(mag) : +mag.toFixed(2)) + costUnit(p.currency);
}

/// The figure for a power in the configured unit: watts, amps at 230 V, or
/// cost per hour at the current price. `signed` keeps renderHero's minus
/// signs; the illustrated scene tells direction by colour instead. A cost
/// unit without prices falls back to watts.
function fiVal(w, signed) {
  if (w === undefined || w === null) return "–";
  if (FLOW_UNIT === "ampere") return (signed && w < 0 ? "−" : "") + fiAmp(w);
  if (FLOW_UNIT === "cost") {
    const c = fiCost(w, signed);
    if (c !== null) return c;
  }
  // Below 1 kW the kW reading ("0.63 kW") hides what matters in a quiet
  // house; watts are the natural unit there. Keep fmtkW's minus sign.
  if (signed) return Math.abs(w) < 1000 ? (w < 0 ? "−" : "") + Math.round(Math.abs(w)) + " W" : fmtkW(w);
  return fiKw(w);
}

// The EV node's ampere figure is per phase (like the EV card and the car),
// not 3-phase watts / 230 V which reads as 3x the per-phase current.
function fiVehicleVal(w, phaseA, phases) {
  if (FLOW_UNIT === "ampere" && w !== null && w !== undefined) {
    const c = carCurrent(phaseA, w, phases);
    if (c.amps !== null && c.amps !== undefined) {
      return (c.amps >= 10 ? Math.round(c.amps) : +c.amps.toFixed(2)) + " A";
    }
  }
  return fiVal(w, false);
}

function carPhaseArray(phaseA, watts, phases) {
  if (Array.isArray(phaseA) && phaseA.some((a) => typeof a === "number" && a >= CAR_PHASE_MIN_A)) {
    return [0, 1, 2].map((i) => Math.max(0, phaseA[i] || 0));
  }
  const est = watts / (FLOW_VOLTAGE * (phases === 1 ? 1 : FLOW_PHASES));
  return phases === 1 ? [est, 0, 0] : [est, est, est];
}

// Signed per-phase current at the house's main connection (+ import, - export),
// adding a front-of-meter wallbox's draw that the grid meter cannot see.
function heroConnectionPhaseA() {
  const mA = HERO_GRID.phaseA, mW = HERO_GRID.phaseW;
  if (!Array.isArray(mA) || mA.length < 3 || !mA.every((a) => typeof a === "number")) return null;
  const carA = HERO_EV.w > 20 ? carPhaseArray(HERO_EV.phaseA, HERO_EV.w, HERO_EV.phases) : [0, 0, 0];
  return [0, 1, 2].map((i) => (Array.isArray(mW) && mW[i] < 0 ? -mA[i] : mA[i]) + (HERO_EV.inMeter ? 0 : carA[i]));
}

// Busiest phase at the grid connection (what the main fuse actually feels),
// falling back to 3-phase W / 690 V when no per-phase meter reading exists.
function fiGridVal(grid) {
  if (FLOW_UNIT !== "ampere" || grid === null || grid === undefined) return fiVal(grid, false);
  const p = heroConnectionPhaseA();
  if (!p) return fiAmp(grid);
  const a = grid < -20 ? -Math.min.apply(null, p) : Math.max.apply(null, p);
  return fiFormatAmp(Math.max(0, a));
}

// Busiest phase of the household load: connection − car + solar − battery
// charging. Grid power going into the battery still passes the meter, while
// solar and battery discharge feed the house without passing it; looking only
// at connection − car would copy the Grid figure whenever the car is idle.
function fiHouseVal(house, pv, bat) {
  if (FLOW_UNIT !== "ampere" || house === null || house === undefined) return fiVal(house, false);
  const p = heroConnectionPhaseA();
  if (!p) return fiAmp(house);
  const carA = HERO_EV.w > 20 ? carPhaseArray(HERO_EV.phaseA, HERO_EV.w, HERO_EV.phases) : [0, 0, 0];
  const pvA = Math.max(0, pv || 0) / (FLOW_VOLTAGE * FLOW_PHASES);
  // bat > 0 = charging (a sink on the house bus); bat < 0 = discharging (a source).
  const batA = (bat || 0) / (FLOW_VOLTAGE * FLOW_PHASES);
  const a = Math.max.apply(null, [0, 1, 2].map((i) => Math.max(0, p[i] - carA[i] + pvA - batA)));
  return fiFormatAmp(a);
}

/// Split the figures into flows. Solar covers the house first, then the
/// car, then the battery, then export; the battery covers the house, then
/// the car; the grid fills the rest. bat > 0 = charging, as renderHero.
function fiFlows(pv, bat, load, ev) {
  pv = Math.max(0, pv); load = Math.max(0, load); ev = Math.max(0, ev);
  const out = Math.max(0, -bat), into = Math.max(0, bat);
  const sLoad = Math.min(pv, load), sEv = Math.min(pv - sLoad, ev);
  const sBat = Math.min(pv - sLoad - sEv, into), sGrid = Math.max(pv - sLoad - sEv - sBat, 0);
  const restLoad = Math.max(load - sLoad, 0), restEv = Math.max(ev - sEv, 0);
  const bLoad = Math.min(out, restLoad), bEv = Math.min(out - bLoad, restEv);
  const bGrid = Math.max(out - bLoad - bEv, 0);
  const gLoad = Math.max(restLoad - bLoad, 0), gEv = Math.max(restEv - bEv, 0), gBat = Math.max(into - sBat, 0);
  return {
    sol_in: sLoad + sEv + sBat + sGrid, grid_in: gLoad + gEv + gBat, bat_in: bLoad + bEv + bGrid,
    bat_out: sBat + gBat, grid_out: sGrid + bGrid, ev_out: sEv + gEv + bEv, load_out: sLoad + gLoad + bLoad,
  };
}

function renderIllustrated(pv, grid, bat, load, soc, keepon) {
  const svg = $("flow_ill");
  if (!svg) return;
  if (!FI.fi_soc) buildIllustrated(svg);
  const known = pv !== null && pv !== undefined;
  const ev = HERO_EV.on ? HERO_EV.w : 0;
  // The load figure is metered at the grid connection, so it contains the
  // car and the Keep-On backup output; the car is lifted out as its own
  // node (inLoad), Keep-On stays inside the house figure.
  const house = known ? Math.max(0, (load || 0) - (HERO_EV.on && HERO_EV.inLoad ? ev : 0)) : null;
  const flows = known ? fiFlows(pv, bat || 0, house, ev) : {};
  flows.keepon_out = HERO_DEVICES.keepon ? Math.max(0, keepon || 0) : 0;
  for (const [id, , , , ] of FI_PATHS) {
    const w = flows[id] || 0, el = FI["fi_" + id];
    if (w < 20) { el.setAttribute("display", "none"); continue; }
    el.removeAttribute("display");
    el.style.animationDuration = (Math.max(0.8, Math.min(8, 8000 / Math.max(w, 80))) / 1.3).toFixed(2) + "s";
  }
  ["fi_img_ev", "fi_v_ev", "fi_g_ev_out"].forEach((id) => FI[id].toggleAttribute("hidden", !(HERO_DEVICES.ev || HERO_EV.on)));
  if (FI.fi_keepon) {
    ["fi_keepon", "fi_v_keepon", "fi_g_keepon_out"].forEach((id) => FI[id].toggleAttribute("hidden", !HERO_DEVICES.keepon));
  }

  const b = bat || 0, charging = b > 50, discharging = b < -50;
  const hub = charging ? "#38BDF8" : discharging ? "#10B981" : "#FB7185";
  FI.fi_hub_shadow.setAttribute("flood-color", hub);
  FI.fi_hub_ring.setAttribute("stroke", hub);
  FI.fi_hub_core.setAttribute("fill", hub);
  FI.fi_hub_bolt.setAttribute("fill", hub);
  FI.fi_pill.setAttribute("fill", hub + "22");
  FI.fi_pill.setAttribute("stroke", hub);
  FI.fi_state.setAttribute("fill", hub);
  FI.fi_state.textContent = !known ? "" : charging ? "CHARGING" : discharging ? "DISCHARGING" : "IDLE";
  FI.fi_copy.textContent = !known ? "" : charging ? "Charging at " + fiVal(b, false) + "."
    : discharging ? "Discharging " + fiVal(b, false) + "." : "Battery is holding steady.";

  const dim = "rgba(255,255,255,0.35)";
  const setVal = (id, w, colour) => { FI[id].textContent = fiVal(w, false); FI[id].setAttribute("fill", colour); };
  setVal("fi_v_bat", known ? b : null, charging ? "#38BDF8" : discharging ? "#10B981" : dim);
  setVal("fi_v_grid", known ? grid : null, grid > 20 ? "#F59E0B" : grid < -20 ? "#FB7185" : dim);
  if (known) FI.fi_v_grid.textContent = fiGridVal(grid);
  setVal("fi_v_pv", known ? pv : null, pv > 20 ? "#FACC15" : dim);
  setVal("fi_v_ev", known ? ev : null, ev > 20 ? "#38BDF8" : dim);
  if (known) FI.fi_v_ev.textContent = fiVehicleVal(ev, HERO_EV.phaseA, HERO_EV.phases);
  setVal("fi_v_load", house, house > 20 ? "#38BDF8" : dim);
  if (known) FI.fi_v_load.textContent = fiHouseVal(house, pv, b);
  if (FI.fi_v_keepon) setVal("fi_v_keepon", known ? (keepon || 0) : null, (keepon || 0) > 20 ? "#F472B6" : dim);

  const pct = Math.max(0, Math.min(100, soc || 0));
  const theme = pct <= 15 ? "red" : pct <= 30 ? "orange" : "green";
  const floor = fiBy(320), full = fiBy(134), water = floor - (floor - full) * (pct / 100), bottom = fiBy(360);
  FI.fi_fluid.setAttribute("opacity", soc === null || soc === undefined || pct < 2 ? "0" : "1");
  for (const id of ["fi_tint", "fi_aura", "fi_core"]) {
    FI[id].setAttribute("y", water.toFixed(1));
    FI[id].setAttribute("height", (bottom - water).toFixed(1));
  }
  for (const id of ["fi_tint_top", "fi_surface", "fi_bloom"]) FI[id].setAttribute("cy", water.toFixed(1));
  const t = FI_SOC_THEME[theme];
  FI.fi_tint.setAttribute("fill", t.fill);
  FI.fi_tint_top.setAttribute("fill", t.fill);
  FI.fi_bloom.setAttribute("fill", t.fill);
  FI.fi_aura.setAttribute("fill", `url(#fi-fluid-${theme})`);
  FI.fi_aura.setAttribute("filter", `url(#fi-${theme}-glow)`);
  FI.fi_bloom.setAttribute("filter", `url(#fi-${theme}-glow)`);
  FI.fi_core.setAttribute("fill", `url(#fi-fluid-${theme})`);
  FI.fi_surface.setAttribute("fill", `url(#fi-surface-${theme})`);
  FI.fi_soc.textContent = soc === null || soc === undefined ? "–" : Math.round(pct) + "%";
}

// Which optional devices the Overview draws. A status/live reply without
// `devices` (the bridge role) keeps Solar and hides Keep-On; EV still shows
// while a car is drawing (HERO_EV.on).
function applyDevices(dev) {
  HERO_DEVICES = dev
    ? { solar: dev.solar !== false, ev: !!dev.ev, keepon: !!dev.keepon }
    : { solar: true, ev: false, keepon: false };
  const showEv = HERO_DEVICES.ev || HERO_EV.on;
  ["n_pv", "lg_pv"].forEach((id) => { const e = $(id); if (e) e.toggleAttribute("hidden", !HERO_DEVICES.solar); });
  ["n_keepon", "lg_keepon"].forEach((id) => { const e = $(id); if (e) e.toggleAttribute("hidden", !HERO_DEVICES.keepon); });
  ["n_ev", "lg_ev"].forEach((id) => { const e = $(id); if (e) e.toggleAttribute("hidden", !showEv); });
  if (FI.fi_img_solar) {
    ["fi_img_solar", "fi_v_pv", "fi_g_sol_in"].forEach((id) => FI[id].toggleAttribute("hidden", !HERO_DEVICES.solar));
    ["fi_keepon", "fi_v_keepon", "fi_g_keepon_out"].forEach((id) => FI[id].toggleAttribute("hidden", !HERO_DEVICES.keepon));
    ["fi_img_ev", "fi_v_ev", "fi_g_ev_out"].forEach((id) => FI[id].toggleAttribute("hidden", !showEv));
  }
  // Close an open detail popup whose device was just hidden.
  if ((flowPopKey === "pv" && !HERO_DEVICES.solar)
    || (flowPopKey === "keepon" && !HERO_DEVICES.keepon)
    || (flowPopKey === "ev" && !showEv)) {
    flowPopClose();
  }
}

// ---------------------------------------------------------------- flow popups
// Experimental: clicking a node of either flow diagram (battery, grid, load,
// solar, EV) opens a small popup anchored to it, filled from the live state
// the page already holds. One popup at a time; it re-fills on every state
// render while open (renderHero), and closes on ✕, a click outside, Escape,
// or re-clicking the same node.

let flowPopKey = null; // which node's popup is open: "pv" | "grid" | "bat" | "load" | "ev"
let flowPopEl = null;  // the node element the popup is anchored to

const FLOW_POP_TITLES = { pv: "Solar", grid: "Grid", bat: "Battery", load: "Load", ev: "EV charging", keepon: "Keep-On (backup)" };

function fpNum(v, unit, digits) {
  if (v === undefined || v === null || v === "" || isNaN(v)) return "–";
  return (+v).toFixed(digits === undefined ? 1 : digits) + " " + unit;
}
function fpMv(mv) { return !mv ? "–" : Math.round(mv) + " mV"; }
function fpKwh(k) { return k === undefined || k === null || isNaN(k) ? "–" : (+k).toFixed(2) + " kWh"; }
function fpWh(wh) { return wh === undefined || wh === null || isNaN(wh) ? "–" : Math.round(wh) + " Wh"; }
function fpDir(w) { return w > 50 ? " charging" : w < -50 ? " discharging" : w === 0 ? " idle" : ""; }

/// The popup's rows, from the same state the cards use (`snap`, kept by both
/// role renderers; the driver role also mirrors it in window.LASTSTATE).
/// Missing figures become "–".
function flowPopRows(key) {
  const s = snap || {};
  return ROLE === "bridge" ? flowPopRowsBridge(key, s) : flowPopRowsDriver(key, s);
}

function flowPopRowsDriver(key, st) {
  const B = st.battery || {};
  if (key === "bat") {
    const temps = (B.temp_c === undefined || B.temp_c === null || isNaN(B.temp_c)) ? "–"
      : fpNum(B.temp_c, "°C") + ((B.temp_min_c || B.temp_max_c)
        ? " (" + Math.round(B.temp_min_c) + "…" + Math.round(B.temp_max_c) + " °C)" : "");
    return [
      ["Power", fmtkW(B.power_w) + fpDir(B.power_w)],
      ["Charge", fpNum(B.soc_percent, "%")],
      ["Voltage", fpNum(B.voltage_v, "V", 2)],
      ["Current", fpNum(B.current_a, "A")],
      ["Temperature", temps],
      ["Cells low / high", fpMv(B.cell_min_mv) + " / " + fpMv(B.cell_max_mv)],
      ["Energy", B.remaining_wh === undefined ? "–" : Math.round(B.remaining_wh) + " / " + Math.round(B.capacity_wh || 0) + " Wh"],
      ["Charge blocked", B.charge_blocked === true ? "yes" : B.charge_blocked === false ? "no" : "–"],
    ];
  }
  if (key === "grid") {
    const g = st.grid || {}, m = st.meter || {};
    return [
      ["Import now", fmtkW(g.import_w)],
      ["Export now", fmtkW(g.export_w)],
      ["Net now", fmtkW(g.net_w) + (g.net_w > 20 ? " import" : g.net_w < -20 ? " export" : "")],
      ["Today imported", m.available ? fpKwh(m.import_kwh) : "–"],
      ["Today exported", m.available ? fpKwh(m.export_kwh) : "–"],
    ];
  }
  if (key === "load") {
    const l = st.load || {};
    return [
      ["House load", fmtkW(l.net_w)],
      ["Source", l.derived ? "derived (PV + grid − battery)" : "measured"],
    ];
  }
  if (key === "keepon") {
    return [
      ["Backup output", fmtkW(st.keepon_w)],
      ["Included in", "House load"],
    ];
  }
  if (key === "pv") {
    const sol = st.solar || {}, xp = st.external_pv || {};
    const rows = [
      ["Producing now", fmtkW((st.pv || {}).power_w)],
      ["Forecast now", sol.enabled ? fmtkW(sol.current_w) : undefined],
      ["Forecast peak", sol.enabled ? fmtkW(sol.peak_w) : undefined],
      ["Forecast today", sol.enabled ? fpKwh(sol.today_kwh) : undefined],
      ["Array size", sol.kwp ? (+sol.kwp).toFixed(2) + " kWp" : undefined],
    ];
    if (xp.enabled) rows.push(["External PV", xp.connected
      ? fmtkW(xp.ac_power_w) + (xp.status ? " — " + xp.status : "") : "not connected"]);
    return rows;
  }
  const ev = st.ev || {};
  if (!ev.enabled) return [["EV charger", "off"]];
  return [
    ["Charging", (ev.charging_w || 0) > 50 ? fmtkW(ev.charging_w) : "–"],
    ["State", !ev.online ? evOfflineLabel(st)
      : (ev.ready ? "ready" : "idle") + " · 0x" + (ev.state || 0).toString(16).padStart(2, "0")],
    ["Current", (ev.target_current_a || 0) + " A set · " + (ev.max_current_a || 0) + " A max"],
    ["Fuse headroom", ev.fuse_headroom_a ? ev.fuse_headroom_a + " A" : "–"],
    ["Blocked", ev.blocked_reason || undefined],
  ];
}

function flowPopRowsBridge(key, s) {
  const tele = s.telemetry || {};
  const pf = tele.power_flow && tele.power_flow.value;
  const first = tele.battery && tele.battery.value && tele.battery.value.items && tele.battery.value.items[0];
  const t = s.today || {};
  if (key === "bat") {
    if (!first) return [["Battery", "no read yet"]];
    const w = pf ? pf.battery_w : null;
    return [
      ["Power", fmtkW(w) + fpDir(w)],
      ["Charge", first.soc + " %"],
      ["Voltage", fpNum(first.voltage_mv / 1000, "V", 2)],
      ["Current", fpNum(first.current_ma / 1000, "A")],
      ["Temperature", fpNum(first.bms_temp_c, "°C")],
      ["Energy", Math.round(first.current_energy_wh) + " / " + first.full_energy_wh + " Wh"],
      ["Health / cycles", (first.soh || 0) + " % · " + (first.cycle_count || 0)],
    ];
  }
  if (key === "grid") return [
    ["Net now", fmtkW(pf ? pf.grid_w : null) + (pf && pf.grid_w > 20 ? " import" : pf && pf.grid_w < -20 ? " export" : "")],
    ["Today imported", fpWh(t.imported_wh)],
    ["Today exported", fpWh(t.exported_wh)],
  ];
  if (key === "load") return [
    ["House load", fmtkW(pf ? (pf.addition_load_w || 0) + (pf.other_load_w || 0) : null)],
    ["Today", fpWh(t.load_wh)],
  ];
  if (key === "pv") return [
    ["Producing now", fmtkW(pf ? pf.solar_w : null)],
    ["Today", fpWh(t.solar_wh)],
    ["Third-party PV", pf ? (pf.thirdparty_pv_on ? "on" : "off") : "–"],
  ];
  return [
    ["Charging", pf && pf.ev_w ? fmtkW(pf.ev_w) : "–"],
    ["Note", HERO_EV.on ? "the car is drawing now" : "no charging seen"],
  ];
}

/// The node for `key` in whichever diagram is currently shown.
function flowPopAnchor(key) {
  const vis = [$("flow_simple"), $("flow_ill")].find((svg) => svg && !svg.hasAttribute("hidden"));
  return vis ? vis.querySelector('[data-flow="' + key + '"]') : null;
}

function flowPopMark() {
  document.querySelectorAll("#flow_simple .fnode, #flow_ill .fnode").forEach((el) => {
    const on = el === flowPopEl;
    el.classList.toggle("sel", on);
    el.setAttribute("aria-pressed", on ? "true" : "false");
    // The illustrated art carries an inline depth shadow; extend it while
    // selected. The simple diagram's groups get the glow from the class.
    if (!el.style.filter) return;
    if (el.dataset.fiBase === undefined) el.dataset.fiBase = el.style.filter;
    el.style.filter = on ? el.dataset.fiBase + " drop-shadow(0 0 7px var(--acc2))" : el.dataset.fiBase;
  });
}

function flowPopPlace() {
  const pop = $("flow_pop"), hero = $("hero");
  if (!pop || pop.hidden || !hero || !flowPopEl) return;
  const hr = hero.getBoundingClientRect(), nr = flowPopEl.getBoundingClientRect();
  const cx = nr.left + nr.width / 2 - hr.left;
  pop.style.left = "0px"; pop.style.top = "0px";
  const pw = pop.offsetWidth, ph = pop.offsetHeight;
  let left = Math.round(Math.min(Math.max(cx - pw / 2, 4), Math.max(4, hero.clientWidth - pw - 4)));
  let top = nr.bottom - hr.top + 6;
  if (top + ph > hero.clientHeight - 2) top = nr.top - hr.top - ph - 6;
  top = Math.round(Math.min(Math.max(top, 2), Math.max(2, hero.clientHeight - ph - 2)));
  pop.style.left = left + "px"; pop.style.top = top + "px";
}

function flowPopOpen(key, node) {
  flowPopKey = key;
  flowPopEl = node || flowPopAnchor(key);
  if (!flowPopEl) { flowPopKey = null; return; }
  $("flow_pop_t").textContent = FLOW_POP_TITLES[key] || key;
  $("flow_pop_b").innerHTML = kv(flowPopRows(key));
  $("flow_pop").hidden = false;
  flowPopMark();
  flowPopPlace();
}

function flowPopClose() {
  if (!flowPopKey) return;
  flowPopKey = null;
  flowPopEl = null;
  flowPopMark();
  $("flow_pop").hidden = true;
}

function toggleFlowPop(key, node) {
  if (flowPopKey === key) flowPopClose();
  else flowPopOpen(key, node);
}

/// Re-fill the popup when new state arrives while it is open. Called from
/// renderHero, which both roles run on every refresh.
function flowPopRefresh() {
  if (!flowPopKey) return;
  const hero = $("hero");
  if (!hero || hero.offsetParent === null) { flowPopClose(); return; }
  // Re-anchor when the diagram the node was clicked in is no longer the shown
  // one (or the node went away, e.g. the EV charger was turned off).
  if (!flowPopEl || flowPopEl.getBoundingClientRect().width === 0) {
    flowPopEl = flowPopAnchor(flowPopKey);
    if (!flowPopEl || flowPopEl.getBoundingClientRect().width === 0) { flowPopClose(); return; }
    flowPopMark();
  }
  $("flow_pop_t").textContent = FLOW_POP_TITLES[flowPopKey] || flowPopKey;
  $("flow_pop_b").innerHTML = kv(flowPopRows(flowPopKey));
  flowPopPlace();
}

/// "illustrated" (default) or "simple"; anything else counts as illustrated.
function setFlowStyle(style) {
  FLOW_STYLE = style === "simple" ? "simple" : "illustrated";
  const ill = FLOW_STYLE === "illustrated";
  if ($("flow_simple")) $("flow_simple").toggleAttribute("hidden", ill);
  if ($("flow_legend")) $("flow_legend").hidden = ill;
  if ($("soc_bar")) $("soc_bar").parentElement.hidden = ill;
  if ($("flow_ill")) $("flow_ill").toggleAttribute("hidden", !ill);
  if (HERO_LAST) renderHero(...HERO_LAST);
}

/// "watt" (default), "ampere" or "cost"; anything else counts as watt.
function setFlowUnit(unit) {
  FLOW_UNIT = unit === "ampere" || unit === "cost" ? unit : "watt";
  if (HERO_LAST) renderHero(...HERO_LAST);
}

/// "system" (default: the stylesheet follows prefers-color-scheme), or a
/// forced "dark"/"light". Forced values set data-theme on the root element;
/// "system" removes it so the media query alone decides.
function setTheme(theme) {
  if (theme === "dark" || theme === "light") document.documentElement.dataset.theme = theme;
  else delete document.documentElement.dataset.theme;
}

/// The policy's one-line "why", under the diagram in either style.
function setHeroHint(text) {
  const e = $("hero_why");
  if (!e) return;
  e.textContent = text || "";
  e.hidden = !text;
}

/// Collapsible device rows (the original page's tree look).
function treeGroup(title, inner, open) {
  return '<details class="dt-grp"' + (open === false ? "" : " open") + '><summary>' + esc(title) + "</summary>" + inner + "</details>";
}
function treeRow(k, v) {
  return '<div class="dt-row"><span class="dt-k">' + esc(k) + '</span><span class="dt-v">' + v + "</span></div>";
}

// Charts: 1:1 geometry so axis text is not stretched.
function chartWidth(svg, fb) { const w = svg && svg.clientWidth ? svg.clientWidth : fb; return Math.max(260, Math.round(w)); }
function chartHeight(svg, fb) { const h = svg && svg.clientHeight ? svg.clientHeight : fb; return Math.max(160, Math.round(h)); }
function setViewBox(svg, W, H) { if (svg) svg.setAttribute("viewBox", "0 0 " + W + " " + H); }
function fsChart(svg) {
  if (document.fullscreenElement) { document.exitFullscreen().catch(() => {}); return; }
  if (svg.requestFullscreen) {
    svg.requestFullscreen().then(() => {
      setTimeout(() => { if (svg.id === "histchart") renderHistory(); else refreshPlanView(); }, 120);
    }).catch(() => {});
  }
}
document.addEventListener("fullscreenchange", () => {
  if (!document.fullscreenElement) { renderHistory(); refreshPlanView(); }
});
window.addEventListener("resize", () => { renderHistory(); refreshPlanView(); });

function show(which) {
  ["setup", "login", "overview", "history", "plan", "ev", "batteries", "schedule", "gridrewards", "settings", "base", "solar", "evcfg", "authentication", "hardware", "system", "logs"] // [gridrewards]
    .forEach((id) => { const e = $(id); if (e) e.hidden = id !== which; });
  const rs = $("role-state");
  if (rs) rs.textContent = ROLE ? "running: " + ROLE + " role" : "";
  $("nav").hidden = which === "setup" || which === "login";
  $("mode").hidden = which === "setup" || which === "login";
  // The big logo sits on those two cards, so the small header one would repeat it.
  if ($("hdr-logo")) $("hdr-logo").hidden = which === "setup" || which === "login";
  if (which === "setup" || which === "login") $("whoami").hidden = true;
  if (which !== "logs") lgStop();
  // The footer (and its sign-out link) only belongs on the authenticated app,
  // not on the first-run setup or login cards.
  const appPane = which !== "setup" && which !== "login";
  const f = $("sitefoot");
  if (f) f.hidden = !appPane;
  placeHero(which);
  // The chart is sized from the element's box, which is zero while hidden:
  // redraw when the pane is actually shown (and after the layout settles).
  if (which === "history") {
    wireHistoryChart();
    resetHistDates();
    renderHistory();
    setTimeout(renderHistory, 60);
  }
}

function applyRolePanes() {
  document.querySelectorAll("[data-pane]").forEach((e) => {
    // Nav buttons carry data-pane as a tab identifier, not a role marker;
    // their visibility is decided below.
    if (e.matches("nav button")) return;
    // An element that ships hidden manages its own visibility (the setup
    // guide opens itself from the button, the schedule intros follow the
    // mode); wiping that here showed the guide with empty defaults on every
    // page load. The role decides the rest.
    if (e.dataset.paneHidden === undefined) e.dataset.paneHidden = e.hidden ? "1" : "0";
    e.hidden = e.dataset.paneHidden === "1" || e.dataset.pane !== ROLE;
  });
  document.querySelectorAll("nav button[data-pane]").forEach((b) => {
    // Every tab exists in both roles except the raw log view, which reads
    // the bridge's log file, and the driver-only tabs (EV drives the gun,
    // base information is the driver's settings form).
    b.hidden = (b.dataset.tab === "logs" && ROLE === "driver" && ACCESS === "viewer") ||
               (b.dataset.tab === "ev" && ROLE !== "driver") ||
               (b.dataset.tab === "evcfg" && ROLE !== "driver") ||
               (b.dataset.tab === "batteries" && ROLE !== "driver") ||
               (b.dataset.tab === "gridrewards" && ROLE !== "driver") || // [gridrewards]
               (b.dataset.tab === "base" && ROLE !== "driver");
  });
}

// ---------------------------------------------------------------- access and accounts
// (Ported from Hannes Westman's fork.)

function applyAccess(probe) {
  ACCESS = probe.access || "admin";
  if (probe && probe.emaldo_enabled !== undefined) EMALDO_ENABLED = probe.emaldo_enabled === true;
  updateGridRewardsTab();
  document.body.classList.toggle("viewer", ACCESS === "viewer");
  const who = $("whoami");
  who.hidden = !probe.user;
  who.textContent = probe.user ? probe.user + (ACCESS === "viewer" ? " · view only" : "") : "";
}

/// Disable the inputs a viewer must not change. The plan model selector stays
/// usable (it only previews), as does their own password.
function lockForViewer() {
  if (ACCESS !== "viewer") return;
  document.querySelectorAll("#plan input, #plan select, #schedule input, #schedule select, #settings input, #settings select, #base input, #base select, #authentication input, #authentication select, #solar input, #solar select, #system input, #system select")
    .forEach((e) => { if (!["pw-cur", "pw-new"].includes(e.id)) e.disabled = true; });
}

function userRow(u) {
  const name = esc(u.name);
  if (u.builtin) return `<tr><td>${name}</td><td>admin (built in)</td><td></td></tr>`;
  const option = (v) => `<option value="${v}"${u.access === v ? " selected" : ""}>${v}</option>`;
  return `<tr><td>${name}</td><td><select data-access="${name}">${option("viewer")}${option("admin")}</select></td>` +
    `<td><button class="ghost" data-reset="${name}">New password</button> <button class="ghost" data-remove="${name}">Remove</button></td></tr>`;
}

function showUsers(view) {
  $("users").innerHTML = "<tr><th>user</th><th>access</th><th></th></tr>" + view.users.map(userRow).join("");
  $("users_fault").hidden = !view.fault;
  $("users_fault").textContent = view.fault ? view.fault + " — only the built-in admin can sign in." : "";
}

async function loadUsers() {
  const r = await call("/api/v1/users");
  if (r.ok && r.j && r.j.users) showUsers(r.j);
}

async function changeUser(change, done) {
  change.admin_password = $("users_pw").value;
  if (!change.admin_password) { msg("users_msg", "Enter your password first.", "warn"); loadUsers(); return false; }
  msg("users_msg", "Saving…"); // password hashing takes a few seconds on the unit
  const r = await call("/api/v1/users", change);
  if (!r.ok) { msg("users_msg", (r.j && r.j.error) || "Not saved.", "warn"); loadUsers(); return false; }
  showUsers(r.j);
  msg("users_msg", done, "");
  return true;
}

function wireUsers() {
  $("user_add").addEventListener("click", async () => {
    const change = { action: "create", name: $("user_name").value, access: $("user_access").value, password: $("user_password").value };
    if (await changeUser(change, "User added.")) { $("user_name").value = ""; $("user_password").value = ""; }
  });
  $("users").addEventListener("change", (e) => {
    const name = e.target.dataset.access;
    if (name) changeUser({ action: "set_access", name, access: e.target.value }, "Access changed.");
  });
  $("users").addEventListener("click", (e) => {
    const { reset, remove } = e.target.dataset;
    if (reset) {
      const password = $("user_password").value;
      if (!password) return msg("users_msg", "Type the new password in the password field below, then press again.", "warn");
      changeUser({ action: "set_password", name: reset, password }, "Password changed for " + reset + ".")
        .then((ok) => { if (ok) $("user_password").value = ""; });
    }
    if (remove && confirm("Remove the user " + remove + "?")) changeUser({ action: "delete", name: remove }, "User removed.");
  });
}

// ---------------------------------------------------------------- hard limits & update
// (Ported from Hannes Westman's fork; power is entered in W, not A.)

const HL_FIELDS = [
  ["hl_min", "min_soc_percent", "minimum level", "%"],
  ["hl_max", "max_soc_percent", "maximum level", "%"],
  ["hl_load", "max_fuse_load_percent", "maximum fuse load", "%"],
  ["hl_fuse", "max_main_fuse_a", "largest main fuse", "A"],
  ["hl_power", "max_power_w", "maximum power", "W"],
];

function showHardLimits(view) {
  HL_FIELDS.forEach(([id, key]) => { $(id).value = view.limits[key]; });
  $("hl_fault").hidden = !view.fault;
  $("hl_fault").textContent = view.fault ? view.fault + " — charging and discharging are blocked." : "";
}

async function loadHardLimits() {
  const r = await call("/api/v1/hardlimits");
  if (r.ok && r.j) showHardLimits(r.j);
}

function closeHardLimitConfirm() {
  $("hl_confirm").hidden = true;
  $("hl_code_in").value = "";
  $("hl_pw2").value = "";
}

async function reviewHardLimits() {
  closeHardLimitConfirm();
  const limits = {};
  for (const [id, key, name] of HL_FIELDS) {
    if ($(id).value.trim() === "") return msg("hl_msg", "Fill in the " + name + ".", "warn");
    limits[key] = Number($(id).value);
  }
  const r = await call("/api/v1/hardlimits/propose", { password: $("hl_pw").value, limits });
  $("hl_pw").value = "";
  if (!r.ok) return msg("hl_msg", (r.j && r.j.error) || "Not accepted.", "warn");
  const changes = HL_FIELDS.filter(([, key]) => r.j.current[key] !== r.j.proposed[key])
    .map(([, key, name, unit]) => `${name}: ${r.j.current[key]} → ${r.j.proposed[key]} ${unit}`);
  $("hl_changes").textContent = changes.length ? "Changes: " + changes.join("; ") : "No value differs.";
  $("hl_code").textContent = r.j.code;
  $("hl_confirm").hidden = false;
  msg("hl_msg", "Nothing has changed yet.");
}

async function confirmHardLimits() {
  const r = await call("/api/v1/hardlimits/confirm",
    { password: $("hl_pw2").value, code: $("hl_code_in").value.trim() });
  if (!r.ok) return msg("hl_msg", (r.j && r.j.error) || "Not accepted.", "warn");
  closeHardLimitConfirm();
  showHardLimits(r.j);
  msg("hl_msg", "Hard limits changed.");
}

function wireHardLimits() {
  if (!$("hl_review")) return;
  $("hl_review").addEventListener("click", reviewHardLimits);
  $("hl_apply").addEventListener("click", confirmHardLimits);
  $("hl_cancel").addEventListener("click", () => { closeHardLimitConfirm(); msg("hl_msg", "Discarded."); });
}

let latestVersion = null;
let lastUpdate = null;
let UPDATE_CHECK_AT_LOGIN = false; // web.update_check_at_login (off by default)
/// A check made this recently by anyone is reused on page load.
const UPDATE_RECHECK_SECS = 15 * 60;
const UPDATE_HIDDEN_KEY = "update_banner_hidden";

function showUpdate(s) {
  lastUpdate = s;
  latestVersion = s.update_available ? s.latest : null;
  if ($("up_changes")) $("up_changes").hidden = !latestVersion;
  showUpdateBanner(s);
  $("up_state").innerHTML = kv([
    ["installed version", s.current],
    ["latest release", s.latest || (s.checked_at ? "–" : "not checked")],
    ["access token", s.token_set ? "saved" : "not set"],
  ]);
  $("up_install").disabled = !(latestVersion && s.installable);
  const blocked = latestVersion && !s.installable ? " (this run cannot install it)" : "";
  msg("up_msg", s.message ? s.message + blocked : "");
}

function showUpdateBanner(s) {
  const banner = $("update_banner");
  if (!banner) return;
  let hidden = false;
  try { hidden = sessionStorage.getItem(UPDATE_HIDDEN_KEY) === s.latest; } catch (e) {}
  banner.hidden = !s.update_available || hidden;
  if (s.update_available) {
    $("update_banner_text").textContent = "Version " + s.latest + " is available (installed: v" + s.current + ").";
  }
}

/// Runs at sign-in only when Setup → "Check for updates at sign-in" is on
/// (web.update_check_at_login, off by default). Viewers see the last answer.
async function checkUpdateAtLogin() {
  if (ROLE !== "driver" || !UPDATE_CHECK_AT_LOGIN) return;
  const r = await call("/api/v1/update");
  if (!r.ok || !r.j) return;
  const age = Date.now() / 1000 - (r.j.checked_at || 0);
  if (ACCESS === "admin" && r.j.token_set && age > UPDATE_RECHECK_SECS) {
    const c = await call("/api/v1/update/check", {});
    if (c.ok && c.j) return showUpdate(c.j);
  }
  showUpdate(r.j);
}

/// The small part of Markdown that CHANGES.md uses: bullet lists with
/// wrapped lines, paragraphs, **bold**, *italic* and `code`. Escaped first.
function changelogHtml(text) {
  const inline = (t) => esc(t)
    .replace(/`([^`]+)`/g, "<code>$1</code>")
    .replace(/\*\*([^*]+)\*\*/g, "<b>$1</b>")
    .replace(/(^|[^*\w])\*([^*\s][^*]*)\*/g, "$1<i>$2</i>")
    .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1");
  const blocks = [];
  let cur = null;
  for (const line of text.split("\n")) {
    const item = line.match(/^\s*[-*] (.*)$/);
    if (item) {
      if (!cur || cur.kind !== "ul") blocks.push(cur = { kind: "ul", items: [] });
      cur.items.push(item[1]);
    } else if (!line.trim()) {
      cur = null;
    } else if (cur && cur.kind === "ul" && /^\s/.test(line)) {
      cur.items[cur.items.length - 1] += " " + line.trim();
    } else if (cur && cur.kind === "p") {
      cur.text += " " + line.trim();
    } else {
      blocks.push(cur = { kind: "p", text: line.trim().replace(/^#+\s*/, "") });
    }
  }
  return blocks.map((b) => b.kind === "ul"
    ? "<ul>" + b.items.map((i) => "<li>" + inline(i) + "</li>").join("") + "</ul>"
    : "<p>" + inline(b.text) + "</p>").join("");
}

function showChangelog() {
  const s = lastUpdate;
  if (!s || !$("changelog_dlg")) return;
  $("changelog_title").textContent = "What's new in " + s.latest;
  let html = (s.changelog || []).map((e) =>
    "<h3>" + esc(e.version) + (e.date ? " <span class=\"muted small\">" + esc(e.date) + "</span>" : "") + "</h3>" +
    changelogHtml(e.text)).join("");
  if (s.changelog_truncated) html += "<p class=\"muted small\">Older changes are left out.</p>";
  if (!html) html = "<p class=\"muted\">" + esc(s.changelog_error || "No changes are listed for this version.") + "</p>";
  $("changelog_body").innerHTML = html;
  $("changelog_go").hidden = ACCESS !== "admin";
  $("changelog_dlg").showModal();
}

function goToUpdate() {
  if ($("changelog_dlg") && $("changelog_dlg").open) $("changelog_dlg").close();
  openTab("system", true);
  const card = $("up_card");
  if (card) setTimeout(() => card.scrollIntoView({ behavior: "smooth", block: "start" }), 50);
}

async function loadUpdate() {
  const r = await call("/api/v1/update");
  if (r.ok && r.j) showUpdate(r.j);
}

async function checkUpdate() {
  msg("up_msg", "Checking…");
  const r = await call("/api/v1/update/check", {});
  if (r.ok && r.j) showUpdate(r.j);
  else msg("up_msg", "Check failed.", "warn");
}

async function saveUpdateToken() {
  const r = await call("/api/v1/update/token", { password: $("up_pw").value, token: $("up_token").value });
  if (!r.ok) return msg("up_msg", (r.j && r.j.error) || "Not saved.", "warn");
  $("up_pw").value = "";
  $("up_token").value = "";
  showUpdate(r.j);
  msg("up_msg", "Token updated.");
}

async function installUpdate() {
  if (!latestVersion) return;
  $("up_install").disabled = true;
  msg("up_msg", "Installing " + latestVersion + "…");
  const r = await call("/api/v1/update/install", { password: $("up_pw").value, version: latestVersion });
  $("up_pw").value = "";
  if (!r.ok) {
    $("up_install").disabled = false;
    return msg("up_msg", (r.j && r.j.error) || "Update failed.", "warn");
  }
  msg("up_msg", r.j.message + " Reload this page in a minute.");
}

function wireUpdate() {
  if (!$("up_check")) return;
  $("up_check").addEventListener("click", checkUpdate);
  $("up_install").addEventListener("click", installUpdate);
  $("up_save_token").addEventListener("click", saveUpdateToken);
  $("up_changes").addEventListener("click", showChangelog);
  $("update_banner_changes").addEventListener("click", showChangelog);
  $("update_banner_go").addEventListener("click", goToUpdate);
  $("changelog_go").addEventListener("click", goToUpdate);
  $("changelog_close").addEventListener("click", () => $("changelog_dlg").close());
  $("update_banner_close").addEventListener("click", () => {
    try { if (lastUpdate && lastUpdate.latest) sessionStorage.setItem(UPDATE_HIDDEN_KEY, lastUpdate.latest); } catch (e) {}
    $("update_banner").hidden = true;
  });
}

// ---------------------------------------------------------------- auth

// The driver role stores one admin password; the bridge keeps a user map.
// The user name is whatever the operator typed - never a remembered value,
// which is how a form default silently overrode the input.

async function loadCreds() {
  // Offers a default name on the bridge (single operator account); the
  // driver's built-in account is "admin".
  if (ROLE !== "bridge") return;
  const r = await call("/api/v1/config");
  const names = ((r.j || {}).users) || [];
  const u = $("li_user");
  if (u && !u.value && Array.isArray(names) && names.length === 1) u.value = names[0];
}

// ---------------------------------------------------------------- vendor protection
// Issue #88: vendor apt/rootfsd/monitor files or a staged mcu_driver.ko can
// undo Driver mode. Read-only backend check; this only renders its summary.

function vendorProtectionWarning(protection) {
  if (!protection || typeof protection !== "object") return "";
  const unprotected = protection.protected === false;
  const mcuDrift = protection.mcu_module_on_disk_different === true;
  if (!unprotected && !mcuDrift) return "";
  const details = Array.isArray(protection.warnings)
    ? protection.warnings.filter((w) => typeof w === "string" && w.trim()).slice(0, 3)
    : [];
  if (details.length) {
    const body = details.join(" ");
    return /lockout/i.test(body)
      ? body
      : body + " See the lockout instructions for backup, lockout and restore steps.";
  }
  const summary = [];
  if (unprotected) {
    summary.push("Vendor app/update files are still present; lockout not applied or has been undone.");
  }
  if (mcuDrift) {
    const loaded = protection.loaded_mcu_module_version || "unknown";
    const disk = protection.disk_mcu_module_version || "unknown";
    summary.push("MCU module mismatch (loaded " + loaded + ", on disk " + disk + "); the on-disk module loads on next reboot.");
  }
  return summary.join(" ");
}

function renderVendorProtectionBanner(roleData) {
  const banner = $("vendor_protection_banner");
  if (!banner) return;
  const text = ROLE === "driver" && roleData ? vendorProtectionWarning(roleData.vendor_protection) : "";
  const textEl = $("vendor_protection_text");
  if (textEl && textEl.textContent !== text) textEl.textContent = text;
  banner.hidden = !text;
}

async function refreshVendorProtection() {
  if (ROLE !== "driver") { renderVendorProtectionBanner(null); return; }
  const r = await call("/api/v1/role");
  if (r.ok && r.j) renderVendorProtectionBanner(r.j);
}

async function boot() {
  const r = await call("/api/v1/role");
  const j = r.j || {};
  // The role decides which sign-in fields exist, so it is known before any
  // card is shown - otherwise the login card was rendered without a user
  // field and the submit fell back to a default name.
  ROLE = j.role || "";
  setBrand(j.brand);
  setFlowStyle(j.flow_style);
  setFlowUnit(j.flow_unit);
  setTheme(j.theme);
  // Access first: the Logs tab is hidden from viewers by applyRolePanes.
  applyAccess(j);
  applyRolePanes();
  renderVendorProtectionBanner(j);
  setShowSavings(j.show_savings === true);
  UPDATE_CHECK_AT_LOGIN = j.update_check_at_login === true;
  await loadCreds();
  if (j.setup_required) { show("setup"); return; }
  if (!j.authed) { show("login"); return; }
  lockForViewer();
  startApp();
}

// The logo text; textContent keeps a typed name from being read as markup.
// (Logo handling ported from Hannes Westman's fork.)
const DEFAULT_BRAND = "Local Control for Emaldo";
function setBrand(name) {
  const t = (name || "").trim() || DEFAULT_BRAND;
  document.querySelectorAll(".logo span").forEach((e) => { e.textContent = t; });
  const big = document.querySelector(".logo-lg");
  if (big) big.setAttribute("aria-label", t);
  document.title = t;
}

async function doSetup() {
  const body = {
    user: ROLE === "bridge" ? ($("su_user").value.trim() || "operator") : "admin",
    password: $("su_pw").value,
    device_name: $("su_name").value,
    broker_url: $("su_url").value,
    username: $("su_mqtt_user") ? $("su_mqtt_user").value : "",
    mqtt_password: $("su_mqtt_pass") ? $("su_mqtt_pass").value : "",
  };
  const r = await call("/api/v1/setup", body);
  if (r.ok) { $("su_pw").value = ""; msg("su-msg", "created — log in"); show("login"); $("li_user").value = body.user; }
  else msg("su-msg", "failed: " + ((r.j && r.j.error) || ("HTTP " + r.status)), "warn");
}

async function doLogin() {
  const user = ($("li_user") && $("li_user").value.trim()) || "admin";
  const r = await call("/api/v1/login", { user, password: $("li_pw").value });
  if (r.ok) { $("li_pw").value = ""; boot(); }
  else msg("li-msg", r.status === 401 ? "unknown user or wrong password" : ("log in failed: HTTP " + r.status), "warn");
}

async function doLogout() {
  await get("/api/v1/logout", {});
  lgStop();
  if (es) { es.close(); es = null; }
  clearInterval(timer);
  timer = null;
  if (app.vendorProtectionTimer) {
    clearInterval(app.vendorProtectionTimer);
    app.vendorProtectionTimer = null;
  }
  renderVendorProtectionBanner(null);
  // Another user may log in next: drop the cached history and the range.
  HIST2 = null;
  HIST = [];
  resetHistDates();
  show("login");
}

// ------------------------------------------------ external car charger (OCPP)
// Status, pause/resume and the settings of the external OCPP charge point
// (Settings → External car charger). Admin-only endpoint; viewers get 403
// and the card stays hidden. See docs/EV_CHARGER.md.
let OCPP = null;
let OCPP_READY = false;
let CFG_READY = false;

async function loadOcpp() {
  const r = await call("/api/v1/ocpp").catch(() => null);
  OCPP = r && r.ok ? r.j : null;
  OCPP_READY = true;
  renderOcpp();
}

// The car's own current, per phase. Dividing the car's watts over three
// phases shows a single-phase car at a third of its real current: 1370 W on
// L1 alone is 6.1 A, not 2.0 A. Without per-phase readings, falls back to
// watts spread over the phases the charger is set to use.
const CAR_PHASE_MIN_A = 0.5;
function carCurrent(phaseA, watts, phases) {
  const measured = Array.isArray(phaseA) ? phaseA.filter((a) => typeof a === "number") : [];
  if (measured.length) {
    const used = [];
    phaseA.forEach((a, i) => { if (typeof a === "number" && a >= CAR_PHASE_MIN_A) used.push("L" + (i + 1)); });
    return { amps: Math.max.apply(null, measured), phases: used.length === 3 ? "3 phases" : used.join("+") };
  }
  if (typeof watts === "number") return { amps: watts / (230 * (phases === 1 ? 1 : 3)), phases: "" };
  return { amps: null, phases: "" };
}
function fmtCarA(amps) {
  return amps === null || amps === undefined ? "–" : amps.toFixed(1) + " A";
}
function fmtLeft(s) {
  const h = Math.floor(s / 3600), m = Math.ceil((s % 3600) / 60);
  return h > 0 ? h + " h " + m + " min" : m + " min";
}

function renderOcpp() {
  if ($("cfg_ocpp_on") && OCPP && document.activeElement !== $("cfg_ocpp_on")) {
    $("cfg_ocpp_on").checked = !!OCPP.enabled;
  }
  updateEvTabs();
  // An enabled external OCPP charger counts as a configured EV on the Overview.
  if (snap && snap.devices && OCPP && OCPP.enabled && !snap.devices.ev) {
    applyDevices({ ...snap.devices, ev: true });
  }
  const st = $("ocpp_status");
  if (st) {
    st.textContent = !OCPP ? "not available"
      : !OCPP.enabled ? "off — enable it in Base information → General"
      : OCPP.restart_needed ? "port changed — restart the driver to open it"
      : "listening on port " + OCPP.listening_port
        + (OCPP.connected ? " — charge point connected" : " — no charge point connected");
  }
  if (!OCPP || !OCPP.enabled) return;
  const cp = OCPP.charge_point || {}, v = OCPP.vehicle || {}, s = OCPP.status || {};
  const cur = carCurrent(v.phase_a, v.power_w, OCPP.phases);
  if ($("ocpp_hdr")) $("ocpp_hdr").textContent = [cp.vendor, cp.model].filter(Boolean).join(" ");
  const modeNames = { schedule: "scheduled", cheapest: "cheapest hours", direct: "charge directly", pv_excess: "PV excess", manual: "manual" };
  if ($("ocpp_body")) $("ocpp_body").innerHTML = kv([
    ["charge point", OCPP.connected ? "connected" : "not connected"],
    ["connector", cp.connector_status || "–"],
    ["charging", cp.charging ? "yes" : "no"],
    ["mode", modeNames[OCPP.charge_mode] || "scheduled"],
    ["power", v.power_w != null ? fmtkW(v.power_w) : "–"],
    ["car current", fmtCarA(cur.amps) + (cur.phases ? " (" + cur.phases + ")" : "")],
    ["meter register", v.energy_kwh != null ? v.energy_kwh.toFixed(1) + " kWh" : "–"],
    ["limit sent", (s.sent_current_a || 0) + " A (min " + (OCPP.min_current_a ?? 6) + " A)"],
    ["price", s.price_eur_kwh != null ? s.price_level + " · " + s.price_eur_kwh.toFixed(3) + " EUR/kWh" : (s.price_level || "–")],
    ["decision", (s.reason || "–") + (OCPP.paused ? " — paused" : "")],
  ]);
  if ($("ocpp_sched")) {
    const cn = OCPP.charge_now || {};
    const cnTxt = cn.active ? " · Charge now: " + fmtLeft(cn.left_s) + " left" : "";
    $("ocpp_sched").textContent = OCPP.charge_mode === "cheapest"
      ? "Cheapest hours: " + (OCPP.target_kwh || 0) + " kWh by " + (OCPP.ready_by || "07:00") + cnTxt
      : OCPP.charge_mode === "direct"
      ? "Charges as soon as the car is plugged in, whatever the price" + cnTxt
      : OCPP.charge_mode === "schedule"
      ? "Night window " + (OCPP.night_start || "23:00") + "–" + (OCPP.night_end || "06:00")
        + " (" + (s.window_active ? "active" : "inactive") + ") · "
        + (s.schedule_allowed ? "schedule allows charging" : "schedule waits") + cnTxt
      : (cn.active ? "Charge now: " + fmtLeft(cn.left_s) + " left" : "");
  }
  if ($("ocpp_manual_row")) {
    $("ocpp_manual_row").hidden = OCPP.charge_mode !== "manual";
    const sl = $("ocpp_amps");
    if (sl) {
      sl.min = OCPP.min_current_a ?? 6;
      sl.max = OCPP.max_current_a ?? 32;
      if (document.activeElement !== sl) {
        sl.value = OCPP.manual_start_a || s.sent_current_a || sl.max;
        if ($("ocpp_amps_val")) $("ocpp_amps_val").textContent = sl.value;
      }
    }
  }
  if ($("ocpp-toggle")) $("ocpp-toggle").textContent = OCPP.paused ? "Resume charging" : "Pause charging";
  if ($("ocpp-charge-now")) {
    $("ocpp-charge-now").hidden = !!(OCPP.charge_now && OCPP.charge_now.active);
    $("ocpp-charge-now").textContent = "Charge now (" + (OCPP.charge_now_hours || 4) + " h)";
  }
  if ($("ocpp-cancel-now")) $("ocpp-cancel-now").hidden = !(OCPP.charge_now && OCPP.charge_now.active);
}

async function ocppToggle() {
  if (!OCPP) return;
  const r = await call("/api/v1/ocpp", { action: OCPP.paused ? "resume" : "pause" });
  if (r.ok) OCPP = r.j;
  msg("ocpp_msg", r.ok ? "" : "failed: " + ((r.j || {}).error || r.status), r.ok ? "" : "warn");
  renderOcpp();
}

async function ocppChargeNow(start) {
  if (!OCPP) return;
  const r = await call("/api/v1/ocpp", { action: start ? "charge_now" : "cancel_charge_now" });
  if (r.ok) OCPP = r.j;
  msg("ocpp_msg", r.ok ? (start ? "charging for " + ((OCPP && OCPP.charge_now_hours) || 4) + " hours" : "charge now cancelled") : "failed: " + ((r.j || {}).error || r.status), r.ok ? "" : "warn");
  renderOcpp();
}

async function ocppManual(start) {
  if (!OCPP) return;
  const body = start ? { action: "start", current_a: +$("ocpp_amps").value || 0 } : { action: "stop" };
  const r = await call("/api/v1/ocpp", body);
  if (r.ok) OCPP = r.j;
  msg("ocpp_msg", r.ok ? (start ? "start requested" : "stop requested") : "failed: " + ((r.j || {}).error || r.status), r.ok ? "" : "warn");
  renderOcpp();
}

async function startApp() {
  // Deep link: /plan/ (etc.) opens that tab; a fresh visit opens Overview.
  openTab(tabOfPath(location.pathname));
  renderOcppReference();
  await loadStatus();
  await loadOcpp();
  // Re-assert the deep link now that EV tab visibility is known.
  openTab(tabOfPath(location.pathname));
  if (!app.ocppTimer) app.ocppTimer = setInterval(loadOcpp, 5000);
  if (!app.vendorProtectionTimer) app.vendorProtectionTimer = setInterval(refreshVendorProtection, 60000);
  refreshVendorProtection();
  startStream();
  wireHistoryChart();
  resetHistDates();
  loadHistory().then(renderHistory);
  loadEvents();
  checkUpdateAtLogin();
}

// ---------------------------------------------------------------- status

/// Both roles answer `/api/status`; the bridge wraps the vendor front's
/// snapshot, the driver answers its telemetry state directly.
// The power flow is also shown on the sign-in view, below the form, fed by the
// one endpoint that needs no session.
const LIVE_POLL_MS = 5000;
let liveTimer = null;

function placeHero(view) {
  const hero = $("hero");
  if (!hero) return;
  clearInterval(liveTimer);
  liveTimer = null;
  if (view === "login") {
    $("login").appendChild(hero);
    hero.hidden = true; // until there are figures to show
    setHeroHint(""); // the policy's reasoning is for signed-in users
    refreshLive();
    liveTimer = setInterval(refreshLive, LIVE_POLL_MS);
  } else {
    $("overview").prepend(hero);
    hero.hidden = false;
  }
}

async function refreshLive() {
  const r = await call("/api/v1/live").catch(() => null);
  if (!liveTimer || !r) return; // signed in meanwhile, or unreachable
  const live = r.ok && r.j;
  $("hero").hidden = !live;
  if (!live) return;
  // The car is one of the figures like any other; the sign-in view shows it
  // when the live figures say there is one (see web.live_without_login for
  // whether there are any figures at all before login).
  HERO_EV = { on: !!live.ev_enabled, w: live.ev_w || 0, inLoad: true, phaseA: live.ev_phase_a || null, phases: live.ev_phases || 3, inMeter: live.ev_unmetered !== true };
  HERO_GRID = { phaseA: live.grid_phase_a || null, phaseW: live.grid_phase_w || null };
  HERO_PRICE = live.price_eur_kwh === undefined || live.price_eur_kwh === null
    ? null : { eur_kwh: live.price_eur_kwh, currency: live.price_currency || "EUR" };
  applyDevices(live.devices);
  renderHero(live.pv_w, live.grid_w, live.battery_w, live.load_w, live.soc_percent,
    "updated " + new Date(live.updated_at * 1000).toLocaleTimeString(), live.keepon_w || 0);
}

async function loadStatus() {
  const r = await call("/api/v1/status");
  if (r.status === 401) { show("login"); return; }
  // The page renders the plan controls/values from the config; make sure it is
  // loaded even if Settings was never opened (a reload otherwise applied from
  // an empty document, wiping fields to their defaults).
  if (!CFG) loadConfig().then(() => { if (CFG) preselectPlan(); });
  if (!r.ok || !r.j) return;
  if (ROLE === "bridge") renderBridge(r.j);
  else { renderDriverState(r.j); }
  if (ROLE === "bridge") renderBridgeExtras(r.j);
}

function startStream() {
  if (es) es.close();
  es = new EventSource("/api/v1/stream");
  es.onmessage = (ev) => {
    let st = null;
    try { st = JSON.parse(ev.data); } catch (e) { return; }
    // A state frame is telemetry only; the vendor status snapshot is what
    // carries `telemetry` keyed by report. Rendering a state into the bridge
    // view blanked the battery card right after page load.
    if (st.kind === "state") {
      // State frames are telemetry; the bridge view is built from the status
      // snapshot, so refresh that (coalesced to one request per second).
      if (ROLE === "bridge") {
        const now = Date.now();
        if (!app.pendingStatus && now - (app.lastStatus || 0) > 1000) {
          app.pendingStatus = true;
          call("/api/v1/status").then((r) => {
            app.pendingStatus = false;
            app.lastStatus = Date.now();
            if (r.ok && r.j) { snap = r.j; renderBridge(r.j); }
          });
        }
      } else {
        renderDriverState(st);
      }
      return;
    }
    if (ROLE === "bridge") { snap = st; renderBridge(st); }
    else { renderDriverState(st); }
  };
  clearInterval(timer);
  timer = setInterval(() => { if (!es || es.readyState === 2) loadStatus(); }, 30000);
}

// ---------------------------------------------------------------- bridge

const MODE_NAME = { auto: "Auto", optimize: "Cost optimizer", idle: "Idle", charge: "Charge", discharge: "Discharge" };
const MODE_HELP = {
  "auto": "Auto — the battery just follows its own built-in behaviour; this software does not move energy based on electricity prices. Your charge/discharge limits and the reserve still apply.",
  "schedule": "Manual schedule — the battery does what you set per quarter-hour on the Schedule tab; no planner runs. Quarter-hours you leave empty follow the battery's own behaviour.",
  "optimize": "Cost optimizer — the software watches the electricity price (and the solar forecast), charges the battery when energy is cheap and powers the home from it when energy is expensive, to lower your bill. Your reserve and limits are always respected.",
  "idle": "Idle — battery held at 0 W (no charge, no discharge).",
  "charge": "Charge — charge at the charge limit (up to the max SOC), regardless of price.",
  "discharge": "Discharge — discharge at the discharge limit (down to the reserve), regardless of price.",
};
// The Plan selector combines the mode with the Cost Optimizer's model, so a
// user can compare the two planning methods side by side before applying.
// Values: "auto", "optimize:greedy", "optimize:dp", plus the manual modes
// (advanced only). Labels are written for laypeople.
const PLAN_OPTIONS_BASIC = [
  ["auto", "Auto"],
  ["schedule", "Manual schedule"],
  ["optimize:greedy", "Quick"],
  ["optimize:dp", "Optimal"],
  ["optimize:simple", "Simple"],
  ["optimize:patient", "Patient"],
];
const PLAN_OPTIONS_ADV = PLAN_OPTIONS_BASIC.concat([
  ["idle", "Idle"],
  ["charge", "Charge"],
  ["discharge", "Discharge"],
]);
// The built-in options plus every other planner the host registers
// (GET /api/v1/planners), so a plugin planner can be shown and applied too.
let planOptsFetch = null;
// Idle / Charge / Discharge are not plans: they stay out of the list, which
// shows one only while it is the applied mode (set over MQTT or the API), so
// the list never claims a mode the battery is not in.
function planOptions() {
  const manual = PLAN_OPTIONS_ADV.slice(PLAN_OPTIONS_BASIC.length);
  const current = typeof appliedMode === "function" ? appliedMode() : "";
  const base = PLAN_OPTIONS_BASIC.concat(manual.filter(([v]) => v === current));
  if (!PLANNERS.length && !planOptsFetch) {
    planOptsFetch = call("/api/v1/planners").then((r) => {
      if (r.ok && r.j && Array.isArray(r.j.planners)) {
        if (!PLANNERS.length) PLANNERS = r.j.planners;
        if (typeof r.j.recommended === "string") RECOMMENDED = r.j.recommended;
        fillModeSelect();
        syncPlanPlannerSettings(false);
        refreshPlanView();
      } else {
        planOptsFetch = null; // e.g. not signed in yet: ask again later
      }
    });
  }
  const extra = PLANNERS
    .filter((p) => !base.some(([v]) => v === "optimize:" + p.id))
    .map((p) => ["optimize:" + p.id, p.label]);
  return base.slice(0, PLAN_OPTIONS_BASIC.length).concat(extra, base.slice(PLAN_OPTIONS_BASIC.length))
    .map(([v, label]) => [v, v === "optimize:" + RECOMMENDED ? label + " (recommended)" : label]);
}
// "(recommended)" after the planner's name in the explanations, too.
function markRecommended() {
  document.querySelectorAll("#p_mode_explain .rec").forEach((el) => {
    el.textContent = el.dataset.planner === RECOMMENDED ? " (recommended)" : "";
  });
}
// One line per plugin planner under the Mode list, in its own words.
function explainPluginPlanners() {
  const box = $("p_mode_plugins");
  if (!box) return;
  box.textContent = "";
  for (const p of PLANNERS) {
    if (PLAN_OPTIONS_BASIC.some(([v]) => v === "optimize:" + p.id)) continue;
    const line = document.createElement("p");
    const name = document.createElement("b");
    name.textContent = p.label;
    const rec = document.createElement("span");
    rec.className = "rec";
    rec.dataset.planner = p.id;
    line.append(name, rec, " — " + (p.description || "an added planner; it does not describe itself."));
    box.appendChild(line);
  }
}
// Mode key ("auto"/"optimize"/"idle"/...) from a combined selector value.
function planOptMode(v) { return (v || "").split(":")[0]; }
// Planner key ("greedy"/"dp") from a combined selector value (optimize only).
function planOptPlanner(v) { const parts = (v || "").split(":"); return parts[1] || "greedy"; }

const MODES_BASIC = ["auto", "optimize"];
const MODES_ALL = ["auto", "optimize", "idle", "charge", "discharge"];

// Plain-language help for the Cost Optimizer's planning method.
const PLANNER_HELP = {
  "greedy": "Quick heuristic: charges in clearly cheap quarters and discharges in clearly expensive ones. Fast, easy to follow, and captures most of the savings.",
  "dp": "Full cost-optimal plan: works out the cheapest possible schedule for the whole planning horizon at once, taking the buy and sell prices, solar and your usage into account. Uses a little more CPU but typically saves a bit more.",
};

// ---------------------------------------------------------------- advanced

function advOn() { return document.body.classList.contains("adv"); }
function setAdv(on) {
  document.body.classList.toggle("adv", on);
  try { localStorage.setItem("emaldo_adv", on ? "1" : "0"); } catch (e) {}
  const t = $("adv-toggle");
  if (t) t.classList.toggle("on", on);
  // Rebuild the option list for the new level, keeping the current selection.
  fillModeSelect();
}
/// Rebuild the Plan selector's option list for the current level (basic vs
/// advanced). Does NOT change the user's current selection unless `select` is
/// given — so a background status refresh never yanks the choice back to the
/// applied value.
function fillModeSelect(select) {
  const sel = $("p_mode");
  if (!sel) return;
  const opts = planOptions();
  // Labels count too: "(recommended)" can move once /api/v1/planners answers.
  const have = Array.from(sel.options).map((o) => o.value + "|" + o.textContent);
  const want = opts.map(([v, label]) => v + "|" + label);
  const same = have.length === want.length && want.every((v) => have.includes(v));
  if (!same) {
    const cur = sel.value;
    sel.innerHTML = opts.map(([v, label]) => `<option value="${v}">${label}</option>`).join("");
    explainPluginPlanners();
    markRecommended();
    if (cur) sel.value = cur;
  }
  if (select !== undefined && document.activeElement !== sel) sel.value = select;
}

function renderBridge(s) {
  snap = s;
  const tele = s.telemetry || {};
  const pf = tele.power_flow && tele.power_flow.value;
  const bat = tele.battery && tele.battery.value;
  const first = bat && bat.items && bat.items[0];

  $("soc").textContent = first ? first.soc + "%" : "–";
  $("soc-sub").innerHTML = first
    ? kv([["SOH", first.soh + "%"], ["energy", Math.round(first.current_energy_wh) + " / " + first.full_energy_wh + " Wh"],
          ["voltage", (first.voltage_mv / 1000).toFixed(1) + " V"], ["current", (first.current_ma / 1000).toFixed(1) + " A"],
          ["cycles", first.cycle_count], ["module", first.barcode || first.id_info]])
    : '<span class="muted">no battery read yet</span>';

  $("power").innerHTML = pf
    ? kv([["battery", kw(pf.battery_w) + (pf.battery_w > 0 ? " charging" : pf.battery_w < 0 ? " discharging" : " idle")],
          ["solar", kw(pf.solar_w)],
          ["grid", kw(pf.grid_w) + (pf.grid_w > 0 ? " import" : pf.grid_w < 0 ? " export" : "")],
          ["load", kw((pf.addition_load_w || 0) + (pf.other_load_w || 0))],
          ["EV", kw(pf.ev_w)],
          ["third-party PV", pf.thirdparty_pv_on ? "on" : "off"],
          ["sampled", ago(tele.power_flow.ts, s.now)]])
    : '<span class="muted">no power read yet</span>';

  const t = s.today || {};
  $("today").innerHTML = kv([["date", t.date], ["charged", t.charged_wh + " Wh"], ["discharged", t.discharged_wh + " Wh"],
    ["imported", t.imported_wh + " Wh"], ["exported", t.exported_wh + " Wh"], ["solar", t.solar_wh + " Wh"], ["load", t.load_wh + " Wh"]]);

  $("conn").innerHTML = kv([
    ["vendor app", ago(s.app_last_seen, s.now) + " seen"],
    ["Home Assistant", s.ha_age_s === null || s.ha_age_s === undefined ? "never" : s.ha_age_s + " s ago"],
    ["logins", s.logins],
    ["relay frames", s.relay && s.relay.frames],
    ["device end", s.relay && s.relay.device_end ? "seen" : "not seen"],
    ["API hits", Object.values(s.hits || {}).reduce((a, n) => a + n, 0)],
  ]);

  // Hero: the vendor module's own numbers. The cloud reports no prices,
  // so a cost unit falls back to watts here.
  HERO_PRICE = null;
  const ev = pf ? (pf.ev_w || 0) : 0;
  // The cloud has no "charger fitted" flag: show the car while it draws.
  // Its load figures leave the car out, and it has no per-phase meter feed.
  HERO_EV = { on: ev > 20, w: ev, inLoad: false, phaseA: null, phases: 3, inMeter: true };
  HERO_GRID = { phaseA: null, phaseW: null };
  applyDevices(s.devices);
  renderHero(
    pf ? pf.solar_w : null,
    pf ? pf.grid_w : null,
    pf ? pf.battery_w : null,
    pf ? (pf.addition_load_w || 0) + (pf.other_load_w || 0) : null,
    first ? first.soc : null,
    pf ? "updated " + ago(tele.power_flow.ts, s.now) + (ev ? " · EV " + kw(ev) : "") : "no power read yet",
    pf ? (pf.keepon_w || 0) : 0,
  );

  renderBridgeExtras(s);
  renderPolicy(s.optimizer || { policy: { mode: (s.mode_status && s.mode_status.mode) || "" } }, s);
}

function renderBridgeExtras(s) {
  const tele = s.telemetry || {};
  const bat = tele.battery && tele.battery.value;
  const first = bat && bat.items && bat.items[0];

  const alarms = [];
  (s.errors || []).forEach((e) => alarms.push("settings: " + e));
  const inv = s.accessories && s.accessories.inverter;
  (Array.isArray(inv) ? inv : []).forEach((i) => {
    ["battery_exceptions", "inverter_exceptions", "grid_exceptions", "system_exceptions", "mppt_exceptions", "present_exceptions", "dc_exceptions"]
      .forEach((k) => { if (i[k]) alarms.push(i.id_info + " " + k + "=0x" + i[k].toString(16)); });
  });
  if (first && first.faults) alarms.push("battery faults=0x" + first.faults.toString(16));
  $("alarms").innerHTML = alarms.length ? alarms.map((a) => '<div class="warn">' + esc(a) + "</div>").join("")
    : '<span class="muted">none reported</span>';

  $("temps").innerHTML = first
    ? kv([["BMS", first.bms_temp_c + " °C"], ["electrode A", first.electrode_a_temp_c + " °C"], ["electrode B", first.electrode_b_temp_c + " °C"]])
    : '<span class="muted">no read yet</span>';

  const treeEl = $("s_tree");
  if (treeEl) {
    let t = treeGroup("Battery",
      treeRow("State of charge", "<b>" + (first ? first.soc + " %" : "–") + "</b>") +
      treeRow("Power", first ? fmtkW(first.current_ma * first.voltage_mv / 1e6) : "–") +
      treeRow("Voltage / current", first ? (first.voltage_mv / 1000).toFixed(2) + " V · " + (first.current_ma / 1000).toFixed(1) + " A" : "–") +
      treeRow("Energy", first ? Math.round(first.current_energy_wh) + " / " + first.full_energy_wh + " Wh" : "–"));
    const items = (bat && bat.items) || [];
    if (items.length) {
      t += treeGroup("Packs (" + items.length + ")",
        items.map((x) => treeRow("Pack " + (x.slot != null ? x.slot : "?"),
          (x.soc || 0) + "% · " + ((x.voltage_mv || 0) / 1000).toFixed(2) + " V · " + (x.soh || 0) + "% SOH")).join(""), false);
    }
    t += treeGroup("Vendor front",
      treeRow("app seen", ago(s.app_last_seen, s.now)) +
      treeRow("logins", s.logins) +
      treeRow("relay frames", s.relay && s.relay.frames));
    treeEl.innerHTML = t;
  }

  const sess = (s.relay && s.relay.sessions) || [];
  $("sessions").innerHTML = sess.length
    ? "<table><tr><th>end</th><th>addr</th><th>age</th><th>role</th></tr>" + sess.map((x) =>
      `<tr><td class="mono small">${esc(x.end_id)}</td><td class="mono small">${esc(x.addr)}</td><td>${x.age_s} s</td><td>${x.device ? "module" : "app"}</td></tr>`).join("") + "</table>"
    : '<span class="muted">no E2E sessions</span>';

  const m = s.mode_status || {};
  const badge = $("mode");
  badge.textContent = (m.pinned ? "local mode" : "vendor mode") + " · bridge";
  badge.className = "badge " + (m.pinned ? "ok" : "warn");
  $("foot").textContent = `${s.name || ""} ${s.model || ""} · ${s.timezone || ""} · uptime ${Math.round((s.uptime_s || 0) / 60)} min`;
  const hi = $("ha-info");
  if (hi) hi.textContent = `${location.hostname}:${(s.relay && s.relay.port) || 1051} (e2e) / ${s.ui_port || 4443} (UI)`;
}

// ---------------------------------------------------------------- driver

function renderDriverState(st) {
  if (!st || !st.battery) return;
  snap = st;
  window.LASTSTATE = st;
  applyDevices(st.devices);
  // "price now" for the cost unit: the first of the next slots is the current one.
  const slot0 = st.prices && st.prices.next_slots && st.prices.next_slots[0];
  HERO_PRICE = slot0 ? { eur_kwh: slot0.eur_kwh, currency: st.prices.currency || "EUR" } : null;
  const pv   = (st.pv && st.pv.power_w) || 0;
  // A charger the grid meter cannot see (Settings → External car charger,
  // "draw passes the grid meter" unchecked) adds its own power to what the
  // meter reports for the grid and for the house.
  const ocppW = OCPP && OCPP.enabled && OCPP.in_grid_meter === false
    ? ((OCPP.vehicle && OCPP.vehicle.power_w) || 0) : 0;
  const grid = ((st.grid && st.grid.net_w) || 0) + ocppW;
  const bat  = st.battery.power_w || 0;
  const load = ((st.load && st.load.net_w) || 0) + ocppW;
  const soc  = st.battery.soc_percent ?? 0;
  const pol = st.policy || {};

  $("soc").textContent = soc.toFixed(1) + "%";
  const dr = st.derate || {};
  $("soc-sub").innerHTML = kv([
    ["power", fmtkW(bat) + (bat > 50 ? " charging" : bat < -50 ? " discharging" : " idle")],
    ["water", st.can && st.can.water_since
      ? "WATER IN THE CABINET — " + (st.can.water_status || "check it")
      : (st.can && (st.can.water_wet_hold || st.can.water_startup_hold)
        ? "Water protection hold — " + (st.can.water_status || "checking cabinets")
        : undefined)],
    ["sleep", st.sleep && st.sleep.sleeping ? "yes — inverters off" : undefined],
    ["voltage", (st.battery.voltage_v || 0).toFixed(2) + " V"],
    ["current", (st.battery.current_a || 0).toFixed(1) + " A"],
    ["temperature", (st.battery.temp_c || 0).toFixed(1) + " °C"],
    ["remaining", Math.round(st.battery.remaining_wh || 0) + " / " + Math.round(st.battery.capacity_wh || 0) + " Wh"],
    ["health / cycles", Math.round(st.battery.soh_percent || 0) + " % · " + (st.battery.cycle_count || 0)],
    ["protection", dr.enabled === false ? "off"
      : (dr.limit && dr.limit !== "no limit") ? dr.level + "% — " + dr.limit : "no limit"],
    ["applied power", dr.enabled === false ? undefined
      : fmtkW(dr.applied_w || 0) + (dr.requested_w !== undefined && dr.requested_w !== dr.applied_w
        ? " (requested " + fmtkW(dr.requested_w) + ")" : "")],
  ]);
  $("power").innerHTML = kv([
    ["solar", fmtkW(pv)], ["grid", fmtkW(grid) + (grid > 0 ? " import" : grid < 0 ? " export" : "")],
    ["battery", fmtkW(bat)], ["load", fmtkW(load)],
    ["EV", (st.ev && st.ev.enabled) ? fmtkW(st.vehicle_w || 0) : undefined],
    ["external charger", OCPP && OCPP.enabled
      ? fmtkW((OCPP.vehicle && OCPP.vehicle.power_w) || 0)
        + (OCPP.connected ? (OCPP.in_grid_meter === false ? " — not on the grid meter" : "") : " — no charge point")
      : undefined],
    ["ext. PV", (st.external_pv && st.external_pv.enabled)
      ? (st.external_pv.connected ? fmtkW(st.external_pv.ac_power_w) + " — " + esc(st.external_pv.status)
        : "not connected" + (st.external_pv.error ? " (" + esc(st.external_pv.error) + ")" : "")) : undefined],
    ["fuses", (pol.fuse && pol.fuse.enabled) !== true ? undefined
      : (pol.fuse.limiting ? "limiting — held below " + pol.fuse.limit_a.toFixed(1) + " A"
        : "ok ≤ " + pol.fuse.limit_a.toFixed(1) + " A")
        + (pol.fuse.meter_ok ? "" : " — no fresh meter data, not charging")],
    ["updated", new Date((st.updated_at || 0) * 1000).toLocaleTimeString()],
  ]);
  refreshRate();
  refreshSavings();
  renderBoost(pol);
  if (!TODAY_TOTALS) refreshTodayTotals();
  $("today").innerHTML = kv([
    ["mode", MODE_NAME[appliedMode()] || appliedMode() || "Auto"],
    ["price now", st.prices && st.prices.next_slots && st.prices.next_slots[0]
      ? fmtPrice(st.prices.next_slots[0].eur_kwh) : "–"],
    ["PV forecast today", st.solar && st.solar.kwp ? (st.solar.today_kwh || 0).toFixed(1) + " kWh" : "–"],
    ["house today", TODAY_TOTALS ? fpKwh(TODAY_TOTALS.load_kwh) : undefined],
    ["grid in / out today", TODAY_TOTALS ? fpKwh(TODAY_TOTALS.grid_in_kwh) + " / " + fpKwh(TODAY_TOTALS.grid_out_kwh) : undefined],
    ["battery in / out today", TODAY_TOTALS ? fpKwh(TODAY_TOTALS.bat_in_kwh) + " / " + fpKwh(TODAY_TOTALS.bat_out_kwh) : undefined],
    ["solar today", TODAY_TOTALS && TODAY_TOTALS.pv_kwh > 0 ? fpKwh(TODAY_TOTALS.pv_kwh) : undefined],
  ]);
  $("conn").innerHTML = kv([
    ["MCU", (st.mcu && st.mcu.present) ? "present" : "absent"],
    ["CAN", st.can && st.can.enabled ? (st.can.iface || "can0") + " · " + (st.can.frames || 0) + " frames" : "off"],
    ["grid meter", st.meter && st.meter.available ? "available" : "absent"],
    ["faults", (st.faults && st.faults.length) ? st.faults.join(", ") : "none"],
  ]);
  $("d_sources").innerHTML = kv([
    ["packs", st.battery.modules ? st.battery.modules + " via CAN BMS" : "none"],
    ["inverters", (st.inverters || []).map((i) => i.index + (i.running ? "✓" : "✗")).join(" ") || "–"],
  ]);

  // EV node in the flow graph + a Power row, only when a charger is present.
  // `hidden` is not an IDL attribute on SVG elements (only on HTML), so the
  // attribute must be toggled directly — `n.hidden = false` would leave the
  // node invisible forever.
  const gunOn = !!(st.ev && st.ev.enabled);
  const evOn = HERO_DEVICES.ev || gunOn || !!(OCPP && OCPP.enabled);
  const veh = st.vehicle_w || 0;
  const nEv = $("n_ev");
  if (nEv) nEv.toggleAttribute("hidden", !evOn);
  const ocppOnly = OCPP && OCPP.enabled && (!st.ev || !st.ev.charging_w);
  const evPhaseA = ocppOnly && OCPP.vehicle ? OCPP.vehicle.phase_a : null;
  const evPhases = ocppOnly && OCPP.phases ? OCPP.phases : ((CFG && CFG.hardware && CFG.hardware.ev_phases) || 3);
  HERO_EV = { on: veh > 20, w: veh, inLoad: true, phaseA: evPhaseA, phases: evPhases, inMeter: !(OCPP && OCPP.in_grid_meter === false) };
  HERO_GRID = {
    phaseA: st.meter && st.meter.available ? st.meter.current_a : null,
    phaseW: st.meter && st.meter.available ? st.meter.power_w : null,
  };
  if ($("v_ev")) $("v_ev").textContent = fiVehicleVal(veh, evPhaseA, evPhases);
  setArc("a_ev", evOn && Math.abs(veh) > 20);
  renderHero(pv, grid, bat, load, soc,
    "updated " + new Date((st.updated_at || 0) * 1000).toLocaleTimeString() +
    " · MCU " + (st.mcu && st.mcu.present ? "present" : "absent") +
    (gunOn ? " · EV " + fmtkW(veh) : "") +
    (OCPP && OCPP.enabled ? " · charger " + fmtkW((OCPP.vehicle && OCPP.vehicle.power_w) || 0) : "") +
    (st.faults && st.faults.length ? " · FAULTS: " + st.faults.join(", ") : ""),
    st.keepon_w || 0);

  // Device tree, the same grouping the original page had.
  let tree = "";
  tree += treeGroup("Battery",
    treeRow("State of charge", "<b>" + (st.battery.soc_percent || 0).toFixed(1) + " %</b>") +
    treeRow("Power", fmtkW(st.battery.power_w)) +
    treeRow("Voltage / current", (st.battery.voltage_v || 0).toFixed(2) + " V · " + (st.battery.current_a || 0).toFixed(1) + " A") +
    treeRow("Temperature", (st.battery.temp_c || 0).toFixed(1) + " °C") +
    treeRow("Remaining", Math.round(st.battery.remaining_wh || 0) + " / " + Math.round(st.battery.capacity_wh || 0) + " Wh") +
    treeRow("Health / cycles", (st.battery.soh_percent || 0).toFixed(0) + " % · " + (st.battery.cycle_count || 0)) +
    treeRow("Heating", (st.battery.heat_film_active ? "films heating" : "idle") +
      (st.battery.heat_film_mode && st.battery.heat_film_mode !== "auto"
        ? " · mode " + st.battery.heat_film_mode : "")));
  const packs = (st.can && st.can.batteries) || [];
  if (packs.length) {
    tree += treeGroup("Packs (" + packs.length + ")",
      packs.map((x) => treeRow("Pack " + x.cabinet + "·" + x.position,
        (x.soc_percent || 0) + "% · " + ((x.voltage_mv || 0) / 1000).toFixed(2) + " V · " +
        ((x.current_ma || 0) / 1000).toFixed(2) + " A" +
        (x.heat_film_heating ? " · heating" : ""))).join(""), false);
  }
  let inv = (st.inverters || []).map((i) => treeRow("Inverter " + i.index, (i.running ? "running" : "off") +
    (i.fan_raw == null ? "" : " · fan " + (i.fan_raw === 1 ? "on" : i.fan_raw === 0 ? "off" : "status " + i.fan_raw)))).join("");
  inv += treeRow("MCU", (st.mcu && st.mcu.present) ? "present" : "absent");
  tree += treeGroup("Inverters &amp; MCU", inv);
  let src = treeRow("Grid meter", st.meter && st.meter.available
    ? (st.meter.import_kwh || 0).toFixed(2) + " kWh in · " + (st.meter.export_kwh || 0).toFixed(2) + " kWh out" : "absent");
  if (st.prices && st.prices.area) src += treeRow("Prices", st.prices.area + " · now " +
    (st.prices.next_slots && st.prices.next_slots[0] ? st.prices.next_slots[0].eur_kwh.toFixed(3) + " " + (st.prices.currency || "") : "–"));
  if (st.solar && st.solar.kwp) src += treeRow("PV forecast", st.solar.kwp.toFixed(2) + " kWp · " + (st.solar.today_kwh || 0).toFixed(1) + " kWh today");
  tree += treeGroup("Sources", src);
  const stEl = $("s_tree");
  if (stEl) stEl.innerHTML = tree;

  const fgEl = $("fuseguard_status");
  if (fgEl) {
    const fg = pol.fuse;
    fgEl.textContent = !fg || !fg.enabled ? "off"
      : "limit " + (fg.limit_a || 0).toFixed(1) + " A per phase · now " +
        (fg.meter_ok ? (fg.phase_a || []).map((a) => a.toFixed(1)).join(" / ") + " A"
          : "no fresh meter data — charging is stopped") +
        (fg.limiting ? " · limiting" : "") +
        (fg.planning_charge_w ? " · plans for " + fg.planning_charge_w + " W" : "");
  }
  const xpEl = $("extpv_status");
  if (xpEl) {
    const xp = st.external_pv;
    xpEl.textContent = !xp || !xp.enabled ? "off"
      : xp.connected ? (xp.model || "?") + " — " + (xp.status || "") + " · " +
        fmtkW(xp.ac_power_w || 0) + " AC · " + (xp.lifetime_kwh || 0).toFixed(0) + " kWh lifetime"
      : "not connected" + (xp.error ? ": " + xp.error : "");
  }
  const hfEl = $("heatfilm_status");
  if (hfEl) {
    const b = st.battery || {};
    hfEl.textContent = (b.heat_film_active ? "films heating" : "idle") +
      " · mode " + (b.heat_film_mode || "auto") +
      " · coldest pack " + (b.temp_min_c || 0).toFixed(1) + " °C";
  }

  const badge = $("mode");
  badge.textContent = "direct control · driver";
  badge.className = "badge ok";
  $("foot").textContent = `uptime ${Math.round((st.uptime_s || 0) / 60) || "–"} min`;

  const raw = st.raw || {};
  const keys = Object.keys(raw).sort();
  let html = "<tr><th>block</th><th>value</th></tr>";
  for (const k of keys) html += '<tr><td><code>' + esc(k) + "</code></td><td><code>" + esc(raw[k]) + "</code></td></tr>";
  $("s_raw").innerHTML = keys.length ? html : "";

  renderPolicy({ policy: pol, actuator: st.control || {}, prices: st.prices, solar: st.solar }, null);
  if ($("phasebal_status")) {
    const ps = pol.phase_setpoints_w || [], mp = (st.meter || {}).power_w || [];
    const mok = st.meter && st.meter.available, ca = (st.meter || {}).current_a || [];
    const amps = mok && ca.length === 3 ? " (" + ca.map((a) => a.toFixed(1)).join(" / ") + " A measured)" : "";
    $("phasebal_status").textContent = ps.length === 3
      ? "Now: inverters " + ps.join(" / ") + " W, grid phases " + mp.join(" / ") + " W" + amps + "."
      : (mp.length === 3 ? "Now: equal thirds, grid phases " + mp.join(" / ") + " W" + amps + "." : "");
  }
  renderGridSlotNow(st);
  renderEv(st.ev);
  renderGridRewards(st); // [gridrewards]
  if (!$("batteries").hidden) renderBatteries(st);
}

// ---------------------------------------------------------------- EV card

// Which chargers are configured in Base information → General. The Energy
// "EV charging" tab and Settings "EV charger" tab appear when either is on,
// and each tab shows the sections for the chargers that are enabled.
function evChargers() {
  const hw = CFG && CFG.hardware;
  const po = CFG && CFG.policy && CFG.policy.ocpp_charger;
  return {
    gun: hw ? hw.ev_enabled !== false : !!(snap && snap.ev && snap.ev.enabled !== false),
    ocpp: OCPP ? !!OCPP.enabled : !!(po && po.enabled),
  };
}

function updateEvTabs() {
  const { gun, ocpp } = evChargers();
  const any = gun || ocpp;
  for (const name of ["ev", "evcfg"]) {
    const tab = document.querySelector('nav button[data-tab="' + name + '"]');
    if (!tab) continue;
    tab.hidden = ROLE !== "driver" || (CFG_READY && OCPP_READY && !any);
    // Only redirect away once config and OCPP state are both known.
    if (CFG_READY && OCPP_READY && !any && tab.classList.contains("on")) show("overview");
  }
  if ($("ev_gun_cards")) $("ev_gun_cards").hidden = !gun;
  if ($("ev_gun_settings")) $("ev_gun_settings").hidden = !gun;
  if ($("ocpp-card")) $("ocpp-card").hidden = !ocpp;
  if ($("ocpp_settings")) $("ocpp_settings").hidden = !ocpp;
  if ($("ev_both_card")) $("ev_both_card").hidden = !(gun && ocpp);
  updateDualEvWarning();
}

// Mirrors ev_control::dual_charger_warning using the live form values so the
// warning appears as soon as "Allow both chargers at once" is ticked.
function dualEvWarningText() {
  const hw = (CFG && CFG.hardware) || {};
  const fg = (CFG && CFG.policy && CFG.policy.fuse_guard) || {};
  const gunOn = $("cfg_ev_present") ? $("cfg_ev_present").checked : hw.ev_enabled !== false;
  const ocppOn = $("cfg_ocpp_on") ? $("cfg_ocpp_on").checked : !!(OCPP && OCPP.enabled);
  const both = $("cfg_ev_allow_both") ? $("cfg_ev_allow_both").checked : !!hw.ev_allow_both;
  if (!(gunOn && ocppOn && both)) return "";
  const numOr = (id, fallback) => {
    const el = $(id);
    const v = el ? parseInt(el.value, 10) : NaN;
    return Number.isFinite(v) ? v : fallback;
  };
  const gunMax = Math.min(16, numOr("ev_max_a", hw.ev_max_current_a || 16) || 16);
  const ocppMax = numOr("cfg_ocpp_a", (OCPP && OCPP.max_current_a) || 16);
  const sum = gunMax + ocppMax;
  const fuse = numOr("cfg_fuseguard_a", fg.main_fuse_a || 0);
  if (fuse === 0) {
    return "Warning: both chargers may run at the same time, but no household main fuse is set. Set your main fuse (A) under Base information → Battery and planner → Main fuse guard so both chargers are limited safely.";
  }
  if (fuse < sum) {
    return "Warning: both chargers may draw up to " + sum + " A per phase together (built-in " + gunMax +
      " A + OCPP " + ocppMax + " A), which is above your " + fuse + " A household fuse. The fuse guard will throttle or pause them when household load is high.";
  }
  return "";
}

function renderEvFuseSummary() {
  const el = $("ev_fuse_summary");
  if (!el) return;
  const fg = (CFG && CFG.policy && CFG.policy.fuse_guard) || {};
  const a = $("cfg_fuseguard_a") ? (+$("cfg_fuseguard_a").value || 0) : (fg.main_fuse_a || 0);
  const pct = $("cfg_fuseguard_pct") ? (+$("cfg_fuseguard_pct").value || 80) : (fg.limit_percent ?? 80);
  el.textContent = a > 0
    ? "The main fuse guard caps both EV chargers too: " + a + " A per phase at " + pct + " % (" + (a * pct / 100).toFixed(1) + " A). Change the main fuse or limit under Base information → Battery and planner → Main fuse guard."
    : "No main fuse is set: the built-in charger is not capped by the main fuse. Set it under Base information → Battery and planner → Main fuse guard.";
}

function updateDualEvWarning() {
  const w = dualEvWarningText();
  for (const id of ["ev_dual_warn", "evcfg_dual_warn", "ocpp_dual_warn"]) {
    const el = $(id);
    if (!el) continue;
    el.textContent = w;
    el.hidden = !w;
  }
}

/// How to word an unanswered charger. While the inverters are asleep the
/// charger rail is off too, so an unanswered gun is expected and "offline"
/// would wrongly suggest a fault; laymen just see "off". Any other unanswered
/// poll is a genuine problem and keeps the plainer "offline".
function evOfflineLabel(st) {
  return !!(st && st.sleep && st.sleep.sleeping) ? "off" : "offline";
}

function renderEv(ev) {
  const body = $("ev_body"), pill = $("ev_pill");
  if (!body) return;
  updateEvTabs();
  const hw = (CFG && CFG.hardware) || {};
  if ($("ev_charge_now")) $("ev_charge_now").textContent = "Charge now (" + (hw.ev_charge_now_hours || 4) + " h)";
  const amps = $("ev_amps");
  if (amps) amps.max = hw.ev_max_current_a || 16;
  if (hw.ev_enabled === false) {
    if ($("ev_manual")) $("ev_manual").hidden = true;
    if (pill) { pill.textContent = "off"; pill.className = "pill"; }
    return;
  }
  if ($("ev_manual")) $("ev_manual").hidden = false;
  if (!ev) return;
  const sess = ev.session || "idle";
  const charging = (ev.charging_w || 0) > 50;
  const offLabel = evOfflineLabel(snap);
  if (pill) {
    pill.textContent = ev.online ? (charging ? "charging" : sess) : offLabel;
    pill.className = "pill " + (charging ? "ok" : ev.online || offLabel === "off" ? "" : "warn");
  }
  const stTxt = ev.online
    ? (ev.ready ? "ready" : "idle") + " · state 0x" + (ev.state || 0).toString(16).padStart(2, "0")
    : offLabel === "off" ? "off"
    : "offline" + (ev.last_error ? " (" + esc(ev.last_error) + ")" : "");
  const modes = { manual: "manual", pv_excess: "PV excess", cheapest: "cheapest hours", scheduled: "scheduled" };
  body.innerHTML = kv([
    ["session", esc(sess) + (ev.manual ? " (manual)" : "")],
    ["status", esc(stTxt)],
    ["charging power", charging ? fmtkW(ev.charging_w) : "—"],
    ["current", (ev.target_current_a || 0) + " A set · " + (ev.max_current_a || 0) + " A max" +
      (ev.desired_current_a ? " · policy wants " + ev.desired_current_a + " A" : "")],
    ["mode", modes[ev.mode] || ev.mode || (ev.auto ? "auto" : "manual")],
    ["fuse headroom", ev.fuse_headroom_a ? ev.fuse_headroom_a + " A allowed now" : "no fuse limit"],
    ["charger", (ev.serial ? esc(ev.serial) : "?") + (ev.version ? " · fw " + esc(ev.version) : "")],
    ["blocked", ev.blocked_reason ? esc(ev.blocked_reason) : undefined],
  ]);
  if ($("ev_cn_left")) {
    const left = ev.charge_now_left_s || 0;
    $("ev_cn_left").hidden = left <= 0;
    if (left > 0) $("ev_cn_left").textContent = "Charge now: " + fmtLeft(left) + " remaining.";
  }
  if (amps && document.activeElement !== amps) {
    amps.value = Math.min(+amps.max || 16, ev.target_current_a || 6);
    const v = $("ev_amps_val"); if (v) v.textContent = amps.value;
  }
}

async function loadEvConfig() {
  const r = await call("/api/v1/config");
  const j = r.j || {};
  const hw = j.hardware || {};
  const mode = hw.ev_charge_mode || "manual";
  if ($("ev_mode")) $("ev_mode").value = mode;
  if ($("ev_ready_by")) $("ev_ready_by").value = hw.ev_ready_by || "07:00";
  if ($("ev_target_kwh")) $("ev_target_kwh").value = hw.ev_target_kwh || 0;
  if ($("ev_min_a")) $("ev_min_a").value = hw.ev_min_current_a ?? 6;
  if ($("ev_max_a")) $("ev_max_a").value = hw.ev_max_current_a || 0;
  if ($("ev_window")) $("ev_window").value = hw.ev_window || "";
  if ($("ev_sched_mode")) $("ev_sched_mode").value = hw.ev_sched_mode || "follow_schedule";
  if ($("ev_outside_mode")) $("ev_outside_mode").value = hw.ev_outside_mode || "not_high";
  if ($("ev_charge_now_h")) $("ev_charge_now_h").value = hw.ev_charge_now_hours ?? 4;
  if ($("ev_iot_button")) $("ev_iot_button").value = hw.ev_iot_button || "off";
  if ($("ev_iot_hold")) $("ev_iot_hold").value = (hw.ev_iot_hold_s ?? 1.0);
  applyEvUi(mode);
}

function applyEvUi(mode) {
  if ($("ev_target_box")) $("ev_target_box").style.display = (mode === "cheapest") ? "" : "none";
  if ($("ev_sched_box")) $("ev_sched_box").style.display = (mode === "scheduled") ? "" : "none";
  // Manual is the only mode you start by hand; the auto modes start
  // themselves when their condition is met.
  if ($("ev_start_box")) $("ev_start_box").hidden = mode !== "manual";
}

/// The external charger's rows follow its mode the same way: Cheapest hours
/// wants the target, Scheduled wants the window and price rules.
function applyOcppUi(mode) {
  if ($("ocpp_target_box")) $("ocpp_target_box").style.display = (mode === "cheapest") ? "" : "none";
  const sched = mode === "schedule";
  for (const id of ["ocpp_window_row", "ocpp_sched_mode_row", "ocpp_outside_mode_row"]) {
    if ($(id)) $(id).style.display = sched ? "" : "none";
  }
}

async function evSaveConfig() {
  if (!CFG || !CFG.hardware) await loadEvConfig();
  const r0 = await call("/api/v1/config");
  const base = r0.j || {};
  const c = JSON.parse(JSON.stringify(base));
  c.hardware = Object.assign(c.hardware || {}, {
    ev_charge_mode: $("ev_mode").value,
    // Auto modes start by themselves; Manual is started with the button.
    ev_auto_start: true,
    ev_ready_by: $("ev_ready_by").value || "",
    ev_target_kwh: +$("ev_target_kwh").value || 0,
    ev_min_current_a: Math.max(6, Math.min(16, +$("ev_min_a").value || 6)),
    ev_max_current_a: +$("ev_max_a").value || 0,
    ev_window: ($("ev_window").value || "").trim(),
    ev_sched_mode: $("ev_sched_mode") ? $("ev_sched_mode").value : "follow_schedule",
    ev_outside_mode: $("ev_outside_mode") ? $("ev_outside_mode").value : "not_high",
    ev_charge_now_hours: Math.max(1, Math.min(24, +$("ev_charge_now_h").value || 4)),
    ev_iot_button: $("ev_iot_button") ? $("ev_iot_button").value : "off",
    ev_iot_hold_s: $("ev_iot_hold") ? (+$("ev_iot_hold").value || 1.0) : 1.0,
  });
  const r = await putConfig(c, base);
  const j = r.j || {};
  msg("ev_settings_msg", r.ok ? "saved" : ("failed: " + (j.error || r.status)), r.ok ? "" : "warn");
  if (r.ok) { CFG = c; applyEvUi($("ev_mode").value); loadStatus(); }
}

/// "Allow both chargers at once" saves itself on change; it sits in the
/// EV charger settings tab under "Charging with both chargers".
async function evAllowBothSave() {
  const r0 = await call("/api/v1/config");
  const base = r0.j || {};
  const c = JSON.parse(JSON.stringify(base));
  c.hardware = Object.assign(c.hardware || {}, {
    ev_allow_both: $("cfg_ev_allow_both").checked,
  });
  const r = await putConfig(c, base);
  const j = r.j || {};
  const el = $("ev_both_msg");
  if (el) {
    el.textContent = r.ok ? "saved" : "failed: " + (j.error || r.status);
    el.hidden = false;
    if (r.ok) setTimeout(() => { el.hidden = true; }, 2000);
  }
  if (r.ok) { CFG = c; updateDualEvWarning(); loadStatus(); }
}

async function evCmd(body, okText) {
  msg("ev_msg", "…");
  const r = await call("/api/v1/ev", body);
  const j = r.j || {};
  const ok = r.ok && j.ok !== false;
  msg("ev_msg", ok ? (okText || (j.result || "ok")) : "failed: " + (j.error || r.error || ("HTTP " + r.status)), ok ? "" : "warn");
  if (ok) loadStatus();
}

function wireEv() {
  if ($("ev_start")) $("ev_start").addEventListener("click", () => evCmd({ cmd: "start", amps: +$("ev_amps").value || 0 }, "start requested — watch the car and status"));
  if ($("ev_charge_now")) $("ev_charge_now").addEventListener("click", () => evCmd({ cmd: "charge_now", amps: +$("ev_amps").value || 0 }, "Charge now started"));
  if ($("ev_stop")) $("ev_stop").addEventListener("click", () => evCmd({ cmd: "stop" }, "stop sent"));
  if ($("ev_amps")) {
    $("ev_amps").addEventListener("input", () => { const v = $("ev_amps_val"); if (v) v.textContent = $("ev_amps").value; });
    $("ev_amps").addEventListener("change", () => evCmd({ cmd: "current", amps: +$("ev_amps").value || 0 }, $("ev_amps").value + " A — used when charging"));
  }
  if ($("ev_save_settings")) $("ev_save_settings").addEventListener("click", evSaveConfig);
  if ($("ev_mode")) $("ev_mode").addEventListener("change", () => applyEvUi($("ev_mode").value));
  if ($("cfg_ocpp_mode")) $("cfg_ocpp_mode").addEventListener("change", () => applyOcppUi($("cfg_ocpp_mode").value));
  if ($("cfg_ev_allow_both")) $("cfg_ev_allow_both").addEventListener("change", evAllowBothSave);
  for (const id of ["cfg_ev_present", "cfg_ocpp_on", "cfg_ev_allow_both"]) {
    if ($(id)) $(id).addEventListener("change", updateEvTabs);
  }
  for (const id of ["cfg_fuseguard_a", "cfg_fuseguard_pct", "ev_max_a", "cfg_ocpp_a"]) {
    if ($(id)) $(id).addEventListener("input", () => { renderEvFuseSummary(); updateDualEvWarning(); });
  }
}

// ---------------------------------------------------------------- currency
// (Ported from Hannes Westman's fork.)
// The planner works in the market currency (EUR). The page can show kronor
// instead, using Nord Pool's rate for each delivery day as the driver reports
// it. The choice is the "Show prices in" setting.

const RATE_MAX_AGE_MS = 15 * 60 * 1000;
const RATE_RETRY_MS = 60 * 1000;
// currency: what to show; rate: shown units per market unit, for today.
let FX = { currency: null, rate: null, at: 0 };
let fxTriedAt = 0;

// The newest day's rate that is not in the future, else any known one.
function currentRate(slots, now) {
  const known = slots.filter((s) => s.rate > 0);
  const started = known.filter((s) => s.start <= now);
  const pick = started.length ? started[started.length - 1] : known[0];
  return pick ? pick.rate : null;
}

async function refreshRate() {
  const now = Date.now();
  if (now - FX.at < RATE_MAX_AGE_MS || now - fxTriedAt < RATE_RETRY_MS) return;
  fxTriedAt = now;
  const seconds = Math.floor(now / 1000);
  const r = await call("/api/v1/prices/range?from=" + (seconds - 86400) + "&to=" + (seconds + 900));
  if (!r.ok || !r.j || !r.j.display_currency) return;
  const rate = currentRate(r.j.slots || [], seconds);
  FX = { currency: r.j.display_currency, rate, at: rate === null ? 0 : now };
  refreshPriceTexts();
}

// Asks again right away, after the setting changed.
function resetRate() {
  FX = { currency: null, rate: null, at: 0 };
  fxTriedAt = 0;
  refreshRate();
}

function marketCurrency() {
  const p = window.LASTSTATE && window.LASTSTATE.prices;
  return (p && p.currency) || "EUR";
}

// Whether amounts are converted; false while no rate is known.
function converting() {
  return FX.rate !== null && FX.currency !== marketCurrency();
}

function priceUnit() {
  const currency = converting() ? FX.currency : marketCurrency();
  return currency === "SEK" || currency === "DKK" ? "kr" : currency;
}
// `rate` is the delivery day's own rate when the caller has it.
function toShownPrice(value, rate) { return converting() ? value * (rate || FX.rate) : value; }
function fmtPrice(value) { return toShownPrice(value).toFixed(2) + " " + priceUnit() + "/kWh"; }
function fmtMoney(value) { return value == null ? "?" : toShownPrice(value).toFixed(2) + " " + priceUnit(); }

// Rewrites the "<number> EUR" amounts in texts composed by the driver.
function convertEurText(text, rate) {
  if (!rate) return text;
  return String(text).replace(/(-?\d+(?:\.\d+)?) EUR\b(?!\/MWh)/g, (all, n) => (n * rate).toFixed(2) + " kr");
}
function localPriceText(text) {
  return convertEurText(text, converting() && FX.currency === "SEK" && marketCurrency() === "EUR" ? FX.rate : null);
}

function exchangeNote() {
  if (converting()) return "Nord Pool rate: 1 " + marketCurrency() + " = " + FX.rate.toFixed(2) + " " + priceUnit();
  return FX.currency && FX.currency !== marketCurrency() ? "no exchange rate yet, showing " + marketCurrency() : "prices in " + priceUnit();
}

// The settings are stored in EUR; show what each one is in kronor.
const EUR_SETTINGS = ["cfg_tariff_markup", "cfg_tariff_hourly_extra", "cfg_tariff_export_fee",
  "cfg_tariff_export_floor", "cfg_wear", "cfg_opt_spread"];

// Money fields are stored in EUR but entered and shown in the display
// currency. data-eur keeps the stored value, data-rate the rate shown with.
function moneyRate() { return converting() ? FX.rate : 1; }
function updateKrHints() {
  const r = moneyRate();
  for (const id of EUR_SETTINGS) {
    const el = $(id);
    if (!el) continue;
    if (!el.dataset.wired) {
      el.dataset.wired = "1";
      el.addEventListener("input", () => {
        const v = parseFloat(el.value);
        if (isFinite(v)) el.dataset.eur = v / (parseFloat(el.dataset.rate) || 1);
      });
    }
    const eur = el.dataset.eur !== undefined ? parseFloat(el.dataset.eur) : parseFloat(el.value);
    if (!isFinite(eur)) continue;
    el.dataset.eur = eur;
    el.dataset.rate = r;
    el.value = +(eur * r).toFixed(4);
  }
  document.querySelectorAll(".cur").forEach((e) => { e.textContent = priceUnit(); });
}
function moneyEur(id, d) {
  const el = $(id);
  const v = el ? parseFloat(el.value) : NaN;
  return isNaN(v) ? d : v / (parseFloat(el.dataset.rate) || 1);
}

// ---------------------------------------------------------------- saved today
// Opt-in (web.show_savings): while off, the card stays hidden and the page
// never asks the unit for it. The figures follow the 5-minute history
// samples, so asking more often than that would only repeat them.

const SAVINGS_POLL_MS = 5 * 60 * 1000;
let SHOW_SAVINGS = false;
let SAV = { day: null, at: 0 };

function setShowSavings(on) {
  SHOW_SAVINGS = !!on && ROLE === "driver";
  const card = $("savings_card");
  if (card) card.hidden = !SHOW_SAVINGS;
  if (!SHOW_SAVINGS) SAV = { day: null, at: 0 };
}

async function refreshTodayTotals() {
  const r = await call("/api/v1/history/rollups");
  if (r.ok && r.j) TODAY_TOTALS = r.j.today || null;
}

async function refreshSavings(force) {
  if (!SHOW_SAVINGS || (!force && Date.now() - SAV.at < SAVINGS_POLL_MS)) return;
  SAV.at = Date.now();
  const r = await call("/api/v1/savings/today");
  if (!r.ok || !r.j || !r.j.day) return;
  SAV.day = r.j.day;
  renderSavings();
}

function renderSavings() {
  const d = SAV.day;
  if (!d || !$("sav_big")) return;
  if (!d.samples) {
    $("sav_big").textContent = "–";
    $("sav_sub").innerHTML = kv([["", "no history recorded since midnight yet"]]);
    return;
  }
  const hhmm = (t) => new Date(t * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  $("sav_big").textContent = fmtMoney(d.saved);
  $("sav_sub").innerHTML = kv([
    ["paid for grid power", fmtMoney(d.paid)],
    ["without the battery", fmtMoney(d.without_battery)],
    ["in the battery", Math.abs(d.stored_kwh) < 0.05 ? undefined
      : (d.stored_kwh > 0 ? "+" : "−") + Math.abs(d.stored_kwh).toFixed(1) + " kWh at " + fmtPrice(d.stored_price)],
    ["counted", (d.first_sample - d.from > 900 ? "from " + hhmm(d.first_sample) : "from midnight") + " to " + hhmm(d.last_sample)],
    ["prices", d.tariff ? "with your tariff" : "spot only (tariff off)"],
  ]);
}



function refreshPriceTexts() {
  updateKrHints();
  renderSavings();
  if (window.LASTSTATE && ROLE === "driver") renderDriverState(window.LASTSTATE);
}

// ---------------------------------------------------------------- plan
// The chart (history backdrop, "now" marker, click-to-read, drag-to-pan,
// selectable spans) is ported from Hannes Westman's fork:
// github.com/klaparp/local-control-for-emaldo.

// The house consumption the plan counts on: the rest of today and tomorrow,
// with the forecast outdoor temperature when the heating term is in use.
function renderLoadForecast(pol) {
  const el = $("c_loadfc");
  if (!el) return;
  const lf = pol.load_forecast;
  const planning = Array.isArray((pol.plan || {}).slots) && pol.plan.slots.length > 0;
  if (!lf || !planning || !(lf.tomorrow_kwh > 0 || lf.today_rest_kwh > 0)) { el.hidden = true; return; }
  const kwh = (v) => (v >= 100 ? Math.round(v) : v.toFixed(1)) + " kWh";
  const deg = (v) => (v === null || v === undefined) ? "" : " at about " + v.toFixed(0) + " °C outdoors";
  let text = "Expected house consumption: " + kwh(lf.today_rest_kwh) + " for the rest of today" + deg(lf.today_rest_temp_c)
    + ", " + kwh(lf.tomorrow_kwh) + " tomorrow" + deg(lf.tomorrow_temp_c) + ".";
  if (!lf.learned) text += " Not enough recorded history yet, so this is the current load held flat; it becomes a learned day profile after a few days.";
  else if (lf.temp_adjusted) text += " Learned from your history, plus " + Math.round(lf.w_per_degree) + " W per degree below " + lf.below_c + " °C.";
  else text += " Learned from your recorded history.";
  el.textContent = text;
  el.hidden = false;
}

function renderPolicy(o, bridgeSnap) {
  const pol = o.policy || {}, ctl = o.actuator || {};
  const shownOpt = appliedPlanOption();
  $("c_mode").textContent = shownOpt === "schedule" ? "Manual schedule" : (MODE_NAME[appliedMode()] || appliedMode() || "Auto");
  if (Date.now() - SCHED.at > 60000) loadSchedState();
  $("c_setpoint").textContent = fmtW(pol.setpoint_w);
  // Plain language first; the technical strings live in the advanced
  // "Technical details" fold.
  const grRev = pol.plan && pol.plan.balancing_revenue_eur > 0.004 ? " · expected balancing revenue " + pol.plan.balancing_revenue_eur.toFixed(2) + " €" : ""; // [gridrewards]
  $("c_reason").textContent = (pol.summary || pol.reason || "") + grRev;
  setHeroHint(pol.summary || "");
  $("c_last").textContent = ctl.last_plain || (ctl.last_result ? "last: " + ctl.last_result : "");
  renderLoadForecast(pol);
  const rr = $("c_reason_raw");
  if (rr) rr.textContent = pol.reason ? "reason: " + pol.reason : "";
  const lr = $("c_last_raw");
  if (lr) lr.textContent = ctl.last_result ? "last write: " + ctl.last_result : "";
  // Writing is the normal state; only read-only mode is worth a banner.
  $("c_writes").hidden = !!ctl.writes_enabled;
  if (!ctl.writes_enabled) {
    $("c_writes").textContent = "READ-ONLY (writes disabled)";
    $("c_writes").style.background = "#7a2e2e";
  }
  $("c_wcount").textContent = ctl.write_count ?? 0;
  $("c_modehelp").textContent = MODE_HELP[shownOpt === "schedule" ? "schedule" : pol.mode] || "";
  // Keep the option list in sync with the basic/advanced level, but do not
  // override the user's current selection on every status tick. The chart is
  // drawn by refreshPlanView(), which honours the selection (applied plan or
  // preview for a model that has not been applied yet).
  fillModeSelect();
  // The selector follows whatever plan the engine is actually on. Normally it
  // is already there; after a page (re)load or an Apply it is re-synced, and if
  // the plan changed from elsewhere (MQTT/HA, another tab) the selector moves
  // too instead of showing a stale model. It never overrides a selection the
  // user is in the middle of making.
  // The status now agrees with what was applied: stop overriding it.
  if (snap && snap.policy && lastAppliedMode && snap.policy.mode === lastAppliedMode) lastAppliedMode = null;
  if (snap && snap.policy && lastAppliedPlanner && snap.policy.planner === lastAppliedPlanner) lastAppliedPlanner = null;
  const psel = $("p_mode");
  if (psel && psel.dataset.applied !== appliedPlanOption() && !planAppying) {
    preselectPlan();
  }
  refreshPlanView();
  const links = $("c_links");
  if (links) links.innerHTML = '<a href="#plan">Plan</a> <a href="#schedule">Schedule</a>';
}
// The planner the engine is running. The status carries it straight from the
// config each policy tick, so it is authoritative even before (or without) the
// settings document being loaded. Falls back to the config copy.
function appliedPlanner() {
  const fromStatus = snap && snap.policy && snap.policy.planner;
  if (fromStatus && planOptions().some(([v]) => v === "optimize:" + fromStatus)) return fromStatus;
  if (lastAppliedPlanner) return lastAppliedPlanner;
  return (CFG && CFG.policy && CFG.policy.optimizer && CFG.policy.optimizer.planner) || "greedy";
}

// The mode the engine is on, preferring what the page just applied (an Apply
// the engine has not picked up yet, or a first render right after it before
// the status confirms it — it must never show the previous mode in between).
function appliedMode() {
  // State::default() has an empty mode until the first policy tick; fall
  // through to the config in that window instead of showing "Auto".
  const fromStatus = snap && snap.policy && snap.policy.mode;
  if (fromStatus && (fromStatus === "auto" || MODES_ALL.includes(fromStatus))) return fromStatus;
  if (lastAppliedMode) return lastAppliedMode;
  return (CFG && CFG.policy && CFG.policy.mode) || "auto";
}

// The selector value for the plan the engine is on ("auto", "optimize:greedy",
// "optimize:dp", or a manual mode).
function appliedPlanOption() {
  const mode = appliedMode();
  // Manual schedule runs as auto mode; the table (or the saved choice) tells
  // the two apart.
  if (mode === "auto" && (SCHED.manual || SCHED.active)) return "schedule";
  return mode === "optimize" ? "optimize:" + appliedPlanner() : mode;
}

// Point the Plan selector at the applied plan and remember what it shows, so
// later status ticks only re-sync when the applied plan changes (or the user
// asked for a re-sync after applying something).
function preselectPlan() {
  const sel = $("p_mode");
  if (!sel) return;
  const want = appliedPlanOption();
  fillModeSelect(want);
  sel.dataset.applied = want;
  planInited = true;
}

// Draw the plan for the option currently chosen in the Plan selector: the
// applied plan when it matches (including its options), otherwise a live
// preview from the backend with the current Plan-page option values, without
// applying anything. Auto shows an explicit "no forecast" panel.
let previewPlan = null;      // last previewed plan (for redraw on resize)
let previewKey = "";         // planner id + settings the preview was computed for
let previewInFlight = "";
let previewBusyRetries = 0;

function plannerSpecs(id) {
  const p = PLANNERS.find((x) => x.id === id);
  return (p && p.settings) || [];
}

function savedPlannerSettings(id) {
  const ps = (CFG && CFG.policy && CFG.policy.optimizer && CFG.policy.optimizer.planner_settings) || {};
  return ps[id] || {};
}

function resolvePlannerVals(id, stored) {
  const out = {};
  for (const s of plannerSpecs(id)) {
    out[s.key] = stored && stored[s.key] !== undefined ? stored[s.key] : s.default;
  }
  return out;
}

function resetPlanPlannerValues() {
  const ps = (CFG && CFG.policy && CFG.policy.optimizer && CFG.policy.optimizer.planner_settings) || {};
  PLAN_PLANNER_VALUES = JSON.parse(JSON.stringify(ps));
  const box = $("p_planner_settings");
  if (box) delete box.dataset.planner;
}

function planSettings(id) {
  const box = $("p_planner_settings");
  if (!box || box.dataset.planner !== id || box.style.display === "none") {
    return resolvePlannerVals(id, PLAN_PLANNER_VALUES[id] || {});
  }
  return collectPlannerBox(box);
}

function syncPlanPlannerSettings(force) {
  const wrap = $("p_planner_settings_wrap"), box = $("p_planner_settings");
  if (!wrap || !box) return;
  const opt = $("p_mode") ? $("p_mode").value : "auto";
  const mode = planOptMode(opt), id = planOptPlanner(opt);
  const specs = mode === "optimize" ? plannerSpecs(id) : [];
  if (!specs.length) {
    wrap.style.display = "none";
    box.style.display = "none";
    box.innerHTML = "";
    delete box.dataset.planner;
    return;
  }
  wrap.style.display = "";
  if (!force && box.dataset.planner === id) return;
  fillPlannerBox(box, id, PLAN_PLANNER_VALUES[id] || {}, (pid, vals) => {
    PLAN_PLANNER_VALUES[pid] = vals;
    previewPlan = null;
    previewKey = "";
    refreshPlanView();
  });
}

async function refreshPlanView() {
  syncPlanPlannerSettings(false);
  const sel = $("p_mode");
  const opt = sel ? sel.value : "auto";
  const mode = planOptMode(opt);
  const planner = planOptPlanner(opt);
  const appliedMode = (snap && snap.policy && snap.policy.mode) || "";
  const applied = appliedPlanner();
  const settings = mode === "optimize" ? planSettings(planner) : {};
  const savedSettings = mode === "optimize" ? resolvePlannerVals(planner, savedPlannerSettings(planner)) : {};
  const sameSettings = JSON.stringify(settings) === JSON.stringify(savedSettings);
  const matches = mode === appliedMode && (mode !== "optimize" || (planner === applied && sameSettings));
  const key = planner + ":" + JSON.stringify(settings);
  if (mode !== "optimize") {
    previewBusyRetries = 0;
    // No plan to show, but the recorded history and the prices still are.
    renderPlanner({ policy: { plan: { slots: [] }, mode }, recordedOnly: true });
    return;
  }
  if (matches && snap && snap.policy && snap.policy.plan && snap.policy.plan.slots && snap.policy.plan.slots.length) {
    previewBusyRetries = 0;
    renderPlanner({ policy: snap.policy });
    return;
  }
  // Non-applied model or changed planner options: show the cached preview if
  // it is for this exact planner+settings, else fetch it once (never refetch
  // on every status tick).
  if (previewPlan && previewKey === key) {
    previewBusyRetries = 0;
    renderPlanner({ policy: { plan: previewPlan, mode: "optimize" } });
    setPlanNote("Preview — " + planLabel(planner) + " (not applied). Click “Apply policy” to use it.");
    return;
  }
  if (previewInFlight === key) return; // already fetching this preview
  previewInFlight = key;
  showPlanMessage("Computing “" + planLabel(planner) + "” preview…");
  const r = await call("/api/v1/preview", { planner, mode: "optimize", settings });
  if (previewInFlight === key) previewInFlight = "";
  const j = r.j || {};
  if (r.status === 409 || j.busy === true) {
    // Another planner run held the single-flight lock. Do not cache a greedy
    // stand-in under this model's key and do not stack CPU work: retry only
    // while the user still has this exact preview selected.
    showPlanMessage("Another planner preview is running — retrying…");
    if (previewBusyRetries < 20) {
      previewBusyRetries += 1;
      const retryKey = key;
      setTimeout(() => {
        const s = $("p_mode");
        const nowOpt = s ? s.value : "auto";
        const nowMode = planOptMode(nowOpt), nowPlanner = planOptPlanner(nowOpt);
        const nowSettings = nowMode === "optimize" ? planSettings(nowPlanner) : {};
        const nowKey = nowPlanner + ":" + JSON.stringify(nowSettings);
        if (nowKey !== retryKey) return; // user moved on: drop stale retry
        refreshPlanView();
      }, 400);
    } else {
      showPlanMessage("Planner busy — select the model again to retry preview.");
    }
    return;
  }
  previewBusyRetries = 0;
  if (!r.ok) { showPlanMessage("Preview failed: " + (j.error || r.status)); return; }
  if (j.plannable && j.plan && j.plan.slots && j.plan.slots.length) {
    previewPlan = j.plan;
    previewKey = key;
    // The user may have changed the selection or options while the fetch was
    // in flight: only draw when the current selection still matches.
    const nowOpt = $("p_mode") ? $("p_mode").value : "auto";
    const nowMode = planOptMode(nowOpt), nowPlanner = planOptPlanner(nowOpt);
    if (nowMode === "optimize" && nowPlanner === planner
        && JSON.stringify(planSettings(nowPlanner)) === JSON.stringify(settings)) {
      renderPlanner({ policy: { plan: previewPlan, mode: "optimize" } });
      setPlanNote("Preview — " + planLabel(planner) + " (not applied). Click “Apply policy” to use it.");
    }
  } else {
    showPlanMessage("No forecast available yet (need prices and, ideally, a PV forecast).");
  }
}

// After the user applies a policy the engine picks it up on its next tick. The
// selector should keep showing the plan the user chose, and the graph should
// not keep showing the preview of the other model in the meantime: point both
// at the chosen plan, and let the next status tick confirm it.
function onPolicyApplied() {
  previewPlan = null;
  previewKey = "";
  previewInFlight = "";
  planInited = false;
  const sel = $("p_mode");
  if (sel) {
    const v = sel.value;
    sel.dataset.applied = planOptMode(v) === "optimize" ? "optimize:" + planOptPlanner(v) : v;
  }
}

function planLabel(planner) {
  if (planner === "dp") return "Optimal plan";
  if (planner === "simple") return "Simple plan";
  if (planner === "patient") return "Patient plan";
  const plugin = planner !== "greedy" && PLANNERS.find((p) => p.id === planner);
  if (plugin) return plugin.label;
  return "Quick plan";
}
function setPlanNote(text) {
  const note = $("planner_note");
  if (note) note.textContent = text;
}

// Replace the plan chart with a short message (no graph).
function showPlanMessage(text) {
  const svg = $("planner");
  if (svg) { svg.innerHTML = ""; }
  const note = $("planner_note");
  if (note) note.textContent = text;
}

// Time span shown by the Plan graph, in local calendar days. It ends with the
// last day that has published prices, so it moves on when tomorrow's arrive.
function planWindow(days, now, publishedTomorrow, planSlots) {
  const d = new Date(now * 1000);
  const midnight = (offset) => new Date(d.getFullYear(), d.getMonth(), d.getDate() + offset);
  const last = publishedTomorrow ? 2 : 1;
  let end = midnight(last).getTime() / 1000;
  // The planner may reach past the published day-ahead into its estimated
  // tail (up to ~24 h); include it, capped at the end of the third day.
  if (planSlots && planSlots.length) {
    const lastEnd = Math.max(...planSlots.map((s) => s.start)) + 900;
    const dayAfter = midnight(last + 1).getTime() / 1000;
    if (lastEnd > end && lastEnd <= dayAfter + 3600) end = Math.min(lastEnd, dayAfter);
  }
  return [midnight(last - days).getTime() / 1000, end];
}

// `prices.tomorrow` is compared with the date here: just after midnight the
// driver may still call the new day "tomorrow" until its next refresh.
function hasTomorrowPrices(prices, now) {
  const d = new Date(now * 1000);
  const today = d.getFullYear() + "-" + String(d.getMonth() + 1).padStart(2, "0") + "-" + String(d.getDate()).padStart(2, "0");
  return !!(prices && prices.tomorrow && prices.tomorrow > today);
}

// Mean of the recorded samples in each `step` seconds, as {t, bat, pv, soc}.
// `sleep` is the majority vote of the bucket's samples: the policy's sleep
// slot had the inverters off, so zeros there are intentional.
function bucketSamples(samples, step, from, until) {
  const buckets = new Map();
  for (const s of samples) {
    if (s.t < from || s.t >= until) continue;
    const t = s.t - (s.t % step);
    const b = buckets.get(t) || { t, n: 0, bat: 0, pv: 0, soc: 0, sleep: 0 };
    b.n += 1; b.bat += s.bat; b.pv += s.pv; b.soc += s.soc;
    b.sleep += s.sleep ? 1 : 0;
    buckets.set(t, b);
  }
  return Array.from(buckets.values()).sort((a, b) => a.t - b.t)
    .map((b) => ({ t: b.t, bat: b.bat / b.n, pv: b.pv / b.n, soc: b.soc / b.n, sleep: b.sleep * 2 > b.n }));
}

// Published prices where there are any; the plan fills in the rest.
function planPrices(published, plan, from, to) {
  const byStart = new Map(plan.map((s) => [s.start, { t: s.start, price: s.price, estimated: !!s.estimated }]));
  for (const p of published) byStart.set(p.start, { t: p.start, price: p.import, rate: p.rate, estimated: false });
  return Array.from(byStart.values()).filter((p) => p.t >= from && p.t < to).sort((a, b) => a.t - b.t);
}

// SVG polylines through `points`, broken where data is missing.
function gappedLines(points, maxGap, x, y, attrs) {
  const runs = [];
  points.forEach((p, i) => {
    if (!i || p.t - points[i - 1].t > maxGap) runs.push([]);
    runs[runs.length - 1].push(x(p.t).toFixed(1) + "," + y(p.v).toFixed(1));
  });
  return runs.map((r) => '<polyline points="' + r.join(" ") + '" fill="none" ' + attrs + "/>").join("");
}

// Vertical "now" line, with the local time.
function planNowMarker(x, from, to, top, bottom, now) {
  if (now < from || now >= to) return "";
  const at = x(now).toFixed(1);
  const d = new Date(now * 1000);
  const time = [d.getHours(), d.getMinutes()].map((v) => String(v).padStart(2, "0")).join(":"); // 24 h, like the axis
  return '<line x1="' + at + '" y1="' + top + '" x2="' + at + '" y2="' + bottom + '" stroke="#ff5c5c" stroke-width="1.5"/>'
    + '<text x="' + (+at + 3) + '" y="' + (top + 22) + '" fill="#ff5c5c" font-size="10">now ' + time + "</text>";
}

// Day separators and time labels; fewer of them the longer the span.
function planTimeAxis(x, from, to, top, bottom) {
  const days = Math.round((to - from) / 86400);
  const labelEvery = days > 10 ? 5 : 1;
  const hours = days <= 2 ? [0, 6, 12, 18] : days <= 4 ? [0, 12] : [0];
  // Theme text colour at low opacity, so the lines show in light mode too.
  const line = (at, opacity) => '<line x1="' + at + '" y1="' + top + '" x2="' + at + '" y2="' + bottom + '" stroke="var(--fg)" stroke-opacity="' + opacity + '" stroke-width="1"/>';
  let g = "";
  let day = 0;
  const first = new Date(from * 1000);
  first.setMinutes(0, 0, 0);
  if (first.getTime() / 1000 < from) first.setHours(first.getHours() + 1);
  for (const d = first; d.getTime() / 1000 < to; d.setHours(d.getHours() + 1)) {
    const h = d.getHours();
    if (!hours.includes(h)) continue;
    const at = x(d.getTime() / 1000).toFixed(1);
    g += line(at, h === 0 ? 0.25 : 0.09);
    // The first label starts at the line, clear of the price unit beside it.
    const anchor = +at - x(from) < 15 ? "start" : "middle";
    if (days <= 4) g += '<text x="' + at + '" y="' + (bottom + 16) + '" fill="var(--mut)" font-size="10" text-anchor="' + anchor + '">' + String(h).padStart(2, "0") + ":00</text>";
    if (h === 0 && day++ % labelEvery === 0) {
      const label = days <= 4 ? { weekday: "short", day: "numeric", month: "short" } : { day: "numeric", month: "short" };
      const yAt = days <= 4 ? top + 10 : bottom + 16;
      g += '<text x="' + (+at + 3) + '" y="' + yAt + '" fill="var(--mut)" font-size="9">' + d.toLocaleDateString(undefined, label) + "</text>";
    }
  }
  return g;
}

// What the graph shows. `pan` is how far (s) it is dragged back in time from
// the default window, `selected` the clicked time. Recorded data is loaded for
// a wider range than the window, so a drag has something to uncover.
const PLANHIST = {
  days: 2, zoom: false, pan: 0, selected: null, drag: null, view: null, plan: null,
  loaded: [0, 0], stamp: "", request: 0, published: [], samples: [], error: "",
};
// Parts of the plan chart the user has hidden by clicking their name in the legend.
const PLAN_LAYERS = ["pv", "price", "charge", "discharge", "sleep", "selfuse", "idle", "override", "soc"];
PLANHIST.hidden = new Set((() => {
  try { return JSON.parse(localStorage.getItem("lce_plan_hidden") || "[]").filter((k) => PLAN_LAYERS.includes(k)); } catch (e) { return []; }
})());
function planShows(layer) { return !PLANHIST.hidden.has(layer); }
function markPlanLayers() {
  document.querySelectorAll("#planner_wrap [data-layer]").forEach((el) => el.classList.toggle("off", PLANHIST.hidden.has(el.dataset.layer)));
}
function wirePlanLayers() {
  document.querySelectorAll("#planner_wrap [data-layer]").forEach((el) => el.addEventListener("click", () => {
    const k = el.dataset.layer;
    if (PLANHIST.hidden.has(k)) PLANHIST.hidden.delete(k); else PLANHIST.hidden.add(k);
    try { localStorage.setItem("lce_plan_hidden", JSON.stringify([...PLANHIST.hidden])); } catch (e) { /* private mode */ }
    markPlanLayers();
    redrawPlan();
  }));
  markPlanLayers();
}
const PLAN_ZOOM_BACK_SECS = 6 * 3600;
const PLAN_HISTORY_SECS = 31 * 86400; // as far back as the driver serves prices

// Never further back than there is data, and never further ahead than the
// planner has estimated (pan is negative when dragged toward the future).
function clampPan(pan, from, to, planEnd) {
  const most = Math.max(0, from - (to - PLAN_HISTORY_SECS));
  const least = planEnd && planEnd > to ? -Math.ceil((planEnd - to) / 900) * 900 : 0;
  return Math.min(most, Math.max(least, Math.round(pan / 900) * 900));
}

// The time under a horizontal chart position, or null outside the plot.
function timeAtPosition(view, px) {
  const share = (px - view.pad) / (view.width - 2 * view.pad);
  return share < 0 || share >= 1 ? null : view.from + share * (view.to - view.from);
}

async function loadPlanHistory(stamp, from, to) {
  PLANHIST.stamp = stamp;
  PLANHIST.loaded = [from, to];
  const request = ++PLANHIST.request;
  const span = "?from=" + from + "&to=" + to;
  const [prices, history] = await Promise.all([
    call("/api/v1/prices/range" + span),
    call("/api/v1/history/range" + span),
  ]);
  if (PLANHIST.request !== request) return; // another range was asked meanwhile
  PLANHIST.published = (prices.ok && prices.j && prices.j.slots) || [];
  PLANHIST.samples = (history.ok && history.j && history.j.samples) || [];
  const missing = ((prices.j && prices.j.missing) || []).length;
  PLANHIST.error = !prices.ok || !history.ok ? "some recorded data could not be loaded"
    : missing ? "prices for " + missing + " day(s) could not be fetched" : "";
  refreshPlanView();
}

function markPlanSpan() {
  document.querySelectorAll("#plan_span button[data-days]").forEach((b) => b.classList.toggle("on", !PLANHIST.zoom && +b.dataset.days === PLANHIST.days));
  const z = $("plan_zoom");
  if (z) z.classList.toggle("on", PLANHIST.zoom);
}

function setPlanDays(days) {
  PLANHIST.days = days;
  PLANHIST.zoom = false;
  PLANHIST.pan = 0;
  PLANHIST.stamp = "";
  markPlanSpan();
  refreshPlanView();
}

function togglePlanZoom() {
  PLANHIST.zoom = !PLANHIST.zoom;
  PLANHIST.pan = 0;
  PLANHIST.stamp = "";
  markPlanSpan();
  refreshPlanView();
}

function selectionMarker(x, from, to, top, bottom) {
  const t = PLANHIST.selected;
  if (t === null || t < from || t >= to) return "";
  const at = x(t).toFixed(1);
  const d = new Date(t * 1000);
  const time = [d.getHours(), d.getMinutes()].map((v) => String(v).padStart(2, "0")).join(":");
  return '<line x1="' + at + '" y1="' + top + '" x2="' + at + '" y2="' + bottom + '" stroke="#ffd84d" stroke-width="1.5"/>'
    + '<text x="' + (+at + 3) + '" y="' + (top + 36) + '" fill="#ffd84d" font-size="11" font-weight="700">' + time + "</text>";
}

// The line under the graph: the clicked time and what applies then.
function selectionText(t, data) {
  const when = new Date(t * 1000).toLocaleString(undefined,
    { weekday: "short", day: "numeric", month: "short", hour: "2-digit", minute: "2-digit", hour12: false });
  const covering = (items, key, secs) => items.find((i) => t >= i[key] && t < i[key] + secs);
  const parts = [when];
  const price = covering(data.line, "t", 900);
  if (price) parts.push("buying price " + toShownPrice(price.price, price.rate).toFixed(2) + " " + priceUnit() + "/kWh" + (price.estimated ? " (estimated)" : ""));
  const slot = covering(data.planned, "start", 900);
  const record = slot ? null : covering(data.past, "t", data.step);
  const power = slot ? slot.power_w || 0 : record ? record.bat : null;
  if (power !== null) {
    parts.push((slot ? "planned " : "recorded ")
      + (Math.abs(power) < 1 ? "idle" : (power > 0 ? "charging " : "discharging ") + fmtkW(Math.abs(power))));
  }
  const level = record ? record.soc : slot ? (data.projected.find((p) => p.t >= t) || {}).v : undefined;
  if (level !== undefined) parts.push("battery " + Math.round(level) + " %");
  return parts.join(" · ");
}

function showSelection(data) {
  const out = $("plan_selected");
  if (!out) return;
  out.textContent = PLANHIST.selected === null ? "Click the graph to read a time; drag it to move along the time line."
    : selectionText(PLANHIST.selected, data);
}

function redrawPlan() {
  if (PLANHIST.plan) renderPlanner(PLANHIST.plan);
}

// "Charging until 14:30 (12 min left)", or empty when no charge runs.
function boostText(until, now) {
  if (!until || until <= now) return "";
  const d = new Date(until * 1000);
  const time = [d.getHours(), d.getMinutes()].map((v) => String(v).padStart(2, "0")).join(":");
  const minutes = Math.ceil((until - now) / 60);
  const left = minutes >= 60 ? Math.floor(minutes / 60) + " h " + (minutes % 60) + " min" : minutes + " min";
  return "Emergency charge runs until " + time + " (" + left + " left)";
}

function renderBoost(policy) {
  const out = $("boost_state");
  if (!out) return;
  const text = boostText(policy.boost_until, Date.now() / 1000);
  // The summary says what the charge is doing, including a fuse or level limit.
  out.textContent = text ? text + ". " + localPriceText(policy.summary || "") : "Not running.";
  $("boost_stop").hidden = !text;
}

// Start/stop buttons for the timed emergency charge.
function wireBoost() {
  const start = $("boost_start");
  if (!start) return;
  const send = async (minutes) => {
    const r = await call("/api/v1/boost", { minutes });
    if (!r.ok) { msg("boost_msg", "failed: " + ((r.j && r.j.error) || ("HTTP " + r.status)), "warn"); return; }
    msg("boost_msg", minutes ? "started — takes effect within a few seconds" : "stopped — back to normal within a few seconds");
  };
  start.addEventListener("click", () => send(+$("boost_minutes").value));
  $("boost_stop").addEventListener("click", () => send(0));
}

// Mouse and touch: a press that stays put selects a time, one that moves drags.
function wirePlanChart() {
  const svg = $("planner");
  if (!svg) return;
  const CLICK_SLACK_PX = 5;
  const chartX = (e) => {
    const box = svg.getBoundingClientRect();
    return (e.clientX - box.left) * (PLANHIST.view.width / box.width);
  };
  svg.addEventListener("pointerdown", (e) => {
    if (!PLANHIST.view || e.button !== 0) return;
    PLANHIST.drag = { x: chartX(e), pan: PLANHIST.pan, moved: false };
    svg.setPointerCapture(e.pointerId);
  });
  svg.addEventListener("pointermove", (e) => {
    const drag = PLANHIST.drag;
    if (!drag) return;
    const dx = chartX(e) - drag.x;
    if (!drag.moved && Math.abs(dx) < CLICK_SLACK_PX) return;
    drag.moved = true;
    const v = PLANHIST.view;
    // Pulling to the right uncovers earlier times.
    PLANHIST.pan = drag.pan + (dx / (v.width - 2 * v.pad)) * (v.to - v.from);
    redrawPlan();
  });
  svg.addEventListener("pointerup", (e) => {
    const drag = PLANHIST.drag;
    if (!drag) return;
    PLANHIST.drag = null;
    if (!drag.moved) {
      const t = timeAtPosition(PLANHIST.view, chartX(e));
      const slot = t === null ? null : Math.floor(t / 900) * 900;
      PLANHIST.selected = slot === PLANHIST.selected ? null : slot; // again = clear
    }
    redrawPlan();
  });
  svg.addEventListener("pointercancel", () => { PLANHIST.drag = null; redrawPlan(); });
  const back = $("plan_now");
  if (back) back.addEventListener("click", () => {
    PLANHIST.pan = 0;
    PLANHIST.selected = null;
    redrawPlan();
  });
}

function renderPlanner(st) {
  const svg = document.getElementById("planner");
  if (!svg) return;
  const note = document.getElementById("planner_note");
  const plan = (st.policy && st.policy.plan && st.policy.plan.slots) || [];
  const recordedOnly = !!st.recordedOnly;
  if (!plan.length && !recordedOnly) { svg.innerHTML = ""; if (note) note.textContent = "No plan yet — the Cost Optimizer builds one when prices and PV forecast are available (set the mode to “Cost Optimizer”)."; return; }
  const lst = window.LASTSTATE;
  const now = Date.now() / 1000;
  const prices = lst && lst.prices;
  // Zoom: 24 hours (6 back, 18 ahead) on a chart twice as tall.
  const zoom = PLANHIST.zoom;
  const days = zoom ? 1 : PLANHIST.days;
  PLANHIST.plan = st;
  svg.classList.toggle("tall", zoom);
  let [start, end] = planWindow(days, now, hasTomorrowPrices(prices, now), plan);
  if (zoom) {
    start = Math.floor((now - PLAN_ZOOM_BACK_SECS) / 3600) * 3600;
    end = start + 86400;
  }
  const planEnd = plan.length ? Math.max(...plan.map((s) => s.start)) + 900 : null;
  PLANHIST.pan = clampPan(PLANHIST.pan, start, end, planEnd);
  const from = start - PLANHIST.pan, to = end - PLANHIST.pan;
  // New samples every quarter-hour; no requests while the mouse is dragging.
  const stamp = [end, Math.floor(now / 900), FX.currency].join(":");
  const [loadedFrom, loadedTo] = PLANHIST.loaded;
  if (!PLANHIST.drag && (PLANHIST.stamp !== stamp || from < loadedFrom || to > loadedTo)) {
    const margin = to - from;
    loadPlanHistory(stamp, Math.max(end - PLAN_HISTORY_SECS, from - margin), Math.min(end, to + margin));
  }
  const back = $("plan_now");
  if (back) back.hidden = !PLANHIST.pan && PLANHIST.selected === null;

  const step = days > 4 ? 3600 : 900;
  const planned = plan.filter((s) => s.start + 900 > Math.max(now, from) && s.start < to);
  const planStart = planned.length ? planned[0].start : now;
  const past = bucketSamples(PLANHIST.samples, step, from, Math.min(planStart, to));
  const line = planPrices(PLANHIST.published, plan, from, to);

  const H = chartHeight(svg, 220), padL = 34, padB = 22, padT = 12;
  const W = chartWidth(svg, 720);
  setViewBox(svg, W, H);
  const bottom = H - padB, height = bottom - padT;
  const x = (t) => padL + ((t - from) / (to - from)) * (W - 2 * padL);
  const width = (secs) => Math.max(1, x(from + secs) - x(from));

  const shown = line.map((p) => toShownPrice(p.price, p.rate));
  let pmin = shown.length ? Math.min(...shown) : 0, pmax = shown.length ? Math.max(...shown) : 1;
  if (pmax === pmin) pmax = pmin + 0.01;
  const pvmax = Math.max(1, ...past.map((b) => b.pv), ...planned.map((s) => s.pv_w || 0));
  const powmax = Math.max(1, ...past.map((b) => Math.abs(b.bat)), ...planned.map((s) => Math.abs(s.power_w || 0)));
  const yP = (v) => padT + (1 - (v - pmin) / (pmax - pmin)) * height;
  const yPv = (v) => bottom - (v / pvmax) * height * 0.55;
  const yS = (v) => padT + (1 - v / 100) * height;

  let g = "";
  // Recorded sleep spans (history samples with the sleep flag): the policy
  // had the inverters off here, so the zero lines and the missing PV are
  // intentional. Same band style as the plan's sleep slots.
  let sleepStart = null;
  const sleepSpans = [];
  past.forEach((b) => {
    if (b.sleep && sleepStart === null) sleepStart = b.t;
    if (!b.sleep && sleepStart !== null) { sleepSpans.push([sleepStart, b.t]); sleepStart = null; }
  });
  if (sleepStart !== null) sleepSpans.push([sleepStart, Math.min(planStart, to)]);
  if (planShows("sleep")) sleepSpans.forEach(([a, b]) => {
    g += '<rect x="' + x(a).toFixed(1) + '" y="' + padT + '" width="' + width(b - a).toFixed(1) + '" height="' + height + '" fill="#5a6acf" opacity="0.28"/>';
    g += '<text x="' + (x(a) + 2).toFixed(1) + '" y="' + (padT + 10) + '" fill="#aab4ff" font-size="9">sleep</text>';
  });
  // Slot-intent bands over the full height: sleep (inverters off),
  // self-use (house served by PV) and idle, so a plan of mostly non-power
  // slots still reads as a plan.
  planned.forEach((s, i) => {
    const band = s.intent === "sleep"
      ? { y: padT, h: height, fill: "#5a6acf", op: 0.28, label: "sleep", ly: padT + 10, lc: "#aab4ff" }
      : s.intent === "self_use"
        ? { y: padT, h: height, fill: "#3f9d63", op: 0.16, label: "self-use", ly: padT + 10, lc: "#2f7d4f" }
        : s.intent === "idle"
          ? { y: padT, h: height, fill: "#8a8f98", op: 0.14, label: "idle", ly: padT + 10, lc: "#6b7078" }
          : null;
    if (!band) return;
    if ((s.intent === "sleep" && !planShows("sleep")) || (s.intent === "self_use" && !planShows("selfuse")) || (s.intent === "idle" && !planShows("idle"))) return;
    g += '<rect x="' + x(s.start).toFixed(1) + '" y="' + band.y.toFixed(1) + '" width="' + width(900).toFixed(1) + '" height="' + band.h.toFixed(1) + '" fill="' + band.fill + '" opacity="' + band.op + '"/>';
    if (i === 0 || planned[i - 1].intent !== s.intent) {
      g += '<text x="' + (x(s.start) + 2).toFixed(1) + '" y="' + band.ly.toFixed(1) + '" fill="' + band.lc + '" font-size="9">' + band.label + "</text>";
    }
  });

  // Manual override / schedule quarter-hours: a band along the top.
  let prevCode = null;
  if (planShows("override")) overrideTimes(from, to, now).forEach(({ t, code }) => {
    g += '<rect x="' + x(t).toFixed(1) + '" y="' + padT + '" width="' + width(900).toFixed(1) + '" height="12" fill="#e0a030" opacity="0.85"/>';
    if (code !== prevCode || !overrideAt(t - 900, now)) {
      g += '<text x="' + (x(t) + 2).toFixed(1) + '" y="' + (padT + 9) + '" fill="#1d1d1d" font-size="8">' + esc(overrideText(code)) + "</text>";
    }
    prevCode = code;
  });

  const pv = past.map((b) => ({ t: b.t, w: b.pv })).concat(planned.map((s) => ({ t: s.start, w: s.pv_w || 0 })));
  if (pv.length && planShows("pv")) {
    g += '<polygon points="' + x(pv[0].t).toFixed(1) + "," + bottom + " "
      + pv.map((p) => x(p.t).toFixed(1) + "," + yPv(p.w).toFixed(1)).join(" ")
      + " " + x(pv[pv.length - 1].t).toFixed(1) + "," + bottom + '" fill="var(--solar)" opacity="0.28"/>';
  }

  // Battery power: recorded (faded) before now, planned after.
  const half = height * 0.22;
  const bar = (t, secs, w, opacity) => {
    if (Math.abs(w) < 1) return "";
    const h = Math.min(half, (Math.abs(w) / powmax) * half);
    const charge = w > 0;
    if (!planShows(charge ? "charge" : "discharge")) return "";
    return '<rect x="' + x(t).toFixed(1) + '" y="' + (charge ? bottom - h : bottom).toFixed(1) + '" width="' + Math.max(1, width(secs) * 0.8).toFixed(1)
      + '" height="' + h.toFixed(1) + '" fill="var(--' + (charge ? "battery" : "load") + ')" opacity="' + opacity + '"/>';
  };
  past.forEach((b) => { g += bar(b.t, Math.min(step, planStart - b.t), b.bat, 0.45); });
  planned.forEach((s) => { g += bar(s.start, 900, s.power_w || 0, 0.85); });

  // Estimated prices (not yet published) are dotted.
  const asPoint = (p) => ({ t: p.t, v: toShownPrice(p.price, p.rate) });
  const priceStyle = 'stroke="var(--grid)" stroke-width="2" opacity="0.9"';
  if (planShows("price")) {
    g += gappedLines(line.filter((p) => !p.estimated).map(asPoint), 1800, x, yP, priceStyle);
    g += gappedLines(line.filter((p) => p.estimated).map(asPoint), 1800, x, yP, priceStyle + ' stroke-linecap="round" stroke-dasharray="0.1 5"');
  }

  g += planTimeAxis(x, from, to, padT, bottom);
  const axis = (v) => '<text x="4" y="' + (yP(v) + 3).toFixed(1) + '" fill="var(--grid)" font-size="9">' + v.toFixed(2) + "</text>";
  if (planShows("price")) {
    g += axis(pmax) + axis((pmin + pmax) / 2) + axis(pmin);
    g += '<text x="4" y="' + (H - 2) + '" fill="var(--mut)" font-size="8">' + esc(priceUnit()) + "/kWh</text>";
  }
  if (pvmax >= 100 && planShows("pv")) g += '<text x="' + (W - 4) + '" y="' + (yPv(pvmax) + 9).toFixed(1) + '" fill="var(--solar)" font-size="9" text-anchor="end">PV ' + (pvmax / 1000).toFixed(1) + " kW</text>";

  // Battery level: recorded (solid) before now, projected from the current
  // level through the plan's slot powers (dashed) after it.
  const socStyle = 'stroke="var(--fg)" stroke-width="1.6" opacity="0.85"';
  if (planShows("soc")) g += gappedLines(past.map((b) => ({ t: b.t, v: b.soc })), step * 2, x, yS, socStyle);
  let projected = [];
  if (to > now && lst && lst.battery && lst.battery.capacity_wh > 0 && !recordedOnly) {
    const cap = lst.battery.capacity_wh;
    let wh = cap * (lst.battery.soc_percent || 0) / 100;
    projected = [{ t: Math.max(from, now), v: lst.battery.soc_percent || 0 }];
    // The planner's own level at the end of each slot when it gives one
    // (losses and standby draw included). Otherwise the slot powers, with
    // the configured round-trip loss split evenly over charge and discharge.
    const eta = Math.min(1, Math.max(0.5, +((CFG && CFG.policy && CFG.policy.optimizer) || {}).round_trip_eff || 0.9));
    const oneWay = Math.sqrt(eta);
    planned.forEach((s) => {
      if (typeof s.soc_end === "number") {
        wh = cap * s.soc_end / 100;
      } else {
        const hours = (s.start + 900 - Math.max(s.start, now)) / 3600;
        const p = s.power_w || 0;
        wh = Math.max(0, Math.min(cap, wh + (p > 0 ? p * oneWay : p / oneWay) * hours));
      }
      projected.push({ t: s.start + 900, v: wh * 100 / cap });
    });
    if (planShows("soc")) g += gappedLines(projected, 1800, x, yS, socStyle + ' stroke-dasharray="5 4"');
  }
  if (projected.length || past.length) {
    [0, 50, 100].forEach((v) => {
      g += '<text x="' + (W - 4) + '" y="' + (yS(v) + 3).toFixed(1) + '" fill="var(--fg)" font-size="8" text-anchor="end" opacity="0.6">' + v + "%</text>";
    });
  }
  PLANHIST.view = { from, to, width: W, pad: padL };
  g += selectionMarker(x, from, to, padT, bottom);
  showSelection({ now, step, line, past, planned, projected });
  // Last, so it stays on top. Redrawn with the chart on every status update.
  g += planNowMarker(x, from, to, padT, bottom, now);
  svg.innerHTML = g;
  if (note) {
    note.textContent = "Buying price " + pmin.toFixed(2) + "–" + pmax.toFixed(2) + " " + priceUnit() + "/kWh · " + exchangeNote()
      + (recordedOnly && planOptMode($("p_mode") ? $("p_mode").value : "") === "schedule"
        ? " · Manual schedule: no planner runs, so nothing right of “now” is predicted; the orange band is your schedule"
        : recordedOnly
        ? " · recorded only: this mode makes no plan, so nothing right of “now” is predicted. Choose a Cost optimizer plan to see one"
        : " · left of “now” is recorded, right is planned · battery %: solid recorded, dashed projected")
      + (line.some((p) => p.estimated) ? " · dotted prices are ESTIMATED" : "")
      + (PLANHIST.error ? " · " + PLANHIST.error : "");
  }
}

// ---------------------------------------------------------------- batteries
// (Ported from Hannes Westman's fork.)

// The hard maximum decides whether a full charge can ever happen.
let hardMaxSoc = null;

const packName = (p) => p.cabinet + "." + p.position;
const spread = (values) => Math.max(...values) - Math.min(...values);

async function openBatteries() {
  renderBatteries(snap);
  if (!CFG) loadConfig().then(() => renderBatteries(snap));
  const limits = await call("/api/v1/hardlimits");
  if (limits.ok && limits.j && limits.j.limits) hardMaxSoc = limits.j.limits.max_soc_percent;
  renderBatteries(snap);
}

/// Whether and when the periodic full charge, the balancing opportunity, runs.
function fullChargeText(now) {
  const op = (CFG && CFG.policy && CFG.policy.optimizer) || null;
  if (hardMaxSoc === null || !op) return "";
  if (hardMaxSoc < 99) {
    return "Periodic full charge: OFF. Your hard limit stops charging at " + hardMaxSoc +
      " %, so the battery never reaches the top where cells balance (Base information → Safety limits).";
  }
  if (!op.full_charge_interval_days) return "Periodic full charge: off in the configuration.";
  const due = (op.full_charge_last || 0) + op.full_charge_interval_days * 86400;
  const when = !op.full_charge_last ? "counting from now" : due <= now ? "due now" : "next from " + new Date(due * 1000).toLocaleDateString();
  return "Periodic full charge: every " + op.full_charge_interval_days + " days, " + when + ".";
}

function packCard(p, now) {
  const cells = p.cells_mv || [];
  const high = cells.length ? Math.max(...cells) : 0, low = cells.length ? Math.min(...cells) : 0;
  const tile = (mv, i) => {
    const mark = high === low ? "" : mv === high ? " high" : mv === low ? " low" : "";
    return `<div class="cell${mark}"><small>${i + 1}</small>${(mv / 1000).toFixed(3)}</div>`;
  };
  const volts = p.voltage_mv / 1000, amps = p.current_ma / 1000;
  const rows = [
    ["State of charge", p.soc_percent + " %"],
    ["Health", p.health_percent + " %"],
    ["Voltage / current", volts.toFixed(2) + " V · " + amps.toFixed(1) + " A"],
    ["Capacity", (p.full_charge / 100).toFixed(1) + " Ah"],
    ["Charge cycles", p.discharges],
    ["Cells lowest / average / highest", p.cell_min_mv + " / " + p.cell_avg_mv + " / " + p.cell_max_mv + " mV"],
    ["Cell difference", (p.cell_max_mv - p.cell_min_mv) + " mV"],
    ["Temperatures", (p.temps_c || []).map((c) => c.toFixed(0) + " °C").join(" · ")],
    ["Charge path", p.charge_mos_open ? "open (will not charge)" : "closed"],
    ["Last reading", Math.max(0, Math.round(now - p.last_seen)) + " s ago"],
  ];
  return `<div class="card"><h2>Battery ${esc(packName(p))}</h2>` +
    `<div class="soc-bar"><span style="width:${Number(p.soc_percent)}%"></span></div>` +
    rows.map(([k, v]) => `<div class="kv"><span class="muted">${esc(k)}</span><b>${esc(v)}</b></div>`).join("") +
    (cells.length ? `<div class="cells">${cells.map(tile).join("")}</div>` : "") + "</div>";
}

function renderBatteries(st) {
  const packs = (st && st.can && st.can.batteries) || [];
  const now = Date.now() / 1000;
  if ($("bal_full")) $("bal_full").textContent = fullChargeText(now);
  if (!packs.length) {
    if ($("bal_summary")) $("bal_summary").innerHTML = '<span class="muted">No battery packs have reported yet.</span>';
    if ($("bal_packs")) $("bal_packs").innerHTML = "";
    return;
  }
  const worst = packs.reduce((a, b) => (b.cell_max_mv - b.cell_min_mv > a.cell_max_mv - a.cell_min_mv ? b : a));
  $("bal_summary").innerHTML = kv([
    ["Difference in charge between batteries", spread(packs.map((p) => p.soc_percent)) + " % points"],
    ["Difference in voltage between batteries", (spread(packs.map((p) => p.voltage_mv)) / 1000).toFixed(2) + " V"],
    ["Difference in current between batteries", (spread(packs.map((p) => p.current_ma)) / 1000).toFixed(1) + " A"],
    ["Largest cell difference", (worst.cell_max_mv - worst.cell_min_mv) + " mV (battery " + packName(worst) + ")"],
  ]);
  $("bal_packs").innerHTML = packs.map((p) => packCard(p, now)).join("");
}

// ---------------------------------------------------------------- history
//
// The 48-hour view is the samples the page already holds (last 48 h is a
// subset of the raw window the server sends once). Older data is fetched only
// when the user asks for it (`/api/v1/history/range`), cached for this tab, and
// invalidated by a reload. The chart is drawn in pixels — the browser scales it
// instead, so text is not stretched — with axes and a drag-to-zoom selection.

function histState() {
  if (!HIST2) {
    // Cached for the lifetime of the document; a reload starts clean.
    HIST2 = { raw: [], rollups: [], inited: false, range: "48h", from: null, to: null, view: null, dragTo: null };
  }
  return HIST2;
}

/// Merge samples/roll-ups into the tab cache (dedup by time).
function histAdd(kind, arr) {
  const h = histState();
  const seen = new Map(h[kind].map((x) => [x.t, x]));
  for (const x of arr || []) seen.set(x.t, x);
  h[kind] = Array.from(seen.values()).sort((a, b) => a.t - b.t);
}

async function loadHistory() {
  const r = await call("/api/v1/history");
  if (!r.ok || !r.j) return;
  const smp = r.j.samples || r.j || [];
  const h = histState();
  h.raw = [];
  histAdd("raw", smp);
  h.inited = true;
  HIST = h.raw;
  renderHistory();
}

// Grid energy per quarter-hour (History page): what each settlement slot
// bought, sold and ended at, and how the slots that aimed at zero came out.
function gsMoney(v) {
  const cur = converting() ? FX.currency : marketCurrency();
  const x = converting() ? v * FX.rate : v;
  return x.toFixed(2) + " " + cur;
}
function gsKwh(wh) { return (wh / 1000).toFixed(2) + " kWh"; }
async function loadGridSlots() {
  const table = $("gs_table");
  if (!table) return;
  const r = await call("/api/v1/grid/slots");
  if (!r.ok || !r.j) { $("gs_summary").textContent = "No data from the unit."; return; }
  const slots = r.j.slots || [];
  const len = r.j.slot_secs || 900;
  const nowSlot = Math.floor(Date.now() / 1000 / len) * len;
  // Finished slots with nearly full meter coverage count in the totals.
  const done = slots.filter((s) => s.start < nowSlot && s.secs >= 0.9 * len);
  let netted = 0, aimed = 0, bought = 0, sold = 0, boughtCost = 0, soldValue = 0, priced = true;
  for (const s of done) {
    netted += Math.min(s.import_wh, s.export_wh);
    if (s.aim_secs < 0.5 * s.secs) continue;
    aimed++;
    if (s.net_wh > 0) { bought += s.net_wh; boughtCost += s.net_wh / 1000 * s.buy_eur_kwh; }
    else { sold += -s.net_wh; soldValue += -s.net_wh / 1000 * s.sell_eur_kwh; }
    if (!s.buy_eur_kwh) priced = false;
  }
  let text;
  if (!done.length) {
    text = "No finished quarter-hour recorded yet. The table fills from now on.";
  } else {
    text = done.length + " finished quarter-hours recorded. Bought and sold inside the same quarter-hour: " + gsKwh(netted) + ". ";
    text += aimed
      ? "In " + aimed + " of them the battery followed the house; those ended with " + gsKwh(bought) + " bought"
        + (priced && bought > 0 ? " (" + gsMoney(boughtCost) + ")" : "") + " and " + gsKwh(sold) + " sold"
        + (priced && sold > 0 ? " (" + gsMoney(soldValue) + ")" : "") + "."
      : "In none of them did the battery follow the house.";
  }
  $("gs_summary").textContent = text;
  const rows = ["<tr><th>Quarter-hour</th><th>Bought (Wh)</th><th>Sold (Wh)</th><th>Net (Wh)</th><th>Followed the house</th><th>Measured</th></tr>"];
  for (const s of slots.slice().reverse()) {
    const pct = (a, b) => (b > 0 ? Math.round(100 * Math.min(1, a / b)) + " %" : "–");
    rows.push("<tr><td>" + fmtTime(s.start) + (s.start === nowSlot ? " (running)" : "") + "</td><td>" + Math.round(s.import_wh)
      + "</td><td>" + Math.round(s.export_wh) + "</td><td>" + (s.net_wh > 0 ? "+" : "") + Math.round(s.net_wh)
      + "</td><td>" + pct(s.aim_secs, s.secs) + "</td><td>" + pct(s.secs, s.start === nowSlot ? Date.now() / 1000 - s.start : len) + "</td></tr>");
  }
  table.innerHTML = rows.join("");
}
// The running quarter-hour, from the live status.
function renderGridSlotNow(st) {
  const el = $("gs_now");
  if (!el) return;
  const m = (st && st.meter) || {}, pol = (st && st.policy) || {};
  if (!m.slot_start) { el.textContent = ""; return; }
  const left = Math.max(0, m.slot_start + 900 - Math.floor(Date.now() / 1000));
  let text = "This quarter-hour so far: " + Math.round(m.slot_import_wh || 0) + " Wh bought, " + Math.round(m.slot_export_wh || 0)
    + " Wh sold, net " + ((m.slot_net_wh || 0) > 0 ? "+" : "") + Math.round(m.slot_net_wh || 0) + " Wh, " + Math.floor(left / 60) + " min "
    + (left % 60) + " s left.";
  if (pol.slot_balance_w) text += " Balancing: " + (pol.slot_balance_w > 0 ? "+" : "") + pol.slot_balance_w + " W on the battery setpoint.";
  el.textContent = text;
}

/// Load the daily roll-ups the first time older data is asked for; they are
/// cheap (one line per finished day) and let a long range be shown when no raw
/// samples exist for it any more.
async function ensureRollups() {
  const h = histState();
  if (h.rollupsLoaded) return;
  h.rollupsLoaded = true;
  const r = await call("/api/v1/history/rollups");
  if (r.ok && r.j) histAdd("rollups", r.j.rollups);
}

async function loadHistRange(fromStr, toStr) {
  const msgEl = $("hist-range-msg");
  // Dates are calendar days in the user's local timezone; an empty side means
  // "all the way to the edge of what is stored".
  const dayStart = (d) => new Date(d + "T00:00:00").getTime();
  const dayEnd = (d) => new Date(d + "T00:00:00").getTime() + 86400000 - 1000;
  const from = fromStr ? Math.floor(dayStart(fromStr) / 1000) : 0;
  const to = toStr ? Math.floor(dayEnd(toStr) / 1000) : Math.floor(Date.now() / 1000);
  if (!(from < to)) { msg("hist-range-msg", "pick a 'from' before 'to'", "warn"); return; }
  if (msgEl) msgEl.textContent = "loading…";
  await ensureRollups();
  const r = await call("/api/v1/history/range?from=" + from + "&to=" + to);
  const h = histState();
  if (!r.ok) { msg("hist-range-msg", (r.j && r.j.error) || ("HTTP " + r.status), "warn"); return; }
  histAdd("raw", r.j.samples);
  histAdd("rollups", r.j.rollups);
  h.range = "custom";
  h.from = from;
  h.to = to;
  h.view = null;
  const n = (r.j.samples || []).length;
  if (msgEl) msgEl.textContent = n ? n + " samples in range" : "no 5-minute samples that old (raw window is limited) — showing the daily roll-up instead";
  markHistButtons();
  renderHistory();
}

function backTo48h() {
  const h = histState();
  h.range = "48h";
  h.from = null;
  h.to = null;
  h.view = null;
  if ($("hist-from")) $("hist-from").value = "";
  if ($("hist-to")) $("hist-to").value = "";
  if ($("hist-range-msg")) $("hist-range-msg").textContent = "";
  markHistButtons();
  renderHistory();
}

function markHistButtons() {
  const h = histState();
  if ($("hist-48h")) $("hist-48h").classList.toggle("on", h.range === "48h");
  if ($("hist-load")) $("hist-load").classList.toggle("on", h.range === "custom");
  const z = $("hist-zoomout");
  if (z) z.hidden = !h.view;
  const sel = $("hist-sel");
  if (sel) {
    if (h.view) {
      sel.hidden = false;
      sel.textContent = fmtTime(h.view[0]) + " – " + fmtTime(h.view[1]);
    } else sel.hidden = true;
  }
}

function fmtTime(t) {
  const d = new Date(t * 1000);
  return d.toLocaleDateString(undefined, { month: "short", day: "numeric" }) + " " +
    d.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
}

/// What the chart shows: raw samples inside the selected range, or the daily
/// roll-up when the range predates the raw window.
function histSeries() {
  const h = histState();
  let from, to;
  if (h.range === "48h" || !h.from) {
    const raw = h.raw;
    const last = raw.length ? raw[raw.length - 1].t : Date.now() / 1000;
    from = last - 48 * 3600;
    to = last;
  } else {
    from = h.from;
    to = h.to;
  }
  if (h.view) { from = h.view[0]; to = h.view[1]; }
  const raw = h.raw.filter((s) => s.t >= from && s.t <= to);
  const daily = h.rollups.filter((r) => r.t + 86400 >= from && r.t <= to);
  return { from, to, raw, daily };
}

function renderHistory() {
  const svg = document.getElementById("histchart");
  if (!svg) return;
  const note = document.getElementById("hist_note");
  const h = histState();
  if (!h.inited) return;
  const { from, to, raw, daily } = histSeries();
  if (!raw.length && !daily.length) {
    svg.innerHTML = "";
    if (note) note.textContent = "No samples in this range.";
    markHistButtons();
    return;
  }
  const H = chartHeight(svg, 200), W = chartWidth(svg, 720);
  const padL = 40, padR = 44, padB = 26, padT = 12;
  setViewBox(svg, W, H);
  const x0 = padL, x1 = W - padR, y0 = padT, y1 = H - padB;
  const x = (t) => x0 + ((t - from) / Math.max(1, to - from)) * (x1 - x0);
  const ySoc = (v) => y0 + (1 - Math.min(100, Math.max(0, v)) / 100) * (y1 - y0);
  let pmax = 1000;
  raw.forEach((s) => { pmax = Math.max(pmax, Math.abs(s.grid || 0), Math.abs(s.pv || 0), Math.abs(s.load || 0), Math.abs(s.bat || 0)); });
  daily.forEach((r) => { pmax = Math.max(pmax, Math.abs(r.pv_kwh * 1000 / 24), Math.abs(r.bat_in_kwh * 1000 / 24)); });
  // Power axis shares the plot's right-hand 40 % below the SOC band.
  const yPow = (v) => y1 - (Math.max(0, v) / pmax) * (y1 - y0) * 0.4;
  const line = (key) => raw.map((s) => x(s.t).toFixed(1) + "," + yPow(s[key] || 0).toFixed(1)).join(" ");
  let g = "";
  // Grid lines + axis labels: SOC on the left, time on the bottom.
  [0, 25, 50, 75, 100].forEach((v) => {
    const y = ySoc(v).toFixed(1);
    g += '<line x1="' + x0 + '" y1="' + y + '" x2="' + x1 + '" y2="' + y + '" stroke="var(--line,#333)" stroke-width="0.5" opacity=".45"/>';
    g += '<text x="' + (x0 - 4) + '" y="' + (Number(y) + 3) + '" fill="var(--battery)" font-size="9" text-anchor="end">' + v + "%</text>";
  });
  [0.5, 1].forEach((f) => {
    const y = yPow(pmax * f).toFixed(1);
    g += '<text x="' + (x1 + 4) + '" y="' + (Number(y) + 3) + '" fill="var(--mut,#888)" font-size="9" text-anchor="start">' + (pmax * f / 1000).toFixed(1) + " kW</text>";
  });
  // One tick type per zoom level, on round boundaries: at most ~13 labels
  // (about 8 px wide each), so the axis never turns into a wall of text and
  // hours and dates are never mixed.
  (function timeAxis() {
    const plotPx = x1 - x0;
    const spanS = to - from;
    const maxTicks = Math.max(2, Math.floor(plotPx / 72));
    const fmtD = (d) => d.toLocaleDateString(undefined, { month: "short", day: "numeric" });
    const fmtH = (d) => d.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
    // Use the whole width: one label per ~72 px is still comfortable, and a
    // 7-day range then gets one label per day, not one every four weeks.
    const want = Math.max(2, maxTicks);
    // stepFor works in "units" (1 = one hour / day / month); `spanU` is the
    // span measured in those units.
    const stepFor = (steps, spanU) => steps.find((st) => Math.floor(spanU / st) <= want) || steps[steps.length - 1];
    const put = (t, label, anchor) => {
      const xx = x(t).toFixed(1);
      g += '<line x1="' + xx + '" y1="' + y0 + '" x2="' + xx + '" y2="' + y1 + '" stroke="var(--line,#333)" stroke-width="0.5" opacity=".25"/>';
      g += '<text x="' + xx + '" y="' + (H - 6) + '" fill="var(--mut,#888)" font-size="9" text-anchor="' + (anchor || "middle") + '">' + esc(label) + "</text>";
    };
    if (spanS < 2 * 86400 - 3600) {
      // Hours (with minutes only when called for), snapped to the clock.
      const hours = spanS / 3600;
      const stH = stepFor([0.5, 1, 2, 3, 6, 9, 12, 18], hours) * 3600;
      const st = Math.max(60, stH);
      const first = Math.ceil(from / st) * st;
      for (let t = first; t <= to; t += st) {
        const d = new Date(t * 1000);
        const label = st >= 3600 && d.getMinutes() === 0 ? fmtH(d) : st >= 3600 ? String(d.getHours()).padStart(2, "0") + ":00" : fmtH(d);
        put(t, label);
      }
    } else if (spanS <= 60 * 86400) {
      // Days, at local midnight; a leading/trailing day label is clamped so it
      // stays inside the plot.
      const dayMs = 86400000;
      const st = Math.max(1, stepFor([1, 2, 3, 7, 14, 28], spanS / 86400));
      // First local midnight at/after `from`, then every `st` days (stepping
      // with the calendar avoids DST drift).
      let d = new Date(from * 1000);
      d = new Date(d.getFullYear(), d.getMonth(), d.getDate());
      if (d.getTime() / 1000 < from) d = new Date(d.getFullYear(), d.getMonth(), d.getDate() + 1);
      while (d.getTime() / 1000 <= to) {
        const t = d.getTime() / 1000;
        const near = x(t) < x0 + 24 ? "start" : x(t) > x1 - 24 ? "end" : "middle";
        put(t, fmtD(d), near);
        d = new Date(d.getFullYear(), d.getMonth(), d.getDate() + st);
      }
      void dayMs;
    } else {
      // Months.
      let d = new Date(from * 1000);
      d = new Date(d.getFullYear(), d.getMonth() + 1, 1);
      const st = Math.max(1, stepFor([1, 2, 3, 6, 12], spanS / (30.4 * 86400)));
      while (d.getTime() / 1000 <= to) {
        const near = x(d.getTime() / 1000) < x0 + 40 ? "start" : x(d.getTime() / 1000) > x1 - 40 ? "end" : "middle";
        put(d.getTime() / 1000, d.toLocaleDateString(undefined, { month: "short", year: "2-digit" }), near);
        d = new Date(d.getFullYear(), d.getMonth() + st, 1);
      }
    }
  })();
  if (raw.length) {
    g += '<polyline points="' + line("pv") + '" fill="none" stroke="var(--solar)" stroke-width="1.6"/>';
    g += '<polyline points="' + line("grid") + '" fill="none" stroke="var(--grid)" stroke-width="1.4"/>';
    g += '<polyline points="' + line("load") + '" fill="none" stroke="var(--load)" stroke-width="1.2" opacity=".8"/>';
    g += '<polyline points="' + raw.map((s) => x(s.t).toFixed(1) + "," + ySoc(s.soc || 0).toFixed(1)).join(" ") + '" fill="none" stroke="var(--battery)" stroke-width="2"/>';
  } else if (daily.length) {
    // Day resolution: a point per day (mid-day), labelled as an average.
    const mid = (r) => r.t + 43200;
    const socPts = daily.map((r) => x(mid(r)).toFixed(1) + "," + ySoc(r.soc_mean).toFixed(1)).join(" ");
    const pvPts = daily.map((r) => x(mid(r)).toFixed(1) + "," + yPow(r.pv_kwh * 1000 / 24).toFixed(1)).join(" ");
    const batPts = daily.map((r) => x(mid(r)).toFixed(1) + "," + yPow((r.bat_in_kwh - r.bat_out_kwh) * 1000 / 24).toFixed(1)).join(" ");
    g += '<polyline points="' + pvPts + '" fill="none" stroke="var(--solar)" stroke-width="1.6"/>';
    g += '<polyline points="' + batPts + '" fill="none" stroke="var(--grid)" stroke-width="1.4"/>';
    g += '<polyline points="' + socPts + '" fill="none" stroke="var(--battery)" stroke-width="2"/>';
    daily.forEach((r) => {
      if ((to - from) / daily.length > 86400 * 0.6) {
        g += '<text x="' + x(mid(r)).toFixed(1) + '" y="' + (ySoc(r.soc_max) - 4).toFixed(1) + '" fill="var(--battery)" font-size="8" text-anchor="middle">' + r.soc_mean.toFixed(0) + "%</text>";
      }
    });
  }
  if (h.dragTo) {
    const a = x(Math.min(from, to)), b = x(h.dragTo);
    const xa = Math.min(x(from), b);
    g += '<rect x="' + xa.toFixed(1) + '" y="' + y0 + '" width="' + Math.abs(b - xa).toFixed(1) + '" height="' + (y1 - y0) + '" fill="var(--battery)" opacity=".12"/>';
    void a;
  }
  svg.innerHTML = g;
  if (note) {
    const last = raw.length ? raw[raw.length - 1] : null;
    note.textContent = (raw.length ? "" : "Daily averages (roll-up, 5-minute samples no longer stored for this range) · ")
      + (last ? "SOC " + (last.soc || 0).toFixed(0) + "% · grid " + fmtkW(last.grid) + ", PV " + fmtkW(last.pv) + ", load " + fmtkW(last.load) : daily.length + " days");
  }
  markHistButtons();
}

/// Drag on the chart selects a period (zoom in); a click without drag or a
/// double-click returns to the full range.
function histTimeAt(evt, svg) {
  const r = svg.getBoundingClientRect();
  const vb = svg.viewBox.baseVal;
  const padL = 40, padR = 44;
  const xView = ((evt.clientX - r.left) / r.width) * vb.width;
  const x0 = padL, x1 = vb.width - padR;
  const f = Math.min(1, Math.max(0, (xView - x0) / Math.max(1, x1 - x0)));
  const { from, to } = histSeries();
  return Math.round(from + f * (to - from));
}

/// The chart is in its default view: clear From/To (and any range selection).
/// An empty side means "the beginning" / "now", so an empty pair is not a
/// selection — pre-filling both with today looked like a one-day range while
/// the chart showed two.
function clearHistRange() {
  resetHistDates();
}

/// When the user starts typing a range, offer the other side: an empty To on
/// a filled From means "now", which is shown explicitly; an empty From gets
/// today as a starting point. Only ever runs on an input event.
function hintHistRange(side) {
  const fromEl = $("hist-from"), toEl = $("hist-to");
  if (!fromEl || !toEl) return;
  if (side === "from" && fromEl.value && !toEl.value) toEl.value = isoDate(new Date());
  if (side === "to" && toEl.value && !fromEl.value) fromEl.value = isoDate(new Date());
}

/// Empty the date fields and the range message — the History page starts
/// clean on every page load and after signing out.
function resetHistDates() {
  const h = histState();
  h.range = "48h";
  h.from = null;
  h.to = null;
  h.view = null;
  for (const id of ["hist-from", "hist-to"]) if ($(id)) $(id).value = "";
  if ($("hist-range-msg")) $("hist-range-msg").textContent = "";
  if ($("hist-sel")) $("hist-sel").hidden = true;
}

function wireHistoryChart() {
  const svg = document.getElementById("histchart");
  if (!svg || svg.dataset.wired) return;
  svg.dataset.wired = "1";
  let downX = null;
  const startX = (e) => { downX = e.clientX; };
  svg.addEventListener("pointerdown", (e) => {
    startX(e);
    histState().dragTo = null;
    svg.setPointerCapture(e.pointerId);
  });
  svg.addEventListener("pointermove", (e) => {
    if (downX === null) return;
    if (Math.abs(e.clientX - downX) > 6) {
      histState().dragTo = histTimeAt(e, svg);
      renderHistory();
    }
  });
  svg.addEventListener("pointerup", (e) => {
    const h = histState();
    if (downX !== null && h.dragTo) {
      const a = histTimeAt({ clientX: downX }, svg);
      const b = h.dragTo;
      h.dragTo = null;
      if (Math.abs(b - a) > 300) {
        h.view = [Math.min(a, b), Math.max(a, b)];
      }
    }
    downX = null;
    renderHistory();
  });
  svg.addEventListener("dblclick", () => {
    const h = histState();
    h.view = null;
    renderHistory();
  });

  if ($("hist-48h")) $("hist-48h").addEventListener("click", backTo48h);
  if ($("gs-refresh")) $("gs-refresh").addEventListener("click", loadGridSlots);
  if ($("hist-zoomout")) $("hist-zoomout").addEventListener("click", () => { histState().view = null; renderHistory(); });
  clearHistRange();
  if ($("hist-from")) $("hist-from").addEventListener("change", () => hintHistRange("from"));
  if ($("hist-to")) $("hist-to").addEventListener("change", () => hintHistRange("to"));
  if ($("hist-load")) $("hist-load").addEventListener("click", () => {
    const f = $("hist-from").value, t = $("hist-to").value;
    if (!f && !t) { msg("hist-range-msg", "pick a date", "warn"); return; }
    loadHistRange(f, t);
  });
}

function isoDate(d) {
  const p = (n) => String(n).padStart(2, "0");
  return d.getFullYear() + "-" + p(d.getMonth() + 1) + "-" + p(d.getDate());
}

// ---------------------------------------------------------------- scheduler / settings (bridge)

const ACTIONS = ["none", "idle", "charge-low", "charge-high", "charge-100", "discharge-low", "discharge-high"];
const ACTION_LABEL = {
  "none": "no override",
  "idle": "idle (0 W)",
  "charge-low": "charge to low %",
  "charge-high": "charge to high %",
  "charge-100": "charge to 100 %",
  "discharge-low": "discharge to low %",
  "discharge-high": "discharge to high %",
};
function slotSelects() { return Array.from($("slots").querySelectorAll("select")); }

function hhmm(slotIdx) {
  const i = slotIdx % 96;
  return String(Math.floor(i / 4)).padStart(2, "0") + ":" + String((i % 4) * 15).padStart(2, "0");
}

// The override table as the engine sees it, for the Plan tab, the chart and
// the Schedule tab's look (Manual schedule vs one-time override).
let SCHED = { at: 0, active: false, repeat: false, until: 0, slots: [], manual: false, set_by: "", set_at: 0 };
async function loadSchedState() {
  SCHED.at = Date.now();
  const r = await call("/api/v1/schedule");
  if (!r.ok || !r.j || ROLE === "bridge") return;
  const j = r.j, now = Date.now() / 1000;
  const slots = Array.isArray(j.slots) ? j.slots.slice(0, 96) : [];
  const anySet = slots.some((c) => c !== 0x80);
  SCHED = { at: Date.now(), active: !!j.enable && anySet && (!!j.repeat || !j.until || now < j.until),
    repeat: !!j.repeat, until: j.until || 0, slots, manual: !!j.manual, set_by: j.set_by || "", set_at: j.set_at || 0 };
  renderOverrideState();
}
function localSlot(t) { const d = new Date(t * 1000); return d.getHours() * 4 + Math.floor(d.getMinutes() / 15); }
// The override byte in force in the quarter-hour starting at t, or null.
function overrideAt(t, now) {
  if (!SCHED.active) return null;
  if (!SCHED.repeat && SCHED.until && t >= SCHED.until) return null;
  // A one-shot table covers the 24 h after it was saved, not the past.
  if (!SCHED.repeat && t + 900 <= Math.max(SCHED.set_at || 0, SCHED.until ? SCHED.until - 86400 : 0)) return null;
  const c = SCHED.slots[localSlot(t)];
  return c === undefined || c === 0x80 ? null : c;
}
function overrideTimes(from, to, now) {
  const out = [];
  if (!SCHED.active) return out;
  for (let t = Math.floor(Math.max(from, now - 900) / 900) * 900; t < to; t += 900) {
    const code = overrideAt(t, now);
    if (code !== null) out.push({ t, code });
  }
  return out;
}
function overrideText(code) {
  if (code === 0) return "idle";
  if (code >= 1 && code <= 100) return "charge to " + code + " %";
  if (code >= 129) return "discharge to " + (256 - code) + " %";
  return "override";
}
function overrideSummary() {
  const n = SCHED.slots.filter((c) => c !== 0x80).length;
  const when = (t) => new Date(t * 1000).toLocaleString(undefined, { weekday: "short", hour: "2-digit", minute: "2-digit" });
  const who = SCHED.set_by === "mqtt/api" ? " Set over MQTT/API" + (SCHED.set_at ? " " + when(SCHED.set_at) : "") + "." : "";
  return n + " quarter-hour" + (n === 1 ? "" : "s") + (SCHED.repeat ? ", repeating every day." : ", until " + when(SCHED.until) + ".") + who;
}
// Plan-tab line and the Schedule tab's look, from SCHED and the applied mode.
function renderOverrideState() {
  if (ROLE === "bridge") return;
  const manual = appliedPlanOption() === "schedule";
  const line = $("plan_override");
  if (line) {
    line.hidden = !SCHED.active;
    $("plan_override_text").textContent = manual
      ? "Manual schedule: " + overrideSummary()
      : "Manual override active — replaces the plan in " + overrideSummary();
    const cancel = $("plan_override_cancel");
    if (cancel) cancel.hidden = manual;
  }
  const title = $("sched-title");
  if (title) title.textContent = manual ? "Manual schedule (96 quarter-hours)" : "Manual override (one time)";
  const im = $("sched-intro-manual"), io = $("sched-intro-override");
  if (im) im.hidden = !manual;
  if (io) io.hidden = manual;
  const pn = $("sched-planner-name");
  if (pn) pn.textContent = appliedMode() === "optimize" ? planLabel(appliedPlanner()) : (MODE_NAME[appliedMode()] || "The selected mode");
  const adv = $("sched-advice");
  if (adv) {
    adv.hidden = manual || appliedMode() !== "optimize";
    adv.querySelectorAll(".sched-planner-name2").forEach((e) => { e.textContent = "The " + planLabel(appliedPlanner()).replace(/ plan$/, "") + " planner"; });
  }
  const rw = $("ov-repeat-wrap");
  // Repeating is the manual schedule's; an override runs once. A daily table
  // written over MQTT/API stays visible (and stays daily) until cancelled.
  if (rw) rw.hidden = !manual && !SCHED.repeat;
  const st = $("sched-state");
  if (st) {
    st.hidden = !SCHED.active;
    $("sched-state-text").textContent = (manual ? "Active: " : "Override active: ") + overrideSummary();
    $("cancel-override").textContent = manual ? "Clear schedule" : "Cancel override";
  }
  if (typeof redrawPlan === "function" && PLANHIST.plan) redrawPlan();
  renderSetupOverview();
}
async function cancelOverride() {
  const manual = appliedPlanOption() === "schedule";
  if (!confirm(manual ? "Clear the manual schedule?" : "Cancel the manual override? The planner takes those quarter-hours back.")) return;
  const r = await call("/api/v1/schedule", { enable: 0, high: +$("ov-high").value || 72, low: +$("ov-low").value || 20, slots: [] });
  const j = r.j || {};
  msg("sched-msg", r.ok && j.ok ? (manual ? "schedule cleared" : "override cancelled") : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
  await loadSchedState();
  if (!$("schedule").hidden) loadSchedule();
}

async function loadSchedule() {
  const r = await call("/api/v1/schedule");
  const j = r.j || {};
  if (!r.ok) { msg("sched-msg", j.error || ("HTTP " + r.status), "warn"); return; }
  $("ov-high").value = j.high;
  $("ov-low").value = j.low;
  $("ov-enable").checked = !!j.enable;
  const rep = $("ov-repeat");
  if (rep) {
    rep.checked = !!j.repeat;
    // The bridge writes the module's own table, which always repeats.
    rep.disabled = !!j.repeat_fixed;
  }
  const slots = j.slots && j.slots.length ? j.slots : new Array(96).fill(0x80);
  const twoDays = slots.length > 96;
  const today = new Date();
  const tomorrow = new Date(today.getTime() + 86400000);
  const dstr = (d) => d.toLocaleDateString(undefined, { weekday: "long", day: "numeric", month: "long" });
  const days = $("sched-days");
  if (days && ROLE !== "bridge") days.textContent = "";
  else if (days) {
    if (twoDays) {
      days.textContent = `Day 1 = ${dstr(today)}, day 2 = ${dstr(tomorrow)}.`;
    } else if (j.repeat) {
      days.textContent = `This schedule repeats every day. Today is ${dstr(today)}.`;
    } else if (j.enable && j.until) {
      days.textContent = `One-shot: each slot runs once; the table clears itself ${new Date(j.until * 1000).toLocaleString()}.`;
    } else {
      days.textContent = `One-shot (default): the table is valid for 24 h after saving, then clears itself. Tick "Repeat daily" to keep it.`;
    }
  }
  const wrap = $("slots");
  wrap.innerHTML = "";
  slots.forEach((code, i) => {
    const cell = document.createElement("div");
    const lab = document.createElement("div");
    lab.className = "slot-time";
    lab.textContent = hhmm(i) + "–" + hhmm(i + 1);
    const sel = document.createElement("select");
    ACTIONS.forEach((a) => { const o = document.createElement("option"); o.value = a; o.textContent = ACTION_LABEL[a] || a; sel.appendChild(o); });
    sel.value = (j.labels || [])[i] || "none";
    sel.title = `slot ${i} (${hhmm(i)}–${hhmm(i + 1)}) code 0x${code.toString(16)}`;
    cell.appendChild(lab);
    cell.appendChild(sel);
    wrap.appendChild(cell);
  });
  msg("sched-msg", `${slots.length} slots · source ${j.source || "bridge"}${twoDays ? " (2 days)" : ""}`);
  if (ROLE !== "bridge") {
    await loadSchedState();
    // A new manual schedule is usually meant for every day.
    if (rep && !j.enable && appliedPlanOption() === "schedule") rep.checked = true;
  }
}

async function saveSchedule() {
  const slots = slotSelects().map((s) => s.value);
  if (!slots.length) { msg("sched-msg", "no slots loaded", "warn"); return; }
  msg("sched-msg", "writing…");
  // Driver role: the table is on when any quarter-hour is set; an override
  // with a planner runs once unless a daily table is already in place.
  const manual = appliedPlanOption() === "schedule";
  const enable = ROLE === "bridge" ? ($("ov-enable").checked ? 1 : 0) : (slots.some((v) => v !== "none") ? 1 : 0);
  const daily = $("ov-repeat") && $("ov-repeat").checked && (ROLE === "bridge" || manual || SCHED.repeat);
  const r = await call("/api/v1/schedule", { high: +$("ov-high").value, low: +$("ov-low").value, enable, repeat: daily ? 1 : 0, slots });
  const j = r.j || {};
  msg("sched-msg", r.ok && j.ok ? `written (${j.result.slots} slots)` : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
  if (r.ok && j.ok) loadSchedule();
}

function fillSettingsForm(tele) {
  const st = (tele && tele.settings && tele.settings.value) || {};
  const rc = st.reserve_config || {};
  if (rc.reserve_mode !== undefined) $("rs-mode").value = String(rc.reserve_mode);
  if (rc.smart_pct !== undefined) $("rs-smart").value = rc.smart_pct;
  if (rc.emergency_pct !== undefined) $("rs-emergency").value = rc.emergency_pct;
  const sp = st.selling_protection || {};
  $("sp-on").checked = !!sp.on;
  if (sp.threshold_kwh !== undefined) $("sp-kwh").value = sp.threshold_kwh;
}

async function loadSchema() {
  const r = await call("/api/v1/schema");
  const j = r.j || {};
  if (!j.read_only) return;
  $("readonly").innerHTML = j.read_only.map((x) => `<li><b>${esc(x.name)}</b> (${esc(x.key)}) — ${esc(x.reason)}</li>`).join("");
}

async function postSetting(path, body, id, okText) {
  msg(id, "writing…");
  const r = await call(path, body);
  const j = r.j || {};
  msg(id, r.ok && j.ok !== false ? (okText || "written") : "failed: " + (j.error || r.status), r.ok && j.ok !== false ? "" : "warn");
}

function wireBridgeSettings() {
  $("save-reserve").addEventListener("click", () => postSetting("/api/v1/settings/reserve",
    { mode: +$("rs-mode").value, smart: +$("rs-smart").value, emergency: +$("rs-emergency").value, sync: $("rs-sync").checked ? 1 : 0, enable: 0 }, "rs-msg"));
  $("save-sp").addEventListener("click", () => postSetting("/api/v1/settings/selling_protection",
    { on: $("sp-on").checked ? 1 : 0, threshold_kwh: +$("sp-kwh").value }, "sp-msg"));
  $("save-ms").addEventListener("click", () => postSetting("/api/v1/settings/manual_selling",
    { on: $("ms-on").checked ? 1 : 0, target_kwh: +$("ms-kwh").value }, "ms-msg"));
  $("save-ec").addEventListener("click", () => {
    const s = $("ec-start").value ? Math.floor(new Date($("ec-start").value).getTime() / 1000) : 0;
    const e = $("ec-end").value ? Math.floor(new Date($("ec-end").value).getTime() / 1000) : 0;
    postSetting("/api/v1/settings/emergency_charge", { on: $("ec-on").checked ? 1 : 0, start: s, end: e }, "ec-msg");
  });
  $("save-schedule").addEventListener("click", saveSchedule);
  $("reload-schedule").addEventListener("click", loadSchedule);
  $("apply-bulk").addEventListener("click", () => { const a = $("bulk").value; if (a) slotSelects().forEach((s) => { s.value = a; }); });
  $("bulk").innerHTML = '<option value="">choose action…</option>' + ACTIONS.map((a) => `<option value="${a}">${ACTION_LABEL[a] || a}</option>`).join("");
  $("refresh").addEventListener("click", async () => {
    msg("refresh-msg", "reading…");
    const r = await call("/api/v1/refresh", { what: "all" });
    const j = r.j || {};
    msg("refresh-msg", r.ok && j.ok ? "read " + new Date().toLocaleTimeString() : (j.error || "failed"), r.ok && j.ok ? "" : "warn");
    loadStatus();
  });
  $("go-local").addEventListener("click", async () => {
    msg("sys-msg", "switching…");
    const r = await call("/api/v1/mode", { mode: "local" });
    const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "local mode active" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem(); loadStatus();
  });
  $("go-vendor").addEventListener("click", async () => {
    if (!confirm("Switch to vendor mode? The bridge's cloud leg will pass traffic through and the vendor app restarts against its original cloud path.")) return;
    msg("sys-msg", "switching…");
    const r = await call("/api/v1/mode", { mode: "vendor" });
    const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "vendor mode active" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem(); loadStatus();
  });
  $("lte-off").addEventListener("click", async () => {
    if (!confirm("Close the LTE path? The modem is unbound from USB and pppd stops; the vendor app cannot dial out until it is restored.")) return;
    msg("lte-msg", "closing…");
    const r = await call("/api/v1/lte", { on: false }); const j = r.j || {};
    msg("lte-msg", r.ok && j.ok ? "LTE path closed" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem();
  });
  $("lte-on").addEventListener("click", async () => {
    msg("lte-msg", "restoring…");
    const r = await call("/api/v1/lte", { on: true }); const j = r.j || {};
    msg("lte-msg", r.ok && j.ok ? "modem bound: the app will redial" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem();
  });
  $("restart-app").addEventListener("click", async () => {
    if (!confirm("Restart the vendor app (not the SoC)?")) return;
    const r = await call("/api/v1/restart", { target: "app" }); const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "app restarted" : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
  });
  $("mk-backup").addEventListener("click", async () => {
    const r = await call("/api/v1/backups", { action: "create" }); const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "backup " + j.result.file : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem();
  });
  $("backups").addEventListener("click", async (e) => {
    const n = e.target && e.target.dataset && e.target.dataset.restore;
    if (!n) return;
    if (!confirm("Restore " + n + "? The vendor app restarts and its current state is moved aside.")) return;
    const r = await call("/api/v1/backups", { action: "restore", name: n }); const j = r.j || {};
    msg("sys-msg", r.ok && j.ok ? "restored " + n : "failed: " + (j.error || r.status), r.ok && j.ok ? "" : "warn");
    loadSystem();
  });
}

async function loadSystem() {
  const r = await call("/api/v1/mode");
  const m = r.j || {};
  $("mode-state").textContent = JSON.stringify(m, null, 1);
  const l = m.lte || {};
  $("lte-state").textContent = "modem " + (l.modem || "-") + ": " + (l.modem_bound ? "bound" : "unbound") +
    " · pppd " + (l.pppd ? "running" : "stopped") +
    " · " + (l.interfaces || []).map((i) => i.name + (i.present ? " up" : " down")).join(", ");
  const c = (await call("/api/v1/config")).j || {};
  const fields = [["timezone", "str"], ["log_level", "str"], ["poll_power_flow_s", "int"], ["poll_settings_s", "int"],
    ["chat_rotate_s", "int"], ["session_hours", "int"], ["relay_advertise_host", "str"], ["ack_style", "str"],
    ["log_max_bytes", "int"], ["log_keep", "int"]];
  $("config").innerHTML = fields.map(([k]) => `<label>${k} <input id="cfg-${k}" value="${esc(c[k] === undefined ? "" : c[k])}"></label>`).join("")
    + `<p class="muted small">users: ${esc((c.users || []).join(", "))} · external cert: ${c.external_cert ? "yes" : "generated self-signed"} · api :${c.api_port} · e2e :${c.relay_port}/${c.util_port} · ui :${c.ui_port}</p>`;
  const b = (await call("/api/v1/backups")).j;
  $("backups").innerHTML = "<tr><th>name</th><th>bytes</th><th>when</th><th></th></tr>" +
    (Array.isArray(b) ? b.map((x) => `<tr><td class="mono small">${esc(x.name)}</td><td>${x.bytes}</td><td>${new Date((x.mtime || 0) * 1000).toLocaleString()}</td><td><button data-restore="${esc(x.name)}">restore</button></td></tr>`).join("") : "");
}

// ---------------------------------------------------------------- driver settings

async function loadConfig() {
  const r = await call("/api/v1/config");
  if (!r.ok || typeof r.j !== "object") return;
  CFG = r.j;
  CFG_READY = true;
  brightnessControls();
  $("s_cfg").textContent = JSON.stringify(CFG, null, 2);
  fillSettingsFields(CFG);
  if (snap && snap.ev) renderEv(snap.ev);
}

// Vendor servers + Grid rewards: one switch. Enabling works on the battery's
// own device token (/root/config.toml cloud_token) with no account login.
let EMALDO_STATUS = null;
function renderEmaldoStatus(s) {
  EMALDO_STATUS = s || null;
  if (s && s.enabled !== undefined) EMALDO_ENABLED = s.enabled === true;
  const status = $("emaldo_status");
  if (status) {
    if (!s) {
      status.textContent = "…";
    } else if (s.enabled) {
      status.textContent = "Enabled · device token";
    } else {
      status.textContent = "Disabled" + (s.device_ready ? " · ready on battery device token" : " · no device token found");
    }
  }
  if ($("emaldo_enable")) {
    $("emaldo_enable").hidden = !!(s && s.enabled);
    $("emaldo_enable").textContent = "Enable";
  }
  if ($("emaldo_disable")) $("emaldo_disable").hidden = !(s && s.enabled);
  updateGridRewardsTab();
}

async function loadEmaldo() {
  const r = await call("/api/v1/emaldo");
  if (r.ok && r.j) renderEmaldoStatus(r.j);
}

async function emaldoEnable() {
  msg("emaldo_msg", "enabling…");
  const r = await call("/api/v1/emaldo/enable", {});
  const j = r.j || {};
  if (r.ok && j.ok !== false) {
    msg("emaldo_msg", "enabled — Emaldo servers and Grid rewards are on (device token)", "");
    renderEmaldoStatus(j.status);
    await loadConfig();
    loadStatus();
    loadGridRewards();
  } else {
    msg("emaldo_msg", "failed: " + (j.error || ("HTTP " + r.status)), "warn");
  }
}

async function emaldoDisable() {
  msg("emaldo_msg", "disabling…");
  const r = await call("/api/v1/emaldo/disable", {});
  const j = r.j || {};
  if (r.ok && j.ok !== false) {
    msg("emaldo_msg", "disabled", "");
    renderEmaldoStatus(j.status);
    await loadConfig();
    loadStatus();
  } else {
    msg("emaldo_msg", "failed: " + (j.error || ("HTTP " + r.status)), "warn");
  }
}

/// Fill the Settings form from a config document (the page's CFG). Called on
/// load and after an Apply, so a later Settings save starts from what was
/// actually applied instead of the copy from page open.
// Save only what the page changed. A whole-document POST from a page that
// has been open for hours silently reverts everything edited elsewhere in
// the meantime (schedule, EV mode, markers — a lost update seen live on a
// fork of this repo). Instead the changed leaves go out as dotted-key
// patches, which the server merges into its live config; leaves that are
// unchanged relative to `base` are never sent, so stale copies of fields
// this page does not manage cannot overwrite newer values.
// `base` is the document `c` was derived from (defaults to the page's CFG).

function diffLeaves(base, cur, path, out) {
  const isObj = (v) => v && typeof v === "object" && !Array.isArray(v);
  if (isObj(cur)) {
    for (const k of Object.keys(cur)) {
      diffLeaves(isObj(base) ? base[k] : undefined, cur[k], path ? path + "." + k : k, out);
    }
  } else if (cur !== undefined && JSON.stringify(base) !== JSON.stringify(cur)) {
    out[path] = cur;
  }
}

// POST `c` as a dotted-key patch against `base`. With no change the current
// document is only read back, so the caller still gets something for CFG;
// a changed key without a dot (should not happen) falls back to the whole
// document. `extra` (e.g. a password for a protected group) rides along in
// both bodies. (Ported from Joel Agrell's fork.)
async function putConfig(c, base, extra) {
  const patch = {};
  diffLeaves(base || CFG || {}, c, "", patch);
  const keys = Object.keys(patch);
  if (!keys.length) return call("/api/v1/config");
  if (!keys.every((k) => k.includes("."))) return call("/api/v1/config", Object.assign({ config: c }, extra));
  return call("/api/v1/config", Object.assign(patch, extra));
}

// Keep the first device's legacy fields. Adding or removing another device
// must preserve unsaved edits to the other rows.
function readExtraPv() {
  const count = Number($("extpv_extra").dataset.count || 0);
  return Array.from({ length: count }, (_, i) => {
    const p = "cfg_extpv_" + i + "_";
    return {
      kind: $(p + "kind").value,
      host: $(p + "host").value.trim(),
      port: Number($(p + "port").value),
      unit_id: Number($(p + "unit").value),
    };
  });
}

function invalidatePvConfirmation() {
  if ($("cfg_extpv_verified")) $("cfg_extpv_verified").checked = false;
}

function renderExtraPv(rows) {
  const container = $("extpv_extra"), add = $("extpv_add");
  if (!container || !add) return;
  container.dataset.count = String(rows.length);
  // Only indices and the static make selector are markup. Device addresses
  // and all other saved values go straight to the input properties.
  container.innerHTML = rows.map((_, i) => {
    const p = "cfg_extpv_" + i + "_";
    return `<h4>Inverter ${i + 2}</h4>
      <div class="sgrid">
        <div class="srow"><label for="${p}kind">Make</label><div class="f"><select id="${p}kind">${$("cfg_extpv_kind").innerHTML}</select></div></div>
        <div class="srow"><label for="${p}host">Host / IP</label><div class="f"><input id="${p}host" required></div></div>
        <div class="srow"><label for="${p}port">Port</label><div class="f"><input id="${p}port" type="number" min="1" max="65535" required></div></div>
        <div class="srow"><label for="${p}unit">Unit id</label><div class="f"><input id="${p}unit" type="number" min="1" max="247" required></div></div>
      </div>
      <p><button type="button" id="${p}remove" data-admin>Remove inverter ${i + 2}</button></p>`;
  }).join("");
  rows.forEach((row, i) => {
    const p = "cfg_extpv_" + i + "_";
    $(p + "kind").value = row.kind || "sunspec";
    $(p + "host").value = row.host || "";
    $(p + "port").value = row.port ?? 502;
    $(p + "unit").value = row.unit_id ?? 1;
    for (const suffix of ["kind", "host", "port", "unit"]) {
      $(p + suffix).oninput = invalidatePvConfirmation;
    }
    $(p + "remove").onclick = () => {
      invalidatePvConfirmation();
      renderExtraPv(readExtraPv().filter((_, j) => i !== j));
    };
  });
  add.disabled = rows.length >= 7;
  add.onclick = () => {
    if (!add.disabled) {
      invalidatePvConfirmation();
      renderExtraPv([...readExtraPv(), {}]);
    }
  };
}

function fillSettingsFields(CFG) {
  // A fresh config refill discards any unsaved preset's hourly grid share.
  TARIFF_PRESET_HOURLY_SHARE = null;
  const m = CFG.mqtt || {}, pr = CFG.prices || {}, so = CFG.solar || {},
        hw = CFG.hardware || {}, dv = CFG.device || {};
  const po = (ROLE === "bridge" && CFG.driver && CFG.driver.policy) || CFG.policy || {};
  $("cfg_mqtt_on").checked = !!m.broker_url;
  $("cfg_mqtt_box").hidden = !$("cfg_mqtt_on").checked;
  $("cfg_mqtt_url").value = m.broker_url || "";
  if ($("cfg_mqtt_user")) $("cfg_mqtt_user").value = m.username || "";
  if ($("cfg_mqtt_pass")) $("cfg_mqtt_pass").value = m.password || "";
  $("cfg_mqtt_prefix").value = m.topic_prefix || "emaldo/powercore";
  $("cfg_mqtt_disc").value = String(m.ha_discovery !== false);
  $("cfg_mqtt_dprefix").value = m.discovery_prefix || "homeassistant";
  if ($("cfg_emaldo_connect") && ROLE !== "bridge") {
    $("cfg_emaldo_connect").checked = !!(CFG.vendor_cloud && CFG.vendor_cloud.enabled);
  }
  $("cfg_prices_enabled").value = String(!!pr.enabled);
  $("cfg_prices_area").value = pr.area || "";
  $("cfg_prices_currency").value = pr.currency || "EUR";
  if ($("cfg_prices_display")) $("cfg_prices_display").value = pr.display_currency || "";
  if ($("cfg_timezone")) $("cfg_timezone").value = hw.display_timezone || "UTC";
  $("cfg_prices_refresh").value = pr.refresh_secs ?? 21600;
  if ($("cfg_prices_forecast")) $("cfg_prices_forecast").value = pr.forecast || "";
  $("cfg_solar_enabled").value = String(!!so.enabled);
  $("cfg_solar_lat").value = so.latitude ?? "";
  $("cfg_solar_lon").value = so.longitude ?? "";
  $("geo_addr").value = so.address || "";
  $("wz_addr").value = so.address || "";
  // The setup guide's step 1 reflects what is set, even before it is opened:
  // its <select> otherwise sits on the first option (DK1) however the page is
  // reached.
  if (pr.area && [...$("wz_area").options].some((o) => o.value === pr.area)) $("wz_area").value = pr.area;
  $("cfg_solar_mppts").value = (so.connected_mppts || []).join(",");
  $("cfg_solar_pr").value = so.performance_ratio ?? 0.8;
  renderSolarStrings(so.strings || []);
  $("cfg_reserve").value = po.reserve_percent ?? 15;
  $("cfg_absmin").value = po.absolute_min_percent ?? 10;
  if ($("cfg_emerg")) $("cfg_emerg").checked = !!po.emergency_charge_enabled;
  if ($("cfg_emerg_margin")) $("cfg_emerg_margin").value = po.emergency_charge_margin_percent ?? 1;
  if ($("cfg_rr_on")) {
    const rr = po.reserve_recharge || {};
    $("cfg_rr_on").checked = rr.enabled !== false;
    $("cfg_rr_start").value = rr.start_percent ?? 1;
    $("cfg_rr_band").value = rr.band_percent ?? 2;
    $("cfg_rr_power").value = rr.power_w ?? 500;
    $("cfg_rr_window").value = rr.window_minutes ?? 120;
  }
  const op = po.optimizer || {};
  $("cfg_opt_margin").value = op.reserve_margin_percent ?? 0;
  $("cfg_sleep").checked = !(po.sleep && po.sleep.enabled === false);
  $("cfg_daylight").value = po.sleep?.daylight ?? "probe";
  const dr = po.derate || {};
  if ($("cfg_derate")) $("cfg_derate").checked = dr.enabled !== false;
  const dnum = (id, v, d) => { const e = $(id); if (e) e.value = (v === undefined || v === null) ? d : v; };
  dnum("cfg_d_charge_min", dr.charge_temp_min_c, 0);
  dnum("cfg_d_charge_max", dr.charge_temp_max_c, 55);
  dnum("cfg_d_charge_lo", dr.charge_derate_temp_low_c, 5);
  dnum("cfg_d_charge_hi", dr.charge_derate_temp_high_c, 45);
  dnum("cfg_d_disch_min", dr.discharge_temp_min_c, -20);
  dnum("cfg_d_disch_max", dr.discharge_temp_max_c, 60);
  dnum("cfg_d_disch_hi", dr.discharge_derate_temp_high_c, 50);
  dnum("cfg_d_soc_taper", dr.soc_taper_start_percent, 95);
  dnum("cfg_d_soc_full", dr.soc_hard_stop_percent, 99.5);
  dnum("cfg_d_soc_dlo", dr.soc_taper_discharge_start_percent, 10);
  dnum("cfg_d_soc_empty", dr.soc_empty_percent, 3);
  dnum("cfg_d_cell_hi", dr.cell_derate_high_mv, 3100);
  dnum("cfg_d_cell_lo", dr.cell_empty_mv, 2900);
  dnum("cfg_d_max_charge", dr.max_charge_w, 10800);
  dnum("cfg_d_max_discharge", dr.max_discharge_w, 10800);
  if ($("cfg_d_climit")) $("cfg_d_climit").checked = dr.proactive_current_limit !== false;
  dnum("cfg_d_climit_trip", dr.current_limit_trip_a, 45);
  dnum("cfg_d_climit_rel", dr.current_limit_release_a, 25);
  dnum("cfg_d_climit_hold", dr.current_limit_holdoff_s, 60);
  dnum("cfg_d_max_bank_a", dr.max_bank_current_a, 0);
  dnum("cfg_d_max_pack_a", dr.max_pack_current_a, 0);
  const hf = po.heat_film || {};
  if ($("cfg_hf_outdoors")) $("cfg_hf_outdoors").checked = !!hf.battery_outdoors;
  if ($("cfg_hf_mode")) $("cfg_hf_mode").value = hf.mode || "auto";
  dnum("cfg_hf_on_below", hf.on_below_c, 5);
  dnum("cfg_hf_off_above", hf.off_above_c, 10);
  dnum("cfg_hf_min_interval", hf.min_interval_s, 120);
  const ct = CFG.control || {};
  if ($("cfg_deadman")) $("cfg_deadman").value = ct.deadman_secs ?? 120;
  $("cfg_opt_spread").value = op.min_spread_eur_kwh ?? 0.03;
  $("cfg_opt_eta").value = op.round_trip_eff ?? 0.9;
  $("cfg_opt_max").value = op.max_soc_percent ?? 100;
  const tf = op.tariff || {};
  $("cfg_tariff_enabled").value = String(!!tf.enabled);
  $("cfg_tariff_preset").value = tf.preset || "custom";
  $("cfg_tariff_markup").value = tf.import_markup_eur_kwh ?? 0;
  $("cfg_tariff_import_share").value = pct100(tf.import_markup_spot_share ?? 0);
  $("cfg_tariff_export_share").value = pct100(tf.export_markup_spot_share ?? 0);
  $("cfg_tariff_hourly_extra").value = tf.hourly_extra_eur_kwh ?? 0;
  $("cfg_tariff_vat").value = tf.vat_rate ?? 0;
  $("cfg_tariff_vat_import").checked = tf.vat_on_import !== false;
  if ($("cfg_grid_company")) $("cfg_grid_company").value = tf.grid_company || "";
  $("cfg_tariff_export_fee").value = tf.export_fee_eur_kwh ?? 0;
  $("cfg_tariff_export_floor").value = tf.export_floor_eur_kwh ?? 0;
  resetPlanPlannerValues();
  $("cfg_wear").value = op.wear_eur_per_kwh ?? 0;
  $("cfg_load_margin").value = op.load_margin_percent ?? 0;
  const lt = op.load_temp || {};
  $("cfg_load_temp_on").checked = !!lt.enabled;
  $("cfg_load_temp_w").value = lt.w_per_degree ?? 0;
  $("cfg_load_temp_below").value = lt.below_c ?? 15;
  $("cfg_ev_no_discharge").checked = op.ev_no_discharge !== false;
  const sellSaved = !!op.sell_from_battery;
  $("cfg_sell_from_battery").checked = sellSaved;
  // A background config refresh must not undo a click on the Plan page that
  // has not been reflected here yet; only follow genuine changes.
  if ($("p_sell_from_battery") && (sellFromCfg === null || sellFromCfg !== sellSaved)) {
    $("p_sell_from_battery").checked = sellSaved;
  }
  sellFromCfg = sellSaved;
  updateDkRow();
  $("cfg_profile").value = hw.profile || "powercore2";
  $("cfg_inv_family").value = hw.inverter_family || "auto";
  if ($("cfg_ev_phases")) $("cfg_ev_phases").value = String(hw.ev_phases || 1);
  if ($("cfg_ev_present")) $("cfg_ev_present").checked = hw.ev_enabled !== false;
  const pb = po.phase_balance || {};
  if ($("cfg_phasebal_on")) {
    $("cfg_phasebal_on").checked = !!pb.enabled;
    $("cfg_phasebal_map").value = (pb.inverter_phases || [0, 1, 2]).map((p) => p + 1).join(",");
    if ($("cfg_phasebal_gain")) $("cfg_phasebal_gain").value = pb.gain ?? 0.5;
    // The password is asked once per change and never kept in the form.
    if ($("cfg_phasebal_pw")) $("cfg_phasebal_pw").value = "";
  }
  const sb = po.slot_balance || {};
  if ($("cfg_slotbal_on")) {
    $("cfg_slotbal_on").checked = !!sb.enabled;
    $("cfg_slotbal_start").value = sb.start_after_secs ?? 300;
    $("cfg_slotbal_stop").value = sb.stop_before_secs ?? 30;
    $("cfg_slotbal_max").value = sb.max_correction_w ?? 1000;
  }
  const fg = po.fuse_guard || {};
  if ($("cfg_fuseguard_on")) $("cfg_fuseguard_on").checked = fg.enabled !== false;
  if ($("cfg_fuseguard_a")) $("cfg_fuseguard_a").value = fg.main_fuse_a ?? 16;
  if ($("cfg_fuseguard_pct")) $("cfg_fuseguard_pct").value = fg.limit_percent ?? 80;
  renderEvFuseSummary();
  const xp = CFG.external_pv || {};
  if ($("cfg_extpv_on")) $("cfg_extpv_on").checked = !!xp.enabled;
  if ($("cfg_extpv_kind")) $("cfg_extpv_kind").value = xp.kind || "growatt";
  if ($("cfg_extpv_host")) $("cfg_extpv_host").value = xp.host || "";
  if ($("cfg_extpv_port")) $("cfg_extpv_port").value = xp.port ?? 502;
  if ($("cfg_extpv_unit")) $("cfg_extpv_unit").value = xp.unit_id ?? 1;
  if ($("cfg_extpv_planning")) $("cfg_extpv_planning").value = xp.planning || "off";
  if ($("cfg_extpv_limit")) $("cfg_extpv_limit").value = xp.external_limit_w || "";
  if ($("cfg_extpv_verified")) $("cfg_extpv_verified").checked = xp.topology_confirmed === true;
  for (const suffix of ["on", "kind", "host", "port", "unit", "planning", "limit"]) {
    const el = $("cfg_extpv_" + suffix);
    if (el) el.oninput = invalidatePvConfirmation;
  }
  renderExtraPv(xp.additional || []);
  const oc = OCPP || {};
  if ($("cfg_ev_allow_both")) $("cfg_ev_allow_both").checked = !!hw.ev_allow_both;
  if ($("cfg_ocpp_on")) {
    $("cfg_ocpp_on").checked = !!oc.enabled;
    if ($("cfg_ocpp_mode")) $("cfg_ocpp_mode").value = oc.charge_mode || "schedule";
    applyOcppUi($("cfg_ocpp_mode") ? $("cfg_ocpp_mode").value : "schedule");
    $("cfg_ocpp_port").value = oc.ocpp_port ?? 8887;
    $("cfg_ocpp_pw").value = "";
    $("cfg_ocpp_pw").placeholder = oc.password_set ? "set (empty keeps it)" : "empty: any device on the LAN";
    $("cfg_ocpp_a").value = oc.max_current_a ?? 16;
    if ($("cfg_ocpp_min_a")) $("cfg_ocpp_min_a").value = oc.min_current_a ?? 6;
    $("cfg_ocpp_phases").value = String(oc.phases === 1 ? 1 : 3);
    $("cfg_ocpp_prio").value = oc.priority === "ev" ? "ev" : "battery";
    $("cfg_ocpp_batdis").checked = !!oc.charge_from_battery_discharge;
    $("cfg_ocpp_metered").checked = oc.in_grid_meter !== false;
    if ($("cfg_ocpp_night_start")) $("cfg_ocpp_night_start").value = oc.night_start || "23:00";
    if ($("cfg_ocpp_night_end")) $("cfg_ocpp_night_end").value = oc.night_end || "06:00";
    if ($("cfg_ocpp_sched_mode")) $("cfg_ocpp_sched_mode").value = oc.schedule_mode || "follow_schedule";
    if ($("cfg_ocpp_outside_mode")) $("cfg_ocpp_outside_mode").value = oc.outside_mode || "not_high";
    if ($("cfg_ocpp_ready_by")) $("cfg_ocpp_ready_by").value = oc.ready_by || "07:00";
    if ($("cfg_ocpp_target_kwh")) $("cfg_ocpp_target_kwh").value = oc.target_kwh ?? 0;
    if ($("cfg_ocpp_charge_now_h")) $("cfg_ocpp_charge_now_h").value = oc.charge_now_hours ?? 4;
  }
  updateEvTabs();
  $("cfg_can").value = String(!!hw.can_listen);
  $("cfg_can_poll").value = String(!!hw.can_poll);
  $("cfg_meter").value = String(!!hw.meter_enabled);
  $("cfg_poll").value = hw.poll_interval_secs ?? 5;
  $("cfg_device_name").value = dv.name || "Power Core";
  if ($("cfg_brand")) $("cfg_brand").value = (CFG.web && CFG.web.brand_name) || DEFAULT_BRAND;
  if ($("cfg_flow_style")) $("cfg_flow_style").value = (CFG.web && CFG.web.flow_style) === "simple" ? "simple" : "illustrated";
  if ($("cfg_flow_unit")) $("cfg_flow_unit").value = ["ampere", "cost"].includes(CFG.web && CFG.web.flow_unit) ? CFG.web.flow_unit : "watt";
  if ($("cfg_theme")) $("cfg_theme").value = ["dark", "light"].includes(CFG.web && CFG.web.theme) ? CFG.web.theme : "system";
  if ($("cfg_show_savings")) $("cfg_show_savings").checked = !!(CFG.web && CFG.web.show_savings);
  if ($("cfg_live_open")) $("cfg_live_open").checked = !CFG.web || CFG.web.live_without_login !== false;
  if ($("cfg_update_at_login")) $("cfg_update_at_login").checked = !!(CFG.web && CFG.web.update_check_at_login);
  $("cfg_display").value = String(hw.display_enabled !== false);
  $("cfg_ups").checked = !!hw.display_ups_installed;
  $("cfg_brightness").value = hw.display_brightness ?? 50;
  $("cfg_bl_timeout").value = hw.display_backlight_timeout_secs ?? 60;
  const hist = CFG.history || {};
  if ($("cfg_hist_raw")) $("cfg_hist_raw").value = hist.raw_days ?? 30;
  if ($("cfg_hist_rollup")) $("cfg_hist_rollup").value = hist.rollup_days ?? 0;
  if ($("p_reserve")) $("p_reserve").value = po.reserve_percent ?? 15;
  if ($("p_absmin")) $("p_absmin").value = po.absolute_min_percent ?? 10;
  // The Plan page's limits come from the policy too, so a reload shows the
  // applied cap (0 = no cap, shown as an empty "no limit" field).
  if ($("p_charge")) $("p_charge").value = po.charge_limit_w ?? 0;
  if ($("p_discharge")) $("p_discharge").value = po.discharge_limit_w ?? 0;
  if ($("cfg_charge_limit")) $("cfg_charge_limit").value = po.charge_limit_w ?? 0;
  if ($("cfg_discharge_limit")) $("cfg_discharge_limit").value = po.discharge_limit_w ?? 0;
  if ($("cfg_grid_company")) $("cfg_grid_company").value = ((po.optimizer || {}).tariff || {}).grid_company || "";
  // The fields above hold EUR; show them in the display currency.
  EUR_SETTINGS.forEach((id) => { const el = $(id); if (el) delete el.dataset.eur; });
  updateKrHints();
  renderLimitsSummary(po);
  renderSetupOverview();
}

// Plan tab: the limits are set in Base information; one line says what they are.
function renderLimitsSummary(po) {
  const el = $("p_limits_summary");
  if (!el || ROLE === "bridge") return;
  const op = po.optimizer || {};
  const lim = (w) => (w > 0 ? w + " W" : "no limit");
  el.innerHTML = "Reserve <b>" + (po.reserve_percent ?? 15) + " %</b> · never below <b>" + (po.absolute_min_percent ?? 10) + " %</b> · charge "
    + lim(po.charge_limit_w || 0) + ", discharge " + lim(po.discharge_limit_w || 0) + " · selling battery energy <b>" + (op.sell_from_battery ? "on" : "off")
    + '</b> — <a data-goto="battery">change in Base information</a>';
  el.querySelector("a").addEventListener("click", () => openSettingsSection("battery"));
}

/// Open the settings form at a section: the form lives on the Base
/// information page; the solar checks jump to the Solar page.
function openSettingsSection(sec) {
  if (sec === "solar") { openTab("solar", true); return; }
  openTab("base", true);
  showSetSec(sec);
  const card = $("set_card");
  if (card) card.scrollIntoView({ behavior: "smooth" });
}
function showSetSec(sec) {
  document.querySelectorAll("#set_tabs button").forEach((b) => b.classList.toggle("on", b.dataset.sec === sec));
  document.querySelectorAll("#set_card .set-sec").forEach((d) => { d.hidden = d.id !== "sec_" + sec; });
  const save = $("set_save_row");
  // The safety limits keep their own two-step confirm; the EV charger
  // settings are saved with the form-wide row like every other section.
  if (save) save.hidden = sec === "limits";
  if (sec === "prices") loadOwners($("cfg_prices_area").value).then((l) => {
    if (l === null) msg("eds_msg", "The list of grid companies could not be loaded now; type the name.", "warn");
    else showSeFee();
  });
}

// "Your setup": what the unit is set up to do, in sentences, and what looks wrong.
function renderSetupOverview() {
  const box = $("set_overview");
  if (!box || !CFG || ROLE === "bridge") return;
  const po = CFG.policy || {}, op = po.optimizer || {}, tf = op.tariff || {}, pr = CFG.prices || {}, so = CFG.solar || {}, m = CFG.mqtt || {}, hw = CFG.hardware || {};
  const lines = [];
  const link = (sec, text) => '<a data-goto="' + sec + '">' + text + "</a>";
  const opt = appliedPlanOption();
  if (opt === "schedule") lines.push("The battery follows your <b>manual schedule</b>. " + '<a data-tab="schedule">Schedule</a>');
  else if (appliedMode() === "optimize") lines.push("<b>" + esc(planLabel(appliedPlanner()).replace(/ plan$/, "")) + "</b> plans the battery for the lowest bill. " + '<a data-tab="plan">Plan</a>');
  else lines.push("The battery follows its <b>own built-in behaviour</b> (" + esc(MODE_NAME[appliedMode()] || appliedMode()) + "); nothing plans around prices. " + '<a data-tab="plan">Plan</a>');
  lines.push("Keeps <b>" + (po.reserve_percent ?? 15) + " %</b> in reserve and never goes below <b>" + (po.absolute_min_percent ?? 10) + " %</b>. "
    + (op.sell_from_battery ? "May sell battery energy to the grid." : "Does not sell battery energy to the grid.") + " " + link("battery", "Battery"));
  if (pr.enabled) {
    lines.push("Prices: <b>" + esc(pr.area || "?") + "</b>, shown in " + esc(priceUnit() === "kr" ? (FX.currency || "kr") : priceUnit())
      + (tf.enabled ? ", with the " + esc({ dk: "Danish", se: "Swedish", fi: "Finnish" }[tf.preset] || "custom") + " tariff"
        + ((tf.hourly_grid_eur || []).length ? " and the hourly tariff of " + esc(tf.grid_company || "the grid company")
          : tf.grid_company ? " (grid company " + esc(tf.grid_company) + ")" : "") : ", spot only (no tariff)") + ". " + link("prices", "Prices"));
  } else lines.push("Prices are <b>off</b>. " + link("prices", "Prices"));
  const strings = so.strings || [];
  const kwp = strings.reduce((a, s) => a + (s.panels || 0) * (s.panel_wp || 0), 0) / 1000;
  lines.push(so.enabled && strings.length
    ? "Solar: <b>" + strings.length + " string" + (strings.length === 1 ? "" : "s") + ", " + kwp.toFixed(1) + " kWp</b>. " + link("solar", "Solar")
    : "No solar forecast. " + link("solar", "Solar"));
  const extras = [];
  if (m.broker_url) extras.push("Home Assistant over MQTT");
  if (hw.ev_enabled !== false) extras.push("EV charger");
  if (CFG.external_pv && CFG.external_pv.enabled) extras.push("external solar inverter");
  if (!(po.sleep && po.sleep.enabled === false)) extras.push("inverters sleep in quiet hours");
  if (extras.length) lines.push("Also: " + extras.join(", ") + ". " + link("integrations", "Integrations"));
  box.innerHTML = lines.map((l) => "<p>" + l + "</p>").join("");
  // Checks.
  const checks = [];
  if (!pr.enabled && appliedMode() === "optimize") checks.push(["prices", "Prices are off, so the planner has nothing to plan with."]);
  if (pr.enabled && !pr.area) checks.push(["prices", "No price area is set."]);
  if (!so.latitude && !so.longitude) checks.push(["prices", "No location: look up the address so the solar forecast and sunrise are right."]);
  if (so.enabled && !strings.length) checks.push(["solar", "The solar forecast is on but no panel string is set."]);
  if (pr.enabled && (!tf.enabled || (!(tf.import_markup_eur_kwh > 0) && !(tf.import_markup_spot_share > 0) && !(tf.hourly_grid_eur || []).length)))
    checks.push(["prices", "The tariff adds nothing to the spot price, so the planner sees prices far below your bill."]);
  if ((po.reserve_percent ?? 15) < (po.absolute_min_percent ?? 10)) checks.push(["battery", "The reserve is below the absolute minimum."]);
  const ul = $("set_checks");
  ul.innerHTML = checks.length
    ? checks.map(([sec, t]) => "<li>" + esc(t) + " " + link(sec, "Fix") + "</li>").join("")
    : '<li class="ok">No problems found in these settings.</li>';
  document.querySelectorAll("#set_overview_card a[data-goto]").forEach((a) => a.addEventListener("click", () => {
    if (a.dataset.goto === "expert" && !advOn()) setAdv(true);
    openSettingsSection(a.dataset.goto);
  }));
  document.querySelectorAll("#set_overview_card a[data-tab]").forEach((a) => a.addEventListener("click", () => openTab(a.dataset.tab, true)));
}

// Price area from a geocoded place: the country from the name, the area
// from the coordinates (DK1/DK2 split at the Great Belt; Swedish areas by
// latitude, roughly). Only a suggestion: the user confirms.
function suggestArea(name, lat, lon) {
  const n = (name || "").toLowerCase();
  if (/danmark|denmark/.test(n)) return lon < 11.0 ? "DK1" : "DK2";
  if (/sverige|sweden/.test(n)) return lat >= 65.5 ? "SE1" : lat >= 61.5 ? "SE2" : lat >= 57.3 ? "SE3" : "SE4";
  if (/suomi|finland/.test(n)) return "FI";
  return "";
}
function showAreaSuggestion(area) {
  const el = $("set_area_hint");
  if (!el || !area) return;
  if (($("cfg_prices_area").value || "").toUpperCase() === area) { el.textContent = "Matches the address."; return; }
  el.innerHTML = "The address suggests <b>" + area + '</b>. <a id="use_area">Use it</a>';
  $("use_area").addEventListener("click", () => {
    $("cfg_prices_area").value = area;
    if ($("cfg_tariff_preset").value === "custom") { $("cfg_tariff_preset").value = area.slice(0, 2).toLowerCase(); applyTariffPreset(); }
    updateDkRow();
    el.textContent = "Set to " + area + " — press Save settings.";
  });
}

// Grid companies offered as suggestions for the area's country; any other
// name may be typed. Denmark: the owners in Energi Data Service (fetched
// once). Sweden and Finland: the regulators' lists built into the app
// (Ei with each area's transfer fee; Energiavirasto names only).
let OWNERS = null;
let NORDIC = null;
let OWNER_NAMES = [];
async function loadOwners(area) {
  const country = (area || "").slice(0, 2).toUpperCase();
  let names = [];
  if (country === "DK") {
    if (!OWNERS) {
      const r = await call("/api/v1/tariff/dk/owners");
      if (r.ok && r.j && Array.isArray(r.j.owners)) OWNERS = r.j.owners;
      else return null;
    }
    names = OWNERS;
  } else if (country === "SE" || country === "FI") {
    if (!NORDIC) {
      try { NORDIC = await (await fetch("/grid_companies.json")).json(); } catch (e) { return null; }
    }
    names = (NORDIC[country.toLowerCase()] || { companies: [] }).companies.map((c) => c.name);
  }
  OWNER_NAMES = names;
  return names;
}

// Sweden: Ei's per-kWh transfer fee for a listed area, and the markup it
// makes with the energy tax (36 öre in 2026) and a typical retailer margin
// (5 öre), all excl. VAT, as in the Swedish preset.
const SE_TAX_AND_RETAIL_ORE = 41;
function seCompany(name) {
  return NORDIC && NORDIC.se ? NORDIC.se.companies.find((c) => c.name === (name || "").trim()) : null;
}
function seMarkupText(c) {
  const total = c.ore_kwh + SE_TAX_AND_RETAIL_ORE;
  return "transfer fee " + c.ore_kwh + " öre/kWh (" + c.year + ", Ei) + energy tax 36 + retailer about 5 = "
    + total.toFixed(1) + " öre/kWh excl. VAT";
}
// A drop-down of names under a text field: all of them on click, narrowed
// while typing; any other name may still be typed.
function attachPickList(input, names) {
  let box = null, on = -1;
  const close = () => { if (box) box.remove(); box = null; on = -1; };
  const choose = (name) => {
    input.value = name;
    close();
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new Event("change", { bubbles: true }));
  };
  const open = () => {
    const all = names();
    const q = input.value.trim().toLowerCase();
    const exact = all.some((n) => n.toLowerCase() === q);
    const shown = !q || exact ? all : all.filter((n) => n.toLowerCase().includes(q));
    if (!box) {
      box = document.createElement("div");
      box.className = "picklist";
      document.body.appendChild(box);
    }
    const r = input.getBoundingClientRect();
    box.style.left = (r.left + window.scrollX) + "px";
    box.style.top = (r.bottom + window.scrollY + 2) + "px";
    box.style.minWidth = r.width + "px";
    box.textContent = "";
    if (!all.length) {
      const d = document.createElement("div");
      d.className = "none";
      d.textContent = "No list here (yet): type the name as on your bill.";
      box.appendChild(d);
    }
    for (const n of shown) {
      const d = document.createElement("div");
      d.textContent = n;
      if (n.toLowerCase() === q) d.className = "on";
      d.addEventListener("mousedown", (e) => { e.preventDefault(); choose(n); });
      box.appendChild(d);
    }
    on = -1;
    const cur = box.querySelector(".on");
    if (cur) cur.scrollIntoView({ block: "nearest" });
  };
  input.addEventListener("focus", open);
  input.addEventListener("click", () => { if (!box) open(); });
  input.addEventListener("input", (e) => { if (e.isTrusted) open(); });
  input.addEventListener("blur", close);
  input.addEventListener("keydown", (e) => {
    if (!box) { if (e.key === "ArrowDown") open(); return; }
    const items = [...box.querySelectorAll("div:not(.none)")];
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      on = Math.max(0, Math.min(items.length - 1, on + (e.key === "ArrowDown" ? 1 : -1)));
      items.forEach((d, i) => d.classList.toggle("on", i === on));
      if (items[on]) items[on].scrollIntoView({ block: "nearest" });
    } else if (e.key === "Enter" && items[on]) {
      e.preventDefault();
      choose(items[on].textContent);
    } else if (e.key === "Escape") {
      close();
    }
  });
}

function sekPerEur() { return FX.currency === "SEK" && FX.rate ? FX.rate : SEK_PER_EUR_GUESS; }
function showSeFee() {
  if (!($("cfg_prices_area").value || "").toUpperCase().startsWith("SE")) return;
  const c = seCompany($("cfg_grid_company").value);
  if (!c) return;
  if (c.ore_kwh == null) { msg("eds_msg", "Ei lists no per-kWh fee for this area (it may charge by power instead); use your bill."); return; }
  $("eds_msg").innerHTML = "Ei: " + esc(seMarkupText(c)) + '. <a id="use_se_fee">Put it in Import markup</a>';
  $("use_se_fee").addEventListener("click", () => {
    const el = $("cfg_tariff_markup");
    el.dataset.eur = (c.ore_kwh + SE_TAX_AND_RETAIL_ORE) / 100 / sekPerEur();
    // The Ei figure is a flat per-kWh markup: a preset's spot-percentage
    // component would sit on top of it, so clear the share it filled.
    $("cfg_tariff_import_share").value = 0;
    updateKrHints();
    msg("eds_msg", "Import markup set from Ei's figures and the spot-percentage markup cleared; check it against your bill and press Save settings.");
  });
}



function renderSolarStrings(list) {
  const t = $("cfg_solar_strings");
  t.querySelectorAll("tr.ss").forEach((e) => e.remove());
  let kwp = 0;
  list.forEach((st) => {
    kwp += (st.panels || 0) * (st.panel_wp || 0) / 1000;
    const tr = document.createElement("tr");
    tr.className = "ss";
    tr.innerHTML = '<td><input class="ss_name" value="' + esc(st.name || "") + '"></td>'
      + '<td><input class="ss_panels" type="number" value="' + (st.panels || 0) + '"></td>'
      + '<td><input class="ss_wp" type="number" value="' + (st.panel_wp || 0) + '"></td>'
      + '<td><input class="ss_tilt" type="number" value="' + (st.tilt_deg || 0) + '"></td>'
      + '<td><input class="ss_az" type="number" value="' + (st.azimuth_deg || 0) + '"></td>'
      + '<td><select class="ss_bi"><option value="true">yes</option><option value="false">no</option></select></td>'
      + '<td><button type="button" class="ghost rm">×</button></td>';
    t.appendChild(tr);
    tr.querySelector(".ss_bi").value = String(!!st.bifacial);
    const rm = tr.querySelector(".rm");
    if (rm) rm.addEventListener("click", () => { tr.remove(); recountSolarStrings(); });
  });
  const sum = $("pv_kwp_summary");
  if (sum) sum.textContent = kwp > 0
    ? "Installed: " + (Math.round(kwp * 100) / 100) + " kWp over " + list.length + " string" + (list.length === 1 ? "" : "s") + "."
    : "";
}

function recountSolarStrings() {
  const rows = [];
  $("cfg_solar_strings").querySelectorAll("tr.ss").forEach((tr) => {
    const v = (c) => parseFloat((tr.querySelector("." + c) || {}).value || "0") || 0;
    rows.push({ panels: v("ss_panels"), panel_wp: v("ss_wp") });
  });
  let kwp = 0;
  rows.forEach((r) => { kwp += r.panels * r.panel_wp / 1000; });
  const sum = $("pv_kwp_summary");
  if (sum) sum.textContent = kwp > 0
    ? "Installed: " + (Math.round(kwp * 100) / 100) + " kWp over " + rows.length + " string" + (rows.length === 1 ? "" : "s") + "."
    : "";
}

function readSolarStrings() {
  const out = [];
  $("cfg_solar_strings").querySelectorAll("tr.ss").forEach((tr) => {
    const q = (cls) => tr.querySelector("." + cls);
    const val = (cls, d) => { const e = q(cls); return e ? e.value : d; };
    out.push({
      name: val("ss_name", ""),
      panels: parseInt(val("ss_panels", "0") || "0"),
      panel_wp: parseInt(val("ss_wp", "0") || "0"),
      tilt_deg: parseFloat(val("ss_tilt", "0") || "0"),
      azimuth_deg: parseFloat(val("ss_az", "0") || "0"),
      bifacial: (q("ss_bi") ? q("ss_bi").value : "false") === "true",
    });
  });
  return out;
}

// Dim the front-panel backlight from Settings without touching the rest of the
// config: the number input applies live (debounced) so the slider effect is
// visible on the battery before the full config is saved.
let blTimer = null;
function brightnessControls() {
  const el = $("cfg_brightness");
  if (!el || el.dataset.wired) return;
  el.dataset.wired = "1";
  el.addEventListener("input", () => {
    clearTimeout(blTimer);
    blTimer = setTimeout(async () => {
      const v = Math.max(0, Math.min(100, parseInt(el.value, 10) || 0));
      const r = await call("/api/v1/config", { "hardware.display_brightness": v });
      if (r.ok) msg("cfg_msg", "brightness set to " + v + "%", "");
    }, 350);
  });
}

// Percent ⇄ fraction for the spot-share fields, without float artifacts:
// 0.07 * 100 reads 7.000000000000001, and 7.2 / 100 is not quite 0.072, so
// the raw conversions both display dirty and diff dirty (an unchanged share
// would be patched again on every save). Rounding at six decimals of the
// percent — eight of the fraction — is exact for anything a bill shows.
const pct100 = (frac) => Math.round(frac * 1e8) / 1e6;
const frac100 = (pct) => Math.round(pct * 1e6) / 1e8;
// A preset's hourly grid share has no field of its own; it rides here until
// the save reads it (cleared whenever the form is refilled from the config
// or switched to a preset that does not set it, such as custom).
let TARIFF_PRESET_HOURLY_SHARE = null;
// Mirrors TariffConfig::validation_error in tariff.rs: money bounds are in
// EUR/kWh (fields may display kronor; data-rate converts back to EUR).
const TARIFF_NUMBER_FIELDS = [
  { id: "cfg_tariff_markup", label: "Import markup", min: -5, max: 5, eur: true },
  { id: "cfg_tariff_import_share", label: "Import spot markup", min: -100, max: 100, pct: true },
  { id: "cfg_tariff_export_share", label: "Export spot markup", min: -100, max: 100, pct: true },
  { id: "cfg_tariff_hourly_extra", label: "Hourly-tariff other charges", min: -5, max: 5, eur: true },
  { id: "cfg_tariff_vat", label: "VAT rate", min: 0, max: 1 },
  { id: "cfg_tariff_export_fee", label: "Export fee", min: -5, max: 5, eur: true },
  { id: "cfg_tariff_export_floor", label: "Export floor", min: -5, max: 5, eur: true },
];
const tariffFieldSpec = (id) => TARIFF_NUMBER_FIELDS.find((f) => f.id === id);

// Convert a validated field to its stored value (EUR/kWh, spot fraction, or
// VAT fraction). Never fall back to 0 on blank or non-finite input.
function tariffFieldValue(id) {
  const f = tariffFieldSpec(id), el = $(id);
  const v = Number((el.value ?? "").toString().trim());
  if (f.pct) return frac100(v);
  if (f.eur) return v / (parseFloat(el.dataset.rate) || 1);
  return v;
}

function tariffFieldError(id) {
  const f = tariffFieldSpec(id), el = $(id);
  const raw = el ? (el.value ?? "").toString().trim() : "";
  if (!el || el.validity?.badInput) return f.label + " must be a valid number";
  if (raw === "") return f.label + " must be a number; a blank field is not 0";
  if (!Number.isFinite(Number(raw))) return f.label + " must be a finite number";
  const v = tariffFieldValue(id);
  if (!Number.isFinite(v)) return f.label + " must be a finite number";
  // Spot shares have percentage bounds in the form and fraction bounds in
  // storage; check against the matching unit.
  const checked = f.pct ? Number(raw) : v;
  if (checked < f.min || checked > f.max) {
    const range = f.pct ? `${f.min}..${f.max} %` : f.eur ? `${f.min}..${f.max} EUR/kWh` : `${f.min}..${f.max}`;
    return `${f.label} must be within ${range}${f.eur ? " after currency conversion" : ""}`;
  }
  return null;
}

// Save the Settings form as a dotted-key patch. `section` names the page
// whose button was pressed: only the Base information save writes (and
// validates) the tariff section — the Solar and EV charger buttons share
// this handler, so their hidden tariff fields must neither fail their save
// nor overwrite the stored tariff with stale values. Returns true only when
// the configuration save and any attempted charger save both succeeded.
async function saveSettings(section) {
  const withTariff = section !== "solar" && section !== "ev";
  if (!CFG) return false;
  // Validate synchronously, before any network round-trip.
  if (withTariff) {
    for (const f of TARIFF_NUMBER_FIELDS) {
      const why = tariffFieldError(f.id);
      if (why) { msg("cfg_msg", why, "bad"); return false; }
    }
  }
  const c = JSON.parse(JSON.stringify(CFG));  // The schedule and the mode may have changed since this page loaded the
  // settings; keep the engine's current ones instead of the old copy.
  const fresh = await call("/api/v1/config");
  if (fresh.ok && fresh.j && fresh.j.policy) {
    for (const k of ["mode", "manual_schedule", "override_slots", "override_repeat", "override_until", "override_high",
      "override_low", "override_default", "override_set_by", "override_set_at"]) {
      if (k in fresh.j.policy) c.policy[k] = fresh.j.policy[k];
    }
  }
  const b = (id) => $(id).value === "true";
  const n = (id, d) => { const v = parseFloat($(id).value); return isNaN(v) ? d : v; };
  c.mqtt = Object.assign(c.mqtt || {}, {
    broker_url: $("cfg_mqtt_on").checked ? $("cfg_mqtt_url").value : "",
    username: $("cfg_mqtt_user") ? $("cfg_mqtt_user").value : "",
    password: $("cfg_mqtt_pass") ? $("cfg_mqtt_pass").value : "",
    topic_prefix: $("cfg_mqtt_prefix").value,
    ha_discovery: b("cfg_mqtt_disc"),
    discovery_prefix: $("cfg_mqtt_dprefix").value,
  });
  c.prices = Object.assign(c.prices || {}, {
    enabled: b("cfg_prices_enabled"), area: $("cfg_prices_area").value,
    currency: $("cfg_prices_currency").value,
    display_currency: $("cfg_prices_display") ? $("cfg_prices_display").value : "",
    refresh_secs: n("cfg_prices_refresh", 21600),
    forecast: $("cfg_prices_forecast") ? $("cfg_prices_forecast").value : "",
  });
  const so = c.solar || {};
  so.enabled = b("cfg_solar_enabled");
  so.latitude = n("cfg_solar_lat", 0);
  so.longitude = n("cfg_solar_lon", 0);
  so.connected_mppts = ($("cfg_solar_mppts").value || "")
    .split(",").map((s) => parseInt(s.trim(), 10)).filter((v) => Number.isFinite(v) && v > 0);
  so.performance_ratio = n("cfg_solar_pr", 0.8);
  so.strings = readSolarStrings();
  c.solar = so;
  const pol = c.policy || {};
  pol.reserve_percent = n("cfg_reserve", 15);
  pol.absolute_min_percent = n("cfg_absmin", 10);
  if ($("cfg_charge_limit")) pol.charge_limit_w = Math.max(0, Math.round(n("cfg_charge_limit", 0)));
  if ($("cfg_discharge_limit")) pol.discharge_limit_w = Math.max(0, Math.round(n("cfg_discharge_limit", 0)));
  pol.sleep = Object.assign(pol.sleep || {}, { enabled: $("cfg_sleep").checked });
  if ($("cfg_daylight").value) pol.sleep.daylight = $("cfg_daylight").value;
  const der = Object.assign(pol.derate || {}, {
    enabled: $("cfg_derate").checked,
    charge_temp_min_c: n("cfg_d_charge_min", 0),
    charge_temp_max_c: n("cfg_d_charge_max", 55),
    charge_derate_temp_low_c: n("cfg_d_charge_lo", 5),
    charge_derate_temp_high_c: n("cfg_d_charge_hi", 45),
    discharge_temp_min_c: n("cfg_d_disch_min", -20),
    discharge_temp_max_c: n("cfg_d_disch_max", 60),
    discharge_derate_temp_high_c: n("cfg_d_disch_hi", 50),
    soc_taper_start_percent: n("cfg_d_soc_taper", 95),
    soc_full_percent: Math.max(n("cfg_d_soc_taper", 95), n("cfg_d_soc_full", 100)),
    soc_hard_stop_percent: n("cfg_d_soc_full", 99.5),
    soc_taper_discharge_start_percent: Math.max(n("cfg_d_soc_dlo", 10), n("cfg_d_soc_empty", 3)),
    soc_empty_percent: n("cfg_d_soc_empty", 3),
    cell_derate_high_mv: Math.round(n("cfg_d_cell_hi", 3100)),
    cell_empty_mv: Math.round(n("cfg_d_cell_lo", 2900)),
    max_charge_w: Math.max(0, Math.round(n("cfg_d_max_charge", 0))),
    max_discharge_w: Math.max(0, Math.round(n("cfg_d_max_discharge", 0))),
    proactive_current_limit: $("cfg_d_climit").checked,
    current_limit_trip_a: n("cfg_d_climit_trip", 45),
    current_limit_release_a: n("cfg_d_climit_rel", 25),
    current_limit_holdoff_s: Math.max(0, Math.round(n("cfg_d_climit_hold", 60))),
    max_bank_current_a: Math.max(0, n("cfg_d_max_bank_a", 0)),
    max_pack_current_a: Math.max(0, n("cfg_d_max_pack_a", 0)),
  });
  pol.derate = der;
  if ($("cfg_hf_outdoors")) {
    pol.heat_film = Object.assign(pol.heat_film || {}, {
      battery_outdoors: $("cfg_hf_outdoors").checked,
      mode: $("cfg_hf_mode") ? $("cfg_hf_mode").value : "auto",
      on_below_c: n("cfg_hf_on_below", 5),
      off_above_c: n("cfg_hf_off_above", 10),
      min_interval_s: Math.max(0, Math.round(n("cfg_hf_min_interval", 120))),
    });
  }
  if ($("cfg_deadman")) c.control = Object.assign(c.control || {}, { deadman_secs: Math.max(0, Math.round(n("cfg_deadman", 120))) });
  pol.optimizer = Object.assign(pol.optimizer || {}, {
    min_spread_eur_kwh: moneyEur("cfg_opt_spread", 0.03),
    round_trip_eff: n("cfg_opt_eta", 0.9), max_soc_percent: n("cfg_opt_max", 100),
    wear_eur_per_kwh: moneyEur("cfg_wear", 0),
    load_margin_percent: n("cfg_load_margin", 0),
    load_temp: {
      enabled: $("cfg_load_temp_on").checked,
      w_per_degree: Math.max(0, n("cfg_load_temp_w", 0)),
      below_c: n("cfg_load_temp_below", 15),
    },
    reserve_margin_percent: n("cfg_opt_margin", 0),
    ev_no_discharge: $("cfg_ev_no_discharge").checked,
    sell_from_battery: $("cfg_sell_from_battery").checked,
    // The Solar and EV saves leave the whole tariff group at what was
    // filled: the diff against the baseline then omits its leaves, so a
    // stale hidden field cannot quietly rewrite the stored tariff.
    tariff: Object.assign((pol.optimizer && pol.optimizer.tariff) || {}, withTariff ? {
      enabled: b("cfg_tariff_enabled"),
      preset: $("cfg_tariff_preset").value,
      import_markup_eur_kwh: tariffFieldValue("cfg_tariff_markup"),
      import_markup_spot_share: tariffFieldValue("cfg_tariff_import_share"),
      export_markup_spot_share: tariffFieldValue("cfg_tariff_export_share"),
      hourly_extra_eur_kwh: tariffFieldValue("cfg_tariff_hourly_extra"),
      vat_rate: tariffFieldValue("cfg_tariff_vat"),
      vat_on_import: $("cfg_tariff_vat_import").checked,
      grid_company: $("cfg_grid_company") ? $("cfg_grid_company").value.trim() : "",
      export_fee_eur_kwh: tariffFieldValue("cfg_tariff_export_fee"),
      export_floor_eur_kwh: tariffFieldValue("cfg_tariff_export_floor"),
    } : {}, withTariff && TARIFF_PRESET_HOURLY_SHARE !== null
      ? { hourly_grid_share: TARIFF_PRESET_HOURLY_SHARE } : {}),
  });
  c.policy = pol;
  c.hardware = Object.assign(c.hardware || {}, {
    profile: $("cfg_profile").value,
    inverter_family: $("cfg_inv_family").value || "auto",
    display_timezone: ($("cfg_timezone") ? $("cfg_timezone").value.trim() : "") || "UTC",
    can_listen: b("cfg_can"), can_poll: b("cfg_can_poll"), meter_enabled: b("cfg_meter"),
    poll_interval_secs: n("cfg_poll", 5), display_enabled: b("cfg_display"),
    display_ups_installed: $("cfg_ups").checked,
    display_brightness: Math.max(0, Math.min(100, n("cfg_brightness", 50))),
    display_backlight_timeout_secs: Math.max(0, n("cfg_bl_timeout", 60)),
  });
  if ($("cfg_ev_phases")) c.hardware.ev_phases = Math.max(1, n("cfg_ev_phases", 1));
  if ($("cfg_ev_present")) c.hardware.ev_enabled = $("cfg_ev_present").checked;
  if ($("cfg_ev_allow_both")) c.hardware.ev_allow_both = $("cfg_ev_allow_both").checked;
  if ($("ev_min_a")) c.hardware.ev_min_current_a = Math.max(6, Math.min(16, Math.round(n("ev_min_a", 6))));
  if ($("ev_max_a")) c.hardware.ev_max_current_a = Math.max(0, Math.min(16, Math.round(n("ev_max_a", 0))));
  if ($("ev_window")) c.hardware.ev_window = $("ev_window").value.trim();
  if ($("ev_charge_now_h")) c.hardware.ev_charge_now_hours = Math.max(1, Math.min(24, Math.round(n("ev_charge_now_h", 4))));
  c.device = Object.assign(c.device || {}, { name: $("cfg_device_name").value });
  if ($("cfg_emaldo_connect") && ROLE !== "bridge") {
    // Only touch vendor_cloud when the checkbox actually changed; otherwise
    // leave c untouched so diffLeaves never emits a vendor_cloud patch from
    // this form (including partial test configs that omit vendor_cloud).
    const on = $("cfg_emaldo_connect").checked;
    if (on !== !!(CFG.vendor_cloud && CFG.vendor_cloud.enabled)) {
      c.vendor_cloud = Object.assign({}, c.vendor_cloud || {}, { enabled: on });
    }
  }
  if ($("cfg_brand") && ROLE !== "bridge") {
    c.web = Object.assign(c.web || {}, { brand_name: $("cfg_brand").value.trim() || DEFAULT_BRAND });
    setBrand(c.web.brand_name);
  }
  if ($("cfg_flow_style") && ROLE !== "bridge") {
    c.web = Object.assign(c.web || {}, { flow_style: $("cfg_flow_style").value });
    setFlowStyle(c.web.flow_style);
  }
  if ($("cfg_flow_unit") && ROLE !== "bridge") {
    c.web = Object.assign(c.web || {}, { flow_unit: $("cfg_flow_unit").value });
    setFlowUnit(c.web.flow_unit);
  }
  if ($("cfg_theme") && ROLE !== "bridge") {
    c.web = Object.assign(c.web || {}, { theme: $("cfg_theme").value });
    setTheme(c.web.theme);
  }
  if ($("cfg_show_savings") && ROLE !== "bridge") {
    c.web = Object.assign(c.web || {}, { show_savings: $("cfg_show_savings").checked });
    setShowSavings(c.web.show_savings);
    refreshSavings(true);
  }
  if ($("cfg_live_open") && ROLE !== "bridge") {
    c.web = Object.assign(c.web || {}, { live_without_login: $("cfg_live_open").checked });
  }
  if ($("cfg_update_at_login") && ROLE !== "bridge") {
    c.web = Object.assign(c.web || {}, { update_check_at_login: $("cfg_update_at_login").checked });
    UPDATE_CHECK_AT_LOGIN = c.web.update_check_at_login;
  }
  if ($("cfg_emerg")) {
    c.policy.emergency_charge_enabled = $("cfg_emerg").checked;
    c.policy.emergency_charge_margin_percent = Math.max(0, n("cfg_emerg_margin", 1));
  }
  if ($("cfg_rr_on")) {
    const start = Math.max(0, n("cfg_rr_start", 1));
    pol.reserve_recharge = {
      enabled: $("cfg_rr_on").checked,
      start_percent: start,
      band_percent: Math.max(start, n("cfg_rr_band", 2)),
      power_w: Math.max(0, Math.round(n("cfg_rr_power", 500))),
      window_minutes: Math.max(15, Math.round(n("cfg_rr_window", 120))),
    };
  }
  if ($("cfg_hist_raw")) {
    c.history = { raw_days: Math.max(1, n("cfg_hist_raw", 30)), rollup_days: Math.max(0, n("cfg_hist_rollup", 0)) };
  }
  if ($("cfg_phasebal_on")) {
    // "1,2,3" -> [0,1,2]; anything that is not a permutation keeps 1,2,3.
    let map = $("cfg_phasebal_map").value.split(/[\s,;\/]+/).filter(Boolean).map((v) => parseInt(v, 10) - 1);
    if (map.length !== 3 || [0, 1, 2].some((p) => !map.includes(p))) map = [0, 1, 2];
    pol.phase_balance = Object.assign({}, (CFG.policy || {}).phase_balance || {}, {
      enabled: $("cfg_phasebal_on").checked,
      inverter_phases: map,
      gain: Math.min(1, Math.max(0.05, n("cfg_phasebal_gain", 0.5))),
    });
  }
  if ($("cfg_slotbal_on")) {
    pol.slot_balance = {
      enabled: $("cfg_slotbal_on").checked,
      start_after_secs: Math.min(840, Math.max(0, Math.round(n("cfg_slotbal_start", 300)))),
      stop_before_secs: Math.min(300, Math.max(10, Math.round(n("cfg_slotbal_stop", 30)))),
      max_correction_w: Math.min(5000, Math.max(100, Math.round(n("cfg_slotbal_max", 1000)))),
    };
  }
  if ($("cfg_fuseguard_on")) {
    pol.fuse_guard = {
      enabled: $("cfg_fuseguard_on").checked,
      main_fuse_a: Math.round(n("cfg_fuseguard_a", 16)),
      limit_percent: Math.round(n("cfg_fuseguard_pct", 80)),
    };
  }
  if (section === "solar" && $("cfg_extpv_on")) {
    c.external_pv = {
      enabled: $("cfg_extpv_on").checked,
      kind: $("cfg_extpv_kind").value,
      host: $("cfg_extpv_host").value.trim(),
      port: Number($("cfg_extpv_port").value),
      unit_id: Number($("cfg_extpv_unit").value),
      planning: $("cfg_extpv_planning")?.value || "off",
      external_limit_w: Number($("cfg_extpv_limit")?.value || 0),
      topology_confirmed: $("cfg_extpv_verified")?.checked === true,
      additional: $("extpv_extra") ? readExtraPv() : (CFG.external_pv?.additional || []),
    };
    const xp = c.external_pv, seen = new Set();
    const devices = [xp, ...xp.additional];
    if ($("extpv_error")) $("extpv_error").textContent = "";
    for (const [i, device] of devices.entries()) {
      const { host, port, unit_id } = device;
      const key = JSON.stringify([host.toLowerCase().replace(/\.+$/, ""), port, unit_id]);
      const missing = !host && (i > 0 || (xp.enabled && (xp.planning !== "off" || devices.length > 1)));
      const invalid = !Number.isInteger(port) || port < 1 || port > 65535 ||
        !Number.isInteger(unit_id) || unit_id < 1 || unit_id > 247;
      const reason = missing ? "enter a host or IP address" : seen.has(key) ? "duplicate Modbus device"
        : invalid ? "use port 1–65535 and unit ID 1–247" : "";
      if (reason) {
        const error = "External inverter " + (i + 1) + ": " + reason + ".";
        msg("cfg_msg", error, "warn");
        if ($("extpv_error")) $("extpv_error").textContent = error;
        return false;
      }
      seen.add(key);
    }
    if (!xp.enabled || xp.planning === "off") {
      xp.topology_confirmed = false;
      xp.planning = "off";
      if (!Number.isInteger(xp.external_limit_w) || xp.external_limit_w < 0 ||
          xp.external_limit_w > 1000000) xp.external_limit_w = 0;
    } else if (!xp.topology_confirmed || !Number.isInteger(xp.external_limit_w) ||
               xp.external_limit_w < 1 || xp.external_limit_w > 1000000) {
      const error = "Enter the combined external AC limit in whole watts (1–1000000) and confirm the meter setup, or switch planning off.";
      msg("cfg_msg", error, "warn");
      if ($("extpv_error")) $("extpv_error").textContent = error;
      return false;
    }
  }
  // The per-phase split is password-protected on the server: the field's
  // value rides along and is only checked when the save touches that group.
  const phasebalPw = $("cfg_phasebal_pw") ? $("cfg_phasebal_pw").value : "";
  const r = await putConfig(c, CFG, phasebalPw ? { password: phasebalPw } : undefined);
  const j = r.j || {};
  msg("cfg_msg", r.ok ? "saved" : ("failed: " + (j.error || r.status)), r.ok ? "" : "warn");
  if (!r.ok) {
    // The charger settings ride on the same save: with the configuration
    // rejected they are not written either, and no message below may claim
    // success. (The Solar and EV buttons report the failure in their own
    // corner instead of their "saved ✓".)
    if ($("cfg_ocpp_on")) msg("ocpp_msg", "car charger not saved — the settings save failed", "warn");
    return false;
  }
  // The OCPP settings are saved by their own endpoint and read back from the
  // OCPP view, so do that BEFORE fillSettingsFields: fillSettingsFields
  // re-reads the charger checkboxes from the global OCPP view. Running it
  // first would re-check them from the stale view, and this POST would then
  // send the reverted values (e.g. "draw passes the grid meter" snapping back
  // on) and read the password field only after it was masked.
  let ocppOk = true;
  if ($("cfg_ocpp_on")) {
    const body = { settings: {
      enabled: $("cfg_ocpp_on").checked,
      ocpp_port: Math.max(1024, Math.min(65535, Math.round(n("cfg_ocpp_port", 8887)))),
      max_current_a: Math.max(6, Math.min(32, Math.round(n("cfg_ocpp_a", 16)))),
      min_current_a: Math.max(6, Math.min(32, Math.round(n("cfg_ocpp_min_a", 6)))),
      phases: parseInt($("cfg_ocpp_phases").value, 10) === 1 ? 1 : 3,
      priority: $("cfg_ocpp_prio").value === "ev" ? "ev" : "battery",
      charge_from_battery_discharge: $("cfg_ocpp_batdis").checked,
      in_grid_meter: $("cfg_ocpp_metered").checked,
      night_start: $("cfg_ocpp_night_start").value || "23:00",
      night_end: $("cfg_ocpp_night_end").value || "06:00",
      schedule_mode: $("cfg_ocpp_sched_mode").value,
      outside_mode: $("cfg_ocpp_outside_mode").value,
      ready_by: $("cfg_ocpp_ready_by") ? ($("cfg_ocpp_ready_by").value || "") : "",
      target_kwh: $("cfg_ocpp_target_kwh") ? (+$("cfg_ocpp_target_kwh").value || 0) : 0,
      charge_now_hours: Math.max(1, Math.min(24, Math.round(n("cfg_ocpp_charge_now_h", 4)))),
      charge_mode: $("cfg_ocpp_mode") ? $("cfg_ocpp_mode").value : "schedule",
    } };
    const pw = $("cfg_ocpp_pw").value;
    if (pw) body.settings.ocpp_password = pw;   // empty keeps the stored one
    const ro = await call("/api/v1/ocpp", body);
    ocppOk = ro.ok;
    if (ro.ok) OCPP = ro.j;
    if (ro.status !== 403) msg("ocpp_msg",
      ro.ok ? "car charger saved" : "car charger: " + ((ro.j || {}).error || ro.status),
      ro.ok ? "" : "warn");
    renderOcpp();
  }
  CFG = j;
  $("s_cfg").textContent = JSON.stringify(j, null, 2);
  fillSettingsFields(j);
  if ($("cfg_emaldo_connect") && ROLE !== "bridge" && j.vendor_cloud && typeof j.vendor_cloud.enabled === "boolean") {
    EMALDO_ENABLED = j.vendor_cloud.enabled;
    updateGridRewardsTab();
  }
  // Refresh `devices` so the Overview shows/hides Solar, EV and Keep-On at once.
  loadStatus();
  return ocppOk;
}

// Country presets, mirroring TariffConfig::preset_values() in tariff.rs.
// Selecting one fills the fields a new install should not have to work out
// (VAT, typical grid tariff, export fee); the user still edits them freely.
const TARIFF_PRESETS = {
  dk: { preset: "dk", import_markup_eur_kwh: 0.05, import_markup_spot_share: 0, hourly_grid_share: 0, hourly_extra_eur_kwh: 0.0165, vat_rate: 0.25, vat_on_import: true, export_fee_eur_kwh: 0.01, export_markup_spot_share: 0, export_floor_eur_kwh: 0.0 },
  se: { preset: "se", import_markup_eur_kwh: 0.056, import_markup_spot_share: 0.05, hourly_grid_share: 0, hourly_extra_eur_kwh: 0.0, vat_rate: 0.25, vat_on_import: true, export_fee_eur_kwh: 0.01, export_markup_spot_share: 0, export_floor_eur_kwh: 0.0 },
  fi: { preset: "fi", import_markup_eur_kwh: 0.04, import_markup_spot_share: 0, hourly_grid_share: 0, hourly_extra_eur_kwh: 0.0, vat_rate: 0.255, vat_on_import: true, export_fee_eur_kwh: 0.01, export_markup_spot_share: 0, export_floor_eur_kwh: 0.0 },
};

function applyTariffPreset() {
  const p = TARIFF_PRESETS[$("cfg_tariff_preset").value];
  TARIFF_PRESET_HOURLY_SHARE = p ? p.hourly_grid_share : null;
  if (!p) return;
  $("cfg_tariff_enabled").value = "true";
  $("cfg_tariff_markup").value = p.import_markup_eur_kwh;
  $("cfg_tariff_import_share").value = pct100(p.import_markup_spot_share);
  $("cfg_tariff_export_share").value = pct100(p.export_markup_spot_share);
  // Fill the form only: CFG stays the saved document (the diff baseline),
  // so the shares the preset changed still differ from it and reach the
  // server in the save's patch. The hourly grid share (already stored in
  // TARIFF_PRESET_HOURLY_SHARE above) has no field of its own.
  $("cfg_tariff_hourly_extra").value = p.hourly_extra_eur_kwh;
  $("cfg_tariff_vat").value = p.vat_rate;
  $("cfg_tariff_vat_import").checked = p.vat_on_import;
  $("cfg_tariff_export_fee").value = p.export_fee_eur_kwh;
  $("cfg_tariff_export_floor").value = p.export_floor_eur_kwh;
  EUR_SETTINGS.forEach((id) => { const el = $(id); if (el) delete el.dataset.eur; });
  updateKrHints();
  updateDkRow();
  msg("cfg_msg", "filled in typical " + $("cfg_tariff_preset").selectedOptions[0].text + " values — check them against your bill and save", "");
}

// Keep what was typed for the planner on show when switching or saving.
function collectPlannerBox(box) {
  const vals = {};
  if (!box) return vals;
  box.querySelectorAll("[data-key]").forEach((el) => {
    if (el.type === "radio") { if (el.checked) vals[el.dataset.key] = el.value; }
    else if (el.type === "checkbox") vals[el.dataset.key] = el.checked;
    else if (el.type === "number" || el.type === "range") { const v = parseFloat(el.value); if (!isNaN(v)) vals[el.dataset.key] = v; }
    else vals[el.dataset.key] = el.value;
  });
  return vals;
}

// Same label | field grid as the rest of Settings, one row per declared
// planner setting, with the planner's help text under the field.
function fillPlannerBox(box, id, stored, onChange) {
  const specs = plannerSpecs(id);
  const vals = stored || {};
  box.innerHTML = "";
  box.dataset.planner = id;
  box.style.display = specs.length ? "" : "none";
  for (const s of specs) {
    const v = vals[s.key] !== undefined ? vals[s.key] : s.default;
    const row = document.createElement("div");
    row.className = "srow";
    if (s.advanced) row.setAttribute("data-adv", "");
    const lab = document.createElement("label");
    lab.textContent = s.label + (s.unit ? " (" + s.unit + ")" : "");
    const f = document.createElement("div");
    f.className = "f";
    if (s.kind === "choice" && id === "phone") {
      // Phone planner choices (notably the 3-way threshold source) render as
      // radio buttons so all options are directly visible when Phone is selected.
      // Uses existing .sgrid .f label.cb radio CSS (full-row labels, native radios).
      const options = s.options || [];
      const curVal = options.some((o) => o.value === v) ? v : s.default;
      options.forEach((o, idx) => {
        const lbl = document.createElement("label");
        lbl.className = "cb";
        const r = document.createElement("input");
        r.type = "radio";
        r.name = "p_planner_" + s.key;
        r.id = "p_planner_" + s.key + "_" + idx;
        r.dataset.key = s.key;
        r.value = o.value;
        r.checked = (o.value === curVal);
        if (onChange) {
          r.addEventListener("change", () => onChange(id, collectPlannerBox(box)));
        }
        const txt = document.createElement("span");
        txt.textContent = o.label;
        lbl.append(r, txt);
        f.append(lbl);
      });
      row.append(lab, f);
      if (s.help) {
        const help = document.createElement("div");
        help.className = "help";
        help.textContent = s.help;
        row.append(help);
      }
      box.append(row);
      continue;
    }
    let input;
    let readout = null;
    if (s.kind === "bool") {
      input = document.createElement("input");
      input.type = "checkbox";
      input.checked = v === true;
    } else if (s.kind === "choice") {
      input = document.createElement("select");
      for (const o of s.options || []) input.add(new Option(o.label, o.value));
      input.value = v;
    } else if (s.min != null && s.max != null) {
      // Bounded numeric setting: show a slider with live value readout.
      input = document.createElement("input");
      input.type = "range";
      input.min = s.min;
      input.max = s.max;
      input.step = s.step != null ? s.step : 1;
      input.value = v;
      input.style.width = "180px";
      input.style.verticalAlign = "middle";
      readout = document.createElement("span");
      readout.className = "small";
      readout.style.marginLeft = "8px";
      const fmtVal = (x) => String(Math.round(x * 100) / 100) + (s.unit ? " " + s.unit : "");
      readout.textContent = fmtVal(Number(input.value));
      input._syncReadout = () => { readout.textContent = fmtVal(Number(input.value)); };
    } else {
      input = document.createElement("input");
      input.type = "number";
      for (const a of ["min", "max", "step"]) if (s[a] != null) input[a] = s[a];
      input.value = v;
    }
    input.id = "p_planner_" + s.key;
    lab.htmlFor = input.id;
    input.dataset.key = s.key;
    if (onChange) {
      const fire = () => onChange(id, collectPlannerBox(box));
      input.addEventListener("change", fire);
      if (input.type === "number" || input.type === "range") input.addEventListener("input", fire);
    }
    if (readout) {
      input.addEventListener("input", input._syncReadout);
      f.append(input, readout);
    } else {
      f.append(input);
    }
    row.append(lab, f);
    if (s.help) {
      const help = document.createElement("div");
      help.className = "help";
      help.textContent = s.help;
      row.append(help);
    }
    box.append(row);
  }
}

// ---------------------------------------------------------------- setup guide
// A few plain questions that fill in the settings a new install needs.
// Everything it does not ask keeps its value.
const WZ = { step: 1, last: 7, found: null, broker: null, pvTouched: false };
const SEK_PER_EUR_GUESS = 11.0;
function wzArea() { return $("wz_area").value; }
function wzCurrency() { const a = wzArea(); return a.startsWith("DK") ? "DKK" : a.startsWith("SE") ? "SEK" : "EUR"; }
function wzRate() {
  const cur = wzCurrency();
  if (cur === "EUR") return 1;
  if (FX.currency === cur && FX.rate) return FX.rate;
  return cur === "SEK" ? SEK_PER_EUR_GUESS : 7.46;
}
function wzShow(step) {
  WZ.step = step;
  document.querySelectorAll("#wiz .wiz-step").forEach((d) => { d.hidden = +d.dataset.step !== step; });
  $("wiz_step_no").textContent = "— step " + step + " of " + WZ.last;
  $("wz_back").hidden = step === 1;
  $("wz_next").textContent = step === WZ.last ? "Apply" : "Next";
  msg("wz_msg", "");
  if (step === 2) wzPriceStep();
  if (step === 3) wzPvRows();
  if (step === 4) wzExportRow();
  if (step === 4) $("wz_rec_name").textContent = planLabel(RECOMMENDED).replace(/ plan$/, "");
  if (step === 6) wzHaStep();
  if (step === 7) wzSummary();
}
function wzOpen() {
  const so = (CFG && CFG.solar) || {}, pr = (CFG && CFG.prices) || {}, po = (CFG && CFG.policy) || {}, op = po.optimizer || {};
  WZ.found = null; WZ.broker = null; WZ.pvTouched = false;
  if (pr.area && [...$("wz_area").options].some((o) => o.value === pr.area)) $("wz_area").value = pr.area;
  $("wz_addr").value = so.address || "";
  $("wz_found").textContent = so.address
    ? "Current location: " + so.address
    : so.latitude || so.longitude ? "Current location: " + (+so.latitude).toFixed(3) + ", " + (+so.longitude).toFixed(3) : "";
  const strings = so.strings || [];
  $("wz_pv").value = !so.enabled && !strings.length ? "no" : "yes";
  if (strings.length) {
    const kwp = strings.reduce((a, x) => a + (x.panels || 0) * (x.panel_wp || 0), 0) / 1000;
    $("wz_kwp").value = kwp.toFixed(1);
    const az = strings.length === 2 && Math.abs(strings[0].azimuth_deg - strings[1].azimuth_deg) >= 150 ? "eastwest" : String(Math.round((strings[0].azimuth_deg || 180) / 45) * 45);
    if ([...$("wz_dir").options].some((o) => o.value === az)) $("wz_dir").value = az;
    $("wz_tilt").value = strings[0].tilt_deg || 30;
  }
  const goal = po.manual_schedule ? "manual" : (po.reserve_percent || 15) > 25 ? "backup" : "bill";
  document.querySelectorAll('input[name="wz_goal"]').forEach((r) => { r.checked = r.value === goal; });
  $("wz_reserve").value = Math.max(15, po.reserve_percent || 40);
  $("wz_backup_row").hidden = goal !== "backup";
  $("wz_sell").checked = !!op.sell_from_battery;
  $("wz_export_fee").value = "";
  const ext = (CFG && CFG.external_pv) || {};
  $("wz_pv_conn").value = ext.enabled ? "own" : "battery";
  $("wz_ext_kind").value = ext.kind || "growatt";
  $("wz_ext_host").value = ext.host || "";
  $("wz_savings").checked = !!(CFG && CFG.web && CFG.web.show_savings);
  const hw = (CFG && CFG.hardware) || {};
  const ev = hw.ev_enabled === false ? "0" : hw.ev_phases === 3 ? "3" : hw.ev_phases === 1 ? "1" : "3";
  document.querySelectorAll('input[name="wz_ev"]').forEach((r) => { r.checked = r.value === ev; });
  $("wiz").hidden = false;
  document.body.classList.add("wiz-open");
  window.scrollTo(0, 0);
  wzShow(1);
}
function wzClose() {
  $("wiz").hidden = true;
  document.body.classList.remove("wiz-open");
}
async function wzLookup() {
  const address = $("wz_addr").value.trim();
  if (!address) { msg("wz_msg", "enter an address", "warn"); return; }
  $("wz_found").textContent = "looking up…";
  const r = await call("/api/v1/geocode", { address, apply: false });
  const j = r.j || {};
  if (!r.ok || !j.result) { $("wz_found").textContent = ""; msg("wz_msg", "not found: " + (j.error || r.status), "warn"); return; }
  WZ.found = j.result;
  $("wz_found").textContent = j.result.display_name || "";
  const area = suggestArea(j.result.display_name, j.result.latitude, j.result.longitude);
  if (area) { $("wz_area").value = area; $("wz_area_hint").textContent = "Suggested from the address: " + area + ". Change it if your bill says otherwise."; }
  else $("wz_area_hint").textContent = "No suggestion for this country; pick the area on your bill.";
}
async function wzPriceStep() {
  const dk = wzArea().startsWith("DK");
  $("wz_dk").hidden = !dk;
  $("wz_other").hidden = dk;
  document.querySelectorAll("#wz_other .cur").forEach((e) => { e.textContent = wzCurrency() === "EUR" ? "EUR" : "kr"; });
  if (!$("wz_owner").value && CFG) $("wz_owner").value = ((CFG.policy.optimizer || {}).tariff || {}).grid_company || "";
  const list = await loadOwners(wzArea());
  msg("wz_owner_msg", list === null
    ? "The list of grid companies could not be loaded now; type the name, or try Back and Next in a minute."
    : "Pick it from the list or type the name on your bill.", list === null ? "warn" : "");
  wzSeFee();
  if (!dk && !$("wz_markup").value) {
    const p = TARIFF_PRESETS[wzArea().startsWith("SE") ? "se" : "fi"];
    $("wz_markup").value = +(p.import_markup_eur_kwh * wzRate()).toFixed(3);
    $("wz_vat").value = p.vat_rate;
  }
}
async function wzHaStep() {
  $("wz_ha_row").hidden = true;
  const cur = CFG && CFG.mqtt && CFG.mqtt.broker_url;
  if (cur) { $("wz_ha_msg").textContent = "Already publishing to " + cur + "."; WZ.broker = cur; $("wz_ha").checked = true; $("wz_ha_row").hidden = false; return; }
  $("wz_ha_msg").textContent = "Looking for an MQTT broker on your network…";
  const r = await call("/api/v1/broker");
  const j = r.j || {};
  if (j.found) {
    WZ.broker = j.broker_url;
    $("wz_ha_msg").textContent = "Found a broker at " + (j.candidate || j.broker_url) + " (Home Assistant's, most likely).";
    $("wz_ha").checked = true;
    $("wz_ha_row").hidden = false;
  } else {
    WZ.broker = null;
    $("wz_ha_msg").textContent = "No MQTT broker found on your network. Skip this; it can be set up later under Integrations.";
  }
}
// Sweden: a listed area fills the markup from Ei's transfer fee.
function wzSeFee() {
  if (!wzArea().startsWith("SE")) return;
  const c = seCompany($("wz_owner").value);
  if (!c) return;
  if (c.ore_kwh == null) { msg("wz_owner_msg", "Ei lists no per-kWh fee for this area (it may charge by power instead); take it from your bill."); return; }
  $("wz_markup").value = ((c.ore_kwh + SE_TAX_AND_RETAIL_ORE) / 100).toFixed(3);
  msg("wz_owner_msg", "Ei: " + seMarkupText(c) + ". Filled in below; check it against your bill.");
}
function wzPvRows() {
  const pv = $("wz_pv").value === "yes", own = $("wz_pv_conn").value === "own";
  document.querySelectorAll("#wiz .wz-pv").forEach((r) => { r.hidden = !pv || (r.classList.contains("wz-ext") && !own); });
}
function wzExportRow() {
  $("wz_export_row").hidden = !$("wz_sell").checked;
  $("wz_export_unit").textContent = wzCurrency() === "EUR" ? "EUR" : "kr";
  if ($("wz_export_fee").value === "") {
    const tf = (CFG && CFG.policy && CFG.policy.optimizer && CFG.policy.optimizer.tariff) || {};
    const fee = tf.export_fee_eur_kwh != null ? tf.export_fee_eur_kwh : 0.01;
    $("wz_export_fee").value = +(fee * wzRate()).toFixed(3);
  }
}
function wzEv() { const r = document.querySelector('input[name="wz_ev"]:checked'); return r ? r.value : "3"; }
function wzGoal() { const r = document.querySelector('input[name="wz_goal"]:checked'); return r ? r.value : "bill"; }
function wzStrings() {
  const kwp = Math.max(0, parseFloat($("wz_kwp").value) || 0), tilt = parseFloat($("wz_tilt").value) || 30, dir = $("wz_dir").value;
  const panels = (k) => Math.max(1, Math.round(k * 1000 / 400));
  if (dir === "eastwest") return [
    { name: "east", panels: panels(kwp / 2), panel_wp: 400, tilt_deg: tilt, azimuth_deg: 90, bifacial: false },
    { name: "west", panels: panels(kwp / 2), panel_wp: 400, tilt_deg: tilt, azimuth_deg: 270, bifacial: false }];
  return [{ name: "roof", panels: panels(kwp), panel_wp: 400, tilt_deg: tilt, azimuth_deg: +dir, bifacial: false }];
}
function wzSummary() {
  const area = wzArea(), dk = area.startsWith("DK"), goal = wzGoal(), items = [];
  if (WZ.found) items.push("Location: " + WZ.found.latitude.toFixed(4) + ", " + WZ.found.longitude.toFixed(4));
  items.push("Prices: " + area + ", shown in " + wzCurrency() + ", time zone from the battery's clock");
  const owner = $("wz_owner").value.trim();
  if (dk) items.push("Tariff: Danish preset" + (owner ? (!OWNERS || OWNERS.includes(owner) ? " + the hourly grid tariff of " + owner : "; " + owner + " is not in Energi Data Service, so enter its tariff by hand afterwards") : " (no grid company chosen)"));
  else items.push((owner ? "Grid company: " + owner + ". " : "") + "Tariff: " + $("wz_markup").value + " " + (wzCurrency() === "EUR" ? "EUR" : "kr") + "/kWh on top of spot, VAT " + Math.round((parseFloat($("wz_vat").value) || 0) * 100) + " %");
  if ($("wz_pv").value === "yes") {
    const keep = !WZ.pvTouched && CFG && CFG.solar && (CFG.solar.strings || []).length;
    items.push(keep ? "Solar: your current panel strings are kept" : "Solar: " + wzStrings().map((x) => (x.panels * x.panel_wp / 1000).toFixed(1) + " kWp facing " + x.azimuth_deg + "°, " + x.tilt_deg + "° pitch").join(" + "));
  } else items.push("Solar forecast: off");
  if (goal === "manual") items.push("Mode: Manual schedule (you fill in the Schedule tab next)");
  else items.push("Mode: " + planLabel(RECOMMENDED).replace(/ plan$/, "") + (goal === "backup" ? ", keeping " + $("wz_reserve").value + " % as backup" : ""));
  if (goal !== "manual" && SCHED.active && SCHED.repeat) items.push("Your daily schedule is cleared (with a planner the Schedule tab is a one-time override)");
  items.push("Selling battery energy: " + ($("wz_sell").checked ? "on, paid the spot price less a fee of " + $("wz_export_fee").value + " " + $("wz_export_unit").textContent + " per kWh" : "off"));
  if ($("wz_pv").value === "yes") items.push($("wz_pv_conn").value === "own" ? "Solar inverter: " + $("wz_ext_kind").selectedOptions[0].text + " at " + ($("wz_ext_host").value.trim() || "(no address yet)") : "Solar: on the battery's own input");
  items.push("Saved today on the Overview: " + ($("wz_savings").checked ? "shown" : "not shown"));
  items.push(wzEv() === "0" ? "EV charger: none (the EV tab is hidden)" : "EV charger: " + wzEv() + "-phase");
  if (WZ.broker) items.push("Home Assistant: " + ($("wz_ha").checked ? "publish to " + WZ.broker : "off"));
  $("wz_summary").innerHTML = items.map((t) => "<li>" + esc(t) + "</li>").join("");
}
async function wzApply() {
  msg("wz_msg", "applying…");
  const fresh = await call("/api/v1/config");
  if (!fresh.ok || !fresh.j || !fresh.j.policy) { msg("wz_msg", "could not read the current settings — nothing changed", "warn"); return; }
  const c = JSON.parse(JSON.stringify(fresh.j));
  const area = wzArea(), dk = area.startsWith("DK"), goal = wzGoal();
  c.solar = c.solar || {};
  if (WZ.found) { c.solar.latitude = WZ.found.latitude; c.solar.longitude = WZ.found.longitude; }
  if ($("wz_addr").value.trim()) c.solar.address = $("wz_addr").value.trim();
  c.prices = Object.assign(c.prices || {}, { enabled: true, area, currency: "EUR", display_currency: "" });
  const op = c.policy.optimizer = c.policy.optimizer || {};
  const prev = Object.assign({}, op.tariff);
  const prevPreset = TARIFF_PRESETS[prev.preset];
  const tf = Object.assign(op.tariff || {}, TARIFF_PRESETS[dk ? "dk" : area.startsWith("SE") ? "se" : "fi"], { enabled: true });
  // Re-running the guide must not wipe spot shares fine-tuned away from the
  // previous preset's defaults. A share that still equals that preset's value
  // follows the newly selected country instead.
  for (const k of ["import_markup_spot_share", "export_markup_spot_share"]) {
    if (prev[k] != null && (!prevPreset || prev[k] !== prevPreset[k])) tf[k] = prev[k];
  }
  if (!dk) {
    tf.import_markup_eur_kwh = (parseFloat($("wz_markup").value) || 0) / wzRate();
    tf.vat_rate = parseFloat($("wz_vat").value) || 0;
  }
  tf.grid_company = $("wz_owner").value.trim();
  op.tariff = tf;
  if ($("wz_pv").value === "yes") {
    c.solar.enabled = true;
    if (WZ.pvTouched || !(c.solar.strings || []).length) c.solar.strings = wzStrings();
  } else c.solar.enabled = false;
  if (goal === "manual") { c.policy.mode = "auto"; c.policy.manual_schedule = true; }
  else {
    c.policy.mode = "optimize";
    c.policy.manual_schedule = false;
    op.planner = RECOMMENDED || "dp";
    if (goal === "backup") c.policy.reserve_percent = Math.max(15, parseFloat($("wz_reserve").value) || 40);
    if (SCHED.active && SCHED.repeat) Object.assign(c.policy, { override_slots: [], override_repeat: false, override_until: 0, override_set_by: "", override_set_at: 0 });
  }
  op.sell_from_battery = $("wz_sell").checked;
  if (op.sell_from_battery && $("wz_export_fee").value !== "") {
    // A negative fee is a premium to export (paid more than spot).
    const fee = parseFloat($("wz_export_fee").value);
    if (Number.isFinite(fee)) tf.export_fee_eur_kwh = fee / wzRate();
  } else if (Number.isFinite(prev.export_fee_eur_kwh)) {
    // A blank fee field (or selling off) keeps the stored fee instead of
    // letting the preset overwrite it.
    tf.export_fee_eur_kwh = prev.export_fee_eur_kwh;
  }
  if ($("wz_pv").value === "yes") {
    const own = $("wz_pv_conn").value === "own";
    const oldPv = c.external_pv || {};
    const changedPv = !own || !oldPv.enabled || oldPv.kind !== $("wz_ext_kind").value ||
      oldPv.host !== $("wz_ext_host").value.trim();
    c.external_pv = Object.assign(c.external_pv || {}, own
      ? { enabled: true, kind: $("wz_ext_kind").value, host: $("wz_ext_host").value.trim() }
      : { enabled: false });
    if (changedPv) {
      c.external_pv.planning = "off";
      c.external_pv.topology_confirmed = false;
    }
  }
  c.web = Object.assign(c.web || {}, { show_savings: $("wz_savings").checked });
  c.hardware = c.hardware || {};
  c.hardware.ev_enabled = wzEv() !== "0";
  if (wzEv() !== "0") c.hardware.ev_phases = +wzEv();
  if (WZ.broker) {
    c.mqtt = Object.assign(c.mqtt || {}, $("wz_ha").checked ? { broker_url: WZ.broker, ha_discovery: true } : { broker_url: "" });
  }
  const r = await putConfig(c, fresh.j);
  if (!r.ok) { msg("wz_msg", "failed: " + ((r.j && r.j.error) || r.status), "warn"); return; }
  let note = "done";
  if (dk && $("wz_owner").value && (!OWNERS || OWNERS.includes($("wz_owner").value.trim()))) {
    const t = await call("/api/v1/tariff/dk", { owner: $("wz_owner").value.trim() });
    note = t.ok && t.j && t.j.result ? "done — hourly tariff of " + t.j.result.owner + " stored"
      : "done, but the grid tariff could not be fetched now" + (t.status === 429 ? " (rate limited)" : "") + "; fetch it later under Location and prices";
  }
  CFG = r.j;
  setShowSavings(c.web.show_savings);
  refreshSavings(true);
  fillSettingsFields(r.j);
  lastAppliedMode = c.policy.mode;
  lastAppliedPlanner = c.policy.mode === "optimize" ? op.planner : null;
  SCHED.manual = goal === "manual";
  preselectPlan();
  await loadConfig();
  await loadSchedState();
  loadStatus();
  resetRate();
  wzClose();
  msg("cfg_msg", "Setup guide: " + note, "");
  if (goal === "manual") openTab("schedule", true);
}
function wireWizard() {
  if (!$("wiz-open")) return;
  $("wiz-open").addEventListener("click", wzOpen);
  $("wz_cancel").addEventListener("click", wzClose);
  $("wz_back").addEventListener("click", () => wzShow(Math.max(1, WZ.step - 1)));
  $("wz_next").addEventListener("click", () => (WZ.step === WZ.last ? wzApply() : wzShow(WZ.step + 1)));
  $("wz_lookup").addEventListener("click", wzLookup);
  $("wz_addr").addEventListener("keydown", (e) => { if (e.key === "Enter") wzLookup(); });
  $("wz_pv").addEventListener("change", () => { WZ.pvTouched = true; wzShow(3); });
  $("wz_pv_conn").addEventListener("change", wzPvRows);
  $("wz_sell").addEventListener("change", wzExportRow);
  ["wz_kwp", "wz_dir", "wz_tilt"].forEach((id) => $(id).addEventListener("change", () => { WZ.pvTouched = true; }));
  $("wz_area").addEventListener("change", () => { $("wz_markup").value = ""; });
  $("wz_owner").addEventListener("change", wzSeFee);
  attachPickList($("wz_owner"), () => OWNER_NAMES);
  document.querySelectorAll('input[name="wz_goal"]').forEach((r) => r.addEventListener("change", () => { $("wz_backup_row").hidden = wzGoal() !== "backup"; }));
}

function updateDkRow() {
  const area = ($("cfg_prices_area").value || "").toUpperCase();
  const dk = area.startsWith("DK");
  if ($("eds-fetch")) $("eds-fetch").hidden = !dk;
  if ($("eds_msg") && !$("eds_msg").classList.contains("warn")) $("eds_msg").textContent = dk
    ? "The owner of the grid you are connected to (netselskab) — not the company selling you the electricity. Pick it from the list or take it from the grid part of your bill; Fetch stores its hourly tariff from Energi Data Service."
    : area.startsWith("SE") ? "The owner of the grid you are connected to (nätägare) — not the company selling you the electricity. Pick it from Ei's list (with each area's transfer fee) or take it from the grid part of your bill."
    : area.startsWith("FI") ? "The owner of the grid you are connected to (verkonhaltija) — not the company selling you the electricity. Pick it from Energiavirasto's list or take it from the grid part of your bill. Its transfer fee goes in Import markup below."
    : "The owner of the grid you are connected to — not the company selling you the electricity. Type it as on the grid part of your bill; its per-kWh transfer fee goes in Import markup below.";
  if ($("set_tabs") && !$("sec_prices").hidden) loadOwners(area).then((l) => {
    if (l === null) msg("eds_msg", "The list of grid companies could not be loaded now; type the name.", "warn");
    else showSeFee();
  });
  const extra = $("tariff_extra_row");
  if (extra) extra.style.display = dk ? "" : "none";
}

function wireDriverSettings() {
  $("cfg_mqtt_on").addEventListener("change", () => { $("cfg_mqtt_box").hidden = !$("cfg_mqtt_on").checked; });
  $("discover-broker").addEventListener("click", async () => {
    const r = await call("/api/v1/broker");
    const j = r.j || {};
    if (j.found) { $("cfg_mqtt_url").value = j.broker_url; msg("cfg_mqtt_hint", "found broker at " + j.candidate); }
    else { if (j.suggested && !$("cfg_mqtt_url").value) $("cfg_mqtt_url").value = j.suggested; msg("cfg_mqtt_hint", "no broker found locally; using a guess — edit if needed", "warn"); }
  });
  $("add-string").addEventListener("click", () => renderSolarStrings([...readSolarStrings(), { name: "", panels: 0, panel_wp: 0, tilt_deg: 30, azimuth_deg: 180, bifacial: false }]));
  $("cfg_solar_strings").addEventListener("input", recountSolarStrings);
  $("save-settings").addEventListener("click", () => saveSettings("base"));
  if ($("ocpp-toggle")) $("ocpp-toggle").addEventListener("click", ocppToggle);
  if ($("ocpp-charge-now")) $("ocpp-charge-now").addEventListener("click", () => ocppChargeNow(true));
  if ($("ocpp-cancel-now")) $("ocpp-cancel-now").addEventListener("click", () => ocppChargeNow(false));
  if ($("ocpp-start")) $("ocpp-start").addEventListener("click", () => ocppManual(true));
  if ($("ocpp-stop")) $("ocpp-stop").addEventListener("click", () => ocppManual(false));
  if ($("ocpp_amps")) $("ocpp_amps").addEventListener("input", () => { $("ocpp_amps_val").textContent = $("ocpp_amps").value; });
  if ($("save-solar")) $("save-solar").addEventListener("click", async () => {
    // "solar": skip the hidden tariff fields (they are the Base
    // information save's business) and only claim success on a real save.
    const ok = await saveSettings("solar");
    msg("solar_msg", ok ? "saved ✓" : "not all settings saved — see the error messages", ok ? "" : "warn");
  });
  if ($("save-evcfg")) $("save-evcfg").addEventListener("click", async () => {
    const ok = await saveSettings("ev");
    msg("evcfg_msg", ok ? "saved ✓" : "not all settings saved — see the error messages", ok ? "" : "warn");
  });
  if ($("emaldo_enable")) $("emaldo_enable").addEventListener("click", emaldoEnable);
  if ($("emaldo_disable")) $("emaldo_disable").addEventListener("click", emaldoDisable);
  $("reload-config").addEventListener("click", loadConfig);
  if ($("cfg_prices_area")) $("cfg_prices_area").addEventListener("input", updateDkRow);
  if ($("cfg_prices_display")) $("cfg_prices_display").addEventListener("change", resetRate);
  document.querySelectorAll("#plan_span button[data-days]").forEach((b) => b.addEventListener("click", () => setPlanDays(+b.dataset.days)));
  if ($("plan_zoom")) $("plan_zoom").addEventListener("click", togglePlanZoom);
  wirePlanChart();
  wirePlanLayers();
  wireBoost();
  if ($("user_add")) wireUsers();
  wireHardLimits();
  wireUpdate();
  if ($("cfg_tariff_preset")) $("cfg_tariff_preset").addEventListener("change", applyTariffPreset);
  document.querySelectorAll("#set_tabs button").forEach((b) => b.addEventListener("click", () => showSetSec(b.dataset.sec)));
  if ($("cfg_grid_company")) {
    $("cfg_grid_company").addEventListener("change", showSeFee);
    attachPickList($("cfg_grid_company"), () => OWNER_NAMES);
  }
  wireWizard();
  if ($("geo-go")) $("geo-go").addEventListener("click", async () => {
    const address = $("geo_addr").value.trim();
    if (!address) { msg("geo_msg", "enter an address", "warn"); return; }
    msg("geo_msg", "looking up…");
    const r = await call("/api/v1/geocode", { address, apply: true });
    const j = r.j || {};
    if (r.ok && j.result) {
      msg("geo_msg", "set to " + j.result.latitude.toFixed(4) + ", " + j.result.longitude.toFixed(4) + " — " + (j.result.display_name || ""));
      $("cfg_solar_lat").value = j.result.latitude.toFixed(5);
      $("cfg_solar_lon").value = j.result.longitude.toFixed(5);
      await loadConfig();
      showAreaSuggestion(suggestArea(j.result.display_name, j.result.latitude, j.result.longitude));
    } else { msg("geo_msg", "failed: " + (j.error || r.status), "warn"); }
  });
  if ($("metno-check")) $("metno-check").addEventListener("click", async () => {
    msg("solar_msg", "checking…");
    const r = await call("/api/v1/weather/metno");
    const j = r.j || {};
    if (r.ok && j.points && j.points.length) {
      const p = j.points[0];
      msg("solar_msg", "yr.no at your address: " + (p.air_temp_c != null ? p.air_temp_c.toFixed(1) + " °C" : "?") + ", cloud " + (p.cloud_pct != null ? Math.round(p.cloud_pct) + "%" : "?"));
    } else if (r.status === 429) { msg("solar_msg", "rate limited — try again in a bit", "warn"); }
    else { msg("solar_msg", "failed: " + (j.error || r.status), "warn"); }
  });
  if ($("eds-fetch")) $("eds-fetch").addEventListener("click", async () => {
    const owner = $("cfg_grid_company").value.trim();
    if (!owner) { msg("eds_msg", "pick or type your grid company", "warn"); return; }
    msg("eds_msg", "fetching tariff…");
    const r = await call("/api/v1/tariff/dk", { owner });
    const j = r.j || {};
    if (r.ok && j.result) {
      msg("eds_msg", "stored tariff for " + j.result.owner + " (mean " + (j.result.mean_eur_kwh || 0).toFixed(3) + " EUR/kWh)");
      await loadConfig();
    } else if (r.status === 429) { msg("eds_msg", "rate limited — try again in a minute", "warn"); }
    else if (OWNERS && !OWNERS.includes(owner)) { msg("eds_msg", "“" + owner + "” has no tariff in Energi Data Service (the names must match exactly). It is kept as typed; put its tariff in Import markup by hand.", "warn"); }
    else { msg("eds_msg", "failed: " + (j.error || r.status), "warn"); }
  });
  if ($("cfg_grid_company")) {
    $("cfg_grid_company").addEventListener("change", showSeFee);
    attachPickList($("cfg_grid_company"), () => OWNER_NAMES);
  }
  if ($("backtest-run")) $("backtest-run").addEventListener("click", async () => {
    msg("backtest_msg", "running…");
    const r = await call("/api/v1/backtest");
    const j = r.j || {};
    if (r.ok && j.no_battery) {
      const f = (x) => (x == null ? "?" : x.toFixed(2));
      msg("backtest_msg", "no battery €" + f(j.no_battery.cost_eur) + " · greedy €" + f(j.greedy.cost_eur)
        + " (saves €" + f(j.greedy_saving_eur) + ") · DP €" + f(j.dp.cost_eur) + " (saves €" + f(j.dp_saving_eur)
        + "; DP vs greedy €" + f(j.dp_vs_greedy_eur) + ")");
    } else { msg("backtest_msg", "failed: " + (j.error || r.status), "warn"); }
  });
  $("do-walk").addEventListener("click", async () => {
    msg("walk-msg", "running…");
    const r = await call("/api/v1/walk", {});
    msg("walk-msg", r.ok ? "started — result in Events" : "failed: " + r.status, r.ok ? "" : "warn");
  });
}

async function applyPolicy() {
  const opt = $("p_mode").value;
  // Manual schedule is auto mode with the table as the plan.
  const manualSchedule = opt === "schedule";
  const mode = manualSchedule ? "auto" : planOptMode(opt);
  const planner = planOptPlanner(opt);
  const p = { mode, charge: +$("p_charge").value || 0, discharge: +$("p_discharge").value || 0, reserve: +$("p_reserve").value || 0,
    absmin: $("p_absmin") ? (+$("p_absmin").value || 0) : null };
  // Persist the planner choice (only meaningful for the Cost Optimizer) so the
  // policy loop uses it. Dotted key updates just this field.
  // The current choice, so the apply message is right even when the planner
  // was already saved (set_mode below carries it for the driver role).
  const appLabel = planLabel(planner);
  // Driver role: save only the planner through the config (the set_mode
  // command below carries the mode+planner together). Bridge role: the
  // policy command saves both into the driver table.
  if (mode === "optimize" && ROLE !== "bridge") {
    postSetting("/api/v1/config", { "policy.optimizer.planner": planner }, "p-msg",
      "applied — " + appLabel + " selected");
  }
  if (ROLE === "bridge") {
    // The bridge role is the page server here, and on this box the *driver*
    // owns the hardware policy (the vendor app is parked). Save the policy
    // into the shared document so the reload and the running engine agree;
    // the bridge's own policy.* keys are set as well so a vendor-mode box
    // behaves the same.
    planAppying = true;
    const body = { "policy.mode": mode, "policy.reserve_percent": p.reserve };
    if (mode === "optimize") {
      const ps = Object.assign({}, ((CFG && CFG.policy && CFG.policy.optimizer && CFG.policy.optimizer.planner_settings) || {}));
      ps[planner] = planSettings(planner);
      body["policy.optimizer.planner"] = planner;
      body["policy.optimizer.planner_settings"] = ps;
      body["driver.policy.mode"] = mode;
      body["driver.policy.optimizer.planner"] = planner;
      body["driver.policy.optimizer.planner_settings"] = ps;
    } else {
      body["driver.policy.mode"] = mode;
    }
    body["driver.policy.reserve_percent"] = p.reserve;
    if (p.absmin !== null) body["driver.policy.absolute_min_percent"] = p.absmin;
    call("/api/v1/config", body).then((r) => {
      const j = r.j || {};
      planAppying = false;
      const rej = (j.rejected || []).length ? " (not applied: " + j.rejected.join(", ") + ")" : "";
      msg("p-msg", r.ok ? "applied — " + (mode === "optimize" ? appLabel : mode) + rej
                       : "failed: " + (j.error || r.status), r.ok && !rej ? "" : "warn");
      onPolicyApplied();
      if (r.ok) setTimeout(() => { planInited = false; loadStatus(); }, 800);
    });
    return;
  }
  // One save for the whole policy, then let the engine pick it up: this used
  // to be a chain of set_mode/set_charge_limit/set_discharge_limit/dotted
  // config writes, each one a separate read-modify-write of the same file (and
  // the selectors' previous values were re-applied until the engine's next
  // tick). The whole document also carries reserve, absolute min and
  // selling-to-grid, so nothing is left behind after a reload.
  // Who drives the battery is one choice: Auto drops a manual table, and a
  // planner turns a daily table into nothing (an override runs once).
  let clearTable = false;
  if (SCHED.active && opt === "auto") {
    if (!confirm("Auto hands the battery back to its own behaviour, so your manual schedule (" + overrideSummary() + ") will be cleared. Continue?")) { msg("p-msg", "not applied"); return; }
    clearTable = true;
  } else if (SCHED.active && SCHED.repeat && !manualSchedule) {
    if (!confirm("With a planner, the Schedule tab is a one-time override. Your daily schedule will be cleared. Continue?")) { msg("p-msg", "not applied"); return; }
    clearTable = true;
  }
  planAppying = true;
  msg("p-msg", "applying…");
  // Load the current document fresh; CFG may be the copy loaded at page open.
  const cr = await call("/api/v1/config");
  const base = (cr.ok && cr.j) ? cr.j : CFG;
  if (!base || typeof base !== "object" || !base.policy) {
    msg("p-msg", "could not read the current settings — not applied", "warn");
    planAppying = false;
    return;
  }
  const c = JSON.parse(JSON.stringify(base));
  c.policy = Object.assign(c.policy || {}, {
    mode,
    reserve_percent: p.reserve,
    charge_limit_w: p.charge,
    discharge_limit_w: p.discharge,
  });
  if (mode === "optimize") {
    const ps = Object.assign({}, (c.policy.optimizer || {}).planner_settings || {});
    ps[planner] = planSettings(planner);
    c.policy.optimizer = Object.assign(c.policy.optimizer || {}, { planner, planner_settings: ps });
  }
  c.policy.manual_schedule = manualSchedule;
  if (clearTable) Object.assign(c.policy, { override_slots: [], override_repeat: false, override_until: 0, override_set_by: "", override_set_at: 0 });
  if (p.absmin !== null) c.policy.absolute_min_percent = p.absmin;
  if ($("p_sell_from_battery")) c.policy.optimizer = Object.assign(c.policy.optimizer || {}, { sell_from_battery: $("p_sell_from_battery").checked });
  const r = await putConfig(c, base);
  const j = r.j || {};
  msg("p-msg", r.ok ? "applied — " + (manualSchedule ? "Manual schedule" : mode === "optimize" ? appLabel : mode) : "failed: " + (j.error || r.status), r.ok ? "" : "warn");
  planAppying = false;
  if (r.ok) {
    SCHED.manual = manualSchedule;
    if (clearTable) SCHED.active = false;
    loadSchedState().then(() => { if (manualSchedule && !SCHED.active) openTab("schedule", true); });
    CFG = j;
    fillSettingsFields(j);
    // What the page shows from now on is the applied policy, so a reload
    // shows these values rather than the copy from page open.
    savePagePolicyView({ mode, planner, reserve: p.reserve, absmin: p.absmin, sell: $("p_sell_from_battery") ? $("p_sell_from_battery").checked : null });
    onPolicyApplied();
    // Confirm against the engine once its next tick has run.
    setTimeout(loadStatus, 1500);
  }
}

// Keep the in-memory config the page renders from in step with an applied
// policy (the Settings pane and the Sell box read CFG.policy).
function savePagePolicyView(v) {
  lastAppliedMode = v.mode;
  lastAppliedPlanner = v.mode === "optimize" ? v.planner : null;
  if (!CFG) return;
  CFG.policy = Object.assign(CFG.policy || {}, { mode: v.mode });
  CFG.policy.reserve_percent = v.reserve;
  if (v.absmin !== null) CFG.policy.absolute_min_percent = v.absmin;
  const op = Object.assign(CFG.policy.optimizer || {}, { planner: v.planner });
  if (v.sell !== null) op.sell_from_battery = v.sell;
  CFG.policy.optimizer = op;
  if (v.sell !== null) sellFromCfg = v.sell;
}

// ---------------------------------------------------------------- events / logs

async function loadEvents() {
  const r = await call("/api/v1/events");
  if (!r.ok || !Array.isArray(r.j)) return;
  $("s_events").textContent = r.j.map((e) =>
    new Date((e.time || e.ts) * 1000).toLocaleString() + " [" + (e.level || e.lvl) + "] " + (e.source || e.tag) + ": " + (e.message || e.msg)
  ).join("\n") || "(no events yet)";
  setTimeout(loadEvents, 15000);
  setTimeout(loadHistory, 120000);
}

async function loadLogs() {
  const q = encodeURIComponent($("logq").value || "");
  const r = await call("/api/v1/logs?n=300&q=" + q);
  const j = r.j || {};
  const lines = (j.lines || []).concat((j.events || []).map((e) => `[ev] ${new Date(e.ts * 1000).toLocaleTimeString()} ${e.lvl} ${e.tag}: ${e.msg}`));
  $("log").textContent = r.ok ? lines.join("\n") : ((j.error || ("HTTP " + r.status)) + " — the driver role writes events, not a log file");
}

// ---------------------------------------------------------------- driver log viewer
// The Logs tab on the driver role reads GET /api/v1/log (admin only): an in-memory
// ring of events and OCPP lines. Polling runs only while the tab is open, the
// page is visible and the view is not paused. Rows are built with textContent:
// the messages carry text that came from the charger.

const LG_KEY = "remaldo_log_filters";
const LG_DOM_MAX = 2000;
const LG_POLL_MS = 3000;
const LG_LOAD = 500;
const LG_OLDER = 300;
const LG_RANK = { debug: 0, info: 1, warn: 2, error: 3 };
const LG = {
  off: new Set(),       // category ids the user switched off (new ones start on)
  level: "info",
  ocpp: false,          // include debug (OCPP frames)
  q: "",
  paused: false,
  cats: [],             // last category list from the server
  rows: [],             // entries held in the DOM, oldest first
  last: 0,              // newest seq seen
  floor: 0,             // "Clear view": only entries newer than this
  boot: null,
  gen: 0,               // bumped on every filter change; late answers are dropped
  timer: null,
  open: false,
  dayKey: "",
  inited: false,
  qTimer: null,
  meta: null,            // last good answer, for the status line
  olderLoaded: false,    // older pages were prepended since the last reload
  noOlder: false,        // the server had nothing before the oldest row
  trimmedNewest: false,  // set by lgTrimNewest during one answer
};

function lgLoadFilters() {
  try {
    const f = JSON.parse(localStorage.getItem(LG_KEY) || "null");
    if (!f || typeof f !== "object") return;
    if (Array.isArray(f.off)) LG.off = new Set(f.off.filter((x) => typeof x === "string"));
    if (LG_RANK[f.level] !== undefined && f.level !== "debug") LG.level = f.level;
    LG.ocpp = f.ocpp === true;
    if (typeof f.q === "string") LG.q = f.q.slice(0, 200);
  } catch (e) { /* storage blocked or corrupt: defaults */ }
}

function lgSaveFilters() {
  try {
    localStorage.setItem(LG_KEY, JSON.stringify({ off: Array.from(LG.off), level: LG.level, ocpp: LG.ocpp, q: LG.q }));
  } catch (e) { /* not saved; the filters still apply */ }
}

function lgInit() {
  if (LG.inited) return;
  LG.inited = true;
  lgLoadFilters();
  $("lg_level").value = LG.level;
  $("lg_ocpp").checked = LG.ocpp;
  $("lg_q").value = LG.q;
  $("lg_level").addEventListener("change", () => { LG.level = $("lg_level").value; lgFilterChanged(); });
  $("lg_ocpp").addEventListener("change", () => { LG.ocpp = $("lg_ocpp").checked; lgFilterChanged(); });
  $("lg_q").addEventListener("input", () => {
    clearTimeout(LG.qTimer);
    LG.qTimer = setTimeout(() => { LG.q = $("lg_q").value.trim(); lgFilterChanged(); }, 300);
  });
  $("lg_pause").addEventListener("click", () => {
    LG.paused = !LG.paused;
    $("lg_pause").textContent = LG.paused ? "Resume" : "Pause";
    if (LG.paused) clearTimeout(LG.timer); else lgPoll();
  });
  $("lg_clear").addEventListener("click", () => {
    LG.floor = LG.last;
    lgClearDom();
    lgStatus();
    if (LG.meta) lgSince(LG.meta);
  });
  $("lg_older").addEventListener("click", lgLoadOlder);
  $("lg_copy").addEventListener("click", lgCopy);
  $("lg_dl").addEventListener("click", lgDownload);
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) clearTimeout(LG.timer); else if (LG.open) lgPoll();
  });
}

function lgOpen() {
  lgInit();
  LG.open = true;
  lgReload();
}

function lgStop() {
  LG.open = false;
  clearTimeout(LG.timer);
  LG.gen++;
}

function lgActive() { return LG.open && !document.hidden && !LG.paused; }

function lgFilterChanged() {
  lgSaveFilters();
  lgReload();
}

function lgClearDom() {
  $("lg_list").textContent = "";
  LG.rows = [];
  LG.dayKey = "";
}

// Category filter for the request: omitted when everything is on. With nothing
// on, ask for entries past the newest so the chip counts still refresh.
function lgQuery(after, limit, before) {
  const p = [];
  const on = LG.cats.filter((c) => !LG.off.has(c.id)).map((c) => c.id);
  if (LG.cats.length && on.length === 0) after = Number.MAX_SAFE_INTEGER;
  else if (on.length < LG.cats.length) p.push("cat=" + encodeURIComponent(on.join(",")));
  p.push("level=" + (LG.ocpp ? "debug" : LG.level));
  if (LG.q) p.push("q=" + encodeURIComponent(LG.q));
  if (after) p.push("after=" + after);
  if (before) p.push("before=" + before);
  p.push("limit=" + limit);
  return "/api/v1/log?" + p.join("&");
}

// With the debug tick on the server also sends debug frames at any minimum, so
// the minimum chosen in the list still has to hold for everything else.
function lgPasses(e) {
  if (e.lvl === "debug") return LG.ocpp;
  return (LG_RANK[e.lvl] || 0) >= LG_RANK[LG.level];
}

function lgReload() {
  LG.gen++;
  clearTimeout(LG.timer);
  lgClearDom();
  LG.last = LG.floor;
  LG.olderLoaded = false;
  LG.noOlder = false;
  lgFetch(true);
}

async function lgPoll() {
  clearTimeout(LG.timer);
  if (!lgActive()) return;
  await lgFetch(false);
}

async function lgFetch(full) {
  const gen = LG.gen;
  let r;
  try {
    r = await call(lgQuery(LG.last, LG_LOAD));
  } catch (e) {
    r = { ok: false, status: 0, j: null };
  }
  if (gen !== LG.gen) return;
  let again = LG_POLL_MS;
  if (r.ok && r.j && Array.isArray(r.j.entries)) {
    const j = r.j;
    // A restart of the driver starts a new numbering: begin again.
    if ((LG.boot !== null && j.boot !== LG.boot) || j.seq < LG.last) {
      LG.boot = j.boot;
      LG.floor = 0;
      lgReload();
      return;
    }
    LG.boot = j.boot;
    const firstCats = LG.cats.length === 0 && Array.isArray(j.cats) && j.cats.length > 0;
    LG.cats = Array.isArray(j.cats) ? j.cats : LG.cats;
    lgChips();
    // The saved choice was not in the first request (the category list was not
    // known yet): ask again with it.
    if (firstCats && LG.cats.some((c) => LG.off.has(c.id))) { lgReload(); return; }
    LG.meta = j;
    const rows = j.entries.filter(lgPasses);
    LG.trimmedNewest = false;
    lgAppend(rows, full);
    lgSince(j);
    const n = j.entries.length;
    // When the newest rows were dropped to keep the cap, LG.last was set back to
    // the last row kept, so they are fetched again once the user is at the bottom.
    if (!LG.trimmedNewest) {
      LG.last = n >= LG_LOAD ? j.entries[n - 1].seq : Math.max(LG.last, nz(j.seq, 0));
      if (n >= LG_LOAD) again = 0;
    }
    lgStatus(j);
  } else {
    lgStatus(null, r.status);
    if (r.status === 401 || r.status === 403) return;
  }
  if (lgActive()) LG.timer = setTimeout(lgPoll, again);
}

function lgChips() {
  const bar = $("lg_chips");
  // Rebuild only when the list or a count changed, so a focused chip keeps focus.
  const sig = LG.cats.map((c) => c.id + ":" + c.count + ":" + (LG.off.has(c.id) ? 0 : 1)).join("|");
  if (bar.dataset.sig === sig) return;
  bar.dataset.sig = sig;
  const focused = document.activeElement && document.activeElement.dataset ? document.activeElement.dataset.cat : null;
  bar.textContent = "";
  LG.cats.forEach((c) => {
    const chip = document.createElement("span");
    chip.className = "chip lg-chip" + (LG.off.has(c.id) ? " no" : "");
    chip.dataset.cat = c.id;
    chip.setAttribute("role", "button");
    chip.setAttribute("aria-pressed", LG.off.has(c.id) ? "false" : "true");
    chip.tabIndex = 0;
    chip.appendChild(document.createTextNode(c.label || c.id));
    const n = document.createElement("b");
    n.textContent = String(nz(c.count, 0));
    chip.appendChild(n);
    const flip = () => lgToggleCat(c.id);
    chip.addEventListener("click", flip);
    chip.addEventListener("keydown", (e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); flip(); } });
    bar.appendChild(chip);
  });
  [["All", () => LG.off.clear()], ["None", () => { LG.cats.forEach((c) => LG.off.add(c.id)); }]].forEach(([label, fn]) => {
    const b = document.createElement("button");
    b.type = "button";
    b.className = "ghost";
    b.textContent = label;
    b.addEventListener("click", () => { fn(); lgFilterChanged(); lgChips(); });
    bar.appendChild(b);
  });
  if (focused) {
    const again = bar.querySelector('[data-cat="' + focused.replace(/[^a-z0-9_-]/gi, "") + '"]');
    if (again) again.focus();
  }
}

function lgToggleCat(id) {
  if (LG.off.has(id)) LG.off.delete(id); else LG.off.add(id);
  // Looking at the OCPP category alone is about the frames, so show them.
  const on = LG.cats.filter((c) => !LG.off.has(c.id)).map((c) => c.id);
  if (on.length === 1 && on[0] === "ocpp" && !LG.ocpp) {
    LG.ocpp = true;
    $("lg_ocpp").checked = true;
  }
  lgFilterChanged();
  lgChips();
}

const lgPad = (n) => (n < 10 ? "0" : "") + n;
function lgTime(t) {
  const d = new Date(t * 1000);
  return lgPad(d.getHours()) + ":" + lgPad(d.getMinutes()) + ":" + lgPad(d.getSeconds());
}
function lgDate(t) {
  const d = new Date(t * 1000);
  return d.getFullYear() + "-" + lgPad(d.getMonth() + 1) + "-" + lgPad(d.getDate());
}
function lgLine(e) {
  return lgDate(e.t) + " " + lgTime(e.t) + " " + e.lvl + " " + e.cat + " " + e.src + " " + String(e.msg).replace(/\r?\n/g, " ") +
    (e.n > 1 ? " x" + e.n : "");
}

function lgRowEl(e) {
  const row = document.createElement("div");
  row.className = "lg-row " + e.lvl;
  e.el = row; // kept so a later repeat of this line can replace the row
  const t = document.createElement("span"); t.className = "lg-t"; t.textContent = lgTime(e.t);
  const l = document.createElement("span"); l.className = "lg-l " + e.lvl; l.textContent = e.lvl;
  const s = document.createElement("span"); s.className = "lg-s"; s.textContent = "[" + e.src + "]";
  const m = document.createElement("span"); m.className = "lg-m"; m.textContent = e.msg;
  row.append(t, l, s, m);
  // A message repeated by the driver is one entry with a count; its time is the last repeat.
  if (e.n > 1) {
    const n = document.createElement("span"); n.className = "lg-n"; n.textContent = "x" + e.n;
    row.title = "repeated " + e.n + " times, last at " + lgTime(e.t);
    row.append(n);
  }
  return row;
}

function lgDayEl(day) {
  const d = document.createElement("div");
  d.className = "lg-day";
  d.textContent = day;
  return d;
}

// Rows are added at the bottom. The DOM is capped: normally the oldest rows go;
// if older pages were loaded and the user is reading up in the list, the newest
// go instead (and are fetched again when the user is back at the bottom).
function lgAppend(entries, replace) {
  const list = $("lg_list");
  const atBottom = replace || list.scrollHeight - list.scrollTop - list.clientHeight < 40;
  const frag = document.createDocumentFragment();
  let added = 0;
  entries.forEach((e) => {
    if (e.seq <= LG.last && !replace) return; // an overlapping answer
    if (e.n > 1) lgDropReplaced(e);
    const day = lgDate(e.t);
    if (day !== LG.dayKey) { LG.dayKey = day; frag.appendChild(lgDayEl(day)); }
    frag.appendChild(lgRowEl(e));
    LG.rows.push(e);
    added++;
  });
  if (added) list.appendChild(frag);
  if (LG.rows.length > LG_DOM_MAX) {
    if (LG.olderLoaded && !atBottom) lgTrimNewest(list);
    else lgTrimOldest(list, atBottom);
  }
  if (atBottom && added) list.scrollTop = list.scrollHeight;
}

// The driver folds a repeated line into one entry with a count and gives it a new
// seq (it moves to the end), so the row of its earlier state is still on screen.
// Only the newest non-debug entry can be folded (the debug frames are a separate
// ring), so that is the only row that may be replaced.
function lgDropReplaced(e) {
  for (let i = LG.rows.length - 1; i >= 0; i--) {
    const r = LG.rows[i];
    if (r.lvl === "debug") continue;
    if (r.src === e.src && r.lvl === e.lvl && r.cat === e.cat && r.msg === e.msg && (r.n || 1) < e.n && r.seq < e.seq) {
      if (r.el) r.el.remove();
      LG.rows.splice(i, 1);
    }
    return;
  }
}

function lgTrimOldest(list, atBottom) {
  const before = list.scrollHeight;
  while (LG.rows.length > LG_DOM_MAX) {
    LG.rows.shift();
    let first = list.firstChild;
    while (first && first.classList.contains("lg-day")) { list.removeChild(first); first = list.firstChild; }
    if (first) list.removeChild(first);
  }
  // A day marker for the (new) first row.
  if (list.firstChild && !list.firstChild.classList.contains("lg-day") && LG.rows.length) {
    list.insertBefore(lgDayEl(lgDate(LG.rows[0].t)), list.firstChild);
  }
  LG.noOlder = false;
  if (!atBottom) list.scrollTop -= before - list.scrollHeight;
}

function lgTrimNewest(list) {
  while (LG.rows.length > LG_DOM_MAX) {
    LG.rows.pop();
    list.removeChild(list.lastChild);
    while (list.lastChild && list.lastChild.classList.contains("lg-day")) list.removeChild(list.lastChild);
  }
  const lastRow = LG.rows[LG.rows.length - 1];
  LG.trimmedNewest = true;
  LG.last = lastRow.seq;
  LG.dayKey = lgDate(lastRow.t);
}

function lgSince(j) {
  const el = $("lg_since");
  const h = nz(j.retention_h, null);
  el.textContent = j.oldest
    ? "Log since " + lgDate(j.oldest) + " " + lgTime(j.oldest) + (h ? ", keeps " + h + " h" : "")
    : (h ? "Keeps " + h + " h" : "");
  $("lg_older").disabled = LG.noOlder || LG.rows.length === 0;
}

// Fetches the page before the oldest row shown and puts it on top; the rows
// the user is looking at stay where they are on the screen.
async function lgLoadOlder() {
  if (!LG.rows.length) return;
  const gen = LG.gen;
  const btn = $("lg_older");
  btn.disabled = true;
  const r = await call(lgQuery(0, LG_OLDER, LG.rows[0].seq));
  if (gen !== LG.gen) return;
  if (!r.ok || !r.j || !Array.isArray(r.j.entries)) {
    $("lg_status").textContent = "Could not load older entries (HTTP " + r.status + ")";
    btn.disabled = false;
    return;
  }
  const older = r.j.entries.filter(lgPasses).filter((e) => e.seq < LG.rows[0].seq);
  if (r.j.entries.length < LG_OLDER) LG.noOlder = true;
  if (older.length) {
    const list = $("lg_list");
    const frag = document.createDocumentFragment();
    let day = "";
    older.forEach((e) => {
      const d = lgDate(e.t);
      if (d !== day) { day = d; frag.appendChild(lgDayEl(d)); }
      frag.appendChild(lgRowEl(e));
    });
    // The old first marker is redundant when the new block ends on its day.
    const h0 = list.scrollHeight, t0 = list.scrollTop;
    const firstEl = list.firstChild;
    if (firstEl && firstEl.classList.contains("lg-day") && firstEl.textContent === day) list.removeChild(firstEl);
    list.insertBefore(frag, list.firstChild);
    list.scrollTop = t0 + (list.scrollHeight - h0);
    LG.rows.unshift(...older);
    LG.olderLoaded = true;
    if (LG.rows.length > LG_DOM_MAX) {
      // Over the cap: the newest go, they come back when the user returns to the bottom.
      lgTrimNewest(list);
    }
  }
  lgStatus();
  if (LG.meta) lgSince(LG.meta); else btn.disabled = LG.noOlder;
}

function lgStatus(j, httpStatus) {
  const el = $("lg_status");
  if (j === undefined && httpStatus === undefined) j = LG.meta || { dropped: 0 };
  if (!j) {
    el.textContent = httpStatus === 403 ? "Admin access is needed to read the log."
      : httpStatus === 401 ? "Signed out."
      : "Could not load the log" + (httpStatus ? " (HTTP " + httpStatus + ")" : "") + "; retrying.";
    return;
  }
  const bits = [LG.rows.length + " shown"];
  if (j.dropped) bits.push(j.dropped + " older dropped");
  if (LG.paused) bits.push("paused");
  el.textContent = bits.join(" · ");
}

async function lgCopy() {
  const text = LG.rows.map(lgLine).join("\n");
  try {
    await navigator.clipboard.writeText(text);
  } catch (e) {
    // Plain-http pages have no clipboard API: select-and-copy fallback.
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    try { document.execCommand("copy"); } catch (err) { /* nothing more to try */ }
    document.body.removeChild(ta);
  }
  $("lg_status").textContent = "Copied " + LG.rows.length + " lines";
}

async function lgDownload() {
  // Everything the current filters match, up to the server's 2000 limit.
  const r = await call(lgQuery(LG.floor, 2000));
  if (!r.ok || !r.j || !Array.isArray(r.j.entries)) {
    $("lg_status").textContent = "Download failed (HTTP " + r.status + ")";
    return;
  }
  const lines = r.j.entries.filter(lgPasses);
  const head = "# Emaldo driver log: " + lines.length + " entries included (newest last, at most 2000)" +
    (r.j.entries.length >= 2000 ? "; older entries may exist" : "; nothing older matches the filters") + "\n";
  const text = head + lines.map(lgLine).join("\n") + "\n";
  const url = URL.createObjectURL(new Blob([text], { type: "text/plain" }));
  const a = document.createElement("a");
  const d = new Date();
  a.href = url;
  a.download = "emaldo-driver-log-" + lgDate(d.getTime() / 1000).replace(/-/g, "") + "-" + lgTime(d.getTime() / 1000).replace(/:/g, "") + ".txt";
  document.body.appendChild(a);
  a.click();
  document.body.removeChild(a);
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

// ---------------------------------------------------------------- hardware
// (Ported from Hannes Westman's fork.)

const HARDWARE_POLL_MS = 5000;
let hardwareTimer = null;
// Which cards the user opened or folded, kept across refreshes.
const hardwareOpen = {};

function hardwareCard(s) {
  const open = s.title in hardwareOpen ? hardwareOpen[s.title] : !s.collapsed;
  const meters = s.meters.map((m) =>
    `<div class="meter"><div class="kv"><span>${esc(m.label)}</span><b>${esc(m.text)}</b></div>` +
    `<div class="soc-bar"><span style="width:${Number(m.percent).toFixed(1)}%"></span></div></div>`).join("");
  const rows = s.rows.map(([k, v]) => `<div class="kv"><span class="muted">${esc(k)}</span><b>${esc(v)}</b></div>`).join("");
  const cells = (tag, list) => "<tr>" + list.map((c) => `<${tag} title="${esc(c)}">${esc(c)}</${tag}>`).join("") + "</tr>";
  const table = s.table
    ? `<div class="hw-scroll"><table>${cells("th", s.table.columns)}${s.table.rows.map((r) => cells("td", r)).join("")}</table></div>`
    : "";
  return `<details class="card hw-card" data-title="${esc(s.title)}"${open ? " open" : ""}><summary>${esc(s.title)}</summary>${meters}${rows}${table}</details>`;
}

function showHardware(id, report) {
  const box = $(id);
  // Keep the sideways position of wide tables across a refresh.
  const scrolled = Array.from(box.querySelectorAll(".hw-scroll"), (e) => e.scrollLeft);
  box.innerHTML = report.sections.map(hardwareCard).join("");
  box.querySelectorAll(".hw-scroll").forEach((e, i) => { e.scrollLeft = scrolled[i] || 0; });
  box.querySelectorAll("details").forEach((d) => d.addEventListener("toggle", () => { hardwareOpen[d.dataset.title] = d.open; }));
}

async function loadHardware(path, id) {
  const r = await call(path).catch(() => null);
  if (r && r.status === 401) { stopHardware(); show("login"); return; }
  const ok = r && r.ok && r.j && r.j.sections;
  msg("hw_msg", ok ? "Updated " + new Date().toLocaleTimeString() + "." : "Could not read from the unit.", ok ? "" : "warn");
  if (ok) showHardware(id, r.j);
}

/// One request at a time: the unit is slow enough for them to pile up.
async function pollHardware(timer) {
  if (!document.hidden) await loadHardware("/api/v1/hardware", "hw_live");
  if (hardwareTimer === timer) hardwareTimer = setTimeout(() => pollHardware(timer), HARDWARE_POLL_MS);
}

function startHardware() {
  stopHardware();
  hardwareTimer = setTimeout(() => pollHardware(hardwareTimer), 0);
  loadHardware("/api/v1/hardware/info", "hw_info");
}

function stopHardware() {
  clearTimeout(hardwareTimer);
  hardwareTimer = null;
}

// ---------------------------------------------------------------- wiring

// ---------------------------------------------------------------- url routes
// One URL per tab, so a tab can be bookmarked, linked and opened directly.
// The server serves the same app shell for these paths; the client reads the
// path here. Login keeps the URL, so /plan/ lands on the Plan tab once
// signed in.

const APP_TABS = ["overview", "history", "plan", "ev", "batteries", "schedule", "gridrewards", "settings", "base", "solar", "evcfg", "authentication", "hardware", "system", "logs"];

function tabOfPath(path) {
  const p = path || "/";
  if (p.startsWith("/settings/solar")) return "solar";
  if (p.startsWith("/settings/ev-charger")) return "evcfg";
  if (p.startsWith("/settings/base")) return "base";
  if (p.startsWith("/settings/authentication")) return "authentication";
  if (/^\/settings(\/setup)?\/?$/.test(p)) return "settings";
  const name = (p.match(/\/([a-z]+)\/?$/) || [])[1] || "overview";
  return APP_TABS.includes(name) ? name : "overview";
}

/// Open a tab: show it, mark the nav button and run the tab's loaders.
/// `pushUrl` updates the address bar (user navigation); back/forward and
/// the initial deep link only read it.
function openTab(tab, pushUrl) {
  // A tab this role does not have (hidden nav button) falls back to Overview.
  const btn = document.querySelector(`nav button[data-tab="${tab}"]`);
  if (btn && btn.hidden) tab = "overview";
  if (pushUrl) {
    // The settings area keeps one URL per page under /settings/.
    const url = tab === "settings" ? "/settings/setup/"
      : tab === "base" ? "/settings/base/"
      : tab === "solar" ? "/settings/solar/"
      : tab === "evcfg" ? "/settings/ev-charger/"
      : tab === "authentication" ? "/settings/authentication/"
      : "/" + tab + "/";
    try { history.pushState({ tab }, "", url); } catch (e) {}
  }
  show(tab);
  document.querySelectorAll("nav button").forEach((x) => { if (x.id !== "adv-toggle") x.classList.toggle("on", x.dataset.tab === tab); });
  if (tab === "schedule") loadSchedule();
  if ((tab === "settings" || tab === "base" || tab === "evcfg") && ROLE === "driver") loadConfig();
  if (tab === "settings" && ROLE === "bridge") { loadSchema(); fillSettingsForm(snap && snap.telemetry); }
  if (tab === "base" && ROLE === "driver") { loadHardLimits(); loadEvConfig(); }
  if (tab === "evcfg" && ROLE === "driver") loadEvConfig();
  if (tab === "authentication" && ROLE === "driver" && ACCESS === "admin") loadUsers();
  if (tab === "system") { if (ROLE === "bridge") loadSystem(); else loadUpdate(); }
  if (tab === "logs") { if (ROLE === "driver") lgOpen(); else loadLogs(); }
  if (tab === "hardware") startHardware();
  else stopHardware();
  if (tab === "plan") loadStatus();
  if (tab === "history") loadGridSlots();
  if (tab === "ev") { loadStatus(); loadEvConfig(); }
  if (tab === "gridrewards") { loadEmaldo(); loadStatus(); loadGridRewards(); } // [gridrewards]
  if (tab === "batteries") openBatteries();
}

document.querySelectorAll("nav button").forEach((b) => b.addEventListener("click", () => {
  if (b.id === "adv-toggle") { setAdv(!advOn()); return; }
  openTab(b.dataset.tab, true);
}));

// Experimental flow popups: event delegation on the hero card, so both
// diagrams work — including the illustrated art, which is built later.
(function wireFlowPopups() {
  const hero = $("hero");
  if (!hero || !$("flow_pop")) return;
  hero.addEventListener("click", (e) => {
    const n = e.target.closest(".fnode");
    if (!n || !n.dataset.flow) return;
    toggleFlowPop(n.dataset.flow, n);
  });
  hero.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && flowPopKey) { flowPopClose(); return; }
    if (e.key !== "Enter" && e.key !== " ") return;
    const n = e.target.closest(".fnode");
    if (!n || !n.dataset.flow) return;
    e.preventDefault();
    toggleFlowPop(n.dataset.flow, n);
  });
  $("flow_pop_x").addEventListener("click", flowPopClose);
  // A click anywhere else closes it; node clicks toggle above and the ✕ is
  // inside the popup, so both are excluded here.
  document.addEventListener("click", (e) => {
    const t = e.target;
    if (!(t instanceof Element)) return;
    if (flowPopKey && !t.closest(".flow-pop") && !t.closest(".fnode")) flowPopClose();
  });
  window.addEventListener("resize", () => { if (flowPopKey) flowPopPlace(); });
})();

// Back/forward move between tabs, like the clicks that pushed the entries.
window.addEventListener("popstate", () => openTab(tabOfPath(location.pathname)));

$("do-setup").addEventListener("click", doSetup);
$("do-login").addEventListener("click", doLogin);
$("li_pw").addEventListener("keydown", (e) => { if (e.key === "Enter") doLogin(); });
$("logout").addEventListener("click", doLogout);
$("apply-policy").addEventListener("click", applyPolicy);
if ($("cancel-override")) $("cancel-override").addEventListener("click", cancelOverride);
if ($("plan_override_cancel")) $("plan_override_cancel").addEventListener("click", cancelOverride);
if ($("plan_override_link")) $("plan_override_link").addEventListener("click", (e) => { e.preventDefault(); openTab("schedule", true); });
// Selecting a different mode/model previews it (nothing is applied until the
// user clicks Apply policy).
if ($("p_mode")) $("p_mode").addEventListener("change", () => { refreshPlanView(); });
// Selling to grid changes what the optimiser is allowed to plan, so save it
// (dotted config key) and redraw the currently-selected model.
if ($("p_sell_from_battery")) $("p_sell_from_battery").addEventListener("change", async () => {
  const on = $("p_sell_from_battery").checked;
  if ($("cfg_sell_from_battery")) $("cfg_sell_from_battery").checked = on;
  sellFromCfg = on;
  await call("/api/v1/config", { "policy.optimizer.sell_from_battery": on });
  if (CFG && CFG.policy && CFG.policy.optimizer) CFG.policy.optimizer.sell_from_battery = on;
  previewPlan = null;
  refreshPlanView();
});
$("restart-service").addEventListener("click", async () => {
  if (!confirm("Restart this service (the bridge stops for a few seconds)?")) return;
  await call("/api/v1/restart", { target: "bridge" });
  msg("sys-msg", "restarting…");
  setTimeout(() => location.reload(), 5000);
});
$("save-config").addEventListener("click", async () => {
  const body = {};
  document.querySelectorAll("#config input").forEach((i) => {
    const k = i.id.slice(4);
    body[k] = /^\d+$/.test(i.value) ? +i.value : i.value;
  });
  const r = await call("/api/v1/config", body);
  const j = r.j || {};
  msg("cfg-msg2", r.ok ? "saved" + (j.rejected && j.rejected.length ? " (rejected: " + j.rejected.join(", ") + ")" : "") : "failed: " + (j.error || r.status), r.ok ? "" : "warn");
});
$("save-pw").addEventListener("click", async () => {
  const r = await call("/api/v1/password", { current: $("pw-cur").value, new: $("pw-new").value });
  const j = r.j || {};
  msg("pw-msg", r.ok ? "password changed" : "failed: " + (j.error || r.status), r.ok ? "" : "warn");
  $("pw-cur").value = ""; $("pw-new").value = "";
});
$("log-refresh").addEventListener("click", loadLogs);
$("logq").addEventListener("keydown", (e) => { if (e.key === "Enter") loadLogs(); });

// ---- OCPP 1.6J reference (static; read-only) ----
// Configuration keys, measurands and messages from the OCPP 1.6 Edition 2
// specification, with what this driver does with each.
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
const OCPP_CONFIG_KEYS = [
  ["AllowOfflineTxForUnknownId", "boolean", "Accept transactions with tags the charge point does not know while offline."],
  ["AuthorizationCacheEnabled", "boolean", "Keep a cache of accepted tags."],
  ["AuthorizeRemoteTxRequests", "boolean", "Require authorization before a remote start."],
  ["BlinkRepeat", "integer", "Times the indicator blinks when the charge point is identified."],
  ["ClockAlignedDataInterval", "integer, s", "Seconds between clock-aligned meter values (0 = off)."],
  ["ConnectionTimeOut", "integer, s", "Time before an unfinished plug-in session is closed."],
  ["ConnectorPhaseRotation", "list", "Phase rotation of each connector, e.g. 0.RST, 1.RTS."],
  ["ConnectorPhaseRotationMaxLength", "integer", "Max entries in ConnectorPhaseRotation."],
  ["GetConfigurationMaxKeys", "integer", "Max keys returned by one GetConfiguration."],
  ["HeartbeatInterval", "integer, s", "Seconds between heartbeats."],
  ["LightIntensity", "integer, %", "Indicator light intensity."],
  ["LocalAuthorizeOffline", "boolean", "Authorize from the local list while offline."],
  ["LocalPreAuthorize", "boolean", "Start charging for tags in the local list before the central system answers."],
  ["MeterValuesAlignedData", "list", "Measurands sent at each clock-aligned interval."],
  ["MeterValuesAlignedDataMaxLength", "integer", "Max entries in MeterValuesAlignedData."],
  ["MeterValuesSampledData", "list", "Measurands sent at each sample interval."],
  ["MeterValuesSampledDataMaxLength", "integer", "Max entries in MeterValuesSampledData."],
  ["MeterValueSampleInterval", "integer, s", "Seconds between meter samples (0 = off)."],
  ["MinimumStatusDuration", "integer, s", "Time a status must last before it is reported."],
  ["NumberOfConnectors", "integer", "Number of connectors on the charge point."],
  ["ResetRetries", "integer", "Attempts made to reset the charge point."],
  ["StopTransactionOnEVSideDisconnect", "boolean", "Stop the transaction when the car is unplugged."],
  ["StopTransactionOnInvalidId", "boolean", "Stop the transaction when the central system rejects the tag."],
  ["StopTxnAlignedData", "list", "Measurands in the StopTransaction message (clock-aligned)."],
  ["StopTxnAlignedDataMaxLength", "integer", "Max entries in StopTxnAlignedData."],
  ["StopTxnSampledData", "list", "Measurands in the StopTransaction message (samples)."],
  ["StopTxnSampledDataMaxLength", "integer", "Max entries in StopTxnSampledData."],
  ["SupportedFeatureProfiles", "list", "Feature profiles supported: Core, FirmwareManagement, LocalAuthListManagement, Reservation, SmartCharging, RemoteTrigger."],
  ["SupportedFeatureProfilesMaxLength", "integer", "Max entries in SupportedFeatureProfiles."],
  ["TransactionMessageAttempts", "integer", "Attempts to send a transaction message."],
  ["TransactionMessageRetryInterval", "integer, s", "Seconds between transaction message retries."],
  ["UnlockConnectorOnEVSideDisconnect", "boolean", "Unlock the cable when the car is unplugged."],
  ["WebSocketPingInterval", "integer, s", "Seconds between WebSocket pings (0 = off)."],
  ["LocalAuthListEnabled", "boolean", "Use the local authorization list."],
  ["LocalAuthListMaxLength", "integer", "Max entries in the local list."],
  ["SendLocalListMaxLength", "integer", "Max entries in one SendLocalList."],
  ["ReserveConnectorZeroSupported", "boolean", "Connector 0 can be reserved."],
  ["ChargeProfileMaxStackLevel", "integer", "Max stack level of charging profiles."],
  ["ChargingScheduleAllowedChargingRateUnit", "list", "Units allowed in charging schedules: Current, Power."],
  ["ChargingScheduleMaxPeriods", "integer", "Max periods in a charging schedule."],
  ["ConnectorSwitch3to1PhaseSupported", "boolean", "Can switch between 3-phase and 1-phase charging."],
  ["MaxChargingProfilesInstalled", "integer", "Max charging profiles installed at once."],
];

const OCPP_MEASURANDS = [
  ["Energy.Active.Import.Register", "Wh, kWh", "Total energy taken from the grid.", "Used: session energy (kept after stop)"],
  ["Energy.Active.Export.Register", "Wh, kWh", "Total energy fed back to the grid.", "Not stored"],
  ["Energy.Reactive.Import.Register", "varh, kvarh", "Total reactive energy taken.", "Not stored"],
  ["Energy.Reactive.Export.Register", "varh, kvarh", "Total reactive energy fed back.", "Not stored"],
  ["Energy.Active.Import.Interval", "Wh, kWh", "Energy taken in the last interval.", "Not stored"],
  ["Energy.Active.Export.Interval", "Wh, kWh", "Energy fed back in the last interval.", "Not stored"],
  ["Energy.Reactive.Import.Interval", "varh, kvarh", "Reactive energy taken in the last interval.", "Not stored"],
  ["Energy.Reactive.Export.Interval", "varh, kvarh", "Reactive energy fed back in the last interval.", "Not stored"],
  ["Power.Active.Import", "W, kW", "Power taken by the car.", "Used: car power (without a phase); cleared on stop"],
  ["Power.Active.Export", "W, kW", "Power fed back.", "Not stored"],
  ["Power.Reactive.Import", "var, kvar", "Reactive power taken.", "Not stored"],
  ["Power.Reactive.Export", "var, kvar", "Reactive power fed back.", "Not stored"],
  ["Power.Offered", "W, kW", "Power the charge point offers the car.", "Used; cleared on stop"],
  ["Power.Factor", "(none)", "Power factor.", "Not stored"],
  ["Current.Import", "A", "Current taken, per phase.", "Used: per phase (fuse watch and car current); cleared on stop"],
  ["Current.Export", "A", "Current fed back, per phase.", "Not stored"],
  ["Current.Offered", "A", "Current the charge point offers the car.", "Used; cleared on stop"],
  ["Voltage", "V", "Voltage, per phase.", "Not stored"],
  ["Frequency", "Hz", "Grid frequency.", "Not stored"],
  ["Temperature", "Celsius, Fahrenheit, K", "Temperature of the charge point or cable.", "Not stored"],
  ["SoC", "Percent", "State of charge of the car battery.", "Not stored"],
  ["RPM", "(none)", "Fan speed.", "Not stored"],
];

const OCPP_FUNCTIONS = [
  ["Authorize", "Core", "Charge point to driver", "Handled", "Accepts every tag."],
  ["BootNotification", "Core", "Charge point to driver", "Handled", "Accepts the charge point; heartbeat interval 120 s; asks for meter sampling."],
  ["Heartbeat", "Core", "Charge point to driver", "Handled", "Replies with the current time."],
  ["MeterValues", "Core", "Charge point to driver", "Handled", "Stores the measurands in the table above."],
  ["StartTransaction", "Core", "Charge point to driver", "Handled", "Assigns a persisted transaction id; accepts every tag."],
  ["StatusNotification", "Core", "Charge point to driver", "Handled", "Stores connector status (connector 0 kept apart); logged on change."],
  ["StopTransaction", "Core", "Charge point to driver", "Handled", "Ends the known transaction and clears its live power/current readings."],
  ["SecurityEventNotification", "Security whitepaper", "Charge point to driver", "Acknowledged", "Acknowledged with an empty reply, so it is not resent."],
  ["RemoteStartTransaction", "Core", "Driver to charge point", "Sent", "Starts a charge when writes are enabled and a car is present; refusals are shown."],
  ["RemoteStopTransaction", "Core", "Driver to charge point", "Sent", "Stops the open transaction when writes are enabled."],
  ["SetChargingProfile", "SmartCharging", "Driver to charge point", "Sent", "Per-phase current limit in A, TxDefaultProfile with startSchedule."],
  ["ChangeConfiguration", "Core", "Driver to charge point", "Sent", "Sets MeterValueSampleInterval=10 and MeterValuesSampledData once per connection."],
  ["TriggerMessage", "RemoteTrigger", "Driver to charge point", "Sent", "Asks for MeterValues every 5 s while a transaction runs and writes are enabled."],
  ["GetConfiguration", "Core", "Driver to charge point", "Not implemented", "The driver does not read the charger's settings."],
  ["ChangeAvailability", "Core", "Driver to charge point", "Not implemented", "Cannot make a connector unavailable."],
  ["ClearCache", "Core", "Driver to charge point", "Not implemented", "No authorization cache is kept."],
  ["DataTransfer", "Core", "Both ways", "Not implemented", "Vendor messages are refused with NotImplemented."],
  ["Reset", "Core", "Driver to charge point", "Not implemented", "Cannot restart the charge point."],
  ["UnlockConnector", "Core", "Driver to charge point", "Not implemented", "Cannot unlock the cable."],
  ["GetLocalListVersion", "LocalAuthListManagement", "Driver to charge point", "Not implemented", "No local list is kept."],
  ["SendLocalList", "LocalAuthListManagement", "Driver to charge point", "Not implemented", "No local list is kept."],
  ["ReserveNow", "Reservation", "Driver to charge point", "Not implemented", "No reservations."],
  ["CancelReservation", "Reservation", "Driver to charge point", "Not implemented", "No reservations."],
  ["ClearChargingProfile", "SmartCharging", "Driver to charge point", "Not implemented", "Profiles are replaced by SetChargingProfile, not cleared."],
  ["GetCompositeSchedule", "SmartCharging", "Driver to charge point", "Not implemented", "The driver does not read the schedule back."],
  ["GetDiagnostics", "FirmwareManagement", "Driver to charge point", "Not implemented", "No log upload."],
  ["UpdateFirmware", "FirmwareManagement", "Driver to charge point", "Not implemented", "No firmware updates from here."],
  ["DiagnosticsStatusNotification", "FirmwareManagement", "Charge point to driver", "Not implemented", "Refused with NotImplemented."],
  ["FirmwareStatusNotification", "FirmwareManagement", "Charge point to driver", "Not implemented", "Refused with NotImplemented."],
];

function ocppKeyDriver(key) {
  if (key === "HeartbeatInterval") return "Sent as 120 s in the BootNotification reply";
  if (key === "MeterValueSampleInterval" || key === "MeterValuesSampledData") {
    return "Set on each connection (10 s; power, per-phase current, offered current, energy register)";
  }
  return "Not read or changed by the driver";
}

function ocppRow(cells) {
  const tr = document.createElement("tr");
  cells.forEach((text) => {
    const td = document.createElement("td");
    td.textContent = text;
    tr.appendChild(td);
  });
  return tr;
}

function renderOcppReference() {
  const keys = $("ocpp_ref_keys"), measurands = $("ocpp_ref_measurands"), functions = $("ocpp_ref_functions");
  if (!keys || !measurands || !functions || keys.childElementCount) return;
  OCPP_CONFIG_KEYS.forEach(([key, type, meaning]) => keys.appendChild(ocppRow([key, type, meaning, ocppKeyDriver(key)])));
  OCPP_MEASURANDS.forEach(([name, units, meaning, driver]) => measurands.appendChild(ocppRow([name, units, meaning, driver])));
  OCPP_FUNCTIONS.forEach(([name, profile, direction, status, driver]) => functions.appendChild(ocppRow([name, profile, direction, status, driver])));
  $("ocpp_ref_filter").addEventListener("input", () => {
    const term = $("ocpp_ref_filter").value.trim().toLowerCase();
    document.querySelectorAll("#ocpp_ref tbody tr").forEach((tr) => {
      tr.hidden = term !== "" && tr.textContent.toLowerCase().indexOf(term) < 0;
    });
  });
}

// [gridrewards] ------------------------------------------------ grid rewards UI
const GR_KIND_LABEL = {
  off: "off",
  fcr_n: "FCR-N", "fcr-n": "FCR-N",
  fcr_d_down: "FCR-D Down", "fcr-d down": "FCR-D Down",
  fcr_d_up: "FCR-D Up", "fcr-d up": "FCR-D Up",
  fcr_d_complex: "FCR-D Up+Down", "fcr-d complex": "FCR-D Up+Down",
  mfrr_up: "mFRR Up", "mfrr-up": "mFRR Up",
  mfrr_down: "mFRR Down", "mfrr-down": "mFRR Down",
};
let GR_SNAP = null;
let GR_CFG_LOADED = false;

function updateGridRewardsTab() {
  const btn = document.querySelector('nav button[data-tab="gridrewards"]');
  if (!btn) return;
  // The tab holds the Emaldo servers login/switch, so it must remain reachable
  // while the feature is off; the Grid rewards cards below only show when on.
  btn.hidden = ROLE !== "driver";
  if (btn.hidden && btn.classList.contains("on")) show("overview");
  const cards = $("gr_cards");
  if (cards) cards.hidden = !EMALDO_ENABLED;
}

function grFmtTs(ts) {
  return ts ? new Date(ts * 1000).toLocaleString(undefined, { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" }) : "–";
}

function renderGridRewards(st) {
  updateGridRewardsTab();
  const pane = $("gridrewards");
  if (!pane || ROLE !== "driver" || !EMALDO_ENABLED) return;
  const gr = (st && st.gridrewards) || (GR_SNAP && GR_SNAP.status) || {};
  const enabled = !!gr.enabled;
  const pill = $("gr_state_pill");
  if (pill) {
    pill.textContent = !enabled ? "disabled" : gr.paused ? "paused" : (gr.state || "idle");
    pill.style.background = gr.last_error ? "var(--bad-bg)" : (gr.state === "activated" ? "var(--ok-bg)" : "var(--glass3)");
  }
  if ($("gr_pause_btn")) {
    $("gr_pause_btn").textContent = gr.paused ? "Resume rewards" : "Pause rewards";
    $("gr_pause_btn").disabled = !enabled;
  }
  const kvEl = $("gr_status_kv");
  if (kvEl) {
    const freq = (st && st.grid_freq_hz) || gr.grid_freq_hz || 0;
    kvEl.innerHTML = kv([
      ["Grid frequency", freq > 0 ? freq.toFixed(3) + " Hz" : "unknown"],
      ["Balancing state", gr.state || (enabled ? "idle" : "off")],
      ["Reward mode", gr.reward_mode || ((CFG && CFG.gridrewards && CFG.gridrewards.reward_mode) || "traditional")],
      ["Active task", gr.active_task_id ? gr.active_task_id + " (" + (GR_KIND_LABEL[gr.active_kind] || gr.active_kind || "") + ")" : "none"],
      ["Next task", gr.next_task_id ? gr.next_task_id + " at " + grFmtTs(gr.next_start_unix) : "none"],
      ["Balancing setpoint", gr.setpoint_w !== undefined && gr.setpoint_w !== null ? fmtkW(gr.setpoint_w) : "0 W (planner owns battery)"],
      ["SOC window (LER)", gr.soc_lower_percent !== undefined && gr.soc_lower_percent !== null ? gr.soc_lower_percent.toFixed(1) + "% – " + gr.soc_upper_percent.toFixed(1) + "%" : undefined],
      ["Reason", gr.reason || undefined],
      ["Error", gr.last_error || undefined],
    ]);
  }
  if ($("gr_bus_latency")) {
    const ms = gr.bus_write_ms !== undefined && gr.bus_write_ms !== null ? gr.bus_write_ms : (st && st.control && st.control.last_write_ms);
    $("gr_bus_latency").textContent = "Bus write latency: " + (ms !== undefined && ms !== null ? ms.toFixed(1) + " ms (last 3-phase write)" : "not measured yet")
      + (gr.fast_active ? " · FAST LANE ACTIVE (" + (gr.fast_tick_ms || 1000) + " ms tick)" : "");
  }
  if ($("gr_pq_status")) {
    const pq = gr.prequal;
    if (!pq) {
      $("gr_pq_status").textContent = "No prequalification run yet";
    } else {
      const rep = pq.report;
      $("gr_pq_status").innerHTML = kv([
        ["Run", pq.id + " · " + (GR_KIND_LABEL[pq.kind] || pq.kind) + " · " + (pq.dry_run ? "dry-run" : "LIVE")],
        ["Progress", pq.running ? pq.elapsed_secs + " / " + pq.duration_secs + " s" : "finished"],
        ["Last sample", pq.last_freq_hz != null ? pq.last_freq_hz.toFixed(3) + " Hz → " + pq.last_target_w + " W" : "–"],
        ["Result", rep ? rep.summary : undefined],
        ["RMSE / max error", rep ? rep.rmse_w.toFixed(1) + " W / " + rep.max_abs_error_w.toFixed(1) + " W" : undefined],
        ["Scored signal", rep && rep.measurement ? rep.measurement + " (baseline " + (rep.baseline_w || 0).toFixed(0) + " W)" : undefined],
      ]);
    }
  }
  if ($("gr_up_status")) {
    const up = gr.uplink;
    $("gr_up_status").textContent = !up || !up.enabled ? "Uplink disabled"
      : "Uplink " + (up.last_error ? "error: " + up.last_error
        : up.last_success_unix ? "OK at " + grFmtTs(up.last_success_unix) + " (" + up.sent_batches + " batches)"
        : "waiting for first batch")
        + (up.queued ? " · " + up.queued + " queued" : "");
  }
}

async function loadGridRewards() {
  updateGridRewardsTab();
  if (ROLE !== "driver" || !EMALDO_ENABLED) return;
  const r = await call("/api/v1/gridrewards");
  const j = r.j || {};
  if (!r.ok) { msg("gr_status_msg", j.error || ("HTTP " + r.status), "warn"); return; }
  GR_SNAP = j;
  const c = j.config || {};
  if (!GR_CFG_LOADED || !document.activeElement || !document.activeElement.closest("#gridrewards")) {
    if ($("gr_reward_mode")) $("gr_reward_mode").value = c.reward_mode || "traditional";
    if ($("gr_max_power")) $("gr_max_power").value = c.max_power_w || 0;
    if ($("gr_preempt_ev")) $("gr_preempt_ev").checked = c.preempt_ev !== false;
    if ($("gr_allow_fast")) $("gr_allow_fast").checked = !!c.allow_fast_fcr;
    if ($("gr_prep_lead")) $("gr_prep_lead").value = c.prepare_lead_secs || 900;
    if ($("gr_deadband")) $("gr_deadband").value = c.fcr_deadband_hz !== undefined ? c.fcr_deadband_hz : 0.05;
    if ($("gr_endurance")) $("gr_endurance").value = (c.ler && c.ler.min_endurance_minutes) || 60;
    if ($("gr_soc_margin")) $("gr_soc_margin").value = (c.ler && c.ler.soc_margin_percent) !== undefined ? c.ler.soc_margin_percent : 2;
    if ($("gr_prep_enabled")) $("gr_prep_enabled").checked = !!(c.preparation && c.preparation.enabled);
    if ($("gr_prep_upper")) $("gr_prep_upper").value = (c.preparation && c.preparation.upper_percent) || 80;
    if ($("gr_prep_lower")) $("gr_prep_lower").value = (c.preparation && c.preparation.lower_percent) || 40;
    const pr = c.pricing || {};
    if ($("gr_price_fcr_cap")) $("gr_price_fcr_cap").value = pr.fcr_capacity_eur_per_kw_h || 0;
    if ($("gr_price_fcr_energy")) $("gr_price_fcr_energy").value = pr.fcr_energy_eur_per_kwh || 0;
    if ($("gr_price_fcr_tp")) $("gr_price_fcr_tp").value = pr.expected_fcr_throughput_w !== undefined ? pr.expected_fcr_throughput_w : 200;
    if ($("gr_price_mfrr_cap")) $("gr_price_mfrr_cap").value = pr.mfrr_capacity_eur_per_kw_h || 0;
    if ($("gr_price_mfrr_energy")) $("gr_price_mfrr_energy").value = pr.mfrr_energy_eur_per_kwh || 0;
    if ($("gr_fast_tick")) $("gr_fast_tick").value = c.fast_tick_ms || 1000;
    if ($("gr_hysteresis")) $("gr_hysteresis").value = c.fcr_hysteresis_hz !== undefined ? c.fcr_hysteresis_hz : 0.02;
    if ($("gr_dither")) $("gr_dither").value = c.fcr_dither_w || 0;
    const up = c.uplink || {};
    if ($("gr_up_enabled")) $("gr_up_enabled").checked = !!up.enabled;
    if ($("gr_up_url")) $("gr_up_url").value = up.url || "";
    if ($("gr_up_token")) $("gr_up_token").value = up.bearer_token || "";
    if ($("gr_up_interval")) $("gr_up_interval").value = up.interval_secs || 60;
    if ($("gr_up_on_complete")) $("gr_up_on_complete").checked = up.send_on_complete !== false;
    if ($("gr_up_insecure")) $("gr_up_insecure").checked = !!up.tls_insecure;
    GR_CFG_LOADED = true;
  }
  renderGridRewards((window.LASTSTATE) || { gridrewards: j.status });
  renderGridRewardsTasks(j.tasks || [], j.server_time || Math.floor(Date.now() / 1000));
  loadGridRewardsSettlement();
}

async function loadGridRewardsSettlement() {
  const body = $("gr_settle_body");
  if (!body) return;
  const r = await call("/api/v1/gridrewards/settlement");
  const j = r.j || {};
  if (!r.ok || !j.records || !j.records.length) {
    if ($("gr_settle_totals")) $("gr_settle_totals").textContent = "No settled tasks yet";
    body.innerHTML = '<tr><td colspan="9" class="muted">no settlement records</td></tr>';
    return;
  }
  if ($("gr_settle_totals")) {
    $("gr_settle_totals").textContent = j.count + " tasks · throughput " + (j.throughput_wh / 1000).toFixed(2) +
      " kWh · gross " + j.gross_revenue_eur.toFixed(2) + " € · wear " + j.wear_cost_eur.toFixed(2) +
      " € · net " + j.net_revenue_eur.toFixed(2) + " €";
  }
  body.innerHTML = "";
  j.records.slice().reverse().forEach((rec) => {
    const tr = document.createElement("tr");
    tr.innerHTML =
      "<td><code>" + esc(rec.task_id) + "</code>" + (rec.aborted ? " (aborted)" : "") + "</td>" +
      "<td>" + esc(GR_KIND_LABEL[rec.kind] || rec.kind) + "</td>" +
      "<td class=\"small\">" + grFmtTs(rec.completed_unix) + "</td>" +
      "<td>" + rec.measured_wh.toFixed(1) + "</td>" +
      "<td>" + rec.throughput_wh.toFixed(1) + "</td>" +
      "<td>" + (rec.availability_percent != null ? rec.availability_percent.toFixed(0) + "%" : "–") + "</td>" +
      "<td>" + rec.gross_revenue_eur.toFixed(3) + "</td>" +
      "<td>" + rec.wear_cost_eur.toFixed(3) + "</td>" +
      "<td><b>" + rec.net_revenue_eur.toFixed(3) + "</b></td>";
    body.appendChild(tr);
  });
}

function cancelGridRewardsTask(id) {
  if (!id || !confirm("Cancel balancing task " + id + "?")) return;
  grCmd("gridrewards_task_cancel", { id }, "gr_list_msg");
}

function renderGridRewardsTasks(tasks, now) {
  const body = $("gr_tasks_body");
  if (!body) return;
  if (!tasks.length) {
    body.innerHTML = '<tr><td colspan="7" class="muted">no balancing tasks scheduled</td></tr>';
    return;
  }
  const sorted = tasks.slice().sort((a, b) => (a.activation_unix || a.start_unix) - (b.activation_unix || b.start_unix));
  body.innerHTML = "";
  sorted.forEach((t) => {
    const act = t.activation_unix || t.start_unix;
    const state = t.aborted ? "aborted" : now >= t.end_unix ? "finished" : now >= act ? "active" : "scheduled";
    const m = t.metering || {};
    const avail = m.activated_secs > 0 ? Math.round(100 * (m.on_target_secs || 0) / m.activated_secs) + " %" : "–";
    const tr = document.createElement("tr");
    tr.innerHTML =
      "<td><code>" + esc(t.id) + "</code><br><span class=\"muted small\">" + state + (t.dry_run ? " · dry-run" : "") + "</span></td>" +
      "<td>" + esc(GR_KIND_LABEL[t.kind] || t.kind) + (t.preparation && t.preparation.enabled ? "<br><span class=\"muted small\">SOC prep</span>" : "") + "</td>" +
      "<td class=\"small\">" + grFmtTs(act) + "<br>→ " + grFmtTs(t.end_unix) + "</td>" +
      "<td>" + (t.max_power_w || 0) + " W" + (t.down_power_w ? " / " + t.down_power_w + " W down" : "") + "</td>" +
      "<td class=\"small\">" + (m.measured_wh || 0).toFixed(1) + " / " + (m.commanded_wh || 0).toFixed(1) + " Wh</td>" +
      "<td>" + avail + "</td>" +
      "<td>" + (state === "scheduled" || state === "active" ? '<button class="ghost gr-cancel" data-admin data-id="' + esc(t.id) + '">Cancel</button>' : "") + "</td>";
    body.appendChild(tr);
  });
  body.querySelectorAll(".gr-cancel").forEach((b) => b.addEventListener("click", () => cancelGridRewardsTask(b.dataset.id)));
}

async function grCmd(cmd, args, msgId, okText) {
  msg(msgId, "…");
  const r = await call("/api/v1/cmd", { cmd, args: args || {} });
  const j = r.j || {};
  const ok = r.ok && j.ok !== false;
  msg(msgId, ok ? (okText || j.result || "ok") : "failed: " + (j.error || ("HTTP " + r.status)), ok ? "" : "warn");
  if (ok) { loadGridRewards(); loadStatus(); }
  return ok;
}

function grSaveSettings(msgId) {
  return grCmd("gridrewards_configure", {
    reward_mode: $("gr_reward_mode").value,
    max_power_w: +$("gr_max_power").value || 0,
    preempt_ev: $("gr_preempt_ev").checked,
    allow_fast_fcr: $("gr_allow_fast").checked,
    prepare_lead_secs: +$("gr_prep_lead").value || 900,
    fcr_deadband_hz: parseFloat($("gr_deadband").value) || 0,
    min_endurance_minutes: +$("gr_endurance").value || 60,
    soc_margin_percent: parseFloat($("gr_soc_margin").value) || 0,
    prep_enabled: $("gr_prep_enabled").checked,
    prep_upper_percent: +$("gr_prep_upper").value || 80,
    prep_lower_percent: +$("gr_prep_lower").value || 40,
    fcr_capacity_eur_per_kw_h: parseFloat($("gr_price_fcr_cap").value) || 0,
    fcr_energy_eur_per_kwh: parseFloat($("gr_price_fcr_energy").value) || 0,
    expected_fcr_throughput_w: parseFloat($("gr_price_fcr_tp").value) || 0,
    mfrr_capacity_eur_per_kw_h: parseFloat($("gr_price_mfrr_cap").value) || 0,
    mfrr_energy_eur_per_kwh: parseFloat($("gr_price_mfrr_energy").value) || 0,
    fast_tick_ms: +$("gr_fast_tick").value || 1000,
    fcr_hysteresis_hz: parseFloat($("gr_hysteresis").value) || 0,
    fcr_dither_w: +$("gr_dither").value || 0,
  }, msgId, "settings saved");
}

function wireGridRewards() {
  if (!$("gr_save_cfg")) return;
  $("gr_save_cfg").addEventListener("click", () => grSaveSettings("gr_cfg_msg"));
  $("gr_save_fast").addEventListener("click", () => grSaveSettings("gr_fast_msg"));
  $("gr_bench_btn").addEventListener("click", async () => {
    msg("gr_fast_msg", "measuring…");
    const r = await call("/api/v1/cmd", { cmd: "gridrewards_benchmark", args: { samples: 8 } });
    const j = r.j || {};
    if (!r.ok || j.ok === false) { msg("gr_fast_msg", "failed: " + (j.error || ("HTTP " + r.status)), "warn"); return; }
    try {
      const b = JSON.parse(j.result);
      msg("gr_fast_msg", "median " + b.median_ms + " ms · p95 " + b.p95_ms + " ms · max " + b.max_ms + " ms — " + b.verdict, "");
    } catch (e) { msg("gr_fast_msg", j.result || "done", ""); }
    loadGridRewards();
  });
  $("gr_pq_start").addEventListener("click", () => {
    const shape = $("gr_pq_shape").value;
    const delta = parseFloat($("gr_pq_delta").value) || -0.4;
    const period = +$("gr_pq_period").value || 20;
    let waveform;
    if (shape === "sine") waveform = { waveform: "sine", center_hz: 50.0, amplitude_hz: Math.abs(delta), period_secs: period };
    else if (shape === "ramp") waveform = { waveform: "ramp", start_hz: 50.0, end_hz: 50.0 + delta, duration_secs: period };
    else waveform = { waveform: "step", base_hz: 50.0, step_hz: delta, period_secs: period, duty_percent: 50 };
    grCmd("gridrewards_prequal_start", {
      kind: $("gr_pq_kind").value,
      max_power_w: +$("gr_pq_power").value || 2000,
      duration_secs: +$("gr_pq_duration").value || 120,
      dry_run: $("gr_pq_dry").checked,
      waveform,
    }, "gr_pq_msg");
  });
  $("gr_pq_stop").addEventListener("click", () => grCmd("gridrewards_prequal_stop", {}, "gr_pq_msg"));
  $("gr_up_save").addEventListener("click", () => grCmd("gridrewards_configure", {
    uplink_enabled: $("gr_up_enabled").checked,
    uplink_url: $("gr_up_url").value,
    uplink_bearer_token: $("gr_up_token").value || "********",
    uplink_interval_secs: +$("gr_up_interval").value || 60,
    uplink_send_on_complete: $("gr_up_on_complete").checked,
    uplink_tls_insecure: $("gr_up_insecure").checked,
  }, "gr_up_msg", "uplink saved"));
  $("gr_up_test").addEventListener("click", () => grCmd("gridrewards_uplink_test", {}, "gr_up_msg", "test delivered (HTTP 2xx)"));
  $("gr_pause_btn").addEventListener("click", () => {
    const paused = !(GR_SNAP && GR_SNAP.status && GR_SNAP.status.paused);
    grCmd(paused ? "gridrewards_pause" : "gridrewards_resume", {}, "gr_status_msg");
  });
  $("gr_add_task").addEventListener("click", () => {
    const kind = $("gr_kind").value;
    const minutes = +$("gr_task_minutes").value || 15;
    const ramp = +$("gr_task_ramp").value || 0;
    const body = {
      id: "gr-" + kind.replace(/_/g, "-") + "-" + Math.floor(Date.now() / 1000),
      kind,
      max_power_w: +$("gr_task_power").value || 0,
      minutes,
      soc_preparation: $("gr_task_prep").checked,
      dry_run: $("gr_task_dry").checked,
    };
    if (kind === "fcr-d-complex" && +$("gr_task_down_power").value > 0) body.down_power_w = +$("gr_task_down_power").value;
    if ($("gr_task_start").value) {
      const ts = Math.floor(new Date($("gr_task_start").value).getTime() / 1000);
      body.start_time = ts;
      if (kind.startsWith("mfrr")) body.activation_time = ts;
    }
    if (kind.startsWith("mfrr") && ramp > 0) {
      body.ramp_up_duration_sec = ramp;
      body.ramp_down_duration_sec = ramp;
    }
    grCmd("gridrewards_task_add", body, "gr_task_msg");
  });
  $("gr_clear_finished").addEventListener("click", () => grCmd("gridrewards_clear_finished", {}, "gr_list_msg"));
}
// [/gridrewards]

wireBridgeSettings();
wireDriverSettings();
wireEv();
wireGridRewards(); // [gridrewards]
try { setAdv(localStorage.getItem("emaldo_adv") === "1"); } catch (e) {}
boot();
