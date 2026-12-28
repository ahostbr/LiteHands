// Control API client (T5.4). Plain fetch + a fetch-based SSE reader:
// EventSource cannot carry the Authorization header, and the same bundle
// must work from the Tauri window AND a LiteSuite panel (cross-origin).
//
// Where the token comes from, in order: URL query (?token=), URL fragment
// (#t= — the Tauri window gets it this way; fragments never reach a
// server), localStorage (the LiteSuite panel can persist what its launcher
// handed it), empty (loopback default install).

export interface Modes {
  listen: string;
  act: string;
  backend: string;
  hard_step_claude: boolean;
  /** "auto" | "video" | "screenshots": what a task's turns carry of each changed monitor. */
  vision: string;
  /** The folder named for LiteHands' own files; a file anywhere else asks first. */
  work_folder?: string | null;
  /** Whether the microphone is open now (not the same as `listen`). */
  microphone?: boolean;
  /** Why speaking does not work, in plain words; absent when it works or is switched off. */
  speech?: string | null;
}

/** An action waiting for a yes (Confirm mode). */
export interface Pending {
  id: number;
  kind: string;
  summary: string;
  at?: { x: number; y: number } | null;
}

export interface State {
  ok: boolean;
  halted: boolean;
  port: number;
  log_path: string;
  modes?: Modes;
  monitors?: number[];
  pending?: Pending | null;
  /** The app's version (its CARGO_PKG_VERSION), for the footer. */
  version?: string;
}

export interface LogEntry {
  ts: string;
  run_id?: string;
  task_id?: string;
  stage: string;
  event: string;
  data: Record<string, unknown>;
}

function params(): URLSearchParams {
  return new URLSearchParams(location.search);
}

function fromFragment(): string {
  const h = location.hash.replace(/^#/, "");
  const m = /(?:^|&)t=([^&]*)/.exec(h);
  return m ? decodeURIComponent(m[1]) : "";
}

const q = params();
export const API: string =
  q.get("api") || localStorage.getItem("litehands-api") || "http://127.0.0.1:7480";
export const TOKEN: string =
  q.get("token") || fromFragment() || localStorage.getItem("litehands-token") || "";
if (q.get("api")) localStorage.setItem("litehands-api", API);
if (q.get("token")) localStorage.setItem("litehands-token", q.get("token") ?? "");

function headers(): Record<string, string> {
  const h: Record<string, string> = {};
  if (TOKEN) h["Authorization"] = `Bearer ${TOKEN}`;
  return h;
}

async function json<T>(res: Response): Promise<T> {
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
  return (await res.json()) as T;
}

/** The JSON body even on a 4xx: refusals (409) carry the reason in it. */
async function answer<T>(res: Response): Promise<T> {
  try {
    return (await res.json()) as T;
  } catch {
    throw new Error(`HTTP ${res.status}`);
  }
}

export async function getState(): Promise<State> {
  const r = await fetch(`${API}/state`, { headers: headers() });
  return json<State>(r);
}

export async function postTask(transcript: string): Promise<{ ok: boolean; task_id?: string; error?: string }> {
  const r = await fetch(`${API}/task`, {
    method: "POST",
    headers: { ...headers(), "Content-Type": "application/json" },
    body: JSON.stringify({ transcript }),
  });
  return answer(r);
}

export async function postResume(): Promise<{ ok: boolean; halted?: boolean; error?: string }> {
  const r = await fetch(`${API}/resume`, { method: "POST", headers: headers() });
  return answer(r);
}

export async function postConfirm(yes: boolean, id?: number): Promise<{ ok: boolean; error?: string }> {
  const r = await fetch(`${API}/confirm`, {
    method: "POST",
    headers: { ...headers(), "Content-Type": "application/json" },
    body: JSON.stringify(id === undefined ? { yes } : { yes, id }),
  });
  return answer(r);
}

export async function postHalt(): Promise<{ ok: boolean; halted: boolean }> {
  const r = await fetch(`${API}/halt`, { method: "POST", headers: headers() });
  return json(r);
}

export async function postMode(body: Record<string, unknown>): Promise<{ ok: boolean; modes?: Modes; error?: string }> {
  const r = await fetch(`${API}/mode`, {
    method: "POST",
    headers: { ...headers(), "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  return json(r);
}

// -- Settings > Theme and About ------------------------------------------------

export interface ThemeImage {
  key: string;
  label: string;
  width: number;
  height: number;
  custom: boolean;
}

export interface Theme {
  border_color: string;
  border_opacity: number;
  default_border_color: string;
  images: ThemeImage[];
  ok?: boolean;
  error?: string;
}

export interface About {
  app_name: string;
  app_description: string;
  version: string;
  commit: string;
  build_date: string;
  platform: string;
  license: string;
  links: { label: string; target: string }[];
}

export interface UpdateCheck {
  current?: string;
  latest?: string;
  update_available?: boolean;
  download?: string;
  ok?: boolean;
  error?: string;
}

export async function getTheme(): Promise<Theme> {
  return json<Theme>(await fetch(`${API}/theme`, { headers: headers() }));
}

export async function postTheme(patch: { border_color?: string; border_opacity?: number }): Promise<Theme> {
  const r = await fetch(`${API}/theme`, {
    method: "POST",
    headers: { ...headers(), "Content-Type": "application/json" },
    body: JSON.stringify(patch),
  });
  return answer<Theme>(r);
}

export async function resetTheme(): Promise<Theme> {
  return answer<Theme>(await fetch(`${API}/theme/reset`, { method: "POST", headers: headers() }));
}

/** The image the overlay draws for `key`: the user's own, else the default. */
export async function themeImage(key: string): Promise<Blob> {
  const r = await fetch(`${API}/theme/image/${key}?t=${Date.now()}`, { headers: headers() });
  if (!r.ok) throw new Error(`theme image ${key}: HTTP ${r.status}`);
  return r.blob();
}

export async function uploadThemeImage(key: string, file: Blob): Promise<Theme> {
  const r = await fetch(`${API}/theme/image/${key}`, {
    method: "POST",
    headers: { ...headers(), "Content-Type": "application/octet-stream" },
    body: file,
  });
  return answer<Theme>(r);
}

export async function resetThemeImage(key: string): Promise<Theme> {
  return answer<Theme>(await fetch(`${API}/theme/image/${key}/reset`, { method: "POST", headers: headers() }));
}

export async function getAbout(): Promise<About> {
  return json<About>(await fetch(`${API}/about`, { headers: headers() }));
}

export async function openTarget(target: string): Promise<{ ok: boolean; error?: string }> {
  const r = await fetch(`${API}/open`, {
    method: "POST",
    headers: { ...headers(), "Content-Type": "application/json" },
    body: JSON.stringify({ target }),
  });
  return answer(r);
}

/** GET /litetui: LiteTUI does the tool calls; is it installed? */
export interface LiteTuiStatus {
  found: boolean;
  path: string | null;
  enabled: boolean;
  when_missing: "screen" | "refuse";
  agent: string;
  conversation: string | null;
  install_command: string;
  install_url: string;
  recommended_model: string;
  ok?: boolean;
  error?: string;
}

export async function getLiteTui(): Promise<LiteTuiStatus> {
  return json<LiteTuiStatus>(await fetch(`${API}/litetui`, { headers: headers() }));
}

export async function postLiteTui(patch: { enabled?: boolean; when_missing?: string; path?: string | null }): Promise<LiteTuiStatus> {
  const r = await fetch(`${API}/litetui`, {
    method: "POST",
    headers: { ...headers(), "Content-Type": "application/json" },
    body: JSON.stringify(patch),
  });
  return answer<LiteTuiStatus>(r);
}

export async function checkUpdate(): Promise<UpdateCheck> {
  return answer<UpdateCheck>(await fetch(`${API}/update`, { headers: headers() }));
}

export async function fetchFrame(monitor: number): Promise<Blob> {
  const r = await fetch(`${API}/frame/${monitor}?t=${Date.now()}`, { headers: headers() });
  if (!r.ok) throw new Error(`frame ${monitor}: HTTP ${r.status}`);
  return r.blob();
}

/**
 * Live SSE tail of lh-log lines. Fetch-based (see above); calls `onEntry`
 * per parsed `data:` line and `onDown` once when the stream ends. Returns a
 * close handle; reconnecting is the caller's (main.ts retries every 2 s).
 */
export function openEvents(
  onEntry: (entry: LogEntry) => void,
  onDown: () => void,
): { close: () => void } {
  const ctrl = new AbortController();
  void (async () => {
    try {
      const res = await fetch(`${API}/events`, { headers: headers(), signal: ctrl.signal });
      if (!res.ok || !res.body) {
        onDown();
        return;
      }
      const reader = res.body.getReader();
      const dec = new TextDecoder();
      let buf = "";
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        buf += dec.decode(value, { stream: true });
        let nl: number;
        while ((nl = buf.indexOf("\n")) >= 0) {
          const line = buf.slice(0, nl).trim();
          buf = buf.slice(nl + 1);
          if (line.startsWith("data: ")) {
            try {
              onEntry(JSON.parse(line.slice(6)) as LogEntry);
            } catch {
              // A partial or non-JSON line: skip it, keep streaming.
            }
          }
        }
      }
      onDown();
    } catch {
      // Aborted or unreachable.
      onDown();
    }
  })();
  return { close: () => ctrl.abort() };
}