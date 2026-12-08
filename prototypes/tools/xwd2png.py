#!/usr/bin/env python3
"""Convert an XWD image (such as Xvfb's -fbdir screen file) to PNG.

usage: xwd2png.py SCREEN.xwd OUT.png [X Y W H]
Only 24/32-bit TrueColor images, which is what Xvfb writes.
"""
import struct
import sys
import zlib


def main():
    src, out = sys.argv[1], sys.argv[2]
    data = open(src, "rb").read()
    h = struct.unpack(">25I", data[:100])
    header_size, depth, width, height = h[0], h[3], h[4], h[5]
    byte_order, bpp, bytes_per_line, ncolors = h[7], h[11], h[12], h[19]
    if bpp != 32:
        sys.exit(f"{bpp} bits per pixel isn't supported")
    pixels = header_size + ncolors * 12
    crop = [int(v) for v in sys.argv[3:7]] or [0, 0, width, height]
    x0, y0, w, hgt = crop
    rows = []
    for y in range(y0, y0 + hgt):
        line = data[pixels + y * bytes_per_line: pixels + (y + 1) * bytes_per_line]
        row = bytearray(b"\0")  # filter type 0
        for x in range(x0, x0 + w):
            px = line[x * 4: x * 4 + 4]
            b, g, r = (px[0], px[1], px[2]) if byte_order == 0 else (px[3], px[2], px[1])
            row += bytes((r, g, b))
        rows.append(bytes(row))

    def chunk(kind, body):
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))

    png = b"\x89PNG\r\n\x1a\n"
    png += chunk(b"IHDR", struct.pack(">IIBBBBB", w, hgt, 8, 2, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(b"".join(rows), 6))
    png += chunk(b"IEND", b"")
    open(out, "wb").write(png)


main()
