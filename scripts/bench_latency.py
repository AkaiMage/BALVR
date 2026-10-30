#!/usr/bin/env python3
"""Average BALVR's per-frame pipeline latencies.

Dashboard and SteamVR need to be streaming already. The script subscribes to
ws://127.0.0.1:<port>/api/events and averages GraphStatistics once both the
client and server are holding frame rate. Put the headset on first. If it is
not in VR focus the client stops presenting and this script times out.

    python scripts/bench_latency.py
    python scripts/bench_latency.py --seconds 20 --warmup 3
"""

import argparse
import base64
import json
import os
import socket
import statistics
import sys
from datetime import datetime, timedelta

STAGES = [
    ("total", "total_pipeline_latency_s"),
    ("game", "game_time_s"),
    ("server compositor", "server_compositor_s"),
    ("encode", "encoder_s"),
    ("network", "network_s"),
    ("decode", "decoder_s"),
    ("decoder queue", "decoder_queue_s"),
    ("client compositor", "client_compositor_s"),
    ("vsync queue", "vsync_queue_s"),
]


def recv_exact(sock, n, pending):
    while len(pending[0]) < n:
        chunk = sock.recv(1 << 20)
        if not chunk:
            raise EOFError("event socket closed")
        pending[0] += chunk
    out, pending[0] = pending[0][:n], pending[0][n:]
    return out


def read_frame(sock, pending):
    hdr = recv_exact(sock, 2, pending)
    opcode = hdr[0] & 0x0F
    length = hdr[1] & 0x7F
    if length == 126:
        length = int.from_bytes(recv_exact(sock, 2, pending), "big")
    elif length == 127:
        length = int.from_bytes(recv_exact(sock, 8, pending), "big")
    if hdr[1] & 0x80:
        mask = recv_exact(sock, 4, pending)
        payload = bytearray(recv_exact(sock, length, pending))
        for i, b in enumerate(payload):
            payload[i] = b ^ mask[i % 4]
        return opcode, bytes(payload)
    return opcode, recv_exact(sock, length, pending)


def connect(port):
    sock = socket.create_connection(("127.0.0.1", port), timeout=10)
    key = base64.b64encode(os.urandom(16)).decode()
    sock.sendall(
        (
            f"GET /api/events HTTP/1.1\r\n"
            f"Host: 127.0.0.1:{port}\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            "Sec-WebSocket-Version: 13\r\n"
            "X-BALVR: true\r\n\r\n"
        ).encode()
    )
    pending = [b""]
    while b"\r\n\r\n" not in pending[0]:
        chunk = sock.recv(4096)
        if not chunk:
            raise SystemExit("dashboard closed the handshake")
        pending[0] += chunk
    head, pending[0] = pending[0].split(b"\r\n\r\n", 1)
    status = head.split(b"\r\n", 1)[0]
    if b" 101 " not in status:
        raise SystemExit(status.decode(errors="replace"))
    sock.settimeout(1.0)
    return sock, pending


def parse_time(text):
    return datetime.strptime(text, "%H:%M:%S.%f")


def percentile(values, p):
    ordered = sorted(values)
    rank = (len(ordered) - 1) * p
    low = int(rank)
    high = min(low + 1, len(ordered) - 1)
    return ordered[low] + (ordered[high] - ordered[low]) * (rank - low)


def collect(port, seconds, warmup, timeout, min_fps):
    sock, pending = connect(port)
    deadline = datetime.now() + timedelta(seconds=timeout)
    samples = []
    steady_since = None
    notes = []
    try:
        while datetime.now() < deadline:
            try:
                opcode, payload = read_frame(sock, pending)
            except (TimeoutError, socket.timeout):
                continue
            if opcode == 0x8:
                break
            if opcode != 0x1:
                continue
            event = json.loads(payload.decode("utf-8"))
            body = event.get("event_type", {})
            kind = body.get("id")
            if kind == "Log":
                message = body.get("data", {}).get("content", "")
                if "PyroWave encoder ready" in message or "PyroWave target" in message:
                    notes.append(message)
                    print(message, file=sys.stderr)
                continue
            if kind != "GraphStatistics":
                continue
            frame = body["data"]
            steady = frame["server_fps"] >= min_fps and frame["client_fps"] >= min_fps
            stamp = parse_time(event["timestamp"])
            if not steady:
                steady_since = None
                samples = []
                continue
            if steady_since is None:
                steady_since = stamp
            elapsed = (stamp - steady_since).total_seconds()
            if elapsed < warmup:
                continue
            samples.append(frame)
            if elapsed >= warmup + seconds:
                break
    finally:
        sock.close()
    return samples, notes


def print_report(samples, seconds):
    print(f"{len(samples)} frames over {seconds:.0f}s of steady streaming")
    print(f"{'stage':<22} {'mean ms':>8} {'p50':>8} {'p95':>8}")
    for label, key in STAGES:
        values = [frame[key] * 1000.0 for frame in samples]
        print(
            f"{label:<22} {statistics.fmean(values):8.2f} "
            f"{percentile(values, 0.50):8.2f} {percentile(values, 0.95):8.2f}"
        )
    for label, key in (("client fps", "client_fps"), ("server fps", "server_fps")):
        values = [frame[key] for frame in samples]
        print(
            f"{label:<22} {statistics.fmean(values):8.1f} "
            f"{percentile(values, 0.50):8.1f} {percentile(values, 0.95):8.1f}"
        )
    bitrate = [frame["bitrate_bps"] / 1e6 for frame in samples]
    print(
        f"{'bitrate Mbps':<22} {statistics.fmean(bitrate):8.1f} "
        f"{percentile(bitrate, 0.50):8.1f} {percentile(bitrate, 0.95):8.1f}"
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=8082)
    parser.add_argument("--seconds", type=float, default=15, help="steady window to average")
    parser.add_argument("--warmup", type=float, default=2, help="steady seconds to skip")
    parser.add_argument("--timeout", type=float, default=45, help="give up after this many seconds")
    parser.add_argument("--min-fps", type=float, default=60, help="both sides must stay at least this fast")
    args = parser.parse_args()

    print(
        f"waiting up to {args.timeout:.0f}s for {args.seconds:.0f}s above {args.min_fps:.0f} fps",
        file=sys.stderr,
    )
    try:
        samples, _notes = collect(
            args.port, args.seconds, args.warmup, args.timeout, args.min_fps
        )
    except (ConnectionRefusedError, TimeoutError, socket.timeout) as exc:
        raise SystemExit(
            f"could not read ws://127.0.0.1:{args.port}/api/events ({exc}). "
            "Start BALVR Dashboard.exe, then SteamVR."
        ) from exc

    if len(samples) < 30:
        raise SystemExit(
            "not enough steady frames. The headset has to stay in VR focus for the "
            f"whole window (got {len(samples)}). Put it on and run this again."
        )
    print_report(samples, args.seconds)


if __name__ == "__main__":
    main()
