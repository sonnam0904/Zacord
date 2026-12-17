import sys, re
src, start, end, out = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
d = bytearray(open(src,'rb').read()[start:end])
n = len(d); i = 0
pat = re.compile(b'[\xe8\xe9]')
cnt = 0
while True:
    m = pat.search(d, i)
    if not m: break
    p = m.start()
    off = p + 1  # offset after opcode
    if 0x10000 - (p % 0x10000) < 5 or p + 5 > n:
        i = p + 1; continue
    if d[p+4] in (0, 0xff):
        addr = (p + 5) & 0xffffff
        rel = (d[p+1] | d[p+2] << 8 | d[p+3] << 16)
        rel = (rel - addr) & 0xffffffff
        d[p+1] = rel & 0xff; d[p+2] = (rel >> 8) & 0xff; d[p+3] = (rel >> 16) & 0xff
        if rel & 0x800000: d[p+4] = (~d[p+4]) & 0xff
        cnt += 1
    i = p + 5
open(out,'wb').write(d); print(out, n, 'fixed', cnt)
