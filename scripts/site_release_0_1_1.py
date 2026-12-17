"""litesuite.dev's LiteHands version sites for 0.1.1 (local edits; pushed only after Ryan's approval).

usage: python scripts/site_release_0_1_1.py <litesuite.dev checkout> <zip size> <zip sha256> <date YYYY-MM-DD>
Edits manifest.json, route.ts DEFAULT_VERSIONS, the download page, apps.ts (version,
LiteTUI requirement and feature) and changelog.ts (a 0.1.1 entry).
"""
import json
import re
import sys
from pathlib import Path

root, size, sha, date = Path(sys.argv[1]), int(sys.argv[2]), sys.argv[3], sys.argv[4]
OLD, NEW = "0.1.0", "0.1.1"


def edit(rel, pairs):
    p = root / rel
    raw = p.read_bytes().decode("utf-8")
    crlf = "\r\n" in raw
    text = raw.replace("\r\n", "\n")
    for old, new in pairs:
        n = text.count(old)
        if n != 1:
            sys.exit(f"{rel}: expected exactly one {old!r}, found {n}")
        text = text.replace(old, new)
    p.write_bytes((text.replace("\n", "\r\n") if crlf else text).encode("utf-8"))
    print(f"{rel}: {len(pairs)} edits")


# manifest.json: the litehands entry only, plus updatedAt.
mp = root / "public" / "manifest.json"
raw = mp.read_bytes().decode("utf-8")
crlf = "\r\n" in raw
text = raw.replace("\r\n", "\n")
start = text.index('"id": "litehands"')
end = text.index("}", start)
entry = text[start:end]
new_entry = (entry.replace(f'"version": "{OLD}"', f'"version": "{NEW}"')
             .replace(f"id=litehands&v={OLD}", f"id=litehands&v={NEW}"))
new_entry = re.sub(r'"size": \d+', f'"size": {size}', new_entry)
new_entry = re.sub(r'"sha256": "[0-9a-f]{64}"', f'"sha256": "{sha}"', new_entry)
if new_entry.count(NEW) != 2 or str(size) not in new_entry or sha not in new_entry:
    sys.exit("manifest: the litehands entry did not take every edit")
text = text[:start] + new_entry + text[end:]
text = re.sub(r'"updatedAt": "[^"]+"', f'"updatedAt": "{date}T00:00:00.000Z"', text, count=1)
json.loads(text)  # still valid
mp.write_bytes((text.replace("\n", "\r\n") if crlf else text).encode("utf-8"))
print("public/manifest.json: litehands entry + updatedAt")

edit("src/app/api/download/app/route.ts", [(f'litehands: "{OLD}"', f'litehands: "{NEW}"')])
edit("src/app/download/page.tsx", [
    (f'downloadHref: "/api/download/app?id=litehands&v={OLD}",\n    version: "{OLD}",',
     f'downloadHref: "/api/download/app?id=litehands&v={NEW}",\n    version: "{NEW}",'),
])
edit("src/data/apps.ts", [
    (f'href: "/api/download/app?id=litehands&v={OLD}",\n      version: "{OLD}",\n      label: "Download LiteHands",',
     f'href: "/api/download/app?id=litehands&v={NEW}",\n      version: "{NEW}",\n      label: "Download LiteHands",'),
    ('      "Basalt (or another OpenAI-compatible server) with a vision model loaded",\n',
     '      "LiteTUI (pip install litetui) for the tool calls, with any model (we recommend Qwen 4)",\n'
     '      "Basalt (or another OpenAI-compatible server) with a vision model loaded",\n'),
    ('      {\n        title: "Voice lane",',
     '      {\n        title: "Tools first, through LiteTUI",\n        description:\n'
     '          "Every task goes to LiteHands\' own agent in LiteTUI first, with the model you choose (we recommend Qwen 4). '
     'LiteTUI\'s tools handle files, the shell, the web and MCP; LiteHands only works the screen for what has to happen there. '
     'The agent keeps one long conversation with its own memory.",\n      },\n'
     '      {\n        title: "Voice lane",'),
])
edit("src/data/changelog.ts", [
    ('  {\n    app: "litehands",\n    version: "0.1.0",',
     '  {\n    app: "litehands",\n    version: "0.1.1",\n'
     f'    date: "{date}",\n'
     '    highlights: [\n'
     '      "Tools first, through LiteTUI: every task goes to LiteHands\' own agent in LiteTUI, whose tools (files, shell, web, MCP) do what they can; LiteHands only works the screen for the rest.",\n'
     '      "Any model you run in LiteTUI; we recommend Qwen 4. Change the agent\'s model with litetui --agent LiteHands and /model.",\n'
     '      "One agent, one long conversation across tasks and restarts, with LiteTUI\'s memory and compaction.",\n'
     '      "Act mode carries over (Confirm asks before each LiteTUI tool call); Shift+Esc stops a LiteTUI turn too.",\n'
     '      "Without LiteTUI a banner links the install; Settings > LiteTUI picks whether tasks then run on the screen or are refused.",\n'
     '    ],\n  },\n'
     '  {\n    app: "litehands",\n    version: "0.1.0",'),
])
