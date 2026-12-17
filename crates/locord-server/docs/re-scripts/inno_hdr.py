import sys, struct, lzma, zlib
p, out = sys.argv[1], sys.argv[2]
d = open(p,'rb').read()
i = d.find(b'rDlPtS\xcd\xe6\xd7{\x0b*')
print('table at', hex(i))
ver, total, offexe, uexe, crcexe, off0, off1, tcrc = struct.unpack_from('<8I', d, i+12)
print(ver, total, hex(offexe), uexe, hex(off0), hex(off1))
print(d[off0:off0+64])
pos = off0+64
def block(pos):
    crc, size, comp = struct.unpack_from('<IIB', d, pos); pos += 9
    raw = bytearray(); end = pos+size
    while pos < end:
        n = min(4096, end-pos-4); raw += d[pos+4:pos+4+n]; pos += 4+n
    if comp:
        props = raw[:5]
        lc = props[0]%9; r=props[0]//9; lp=r%5; pb=r//5
        ds = struct.unpack('<I', props[1:5])[0]
        dec = lzma.LZMADecompressor(lzma.FORMAT_RAW, filters=[{'id':lzma.FILTER_LZMA1,'lc':lc,'lp':lp,'pb':pb,'dict_size':ds}])
        raw = dec.decompress(bytes(raw[5:]))
    return bytes(raw), end
h, pos = block(pos); open(out+'/hdr0.bin','wb').write(h); print('hdr0', len(h))
h2, pos = block(pos); open(out+'/hdr1.bin','wb').write(h2); print('hdr1', len(h2), 'end', hex(pos))
print(d[off1:off1+16])
