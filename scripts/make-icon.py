#!/usr/bin/env python3
"""Draws mlog's icon: assets/icon.png (1024 px) and assets/icon-256.png (for the window).

The design: a dark rounded square holding lines of a log, one of them highlighted, and the
overview bar on the right with the marks mlog puts there. Pure Python (no image libraries):
each shape is a rounded rectangle, drawn with its signed distance for smooth edges.

    python3 scripts/make-icon.py
"""

import math
import os
import struct
import zlib

SIZE = 1024


class Canvas:
    def __init__(self, size):
        self.size = size
        # Premultiplied RGBA floats, 0..1.
        self.px = [[0.0, 0.0, 0.0, 0.0] for _ in range(size * size)]

    def over(self, x, y, rgb, alpha):
        if alpha <= 0:
            return
        p = self.px[y * self.size + x]
        keep = 1 - alpha
        p[0] = rgb[0] * alpha + p[0] * keep
        p[1] = rgb[1] * alpha + p[1] * keep
        p[2] = rgb[2] * alpha + p[2] * keep
        p[3] = alpha + p[3] * keep

    def rounded_rect(self, x0, y0, x1, y1, r, color, alpha=1.0, soft=0.0, gradient=None):
        """Fills a rounded rectangle; `soft` widens the edge (for a shadow), `gradient` is a
        bottom colour to blend to from `color` at the top."""
        cx, cy = (x0 + x1) / 2, (y0 + y1) / 2
        hx, hy = (x1 - x0) / 2, (y1 - y0) / 2
        pad = int(soft) + 2
        for y in range(max(0, int(y0) - pad), min(self.size, int(y1) + pad + 1)):
            t = min(1.0, max(0.0, (y + 0.5 - y0) / max(1.0, y1 - y0)))
            rgb = color if gradient is None else mix(color, gradient, t)
            for x in range(max(0, int(x0) - pad), min(self.size, int(x1) + pad + 1)):
                qx = abs(x + 0.5 - cx) - hx + r
                qy = abs(y + 0.5 - cy) - hy + r
                d = math.hypot(max(qx, 0), max(qy, 0)) + min(max(qx, qy), 0) - r
                if soft > 0:
                    cover = min(1.0, max(0.0, 0.5 - d / soft))
                    cover = cover * cover * (3 - 2 * cover)
                else:
                    cover = min(1.0, max(0.0, 0.5 - d))
                self.over(x, y, rgb, cover * alpha)

    def png(self, path, scale=1):
        """Writes the canvas, shrunk by `scale` (averaging scale x scale blocks)."""
        n = self.size // scale
        rows = bytearray()
        for y in range(n):
            rows.append(0)
            for x in range(n):
                acc = [0.0, 0.0, 0.0, 0.0]
                for dy in range(scale):
                    base = (y * scale + dy) * self.size + x * scale
                    for dx in range(scale):
                        p = self.px[base + dx]
                        for k in range(4):
                            acc[k] += p[k]
                a = acc[3] / (scale * scale)
                if a > 0:
                    rgb = [min(1.0, c / acc[3]) for c in acc[:3]]
                else:
                    rgb = [0.0, 0.0, 0.0]
                rows.extend(round(c * 255) for c in rgb)
                rows.append(round(a * 255))
        def chunk(kind, data):
            body = kind + data
            return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body))
        out = b"\x89PNG\r\n\x1a\n"
        out += chunk(b"IHDR", struct.pack(">IIBBBBB", n, n, 8, 6, 0, 0, 0))
        out += chunk(b"IDAT", zlib.compress(bytes(rows), 9))
        out += chunk(b"IEND", b"")
        with open(path, "wb") as f:
            f.write(out)


def hex_rgb(h):
    return tuple(int(h[i:i + 2], 16) / 255 for i in (1, 3, 5))


def mix(a, b, t):
    return tuple(x + (y - x) * t for x, y in zip(a, b))


def draw():
    c = Canvas(SIZE)
    # The macOS icon grid: an 824 px square, centred, with a soft shadow below.
    c.rounded_rect(100, 112, 924, 936, 185, hex_rgb("#000000"), alpha=0.45, soft=36)
    c.rounded_rect(100, 100, 924, 924, 185, hex_rgb("#283041"), gradient=hex_rgb("#151a24"))
    # A faint rim of light along the top edge.
    c.rounded_rect(104, 104, 920, 920, 181, hex_rgb("#3a4459"), alpha=0.35)
    c.rounded_rect(108, 110, 916, 918, 177, hex_rgb("#252c3b"), gradient=hex_rgb("#151a24"))

    text = hex_rgb("#a7b1c2")
    teal = hex_rgb("#35d0c2")
    amber = hex_rgb("#f2b43c")
    # Lines of the log: timestamp-like stubs, then messages of different lengths.
    lengths = [470, 380, 520, 300, 455, 410, 260, 495, 350]
    top, step, thick = 236, 64, 26
    highlighted = 4
    for i, length in enumerate(lengths):
        y = top + i * step
        if i == highlighted:
            c.rounded_rect(156, y - 19, 778, y + thick + 19, 22, teal, alpha=0.20)
        color = teal if i == highlighted else text
        alpha = 1.0 if i == highlighted else 0.55
        c.rounded_rect(196, y, 196 + 92, y + thick, thick / 2, color, alpha=alpha * 0.75)
        c.rounded_rect(306, y, 306 + length - 110, y + thick, thick / 2, color, alpha=alpha)
    # The overview bar, with the view's place and the marks of matches.
    c.rounded_rect(810, 214, 852, 810, 21, hex_rgb("#0f131b"), alpha=0.85)
    c.rounded_rect(814, 420, 848, 560, 17, hex_rgb("#5a6780"), alpha=0.55)
    for y, color in [(262, amber), (338, teal), (483, teal), (618, amber), (700, teal)]:
        c.rounded_rect(814, y, 848, y + 14, 7, color)
    return c


if __name__ == "__main__":
    root = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "assets")
    os.makedirs(root, exist_ok=True)
    canvas = draw()
    canvas.png(os.path.join(root, "icon.png"))
    canvas.png(os.path.join(root, "icon-256.png"), scale=4)
    print("wrote assets/icon.png and assets/icon-256.png")
