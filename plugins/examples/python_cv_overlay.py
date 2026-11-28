#!/usr/bin/env python3
"""
Minimal external CV / overlay plugin example for Video Delay Server v3.
Connects to ~/Library/Caches/video-delay-server/plugin.sock using zero-base64
binary framing, inspects incoming 640x360 RGBA8 frames, and sends synthetic
bounding-box overlays (and optional highlight clip triggers) back to the server.
"""

import json
import os
import socket
import struct
import sys
import time

MSG_TYPE_RAW_FRAME = 1
MSG_TYPE_JSON_CMD = 2


def default_socket_path() -> str:
    return os.path.expanduser("~/Library/Caches/video-delay-server/plugin.sock")


def recv_exact(sock: socket.socket, n: int) -> bytes:
    chunks = []
    remaining = n
    while remaining > 0:
        chunk = sock.recv(remaining)
        if not chunk:
            raise EOFError("IPC socket closed by server")
        chunks.append(chunk)
        remaining -= len(chunk)
    return b"".join(chunks)


def send_json(sock: socket.socket, payload: dict) -> None:
    raw = json.dumps(payload).encode("utf-8")
    header = struct.pack("<IB", len(raw), MSG_TYPE_JSON_CMD)
    sock.sendall(header + raw)


def main() -> None:
    sock_path = sys.argv[1] if len(sys.argv) > 1 else default_socket_path()
    print(f"Connecting to IPC bridge at {sock_path} ...")
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.connect(sock_path)
    print("Connected! Waiting for 640x360 RGBA8 raw tap frames...")

    last_clip_ts = 0.0
    try:
        while True:
            hdr = recv_exact(sock, 5)
            msg_len, msg_type = struct.unpack("<IB", hdr)
            payload = recv_exact(sock, msg_len)
            if msg_type != MSG_TYPE_RAW_FRAME or len(payload) < 16:
                continue

            seq, width, height = struct.unpack("<QII", payload[:16])
            rgba = payload[16:]
            # Sample center pixel luma as a lightweight demo check
            center_idx = ((height // 2) * width + (width // 2)) * 4
            center_r = rgba[center_idx] if center_idx < len(rgba) else 0

            # Animated normalized bounding box synced to frame seq
            x_norm = 0.25 + 0.30 * ((seq % 60) / 60.0)
            send_json(
                sock,
                {
                    "cmd": "overlay",
                    "seq": seq,
                    "source": "python_cv_example",
                    "boxes": [
                        {
                            "label": f"subject(R={center_r})",
                            "confidence": 0.96,
                            "x": round(x_norm, 3),
                            "y": 0.22,
                            "w": 0.20,
                            "h": 0.56,
                            "color": "#22c55e",
                        }
                    ],
                    "skeletons": [],
                },
            )

            # Example trigger hook (disabled by default; enable via SAVE_DEMO_CLIP=1)
            if os.environ.get("SAVE_DEMO_CLIP") == "1" and (time.time() - last_clip_ts) > 30:
                last_clip_ts = time.time()
                send_json(sock, {"cmd": "save_clip", "seconds": 15, "tag": "demo_trigger"})
    except (EOFError, KeyboardInterrupt):
        print("Disconnected.")
    finally:
        sock.close()


if __name__ == "__main__":
    main()
