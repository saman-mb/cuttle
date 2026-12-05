// llmcluster dashboard — vanilla JS, no framework.
// One block per machine; gauges are true-scale (resident GB / host capacity).

const $ = (sel) => document.querySelector(sel);
const TIER_ORDER = ["trivial", "normal", "heavy", "extreme"];
const TIER_COLOR = { trivial: "#3ECF8E", normal: "#5B9DF5", heavy: "#E0B252", extreme: "#F0716E" };

const state = { selected: null, lastSnapshot: "", idleMinutes: 15 };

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
  for (const t of TIER_ORDER) {
    if ((tiers[t] || []).includes(name)) return t;
  }
  return null;
}

// Index the live state once per render so every panel shares the same numbers.
function buildIndex(data) {
  const meta = data.models_meta || {};
  const siteHosts = data.site_hosts || {};
  const idToName = {};       // "host/backend/model_id" -> site model name
  const loadedIds = new Set();
  const caps = {};           // "host/backend" -> {load, unload}
  const machines = {};       // host -> { backends: [...], loaded: [...] }

  for (const [name, m] of Object.entries(meta)) {
    for (const p of m.placements || []) {
      idToName[`${p.host}/${p.backend}/${p.model_id}`] = name;
    }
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

// ── data fetch ────────────────────────────────────────────────

async function fetchState() {
  try {
    const resp = await fetch("/api/state");
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    const data = await resp.json();
    const snapshot = JSON.stringify([
      data.hosts, data.models, data.router, data.routing,
      data.models_meta, data.site_hosts, data.idle_minutes, data.controller,
    ]);
    if (snapshot !== state.lastSnapshot) {
      state.lastSnapshot = snapshot;
      renderState(data);
    }
  } catch (err) {
    console.error("state fetch failed:", err);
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
    console.error(`action ${name} failed:`, err);
    return { ok: false, httpStatus: 0, body: { error: String(err) } };
  }
}

// ── rendering ─────────────────────────────────────────────────

function renderState(data) {
  const idx = buildIndex(data);
  renderTopbar(data, idx);
  renderMachines(data, idx);
  renderRoster(data, idx);
}

function renderTopbar(data, idx) {
  state.idleMinutes = data.idle_minutes ?? 15;
  $("#sweep-btn").title = `Unload models idle ${state.idleMinutes}+ min on backends that report activity (s)`;
  const hosts = Object.keys(idx.machines);
  const resident = hosts.reduce((s, h) => s + idx.machines[h].resident, 0);
  const capacity = hosts.reduce((s, h) => s + idx.machines[h].capacity, 0);
  const down = data.controller === "unreachable";
  $("#fleet-summary").textContent = down
    ? "controller unreachable"
    : `${hosts.length} machines · ${fmtGB(resident)} GB resident · ${fmtGB(capacity)} GB capacity`;

  const cs = $("#controller-status");
  cs.textContent = down ? "controller unreachable" : "controller ok";
  cs.className = "status-pill " + (down ? "err" : "ok");

  const rc = $("#router-status");
  if (data.router) {
    rc.textContent = `router ok · ${data.router.auto_routed || 0} auto-routed`;
    rc.className = "status-pill ok";
  } else {
    rc.textContent = "router unreachable";
    rc.className = "status-pill err";
  }
}

function renderMachines(data, idx) {
  const container = $("#machines");
  container.innerHTML = "";

  if (!Object.keys(idx.machines).length) {
    const down = data.controller === "unreachable";
    container.innerHTML = `<div class="empty-state">${down
      ? "The controller is unreachable. Fleet state is unavailable until it reconnects."
      : "No machines configured. Add hosts and backends to site.yaml."}</div>`;
    return;
  }

  for (const [host, machine] of Object.entries(idx.machines)) {
    const cap = machine.capacity;
    const el = document.createElement("article");
    el.className = "machine";

    const spec = machine.spec;
    const hw = spec.chip ? prettyChip(spec.chip) : spec.gpu ? `GPU ${spec.gpu}` : "";
    const specLine = [hw, spec.os, `${fmtGB(spec.memory_gb || cap)} GB`].filter(Boolean).join(" · ");

    // head
    const head = document.createElement("div");
    head.className = "machine-head";
    head.innerHTML = `
      <div>
        <span class="machine-name">${esc(host)}</span>
        <span class="machine-spec">${esc(specLine)}</span>
      </div>
      <div class="machine-readout">
        <span class="readout-num">${fmtGB(machine.resident)}</span><span class="readout-cap">/ ${fmtGB(cap)} GB</span>
      </div>`;
    el.appendChild(head);

    // gauge — true scale
    const track = document.createElement("div");
    track.className = "gauge-track";
    const narrow = [];
    for (const m of machine.loaded) {
      const pct = (m.mem / cap) * 100;
      const seg = document.createElement("div");
      seg.className = "gauge-seg";
      const color = TIER_COLOR[m.tier] || "#77839C";
      seg.style.setProperty("--seg", color);
      seg.style.width = `${Math.max(pct, 0.6)}%`;
      seg.title = `${m.name} · ${fmtGB(m.mem)} GB`;
      if (pct >= 7) {
        seg.innerHTML = `<span class="seg-label">${esc(m.name)} · ${fmtGB(m.mem)} GB</span>`;
      } else {
        narrow.push({ ...m, color });
      }
      seg.onclick = () => selectModel(m.name);
      track.appendChild(seg);
    }
    const free = document.createElement("div");
    free.className = "gauge-free";
    free.textContent = machine.loaded.length ? `${fmtGB(cap - machine.resident)} GB free` : "no models loaded";
    track.appendChild(free);
    el.appendChild(track);

    // ruler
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

    // legend for segments too narrow to label
    if (narrow.length) {
      const legend = document.createElement("div");
      legend.className = "gauge-legend";
      for (const m of narrow) {
        const item = document.createElement("span");
        item.className = "legend-item";
        item.innerHTML = `<span class="legend-dot" style="--seg:${m.color}"></span>${esc(m.name)} · ${fmtGB(m.mem)} GB`;
        legend.appendChild(item);
      }
      el.appendChild(legend);
    }

    // backends live inside the machine
    const backends = document.createElement("div");
    backends.className = "machine-backends";
    for (const b of machine.backends) {
      const line = document.createElement("span");
      let cls, status;
      if (b.error && b.manual) { cls = "manual"; status = "manual · not running"; }
      else if (b.error) { cls = "down"; status = "unreachable"; }
      else if (b.count > 0) { cls = "up"; status = `${b.count} loaded`; }
      else { cls = "idle"; status = "idle"; }
      line.className = `backend-line ${cls}`;
      line.innerHTML = `<span class="backend-dot"></span>${esc(b.backend)} <em>${esc(status)}</em>`;
      line.title = b.error || "";
      backends.appendChild(line);
    }
    el.appendChild(backends);

    container.appendChild(el);
  }
}

function renderRoster(data, idx) {
  const container = $("#model-rows");
  container.innerHTML = "";
  const unknown = data.controller === "unreachable";
  const names = [...Object.keys(idx.meta)];
  for (const n of data.models || []) if (!names.includes(n)) names.push(n);

  for (const name of names) {
    const meta = idx.meta[name] || {};
    const loaded = idx.isLoaded(name);
    const tier = tierOf(name, data);
    const color = TIER_COLOR[tier] || "#77839C";
    const placements = meta.placements || [];
    const place = meta.cloud ? "cloud"
      : placements.length ? `${placements[0].host}/${placements[0].backend}${placements.length > 1 ? ` +${placements.length - 1}` : ""}`
      : "—";

    const row = document.createElement("div");
    row.className = `model-row ${loaded && !unknown ? "" : "unloaded"} ${state.selected === name ? "selected" : ""}`;
    row.tabIndex = 0;
    row.setAttribute("role", "button");
    row.setAttribute("aria-pressed", state.selected === name ? "true" : "false");
    const dotClass = meta.cloud ? "cloud" : unknown ? "unknown" : loaded ? "loaded" : "unloaded";
    const dotTitle = meta.cloud ? "cloud model — always available, no local memory"
      : unknown ? "controller unreachable — state unknown"
      : loaded ? "loaded in local memory" : "not loaded";
    const pill = meta.embedding ? `<span class="tier-pill">embed</span>`
      : tier ? `<span class="tier-pill" style="--seg:${color}">${tier}</span>`
      : `<span class="tier-pill">—</span>`;
    row.innerHTML = `
      <span class="model-dot ${dotClass}" title="${esc(dotTitle)}"></span>
      <span class="model-name" title="${esc(name)}">${esc(name)}</span>
      ${pill}
      <span class="model-place">${esc(place)}</span>
      <span class="model-size">${meta.memory_gb ? fmtGB(meta.memory_gb) + " GB" : ""}</span>
      ${actionCell(name, meta, loaded, idx, unknown)}`;
    row.onclick = (e) => {
      if (e.target.tagName === "BUTTON") return;
      selectModel(name);
    };
    row.onkeydown = (e) => {
      if (e.key !== "Enter" && e.key !== " ") return;
      e.preventDefault();
      selectModel(name);
    };
    container.appendChild(row);
  }

  container.querySelectorAll("button[data-action]").forEach((btn) => {
    btn.onclick = async (e) => {
      e.stopPropagation();
      const action = btn.dataset.action;
      const model = btn.dataset.model;
      const verb = action === "ensure" ? "load" : "unload";
      addActivity(`${verb}: ${model}`);
      btn.disabled = true;
      btn.textContent = "…";
      const result = await doAction(action, { model });
      if (result.ok) {
        addActivity(`${verb}: ${model} → ${result.body?.status || "done"}`);
      } else {
        addActivity(`${verb} failed: ${result.body?.error || "HTTP " + result.httpStatus}`, true);
      }
      state.lastSnapshot = "";
      fetchState();
    };
  });
}

function actionCell(name, meta, loaded, idx, unknown = false) {
  if (meta.cloud) return `<span class="model-place">always on</span>`;
  if (unknown) return `<span class="model-place">unknown</span>`;
  const placement = (meta.placements || [])[0];
  if (!placement) return "";
  const caps = idx.caps[`${placement.host}/${placement.backend}`] || {};
  const manual = !!idx.siteHosts[placement.host]?.backend?.[placement.backend]?.manual;
  if (manual) return `<span class="model-place">manual</span>`;
  if (loaded && caps.unload) {
    return `<button class="btn small danger" data-action="unload" data-model="${esc(name)}">Unload</button>`;
  }
  if (!loaded && caps.load) {
    return `<button class="btn small" data-action="ensure" data-model="${esc(name)}">Load</button>`;
  }
  return `<span class="model-place">${loaded ? "loaded" : "on demand"}</span>`;
}

function selectModel(name) {
  state.selected = state.selected === name ? null : name;
  state.lastSnapshot = "";
  fetchState();
}

// ── route test ────────────────────────────────────────────────

$("#route-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const prompt = $("#route-input").value.trim();
  if (!prompt) return;
  const el = $("#route-result");
  el.classList.remove("hidden");
  el.innerHTML = '<span class="preflight">classifying…</span>';
  const result = await doAction("route-test", { prompt });
  if (result.body?.model) {
    const tier = result.body.tier;
    const color = TIER_COLOR[tier] || "#77839C";
    el.innerHTML = `
      <span class="tier-pill" style="--seg:${color}">${esc(tier)}</span>
      <span class="arrow">→</span>
      <span class="model">${esc(result.body.model)}</span>
      <span class="preflight">${esc(result.body.preflight)} · ${result.body.wait_ms} ms</span>`;
    addActivity(`route: ${tier} → ${result.body.model}`);
  } else {
    el.innerHTML = `<span class="preflight" style="color:var(--red)">route failed: ${esc(result.body?.error || "HTTP " + result.httpStatus)}</span>`;
  }
});

// ── free memory (sweep) ───────────────────────────────────────

async function freeMemory() {
  const idle = state.idleMinutes ?? 15;
  addActivity(`free memory: unloading models idle ${idle}+ min`);
  const result = await doAction("sweep", { idle_minutes: idle });
  const unloaded = result.body?.unloaded || [];
  const freed = unloaded.filter((u) => u.id && !u.error).map((u) => u.id);
  const failed = unloaded.filter((u) => u.error);
  if (!result.ok) {
    addActivity(`free memory failed: ${result.body?.error || "HTTP " + result.httpStatus}`, true);
  } else if (freed.length) {
    addActivity(`freed: ${freed.join(", ")}`);
  } else if (failed.length) {
    addActivity(`free memory failed: ${failed.map((u) => u.id || u.backend).join(", ")}`, true);
  } else {
    addActivity("nothing idle to unload");
  }
  state.lastSnapshot = "";
  fetchState();
}

$("#sweep-btn").onclick = freeMemory;

// ── activity feed ─────────────────────────────────────────────

const feed = $("#activity-feed");
function addActivity(text, isError = false) {
  const entry = document.createElement("div");
  entry.className = "feed-entry" + (isError ? " err" : "");
  const ts = new Date().toLocaleTimeString("en-GB", { hour12: false });
  entry.innerHTML = `<span class="ts">${ts}</span>${esc(text)}`;
  feed.prepend(entry);
  while (feed.children.length > 50) feed.removeChild(feed.lastChild);
}

// ── keyboard ──────────────────────────────────────────────────

async function quickAction(action) {
  if (!state.selected) return;
  const model = state.selected;
  const verb = action === "ensure" ? "load" : "unload";
  addActivity(`${verb}: ${model}`);
  const result = await doAction(action, { model });
  if (result.ok) addActivity(`${verb}: ${model} → ${result.body?.status || "done"}`);
  else addActivity(`${verb} failed: ${result.body?.error || "HTTP " + result.httpStatus}`, true);
  state.lastSnapshot = "";
  fetchState();
}

document.addEventListener("keydown", (e) => {
  if (e.metaKey || e.ctrlKey || e.altKey) return; // never hijack browser shortcuts (⌘R, ⌘F, …)
  if (e.target.tagName === "INPUT" || e.target.tagName === "TEXTAREA") return;
  switch (e.key) {
    case "k":
      quickAction("unload");
      break;
    case "l":
      quickAction("ensure");
      break;
    case "s":
      freeMemory();
      break;
    case "r":
      e.preventDefault();
      $("#route-input").focus();
      break;
    case "?":
      alert("k = unload selected · l = load selected · s = free memory · r = route test · click a model to select");
      break;
  }
});

// ── init ──────────────────────────────────────────────────────

fetchState();
setInterval(fetchState, 3000);
addActivity("dashboard connected");