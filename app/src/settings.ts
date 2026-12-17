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
  checkUpdate,
  getAbout,
  getLiteTui,
  getTheme,
  openTarget,
  postLiteTui,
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
  const liteTuiNav = el("button", { class: "settings-nav-item on", type: "button" }, "LiteTUI");
  const themeNav = el("button", { class: "settings-nav-item", type: "button" }, "Theme");
  const aboutNav = el("button", { class: "settings-nav-item", type: "button" }, "About");
  aboutNav.addEventListener("click", () => void openAbout());
  const show = (nav: HTMLElement, render: (c: HTMLElement) => Promise<void>): void => {
    for (const n of [liteTuiNav, themeNav]) n.classList.toggle("on", n === nav);
    void render(content);
  };
  liteTuiNav.addEventListener("click", () => show(liteTuiNav, renderLiteTui));
  themeNav.addEventListener("click", () => show(themeNav, renderTheme));
  const closeBtn = el("button", { class: "dialog-close", type: "button", "aria-label": "Close" }, "×");
  closeBtn.addEventListener("click", close);
  const panel = el(
    "div",
    { class: "settings-panel", role: "dialog", "aria-modal": "true" },
    el("nav", { class: "settings-nav" }, el("div", { class: "settings-title" }, "Settings"), liteTuiNav, themeNav, el("div", { class: "spacer" }), aboutNav),
    content,
    closeBtn,
  );
  open(panel);
  void renderLiteTui(content);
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
        el("p", {}, "LiteTUI is not installed. LiteHands does not install it for you. Install it with:"),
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
