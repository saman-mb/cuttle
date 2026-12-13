// cuttle dashboard — vanilla JS, no framework.
// Plain-language states, true-scale memory, live chart, visible action results.

const $ = (sel) => document.querySelector(sel);
const TIER_ORDER = ["trivial", "normal", "heavy", "extreme"];
const TIER_COLOR = { trivial: "#10A26C", normal: "#179ED1", heavy: "#E0B252", extreme: "#B6616D" };

const state = {
  selected: null,
  lastSnapshot: "",
  idleMinutes: 15,
  filter: "",
  history: [],          // {t, v} resident GB samples
  chartPoints: [],
  idx: null,
  data: null,
  configLoaded: false,
  settingsCfg: null,
  available: [],
  lastGoodFetch: 0,     // client epoch ms of the last successful /api/state
};

// ── helpers ───────────────────────────────────────────────────

const esc = (s) => String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));

function fmtGB(n) {
  const v = Math.round(n * 10) / 10;
  return v % 1 === 0 ? v.toFixed(0) : v.toFixed(1);
}

function prettyChip(chip) {
  return chip.split("-").map((w) => (w.length <= 3 ? w.toUpperCase() : w[0].toUpperCase() + w.slice(1))).join(" ");
}

function tierOf(name, data) {
  const tiers = data.routing?.tiers || {};
  for (const t of TIER_ORDER) if ((tiers[t] || []).includes(name)) return t;
  return null;
}

function buildIndex(data) {
  const meta = data.models_meta || {};
  const siteHosts = data.site_hosts || {};
  const idToName = {};
  const loadedIds = new Set();
  const caps = {};
  const machines = {};

  for (const [name, m] of Object.entries(meta)) {
    for (const p of m.placements || []) idToName[`${p.host}/${p.backend}/${p.model_id}`] = name;
  }

  for (const [key, b] of Object.entries(data.hosts || {})) {
    const host = b.host || key.split("/")[0];
    const backend = b.backend || key.split("/")[1] || "?";
    const machine = (machines[host] ||= { backends: [], loaded: [] });
    caps[`${host}/${backend}`] = b.capabilities || {};
    const manual = !!(siteHosts[host]?.backend?.[backend]?.manual);
    machine.backends.push({ key, backend, manual, error: b.error || null, count: (b.models || []).length });
    if (b.error) continue;
    for (const m of b.models || []) {
      const id = `${host}/${backend}/${m.id}`;
      loadedIds.add(id);
      const name = idToName[id] || m.id;
      const mem = m.size_gb || meta[name]?.memory_gb || 0;
      machine.loaded.push({ id: m.id, name, mem, tier: tierOf(name, data) });
    }
  }

  for (const [host, machine] of Object.entries(machines)) {
    const spec = siteHosts[host] || {};
    machine.capacity = spec.ceiling_gb || spec.memory_gb || 0;
    machine.resident = machine.loaded.reduce((s, m) => s + m.mem, 0);
    if (!machine.capacity) machine.capacity = Math.max(64, Math.ceil(machine.resident * 1.25));
    machine.spec = spec;
    machine.loaded.sort((a, b) => b.mem - a.mem);
  }

  const isLoaded = (name) => {
    const m = meta[name];
    if (m?.cloud) return true;
    return (m?.placements || []).some((p) => loadedIds.has(`${p.host}/${p.backend}/${p.model_id}`));
  };

  return { meta, siteHosts, machines, caps, isLoaded };
}

// Plain-language state for a model row.
function stateOf(name, meta, loaded, idx, unknown) {
  if (meta.cloud) return { key: "cloud", label: "cloud", title: "Hosted remotely. Always available, uses no local memory." };
  if (unknown) return { key: "unknown", label: "unknown", title: "Controller unreachable, so the state can't be read." };
  const p = (meta.placements || [])[0];
  const manual = p && idx.siteHosts[p.host]?.backend?.[p.backend]?.manual;
  if (manual) return { key: "manual", label: "manual start", title: "This engine has no control API. Start it yourself; the app can't load or unload it yet." };
  if (loaded) return { key: "loaded", label: "loaded", title: "In memory now and ready to answer." };
  const caps = p ? idx.caps[`${p.host}/${p.backend}`] || {} : {};
  if (!caps.load) return { key: "auto", label: "auto-loads", title: "This backend starts the model itself when a request arrives. No manual load needed." };
  return { key: "unloaded", label: "not loaded", title: "Not in memory. Load it to make it ready." };
}

// ── toasts ────────────────────────────────────────────────────

const toastBox = document.createElement("div");
toastBox.id = "toasts";
document.body.appendChild(toastBox);

function toast(text, kind = "ok") {
  const el = document.createElement("div");
  el.className = `toast ${kind}`;
  el.textContent = text;
  toastBox.appendChild(el);
  setTimeout(() => {
    el.classList.add("out");
    setTimeout(() => el.remove(), 300);
  }, 4200);
}

// ── stale-data banner ────────────────────────────────────────
// Shown when /api/state fails or the controller feed is unreachable; the
// numbers on screen are then the last good ones, so say how old they are.

function humanAge(ms) {
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 60) return `${s}s`;
  return `${Math.floor(s / 60)}m${String(s % 60).padStart(2, "0")}s`;
}

function showStaleBanner(text) {
  const el = $("#stale-banner");
  el.textContent = text;
  el.classList.remove("hidden");
}

function hideStaleBanner() {
  $("#stale-banner").classList.add("hidden");
}

// ── data ──────────────────────────────────────────────────────

async function fetchState() {
  try {
    const resp = await fetch("/api/state");
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    const data = await resp.json();
    state.data = data;
    state.idx = buildIndex(data);
    state.lastGoodFetch = Date.now();

    const resident = Object.values(state.idx.machines).reduce((s, m) => s + m.resident, 0);
    if (data.controller !== "unreachable") {
      hideStaleBanner();
      state.history.push({ t: Date.now(), v: resident });
      if (state.history.length > 200) state.history.shift();
    } else {
      const lu = data.lastUpdated || {};
      showStaleBanner(
        lu.ts
          ? `Controller state fetch failed — controller unreachable. Fleet numbers are from ${lu.age} ago.`
          : "Controller state fetch failed — controller unreachable. No successful fleet update since the dashboard started."
      );
    }
    renderChart();

    const snapshot = JSON.stringify([
      data.hosts, data.models, data.router, data.routing,
      data.models_meta, data.site_hosts, data.idle_minutes, data.controller,
    ]);
    if (snapshot !== state.lastSnapshot) {
      state.lastSnapshot = snapshot;
      renderState(data);
    }
  } catch (err) {
    // The page keeps the last good numbers; name the failure and its age.
    console.error("state fetch failed:", err);
    const age = state.lastGoodFetch ? humanAge(Date.now() - state.lastGoodFetch) : null;
    showStaleBanner(
      `Dashboard data fetch failed (${err.message || err}) — showing last good data${age ? ` from ${age} ago` : ""}. Retrying…`
    );
  }
}

async function doAction(name, payload = {}) {
  try {
    const resp = await fetch(`/api/action/${name}`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
    const data = await resp.json().catch(() => ({}));
    return { ok: resp.ok, httpStatus: resp.status, body: data.body ?? data };
  } catch (err) {
    return { ok: false, httpStatus: 0, body: { error: String(err) } };
  }
}

// ── rendering ─────────────────────────────────────────────────

function renderState(data) {
  const idx = state.idx;
  renderHealth(data);
  renderKPIs(data, idx);
  renderMachines(data, idx);
  renderTierDist(data);
  renderRoster(data, idx);
  $("#sweep-btn").title = `Reclaim memory: unload oMLX models idle ${state.idleMinutes}+ min, and llama-swap models (they reload on demand). Cloud and manual engines are untouched.`;
}

function renderHealth(data) {
  const down = data.controller === "unreachable";
  const cs = $("#controller-status");
  cs.className = "health " + (down ? "err" : "ok");
  cs.querySelector(".health-label").textContent = down ? "controller offline" : "controller online";
  const rc = $("#router-status");
  rc.className = "health " + (data.router ? "ok" : "err");
  rc.querySelector(".health-label").textContent = data.router ? "router online" : "router offline";
}

function renderKPIs(data, idx) {
  const hosts = Object.entries(idx.machines);
  const online = hosts.filter(([, m]) => m.backends.some((b) => !b.error)).length;
  const resident = hosts.reduce((s, [, m]) => s + m.resident, 0);
  const capacity = hosts.reduce((s, [, m]) => s + m.capacity, 0);
  const names = Object.keys(idx.meta);
  const loadedCount = names.filter((n) => !idx.meta[n].cloud && idx.isLoaded(n)).length;
  const localCount = names.filter((n) => !idx.meta[n].cloud).length;

  $("#kpi-machines").textContent = `${online}/${hosts.length}`;
  $("#kpi-machines-note").textContent = hosts.length ? "reachable now" : "none configured";
  $("#kpi-memory").textContent = `${fmtGB(resident)} GB`;
  const pct = capacity ? Math.round((resident / capacity) * 100) : 0;
  const note = $("#kpi-memory-note");
  note.textContent = `of ${fmtGB(capacity)} GB · ${pct}% used`;
  note.className = "kpi-note " + (pct > 85 ? "warn" : "good");
  $("#kpi-models").textContent = `${loadedCount}/${localCount}`;
  $("#kpi-models-note").textContent = "local models in memory";
  $("#kpi-auto").textContent = data.router ? String(data.router.auto_routed || 0) : "—";
  $("#kpi-auto-note").textContent = data.router
    ? `preflight p95 ${data.router.preflight_p95_ms ?? 0} ms`
    : "router offline";
}

function renderMachines(data, idx) {
  const container = $("#machines");
  container.innerHTML = "";
  if (!Object.keys(idx.machines).length) {
    container.innerHTML = `<div class="empty-state">${data.controller === "unreachable"
      ? "The controller is offline, so machine state can't be read. It will reconnect automatically."
      : "No machines configured yet. Add hosts and backends to cluster.yaml."}</div>`;
    return;
  }

  for (const [host, machine] of Object.entries(idx.machines)) {
    const cap = machine.capacity;
    const el = document.createElement("article");
    el.className = "machine";
    const spec = machine.spec;
    const hw = spec.chip ? prettyChip(spec.chip) : spec.gpu ? `GPU ${spec.gpu}` : "";
    const specLine = [hw, spec.os, `${fmtGB(spec.memory_gb || cap)} GB`].filter(Boolean).join(" · ");

    const head = document.createElement("div");
    head.className = "machine-head";
    head.innerHTML = `
      <div>
        <span class="machine-name">${esc(host)}</span>
        <span class="machine-spec">${esc(specLine)}</span>
      </div>
      <div class="machine-readout" title="Memory currently used by loaded models">
        <span class="readout-num">${fmtGB(machine.resident)}</span><span class="readout-cap">/ ${fmtGB(cap)} GB</span>
      </div>`;
    el.appendChild(head);

    const track = document.createElement("div");
    track.className = "gauge-track";
    const narrow = [];
    for (const m of machine.loaded) {
      const pct = (m.mem / cap) * 100;
      const seg = document.createElement("div");
      seg.className = "gauge-seg";
      const color = TIER_COLOR[m.tier] || "#999BA2";
      seg.style.setProperty("--seg", color);
      seg.style.width = `${Math.max(pct, 0.6)}%`;
      seg.title = `${m.name} · ${fmtGB(m.mem)} GB in memory`;
      if (pct >= 7) seg.innerHTML = `<span class="seg-label">${esc(m.name)} · ${fmtGB(m.mem)} GB</span>`;
      else narrow.push({ ...m, color });
      seg.onclick = () => selectModel(m.name);
      track.appendChild(seg);
    }
    const free = document.createElement("div");
    free.className = "gauge-free";
    free.textContent = machine.loaded.length ? `${fmtGB(cap - machine.resident)} GB free` : "no models loaded";
    track.appendChild(free);
    el.appendChild(track);

    const ruler = document.createElement("div");
    ruler.className = "gauge-ruler";
    for (let i = 0; i < 4; i++) {
      const t = document.createElement("span");
      t.textContent = fmtGB((cap * i) / 4);
      ruler.appendChild(t);
    }
    const last = document.createElement("span");
    last.textContent = `${fmtGB(cap)} GB`;
    ruler.appendChild(last);
    el.appendChild(ruler);

    if (narrow.length) {
      const legend = document.createElement("div");
      legend.className = "gauge-legend";
      for (const m of narrow) {
        const item = document.createElement("span");
        item.className = "legend-item";
        item.innerHTML = `<span class="legend-swatch" style="--seg:${m.color}"></span>${esc(m.name)} · ${fmtGB(m.mem)} GB`;
        legend.appendChild(item);
      }
      el.appendChild(legend);
    }

    const backends = document.createElement("div");
    backends.className = "machine-backends";
    for (const b of machine.backends) {
      const line = document.createElement("span");
      let cls, status;
      if (b.error && b.manual) { cls = "manual"; status = "manual start · not running"; }
      else if (b.error) { cls = "down"; status = "offline"; }
      else if (b.count > 0) { cls = "up"; status = `${b.count} loaded`; }
      else { cls = "idle"; status = "idle"; }
      line.className = `backend-line ${cls}`;
      line.innerHTML = `${esc(b.backend)} <em>${esc(status)}</em>`;
      line.title = b.error || "";
      backends.appendChild(line);
    }
    el.appendChild(backends);
    container.appendChild(el);
  }
}

function renderTierDist(data) {
  const box = $("#tier-dist");
  box.innerHTML = "";
  const tiers = data.routing?.tiers || {};
  const total = Math.max(1, ...TIER_ORDER.map((t) => (tiers[t] || []).length));
  for (const t of TIER_ORDER) {
    const members = tiers[t] || [];
    const row = document.createElement("div");
    row.className = "tier-row";
    row.style.setProperty("--seg", TIER_COLOR[t]);
    row.title = members.length ? members.join(", ") : "no models";
    row.innerHTML = `
      <span class="name">${t}</span>
      <span class="tier-bar"><i style="width:${(members.length / total) * 100}%"></i></span>
      <span class="count">${members.length}</span>`;
    box.appendChild(row);
  }
}

function renderRoster(data, idx) {
  const container = $("#model-rows");
  container.innerHTML = "";
  const unknown = data.controller === "unreachable";
  const names = [...Object.keys(idx.meta)];
  for (const n of data.models || []) if (!names.includes(n)) names.push(n);
  const q = state.filter.trim().toLowerCase();
  const shown = names.filter((n) => !q || n.toLowerCase().includes(q));
  $("#models-sub").textContent = q
    ? `${shown.length} of ${names.length} match “${state.filter.trim()}”`
    : "load, unload, and see where each model runs";

  for (const name of shown) {
    const meta = idx.meta[name] || {};
    const loaded = idx.isLoaded(name);
    const tier = tierOf(name, data);
    const color = TIER_COLOR[tier] || "#999BA2";
    const placements = meta.placements || [];
    const place = meta.cloud ? "cloud"
      : placements.length ? `${placements[0].host}/${placements[0].backend}${placements.length > 1 ? ` +${placements.length - 1}` : ""}`
      : "—";
    const st = stateOf(name, meta, loaded, idx, unknown);

    const row = document.createElement("div");
    row.className = `model-row ${st.key === "loaded" || st.key === "cloud" ? "" : "unloaded"} ${state.selected === name ? "selected" : ""}`;
    row.tabIndex = 0;
    row.setAttribute("role", "button");
    row.setAttribute("aria-pressed", state.selected === name ? "true" : "false");
    const pill = meta.embedding ? `<span class="tier-pill">embed</span>`
      : tier ? `<span class="tier-pill" style="--seg:${color}">${tier}</span>`
      : `<span class="tier-pill">—</span>`;
    row.innerHTML = `
      <span class="model-name" title="${esc(name)}">${esc(name)}</span>
      <span class="state ${st.key}" title="${esc(st.title)}">${st.label}</span>
      ${pill}
      <span class="model-place" title="${esc(place)}">${esc(place)}</span>
      <span class="model-size">${meta.memory_gb ? fmtGB(meta.memory_gb) + " GB" : ""}</span>
      ${actionCell(name, meta, loaded, idx, unknown)}`;
    row.onclick = (e) => { if (e.target.tagName !== "BUTTON") selectModel(name); };
    row.onkeydown = (e) => {
      if (e.key === "Enter" || e.key === " ") { e.preventDefault(); selectModel(name); }
    };
    container.appendChild(row);
  }

  container.querySelectorAll("button[data-action]").forEach((btn) => {
    btn.onclick = (e) => {
      e.stopPropagation();
      modelAction(btn.dataset.model, btn.dataset.action, btn);
    };
  });
}

function actionCell(name, meta, loaded, idx, unknown) {
  if (meta.cloud) return `<span class="model-place">always on</span>`;
  if (unknown) return `<span class="model-place">—</span>`;
  const p = (meta.placements || [])[0];
  if (!p) return "";
  const caps = idx.caps[`${p.host}/${p.backend}`] || {};
  const manual = idx.siteHosts[p.host]?.backend?.[p.backend]?.manual;
  if (manual) return `<span class="model-place">start engine</span>`;
  if (loaded && caps.unload) {
    return `<button class="btn small danger" data-action="unload" data-model="${esc(name)}" title="Remove ${esc(name)} from ${esc(p.host)} memory">Unload</button>`;
  }
  if (!loaded && caps.load) {
    return `<button class="btn small" data-action="ensure" data-model="${esc(name)}" title="Load ${esc(name)} into ${esc(p.host)} memory">Load</button>`;
  }
  return `<span class="model-place">${loaded ? "loaded" : "auto"}</span>`;
}

function selectModel(name) {
  state.selected = state.selected === name ? null : name;
  state.lastSnapshot = "";
  fetchState();
}

// ── actions ───────────────────────────────────────────────────

async function modelAction(name, action, btn) {
  const verb = action === "ensure" ? "Load" : "Unload";
  const where = (state.idx?.meta[name]?.placements || [])[0]?.host || "";
  if (btn) { btn.disabled = true; btn.textContent = "…"; }
  addActivity(`${verb.toLowerCase()} ${name}${where ? ` on ${where}` : ""}`);
  const result = await doAction(action, { model: name });
  if (result.ok) {
    const status = result.body?.status || "done";
    const msg = status === "not_loaded" ? `${name} was already unloaded` : `${verb === "Load" ? "Loaded" : "Unloaded"} ${name}${where ? ` on ${where}` : ""}`;
    toast(msg, "ok");
    addActivity(msg);
  } else {
    const msg = `${verb} failed: ${result.body?.error || "HTTP " + result.httpStatus}`;
    toast(msg, "err");
    addActivity(msg, true);
  }
  state.lastSnapshot = "";
  fetchState();
}

async function freeMemory() {
  const btn = $("#sweep-btn");
  btn.disabled = true;
  btn.textContent = "Checking…";
  const idle = state.idleMinutes ?? 15;
  const result = await doAction("sweep", { idle_minutes: idle });
  btn.disabled = false;
  btn.textContent = "Free memory";
  const entries = result.body?.unloaded || [];
  const freed = entries.filter((u) => u.id && !u.error);
  const failed = entries.filter((u) => u.error);
  if (!result.ok) {
    const msg = `Free memory failed: ${result.body?.error || "HTTP " + result.httpStatus}`;
    toast(msg, "err"); addActivity(msg, true);
  } else if (freed.length) {
    const gb = freed.reduce((s, u) => s + (u.memory_gb || 0), 0);
    const names = freed.map((u) => u.model || u.id).join(", ");
    const msg = `Freed ${fmtGB(gb)} GB — unloaded ${names}`;
    toast(msg, "ok"); addActivity(msg);
  } else if (failed.length) {
    const msg = `Free memory failed: ${failed.map((u) => u.id || u.backend).join(", ")}`;
    toast(msg, "err"); addActivity(msg, true);
  } else {
    const msg = "Nothing to free: no idle or swappable models are loaded.";
    toast(msg, "ok"); addActivity(msg);
  }
  state.lastSnapshot = "";
  fetchState();
}

$("#sweep-btn").onclick = freeMemory;

async function unloadAll() {
  const ok = confirm(
    "Unload every model?\n\n" +
    "• oMLX: models with active requests and pinned models are kept.\n" +
    "• llama-swap: running models stop immediately and reload on demand.\n" +
    "• Cloud and manual engines are untouched."
  );
  if (!ok) return;
  const btn = $("#unload-all-btn");
  btn.disabled = true;
  btn.textContent = "Unloading…";
  const result = await doAction("unload-all");
  btn.disabled = false;
  btn.textContent = "Unload all";

  if (!result.ok) {
    const msg = `Unload all failed: ${result.body?.error || "HTTP " + result.httpStatus}`;
    toast(msg, "err"); addActivity(msg, true);
  } else {
    const unloaded = result.body?.unloaded || [];
    const busy = result.body?.busy || [];
    const skipped = result.body?.skipped || [];
    const errors = result.body?.errors || [];
    const freed = result.body?.freed_gb || 0;
    let msg = unloaded.length
      ? `Unloaded ${unloaded.length} model${unloaded.length === 1 ? "" : "s"} — freed ${fmtGB(freed)} GB`
      : "No models to unload";
    if (busy.length) msg += ` · kept ${busy.length} busy`;
    if (skipped.length) msg += ` · kept ${skipped.length} pinned`;
    if (errors.length) msg += ` · ${errors.length} error${errors.length === 1 ? "" : "s"}`;
    toast(msg, busy.length || errors.length ? "err" : "ok");
    addActivity(msg, busy.length > 0 || errors.length > 0);
  }
  state.lastSnapshot = "";
  fetchState();
}

$("#unload-all-btn").onclick = unloadAll;

// ── settings ──────────────────────────────────────────────────

async function postConfig(path, payload) {
  try {
    const resp = await fetch(path, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
    const body = await resp.json().catch(() => ({}));
    return { ok: resp.ok, status: resp.status, body };
  } catch (err) {
    return { ok: false, status: 0, body: { errors: [String(err)] } };
  }
}

async function loadConfig(force = false) {
  if (state.configLoaded && !force) return;
  const resp = await fetch("/api/config");
  const body = await resp.json().catch(() => ({}));
  if (!resp.ok) {
    showConfigErrors(body.errors || ["Could not read cluster.yaml"]);
    return;
  }
  state.configLoaded = true;
  renderSettings(body);
}

function renderSettings(cfg) {
  state.settingsCfg = cfg;
  $("#settings-path").textContent = cfg.path || "";
  const tiers = cfg.data.routing?.tiers || {};
  const policy = cfg.data.routing?.policy || {};
  const names = Object.keys(cfg.data.models || {});

  const head = `<div class="matrix-row head"><span>Model</span>${TIER_ORDER.map((t) => `<span class="matrix-cell">${t}</span>`).join("")}</div>`;
  const rows = names.map((name) => {
    const cells = TIER_ORDER.map((t) => {
      const on = (tiers[t] || []).includes(name) ? "checked" : "";
      return `<span class="matrix-cell"><input type="checkbox" data-model="${esc(name)}" data-tier="${t}" ${on} aria-label="${esc(name)} in ${t}"></span>`;
    }).join("");
    return `<div class="matrix-row"><span class="m-name" title="${esc(name)}">${esc(name)}</span>${cells}</div>`;
  }).join("");
  $("#tier-matrix").innerHTML = head + rows;

  $("#policy-idle").value = policy.idle_minutes ?? 15;
  $("#policy-headroom").value = policy.headroom_gb ?? 8;
  const sel = $("#policy-tier");
  sel.innerHTML = TIER_ORDER.map((t) =>
    `<option value="${t}" ${policy.default_tier === t ? "selected" : ""}>${t}</option>`).join("");

  $("#config-yaml").value = cfg.yaml || "";
  showConfigErrors([]);
}

function showConfigErrors(errors) {
  const box = $("#config-errors");
  if (!errors || !errors.length) { box.classList.add("hidden"); box.textContent = ""; return; }
  box.classList.remove("hidden");
  box.textContent = errors.join("\n");
}

function configSaved(result) {
  if (!result.ok) {
    showConfigErrors(result.body?.errors || [result.body?.error || "Save failed"]);
    toast("Settings not saved", "err");
    return;
  }
  showConfigErrors([]);
  const reloadFails = Object.entries(result.body?.reloads || {})
    .filter(([, v]) => v.status !== 200)
    .map(([k]) => k);
  const banner = $("#settings-banner");
  banner.classList.remove("hidden", "ok");
  if (result.body?.litellm_restart_failed) {
    banner.textContent = "Saved. LiteLLM was stopped and failed to restart — proxy may be down. Run `cuttle apply`.";
    banner.classList.remove("ok");
  } else if (result.body?.restart_required) {
    banner.textContent = "Saved. LiteLLM config changed but LiteLLM was not restarted. Run `cuttle apply`.";
    banner.classList.remove("ok");
  } else if (reloadFails.length) {
    banner.textContent = `Saved, but these services did not reload: ${reloadFails.join(", ")}. Restart them to apply.`;
  } else {
    banner.textContent = "Saved. Router and controller reloaded — changes are live.";
    banner.classList.add("ok");
  }
  toast("Settings saved", "ok");
  addActivity("settings updated");
  state.configLoaded = false;
  state.lastSnapshot = "";
  loadConfig(true);
  fetchState();
}

$("#save-tiers").onclick = async () => {
  const tiers = Object.fromEntries(TIER_ORDER.map((t) => [t, []]));
  document.querySelectorAll("#tier-matrix input[type=checkbox]").forEach((cb) => {
    if (cb.checked) tiers[cb.dataset.tier].push(cb.dataset.model);
  });
  configSaved(await postConfig("/api/config/tiers", { tiers }));
};

$("#save-policy").onclick = async () => {
  const policy = {
    idle_minutes: Number($("#policy-idle").value),
    headroom_gb: Number($("#policy-headroom").value),
    default_tier: $("#policy-tier").value,
  };
  configSaved(await postConfig("/api/config/policy", { policy }));
};

// ── add model ─────────────────────────────────────────────────

const modelDialog = $("#model-dialog");

function modelType() {
  return document.querySelector('input[name="model-type"]:checked')?.value || "local";
}

function toggleModelType() {
  const cloud = modelType() === "cloud";
  $("#local-fields").classList.toggle("hidden", cloud);
  $("#cloud-fields").classList.toggle("hidden", !cloud);
}

function updateBackendOptions() {
  const cfg = state.settingsCfg;
  const host = $("#new-host").value;
  const backends = Object.keys(cfg?.data?.hosts?.[host]?.backend || {});
  const sel = $("#new-backend");
  sel.innerHTML = backends.map((b) => `<option value="${esc(b)}">${esc(b)}</option>`).join("");
  if (backends.length) sel.value = backends[0];
  $("#model-file-row").classList.toggle("hidden", sel.value !== "llama_swap");
}

function showModelErrors(errors) {
  const box = $("#model-errors");
  if (!errors || !errors.length) { box.classList.add("hidden"); box.textContent = ""; return; }
  box.classList.remove("hidden");
  box.textContent = errors.join("\n");
}

async function openModelDialog() {
  if (modelDialog.open) return;
  const cfg = state.settingsCfg;
  if (!cfg) return;
  $("#model-form").reset();
  showModelErrors([]);
  toggleModelType();

  const hosts = Object.keys(cfg.data.hosts || {});
  $("#new-host").innerHTML = hosts.map((h) => `<option value="${esc(h)}">${esc(h)}</option>`).join("");
  updateBackendOptions();
  $("#new-model-file").value = "";
  $("#new-model-id").value = "";

  try {
    const resp = await fetch("/api/available-models");
    const data = await resp.json();
    state.available = data.models || [];
    const opts = state.available.map((m, i) =>
      `<option value="${i}">${esc(m.host)}/${esc(m.backend)} · ${esc(m.model_id)}${m.loaded ? " (loaded)" : ""}</option>`).join("");
    $("#detect-model").innerHTML = `<option value="">— choose a detected model (optional) —</option>${opts}`;
    if (data.cloud_defaults) {
      $("#new-api-base").value = data.cloud_defaults.api_base || "";
      $("#new-api-key-env").value = data.cloud_defaults.api_key_env || "";
    }
  } catch (_) {
    state.available = [];
  }

  modelDialog.showModal();
}

$("#add-model-btn").onclick = openModelDialog;
$("#model-cancel").onclick = () => modelDialog.close();
$("#model-cancel-x").onclick = () => modelDialog.close();
document.querySelectorAll('input[name="model-type"]').forEach((r) => r.addEventListener("change", toggleModelType));
$("#new-host").addEventListener("change", updateBackendOptions);
$("#new-backend").addEventListener("change", () => {
  $("#model-file-row").classList.toggle("hidden", $("#new-backend").value !== "llama_swap");
});

$("#detect-model").addEventListener("change", (e) => {
  const item = state.available[Number(e.target.value)];
  if (!item) return;
  $("#new-host").value = item.host;
  updateBackendOptions();
  $("#new-backend").value = item.backend;
  $("#new-model-id").value = item.model_id;
  if (item.memory_gb) $("#new-memory").value = item.memory_gb;
  if (!$("#new-name").value) {
    $("#new-name").value = item.model_id.split("/").pop().replace(/[:. ]+/g, "-").toLowerCase();
  }
  $("#model-file-row").classList.toggle("hidden", item.backend !== "llama_swap");
});

$("#model-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const cloud = modelType() === "cloud";
  const tiers = [...document.querySelectorAll('input[name="new-tier"]:checked')].map((c) => c.value);
  const payload = { name: $("#new-name").value.trim(), cloud, tiers };
  if (cloud) {
    payload.model = $("#new-cloud-model").value.trim();
    payload.api_base = $("#new-api-base").value.trim();
    payload.api_key_env = $("#new-api-key-env").value.trim();
  } else {
    payload.host = $("#new-host").value;
    payload.backend = $("#new-backend").value;
    payload.model_id = $("#new-model-id").value.trim();
    payload.memory_gb = Number($("#new-memory").value);
    payload.model_file = $("#new-model-file").value.trim();
  }
  const btn = $("#model-save");
  btn.disabled = true;
  btn.textContent = "Adding…";
  const result = await postConfig("/api/config/model", payload);
  btn.disabled = false;
  btn.textContent = "Add model";
  if (!result.ok) {
    showModelErrors(result.body?.errors || [result.body?.error || "Could not add model"]);
    return;
  }
  modelDialog.close();
  configSaved(result);
});

$("#reload-config").onclick = () => { state.configLoaded = false; loadConfig(true); toast("Reloaded cluster.yaml from disk", "ok"); };

$("#validate-config").onclick = async () => {
  const result = await postConfig("/api/config/validate", { yaml: $("#config-yaml").value });
  if (result.ok) { showConfigErrors([]); toast("Valid configuration", "ok"); }
  else { showConfigErrors(result.body?.errors || ["Invalid configuration"]); toast("Validation failed", "err"); }
};

$("#save-config").onclick = async () => {
  const result = await postConfig("/api/config", { yaml: $("#config-yaml").value });
  configSaved(result);
};

// ── routing test ──────────────────────────────────────────────

const PREFLIGHT_TEXT = {
  ensure: "will load it first if needed",
  loaded: "already loaded",
  skip: "no load needed",
  fail_open: "controller offline — proceeding anyway",
  unavailable: "not available right now",
};

$("#route-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const prompt = $("#route-input").value.trim();
  if (!prompt) return;
  const el = $("#route-result");
  el.classList.remove("hidden");
  el.innerHTML = '<span class="preflight">Checking routing…</span>';
  const result = await doAction("route-test", { prompt });
  if (result.ok && result.body?.model) {
    const tier = result.body.tier;
    const color = TIER_COLOR[tier] || "#999BA2";
    const wait = result.body.wait_ms || 0;
    const waitText = wait ? `up to ${Math.round(wait / 1000)} s load wait` : "no load wait";
    el.innerHTML = `
      <span class="preflight">Would use</span>
      <span class="model">${esc(result.body.model)}</span>
      <span class="tier-pill" style="--seg:${color}">${esc(tier)}</span>
      <span class="preflight">${esc(PREFLIGHT_TEXT[result.body.preflight] || result.body.preflight)} · ${waitText}</span>`;
    addActivity(`Routing check: ${tier} → ${result.body.model}`);
  } else {
    el.innerHTML = `<span class="preflight" style="color:var(--rose)">Routing check failed: ${esc(result.body?.error || "router offline")}</span>`;
  }
});

// ── chart ─────────────────────────────────────────────────────

function renderChart() {
  const box = $("#chart");
  if (box.closest("[data-view]")?.classList.contains("view-hidden")) return;
  const pts = state.history;
  if (!pts.length) {
    box.innerHTML = '<div class="empty-state">Waiting for the first memory sample…</div>';
    return;
  }
  const W = box.clientWidth || 600;
  const H = 190;
  const padL = 44, padR = 10, padT = 10, padB = 22;
  const now = Date.now();
  const windowMs = 10 * 60 * 1000;
  const t0 = now - windowMs;
  const maxV = Math.max(10, ...pts.map((p) => p.v)) * 1.2;
  const x = (t) => padL + ((Math.max(t, t0) - t0) / windowMs) * (W - padL - padR);
  const y = (v) => padT + (1 - v / maxV) * (H - padT - padB);

  const coords = pts.map((p) => [x(p.t), y(p.v)]);
  state.chartPoints = pts.map((p, i) => ({ ...p, px: coords[i][0], py: coords[i][1] }));
  const line = coords.map(([cx, cy], i) => `${i ? "L" : "M"}${cx.toFixed(1)},${cy.toFixed(1)}`).join(" ");
  const area = `${line} L${coords[coords.length - 1][0].toFixed(1)},${H - padB} L${coords[0][0].toFixed(1)},${H - padB} Z`;

  let grid = "";
  for (let i = 0; i <= 4; i++) {
    const v = (maxV * i) / 4;
    const gy = y(v);
    grid += `<line class="chart-grid" x1="${padL}" y1="${gy}" x2="${W - padR}" y2="${gy}"/>`;
    grid += `<text class="chart-axis" x="${padL - 6}" y="${gy + 3}" text-anchor="end">${fmtGB(v)}</text>`;
  }
  const ticks = [t0, t0 + windowMs / 2, now];
  let xlabels = "";
  for (const t of ticks) {
    const d = new Date(t);
    const label = d.toLocaleTimeString("en-GB", { hour12: false, hour: "2-digit", minute: "2-digit" });
    xlabels += `<text class="chart-axis" x="${x(t)}" y="${H - 6}" text-anchor="middle">${label}</text>`;
  }

  box.innerHTML = `
    <svg viewBox="0 0 ${W} ${H}" preserveAspectRatio="none" role="img" aria-label="Memory in use over the last 10 minutes">
      <defs>
        <linearGradient id="memfill" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="#179ED1" stop-opacity="0.32"/>
          <stop offset="100%" stop-color="#179ED1" stop-opacity="0.02"/>
        </linearGradient>
      </defs>
      ${grid}
      <path d="${area}" fill="url(#memfill)"/>
      <path class="chart-line" d="${line}"/>
      <line id="chart-hover" class="chart-hover" y1="${padT}" y2="${H - padB}" x1="-10" x2="-10"/>
      <circle id="chart-dot" r="3.5" fill="#179ED1" cx="-10" cy="-10"/>
      ${xlabels}
    </svg>
    <div id="chart-tip" class="chart-tip hidden"></div>`;

  const svg = box.querySelector("svg");
  svg.addEventListener("mousemove", (e) => {
    const rect = svg.getBoundingClientRect();
    const px = ((e.clientX - rect.left) / rect.width) * W;
    let best = null;
    for (const p of state.chartPoints) {
      if (!best || Math.abs(p.px - px) < Math.abs(best.px - px)) best = p;
    }
    if (!best) return;
    const hover = box.querySelector("#chart-hover");
    const dot = box.querySelector("#chart-dot");
    hover.setAttribute("x1", best.px); hover.setAttribute("x2", best.px);
    dot.setAttribute("cx", best.px); dot.setAttribute("cy", best.py);
    const tip = box.querySelector("#chart-tip");
    tip.classList.remove("hidden");
    tip.style.left = `${(best.px / W) * rect.width}px`;
    tip.style.top = `${(best.py / H) * rect.height}px`;
    tip.textContent = `${new Date(best.t).toLocaleTimeString("en-GB", { hour12: false })} · ${fmtGB(best.v)} GB`;
  });
  svg.addEventListener("mouseleave", () => {
    box.querySelector("#chart-tip").classList.add("hidden");
    box.querySelector("#chart-hover").setAttribute("x1", -10);
    box.querySelector("#chart-hover").setAttribute("x2", -10);
    box.querySelector("#chart-dot").setAttribute("cx", -10);
  });
}

let resizeTimer;
window.addEventListener("resize", () => {
  clearTimeout(resizeTimer);
  resizeTimer = setTimeout(renderChart, 150);
});

// ── activity ──────────────────────────────────────────────────

const feed = $("#activity-feed");
function addActivity(text, isError = false) {
  const entry = document.createElement("div");
  entry.className = "feed-entry" + (isError ? " err" : "");
  const ts = new Date().toLocaleTimeString("en-GB", { hour12: false });
  entry.innerHTML = `<span class="ts">${ts}</span>${esc(text)}`;
  feed.prepend(entry);
  while (feed.children.length > 60) feed.removeChild(feed.lastChild);
}

// ── views / search / keyboard ─────────────────────────────────

const VIEWS = {
  fleet: ["fleet", "chart-panel"],
  models: ["models"],
  routing: ["routing"],
  activity: ["activity"],
  settings: ["settings"],
};

function setView(name, updateHash = true) {
  if (!VIEWS[name]) name = "fleet";
  state.view = name;
  document.querySelectorAll("[data-view]").forEach((el) =>
    el.classList.toggle("view-hidden", !VIEWS[name].includes(el.id)));
  document.querySelectorAll(".nav-item").forEach((a) =>
    a.classList.toggle("active", a.dataset.section === name));
  if (updateHash) history.replaceState(null, "", "#" + name);
  window.scrollTo({ top: 0 });
  if (name === "fleet") renderChart();
  if (name === "settings" && !state.configLoaded) loadConfig();
}

document.querySelectorAll(".nav-item").forEach((a) => {
  a.addEventListener("click", (e) => {
    e.preventDefault();
    setView(a.dataset.section);
  });
});

window.addEventListener("hashchange", () => setView(location.hash.replace("#", ""), false));

// Collapsible sidebar, remembered across visits.
const navToggle = $("#sidebar-toggle");
function applyNav(collapsed) {
  document.body.classList.toggle("nav-collapsed", collapsed);
  const label = collapsed ? "Expand sidebar" : "Collapse sidebar";
  navToggle.setAttribute("aria-expanded", String(!collapsed));
  navToggle.setAttribute("aria-label", label);
  navToggle.title = label;
  try { localStorage.setItem("cuttle.navCollapsed", collapsed ? "1" : "0"); } catch (_) {}
  renderChart();
}
navToggle.addEventListener("click", () => applyNav(!document.body.classList.contains("nav-collapsed")));
let navCollapsed = false;
try { navCollapsed = localStorage.getItem("cuttle.navCollapsed") === "1"; } catch (_) {}
applyNav(navCollapsed);

$("#model-search").addEventListener("input", (e) => {
  state.filter = e.target.value;
  if (state.view !== "models") setView("models");
  if (state.data) renderRoster(state.data, state.idx);
});
$("#model-search").addEventListener("keydown", (e) => {
  if (e.key === "Escape") { e.target.value = ""; state.filter = ""; if (state.data) renderRoster(state.data, state.idx); e.target.blur(); }
});

document.addEventListener("keydown", (e) => {
  if (e.metaKey || e.ctrlKey || e.altKey) return;
  if (e.target.tagName === "INPUT" || e.target.tagName === "TEXTAREA") return;
  switch (e.key) {
    case "k": if (state.selected) modelAction(state.selected, "unload"); break;
    case "l": if (state.selected) modelAction(state.selected, "ensure"); break;
    case "s": freeMemory(); break;
    case "r": e.preventDefault(); setView("routing"); $("#route-input").focus(); break;
    case "/": e.preventDefault(); $("#model-search").focus(); break;
    case "?": alert("k = unload selected · l = load selected · s = free memory · r = routing test · / = filter models · click a model to select it"); break;
  }
});

// ── init ──────────────────────────────────────────────────────

setView(location.hash.replace("#", "") || "fleet", false);
fetchState();
setInterval(fetchState, 3000);
addActivity("Dashboard connected");