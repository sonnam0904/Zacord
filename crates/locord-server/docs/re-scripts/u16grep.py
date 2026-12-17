# Tìm chuỗi UTF-16LE (bảng ngôn ngữ Qt của Lotus) trong binary, in ngữ cảnh quanh mỗi lần khớp.
#   python3 -I re/scripts/u16grep.py re/extracted/Lotus.exe "mã khóa" "kho bảo mật"
import sys,re
data=open(sys.argv[1],'rb').read()
pats=sys.argv[2:]
seen=set()
for p in pats:
    b=p.encode('utf-16le')
    for m in re.finditer(re.escape(b),data):
        s=max(0,m.start()-300); e=m.end()+400
        if (s+1)%2!=m.start()%2: s+= (m.start()-s)%2
        seg=data[s:e]
        try: t=seg.decode('utf-16le',errors='replace')
        except: continue
        t=''.join(c if c.isprintable() else '|' for c in t)
        k=t[200:260]
        if k in seen: continue
        seen.add(k); print('['+p+'@'+hex(m.start())+']',t,'\n')
