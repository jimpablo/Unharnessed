"""Load on-disk recordings into the model's context, for a model that hears.

The host keeps recordings by their length: it is what they cost a request,
whatever their encoding. So a file is read far enough to know its format and
how long it plays, from its bytes rather than its name. A file whose length
cannot be read is refused here: the provider would refuse it too, and with it
every later request of the session.
"""

from __future__ import annotations

import base64
import struct
from collections.abc import Iterator
from pathlib import Path

_ATTACHMENT_DISPLAY_MIME = "application/vnd.unharnessed.attachment+json"

# The host drops an attachment past 10,000,000 base64 characters
# (MAX_ATTACHMENT_DATA_CHARS in kernel/shared.rs).
_MAX_FILE_BYTES = 7_500_000
# What the provider takes: 20 minutes per recording, 23 per request.
_MAX_RECORDING_MS = 20 * 60 * 1000
_MAX_CALL_MS = 23 * 60 * 1000

_CONVERT = "ffmpeg -i <file> -vn -ac 1 -b:a 48k out.mp3"

# MPEG Layer III, by version bits: 0 is MPEG-2.5, 2 MPEG-2, 3 MPEG-1.
_MP3_RATES = {0: (11025, 12000, 8000), 2: (22050, 24000, 16000), 3: (44100, 48000, 32000)}
_MP3_KBPS_1 = (0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320)
_MP3_KBPS_2 = (0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160)


def _wav_seconds(data: bytes) -> float:
    at, bytes_per_second = 12, 0
    while at + 8 <= len(data):
        name, size = struct.unpack_from("<4sI", data, at)
        at += 8
        if name == b"fmt " and at + 16 <= len(data):
            bytes_per_second = struct.unpack_from("<I", data, at + 8)[0]
        elif name == b"data":
            # A streamed file declares no real size: count the bytes there are.
            return min(size, len(data) - at) / bytes_per_second if bytes_per_second else 0
        at += size + size % 2
    return 0


def _mp3_frame(data: bytes, at: int) -> tuple[int, float] | None:
    """The length in bytes and in seconds of the Layer III frame at `at`."""
    if at + 4 > len(data) or data[at] != 0xFF or data[at + 1] & 0xE6 != 0xE2:
        return None
    version = data[at + 1] >> 3 & 3
    kbps, rate = data[at + 2] >> 4, data[at + 2] >> 2 & 3
    if version == 1 or kbps in (0, 15) or rate == 3:
        return None
    hertz = _MP3_RATES[version][rate]
    samples, table = (1152, _MP3_KBPS_1) if version == 3 else (576, _MP3_KBPS_2)
    size = samples // 8 * table[kbps] * 1000 // hertz + (data[at + 2] >> 1 & 1)
    return size, samples / hertz


def _mp3_seconds(data: bytes) -> float:
    at, seconds, frames = 0, 0.0, 0
    if data[:3] == b"ID3" and len(data) > 10:
        a, b, c, d = data[6:10]
        at = 10 + (a << 21 | b << 14 | c << 7 | d) + (10 if data[5] & 0x10 else 0)
    while at < len(data):
        frame = _mp3_frame(data, at)
        # Bytes that merely look like a frame are not followed by another one.
        if frame and (at + frame[0] >= len(data) or frames or _mp3_frame(data, at + frame[0])):
            at += frame[0]
            seconds += frame[1]
            frames += 1
            continue
        at = data.find(b"\xff", at + 1)
        if at < 0:
            break
    return seconds if frames > 1 else 0


def _ogg_seconds(data: bytes) -> float:
    at, stream, rate, skipped, last = 0, None, 0, 0, 0
    while at + 27 <= len(data) and data[at : at + 4] == b"OggS":
        granule, serial = struct.unpack_from("<qI", data, at + 6)
        body = at + 27 + data[at + 26]
        head = data[body : body + 19]
        if stream is None and head[:8] == b"OpusHead" and len(head) == 19:
            stream, rate, skipped = serial, 48000, struct.unpack_from("<H", head, 10)[0]
        elif stream is None and head[:7] == b"\x01vorbis" and len(head) >= 16:
            stream, rate = serial, struct.unpack_from("<I", head, 12)[0]
        elif serial == stream and granule > 0:
            last = granule
        at = body + sum(data[at + 27 : body])
    return max(0, last - skipped) / rate if rate else 0


def _mp4_boxes(data: bytes, at: int, end: int) -> Iterator[tuple[bytes, int, int]]:
    while at + 8 <= end:
        size, name = struct.unpack_from(">I4s", data, at)
        body = at + 8
        if size == 1 and at + 16 <= end:
            size, body = struct.unpack_from(">Q", data, at + 8)[0], at + 16
        stop = min(end, at + size) if size else end
        if stop < body:
            return
        yield name, body, stop
        at = stop


def _mp4_seconds(data: bytes) -> float:
    longest = 0.0

    def walk(at: int, end: int) -> None:
        nonlocal longest
        scale = length = 0
        for name, body, stop in _mp4_boxes(data, at, end):
            if name in (b"moov", b"trak", b"mdia"):
                walk(body, stop)
            elif name == b"mdhd":
                fields = (">IQ", 20) if data[body] == 1 else (">II", 12)
                scale, length = struct.unpack_from(fields[0], data, body + fields[1])
            elif name == b"hdlr":
                kind = data[body + 8 : body + 12]
                if kind == b"vide":
                    raise ValueError("is a video; extract its sound first")
                if kind == b"soun" and scale:
                    longest = max(longest, length / scale)

    walk(0, len(data))
    return longest


def _probe(data: bytes) -> tuple[str, float]:
    """The mime type of a recording and how many seconds it plays."""
    if data[:4] == b"RIFF" and data[8:12] == b"WAVE":
        return "audio/wav", _wav_seconds(data)
    if data[:4] == b"OggS":
        return "audio/ogg", _ogg_seconds(data)
    if data[4:8] == b"ftyp":
        return "audio/mp4", _mp4_seconds(data)
    if data[:3] == b"ID3" or _mp3_frame(data, 0):
        return "audio/mpeg", _mp3_seconds(data)
    raise ValueError("is not a WAV, MP3, M4A or OGG recording; convert it first")


def _load(path: str) -> tuple[Path, bytes, str, int]:
    file = Path(path).expanduser()
    if not file.is_file():
        raise FileNotFoundError(f"{path} is not an existing regular file")
    size = file.stat().st_size
    if size > _MAX_FILE_BYTES:
        raise ValueError(
            f"{path} is {size / 1e6:.1f} MB; a recording must be under {_MAX_FILE_BYTES / 1e6} MB. "
            f"Compress it first: {_CONVERT}"
        )
    data = file.read_bytes()
    try:
        mime, seconds = _probe(data)
        if not seconds:
            raise ValueError("has no sound whose length can be read; convert it first")
    except (struct.error, IndexError):
        raise ValueError(f"{path} is damaged; convert it first: {_CONVERT}") from None
    except ValueError as error:
        raise ValueError(f"{path} {error}: {_CONVERT}") from None
    duration_ms = max(1, round(seconds * 1000))
    if duration_ms > _MAX_RECORDING_MS:
        raise ValueError(
            f"{path} plays for {_clock(duration_ms)}; a recording can last 20 minutes at most. "
            "Cut it first: ffmpeg -ss <start> -t 1200 -i <file> -vn -ac 1 -b:a 48k part.mp3"
        )
    return file, data, mime, duration_ms


def _clock(ms: int) -> str:
    seconds = round(ms / 1000)
    return f"{seconds // 60}:{seconds % 60:02}"


async def attach_audio(*paths: str) -> str:
    """Load one or more recordings into the model's context, for it to hear.

    The sound itself is sent, not a transcript: speech, tone, music, noises.
    To measure samples instead, open the file in the kernel.

    Args:
        *paths: WAV, MP3, M4A or OGG (Vorbis, Opus) files, 7.5 MB and 20
            minutes each at most. A request holds 23 minutes of audio: past
            that, the oldest recordings of the conversation are left out.

    Returns:
        The recordings loaded, in the order the model hears them, with how
        long each plays.

    Raises:
        FileNotFoundError: If a path is not an existing regular file.
        ValueError: If a file is not such a recording, or is over a limit;
            nothing is loaded then.
        RuntimeError: If the current model cannot hear.
    """
    if not paths:
        raise ValueError("attach_audio requires at least one path")

    from . import emit, host_request

    info = await host_request("model.info")
    if "audio" not in info.get("input", []):
        raise RuntimeError(
            f"{info.get('id') or 'The current model'} cannot hear audio. "
            "Tell the user to switch to GPT-6.3 Astra to load recordings into context."
        )

    # Every file is read before any is sent: a bad one never leaves a part of
    # them in the context.
    loaded = [_load(path) for path in paths]
    total_ms = sum(duration_ms for *_, duration_ms in loaded)
    if total_ms > _MAX_CALL_MS:
        raise ValueError(
            f"These recordings play for {_clock(total_ms)} together; a request holds 23 minutes at most. "
            "Load fewer of them at once."
        )
    names = [f"{path} ({_clock(duration_ms)})" for path, (*_, duration_ms) in zip(paths, loaded)]
    for name, (file, data, mime, duration_ms) in zip(names, loaded):
        emit(
            {
                _ATTACHMENT_DISPLAY_MIME: {
                    "mime_type": mime,
                    "data": base64.b64encode(data).decode("ascii"),
                    "path": str(file),
                    "duration_ms": duration_ms,
                },
                "text/plain": f"Loaded recording into context: {name}",
            }
        )
    return f"Loaded {len(loaded)} recording(s) into context: {', '.join(names)}"
