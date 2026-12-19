"""Adds the red dot icon to a built exe: python icon.py <exe>"""
import ctypes, struct, sys, zlib
from ctypes import wintypes as w

def png(n):
    rows = b''
    for y in range(n):
        rows += b'\0'
        for x in range(n):
            d = ((x + .5 - n / 2) ** 2 + (y + .5 - n / 2) ** 2) ** .5
            rows += bytes((235, 70, 60, int(max(0, min(1, n * .45 - d + .5)) * 255)))
    chunk = lambda t, d: struct.pack('>I', len(d)) + t + d + struct.pack('>I', zlib.crc32(t + d))
    return b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', n, n, 8, 6, 0, 0, 0)) + chunk(b'IDAT', zlib.compress(rows)) + chunk(b'IEND', b'')

k = ctypes.WinDLL('kernel32', use_last_error=True)
k.BeginUpdateResourceW.restype = w.HANDLE
k.UpdateResourceW.argtypes = [w.HANDLE, ctypes.c_void_p, ctypes.c_void_p, w.WORD, ctypes.c_char_p, w.DWORD]
k.EndUpdateResourceW.argtypes = [w.HANDLE, w.BOOL]
h = k.BeginUpdateResourceW(sys.argv[1], False)
sizes = [16, 24, 32, 48, 64, 256]
group = struct.pack('<HHH', 0, 1, len(sizes))
ok = bool(h)
for i, n in enumerate(sizes, 1):
    data = png(n)
    ok = ok and k.UpdateResourceW(h, 3, i, 0, data, len(data))
    group += struct.pack('<BBBBHHIH', n % 256, n % 256, 0, 0, 1, 32, len(data), i)
ok = ok and k.UpdateResourceW(h, 14, 1, 0, group, len(group)) and k.EndUpdateResourceW(h, False)
sys.exit(0 if ok else f'icon failed: {ctypes.get_last_error()}')
