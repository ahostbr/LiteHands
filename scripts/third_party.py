"""Writes THIRD-PARTY-NOTICES.txt for what the LiteHands installer ships.

    python scripts/third_party.py [out-file]

Rust: every crate the app binary links on Windows x64 (normal dependencies
reachable from litehands-app; build and dev dependencies are not shipped),
with its licence expression and the licence/notice files found in the crate's
source directory. FFmpeg: the LGPL build bundled under ffmpeg/.

Prints a summary line and every crate whose licence is not plainly
permissive (GPL, LGPL, AGPL, MPL, unknown), so the release can flag it.
"""

import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TARGET = "x86_64-pc-windows-msvc"
PERMISSIVE = {"MIT", "Apache-2.0", "BSD-2-Clause", "BSD-3-Clause", "ISC", "Zlib", "Unicode-3.0",
              "Unicode-DFS-2016", "0BSD", "BSL-1.0", "CC0-1.0", "Unlicense", "Apache-2.0 WITH LLVM-exception",
              "MIT-0", "CDLA-Permissive-2.0"}
NOTICE_NAMES = ("LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT")


def permissive(expr: str) -> bool:
    """True when some OR-branch of the expression is entirely permissive."""
    if not expr:
        return False
    for branch in expr.replace("/", " OR ").split(" OR "):
        terms = [t.strip(" ()") for t in branch.split(" AND ")]
        if all(t in PERMISSIVE for t in terms if t):
            return True
    return False


def main() -> None:
    out = Path(sys.argv[1]) if len(sys.argv) > 1 else ROOT / "THIRD-PARTY-NOTICES.txt"
    meta = json.loads(subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--filter-platform", TARGET],
        cwd=ROOT, capture_output=True, check=True, text=True, encoding="utf-8",
    ).stdout)
    pkgs = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    app = next(p["id"] for p in meta["packages"] if p["name"] == "litehands-app")
    seen, stack = set(), [app]
    while stack:
        pid = stack.pop()
        if pid in seen:
            continue
        seen.add(pid)
        for dep in nodes[pid]["deps"]:
            if any(k["kind"] is None for k in dep["dep_kinds"]):
                stack.append(dep["pkg"])
    ours = {"litehands-app", "lh-log", "lh-perceive", "lh-act", "lh-voice", "lh-agent"}
    crates = sorted((pkgs[i] for i in seen if pkgs[i]["name"] not in ours), key=lambda p: (p["name"], p["version"]))

    flagged = []
    lines = [
        "LiteHands third-party notices",
        "=============================",
        "",
        "LiteHands itself is MIT licensed (see LICENSE). The installer also ships the",
        "components below, each under its own licence.",
        "",
        "1. FFmpeg (bundled as separate DLLs and ffmpeg.exe under ffmpeg/)",
        "-----------------------------------------------------------------",
        "FFmpeg 8.1 (n8.1.4-24-ge1b5b997de, BtbN FFmpeg-Builds, win64 LGPL shared build,",
        "configured with --enable-version3 and without --enable-gpl or --enable-nonfree).",
        "Licence: GNU Lesser General Public License v3 (ffmpeg/FFMPEG-LICENSE.txt).",
        "LiteHands runs ffmpeg.exe as a separate program to encode screen clips; it does",
        "not link FFmpeg. You may replace the files under ffmpeg/ with your own build.",
        "Source code: https://ffmpeg.org/download.html and",
        "https://github.com/FFmpeg/FFmpeg/tree/n8.1.4 ; build scripts:",
        "https://github.com/BtbN/FFmpeg-Builds",
        "",
        f"2. Rust crates linked into LiteHands.exe ({len(crates)})",
        "--------------------------------------------------",
    ]
    for p in crates:
        lic = p.get("license") or ""
        if not lic and p.get("license_file"):
            lic = f"see {p['license_file']}"
        if not permissive(lic):
            flagged.append(f"{p['name']} {p['version']}: {lic or 'NO LICENCE FIELD'}")
        lines.append(f"{p['name']} {p['version']}  [{lic}]  {p.get('repository') or ''}".rstrip())
    lines += ["", "3. Licence and notice texts of the Rust crates", "----------------------------------------------"]
    for p in crates:
        d = Path(p["manifest_path"]).parent
        files = sorted(f for f in d.iterdir() if f.is_file() and f.name.upper().startswith(NOTICE_NAMES))
        lines += ["", f"=== {p['name']} {p['version']} ==="]
        if not files:
            lines.append(f"(no licence file in the crate; licence expression: {p.get('license')})")
        for f in files:
            lines += [f"--- {f.name} ---", f.read_text(encoding="utf-8", errors="replace").rstrip()]
    out.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"{out}: {len(crates)} crates, {len(flagged)} not plainly permissive")
    for f in flagged:
        print("  FLAG", f)


if __name__ == "__main__":
    main()
