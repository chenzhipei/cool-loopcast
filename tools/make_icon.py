#!/usr/bin/env python3
"""生成程序和安装包用的图标文件 installer/loopcast.ico。

画法和 apps/loopcast/src/icon.rs 完全一样（那边是运行时画托盘图标用的），改一边要同时改另一边。
只用 Python 标准库。用法：

    python tools/make_icon.py            # 生成 installer/loopcast.ico
    python tools/make_icon.py preview    # 另外生成一张放大的预览图 icon-preview.png
"""
import math
import struct
import sys
import zlib
from pathlib import Path

SUPERSAMPLE = 4
DISC_RADIUS = 0.47
ORIGIN = (0.33, 0.50)
DOT_RADIUS = 0.10
WAVE = (0.21, 0.33)
WAVE_HALF_ANGLE = 0.85

GREEN = (46, 160, 67)
YELLOW = (219, 154, 4)
GREY = (128, 128, 128)


def sample(x, y):
    if math.hypot(x - 0.5, y - 0.5) > DISC_RADIUS:
        return False, False
    dx, dy = x - ORIGIN[0], y - ORIGIN[1]
    distance = math.hypot(dx, dy)
    in_dot = distance <= DOT_RADIUS
    in_wave = dx > 0 and abs(math.atan2(dy, dx)) <= WAVE_HALF_ANGLE and WAVE[0] <= distance <= WAVE[1]
    return True, in_dot or in_wave


def render(size, colour):
    """返回 size 行，每行是 RGBA 字节。"""
    rows = []
    samples = SUPERSAMPLE * SUPERSAMPLE
    for y in range(size):
        row = bytearray()
        for x in range(size):
            disc = glyph = 0
            for sub_y in range(SUPERSAMPLE):
                for sub_x in range(SUPERSAMPLE):
                    px = (x + (sub_x + 0.5) / SUPERSAMPLE) / size
                    py = (y + (sub_y + 0.5) / SUPERSAMPLE) / size
                    in_disc, in_glyph = sample(px, py)
                    disc += in_disc
                    glyph += in_glyph
            white = glyph / disc if disc else 0.0
            for channel in colour:
                row.append(round(channel + (255 - channel) * white))
            row.append(round(disc / samples * 255))
        rows.append(bytes(row))
    return rows


def png(rows):
    width, height = len(rows[0]) // 4, len(rows)

    def chunk(kind, body):
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))

    raw = b"".join(b"\x00" + row for row in rows)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(raw, 9))
        + chunk(b"IEND", b"")
    )


def ico(sizes, colour):
    images = [png(render(size, colour)) for size in sizes]
    header = struct.pack("<HHH", 0, 1, len(sizes))
    offset = len(header) + 16 * len(sizes)
    entries = b""
    for size, image in zip(sizes, images):
        entries += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(image), offset)
        offset += len(image)
    return header + entries + b"".join(images)


def preview():
    """三种状态各画一个大的和一个托盘里实际大小的，拼成一张图。"""
    big, small, gap = 128, 16, 16
    width = gap + 3 * (big + gap)
    height = gap + big + gap + small * 4 + gap
    canvas = [bytearray(b"\x20\x20\x20\xff" * width) for _ in range(height)]

    def paste(rows, left, top, scale=1):
        for y, row in enumerate(rows):
            for x in range(len(row) // 4):
                r, g, b, a = row[x * 4 : x * 4 + 4]
                for sy in range(scale):
                    line = canvas[top + y * scale + sy]
                    for sx in range(scale):
                        at = (left + x * scale + sx) * 4
                        for i, value in enumerate((r, g, b)):
                            line[at + i] = (value * a + line[at + i] * (255 - a)) // 255

    for index, colour in enumerate((GREEN, YELLOW, GREY)):
        left = gap + index * (big + gap)
        paste(render(big, colour), left, gap)
        paste(render(small, colour), left + (big - small * 4) // 2, gap + big + gap, scale=4)
    Path("icon-preview.png").write_bytes(png([bytes(line) for line in canvas]))


if __name__ == "__main__":
    root = Path(__file__).resolve().parent.parent
    (root / "installer").mkdir(exist_ok=True)
    (root / "installer" / "loopcast.ico").write_bytes(ico([16, 24, 32, 48, 64, 256], GREEN))
    print("已生成 installer/loopcast.ico")
    if sys.argv[1:] == ["preview"]:
        preview()
        print("已生成 icon-preview.png")
