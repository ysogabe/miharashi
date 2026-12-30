"use strict";
// Miharashi 管理ページ(docs/admin-web/design.md)。フレームワークなし。
// 応答の文字列は必ず textContent で出す(HTML として解釈させない)。URL はリンクにしない。

const TOKEN_KEY = "miharashi-admin-token";
const POLL_MS = 5000;
const TICK_MS = 1000;
const MAX_TEXT = 300;
const MAX_ROOM_TILES = 6;
const MAX_ROTATION_STEPS = 64;
const RESTART_CHECK_MS = 5000;
const RESTART_GIVE_UP_MS = 90000;
const REQUEST_TIMEOUT_MS = 8000;
const HA_FETCH_TIMEOUT_MS = 10000;

const BOOT_FAILED_TEXT =
  "この上書きで起動した直後に終了した(原因が上書きとは限らない)。直すか取り消してから再起動する";

const SCREEN_NAMES = {
  status: "状況 (status)",
  photo: "写真 (photo)",
  room: "室内環境と天気 (room)",
  aircraft: "航空機 (aircraft)",
  agents: "T3 エージェント (agents)",
  daidai: "だいだい (daidai)",
  printer: "3D プリンタ (printer)",
  llm: "ローカル LLM (llm)",
  cube: "キューブ全面 (cube)",
  "cube-third": "キューブ 1/3 幅 (cube-third)",
  "dirty-a": "試験 dirty-a",
  "dirty-b": "試験 dirty-b",
};

const SCREEN_SHORT = {
  status: "状況",
  photo: "写真",
  room: "室内",
  aircraft: "航空機",
  agents: "T3",
  daidai: "だいだい",
  printer: "プリンタ",
  llm: "LLM",
  cube: "キューブ",
  "cube-third": "キューブ1/3",
  "dirty-a": "dirty-a",
  "dirty-b": "dirty-b",
};

const OPTION_LABELS = {
  full: "全面 (full)",
  third: "中央 1/3 (third)",
  both: "両方 (both)",
  left: "左 (left)",
  center: "中央 (center)",
  right: "右 (right)",
  photo: "写真 (photo)",
  agents: "T3 (agents)",
  status: "状況 (status)",
  room: "室内 (room)",
  aircraft: "航空機 (aircraft)",
  daidai: "だいだい (daidai)",
  printer: "プリンタ (printer)",
  llm: "ローカル LLM (llm)",
  cube: "キューブ全面 (cube)",
  "cube-third": "キューブ 1/3 (cube-third)",
  "dirty-a": "dirty-a",
  "dirty-b": "dirty-b",
};

const CARD_DEFS = [
  { id: "geoframe", tab: "screens", title: "写真 (GEOFRAME)", toggle: null },
  { id: "room", tab: "screens", title: "室内環境と天気", toggle: "room.enabled" },
  { id: "aircraft", tab: "screens", title: "航空機 (tar1090)", toggle: "aircraft.enabled" },
  { id: "agents", tab: "screens", title: "T3 エージェント", toggle: "agents.enabled" },
  { id: "daidai", tab: "screens", title: "だいだい", toggle: "daidai.enabled" },
  { id: "printer", tab: "screens", title: "3D プリンタ", toggle: "printer.enabled" },
  { id: "llm", tab: "screens", title: "ローカル LLM", toggle: "llm.enabled" },
  { id: "cube", tab: "screens", title: "キューブ (3D)", toggle: "cube.enabled" },
  { id: "vrm", tab: "screens", title: "VRM キャラクター", toggle: "vrm.enabled" },
  { id: "rotation", tab: "rotation", title: "自動巡回", toggle: "rotation.enabled" },
  { id: "ui", tab: "system", title: "表示・焼き付き対策", toggle: null },
  { id: "alerts", tab: "system", title: "地震・災害アラート", toggle: null },
  { id: "screen_power", tab: "power", title: "モニター電源制御 (HA)", toggle: null },
  { id: "power", tab: "power", title: "電力・電気代", toggle: null },
];

const FEED_STATES = {
  not_running: ["動いていない", "idle"],
  connecting: ["接続中", "warn"],
  ok: ["正常", "ok"],
  failing: ["失敗中", "failing"],
  auth_required: ["認証が必要", "failing"],
  forbidden: ["権限なし", "failing"],
};

const TOKEN_LABELS = {
  home_assistant: "Home Assistant",
  agents: "T3(エージェント)",
  panel: "操作パネル",
  admin: "管理ページ",
};

const TOKEN_STATES = {
  ok: ["正常", "ok"],
  missing: ["無い", "failing"],
  unreadable: ["開けない", "failing"],
  wrong_owner: ["所有者が違う", "warn"],
  loose_permissions: ["権限が緩い", "warn"],
  symlink: ["リンクは使えない", "failing"],
  not_regular: ["通常のファイルではない", "failing"],
  bad_format: ["形式が不正", "failing"],
};

const ROTATION_STATES = {
  ok: ["更新できた", "ok"],
  running: ["更新中", "warn"],
  attention: ["要調査", "failing"],
  failed: ["更新に失敗", "failing"],
  stale: ["更新が止まっている", "failing"],
  unreadable: ["結果を読めない", "failing"],
};

const HA_ENTITY_RE = /^[a-z][a-z0-9_]{0,31}\.[a-z0-9_]{1,95}$/;
const FORECAST_AREA_RE = /^[0-9]{6}$/;

const $ = (id) => document.getElementById(id);

const state = {
  token: null,
  loggedIn: false,
  activeTab: "overview",
  formGeneration: "none",
  formOverview: null,
  itemsByKey: new Map(),
  drafts: new Map(),
  validationErrors: new Map(),
  fieldRefs: new Map(),
  cardRefs: new Map(),
  tileCardRefs: null,
  rotationRefs: null,
  diffOpen: false,
  stale: false,
  dirty: false,
  timer: null,
  tickTimer: null,
  inflight: false,
  saving: false,
  restartWaiting: false,
  restartPrevUptime: 0,
  restartStartedAt: 0,
  lastOverview: null,
  lastOverviewAt: 0,
  // HA センサーピッカー状態
  haSensors: [],
  haById: new Map(),
  haLoaded: false,
  haConfigured: null,
  haTruncated: false,
  haTotal: 0,
  haLoading: false,
  haError: "",
  haPickerOpen: false,
  haSearch: "",
  haNumericOnly: true,
  haTarget: null, // null = 新規追加, { index, field: "entity" | "second" }
  haPickerRefs: null,
};

// ---- 小さな道具 ----

function clip(value) {
  const s = String(value);
  return s.length > MAX_TEXT ? s.slice(0, MAX_TEXT) + "…" : s;
}

function el(tag, text, className) {
  const node = document.createElement(tag);
  if (text !== undefined && text !== null) node.textContent = clip(text);
  if (className) node.className = className;
  return node;
}

function showBand(node, text, kind) {
  node.className = "band " + kind;
  node.textContent = clip(text);
  node.hidden = false;
}

function hideBand(node) {
  node.hidden = true;
  node.textContent = "";
}

function setStatus(text, kind) {
  showBand($("status"), text, kind || "info");
}

function clearStatus() {
  hideBand($("status"));
}

function lookup(table, key) {
  return Object.prototype.hasOwnProperty.call(table, key) ? table[key] : null;
}

function deepClone(v) {
  if (v === null || v === undefined) return v;
  if (Array.isArray(v)) return v.map(deepClone);
  if (typeof v === "object") {
    const out = {};
    for (const k of Object.keys(v)) out[k] = deepClone(v[k]);
    return out;
  }
  return v;
}

function normTile(t) {
  const out = {
    label: typeof t.label === "string" ? t.label : "",
    entity: typeof t.entity === "string" ? t.entity : "",
  };
  if (typeof t.second === "string" && t.second !== "") out.second = t.second;
  if (typeof t.warn === "number" && isFinite(t.warn)) out.warn = t.warn;
  if (typeof t.alert === "number" && isFinite(t.alert)) out.alert = t.alert;
  if (typeof t.trend_hours === "number" && isFinite(t.trend_hours)) {
    out.trend_hours = Math.trunc(t.trend_hours);
  }
  return out;
}

function normStep(s) {
  return {
    screen: typeof s.screen === "string" ? s.screen : "photo",
    secs: typeof s.secs === "number" && isFinite(s.secs) ? s.secs : 60,
    skip_if_empty: s.skip_if_empty === true,
  };
}

function numFieldEqual(a, b) {
  const ea = a === undefined || a === null;
  const eb = b === undefined || b === null;
  if (ea && eb) return true;
  if (ea || eb) return false;
  if (typeof a !== "number" || typeof b !== "number") return false;
  if (Object.is(a, b)) return true;
  return isFinite(a) && isFinite(b) && Math.abs(a - b) < 1e-6;
}

function valuesEqual(kind, a, b) {
  if (Object.is(a, b)) return true;
  if (kind === "int" || kind === "float") {
    return numFieldEqual(a, b);
  }
  if (kind === "multi_select") {
    const la = Array.isArray(a) ? a : [];
    const lb = Array.isArray(b) ? b : [];
    if (la.length !== lb.length) return false;
    return la.every((v, i) => v === lb[i]);
  }
  if (kind === "room_tiles") {
    // 補正(normTile)はせず生の値で比較する(3.5 と 3 や NaN を同一視しない)
    const la = Array.isArray(a) ? a : [];
    const lb = Array.isArray(b) ? b : [];
    if (la.length !== lb.length) return false;
    return la.every((ta, i) => {
      const tb = lb[i];
      if (!ta || !tb || typeof ta !== "object" || typeof tb !== "object") return false;
      return (
        (ta.label || "") === (tb.label || "") &&
        (ta.entity || "") === (tb.entity || "") &&
        (ta.second || "") === (tb.second || "") &&
        numFieldEqual(ta.warn, tb.warn) &&
        numFieldEqual(ta.alert, tb.alert) &&
        numFieldEqual(ta.trend_hours, tb.trend_hours)
      );
    });
  }
  if (kind === "rotation_steps") {
    // 補正(normStep)はせず生の値で比較する(空欄の NaN を 60 と同一視しない)
    const la = Array.isArray(a) ? a : [];
    const lb = Array.isArray(b) ? b : [];
    if (la.length !== lb.length) return false;
    return la.every((sa, i) => {
      const sb = lb[i];
      if (!sa || !sb || typeof sa !== "object" || typeof sb !== "object") return false;
      return (
        sa.screen === sb.screen &&
        numFieldEqual(sa.secs, sb.secs) &&
        (sa.skip_if_empty === true) === (sb.skip_if_empty === true)
      );
    });
  }
  return false;
}

function formatUptime(sec) {
  if (typeof sec !== "number" || !isFinite(sec) || sec < 0) return "—";
  const total = Math.floor(sec);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  if (h >= 24) {
    const d = Math.floor(h / 24);
    return d + " 日 " + (h % 24) + " 時間 " + m + " 分";
  }
  if (h > 0) return h + " 時間 " + m + " 分";
  return m + " 分 " + s + " 秒";
}

function formatUptimeShort(sec) {
  if (typeof sec !== "number" || !isFinite(sec) || sec < 0) return "—";
  const total = Math.floor(sec);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  if (h > 0) return h + "h " + m + "m";
  return m + "m " + (total % 60) + "s";
}

function formatDuration(sec) {
  if (typeof sec !== "number" || !isFinite(sec) || sec < 0) return "—";
  const total = Math.round(sec);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  if (h > 0) return h + " 時間 " + m + " 分" + (s ? " " + s + " 秒" : "");
  if (m > 0) return m + " 分" + (s ? " " + s + " 秒" : "");
  return s + " 秒";
}

function formatTime(iso) {
  if (typeof iso !== "string" || iso === "") return "—";
  const d = new Date(iso);
  if (isNaN(d.getTime())) return clip(iso);
  return d.toLocaleString("ja-JP", {
    month: "numeric",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

function formatValue(item, v) {
  if (v === null || v === undefined) return "—";
  const kind = item.kind;
  if (kind === "bool") return v ? "有効" : "無効";
  if (kind === "multi_select") {
    return Array.isArray(v) && v.length ? v.join(", ") : "(なし)";
  }
  if (kind === "room_tiles") {
    if (!Array.isArray(v) || v.length === 0) return "0 枚";
    return v.length + " 枚(" + v.map((t) => t.label || t.entity).join(", ") + ")";
  }
  if (kind === "rotation_steps") {
    if (!Array.isArray(v) || v.length === 0) return "0 件";
    const total = v.reduce((acc, s) => acc + (typeof s.secs === "number" ? s.secs : 0), 0);
    return v.length + " 件 / 合計 " + formatDuration(total);
  }
  if ((kind === "int" || kind === "float") && item.unit) {
    return String(v) + " " + item.unit;
  }
  if (kind === "string" && v === "") return "(空)";
  return String(v);
}

function tabForSection(section) {
  const def = CARD_DEFS.find((c) => c.id === section || (section === "home_assistant" && c.id === "screen_power"));
  return def ? def.tab : "screens";
}

function isUnsaved(key) {
  const d = state.drafts.get(key);
  if (!d) return false;
  if (d.overridden !== d.savedOverridden) return true;
  if (!d.overridden) return false;
  return !valuesEqual(d.item.kind, d.value, d.savedValue);
}

function countUnsaved() {
  let n = 0;
  for (const key of state.drafts.keys()) {
    if (isUnsaved(key)) n += 1;
  }
  return n;
}

function draftBool(key) {
  const d = state.drafts.get(key);
  if (d) return d.value === true;
  const it = state.itemsByKey.get(key);
  return it ? it.file === true : false;
}

function draftOrFile(key) {
  const d = state.drafts.get(key);
  if (d) return d.value;
  const it = state.itemsByKey.get(key);
  return it ? it.file : null;
}

function screenEnabledOnNextBoot(screenId) {
  if (screenId === "status" || screenId === "photo") return true;
  if (screenId === "room") {
    const enabled = draftBool("room.enabled");
    const haOk = Boolean(state.formOverview && state.formOverview.context && state.formOverview.context.home_assistant_configured);
    const area = String(draftOrFile("room.forecast_area") || "").trim();
    return enabled && (haOk || area !== "");
  }
  if (screenId === "aircraft") return draftBool("aircraft.enabled");
  if (screenId === "agents") return draftBool("agents.enabled");
  if (screenId === "daidai") return draftBool("daidai.enabled");
  if (screenId === "printer") return draftBool("printer.enabled");
  if (screenId === "llm") return draftBool("llm.enabled");
  if (screenId === "cube") {
    const layout = String(draftOrFile("cube.layout") || "both");
    return draftBool("cube.enabled") && (layout === "full" || layout === "both");
  }
  if (screenId === "cube-third") {
    const layout = String(draftOrFile("cube.layout") || "both");
    return draftBool("cube.enabled") && (layout === "third" || layout === "both");
  }
  // dirty-a / dirty-b は管理ページ対象外
  return null;
}

// ---- 通信 ----

async function api(method, path, body, timeoutMs) {
  const headers = { Authorization: "Bearer " + state.token };
  const init = { method, headers, cache: "no-store" };
  if (body !== undefined) {
    headers["Content-Type"] = "application/json";
    init.body = JSON.stringify(body);
  }
  const ctl = new AbortController();
  init.signal = ctl.signal;
  const timer = setTimeout(() => ctl.abort(), timeoutMs || REQUEST_TIMEOUT_MS);
  try {
    const resp = await fetch(path, init);
    let json = null;
    try {
      json = await resp.json();
    } catch (_) {
      json = null;
    }
    return { status: resp.status, json };
  } finally {
    clearTimeout(timer);
  }
}

function errorText(json, fallback) {
  if (json && typeof json.error === "string") return json.error;
  return fallback;
}

// ---- ログイン・ログアウト ----

function showLogin(message) {
  state.loggedIn = false;
  stopTimers();
  $("main").hidden = true;
  $("header-meta").hidden = true;
  $("h-dirty").hidden = true;
  $("h-pending").hidden = true;
  $("header-reload").hidden = true;
  $("logout").hidden = true;
  $("login-section").hidden = false;
  $("token").value = "";
  if (message) setStatus(message, "warn");
}

function logout(message) {
  sessionStorage.removeItem(TOKEN_KEY);
  state.token = null;
  state.lastOverview = null;
  state.formOverview = null;
  state.restartWaiting = false;
  state.dirty = false;
  state.stale = false;
  state.drafts.clear();
  state.validationErrors.clear();
  state.haSensors = [];
  state.haById.clear();
  state.haLoaded = false;
  state.haPickerOpen = false;
  state.haTarget = null;
  hideBand($("save-result"));
  hideBand($("restart-result"));
  showLogin(message);
}

async function startSession(token, fromStorage) {
  state.token = token;
  let r;
  try {
    r = await api("GET", "/api/v1/admin/overview");
  } catch (_) {
    state.token = null;
    showLogin("接続できない。もう一度ログインする");
    return;
  }
  if (r.status === 401) {
    sessionStorage.removeItem(TOKEN_KEY);
    state.token = null;
    showLogin(fromStorage ? "ログインし直す" : "トークンが違う");
    return;
  }
  if (r.status !== 200 || !r.json) {
    state.token = null;
    showLogin(errorText(r.json, "読み込めなかった(" + r.status + ")"));
    return;
  }
  sessionStorage.setItem(TOKEN_KEY, token);
  clearStatus();
  state.loggedIn = true;
  $("login-section").hidden = true;
  $("main").hidden = false;
  $("header-meta").hidden = false;
  $("header-reload").hidden = false;
  $("logout").hidden = false;
  buildForm(r.json);
  renderLive(r.json);
  switchTab(state.activeTab);
  startTimers();
}

// ---- タイマー(5s ポーリング + 1s 表示更新) ----

function startTimers() {
  stopTimers();
  if (!state.loggedIn || document.visibilityState !== "visible") return;
  state.timer = setInterval(poll, POLL_MS);
  state.tickTimer = setInterval(tickLive, TICK_MS);
}

function stopTimers() {
  if (state.timer !== null) {
    clearInterval(state.timer);
    state.timer = null;
  }
  if (state.tickTimer !== null) {
    clearInterval(state.tickTimer);
    state.tickTimer = null;
  }
}

function currentUptimeSecs() {
  const ov = state.lastOverview;
  if (!ov || typeof ov.uptime_s !== "number") return null;
  const elapsed = (Date.now() - state.lastOverviewAt) / 1000;
  return Math.max(0, ov.uptime_s + elapsed);
}

function currentRetryAfterSecs() {
  const ov = state.lastOverview;
  const restart = ov && ov.restart;
  if (!restart || typeof restart.retry_after_s !== "number") return 0;
  const elapsed = (Date.now() - state.lastOverviewAt) / 1000;
  return Math.max(0, restart.retry_after_s - elapsed);
}

function tickLive() {
  if (!state.loggedIn || !state.lastOverview) return;
  const up = currentUptimeSecs();
  if (up !== null) {
    $("v-uptime").textContent = formatUptime(up);
    $("h-uptime").textContent = formatUptimeShort(up);
  }
  updateRestartControls(state.lastOverview);
}

async function fetchOverview() {
  if (state.inflight) return null;
  state.inflight = true;
  try {
    const r = await api("GET", "/api/v1/admin/overview");
    if (r.status === 200 && r.json) {
      clearStatus();
      return r.json;
    }
    if (r.status === 401) {
      logout("ログインし直す(トークンが通らなかった)");
    } else if (r.status === 429) {
      setStatus("混み合っている。次の周期で取り直す", "warn");
    } else {
      setStatus(errorText(r.json, "読み込めなかった(" + r.status + ")") + "。次の周期で取り直す", "warn");
    }
  } catch (_) {
    setStatus("接続できない。次の周期で取り直す", "warn");
  } finally {
    state.inflight = false;
  }
  if (state.loggedIn && state.restartWaiting) checkRestarted(null);
  return null;
}

async function poll() {
  if (!state.loggedIn || document.visibilityState !== "visible") return;
  const ov = await fetchOverview();
  if (ov && state.loggedIn) renderLive(ov);
}

document.addEventListener("visibilitychange", () => {
  if (!state.loggedIn) return;
  if (document.visibilityState === "visible") {
    poll();
    startTimers();
  } else {
    stopTimers();
  }
});

window.addEventListener("beforeunload", (ev) => {
  if (state.loggedIn && countUnsaved() > 0) {
    ev.preventDefault();
    ev.returnValue = "";
  }
});

// ---- タブ切替 ----

function switchTab(tabId) {
  state.activeTab = tabId;
  for (const btn of document.querySelectorAll(".nav-btn")) {
    btn.classList.toggle("active", btn.dataset.tab === tabId);
  }
  for (const panel of document.querySelectorAll(".tab-panel")) {
    panel.hidden = panel.dataset.panel !== tabId;
  }
}

$("nav").addEventListener("click", (ev) => {
  const btn = ev.target.closest(".nav-btn");
  if (!btn || !btn.dataset.tab) return;
  switchTab(btn.dataset.tab);
});

// ---- ライブ更新(稼働・取得元・トークン・再起動。フォームは触らない) ----

function renderLive(ov) {
  state.lastOverview = ov;
  state.lastOverviewAt = Date.now();
  const overlay = ov.overlay || {};
  const screen = ov.screen;
  const screenText = screen ? clip(screen.title || screen.id || "—") : "—";

  $("h-host").textContent = clip(ov.host === undefined ? "—" : ov.host);
  $("h-screen").textContent = screenText;
  $("h-uptime").textContent = formatUptimeShort(ov.uptime_s);
  $("h-pending").hidden = !overlay.pending_restart;

  $("v-host").textContent = clip(ov.host === undefined ? "—" : ov.host);
  $("v-version").textContent = clip(ov.version === undefined ? "—" : ov.version);
  $("v-uptime").textContent = formatUptime(ov.uptime_s);
  $("v-screen").textContent = screenText;
  $("v-config-modified").textContent = formatTime(ov.config_file && ov.config_file.modified_at);
  $("v-config-path").textContent = (ov.config_file && ov.config_file.path) || "(既定値)";
  $("v-overlay-path").textContent = overlay.path || "—";
  $("v-overlay-state").textContent = overlay.error
    ? "無視中"
    : overlay.exists
      ? "あり(" + (overlay.pending_restart ? "再起動待ち" : "反映済み") + ")"
      : "なし(設定ファイルのみ)";

  const errBand = $("overlay-error");
  if (overlay.error) {
    const head = overlay.error_kind === "boot_failed" ? BOOT_FAILED_TEXT + "。 " : "上書きを無視している: ";
    showBand(errBand, head + String(overlay.error), "error");
  } else {
    hideBand(errBand);
  }

  renderFeeds(ov.feeds);
  renderTokens(ov.tokens);
  updateRestartControls(ov);
  if (state.restartWaiting) checkRestarted(ov);

  const gen = typeof overlay.generation === "string" ? overlay.generation : "none";
  if (gen !== state.formGeneration) state.stale = true;
  $("stale").hidden = !state.stale;
}

function stateCell(table, key) {
  const known = lookup(table, key);
  return el("td", known ? known[0] : key, "state " + (known ? known[1] : "warn"));
}

function renderFeeds(feeds) {
  const body = $("feeds");
  body.replaceChildren();
  for (const f of Array.isArray(feeds) ? feeds : []) {
    const tr = el("tr");
    tr.append(el("td", f.label || f.id));
    tr.append(stateCell(FEED_STATES, f.state));
    tr.append(el("td", formatTime(f.last_ok)));
    tr.append(el("td", f.error || "", "err"));
    body.append(tr);
  }
}

function rotationCell(r) {
  if (r === null || r === undefined || typeof r !== "object") return el("td", "—");
  const td = stateCell(ROTATION_STATES, r.status);
  const parts = [];
  if (typeof r.result === "string" && r.status !== "ok") parts.push(clip(r.result));
  if (typeof r.exit_code === "number" && r.exit_code !== 0) parts.push("コード " + r.exit_code);
  if (r.cleanup_pending === true) parts.push("発行したセッションが残っている可能性");
  if (typeof r.remaining_old === "number" && r.remaining_old > 0) parts.push("古いセッション " + r.remaining_old + " 件");
  if (typeof r.finished_at === "string") parts.push(formatTime(r.finished_at));
  if (typeof r.detail === "string" && r.detail !== "") parts.push(clip(r.detail));
  if (parts.length) td.append(el("div", parts.join(" / "), "err"));
  return td;
}

function renderTokens(tokens) {
  const body = $("tokens");
  body.replaceChildren();
  for (const t of Array.isArray(tokens) ? tokens : []) {
    const tr = el("tr");
    tr.append(el("td", clip(t.label || lookup(TOKEN_LABELS, t.id) || t.id)));
    tr.append(el("td", t.path || "", "path"));
    tr.append(stateCell(TOKEN_STATES, t.state));
    tr.append(el("td", formatTime(t.modified_at)));
    tr.append(rotationCell(t.rotation));
    body.append(tr);
  }
}

function updateRestartControls(ov) {
  const overlay = ov.overlay || {};
  const restart = ov.restart || {};
  const btn = $("restart");
  const barBtn = $("bar-restart");
  const reason = $("restart-reason");
  $("pending-note").textContent = overlay.pending_restart
    ? "保存した値は、再起動すると反映されます。"
    : "再起動を待っている変更はありません。";
  const pendingClass = overlay.pending_restart ? "primary" : "";
  btn.className = pendingClass;
  barBtn.className = overlay.pending_restart ? "primary" : "";

  const retryLeft = currentRetryAfterSecs();
  let why = "";
  if (state.restartWaiting) {
    why = "再起動を待っている";
  } else if (overlay.error_kind === "boot_failed") {
    why = BOOT_FAILED_TEXT;
  } else if (restart.requested) {
    why = "再起動を受け付け済み。終了を待っている";
  } else if (restart.allowed === false && retryLeft > 0) {
    why = "起動から間もないので、あと約 " + Math.ceil(retryLeft) + " 秒たつと再起動できる";
  } else if (restart.allowed === false && typeof restart.retry_after_s === "number" && restart.retry_after_s > 0) {
    why = "起動から間もないため今は再起動できない";
  } else if (restart.allowed === false) {
    why = "今は再起動できない";
  }
  btn.disabled = why !== "";
  barBtn.disabled = why !== "";
  barBtn.title = why;
  reason.textContent = why;
}

function checkRestarted(ov) {
  const now = Date.now();
  const result = $("restart-result");
  if (ov && now - state.restartStartedAt >= RESTART_CHECK_MS && typeof ov.uptime_s === "number" && ov.uptime_s < state.restartPrevUptime) {
    state.restartWaiting = false;
    showBand(result, "再起動しました", "ok");
    if (countUnsaved() === 0) {
      buildForm(ov);
    } else {
      // 未保存の入力を保ったまま、稼働中・次回起動・ファイル値・context を最新へ揃える
      state.formOverview = ov;
      state.formGeneration = typeof (ov.overlay && ov.overlay.generation) === "string" ? ov.overlay.generation : "none";
      for (const it of Array.isArray(ov.items) ? ov.items : []) {
        const key = String(it.key);
        state.itemsByKey.set(key, it);
        const d = state.drafts.get(key);
        if (d) d.item = it;
      }
      refreshUIState();
    }
  } else if (now - state.restartStartedAt >= RESTART_GIVE_UP_MS) {
    state.restartWaiting = false;
    showBand(result, "再起動したか確かめられなかった。稼働の「起動からの時間」を見る", "warn");
    if (!ov) {
      $("restart").disabled = false;
      $("bar-restart").disabled = false;
      $("restart-reason").textContent = "";
    }
  }
}

// ---- ドラフト管理・検証 ----

function setDraftValue(key, newVal) {
  const d = state.drafts.get(key);
  if (!d) return;
  const kind = d.item.kind;
  const matchesFile = valuesEqual(kind, newVal, d.item.file);
  if (matchesFile) {
    d.overridden = false;
    d.value = deepClone(d.item.file);
  } else {
    d.overridden = true;
    d.value = deepClone(newVal);
  }
  refreshUIState();
}

function resetFieldToFile(key) {
  const d = state.drafts.get(key);
  if (!d) return;
  d.overridden = false;
  d.value = deepClone(d.item.file);
  if (key === "room.tiles") {
    state.haTarget = null;
    renderHaPicker();
  }
  syncControlFromDraft(key);
  refreshUIState();
}

function discardAllChanges() {
  state.haTarget = null;
  for (const [key, d] of state.drafts) {
    d.overridden = d.savedOverridden;
    d.value = deepClone(d.savedValue);
    syncControlFromDraft(key);
  }
  renderHaPicker();
  state.diffOpen = false;
  $("diff-drawer").hidden = true;
  hideBand($("save-result"));
  refreshUIState();
}

function isOverridden(key) {
  const d = state.drafts.get(key);
  return Boolean(d && d.overridden);
}

function validateAll() {
  const errs = new Map();
  const numVal = (key) => {
    const d = state.drafts.get(key);
    return d ? d.value : null;
  };
  const checkNum = (key, label, isInt, min, max) => {
    const v = numVal(key);
    if (typeof v !== "number" || !isFinite(v)) {
      errs.set(key, label + "は数値を入力してください");
      return;
    }
    if (isInt && !Number.isInteger(v)) {
      errs.set(key, label + "は整数で入力してください");
      return;
    }
    if (min !== null && v < min) {
      errs.set(key, label + "は " + min + " 以上にしてください");
      return;
    }
    if (max !== null && v > max) {
      errs.set(key, label + "は " + max + " 以下にしてください");
    }
  };

  // 単項目チェックは上書き中の項目だけに掛ける(未変更の config.toml の値で保存を止めない)
  for (const [key, d] of state.drafts) {
    const it = d.item;
    if (it.kind === "readonly" || !d.overridden) continue;
    if (it.kind === "int" || it.kind === "float") {
      checkNum(key, it.label || key, it.kind === "int", it.min, it.max);
    } else if (it.kind === "url") {
      const s = typeof d.value === "string" ? d.value.trim() : "";
      if (!/^https?:\/\//i.test(s)) {
        errs.set(key, "http:// または https:// で始まる URL を入力してください");
      } else if (/[\s"\\@\u0000-\u001f]/.test(s)) {
        errs.set(key, "空白・引用符・バックスラッシュ・@・制御文字は使えません");
      }
    } else if (key === "room.forecast_area") {
      const s = typeof d.value === "string" ? d.value.trim() : "";
      if (s !== "" && !FORECAST_AREA_RE.test(s)) {
        errs.set(key, "6 桁の数字(例: 130010)か空にしてください");
      }
    } else if (key === "room.tiles") {
      const tiles = Array.isArray(d.value) ? d.value : [];
      if (tiles.length > MAX_ROOM_TILES) {
        errs.set(key, "タイルは最大 " + MAX_ROOM_TILES + " 枚までです");
      } else {
        for (let i = 0; i < tiles.length; i += 1) {
          const t = tiles[i];
          const lbl = typeof t.label === "string" ? t.label.trim() : "";
          const ent = typeof t.entity === "string" ? t.entity.trim() : "";
          const sec = typeof t.second === "string" ? t.second.trim() : "";
          if (Array.from(lbl).length === 0 || Array.from(lbl).length > 32) {
            errs.set(key, "タイル #" + (i + 1) + ": 表示名は 1〜32 文字にしてください");
            break;
          }
          if (!HA_ENTITY_RE.test(ent) || ent.length > 128) {
            errs.set(
              key,
              "タイル #" + (i + 1) + ": 主センサーは Home Assistant の entity_id 形式(例: sensor.living_temperature)で入力してください"
            );
            break;
          }
          if (sec !== "" && (!HA_ENTITY_RE.test(sec) || sec.length > 128)) {
            errs.set(
              key,
              "タイル #" + (i + 1) + ": 補助センサーは Home Assistant の entity_id 形式(例: sensor.living_humidity)か空にしてください"
            );
            break;
          }
          if (t.warn !== undefined && t.warn !== null && !isFinite(t.warn)) {
            errs.set(key, "タイル #" + (i + 1) + ": 注意閾値は数値にしてください");
            break;
          }
          if (t.alert !== undefined && t.alert !== null && !isFinite(t.alert)) {
            errs.set(key, "タイル #" + (i + 1) + ": 警告閾値は数値にしてください");
            break;
          }
          if (
            t.trend_hours !== undefined &&
            t.trend_hours !== null &&
            (!Number.isInteger(t.trend_hours) || t.trend_hours < 1 || t.trend_hours > 168)
          ) {
            errs.set(key, "タイル #" + (i + 1) + ": トレンド時間は 1〜168 の整数にしてください");
            break;
          }
        }
      }
    } else if (key === "rotation.steps") {
      const steps = Array.isArray(d.value) ? d.value : [];
      if (steps.length > MAX_ROTATION_STEPS) {
        errs.set(key, "ステップは最大 " + MAX_ROTATION_STEPS + " 件までです");
      } else {
        for (let i = 0; i < steps.length; i += 1) {
          const secs = steps[i].secs;
          if (typeof secs !== "number" || !Number.isInteger(secs) || secs < 5 || secs > 86400) {
            errs.set(key, "ステップ #" + (i + 1) + ": 表示秒数は 5〜86400 の整数にしてください");
            break;
          }
        }
      }
    }
  }

  // 項目間の整合性チェック(関係する項目のいずれかが上書きされているときだけ)
  if (isOverridden("geoframe.reconnect_min_secs") || isOverridden("geoframe.reconnect_max_secs")) {
    const rMin = numVal("geoframe.reconnect_min_secs");
    const rMax = numVal("geoframe.reconnect_max_secs");
    if (typeof rMin === "number" && typeof rMax === "number" && rMax < rMin) {
      errs.set("geoframe.reconnect_max_secs", "最大間隔は最小間隔(" + rMin + " 秒)以上にしてください");
    }
  }
  if (isOverridden("agents.poll_secs") || isOverridden("agents.stale_secs")) {
    const aPoll = numVal("agents.poll_secs");
    const aStale = numVal("agents.stale_secs");
    if (typeof aPoll === "number" && typeof aStale === "number" && aStale < aPoll) {
      errs.set("agents.stale_secs", "取得間隔(" + aPoll + " 秒)以上にしてください");
    }
  }
  if (isOverridden("printer.poll_secs") || isOverridden("printer.stale_secs")) {
    const pPoll = numVal("printer.poll_secs");
    const pStale = numVal("printer.stale_secs");
    if (typeof pPoll === "number" && typeof pStale === "number" && pStale < pPoll * 2) {
      errs.set("printer.stale_secs", "取得間隔の 2 倍(" + pPoll * 2 + " 秒)以上にしてください");
    }
  }
  if ((isOverridden("rotation.enabled") || isOverridden("rotation.steps")) && draftBool("rotation.enabled")) {
    const steps = draftOrFile("rotation.steps");
    if (!Array.isArray(steps) || steps.length === 0) {
      errs.set("rotation.steps", "自動巡回を有効にするには 1 件以上のステップが必要です");
    }
  }
  const ctx = (state.formOverview && state.formOverview.context) || {};
  if ((isOverridden("vrm.enabled") || isOverridden("vrm.screens")) && draftBool("vrm.enabled")) {
    const vs = draftOrFile("vrm.screens");
    if (!Array.isArray(vs) || vs.length === 0) {
      errs.set("vrm.screens", "VRM を有効にするには 1 つ以上の画面を選んでください");
    }
    if (!ctx.vrm_model_configured) {
      errs.set("vrm.enabled", "設定ファイルに vrm.model が設定されていません");
    }
  }
  if (isOverridden("printer.enabled") && draftBool("printer.enabled") && !ctx.printer_host_configured) {
    errs.set("printer.enabled", "設定ファイルに printer.host が設定されていません");
  }
  // Config::validate が無効時に拒否する画面(agents / daidai / printer / llm / cube / cube-third)だけ検査する
  const startScreen = String(draftOrFile("ui.start_screen") || "status");
  const startDeps = {
    agents: ["agents.enabled"],
    daidai: ["daidai.enabled"],
    printer: ["printer.enabled"],
    llm: ["llm.enabled"],
    cube: ["cube.enabled", "cube.layout"],
    "cube-third": ["cube.enabled", "cube.layout"],
  };
  const deps = lookup(startDeps, startScreen);
  if (deps && (isOverridden("ui.start_screen") || deps.some(isOverridden))) {
    if (screenEnabledOnNextBoot(startScreen) === false) {
      errs.set("ui.start_screen", "選んだ画面(" + startScreen + ")が次回起動時に無効です");
    }
  }

  state.validationErrors = errs;
  return errs;
}

function refreshUIState() {
  const errs = validateAll();
  const unsaved = countUnsaved();
  state.dirty = unsaved > 0;

  // 各フィールドのピル・エラー・比較表示・リセットボタンを更新
  for (const [key, ref] of state.fieldRefs) {
    const d = state.drafts.get(key);
    if (!d) continue;
    const it = d.item;
    const uns = isUnsaved(key);
    const errMsg = errs.get(key) || "";
    ref.row.classList.toggle("is-invalid", errMsg !== "");
    if (ref.errEl) {
      ref.errEl.textContent = errMsg;
      ref.errEl.hidden = errMsg === "";
    }
    if (ref.unsavedPill) ref.unsavedPill.hidden = !uns;
    if (ref.overridePill) ref.overridePill.hidden = !(d.overridden && !uns);
    if (ref.pendingPill) {
      const pend = it.next !== null && it.next !== undefined && !valuesEqual(it.kind, it.next, it.effective);
      ref.pendingPill.hidden = !pend;
    }
    if (ref.resetBtn) {
      ref.resetBtn.hidden = !d.overridden;
      ref.resetBtn.disabled = state.saving;
    }
    if (ref.compareEl) {
      const diffEff = !valuesEqual(it.kind, it.effective, it.file);
      const diffNext = it.next !== null && it.next !== undefined && !valuesEqual(it.kind, it.next, it.file);
      const showCmp = d.overridden || diffEff || diffNext;
      ref.compareEl.hidden = !showCmp;
      if (showCmp) {
        ref.compareEl.replaceChildren();
        ref.compareEl.append(el("span", "ファイル値: " + formatValue(it, it.file)));
        if (diffEff || !valuesEqual(it.kind, it.effective, it.next)) {
          ref.compareEl.append(el("span", "稼働中: " + formatValue(it, it.effective)));
        }
        if (it.next !== null && it.next !== undefined) {
          ref.compareEl.append(el("span", "次回起動: " + formatValue(it, it.next)));
        }
      }
    }
  }

  // カードヘッダーの有効/無効状態ピル
  for (const [cardId, cref] of state.cardRefs) {
    if (!cref.toggleKey) continue;
    const enabled = draftBool(cref.toggleKey);
    cref.card.classList.toggle("card-disabled", !enabled);
    if (cref.statePill) {
      cref.statePill.textContent = enabled ? "有効" : "無効";
      cref.statePill.className = "pill " + (enabled ? "pill-ok" : "pill-muted");
    }
  }

  // 巡回タイムライン & 画面選択の警告更新
  if (state.rotationRefs) renderRotationTimeline();

  // タブごとのバッジ更新
  const tabUnsaved = { overview: 0, screens: 0, rotation: 0, system: 0, power: 0 };
  const tabErrs = { overview: 0, screens: 0, rotation: 0, system: 0, power: 0 };
  for (const [key, d] of state.drafts) {
    const tab = tabForSection(d.item.section);
    if (isUnsaved(key)) tabUnsaved[tab] += 1;
    if (errs.has(key)) tabErrs[tab] += 1;
  }
  for (const badge of document.querySelectorAll(".nav-badge")) {
    const tab = badge.dataset.badge;
    const u = tabUnsaved[tab] || 0;
    const e = tabErrs[tab] || 0;
    if (e > 0) {
      badge.textContent = "!";
      badge.className = "nav-badge has-err";
      badge.hidden = false;
    } else if (u > 0) {
      badge.textContent = String(u);
      badge.className = "nav-badge";
      badge.hidden = false;
    } else {
      badge.hidden = true;
    }
  }

  // ヘッダー・下部バー
  $("h-dirty").textContent = "未保存 " + unsaved;
  $("h-dirty").hidden = unsaved === 0;
  $("bar-dirty").textContent = unsaved > 0 ? "未保存の変更 " + unsaved + " 件" : "未保存の変更なし";
  $("bar-dirty").className = "bar-dirty" + (unsaved > 0 ? " has-changes" : "");
  $("toggle-diff").hidden = unsaved === 0;
  $("discard").disabled = state.saving || unsaved === 0;
  if (errs.size > 0) {
    $("bar-errors").textContent = "入力エラー " + errs.size + " 件";
    $("bar-errors").hidden = false;
  } else {
    $("bar-errors").hidden = true;
  }
  if (unsaved === 0) {
    state.diffOpen = false;
    $("diff-drawer").hidden = true;
  } else if (state.diffOpen) {
    renderDiffList();
  }
}

function renderDiffList() {
  const list = $("diff-list");
  list.replaceChildren();
  for (const [key, d] of state.drafts) {
    if (!isUnsaved(key)) continue;
    const it = d.item;
    const before = d.savedOverridden ? formatValue(it, d.savedValue) : "ファイル値(" + formatValue(it, it.file) + ")";
    const after = d.overridden ? formatValue(it, d.value) : "ファイル値に戻す(" + formatValue(it, it.file) + ")";
    const row = el("div", null, "diff-item");
    row.append(el("div", (it.label || key) + " (" + key + ")", "diff-item-key"));
    row.append(el("div", before + " → " + after, "diff-item-vals"));
    list.append(row);
  }
}

// ---- フォーム構築 ----

function buildForm(ov) {
  state.formOverview = ov;
  state.formGeneration = typeof (ov.overlay && ov.overlay.generation) === "string" ? ov.overlay.generation : "none";
  state.itemsByKey = new Map();
  state.drafts = new Map();
  state.fieldRefs = new Map();
  state.cardRefs = new Map();
  state.tileCardRefs = null;
  state.rotationRefs = null;
  state.haPickerRefs = null;
  state.haTarget = null;
  state.stale = false;
  $("stale").hidden = true;

  const bySection = new Map();
  for (const item of Array.isArray(ov.items) ? ov.items : []) {
    const key = String(item.key);
    state.itemsByKey.set(key, item);
    if (!bySection.has(item.section)) bySection.set(item.section, []);
    bySection.get(item.section).push(item);
    if (item.kind !== "readonly") {
      const overridden = item.overlay !== null && item.overlay !== undefined;
      const value = deepClone(overridden ? item.overlay : item.file);
      state.drafts.set(key, {
        item,
        overridden,
        value,
        savedOverridden: overridden,
        savedValue: deepClone(value),
      });
    }
  }

  const tabBodies = {
    screens: $("tab-screens-body"),
    rotation: $("tab-rotation-body"),
    system: $("tab-system-body"),
    power: $("tab-power-body"),
  };
  for (const b of Object.values(tabBodies)) b.replaceChildren();

  const ctx = ov.context || {};
  const hosts = Array.isArray(ov.allowed_hosts) ? ov.allowed_hosts : [];

  for (const def of CARD_DEFS) {
    const sectionItems = bySection.get(def.id) || [];
    if (sectionItems.length === 0 && def.id !== "screen_power") continue;
    const card = el("section", null, "card");
    const head = el("div", null, "card-head");
    const titleWrap = el("div", null, "card-title-wrap");
    titleWrap.append(el("h3", def.title));

    let statePill = null;
    if (def.toggle) {
      statePill = el("span", "", "pill pill-muted");
      titleWrap.append(statePill);
    }
    head.append(titleWrap);

    if (def.toggle && state.drafts.has(def.toggle)) {
      const tItem = state.itemsByKey.get(def.toggle);
      const tWrap = el("div", null, "field-flags");
      const unsavedPill = el("span", "未保存", "pill pill-warn");
      unsavedPill.hidden = true;
      const overridePill = el("span", "上書き中", "pill pill-accent");
      overridePill.hidden = true;
      const pendingPill = el("span", "再起動待ち", "pill pill-info");
      pendingPill.hidden = true;
      const resetBtn = el("button", "戻す", "btn-link");
      resetBtn.type = "button";
      resetBtn.hidden = true;
      resetBtn.addEventListener("click", () => resetFieldToFile(def.toggle));

      const sw = buildSwitch(def.toggle, tItem);
      tWrap.append(unsavedPill, overridePill, pendingPill, resetBtn, sw.wrap);
      head.append(tWrap);

      state.fieldRefs.set(def.toggle, {
        row: card,
        kind: "bool",
        input: sw.input,
        unsavedPill,
        overridePill,
        pendingPill,
        resetBtn,
        compareEl: null,
        errEl: null,
      });
    }
    card.append(head);

    const body = el("div", null, "card-body");

    // セクション固有の読み取り専用コンテキスト案内
    if (def.id === "printer") {
      const meta = el("div", null, "section-meta");
      meta.append(
        el(
          "span",
          ctx.printer_host_configured ? "printer.host: 設定済み" : "printer.host: 未設定(設定ファイルが必要)",
          "pill " + (ctx.printer_host_configured ? "pill-ok" : "pill-warn")
        )
      );
      meta.append(el("span", "カメラ(設定ファイル専用): " + (ctx.printer_camera || "off"), "pill pill-muted"));
      body.append(meta);
    } else if (def.id === "vrm") {
      const meta = el("div", null, "section-meta");
      meta.append(
        el(
          "span",
          ctx.vrm_model_configured ? "vrm.model: 設定済み" : "vrm.model: 未設定(設定ファイルが必要)",
          "pill " + (ctx.vrm_model_configured ? "pill-ok" : "pill-warn")
        )
      );
      body.append(meta);
    } else if (def.id === "screen_power") {
      const haItems = bySection.get("home_assistant") || [];
      for (const haIt of haItems) body.append(buildFieldRow(haIt, hosts, ctx));
      const meta = el("div", null, "section-meta");
      meta.append(
        el(
          "span",
          ctx.home_assistant_configured ? "HA 接続先: 設定済み" : "HA 接続先: 未設定",
          "pill " + (ctx.home_assistant_configured ? "pill-ok" : "pill-muted")
        )
      );
      meta.append(
        el(
          "span",
          ctx.screen_power_presence_configured ? "在宅エンティティ: 設定済み" : "在宅エンティティ: 未設定",
          "pill " + (ctx.screen_power_presence_configured ? "pill-ok" : "pill-muted")
        )
      );
      meta.append(
        el(
          "span",
          ctx.screen_power_mode_configured ? "手動モードエンティティ: 設定済み" : "手動モードエンティティ: 未設定",
          "pill " + (ctx.screen_power_mode_configured ? "pill-ok" : "pill-muted")
        )
      );
      body.append(meta);
    }

    // ヘッダーに置いた toggle 自体の比較/エラー表示を必要なときだけ出す
    if (def.toggle && state.drafts.has(def.toggle)) {
      const tItem = state.itemsByKey.get(def.toggle);
      const tRef = state.fieldRefs.get(def.toggle);
      const cmp = el("div", null, "field-compare");
      cmp.hidden = true;
      const errEl = el("div", "", "field-err");
      errEl.hidden = true;
      tRef.compareEl = cmp;
      tRef.errEl = errEl;
      body.append(cmp, errEl);
      if (tItem && tItem.note) body.append(el("p", tItem.note, "note"));
    }

    const basicItems = sectionItems.filter((it) => it.key !== def.toggle && !it.advanced);
    const advItems = sectionItems.filter((it) => it.key !== def.toggle && it.advanced);

    for (const it of basicItems) {
      body.append(buildFieldRow(it, hosts, ctx));
    }

    if (def.id === "agents" && Array.isArray(ctx.extra_agent_servers) && ctx.extra_agent_servers.length > 0) {
      const box = el("div", null, "field-row");
      box.append(el("div", "追加の T3 サーバー(設定ファイル専用・読み取り専用)", "field-label"));
      const list = el("div", null, "extra-list");
      for (const s of ctx.extra_agent_servers) {
        const row = el("div", null, "extra-item");
        row.append(el("span", s.label || s.id, "pill pill-accent"));
        row.append(el("span", s.id, "field-key"));
        row.append(el("span", s.url || "", "mono"));
        list.append(row);
      }
      box.append(list);
      body.append(box);
    }

    if (advItems.length > 0) {
      const det = el("details", null, "advanced");
      det.append(el("summary", "詳細設定 (" + advItems.length + " 項目)"));
      const advBody = el("div");
      for (const it of advItems) advBody.append(buildFieldRow(it, hosts, ctx));
      det.append(advBody);
      body.append(det);
    }

    card.append(body);
    tabBodies[def.tab].append(card);
    state.cardRefs.set(def.id, { card, toggleKey: def.toggle, statePill });
  }

  refreshUIState();
}

function buildSwitch(key, item) {
  const wrap = el("label", null, "switch-wrap");
  const sw = el("span", null, "switch");
  const input = document.createElement("input");
  input.type = "checkbox";
  input.checked = draftBool(key);
  input.disabled = state.saving;
  input.setAttribute("aria-label", item.label || key);
  input.addEventListener("change", () => {
    setDraftValue(key, input.checked);
  });
  sw.append(input, el("span", null, "slider"));
  wrap.append(sw);
  return { wrap, input };
}

function buildFieldRow(item, hosts) {
  const key = String(item.key);
  const inputId = "fld-" + key.replace(/[^a-z0-9_]/gi, "-");
  const row = el("div", null, "field-row");
  const head = el("div", null, "field-head");
  const labelWrap = el("div", null, "field-label");
  if (item.kind === "url" || item.kind === "string" || item.kind === "int" || item.kind === "float" || (item.kind === "select" && Array.isArray(item.options) && item.options.length > 4)) {
    const lblEl = el("label", item.label || key);
    lblEl.htmlFor = inputId;
    labelWrap.append(lblEl);
  } else {
    labelWrap.append(el("span", item.label || key));
  }
  labelWrap.append(el("span", key, "field-key"));
  head.append(labelWrap);

  const flags = el("div", null, "field-flags");
  const unsavedPill = el("span", "未保存", "pill pill-warn");
  unsavedPill.hidden = true;
  const overridePill = el("span", "上書き中", "pill pill-accent");
  overridePill.hidden = true;
  const pendingPill = el("span", "再起動待ち", "pill pill-info");
  pendingPill.hidden = true;
  const resetBtn = el("button", "ファイル値に戻す", "btn-link");
  resetBtn.type = "button";
  resetBtn.hidden = true;
  resetBtn.addEventListener("click", () => resetFieldToFile(key));
  flags.append(unsavedPill, overridePill, pendingPill, resetBtn);
  head.append(flags);
  row.append(head);

  const ref = {
    row,
    kind: item.kind,
    input: null,
    buttons: null,
    unsavedPill: item.kind === "readonly" ? null : unsavedPill,
    overridePill: item.kind === "readonly" ? null : overridePill,
    pendingPill,
    resetBtn: item.kind === "readonly" ? null : resetBtn,
    compareEl: null,
    errEl: null,
  };

  if (item.kind === "readonly") {
    row.append(el("div", formatValue(item, item.effective), "readonly-val mono"));
  } else if (item.kind === "bool") {
    const sw = buildSwitch(key, item);
    sw.wrap.append(el("span", draftBool(key) ? "有効" : "無効"));
    ref.input = sw.input;
    ref.boolText = sw.wrap.lastChild;
    sw.input.addEventListener("change", () => {
      ref.boolText.textContent = sw.input.checked ? "有効" : "無効";
    });
    row.append(sw.wrap);
  } else if (item.kind === "url" || item.kind === "string") {
    const input = document.createElement("input");
    input.id = inputId;
    input.type = "text";
    input.autocomplete = "off";
    input.spellcheck = false;
    input.disabled = state.saving;
    const cur = draftOrFile(key);
    input.value = typeof cur === "string" ? cur : "";
    if (key === "room.forecast_area") input.placeholder = "例: 130010(空なら自動)";
    input.addEventListener("input", () => {
      setDraftValue(key, input.value.trim());
    });
    ref.input = input;
    row.append(input);
  } else if (item.kind === "int" || item.kind === "float") {
    const grp = el("div", null, "input-group num");
    const input = document.createElement("input");
    input.id = inputId;
    input.type = "number";
    input.disabled = state.saving;
    if (typeof item.min === "number") input.min = String(item.min);
    if (typeof item.max === "number") input.max = String(item.max);
    input.step = typeof item.step === "number" ? String(item.step) : item.kind === "int" ? "1" : "any";
    const cur = draftOrFile(key);
    input.value = typeof cur === "number" ? String(cur) : "";
    input.addEventListener("input", () => {
      if (input.value.trim() === "") {
        setDraftValue(key, NaN);
      } else {
        setDraftValue(key, Number(input.value));
      }
    });
    grp.append(input);
    if (item.unit) grp.append(el("span", item.unit, "unit"));
    ref.input = input;
    row.append(grp);

    if (key === "rotation.pause_after_input_secs") {
      const presets = el("div", null, "preset-row");
      const presetBtns = [];
      for (const [lbl, sec] of [["1分", 60], ["3分", 180], ["5分", 300], ["10分", 600]]) {
        const b = el("button", lbl, "btn-sm");
        b.type = "button";
        b.disabled = state.saving;
        b.addEventListener("click", () => {
          input.value = String(sec);
          setDraftValue(key, sec);
        });
        presetBtns.push(b);
        presets.append(b);
      }
      ref.buttons = presetBtns;
      row.append(presets);
    }
  } else if (item.kind === "select") {
    const opts = Array.isArray(item.options) ? item.options : [];
    if (opts.length <= 4) {
      const seg = el("div", null, "seg-group");
      const buttons = [];
      const cur = String(draftOrFile(key) || "");
      for (const opt of opts) {
        const b = el("button", lookup(OPTION_LABELS, opt) || opt, "seg-btn" + (cur === opt ? " selected" : ""));
        b.type = "button";
        b.dataset.value = opt;
        b.disabled = state.saving;
        b.addEventListener("click", () => {
          for (const x of buttons) x.classList.toggle("selected", x.dataset.value === opt);
          setDraftValue(key, opt);
        });
        buttons.push(b);
        seg.append(b);
      }
      ref.buttons = buttons;
      row.append(seg);
    } else {
      const sel = document.createElement("select");
      sel.id = inputId;
      sel.disabled = state.saving;
      const cur = String(draftOrFile(key) || "");
      for (const opt of opts) {
        const o = document.createElement("option");
        o.value = opt;
        o.textContent = lookup(SCREEN_NAMES, opt) || lookup(OPTION_LABELS, opt) || opt;
        sel.append(o);
      }
      sel.value = cur;
      sel.addEventListener("change", () => setDraftValue(key, sel.value));
      ref.input = sel;
      row.append(sel);
    }
  } else if (item.kind === "multi_select") {
    const opts = Array.isArray(item.options) ? item.options : [];
    const grp = el("div", null, "chip-group");
    const buttons = [];
    const curSet = new Set(Array.isArray(draftOrFile(key)) ? draftOrFile(key) : []);
    for (const opt of opts) {
      const b = el("button", lookup(OPTION_LABELS, opt) || opt, "chip-btn" + (curSet.has(opt) ? " selected" : ""));
      b.type = "button";
      b.dataset.value = opt;
      b.disabled = state.saving;
      b.addEventListener("click", () => {
        b.classList.toggle("selected");
        const nextArr = opts.filter((o) => buttons.some((x) => x.dataset.value === o && x.classList.contains("selected")));
        setDraftValue(key, nextArr);
      });
      buttons.push(b);
      grp.append(b);
    }
    ref.buttons = buttons;
    row.append(grp);
  } else if (item.kind === "room_tiles") {
    row.append(buildRoomTilesEditor());
  } else if (item.kind === "rotation_steps") {
    row.append(buildRotationStepsEditor());
  }

  if (item.kind !== "readonly") {
    const cmp = el("div", null, "field-compare");
    cmp.hidden = true;
    const errEl = el("div", "", "field-err");
    errEl.hidden = true;
    ref.compareEl = cmp;
    ref.errEl = errEl;
    row.append(cmp, errEl);
  }
  if (item.note) row.append(el("p", item.note, "note"));
  if (key === "agents.url") {
    const text = hosts.length > 0 ? hosts.join(", ") : "(設定ファイルの接続先だけ)";
    row.append(el("p", "使えるホスト: " + text, "note"));
  }

  state.fieldRefs.set(key, ref);
  return row;
}

function syncControlFromDraft(key) {
  const ref = state.fieldRefs.get(key);
  const d = state.drafts.get(key);
  if (!ref || !d) return;
  if (ref.kind === "bool" && ref.input) {
    ref.input.checked = d.value === true;
    if (ref.boolText) ref.boolText.textContent = ref.input.checked ? "有効" : "無効";
  } else if ((ref.kind === "url" || ref.kind === "string") && ref.input) {
    ref.input.value = typeof d.value === "string" ? d.value : "";
  } else if ((ref.kind === "int" || ref.kind === "float") && ref.input) {
    ref.input.value = typeof d.value === "number" && isFinite(d.value) ? String(d.value) : "";
  } else if (ref.kind === "select") {
    const v = String(d.value || "");
    if (ref.input) ref.input.value = v;
    if (ref.buttons) {
      for (const b of ref.buttons) b.classList.toggle("selected", b.dataset.value === v);
    }
  } else if (ref.kind === "multi_select" && ref.buttons) {
    const curSet = new Set(Array.isArray(d.value) ? d.value : []);
    for (const b of ref.buttons) b.classList.toggle("selected", curSet.has(b.dataset.value));
  } else if (ref.kind === "room_tiles") {
    renderRoomTilesList();
  } else if (ref.kind === "rotation_steps") {
    renderRotationStepsList();
  }
}

// ---- 室内センサータイル編集 + HA センサーピッカー ----

function buildRoomTilesEditor() {
  const root = el("div", null, "card-body");

  const toolbar = el("div", null, "editor-toolbar");
  const countPill = el("span", "0 / " + MAX_ROOM_TILES + " 枚", "pill pill-muted");
  toolbar.append(countPill);

  const right = el("div", null, "editor-toolbar-right");
  const fetchBtn = el("button", state.haLoaded ? "HA センサーを再取得" : "HA からセンサー一覧を取得", "btn-sm");
  fetchBtn.type = "button";
  fetchBtn.addEventListener("click", () => {
    state.haTarget = null;
    state.haPickerOpen = true;
    renderHaPicker();
    fetchHaSensors();
  });
  const addBtn = el("button", "＋ タイルを追加", "btn-sm primary");
  addBtn.type = "button";
  addBtn.addEventListener("click", () => addRoomTile({ label: "", entity: "" }));
  right.append(fetchBtn, addBtn);
  toolbar.append(right);

  const pickerBox = el("div", null, "ha-picker");
  pickerBox.hidden = !state.haPickerOpen;
  const listEl = el("div", null, "tiles-list");

  state.tileCardRefs = { countPill, fetchBtn, addBtn, pickerBox, listEl };
  root.append(toolbar, pickerBox, listEl);

  renderHaPicker();
  renderRoomTilesList();
  return root;
}

function getRoomTilesDraft() {
  const d = state.drafts.get("room.tiles");
  return d && Array.isArray(d.value) ? d.value : [];
}

function addRoomTile(tile) {
  const tiles = deepClone(getRoomTilesDraft());
  if (tiles.length >= MAX_ROOM_TILES) return;
  tiles.push(normTile(tile));
  setDraftValue("room.tiles", tiles);
  renderRoomTilesList();
  if (state.haPickerOpen) renderHaPicker();
}

function updateRoomTile(index, patch) {
  const tiles = deepClone(getRoomTilesDraft());
  if (index < 0 || index >= tiles.length) return;
  const next = Object.assign({}, tiles[index], patch);
  tiles[index] = next;
  setDraftValue("room.tiles", tiles);
  renderRoomTilesLiveBadges();
}

function moveRoomTile(index, delta) {
  const tiles = deepClone(getRoomTilesDraft());
  const to = index + delta;
  if (to < 0 || to >= tiles.length) return;
  const tmp = tiles[index];
  tiles[index] = tiles[to];
  tiles[to] = tmp;
  if (state.haTarget) {
    if (state.haTarget.index === index) state.haTarget.index = to;
    else if (state.haTarget.index === to) state.haTarget.index = index;
  }
  setDraftValue("room.tiles", tiles);
  renderRoomTilesList();
  if (state.haPickerOpen) renderHaPicker();
}

function removeRoomTile(index) {
  const tiles = deepClone(getRoomTilesDraft());
  tiles.splice(index, 1);
  if (state.haTarget) {
    if (state.haTarget.index === index) state.haTarget = null;
    else if (state.haTarget.index > index) state.haTarget.index -= 1;
  }
  setDraftValue("room.tiles", tiles);
  renderRoomTilesList();
  renderHaPicker();
}

function renderRoomTilesLiveBadges() {
  if (!state.tileCardRefs) return;
  for (const node of state.tileCardRefs.listEl.querySelectorAll("[data-live-for]")) {
    const entityId = node.dataset.liveFor || "";
    const s = state.haById.get(entityId);
    if (s) {
      const valText = s.state !== null && s.state !== undefined && s.state !== "" ? s.state : "—";
      node.textContent = "現在値: " + valText + (s.unit && valText !== "—" ? " " + s.unit : "");
      node.hidden = false;
    } else {
      node.hidden = true;
    }
  }
}

function renderRoomTilesList() {
  const refs = state.tileCardRefs;
  if (!refs) return;
  const tiles = getRoomTilesDraft();
  refs.countPill.textContent = tiles.length + " / " + MAX_ROOM_TILES + " 枚";
  refs.addBtn.disabled = state.saving || tiles.length >= MAX_ROOM_TILES;
  refs.listEl.replaceChildren();

  if (tiles.length === 0) {
    refs.listEl.append(el("p", "タイルはまだありません。「＋ タイルを追加」または HA センサー一覧から追加できます。", "note"));
    return;
  }

  tiles.forEach((tile, idx) => {
    const card = el("div", null, "tile-card");
    const head = el("div", null, "tile-head");
    head.append(el("strong", "タイル #" + (idx + 1)));
    const acts = el("div", null, "tile-actions");
    const upBtn = el("button", "↑", "icon-btn");
    upBtn.type = "button";
    upBtn.title = "上へ移動";
    upBtn.disabled = state.saving || idx === 0;
    upBtn.addEventListener("click", () => moveRoomTile(idx, -1));
    const downBtn = el("button", "↓", "icon-btn");
    downBtn.type = "button";
    downBtn.title = "下へ移動";
    downBtn.disabled = state.saving || idx === tiles.length - 1;
    downBtn.addEventListener("click", () => moveRoomTile(idx, 1));
    const delBtn = el("button", "削除", "btn-sm danger");
    delBtn.type = "button";
    delBtn.disabled = state.saving;
    delBtn.addEventListener("click", () => removeRoomTile(idx));
    acts.append(upBtn, downBtn, delBtn);
    head.append(acts);
    card.append(head);

    const grid = el("div", null, "tile-grid");

    // 表示名
    const labelId = "tile-" + idx + "-label";
    const labelField = el("div", null, "tile-field full");
    const lblTitle = el("label", "表示名 (1〜32 文字)");
    lblTitle.htmlFor = labelId;
    labelField.append(lblTitle);
    const labelIn = document.createElement("input");
    labelIn.id = labelId;
    labelIn.type = "text";
    labelIn.value = tile.label || "";
    labelIn.placeholder = "例: リビング温度";
    labelIn.disabled = state.saving;
    labelIn.addEventListener("input", () => updateRoomTile(idx, { label: labelIn.value }));
    labelField.append(labelIn);
    grid.append(labelField);

    // 主センサー
    const entId = "tile-" + idx + "-entity";
    const entField = el("div", null, "tile-field");
    const entTitle = el("label", "主センサー (entity)");
    entTitle.htmlFor = entId;
    entField.append(entTitle);
    const entRow = el("div", null, "sensor-input-row");
    const entIn = document.createElement("input");
    entIn.id = entId;
    entIn.type = "text";
    entIn.autocomplete = "off";
    entIn.spellcheck = false;
    entIn.value = tile.entity || "";
    entIn.placeholder = "sensor.living_temperature";
    entIn.disabled = state.saving;
    const entLive = el("span", "", "sensor-live");
    entLive.dataset.liveFor = tile.entity || "";
    entLive.hidden = true;
    entIn.addEventListener("input", () => {
      const v = entIn.value.trim();
      entLive.dataset.liveFor = v;
      updateRoomTile(idx, { entity: v });
    });
    const entPick = el("button", "選択", "btn-sm");
    entPick.type = "button";
    entPick.disabled = state.saving;
    entPick.addEventListener("click", () => openHaPickerFor(idx, "entity"));
    entRow.append(entIn, entPick);
    entField.append(entRow, entLive);
    grid.append(entField);

    // 補助センサー
    const secId = "tile-" + idx + "-second";
    const secField = el("div", null, "tile-field");
    const secTitle = el("label", "補助センサー (任意・second)");
    secTitle.htmlFor = secId;
    secField.append(secTitle);
    const secRow = el("div", null, "sensor-input-row");
    const secIn = document.createElement("input");
    secIn.id = secId;
    secIn.type = "text";
    secIn.autocomplete = "off";
    secIn.spellcheck = false;
    secIn.value = tile.second || "";
    secIn.placeholder = "sensor.living_humidity";
    secIn.disabled = state.saving;
    const secLive = el("span", "", "sensor-live");
    secLive.dataset.liveFor = tile.second || "";
    secLive.hidden = true;
    secIn.addEventListener("input", () => {
      const v = secIn.value.trim();
      secLive.dataset.liveFor = v;
      updateRoomTile(idx, { second: v });
    });
    const secPick = el("button", "選択", "btn-sm");
    secPick.type = "button";
    secPick.disabled = state.saving;
    secPick.addEventListener("click", () => openHaPickerFor(idx, "second"));
    secRow.append(secIn, secPick);
    secField.append(secRow, secLive);
    grid.append(secField);

    card.append(grid);

    // 閾値・トレンド
    const metrics = el("div", null, "tile-metrics");
    const makeOptNum = (title, field, val, step, placeholder) => {
      const inpId = "tile-" + idx + "-" + field;
      const f = el("div", null, "tile-field");
      const lt = el("label", title);
      lt.htmlFor = inpId;
      f.append(lt);
      const inp = document.createElement("input");
      inp.id = inpId;
      inp.type = "number";
      inp.step = step;
      inp.placeholder = placeholder;
      inp.disabled = state.saving;
      inp.value = typeof val === "number" && isFinite(val) ? String(val) : "";
      inp.addEventListener("input", () => {
        const raw = inp.value.trim();
        const patch = {};
        if (raw === "") patch[field] = undefined;
        else patch[field] = Number(raw);
        updateRoomTile(idx, patch);
      });
      f.append(inp);
      return f;
    };
    metrics.append(makeOptNum("注意閾値 (黄)", "warn", tile.warn, "any", "なし"));
    metrics.append(makeOptNum("警告閾値 (赤)", "alert", tile.alert, "any", "なし"));
    metrics.append(makeOptNum("トレンド (時間)", "trend_hours", tile.trend_hours, "1", "1〜168"));
    card.append(metrics);

    refs.listEl.append(card);
  });
  renderRoomTilesLiveBadges();
}

function openHaPickerFor(index, field) {
  state.haTarget = { index, field };
  state.haPickerOpen = true;
  renderHaPicker();
  if (!state.haLoaded && !state.haLoading) {
    fetchHaSensors();
  }
}

async function fetchHaSensors() {
  if (state.haLoading || !state.loggedIn) return;
  state.haLoading = true;
  state.haError = "";
  renderHaPicker();
  try {
    const r = await api("GET", "/api/v1/admin/ha/sensors", undefined, HA_FETCH_TIMEOUT_MS);
    if (r.status === 401) {
      logout("ログインし直す(トークンが通らなかった)");
      return;
    }
    if (r.status === 200 && r.json) {
      state.haLoaded = true;
      state.haConfigured = r.json.configured === true;
      state.haSensors = Array.isArray(r.json.sensors) ? r.json.sensors : [];
      state.haTotal = typeof r.json.total === "number" ? r.json.total : state.haSensors.length;
      state.haTruncated = r.json.truncated === true;
      state.haById = new Map();
      for (const s of state.haSensors) {
        if (s && typeof s.entity_id === "string") state.haById.set(s.entity_id, s);
      }
      if (state.tileCardRefs) {
        state.tileCardRefs.fetchBtn.textContent = "HA センサーを再取得";
      }
      renderRoomTilesLiveBadges();
    } else {
      state.haError = errorText(r.json, "取得できなかった(" + r.status + ")");
    }
  } catch (_) {
    state.haError = "Home Assistant のセンサー一覧に接続できませんでした";
  } finally {
    state.haLoading = false;
    renderHaPicker();
  }
}

function renderHaPicker() {
  const refs = state.tileCardRefs;
  if (!refs) return;
  const box = refs.pickerBox;
  box.hidden = !state.haPickerOpen;
  if (!state.haPickerOpen) return;

  if (!state.haPickerRefs) {
    const head = el("div", null, "ha-picker-head");
    const targetLabel = el("strong", "");
    const headBtns = el("div", null, "editor-toolbar-right");
    const refreshBtn = el("button", "再取得", "btn-sm");
    refreshBtn.type = "button";
    refreshBtn.addEventListener("click", () => fetchHaSensors());
    const closeBtn = el("button", "閉じる", "btn-sm");
    closeBtn.type = "button";
    closeBtn.addEventListener("click", () => {
      state.haPickerOpen = false;
      state.haTarget = null;
      box.hidden = true;
    });
    headBtns.append(refreshBtn, closeBtn);
    head.append(targetLabel, headBtns);

    const filters = el("div", null, "ha-picker-filters");
    const searchIn = document.createElement("input");
    searchIn.type = "text";
    searchIn.placeholder = "名前・entity_id・種類(temperature, co2 など)で絞り込み";
    searchIn.value = state.haSearch;
    searchIn.addEventListener("input", () => {
      state.haSearch = searchIn.value;
      renderHaSensorRows();
    });
    const numLabel = el("label", null, "ha-filter-check");
    const numCheck = document.createElement("input");
    numCheck.type = "checkbox";
    numCheck.checked = state.haNumericOnly;
    numCheck.addEventListener("change", () => {
      state.haNumericOnly = numCheck.checked;
      renderHaSensorRows();
    });
    numLabel.append(numCheck, el("span", "数値センサーのみ"));
    filters.append(searchIn, numLabel);

    const info = el("div", "", "note");
    const list = el("div", null, "ha-sensor-list");
    box.replaceChildren(head, filters, info, list);
    state.haPickerRefs = { targetLabel, refreshBtn, info, list };
  }

  const p = state.haPickerRefs;
  if (state.haTarget) {
    const kindName = state.haTarget.field === "second" ? "補助センサー" : "主センサー";
    p.targetLabel.textContent = "タイル #" + (state.haTarget.index + 1) + " の" + kindName + "を選択";
  } else {
    p.targetLabel.textContent = "HA センサー一覧(新規タイルに追加)";
  }
  p.refreshBtn.disabled = state.haLoading;
  renderHaSensorRows();
}

function renderHaSensorRows() {
  const p = state.haPickerRefs;
  if (!p) return;
  p.list.replaceChildren();

  if (state.haLoading) {
    p.info.textContent = "Home Assistant からセンサー一覧を取得中…";
    return;
  }
  if (state.haError) {
    p.info.textContent = "エラー: " + state.haError;
    return;
  }
  if (!state.haLoaded) {
    p.info.textContent = "まだ取得していません。";
    return;
  }
  if (state.haConfigured === false) {
    p.info.textContent = "Home Assistant の URL が設定ファイルに未設定のため、一覧を取得できません。";
    return;
  }

  const q = state.haSearch.trim().toLowerCase();
  const filtered = state.haSensors.filter((s) => {
    if (state.haNumericOnly && s.numeric !== true) return false;
    if (q === "") return true;
    const hay = [s.friendly_name || "", s.entity_id || "", s.device_class || "", s.unit || ""]
      .join(" ")
      .toLowerCase();
    return hay.includes(q);
  });

  const truncMsg = state.haTruncated ? "(上限 500 件まで取得)" : "";
  p.info.textContent = "表示 " + filtered.length + " / 取得 " + state.haSensors.length + " 件" + truncMsg;

  if (filtered.length === 0) {
    const empty = el("div", "条件に合うセンサーがありません。", "ha-sensor-row");
    p.list.append(empty);
    return;
  }

  const tilesFull = getRoomTilesDraft().length >= MAX_ROOM_TILES;
  for (const s of filtered) {
    const row = el("div", null, "ha-sensor-row");
    const info = el("div", null, "ha-sensor-info");
    info.append(el("div", s.friendly_name || s.entity_id, "ha-sensor-name"));
    const sub = el("div", null, "ha-sensor-sub");
    sub.append(el("span", s.entity_id, "mono"));
    if (s.device_class) sub.append(el("span", s.device_class, "pill pill-muted"));
    info.append(sub);

    const valText = s.state !== null && s.state !== undefined && s.state !== "" ? s.state : "—";
    const val = el("div", valText + (s.unit && valText !== "—" ? " " + s.unit : ""), "ha-sensor-val");
    const btn = el("button", state.haTarget ? "セット" : "＋ 追加", "btn-sm primary");
    btn.type = "button";
    btn.disabled = state.saving || (!state.haTarget && tilesFull);
    btn.addEventListener("click", () => {
      const safeName = Array.from(String(s.friendly_name || s.entity_id)).slice(0, 32).join("");
      if (state.haTarget) {
        const patch = {};
        patch[state.haTarget.field] = s.entity_id;
        // 主センサー選択時、表示名が空なら自動で friendly_name を入れる
        const curTiles = getRoomTilesDraft();
        const t = curTiles[state.haTarget.index];
        if (state.haTarget.field === "entity" && t && (!t.label || t.label.trim() === "")) {
          patch.label = safeName;
        }
        updateRoomTile(state.haTarget.index, patch);
        state.haTarget = null;
        state.haPickerOpen = false;
        renderRoomTilesList();
        renderHaPicker();
      } else {
        addRoomTile({
          label: safeName,
          entity: s.entity_id,
        });
        renderHaSensorRows();
      }
    });
    row.append(info, val, btn);
    p.list.append(row);
  }
}

// ---- 自動巡回ステップエディタ + タイムライン ----

function buildRotationStepsEditor() {
  const root = el("div", null, "card-body");

  const timelineBox = el("div", null, "timeline-box");
  const tlSummary = el("div", null, "timeline-summary");
  const tlBar = el("div", null, "timeline-bar");
  const tlLegend = el("div", null, "timeline-legend");
  timelineBox.append(tlSummary, tlBar, tlLegend);

  const listEl = el("div", null, "steps-list");
  const foot = el("div", null, "editor-toolbar");
  const addBtn = el("button", "＋ ステップを追加", "btn-sm primary");
  addBtn.type = "button";
  addBtn.addEventListener("click", () => {
    const steps = deepClone(getRotationStepsDraft());
    if (steps.length >= MAX_ROTATION_STEPS) return;
    steps.push({ screen: "photo", secs: 60, skip_if_empty: false });
    setDraftValue("rotation.steps", steps);
    renderRotationStepsList();
  });
  foot.append(addBtn);

  state.rotationRefs = { tlSummary, tlBar, tlLegend, listEl, addBtn };
  root.append(timelineBox, listEl, foot);
  renderRotationStepsList();
  renderRotationTimeline();
  return root;
}

function getRotationStepsDraft() {
  const d = state.drafts.get("rotation.steps");
  return d && Array.isArray(d.value) ? d.value : [];
}

function updateRotationStep(idx, patch) {
  const steps = deepClone(getRotationStepsDraft());
  if (idx < 0 || idx >= steps.length) return;
  steps[idx] = Object.assign({}, steps[idx], patch);
  setDraftValue("rotation.steps", steps);
}

function moveRotationStep(idx, delta) {
  const steps = deepClone(getRotationStepsDraft());
  const to = idx + delta;
  if (to < 0 || to >= steps.length) return;
  const tmp = steps[idx];
  steps[idx] = steps[to];
  steps[to] = tmp;
  setDraftValue("rotation.steps", steps);
  renderRotationStepsList();
}

function removeRotationStep(idx) {
  const steps = deepClone(getRotationStepsDraft());
  steps.splice(idx, 1);
  setDraftValue("rotation.steps", steps);
  renderRotationStepsList();
}

function renderRotationTimeline() {
  const refs = state.rotationRefs;
  if (!refs) return;
  const steps = getRotationStepsDraft();
  let total = 0;
  let activeTotal = 0;
  let skippedCount = 0;
  const seenScreens = [];

  refs.tlBar.replaceChildren();
  for (const st of steps) {
    const secs = typeof st.secs === "number" && isFinite(st.secs) && st.secs > 0 ? st.secs : 0;
    const enabled = screenEnabledOnNextBoot(st.screen);
    const isSkipped = enabled === false;
    total += secs;
    if (!isSkipped) activeTotal += secs;
    else skippedCount += 1;
    if (!seenScreens.includes(st.screen)) seenScreens.push(st.screen);

    const seg = el("div", "", "tl-seg sc-" + st.screen + (isSkipped ? " is-skipped" : ""));
    seg.style.flexGrow = String(Math.max(1, secs));
    seg.title = (lookup(SCREEN_SHORT, st.screen) || st.screen) + " " + formatDuration(secs) + (isSkipped ? " (無効のためスキップ)" : "");
    refs.tlBar.append(seg);
  }

  refs.tlSummary.replaceChildren();
  refs.tlSummary.append(el("strong", "1 周: " + formatDuration(activeTotal) + " (" + steps.length + " ステップ)"));
  if (skippedCount > 0) {
    refs.tlSummary.append(el("span", "無効画面 " + skippedCount + " 件はスキップ(全合計 " + formatDuration(total) + ")", "pill pill-warn"));
  } else {
    refs.tlSummary.append(el("span", "すべて有効", "pill pill-ok"));
  }

  refs.tlLegend.replaceChildren();
  for (const sc of seenScreens) {
    const li = el("span", null, "legend-item");
    li.append(el("span", null, "legend-dot sc-" + sc));
    li.append(el("span", lookup(SCREEN_SHORT, sc) || sc));
    refs.tlLegend.append(li);
  }

  refs.addBtn.disabled = state.saving || steps.length >= MAX_ROTATION_STEPS;

  // 別タブで画面の有効/無効が変わったときも、既存ステップ行の [無効] 表記と警告バッジを揃える
  for (const row of refs.listEl.querySelectorAll(".step-row")) {
    const sel = row.querySelector("select.step-screen");
    if (!sel) continue;
    for (const opt of sel.options) {
      const base = lookup(SCREEN_NAMES, opt.value);
      if (base) {
        const en = screenEnabledOnNextBoot(opt.value);
        opt.textContent = base + (en === false ? " [無効]" : "");
      }
    }
    const badge = row.querySelector(".step-skip-warn");
    if (badge) badge.hidden = screenEnabledOnNextBoot(sel.value) !== false;
  }
}

function renderRotationStepsList() {
  const refs = state.rotationRefs;
  if (!refs) return;
  const steps = getRotationStepsDraft();
  const it = state.itemsByKey.get("rotation.steps");
  const allScreens = (it && Array.isArray(it.options) ? it.options : null) || Object.keys(SCREEN_NAMES);
  refs.listEl.replaceChildren();

  if (steps.length === 0) {
    refs.listEl.append(el("p", "ステップがありません。「＋ ステップを追加」から追加してください。", "note"));
    renderRotationTimeline();
    return;
  }

  steps.forEach((st, idx) => {
    const row = el("div", null, "step-row");
    const main = el("div", null, "step-main");
    main.append(el("span", String(idx + 1), "step-idx"));

    const sel = document.createElement("select");
    sel.className = "step-screen";
    sel.setAttribute("aria-label", "ステップ " + (idx + 1) + " の画面");
    sel.disabled = state.saving;
    for (const sc of Object.keys(SCREEN_NAMES)) {
      const opt = document.createElement("option");
      opt.value = sc;
      const en = screenEnabledOnNextBoot(sc);
      opt.textContent = (lookup(SCREEN_NAMES, sc) || sc) + (en === false ? " [無効]" : "");
      sel.append(opt);
    }
    if (!allScreens.includes(st.screen) && !lookup(SCREEN_NAMES, st.screen)) {
      const opt = document.createElement("option");
      opt.value = st.screen;
      opt.textContent = st.screen;
      sel.append(opt);
    }
    sel.value = st.screen;
    const warnBadge = el("span", "実行時にスキップ", "pill pill-warn step-skip-warn");
    warnBadge.hidden = screenEnabledOnNextBoot(st.screen) !== false;
    sel.addEventListener("change", () => {
      updateRotationStep(idx, { screen: sel.value });
      warnBadge.hidden = screenEnabledOnNextBoot(sel.value) !== false;
    });

    const secWrap = el("div", null, "step-secs");
    const secIn = document.createElement("input");
    secIn.type = "number";
    secIn.min = "5";
    secIn.max = "86400";
    secIn.step = "1";
    secIn.setAttribute("aria-label", "ステップ " + (idx + 1) + " の表示秒数");
    secIn.disabled = state.saving;
    secIn.value = typeof st.secs === "number" ? String(st.secs) : "";
    secIn.addEventListener("input", () => {
      const v = secIn.value.trim() === "" ? NaN : Number(secIn.value);
      updateRotationStep(idx, { secs: v });
    });
    secWrap.append(secIn, el("span", "秒", "unit"));

    const skipLabel = el("label", null, "step-skip");
    const skipCb = document.createElement("input");
    skipCb.type = "checkbox";
    skipCb.checked = st.skip_if_empty === true;
    skipCb.disabled = state.saving;
    skipCb.addEventListener("change", () => updateRotationStep(idx, { skip_if_empty: skipCb.checked }));
    skipLabel.append(skipCb, el("span", "空なら飛ばす"));

    const acts = el("div", null, "step-actions");
    const upBtn = el("button", "↑", "icon-btn");
    upBtn.type = "button";
    upBtn.disabled = state.saving || idx === 0;
    upBtn.addEventListener("click", () => moveRotationStep(idx, -1));
    const downBtn = el("button", "↓", "icon-btn");
    downBtn.type = "button";
    downBtn.disabled = state.saving || idx === steps.length - 1;
    downBtn.addEventListener("click", () => moveRotationStep(idx, 1));
    const delBtn = el("button", "削除", "btn-sm danger");
    delBtn.type = "button";
    delBtn.disabled = state.saving;
    delBtn.addEventListener("click", () => removeRotationStep(idx));
    acts.append(upBtn, downBtn, delBtn);

    main.append(sel, secWrap, skipLabel, acts);

    const sub = el("div", null, "step-sub");
    const presets = el("div", null, "preset-row");
    for (const [lbl, sec] of [["30s", 30], ["60s", 60], ["5m", 300], ["10m", 600]]) {
      const b = el("button", lbl, "btn-sm");
      b.type = "button";
      b.disabled = state.saving;
      b.addEventListener("click", () => {
        secIn.value = String(sec);
        updateRotationStep(idx, { secs: sec });
      });
      presets.append(b);
    }
    sub.append(presets, warnBadge);

    row.append(main, sub);
    refs.listEl.append(row);
  });
  renderRotationTimeline();
}

// ---- 保存 payload 構築 ----

function buildOverlayPayload() {
  const overlay = {};
  for (const [key, d] of state.drafts) {
    if (!d.overridden) continue;
    const parts = key.split(".");
    if (parts.length !== 2 || !/^[a-z0-9_]+$/.test(parts[0]) || !/^[a-z0-9_]+$/.test(parts[1])) continue;
    if (!Object.prototype.hasOwnProperty.call(overlay, parts[0])) overlay[parts[0]] = {};
    let val = deepClone(d.value);
    if (d.item.kind === "url" || d.item.kind === "string") {
      val = typeof val === "string" ? val.trim() : "";
    } else if (d.item.kind === "room_tiles") {
      val = Array.isArray(val) ? val.map(normTile) : [];
    } else if (d.item.kind === "rotation_steps") {
      val = Array.isArray(val) ? val.map(normStep) : [];
    }
    overlay[parts[0]][parts[1]] = val;
  }
  return overlay;
}

function setFormBusy(busy) {
  for (const name of ["screens", "rotation", "system", "power"]) {
    const panel = document.querySelector('.tab-panel[data-panel="' + name + '"]');
    if (panel) panel.inert = busy;
  }
  for (const ref of state.fieldRefs.values()) {
    if (ref.input) ref.input.disabled = busy;
    if (ref.buttons) {
      for (const b of ref.buttons) b.disabled = busy;
    }
    if (ref.resetBtn) ref.resetBtn.disabled = busy;
  }
  if (state.tileCardRefs) {
    state.tileCardRefs.fetchBtn.disabled = busy;
    renderRoomTilesList();
  }
  if (state.haPickerOpen) renderHaPicker();
  if (state.rotationRefs) renderRotationStepsList();
  $("save").disabled = busy;
  $("save").textContent = busy ? "保存中…" : "保存";
  $("discard").disabled = busy || countUnsaved() === 0;
  $("reload").disabled = busy;
  $("header-reload").disabled = busy;
}

async function saveConfig() {
  if (state.saving || !state.loggedIn) return;
  const errs = validateAll();
  refreshUIState();
  const result = $("save-result");
  if (errs.size > 0) {
    const firstKey = errs.keys().next().value;
    const firstDraft = state.drafts.get(firstKey);
    if (firstDraft) switchTab(tabForSection(firstDraft.item.section));
    showBand(result, "入力エラーが " + errs.size + " 件あります: " + errs.get(firstKey), "error");
    return;
  }

  const body = { generation: state.formGeneration, overlay: buildOverlayPayload() };
  state.saving = true;
  setFormBusy(true);
  hideBand(result);
  try {
    const r = await api("PUT", "/api/v1/admin/config", body);
    if (r.status === 204) {
      showBand(result, "保存しました。再起動すると反映されます。", "ok");
      await reloadForm(true);
    } else if (r.status === 401) {
      logout("ログインし直す(トークンが通らなかった)");
    } else if (r.status === 409) {
      state.stale = true;
      $("stale").hidden = false;
      showBand(result, errorText(r.json, "上書きファイルが変わっている") + "。読み直してからやり直してください", "warn");
    } else if (r.status === 429) {
      const n = r.json && typeof r.json.retry_after_s === "number" ? r.json.retry_after_s : 1;
      showBand(result, "操作が続いています。" + Math.ceil(n) + " 秒後にもう一度保存してください", "warn");
    } else if (r.status === 400) {
      showBand(result, errorText(r.json, "入力が正しくありません"), "error");
    } else {
      showBand(result, errorText(r.json, "保存できなかった(" + r.status + ")"), "error");
    }
  } catch (_) {
    showBand(result, "接続できない。保存できたか分からないので、読み直して確認してください", "error");
  } finally {
    state.saving = false;
    setFormBusy(false);
  }
}

async function reloadForm(afterSave) {
  for (let i = 0; i < 4; i += 1) {
    const ov = await fetchOverview();
    if (!afterSave && state.saving) return false;
    if (ov) {
      buildForm(ov);
      renderLive(ov);
      return true;
    }
    if (!state.loggedIn) return false;
    await new Promise((resolve) => setTimeout(resolve, 600));
  }
  return false;
}

// ---- 再起動 ----

async function requestRestart() {
  if (state.restartWaiting || !state.loggedIn) return;
  const msg = countUnsaved() > 0
    ? "保存していない入力が " + countUnsaved() + " 件あります。それは反映されません。キオスクを再起動しますか?"
    : "キオスクを再起動しますか?";
  if (!window.confirm(msg)) return;
  const result = $("restart-result");
  hideBand(result);
  $("restart").disabled = true;
  $("bar-restart").disabled = true;
  try {
    const r = await api("POST", "/api/v1/admin/restart");
    if (r.status === 202) {
      state.restartWaiting = true;
      state.restartPrevUptime = state.lastOverview && typeof state.lastOverview.uptime_s === "number" ? state.lastOverview.uptime_s : Infinity;
      state.restartStartedAt = Date.now();
      showBand(result, "再起動中…", "info");
      $("restart-reason").textContent = "再起動を待っている";
      switchTab("overview");
      setTimeout(poll, RESTART_CHECK_MS);
    } else if (r.status === 401) {
      logout("ログインし直す(トークンが通らなかった)");
    } else if (r.status === 429) {
      const n = r.json && typeof r.json.retry_after_s === "number" ? "あと " + Math.ceil(r.json.retry_after_s) + " 秒" : "しばらく";
      showBand(result, errorText(r.json, "今は再起動できない") + "(" + n + "待つ)", "warn");
      if (state.lastOverview) updateRestartControls(state.lastOverview);
    } else if (r.status === 409) {
      showBand(result, errorText(r.json, "今は再起動できない"), "warn");
      if (state.lastOverview) updateRestartControls(state.lastOverview);
    } else {
      showBand(result, errorText(r.json, "再起動できなかった(" + r.status + ")"), "error");
      if (state.lastOverview) updateRestartControls(state.lastOverview);
    }
  } catch (_) {
    showBand(result, "接続できない。再起動の指示が届いたか分からない", "error");
    if (state.lastOverview) updateRestartControls(state.lastOverview);
  }
}

// ---- イベント ----

$("save").addEventListener("click", saveConfig);
$("discard").addEventListener("click", () => {
  if (countUnsaved() === 0) return;
  if (!window.confirm("未保存の変更を破棄して、読み込み時の状態に戻しますか?")) return;
  discardAllChanges();
});
$("toggle-diff").addEventListener("click", () => {
  state.diffOpen = !state.diffOpen;
  $("diff-drawer").hidden = !state.diffOpen;
  if (state.diffOpen) renderDiffList();
});
$("diff-close").addEventListener("click", () => {
  state.diffOpen = false;
  $("diff-drawer").hidden = true;
});
async function handleReloadClick() {
  if (state.saving || !state.loggedIn) return;
  if (countUnsaved() > 0 && !window.confirm("未保存の変更があります。破棄して最新の状態を読み直しますか?")) return;
  hideBand($("save-result"));
  const ok = await reloadForm(false);
  if (!ok && state.loggedIn && !state.saving) setStatus("読み直せなかった。もう一度押してください", "warn");
}

$("reload").addEventListener("click", handleReloadClick);
$("header-reload").addEventListener("click", handleReloadClick);
$("restart").addEventListener("click", requestRestart);
$("bar-restart").addEventListener("click", requestRestart);

$("login-form").addEventListener("submit", (ev) => {
  ev.preventDefault();
  const token = $("token").value.trim();
  if (token === "") return;
  $("token").value = "";
  startSession(token, false);
});

$("logout").addEventListener("click", () => {
  if (countUnsaved() > 0 && !window.confirm("未保存の変更があります。破棄してログアウトしますか?")) return;
  logout(null);
});

(function init() {
  const saved = sessionStorage.getItem(TOKEN_KEY);
  if (saved) startSession(saved, true);
})();
