#!/usr/bin/env python3
"""Local PTY probe: application output arrival, not graphical-terminal presentation."""

import argparse
import errno
import fcntl
import hashlib
import http.server
import json
import math
import os
from pathlib import Path
import pty
import re
import select
import signal
import statistics
import struct
import subprocess
import tempfile
import termios
import threading
import time

WIDTH, HEIGHT = 120, 40
BURST_KEYS, BURST_INTERVAL = 30, 0.008
COMPLETION_BURST_KEYS = WIDTH - 20
PACED_KEYS, PACED_GAP = 20, 0.015
WAIT_SECONDS = 20
SYNC_END = b"\x1b[?2026l"
PURGE = b"\x1b[3J"

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--binary", type=Path, default=Path(__file__).resolve().parents[2] / "target/debug/phi")
parser.add_argument("--scenario", choices=["subagents", "history", "streaming"], default="subagents")
parser.add_argument("--mode", choices=["background", "foreground"], default="background")
parser.add_argument("--children", type=int, choices=range(1, 5), default=4)
parser.add_argument("--rows", type=int, default=500)
parser.add_argument("--followup-rows", type=int)
parser.add_argument("--batches", type=int, default=2)
parser.add_argument("--turns", type=int, default=20)
args = parser.parse_args()
args.followup_rows = args.rows if args.followup_rows is None else args.followup_rows
if min(args.rows, args.followup_rows, args.batches, args.turns) < 1:
    parser.error("row, batch and turn counts must be positive")
args.binary = args.binary.resolve(strict=True)
root = Path(tempfile.mkdtemp(prefix="phi-input-benchmark-", dir="/tmp"))
config = root / "config"
for directory in [config / "agents", root / "auth", root / "sessions", root / "tmp"]:
    directory.mkdir(parents=True)


def write_offline_store():
    # Schema-v2 source checksums use ordered descriptor fields and sorted provider maps.
    sources, providers = {}, {}
    protocols = {
        "openai": "openai-responses", "anthropic": "anthropic-messages",
        "google": "gemini-generate-content", "deepseek": "deepseek-chat",
        "openai-codex": "openai-codex-responses", "openrouter": "openai-completions",
    }
    for source, names in [
        ("models.dev", ["openai", "anthropic", "google", "deepseek"]),
        ("openai-codex", ["openai-codex"]), ("openrouter", ["openrouter"]),
    ]:
        models = {}
        for provider in sorted(names):
            models[provider] = {"fixture": {
                "provider": provider, "id": "fixture", "name": "offline fixture",
                "api": protocols[provider], "reasoning": False, "input": ["text"],
                "contextWindow": 10000000, "maxOutputTokens": 16384,
                "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0},
            }}
        encoded = json.dumps(models, separators=(",", ":")).encode()
        sources[source] = {"sha256": hashlib.sha256(encoded).hexdigest()}
        providers.update({name: {"models": value} for name, value in models.items()})
    (config / "models-store.json").write_text(json.dumps({"schemaVersion": 2, "sources": sources, "providers": providers}))


write_offline_store()
history_lines = [f"history line {row}: ordinary retained response content for budget testing.\n" for row in range(args.rows)]
release_children = threading.Event()
release_stream = threading.Event()
counts = {"requests": 0, "completed": 0, "child_started": 0, "child_completed": 0}
provider_errors = []
parent_responses = {}


class Provider(http.server.BaseHTTPRequestHandler):
    def send_delta(self, model, content, finish=None):
        chunk = {"id": "fixture", "object": "chat.completion.chunk", "created": 0, "model": model,
                 "choices": [{"index": 0, "delta": content, "finish_reason": finish}]}
        self.wfile.write(("data: " + json.dumps(chunk) + "\n\n").encode())
        self.wfile.flush()

    def do_POST(self):
        try:
            self.respond()
        except Exception as error:
            provider_errors.append(str(error))

    def respond(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        counts["requests"] += 1
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        model = request["model"]
        if model == "child":
            counts["child_started"] += 1
            row = 0
            while not release_children.is_set():
                self.send_delta(model, {"content": f"child progress line {row}: streaming work continues.\n"})
                row += 1
                release_children.wait(0.02)
            self.send_delta(model, {"content": "child work finished."}, "stop")
            counts["child_completed"] += 1
        elif args.scenario == "streaming":
            emitted = 0
            while emitted < len(history_lines) and not release_stream.is_set():
                self.send_delta(model, {"content": history_lines[emitted]})
                emitted += 1
                release_stream.wait(0.02)
            self.send_delta(model, {"content": "".join(history_lines[emitted:]) + "\n\nprobe-complete-0-1#\n"}, "stop")
        else:
            messages = request["messages"]
            marker = None
            for index, message in enumerate(messages):
                match = re.search(r"launch children batch (\d+)", json.dumps(message.get("content")))
                if message.get("role") == "user" and match:
                    marker = (index, int(match[1]))
            has_calls = marker is not None and any(
                tool.get("function", {}).get("name") == "Agent"
                for message in messages[marker[0]:] for tool in message.get("tool_calls", [])
            )
            if marker is not None and not has_calls:
                calls = [{"index": index, "id": f"delegate-{marker[1]}-{index}", "type": "function",
                          "function": {"name": "Agent", "arguments": json.dumps({
                              "action": "create", "role": "probe", "alias": f"worker-{marker[1]}-{index}",
                              "mode": args.mode, "prompt": f"child work batch {marker[1]} item {index}",
                          })}} for index in range(args.children)]
                self.send_delta(model, {"tool_calls": calls}, "tool_calls")
            else:
                content = "".join(history_lines) if marker is None else "".join(
                    f"history line {row}: ordinary retained response content for budget testing.\n"
                    for row in range(args.followup_rows)
                )
                if marker is not None:
                    batch = marker[1]
                    parent_responses[batch] = parent_responses.get(batch, 0) + 1
                    content += f"\n\nprobe-complete-{batch}-{parent_responses[batch]}#\n"
                self.send_delta(model, {"content": content}, "stop")
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()
        counts["completed"] += 1

    def log_message(self, *_):
        pass


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
threading.Thread(target=server.serve_forever, daemon=True).start()
(config / "models.json").write_text(json.dumps({"providers": {"local": {
    "api": "openai-completions", "baseUrl": f"http://127.0.0.1:{server.server_port}/v1",
    "apiKey": "benchmark-local-only", "models": {"test": {"contextWindow": 10000000}, "child": {"contextWindow": 10000000}},
}}}))
(config / "settings.json").write_text(json.dumps({"memory": {"enabled": False}, "mcp": False, "extensions": [], "hooks": {"enabled": False}}))
(config / "agents/probe.md").write_text("---\nname: probe\ndescription: isolated latency fixture\nmodel: child\ntools: []\n---\nPerform local simulated work.\n")
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", HEIGHT, WIDTH, 0, 0))
environment = {
    "PATH": os.environ.get("PATH", os.defpath), "HOME": str(root), "TERM": "xterm-256color", "NO_COLOR": "1",
    "PHI_OFFLINE": "1", "PHI_CONFIG_DIR": str(config), "PHI_AUTH_DIR": str(root / "auth"),
    "PHI_SESSION_DIR": str(root / "sessions"), "TMPDIR": str(root / "tmp"), "SHELL": "/bin/sh",
}
command = [str(args.binary), "--provider", "local", "--model", "test", "--no-session", "--no-context-files"]
command += ["--tools", "Agent", "--yolo"] if args.scenario == "subagents" else ["--no-tools"]
process = subprocess.Popen(command, stdin=slave, stdout=slave, stderr=slave, cwd=root, env=environment, start_new_session=True)
os.close(slave)
transcript, results = bytearray(), []
query_tail = b""
frame_output = bytearray()
painted_markers = {}
frame_count = 0
last_frame = b""


def read_output(timeout):
    global query_tail, frame_count, last_frame
    if not select.select([master], [], [], timeout)[0]:
        return b""
    try:
        data = os.read(master, 65536)
    except OSError as error:
        if error.errno != errno.EIO:
            raise
        data = b""
    if not data:
        raise RuntimeError("phi exited unexpectedly; see terminal-output.bin")
    transcript.extend(data)
    search_from = max(0, len(frame_output) - len(SYNC_END) + 1)
    frame_output.extend(data)
    while (end := frame_output.find(SYNC_END, search_from)) >= 0:
        end += len(SYNC_END)
        last_frame = bytes(frame_output[:end])
        del frame_output[:end]
        frame_count += 1
        for marker in re.findall(rb"probe-complete-\d+-\d+#", last_frame):
            painted_markers.setdefault(marker, frame_count)
        search_from = 0
    combined = query_tail + data
    if b"\x1b[6n" in combined:
        os.write(master, b"\x1b[1;1R")
    query_tail = combined[-3:]
    return data


def drain(seconds):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        read_output(min(0.01, max(0, until - time.monotonic())))


def wait_for(predicate):
    until = time.monotonic() + WAIT_SECONDS
    while not predicate():
        if provider_errors:
            raise RuntimeError(f"local provider: {provider_errors}")
        if time.monotonic() >= until:
            raise RuntimeError(f"fixture timed out: {counts}")
        read_output(0.01)


def report(label, samples, offset, started_ns, **extra):
    ordered = sorted(samples)
    output = transcript[offset:]
    record = dict(label=label, start_ns=started_ns, end_ns=time.time_ns(),
                  median_ms=round(statistics.median(samples), 2), p95_ms=round(ordered[math.ceil(len(ordered) * 0.95) - 1], 2),
                  max_ms=round(max(samples), 2), purge_count=output.count(PURGE), output_bytes=len(output),
                  samples=len(samples), latencies_ms=samples, **extra)
    results.append(record)
    print(json.dumps({key: value for key, value in record.items() if key != "latencies_ms"}), flush=True)


def clear_editor():
    os.write(master, b"\x03")
    drain(0.15)


def paced(label):
    started_ns, offset, samples = time.time_ns(), len(transcript), []
    for index in range(PACED_KEYS):
        drain(PACED_GAP)
        started = time.monotonic()
        os.write(master, b"z")
        output = bytearray()
        while time.monotonic() - started < WAIT_SECONDS:
            output.extend(read_output(0.01))
            if b"z" * (index + 1) in output:
                samples.append((time.monotonic() - started) * 1000)
                break
        else:
            raise RuntimeError(f"{label}: missing editor echo {index + 1}")
    report(label, samples, offset, started_ns, peak_unpainted=1)
    clear_editor()


def burst(label, completion=None):
    started_ns, offset = time.time_ns(), len(transcript)
    samples, peak_pending, rounds = [], 0, 0
    until = time.monotonic() + WAIT_SECONDS
    key_count = COMPLETION_BURST_KEYS if completion else BURST_KEYS
    while True:
        sent, sender_errors = [], []
        trailing, largest, observed = 0, 0, 0

        def send_keys():
            try:
                for _ in range(key_count):
                    sent.append(time.monotonic())
                    os.write(master, b"z")
                    time.sleep(BURST_INTERVAL)
            except OSError as error:
                sender_errors.append(str(error))

        sender = threading.Thread(target=send_keys)
        sender.start()
        try:
            while observed < key_count and time.monotonic() < until:
                peak_pending = max(peak_pending, len(sent) - observed)
                # Scan each received byte once; rescanning all output creates PTY backpressure.
                for match in re.finditer(rb"z+|[^z]+", read_output(0.005)):
                    trailing = trailing + len(match[0]) if match[0].startswith(b"z") else 0
                    largest = max(largest, trailing)
                now = time.monotonic()
                for index in range(observed, min(largest, len(sent))):
                    samples.append((now - sent[index]) * 1000)
                observed = min(largest, len(sent))
        finally:
            sender.join()
        if observed != key_count or sender_errors:
            raise RuntimeError(f"{label}: observed {observed}/{key_count} echoes; {sender_errors}")
        rounds += 1
        if completion is None or completion():
            break
        # Bound the draft without a fixed sleep between completion sampling rounds.
        previous_frame = frame_count
        os.write(master, b"\x03")
        while frame_count <= previous_frame or b"z" in last_frame:
            if time.monotonic() >= until:
                raise RuntimeError(f"{label}: completion timed out: {counts}; {parent_responses}")
            read_output(0.005)
    report(label, samples, offset, started_ns, peak_unpainted=peak_pending,
           burst_rounds=rounds, keys_per_round=key_count)
    clear_editor()


def wrap_input(label):
    started_ns, offset, samples = time.time_ns(), len(transcript), []
    for index in range(320):
        started = time.monotonic()
        os.write(master, b"q")
        output = bytearray()
        while time.monotonic() - started < WAIT_SECONDS:
            output.extend(read_output(0.005))
            if b"q" in output and SYNC_END in output:
                samples.append((time.monotonic() - started) * 1000)
                break
        else:
            raise RuntimeError(f"{label}: missing wrapped editor frame {index}")
        time.sleep(0.003)
    report(label, samples, offset, started_ns, input_characters=320)
    clear_editor()


def ordinary(label):
    paced(label + "-paced")
    burst(label + "-burst")


def submit(prompt):
    completed = counts["completed"]
    os.write(master, prompt.encode() + b"\r")
    wait_for(lambda: counts["completed"] > completed)
    drain(0.8)


error = None
try:
    print("artifacts:", root, flush=True)
    wait_for(lambda: SYNC_END in transcript)
    drain(0.2)
    ordinary("empty")
    if args.scenario == "history":
        wrap_input("empty-wrapping")
        for turn in range(1, args.turns + 1):
            submit(f"history turn {turn}")
            if turn in {1, 4, 8, 12, args.turns}:
                ordinary(f"turn-{turn}")
        wrap_input("history-wrapping")
    elif args.scenario == "streaming":
        os.write(master, b"stream response\r")
        wait_for(lambda: counts["requests"] > 0)
        drain(0.15)
        if counts["completed"]:
            raise RuntimeError("stream completed before input measurement; increase --rows")
        ordinary("streaming")
        wrap_input("streaming-wrapping")
        release_stream.set()
        burst("stream-finishing-burst", lambda: (
            counts["completed"] == counts["requests"]
            and frame_count > painted_markers.get(b"probe-complete-0-1#", frame_count)
        ))
        ordinary("stream-finished")
    else:
        submit("history seed")
        ordinary("history-before-children")
        for batch in range(1, args.batches + 1):
            release_children.clear()
            os.write(master, f"launch children batch {batch}\r".encode())
            expected = batch * args.children
            wait_for(lambda: counts["child_started"] >= expected)
            drain(0.8)
            ordinary(f"batch-{batch}-running")
            wrap_input(f"batch-{batch}-running-wrapping")
            expected_responses = args.children if args.mode == "background" else 1
            final_marker = f"probe-complete-{batch}-{expected_responses}#".encode()
            release_children.set()
            burst(f"batch-{batch}-finishing-burst", lambda: (
                counts["child_completed"] == expected
                and parent_responses.get(batch) == expected_responses
                and counts["completed"] == counts["requests"]
                and frame_count > painted_markers.get(final_marker, frame_count)
            ))
            if parent_responses.get(batch) != expected_responses:
                raise RuntimeError(f"unexpected parent response counts: {parent_responses}")
            ordinary(f"batch-{batch}-finished")
            if counts["child_started"] != expected or counts["child_completed"] != expected:
                raise RuntimeError(f"unexpected child counts: {counts}")
    if provider_errors:
        raise RuntimeError(f"local provider: {provider_errors}")
except Exception as failure:
    error = str(failure)
    raise
finally:
    release_children.set()
    release_stream.set()
    if process.poll() is None:
        os.killpg(process.pid, signal.SIGKILL)
    process.wait()
    server.shutdown()
    server.server_close()
    (root / "terminal-output.bin").write_bytes(transcript)
    metadata = {**vars(args), "binary": str(args.binary), "binary_bytes": args.binary.stat().st_size,
                "binary_modified_ns": args.binary.stat().st_mtime_ns, "width": WIDTH, "height": HEIGHT,
                "burst_keys": BURST_KEYS, "completion_burst_keys": COMPLETION_BURST_KEYS,
                "burst_interval_ms": BURST_INTERVAL * 1000,
                "measurement": "PTY output arrival; not graphical-terminal presentation"}
    (root / "results.json").write_text(json.dumps({"metadata": metadata, "error": error,
                                                  "counts": counts, "parent_responses": parent_responses,
                                                  "painted_markers": sorted(marker.decode() for marker in painted_markers),
                                                  "provider_errors": provider_errors,
                                                  "total_purges": transcript.count(PURGE), "samples": results}, indent=2))
    os.close(master)
    print("results:", root / "results.json", flush=True)
