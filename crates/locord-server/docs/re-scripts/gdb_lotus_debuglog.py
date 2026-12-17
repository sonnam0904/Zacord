import gdb
out = open('/tmp/claude-1000/lotusprobe/capture.txt', 'w')
inf = gdb.selected_inferior()
def qstr(ptr):
    d = int(gdb.parse_and_eval('*(unsigned long*)%d' % ptr))
    size = int(gdb.parse_and_eval('*(int*)%d' % (d + 4)))
    off = int(gdb.parse_and_eval('*(long*)%d' % (d + 16)))
    size = max(0, min(size, 200000))
    return bytes(inf.read_memory(d + off, size * 2)).decode('utf-16-le', 'replace')
class Hook(gdb.Breakpoint):
    def __init__(self, spec, reg, tag):
        super().__init__(spec); self.reg = reg; self.tag = tag
    def stop(self):
        try: out.write('[%s] %s\n' % (self.tag, qstr(int(gdb.parse_and_eval('$' + self.reg))))); out.flush()
        except Exception as e: out.write('[%s] <err %r>\n' % (self.tag, e))
        return False
class Force(gdb.Breakpoint):
    def stop(self):
        gdb.execute('set $rdi = 1'); return False
Force('Logs::SetDebugEnabled(bool)')
Hook('Logs::writeMtp(int, QString const&)', 'rsi', 'mtp')
Hook('Logs::writeDebug(char const*, int, QString const&)', 'rdx', 'dbg')
Hook('Logs::writeTcp(QString const&)', 'rdi', 'tcp')
class Args(gdb.Breakpoint):
    def __init__(self, spec, exprs, tag):
        super().__init__(spec); self.exprs = exprs; self.tag = tag
    def stop(self):
        vals = []
        for e in self.exprs:
            try: vals.append('%s=%d' % (e, int(gdb.parse_and_eval(e))))
            except Exception as ex: vals.append('%s=<%r>' % (e, ex))
        out.write('[%s] %s\n' % (self.tag, ' '.join(vals))); out.flush()
        return False
Args('MTP_p_q_inner_data_temp_dc', ['*(int*)($rsp+8)', '*(int*)($rsp+16)', '*(int*)($rsp+24)'], 'pq_temp_dc stack(nonce256ptr?,dc,expires_in)')
Args('MTP_p_q_inner_data_dc', ['*(int*)($rsp+8)', '*(int*)($rsp+16)'], 'pq_dc stack')
Args('MTP::AuthKey::setExpiresAt(int)', ['(int)$rsi'], 'setExpiresAt')
Args('MTP::AuthKey::AuthKey(MTP::AuthKey::Type, int, std::array<std::byte, 256ul> const&)', ['(int)$rsi', '(int)$rdx'], 'AuthKey(type,dc)')
