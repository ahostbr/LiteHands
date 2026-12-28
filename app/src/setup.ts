// The first-start page: where LiteHands thinks. It opens by itself when the
// saved choice cannot answer, and from the strip's model button at any time.
//
// A customer picks a model server that is running on this PC, or types an
// address, or uses Anthropic or OpenAI with their own key. "Try it" sends one
// real question with one test picture and shows the answer or the error.
// A key is sent to the app once and kept in Windows' credential store; this
// page never gets it back, only whether one is kept.

import { API, TOKEN } from "./api.js";

export interface LocalServer {
  name: string;
  base_url: string;
  backend: string;
  models: string[];
}

export interface Setup {
  ready: boolean;
  why_not: string;
  backend: string;
  base_url: string | null;
  model: string | null;
  keys: Record<string, boolean>;
  /** The one address the kept "openai_compatible" key belongs to. */
  key_for: string | null;
  servers: LocalServer[];
}

interface Choice {
  backend: string;
  base_url?: string;
  model?: string;
  key?: string;
}

function headers(json = false): Record<string, string> {
  const h: Record<string, string> = {};
  if (TOKEN) h["Authorization"] = `Bearer ${TOKEN}`;
  if (json) h["Content-Type"] = "application/json";
  return h;
}

export async function getSetup(): Promise<Setup> {
  const r = await fetch(`${API}/setup`, { headers: headers() });
  if (!r.ok) throw new Error(`the app answered ${r.status}`);
  return (await r.json()) as Setup;
}

async function post<T>(path: string, body: unknown): Promise<T> {
  const r = await fetch(`${API}${path}`, { method: "POST", headers: headers(true), body: JSON.stringify(body) });
  return (await r.json()) as T;
}

function el<K extends keyof HTMLElementTagNameMap>(tag: K, attrs: Record<string, string> = {}, ...kids: (Node | string)[]): HTMLElementTagNameMap[K] {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === "class") e.className = v;
    else e.setAttribute(k, v);
  }
  for (const k of kids) e.append(k);
  return e;
}

let layer: HTMLElement | null = null;

function close(): void {
  layer?.remove();
  layer = null;
}

/** Whether the user has picked a model before. A new user's settings are the default: Basalt, no address, no model. */
export function hasChoice(s: Setup): boolean {
  return s.backend !== "basalt" || Boolean(s.base_url) || Boolean(s.model);
}

/** What the strip's button says: the model in use, that it is not ready, or that none is set up. */
export function modelLabel(s: Setup): string {
  if (!s.ready) return hasChoice(s) ? "Model not ready" : "No model yet: set one up";
  const where = s.backend === "anthropic" ? "Anthropic" : s.backend === "cloud_openai" ? "OpenAI" : (s.base_url ?? "this PC");
  return s.model ? `${s.model} (${where})` : where;
}

/** Open the page. `onDone` runs after a choice was kept. */
export async function openSetup(onDone: (s: Setup) => void, firstStart = false): Promise<void> {
  close();
  const body = el("div", { class: "setup-body" }, el("div", { class: "dim" }, "Looking for a model on this PC…"));
  const panel = el("div", { class: "setup-panel", role: "dialog", "aria-modal": "true" }, body);
  layer = el("div", { class: "dialog-layer" }, panel);
  document.body.appendChild(layer);
  let setup: Setup;
  try {
    setup = await getSetup();
  } catch (e) {
    body.replaceChildren(el("div", { class: "err" }, `The app did not answer: ${String(e)}`));
    return;
  }
  render(body, setup, onDone, firstStart);
}

function render(body: HTMLElement, setup: Setup, onDone: (s: Setup) => void, firstStart: boolean): void {
  // One radio group; each choice brings its own fields.
  let picked: () => Choice | string = () => "Pick one of the choices first.";
  const result = el("div", { class: "setup-result" });
  const choices = el("div", { class: "setup-choices" });

  const option = (title: string, hint: string, fields: HTMLElement, read: () => Choice | string, checked: boolean): void => {
    const radio = el("input", { type: "radio", name: "setup-choice" });
    radio.checked = checked;
    const box = el("label", { class: "setup-option" }, radio, el("div", {}, el("div", { class: "setup-title" }, title), el("div", { class: "dim small" }, hint), fields));
    const sync = (): void => {
      for (const o of Array.from(choices.children)) o.classList.toggle("on", o === box && radio.checked);
      if (radio.checked) picked = read;
    };
    radio.addEventListener("change", () => {
      for (const o of Array.from(choices.children)) o.classList.remove("on");
      sync();
    });
    choices.appendChild(box);
    if (checked) sync();
  };

  const input = (placeholder: string, value = "", type = "text"): HTMLInputElement => el("input", { type, class: "path", placeholder, value, spellcheck: "false", autocomplete: "off" });

  // What is in use stays picked, also while it does not answer.
  const kept = setup.ready || hasChoice(setup);
  const elsewhere = setup.backend === "openai_compatible" && Boolean(setup.base_url) && !setup.servers.some((s) => s.base_url === setup.base_url);

  // 1. Every local server that answers now, with the models it lists.
  let first = !kept;
  for (const s of setup.servers) {
    const model = el("select", {});
    for (const m of s.models) model.appendChild(el("option", { value: m }, m));
    if (setup.base_url === s.base_url && setup.model && s.models.includes(setup.model)) model.value = setup.model;
    const none = s.models.length === 0;
    const fields = el("div", { class: "setup-fields" }, none ? el("span", { class: "dim small" }, "It lists no model. Load one in it first.") : el("label", {}, "Model ", model));
    const current = kept && setup.backend === s.backend && (setup.base_url ?? (s.backend === "basalt" ? s.base_url : null)) === s.base_url;
    option(
      `${s.name}, running on this PC`,
      `${s.base_url}. Your screen stays on this PC.`,
      fields,
      () => (none ? `${s.name} has no model loaded.` : { backend: s.backend, base_url: s.base_url, model: s.backend === "basalt" ? undefined : model.value }),
      current || (first && !none),
    );
    if (!none) first = false;
  }
  if (setup.servers.length === 0) {
    choices.appendChild(
      el("div", { class: "setup-none dim" }, "No model server answers on this PC. LiteHands looked for Basalt (port 8091), LM Studio (1234), Ollama (11434) and llama.cpp (8080). Start one of them with a model that reads pictures and press Look again, or use one of the choices below."),
    );
  }

  // 2. Another address.
  const addr = input("http://192.168.1.20:1234", elsewhere ? (setup.base_url ?? "") : "");
  const addrModel = input("The model's name, as that server lists it", setup.backend === "openai_compatible" ? (setup.model ?? "") : "");
  const addrKey = input("", "", "password");
  // A kept key goes to its own address only, so the hint follows what is typed.
  const place = (a: string): string => a.trim().toLowerCase().replace(/\/+$/, "").replace(/\/v1$/, "").replace(/\/+$/, "");
  const hint = (): void => {
    addrKey.placeholder = setup.key_for && place(addr.value) === place(setup.key_for) ? "A key is kept for this address. Type a new one to replace it." : "Key, if that server asks for one";
  };
  addr.addEventListener("input", hint);
  hint();
  option(
    "A model server at another address",
    "Any server that speaks the OpenAI chat format. Pictures of your screen are sent to that address.",
    el("div", { class: "setup-fields" }, addr, addrModel, addrKey),
    () => (addr.value.trim() && addrModel.value.trim() ? { backend: "openai_compatible", base_url: addr.value.trim(), model: addrModel.value.trim(), key: addrKey.value.trim() || undefined } : "Type the address and the model's name."),
    elsewhere,
  );

  // 3. and 4. The two cloud services, with the user's own key.
  const cloud = (kind: string, name: string, modelHint: string): void => {
    const key = input(setup.keys[kind] ? "A key is kept. Type a new one to replace it." : `Your ${name} API key`, "", "password");
    const model = input(modelHint, setup.backend === kind ? (setup.model ?? "") : "");
    option(
      `${name}, with your own key`,
      `Pictures of your screen are sent to ${name}, and ${name} bills your account. The key is kept in Windows' credential store on this PC, not in a file.`,
      el("div", { class: "setup-fields" }, key, model),
      () => {
        if (!key.value.trim() && !setup.keys[kind]) return `Type your ${name} key.`;
        if (!model.value.trim()) return "Type the model's name.";
        return { backend: kind, model: model.value.trim(), key: key.value.trim() || undefined };
      },
      setup.backend === kind,
    );
  };
  cloud("anthropic", "Anthropic (Claude)", "The model's name, for example claude-sonnet-5-6");
  cloud("cloud_openai", "OpenAI", "The model's name, as OpenAI lists it");

  const tryBtn = el("button", { type: "button", class: "setup-try" }, "Try it");
  const useBtn = el("button", { type: "button", class: "setup-use" }, "Use this");
  const again = el("button", { type: "button", class: "link" }, "Look again");
  const later = el("button", { type: "button", class: "link" }, firstStart ? "Not now" : "Close");
  later.addEventListener("click", close);
  again.addEventListener("click", () => void openSetup(onDone, firstStart));

  const busy = (on: boolean): void => {
    tryBtn.disabled = on;
    useBtn.disabled = on;
  };
  const say = (text: string, cls: string): void => {
    result.className = `setup-result ${cls}`;
    result.textContent = text;
  };

  tryBtn.addEventListener("click", () => {
    const c = picked();
    if (typeof c === "string") return say(c, "err");
    busy(true);
    say("Asking the model one question with a test picture… A model on your own PC can take a minute the first time.", "dim");
    void post<{ ok: boolean; answer?: string; model?: string; ms?: number; error?: string }>("/setup/try", c)
      .then((r) => {
        if (r.ok) say(`It answered (${r.model ?? "model"}, ${Math.round((r.ms ?? 0) / 100) / 10} s): ${r.answer ?? ""}\nThe test picture shows a red square. If the answer says so, this model can see your screen.`, "ok");
        else say(`It did not answer: ${r.error ?? "no reason given"}`, "err");
      })
      .catch((e) => say(`The app did not answer: ${String(e)}`, "err"))
      .finally(() => busy(false));
  });

  useBtn.addEventListener("click", () => {
    const c = picked();
    if (typeof c === "string") return say(c, "err");
    busy(true);
    void post<{ ok: boolean; setup?: Setup; error?: string }>("/setup/use", c)
      .then((r) => {
        if (r.ok && r.setup) {
          onDone(r.setup);
          close();
        } else say(`Not kept: ${r.error ?? "no reason given"}`, "err");
      })
      .catch((e) => say(`The app did not answer: ${String(e)}`, "err"))
      .finally(() => busy(false));
  });

  body.replaceChildren(
    el("h2", {}, firstStart ? "Welcome to LiteHands" : "The model LiteHands uses"),
    el(
      "p",
      { class: "dim" },
      firstStart
        ? "LiteHands needs a model that can see your screen before it can do anything. It does not bring one. Pick where it should think, try it, then use it."
        : setup.ready
          ? "This is the model that sees your screen and decides what to do."
          : `LiteHands cannot work yet: ${setup.why_not}`,
    ),
    choices,
    el("div", { class: "setup-buttons" }, tryBtn, useBtn, again, el("span", { class: "spacer" }), later),
    result,
  );
}
