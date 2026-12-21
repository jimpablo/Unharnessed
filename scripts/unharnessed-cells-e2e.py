#!/usr/bin/env python3
"""End-to-end checks of the kernel cells on the real binary, with the faux
provider (no network) and a real kernel: a long output keeps its head and
tail and points to `_out[N]`, a cell that outlives its call's wait continues
in the background, a new cell runs beside it, its result comes with a later
call or wakes the idle session, a cell holding the kernel in blocking code
refuses the next one, and `stop_cell` stops it (restarting the kernel when
it ignores the interrupt). Then: a stop that waits for another cell's
blocking code restarts nothing, an interrupt spares another cell's task, a
cell that has not started is numbered and cancellable, reports share the
result's budget and carry their images, long results keep their end, a
steered message ends a long wait, and a cancel while idle stops background
cells without starting a turn. Then: a stop never restarts the kernel on a
guess (another cell's callback holds it), an interrupt is delivered once,
a task started in an empty context keeps its owner, a C callback holding
the kernel refuses the next cell, a slow async cleanup ends without a
restart, raw output after a detach comes with the report, a partial result
promises only what `_out` keeps, `_out` keeps a whole exception chain, a
resumed session never reuses a number, notes and envelopes share the
budget, a polling streak ends the turn, a cancel during a turn stops the
earlier background cells quietly, a cell's output streams to the ACP client,
and `pythonCellTimeoutMs` sets the default wait.

usage: scripts/unharnessed-cells-e2e.py <out-dir>

Each scenario writes <out-dir>/<name>.out: the command run, then every line
the binary printed (ACP frames with the seconds since start). The kernel
venv lives in <out-dir> (UNHARNESSED_BIN picks the binary, default
target/debug/unharnessed). Exits non-zero when a check fails.
"""
import json
import os
import queue
import subprocess
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = os.environ.get("UNHARNESSED_BIN", str(ROOT / "target/debug/unharnessed"))
OUT = Path(sys.argv[1]).resolve()
WORK = OUT / "work"
WORK.mkdir(parents=True, exist_ok=True)
# A throwaway HOME and agent dir: no credentials, so the faux provider is
# the only model the session can reach. The uv cache stays the real one.
HOME = OUT / "home"
(HOME / "agent").mkdir(parents=True, exist_ok=True)
ENV = {key: value for key, value in os.environ.items() if not key.startswith(("UNHARNESSED_", "UH_"))}
ENV.update(HOME=str(HOME), UNHARNESSED_CODING_AGENT_DIR=str(HOME / "agent"),
           UV_CACHE_DIR=os.environ.get("UV_CACHE_DIR", str(Path.home() / ".cache/uv")),
           UNHARNESSED_PACKAGE_DIR=os.environ.get("UNHARNESSED_PACKAGE_DIR", str(ROOT)),
           UNHARNESSED_KERNEL_VENV=str(OUT / "kernel-venv"), DO_NOT_TRACK="1")
FAILED = []


def call(code, **arguments):
    return {"content": [{"type": "toolCall", "name": "ipython", "arguments": {"code": code, **arguments}}]}


def check(name, ok, detail=""):
    print(("PASS  " if ok else "FAIL  ") + name + ("" if ok else f" ({detail})"), flush=True)
    if not ok:
        FAILED.append(name)


def run_print(name, responses, args):
    """Run `-p` on a faux script; return (exit code, seconds, json events)."""
    script = json.dumps({"responses": responses})
    with open(OUT / f"{name}.out", "w") as out:
        out.write(f"$ UNHARNESSED_FAUX_SCRIPT='{script}' unharnessed {' '.join(args)}\n")
        out.flush()
        start = time.time()
        code = subprocess.run([BIN, *args], cwd=WORK, stdout=out, stderr=subprocess.DEVNULL,
                              env=dict(ENV, UNHARNESSED_FAUX_SCRIPT=script), timeout=300).returncode
    seconds = time.time() - start
    lines = (OUT / f"{name}.out").read_text().splitlines()[1:]
    return code, seconds, [json.loads(line) for line in lines if line.startswith("{")]


def messages(events, role=None):
    found = [event["message"] for event in events if event.get("type") == "message_end"]
    return [message for message in found if role is None or message.get("role") == role]


def text_of(message):
    content = message.get("content")
    if isinstance(content, str):
        return content
    return "".join(block.get("text", "") for block in content or [])


def tool_results(events):
    return [message for message in messages(events) if message.get("role") == "toolResult"]


def stamps(events):
    """Seconds since the run started of each tool result, from the events' order."""
    return [event for event in events if event.get("type") == "tool_execution_end"]


ARGS = ["--mode", "json", "--no-session"]

# 1. A long output keeps its head and tail, and its rest is read back from _out.
code, _, events = run_print("long_output", [
    call("print('x' * 200_000)\nprint('END')"),
    call("print(len(_out[-1].stdout), repr(_out[-1].stdout[-4:]))"),
    "done"], ARGS + ["print a lot"])
results = tool_results(events)
first = text_of(results[0]) if results else ""
second = text_of(results[1]) if len(results) > 1 else ""
check("a long output keeps its head and tail and names _out[N].stdout",
      code == 0 and len(first) < 31_000 and first.startswith("x" * 1000) and first.rstrip().endswith("END")
      and "characters omitted; read them from _out[" in first and "].stdout ...]" in first,
      f"exit {code}, {len(first)} chars: {first[:80]!r}...{first[-120:]!r}")
# 200,000 x and a newline, then END and a newline.
check("_out keeps the whole output for the next cell", second.strip() == "200005 'END\\n'", repr(second))

# 2. A cell that outlives its wait continues; a new cell runs beside it; its
#    result rides a later call.
code, seconds, events = run_print("background_then_next_call", [
    call("import asyncio\nprint('started')\nawait asyncio.sleep(4)\nprint('slept')\n'A done'", timeout=1),
    call("print('beside')"),
    call("import asyncio\nawait asyncio.sleep(5)\nprint('C done')"),
    "done"], ARGS + ["run a slow cell"])
results = [text_of(message) for message in tool_results(events)]
check("a cell past its wait returns its output so far and continues",
      len(results) == 3 and results[0].startswith("started\n[Cell ") and "is still running after 1.0 s" in results[0]
      and "stop_cell=" in results[0], f"{results[:1]}")
check("a new cell runs beside the backgrounded one", len(results) > 1 and results[1] == "beside\n", f"{results[1:2]}")
check("the backgrounded cell's result comes with a later call",
      len(results) == 3 and results[2].startswith("C done\n") and "ended in the background after 4." in results[2]
      and "started\nslept\n" in results[2] and "'A done'" in results[2], f"{results[2:]}")

# 3. A backgrounded cell that ends after the turn wakes the session.
code, seconds, events = run_print("background_wake", [
    call("import asyncio\nawait asyncio.sleep(3)\nprint('late result')", timeout=1),
    "waiting for it",
    "woken by the cell"], ARGS + ["run a slow cell and wait"])
rows = [message for message in messages(events) if message.get("customType") == "background_cell_completion"]
check("-p wakes on a cell that ends in the background",
      code == 0 and rows and "late result" in text_of(rows[0]) and "ended in the background" in text_of(rows[0])
      and text_of(messages(events, "assistant")[-1]) == "woken by the cell",
      f"exit {code}, rows {[text_of(row) for row in rows]}, last {text_of(messages(events, 'assistant')[-1]) if messages(events, 'assistant') else None}")

# 4. Blocking code holds the kernel: the next cell is refused, then stop_cell
#    stops the holder and runs. Cell 1 is the runtime bootstrap, so the
#    model's first cell is 2.
code, seconds, events = run_print("busy_then_stop", [
    call("import time\nt = time.time()\nwhile time.time() - t < 60:\n    pass", timeout=1),
    call("print('refused?')"),
    call("print('after the stop')", stop_cell=2),
    "done"], ARGS + ["block the kernel"])
results = [(message.get("isError"), text_of(message)) for message in tool_results(events)]
check("a cell beside blocking code is refused, naming the holder",
      len(results) > 1 and results[1][0] is True and "KernelBusy: cell 2 is running blocking code" in results[1][1]
      and "stop_cell=2" in results[1][1], f"{results[1:2]}")
check("stop_cell stops the holder and runs the code",
      len(results) > 2 and results[2][1].startswith("Stopped cell 2.\nafter the stop\n")
      and "[Cell 2 ended with an error in the background" in results[2][1] and "KeyboardInterrupt" in results[2][1],
      f"{results[2:]}")

# 5. A cell that ignores its interrupt: the kernel restarts, the code runs.
code, seconds, events = run_print("stop_ignored", [
    call("import time\nkept = 1\nwhile True:\n    try:\n        time.sleep(0.05)\n    except KeyboardInterrupt:\n        pass",
         timeout=1),
    call("print('fresh kernel', 'kept' in globals(), min(_out) > 2)", stop_cell=2),
    "done"], ARGS + ["a stubborn cell"])
results = [text_of(message) for message in tool_results(events)]
check("stop_cell restarts a kernel whose cell ignores the interrupt",
      len(results) > 1 and results[1].startswith("Cell 2 ignored its interrupt, so the kernel was restarted")
      and "fresh kernel False" in results[1], f"{results[1:]}")
# The new kernel numbers its cells after the old one's: cell 2 stays the
# stubborn one in the conversation.
check("the restarted kernel numbers its cells after the old kernel's",
      len(results) > 1 and "fresh kernel False True" in results[1], f"{results[1:]}")

# 6. ACP: the result of a cell that ends in the background starts a turn.
def run_acp(name, responses, steps):
    """Drive one ACP session; return the (seconds, frame) list."""
    script = json.dumps({"responses": responses})
    child = subprocess.Popen([BIN, "--mode", "acp", "--session-dir", str(WORK / "sessions")],
                             cwd=WORK, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=subprocess.DEVNULL, text=True,
                             env=dict(ENV, UNHARNESSED_FAUX_SCRIPT=script))
    start = time.time()
    frames, inbox, answers = [], queue.Queue(), {}
    out = open(OUT / f"{name}.out", "w")
    out.write(f"$ UNHARNESSED_FAUX_SCRIPT='{script}' unharnessed --mode acp  <<< {json.dumps(steps)}\n")

    def read():
        for line in child.stdout:
            if line.strip():
                frame = json.loads(line)
                stamp = round(time.time() - start, 2)
                out.write(json.dumps({"t": stamp, "frame": frame}) + "\n")
                frames.append((stamp, frame))
                inbox.put(frame)

    threading.Thread(target=read, daemon=True).start()
    ids = iter(range(1, 1000))

    def send(method, params):
        request_id = next(ids)
        child.stdin.write(json.dumps({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params}) + "\n")
        child.stdin.flush()
        return request_id

    def pump(timeout):
        frame = inbox.get(timeout=timeout)
        if "id" in frame and "method" not in frame:
            answers[frame["id"]] = frame

    def wait(request_id, timeout=120):
        deadline = time.time() + timeout
        while request_id not in answers:
            pump(max(0.05, deadline - time.time()))
        return answers[request_id]

    def listen(seconds):
        end = time.time() + seconds
        while time.time() < end:
            try:
                pump(max(0.05, end - time.time()))
            except queue.Empty:
                pass

    wait(send("initialize", {"protocolVersion": 1, "clientCapabilities": {}}))
    session = wait(send("session/new", {"cwd": str(WORK), "mcpServers": []}))["result"]["sessionId"]
    for step in steps:
        if "prompt" in step:
            wait(send("session/prompt", {"sessionId": session, "prompt": [{"type": "text", "text": step["prompt"]}]}))
        elif "listen" in step:
            listen(step["listen"])
    wait(send("session/close", {"sessionId": session}))
    child.stdin.close()
    child.wait(timeout=60)
    out.close()
    return frames


def acp_texts(frames):
    turns = {}
    for stamp, frame in frames:
        update = (frame.get("params") or {}).get("update") or {}
        if update.get("sessionUpdate") == "agent_message_chunk":
            turn = update["_meta"]["unharnessed"]["promptTurnId"]
            first, text = turns.get(turn, (stamp, ""))
            turns[turn] = (first, text + update["content"]["text"])
    return [(first, turn, text) for turn, (first, text) in sorted(turns.items())]


frames = run_acp("acp_cell_wake", [
    call("import asyncio\nawait asyncio.sleep(3)\nprint('late result')", timeout=1),
    "started; waiting", "notified by the cell"],
    [{"prompt": "run a slow cell"}, {"listen": 8}])
answer = next((stamp for stamp, frame in frames if frame.get("id") == 3 and "method" not in frame), None)
woken = [(at, turn) for at, turn, text in acp_texts(frames) if text == "notified by the cell"]
check("ACP starts a turn on a cell that ends in the background",
      answer is not None and woken and woken[0][0] > answer and woken[0][1] == 2, f"answer at {answer}, woken {woken}")

# 7. Stopping a cell whose cancel waits for another cell's blocking code:
#    nothing restarts, the variables stay, the other cell ends normally, and
#    the stopped cell ends with its interrupt once the loop is free.
code, seconds, events = run_print("stop_beside_blocking", [
    call("import asyncio, time\nx = 42\nawait asyncio.sleep(15)", timeout=1),
    call("print('B')\ntime.sleep(6)\nprint('B-finished')", timeout=1),
    call("print('ran')", stop_cell=2),
    call("await asyncio.sleep(7)\nprint('x is', x, _out[2].status, _out[3].status)"),
    "done"], ARGS + ["stop beside blocking code"])
results = tool_results(events)
texts = [text_of(message) for message in results]
check("stop_cell of a cell waiting for another cell's blocking code restarts nothing and runs nothing",
      len(texts) == 4 and texts[2].startswith("Cell 2 has not stopped yet: cell 3 is running blocking code")
      and "\nran" not in texts[2] and not any((m.get("details") or {}).get("kernelRestarted") for m in results),
      f"{texts[2:3]}")
check("the variables stay, the blocking cell ends normally, the stopped one with its interrupt",
      len(texts) == 4 and texts[3].startswith("x is 42 error ok") and "B-finished" in texts[3]
      and "[Cell 2 ended with an error in the background" in texts[3] and "KeyboardInterrupt" in texts[3], f"{texts[3:]}")

# 8. An interrupt for one cell never lands in a task another cell awaits.
code, seconds, events = run_print("stop_spares_other_child", [
    call("import asyncio, time\nawait asyncio.sleep(15)", timeout=1),
    call("async def child():\n    time.sleep(2.5)\n    return 'unrelated'\nawait asyncio.create_task(child())", timeout=1),
    call("print('after A', _out[3].status)", stop_cell=2),
    call("await asyncio.sleep(2)\nprint(_out[3].status, _out[3].result)"),
    "done"], ARGS + ["stop beside a child task"])
texts = [text_of(message) for message in tool_results(events)]
check("stop_cell spares the task another cell awaits",
      len(texts) == 4 and texts[2].startswith("Stopped cell 2.\nafter A") and texts[3].startswith("ok 'unrelated'"),
      f"{texts[2:]}")

# 9. A cell sent while blocking code holds the kernel gets a number before
#    its call returns, stop_cell cancels it, and it never runs.
code, seconds, events = run_print("waiting_cell", [
    call("import time\ntime.sleep(7)", timeout=1),
    call("print('MAYBE')", timeout=1),
    call("print('after')", stop_cell=3, timeout=30),
    "done"], ARGS + ["a cell behind blocking code"])
texts = [text_of(message) for message in messages(events) if message.get("role") == "toolResult" or message.get("customType")]
check("a cell behind blocking code is announced with its number, not as running",
      len(texts) > 1 and texts[1].startswith("[Cell 3 has not started after 1.0 s") and "stop_cell=3 cancels it" in texts[1],
      f"{texts[1:2]}")
check("stop_cell cancels a cell that has not started, and it never runs",
      len(texts) > 2 and texts[2].startswith("Stopped cell 3.") and "[Cell 3 ended with an error in the background" in texts[2]
      and not any("MAYBE" in text for text in texts), f"{texts[2:]}")

# 10. One budget for a result and the reports it carries; a report does not
#     repeat the output its call's result already showed.
code, seconds, events = run_print("budget_across_reports", [
    call("import asyncio\nprint('A' * 75000)\nawait asyncio.sleep(2.6)\nprint('TAIL_A')", timeout=1),
    call("print('B' * 75000)\nawait asyncio.sleep(2.1)\nprint('TAIL_B')", timeout=1),
    call("await asyncio.sleep(2)\nprint('C' * 75000)"),
    "done"], ARGS + ["three long outputs"])
texts = [text_of(message) for message in tool_results(events)]
reports = texts[2].split("\n\n[Cell ", 1)[-1] if len(texts) > 2 else ""
check("a result and the reports it carries share one 30,000-character budget",
      len(texts) == 3 and len(texts[2]) <= 30_000 and "TAIL_A" in texts[2] and "TAIL_B" in texts[2],
      f"{[len(text) for text in texts]}")
check("a report leaves out what its call's result already showed",
      "A" * 100 not in reports and "B" * 100 not in reports and "is not repeated" in reports, reports[:300])

# 11. Images of a cell that ended in the background come with its report,
#     in a later result and in a wake.
IMAGE = ("from rlm.repl import emit\nemit({'application/vnd.unharnessed.attachment+json': {'mime_type': 'image/png', "
         "'data': 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII='}})")
code, seconds, events = run_print("background_images", [
    call("import asyncio\nawait asyncio.sleep(1.7)\n" + IMAGE, timeout=1),
    call("await asyncio.sleep(1.4)"),
    call("await asyncio.sleep(2)\n" + IMAGE, timeout=1),
    "waiting", "woken"], ARGS + ["images in the background"])
blocks = [[block.get("type") for block in message["content"]] for message in tool_results(events)]
rows = [message for message in messages(events) if message.get("customType") == "background_cell_completion"]
check("a report carries its cell's image in a later result",
      len(blocks) > 1 and blocks[1] == ["text", "image"], f"{blocks}")
check("a woken session gets the image of the cell that woke it",
      rows and [block.get("type") for block in rows[0]["content"]] == ["text", "image"],
      f"{[row['content'] for row in rows][:1]}"[:300])

# 12. A long result keeps its end; an unfinished escape sequence hides
#     nothing; a cell that does not compile has its number.
code, seconds, events = run_print("ends_and_numbers", [
    call("'BEGIN' + 'x' * 1100000 + 'FINAL'"),
    call("print('first\\x1b]unfinished\\ncritical last line')"),
    call("if True print(42)"),
    "done"], ARGS + ["ends and numbers"])
results = tool_results(events)
texts = [text_of(message) for message in results]
check("a result past every cap keeps its end, naming where the rest is",
      len(texts) == 3 and texts[0].endswith("FINAL'") and "characters omitted; read them from _out[" in texts[0],
      texts[0][-200:] if texts else "")
check("an unfinished escape sequence hides none of the text after it",
      len(texts) == 3 and "critical last line" in texts[1], texts[1:2])
check("a cell that does not compile has its number",
      len(results) == 3 and isinstance((results[2].get("details") or {}).get("cell"), int), f"{results[2:]}"[:300])


# 13. ACP: a message steered into the running turn ends the call's wait on a
#     long cell at once; a cancel while no turn runs stops the background
#     cell without starting a turn, and its report comes with the next result.
class AcpSession:
    """One stepwise ACP session on the faux provider."""

    def __init__(self, name, responses):
        script = json.dumps({"responses": responses})
        self.child = subprocess.Popen([BIN, "--mode", "acp", "--session-dir", str(WORK / "sessions")],
                                      cwd=WORK, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                      stderr=subprocess.DEVNULL, text=True,
                                      env=dict(ENV, UNHARNESSED_FAUX_SCRIPT=script))
        self.start = time.time()
        self.frames, self.inbox, self.answers = [], queue.Queue(), {}
        self.out = open(OUT / f"{name}.out", "w")
        self.out.write(f"$ UNHARNESSED_FAUX_SCRIPT='{script}' unharnessed --mode acp\n")
        self.ids = iter(range(1, 1000))
        threading.Thread(target=self._read, daemon=True).start()
        self.wait(self.send("initialize", {"protocolVersion": 1, "clientCapabilities": {}}))
        self.session = self.wait(self.send("session/new", {"cwd": str(WORK), "mcpServers": []}))["result"]["sessionId"]

    def _read(self):
        for line in self.child.stdout:
            if line.strip():
                frame = json.loads(line)
                stamp = round(time.time() - self.start, 2)
                self.out.write(json.dumps({"t": stamp, "frame": frame}) + "\n")
                self.frames.append((stamp, frame))
                self.inbox.put(frame)

    def send(self, method, params, notify=False):
        request_id = None if notify else next(self.ids)
        frame = {"jsonrpc": "2.0", "method": method, "params": params}
        if request_id is not None:
            frame["id"] = request_id
        self.out.write("> " + json.dumps(frame) + "\n")
        self.child.stdin.write(json.dumps(frame) + "\n")
        self.child.stdin.flush()
        return request_id

    def pump(self, timeout):
        frame = self.inbox.get(timeout=timeout)
        if "id" in frame and "method" not in frame:
            self.answers[frame["id"]] = frame

    def wait(self, request_id, timeout=120):
        deadline = time.time() + timeout
        while request_id not in self.answers:
            self.pump(max(0.05, deadline - time.time()))
        return self.answers[request_id]

    def listen(self, seconds, until=None):
        end = time.time() + seconds
        while time.time() < end and not (until and until()):
            try:
                self.pump(max(0.05, min(0.2, end - time.time())))
            except queue.Empty:
                pass

    def prompt(self, text):
        return self.send("session/prompt", {"sessionId": self.session, "prompt": [{"type": "text", "text": text}]})

    def close(self):
        self.wait(self.send("session/close", {"sessionId": self.session}))
        self.child.stdin.close()
        self.child.wait(timeout=60)
        self.out.close()

    def texts(self):
        return [u["content"]["text"] for _, f in self.frames
                if (u := (f.get("params") or {}).get("update") or {}).get("sessionUpdate") == "agent_message_chunk"]


entered = WORK / "entered"
entered.unlink(missing_ok=True)
acp = AcpSession("acp_steer", [
    call(f"import asyncio, pathlib\npathlib.Path({str(entered)!r}).touch()\nawait asyncio.sleep(7)\nprint('finished')"),
    "answered the message", "spare", "spare"])
turn = acp.prompt("run a long cell")
acp.listen(60, until=entered.exists)
steered_at = time.time()
steer = acp.wait(acp.send("_unharnessed/session/steer", {"sessionId": acp.session, "turn": 1,
                                                        "prompt": [{"type": "text", "text": "a message while it runs"}]}))
answer = acp.wait(turn)
answered_after = time.time() - steered_at
tool_texts = [json.dumps(f) for _, f in acp.frames if "a new message came" in json.dumps(f)]
acp.close()
check("ACP: a steered message ends the call's wait on a long cell",
      steer.get("result") == {} and answered_after < 4 and tool_texts,
      f"steer {steer}, answered {answered_after:.2f}s after it, note seen {bool(tool_texts)}")

acp = AcpSession("acp_idle_cancel", [
    call("import asyncio\nawait asyncio.sleep(30)", timeout=1),
    "ok", call("print('again')"), "second", "spare"])
acp.wait(acp.prompt("start a long cell"))
acp.send("session/cancel", {"sessionId": acp.session}, notify=True)
acp.listen(6)
quiet = acp.texts()
acp.wait(acp.prompt("go on"))
carried = [json.dumps(f) for _, f in acp.frames if "[Cell 2 ended with an error in the background" in json.dumps(f)]
acp.close()
check("ACP: a cancel while no turn runs stops the background cell without starting a turn",
      quiet == ["ok"], f"agent texts after the cancel: {quiet}")
check("ACP: the stopped cell's report comes with the next result",
      acp.texts() == ["ok", "second"] and carried and "KeyboardInterrupt" in carried[0], f"{acp.texts()}, carried {bool(carried)}")



# 14. A stop never restarts the kernel on a guess: while the stopped cell
#     waits for a callback another cell scheduled (a function an earlier
#     cell wrote, or a C function), it names that cell, and nothing is lost.
for name, define, schedule, awaited in (
        ("stop_beside_callback", "def slow():\n    print('B:begin')\n    time.sleep(8)\n    print('B:end')\n",
         "slow", "asyncio.sleep(18)"),
        ("stop_beside_native_callback", "", "time.sleep, 8", "asyncio.gather(asyncio.sleep(17))")):
    code, seconds, events = run_print(name, [
        call(f"import asyncio, time\nsentinel = 'present'\n{define}await {awaited}", timeout=1),
        call(f"asyncio.get_running_loop().call_soon({schedule})\nawait asyncio.sleep(0.1)\nprint('B:fine')", timeout=1),
        call("print('after stop', globals().get('sentinel', 'LOST'))", stop_cell=2),
        call("await asyncio.sleep(5)\nprint('check', globals().get('sentinel', 'LOST'), _out[2].status, _out[3].status)"),
        "done"], ARGS + ["stop beside a callback"])
    results = tool_results(events)
    texts = [text_of(message) for message in results]
    check(f"a stop beside another cell's callback names that cell and restarts nothing ({name})",
          len(texts) == 4 and texts[2].startswith("Cell 2 has not stopped yet: cell 3 is running blocking code")
          and "after stop" not in texts[2] and not any((m.get("details") or {}).get("kernelRestarted") for m in results),
          f"{texts[2:3]}")
    check(f"the variables stay, the callback's cell ends normally, the stopped one with its interrupt ({name})",
          len(texts) == 4 and texts[3].startswith("check present error ok") and "B:fine" in texts[3]
          and "KeyboardInterrupt" in texts[3], f"{texts[3:]}")

# 15. An interrupt is delivered once: stopping a second cell never cancels
#     again a cell still cleaning up after its own stop.
code, seconds, events = run_print("stop_delivered_once", [
    call("import asyncio, time\ntry:\n    await asyncio.sleep(14)\nfinally:\n    print('A:cleanup start')\n    try:\n"
         "        await asyncio.sleep(4.5)\n    except asyncio.CancelledError:\n        print('A:second cancellation')\n"
         "        raise\n    print('A:cleanup done')", timeout=1),
    call("await asyncio.sleep(1.8)\ntime.sleep(7)\nprint('B:fine')", timeout=1),
    call("print('C')", stop_cell=2),
    call("print('D')", stop_cell=3),
    call("await asyncio.sleep(2)\nprint('check', repr(_out[2].stdout))"),
    "done"], ARGS + ["stop two cells"])
texts = [text_of(message) for message in tool_results(events)]
check("stopping a second cell never interrupts again a cell cleaning up after its own stop",
      len(texts) == 5 and texts[2].startswith("Cell 2 has not stopped yet: cell 3") and texts[3].startswith("Stopped cell 3.")
      and texts[4].startswith("check 'A:cleanup start\\nA:cleanup done\\n'")
      and not any("second cancellation" in text for text in texts), f"{texts[2:]}")

# 16. A task belongs to the cell that started it, even in an empty context.
code, seconds, events = run_print("stop_spares_empty_context_task", [
    call("import asyncio, time, contextvars\nawait asyncio.sleep(14)", timeout=1),
    call("async def other():\n    time.sleep(2.5)\n    return 'success B'\n"
         "await asyncio.create_task(other(), context=contextvars.Context())", timeout=1),
    call("print('after A')", stop_cell=2),
    call("await asyncio.sleep(2)\nprint(_out[3].status, _out[3].result)"),
    "done"], ARGS + ["stop beside an empty-context task"])
texts = [text_of(message) for message in tool_results(events)]
check("stop_cell spares a task another cell started in an empty context",
      len(texts) == 4 and texts[2].startswith("Stopped cell 2.\nafter A") and texts[3].startswith("ok 'success B'"),
      f"{texts[2:]}")

# 17. A cell behind another cell's blocking C callback is refused for good.
code, seconds, events = run_print("refused_beside_native_callback", [
    call("import asyncio, time\nasyncio.get_running_loop().call_soon(time.sleep, 8)\nawait asyncio.sleep(0.2)\n"
         "print('B:fine')", timeout=1),
    call("late = True\nprint('LATE' + ' EXECUTED')", timeout=7),
    call("await asyncio.sleep(1)\nprint('check', globals().get('late', False))"),
    "done"], ARGS + ["a cell behind a C callback"])
results = tool_results(events)
texts = [text_of(message) for message in results]
check("a cell behind another cell's blocking C callback is refused, naming it, and never runs",
      len(texts) == 3 and results[1].get("isError") is True
      and "KernelBusy: cell 2 is running blocking code" in texts[1] and texts[2].startswith("check False")
      and not any("LATE EXECUTED" in text for text in texts), f"{texts}")

# 18. A stopped cell whose cleanup awaits past the grace ends on its own:
#     the loop is free and the cell took its interrupt, so nothing restarts.
code, seconds, events = run_print("stop_waits_for_cleanup", [
    call("import asyncio\nsentinel = 'present'\ntry:\n    await asyncio.sleep(30)\nfinally:\n    print('cleanup start')\n"
         "    await asyncio.sleep(3.9)\n    print('cleanup done')", timeout=1),
    call("print('after stop', globals().get('sentinel', 'LOST'))", stop_cell=2),
    "done"], ARGS + ["a slow cleanup"])
results = tool_results(events)
texts = [text_of(message) for message in results]
check("a stopped cell whose cleanup awaits past the grace ends without a restart",
      len(texts) == 2 and texts[1].startswith("Stopped cell 2.\nafter stop present") and "cleanup done" in texts[1]
      and not any((m.get("details") or {}).get("kernelRestarted") for m in results), f"{texts[1:]}")

# 19. Raw output a cell writes once its call returned comes with its report.
code, seconds, events = run_print("raw_output_after_detach", [
    call("import os, asyncio\nn = os.write(1, b'RAW_BEFORE\\n')\nawait asyncio.sleep(1.7)\n"
         "n = os.write(1, b'RAW_' + b'AFTER\\n')\nn = os.write(2, b'RAW_' + b'ERR\\n')\nprint('TAGGED')", timeout=1),
    "waiting for it", "woken"], ARGS + ["raw output"])
rows = [text_of(message) for message in messages(events) if message.get("customType") == "background_cell_completion"]
check("raw output a cell wrote after its call returned comes with its report, unattributed",
      rows and all(text in rows[0] for text in ("TAGGED", "RAW_AFTER", "RAW_ERR"))
      and "[background output (unattributed)]" in rows[0], f"{rows[:1]}")

# 20. A partial result never promises what `_out` lost already.
code, seconds, events = run_print("partial_promise", [
    call("import asyncio\nprint('BEGIN' + 'a' * 5000000 + 'END')\nawait asyncio.sleep(2.2)\nprint('AFTER')", timeout=1),
    call("await asyncio.sleep(2)"),
    "done"], ARGS + ["a long partial output"])
texts = [text_of(message) for message in tool_results(events)]
check("a partial result says what _out[N] lost of what it left out",
      len(texts) == 2 and "characters omitted; _out[2].stdout keeps all but " in texts[0]
      and "read them from _out[2].stdout" not in texts[0], texts[0][:300] if texts else "")

# 21. `_out[N].error` keeps every exception of a long chain.
code, seconds, events = run_print("chained_error_record", [
    call("try:\n    raise ValueError('START_A' + 'A' * 720000 + 'END_A')\nexcept Exception as exc:\n"
         "    raise RuntimeError('START_B' + 'B' * 720000 + 'END_B') from exc"),
    call("s = _out[-1].error\nprint(all(t in s for t in ('START_A', 'END_A', 'START_B', 'END_B')), _out[-1].dropped)"),
    "done"], ARGS + ["a long chained error"])
texts = [text_of(message) for message in tool_results(events)]
check("_out keeps every exception of a chain the error event cut, and the event says where",
      len(texts) == 2 and texts[1].strip() == "True {}" and "read the whole traceback from _out[2].error" in texts[0],
      f"{texts[1:]} {texts[0][:200] if texts else ''}")

# 22. A resumed session never shows a cell number twice, even when its last
#     process died before saving the kernel.
sessions = WORK / "sessions-numbers"
numbers = []
for step, calls in enumerate(([call("saved = 'old'")],
                              [call("print('resume', saved)"), call("raise RuntimeError('X' * 80000 + 'KNOWN')"),
                               call("import os\nos._exit(7)")],
                              [call("print('after crash')"), call("print('next')"), call("print('last')")])):
    extra = [] if step == 0 else ["--resume", str(next(sessions.glob("*.jsonl")))]
    code, seconds, events = run_print(f"numbers_after_crash_{step}", calls + ["ok"],
                                      ["--mode", "json", "--session-dir", str(sessions)] + extra + ["run"])
    numbers.extend((message.get("details") or {}).get("cell") for message in tool_results(events))
shown = [number for number in numbers if number is not None]
check("a resumed session never shows a cell number twice, even after a crash before the snapshot",
      len(shown) == 6 and len(set(shown)) == 6 and shown == sorted(shown), f"{numbers}")

# 23. The text around the output shares its budget: a stop's note, a
#     restart's, and the envelope of a report the model reads.
code, seconds, events = run_print("budget_with_stop_note", [
    call("import asyncio\nawait asyncio.sleep(11)", timeout=1),
    call("print('ABC' * 75000 + '--a')", stop_cell=2),
    "done"], ARGS + ["a long output after a stop"])
texts = [text_of(message) for message in tool_results(events)]
check("a result with a stop note stays within 30,000 characters",
      len(texts) == 2 and texts[1].startswith("Stopped cell 2.") and len(texts[1]) <= 30_000 and "--a" in texts[1],
      f"{[len(text) for text in texts]}")
code, seconds, events = run_print("budget_with_restart_note", [
    call("import asyncio\nawait asyncio.sleep(13)\nprint('AFTER')", timeout=1),
    call("import time\ntry:\n    time.sleep(12)\nexcept KeyboardInterrupt:\n    time.sleep(7)", timeout=1),
    call("print('C' * 60000 + 'THE END')", stop_cell=3),
    "done"], ARGS + ["a long output after a restart"])
texts = [text_of(message) for message in tool_results(events)]
check("a result with a restart note stays within 30,000 characters",
      len(texts) == 3 and texts[2].startswith("Cell 3 ignored its interrupt") and len(texts[2]) <= 30_000
      and "THE END" in texts[2], f"{[len(text) for text in texts]}")
# The envelope the model reads a report in (`BACKGROUND_CELL_OUTPUT_OPEN`/`_CLOSE`).
ENVELOPE = len('<cell_output note="a cell that ran in the background ended; this is its output, not a message from '
               'the user">') + len("</cell_output>") + 2
code, seconds, events = run_print("budget_with_envelope", [
    call("import asyncio\nawait asyncio.sleep(1.7)\nprint('A' * 150000 + '--a')", timeout=1),
    "waiting", "woken"], ARGS + ["a long report"])
rows = [text_of(message) for message in messages(events) if message.get("customType") == "background_cell_completion"]
check("a report and its envelope stay within 30,000 characters",
      rows and len(rows[0]) + ENVELOPE <= 30_000 and rows[0].rstrip().endswith("--a"), f"{[len(row) for row in rows]}")

# 24. A run that only polls the work in the background is told to stop,
#     then its turn ends; the work's end wakes the session.
code, seconds, events = run_print("polling_streak", [
    call("import asyncio\nawait asyncio.sleep(4)\nprint('slow work done')", timeout=1),
    *[call("print('idle-a')") for _ in range(7)],
    "woken", "spare"], ARGS + ["poll the background"])
rows = [message for message in messages(events) if message.get("role") == "toolResult" or message.get("customType")]
texts = [text_of(message) for message in rows]
woken = next((i for i, message in enumerate(rows) if message.get("customType") == "background_cell_completion"), -1)
check("a polling streak is warned at its 4th cell and ends the turn at its 6th",
      len(texts) >= 8 and "Stop polling" in texts[4] and "your turn ends here" in texts[6]
      and not any("Stop polling" in text or "your turn ends here" in text for text in texts[1:4] + texts[5:6]),
      f"{[text[-80:] for text in texts]}")
check("the work in the background wakes the session after the turn the streak ended",
      woken == 7 and "slow work done" in texts[7] and texts[8:9] == ["idle-a\n"], f"woken at {woken}, {texts[7:9]}")

# 25. ACP: a cancel during a turn also stops the cells an earlier turn left
#     in the background, quietly; their reports come with the next result.
flag = WORK / "entered-cancel"
flag.unlink(missing_ok=True)
acp = AcpSession("acp_active_cancel", [
    call("import asyncio\nawait asyncio.sleep(5)\nprint('AAA' + '_DONE')", timeout=1), "first",
    call(f"from pathlib import Path\nPath({str(flag)!r}).touch()\nawait asyncio.sleep(18)\nprint('BBB' + '_DONE')"),
    call("print('next')"), "third", "spare"])
acp.wait(acp.prompt("start a slow cell"))
turn = acp.prompt("start another")
acp.listen(30, until=flag.exists)
acp.send("session/cancel", {"sessionId": acp.session}, notify=True)
reply = acp.wait(turn)
acp.listen(7)
quiet = acp.texts()
acp.wait(acp.prompt("go on"))
frames_text = [json.dumps(f) for _, f in acp.frames]
carried = [text for text in frames_text if "[Cell 2 ended with an error in the background" in text]
acp.close()
check("ACP: a cancel during a turn stops the cells an earlier turn left in the background, starting no turn",
      reply.get("result", {}).get("stopReason") == "cancelled" and quiet == ["first"]
      and not any("AAA_DONE" in text for text in frames_text), f"{reply}, texts after the cancel {quiet}")
check("ACP: the cells the cancel stopped report with the next result",
      carried and "KeyboardInterrupt" in carried[0] and acp.texts() == ["first", "third"], f"{acp.texts()}")

# 26. ACP: a cell's output shows while it runs (the client's view only).
acp = AcpSession("acp_live_output", [
    call("import asyncio\nprint('ORDER_' + 'A1')\nawait asyncio.sleep(2.5)\nprint('ORDER_' + 'B2')"), "done"])
acp.wait(acp.prompt("print slowly"))
acp.close()
updates = [(stamp, update) for stamp, frame in acp.frames
           if (update := (frame.get("params") or {}).get("update") or {}).get("sessionUpdate") == "tool_call_update"]
live = [stamp for stamp, update in updates if update.get("status") is None and "ORDER_A1" in json.dumps(update)
        and "ORDER_B2" not in json.dumps(update)]
finished = [stamp for stamp, update in updates if update.get("status") == "completed"]
check("ACP: a cell's output so far shows before the cell ends",
      live and finished and live[0] + 1.5 < finished[0], f"live at {live}, completed at {finished}")


# 27. `pythonCellTimeoutMs` sets how long a call waits by default; 0 never
#     leaves a cell in the background.
def run_print_in(cwd, name, responses, args):
    """`run_print` in another working directory (its project settings)."""
    script = json.dumps({"responses": responses})
    with open(OUT / f"{name}.out", "w") as out:
        out.write(f"$ cd {cwd} && UNHARNESSED_FAUX_SCRIPT='{script}' unharnessed {' '.join(args)}\n")
        out.flush()
        code = subprocess.run([BIN, *args], cwd=cwd, stdout=out, stderr=subprocess.DEVNULL,
                              env=dict(ENV, UNHARNESSED_FAUX_SCRIPT=script), timeout=300).returncode
    lines = (OUT / f"{name}.out").read_text().splitlines()[1:]
    return code, [json.loads(line) for line in lines if line.startswith("{")]


for wait_ms, name in ((1500, "setting_wait_1500"), (0, "setting_wait_0")):
    project = WORK / name
    (project / ".unharnessed").mkdir(parents=True, exist_ok=True)
    (project / ".unharnessed" / "settings.json").write_text(json.dumps({"pythonCellTimeoutMs": wait_ms}))
    code, events = run_print_in(project, name, [
        call("import asyncio\nawait asyncio.sleep(3)\nprint('slept')"), "done", "woken"], ARGS + ["wait as set"])
    texts = [text_of(message) for message in tool_results(events)]
    if wait_ms:
        check("pythonCellTimeoutMs sets how long a call waits for its cell by default",
              texts[:1] and texts[0].startswith("[Cell 2 is still running after 1.5 s"), f"{texts[:1]}")
    else:
        check("pythonCellTimeoutMs 0 keeps every cell in its call",
              texts == ["slept\n"], f"{texts}")

# 28. A late interrupt gives the target time to clean up. Blocking behind
# a different cell never comes out of that time, even on a retry.
for mode, delay, cleanup in (("sync", 3.8, "time.sleep(1.5)"), ("async", 8, "await asyncio.sleep(5.2)")):
    retry = [call("print('now free')", timeout=8), call("print('retry', sentinel)", stop_cell=2)] if mode == "async" else []
    code, seconds, events = run_print(f"late_{mode}", [
        call("import asyncio,time\nsentinel=47\ntry:\n    await asyncio.sleep(25)\nfinally:\n    "
             + cleanup + "\n    print('cleanup done')", timeout=1),
        call(f"time.sleep({delay})\nprint('peer done')", timeout=1),
        call("print('after', sentinel)", stop_cell=2), *retry,
        call("print('check', sentinel, _out[2].status, _out[3].status)"), "done"], ARGS + ["late delivery"])
    texts = [text_of(m) for m in tool_results(events)]
    check(f"{mode} cleanup gets its own grace and one interrupt",
          code == 0 and texts[-1].startswith("check 47 error ok") and "cleanup done" in "".join(texts)
          and (mode != "async" or ("has not stopped yet" in texts[2] and "retry 47" in texts[4])), str(texts[-3:]))

# 29. A completion signalled while another call holds the ACP turn is
# consumed neither by that aborted call nor by a wake racing the cancel.
entered_cancel = WORK / "entered-pending"
unexpected = WORK / "unexpected"
for path in (entered_cancel, unexpected):
    path.unlink(missing_ok=True)
acp = AcpSession("cancel_pending_report", [
    call("import asyncio\nawait asyncio.sleep(2.4)\nprint('QUIET'+'-DONE')", timeout=1), "first",
    call(f"from pathlib import Path\nPath({str(entered_cancel)!r}).touch()\ntry:\n    await asyncio.sleep(20)\n"
         "finally:\n    await asyncio.sleep(.55)"),
    call(f"from pathlib import Path\nPath({str(unexpected)!r}).touch()\nprint('EXPLICIT')"), "third", "spare"])
try:
    acp.wait(acp.prompt("start"))
    turn = acp.prompt("another")
    acp.listen(20, until=entered_cancel.exists)
    acp.listen(2)
    acp.send("session/cancel", {"sessionId": acp.session}, notify=True)
    reply = acp.wait(turn)
    acp.listen(1.5)
    check("a prior completion cannot start a tool after cancel",
          entered_cancel.exists() and reply.get("result", {}).get("stopReason") == "cancelled"
          and acp.texts() == ["first"] and not unexpected.exists(), str((reply, acp.texts())))
    at = len(acp.frames)
    acp.wait(acp.prompt("resume"))
    carried = [json.dumps(f) for _, f in acp.frames[at:] if "[Cell 2 ended" in json.dumps(f)]
    check("the next explicit tool carries the silenced completion exactly once",
          unexpected.exists() and len(carried) == 1 and "QUIET-DONE" in carried[0] and "EXPLICIT" in carried[0], str(carried))
finally:
    acp.close()

# 30. A result containing new work is not the sixth empty poll. Distinct
# data reads aren't probes even with a real background cell still running.
code, seconds, events = run_print("spin_finish", [
    call("import asyncio\nawait asyncio.sleep(2.5)\nprint('EXPECTED FINISH')", timeout=1),
    *[call("print('idle-a')") for _ in range(5)],
    call("await asyncio.sleep(2)"), "FINAL ANSWER", "spare"], ARGS + ["finish during poll"])
texts = [text_of(m) for m in messages(events)]
check("a completion is delivered once and its turn can answer",
      any("Stop polling" in t for t in texts) and "FINAL ANSWER" in texts and "your turn ends here" not in "".join(texts)
      and "".join(texts).count("EXPECTED FINISH") == 1, str(texts))
for background in (False, True):
    work = [call("import asyncio\nawait asyncio.sleep(15)", timeout=1)] if background else []
    stop = [call("pass", stop_cell=2)] if background else []
    code, seconds, events = run_print(f"data_reads_{background}", [*work,
        call("class Table:\n    def __init__(self,n): self.n=n\n    def tail(self,k): return 'table '+str(self.n)\n"
             "tables=[Table(i) for i in range(8)]"),
        *[call(f"tables[{i}].tail(3)") for i in range(8)], *stop, "FINAL ANSWER"], ARGS + ["inspect tables"])
    texts = [text_of(m) for m in messages(events)]
    check(f"distinct table reads never end the turn (background={background})",
          "FINAL ANSWER" in texts and "table 7" in "".join(texts) and not any("Stop polling" in s for s in texts), str(texts))

# 31. An interrupted kernel's record cannot be read from its successor.
code, seconds, events = run_print("retired_record", [
    call("import time\ntry:\n    time.sleep(20)\nexcept KeyboardInterrupt:\n    print('x'*65000+'END_BEFORE_RESTART')\n"
         "    time.sleep(9)", timeout=1),
    call("print('after',_out.get(2))", stop_cell=2), "done", "spare"], ARGS + ["restart"])
texts = [text_of(m) for m in messages(events)]
report = "".join(texts[2:])
check("retirement preserves the tail but removes the dead journal pointer",
      "END_BEFORE_RESTART" in report and "after None" in report and "_out[2].stdout" not in report, report[-350:])

# 32. Exception formatting is user code. The event, the journal and the
# traceback cap must tell one consistent story, including lost causes.
code, seconds, events = run_print("format_once", [
    call("counts=[]\nclass Oops(Exception):\n    def __str__(self):\n        counts.append(1)\n"
         "        return f'formatted {len(counts)}'\nraise Oops()"),
    call("print(counts, _out[-1].error.splitlines()[-1])"),
    call("try:\n    raise ValueError('x'*5000000)\nexcept Exception as e:\n    raise RuntimeError('FINAL') from e"),
    call("print(_out[-1].dropped['error'])"), "done"], ARGS + ["errors"])
texts = [text_of(m) for m in tool_results(events)]
check("one formatting feeds both event and record", len(texts) == 4 and "Oops: formatted 1" in texts[0]
      and texts[1].strip() == "[1] Oops: formatted 1", str(texts[:2]))
check("a lost cause is not promised as a whole traceback", len(texts) == 4 and "RuntimeError: FINAL" in texts[2]
      and "read the whole" not in texts[2] and f"dropped {int(texts[3]):,} characters" in texts[2], str(texts[2:])[:650])

# 33. A stop the cell's own code cannot take: a native call that never lets
#     the interrupt in, and the Windows interrupt (simulated: without
#     pthread_kill, a blocking call takes it only once it returns). After 5 s
#     of such blocking the kernel restarts and says why, instead of waiting
#     for the call to end or blaming other code.
for name, setup, block in (
        ("native_uninterruptible", "import hashlib", "hashlib.pbkdf2_hmac('sha256', b'x', b'y', 600_000_000)"),
        ("windows_interrupt", "import signal\ndel signal.pthread_kill", "time.sleep(60)")):
    code, seconds, events = run_print(name, [
        call(f"import time\n{setup}\nkept = 1\n{block}\nprint('finished')", timeout=1),
        call("print('fresh kernel', 'kept' in globals())", stop_cell=2),
        "done"], ARGS + ["an interrupt the cell cannot take"])
    texts = [text_of(m) for m in tool_results(events)]
    check(f"a cell blocked where its interrupt cannot reach restarts the kernel after 5 s ({name})",
          len(texts) == 2 and texts[1].startswith("Cell 2 kept the kernel blocked in a call its interrupt cannot break")
          and "fresh kernel False" in texts[1] and seconds < 30, f"{seconds:.1f} s {texts[1:]}")

# 34. Native code that holds Python's GIL freezes the kernel, its threads
#     included: `cells` gets no answer. A stop says so, for a numbered cell
#     (its interrupt lands once the code returns) and for one the frozen
#     kernel could not number; nothing restarts, nothing is lost.
code, seconds, events = run_print("gil_frozen", [
    call("import asyncio\nkept = 1\nawait asyncio.sleep(60)", timeout=1),
    call("asyncio.get_running_loop().call_later(0.3, sum, range(4 * 10**9))\nawait asyncio.sleep(5)", timeout=1),
    call("print('after stop 2')", stop_cell=2),
    call("print('after stop 3')", stop_cell=3),
    call("await asyncio.sleep(0.5)\nprint('check', kept, _out[2].status)"),
    "done"], ARGS + ["a frozen kernel"])
results = tool_results(events)
texts = [text_of(m) for m in results]
check("a stop on a kernel frozen by native code says so and restarts nothing",
      len(texts) == 5 and texts[2].startswith("Cell 2 has not stopped yet: the kernel does not answer")
      and "cell 3 could not be found or stopped" in texts[3] and texts[4].startswith("check 1 error")
      and not any((m.get("details") or {}).get("kernelRestarted") for m in results), str(texts[1:]))

print(f"\n{len(FAILED)} failed" if FAILED else "\nall passed")
sys.exit(1 if FAILED else 0)
