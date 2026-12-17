"""Tiện ích đọc PE32 tối giản (không cần pefile): ánh xạ VA <-> offset, tìm chuỗi, tìm tham chiếu imm32."""
import struct, re

class PE:
    def __init__(self, path):
        self.d = open(path, 'rb').read()
        d = self.d
        pe = struct.unpack_from('<I', d, 0x3c)[0]
        nsec = struct.unpack_from('<H', d, pe + 6)[0]
        opt = struct.unpack_from('<H', d, pe + 20)[0]
        self.base = struct.unpack_from('<I', d, pe + 24 + 28)[0]
        self.secs = []
        o = pe + 24 + opt
        for i in range(nsec):
            name = d[o:o + 8].rstrip(b'\0').decode()
            vsize, va, rsize, raw = struct.unpack_from('<IIII', d, o + 8)
            self.secs.append((name, self.base + va, vsize, raw, rsize))
            o += 40

    def sec(self, name):
        return next(s for s in self.secs if s[0] == name)

    def off2va(self, off):
        for n, va, vs, raw, rs in self.secs:
            if raw <= off < raw + rs:
                return va + off - raw

    def va2off(self, va):
        for n, sva, vs, raw, rs in self.secs:
            if sva <= va < sva + rs:
                return raw + va - sva

    def cstr_va(self, s):
        """VA mọi lần xuất hiện của chuỗi C `s` (khớp nguyên, kết thúc bằng NUL, đứng sau NUL)."""
        b = s.encode() if isinstance(s, str) else s
        return [self.off2va(m.start() + 1) for m in re.finditer(re.escape(b'\0' + b + b'\0'), self.d)]

    def text(self):
        n, va, vs, raw, rs = self.sec('.text')
        return va, self.d[raw:raw + min(vs, rs)]

    def imm_refs(self, va):
        """VA các vị trí trong .text chứa imm32 == va."""
        tva, t = self.text()
        return [tva + m.start() for m in re.finditer(re.escape(struct.pack('<I', va)), t)]
