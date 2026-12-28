#!/usr/bin/env python3
"""Generate a DreamcastCHD macOS .iconset using only Python's standard library."""

import math
import os
import struct
import sys
import zlib


def write_png(path: str, size: int, rgba: bytes) -> None:
    def chunk(tag: bytes, data: bytes) -> bytes:
        return (
            struct.pack("!I", len(data))
            + tag
            + data
            + struct.pack("!I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    raw = bytearray()
    stride = size * 4
    for y in range(size):
        raw.append(0)  # filter type None
        raw.extend(rgba[y * stride : (y + 1) * stride])

    ihdr = struct.pack("!IIBBBBB", size, size, 8, 6, 0, 0, 0)
    png = b"\x89PNG\r\n\x1a\n"
    png += chunk(b"IHDR", ihdr)
    png += chunk(b"IDAT", zlib.compress(bytes(raw), level=6))
    png += chunk(b"IEND", b"")
    with open(path, "wb") as f:
        f.write(png)


def clamp01(x: float) -> float:
    return 0.0 if x < 0.0 else (1.0 if x > 1.0 else x)


def rounded_rect_sdf(x: float, y: float, half_w: float, half_h: float, r: float) -> float:
    qx = abs(x) - (half_w - r)
    qy = abs(y) - (half_h - r)
    ox = max(qx, 0.0)
    oy = max(qy, 0.0)
    return math.hypot(ox, oy) + min(max(qx, qy), 0.0) - r


def render_icon(size: int) -> bytes:
    buf = bytearray(size * size * 4)
    # Precompute a smooth spiral polyline in normalized [-1, 1] coords
    spiral_pts = []
    steps = 180
    for i in range(steps + 1):
        t = i / steps
        theta = t * 2.55 * 2.0 * math.pi + 0.35
        rad = 0.03 + 0.31 * t
        spiral_pts.append((math.cos(theta) * rad, math.sin(theta) * rad, t))

    half_extent = 0.84
    corner_r = 0.22
    aa = 2.0 / size

    for py in range(size):
        ny = (py + 0.5) / size * 2.0 - 1.0
        for px in range(size):
            nx = (px + 0.5) / size * 2.0 - 1.0

            sd = rounded_rect_sdf(nx, ny, half_extent, half_extent, corner_r)
            if sd > aa:
                continue
            bg_alpha = clamp01(0.5 - sd / aa)

            # Deep charcoal-slate vertical gradient background
            gt = clamp01((ny + half_extent) / (2.0 * half_extent))
            r = 34.0 * (1.0 - gt) + 18.0 * gt
            g = 40.0 * (1.0 - gt) + 21.0 * gt
            b = 54.0 * (1.0 - gt) + 29.0 * gt

            # Subtle inner border highlight
            border = clamp01(1.0 - abs(sd + 0.015) / (0.018 + aa))
            r += border * 28.0
            g += border * 32.0
            b += border * 42.0

            # Outer optical disc ring
            d = math.hypot(nx, ny)
            disc_outer = clamp01(0.5 - (d - 0.56) / aa)
            disc_inner = clamp01(0.5 - (0.43 - d) / aa)
            ring = disc_outer * disc_inner

            if ring > 0.0:
                # Subtle metallic disc sheen
                angle = math.atan2(ny, nx)
                sheen = 0.5 + 0.5 * math.cos(angle * 2.0 - 1.2)
                dr = 62.0 + 48.0 * sheen
                dg = 70.0 + 52.0 * sheen
                db = 88.0 + 58.0 * sheen
                r = r * (1.0 - ring * 0.85) + dr * (ring * 0.85)
                g = g * (1.0 - ring * 0.85) + dg * (ring * 0.85)
                b = b * (1.0 - ring * 0.85) + db * (ring * 0.85)

            # Center disc glow
            if d < 0.44:
                glow = clamp01(1.0 - d / 0.44)
                r += glow * 26.0
                g += glow * 10.0
                b += glow * 4.0

            # Orange Dreamcast-inspired spiral (only check near center)
            if d < 0.43:
                min_dist = 999.0
                best_t = 0.0
                for sx, sy, st in spiral_pts:
                    dd = math.hypot(nx - sx, ny - sy)
                    if dd < min_dist:
                        min_dist = dd
                        best_t = st
                thickness = 0.024 + 0.022 * best_t
                swirl_alpha = clamp01(0.5 - (min_dist - thickness) / aa)
                if swirl_alpha > 0.0:
                    sr = 255.0
                    sg = 128.0 * (1.0 - best_t * 0.28)
                    sb = 48.0 * (1.0 - best_t * 0.3)
                    r = r * (1.0 - swirl_alpha) + sr * swirl_alpha
                    g = g * (1.0 - swirl_alpha) + sg * swirl_alpha
                    b = b * (1.0 - swirl_alpha) + sb * swirl_alpha

            idx = (py * size + px) * 4
            buf[idx] = int(min(255, max(0, round(r))))
            buf[idx + 1] = int(min(255, max(0, round(g))))
            buf[idx + 2] = int(min(255, max(0, round(b))))
            buf[idx + 3] = int(min(255, max(0, round(bg_alpha * 255.0))))

    return bytes(buf)


def main() -> None:
    if len(sys.argv) != 2:
        print("Usage: generate_icon.py <output.iconset>", file=sys.stderr)
        sys.exit(1)

    iconset_dir = sys.argv[1]
    os.makedirs(iconset_dir, exist_ok=True)

    specs = [
        ("icon_16x16.png", 16),
        ("icon_16x16@2x.png", 32),
        ("icon_32x32.png", 32),
        ("icon_32x32@2x.png", 64),
        ("icon_128x128.png", 128),
        ("icon_128x128@2x.png", 256),
        ("icon_256x256.png", 256),
        ("icon_256x256@2x.png", 512),
        ("icon_512x512.png", 512),
        ("icon_512x512@2x.png", 1024),
    ]

    cache = {}
    for name, px in specs:
        if px not in cache:
            cache[px] = render_icon(px)
        write_png(os.path.join(iconset_dir, name), px, cache[px])


if __name__ == "__main__":
    main()
