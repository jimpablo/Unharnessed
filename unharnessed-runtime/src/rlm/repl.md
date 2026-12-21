# REPL runtime protocol

`python -m rlm.repl` starts a CPython REPL runtime that executes code cells in
one persistent `__main__` namespace on a single asyncio event loop. The wire
format is newline-delimited JSON: one object per line, UTF-8, no other framing.
The current protocol version is `3`; the runtime announces it in the `ready`
event.

## Channels

- Requests arrive on fd 0 (stdin).
- Events leave on a private dup of the original fd 1, made before anything else
  runs. Every frame is one locked write sequence, so frames never interleave.
- Python-level writes through `sys.stdout`/`sys.stderr` are intercepted at
  write time, tagged with the writing context's cell id, and shipped straight
  to the protocol.
- fds 1 and 2 are redirected into pipes at startup; pump threads read them and
  ship the bytes as `stdout`/`stderr` events with `id: null` — raw fd bytes
  (`os.write`, `sys.stdout.buffer.write`, C extensions, subprocesses) are never
  attributed to a cell.
  Neither channel can corrupt protocol framing. Ordering is preserved within
  each channel, not across them.
- fd 0 is rebound to `/dev/null` after the reader thread takes it, so user
  `input()` sees EOF instead of consuming protocol frames.

## Requests

| Request | Fields |
|---|---|
| `execute` | `{"type":"execute","id":str,"code":str}` |
| `interrupt` | `{"type":"interrupt","id"?:str}` — no reply |
| `host_reply` | `{"type":"host_reply","id":str,"data":{"status":"ok","result":{...}}}` or an error envelope — no reply |
| `snapshot` | `{"type":"snapshot","id":str,"path":str,"manifest_path":str,"max_bytes"?:int,"max_variable_bytes"?:int,"prune_oversized"?:bool}` |
| `restore` | `{"type":"restore","id":str,"path":str}` |
| `list_names` | `{"type":"list_names","id":str}` |
| `mcp_status` | `{"type":"mcp_status","id":str,"servers":[str,...],"timeout_ms"?:number}` — host-side view query: per-server tool listing (opens each server on demand, bounded by `timeout_ms` per server; default 10s); the `done` frame carries `connections: [{server, tools: [{name, description}] | null, error: str | null}]` |
| `bash_activity` | `{"type":"bash_activity","id":str,"action":"list"|"tail"|"kill"|"kill_all","activityId"?:str,"lines"?:int}` — out-of-band even during a running cell; tail lines 1–200, response capped at 16 KiB; opaque IDs resolve only against this kernel’s handles |
| `cells` | `{"type":"cells","id":str,"reserve"?:[str,...]}` — out-of-band: the `done` frame carries `cells` (the cell numbers by request id), `waiting` (execute requests not started yet), `loop` (whose code holds the loop thread), `cancel_pending`, `interrupt_delivered`, `probe`, `records`, `dropped` and `unrecorded` (see below); `reserve` (at most 64 request ids) gives a waiting request its number now |
| `shutdown` | `{"type":"shutdown","id"?:str}` |

`interrupt`, `host_reply`, `bash_activity`, `cells` and the variable requests
are answered on the reader thread, even while a cell runs. The others go
through one queue in order. An `execute` starts as soon as it is dequeued and
runs as its own task, so a new cell runs beside a cell that is waiting at an
`await` (the host decides when to send one). Until it starts, an `execute`
is *waiting*: while code of a cell holds the loop thread (a running cell's
synchronous code, a slow `repr` of its result, a task a cell started, a
callback it scheduled — a C function such as `time.sleep` included — or a
function it defined), with the loop making no progress, it waits up to 5 s
for that code to let go, then is refused for good: an `error` with `ename`
`KernelBusy`, naming the holding cell's number when the runtime knows it for
sure, and `done` with `status:"error"`; a refused request never runs later.
The runtime's own work never counts. An interrupt for a waiting request
cancels it the same way (`KeyboardInterrupt`).
Request ids should not be reused within a kernel's life: events a task of a
finished request emits later still carry its id.
`snapshot`, `restore` and `list_names` run one at a time on the queue, and
`mcp_status` runs on its own lane so a slow server never holds the queue. A
malformed line
produces `{"event":"error","id":null,"ename":"ProtocolError",...}` and the
runtime keeps serving. Closing stdin is equivalent to `shutdown`.

## Events

- `{"event":"ready","protocol":3,"python":"3.13.11"}` — sent once at startup;
  the handshake. No banner precedes it.
- `{"event":"stdout"|"stderr","id":str|null,"text":str}` — captured output.
  `id` is the cell whose Python execution context performed the write; asyncio
  tasks inherit the spawning cell's id (even after that cell finished). `null`
  for user threads, raw fd writes (`os.write`, C extensions, subprocesses),
  and anything else without provable ownership — bytes read from the fd pipes
  are never attributed to a cell. A Python-level write ships at most 64 Ki
  characters per frame; a larger write arrives as multiple events in order.
- `{"event":"result","id":str,"text":str}` — `repr` of the cell's trailing
  expression when the body ends in an expression whose value is not `None`.
  The value is also bound to `_` in the namespace. The `repr` content is capped
  at 1,048,576 characters; a longer `repr` is truncated to the cap and a trailing
  truncation marker is appended after it, so the total `text` can exceed the cap
  by the marker's length. The end of a longer `repr` rides the `done` event
  (`result_tail`), and `_out[N].result` keeps the whole of it within its caps.
- `{"event":"display","id":str|null,"data":{mime:payload,...}}` — one dict of
  MIME type to JSON payload, shipped verbatim from `emit()`. A payload whose
  JSON encoding exceeds 16 Mi characters is refused: `emit()` raises
  `ValueError` in the calling cell. `id` rides task
  context: an asyncio task spawned by a cell keeps that cell's id even after
  the cell finishes; user threads emit `null`.
- `{"event":"host_request","id":str,"data":{...}}` — one typed request from
  runtime code to the host; the host answers with a `host_reply` request
  carrying the same id. `data` is subject to the same encoding cap as a
  `display` payload: `host_request()` raises `ValueError` in the calling cell
  instead of sending an oversized request.
- `{"event":"error","id":str|null,"ename":str,"evalue":str,"traceback":[str,...]}`
  — `evalue` and each `traceback` entry are capped like `result` text (same
  cap, same trailing marker), and the entries together too: past the cap the
  newest entries stay, after a marker that names `_out[N].error`. When the
  last entry was cut (the exception's message outgrew the cap), its end rides
  the `done` event (`error_tail`). `_out[N].error` keeps the whole traceback,
  chained exceptions included, within its own caps.
- `{"event":"done","id":str,"status":"ok"|"error"}` — exactly one per id'd
  request, always after all of that request's other events. An `execute`
  `done` adds `cell`, the cell's number N (its code is `<cell-N>` in
  tracebacks, its output `_out[N]`) — a cell that did not compile keeps its
  number too; a refused request has one only when the host reserved it. It
  also adds, when they apply: `result_tail` and `error_tail`
  (`{"text":str,"omitted":int}`: the last 64 Ki characters of the text the
  frame cut, and the characters between the frame's head and them),
  `dropped` (`{part: chars}`: what `_out[N]` could not keep of `stdout`,
  `stderr`, `result` or `error`), and `unrecorded: true` when `_out` no
  longer keeps the cell at all (its total cap). `handle_tail: true` identifies
  a BashHandle tail probe, unlike a data object's `tail()`. A `cells` `done` adds
  `cells`, `waiting`, `loop`, `cancel_pending` (interrupted cells whose
  cancel has not reached them yet: a task that did not run since; a task
  waiting on `gather` until the children the cancel went to did),
  `interrupt_delivered` (positive acknowledgements, not inferred from absence
  in `cancel_pending`; an exception raised directly into the target's own
  child or callback counts even if that step prevents the parent resuming), `records` (retained numbers mapped to per-part losses,
  for rechecking queued reports after eviction or a restart), `probe`
  (`{"sent":int|null,"seen":int}`: the loop ran a probe sent with an earlier
  `cells` once `seen` reaches that request's `sent` — it made progress
  meanwhile), `dropped` (`{request id: {part: chars}}`, what `_out[N]` of a
  numbered cell lost so far) and `unrecorded` (the numbered cells `_out` no
  longer keeps). `loop` is `null` while the loop thread waits for events
  (nothing holds it), else `{"id":str|null,"cell":int|null,"confirmed":bool}`:
  with `confirmed`, the running cell whose code holds it — its body or
  finishing `repr`, a task it created (whatever context the task was given),
  a callback it scheduled; otherwise `id` is `null` (code no running cell
  owns, or that the runtime cannot attribute for sure) and `cell`, when
  present, only names the cell where the running code was written. A snapshot `done`
  adds `saved`, `skipped`, `pruned`, `bytes`, and `background` (a cell still
  running, or a task, loop callback or thread a cell started, may still
  change the namespace, so the host must not reuse this snapshot later); a
  restore `done` adds `restored`,
  `failed`; a `list_names` `done` adds `names`; a failed snapshot/restore adds
  `reason`. Bash activity `done` carries `activities` (list), `tail` (tail),
  or `killed` (kill); `status:"error"` with `reason` on unknown IDs.
  The daemon advertises `kernel_bash_activity`; clients poll `list_kernel_bash`
  for updates (no push events). Each row contains opaque `id`, `command`,
  `pid`, `durationMs`, and `status` (`running` or `finished`). Finished rows
  are retained for the latest 64 completions within a live kernel only; restart
  invalidates all IDs. `tail_kernel_bash` returns `{id,tail}`, and
  `kill_kernel_bash` returns `{id,killed}`. Neither action accepts a PID.
  Restoring a missing file reports `status:"ok"` with empty
  `restored`/`failed` lists and `reason:"snapshot not found"`.

Before a cell's `done`, the runtime drains both channels: tagged Python-level
writes ship synchronously from the writing thread, and the fd pipes are fenced
with a marker byte sequence awaited in the pumps, so every byte the cell wrote
synchronously — including direct fd writes — precedes its `done`. Ordering
between a cell's Python-level writes and its raw fd writes is not guaranteed
(two channels).

## Execution

Cells compile with `PyCF_ALLOW_TOP_LEVEL_AWAIT` and run as tasks on the
persistent event loop, so `await` works at top level and background tasks
created by a cell keep running between cells. Each cell's source is registered
in `linecache` under `<cell-N>`, so tracebacks show the offending source line.
Tracebacks are plain `traceback` formatting with the runtime's own frames
stripped, keeping cell and library frames; no colors, no decoration.

Cells are numbered in order, from `UNHARNESSED_CELL_BASE` + 1 (the host
passes the highest number its earlier kernels of the session reported) or
after the last number of a restored snapshot, whichever is higher: a number
the conversation names never comes back as another cell. A cell gets its
number when it starts, or earlier when the host reserves it with `cells`
(it then runs under that number, or is refused or cancelled under it).

`_out` in the namespace keeps what each cell printed: `_out[N]` has `stdout`,
`stderr`, `result` (the trailing expression's `repr`) and `error` (the
traceback) as text, `status` (`waiting`, `running`, `ok`, `error`), and
`dropped` (the characters each part lost to its cap). The record is keyed by
cell number, never by request id: writes of tasks a cell started keep landing
in its `_out[N]` after it finished, even when a later request reuses its id.
Each part keeps its first three quarters and last quarter of 4 Mi characters;
the oldest finished cells leave past 200 cells or 32 Mi characters in all, so
the kept numbers can have gaps. Caps count characters, and a character takes
one to four bytes. `_out[-1]` (and `_out.get(-1)`) is the newest kept cell
other than the one asking. `_out` is the kernel's name: it is bound again
before every cell, so a cell that deleted or rebound it gets it back. It is
never snapshotted (a saved reference to it revives as the live record), so it
starts empty in every kernel process.

## Interrupt

`{"type":"interrupt"}` raises `KeyboardInterrupt` in the running cell. Without
an `id` the interrupt applies to the newest running request, or — when none is
running yet — to the next queued one; with an `id` it applies to that request
only, whichever cell is running beside it.
An interrupt that arrives before its request starts executing is parked and
delivered the moment the request becomes active, so `execute` + `interrupt`
written back-to-back still interrupts the cell. A request stays
interrupt-targetable until its `done` event is emitted: this covers the
post-run trailing-expression `repr` and output drain. Interrupts for finished
or unknown requests are dropped.

Delivery: the reader thread sends SIGINT to the main thread (also the loop
thread); the handler asks asyncio which task's step the signal interrupted,
and which cell that code belongs to: a task belongs to the cell whose code
created it, whatever context it runs in (`context=contextvars.Context()`
included), and so do descendants. A scheduled callback belongs to the cell
that scheduled it, not to the cell that defined the function or supplied the
context. This identity also tags writes, display events and `_out[-1]`.
After acknowledgement, the host gives a cleanup 10 s on a responsive loop.
5 s of continuous blocking by the target's own code counts with or without
acknowledgement: on Windows the interrupt lands only once a blocking call
returns, and native code may never let it in. Time waiting behind unrelated
code does not count. Native code that holds the GIL freezes the runtime's
threads too: `cells` gets no answer, and the host reports the kernel as
unresponsive instead of guessing. Each interrupt
request is delivered once: a later SIGINT, sent to stop another cell, never
cancels again a cell already handling its own interrupt (a `finally` that
awaits its cleanup); only a new interrupt request for that cell does.
On Windows (no `signal.pthread_kill`) `_thread.interrupt_main` trips the same
handler, which breaks pure-Python synchronous loops; a blocking call such as
`time.sleep` breaks only once it returns (the host restarts the kernel after
5 s of such blocking by the stopped cell). The runtime unblocks SIGINT at
startup (a host can leak a blocked mask through fork and exec), and blocks it
on the main thread while it writes a protocol frame, so an interrupt never
tears a frame: it lands once the frame is out.

- The active cell's own task is mid-step (sync bytecode such as a `time.sleep`
  loop, or a blocking syscall such as `selectors.select()` woken by EINTR):
  the handler raises `KeyboardInterrupt` directly and it propagates out of the
  cell task.
- A task or loop callback the targeted cell started is mid-step: the handler
  raises `KeyboardInterrupt` into it (it dies with it) and cancels the cell.
- The loop is idle in `select()` (the cell is suspended at an `await`) or a
  different task — another cell, a task another running cell started, or the
  runtime itself — is mid-step: raising there would land in the wrong
  context, so the handler cancels the targeted cell task and the runtime
  reports the cancellation as a `KeyboardInterrupt`. Code of another running
  cell never gets the exception: the cancel takes effect once that code
  reaches an `await`, and `cells` tells the host meanwhile who holds the loop
  (`loop`) and that the cancel is still pending (`cancel_pending`). Only a
  task no running cell owns (one a finished cell left behind) blocked in
  synchronous code gets the `KeyboardInterrupt` too, to unblock the loop and
  let the cancel take effect. Limitation: the interrupt lands at the await point as a
  cancellation, so user code catching `KeyboardInterrupt` around an `await`
  does not intercept it. Cancelling a cell cancels what it awaits, as asyncio
  does: a task another cell also awaits is cancelled for both (wrap it in
  `asyncio.shield` to keep it).

Both paths end with an `error` event (`ename` `KeyboardInterrupt`) and
`done` with `status:"error"`; the runtime keeps serving. When nothing is
running or queued, SIGINT and interrupt requests are ignored.

## Display bridge

`from rlm.repl import emit` inside a cell (or any user thread) ships a
`display` event. `emit(data)` takes one non-empty dict keyed by MIME type
strings; the dict is forwarded verbatim as the event's `data`.

## Host bridge

`await rlm.repl.host_request(data)` ships a `host_request` event with a
runtime-minted id and awaits the matching `host_reply`, returning its `data`
dict verbatim. Replies are routed on the reader thread like `interrupt` —
never through the request queue, since the awaiting cell is itself the
in-flight execute. Replies for unknown ids, or for a request whose awaiting
cell was cancelled, are dropped. `rlm.repl.is_active()` reports whether the
process is serving the protocol (importing the module does not count).

## Snapshot / restore

`snapshot` serializes the user namespace with `dill` (recurse mode), one name
at a time: `_`-prefixed names and
`{rlm, mcp, bash, asyncio, In, Out, get_ipython, exit, quit, open}` are always
skipped; a name whose pickle exceeds `max_variable_bytes` or would push the
total over `max_bytes` is skipped and reported. With `prune_oversized`, only
names exceeding the per-variable cap (`max_variable_bytes`) are also deleted
from the namespace and listed in `pruned`; names skipped for the aggregate
`max_bytes` cap are reported in `skipped` but kept in the namespace. The
payload is written atomically (tmp file + `os.replace`) and a JSON manifest
(`version`, `savedNames`, `skipped`, `pruned`, `bytes`, `pythonVersion`,
`timestamp`) is written to `manifest_path`. A manifest write failure fails the
snapshot (and nothing is pruned).

`restore` loads the payload and revives each name independently; a missing
file yields an ok empty restore with `reason:"snapshot not found"`, a corrupt
file fails with a `reason`, and per-name failures are listed in `failed`.
The payload also carries the cell counter as a record named
`_unharnessed_cell_counter`, when it fits under both `max_variable_bytes` and
`max_bytes`; it is never listed in `saved` and never restored as a name. A
counter record over the per-variable cap (written by an older runtime) is
skipped unread: only the numbering continuity goes. A `restore` while a cell
is running fails with a `reason`: the cell would resume on a namespace
swapped under it.
A restore never opens a file: a saved file handle (open or closed) revives as
a closed placeholder keeping its `name` and `mode`, and one saved as a raw fd
number (a pipe or a socket) fails its name. A `dill` without the file-handle
rebuilder the restore hooks fails the restore with a `reason` instead. Locks revive released, and
functions defined in cells revive onto the live namespace.
Names `In`, `Out`, and `get_ipython` in a payload are never restored. `dill` is imported lazily; when unavailable, snapshot and restore
fail with `status:"error"` and a `reason`.

`list_names` replies with `done` carrying `names`: the sorted user-defined
top-level names under the same filter the snapshot applies.

## Shutdown

`shutdown` (or stdin EOF) cancels the MCP status lane, gives running cells
0.5 s to finish before cancelling them (each reports its error and `done`),
kills live `rlm.bash` child process groups, replies `done` (when the request
carried an id), stops the loop, and exits 0. The runtime also exits when its
owner process does (`UNHARNESSED_KERNEL_OWNER_PID`, else the parent): it waits
on the OS exit notification (kqueue, pidfd, a Windows process handle).
