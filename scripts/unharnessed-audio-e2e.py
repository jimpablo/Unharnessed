#!/usr/bin/env python3
"""End-to-end checks of `attach_audio` on the real binary and a real kernel:
the recordings GPT-6.3 Astra loads reach the Responses API as `input_audio`
(in a tool output, and in the report of a cell that ended in the background),
on the API key and the ChatGPT subscription; no other model is told of it,
can call it, or receives a recording of a resumed session; a file the
provider would refuse is refused first; a request holds 23 minutes of audio.

usage: scripts/unharnessed-audio-e2e.py <out-dir>
       scripts/unharnessed-audio-e2e.py <out-dir> --live

The model is a stand-in on 127.0.0.1 that answers as the Responses API does.
Each scenario writes <out-dir>/<name>.out: the command, then every line the
binary printed; the requests the stand-in received go to
<out-dir>/<name>.requests.json (recordings shortened). `--live` runs one turn
on the real GPT-6.3 Astra instead, with the ChatGPT subscription saved in
~/.unharnessed, and checks the words it heard. UNHARNESSED_BIN picks the
binary (default target/debug/unharnessed). Needs ffmpeg (`--live`: and
macOS's `say`). Exits non-zero when a check fails.

How reading a recording's length can fail, each a file below: a WAV of
undeclared size (streamed) or with chunks before its sound; an MP3 behind a
cover, variable without a Xing header, or MPEG-2; AAC frames, whose sync looks
like MP3's; an M4A whose index comes last, that is a video, or in fragments
(its index says no length); Opus's 48 kHz clock and Vorbis's own; an extension
that lies; an empty, cut, missing, too long or too big file.
"""
import base64
import json
import os
import re
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = os.environ.get("UNHARNESSED_BIN", str(ROOT / "target/debug/unharnessed"))
OUT = Path(sys.argv[1]).resolve()
LIVE = "--live" in sys.argv[2:]
WORK = OUT / "work"
WORK.mkdir(parents=True, exist_ok=True)
# A throwaway HOME and agent dir: the stand-in is the only model the session
# can reach. The uv cache stays the real one.
HOME = OUT / "home"
AGENT = HOME / ".unharnessed"
AGENT.mkdir(parents=True, exist_ok=True)
BASE_ENV = {key: value for key, value in os.environ.items()
            if not key.startswith(("UNHARNESSED_", "UH_", "OPENAI_", "VIRTUAL_ENV", "PYTHON"))}
BASE_ENV.update(UNHARNESSED_PACKAGE_DIR=os.environ.get("UNHARNESSED_PACKAGE_DIR", str(ROOT)),
                UNHARNESSED_KERNEL_VENV=str(OUT / "kernel-venv"), DO_NOT_TRACK="1")
ENV = dict(BASE_ENV, HOME=str(HOME), UNHARNESSED_CODING_AGENT_DIR=str(AGENT), UNHARNESSED_OFFLINE="1",
           UV_CACHE_DIR=os.environ.get("UV_CACHE_DIR", str(Path.home() / ".cache/uv")))
FAILED = []
ASTRA, DEAF = "gpt-6.3-astra", "gpt-6.2-astra"


def check(name, ok, detail=""):
    print(("PASS  " if ok else "FAIL  ") + name + ("" if ok else f" ({str(detail)[:1500]})"), flush=True)
    if not ok:
        FAILED.append(name)


def ffmpeg(*args):
    subprocess.run(["ffmpeg", "-v", "error", "-y", *map(str, args)], cwd=WORK, check=True)


def finish():
    print(f"{len(FAILED)} failed" if FAILED else "all passed")
    sys.exit(1 if FAILED else 0)


if LIVE:
    subprocess.run(["say", "-o", "speech.aiff", "The secret word is pineapple."], cwd=WORK, check=True)
    ffmpeg("-i", "speech.aiff", "-ac", 1, "-ar", 24000, "a.wav")
    ffmpeg("-f", "lavfi", "-i", "sine=f=300:d=1", "-f", "lavfi", "-i", "sine=f=1200:d=1",
           "-filter_complex", "[0][1]concat=n=2:v=0:a=1", "b.mp3")
    args = [BIN, "--mode", "json", "--no-session", "--provider", "openai-codex", "--model", ASTRA, "--thinking", "low",
            "Call attach_audio once with a.wav and b.mp3, and use no other tool: only listen. Then answer in two "
            "lines: the exact words spoken in a.wav; whether the pitch goes up or down in b.mp3."]
    done = subprocess.run(args, cwd=WORK, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=BASE_ENV,
                          timeout=600)
    (OUT / "live.out").write_text(f"$ {' '.join(args)}\n{done.stdout}")
    ends = [json.loads(line)["message"] for line in done.stdout.splitlines() if '"type":"message_end"' in
            line.replace(" ", "")]
    said = [m for m in ends if m["role"] == "assistant"][-1]
    answer = " ".join(block.get("text", "") for block in said["content"])
    print(f"INFO  Astra answered: {answer or said.get('errorMessage')}")
    check("Astra hears the words of a WAV", "pineapple" in answer.lower(), answer or said.get("errorMessage"))
    check("Astra hears the pitch of an MP3 go up", re.search(r"\bup|ris|higher", answer.lower()) is not None, answer)
    finish()


def sse(answer, number):
    """One Responses API stream: a tool call or a text."""
    if "code" in answer:
        arguments = json.dumps({key: value for key, value in answer.items()})
        item = {"type": "function_call", "id": f"fc_{number}", "call_id": f"call_{number}", "name": "ipython",
                "arguments": arguments, "status": "completed"}
        opened = dict(item, arguments="", status="in_progress")
        deltas = [{"type": "response.function_call_arguments.delta", "item_id": item["id"], "output_index": 0,
                   "delta": arguments},
                  {"type": "response.function_call_arguments.done", "item_id": item["id"], "output_index": 0,
                   "arguments": arguments}]
    else:
        part = {"type": "output_text", "text": answer["text"], "annotations": []}
        item = {"type": "message", "id": f"msg_{number}", "role": "assistant", "status": "completed",
                "content": [part]}
        opened = dict(item, content=[], status="in_progress")
        deltas = [{"type": "response.content_part.added", "item_id": item["id"], "output_index": 0,
                   "content_index": 0, "part": dict(part, text="")},
                  {"type": "response.output_text.delta", "item_id": item["id"], "output_index": 0,
                   "content_index": 0, "delta": answer["text"]}]
    response = {"id": f"resp_{number}", "object": "response", "status": "completed", "output": [item],
                "usage": {"input_tokens": 100, "output_tokens": 10, "total_tokens": 110,
                          "input_tokens_details": {"cached_tokens": 0}}}
    events = [{"type": "response.created", "response": {"id": response["id"], "status": "in_progress"}},
              {"type": "response.output_item.added", "output_index": 0, "item": opened}, *deltas,
              {"type": "response.output_item.done", "output_index": 0, "item": item},
              {"type": "response.completed", "response": response}]
    return "".join(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n" for event in events).encode()


class StandIn:
    """Answers each POST with the next scripted answer; refuses a WebSocket,
    so the subscription's provider falls back to plain requests."""

    def __init__(self):
        self.answers, self.requests, self.number = [], [], 0
        stand_in = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_error(404)

            def do_POST(self):
                raw = self.rfile.read(int(self.headers["Content-Length"]))
                stand_in.requests.append(json.loads(raw))
                stand_in.number += 1
                answer = stand_in.answers.pop(0) if stand_in.answers else {"text": "spare"}
                payload = sse(answer, stand_in.number)
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *args):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.base_url = f"http://127.0.0.1:{self.server.server_address[1]}"


STAND_IN = StandIn()


def model(model_id):
    return {"id": model_id, "name": model_id, "reasoning": True, "input": ["text", "image"], "contextWindow": 272000,
            "maxTokens": 128000, "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}}


def token():
    """An access token shaped like the subscription's: its account id is read."""
    def part(value):
        return base64.urlsafe_b64encode(json.dumps(value).encode()).decode().rstrip("=")
    claims = {"https://api.openai.com/auth": {"chatgpt_account_id": "acct-e2e"}, "exp": 4102444800}
    return f"{part({'alg': 'none'})}.{part(claims)}.e2e"


MODELS = [model(ASTRA), model(DEAF)]
(AGENT / "models.json").write_text(json.dumps({"providers": {
    "openai": {"baseUrl": f"{STAND_IN.base_url}/v1", "api": "openai-responses", "apiKey": "sk-e2e",
               "models": MODELS},
    "openai-codex": {"baseUrl": STAND_IN.base_url, "api": "openai-codex-responses", "apiKey": token(),
                     "models": MODELS}}}))


def run(name, answers, provider="openai", model_id=ASTRA, session=("--no-session",), prompt="go"):
    """One turn against the stand-in: its requests, each as (instructions
    and system text, input items)."""
    STAND_IN.answers, STAND_IN.requests = list(answers), []
    args = [BIN, "--mode", "json", *session, "--provider", provider, "--model", model_id, prompt]
    done = subprocess.run(args, cwd=WORK, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=ENV,
                          timeout=300)

    def short(value):
        return re.sub(r"[A-Za-z0-9+/=]{400,}", lambda found: f"<{len(found[0])} base64 chars>", value)
    (OUT / f"{name}.out").write_text(short(f"$ {' '.join(args)}\n{done.stdout}\nexit {done.returncode}\n"))
    (OUT / f"{name}.requests.json").write_text(short(json.dumps(STAND_IN.requests, indent=1)))
    requests = []
    for body in STAND_IN.requests:
        system = [body.get("instructions") or ""]
        system += [str(item["content"]) for item in body["input"] if item.get("role") in ("developer", "system")]
        requests.append(("\n".join(system), body["input"]))
    return requests


def outputs(items):
    """The tool outputs of a request, each as a list of parts."""
    found = [item["output"] for item in items if item.get("type") == "function_call_output"]
    return [[{"type": "input_text", "text": output}] if isinstance(output, str) else output for output in found]


def texts(parts):
    return "\n".join(part["text"] for part in parts if part["type"] == "input_text")


def audio(parts):
    """The recordings among parts, as (mime type, bytes)."""
    found = []
    for part in parts:
        if part["type"] == "input_audio":
            head, data = part["audio_url"].split(",", 1)
            found.append((head.removeprefix("data:").removesuffix(";base64"), base64.b64decode(data)))
    return found


def attach(*names):
    return {"code": f"print(await attach_audio({', '.join(map(repr, names))}))"}


# The recordings: 3 s of a tone, in each format and each shape that is hard to read.
TONE = ("-f", "lavfi", "-i", "sine=f=440:d=3")
GOOD = {"tone.wav": "audio/wav", "chunks.wav": "audio/wav", "streamed.wav": "audio/wav", "tone.mp3": "audio/mpeg",
        "cover.mp3": "audio/mpeg", "vbr.mp3": "audio/mpeg", "mpeg2.mp3": "audio/mpeg", "tone.m4a": "audio/mp4",
        "opus.ogg": "audio/ogg", "vorbis.ogg": "audio/ogg", "lies.txt": "audio/mpeg"}
ffmpeg("-f", "lavfi", "-i", "color=red:s=900x900", "-frames:v", 1, "cover.png")
ffmpeg(*TONE, "tone.wav")
ffmpeg(*TONE, "-metadata", "title=odd", "-ac", 2, "-c:a", "pcm_s24le", "chunks.wav")
(WORK / "streamed.wav").write_bytes(subprocess.run(
    ["ffmpeg", "-v", "error", *TONE, "-f", "wav", "-"], stdout=subprocess.PIPE, check=True).stdout)
ffmpeg(*TONE, "tone.mp3")
ffmpeg(*TONE, "-i", "cover.png", "-map", 0, "-map", 1, "-c:v", "copy", "-write_id3v1", 1, "cover.mp3")
ffmpeg(*TONE, "-q:a", 5, "-write_xing", 0, "vbr.mp3")
ffmpeg(*TONE, "-ar", 16000, "mpeg2.mp3")
ffmpeg(*TONE, "-c:a", "aac", "tone.m4a")
ffmpeg(*TONE, "-c:a", "libopus", "opus.ogg")
ffmpeg(*TONE, "-ac", 2, "-strict", -2, "-c:a", "vorbis", "vorbis.ogg")
(WORK / "lies.txt").write_bytes((WORK / "tone.mp3").read_bytes())
SENT = [(mime, (WORK / name).read_bytes()) for name, mime in GOOD.items()]

# 1. Astra loads one recording of each kind: the bytes sent are the files',
# after a text that names them in that order.
for provider in ("openai", "openai-codex"):
    requests = run(f"every_format_{provider}", [attach(*GOOD), {"text": "heard"}], provider)
    system, items = requests[0] if requests else ("", [])
    check(f"{provider}: Astra is told of attach_audio", "attach_audio" in system, system[-600:])
    parts = (outputs(requests[1][1]) or [[]])[0] if len(requests) == 2 else []
    check(f"{provider}: each recording reaches the API whole, in order", audio(parts) == SENT,
          [(mime, len(data)) for mime, data in audio(parts)] or texts(parts))
    lengths = re.findall(r"(\S+) \((\d+:\d\d)\)", texts(parts))
    check(f"{provider}: the text names each with its length", lengths == [(name, "0:03") for name in GOOD],
          texts(parts))

# 2. Another model is not told of it, and cannot call it.
requests = run("another_model", [attach("tone.wav"), {"text": "ok"}], model_id=DEAF)
check("another model is not told of attach_audio", requests and "attach_audio" not in requests[0][0])
parts = (outputs(requests[1][1]) or [[]])[0] if len(requests) == 2 else []
check("another model's call is refused, and says which model hears",
      f"{DEAF} cannot hear audio" in texts(parts) and "GPT-6.3 Astra" in texts(parts) and not audio(parts),
      texts(parts))

# 3. The session goes on with another model, then with Astra again: the
# recording leaves the requests of the first and comes back in the second's.
saved = ("--session-dir", str(OUT / "sessions"))
for old in (OUT / "sessions").glob("**/*.jsonl"):
    old.unlink()
run("switch_1_astra", [attach("tone.mp3"), {"text": "heard"}], session=saved)
requests = run("switch_2_another", [{"text": "ok"}], model_id=DEAF, session=(*saved, "--continue"))
parts = (outputs(requests[0][1]) or [[]])[0] if requests else []
check("a resumed session sends no recording to another model",
      not audio(parts) and "(audio omitted: model does not support audio)" in texts(parts), texts(parts))
requests = run("switch_3_astra", [{"text": "ok"}], session=(*saved, "--continue"))
parts = (outputs(requests[0][1]) or [[]])[0] if requests else []
check("back on Astra, the recording is there again",
      audio(parts) == [("audio/mpeg", (WORK / "tone.mp3").read_bytes())], texts(parts))

# 4. A cell that ends in the background brings its recording in its report.
requests = run("background", [
    dict(code="import asyncio\nawait asyncio.sleep(3)\nprint(await attach_audio('tone.wav'))", timeout=1),
    {"text": "waiting"}, {"text": "heard"}])
last = requests[-1][1] if requests else []
users = [item["content"] for item in last if item.get("role") == "user" and isinstance(item["content"], list)]
report = users[-1] if users else []
check("a background cell's recording comes with its report",
      audio(report) == SENT[:1] and "its recording follows" in texts(report), texts(report))

# 5. What the provider would refuse is refused before, with the way out; a
# good file beside a bad one is not loaded alone.
ffmpeg(*TONE, "-c:a", "aac", "frames.aac")
ffmpeg(*TONE, "-c:a", "aac", "-movflags", "frag_keyframe+empty_moov", "fragments.m4a")
ffmpeg("-f", "lavfi", "-i", "testsrc=d=3:s=64x64", *TONE, "-c:a", "aac", "video.mp4")
ffmpeg(*TONE, "-c:a", "libopus", "tone.webm")
ffmpeg("-f", "lavfi", "-i", "anullsrc=r=8000:cl=mono", "-t", 1201, "-b:a", "8k", "long.mp3")
ffmpeg("-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo", "-t", 40, "big.wav")
(WORK / "empty.wav").write_bytes(b"")
(WORK / "cut.m4a").write_bytes((WORK / "tone.m4a").read_bytes()[:5000])
BAD = {"frames.aac": "is not a WAV, MP3, M4A or OGG", "fragments.m4a": "convert it first", "video.mp4": "is a video",
       "tone.webm": "is not a WAV, MP3, M4A or OGG", "long.mp3": "20 minutes at most", "big.wav": "must be under 7.5 MB",
       "empty.wav": "is not a WAV, MP3, M4A or OGG", "cut.m4a": "convert it first", "cover.png": "is not a WAV",
       "nowhere.wav": "is not an existing regular file"}
code = "\n".join(["for name in " + repr(list(BAD)) + ":", "    try:",
                  "        print(await attach_audio('tone.wav', name))", "    except Exception as error:",
                  "        print('REFUSED', name, '|', error)"])
requests = run("refused", [{"code": code}, {"text": "ok"}])
parts = (outputs(requests[1][1]) or [[]])[0] if len(requests) == 2 else []
said = {line.split()[1]: line for line in texts(parts).splitlines() if line.startswith("REFUSED ")}
for name, why in BAD.items():
    check(f"{name} is refused", why in said.get(name, ""), said.get(name) or texts(parts))
check("nothing is loaded beside a refused file", len(said) == len(BAD) and not audio(parts), len(audio(parts)))

# 6. A request holds 23 minutes of audio: the older recordings leave it.
for name in ("first", "second"):
    ffmpeg("-f", "lavfi", "-i", "anullsrc=r=8000:cl=mono", "-t", 720, "-b:a", "8k", "-metadata", f"title={name}",
           f"{name}.mp3")
requests = run("budget", [attach("first.mp3"), attach("second.mp3"), {"text": "ok"}])
found = outputs(requests[2][1]) if len(requests) == 3 else [[], []]
check("past 23 minutes, the oldest recording gives way to a note",
      not audio(found[0]) and "attach it again to hear it" in texts(found[0])
      and audio(found[1]) == [("audio/mpeg", (WORK / "second.mp3").read_bytes())], [texts(p) for p in found])
requests = run("budget_one_call", [attach("first.mp3", "second.mp3"), {"text": "ok"}])
parts = (outputs(requests[1][1]) or [[]])[0] if len(requests) == 2 else []
check("one call past 23 minutes is refused", "23 minutes at most" in texts(parts) and not audio(parts), texts(parts))

finish()
