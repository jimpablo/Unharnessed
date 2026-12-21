"""The kernel's record of what each cell printed.

A tool result shows a long output only in part; the text stays here, in the
kernel, so the model can read any part of it again (``_out[N].stdout``)
instead of re-running the cell or keeping the whole text in its context.

Bounded, and honest about it: each part of a cell (stdout, stderr, the
result repr, the error traceback) keeps its head and its tail past a
per-part cap and counts the characters it dropped from the middle
(``_out[N].dropped``), and the oldest finished cells leave once the record
grows past its total cap. Caps count characters, not bytes: a character
takes one to four bytes in memory.

Cells are keyed by their number (the N of ``<cell-N>``), which a kernel
never hands out twice: output a task writes after its cell ended still goes
to that cell, even when a later request reuses the cell's request id.
"""

from __future__ import annotations

import threading
from collections import OrderedDict, deque
from collections.abc import Callable, Iterator
from typing import Any

# Per part of one cell: the head keeps three quarters, the tail the rest.
STREAM_CAP = 4 * 1024 * 1024
# Across every kept cell, and how many cells at most.
TOTAL_CAP = 32 * 1024 * 1024
MAX_CELLS = 200
# Small writes join their neighbours up to this size: a cell printing one
# character at a time keeps a few long strings, not millions of short ones.
_FRAGMENT_CHARS = 4096


def _push(fragments: list[str] | deque[str], text: str) -> None:
    if fragments and len(text) < _FRAGMENT_CHARS and len(fragments[-1]) < _FRAGMENT_CHARS:
        fragments[-1] += text
    else:
        fragments.append(text)


class _BoundedText:
    """Text that keeps its first and last characters past `cap`, counting
    the dropped middle. Callers hold the record's lock."""

    __slots__ = ("_cap", "_head", "_head_len", "_tail", "_tail_len", "dropped")

    def __init__(self, cap: int, text: str = "") -> None:
        self._cap = cap
        self._head: list[str] = []
        self._head_len = 0
        self._tail: deque[str] = deque()
        self._tail_len = 0
        self.dropped = 0
        if text:
            self.append(text)

    def __len__(self) -> int:
        """Characters kept."""
        return self._head_len + self._tail_len

    def append(self, text: str) -> None:
        head_cap = self._cap - self._cap // 4
        if self._head_len < head_cap:
            room = head_cap - self._head_len
            _push(self._head, text[:room])
            self._head_len += min(len(text), room)
            text = text[room:]
        if not text:
            return
        tail_cap = self._cap // 4
        if len(text) >= tail_cap:
            self.dropped += self._tail_len + len(text) - tail_cap
            self._tail.clear()
            self._tail_len = 0
            text = text[len(text) - tail_cap :] if tail_cap else ""
            if not text:
                return
        _push(self._tail, text)
        self._tail_len += len(text)
        while self._tail_len > tail_cap:
            excess = self._tail_len - tail_cap
            first = self._tail[0]
            if len(first) <= excess:
                self._tail.popleft()
                self._tail_len -= len(first)
                self.dropped += len(first)
            else:
                self._tail[0] = first[excess:]
                self._tail_len -= excess
                self.dropped += excess

    def text(self) -> str:
        head = "".join(self._head)
        self._head = [head] if head else []
        tail = "".join(self._tail)
        if not self.dropped:
            return head + tail
        return (
            f"{head}\n[... {self.dropped:,} characters dropped: the kernel keeps the first "
            f"{self._cap - self._cap // 4:,} and the last {self._cap // 4:,} characters of one part ...]\n{tail}"
        )


_PARTS = ("stdout", "stderr", "result", "error")


class CellOutput:
    """What cell N printed: `stdout`, `stderr`, the `result` repr of its last
    expression, and the `error` traceback, as text. Tasks the cell started
    keep adding to its streams after it finished. `status` is `waiting`
    (not started yet), `running`, `ok` or `error`; `dropped` maps each part
    that outgrew its cap to the characters it lost."""

    __slots__ = ("_lock", "_parts", "cell", "status")

    def __init__(self, cell: int, lock: threading.Lock, status: str = "running") -> None:
        self.cell = cell
        self.status = status
        self._lock = lock
        self._parts: dict[str, _BoundedText] = {}

    def _text(self, part: str) -> str | None:
        with self._lock:
            bounded = self._parts.get(part)
            return None if bounded is None else bounded.text()

    @property
    def stdout(self) -> str:
        return self._text("stdout") or ""

    @property
    def stderr(self) -> str:
        return self._text("stderr") or ""

    @property
    def result(self) -> str | None:
        return self._text("result")

    @property
    def error(self) -> str | None:
        return self._text("error")

    @property
    def dropped(self) -> dict[str, int]:
        with self._lock:
            return {part: text.dropped for part, text in self._parts.items() if text.dropped}

    def _size(self) -> int:
        return sum(len(text) for text in self._parts.values())

    def __repr__(self) -> str:
        # Never the text itself: echoing the repr must not re-inject it.
        with self._lock:
            sizes = {part: len(text) for part, text in self._parts.items()}
        parts = [f"stdout {sizes.get('stdout', 0):,} chars", f"stderr {sizes.get('stderr', 0):,} chars"]
        for part in ("result", "error"):
            if part in sizes:
                parts.append(f"{part} {sizes[part]:,} chars")
        return f"<cell {self.cell} output ({self.status}): {', '.join(parts)}>"


def _ranges(cells: list[int]) -> str:
    """`[3, 4, 5, 9]` as `3-5, 9`."""
    spans: list[str] = []
    start = previous = None
    for cell in cells:
        if previous is not None and cell == previous + 1:
            previous = cell
            continue
        if start is not None:
            spans.append(str(start) if start == previous else f"{start}-{previous}")
        start = previous = cell
    if start is not None:
        spans.append(str(start) if start == previous else f"{start}-{previous}")
    return ", ".join(spans)


class OutputLog:
    """`_out[N]` is cell N's `CellOutput`, for the latest cells this kernel ran."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        # The number of the cell running the caller's code, if any.
        self.current_cell: Callable[[], int | None] = lambda: None
        self._cells: OrderedDict[int, CellOutput] = OrderedDict()
        self._size = 0

    def begin(self, cell: int, status: str = "running") -> None:
        """Open cell `cell`'s record, or move a waiting one on to `status`."""
        with self._lock:
            entry = self._cells.get(cell)
            if entry is None:
                self._cells[cell] = CellOutput(cell, self._lock, status)
                self._evict()
            elif status != "waiting":
                entry.status = status

    def write(self, cell: int | None, stream: str, text: str) -> None:
        if cell is None or not text:
            return
        with self._lock:
            entry = self._cells.get(cell)
            if entry is None:
                return
            self._size += self._append(entry, stream, text)
            self._evict()

    def finish(self, cell: int, status: str, result: str | None, error: str | None) -> dict[str, int] | None:
        """Settle cell `cell`; returns the characters each part dropped, or
        `None` when the record no longer keeps the cell (its total cap)."""
        with self._lock:
            entry = self._cells.get(cell)
            if entry is None:
                return None
            entry.status = status
            for part, text in (("result", result), ("error", error)):
                old = entry._parts.pop(part, None)
                if old is not None:
                    self._size -= len(old)
                if text is not None:
                    self._size += self._append(entry, part, text)
            losses = {part: text.dropped for part, text in entry._parts.items() if text.dropped}
            self._evict()
            return losses if cell in self._cells else None

    def records(self) -> dict[int, dict[str, int]]:
        """One bounded snapshot for reports awaiting delivery in the host."""
        with self._lock:
            return {
                cell: {part: text.dropped for part, text in entry._parts.items() if text.dropped}
                for cell, entry in self._cells.items()
            }

    def losses(self, cell: int) -> dict[str, int] | None:
        """The characters each part of cell `cell` dropped so far, or `None`
        when the record does not keep the cell."""
        with self._lock:
            entry = self._cells.get(cell)
            if entry is None:
                return None
            return {part: text.dropped for part, text in entry._parts.items() if text.dropped}

    @staticmethod
    def _append(entry: CellOutput, part: str, text: str) -> int:
        bounded = entry._parts.get(part)
        if bounded is None:
            bounded = entry._parts[part] = _BoundedText(STREAM_CAP)
        before = len(bounded)
        bounded.append(text)
        return len(bounded) - before

    def _evict(self) -> None:
        # The oldest finished cell goes first, then the oldest unfinished one;
        # the newest cell stays even alone over the cap.
        while len(self._cells) > 1 and (len(self._cells) > MAX_CELLS or self._size > TOTAL_CAP):
            cells = list(self._cells)[:-1]
            cell = next((c for c in cells if self._cells[c].status not in ("running", "waiting")), cells[0])
            entry = self._cells.pop(cell)
            self._size -= entry._size()

    def _lookup(self, cell: Any) -> CellOutput:
        """Under the lock: cell `cell`'s output; a negative index counts back
        from the newest cell other than the one asking."""
        if isinstance(cell, int) and not isinstance(cell, bool) and cell < 0:
            asking = self.current_cell()
            others = [c for c in self._cells if c != asking]
            if -cell > len(others):
                raise IndexError(f"_out[{cell}]: the kernel keeps {len(others)} other cells")
            return self._cells[others[cell]]
        entry = self._cells.get(cell)
        if entry is not None:
            return entry
        if self._cells:
            raise KeyError(f"no output kept for cell {cell!r}; the kernel keeps cells {_ranges(list(self._cells))}")
        raise KeyError(f"no output kept for cell {cell!r}")

    def __getitem__(self, cell: int) -> CellOutput:
        """Cell `cell`'s output; a negative index counts back from the newest
        cell other than the one asking (`_out[-1]` is the previous cell)."""
        with self._lock:
            return self._lookup(cell)

    def get(self, cell: int, default: CellOutput | None = None) -> CellOutput | None:
        with self._lock:
            try:
                return self._lookup(cell)
            except (KeyError, IndexError):
                return default

    def __contains__(self, cell: object) -> bool:
        with self._lock:
            return cell in self._cells

    def __iter__(self) -> Iterator[int]:
        with self._lock:
            return iter(list(self._cells))

    def __len__(self) -> int:
        with self._lock:
            return len(self._cells)

    def __reduce__(self) -> tuple[Any, tuple[()]]:
        # A function a cell defined may name `_out`: its snapshot keeps a
        # reference to the kernel's record, never a copy of it.
        return (live_log, ())

    def __repr__(self) -> str:
        with self._lock:
            kept = list(self._cells)
        if not kept:
            return "<_out: no cell output kept yet>"
        return (
            f"<_out: output of cells {_ranges(kept)} ({len(kept)} kept); "
            "_out[N] or _out[-1] (the previous cell): .stdout .stderr .result .error .status .dropped>"
        )


# The kernel's one record, `_out` in the cells' namespace.
LOG = OutputLog()


def live_log() -> OutputLog:
    """The kernel's record (what a restored reference to `_out` revives as)."""
    return LOG
