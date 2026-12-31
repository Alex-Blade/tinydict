// TinyDict — settings window logic (vanilla JS, global Tauri API).
const invoke = (cmd, args) => window.__TAURI__.core.invoke(cmd, args);

const $ = (id) => document.getElementById(id);

const STATE_NAMES = {
  Idle: "Ready",
  PreparingModels: "Unpacking models…",
  Listening: "Listening for wake word…",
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

// ---------------------------------------------------------------------------
// Key-capture buttons (game-style bindings): click the button, press the key,
// see the result. The raw backend value (config.rs key names) lives in
// data-value; the button shows a pretty label.
// ---------------------------------------------------------------------------

const IS_MAC = /mac/i.test(navigator.platform || navigator.userAgent || "");

// DOM event.code → backend key name (tinydict-core config.rs combo_key_code).
const NAMED_CODES = {
  Space: "Space",
  Enter: "Enter",
  NumpadEnter: "Enter",
  Tab: "Tab",
  Escape: "Escape",
  Backspace: "Backspace",
  Delete: "Delete",
  Minus: "Minus",
  Equal: "Equal",
  BracketLeft: "BracketLeft",
  BracketRight: "BracketRight",
  Semicolon: "Semicolon",
  Quote: "Quote",
  Comma: "Comma",
  Period: "Period",
  Slash: "Slash",
  Backslash: "Backslash",
  Backquote: "Grave",
};

// event.code → modifier group (for combos).
const MODIFIER_CODES = {
  ControlLeft: "ctrl",
  ControlRight: "ctrl",
  ShiftLeft: "shift",
  ShiftRight: "shift",
  AltLeft: "alt",
  AltRight: "alt",
  MetaLeft: "meta",
  MetaRight: "meta",
};

// Backend name of the right-side modifier, per platform (single-key fields).
const RIGHT_MOD_NAMES = IS_MAC
  ? { ctrl: "RControl", shift: "RShift", alt: "ROption", meta: "RCommand" }
  : { ctrl: "RControl", shift: "RShift", alt: "RAlt", meta: "RWin" };

// Backend key name → pretty display.
const KEY_DISPLAY = {
  space: "Space",
  enter: "Enter",
  return: "Enter",
  tab: "Tab",
  escape: "Esc",
  esc: "Esc",
  backspace: "Backspace",
  delete: "Delete",
  forwarddelete: "Delete",
  minus: "-",
  equal: "=",
  bracketleft: "[",
  bracketright: "]",
  semicolon: ";",
  quote: "'",
  comma: ",",
  period: ".",
  slash: "/",
  backslash: "\\",
  grave: "`",
  fn: "Fn / Globe",
};

// Backend name of a standalone rare key → pretty display.
const SINGLE_DISPLAY = {
  rcontrol: "Right Ctrl",
  rshift: "Right Shift",
  rwin: "Right Win",
  ralt: "Right Alt",
  roption: "Right Option",
  rcommand: "Right Cmd",
  rcmd: "Right Cmd",
  fn: "Fn / Globe",
};

function prettyKeyName(lower) {
  if (KEY_DISPLAY[lower]) return KEY_DISPLAY[lower];
  if (/^f([1-9]|1[0-2])$/.test(lower)) return lower.toUpperCase();
  if (lower.length === 1) return lower.toUpperCase();
  return lower;
}

function prettySingle(raw) {
  const lower = raw.trim().toLowerCase();
  if (SINGLE_DISPLAY[lower]) return SINGLE_DISPLAY[lower];
  return prettyKeyName(lower);
}

function modLabel(m) {
  if (m === "meta") return IS_MAC ? "Cmd" : "Win";
  if (m === "alt") return IS_MAC ? "Option" : "Alt";
  return m[0].toUpperCase() + m.slice(1); // Ctrl / Shift
}

function prettyCombo(raw) {
  return raw
    .split("+")
    .map((p) => {
      const l = p.trim().toLowerCase();
      switch (l) {
        case "ctrl":
        case "control":
          return "Ctrl";
        case "alt":
        case "option":
          return IS_MAC ? "Option" : "Alt";
        case "shift":
          return "Shift";
        case "win":
        case "meta":
        case "super":
        case "cmd":
        case "command":
          return IS_MAC ? "Cmd" : "Win";
        default:
          return prettyKeyName(l);
      }
    })
    .join(" + ");
}

// DOM event → backend key name, or null if the key can't be a trigger.
function codeToKeyName(e) {
  if (NAMED_CODES[e.code]) return NAMED_CODES[e.code];
  if (/^Key[A-Z]$/.test(e.code)) return e.code.slice(3);
  if (/^Digit[0-9]$/.test(e.code)) return e.code.slice(5);
  if (/^Numpad[0-9]$/.test(e.code)) return e.code.slice(6);
  if (/^F([1-9]|1[0-2])$/.test(e.code)) return e.code;
  return null;
}

function renderKeyBind(btn) {
  if (btn.classList.contains("listening")) return;
  const raw = btn.dataset.value || "";
  btn.classList.toggle("empty", !raw);
  if (!raw) {
    btn.textContent =
      btn.dataset.kind === "combo"
        ? "Not set — click and press a combination"
        : "Click and press a key";
    return;
  }
  btn.textContent =
    btn.dataset.kind === "combo" || raw.includes("+")
      ? prettyCombo(raw)
      : prettySingle(raw);
}

function setKeyBind(id, raw) {
  const btn = $(id);
  btn.dataset.value = (raw || "").trim();
  renderKeyBind(btn);
}

function showHint(btn, text) {
  const hint = btn.parentElement.querySelector(".kb-hint");
  if (hint) hint.textContent = text;
}

// Active capture: { btn, kind, mods:Set } — null when no capture is running.
let capture = null;

function startCapture(btn) {
  if (capture) stopCapture(); // one capture at a time
  capture = { btn, kind: btn.dataset.kind, mods: new Set() };
  btn.classList.add("listening");
  btn.classList.remove("empty");
  btn.textContent =
    capture.kind === "combo"
      ? "Press a combination…"
      : capture.kind === "any"
        ? "Press a key or a combination…"
        : "Press a key…";
  showHint(btn, "");
}

function stopCapture() {
  if (!capture) return;
  const { btn } = capture;
  capture = null;
  btn.classList.remove("listening");
  showHint(btn, "");
  renderKeyBind(btn);
}

function comboLiveText(mods) {
  const parts = [...mods].map(modLabel);
  return parts.length
    ? `${parts.join(" + ")} + press a key…`
    : "Press a combination…";
}

function onCaptureKeydown(e) {
  if (!capture) return;
  e.preventDefault();
  e.stopPropagation();
  if (e.repeat) return;
  const { btn, kind, mods } = capture;

  // Escape cancels the capture (same as clicking elsewhere / losing focus).
  if (e.code === "Escape") {
    stopCapture();
    return;
  }

  const mod = MODIFIER_CODES[e.code];
  if (mod) {
    if (kind === "combo" || kind === "any") {
      mods.add(mod);
      btn.textContent = comboLiveText(mods);
    } else if (e.code.endsWith("Right")) {
      // Right-side modifiers are valid standalone keys.
      setKeyBind(btn.id, RIGHT_MOD_NAMES[mod]);
      stopCapture();
    } else {
      showHint(
        btn,
        "Left modifiers can't be a key on their own — press the right-side one, or use the Combination field."
      );
    }
    return;
  }

  // Globe / Fn key (macOS).
  if (e.key === "🌐" || e.code === "Fn") {
    if ((kind === "single" || kind === "any") && IS_MAC && mods.size === 0) {
      setKeyBind(btn.id, "Fn");
      stopCapture();
    } else {
      showHint(btn, "Fn / Globe can't be used here.");
    }
    return;
  }

  const name = codeToKeyName(e);
  if (!name) {
    showHint(btn, "This key can't be used as a trigger.");
    return;
  }

  if (kind === "single" || (kind === "any" && mods.size === 0)) {
    setKeyBind(btn.id, name);
    stopCapture();
    return;
  }

  // Combo ("any" with modifiers held): at least one modifier must be held.
  if (mods.size === 0) {
    showHint(btn, "A combination needs at least one modifier (Ctrl / Alt / Shift / Win).");
    return;
  }
  // Reserved combos (mirrors validate_combo in config.rs) — instant feedback.
  if (!IS_MAC && mods.has("alt") && name === "Space" && !mods.has("ctrl") && !mods.has("shift") && !mods.has("meta")) {
    showHint(btn, "Alt+Space is reserved by Windows.");
    return;
  }
  if (IS_MAC && mods.has("meta") && name === "Space") {
    showHint(btn, "Cmd+Space is reserved by macOS (Spotlight / input sources).");
    return;
  }
  const parts = [];
  if (mods.has("ctrl")) parts.push("Ctrl");
  if (mods.has("alt")) parts.push("Alt");
  if (mods.has("shift")) parts.push("Shift");
  if (mods.has("meta")) parts.push("Cmd"); // parsed as meta on both platforms
  parts.push(name);
  setKeyBind(btn.id, parts.join("+"));
  stopCapture();
}

function onCaptureKeyup(e) {
  if (!capture || capture.kind !== "combo") return;
  const mod = MODIFIER_CODES[e.code];
  if (mod) {
    capture.mods.delete(mod);
    capture.btn.textContent = comboLiveText(capture.mods);
  }
}

async function loadConfig() {
  const cfg = await invoke("get_config");
  $("mode").value = cfg.trigger.mode;
  setKeyBind("doubleTapKey", cfg.trigger.doubleTapKey || "");
  setKeyBind("combo", cfg.trigger.combo || "");
  setKeyBind("holdKey", cfg.trigger.holdKey || "");
  $("language").value = cfg.language;
  $("maxRecordSec").value = cfg.maxRecordSec;
  $("injection").value = cfg.injection;
  $("autostart").checked = !!cfg.autostart;
  $("verbose").checked = !!cfg.verbose;
  const ww = cfg.wakeWord || {};
  setKeyBind("listenTrigger", ww.listenTrigger || "");
  $("wakePhrase").value = ww.phrase || "";
  $("wakeStopPhrase").value = ww.stopPhrase || "";
  $("wakeStopByVoice").checked = !!ww.stopByVoice;
  $("wakePhonetic").checked = ww.phonetic !== false;
  const disabledLangs = Array.isArray(ww.disabledLangs) ? ww.disabledLangs : [];
  $("langEn").checked = !disabledLangs.includes("en");
  $("langRu").checked = !disabledLangs.includes("ru");
  $("langUk").checked = !disabledLangs.includes("uk");
  const dw = cfg.deleteWords || {};
  $("deleteWordsEnabled").checked = !!dw.enabled;
  $("deleteWordsTemplate").value = dw.template || "";
  $("deleteWordsMax").value = dw.maxWords || 20;
  setKeyBind("deleteWordsCombo", dw.keyCombo || "");
  setKeyBind("deleteWordsFallback", dw.fallbackCombo || "");

  await refreshMics(cfg.micDevice || "default");
}

function collectConfig() {
  const combo = $("combo").dataset.value.trim();
  return {
    trigger: {
      mode: $("mode").value,
      doubleTapKey: $("doubleTapKey").dataset.value || (IS_MAC ? "RCommand" : "RControl"),
      combo: combo.length ? combo : null,
      holdKey: $("holdKey").dataset.value || (IS_MAC ? "RCommand" : "RControl"),
    },
    maxRecordSec: parseInt($("maxRecordSec").value, 10) || 120,
    language: $("language").value,
    injection: $("injection").value,
    micDevice: $("micDevice").value || "default",
    autostart: $("autostart").checked,
    verbose: $("verbose").checked,
    wakeWord: {
      listenTrigger: $("listenTrigger").dataset.value.trim() || null,
      phrase: $("wakePhrase").value.trim(),
      stopPhrase: $("wakeStopPhrase").value.trim(),
      stopByVoice: $("wakeStopByVoice").checked,
      phonetic: $("wakePhonetic").checked,
      disabledLangs: ["en", "ru", "uk"].filter(
        (l) => !$(l === "en" ? "langEn" : l === "ru" ? "langRu" : "langUk").checked
      ),
    },
    deleteWords: {
      enabled: $("deleteWordsEnabled").checked,
      template: $("deleteWordsTemplate").value.trim(),
      maxWords: parseInt($("deleteWordsMax").value, 10) || 20,
      keyCombo: $("deleteWordsCombo").dataset.value.trim() || "",
      fallbackCombo: $("deleteWordsFallback").dataset.value.trim() || null,
    },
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
  const btn = $("listen-toggle");
  if (btn) btn.textContent = st.state === "Listening" ? "Stop listening" : "Listen by voice";
}

async function init() {
  await loadConfig();
  renderStatus(await invoke("get_status"));
  window.__TAURI__.event.listen("engine-status", (e) => renderStatus(e.payload));
  // Tray changes write the same config file: reload when the window is
  // shown/focused or when the shell broadcasts a change, so the select
  // never disagrees with the tray checkmarks.
  window.__TAURI__.event.listen("config-changed", () => {
    if (!capture) loadConfig();
  });
  window.addEventListener("focus", () => {
    if (!capture) loadConfig();
  });
  $("settings").addEventListener("submit", save);
  $("mic-refresh").addEventListener("click", () => refreshMics(null));
  $("listen-toggle").addEventListener("click", () => invoke("toggle_listening"));

  // Key-capture buttons.
  for (const btn of document.querySelectorAll(".keybind")) {
    const hint = document.createElement("div");
    hint.className = "kb-hint";
    btn.insertAdjacentElement("afterend", hint);
    btn.addEventListener("click", () => startCapture(btn));
    renderKeyBind(btn);
  }
  window.addEventListener("keydown", onCaptureKeydown);
  window.addEventListener("keyup", onCaptureKeyup);
  window.addEventListener("blur", stopCapture);
}

init();