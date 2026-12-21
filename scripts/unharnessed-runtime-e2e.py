#!/usr/bin/env python3
"""End-to-end checks of the kernel runtime process (`python -m rlm.repl`)
over its JSON-lines protocol: what each cell printed stays in `_out`, a new
cell runs beside a cell waiting on an `await` and is refused beside one in
blocking code, an interrupt never tears a protocol frame, a restore never
opens a saved file (and refuses a saved raw fd) while its locks come back
free, an inherited blocked SIGINT is unblocked, and the runtime exits as
soon as its owner does. Then: an interrupt never lands in another cell's
code, `cells` names who holds the loop, a waiting request is reserved,
cancelled or refused for good, long results and errors keep their end,
`_out` keys cells by number, and snapshots hold to their caps. Then: `cells`
names for sure the cell whose callback holds the loop and reports an idle
loop as free, its probe tells the loop's progress, an interrupt is
delivered once, a task keeps the cell that started it in any context, a
cell's C callback holding the loop refuses the next request, `_out` keeps a
whole exception chain, and `cells` tells what a running cell's record lost.

usage: scripts/unharnessed-runtime-e2e.py <out-dir>

Each scenario writes <out-dir>/<name>.out: the command run, then every
request sent (`>`) and frame received (`<`) with the seconds since start.
UNHARNESSED_KERNEL_PYTHON picks the interpreter (default the runtime's
.venv, which has dill). Exits non-zero when a check fails.
"""
import json
import os
import queue
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "unharnessed-runtime" / "src"
PYTHON = os.environ.get("UNHARNESSED_KERNEL_PYTHON", str(ROOT / "unharnessed-runtime" / ".venv" / "bin" / "python"))
OUT = Path(sys.argv[1]).resolve()
OUT.mkdir(parents=True, exist_ok=True)
FAILED = []
_EOF = object()


def check(name, ok, detail=""):
    print(("PASS  " if ok else "FAIL  ") + name + (f" ({detail})" if detail and not ok else ""), flush=True)
    if not ok:
        FAILED.append(name)


class Repl:
    """One runtime process and its traced conversation."""

    def __init__(self, trace, env=None, preexec=None):
        self.trace = trace
        self.start = time.time()
        command = [PYTHON, "-m", "rlm.repl"]
        trace.write(f"$ PYTHONPATH={SRC} {' '.join(command)}\n")
        self.proc = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=subprocess.DEVNULL, text=True, preexec_fn=preexec,
                                     env={**os.environ, "PYTHONPATH": str(SRC), "PYTHONDONTWRITEBYTECODE": "1",
                                          **(env or {})})
        self.frames = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()
        self.ready = self.read()

    def _read(self):
        for line in self.proc.stdout:
            self.trace.write(f"< {time.time() - self.start:6.2f} {line[:2000].rstrip()}\n")
            self.frames.put(line)
        self.frames.put(_EOF)

    def read(self, timeout=30):
        line = self.frames.get(timeout=timeout)
        if line is _EOF:
            raise EOFError("runtime closed its protocol stream")
        return json.loads(line)

    def send(self, request):
        line = json.dumps(request)
        self.trace.write(f"> {time.time() - self.start:6.2f} {line[:2000]}\n")
        self.proc.stdin.write(line + "\n")
        self.proc.stdin.flush()

    def until_done(self, rid, timeout=30):
        events = []
        while True:
            event = self.read(timeout)
            events.append(event)
            if event.get("event") == "done" and event.get("id") == rid:
                return events

    def execute(self, rid, code, timeout=30):
        self.send({"type": "execute", "id": rid, "code": code})
        return self.until_done(rid, timeout)

    def close(self):
        if self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait()


def result(events):
    return next((event["text"] for event in events if event.get("event") == "result"), None)


def scenario(name):
    return open(OUT / f"{name}.out", "w", buffering=1)


# 1. What each cell printed stays in _out.
with scenario("out") as trace:
    repl = Repl(trace)
    events = repl.execute("big", "print('x' * 200_000)\nprint('END')")
    cell = events[-1].get("cell")
    check("an execute's done names its cell number", isinstance(cell, int), json.dumps(events[-1]))
    look = repl.execute("look", f"len(_out[{cell}].stdout), _out[{cell}].stdout[-4:], _out[{cell}].status")
    check("_out keeps the whole stdout", result(look) == "(200005, 'END\\n', 'ok')", result(look))
    error = repl.execute("err", "raise ValueError('boom')")
    look = repl.execute("lookerr", "_out[-1].error.splitlines()[-1], _out[-1].status")
    check("_out keeps a failed cell's traceback", result(look) == "('ValueError: boom', 'error')", result(look))
    repl.execute("syntax", "def broken(:\n  pass")
    look = repl.execute("looksyntax", "'SyntaxError' in _out[-1].error")
    check("_out keeps a cell that did not compile", result(look) == "True", result(look))
    repl.execute("del", "del _out")
    look = repl.execute("back", "type(_out).__name__")
    check("_out comes back after a cell deleted it", result(look) == "'OutputLog'", result(look))
    repl.close()

# 2. Cells side by side.
with scenario("cells") as trace:
    repl = Repl(trace)
    repl.send({"type": "execute", "id": "waiting", "code": "import asyncio\nawait asyncio.sleep(3)\n'slept'"})
    time.sleep(0.5)
    repl.send({"type": "cells", "id": "which"})
    cells = repl.until_done("which")[-1].get("cells", {})
    check("`cells` names the running cell's number", isinstance(cells.get("waiting"), int), json.dumps(cells))
    started = time.time()
    beside = repl.execute("beside", "'beside'")
    check("a new cell runs beside a cell waiting on an await",
          result(beside) == "'beside'" and time.time() - started < 1.5, f"{time.time() - started:.2f}s")
    check("the waiting cell still ends normally", result(repl.until_done("waiting")) == "'slept'")
    repl.send({"type": "execute", "id": "blocking", "code": "import time\nt = time.time()\nwhile time.time() - t < 30: pass"})
    time.sleep(0.5)
    started = time.time()
    refused = repl.execute("refused", "'never'")
    error = next((event for event in refused if event.get("event") == "error"), {})
    holder = cells.get("waiting", 0) + 2
    check("a new cell beside blocking code is refused after 5 s, naming the holder",
          error.get("ename") == "KernelBusy" and f"cell {holder} is running blocking code" in error.get("evalue", "")
          and 4.5 <= time.time() - started < 8, f"{error} after {time.time() - started:.1f}s")
    repl.send({"type": "interrupt", "id": "blocking"})
    stopped = repl.until_done("blocking")
    check("a targeted interrupt stops the blocking cell",
          any(event.get("ename") == "KeyboardInterrupt" for event in stopped), json.dumps(stopped[-1]))
    repl.close()

# 3. An interrupt that lands while a frame is half written never tears it:
#    the runtime's write is cut after 4 KiB and the interrupt sent right then,
#    with SIGINT masked (POSIX) and with the handler parked (the Windows seam,
#    no pthread_kill/pthread_sigmask).
TEAR = """
import signal
import rlm.repl as repl_module
if {windows}:
    for name in ("pthread_kill", "pthread_sigmask"):
        if hasattr(signal, name):
            delattr(signal, name)
real_write = repl_module.os.write
armed = []
def write(fd, data):
    if fd == repl_module._protocol_fd and len(data) > 4096 and not armed:
        armed.append(True)
        sent = real_write(fd, bytes(data[:4096]))
        repl_module._request_interrupt({rid!r})
        return sent
    return real_write(fd, data)
repl_module.os.write = write
try:
    {write}
finally:
    repl_module.os.write = real_write
"""
with scenario("frame_atomicity") as trace:
    for windows, write in ((False, "repl_module.emit({'text/plain': 'x' * 200000})"),
                           (True, "repl_module.emit({'text/plain': 'x' * 200000})"),
                           (True, "print('y' * 65536, end='', flush=True)")):
        rid = f"tear-{'win' if windows else 'posix'}-{'print' if 'print' in write else 'emit'}"
        repl = Repl(trace)
        try:
            events = repl.execute(rid, TEAR.format(windows=windows, rid=rid, write=write))
            torn = None
        except json.JSONDecodeError as exc:
            events, torn = [], exc
        frames = [e for e in events if e.get("event") in ("display", "stdout") and e.get("id") == rid]
        whole = sum(len(e["data"]["text/plain"]) if e["event"] == "display" else len(e["text"]) for e in frames)
        interrupted = any(e.get("ename") == "KeyboardInterrupt" for e in events)
        after = repl.execute("after", "6 * 7") if torn is None else []
        check(f"an interrupt mid-frame keeps the frame whole ({rid})",
              torn is None and whole in (200000, 65536) and interrupted and result(after) == "42",
              f"torn={torn!r} chars={whole} interrupted={interrupted}")
        repl.close()

# 4. A restore never opens a saved file, refuses a saved raw fd, and frees locks.
with scenario("restore") as trace, tempfile.TemporaryDirectory() as tmp:
    notes, payload, manifest = (os.path.join(tmp, name) for name in ("notes.txt", "state.dill", "state.json"))
    scratch, exclusive_path = os.path.join(tmp, "scratch.txt"), os.path.join(tmp, "exclusive.txt")
    repl = Repl(trace)
    made = repl.execute("make", f"import os, threading\nwith open({notes!r}, 'w') as notes:\n    notes.write('precious')\n"
                                f"scratch = open({scratch!r}, 'w+')\nscratch.write('kept')\nscratch.flush()\n"
                                f"exclusive = open({exclusive_path!r}, 'x')\nexclusive.close()\nos.remove({exclusive_path!r})\n"
                                "held = threading.RLock()\nheld.acquire()\nrfd, wfd = os.pipe()\npipe = os.fdopen(rfd, 'rb')\n"
                                "pipe.close()\nos.close(wfd)\nkeep = 42")[-1].get("cell", 0)
    repl.send({"type": "snapshot", "id": "save", "path": payload, "manifest_path": manifest})
    saved = repl.until_done("save")[-1]
    repl.send({"type": "shutdown", "id": "bye"})
    repl.until_done("bye")
    repl.close()
    repl = Repl(trace)
    repl.send({"type": "restore", "id": "load", "path": payload})
    restored = repl.until_done("load")[-1]
    failed = {row["name"]: row["reason"] for row in restored.get("failed", [])}
    check("a restore refuses the saved raw fd and revives the rest",
          "pipe" in failed and "raw file descriptor" in failed["pipe"] and "keep" in restored.get("restored", []),
          json.dumps(restored))
    revived = repl.execute("revived", "import asyncio\nawait asyncio.sleep(0.05)\n(notes.closed, notes.name.endswith('notes.txt'), held.acquire(blocking=False), keep)")
    check("a saved file revives closed, its lock free, the loop alive",
          result(revived) == "(True, True, True, 42)", result(revived))
    check("the saved file keeps its content", Path(notes).read_bytes() == b"precious", Path(notes).read_bytes()[:40])
    handles = repl.execute("handles", "(scratch.closed, scratch.mode, exclusive.closed, exclusive.mode)")
    check("an open 'w+' handle and an 'x' handle revive closed, keeping their modes",
          result(handles) == "(True, 'w+', True, 'x')", result(handles))
    check("the 'w+' file keeps its content and the 'x' file is not created again",
          Path(scratch).read_bytes() == b"kept" and not os.path.exists(exclusive_path),
          f"{Path(scratch).read_bytes()[:40]!r}, exclusive exists: {os.path.exists(exclusive_path)}")
    check("a revived kernel numbers its cells after the saved kernel's",
          revived[-1].get("cell", 0) > made > 0, f"saved after cell {made}, revived cell {revived[-1].get('cell')}")
    repl.close()

# 4b. A kernel the host starts after others numbers its cells after theirs.
with scenario("cell_base") as trace:
    repl = Repl(trace, env={"UNHARNESSED_CELL_BASE": "41"})
    first = repl.execute("first", "1")[-1].get("cell")
    check("UNHARNESSED_CELL_BASE starts the numbering", first == 42, f"first cell {first}")
    repl.close()

# 5. A SIGINT blocked by the host is unblocked.
with scenario("sigmask") as trace:
    repl = Repl(trace, preexec=lambda: signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT}))
    repl.send({"type": "execute", "id": "spin", "code": "import time\nwhile True: time.sleep(0.01)"})
    time.sleep(0.5)
    repl.send({"type": "interrupt", "id": "spin"})
    try:
        events = repl.until_done("spin", timeout=5)
        check("an inherited blocked SIGINT still interrupts", any(e.get("ename") == "KeyboardInterrupt" for e in events))
    except Exception as exc:  # noqa: BLE001
        check("an inherited blocked SIGINT still interrupts", False, repr(exc))
    repl.close()

# 6. The runtime exits as soon as its owner does.
with scenario("owner") as trace:
    owner = subprocess.Popen(["sleep", "60"])
    repl = Repl(trace, env={"UNHARNESSED_KERNEL_OWNER_PID": str(owner.pid)})
    time.sleep(0.3)
    started = time.time()
    owner.kill()
    owner.wait()
    try:
        repl.proc.wait(timeout=5)
        elapsed = time.time() - started
        trace.write(f"# exited {elapsed * 1000:.0f} ms after its owner\n")
        check("the runtime exits within 0.5 s of its owner", elapsed < 0.5, f"{elapsed:.2f}s")
    except subprocess.TimeoutExpired:
        check("the runtime exits within 0.5 s of its owner", False, "still running after 5 s")
    repl.close()

# 7. An interrupt for one cell never lands in another cell's code: not in its
#    body, not in a task it awaits (a child, or children under gather).
with scenario("ownership") as trace:
    for shape, awaited in (("child", "asyncio.create_task(child())"), ("gather", "asyncio.gather(child(), child())")):
        repl = Repl(trace)
        repl.send({"type": "execute", "id": "A", "code": "import asyncio, time\nawait asyncio.sleep(10)"})
        time.sleep(0.3)
        repl.send({"type": "execute", "id": "B",
                   "code": f"async def child():\n    time.sleep(2)\n    return 42\nawait {awaited}"})
        time.sleep(0.3)
        repl.send({"type": "interrupt", "id": "A"})
        events = []
        while len([e for e in events if e.get("event") == "done"]) < 2:
            events.append(repl.read(10))
        errors = {e["id"]: e.get("ename") for e in events if e.get("event") == "error"}
        statuses = {e["id"]: e.get("status") for e in events if e.get("event") == "done"}
        value = result([e for e in events if e.get("id") == "B"])
        check(f"an interrupt for one cell spares a task another cell awaits ({shape})",
              errors == {"A": "KeyboardInterrupt"} and statuses == {"A": "error", "B": "ok"}
              and value in ("42", "[42, 42]"), f"errors {errors} statuses {statuses} value {value}")
        repl.close()

# 8. A cell whose interrupt waits for another cell's blocking code: `cells`
#    names the cell holding the loop and the cancel still pending.
with scenario("holder") as trace:
    repl = Repl(trace)
    repl.send({"type": "execute", "id": "A", "code": "import asyncio, time\nawait asyncio.sleep(10)"})
    time.sleep(0.3)
    repl.send({"type": "execute", "id": "B", "code": "time.sleep(3)\n'B done'"})
    time.sleep(0.3)
    repl.send({"type": "interrupt", "id": "A"})
    time.sleep(0.3)
    repl.send({"type": "cells", "id": "who"})
    events = repl.until_done("who")
    who = events[-1]
    check("`cells` names the cell holding the loop and the pending cancel",
          (who.get("loop") or {}).get("id") == "B" and who.get("cancel_pending") == ["A"]
          and who.get("cells", {}).get("B") == (who.get("loop") or {}).get("cell"), json.dumps(who))
    while len([e for e in events if e.get("event") == "done" and e.get("id") in ("A", "B")]) < 2:
        events.append(repl.read(10))
    statuses = {e["id"]: e.get("status") for e in events if e.get("event") == "done" and e.get("id") in ("A", "B")}
    check("the holder ends normally, then the interrupted cell stops",
          statuses == {"A": "error", "B": "ok"} and result([e for e in events if e.get("id") == "B"]) == "'B done'",
          json.dumps(statuses))
    repl.close()

# 9. A request that waits behind blocking code: its number can be reserved,
#    an interrupt cancels it, a refusal is final, and neither ever runs it.
with scenario("waiting") as trace:
    repl = Repl(trace)
    repl.send({"type": "execute", "id": "A", "code": "import time\ntime.sleep(7)"})
    time.sleep(0.3)
    repl.send({"type": "execute", "id": "B", "code": "print('MAYBE-B')"})
    repl.send({"type": "execute", "id": "C", "code": "print('MAYBE-C')"})
    time.sleep(0.3)
    repl.send({"type": "cells", "id": "which", "reserve": ["B"]})
    which = repl.until_done("which")[-1]
    number = which.get("cells", {}).get("B")
    check("`cells` reserves the number of a request that has not started",
          isinstance(number, int) and which.get("waiting") == ["B", "C"] and "C" not in which.get("cells", {}),
          json.dumps(which))
    repl.send({"type": "interrupt", "id": "B"})
    stopped = repl.until_done("B")
    check("an interrupt cancels a waiting request under its reserved number",
          [e.get("ename") for e in stopped if e.get("event") == "error"] == ["KeyboardInterrupt"]
          and number is not None and stopped[-1].get("cell") == number, json.dumps(stopped))
    refused = repl.until_done("C")
    check("a request waiting past the guard is refused, with no number it never had",
          any(e.get("ename") == "KernelBusy" for e in refused) and "cell" not in refused[-1], json.dumps(refused[-1]))
    events = repl.until_done("A", timeout=15)
    reserved = number or -1
    later = repl.execute("after", f"import asyncio\nawait asyncio.sleep(0.5)\n(_out.get({reserved}) and _out[{reserved}].status, "
                                  "'MAYBE' in str([_out[i].stdout for i in _out]))")
    trace_text = "".join(json.dumps(e) for e in events + later)
    check("neither the cancelled nor the refused request runs later",
          result(later) == "('error', False)" and "MAYBE" not in trace_text.replace("'MAYBE'", ""), result(later))
    repl.send({"type": "execute", "id": "slow", "code": "import time\nclass Slow:\n    def __repr__(self):\n        time.sleep(7)\n        return 'slow'\nSlow()"})
    time.sleep(0.5)
    started = time.time()
    behind = repl.execute("behind", "'behind'")
    check("a request behind a slow repr is refused too, naming its cell",
          any(e.get("ename") == "KernelBusy" and "is running blocking code" in e.get("evalue", "") for e in behind)
          and time.time() - started < 6.5, json.dumps(behind[-2:]))
    repl.close()

# 10. Past the transit cap, a result and an error keep their end: the done
#     event carries it, and `_out` keeps the whole text.
with scenario("tails") as trace:
    repl = Repl(trace)
    events = repl.execute("big", "'BEGIN' + 'x' * 1_100_000 + 'FINAL'")
    tail = events[-1].get("result_tail") or {}
    check("a result past the transit cap sends its end with the done",
          result(events).startswith("'BEGIN") and tail.get("text", "").endswith("FINAL'")
          and tail.get("omitted", -1) >= 0, json.dumps({k: v for k, v in events[-1].items() if k != "result_tail"}))
    look = repl.execute("look", "len(_out[-1].result), _out[-1].result[-6:]")
    check("_out keeps the whole result", result(look) == "(1100012, \"FINAL'\")", result(look))
    events = repl.execute("bad", "raise ValueError('BEGIN' + 'x' * 1_100_000 + 'FINAL')")
    tail = events[-1].get("error_tail") or {}
    check("an error past the transit cap sends its end with the done",
          tail.get("text", "").rstrip().endswith("FINAL"), json.dumps(events[-1].get("error_tail", {}))[:200])
    look = repl.execute("lookerr", "_out[-1].error.rstrip()[-5:]")
    check("_out keeps the whole error", result(look) == "'FINAL'", result(look))
    repl.close()

# 11. `_out` keys cells by number: output a task writes after its cell ended
#     stays with that cell even when a later request reuses the id; and `_out`
#     comes back after a cell rebound it.
with scenario("journal") as trace:
    repl = Repl(trace)
    first = repl.execute("c", "import asyncio\nasync def later():\n    await asyncio.sleep(0.2)\n    print('from earlier')\ntask = asyncio.create_task(later())")[-1].get("cell")
    second = repl.execute("c", "await asyncio.sleep(0.4)\nprint('actual')")[-1].get("cell")
    look = repl.execute("look", f"_out[{first}].stdout, _out[{second}].stdout")
    check("late output stays with its cell when a later request reuses its id",
          result(look) == "('from earlier\\n', 'actual\\n')", result(look))
    repl.execute("rebind", "_out = 7")
    look = repl.execute("back", "type(_out).__name__")
    check("_out comes back after a cell rebound it", result(look) == "'OutputLog'", result(look))
    repl.close()

# 12. A snapshot under tiny caps restores; a snapshot while a cell runs says
#     the namespace may still change, and a restore then is refused.
with scenario("snapshot_caps") as trace, tempfile.TemporaryDirectory() as tmp:
    payload, manifest = os.path.join(tmp, "state.dill"), os.path.join(tmp, "state.json")
    repl = Repl(trace)
    repl.execute("tiny", "x = None")
    repl.send({"type": "snapshot", "id": "save", "path": payload, "manifest_path": manifest, "max_variable_bytes": 4})
    saved = repl.until_done("save")[-1]
    repl.close()
    repl = Repl(trace)
    repl.send({"type": "restore", "id": "load", "path": payload, "max_variable_bytes": 4})
    loaded = repl.until_done("load")[-1]
    check("a snapshot under tiny caps restores",
          saved.get("status") == "ok" and loaded.get("status") == "ok" and loaded.get("restored") == ["x"],
          json.dumps([saved, loaded]))
    repl.send({"type": "execute", "id": "A", "code": "import asyncio\nx = 'half'\nawait asyncio.sleep(1)\nx = 'finished'"})
    time.sleep(0.3)
    repl.send({"type": "snapshot", "id": "mid", "path": payload, "manifest_path": manifest})
    mid = repl.until_done("mid")[-1]
    repl.send({"type": "restore", "id": "swap", "path": payload})
    swap = repl.until_done("swap")[-1]
    check("a snapshot while a cell runs reports background work, and a restore then is refused",
          mid.get("background") is True and swap.get("status") == "error" and "cell is running" in swap.get("reason", ""),
          json.dumps([mid, swap]))
    repl.close()



def wait_done(repl, events, ids, timeout=15):
    """Read until every request in `ids` is done; returns the events."""
    left = set(ids) - {e.get("id") for e in events if e.get("event") == "done"}
    while left:
        event = repl.read(timeout)
        events.append(event)
        if event.get("event") == "done":
            left.discard(event.get("id"))
    return events


# 13. `cells` names for sure the cell whose callback holds the loop (even one
#     running a function an earlier cell wrote, or a C function), keeps a
#     gather's cancel pending until its children took theirs, and reports an
#     idle loop as free.
with scenario("callback_owner") as trace:
    for shape, awaited, schedule in (("function", "asyncio.sleep(10)", "slow"),
                                     ("native", "asyncio.gather(asyncio.sleep(10))", "time.sleep, 3")):
        repl = Repl(trace)
        repl.send({"type": "execute", "id": "A",
                   "code": f"import asyncio, time\ndef slow():\n    time.sleep(3)\nawait {awaited}"})
        time.sleep(0.3)
        repl.send({"type": "cells", "id": "idle"})
        idle = repl.until_done("idle")[-1]
        check(f"`cells` reports a loop waiting for events as free ({shape})", idle.get("loop") is None, json.dumps(idle))
        repl.send({"type": "execute", "id": "B",
                   "code": f"asyncio.get_running_loop().call_soon({schedule})\nawait asyncio.sleep(0.1)\n'B done'"})
        time.sleep(0.3)
        repl.send({"type": "interrupt", "id": "A"})
        time.sleep(0.3)
        repl.send({"type": "cells", "id": "who"})
        events = repl.until_done("who")
        who = events[-1]
        check(f"`cells` names for sure the cell whose callback holds the loop, and the pending cancel ({shape})",
              who.get("loop") == {"id": "B", "cell": who.get("cells", {}).get("B"), "confirmed": True}
              and who.get("cancel_pending") == ["A"], json.dumps(who))
        wait_done(repl, events, ("A", "B"))
        statuses = {e["id"]: e.get("status") for e in events if e.get("event") == "done" and e.get("id") in ("A", "B")}
        errors = {e["id"]: e.get("ename") for e in events if e.get("event") == "error"}
        check(f"the callback's cell ends normally, then the interrupted cell stops ({shape})",
              statuses == {"A": "error", "B": "ok"} and errors == {"A": "KeyboardInterrupt"}, json.dumps([statuses, errors]))
        repl.close()

# 14. The loop's progress: the probe a `cells` sends runs once nothing holds
#     the loop.
with scenario("progress") as trace:
    repl = Repl(trace)
    repl.send({"type": "execute", "id": "A", "code": "import time\ntime.sleep(2)"})
    time.sleep(0.3)
    probes = []
    for rid in ("held1", "held2"):
        repl.send({"type": "cells", "id": rid})
        probes.append(repl.until_done(rid)[-1].get("probe") or {})
        time.sleep(0.5)
    repl.until_done("A")
    for rid in ("free1", "free2"):
        repl.send({"type": "cells", "id": rid})
        probes.append(repl.until_done(rid)[-1].get("probe") or {})
        time.sleep(0.2)
    check("a probe waits while code holds the loop, and runs once it is free",
          probes[1].get("seen", 0) < (probes[0].get("sent") or 0) and probes[3].get("seen", 0) >= (probes[2].get("sent") or 1),
          json.dumps(probes))
    repl.close()

# 15. An interrupt is delivered once; a task keeps the cell that started it,
#     whatever context it was given; a C callback of a cell holding the loop
#     gets the next request refused.
with scenario("delivery") as trace:
    repl = Repl(trace)
    events = []
    repl.send({"type": "execute", "id": "A", "code": "import asyncio, time\ntry:\n    await asyncio.sleep(8)\nfinally:\n"
               "    print('start')\n    try:\n        await asyncio.sleep(.8)\n    except asyncio.CancelledError:\n"
               "        print('second cancel')\n        raise\n    print('cleanup done')"})
    time.sleep(0.12)
    repl.send({"type": "interrupt", "id": "A"})
    time.sleep(0.12)
    repl.send({"type": "execute", "id": "B", "code": "time.sleep(2)"})
    time.sleep(0.25)
    repl.send({"type": "interrupt", "id": "B"})
    wait_done(repl, events, ("A", "B"))
    printed = "".join(e.get("text", "") for e in events if e.get("event") == "stdout" and e.get("id") == "A")
    check("an interrupt for one cell never cancels again another cell cleaning up after its own",
          printed == "start\ncleanup done\n", repr(printed))
    repl.close()

    repl = Repl(trace)
    events = []
    repl.send({"type": "execute", "id": "A", "code": "import asyncio, time, contextvars\nawait asyncio.sleep(10)"})
    time.sleep(0.12)
    repl.send({"type": "execute", "id": "B", "code": "async def other():\n    time.sleep(.8)\n    return 'success B'\n"
               "await asyncio.create_task(other(), context=contextvars.Context())"})
    time.sleep(0.25)
    repl.send({"type": "interrupt", "id": "A"})
    wait_done(repl, events, ("A", "B"))
    errors = {e["id"]: e.get("ename") for e in events if e.get("event") == "error"}
    check("a task started in an empty context still belongs to its cell: an interrupt for another spares it",
          errors == {"A": "KeyboardInterrupt"} and result([e for e in events if e.get("id") == "B"]) == "'success B'",
          json.dumps(errors))
    repl.close()

    repl = Repl(trace)
    events = []
    repl.send({"type": "execute", "id": "B", "code": "import asyncio, time\n"
               "asyncio.get_running_loop().call_soon(time.sleep, 6.5)\nawait asyncio.sleep(.05)"})
    time.sleep(0.2)
    started = time.time()
    repl.send({"type": "execute", "id": "C", "code": "print('LATE' + ' EXECUTED')"})
    wait_done(repl, events, ("C",))
    refused_after = time.time() - started
    wait_done(repl, events, ("B",))
    error = next((e for e in events if e.get("event") == "error" and e.get("id") == "C"), {})
    holder = next((e.get("cell") for e in events if e.get("event") == "done" and e.get("id") == "B"), None)
    check("a request behind a cell's blocking C callback is refused, naming that cell, and never runs",
          error.get("ename") == "KernelBusy" and f"cell {holder} is running blocking code" in error.get("evalue", "")
          and 4.5 <= refused_after < 6.3 and not any("LATE EXECUTED" in e.get("text", "") for e in events),
          f"{error} after {refused_after:.1f}s")
    repl.close()

# 16. `_out` keeps every exception of a long chain; `cells` tells what the
#     record of a running cell lost so far.
with scenario("records") as trace:
    repl = Repl(trace)
    events = repl.execute("chain", "try:\n    raise ValueError('START_A' + 'A' * 720000 + 'END_A')\nexcept Exception as exc:\n"
                                   "    raise RuntimeError('START_B' + 'B' * 720000 + 'END_B') from exc")
    error = next((e for e in events if e.get("event") == "error"), {})
    number = events[-1].get("cell")
    check("an error event that drops older entries names where the whole traceback is",
          f"read the whole traceback from _out[{number}].error" in (error.get("traceback") or [""])[0],
          (error.get("traceback") or [""])[0][:200])
    look = repl.execute("look", "s = _out[-1].error\nall(t in s for t in ('START_A', 'END_A', 'START_B', 'END_B')), _out[-1].dropped")
    check("_out keeps every exception of the chain", result(look) == "(True, {})", result(look))
    repl.send({"type": "execute", "id": "big", "code": "import asyncio\nprint('x' * 5_000_000)\nawait asyncio.sleep(3)"})
    time.sleep(1.5)
    repl.send({"type": "cells", "id": "lost"})
    lost = repl.until_done("lost")[-1]
    check("`cells` tells what the record of a running cell lost so far",
          ((lost.get("dropped") or {}).get("big") or {}).get("stdout", 0) > 0, json.dumps({k: lost.get(k) for k in ("cells", "dropped")}))
    repl.until_done("big")
    repl.close()

# 17. User contexts affect user variables, not ownership. The parent of
# a deep tree is created inside a callback; the callback's registration and
# execution may even happen in different cells. A's cancel waits for B.
with scenario("creator_chain") as trace:
    repl = Repl(trace)
    for shape, schedule in (
        ("soon", "loop.call_soon(asyncio.create_task, descend(14), context=foreign)"),
        ("future", "f.add_done_callback(lambda _: asyncio.create_task(descend(14)), context=foreign)"),
        ("timer", "loop.call_later(.01, lambda: asyncio.create_task(descend(14)), context=foreign)"),
    ):
        repl.send({"type": "execute", "id": "A", "code":
                   "import asyncio, time, contextvars\nloop=asyncio.get_running_loop()\nf=loop.create_future()\n"
                   "foreign=contextvars.copy_context()\nawait asyncio.gather(asyncio.sleep(12))"})
        repl.execute("barrier", "pass")
        repl.send({"type": "execute", "id": "B", "code":
                   "async def descend(n):\n"
                   "    if n:\n"
                   "        ctx=foreign if n%2 else contextvars.Context()\n"
                   "        return await asyncio.create_task(descend(n-1), context=ctx)\n"
                   "    await asyncio.to_thread(print, 'thread-B')\n"
                   "    print('leaf-B')\n    time.sleep(.65)\n    print('done-B')\n"
                   + schedule + "\nawait asyncio.sleep(.35)"})
        if shape == "future":
            repl.send({"type": "execute", "id": "C", "code": "f.set_result(None)"})
        events = []
        while not any(e.get("text") == "leaf-B" for e in events):
            events.append(repl.read())
        repl.send({"type": "interrupt", "id": "A"})
        time.sleep(.1)
        repl.send({"type": "cells", "id": "who"})
        wait_done(repl, events, {"A", "B", "who"})
        who = next(e for e in events if e.get("id") == "who")
        number = who["cells"]["B"]
        look = repl.execute("look", f"(_out[{number}].status, _out[{number}].stdout.splitlines())")
        check(f"creator owns deep task, callback and thread output ({shape})",
              (who.get("loop") or {}).get("id") == "B" and who.get("cancel_pending") == ["A"]
              and who.get("interrupt_delivered") == []
              and result(look) == "('ok', ['thread-B', 'leaf-B', 'done-B'])"
              and [e.get("id") for e in events if e.get("ename") == "KeyboardInterrupt"] == ["A"],
              f"{who} {result(look)}")
    repl.close()

# 18. A selector in a user callback is not the event loop's idle selector.
with scenario("selector_callback") as trace:
    repl = Repl(trace)
    repl.send({"type": "execute", "id": "B", "code":
               "import selectors, asyncio, contextvars\ns=selectors.DefaultSelector()\n"
               "asyncio.get_running_loop().call_soon(s.select, 6.3, context=contextvars.Context())\n"
               "await asyncio.sleep(.1)"})
    time.sleep(.2)
    repl.send({"type": "execute", "id": "C", "code": "late = True"})
    events = wait_done(repl, [], {"B", "C"})
    check("a user selector refuses the next cell permanently",
          any(e.get("id") == "C" and e.get("ename") == "KernelBusy" and "cell 1" in e.get("evalue", "") for e in events)
          and result(repl.execute("look", "'late' in globals()")) == "False", str(events))
    repl.close()

# 19. A signal accepted by the handler need not have reached a waiter yet.
with scenario("delivery") as trace:
    repl = Repl(trace)
    repl.send({"type": "execute", "id": "A", "code":
               "import asyncio,time\ntry:\n    await asyncio.sleep(15)\nfinally:\n    print('cleaning')\n    time.sleep(.9)"})
    repl.execute("barrier", "pass")
    repl.send({"type": "interrupt", "id": "A"})
    events = []
    while not any(e.get("text") == "cleaning" for e in events):
        events.append(repl.read())
    repl.send({"type": "cells", "id": "who"})
    wait_done(repl, events, {"who", "A"})
    who = next(e for e in events if e.get("id") == "who")
    check("a synchronous finally acknowledges actual delivery",
          who.get("interrupt_delivered") == ["A"] and not who.get("cancel_pending")
          and (who.get("loop") or {}).get("id") == "A", str(who))
    repl.close()

# 20. The opposite of a foreign holder: the target's own child really
# caught a direct interrupt, even though its parent still awaits a cancel.
with scenario("child_ack") as trace:
    repl = Repl(trace)
    repl.send({"type": "execute", "id": "A", "code":
               "import asyncio,time\nasync def child():\n    try:\n        print('in child')\n        time.sleep(20)\n"
               "    except KeyboardInterrupt:\n        print('caught')\n        time.sleep(.8)\n"
               "await asyncio.gather(child(),asyncio.sleep(9))"})
    events = []
    for marker in ("in child", "caught"):
        while not any(e.get("text") == marker for e in events):
            events.append(repl.read())
        if marker == "in child":
            repl.send({"type": "interrupt", "id": "A"})
    repl.send({"type": "cells", "id": "who"})
    wait_done(repl, events, {"who", "A"})
    who = next(e for e in events if e.get("id") == "who")
    check("a direct interrupt in the target's child is acknowledged even under gather",
          who.get("interrupt_delivered") == ["A"] and not who.get("cancel_pending")
          and (who.get("loop") or {}).get("id") == "A", str(who))
    repl.close()

print(f"\n{len(FAILED)} failed" if FAILED else "\nall passed")
sys.exit(1 if FAILED else 0)
