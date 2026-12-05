// llmcluster dashboard — vanilla JS, no framework

const $ = (sel) => document.querySelector(sel);
const state = {
  selected: null,
  models: [],
  hosts: {},
};

// ── helpers ───────────────────────────────────────────────────

function fmtGB(bytes) {
  if (!bytes) return "0 GB";
  return (bytes / 1073741824).toFixed(1) + " GB";
}

function tierColor(tier) {
  const map = { trivial: "#10B981", normal: "#3B82F6", heavy: "#C9963C", extreme: "#EF4444" };
  return map[tier] || "#64748B";
}

// ── data fetch ────────────────────────────────────────────────

async function fetchState() {
  try {
    const resp = await fetch("/api/state");
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    const data = await resp.json();
    renderState(data);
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
    return await resp.json();
  } catch (err) {
    console.error(`action ${name} failed:`, err);
    return { error: String(err) };
  }
}

// ── rendering ──────────────────────────────────────────────────

function renderState(data) {
  renderStatusStrip(data);
  renderMemoryMap(data);
  renderModelCards(data);
  renderBackends(data);
}

function renderStatusStrip(data) {
  const strip = $("#host-chips");
  strip.innerHTML = "";
  for (const [key, host] of Object.entries(data.hosts || {})) {
    const chip = document.createElement("span");
    if (host.error) {
      // Check if this is a manual backend (expected to be down)
      const meta = (data.models_meta || {})[key];
      const isManual = meta?.manual || key.includes("mtplx");
      chip.className = "chip " + (isManual ? "dim" : "err");
      chip.textContent = `${host.host || key}: ${isManual ? "manual" : "unreachable"}`;
    } else {
      const loaded = (host.models || []).length;
      const totalMem = (host.models || []).reduce((s, m) => {
        const meta = (data.models_meta || {})[m.id] || {};
        return s + (m.size_gb || meta.memory_gb || 0);
      }, 0);
      chip.className = "chip " + (loaded > 0 ? "ok" : "dim");
      chip.textContent = `${host.host || key}: ${loaded > 0 ? `${totalMem.toFixed(0)} GB loaded` : "idle"}`;
    }
    strip.appendChild(chip);
  }
  if (data.router) {
    const rc = $("#router-status");
    rc.textContent = `router: ${data.router.status || "—"} · ${data.router.auto_routed || 0} auto`;
    rc.className = "chip ok";
  }
}

function renderMemoryMap(data) {
  const container = $("#hosts");
  container.innerHTML = "";
  for (const [key, host] of Object.entries(data.hosts || {})) {
    const block = document.createElement("div");
    block.className = "host-block";

    const header = document.createElement("div");
    header.className = "host-header";
    const loadedCount = (host.models || []).length;
    const totalMem = (host.models || []).reduce((s, m) => s + (m.size_gb || 0), 0);
    header.innerHTML = `
      <span class="host-name">${host.host || key}</span>
      <span class="host-meta">${host.backend || ""} ${loadedCount > 0 ? `· ${totalMem.toFixed(0)} GB in memory` : "· idle"}</span>
    `;
    block.appendChild(header);

    const bar = document.createElement("div");
    bar.className = "mem-bar";

    if (host.error) {
      const seg = document.createElement("div");
      seg.className = "mem-segment free";
      const isManual = key.includes("mtplx") || (data.models_meta || {})[key]?.manual;
      seg.textContent = isManual ? "manual backend — not running" : `error: ${host.error}`;
      seg.style.color = isManual ? "var(--text-dim)" : "var(--red)";
      bar.appendChild(seg);
    } else if (host.models && host.models.length > 0) {
      for (const model of host.models) {
        const seg = document.createElement("div");
        seg.className = "mem-segment model";
        const meta = (data.models_meta || {})[model.id] || {};
        const mem = model.size_gb || (meta.memory_gb) || 0;
        const tier = getTierForModel(model.id, data);
        seg.style.width = `${Math.max(mem * 2, 4)}%`;
        seg.style.background = tierColor(tier) + "22";
        seg.style.borderColor = tierColor(tier) + "55";
        seg.innerHTML = `<span class="label">${model.id.split("/").pop()} · ${mem}GB</span>`;
        seg.onclick = () => selectModel(model.id);
        bar.appendChild(seg);
      }
      const free = document.createElement("div");
      free.className = "mem-segment free";
      free.textContent = "free";
      bar.appendChild(free);
    } else {
      const free = document.createElement("div");
      free.className = "mem-segment free";
      free.textContent = "no models loaded";
      bar.appendChild(free);
    }
    block.appendChild(bar);

    const footer = document.createElement("div");
    footer.className = "host-footer";
    const status = host.error
      ? `<span style="color:${key.includes("mtplx") ? "var(--text-dim)" : "var(--red)"}">${key.includes("mtplx") ? "manual" : host.error}</span>`
      : `${(host.models || []).length} loaded`;
    footer.innerHTML = `<span>${status}</span><span>${host.control_url || ""}</span>`;
    block.appendChild(footer);

    container.appendChild(block);
  }
}

function getTierForModel(modelId, data) {
  const tiers = data.models_meta?.routing?.tiers || {};
  for (const [tier, members] of Object.entries(tiers)) {
    if (members.includes(modelId)) return tier;
  }
  return "normal";
}

function getModelHost(modelId, data) {
  const meta = (data.models_meta || {})[modelId] || {};
  const placements = meta.placements || [];
  if (placements.length > 0) {
    return `${placements[0].host}/${placements[0].backend}`;
  }
  if (meta.cloud) return "cloud";
  return "—";
}

function renderModelCards(data) {
  const container = $("#model-cards");
  container.innerHTML = "";
  const modelNames = data.models || [];
  for (const name of modelNames) {
    const meta = (data.models_meta || {})[name] || {};
    const isLoaded = isModelLoaded(name, data);
    const host = getModelHost(name, data);
    const card = document.createElement("div");
    card.className = `model-card ${isLoaded ? "" : "unloaded"} ${state.selected === name ? "selected" : ""}`;

    const tier = getTierForModel(name, data);
    card.innerHTML = `
      <span class="model-status ${isLoaded ? "loaded" : "unloaded"}">${isLoaded ? "●" : "○"}</span>
      <span class="model-name">${name}</span>
      <span class="model-meta" style="color:${tierColor(tier)}">${tier}</span>
      <span class="model-meta">${host}</span>
      <span class="model-meta">${meta.memory_gb ? meta.memory_gb + " GB" : ""}</span>
      <span class="model-actions">
        ${isLoaded ? `<button class="btn small danger" data-action="unload" data-model="${name}">kill</button>` : `<button class="btn small" data-action="ensure" data-model="${name}">load</button>`}
      </span>
    `;
    card.onclick = (e) => {
      if (e.target.tagName === "BUTTON") return;
      state.selected = name;
      renderModelCards(data);
    };
    container.appendChild(card);
  }

  container.querySelectorAll("button[data-action]").forEach((btn) => {
    btn.onclick = async (e) => {
      e.stopPropagation();
      const action = btn.dataset.action;
      const model = btn.dataset.model;
      addActivity(`${action}: ${model}`);
      btn.disabled = true;
      btn.textContent = "…";
      const result = await doAction(action, { model });
      addActivity(`${action}: ${model} → ${result.body?.status || result.error || "done"}`);
      btn.disabled = false;
      fetchState();
    };
  });
}

function isModelLoaded(name, data) {
  for (const host of Object.values(data.hosts || {})) {
    if (host.models) {
      for (const m of host.models) {
        if (m.id === name) return true;
      }
    }
  }
  return false;
}

function renderBackends(data) {
  const container = $("#backend-status");
  container.innerHTML = "";
  for (const [key, host] of Object.entries(data.hosts || {})) {
    const chip = document.createElement("div");
    chip.className = "backend-chip";
    const up = !host.error;
    const isManual = key.includes("mtplx") || (data.models_meta || {})[key]?.manual;
    chip.innerHTML = `
      <span class="backend-dot ${up ? "up" : (isManual ? "" : "down")}" ${!up && isManual ? 'style="background:var(--text-dim)"' : ""}></span>
      <span>${host.host || key} / ${host.backend || "?"}</span>
      ${!up ? `<span style="color:var(--text-dim);font-size:10px">${isManual ? "manual" : "down"}</span>` : ""}
    `;
    container.appendChild(chip);
  }
}

// ── route test ────────────────────────────────────────────────

$("#route-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const prompt = $("#route-input").value.trim();
  if (!prompt) return;
  const el = $("#route-result");
  el.classList.remove("hidden");
  el.innerHTML = '<span style="color:var(--text-dim)">classifying…</span>';
  const result = await doAction("route-test", { prompt });
  if (result.body) {
    el.innerHTML = `
      <span class="tier">${result.body.tier}</span> →
      <span class="model">${result.body.model}</span>
      <span class="preflight">· ${result.body.preflight} · ${result.body.wait_ms}ms</span>
    `;
    el.style.color = "";
  } else {
    el.textContent = "router unreachable";
    el.style.color = "var(--red)";
  }
});

// ── sweep ─────────────────────────────────────────────────────

$("#sweep-btn").onclick = async () => {
  addActivity("sweep triggered");
  const result = await doAction("sweep", { idle_minutes: 0 });
  const unloaded = result.body?.unloaded || [];
  addActivity(`sweep: ${unloaded.length} model(s) unloaded`);
  fetchState();
};

// ── activity feed ──────────────────────────────────────────────

const feed = $("#activity-feed");
function addActivity(text) {
  const entry = document.createElement("div");
  entry.className = "feed-entry";
  const ts = new Date().toLocaleTimeString("en-GB", { hour12: false });
  entry.innerHTML = `<span class="ts">${ts}</span>${text}`;
  feed.prepend(entry);
  while (feed.children.length > 50) {
    feed.removeChild(feed.lastChild);
  }
}

// ── keyboard ────────────────────────────────────────────────

document.addEventListener("keydown", (e) => {
  if (e.target.tagName === "INPUT" || e.target.tagName === "TEXTAREA") return;
  switch (e.key) {
    case "k":
      if (state.selected) doAction("unload", { model: state.selected }).then(fetchState);
      break;
    case "l":
      if (state.selected) doAction("ensure", { model: state.selected }).then(fetchState);
      break;
    case "s":
      doAction("sweep", { idle_minutes: 0 }).then(fetchState);
      break;
    case "r":
      e.preventDefault();
      $("#route-input").focus();
      break;
    case "?":
      alert("k=kill selected · l=load selected · s=sweep · r=route test · click model to select");
      break;
  }
});

// ── init ─────────────────────────────────────────────────────

fetchState();
setInterval(fetchState, 3000);
addActivity("dashboard connected");
