"""Bản mẫu MTProto 2.0 cho máy chủ Lotus Chat — kiểm chứng các thông số trích từ Lotus.exe.

Làm: tạo auth key (req_pq_multi → req_DH_params(RSA_PAD) → set_client_DH_params), rồi gửi
    invokeWithLayer(145, initConnection(api_id=87487539, …, auth.exportLoginToken(api_id, api_hash, [])))
và in kết quả (auth.loginToken → URL kt://login?token=… để quét QR). KHÔNG đăng nhập tài khoản nào.
    python3 -I re/scripts/lotus_mtproto_probe.py [ip] [port]
"""
import base64, hashlib, os, random, socket, struct, sys, time, zlib
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes

API_ID, API_HASH, LAYER = 87487539, '4f53ab9b5e5065446cb210724d719b81', 145
RSA_N = int.from_bytes(base64.b64decode(
    'MIIBCgKCAQEAvcRtksurNjh3/r5Ssism8mjVeGdijFJDfNL3WwjsoI/jtPXhuvXBAjGYuc7S7XJHSgxA9OUffP0FGiHEUeVn6EIbZiVaWyqY'
    'AdwdrpxsX37qlJN3jZt+OnRHhk1COp5mmZhAHYRP1gqavpbDSRa9Rp/PtC4nBuOBRTSoaP/cC41rSa/nk3wY40B1DttiK1Fnfzm9l6miIPbh'
    '35GwtKDo1Mv0RJlJ8VBz++gsRIGvt0wLXoInOEAaNarZawAJnEPtEBzdp2pWUPs5f1b2jbBWQuY+B5yLZ4aRMPd2gtybiM8VvArO7AhDMZV+'
    'TKPwhqIt/tULDxkd8bHTbVG4S+tcgQIDAQAB')[9:9 + 256], 'big')
RSA_E, RSA_FP = 65537, 0x0e889663905c9081


# ---- TL ----
def i32(v): return struct.pack('<i', v)
def u32(v): return struct.pack('<I', v)
def i64(v): return struct.pack('<q', v)
def tlb(b):
    b = b.encode() if isinstance(b, str) else b
    h = bytes([len(b)]) if len(b) < 254 else b'\xfe' + len(b).to_bytes(3, 'little')
    out = h + b
    return out + b'\0' * (-len(out) % 4)

class R:
    def __init__(s, b): s.b, s.i = b, 0
    def take(s, n): v = s.b[s.i:s.i + n]; s.i += n; return v
    def u32(s): return struct.unpack('<I', s.take(4))[0]
    def i32(s): return struct.unpack('<i', s.take(4))[0]
    def i64(s): return struct.unpack('<q', s.take(8))[0]
    def bytes(s):
        n = s.b[s.i]; s.i += 1; h = 1
        if n == 254: n = int.from_bytes(s.take(3), 'little'); h = 4
        v = s.take(n); s.take(-(h + n) % 4); return v


# ---- crypto ----
def sha1(*a): return hashlib.sha1(b''.join(a)).digest()
def sha256(*a): return hashlib.sha256(b''.join(a)).digest()
def xor(a, b): return bytes(x ^ y for x, y in zip(a, b))

def ige(data, key, iv, enc):
    ecb = Cipher(algorithms.AES(key), modes.ECB())
    f = ecb.encryptor() if enc else ecb.decryptor()
    x, y = (iv[:16], iv[16:]) if enc else (iv[16:], iv[:16])
    out = b''
    for i in range(0, len(data), 16):
        blk = data[i:i + 16]
        o = xor(f.update(xor(blk, x)), y)
        x, y = (o, blk)
        out += o
    return out

def factor(pq):
    if pq % 2 == 0: return 2
    while True:
        c, y, m = random.randrange(1, pq), random.randrange(1, pq), 128
        g = r = q = 1
        while g == 1:
            x = y
            for _ in range(r): y = (y * y + c) % pq
            k = 0
            while k < r and g == 1:
                ys = y
                for _ in range(min(m, r - k)):
                    y = (y * y + c) % pq; q = q * abs(x - y) % pq
                g = __import__('math').gcd(q, pq); k += m
            r *= 2
        if g == pq:
            while True:
                ys = (ys * ys + c) % pq; g = __import__('math').gcd(abs(x - ys), pq)
                if g > 1: break
        if g != pq: return g

RSA_MODE = os.environ.get('LOTUS_RSA', 'old')  # máy chủ Lotus chỉ nhận kiểu cũ
PQ_INNER = os.environ.get('LOTUS_PQ', 'dc')  # p_q_inner_data_dc, dc=1

def rsa_old(data):
    # Kiểu cũ (trước RSA_PAD): sha1(data) + data + đệm ngẫu nhiên tới 255 byte.
    blob = sha1(data) + data
    blob += os.urandom(255 - len(blob))
    return pow(int.from_bytes(blob, 'big'), RSA_E, RSA_N).to_bytes(256, 'big')

def rsa_pad(data):
    if RSA_MODE == 'old':
        return rsa_old(data)
    assert len(data) <= 144
    padded = data + os.urandom(192 - len(data))
    while True:
        tk = os.urandom(32)
        dwh = padded[::-1] + sha256(tk, padded)
        enc = ige(dwh, tk, b'\0' * 32, True)
        kae = xor(tk, sha256(enc)) + enc
        if int.from_bytes(kae, 'big') < RSA_N:
            return pow(int.from_bytes(kae, 'big'), RSA_E, RSA_N).to_bytes(256, 'big')


# ---- transport (abridged) ----
class Conn:
    def __init__(s, host, port):
        s.s = socket.create_connection((host, port), timeout=8)
        s.s.sendall(b'\xef')
    def send(s, b):
        n = len(b) // 4
        s.s.sendall((bytes([n]) if n < 127 else b'\x7f' + n.to_bytes(3, 'little')) + b)
    def recvn(s, n):
        out = b''
        while len(out) < n:
            c = s.s.recv(n - len(out))
            if not c: raise EOFError('đóng kết nối')
            out += c
        return out
    def recv(s):
        n = s.recvn(1)[0]
        if n == 0x7f: n = int.from_bytes(s.recvn(3), 'little')
        b = s.recvn(n * 4)
        if len(b) == 4: raise RuntimeError(f'transport error {struct.unpack("<i", b)[0]}')
        return b


class Session:
    def __init__(s, conn):
        s.c, s.seq = conn, 0
        s.time_off = 0
    def msg_id(s):
        t = time.time() + s.time_off
        mid = (int(t) << 32) | (int((t % 1) * 2 ** 32) & ~3)
        s.last = mid = max(mid, getattr(s, 'last', 0) + 4)
        return mid
    def plain(s, body):
        s.c.send(i64(0) + i64(s.msg_id()) + i32(len(body)) + body)
        r = s.c.recv(); return r[20:]

    def handshake(s):
        nonce = os.urandom(16)
        r = R(s.plain(u32(0xbe7e8ef1) + nonce))
        assert r.u32() == 0x05162463 and r.take(16) == nonce
        server_nonce = r.take(16); pq = int.from_bytes(r.bytes(), 'big')
        assert r.u32() == 0x1cb5c415; fps = [r.i64() for _ in range(r.i32())]
        assert any(f & 0xffffffffffffffff == RSA_FP for f in fps), fps
        p = factor(pq); q = pq // p; p, q = min(p, q), max(p, q)
        new_nonce = os.urandom(32)
        b = lambda v: v.to_bytes((v.bit_length() + 7) // 8, 'big')
        if PQ_INNER == 'dc':
            inner = u32(0xa9f55f95) + tlb(b(pq)) + tlb(b(p)) + tlb(b(q)) + nonce + server_nonce + new_nonce + i32(1)
        else:
            inner = u32(0x83c95aec) + tlb(b(pq)) + tlb(b(p)) + tlb(b(q)) + nonce + server_nonce + new_nonce
        enc = rsa_pad(inner)
        r = R(s.plain(u32(0xd712e4be) + nonce + server_nonce + tlb(b(p)) + tlb(b(q)) + i64(RSA_FP - (1 << 64) if RSA_FP >= 1 << 63 else RSA_FP) + tlb(enc)))
        ctor = r.u32()
        assert ctor == 0xd0e8075c, hex(ctor)
        r.take(32); ea = r.bytes()
        tk = sha1(new_nonce, server_nonce) + sha1(server_nonce, new_nonce)[:12]
        tiv = sha1(server_nonce, new_nonce)[12:] + sha1(new_nonce, new_nonce) + new_nonce[:4]
        ans = ige(ea, tk, tiv, False)
        r = R(ans[20:]); assert r.u32() == 0xb5890dba; r.take(32)
        g = r.i32(); dh_prime = int.from_bytes(r.bytes(), 'big'); g_a = int.from_bytes(r.bytes(), 'big'); st = r.i32()
        s.time_off = st - time.time()
        bb = int.from_bytes(os.urandom(256), 'big')
        g_b = pow(g, bb, dh_prime)
        data = u32(0x6643b654) + nonce + server_nonce + i64(0) + tlb(g_b.to_bytes(256, 'big'))
        data = sha1(data) + data; data += os.urandom(-len(data) % 16)
        r = R(s.plain(u32(0xf5045f1f) + nonce + server_nonce + tlb(ige(data, tk, tiv, True))))
        ctor = r.u32(); assert ctor == 0x3bcbf734, f'dh_gen trả {ctor:#x}'
        s.auth_key = pow(g_a, bb, dh_prime).to_bytes(256, 'big')
        s.key_id = sha1(s.auth_key)[-8:]
        s.salt = xor(new_nonce[:8], server_nonce[:8])
        s.session_id = os.urandom(8)
        print(f'[+] auth key OK  key_id={s.key_id.hex()}  g={g}  lệch giờ={s.time_off:+.1f}s')

    # ---- encrypted ----
    def send_enc(s, body, content=True):
        mid = s.msg_id()
        seq = s.seq * 2 + (1 if content else 0)
        if content: s.seq += 1
        plain = s.salt + s.session_id + i64(mid) + i32(seq) + i32(len(body)) + body
        plain += os.urandom(12 + (-(len(plain) + 12) % 16))
        mk = sha256(s.auth_key[88:120], plain)[8:24]
        a, b_ = sha256(mk, s.auth_key[0:36]), sha256(s.auth_key[40:76], mk)
        key, iv = a[:8] + b_[8:24] + a[24:32], b_[:8] + a[8:24] + b_[24:32]
        s.c.send(s.key_id + mk + ige(plain, key, iv, True))
        return mid
    def recv_enc(s):
        d = s.c.recv(); mk = d[8:24]
        a, b_ = sha256(mk, s.auth_key[8:44]), sha256(s.auth_key[48:84], mk)
        key, iv = a[:8] + b_[8:24] + a[24:32], b_[:8] + a[8:24] + b_[24:32]
        p = ige(d[24:], key, iv, False)
        assert sha256(s.auth_key[96:128], p)[8:24] == mk, 'msg_key sai'
        n = struct.unpack_from('<i', p, 28)[0]
        return struct.unpack_from('<q', p, 16)[0], p[32:32 + n]


def walk(s, body, want, out):
    """Duyệt msg_container / rpc_result / gzip, ghi kết quả của msg_id `want` vào out."""
    r = R(body); c = r.u32()
    if c == 0x73f1f8dc:
        for _ in range(r.i32()):
            mid = r.i64(); r.i32(); n = r.i32(); walk(s, r.take(n), want, out)
    elif c == 0xf35c6d01:
        req = r.i64(); rest = r.b[r.i:]
        if struct.unpack_from('<I', rest)[0] == 0x3072cfa1:
            rest = zlib.decompress(R(rest[4:]).bytes(), 15 + 32)
        if req == want: out.append(rest)
    elif c == 0xedab447b:
        r.i64(); r.i32(); r.i32(); s.salt = r.take(8); out.append(('retry', 'bad_server_salt'))
    elif c == 0xa7eff811:
        r.i64(); r.i32(); code = r.i32(); out.append(('retry', f'bad_msg_notification {code}'))
    elif c == 0x9ec20908:
        r.i64(); r.i64(); s.salt = r.take(8)
        print('[i] new_session_created')
    else:
        print(f'[i] bỏ qua {c:#010x}')


def call(s, query):
    for attempt in range(3):
        mid = s.send_enc(query)
        out, t0 = [], time.time()
        while not out and time.time() - t0 < 15:
            walk(s, s.recv_enc()[1], mid, out)
        if out and isinstance(out[0], tuple):
            print('[i] gửi lại vì', out[0][1]); continue
        return out[0] if out else None


def main():
    host = sys.argv[1] if len(sys.argv) > 1 else '45.124.92.190'
    port = int(sys.argv[2]) if len(sys.argv) > 2 else 443
    s = Session(Conn(host, port))
    s.handshake()
    export = u32(0xb1b41517) + i32(API_ID) + tlb(API_HASH) + u32(0x1cb5c415) + i32(0)
    init = (u32(0x785188b8) + i32(0) + i32(API_ID) + tlb('Locord') + tlb('Linux') + tlb('4.0.0') + tlb('vi')
            + tlb('tdesktop') + tlb('vi') + export)
    res = call(s, u32(0xda9b0d0d) + i32(LAYER) + init)
    r = R(res); c = r.u32()
    if c == 0x629f1980:
        exp = r.i32(); tok = r.bytes()
        print(f'[+] auth.loginToken  hết hạn sau {exp - int(time.time() + s.time_off)}s')
        print('    QR = kt://login?token=' + base64.urlsafe_b64encode(tok).decode())  # giữ '=' như Qt Base64UrlEncoding
    elif c == 0x2144ca19:
        code = r.i32(); print(f'[!] rpc_error {code} {r.bytes().decode()}')
    else:
        print(f'[?] trả về {c:#010x} ({len(res)} byte)')


if __name__ == '__main__':
    main()
