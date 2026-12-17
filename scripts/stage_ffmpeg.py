"""Stages the LGPL FFmpeg the installer bundles (D14) into app/src-tauri/ffmpeg/.

    python scripts/stage_ffmpeg.py [source-bin-dir]

Source: the given dir, else the newest ~/.litesuite/llm/basalt-*/bin that
holds ffmpeg.exe (the BtbN LGPL shared build copied there on 2026-12-17).
Refuses a build configured with --enable-gpl or --enable-nonfree, and
proves the staged copy runs on its own (no PATH) before it returns.
"""

import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEST = ROOT / "app" / "src-tauri" / "ffmpeg"
LIBS = re.compile(r"^(avcodec|avdevice|avfilter|avformat|avutil|swresample|swscale)-\d+\.dll$", re.I)


def source() -> Path:
    if len(sys.argv) > 1:
        return Path(sys.argv[1])
    llm = Path(os.environ["USERPROFILE"]) / ".litesuite" / "llm"
    bins = sorted(d / "bin" for d in llm.glob("basalt-*") if (d / "bin" / "ffmpeg.exe").is_file())
    if not bins:
        sys.exit(f"no ffmpeg.exe under {llm}\\basalt-*\\bin")
    return bins[-1]


def main() -> None:
    src = source()
    conf = subprocess.run([str(src / "ffmpeg.exe"), "-hide_banner", "-buildconf"], capture_output=True, text=True).stdout
    if "--enable-gpl" in conf or "--enable-nonfree" in conf:
        sys.exit("refused: this ffmpeg is a GPL or nonfree build")
    files = ["ffmpeg.exe", "FFMPEG-LICENSE.txt"] + sorted(f.name for f in src.iterdir() if LIBS.match(f.name))
    if DEST.exists():
        shutil.rmtree(DEST)
    DEST.mkdir(parents=True)
    for name in files:
        shutil.copy2(src / name, DEST / name)
    env = {k: v for k, v in os.environ.items() if k.upper() != "PATH"}
    env["PATH"] = r"C:\Windows\System32"
    run = subprocess.run([str(DEST / "ffmpeg.exe"), "-hide_banner", "-version"], capture_output=True, text=True, env=env, cwd=DEST.parent)
    if run.returncode != 0:
        sys.exit(f"staged ffmpeg does not run on its own: exit {run.returncode} {run.stderr[:300]}")
    enc = subprocess.run([str(DEST / "ffmpeg.exe"), "-hide_banner", "-encoders"], capture_output=True, text=True, env=env)
    if "libopenh264" not in enc.stdout:
        sys.exit("staged ffmpeg has no libopenh264 encoder (video.rs needs it)")
    size = sum((DEST / f).stat().st_size for f in files)
    print(f"staged {len(files)} files, {size} bytes, from {src} -> {DEST}")
    print(run.stdout.splitlines()[0])


if __name__ == "__main__":
    main()
