"use strict";

const $ = (s) => document.querySelector(s);
const esc = (s) => String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);

const state = {
  cfg: null,
  preset: 86400000, // ms, or null when a custom range is active
  from: 0, to: 0,
  series: null, summary: null, live: null,
  hidden: new Set(),
  charts: {},
  refreshTimer: null,
};

// --------------------------------------------------------------- utils

function store(k, v) { try { if (v === undefined) return localStorage.getItem(k); localStorage.setItem(k, v); } catch { return null; } }

async function api(path) {
  const r = await fetch(path, { cache: "no-store" });
  if (!r.ok) throw new Error(`${path}: ${r.status} ${await r.text()}`);
  return r.json();
}

function css(name) { return getComputedStyle(document.documentElement).getPropertyValue(name).trim(); }

function fmtDur(ms, parts = 2) {
  if (ms == null) return "–";
  if (ms < 1000) return ms <= 0 ? "0s" : `${Math.round(ms)}ms`;
  let s = Math.round(ms / 1000);
  const units = [["d", 86400], ["h", 3600], ["m", 60], ["s", 1]];
  const vals = units.map(([u, n]) => { const v = Math.floor(s / n); s -= v * n; return [v, u]; });
  const first = vals.findIndex(([v]) => v > 0);
  const out = vals.slice(first, first + parts);
  while (out.length > 1 && out[out.length - 1][0] === 0) out.pop();
  return out.map(([v, u]) => `${v}${u}`).join(" ");
}

// Never rounds up to a misleading 100%: 99.9996% with real downtime shows as 99.999%.
function fmtPct(v) {
  if (v == null) return "–";
  if (v >= 100) return "100%";
  const d = v >= 99.9 ? 3 : v >= 99 ? 2 : 1;
  const f = 10 ** d;
  return `${(Math.floor(v * f) / f).toFixed(d)}%`;
}

const fmtMs = (v) => (v == null ? "–" : v < 10 ? v.toFixed(2) : v < 100 ? v.toFixed(1) : Math.round(v).toString());

const dtf = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "medium" });
const fmtTime = (ms) => dtf.format(new Date(ms));

function toLocalInput(ms) {
  const d = new Date(ms - new Date(ms).getTimezoneOffset() * 60000);
  return d.toISOString().slice(0, 16);
}

// -------------------------------------------------------------- series

// Colour follows the provider (label) in a fixed order; the address family
// is a second channel (IPv6 = dashed), so identity never rests on colour alone.
function seriesStyles() {
  const labels = [];
  return state.cfg.targets.map((t) => {
    if (!labels.includes(t.label)) labels.push(t.label);
    const slot = (labels.indexOf(t.label) % 8) + 1;
    return { ...t, color: css(`--s${slot}`), dash: t.family === 6 ? [6, 4] : undefined, name: `${t.label} · IPv${t.family}` };
  });
}

function renderSeriesLegend(styles) {
  const el = $("#series-legend");
  el.innerHTML = "";
  styles.forEach((s, i) => {
    const b = document.createElement("button");
    b.type = "button";
    b.setAttribute("aria-pressed", String(!state.hidden.has(s.id)));
    b.title = `${s.address} – click to show/hide`;
    b.innerHTML = `<i class="line-sw${s.family === 6 ? " dashed" : ""}" style="border-color:${s.color}"></i>${esc(s.name)}`;
    b.onclick = () => {
      state.hidden.has(s.id) ? state.hidden.delete(s.id) : state.hidden.add(s.id);
      b.setAttribute("aria-pressed", String(!state.hidden.has(s.id)));
      for (const k of ["rtt", "loss"]) state.charts[k]?.setSeries(i + 1, { show: !state.hidden.has(s.id) });
    };
    el.appendChild(b);
  });
}

// --------------------------------------------------------------- charts

const tip = $("#tip");
let hoverChart = null;

function tooltipPlugin(render) {
  return {
    hooks: {
      init: (u) => {
        u.over.addEventListener("mouseenter", () => { hoverChart = u; });
        u.over.addEventListener("mouseleave", () => { hoverChart = null; tip.hidden = true; });
      },
      setCursor: (u) => {
        if (hoverChart !== u) return;
        const i = u.cursor.idx;
        if (i == null || u.cursor.left < 0) { tip.hidden = true; return; }
        tip.innerHTML = render(i);
        tip.hidden = false;
        const r = u.over.getBoundingClientRect();
        let x = r.left + u.cursor.left + 14, y = r.top + u.cursor.top + 14;
        const w = tip.offsetWidth, h = tip.offsetHeight;
        if (x + w > window.innerWidth - 8) x = r.left + u.cursor.left - w - 14;
        if (y + h > window.innerHeight - 8) y = r.top + u.cursor.top - h - 14;
        tip.style.left = `${Math.max(8, x)}px`;
        tip.style.top = `${Math.max(8, y)}px`;
      },
    },
  };
}

function bucketLabel(i) {
  const s = state.series;
  const t = s.t[i];
  return s.step > 60000 || s.step >= 2 * state.cfg.intervalMs
    ? `${fmtTime(t)} – ${fmtTime(Math.min(t + s.step, Date.now()))}`
    : fmtTime(t);
}

function bucketColor(i) {
  const s = state.series;
  const covered = s.up[i] + s.degraded[i] + s.down[i];
  if (s.down[i] > 0) return css("--critical");
  if (covered <= 0 || s.unknown[i] >= 0.5) return css("--unknown");
  if (s.degraded[i] / covered >= 0.1) return css("--warning");
  return css("--good");
}

function baseOpts(el, height, yAxis, extra = {}) {
  const axisStroke = css("--muted"), grid = css("--grid");
  return {
    width: Math.max(280, el.clientWidth),
    height,
    legend: { show: false },
    cursor: {
      sync: { key: "pw" },
      drag: { x: true, y: false, setScale: false },
      points: { size: 8, width: 2 },
    },
    scales: { x: { time: true, range: () => [state.from / 1000, state.to / 1000] } },
    axes: [
      { stroke: axisStroke, grid: { stroke: grid, width: 1 }, ticks: { stroke: grid, width: 1 }, font: "12px system-ui, sans-serif" },
      { stroke: axisStroke, grid: { stroke: grid, width: 1 }, ticks: { show: false }, size: 56, font: "12px system-ui, sans-serif", ...yAxis },
    ],
    hooks: {
      setSelect: [(u) => {
        if (u.select.width < 4) return;
        const a = u.posToVal(u.select.left, "x") * 1000, b = u.posToVal(u.select.left + u.select.width, "x") * 1000;
        u.setSelect({ width: 0 }, false);
        setCustom(Math.round(a), Math.round(b));
      }],
    },
    ...extra,
  };
}

function buildCharts() {
  for (const c of Object.values(state.charts)) c.destroy();
  state.charts = {};
  const s = state.series;
  if (!s) return;
  const t = s.t.map((v) => v / 1000);
  const styles = seriesStyles();
  renderSeriesLegend(styles);

  // Connectivity strip: one coloured run per bucket, merged into runs.
  const elS = $("#c-status");
  elS.innerHTML = "";
  state.charts.status = new uPlot(
    baseOpts(elS, 90, { values: () => [], grid: { show: false } }, {
      scales: { x: { time: true, range: () => [state.from / 1000, state.to / 1000] }, y: { range: [0, 1] } },
      series: [{}, { stroke: "transparent", points: { show: false } }],
      plugins: [tooltipPlugin((i) => {
        const row = (cls, label, f) => `<div class="row"><span><i class="sw ${cls}"></i>${label}</span><span>${fmtDur(f * s.step, 2)}</span></div>`;
        return `<div class="t">${bucketLabel(i)}</div>` +
          row("up", "Up", s.up[i]) + row("degraded", "Partial loss", s.degraded[i]) +
          row("down", "Down", s.down[i]) + row("unknown", "Not monitored", s.unknown[i]);
      })],
      hooks: {
        ...baseOpts(elS, 0, {}).hooks,
        draw: [(u) => {
          const ctx = u.ctx, top = u.bbox.top, h = u.bbox.height;
          ctx.save();
          let runStart = 0, runColor = null;
          const flush = (end) => {
            if (runColor == null) return;
            const x0 = Math.round(u.valToPos(t[runStart], "x", true));
            const x1 = Math.round(u.valToPos(end, "x", true));
            ctx.fillStyle = runColor;
            ctx.fillRect(x0, top, Math.max(1, x1 - x0), h);
          };
          for (let i = 0; i < t.length; i++) {
            const c = bucketColor(i);
            if (c !== runColor) { flush(t[i]); runStart = i; runColor = c; }
          }
          flush(Math.min(t[t.length - 1] + s.step / 1000, state.to / 1000));
          ctx.restore();
        }],
      },
    }),
    [t, t.map(() => 0.5)],
    elS,
  );

  const lineSeries = styles.map((st) => ({
    label: st.name, stroke: st.color, width: 2, dash: st.dash, spanGaps: false,
    points: { show: false }, show: !state.hidden.has(st.id),
  }));
  const lineTip = (key, unit) => tooltipPlugin((i) => {
    const rows = styles.map((st, k) => {
      if (state.hidden.has(st.id)) return "";
      const v = s.targets[k][key][i];
      const val = v == null ? "–" : key === "rtt" ? `${fmtMs(v)} ms` : `${v.toFixed(v > 0 && v < 1 ? 2 : 0)} %`;
      return `<div class="row"><span><i class="line-sw${st.family === 6 ? " dashed" : ""}" style="border-color:${st.color}"></i>${esc(st.name)}</span><span>${val}</span></div>`;
    }).join("");
    return `<div class="t">${bucketLabel(i)}</div>${rows}`;
  });

  const elR = $("#c-rtt");
  elR.innerHTML = "";
  state.charts.rtt = new uPlot(
    baseOpts(elR, 240, { values: (u, v) => v.map((x) => `${x}`) }, {
      scales: { x: { time: true, range: () => [state.from / 1000, state.to / 1000] }, y: { range: (u, min, max) => [0, max > 0 ? max * 1.1 : 10] } },
      series: [{}, ...lineSeries],
      plugins: [lineTip("rtt")],
    }),
    [t, ...s.targets.map((x) => x.rtt)],
    elR,
  );

  const elL = $("#c-loss");
  elL.innerHTML = "";
  state.charts.loss = new uPlot(
    baseOpts(elL, 150, { values: (u, v) => v.map((x) => `${x}%`) }, {
      scales: { x: { time: true, range: () => [state.from / 1000, state.to / 1000] }, y: { range: [0, 100] } },
      series: [{}, ...lineSeries],
      plugins: [lineTip("loss")],
    }),
    [t, ...s.targets.map((x) => x.loss)],
    elL,
  );
}

let resizeT;
window.addEventListener("resize", () => {
  clearTimeout(resizeT);
  resizeT = setTimeout(() => {
    for (const [k, c] of Object.entries(state.charts)) {
      const el = { status: "#c-status", rtt: "#c-rtt", loss: "#c-loss" }[k];
      c.setSize({ width: Math.max(280, $(el).clientWidth), height: c.height });
    }
  }, 120);
});

// --------------------------------------------------------------- render

function renderSummary() {
  const s = state.summary;
  $("#s-uptime").textContent = fmtPct(s.uptimePct);
  $("#s-uptime-sub").textContent = s.coveredMs > 0
    ? `Monitored ${fmtDur(s.coveredMs)} of ${fmtDur(s.windowMs)}`
    : "No data in this period yet";
  $("#s-v4").textContent = fmtPct(s.uptimeIPv4Pct);
  $("#s-v6").textContent = s.uptimeIPv6Pct == null ? "n/a" : fmtPct(s.uptimeIPv6Pct);
  $("#s-down").textContent = fmtDur(s.downMs);
  $("#s-outages").textContent = `${s.outageCount} outage${s.outageCount === 1 ? "" : "s"}`;
  $("#s-longest").textContent = s.outageCount ? fmtDur(s.longestOutageMs) : "–";
  $("#s-unknown").textContent = fmtDur(s.unknownMs);
  renderTargets();
}

function renderTargets() {
  const s = state.summary;
  if (!s || !state.cfg) return;
  const live = new Map((state.live?.targets || []).map((t) => [t.id, t]));
  const stats = new Map(s.targets.map((t) => [t.id, t]));
  const styles = seriesStyles();
  $("#targets tbody").innerHTML = styles.map((t) => {
    const st = stats.get(t.id) || {};
    const lv = live.get(t.id);
    let now = "–", nowCls = "num";
    if (lv?.skipped) now = "no route";
    else if (lv?.ok) now = `${fmtMs(lv.rtt)} ms`;
    else if (lv) { now = lv.error || "lost"; nowCls += " bad"; }
    const loss = st.lossPct == null ? "–" : `${st.lossPct < 1 && st.lossPct > 0 ? st.lossPct.toFixed(2) : st.lossPct.toFixed(1)}%`;
    return `<tr>
      <td><i class="line-sw${t.family === 6 ? " dashed" : ""}" style="border-color:${t.color};margin-right:8px"></i>${esc(t.label)}<span class="tag">IPv${t.family}</span></td>
      <td>${esc(t.address)}</td>
      <td class="${nowCls}">${esc(now)}</td>
      <td class="num">${st.avgMs == null ? "–" : fmtMs(st.avgMs) + " ms"}</td>
      <td class="num">${st.minMs == null ? "–" : fmtMs(st.minMs) + " ms"}</td>
      <td class="num">${st.maxMs == null ? "–" : fmtMs(st.maxMs) + " ms"}</td>
      <td class="num">${loss}</td></tr>`;
  }).join("");
}

function renderOutages(list) {
  const tb = $("#outages tbody");
  if (!list.length) {
    tb.innerHTML = `<tr class="empty"><td colspan="4">No outages in this period</td></tr>`;
    return;
  }
  tb.innerHTML = list.map((o) => {
    const notes = [];
    if (o.ongoing) notes.push("Ongoing");
    if (!o.startKnown) notes.push("Already down when monitoring started");
    if (!o.ongoing && !o.endKnown) notes.push("Monitoring stopped during outage – end unknown");
    return `<tr><td>${fmtTime(o.start)}</td><td>${o.ongoing ? "–" : fmtTime(o.end)}</td>
      <td class="num">${fmtDur(o.end - o.start, 3)}</td><td>${esc(notes.join(" · "))}</td></tr>`;
  }).join("");
}

function renderLive() {
  const l = state.live;
  const pill = $("#pill");
  const labels = { up: "Online", degraded: "Online · partial loss", down: "Offline", unknown: "Unknown" };
  pill.className = `pill ${l.status}`;
  $("#pill-text").textContent = labels[l.status] || l.status;
  let since = "";
  if (l.round && l.since) {
    since = `${l.sinceKnown ? "since" : "since at least"} ${fmtTime(l.since)} (${fmtDur(Date.now() - l.since)})`;
    if (l.status !== "unknown") since += ` · ${l.ok}/${l.total} targets responding`;
  } else if (!l.round) {
    since = "Waiting for first check…";
  } else if (l.status === "unknown") {
    since = "The container has no network route – not counted";
  }
  $("#since").textContent = since;
  document.title = `${l.status === "down" ? "● Offline – " : ""}Pingwarden`;
  renderTargets();
}

function renderFooter() {
  const c = state.cfg;
  $("#method").textContent = `${c.methodDescription} every ${fmtDur(c.intervalMs)} · timeout ${fmtDur(c.timeoutMs)}`;
  $("#footer").textContent =
    `Pingwarden ${c.version} · online when at least ${c.upThreshold} target${c.upThreshold > 1 ? "s respond" : " responds"} · ` +
    `raw data kept ${c.rawRetentionDays} days, history ${c.historyRetentionDays ? c.historyRetentionDays + " days" : "forever"} · ` +
    `time not monitored is excluded from uptime`;
}

// ---------------------------------------------------------------- range

function currentRange() {
  if (state.preset) {
    state.to = Date.now();
    state.from = state.to - state.preset;
  }
  return [state.from, state.to];
}

function setPreset(ms) {
  state.preset = ms;
  store("pw.preset", String(ms));
  syncControls();
  load();
}

function setCustom(from, to) {
  if (!(to > from)) return;
  state.preset = null;
  state.from = from;
  state.to = Math.min(to, Date.now());
  syncControls();
  load();
}

function syncControls() {
  document.querySelectorAll("#presets button").forEach((b) => b.setAttribute("aria-pressed", String(Number(b.dataset.range) === state.preset)));
  const [from, to] = currentRange();
  $("#from").value = toLocalInput(from);
  $("#to").value = toLocalInput(to);
  $("#range-label").textContent = state.preset ? "" : `${fmtTime(from)} → ${fmtTime(to)}`;
}

// ----------------------------------------------------------------- load

let loading = false;
async function load() {
  if (loading) return;
  loading = true;
  try {
    const [from, to] = currentRange();
    const q = `from=${from}&to=${to}`;
    const pts = Math.min(1500, Math.max(120, Math.round($("#c-rtt").clientWidth / 2)));
    const [series, summary, outages] = await Promise.all([
      api(`api/series?${q}&points=${pts}`), api(`api/summary?${q}`), api(`api/outages?${q}`),
    ]);
    state.series = series;
    state.summary = summary;
    $("#csv").href = `api/outages?${q}&format=csv`;
    renderSummary();
    renderOutages(outages);
    buildCharts();
    if (state.preset) $("#from").value = toLocalInput(from), $("#to").value = toLocalInput(to);
  } catch (e) {
    console.error(e);
  } finally {
    loading = false;
    scheduleRefresh();
  }
}

function scheduleRefresh() {
  clearTimeout(state.refreshTimer);
  if (!state.preset) return;
  const step = state.series?.step || 10000;
  const every = Math.min(60000, Math.max(5000, step));
  state.refreshTimer = setTimeout(load, every);
}

async function liveLoop() {
  try {
    state.live = await api("api/status");
    renderLive();
  } catch {
    $("#pill").className = "pill unknown";
    $("#pill-text").textContent = "Pingwarden unreachable";
    $("#since").textContent = "";
  }
  setTimeout(liveLoop, Math.max(2000, state.cfg?.intervalMs || 2000));
}

// ---------------------------------------------------------------- theme

function applyTheme(mode) {
  if (mode === "auto") document.documentElement.removeAttribute("data-theme");
  else document.documentElement.setAttribute("data-theme", mode);
  $("#theme").textContent = { auto: "Theme: auto", light: "Theme: light", dark: "Theme: dark" }[mode];
  store("pw.theme", mode);
  buildCharts();
}
$("#theme").onclick = () => {
  const order = ["auto", "light", "dark"];
  applyTheme(order[(order.indexOf(store("pw.theme") || "auto") + 1) % 3]);
};
window.matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => buildCharts());

// ----------------------------------------------------------------- init

document.querySelectorAll("#presets button").forEach((b) => (b.onclick = () => setPreset(Number(b.dataset.range))));
$("#custom").addEventListener("submit", (e) => {
  e.preventDefault();
  setCustom(new Date($("#from").value).getTime(), new Date($("#to").value).getTime());
});

(async function init() {
  const saved = Number(store("pw.preset"));
  if (saved > 0) state.preset = saved;
  applyTheme(store("pw.theme") || "auto");
  for (;;) {
    try { state.cfg = await api("api/config"); break; } catch { await new Promise((r) => setTimeout(r, 3000)); }
  }
  renderFooter();
  syncControls();
  liveLoop();
  load();
})();
