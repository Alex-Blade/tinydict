// TinyDict — settings window logic (vanilla JS, global Tauri API).
const invoke = (cmd, args) => window.__TAURI__.core.invoke(cmd, args);

const $ = (id) => document.getElementById(id);

const STATE_NAMES = {
  Idle: "Ready",
  PreparingModels: "Unpacking models…",
  Recording: "Recording…",
  Processing: "Recognizing…",
  Injecting: "Injecting text…",
};

// Fills the microphone list: "Default (system)" as a separate option +
// devices from list_mics (the system one is marked). preferred is the value
// to keep selected (or null — keep the current one).
async function refreshMics(preferred) {
  const sel = $("micDevice");
  const current = preferred ?? sel.value;
  sel.innerHTML = "";
  const def = document.createElement("option");
  def.value = "default";
  def.textContent = "Default (system)";
  sel.appendChild(def);
  let count = 0;
  try {
    const mics = await invoke("list_mics");
    for (const m of mics) {
      const opt = document.createElement("option");
      opt.value = m.name;
      opt.textContent = m.is_default ? `${m.name} (system)` : m.name;
      sel.appendChild(opt);
      count++;
    }
  } catch {
    /* no devices — only default remains */
  }
  if (count === 0) {
    const none = document.createElement("option");
    none.disabled = true;
    none.textContent = "— no devices found —";
    sel.appendChild(none);
  }
  const wanted = current || "default";
  sel.value = wanted;
  if (sel.value !== wanted) sel.value = "default";
}

async function loadConfig() {
  const cfg = await invoke("get_config");
  $("mode").value = cfg.trigger.mode;
  $("doubleTapKey").value = cfg.trigger.doubleTapKey || "";
  $("combo").value = cfg.trigger.combo || "";
  $("holdKey").value = cfg.trigger.holdKey || "";
  $("language").value = cfg.language;
  $("maxRecordSec").value = cfg.maxRecordSec;
  $("injection").value = cfg.injection;
  $("autostart").checked = !!cfg.autostart;

  await refreshMics(cfg.micDevice || "default");
}

function collectConfig() {
  const combo = $("combo").value.trim();
  return {
    trigger: {
      mode: $("mode").value,
      doubleTapKey: $("doubleTapKey").value.trim() || "RControl",
      combo: combo.length ? combo : null,
      holdKey: $("holdKey").value.trim() || "RControl",
    },
    maxRecordSec: parseInt($("maxRecordSec").value, 10) || 120,
    language: $("language").value,
    injection: $("injection").value,
    micDevice: $("micDevice").value || "default",
    autostart: $("autostart").checked,
  };
}

async function save(e) {
  e.preventDefault();
  const msg = $("save-msg");
  msg.textContent = "Saving…";
  try {
    await invoke("set_config", { config: collectConfig() });
    msg.textContent = "Saved ✓";
    setTimeout(() => (msg.textContent = ""), 2500);
  } catch (err) {
    msg.textContent = `Error: ${err}`;
  }
}

function renderStatus(st) {
  if (!st) return;
  $("state").textContent = STATE_NAMES[st.state] || st.state;
  $("error").textContent = st.last_error || "";
  $("transcript").textContent = st.last_transcript
    ? `Last: ${st.last_transcript}`
    : "";
}

async function init() {
  await loadConfig();
  renderStatus(await invoke("get_status"));
  window.__TAURI__.event.listen("engine-status", (e) => renderStatus(e.payload));
  $("settings").addEventListener("submit", save);
  $("mic-refresh").addEventListener("click", () => refreshMics(null));
}

init();