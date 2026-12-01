// SPDX-License-Identifier: AGPL-3.0-only
// The gateway's ops page: polls /api/status and draws it. Read-only.
// Everything from the gateway (console and device names, log lines) goes
// into the page as text, never as markup.
"use strict";

const POLL_MS = 2000;
const RETRY_MS = 5000;
const TIMEOUT_MS = 4000;
const WINDOW_MS = 5 * 60 * 1000;

const ui = {
  data: null,
  fetchedAt: 0,   // performance.now() of the last answer
  lastOk: 0,      // Date.now() of the last answer
  failures: 0,
  metric: "kbps",
  level: "all",
};

// ---- DOM helpers ----

function h(tag, props, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v === null || v === undefined || v === false) continue;
    if (k === "class") el.className = v;
    else if (k === "text") el.textContent = v;
    else if (k === "on") for (const [ev, fn] of Object.entries(v)) el.addEventListener(ev, fn);
    else el.setAttribute(k, v);
  }
  for (const c of children.flat()) {
    if (c === null || c === undefined || c === false) continue;
    el.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return el;
}

const SVG = "http://www.w3.org/2000/svg";
function s(tag, attrs) {
  const el = document.createElementNS(SVG, tag);
  for (const [k, v] of Object.entries(attrs || {})) el.setAttribute(k, v);
  return el;
}

// Lucide icons (ISC licence), drawn in currentColor.
const ICONS = {
  server: [["rect", { width: 20, height: 8, x: 2, y: 2, rx: 2 }], ["rect", { width: 20, height: 8, x: 2, y: 14, rx: 2 }], ["path", { d: "M6 6h.01M6 18h.01" }]],
  cpu: [["rect", { x: 4, y: 4, width: 16, height: 16, rx: 2 }], ["rect", { x: 8, y: 8, width: 8, height: 8, rx: 1 }], ["path", { d: "M12 20v2M12 2v2M17 20v2M17 2v2M2 12h2M2 17h2M2 7h2M20 12h2M20 17h2M20 7h2M7 20v2M7 2v2" }]],
  memory: [["rect", { x: 2, y: 6, width: 20, height: 10, rx: 2 }], ["path", { d: "M12 12v-2M12 18v-2M16 12v-2M16 18v-2M2 11h1.5M20 18v-2M20.5 11H22M4 18v-2M8 12v-2M8 18v-2" }]],
  thermometer: [["path", { d: "M14 4v10.54a4 4 0 1 1-4 0V4a2 2 0 0 1 4 0Z" }]],
  disk: [["path", { d: "M2.212 11.577a2 2 0 0 0-.212.896V18a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-5.527a2 2 0 0 0-.212-.896L18.55 5.11A2 2 0 0 0 16.76 4H7.24a2 2 0 0 0-1.79 1.11zM21.946 12.013H2.054M6 16h.01M10 16h.01" }]],
  ethernet: [["path", { d: "M19 17a2 2 0 0 0-1.765 1.059l-.47.882A2 2 0 0 1 15 20H9a2 2 0 0 1-1.765-1.059l-.47-.882A2 2 0 0 0 5 17H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h16a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2zM6 8v1M10 8v1M14 8v1M18 8v1" }]],
  wifi: [["path", { d: "M12 20h.01M2 8.82a15 15 0 0 1 20 0M5 12.859a10 10 0 0 1 14 0M8.5 16.429a5 5 0 0 1 7 0" }]],
  clock: [["circle", { cx: 12, cy: 12, r: 10 }], ["path", { d: "M12 6v6l4 2" }]],
  gamepad: [["path", { d: "M6 11h4M8 9v4M15 12h.01M18 10h.01" }], ["path", { d: "M17.32 5H6.68a4 4 0 0 0-3.978 3.59c-.006.052-.01.101-.017.152C2.604 9.416 2 14.456 2 16a3 3 0 0 0 3 3c1 0 1.5-.5 2-1l1.414-1.414A2 2 0 0 1 9.828 16h4.344a2 2 0 0 1 1.414.586L17 18c.5.5 1 1 2 1a3 3 0 0 0 3-3c0-1.545-.604-6.584-.685-7.258-.007-.05-.011-.1-.017-.151A4 4 0 0 0 17.32 5z" }]],
  ok: [["circle", { cx: 12, cy: 12, r: 10 }], ["path", { d: "m16 9-5.5 5.5L8 12" }]],
  check: [["path", { d: "M20 6 9 17l-5-5" }]],
  warn: [["path", { d: "m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3M12 9v4M12 17h.01" }]],
  error: [["circle", { cx: 12, cy: 12, r: 10 }], ["path", { d: "m15 9-6 6M9 9l6 6" }]],
  info: [["circle", { cx: 12, cy: 12, r: 10 }], ["path", { d: "M12 16v-4M12 8h.01" }]],
};

function icon(name, cls) {
  const svg = s("svg", {
    viewBox: "0 0 24 24", fill: "none", stroke: "currentColor", "stroke-width": 2,
    "stroke-linecap": "round", "stroke-linejoin": "round", "aria-hidden": "true",
  });
  if (cls) svg.setAttribute("class", cls);
  for (const [tag, attrs] of ICONS[name]) svg.append(s(tag, attrs));
  return svg;
}

// ---- Words and numbers ----

const pad2 = (n) => String(n).padStart(2, "0");
function hhmm(ms) { const d = new Date(ms); return `${pad2(d.getHours())}:${pad2(d.getMinutes())}`; }
function hhmmss(ms) { const d = new Date(ms); return `${hhmm(ms)}:${pad2(d.getSeconds())}`; }
function mmdd(ms) { const d = new Date(ms); return `${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}`; }
function sameDay(a, b) { return new Date(a).toDateString() === new Date(b).toDateString(); }
function dayLabel(ms) {
  const now = Date.now();
  if (sameDay(ms, now)) return "今天";
  if (sameDay(ms, now - 86400000)) return "昨天";
  return mmdd(ms);
}
function when(ms) { return sameDay(ms, Date.now()) ? hhmm(ms) : `${mmdd(ms)} ${hhmm(ms)}`; }
function duration(secs) {
  const m = Math.floor(secs / 60);
  if (m < 1) return `${Math.max(0, Math.floor(secs))} 秒`;
  if (m < 60) return `${m} 分钟`;
  const hrs = Math.floor(m / 60);
  return m % 60 ? `${hrs} 小时 ${m % 60} 分钟` : `${hrs} 小时`;
}
function uptime(secs) {
  const d = Math.floor(secs / 86400), hrs = Math.floor((secs % 86400) / 3600);
  if (d > 0) return hrs ? `${d} 天 ${hrs} 小时` : `${d} 天`;
  if (hrs > 0) return `${hrs} 小时 ${Math.floor((secs % 3600) / 60)} 分钟`;
  return duration(secs);
}
function bytes(b) {
  const gb = b / 2 ** 30;
  if (gb >= 10) return `${gb.toFixed(0)} GB`;
  if (gb >= 1) return `${gb.toFixed(1)} GB`;
  return `${(b / 2 ** 20).toFixed(0)} MB`;
}
function mbps(kbps) {
  if (kbps === null || kbps === undefined) return "--";
  const m = kbps / 1000;
  return m >= 10 ? `${m.toFixed(0)} Mbit/s` : m >= 0.1 ? `${m.toFixed(1)} Mbit/s` : `${Math.round(kbps)} kbit/s`;
}
function num(v, digits = 1) { return v === null || v === undefined ? "--" : Number(v).toFixed(digits); }
function countdown(secs) {
  secs = Math.max(0, Math.round(secs));
  const m = Math.floor(secs / 60);
  return m >= 60 ? `${Math.floor(m / 60)}:${pad2(m % 60)}:${pad2(secs % 60)}` : `${pad2(m)}:${pad2(secs % 60)}`;
}
// Seconds since the last answer, to keep countdowns moving between polls.
function since() { return (performance.now() - ui.fetchedAt) / 1000; }

const LEVEL_ICON = { ok: "ok", warn: "warn", error: "error" };

// ---- Top bar, lost banner, footer ----

function renderLive() {
  const live = document.getElementById("live");
  const text = document.getElementById("live-text");
  const lost = ui.failures >= 2;
  live.className = "live" + (lost ? " lost" : ui.data ? "" : " wait");
  text.textContent = lost ? "连不上网关，正在重连" : ui.data ? `实时 · ${hhmmss(ui.lastOk)}` : "正在连接…";
  const banner = document.getElementById("lost");
  banner.hidden = !lost;
  if (lost) {
    banner.replaceChildren(
      icon("warn"),
      h("div", {
        text: ui.data
          ? `和网关的连接断了，下面停在 ${hhmmss(ui.lastOk)} 的数据，每 5 秒重试一次。网关进程可能停了，或者这台设备离开了家里的局域网和 Tailscale。`
          : "连不上网关，每 5 秒重试一次。网关进程可能停了，或者这台设备不在家里的局域网和 Tailscale 里。",
      }),
    );
  }
}

function renderTop(d) {
  const g = d.gateway;
  document.title = `${g.name} · 网关运维`;
  document.getElementById("gw-name").textContent = g.name;
  const logo = document.getElementById("logo");
  if (!logo.firstChild) logo.append(icon("server"));
  const meta = [`版本 ${g.version}`, g.lan_addr, g.tailnet_addr].filter(Boolean).join(" · ");
  document.getElementById("gw-meta").textContent = meta;
  document.getElementById("foot-meta").replaceChildren(
    h("div", { class: "narrow-only", text: meta }),
    h("div", { text: `网关 ID ${g.id} · 配置 ${g.config || "没有配置文件，用的默认值"}` }),
  );
}

// ---- Overall health ----

function renderHealth(d) {
  const hl = d.health;
  const streaming = d.sessions.filter((x) => x.attached).length;
  const kept = d.sessions.length - streaming;
  const total = hl.ok + hl.warn + hl.error;
  const checked = hl.checked_ms !== null && hl.checked_ms !== undefined;
  const word = !checked ? "正在检查" : { ok: "运行正常", warn: "需要注意", error: "有问题" }[hl.level];
  const cls = checked ? hl.level : "wait";

  let line = "";
  if (checked) {
    if (hl.warn + hl.error === 0) line = `${total} 项检查都正常。`;
    else {
      line = `${total} 项检查里 ${hl.ok} 项正常`;
      if (hl.warn) line += `，${hl.warn} 项需要注意`;
      if (hl.error) line += `，${hl.error} 项有问题`;
      line += "，建议写在下面的「健康检查」里。";
    }
  }
  line += streaming ? `正在转发 ${streaming} 路串流` : "现在没有串流";
  line += kept ? `，保留着 ${kept} 个会话。` : "。";

  const bar = h("div", { class: "bar", role: "img", "aria-label": `正常 ${hl.ok}，需要注意 ${hl.warn}，有问题 ${hl.error}` });
  for (const k of ["ok", "warn", "error"]) {
    if (hl[k] > 0) {
      // Through the style object: the page's CSP has no inline styles.
      const seg = h("span", { class: k });
      seg.style.flexGrow = String(hl[k]);
      bar.append(seg);
    }
  }
  if (!bar.firstChild) bar.append(h("span", { class: "none" }));

  document.getElementById("health").replaceChildren(
    h("div", { class: "hero" },
      h("div", { class: "label", text: "整体健康度" }),
      h("div", { class: `verdict ${cls}` }, checked ? icon(LEVEL_ICON[hl.level]) : icon("clock"), word),
      h("p", { text: line }),
    ),
    h("div", { class: "health-bar" },
      bar,
      h("div", { class: "legend caption" },
        ...[["ok", "正常"], ["warn", "需要注意"], ["error", "有问题"]].map(([k, t]) =>
          h("span", { class: "legend-item" }, h("span", { class: `sw ${k}` }), `${t} ${hl[k]}`)),
      ),
    ),
  );
}

// ---- Resources ----

function stat(iconName, kind, value, sub) {
  return h("div", { class: "stat" },
    h("div", { class: "kind caption" }, icon(iconName), kind),
    h("div", { class: "big", text: value }),
    h("div", { class: "caption", text: sub }),
  );
}

function renderResources(d) {
  const r = d.resources, g = d.gateway;
  const cpu = r.cpu;
  const mem = r.memory;
  const net = r.net;
  document.getElementById("resources").replaceChildren(
    stat("cpu", "CPU", cpu.percent === null ? "--" : `${Math.round(cpu.percent)}%`,
      [`${cpu.cores} 核`, cpu.load !== null ? `负载 ${cpu.load.toFixed(2)}` : null].filter(Boolean).join(" · ")),
    stat("memory", "内存", mem ? `${bytes(mem.total - mem.available)} / ${bytes(mem.total)}` : "--",
      mem && mem.gateway ? `网关进程 ${bytes(mem.gateway)}` : "读不到"),
    stat("thermometer", "温度", r.temperature === null ? "--" : `${Math.round(r.temperature)} °C`,
      r.temperature === null ? "这台机器读不到 CPU 温度" : "CPU · 80 °C 以上会降频"),
    stat("disk", "磁盘", r.disk ? `${bytes(r.disk.free)} 可用` : "--",
      r.disk ? `数据目录所在分区，共 ${bytes(r.disk.total)}` : "读不到数据目录"),
    stat(net && net.wireless ? "wifi" : "ethernet",
      net ? `网络 · ${net.iface} ${net.wireless ? "无线" : "有线"}` : "网络",
      net ? mbps(net.tx_kbps) : "--",
      net ? `发出 · 收到 ${mbps(net.rx_kbps)}` : "没有默认路由"),
    stat("clock", "运行时长", uptime(g.uptime_s), `${when(g.started_ms)} 启动`),
  );
}

// ---- Sessions ----

const METRICS = {
  kbps: { tab: "码率" },
  loss: { tab: "丢包" },
  rtt: { tab: "往返" },
  fps: { tab: "帧率" },
};

function niceCeil(v) {
  if (!(v > 0)) return 1;
  const p = 10 ** Math.floor(Math.log10(v));
  for (const m of [1, 2, 2.5, 3, 4, 5, 6, 8, 10]) if (v <= m * p) return m * p;
  return 10 * p;
}

// The series to draw: [primary, secondary or null], the top of the scale
// and how its labels read.
function series(hist, metric) {
  const max = (arr) => arr.reduce((m, v) => (v !== null && v > m ? v : m), 0);
  switch (metric) {
    case "loss": {
      const a = hist.loss;
      const top = Math.max(10, niceCeil(max(a) * 1.2));
      return { a, b: null, top, fmt: (v, t) => (t ? `${v}%` : `${v}%`), names: ["丢包率"] };
    }
    case "rtt": {
      const a = hist.rtt_ms;
      const top = Math.max(100, niceCeil(max(a) * 1.2));
      return { a, b: null, top, fmt: (v, t) => (t ? `${v} ms` : `${v}`), names: ["往返时间"] };
    }
    case "fps": {
      const a = hist.fps_out, b = hist.fps_in;
      const top = Math.max(60, niceCeil(Math.max(max(a), max(b))));
      return { a, b, top, fmt: (v, t) => (t ? `${v} fps` : `${v}`), names: ["发给客户端", "从 PS5 收到"] };
    }
    default: {
      const a = hist.kbps.map((v) => v / 1000);
      const b = hist.estimate_kbps.map((v) => (v === null ? null : v / 1000));
      const top = Math.max(5, niceCeil(Math.max(max(a), max(b)) * 1.15));
      return { a, b, top, fmt: (v, t) => (t ? `${v} Mbit/s` : `${v}`), names: ["码率", "带宽估计"] };
    }
  }
}

function chart(sess) {
  const hist = sess.history;
  const n = hist.t.length;
  const tabs = h("div", { class: "tabs", role: "group", "aria-label": "曲线" },
    ...Object.entries(METRICS).map(([k, m]) => h("button", {
      type: "button", "aria-pressed": String(ui.metric === k), text: m.tab,
      on: { click: () => { ui.metric = k; renderSessions(ui.data); } },
    })));
  const ser = series(hist, ui.metric);
  const legend = h("div", { class: "chart-legend caption" },
    h("span", { class: "legend-item" }, h("span", { class: "mark line" }), ser.names[0]),
    ser.b ? h("span", { class: "legend-item" }, h("span", { class: "mark dash" }), ser.names[1]) : null,
    h("span", { class: "legend-item" }, h("span", { class: "mark box" }), "客户端断开"),
    h("span", { text: "最近 5 分钟" }),
  );
  const head = h("div", { class: "chart-head" }, tabs, legend);
  if (n < 2) {
    return h("div", { class: "chart" }, head, h("div", { class: "chart-empty caption", text: "数据还不够画曲线，过几秒再看" }));
  }

  const W = 1000, H = 200;
  const end = hist.t[n - 1], start = end - WINDOW_MS;
  const x = (t) => ((t - start) / WINDOW_MS) * W;
  const y = (v) => H - (Math.min(v, ser.top) / ser.top) * H;
  const svg = s("svg", { viewBox: `0 0 ${W} ${H}`, preserveAspectRatio: "none", role: "img", "aria-label": `最近 5 分钟的${ser.names[0]}` });
  for (const f of [0, 0.5]) {
    svg.append(s("line", { x1: 0, x2: W, y1: H * f + 0.5, y2: H * f + 0.5, stroke: "#222931", "stroke-dasharray": "4 4", "vector-effect": "non-scaling-stroke" }));
  }
  svg.append(s("line", { x1: 0, x2: W, y1: H - 0.5, y2: H - 0.5, stroke: "#2a3442", "vector-effect": "non-scaling-stroke" }));
  // Stretches with nobody attached.
  for (let i = 0; i < n; ) {
    if (hist.on[i]) { i++; continue; }
    let j = i;
    while (j + 1 < n && !hist.on[j + 1]) j++;
    const x0 = x(hist.t[i] - 500), x1 = x(hist.t[j] + 500);
    svg.append(s("rect", { x: Math.max(0, x0), y: 0, width: Math.max(2, x1 - x0), height: H, fill: "#2a2214" }));
    i = j + 1;
  }
  // Lines, broken where nobody was attached or there's no reading.
  const runs = (vals) => {
    const out = [];
    let cur = [];
    for (let i = 0; i < n; i++) {
      const v = vals[i];
      if (!hist.on[i] || v === null || v === undefined) { if (cur.length) out.push(cur); cur = []; continue; }
      cur.push([x(hist.t[i]), y(v)]);
    }
    if (cur.length) out.push(cur);
    return out;
  };
  const pts = (run) => run.map(([px, py]) => `${px.toFixed(1)},${py.toFixed(1)}`).join(" ");
  for (const run of runs(ser.a)) {
    if (run.length > 1) {
      svg.append(s("polygon", { points: `${run[0][0].toFixed(1)},${H} ${pts(run)} ${run[run.length - 1][0].toFixed(1)},${H}`, fill: "#80aeff", "fill-opacity": "0.12" }));
    }
  }
  if (ser.b) {
    for (const run of runs(ser.b)) {
      svg.append(s("polyline", { points: pts(run), fill: "none", stroke: "#a3acb8", "stroke-width": 1.5, "stroke-dasharray": "5 4", "vector-effect": "non-scaling-stroke" }));
    }
  }
  for (const run of runs(ser.a)) {
    svg.append(s("polyline", { points: pts(run), fill: "none", stroke: "#80aeff", "stroke-width": 2, "stroke-linejoin": "round", "vector-effect": "non-scaling-stroke" }));
  }

  const yAxis = h("div", { class: "y-axis caption" },
    h("span", { text: ser.fmt(ser.top, true) }), h("span", { text: ser.fmt(ser.top / 2, false) }), h("span", { text: "0" }));
  const xAxis = h("div", { class: "x-axis caption" },
    ...[0, 1, 2, 3, 4, 5].map((k) => h("span", { class: k === 0 || k === 5 ? null : "mid", text: hhmm(start + k * 60000) })));
  return h("div", { class: "chart" }, head,
    h("div", { class: "plot-row" }, yAxis, h("div", { class: "plot" }, svg, xAxis)));
}

// The last time the client was away and came back, within the history.
function awayNote(sess) {
  const hist = sess.history;
  const n = hist.t.length;
  let last = null;
  for (let i = 1; i < n; i++) {
    if (hist.on[i] || !hist.on[i - 1]) continue;
    let j = i;
    while (j + 1 < n && !hist.on[j + 1]) j++;
    if (j + 1 < n) last = [hist.t[i], hist.t[j + 1]];
    i = j;
  }
  if (!last) return n >= 2 ? "这段时间一直连着。" : "";
  const secs = Math.round((last[1] - last[0]) / 1000);
  return `${hhmmss(last[0])} 到 ${hhmmss(last[1])} ${sess.device} 断开了 ${secs} 秒，网关一直保留着会话，接上后没有重新登录 PS5。`;
}

function mini(label, value) {
  return h("div", {}, h("div", { class: "caption", text: label }), h("div", { class: "v", text: value }));
}

function streamingBlock(sess, now) {
  const l = sess.live;
  const started = sess.started_ms;
  const chip = sess.profile
    ? h("span", { class: "chip ok", text: `串流中 · ${duration((now - started) / 1000)}` })
    : h("span", { class: "chip warn", text: "正在连接 PS5" });
  const meta = [sess.profile && sess.profile.text, sess.path_text, started && `${hhmm(started)} 开始`].filter(Boolean).join(" · ");
  const v = (f) => (l ? f(l) : "--");
  const note = awayNote(sess);
  return h("div", { class: "session" },
    h("div", { class: "s-head" },
      h("div", { class: "tile" }, icon("gamepad")),
      h("div", { class: "s-text" },
        h("div", { class: "title-row" }, h("span", { class: "strong", text: `${sess.console} → ${sess.device}` }), chip),
        h("div", { class: "caption", text: meta }),
      ),
    ),
    h("div", { class: "mini" },
      mini("帧率（进 / 出）", v((x) => `${num(x.fps_in)} / ${num(x.fps_out)}`)),
      mini("码率", v((x) => mbps(x.kbps))),
      mini("带宽估计", v((x) => mbps(x.estimate_kbps))),
      mini("丢包", v((x) => `${num(x.loss)}%`)),
      mini("往返", v((x) => (x.rtt_ms === null ? "--" : `${Math.round(x.rtt_ms)} ms`))),
      mini("FEC 冗余", v((x) => `${Math.round(x.parity)}%`)),
      mini("补发", v((x) => `${x.repairs} 次（跳过 ${x.repairs_skipped}）`)),
      mini("丢帧", v((x) => String(x.dropped))),
      mini("送出耗时", v((x) => `${Math.round(x.send_avg_ms)} ms（最高 ${Math.round(x.send_max_ms)}）`)),
      mini("降档建议", v((x) => `${x.suggestions} 次`)),
    ),
    chart(sess),
    note ? h("div", { class: "caption", text: note }) : null,
  );
}

function keptRow(sess) {
  const played = sess.kept_since_ms && sess.started_ms ? (sess.kept_since_ms - sess.started_ms) / 1000 : 0;
  const left = h("div", { class: "big num", "data-left": sess.kept_left_s ?? 0, text: countdown(sess.kept_left_s ?? 0) });
  return h("div", { class: "kept" },
    h("div", { class: "tile accent" }, icon("clock")),
    h("div", { class: "s-text" },
      h("div", { class: "strong", text: `${sess.console} · 会话保留中` }),
      h("div", { class: "caption", text: `${sess.device} ${sess.kept_since_ms ? hhmm(sess.kept_since_ms) + " " : ""}断开，已玩 ${duration(played)}；它回来能直接接上，时间到了网关结束会话` }),
    ),
    h("div", { class: "countdown" }, left, h("div", { class: "caption", text: "后结束" })),
  );
}

function renderSessions(d) {
  const now = d.gateway.now_ms + since() * 1000;
  const streaming = d.sessions.filter((x) => x.attached);
  const kept = d.sessions.filter((x) => !x.attached);
  const meta = [streaming.length ? `${streaming.length} 路串流` : null, kept.length ? `${kept.length} 个保留中` : null].filter(Boolean).join(" · ");
  const body = h("div", { class: "sessions-body" });
  for (const x of streaming) body.append(streamingBlock(x, now));
  for (const x of kept) body.append(keptRow(x));
  if (!d.sessions.length) {
    body.append(h("div", { class: "empty" },
      h("div", { class: "strong", text: "现在没有串流" }),
      h("div", { class: "caption", text: "客户端连上来以后，这里显示实时画质、网络情况和最近 5 分钟的曲线。" })));
  }
  document.getElementById("sessions").replaceChildren(
    h("div", { class: "card-head" }, h("h2", { text: "会话" }), h("div", { class: "caption", text: meta })),
    body,
  );
}

// ---- Consoles ----

function renderConsoles(d) {
  const list = d.consoles;
  const real = list.filter((c) => !c.fake);
  const paired = real.filter((c) => c.paired).length;
  const answering = real.filter((c) => c.state !== "offline").length;
  const rows = list.map((c) => {
    const chip = { ready: ["ok", "运行中"], standby: ["standby", "待机"], offline: ["off", "离线"] }[c.state];
    let meta;
    if (c.fake) meta = ["测试用的假 PS5", c.session ? (c.session.attached ? `正在串流给 ${c.session.device}` : "会话保留中") : null];
    else if (c.state === "offline") {
      meta = [c.paired ? "已配对" : null,
        c.last_seen_ms ? `最后应答 ${when(c.last_seen_ms)}${c.addr ? `，在 ${c.addr}` : ""}` : "还没在局域网里见过"];
    } else {
      meta = [c.addr, c.paired ? "已配对" : "没配对，在客户端里配对",
        c.session ? (c.session.attached ? `正在串流给 ${c.session.device}` : "会话保留中") : null];
    }
    return h("div", { class: "row-item" },
      h("div", { class: "grow" },
        h("div", { class: "title-row" }, h("span", { class: "strong", text: c.name }), h("span", { class: `chip ${chip[0]}`, text: chip[1] })),
        h("div", { class: "caption", text: meta.filter(Boolean).join(" · ") }),
      ),
      h("div", { class: "right" },
        h("div", { class: "strong num" + (c.ping_ms === null ? " muted-c" : ""), text: c.ping_ms === null ? "--" : `${c.ping_ms} ms` }),
        h("div", { class: "caption", text: "往返" }),
      ),
    );
  });
  const meta = real.length ? `${paired} 台已配对 · ${answering} 台在局域网里应答` : "";
  document.getElementById("consoles").replaceChildren(
    h("div", { class: "card-head" }, h("h2", { text: "PS5" }), h("div", { class: "caption", text: meta })),
    ...(rows.length ? rows : [h("div", { class: "empty" },
      h("div", { class: "strong", text: "还没有 PS5" }),
      h("div", { class: "caption", text: "在客户端里配对，或者把 PS5 接到网关所在的局域网；开着的 PS5 几秒内会出现在这里。" }))]),
  );
}

// ---- Health checks ----

function renderChecks(d) {
  const checks = d.checks.map((c) => h("div", { class: "check" },
    h("div", { class: "check-line" },
      icon(c.level === "ok" ? "check" : LEVEL_ICON[c.level], `${c.level}-c`),
      h("span", { class: "name", text: c.name }),
      h("span", { class: "value", text: c.value }),
    ),
    c.level !== "ok" && (c.advice || c.command)
      ? h("div", { class: `advice ${c.level}` },
        c.advice ? h("div", { text: c.advice }) : null,
        c.command ? h("div", { class: "code", text: c.command }) : null)
      : null,
  ));
  document.getElementById("checks").replaceChildren(
    h("div", { class: "card-head" }, h("h2", { text: "健康检查" }),
      h("div", { class: "caption", text: d.health.checked_ms ? `每 ${d.health.every_s} 秒查一次 · 需要注意的排在前面` : "" })),
    ...(checks.length ? checks : [h("div", { class: "empty caption", text: "正在做第一次检查…" })]),
  );
}

// ---- Events ----

function renderEvents(d) {
  const all = d.events.slice().reverse();
  const warn = all.filter((e) => e.level === "warn").length;
  const err = all.filter((e) => e.level === "error").length;
  const shown = ui.level === "all" ? all : all.filter((e) => e.level === ui.level);
  const tabs = h("div", { class: "tabs", role: "group", "aria-label": "按级别筛选" },
    ...[["all", "全部"], ["warn", `警告 ${warn}`], ["error", `错误 ${err}`]].map(([k, t]) => h("button", {
      type: "button", "aria-pressed": String(ui.level === k), text: t,
      on: { click: () => { ui.level = k; renderEvents(ui.data); } },
    })));
  const list = h("div", { class: "events-list" });
  let day = null;
  for (const e of shown) {
    const label = dayLabel(e.at_ms);
    if (label !== day) { day = label; list.append(h("div", { class: "day", text: label })); }
    const text = `${e.console ? `${e.console}：` : ""}${e.text}${e.count > 1 ? `（${e.count} 次）` : ""}`;
    list.append(h("div", { class: "event" },
      h("time", { datetime: new Date(e.at_ms).toISOString(), text: hhmmss(e.at_ms) }),
      icon(e.level === "info" ? "info" : LEVEL_ICON[e.level], e.level === "info" ? "muted-c" : `${e.level}-c`),
      h("span", { class: "t", text }),
    ));
  }
  if (!shown.length) {
    list.append(h("div", { class: "empty caption", text: { all: "还没有事件", warn: "没有警告", error: "没有错误" }[ui.level] }));
  }
  document.getElementById("events").replaceChildren(
    h("div", { class: "card-head" }, h("h2", { text: "最近事件" }), tabs),
    list,
    h("div", { class: "caption list-note", text: `网关只留最近 ${d.events_keep} 条，更早的在系统日志里：journalctl -u ps-gateway` }),
  );
}

// ---- Polling ----

function render() {
  const d = ui.data;
  renderLive();
  if (!d) return;
  renderTop(d);
  renderHealth(d);
  renderResources(d);
  renderSessions(d);
  renderConsoles(d);
  renderChecks(d);
  // Don't yank the event list from under someone scrolling it.
  const list = document.querySelector(".events-list");
  const top = list ? list.scrollTop : 0;
  renderEvents(d);
  const again = document.querySelector(".events-list");
  if (again) again.scrollTop = top;
}

async function poll() {
  let wait = POLL_MS;
  try {
    const ctl = new AbortController();
    const timer = setTimeout(() => ctl.abort(), TIMEOUT_MS);
    const r = await fetch("/api/status", { cache: "no-store", signal: ctl.signal });
    clearTimeout(timer);
    if (!r.ok) throw new Error(`HTTP ${r.status}`);
    ui.data = await r.json();
    ui.fetchedAt = performance.now();
    ui.lastOk = Date.now();
    ui.failures = 0;
    render();
  } catch (e) {
    ui.failures++;
    if (ui.failures >= 2) wait = RETRY_MS;
    renderLive();
  }
  setTimeout(poll, wait);
}

// Countdowns move every second, between polls too.
setInterval(() => {
  if (ui.failures >= 2) return;
  for (const el of document.querySelectorAll("[data-left]")) {
    el.textContent = countdown(Number(el.getAttribute("data-left")) - since());
  }
}, 1000);

renderLive();
poll();
