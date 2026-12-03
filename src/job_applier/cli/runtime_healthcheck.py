"""Fail-closed health probe for the runtime's VNC/noVNC stack."""

from __future__ import annotations

import base64
import os
import socket
import struct
import sys
import urllib.error
import urllib.request
from pathlib import Path


TIMEOUT_SECONDS = 2
NOVNC_URL = "http://127.0.0.1:6080/vnc_lite.html"
VNC_ADDRESS = ("127.0.0.1", 5900)
WEBSOCKET_ADDRESS = ("127.0.0.1", 6080)


def _read_exact(sock: socket.socket, size: int) -> bytes:
    data = bytearray()
    while len(data) < size:
        chunk = sock.recv(size - len(data))
        if not chunk:
            raise RuntimeError("runtime viewer returned an incomplete response")
        data.extend(chunk)
    return bytes(data)


def _read_until(sock: socket.socket, marker: bytes) -> bytes:
    data = bytearray()
    while marker not in data:
        chunk = sock.recv(4096)
        if not chunk:
            break
        data.extend(chunk)
        if len(data) > 16_384:
            raise RuntimeError("runtime viewer returned an oversized handshake")
    return bytes(data)


def _read_websocket_frame(sock: socket.socket) -> bytes:
    header = _read_exact(sock, 2)
    first, second = header
    if first & 0x0F != 0x02 or not first & 0x80:
        raise RuntimeError("websockify did not return a final binary frame")
    length = second & 0x7F
    if length == 126:
        length = int.from_bytes(_read_exact(sock, 2), "big")
    elif length == 127:
        length = int.from_bytes(_read_exact(sock, 8), "big")
    if second & 0x80:
        raise RuntimeError("unexpected masked WebSocket server frame")
    if length > 1_048_576:
        raise RuntimeError("websockify returned an oversized WebSocket frame")
    return _read_exact(sock, length)


def _check_novnc_asset() -> None:
    with urllib.request.urlopen(NOVNC_URL, timeout=TIMEOUT_SECONDS) as response:
        if response.status != 200 or not response.read(256):
            raise RuntimeError("noVNC asset is unavailable")


def _check_vnc_handshake() -> None:
    with socket.create_connection(VNC_ADDRESS, timeout=TIMEOUT_SECONDS) as sock:
        if not _read_exact(sock, 12).startswith(b"RFB "):
            raise RuntimeError("x11vnc did not return an RFB greeting")


def _check_websocket_bridge() -> None:
    key = base64.b64encode(b"job-applier-health").decode("ascii")
    request = (
        "GET /websockify HTTP/1.1\r\n"
        "Host: localhost\r\n"
        "Upgrade: websocket\r\n"
        "Connection: Upgrade\r\n"
        f"Sec-WebSocket-Key: {key}\r\n"
        "Sec-WebSocket-Version: 13\r\n\r\n"
    ).encode("ascii")
    with socket.create_connection(WEBSOCKET_ADDRESS, timeout=TIMEOUT_SECONDS) as sock:
        sock.sendall(request)
        response = _read_until(sock, b"\r\n\r\n")
        if not response.startswith(b"HTTP/1.1 101"):
            raise RuntimeError("websockify WebSocket upgrade failed")
        if not _read_websocket_frame(sock).startswith(b"RFB "):
            raise RuntimeError("websockify did not bridge an RFB greeting")


def _check_wayland_rfb() -> None:
    runtime_dir = Path(os.environ["XDG_RUNTIME_DIR"])
    wayland_socket = runtime_dir / os.environ.get("WAYLAND_DISPLAY", "wayland-1")
    if not wayland_socket.exists():
        raise RuntimeError("Wayland compositor socket is unavailable")
    with socket.socket(socket.AF_UNIX) as compositor:
        compositor.settimeout(TIMEOUT_SECONDS)
        compositor.connect(str(wayland_socket))
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(TIMEOUT_SECONDS)
        sock.connect(
            os.environ.get("RUNTIME_RFB_SOCKET", "/run/job-applier-viewer/rfb.sock")
        )
        if _read_exact(sock, 12) != b"RFB 003.008\n":
            raise RuntimeError("wayvnc did not return an RFB 3.8 greeting")
        sock.sendall(b"RFB 003.008\n")
        if _read_exact(sock, 2) != b"\x01\x01":
            raise RuntimeError(
                "wayvnc Unix socket did not offer passwordless RFB None security"
            )
        sock.sendall(b"\x01")
        if _read_exact(sock, 4) != b"\x00\x00\x00\x00":
            raise RuntimeError("wayvnc RFB security negotiation failed")
        sock.sendall(b"\x01")
        server_init = _read_exact(sock, 24)
        width, height = struct.unpack(">HH", server_init[:4])
        name_length = struct.unpack(">I", server_init[20:24])[0]
        if (width, height) != (1920, 1080) or name_length > 4096:
            raise RuntimeError(
                "wayvnc did not advertise the expected 1920x1080 display"
            )
        _read_exact(sock, name_length)


def main() -> int:
    try:
        if os.environ.get("JOB_APPLIER_DISPLAY_BACKEND", "x11").lower() == "wayland":
            _check_wayland_rfb()
            return 0
        _check_novnc_asset()
        _check_vnc_handshake()
        _check_websocket_bridge()
    except (OSError, RuntimeError, TimeoutError, urllib.error.URLError) as exc:
        print(f"runtime viewer health check failed: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
