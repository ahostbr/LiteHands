"""Add LiteTUI (tool calls) and "prefer Qwen 4" to litesuite.dev's LiteHands docs (0.1.1).

Prepared for the next release's one approval page; this script only edits the
local file. usage: python scripts/site_docs_0_1_1.py <litesuite.dev checkout>
"""
import sys
from pathlib import Path

path = Path(sys.argv[1]) / "content" / "docs" / "litehands.mdx"
raw = path.read_bytes().decode("utf-8")
crlf = "\r\n" in raw
text = raw.replace("\r\n", "\n")

EDITS = [
    (
        "LiteHands is free and open source (MIT).\n",
        "LiteHands is free and open source (MIT).\n\n"
        "LiteHands works with [LiteTUI](/apps/litetui): every task goes to LiteHands' own agent in LiteTUI first, "
        "and LiteTUI's tools do whatever they can. LiteHands only drives the mouse and keyboard for the part that "
        "has to happen on the screen.\n",
    ),
    (
        "3. **Install LiteHands.**",
        "3. **Install LiteTUI.** Run `pip install litetui` (see [litesuite.dev/apps/litetui](/apps/litetui)) and pick "
        "a model in it. We recommend **Qwen 4**. LiteHands checks for LiteTUI and tells you if it is missing; it never "
        "installs it for you.\n4. **Install LiteHands.**",
    ),
    ("4. **Start it.**", "5. **Start it.**"),
    ("5. **Set display scaling to 100%**", "6. **Set display scaling to 100%**"),
    (
        "## The mode strip\n",
        "## LiteTUI does the tool calls\n\n"
        "Each request goes to an agent named **LiteHands** inside LiteTUI. It answers with LiteTUI's own tools: files, "
        "the shell, the web and any MCP servers you have added. When part of the job can only be done on the screen "
        "(clicking in another program, reading something only visible there), the agent says so and LiteHands does "
        "that part with the mouse and keyboard. If LiteTUI fails during a task, LiteHands does the whole task on the "
        "screen.\n\n"
        "- **Any model.** The agent uses whatever model you run in LiteTUI; LiteHands names none. We recommend "
        "**Qwen 4**. To change the agent's model, run `litetui --agent LiteHands` and pick one with `/model`.\n"
        "- **One long conversation.** The agent keeps one conversation across tasks and restarts, with LiteTUI's "
        "memory, and compacts it the way any LiteTUI conversation compacts, so a long day of use keeps its thread.\n"
        "- **Act mode carries over.** In Auto, LiteTUI's tools run without asking. In Confirm, each tool call "
        "LiteTUI wants to make waits for your yes, the same yes as a screen action.\n"
        "- **Without LiteTUI**, a banner says it is missing and links the install. **Settings > LiteTUI** chooses "
        "what a task does then: the whole task on the screen (the default) or a refusal that names the install.\n\n"
        "## The mode strip\n",
    ),
    ("## Settings: Theme and About", "## Settings: LiteTUI, Theme and About"),
    (
        "Open **Settings** from the strip at the top of the window.\n",
        "Open **Settings** from the strip at the top of the window.\n\n"
        "**LiteTUI** shows whether LiteTUI is installed (and how to install it), the recommended model, and three "
        "options: send tasks to LiteTUI first, what to do when it is not installed, and the path to the `litetui` "
        "program if it is not on your PATH.\n",
    ),
    (
        "| `GET /about`, `GET /update` | Version and build; the update check |\n",
        "| `GET /about`, `GET /update` | Version and build; the update check |\n"
        "| `GET /litetui`, `POST /litetui` | Whether LiteTUI is installed; its options |\n",
    ),
    (
        "- Windows 10 or 11 (64-bit), display scaling at 100% on every monitor\n",
        "- Windows 10 or 11 (64-bit), display scaling at 100% on every monitor\n"
        "- [LiteTUI](/apps/litetui) for the tool calls, with a model of your choice (we recommend Qwen 4)\n",
    ),
]

for old, new in EDITS:
    if text.count(old) != 1:
        sys.exit(f"expected exactly one {old!r}, found {text.count(old)}")
    text = text.replace(old, new)

path.write_bytes((text.replace("\n", "\r\n") if crlf else text).encode("utf-8"))
print(f"{len(EDITS)} edits, crlf={crlf}")
