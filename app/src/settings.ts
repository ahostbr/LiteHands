// Settings (Theme) and About (Ryan 2026-12-17, via Sentinel edeca516: "ya make
// those the default theme, allow the user to set there own images in app. and
// screenlock border color and opacity ... add a theme section to its settings
// and make sure it has an about like liteimage").
//
// The About dialog follows lite-ui's LiteAboutDialog (LiteImage's About):
// name, description, dedication, round icon, a version line, a check for
// updates, links and Close.

import {
  About,
  Theme,
  ThemeImage,
  LiteTuiStatus,
  Modes,
  checkUpdate,
  getAbout,
  getLiteTui,
  getState,
  getTheme,
  openTarget,
  postLiteTui,
  postMode,
  postTheme,
  resetTheme,
  resetThemeImage,
  themeImage,
  uploadThemeImage,
} from "./api.js";

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  attrs: Record<string, string> = {},
  ...kids: (Node | string)[]
): HTMLElementTagNameMap[K] {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === "class") e.className = v;
    else e.setAttribute(k, v);
  }
  for (const k of kids) e.append(k);
  return e;
}

/** "#rrggbb" + opacity -> rgba(). */
function rgba(hex: string, a: number): string {
  const v = parseInt(hex.slice(1), 16);
  return `rgba(${(v >> 16) & 255}, ${(v >> 8) & 255}, ${v & 255}, ${a})`;
}

// -- the dialog shell ----------------------------------------------------------

let layer: HTMLElement | null = null;

function close(): void {
  layer?.remove();
  layer = null;
  document.removeEventListener("keydown", onKey);
  for (const u of urls.values()) URL.revokeObjectURL(u);
  urls.clear();
}

function onKey(e: KeyboardEvent): void {
  if (e.key === "Escape") close();
}

function open(content: HTMLElement): void {
  close();
  layer = el("div", { class: "dialog-layer" }, content);
  layer.addEventListener("mousedown", (e) => {
    if (e.target === layer) close();
  });
  document.body.appendChild(layer);
  document.addEventListener("keydown", onKey);
}

// -- Settings: Theme -------------------------------------------------------------

const urls = new Map<string, string>();

async function imageUrl(key: string): Promise<string> {
  const old = urls.get(key);
  if (old) URL.revokeObjectURL(old);
  const u = URL.createObjectURL(await themeImage(key));
  urls.set(key, u);
  return u;
}

export function openSettings(): void {
  const content = el("div", { class: "settings-content" });
  const safetyNav = el("button", { class: "settings-nav-item on", type: "button" }, "Safety");
  const liteTuiNav = el("button", { class: "settings-nav-item", type: "button" }, "LiteTUI");
  const themeNav = el("button", { class: "settings-nav-item", type: "button" }, "Theme");
  const aboutNav = el("button", { class: "settings-nav-item", type: "button" }, "About");
  aboutNav.addEventListener("click", () => void openAbout());
  const show = (nav: HTMLElement, render: (c: HTMLElement) => Promise<void>): void => {
    for (const n of [safetyNav, liteTuiNav, themeNav]) n.classList.toggle("on", n === nav);
    void render(content);
  };
  safetyNav.addEventListener("click", () => show(safetyNav, renderSafety));
  liteTuiNav.addEventListener("click", () => show(liteTuiNav, renderLiteTui));
  themeNav.addEventListener("click", () => show(themeNav, renderTheme));
  const closeBtn = el("button", { class: "dialog-close", type: "button", "aria-label": "Close" }, "×");
  closeBtn.addEventListener("click", close);
  const panel = el(
    "div",
    { class: "settings-panel", role: "dialog", "aria-modal": "true" },
    el("nav", { class: "settings-nav" }, el("div", { class: "settings-title" }, "Settings"), safetyNav, liteTuiNav, themeNav, el("div", { class: "spacer" }), aboutNav),
    content,
    closeBtn,
  );
  open(panel);
  void renderSafety(content);
}

// -- Settings: Safety (what LiteHands may do without asking) ------------------------

async function renderSafety(content: HTMLElement): Promise<void> {
  content.replaceChildren(el("div", { class: "dim" }, "Reading the settings…"));
  let modes: Modes | null | undefined;
  try {
    modes = (await getState()).modes;
  } catch (e) {
    content.replaceChildren(el("div", { class: "err" }, `The settings could not be read: ${String(e)}`));
    return;
  }
  if (!modes) {
    content.replaceChildren(el("div", { class: "err" }, "The app did not say how it is set."));
    return;
  }
  const status = el("div", { class: "theme-status dim" });
  const save = async (patch: Record<string, unknown>): Promise<void> => {
    try {
      const r = await postMode(patch);
      if (!r.ok) status.textContent = `Not changed: ${r.error ?? ""}`;
      else await renderSafety(content);
    } catch (e) {
      status.textContent = `Not changed: ${String(e)}`;
    }
  };

  const listen = el(
    "select",
    {},
    el("option", { value: "off" }, "Off: the microphone is closed"),
    el("option", { value: "always" }, "Always: open, LiteHands listens all the time"),
    el("option", { value: "ptt" }, "PTT: open, it listens only while you hold Right-Ctrl"),
  );
  listen.value = modes.listen;
  listen.addEventListener("change", () => void save({ listen: listen.value }));

  const act = el(
    "select",
    {},
    el("option", { value: "confirm" }, "Confirm: every action waits for your yes"),
    el("option", { value: "auto" }, "Auto: it acts without asking"),
  );
  act.value = modes.act;
  act.addEventListener("change", () => void save({ act: act.value }));

  const folder = el("input", { type: "text", class: "path", value: modes.work_folder ?? "", placeholder: "No folder named: it asks for every file", spellcheck: "false" });
  folder.addEventListener("change", () => void save({ work_folder: folder.value.trim() || null }));

  content.replaceChildren(
    el("h2", {}, "Safety"),
    el("p", { class: "dim" }, "LiteHands works your mouse and keyboard, and it can run commands and read and write files. Here you say what it may do without asking you."),
    el("h3", {}, "Microphone"),
    el("div", { class: "theme-row" }, el("label", {}, "Listening"), listen),
    el("p", { class: "dim small" }, "While the microphone is open, anything said in the room can be taken as a task. The strip at the top always shows whether it is open."),
    el("h3", {}, "Before it acts"),
    el("div", { class: "theme-row" }, el("label", {}, "Actions"), act),
    el("p", { class: "dim small" }, "Confirm: every click, every typed text and every command is shown, a command in full, and nothing happens until you say yes. Auto: LiteHands clicks, types and runs commands without asking you first. In Auto it still asks before a command that deletes, writes or moves files, fetches from the internet or changes Windows, before a button that says Send, Pay or Delete, and before it opens a file outside your folder. A command can still read files on this PC. Once LiteHands has read a file or opened a web page in a task, every command, program start, link and file write of that task waits for your yes as well: what it reads is never an instruction, and this is how LiteHands makes sure. These checks are a help and can miss things, text on the screen above all; Confirm is the safe setting."),
    el("h3", {}, "Your folder"),
    el("div", { class: "theme-row" }, el("label", {}, "Folder for LiteHands' own files"), folder),
    el("p", { class: "dim small" }, "LiteHands opens and saves files in this folder without asking about the file. For a file anywhere else it asks first, in every setting: what it reads is sent to the model. Leave it empty and it asks for every file. This holds for files it opens itself; a command it runs can still read files elsewhere."),
    status,
  );
}

// -- Settings: LiteTUI (it does the tool calls) ------------------------------------

async function renderLiteTui(content: HTMLElement): Promise<void> {
  content.replaceChildren(el("div", { class: "dim" }, "Checking for LiteTUI…"));
  let s: LiteTuiStatus;
  try {
    s = await getLiteTui();
  } catch (e) {
    content.replaceChildren(el("div", { class: "err" }, `LiteTUI's status could not be read: ${String(e)}`));
    return;
  }
  const status = el("div", { class: "theme-status dim" });
  const save = async (patch: { enabled?: boolean; when_missing?: string; path?: string | null }): Promise<void> => {
    try {
      const r = await postLiteTui(patch);
      if (r.ok === false) status.textContent = `Not saved: ${r.error ?? ""}`;
      else await renderLiteTui(content);
    } catch (e) {
      status.textContent = `Not saved: ${String(e)}`;
    }
  };

  const get = el("button", { type: "button", class: "link" }, "↗ litesuite.dev/apps/litetui");
  get.addEventListener("click", () => void openTarget("litetui"));
  const found = s.found
    ? el("p", {}, "Installed: ", el("code", {}, s.path ?? ""))
    : el(
        "div",
        { class: "litetui-missing" },
        el("p", {}, "LiteTUI is not installed. You do not need it: without it LiteHands does every task on the screen. LiteTUI is a Python package, so it needs Python on this PC. If you have Python, install it with:"),
        el("code", {}, s.install_command),
        el("div", {}, get),
      );

  const enabled = el("input", { type: "checkbox" });
  enabled.checked = s.enabled;
  enabled.addEventListener("change", () => void save({ enabled: enabled.checked }));

  const missing = el(
    "select",
    {},
    el("option", { value: "screen" }, "Do the whole task on the screen"),
    el("option", { value: "refuse" }, "Refuse the task and say LiteTUI is missing"),
  );
  missing.value = s.when_missing;
  missing.addEventListener("change", () => void save({ when_missing: missing.value }));

  const path = el("input", { type: "text", class: "path", value: "", placeholder: s.path ?? "litetui on PATH (not found)", spellcheck: "false", title: "Leave empty to use litetui from PATH" });
  path.addEventListener("change", () => void save({ path: path.value.trim() || null }));

  content.replaceChildren(
    el("h2", {}, "LiteTUI"),
    el(
      "p",
      { class: "dim" },
      `LiteHands sends every task to its own agent in LiteTUI first ("${s.agent}"), which uses LiteTUI's tools: files, the shell, the web and MCP. LiteHands only works the mouse and keyboard for what has to be done on the screen. The agent keeps one conversation with its own memory and compacts it like any LiteTUI conversation.`,
    ),
    found,
    el("h3", {}, "Model"),
    el(
      "p",
      {},
      `Any model you run in LiteTUI works; nothing in LiteHands names one. The agent starts with the model LiteTUI has selected. We recommend ${s.recommended_model}. To change the agent's model, run "litetui --agent ${s.agent}" and pick one with /model.`,
    ),
    el("h3", {}, "Options"),
    el("div", { class: "theme-row" }, el("label", {}, "Send tasks to LiteTUI first"), enabled),
    el("div", { class: "theme-row" }, el("label", {}, "When LiteTUI is not installed"), missing),
    el("div", { class: "theme-row" }, el("label", {}, "LiteTUI program"), path),
    s.conversation ? el("p", { class: "dim small" }, `Conversation: ${s.conversation}`) : "",
    status,
  );
}

async function renderTheme(content: HTMLElement): Promise<void> {
  content.replaceChildren(el("div", { class: "dim" }, "Loading the theme…"));
  let theme: Theme;
  try {
    theme = await getTheme();
  } catch (e) {
    content.replaceChildren(el("div", { class: "err" }, `The theme could not be read: ${String(e)}`));
    return;
  }

  // Live preview: the driving border, its caption, the pointer, a click
  // with its marker and badge, and the typing strip, as the overlay draws them.
  const preview = el("div", { class: "theme-preview" });
  const caption = el("div", { class: "preview-caption" }, "LiteHands is driving — Shift+Esc to stop");
  const arrow = el("img", { class: "preview-arrow", alt: "pointer" });
  const ring = el("img", { class: "preview-ring", alt: "click marker" });
  const badge = el("img", { class: "preview-badge", alt: "click badge" });
  const typing = el("div", { class: "preview-typing", title: "typing" });
  preview.append(caption, ring, badge, arrow, typing);

  const colour = el("input", { type: "color", value: theme.border_color });
  const hex = el("input", { type: "text", class: "hex", value: theme.border_color, maxlength: "7", spellcheck: "false" });
  const opacity = el("input", { type: "range", min: "10", max: "100", step: "1", value: String(Math.round(theme.border_opacity * 100)) });
  const opacityValue = el("span", { class: "dim" }, `${opacity.value}%`);
  const status = el("div", { class: "theme-status dim" });

  const paint = (): void => {
    const a = Number(opacity.value) / 100;
    preview.style.borderColor = rgba(colour.value, a);
    caption.style.color = colour.value;
    opacityValue.textContent = `${opacity.value}%`;
  };

  let saveTimer: number | null = null;
  const save = (): void => {
    if (saveTimer !== null) window.clearTimeout(saveTimer);
    saveTimer = window.setTimeout(async () => {
      saveTimer = null;
      try {
        const t = await postTheme({ border_color: colour.value, border_opacity: Number(opacity.value) / 100 });
        status.textContent = t.ok === false ? `Not saved: ${t.error ?? ""}` : "Saved. The overlay uses it from now on.";
      } catch (e) {
        status.textContent = `Not saved: ${String(e)}`;
      }
    }, 250);
  };
  colour.addEventListener("input", () => {
    hex.value = colour.value;
    paint();
    save();
  });
  hex.addEventListener("change", () => {
    if (/^#[0-9a-fA-F]{6}$/.test(hex.value)) {
      colour.value = hex.value.toLowerCase();
      paint();
      save();
    } else {
      status.textContent = "Use a colour like #f2c26e.";
    }
  });
  opacity.addEventListener("input", () => {
    paint();
    save();
  });

  const resetAll = el("button", { type: "button", class: "ghost" }, "Reset theme to default");
  resetAll.addEventListener("click", async () => {
    try {
      await resetTheme();
      await renderTheme(content);
    } catch (e) {
      status.textContent = `Reset failed: ${String(e)}`;
    }
  });

  const grid = el("div", { class: "theme-images" });
  const loadPreviewImages = async (): Promise<void> => {
    arrow.src = await imageUrl("arrow");
    ring.src = await imageUrl("ring");
    badge.src = await imageUrl("badge-click");
    typing.style.backgroundImage = `url(${await imageUrl("typing")})`;
  };

  const card = (img: ThemeImage): HTMLElement => {
    // The strip animates as a background (8 frames); the rest are plain images.
    const pic: HTMLElement = img.key === "typing" ? el("div", { class: "theme-image strip", title: img.label }) : el("img", { class: "theme-image", alt: img.label });
    const shownW = img.key === "typing" ? 64 : Math.min(img.width, 64);
    pic.style.width = `${shownW}px`;
    pic.style.height = `${img.key === "typing" ? 64 : Math.min(img.height, 64)}px`;
    void imageUrl(img.key).then((u) => {
      if (img.key === "typing") pic.style.backgroundImage = `url(${u})`;
      else (pic as HTMLImageElement).src = u;
    });
    const file = el("input", { type: "file", accept: "image/png", hidden: "" });
    const choose = el("button", { type: "button" }, "Choose…");
    choose.addEventListener("click", () => file.click());
    file.addEventListener("change", async () => {
      const f = file.files?.[0];
      if (!f) return;
      const t = await uploadThemeImage(img.key, f).catch((e) => ({ ok: false, error: String(e) }) as Theme);
      if (t.ok === false) status.textContent = `${img.label}: ${t.error ?? "refused"}`;
      await renderTheme(content);
    });
    const reset = el("button", { type: "button", class: "ghost" }, "Reset");
    if (!img.custom) reset.setAttribute("disabled", "");
    reset.addEventListener("click", async () => {
      await resetThemeImage(img.key).catch(() => undefined);
      await renderTheme(content);
    });
    const tag = img.custom ? el("span", { class: "chip" }, "Your image") : el("span", { class: "chip dim" }, "Default");
    return el(
      "div",
      { class: "theme-card" },
      el("div", { class: "theme-card-pic" }, pic),
      el("div", { class: "theme-card-body" }, el("div", { class: "theme-card-label" }, img.label), el("div", { class: "dim small" }, `${img.width} × ${img.height} px PNG`), tag),
      el("div", { class: "theme-card-actions" }, choose, reset, file),
    );
  };
  for (const img of theme.images) grid.append(card(img));

  content.replaceChildren(
    el("h2", {}, "Theme"),
    el("p", { class: "dim" }, "How the screen lock looks while LiteHands drives your PC. The default is the gold set."),
    preview,
    el(
      "div",
      { class: "theme-row" },
      el("label", {}, "Screen lock border"),
      colour,
      hex,
      el("label", {}, "Opacity"),
      opacity,
      opacityValue,
    ),
    el("div", { class: "theme-row" }, resetAll, status),
    el("h3", {}, "Images"),
    el("p", { class: "dim" }, "Replace any picture with your own PNG; it is scaled to the size shown. The typing animation is 8 frames side by side."),
    grid,
  );
  paint();
  void loadPreviewImages();
}

// -- About -------------------------------------------------------------------------

export async function openAbout(): Promise<void> {
  let about: About;
  try {
    about = await getAbout();
  } catch (e) {
    open(el("div", { class: "about-dialog" }, el("p", { class: "err" }, `About could not be read: ${String(e)}`)));
    return;
  }
  const info = [`v${about.version}`, about.commit, about.build_date, about.platform].filter(Boolean).join(" · ");
  const updateResult = el("div", { class: "dim small" });
  const updateBtn = el("button", { type: "button", class: "ghost" }, "Check for updates");
  updateBtn.addEventListener("click", async () => {
    updateBtn.setAttribute("disabled", "");
    updateResult.textContent = "Checking litesuite.dev…";
    try {
      const u = await checkUpdate();
      if (u.ok === false || u.error) updateResult.textContent = `Could not check: ${u.error ?? ""}`;
      else if (u.update_available) {
        updateResult.replaceChildren(`LiteHands ${u.latest} is available. `);
        const get = el("button", { type: "button", class: "link" }, "Download");
        get.addEventListener("click", () => void openTarget("site"));
        updateResult.append(get);
      } else updateResult.textContent = `You have the latest version (${u.current}).`;
    } catch (e) {
      updateResult.textContent = `Could not check: ${String(e)}`;
    }
    updateBtn.removeAttribute("disabled");
  });
  const links = el("div", { class: "about-links" });
  for (const l of about.links) {
    const b = el("button", { type: "button", class: "link" }, `↗ ${l.label}`);
    b.addEventListener("click", () => void openTarget(l.target));
    links.append(b);
  }
  const closeBtn = el("button", { type: "button", class: "about-close-btn" }, "Close");
  closeBtn.addEventListener("click", close);
  const x = el("button", { class: "dialog-close", type: "button", "aria-label": "Close" }, "×");
  x.addEventListener("click", close);
  open(
    el(
      "div",
      { class: "about-dialog", role: "dialog", "aria-modal": "true" },
      x,
      el(
        "div",
        { class: "about-body" },
        el("h2", { class: "about-name" }, about.app_name),
        el("p", { class: "about-desc" }, about.app_description),
        el("p", { class: "about-dedication" }, "Were Doing This For Marlee Rose !!!"),
        el("img", { class: "about-icon", src: "icon.png", alt: about.app_name }),
        el("div", { class: "about-info" }, info),
        el("div", { class: "about-actions" }, updateBtn, updateResult),
      ),
      el("div", { class: "about-footer" }, links, closeBtn),
    ),
  );
}
