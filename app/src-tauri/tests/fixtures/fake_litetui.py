"""A stand-in for `litetui --rpc`, for LiteHands' tests: no model, no tools.

Speaks the JSONL wire LiteTUI's src/litetui/rpc.py speaks (stdin commands,
stdout events). The task text picks the behaviour:
  "screen"   -> a reply ending in a LITEHANDS_SCREEN line
  "approve"  -> asks for a tool approval, reports the answer
  "ask"      -> asks a form question, reports the answer action
  "compact"  -> a compaction mid-turn, then the turn resumes
  "fail"     -> turn_end with an error
  "die"      -> exits mid-turn
  "slow"     -> waits for an abort, then ends cancelled
  otherwise  -> "done: <task>"
`--convo missing` exits before ready, like LiteTUI refusing an unknown
conversation. The ready event echoes argv and LITETUI_SEAT_NAME.
"""
import json
import os
import sys


def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def read():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    return json.loads(line)


args = sys.argv[1:]
convo = args[args.index("--convo") + 1] if "--convo" in args else None
if convo == "missing":
    sys.stderr.write("Owned conversation lookup refused\n")
    sys.exit(2)
prompt_file = args[args.index("--system-prompt-file") + 1]
with open(prompt_file, encoding="utf-8") as f:
    system = f.read()
emit({"type": "ready", "launch_status": "ready", "conversation_id": convo or "convo-new",
      "model": "whatever-the-user-picked", "argv": args, "seat": os.environ.get("LITETUI_SEAT_NAME"),
      "system_has_marker": "LITEHANDS_SCREEN:" in system})

turns = 0
while True:
    cmd = read()
    kind = cmd.get("type")
    if kind == "shutdown":
        emit({"type": "response", "ok": True, "id": cmd.get("id")})
        sys.exit(0)
    if kind != "prompt":
        continue
    turns += 1
    msg = cmd["message"]
    emit({"type": "response", "ok": True, "id": cmd.get("id"), "result": {"turn": "accepted"}})
    emit({"type": "turn_start", "model": "whatever-the-user-picked"})
    if "screen" in msg:
        emit({"type": "tool_call", "name": "bash", "args": {"command": "dir"}})
        emit({"type": "text_delta", "text": "Found the file.\n"})
        emit({"type": "text_delta", "text": "LITEHANDS_SCREEN: click Save in the Paint window"})
        emit({"type": "turn_end", "stopReason": "stop"})
    elif "approve" in msg:
        emit({"type": "tool_approval_requested", "id": "ap-1", "tool": "bash", "input": {"command": "del x"}})
        ans = read()
        while ans.get("type") != "approve":
            ans = read()
        emit({"type": "response", "ok": True, "id": ans.get("id")})
        emit({"type": "text_delta", "text": f"allow={ans['allow']} id={ans['approval_id']}"})
        emit({"type": "turn_end", "stopReason": "stop"})
    elif "ask" in msg:
        emit({"type": "user_input_requested", "id": "ask-1", "questions": [{"question": "which?"}]})
        ans = read()
        emit({"type": "text_delta", "text": f"answer={ans.get('action')} id={ans.get('ask_id')}"})
        emit({"type": "turn_end", "stopReason": "stop"})
    elif "compact" in msg:
        emit({"type": "text_delta", "text": "part one, "})
        emit({"type": "compaction", "reason": "length", "tokens_before": 9000, "tokens_after": 2000})
        emit({"type": "turn_end", "stopReason": "stop"})
        emit({"type": "turn_start", "model": "whatever-the-user-picked"})
        emit({"type": "text_delta", "text": "part two"})
        emit({"type": "turn_end", "stopReason": "stop"})
    elif "fail" in msg:
        emit({"type": "turn_end", "stopReason": "error", "error": "the engine is not serving"})
    elif "die" in msg:
        sys.exit(3)
    elif "slow" in msg:
        while read().get("type") != "abort":
            pass
        emit({"type": "turn_end", "stopReason": "cancelled"})
    else:
        flags = " ".join(a for a in args if a.startswith("--"))
        emit({"type": "text_delta", "text": f"done: {msg} | turn {turns} | convo {convo or 'convo-new'} | "
              f"seat {os.environ.get('LITETUI_SEAT_NAME')} | profile {cmd.get('tool_profile')} | "
              f"flags {flags} | marker {'LITEHANDS_SCREEN:' in system}"})
        emit({"type": "turn_end", "stopReason": "stop"})
