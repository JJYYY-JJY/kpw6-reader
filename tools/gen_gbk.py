#!/usr/bin/env python3
"""Make assets/gbk.bin, the GBK (Windows code page 936) table that names ZIP entries written by
Chinese Windows, which stores names in its own code page without the "UTF-8" flag.

The table holds the two-byte codes, lead byte 0x81-0xFE by trail byte 0x40-0xFE: 126 x 191
little-endian u16 Unicode values, 0 where the code has no character. The one-byte 0x80 (the
euro sign in code page 936) is handled in src/book.rs. Built from Python's own gbk codec.

Usage: python3 -I tools/gen_gbk.py > assets/gbk.bin
"""
import struct
import sys

out = bytearray()
for lead in range(0x81, 0xFF):
    for trail in range(0x40, 0xFF):
        try:
            c = bytes([lead, trail]).decode("gbk")
        except UnicodeDecodeError:
            c = ""
        out += struct.pack("<H", ord(c) if len(c) == 1 and ord(c) <= 0xFFFF else 0)
sys.stdout.buffer.write(out)
