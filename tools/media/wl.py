"""A tiny Wayland client: a virtual pointer inside the nested compositor (no library needed).

It speaks just enough of the wire protocol for zwlr_virtual_pointer_v1. It connects to the socket
it is given and to nothing else, so it can never move the real pointer of the desktop.
"""

import os
import socket
import struct
import time


class Pointer:
    def __init__(self, sock_path, output_name):
        self.s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.s.connect(sock_path)
        self.next_id = 2
        self.globals = []
        registry = self._new()
        self._send(1, 1, struct.pack("<I", registry))  # wl_display.get_registry
        self._roundtrip(registry)
        seat = self._bind(registry, "wl_seat", 1)
        manager = self._bind(registry, "zwlr_virtual_pointer_manager_v1", 2)
        self.names = {}
        outputs = []
        for name, iface, _ in list(self.globals):
            if iface == "wl_output":
                oid = self._new()
                self._bind_id(registry, name, iface, 4, oid)
                outputs.append(oid)
        self._roundtrip(registry)
        wanted = [o for o in outputs if self.names.get(o) == output_name]
        if not wanted:
            raise SystemExit(f"the nested compositor has no output called {output_name}")
        self.p = self._new()
        self._send(manager, 2, struct.pack("<III", seat, wanted[0], self.p))
        self._roundtrip(registry)
        self.pos = (0.0, 0.0)

    # --- the wire ---
    def _new(self):
        self.next_id += 1
        return self.next_id - 1

    def _send(self, obj, op, body=b""):
        self.s.sendall(struct.pack("<II", obj, ((8 + len(body)) << 16) | op) + body)

    def _bind_id(self, registry, name, iface, version, oid):
        text = iface.encode() + b"\0"
        text += b"\0" * (-len(text) % 4)
        body = struct.pack("<II", name, len(iface) + 1) + text + struct.pack("<II", version, oid)
        self._send(registry, 0, body)

    def _bind(self, registry, iface, version):
        for name, have, top in self.globals:
            if have == iface:
                oid = self._new()
                self._bind_id(registry, name, iface, min(version, top), oid)
                return oid
        raise SystemExit(f"the nested compositor does not offer {iface}")

    def _read(self, n):
        out = b""
        while len(out) < n:
            part = self.s.recv(n - len(out))
            if not part:
                raise SystemExit("the nested compositor closed the connection")
            out += part
        return out

    def _roundtrip(self, registry):
        done = self._new()
        self._send(1, 0, struct.pack("<I", done))  # wl_display.sync
        while True:
            obj, head = struct.unpack("<II", self._read(8))
            op, body = head & 0xFFFF, self._read((head >> 16) - 8)
            if obj == done:
                return
            if obj == 1 and op == 0:
                raise SystemExit("Wayland error: " + repr(body))
            if obj == registry and op == 0:
                name, length = struct.unpack("<II", body[:8])
                iface = body[8 : 8 + length - 1].decode()
                top = struct.unpack("<I", body[-4:])[0]
                self.globals.append((name, iface, top))
            elif op == 4 and hasattr(self, "names"):  # wl_output.name
                length = struct.unpack("<I", body[:4])[0]
                self.names[obj] = body[4 : 4 + length - 1].decode(errors="replace")

    # --- the pointer ---
    def _ms(self):
        return int(time.monotonic() * 1000) & 0xFFFFFFFF

    def place(self, x, y, size):
        """Puts the pointer at (x, y) on an output of `size` logical pixels."""
        w, h = size
        self._send(
            self.p, 1, struct.pack("<IIIII", self._ms(), int(x * 16), int(y * 16), w * 16, h * 16)
        )
        self._send(self.p, 4)
        self.pos = (x, y)

    def button(self, down, code=0x110):
        self._send(self.p, 2, struct.pack("<III", self._ms(), code, 1 if down else 0))
        self._send(self.p, 4)

    def wheel(self, steps):
        self._send(self.p, 5, struct.pack("<I", 0))
        self._send(self.p, 3, struct.pack("<IIi", self._ms(), 0, int(steps * 15 * 256)))
        self._send(self.p, 4)

    def close(self):
        os.close(self.s.detach())
