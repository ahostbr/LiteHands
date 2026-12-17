//! T2.5: the first-run check for Basalt video.
//!
//! Basalt prints its video state ONCE at start (`video  on, FFmpeg 8 (...)`
//! or `video  off` with the reason) — no health endpoint carries it
//! (confirmed against `docs/running.md` §Video and `docs/platforms.md`).
//! This module parses that line out of a server log and carries the plain
//! instructions for getting the FFmpeg shared DLLs onto the box.
//!
//! Downloading/installing the DLLs is NOT done by this crate: it touches the
//! engine dir, so it needs Sentinel's go-ahead first (sub-plan T2.5). They
//! were copied beside basalt.exe on 2026-12-17 (Sentinel bf7f3250), with the
//! same build's ffmpeg.exe, which [`find_encoder`] finds for the clips.

/// What the server's startup line says about video.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoLine {
    On { detail: String },
    Off { reason: String },
}

/// Parse one log line. Accepts the verbatim spacings the server prints
/// ("video  on, ..." / "video off, ..."); anything else is not a video line.
pub fn parse_video_line(line: &str) -> Option<VideoLine> {
    let flat = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(rest) = flat.strip_prefix("video on") {
        return Some(VideoLine::On { detail: rest.trim().trim_start_matches(',').trim().to_string() });
    }
    if let Some(rest) = flat.strip_prefix("video off") {
        return Some(VideoLine::Off { reason: rest.trim().trim_start_matches(',').trim().to_string() });
    }
    None
}

/// The LAST video line in a log (the server prints it at every start).
pub fn scan_last_video_line(log_text: &str) -> Option<String> {
    log_text
        .lines()
        .rev()
        .find(|l| parse_video_line(l).is_some())
        .map(str::to_string)
}

/// Read a server log file and report its video state.
pub fn check_log_file(path: &std::path::Path) -> Result<Option<VideoLine>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    Ok(scan_last_video_line(&text).and_then(|l| parse_video_line(&l)))
}

/// Plain instructions for getting FFmpeg 8 shared DLLs onto the box
/// (docs/platforms.md#ffmpeg-for-video). Kept as data so the runner can print
/// it verbatim when video is off.
pub const FFMPEG_INSTRUCTIONS: &str = "\
Basalt video needs FFmpeg 6-9 shared libraries at run time:
  libavformat, libavcodec, libavutil, libswscale (release 6, 7, 8 or 9).
On Windows these are avformat-62.dll (for 8) / avformat-63.dll (for 9) and
their companions, from gyan.dev or BtbN builds.
Place them BESIDE basalt.exe or in a directory on PATH — the current
directory is never searched. Then restart the server and confirm the
startup line prints 'video  on, FFmpeg <N>'.
Until then every video request is refused with the server's own reason;
lh-perceive falls back to PNG frames (video.rs select_parts).";

/// Where the installer puts its LGPL ffmpeg, relative to LiteHands.exe:
/// `app/src-tauri/tauri.conf.json` bundles `ffmpeg/*` as resources, which
/// Tauri places beside the exe. The installer's output dir and this search
/// path are two copies of one fact; the test below and the release check
/// (an extracted installer must hold this path) keep them together.
pub const BUNDLED_FFMPEG: &str = "ffmpeg/ffmpeg.exe";

/// The bundled ffmpeg for an exe at `exe`.
pub fn bundled_encoder(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    exe.parent().map(|d| d.join(BUNDLED_FFMPEG))
}

/// The ffmpeg that encodes clips: `LITEHANDS_FFMPEG` when set, else the
/// LGPL build the installer put beside LiteHands.exe ([`BUNDLED_FFMPEG`]),
/// else the LGPL build bundled beside Basalt (`~/.litesuite/llm/basalt-*/bin`,
/// the newest folder first). Never PATH: whatever ffmpeg happens to be there
/// (on this box a 2022 build shipped with RemotePC) is an unknown build
/// under an unknown licence. `Err` says what was looked at, for the
/// "video OFF" line.
pub fn find_encoder() -> Result<std::path::PathBuf, String> {
    if let Some(p) = std::env::var_os("LITEHANDS_FFMPEG") {
        let p = std::path::PathBuf::from(p);
        return if p.is_file() { Ok(p) } else { Err(format!("LITEHANDS_FFMPEG={} is not a file", p.display())) };
    }
    if let Some(p) = std::env::current_exe().ok().and_then(|e| bundled_encoder(&e)).filter(|p| p.is_file()) {
        return Ok(p);
    }
    let home = std::env::var_os("USERPROFILE").ok_or("USERPROFILE is not set")?;
    let llm = std::path::Path::new(&home).join(".litesuite").join("llm");
    let mut dirs: Vec<std::path::PathBuf> = std::fs::read_dir(&llm)
        .map_err(|e| format!("no ffmpeg: cannot list {}: {e}", llm.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("basalt-")))
        .collect();
    dirs.sort();
    dirs.iter()
        .rev()
        .map(|d| d.join("bin").join("ffmpeg.exe"))
        .find(|p| p.is_file())
        .ok_or_else(|| format!("no ffmpeg.exe in {}\\basalt-*\\bin (set LITEHANDS_FFMPEG)", llm.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_verbatim_startup_lines() {
        // D14 measurement on this box, 2026-12-15:
        let off = parse_video_line("video off, no FFmpeg libraries found (tried avformat-63..60.dll)");
        assert_eq!(
            off,
            Some(VideoLine::Off { reason: "no FFmpeg libraries found (tried avformat-63..60.dll)".to_string() })
        );
        // running.md §Video spacing (two spaces before "on"):
        let on = parse_video_line("video  on, FFmpeg 8 (libavformat 62)");
        assert_eq!(on, Some(VideoLine::On { detail: "FFmpeg 8 (libavformat 62)".to_string() }));
        assert!(parse_video_line("some other log line").is_none());
        assert!(parse_video_line("video maybe").is_none());
    }

    #[test]
    fn scan_takes_the_last_start() {
        let log = "video off, no FFmpeg libraries found (tried avformat-63..60.dll)\nnoise\nvideo  on, FFmpeg 8 (libavformat 62)\n";
        let line = scan_last_video_line(log).unwrap();
        assert!(line.contains("on"), "{line}");
        assert!(scan_last_video_line("nothing here").is_none());
    }

    #[test]
    fn check_log_file_reads_a_real_temp_log() {
        let dir = std::env::temp_dir().join("lh-perceive-ffmpeg");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("server.log");
        std::fs::write(&log, "boot\nvideo off, no FFmpeg libraries found (tried avformat-63..60.dll)\n").unwrap();
        let got = check_log_file(&log).unwrap();
        assert!(matches!(got, Some(VideoLine::Off { .. })));
        assert!(check_log_file(&dir.join("missing.log")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_bundled_encoder_is_where_the_installer_puts_it() {
        let conf: serde_json::Value = serde_json::from_str(include_str!("../../../app/src-tauri/tauri.conf.json")).unwrap();
        let resources = &conf["bundle"]["resources"];
        let target = resources["ffmpeg/"].as_str().expect("tauri.conf.json bundles ffmpeg/");
        assert_eq!(format!("{target}ffmpeg.exe"), BUNDLED_FFMPEG, "installer output dir == search path");
        let exe = std::path::Path::new(r"C:\Program Files\LiteHands\LiteHands.exe");
        assert_eq!(bundled_encoder(exe).unwrap(), std::path::Path::new(r"C:\Program Files\LiteHands\ffmpeg/ffmpeg.exe"));
    }

    #[test]
    fn instructions_name_the_dlls_and_placement() {
        assert!(FFMPEG_INSTRUCTIONS.contains("libavformat"));
        assert!(FFMPEG_INSTRUCTIONS.contains("avformat-62.dll"));
        assert!(FFMPEG_INSTRUCTIONS.contains("BESIDE basalt.exe"));
    }
}