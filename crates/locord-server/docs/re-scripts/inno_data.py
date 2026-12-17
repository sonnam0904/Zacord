import sys, struct, lzma
p, out = sys.argv[1], sys.argv[2]
d = open(p,'rb').read()
i = d.find(b'rDlPtS\xcd\xe6\xd7{\x0b*')
ver, total, offexe, uexe, crcexe, off0, off1, tcrc = struct.unpack_from('<8I', d, i+12)
assert d[off1:off1+4] == b'zlb\x1a'
raw = d[off1+4:]
props = raw[:5]
lc = props[0]%9; r=props[0]//9; lp=r%5; pb=r//5
ds = struct.unpack('<I', props[1:5])[0]
dec = lzma.LZMADecompressor(lzma.FORMAT_RAW, filters=[{'id':lzma.FILTER_LZMA1,'lc':lc,'lp':lp,'pb':pb,'dict_size':ds}])
try:
    data = dec.decompress(raw[5:])
except Exception as e:
    print('err', e); data = b''
print('unpacked', len(data), 'eof', dec.eof, 'unused', len(dec.unused_data))
open(out+'/stream.bin','wb').write(data)
