"""Trích bảng (constructor id -> tên kiểu TL) từ Lotus.exe.

tdesktop sinh hàm CreateTextSerializers(): mỗi kiểu được đăng ký bằng
    mov dword [ebp-X], <hàm Serialize_xxx>
    mov dword [ebp-X-4], <constructor id>
và hàm Serialize_xxx chép chuỗi "{ xxx" (tên kiểu) vào buffer. Tên của một hàm = chuỗi "{ xxx" được
tham chiếu đầu tiên bên trong [hàm, hàm đăng ký kế tiếp) — không đoán đầu hàm theo prologue.
    python3 -I re/scripts/tl_ids.py re/extracted/Lotus.exe > docs/lotus-tl-ids.tsv
Cột: id, tên, địa chỉ hàm serialize, địa chỉ kết thúc (hàm kế tiếp).
"""
import bisect
import os
import re
import struct
import sys

sys.path.insert(0, os.path.dirname(__file__))
from pe32 import PE

pe = PE(sys.argv[1])
d = pe.d
tva, t = pe.text()
tend = tva + len(t)

# 1) cặp đăng ký: c7 85 d32 fn ... c7 85 (d32-4) id
pairs = {}
for m in re.finditer(rb'(?=\xc7\x85(....)(....))', t, re.S):
    disp, fn = struct.unpack('<iI', m.group(1) + m.group(2))
    if not (tva <= fn < tend):
        continue
    tail = t[m.start() + 10:m.start() + 42]
    k = tail.find(b'\xc7\x85' + struct.pack('<i', disp - 4))
    if k < 0 or k > 20:
        continue
    pairs[fn] = struct.unpack_from('<I', tail, k + 6)[0]
fns = sorted(pairs)

# 2) chuỗi tên kiểu "{ name" / "{ name }" và nơi chúng được tham chiếu
owner = {}  # fn -> (địa chỉ ref sớm nhất, tên)
# lookbehind/lookahead: các chuỗi nằm sát nhau dùng chung byte NUL ranh giới
for m in re.finditer(rb'(?<=\0)\{ ([A-Za-z_][A-Za-z0-9_]*)( \})?(?=\0)', d):
    sva = pe.off2va(m.start())
    name = m.group(1).decode()
    for r in re.finditer(re.escape(struct.pack('<I', sva)), t):
        ref = tva + r.start()
        i = bisect.bisect_right(fns, ref) - 1
        if i < 0:
            continue
        fn = fns[i]
        hi = fns[i + 1] if i + 1 < len(fns) else fn + 0x8000
        if ref >= hi:
            continue
        if fn not in owner or ref < owner[fn][0]:
            owner[fn] = (ref, name)

rows = []
for i, fn in enumerate(fns):
    if fn not in owner:
        continue
    hi = fns[i + 1] if i + 1 < len(fns) else fn + 0x8000
    rows.append((owner[fn][1], pairs[fn], fn, hi))
for name, cid, fn, hi in sorted(rows):
    print(f"{cid:08x}\t{name}\t{fn:08x}\t{hi:08x}")
print(f"# {len(rows)} kiểu có tên / {len(pairs)} cặp đăng ký", file=sys.stderr)
