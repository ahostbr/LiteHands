// LiteHands UI (T5.3): transcript (typed + spoken), mode strip, live
// per-monitor thumbnails, action log. Everything flows through the T5.4
// control API — no Tauri bridge — so LiteSuite can host this same bundle.

import {
  API,
  LogEntry,
  Modes,
  State,
  fetchFrame,
  getState,
  openEvents,
  postHalt,
  postMode,
  postTask,
} from "./api.js";

const $ = <T extends HTMLElement>(id: string): T => {
  const el = document.getElementById(id);
  if (!el) throw new Error(`missing #${id}`);
  return el as T;
};

const transcript = $<HTMLElement>("transcript");
const actionLog = $<HTMLElement>("action-log");
const thumbs = $<HTMLElement>("thumbs");
const input = $<HTMLTextAreaElement>("input");
const sendBtn = $<HTMLButtonElement>("send-btn");
const haltBtn = $<HTMLButtonElement>("halt-btn");
const statusDot = $<HTMLElement>("status-dot");
const backendSelect = $<HTMLSelectElement>("backend-select");
const hardStep = $<HTMLInputElement>("hard-step");
const listenAlways = $<HTMLButtonElement>("listen-always");
const listenPtt = $<HTMLButtonElement>("listen-ptt");
const actAuto = $<HTMLButtonElement>("act-auto");
const actConfirm = $<HTMLButtonElement>("act-confirm");

let modes: Modes | null = null;
let monitors: number[] = [];
let connected = false;
let eventsHandle: { close: () => void } | null = null;
const frameUrls = new Map<number, string>();

// -- rendering ---------------------------------------------------------------

function bubble(role: "user" | "assistant" | "system", text: string, tag?: string): void {
  const div = document.createElement("div");
  div.className = `bubble ${role}`;
  if (tag) {
    const t = document.createElement("span");
    t.className = "bubble-tag";
    t.textContent = tag;
    div.appendChild(t);
  }
  const body = document.createElement("div");
  body.textContent = text;
  div.appendChild(body);
  transcript.appendChild(div);
  transcript.scrollTop = transcript.scrollHeight;
}

function actionLine(text: string, cls = ""): void {
  const div = document.createElement("div");
  div.className = `action-line ${cls}`;
  div.textContent = text;
  actionLog.appendChild(div);
  actionLog.scrollTop = actionLog.scrollHeight;
  // Keep the log bounded: this pane is a live tail, not an archive
  // (the full record is the lh-log JSONL on disk).
  while (actionLog.childElementCount > 400) actionLog.removeChild(actionLog.firstChild!);
}

function renderModes(): void {
  if (!modes) return;
  listenAlways.classList.toggle("on", modes.listen === "always");
  listenPtt.classList.toggle("on", modes.listen === "ptt");
  actAuto.classList.toggle("on", modes.act === "auto");
  actConfirm.classList.toggle("on", modes.act === "confirm");
  if (backendSelect.value !== modes.backend) backendSelect.value = modes.backend;
  hardStep.checked = modes.hard_step_claude;
}

function renderStatus(halted: boolean): void {
  haltBtn.classList.toggle("halted", halted);
  haltBtn.textContent = halted ? "Halted" : "Halt";
}

function setConnected(on: boolean): void {
  connected = on;
  statusDot.classList.toggle("off", !on);
  statusDot.classList.toggle("on", on);
  statusDot.title = on ? `control API ${API}` : "control API unreachable";
}

function onEntry(e: LogEntry): void {
  switch (e.event) {
    case "user_turn": {
      const src = String(e.data["source"] ?? "");
      const text = String(e.data["transcript"] ?? "");
      bubble("user", text, src === "voice" ? "spoken" : src === "typed" ? "typed" : "api");
      break;
    }
    case "assistant_text":
      bubble("assistant", String(e.data["text"] ?? ""));
      break;
    case "task_end": {
      const outcome = String(e.data["outcome"] ?? e.data["status"] ?? "");
      if (outcome) actionLine(`task ${String(e.data["task_id"] ?? e.task_id ?? "")} ${outcome}`, "dim");
      break;
    }
    case "task_rejected":
      actionLine(`task refused: ${String(e.data["error"] ?? "")}`, "err");
      break;
    case "halt":
      renderStatus(true);
      actionLine(`HALT — ${String(e.data["reason"] ?? "")}`, "halt");
      break;
    case "mode_changed": {
      const m = e.data as unknown as Modes;
      if (m && typeof m.listen === "string") {
        modes = m;
        renderModes();
      }
      break;
    }
    default:
      break;
  }
  // The action log is the act stage plus the model's tool calls.
  if (e.stage === "act" || e.event === "tool_call") {
    const bits = Object.entries(e.data ?? {})
      .filter(([k]) => k !== "task_id")
      .map(([k, v]) => (typeof v === "object" ? `${k}:${JSON.stringify(v)}` : `${k}=${v}`))
      .join(" ");
    actionLine(`${e.stage}/${e.event} ${bits}`.trim(), e.event.startsWith("error") ? "err" : "");
  }
}

// -- thumbnails ----------------------------------------------------------------

async function pollFrames(): Promise<void> {
  for (const id of monitors) {
    try {
      const blob = await fetchFrame(id);
      const url = URL.createObjectURL(blob);
      let img = thumbs.querySelector<HTMLImageElement>(`img[data-monitor="${id}"]`);
      if (!img) {
        const wrap = document.createElement("div");
        wrap.className = "thumb";
        const label = document.createElement("span");
        label.className = "thumb-label";
        label.textContent = `Monitor ${id}`;
        img = document.createElement("img");
        img.dataset.monitor = String(id);
        wrap.appendChild(label);
        wrap.appendChild(img);
        thumbs.appendChild(wrap);
      }
      const old = frameUrls.get(id);
      img.src = url;
      if (old) URL.revokeObjectURL(old);
      frameUrls.set(id, url);
    } catch {
      // A monitor that blinks away keeps its last frame; no action needed.
    }
  }
}

// -- state + event wiring --------------------------------------------------------

async function refreshState(): Promise<void> {
  try {
    const s: State = await getState();
    setConnected(true);
    if (s.modes) {
      modes = s.modes;
      renderModes();
    }
    if (s.monitors) monitors = s.monitors;
    renderStatus(s.halted);
  } catch {
    setConnected(false);
  }
}

function connectEvents(): void {
  eventsHandle?.close();
  eventsHandle = openEvents(
    (e) => {
      setConnected(true);
      onEntry(e);
    },
    () => setConnected(false),
  );
}

async function applyMode(body: Record<string, unknown>): Promise<void> {
  try {
    const r = await postMode(body);
    if (r.ok && r.modes) {
      modes = r.modes;
      renderModes();
    } else if (r.error) {
      actionLine(`mode refused: ${r.error}`, "err");
    }
  } catch (e) {
    actionLine(`mode failed: ${String(e)}`, "err");
  }
}

async function send(): Promise<void> {
  const text = input.value.trim();
  if (!text) return;
  input.value = "";
  try {
    const r = await postTask(text);
    if (!r.ok && r.error) actionLine(`task failed: ${r.error}`, "err");
    // The user bubble arrives via the SSE user_turn line — one render path.
  } catch (e) {
    actionLine(`send failed: ${String(e)}`, "err");
  }
}

listenAlways.addEventListener("click", () => void applyMode({ listen: "always" }));
listenPtt.addEventListener("click", () => void applyMode({ listen: "ptt" }));
actAuto.addEventListener("click", () => void applyMode({ act: "auto" }));
actConfirm.addEventListener("click", () => void applyMode({ act: "confirm" }));
backendSelect.addEventListener("change", () => void applyMode({ backend: backendSelect.value }));
hardStep.addEventListener("change", () => void applyMode({ hard_step_claude: hardStep.checked }));
haltBtn.addEventListener("click", () => {
  void (async () => {
    try {
      const r = await postHalt();
      renderStatus(r.halted);
    } catch (e) {
      actionLine(`halt failed: ${String(e)}`, "err");
    }
  })();
});
sendBtn.addEventListener("click", () => void send());
input.addEventListener("keydown", (ev: KeyboardEvent) => {
  if (ev.key === "Enter" && !ev.shiftKey) {
    ev.preventDefault();
    void send();
  }
});

// -- boot ---------------------------------------------------------------------

bubble("system", "LiteHands — typed and spoken turns land here; the action log tails lh-log.");
void (async () => {
  await refreshState();
  connectEvents();
  // Poll state (cheap) to notice restarts; frames at the capture cadence.
  window.setInterval(() => void refreshState(), 5000);
  window.setInterval(() => {
    if (connected && monitors.length) void pollFrames();
  }, 800);
})();