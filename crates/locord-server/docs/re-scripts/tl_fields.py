"""Dựng lại danh sách trường của kiểu TL Lotus từ các hàm Serialize_xxx (debug-dump) trong Lotus.exe.

Mỗi hàm: (stage != 0 ? ",\\n" : "{ name\\n") rồi rẽ nhánh theo stage (bảng nhảy hoặc chuỗi sub/je).
Nhánh stage k chép "  <field>: " (hoặc "  <field>: [ SKIPPED BY BIT n IN FIELD f ]") rồi đẩy mã kiểu
(`mov [ebp+0xc], imm32` → types.push_back, kế tiếp là vtypes cho vector).
    python3 -I re/scripts/tl_fields.py re/extracted/Lotus.exe docs/lotus-tl-ids.tsv [tên ...] > docs/lotus-tl-schema.txt
"""
import sys, re, struct, subprocess, os
sys.path.insert(0, os.path.dirname(__file__))
from pe32 import PE

exe, tsv = sys.argv[1], sys.argv[2]
want = set(sys.argv[3:])
pe = PE(exe)
rows = [l.split('\t') for l in open(tsv) if not l.startswith('#')]
ids = {int(r[0], 16): r[1] for r in rows}
fns = sorted((int(r[2], 16), r[1], int(r[0], 16), int(r[3], 16)) for r in rows)
BARE = {0xa8509bda: 'int', 0x22076cba: 'long', 0x2210c154: 'double', 0xb5286e24: 'string', 0xebefb69e: 'bytes',
        0x4bb5362b: 'int128', 0x0929c32f: 'int256', 0x1cb5c415: 'vector', 0xf3cb2f4b: 'flags',
        0x997275b5: 'true', 0x3fedd339: 'true', 0xbc799737: 'Bool(false)'}

def tname(v):
    return BARE.get(v) or ids.get(v) or f'0x{v:08x}'

def cstr(va):
    o = pe.va2off(va)
    if o is None:
        return None
    e = pe.d.find(b'\0', o, o + 300)
    try:
        return pe.d[o:e].decode()
    except UnicodeDecodeError:
        return None


def classify(types):
    """types.push_back / vtypes.push_back theo thứ tự: [type, vtype, ...]. type=0 → boxed (đọc id động);
    type=0 + vtype≠0 → Vector<vtype>; không push gì → cờ true."""
    if not types:
        return 'true'
    t0 = types[0]
    v0 = types[1] if len(types) > 1 else 0
    if t0 == 0:
        return f'Vector<{tname(v0)}>' if v0 else 'Object'
    if BARE.get(t0) == 'vector':
        return f'Vector<{tname(v0)}>' if v0 else 'Vector<Object>'
    return tname(t0)

INS = re.compile(r'^\s*([0-9a-f]+):\s+(\S+)\s*(.*)$')

def disasm(lo, hi):
    out = subprocess.run(['objdump', '-d', '-M', 'intel', '--no-show-raw-insn', f'--start-address={lo:#x}',
                          f'--stop-address={hi:#x}', exe], capture_output=True, text=True).stdout
    ins = []
    for line in out.splitlines():
        m = INS.match(line)
        if m:
            ins.append((int(m.group(1), 16), m.group(2), m.group(3).split('#')[0].strip()))
    return ins

def target(ops):
    m = re.match(r'^(?:0x)?([0-9a-f]+)\b', ops)
    return int(m.group(1), 16) if m else None

def analyse(fn, hi, name):
    ins = disasm(fn, hi)
    at = {a: i for i, (a, _, _) in enumerate(ins)}
    # --- stage dispatch ---
    stages = {}
    for i, (a, mn, ops) in enumerate(ins):
        m = re.search(r'\[e(.)x\*4\+0x([0-9a-f]+)\]', ops)
        if mn == 'jmp' and m:
            n = None
            for j in range(i - 1, max(i - 14, 0), -1):
                mm = re.match(r'e.x,0x([0-9a-f]+)$', ins[j][2].replace(' ', ''))
                if ins[j][1] == 'cmp' and mm:
                    n = int(mm.group(1), 16)
                    break
            tbl = pe.va2off(int(m.group(2), 16))
            for k in range(n + 1 if n is not None else 96):
                v = struct.unpack_from('<I', pe.d, tbl + 4 * k)[0]
                if n is None and not (fn <= v < hi):
                    break  # bảng không có cmp giới hạn: dừng khi mục trỏ ra ngoài hàm
                stages[k] = v
            break
    if not stages:
        acc, reg, k0 = 0, None, None
        for i, (a, mn, ops) in enumerate(ins):
            o = ops.replace(' ', '')
            m = re.match(r'(e..),0x([0-9a-f]+)$', o)
            if mn == 'sub' and m and i + 1 < len(ins) and ins[i + 1][1] == 'je':
                if reg is None and int(m.group(2), 16) != 0:
                    continue
                if reg is not None and m.group(1) != reg:
                    break
                reg = m.group(1)
                acc += int(m.group(2), 16)
                stages[acc] = target(ins[i + 1][2])
            elif mn == 'dec' and reg and o == reg and i + 1 < len(ins) and ins[i + 1][1] == 'je':
                acc += 1
                stages[acc] = target(ins[i + 1][2])
            elif reg and mn not in ('sub', 'je', 'dec'):
                # fallthrough = stage tiếp theo (hoặc "}")
                stages[acc + 1] = a
                break
    fields = []
    if not stages:
        # Hàm 1 trường: không có rẽ nhánh theo stage → quét tuyến tính theo địa chỉ.
        cur = None
        for i, (a, mn, ops) in enumerate(ins):
            for mm in re.finditer(r'ds:0x([0-9a-f]{6,8})|\[0x([0-9a-f]{6,8})\]', ops):
                s_ = cstr(int(mm.group(1) or mm.group(2), 16))
                if s_ and s_.startswith('  ') and ':' in s_:
                    nm = s_.strip().split(':')[0].strip()
                    if cur is None or cur[0] != nm:
                        cur = [nm, '', []]
                        fields.append(cur)
                    if 'SKIPPED BY BIT' in s_ or 'BY BIT' in s_:
                        mb = re.search(r'BIT (\d+) IN FIELD (\w+)', s_)
                        if mb:
                            cur[1] = f'{mb.group(2)}.{mb.group(1)}?'
            m = re.match(r'DWORDPTR(\[ebp[-+]0x[0-9a-f]+\]),0x([0-9a-f]+)$', ops.replace(' ', ''))
            if cur and mn == 'mov' and m:
                imm = int(m.group(2), 16)
                if imm in BARE or imm in ids or imm == 0:
                    cur[2].append(imm)
        out = []
        for nm, cond, types in fields:
            out.append((nm, cond, classify(types)))
        return out
    for k in sorted(stages):
        start = stages[k]
        seen, work, fname, types, skip = set(), [start], None, [], None
        steps = 0
        while work and steps < 400:
            a = work.pop(0)
            if a not in at or a in seen:
                continue
            i = at[a]
            while i < len(ins) and steps < 400:
                a, mn, ops = ins[i]
                if a in seen:
                    break
                seen.add(a)
                steps += 1
                for mm in re.finditer(r'ds:0x([0-9a-f]{6,8})|\[0x([0-9a-f]{6,8})\]', ops):
                    s = cstr(int(mm.group(1) or mm.group(2), 16))
                    if s and s.startswith('  ') and ':' in s and fname is None:
                        fname = s
                    if s and 'SKIPPED BY BIT' in s:
                        skip = s
                m = re.match(r'DWORDPTR(\[ebp[-+]0x[0-9a-f]+\]),0x([0-9a-f]+)$', ops.replace(' ', ''))
                if mn == 'mov' and m:
                    slot = m.group(1)
                    # chỉ tính khi ngay sau đó lấy địa chỉ ô này để push_back (types / vtypes)
                    imm = int(m.group(2), 16)
                    if (imm and (imm in BARE or imm in ids)) or slot == '[ebp+0xc]' or any(ins[j][1] == 'lea' and ins[j][2].replace(' ', '').endswith(',' + slot)
                           for j in range(i + 1, min(i + 4, len(ins)))) or any(
                           ins[j][1] == 'lea' and ins[j][2].replace(' ', '').endswith(',' + slot)
                           for j in range(max(i - 3, 0), i)):
                        types.append(int(m.group(2), 16))
                if mn == 'ret':
                    break
                if mn == 'jmp':
                    t = target(ops)
                    if t:
                        work.insert(0, t)
                    break
                if mn.startswith('j'):
                    t = target(ops)
                    if t:
                        work.append(t)
                i += 1
        if fname is None:
            if types or k == max(stages):
                pass
            continue
        fname = fname.strip().rstrip(':').strip()
        if skip:
            mm = re.search(r'BIT (\d+) IN FIELD (\w+)', skip)
            cond = f'{mm.group(2)}.{mm.group(1)}?' if mm else '?'
        else:
            cond = ''
        fields.append((fname, cond, classify(types)))
    return fields

for fn, name, cid, hi in fns:
    if want and name not in want:
        continue
    try:
        fields = analyse(fn, hi, name)
    except Exception as e:
        print(f'{name}#{cid:08x} ERROR {e}')
        continue
    parts = ' '.join(f"{n}:{c}{t}" for n, c, t in fields)
    print(f'{name.replace("_", ".", 1) if "_" in name else name}#{cid:08x} {parts}')
