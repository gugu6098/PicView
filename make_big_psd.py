# -*- coding: utf-8 -*-
"""生成大尺寸 RLE 压缩 PSD，用于测解码耗时。用法：python make_big_psd.py 3000 2000 out.psd"""
import struct
import sys

w = int(sys.argv[1]) if len(sys.argv) > 1 else 3000
h = int(sys.argv[2]) if len(sys.argv) > 2 else 2000
out = sys.argv[3] if len(sys.argv) > 3 else "big.psd"

planes = []
for c in range(3):
    buf = bytearray(w * h)
    for y in range(h):
        base = (y * 255 // max(1, h - 1))
        row = y * w
        for x in range(w):
            v = (base + x * 255 // max(1, w - 1) + c * 40) & 0xFF
            buf[row + x] = v
    planes.append(bytes(buf))


def packbits(row):
    out = bytearray()
    i = 0
    n = len(row)
    while i < n:
        chunk = row[i:i + 128]
        out.append(len(chunk) - 1)
        out += chunk
        i += len(chunk)
    return bytes(out)


rows = []
for c in range(3):
    for y in range(h):
        rows.append(packbits(planes[c][y * w:(y + 1) * w]))

with open(out, "wb") as f:
    f.write(b"8BPS")
    f.write(struct.pack(">H", 1))
    f.write(b"\x00" * 6)
    f.write(struct.pack(">H", 3))
    f.write(struct.pack(">I", h))
    f.write(struct.pack(">I", w))
    f.write(struct.pack(">H", 8))
    f.write(struct.pack(">H", 3))
    f.write(struct.pack(">I", 0))  # color mode data
    f.write(struct.pack(">I", 0))  # image resources
    f.write(struct.pack(">I", 0))  # layer and mask
    f.write(struct.pack(">H", 1))  # RLE
    for r in rows:
        f.write(struct.pack(">H", len(r)))
    for r in rows:
        f.write(r)

import os
print(out, f"{w}x{h}", os.path.getsize(out), "bytes")
