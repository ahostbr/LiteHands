// LiteHands UI (T5.3): transcript (typed + spoken), mode strip, live
// per-monitor thumbnails, action log. Everything flows through the T5.4
// control API — no Tauri bridge — so LiteSuite can host this same bundle.

import {
  API,
  LogEntry,
  Modes,
  Pending,
  State,
  fetchFrame,
  getLiteTui,
  getState,
  openTarget,
  openEvents,
  postConfirm,
  postHalt,
  postMode,
  postResume,
  postTask,
} from "./api.js";
import { openAbout, openSettings } from "./settings.js";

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
const visionAuto = $<HTMLButtonElement>("vision-auto");
const visionVideo = $<HTMLButtonElement>("vision-video");
const visionShots = $<HTMLButtonElement>("vision-shots");
const confirmBar = $<HTMLElement>("confirm-bar");
const confirmSummary = $<HTMLElement>("confirm-summary");
const confirmYes = $<HTMLButtonElement>("confirm-yes");
const confirmNo = $<HTMLButtonElement>("confirm-no");

let modes: Modes | null = null;
let monitors: number[] = [];
let connected = false;
let halted = false;
let pending: Pending | null = null;
let eventsHandle: { close: () => void } | null = null;
// Bumped per stream: a closed stream's late onDown must not reconnect.
let eventsGen = 0;
let reconnectTimer: number | null = null;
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
  visionAuto.classList.toggle("on", modes.vision === "auto");
  visionVideo.classList.toggle("on", modes.vision === "video");
  visionShots.classList.toggle("on", modes.vision === "screenshots");
  if (backendSelect.value !== modes.backend) backendSelect.value = modes.backend;
  hardStep.checked = modes.hard_step_claude;
}

/** While halted the button resumes: only an explicit resume ends a halt. */
function renderStatus(isHalted: boolean): void {
  halted = isHalted;
  haltBtn.classList.toggle("halted", isHalted);
  haltBtn.textContent = isHalted ? "Resume" : "Halt";
  haltBtn.title = isHalted ? "LiteHands is halted. Resume lets it act again." : "Stop everything (Shift+Esc)";
}

function renderPending(p: Pending | null): void {
  pending = p;
  confirmBar.hidden = p === null;
  confirmSummary.textContent = p ? p.summary : "";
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
    case "turn_end": {
      // Every turn logs one; only the ones that said something are shown.
      const text = String(e.data["text"] ?? "");
      if (text.trim()) bubble("assistant", text);
      break;
    }
    case "task_end": {
      const outcome = String(e.data["outcome"] ?? "");
      const reason = e.data["reason"] ? ` (${String(e.data["reason"])})` : "";
      if (outcome) actionLine(`task ${e.task_id ?? ""} ${outcome}${reason}`, outcome === "pass" ? "dim" : "err");
      break;
    }
    case "confirm_wait":
      renderPending({
        id: Number(e.data["id"]),
        kind: String(e.data["kind"] ?? ""),
        summary: String(e.data["summary"] ?? ""),
      });
      break;
    case "confirm_answer":
      renderPending(null);
      break;
    case "resumed":
      renderStatus(false);
      actionLine(`resumed (${String(e.data["source"] ?? "")})`, "dim");
      break;
    case "litetui_missing":
      void refreshLiteTui();
      break;
    case "task_rejected":
      actionLine(`task refused: ${String(e.data["error"] ?? "")}`, "err");
      break;
    // Video was asked for and could not be had: never silent.
    case "video_off":
      actionLine(String(e.data["line"] ?? `video OFF: ${String(e.data["reason"] ?? "")}`), "err");
      break;
    case "halt":
      renderStatus(true);
      renderPending(null);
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
  if (e.stage === "act" || e.event === "tool_call" || e.event.startsWith("litetui_")) {
    const bits = Object.entries(e.data ?? {})
      .filter(([k]) => k !== "task_id")
      .map(([k, v]) => (typeof v === "object" ? `${k}:${JSON.stringify(v)}` : `${k}=${v}`))
      .join(" ");
    actionLine(`${e.stage}/${e.event} ${bits}`.trim(), e.event.startsWith("error") ? "err" : "");
  }
}

// -- LiteTUI (it does the tool calls) ---------------------------------------------

const liteTuiBanner = $<HTMLElement>("litetui-banner");
$<HTMLButtonElement>("litetui-get").addEventListener("click", () => void openTarget("litetui"));

/** Not installed: say so and link the install. LiteHands never installs it. */
async function refreshLiteTui(): Promise<void> {
  try {
    const s = await getLiteTui();
    liteTuiBanner.hidden = s.found || !s.enabled;
    $<HTMLElement>("litetui-install").textContent = s.install_command;
  } catch {
    // An older app without the route: no banner.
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
    if (s.pending !== undefined) renderPending(s.pending ?? null);
    if (s.version) $<HTMLElement>("app-version").textContent = `v${s.version}`;
  } catch {
    setConnected(false);
  }
}

function connectEvents(): void {
  const gen = ++eventsGen;
  eventsHandle?.close();
  eventsHandle = openEvents(
    (e) => {
      setConnected(true);
      onEntry(e);
    },
    () => {
      if (gen !== eventsGen) return; // replaced on purpose
      setConnected(false);
      // The stream dropped (app restart, sleep): keep trying every 2 s,
      // and resync the state the missed lines would have carried.
      if (reconnectTimer === null) {
        reconnectTimer = window.setTimeout(() => {
          reconnectTimer = null;
          void refreshState().then(connectEvents);
        }, 2000);
      }
    },
  );
}

async function answerPending(yes: boolean): Promise<void> {
  if (!pending) {
    actionLine("nothing is waiting for a yes", "err");
    return;
  }
  try {
    const r = await postConfirm(yes, pending.id);
    if (!r.ok) actionLine(`answer refused: ${r.error ?? ""}`, "err");
  } catch (e) {
    actionLine(`answer failed: ${String(e)}`, "err");
  }
}

async function haltOrResume(): Promise<void> {
  try {
    if (halted) {
      const r = await postResume();
      if (!r.ok) actionLine(`resume refused: ${r.error ?? ""}`, "err");
      else renderStatus(Boolean(r.halted));
    } else {
      const r = await postHalt();
      renderStatus(r.halted);
    }
  } catch (e) {
    actionLine(`${halted ? "resume" : "halt"} failed: ${String(e)}`, "err");
  }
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

/**
 * Typed words that are commands, not tasks: "stop" halts (typing it as a
 * task used to queue it behind the very thing it should stop), "resume"
 * ends a halt, and "yes"/"no" answer the action waiting in Confirm mode.
 */
async function send(): Promise<void> {
  const text = input.value.trim();
  if (!text) {
    if (pending) void answerPending(true); // Enter in chat = yes (T3.5)
    return;
  }
  input.value = "";
  const word = text.toLowerCase().replace(/[.!]+$/, "");
  if (word === "stop" || word === "halt") return haltNow();
  if (word === "resume") {
    if (halted) return haltOrResume();
    actionLine("not halted", "dim");
    return;
  }
  if (pending && (word === "yes" || word === "y")) return answerPending(true);
  if (pending && (word === "no" || word === "n")) return answerPending(false);
  try {
    const r = await postTask(text);
    if (!r.ok) actionLine(`task refused: ${r.error ?? ""}`, "err");
    // The user bubble arrives via the SSE user_turn line — one render path.
  } catch (e) {
    actionLine(`send failed: ${String(e)}`, "err");
  }
}

$<HTMLButtonElement>("settings-btn").addEventListener("click", openSettings);
// ?open=settings | ?open=about: a host (LiteSuite) can open either directly.
const openParam = new URLSearchParams(location.search).get("open");
if (openParam === "settings") openSettings();
else if (openParam === "about") void openAbout();
listenAlways.addEventListener("click", () => void applyMode({ listen: "always" }));
listenPtt.addEventListener("click", () => void applyMode({ listen: "ptt" }));
actAuto.addEventListener("click", () => void applyMode({ act: "auto" }));
actConfirm.addEventListener("click", () => void applyMode({ act: "confirm" }));
visionAuto.addEventListener("click", () => void applyMode({ vision: "auto" }));
visionVideo.addEventListener("click", () => void applyMode({ vision: "video" }));
visionShots.addEventListener("click", () => void applyMode({ vision: "screenshots" }));
backendSelect.addEventListener("change", () => void applyMode({ backend: backendSelect.value }));
hardStep.addEventListener("change", () => void applyMode({ hard_step_claude: hardStep.checked }));
async function haltNow(): Promise<void> {
  try {
    renderStatus((await postHalt()).halted);
  } catch (e) {
    actionLine(`halt failed: ${String(e)}`, "err");
  }
}

haltBtn.addEventListener("click", () => void haltOrResume());
confirmYes.addEventListener("click", () => void answerPending(true));
confirmNo.addEventListener("click", () => void answerPending(false));
sendBtn.addEventListener("click", () => void send());
input.addEventListener("keydown", (ev: KeyboardEvent) => {
  if (ev.key === "Enter" && !ev.shiftKey) {
    ev.preventDefault();
    void send();
  }
});

// -- boot ---------------------------------------------------------------------

bubble(
  "system",
  "LiteHands — typed and spoken turns land here; the action log tails lh-log. Type stop to halt, resume to go on, yes or no to answer a waiting action.",
);
void (async () => {
  await refreshState();
  void refreshLiteTui();
  connectEvents();
  // Poll state (cheap) to notice restarts; frames at the capture cadence.
  window.setInterval(() => void refreshState(), 5000);
  window.setInterval(() => {
    if (connected && monitors.length) void pollFrames();
  }, 800);
})();