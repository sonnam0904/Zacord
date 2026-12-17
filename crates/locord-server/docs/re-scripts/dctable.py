import sys, struct
d = open(sys.argv[1],'rb').read()
pe = struct.unpack_from('<I', d, 0x3c)[0]
nsec = struct.unpack_from('<H', d, pe+6)[0]
opt = pe+24; base = struct.unpack_from('<I', d, opt+28)[0]
secs = []
so = opt + struct.unpack_from('<H', d, pe+20)[0]
for i in range(nsec):
    name, vs, va, rs, ro = struct.unpack_from('<8sIIII', d, so+40*i)
    secs.append((name.rstrip(b'\0').decode(), va, vs, ro, rs)); print(secs[-1], file=sys.stderr)
def off2va(o):
    for n, va, vs, ro, rs in secs:
        if ro <= o < ro+rs: return base+va+(o-ro)
def va2off(v):
    for n, va, vs, ro, rs in secs:
        if base+va <= v < base+va+max(vs,rs): return ro+(v-base-va)
for ip in sys.argv[2:]:
    o = d.find(ip.encode()+b'\0'); va = off2va(o)
    print(ip, hex(o), hex(va))
    p = 0; pat = struct.pack('<I', va)
    while True:
        p = d.find(pat, p)
        if p < 0: break
        print('  ref at', hex(p), hex(off2va(p) or 0), d[p-16:p+16].hex(' ', 4))
        p += 1
