//! Settings > Theme and About (Ryan 2026-12-17, via Sentinel edeca516):
//! "ya make those the default theme, allow the user to set there own images
//! in app. and screenlock border color and opacity ... add a theme section to
//! its settings and make sure it has an about like liteimage".
//!
//! The default theme is pccontrol's gold set (lh-act `overlay::art`). The
//! user's own images live in `%APPDATA%\LiteHands\theme\<key>.png`, the
//! border colour and opacity in settings.json. The UI reaches all of it
//! through the control API's extra routes (`routes`).

use std::path::{Path, PathBuf};

use lh_act::overlay::{self, Art, OverlayTheme};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The border colour and opacity (settings.json `theme`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThemeSettings {
    /// "#rrggbb".
    pub border_color: String,
    /// 0.1 ..= 1.0.
    pub border_opacity: f32,
}

pub const DEFAULT_BORDER: &str = "#f2c26e";
pub const MIN_OPACITY: f32 = 0.1;

impl Default for ThemeSettings {
    fn default() -> Self {
        Self { border_color: DEFAULT_BORDER.into(), border_opacity: 1.0 }
    }
}

/// Where the user's images live: beside settings.json.
pub fn theme_dir(settings_path: &Path) -> PathBuf {
    settings_path.parent().map(|p| p.join("theme")).unwrap_or_else(|| PathBuf::from("theme"))
}

fn known(key: &str) -> Result<(), String> {
    if overlay::image_keys().iter().any(|k| k == key) {
        Ok(())
    } else {
        Err(format!("no theme image {key:?}"))
    }
}

fn custom_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.png"))
}

/// The user's picture for `key`, when there is one.
pub fn custom_image(dir: &Path, key: &str) -> Option<Vec<u8>> {
    std::fs::read(custom_path(dir, key)).ok()
}

/// What the UI previews for `key`: the user's picture, else the default.
pub fn image_bytes(dir: &Path, key: &str) -> Result<Vec<u8>, String> {
    known(key)?;
    Ok(custom_image(dir, key).unwrap_or_else(|| overlay::default_image(key).unwrap_or_default().to_vec()))
}

/// Keep the user's picture for `key`, after proving it decodes.
pub fn set_image(dir: &Path, key: &str, bytes: &[u8]) -> Result<(), String> {
    known(key)?;
    overlay::Sprite::from_png(bytes, Some(overlay::image_size(key)))
        .map_err(|e| format!("not a PNG this app can read: {e}"))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("theme dir: {e}"))?;
    std::fs::write(custom_path(dir, key), bytes).map_err(|e| format!("theme image write: {e}"))
}

/// Back to the default picture for `key`.
pub fn reset_image(dir: &Path, key: &str) -> Result<(), String> {
    known(key)?;
    match std::fs::remove_file(custom_path(dir, key)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("theme image reset: {e}")),
        _ => Ok(()),
    }
}

/// Apply a {"border_color"?, "border_opacity"?} patch, checked.
pub fn patched(t: &ThemeSettings, patch: &Value) -> Result<ThemeSettings, String> {
    let mut out = t.clone();
    if let Some(c) = patch.get("border_color") {
        let c = c.as_str().ok_or("border_color must be a string")?;
        overlay::parse_hex(c).ok_or_else(|| format!("border_color {c:?} is not #rrggbb"))?;
        out.border_color = c.to_lowercase();
    }
    if let Some(o) = patch.get("border_opacity") {
        let o = o.as_f64().ok_or("border_opacity must be a number")? as f32;
        out.border_opacity = o.clamp(MIN_OPACITY, 1.0);
    }
    Ok(out)
}

/// The overlay's theme, and any user picture that did not decode.
pub fn overlay_theme(t: &ThemeSettings, dir: &Path) -> (OverlayTheme, Vec<String>) {
    let custom = |key: &str| custom_image(dir, key);
    let (art, errors) = Art::load_with(&custom).unwrap_or_else(|e| {
        (Art::load().expect("the built-in images decode (tested)"), vec![e])
    });
    let border = overlay::parse_hex(&t.border_color).unwrap_or(overlay::ACCENT);
    let opacity = (t.border_opacity.clamp(MIN_OPACITY, 1.0) * 255.0).round() as u8;
    (OverlayTheme { border, opacity, art }, errors)
}

fn label(key: &str) -> String {
    match key {
        "arrow" => "Pointer arrow".into(),
        "ring" => "Click marker".into(),
        "typing" => "Typing animation (8 frames side by side)".into(),
        _ => {
            let name = key.trim_start_matches("badge-");
            let name = match name {
                "doubleclick" => "double click",
                "rightclick" => "right click",
                other => other,
            };
            format!("Badge: {name}")
        }
    }
}

/// GET /theme.
pub fn theme_json(t: &ThemeSettings, dir: &Path) -> Value {
    let images: Vec<Value> = overlay::image_keys()
        .iter()
        .map(|k| {
            let (w, h) = overlay::image_size(k);
            json!({ "key": k, "label": label(k), "width": w, "height": h, "custom": custom_path(dir, k).is_file() })
        })
        .collect();
    json!({
        "border_color": t.border_color,
        "border_opacity": t.border_opacity,
        "default_border_color": DEFAULT_BORDER,
        "images": images,
    })
}

// ---------------------------------------------------------------------------
// About
// ---------------------------------------------------------------------------

pub const SITE: &str = "https://litesuite.dev/apps/litehands";
pub const DOCS: &str = "https://litesuite.dev/docs/litehands";
pub const GITHUB: &str = "https://github.com/ahostbr/LiteHands";
pub const MANIFEST: &str = "https://litesuite.dev/manifest.json";

/// GET /about: what LiteImage's About shows, for LiteHands.
pub fn about_json() -> Value {
    json!({
        "app_name": "LiteHands",
        "app_description": "Local voice and screen computer use for Windows. A vision model on your own GPU sees your monitors and works your mouse and keyboard while you talk to it.",
        "version": env!("CARGO_PKG_VERSION"),
        "commit": env!("LITEHANDS_COMMIT"),
        "build_date": env!("LITEHANDS_BUILD_DATE"),
        "platform": format!("Windows {}", std::env::consts::ARCH),
        "license": "MIT",
        "links": [
            { "label": "litesuite.dev", "target": "site" },
            { "label": "Docs", "target": "docs" },
            { "label": "GitHub", "target": "github" },
            { "label": "Licences", "target": "notices" },
        ],
    })
}

/// POST /open {"target"}: only these, so the API never opens an arbitrary
/// path or URL.
pub fn open_target(target: &str) -> Result<String, String> {
    let exe_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf));
    let what = match target {
        "site" => SITE.to_string(),
        "docs" => DOCS.to_string(),
        "github" => GITHUB.to_string(),
        "litetui" => crate::litetui::INSTALL_URL.to_string(),
        "notices" | "license" => {
            let file = if target == "notices" { "THIRD-PARTY-NOTICES.txt" } else { "LICENSE.txt" };
            let path = exe_dir.map(|d| d.join(file)).filter(|p| p.is_file());
            match path {
                Some(p) => p.display().to_string(),
                // A dev build has no installed notices: the repository has them.
                None => format!("{GITHUB}/blob/master/{}", if target == "notices" { "THIRD-PARTY-NOTICES.txt" } else { "LICENSE" }),
            }
        }
        other => return Err(format!("unknown target {other:?}")),
    };
    std::process::Command::new("explorer")
        .arg(&what)
        .spawn()
        .map_err(|e| format!("open {what}: {e}"))?;
    Ok(what)
}

/// "1.2.10" > "1.2.9".
pub fn newer(latest: &str, current: &str) -> bool {
    let parse = |v: &str| v.split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    parse(latest) > parse(current)
}

/// GET /update: the manifest's LiteHands version against this build's.
pub fn check_update() -> Result<Value, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("update check: {e}"))?;
    let text = rt.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|e| e.to_string())?;
        let res = client.get(MANIFEST).send().await.map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            return Err(format!("litesuite.dev answered {}", res.status()));
        }
        res.text().await.map_err(|e| e.to_string())
    })?;
    let manifest: Value = serde_json::from_str(&text).map_err(|e| format!("manifest: {e}"))?;
    update_from_manifest(&manifest, env!("CARGO_PKG_VERSION"))
}

/// The update answer for a manifest (split out so it is tested offline).
pub fn update_from_manifest(manifest: &Value, current: &str) -> Result<Value, String> {
    let latest = manifest["apps"]
        .as_array()
        .and_then(|apps| apps.iter().find(|a| a["id"] == "litehands"))
        .and_then(|a| a["version"].as_str())
        .ok_or("the manifest has no LiteHands entry yet")?;
    Ok(json!({
        "current": current,
        "latest": latest,
        "update_available": newer(latest, current),
        "download": SITE,
    }))
}

// ---------------------------------------------------------------------------
// Control API routes (behind the same token as every route)
// ---------------------------------------------------------------------------

/// GET /theme, POST /theme, GET|POST /theme/image/<key>,
/// POST /theme/image/<key>/reset, POST /theme/reset, GET /about,
/// POST /open, GET /update, GET|POST /litetui.
pub fn routes(rt: std::sync::Arc<crate::runtime::Runtime>) -> lh_agent::control::ExtraRoutes {
    use lh_agent::control::Reply;
    std::sync::Arc::new(move |method: &str, path: &str, body: &[u8]| {
        let ok = |v: Value| Reply::json(200, &v);
        let bad = |e: String| Reply::json(400, &json!({ "ok": false, "error": e }));
        let dir = rt.theme_dir();
        let theme = || rt.settings.lock().unwrap().theme.clone();
        let reply = match (method, path) {
            ("GET", "/theme") => ok(theme_json(&theme(), &dir)),
            ("POST", "/theme") => match serde_json::from_slice::<Value>(body).map_err(|e| e.to_string()).and_then(|p| rt.set_theme(&p)) {
                Ok(t) => ok(theme_json(&t, &dir)),
                Err(e) => bad(e),
            },
            ("POST", "/theme/reset") => {
                let reset = overlay::image_keys().iter().try_for_each(|k| reset_image(&dir, k)).and_then(|_| {
                    let d = ThemeSettings::default();
                    rt.set_theme(&json!({ "border_color": d.border_color, "border_opacity": d.border_opacity }))
                });
                match reset {
                    Ok(t) => ok(theme_json(&t, &dir)),
                    Err(e) => bad(e),
                }
            }
            ("GET", p) if p.starts_with("/theme/image/") => match image_bytes(&dir, &p["/theme/image/".len()..]) {
                Ok(bytes) => Reply { status: 200, content_type: "image/png", body: bytes },
                Err(e) => Reply::json(404, &json!({ "error": e })),
            },
            ("POST", p) if p.starts_with("/theme/image/") => {
                let rest = &p["/theme/image/".len()..];
                let done = match rest.strip_suffix("/reset") {
                    Some(key) => reset_image(&dir, key),
                    None => set_image(&dir, rest, body),
                };
                match done {
                    Ok(()) => {
                        rt.apply_theme();
                        ok(theme_json(&theme(), &dir))
                    }
                    Err(e) => bad(e),
                }
            }
            ("GET", "/about") => ok(about_json()),
            ("POST", "/open") => {
                let target = serde_json::from_slice::<Value>(body).ok().and_then(|v| v["target"].as_str().map(str::to_string));
                match target.ok_or_else(|| "open needs {\"target\"}".to_string()).and_then(|t| open_target(&t)) {
                    Ok(what) => ok(json!({ "ok": true, "opened": what })),
                    Err(e) => bad(e),
                }
            }
            ("GET", "/litetui") => ok(crate::litetui::status_json(&rt.settings.lock().unwrap().litetui)),
            ("POST", "/litetui") => match serde_json::from_slice::<Value>(body).map_err(|e| e.to_string()).and_then(|p| rt.set_litetui(&p)) {
                Ok(s) => ok(crate::litetui::status_json(&s)),
                Err(e) => bad(e),
            },
            ("GET", "/update") => match check_update() {
                Ok(v) => ok(v),
                Err(e) => Reply::json(502, &json!({ "ok": false, "error": e })),
            },
            // Not a theme route: the first-start page's routes are tried next.
            _ => return crate::setup::route(&rt, method, path, body),
        };
        Some(reply)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lh-theme-{name}"));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn png() -> Vec<u8> {
        let mut out = Vec::new();
        image::RgbaImage::from_pixel(3, 3, image::Rgba([10, 200, 30, 255]))
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn a_users_picture_is_kept_previewed_and_reset() {
        let dir = tmp("images");
        let default = image_bytes(&dir, "badge-click").unwrap();
        assert_eq!(default, overlay::default_image("badge-click").unwrap(), "the default before any change");
        assert!(set_image(&dir, "badge-click", b"nope").is_err(), "a non-PNG is refused");
        set_image(&dir, "badge-click", &png()).unwrap();
        assert_eq!(image_bytes(&dir, "badge-click").unwrap(), png());
        let listed = theme_json(&ThemeSettings::default(), &dir);
        let click = listed["images"].as_array().unwrap().iter().find(|i| i["key"] == "badge-click").unwrap();
        assert_eq!(click["custom"], json!(true));
        let (theme, errors) = overlay_theme(&ThemeSettings::default(), &dir);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(theme.art.badge(lh_act::actions::Badge::Click).rgba[0], [10, 200, 30, 255], "the overlay draws it");
        reset_image(&dir, "badge-click").unwrap();
        reset_image(&dir, "badge-click").unwrap();
        assert_eq!(image_bytes(&dir, "badge-click").unwrap(), default, "reset brings the default back");
        assert!(set_image(&dir, "../evil", &png()).is_err(), "only known keys");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn border_colour_and_opacity_are_checked_and_drawn() {
        let t = ThemeSettings::default();
        assert_eq!(t.border_color, "#f2c26e", "gold by default");
        let p = patched(&t, &json!({ "border_color": "#FF0000", "border_opacity": 0.5 })).unwrap();
        assert_eq!((p.border_color.as_str(), p.border_opacity), ("#ff0000", 0.5));
        assert!(patched(&t, &json!({ "border_color": "red" })).is_err());
        assert_eq!(patched(&t, &json!({ "border_opacity": 0.0 })).unwrap().border_opacity, MIN_OPACITY, "never invisible");
        let (theme, _) = overlay_theme(&p, &tmp("none"));
        assert_eq!((theme.border, theme.opacity), ((255, 0, 0), 128));
    }

    #[test]
    fn the_update_check_reads_the_manifest() {
        let m = json!({ "apps": [{ "id": "litedock", "version": "9.9.9" }, { "id": "litehands", "version": "0.2.0" }] });
        assert_eq!(update_from_manifest(&m, "0.1.0").unwrap()["update_available"], json!(true));
        assert_eq!(update_from_manifest(&m, "0.2.0").unwrap()["update_available"], json!(false));
        assert!(newer("0.1.10", "0.1.9") && !newer("0.1.0", "0.1.0"));
        assert!(update_from_manifest(&json!({ "apps": [] }), "0.1.0").is_err());
    }

    #[test]
    fn about_names_the_build_and_only_fixed_links() {
        let a = about_json();
        assert_eq!(a["version"], json!(env!("CARGO_PKG_VERSION")));
        assert!(!a["commit"].as_str().unwrap().is_empty());
        assert_eq!(a["build_date"].as_str().unwrap().len(), 10, "YYYY-MM-DD");
        assert!(open_target("C:\\Windows\\System32\\cmd.exe").is_err(), "no arbitrary targets");
    }
}
