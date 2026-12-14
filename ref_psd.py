# -*- coding: utf-8 -*-
"""独立参考实现：解 PSD 合成图（8 位 RGB/灰度，raw / RLE），用于校验 Rust 解码结果。"""
import struct
import sys
import hashlib


def unpack_row(src, want):
    out = bytearray()
    i = 0
    while len(out) < want and i < len(src):
        n = src[i]
        i += 1
        if n >= 128:
            n -= 256
        if n >= 0:
            cnt = n + 1
            out += src[i:i + cnt]
            i += cnt
        elif n != -128:
            cnt = 1 - n
            if i < len(src):
                out += bytes([src[i]]) * cnt
            i += 1
    return bytes(out[:want])


def decode(path):
    d = open(path, "rb").read()
    if d[:4] != b"8BPS":
        raise SystemExit("not psd")
    ver = struct.unpack(">H", d[4:6])[0]
    ch = struct.unpack(">H", d[12:14])[0]
    h = struct.unpack(">I", d[14:18])[0]
    w = struct.unpack(">I", d[18:22])[0]
    depth = struct.unpack(">H", d[22:24])[0]
    mode = struct.unpack(">H", d[24:26])[0]
    p = 26
    for _ in range(3):
        n = struct.unpack(">I", d[p:p + 4])[0]
        p += 4 + n
    comp = struct.unpack(">H", d[p:p + 2])[0]
    p += 2
    plane = w * h
    chans = [bytearray(plane) for _ in range(ch)]
    if comp == 0:
        for c in range(ch):
            for y in range(h):
                chans[c][y * w:(y + 1) * w] = d[p:p + w]
                p += w
    elif comp == 1:
        rows = ch * h
        tbl = p
        p += rows * 2
        for c in range(ch):
            for y in range(h):
                ln = struct.unpack(">H", d[tbl + (c * h + y) * 2:tbl + (c * h + y) * 2 + 2])[0]
                chans[c][y * w:(y + 1) * w] = unpack_row(d[p:p + ln], w)
                p += ln
    else:
        raise SystemExit("comp %d" % comp)
    rgb = bytearray(plane * 3)
    for i in range(plane):
        if mode == 3:
            r, g, b = chans[0][i], chans[1][i], chans[2][i]
        elif mode == 1:
            r = g = b = chans[0][i]
        else:
            raise SystemExit("mode %d" % mode)
        rgb[i * 3] = r
        rgb[i * 3 + 1] = g
        rgb[i * 3 + 2] = b
    return w, h, ch, depth, mode, comp, bytes(rgb)


for f in sys.argv[1:]:
    w, h, ch, depth, mode, comp, rgb = decode(f)
    print(f, f"{w}x{h}", "ch", ch, "depth", depth, "mode", mode, "comp", comp)
    for (x, y) in [(0, 0), (w // 2, h // 2), (w - 1, h - 1)]:
        i = (y * w + x) * 3
        print("   px", (x, y), "=", rgb[i], rgb[i + 1], rgb[i + 2])
    print("   sha1", hashlib.sha1(rgb).hexdigest(), "sum", sum(rgb) % 100000)
