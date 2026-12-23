# SPDX-License-Identifier: MIT
# usage: rootsig.py OUT table|heap|root : a serialized version 1.0 root signature: a table of u0 to u7, the
# directly indexed heap, or u1 and u2 as root descriptors
import struct, sys
out, kind = sys.argv[1:]
UAV, TABLE, ROOT_UAV = 1, 0, 4
flags = 0x400 if kind == 'heap' else 0
if kind == 'heap': params, data = [], b''
elif kind == 'root':
    base = 24 + 2 * 12
    params = [(ROOT_UAV, 0, base), (ROOT_UAV, 0, base + 8)]; data = struct.pack('<4I', 1, 0, 2, 0)
else:
    base = 24 + 12
    params = [(TABLE, 0, base)]; data = struct.pack('<2I', 1, base + 8) + struct.pack('<5I', UAV, 8, 0, 0, 0)
part = struct.pack('<6I', 1, len(params), 24, 0, 24 + 12 * len(params) + len(data), flags) + b''.join(struct.pack('<3I', *p) for p in params) + data
blob = b'DXBC' + b'\0' * 16 + struct.pack('<3I', 1, 32 + 4 + 8 + len(part), 1) + struct.pack('<I', 36) + b'RTS0' + struct.pack('<I', len(part)) + part
open(out, 'wb').write(blob)
