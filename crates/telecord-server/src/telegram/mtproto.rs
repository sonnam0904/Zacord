// SPDX-License-Identifier: GPL-3.0-or-later
//
// MTProto 2.0 tới máy chủ Telegram (TCP abridged) — cùng khung với lớp MTProto của locord-server (Lotus
// Chat là bản fork của Telegram), khác ở bước tạo khoá: Telegram bắt buộc RSA_PAD và client phải kiểm tra
// đầy đủ câu trả lời của máy chủ (nonce, số nguyên tố DH, new_nonce_hash).
//
//   Client::connect(dc, addr, auth_key?, api_id) — tạo auth key nếu chưa có
//   client.invoke(json)                           — gửi RPC theo tên trong schema, chờ kết quả (tự gửi lại
//                                                   khi bad_server_salt / lệch giờ). Lần gọi đầu của mỗi kết
//                                                   nối bọc invokeWithLayer(initConnection…)
//   updates                                       — mọi bản tin không phải kết quả RPC đẩy qua channel
//
// Một luồng đọc nền giải mã gói; một luồng phụ gửi msgs_ack + ping_delay_disconnect định kỳ.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use num_bigint::BigUint;
use serde_json::Value;

use super::RSA_PUBLIC_KEYS;
use crate::crypto::{self, RsaKey};
use crate::tl::{self, Reader, Writer};

/// Log chi tiết khi đặt biến môi trường TELEGRAM_DEBUG.
macro_rules! tg_dbg {
    ($($t:tt)*) => {
        if std::env::var_os("TELEGRAM_DEBUG").is_some() {
            eprintln!("telegram: {}", format!($($t)*));
        }
    };
}

const RPC_TIMEOUT: Duration = Duration::from_secs(40);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.code, self.message)
    }
}

impl RpcError {
    pub fn new(code: i32, message: impl Into<String>) -> RpcError {
        RpcError { code, message: message.into() }
    }

    /// Số ở cuối mã lỗi: `FLOOD_WAIT_17` → 17, `USER_MIGRATE_5` → 5.
    pub fn number(&self, prefix: &str) -> Option<i64> {
        self.message.strip_prefix(prefix)?.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
    }
}

fn local_err(m: impl Into<String>) -> RpcError {
    RpcError { code: -1, message: m.into() }
}

// ---- transport ------------------------------------------------------------------------------

fn send_frame(s: &mut TcpStream, payload: &[u8]) -> std::io::Result<()> {
    let n = payload.len() / 4;
    let mut buf = if n < 127 { vec![n as u8] } else { vec![0x7f, n as u8, (n >> 8) as u8, (n >> 16) as u8] };
    buf.extend_from_slice(payload);
    s.write_all(&buf)
}

fn recv_frame(s: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut h = [0u8; 1];
    s.read_exact(&mut h)?;
    let n = if h[0] == 0x7f {
        let mut l = [0u8; 3];
        s.read_exact(&mut l)?;
        l[0] as usize | (l[1] as usize) << 8 | (l[2] as usize) << 16
    } else {
        h[0] as usize
    };
    let mut b = vec![0u8; n * 4];
    s.read_exact(&mut b)?;
    if b.len() == 4 {
        // Lỗi transport: -404 = auth key không tồn tại ở DC này, -429 = gửi quá dồn.
        let code = i32::from_le_bytes(b[..4].try_into().unwrap());
        return Err(std::io::Error::other(format!("lỗi transport {code}")));
    }
    Ok(b)
}

fn now_secs_f() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn dial(addr: &str) -> Result<TcpStream, RpcError> {
    use std::net::ToSocketAddrs;
    let target = addr
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next())
        .ok_or_else(|| local_err(format!("địa chỉ máy chủ không hợp lệ: {addr}")))?;
    let mut stream = TcpStream::connect_timeout(&target, CONNECT_TIMEOUT)
        .map_err(|e| local_err(format!("không kết nối được máy chủ Telegram ({addr}): {e}")))?;
    stream.set_nodelay(true).ok();
    stream.write_all(&[0xef]).map_err(|e| local_err(e.to_string()))?;
    Ok(stream)
}

// ---- phát hiện kết nối chết -------------------------------------------------------------------

/// Kết nối có thể chết mà hệ điều hành chưa biết (gói bị chặn / rơi giữa đường: TCP gửi lại âm thầm tới 15 phút).
/// Im lặng một lúc → ping; ping xong vẫn không nhận được byte nào → coi như chết để nối lại.
struct Watch(Mutex<(Instant, Option<Instant>)>); // (lần nhận gần nhất, lần ping dò gần nhất)

#[derive(Debug, PartialEq)]
enum Pulse {
    Fine,
    Ping,
    Dead,
}

impl Watch {
    fn new() -> Self {
        Watch(Mutex::new((Instant::now(), None)))
    }

    fn heard(&self) {
        *self.0.lock().unwrap() = (Instant::now(), None);
    }

    /// `waiting` = cỡ (byte) của yêu cầu lớn nhất đang chờ trả lời; None = không có yêu cầu nào.
    fn pulse(&self, now: Instant, waiting: Option<usize>) -> Pulse {
        let mut w = self.0.lock().unwrap();
        match w.1 {
            // Đang đẩy một phần tệp lớn: ping phải xếp hàng sau nó → chờ lâu hơn.
            Some(ping) if now.duration_since(ping) >= Duration::from_secs(if waiting.unwrap_or(0) > 64 << 10 { 30 } else { 10 }) => Pulse::Dead,
            Some(_) => Pulse::Fine,
            None if now.duration_since(w.0) >= Duration::from_secs(if waiting.is_some() { 6 } else { 30 }) => {
                w.1 = Some(now);
                Pulse::Ping
            }
            None => Pulse::Fine,
        }
    }
}

/// Luồng đọc báo cho `Watch` mỗi khi có byte về (không đợi trọn gói: gói lớn trên mạng chậm vẫn là còn sống).
struct Heard<'a>(&'a mut TcpStream, &'a Watch);

impl Read for Heard<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1.heard();
        Ok(n)
    }
}

// ---- tạo auth key ---------------------------------------------------------------------------

struct Plain {
    stream: TcpStream,
    last: i64,
}

impl Plain {
    fn msg_id(&mut self) -> i64 {
        let t = now_secs_f();
        let id = (((t as i64) << 32) | (((t.fract() * 4294967296.0) as i64) & !3)).max(self.last + 4);
        self.last = id;
        id
    }
    fn call(&mut self, body: &[u8]) -> Result<Vec<u8>, RpcError> {
        let mut w = Writer::default();
        w.i64(0).i64(self.msg_id()).i32(body.len() as i32).raw(body);
        send_frame(&mut self.stream, &w.0).map_err(|e| local_err(format!("gửi: {e}")))?;
        let r = recv_frame(&mut self.stream).map_err(|e| local_err(format!("nhận: {e}")))?;
        Ok(r.get(20..).unwrap_or_default().to_vec())
    }
}

fn be_trim(v: u64) -> Vec<u8> {
    v.to_be_bytes().iter().skip_while(|&&b| b == 0).copied().collect()
}

/// Tạo auth key mới ở DC `dc`. Trả (auth_key, server_salt, lệch giờ với máy chủ, stream).
/// Trình tự: https://core.telegram.org/mtproto/auth_key (cùng các bước của GramJS Authenticator).
fn create_auth_key(stream: TcpStream, dc: i32) -> Result<([u8; 256], i64, f64, TcpStream), RpcError> {
    stream.set_read_timeout(Some(RPC_TIMEOUT)).ok();
    let mut p = Plain { stream, last: 0 };
    let nonce = crypto::random_bytes(16);
    // req_pq_multi
    let res = p.call(&Writer::new(0xbe7e8ef1).raw(&nonce).0)?;
    let mut r = Reader::new(&res);
    let bad = |e: tl::TlError| local_err(format!("resPQ: {e}"));
    if r.u32().map_err(bad)? != 0x05162463 || r.take(16).map_err(bad)? != nonce.as_slice() {
        return Err(local_err("resPQ không hợp lệ"));
    }
    let server_nonce = r.take(16).map_err(bad)?.to_vec();
    let pq_b = r.bytes().map_err(bad)?;
    if pq_b.is_empty() || pq_b.len() > 8 {
        return Err(local_err("resPQ: pq không hợp lệ"));
    }
    let pq = pq_b.iter().fold(0u64, |a, b| a << 8 | *b as u64);
    if pq < 15 || pq % 2 == 0 || pq >> 63 != 0 {
        return Err(local_err("resPQ: pq không hợp lệ"));
    }
    r.u32().map_err(bad)?;
    let fps: Vec<i64> = (0..r.i32().map_err(bad)?).filter_map(|_| r.i64().ok()).collect();
    let key = RSA_PUBLIC_KEYS
        .iter()
        .map(|k| RsaKey::from_pem(k))
        .find(|k| fps.contains(&k.fingerprint))
        .ok_or_else(|| local_err(format!("máy chủ không dùng khoá RSA nào đã biết: {fps:x?}")))?;
    let (pp, qq) = crypto::factor_pq(pq);
    let new_nonce = crypto::random_bytes(32);
    // p_q_inner_data_dc pq p q nonce server_nonce new_nonce dc
    let mut inner = Writer::new(0xa9f55f95);
    inner.bytes(pq_b).bytes(&be_trim(pp)).bytes(&be_trim(qq)).raw(&nonce).raw(&server_nonce).raw(&new_nonce).i32(dc);
    let enc = key.encrypt_pad(&inner.0);
    // req_DH_params
    let mut req = Writer::new(0xd712e4be);
    req.raw(&nonce).raw(&server_nonce).bytes(&be_trim(pp)).bytes(&be_trim(qq)).i64(key.fingerprint).bytes(&enc);
    let res = p.call(&req.0)?;
    let mut r = Reader::new(&res);
    let bad = |e: tl::TlError| local_err(format!("server_DH_params: {e}"));
    let ctor = r.u32().map_err(bad)?;
    if ctor != 0xd0e8075c {
        return Err(local_err(format!("req_DH_params bị từ chối ({ctor:#010x})")));
    }
    if r.take(16).map_err(bad)? != nonce.as_slice() || r.take(16).map_err(bad)? != server_nonce.as_slice() {
        return Err(local_err("server_DH_params: nonce không khớp"));
    }
    let ea = r.bytes().map_err(bad)?;
    if ea.len() % 16 != 0 || ea.len() < 32 {
        return Err(local_err("server_DH_params: độ dài không hợp lệ"));
    }
    let h1 = crypto::sha1(&[&new_nonce, &server_nonce]);
    let h2 = crypto::sha1(&[&server_nonce, &new_nonce]);
    let h3 = crypto::sha1(&[&new_nonce, &new_nonce]);
    let mut tk = [0u8; 32];
    tk[..20].copy_from_slice(&h1);
    tk[20..].copy_from_slice(&h2[..12]);
    let mut tiv = [0u8; 32];
    tiv[..8].copy_from_slice(&h2[12..]);
    tiv[8..28].copy_from_slice(&h3);
    tiv[28..].copy_from_slice(&new_nonce[..4]);
    let ans = crypto::ige(ea, &tk, &tiv, false);
    let mut r = Reader::new(&ans[20..]);
    // server_DH_inner_data nonce server_nonce g dh_prime g_a server_time
    if r.u32().map_err(bad)? != 0xb5890dba
        || r.take(16).map_err(bad)? != nonce.as_slice()
        || r.take(16).map_err(bad)? != server_nonce.as_slice()
    {
        return Err(local_err("server_DH_inner_data sai"));
    }
    let g = r.i32().map_err(bad)? as u32;
    let dh_prime = BigUint::from_bytes_be(r.bytes().map_err(bad)?);
    let g_a = BigUint::from_bytes_be(r.bytes().map_err(bad)?);
    let server_time = r.i32().map_err(bad)? as f64;
    // SHA-1 đứng đầu câu trả lời phải khớp phần dữ liệu (không tính đệm).
    if ans[..20] != crypto::sha1(&[&ans[20..20 + r.i]]) {
        return Err(local_err("server_DH_inner_data: sai mã băm"));
    }
    if !crypto::good_dh_prime(&dh_prime, g) {
        return Err(local_err("máy chủ gửi tham số Diffie-Hellman không an toàn"));
    }
    // 2^{2048-64} < g_a, g_b < dh_prime - 2^{2048-64}
    let margin = BigUint::from(1u32) << (2048 - 64);
    let in_range = |v: &BigUint| *v > margin && *v < &dh_prime - &margin;
    if !in_range(&g_a) {
        return Err(local_err("máy chủ gửi g_a ngoài khoảng cho phép"));
    }
    let time_offset = server_time - now_secs_f();
    let (b, g_b) = loop {
        let b = BigUint::from_bytes_be(&crypto::random_bytes(256));
        let g_b = BigUint::from(g).modpow(&b, &dh_prime);
        if in_range(&g_b) {
            break (b, g_b);
        }
    };
    let key_bytes = crypto::left_pad(&g_a.modpow(&b, &dh_prime).to_bytes_be(), 256);
    let mut auth_key = [0u8; 256];
    auth_key.copy_from_slice(&key_bytes);
    // client_DH_inner_data nonce server_nonce retry_id g_b
    let mut data = Writer::new(0x6643b654);
    data.raw(&nonce).raw(&server_nonce).i64(0).bytes(&crypto::left_pad(&g_b.to_bytes_be(), 256));
    let mut blob = crypto::sha1(&[&data.0]).to_vec();
    blob.extend_from_slice(&data.0);
    let pad = (16 - blob.len() % 16) % 16;
    blob.extend(crypto::random_bytes(pad));
    // set_client_DH_params
    let mut req = Writer::new(0xf5045f1f);
    req.raw(&nonce).raw(&server_nonce).bytes(&crypto::ige(&blob, &tk, &tiv, true));
    let res = p.call(&req.0)?;
    let mut r = Reader::new(&res);
    let ctor = r.u32().map_err(bad)?;
    if ctor != 0x3bcbf734 {
        return Err(local_err(format!("dh_gen thất bại ({ctor:#010x})")));
    }
    // dh_gen_ok nonce server_nonce new_nonce_hash1 = 16 byte cuối của SHA1(new_nonce + 0x01 + auth_key_aux_hash)
    let key_sha = crypto::sha1(&[&auth_key]);
    let expect = crypto::sha1(&[&new_nonce, &[1u8], &key_sha[..8]]);
    if r.take(16).map_err(bad)? != nonce.as_slice()
        || r.take(16).map_err(bad)? != server_nonce.as_slice()
        || r.take(16).map_err(bad)? != &expect[4..20]
    {
        return Err(local_err("dh_gen_ok: mã xác nhận không khớp"));
    }
    let salt_bytes: Vec<u8> = new_nonce[..8].iter().zip(&server_nonce[..8]).map(|(a, b)| a ^ b).collect();
    let salt = i64::from_le_bytes(salt_bytes.try_into().unwrap());
    p.stream.set_read_timeout(None).ok();
    Ok((auth_key, salt, time_offset, p.stream))
}

// ---- phiên mã hoá ---------------------------------------------------------------------------

type Waiter = Sender<Result<Vec<u8>, RpcError>>;

struct Pending {
    body: Vec<u8>,
    tx: Waiter,
}

struct State {
    salt: i64,
    seq: i32,
    last_msg_id: i64,
    time_offset: f64,
    pending: HashMap<i64, Pending>,
    acks: Vec<i64>,
}

/// Thông tin thiết bị gửi trong initConnection (hiện ở Cài đặt → Thiết bị của Telegram).
#[derive(Clone)]
pub struct AppInfo {
    pub api_id: i32,
    pub device: String,
    pub system: String,
    pub version: String,
}

pub struct Client {
    pub dc: i32,
    pub auth_key: [u8; 256],
    key_id: [u8; 8],
    session_id: i64,
    app: AppInfo,
    writer: Mutex<TcpStream>,
    st: Mutex<State>,
    inited: AtomicBool,
    watch: Watch,
    alive: AtomicBool,
}

impl Client {
    /// Kết nối DC `dc` ở `addr`. `auth_key` = None → tạo khoá mới (chưa gắn tài khoản nào).
    pub fn connect(dc: i32, addr: &str, auth_key: Option<[u8; 256]>, app: AppInfo) -> Result<(Arc<Client>, Receiver<Value>), RpcError> {
        let stream = dial(addr)?;
        let (auth_key, salt, time_offset, stream) = match auth_key {
            // Khoá đã lưu: chưa biết salt → gửi 0, máy chủ trả bad_server_salt kèm salt đúng rồi tự gửi lại.
            Some(k) => (k, 0, 0.0, stream),
            None => {
                let made = create_auth_key(stream, dc)?;
                tg_dbg!("đã tạo auth key ở DC {dc}, lệch giờ {:+.1}s", made.2);
                made
            }
        };
        let key_id: [u8; 8] = crypto::sha1(&[&auth_key])[12..20].try_into().unwrap();
        let session_id = i64::from_le_bytes(crypto::random_bytes(8).try_into().unwrap());
        let reader = stream.try_clone().map_err(|e| local_err(e.to_string()))?;
        let client = Arc::new(Client {
            dc,
            auth_key,
            key_id,
            session_id,
            app,
            writer: Mutex::new(stream),
            st: Mutex::new(State { salt, seq: 0, last_msg_id: 0, time_offset, pending: HashMap::new(), acks: Vec::new() }),
            inited: AtomicBool::new(false),
            watch: Watch::new(),
            alive: AtomicBool::new(true),
        });
        let (utx, urx) = channel();
        let c = client.clone();
        std::thread::spawn(move || c.read_loop(reader, utx));
        let c = Arc::downgrade(&client);
        std::thread::spawn(move || Client::keepalive(c));
        Ok((client, urx))
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn close(&self) {
        self.alive.store(false, Ordering::SeqCst);
        if let Ok(w) = self.writer.lock() {
            let _ = w.shutdown(std::net::Shutdown::Both);
        }
    }

    fn next_msg_id(st: &mut State) -> i64 {
        let t = now_secs_f() + st.time_offset;
        let id = (((t as i64) << 32) | (((t.fract() * 4294967296.0) as i64) & !3)).max(st.last_msg_id + 4);
        st.last_msg_id = id;
        id
    }

    /// Mã hoá + gửi một bản tin. `content` = cần máy chủ ack (RPC); ack/ping thì false.
    fn send_locked(&self, st: &mut State, body: &[u8], content: bool) -> Result<i64, RpcError> {
        let msg_id = Self::next_msg_id(st);
        let seq = st.seq * 2 + content as i32;
        if content {
            st.seq += 1;
        }
        let mut plain = Writer::default();
        plain.i64(st.salt).i64(self.session_id).i64(msg_id).i32(seq).i32(body.len() as i32).raw(body);
        let pad = 12 + (16 - (plain.0.len() + 12) % 16) % 16;
        plain.raw(&crypto::random_bytes(pad));
        let mk = crypto::sha256(&[&self.auth_key[88..120], &plain.0]);
        let msg_key = &mk[8..24];
        let (key, iv) = crypto::msg_key_aes(&self.auth_key, msg_key, 0);
        let mut pkt = self.key_id.to_vec();
        pkt.extend_from_slice(msg_key);
        pkt.extend(crypto::ige(&plain.0, &key, &iv, true));
        let mut w = self.writer.lock().unwrap();
        send_frame(&mut w, &pkt).map_err(|e| {
            self.alive.store(false, Ordering::SeqCst);
            let _ = w.shutdown(std::net::Shutdown::Both); // luồng đọc dừng theo → báo lỗi cho các yêu cầu đang chờ
            local_err(format!("gửi: {e}"))
        })?;
        Ok(msg_id)
    }

    fn flush_acks(&self, st: &mut State) {
        if st.acks.is_empty() {
            return;
        }
        let ids = std::mem::take(&mut st.acks);
        let mut w = Writer::new(0x62d6b459);
        w.vec_i64(&ids);
        let _ = self.send_locked(st, &w.0, false);
    }

    /// invokeWithLayer(layer, initConnection(api_id, thiết bị…, query)) — lần gọi đầu của mỗi kết nối.
    fn wrap_init(&self, query: &[u8]) -> Vec<u8> {
        let mut w = Writer::new(0xda9b0d0d);
        w.i32(tl::schema().layer);
        w.u32(0xc1cd5ea9).i32(0).i32(self.app.api_id);
        w.string(&self.app.device).string(&self.app.system).string(&self.app.version);
        // system_lang_code / lang_pack (rỗng: client tự dịch giao diện) / lang_code
        w.string("vi").string("").string("vi");
        w.raw(query);
        w.0
    }

    /// Gọi RPC (byte của request), chờ kết quả thô (đã bỏ rpc_result và gzip).
    pub fn invoke_raw(&self, query: &[u8]) -> Result<Vec<u8>, RpcError> {
        if !self.is_alive() {
            return Err(local_err("mất kết nối tới máy chủ Telegram"));
        }
        let body = if self.inited.swap(true, Ordering::SeqCst) { query.to_vec() } else { self.wrap_init(query) };
        let (tx, rx) = channel();
        {
            let mut st = self.st.lock().unwrap();
            self.flush_acks(&mut st);
            let id = self.send_locked(&mut st, &body, true)?;
            st.pending.insert(id, Pending { body, tx });
        }
        match rx.recv_timeout(RPC_TIMEOUT) {
            Ok(r) => r,
            Err(RecvTimeoutError::Timeout) => Err(local_err("máy chủ Telegram không trả lời (hết 40 giây)")),
            Err(RecvTimeoutError::Disconnected) => Err(local_err("mất kết nối tới máy chủ Telegram")),
        }
    }

    /// Gọi hàm `{"_": "tên.hàm", tham số…}` rồi giải mã kết quả theo schema.
    pub fn invoke(&self, query: &Value) -> Result<Value, RpcError> {
        let name = query["_"].as_str().unwrap_or("");
        let body = tl::encode(query).map_err(|e| local_err(format!("dựng {name}: {e}")))?;
        let raw = self.invoke_raw(&body)?;
        tl::decode_result(name, &raw).map_err(|e| local_err(format!("giải mã kết quả {name}: {e}")))
    }

    fn resend(&self, st: &mut State, old: i64) {
        if let Some(p) = st.pending.remove(&old) {
            match self.send_locked(st, &p.body, true) {
                Ok(id) => {
                    st.pending.insert(id, p);
                }
                Err(e) => {
                    let _ = p.tx.send(Err(e));
                }
            }
        }
    }

    fn decrypt(&self, pkt: &[u8]) -> Option<Vec<u8>> {
        if pkt.len() < 24 + 32 || (pkt.len() - 24) % 16 != 0 || pkt[..8] != self.key_id {
            return None;
        }
        let msg_key = &pkt[8..24];
        let (key, iv) = crypto::msg_key_aes(&self.auth_key, msg_key, 8);
        let plain = crypto::ige(&pkt[24..], &key, &iv, false);
        let check = crypto::sha256(&[&self.auth_key[96..128], &plain]);
        // Bản tin phải thuộc đúng phiên này.
        (check[8..24] == *msg_key && plain[8..16] == self.session_id.to_le_bytes()).then_some(plain)
    }

    fn read_loop(self: Arc<Self>, mut stream: TcpStream, updates: Sender<Value>) {
        while self.is_alive() {
            let pkt = match recv_frame(&mut Heard(&mut stream, &self.watch)) {
                Ok(p) => p,
                Err(e) => {
                    if self.is_alive() {
                        eprintln!("telegram: kết nối DC {} đóng: {e}", self.dc);
                    }
                    break;
                }
            };
            let Some(plain) = self.decrypt(&pkt) else {
                eprintln!("telegram: gói không giải mã được (msg_key / phiên sai) — bỏ qua");
                continue;
            };
            let msg_id = i64::from_le_bytes(plain[16..24].try_into().unwrap());
            let seq = i32::from_le_bytes(plain[24..28].try_into().unwrap());
            let len = i32::from_le_bytes(plain[28..32].try_into().unwrap()) as usize;
            let Some(body) = plain.get(32..32 + len) else { continue };
            self.handle(msg_id, seq, body, &updates, 0);
        }
        self.alive.store(false, Ordering::SeqCst);
        let mut st = self.st.lock().unwrap();
        for (_, p) in st.pending.drain() {
            let _ = p.tx.send(Err(local_err("mất kết nối tới máy chủ Telegram")));
        }
    }

    fn gunzip(packed: &[u8]) -> Result<Vec<u8>, RpcError> {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(packed).read_to_end(&mut out).map_err(|e| local_err(format!("gzip: {e}")))?;
        Ok(out)
    }

    fn handle(&self, msg_id: i64, seq: i32, body: &[u8], updates: &Sender<Value>, depth: usize) {
        if seq & 1 == 1 {
            self.st.lock().unwrap().acks.push(msg_id);
        }
        let mut r = Reader::new(body);
        let Ok(ctor) = r.u32() else { return };
        match ctor {
            0x73f1f8dc => {
                // msg_container
                let n = r.i32().unwrap_or(0);
                for _ in 0..n {
                    let (Ok(mid), Ok(sq), Ok(len)) = (r.i64(), r.i32(), r.i32()) else { return };
                    let Ok(inner) = r.take(len as usize) else { return };
                    if depth < 4 {
                        self.handle(mid, sq, inner, updates, depth + 1);
                    }
                }
            }
            0xf35c6d01 => {
                // rpc_result req_msg_id:long result:Object
                let Ok(req) = r.i64() else { return };
                let rest = &body[12..];
                let result = if rest.get(..4) == Some(&0x2144ca19u32.to_le_bytes()[..]) {
                    let mut e = Reader::new(&rest[4..]);
                    let code = e.i32().unwrap_or(0);
                    let message = e.bytes().map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
                    Err(RpcError { code, message })
                } else if rest.get(..4) == Some(&tl::GZIP_PACKED.to_le_bytes()[..]) {
                    Reader::new(&rest[4..]).bytes().map_err(|e| local_err(e.0)).and_then(Self::gunzip)
                } else {
                    Ok(rest.to_vec())
                };
                if let Some(p) = self.st.lock().unwrap().pending.remove(&req) {
                    let _ = p.tx.send(result);
                }
            }
            tl::GZIP_PACKED => {
                // Update lớn được nén.
                if let Ok(plain) = r.bytes().map_err(|e| local_err(e.0)).and_then(Self::gunzip) {
                    if depth < 4 {
                        self.handle(msg_id, 0, &plain, updates, depth + 1);
                    }
                }
            }
            0xedab447b => {
                // bad_server_salt bad_msg_id bad_msg_seqno error_code new_server_salt
                let (Ok(bad), _, _, Ok(salt)) = (r.i64(), r.i32(), r.i32(), r.i64()) else { return };
                let mut st = self.st.lock().unwrap();
                st.salt = salt;
                self.resend(&mut st, bad);
            }
            0xa7eff811 => {
                // bad_msg_notification bad_msg_id bad_msg_seqno error_code
                let (Ok(bad), _, Ok(code)) = (r.i64(), r.i32(), r.i32()) else { return };
                let mut st = self.st.lock().unwrap();
                if code == 16 || code == 17 {
                    // lệch giờ: lấy giờ máy chủ từ msg_id của chính bản tin này
                    st.time_offset = (msg_id >> 32) as f64 - now_secs_f();
                    st.last_msg_id = 0;
                } else if code == 32 || code == 33 {
                    st.seq = if code == 32 { st.seq + 16 } else { (st.seq - 16).max(0) };
                }
                tg_dbg!("bad_msg_notification {code} → gửi lại");
                self.resend(&mut st, bad);
            }
            0x9ec20908 => {
                // new_session_created first_msg_id unique_id server_salt
                if let (Ok(_), Ok(_), Ok(salt)) = (r.i64(), r.i64(), r.i64()) {
                    self.st.lock().unwrap().salt = salt;
                }
                // Phiên mới ở máy chủ = có thể đã lỡ update → báo lớp trên lấy phần chênh.
                let _ = updates.send(serde_json::json!({ "_": "updatesTooLong" }));
            }
            // pong, msgs_ack, msg_detailed_info, msg_new_detailed_info, future_salts, msgs_state_info, msgs_all_info
            0x347773c5 | 0x62d6b459 | 0x276d3ec6 | 0x809db6df | 0xae500895 | 0x04deb57d | 0x8cc0d131 => {}
            _ => match tl::decode(body) {
                Ok(v) => {
                    let _ = updates.send(v);
                }
                Err(e) => eprintln!("telegram: không giải mã được bản tin {ctor:#010x}: {e}"),
            },
        }
    }

    /// Gửi ack mỗi 5 giây, ping mỗi 50 giây (máy chủ tự ngắt nếu 75 giây không thấy ping). Giữ tham chiếu
    /// yếu để client không còn ai dùng thì được giải phóng và đóng kết nối.
    fn keepalive(this: std::sync::Weak<Client>) {
        let mut ping_id = 0i64;
        loop {
            std::thread::sleep(Duration::from_secs(5));
            let Some(c) = this.upgrade() else { return };
            if !c.is_alive() {
                return;
            }
            let mut st = c.st.lock().unwrap();
            c.flush_acks(&mut st);
            let pulse = c.watch.pulse(Instant::now(), st.pending.values().map(|p| p.body.len()).max());
            if pulse == Pulse::Dead {
                drop(st);
                eprintln!("telegram: kết nối DC {} không còn phản hồi → bỏ, sẽ nối lại", c.dc);
                c.close();
                return;
            }
            ping_id += 1;
            if ping_id % 10 == 0 || pulse == Pulse::Ping {
                // ping_delay_disconnect ping_id disconnect_delay
                let mut w = Writer::new(0xf3427b8c);
                w.i64(ping_id).i32(75);
                let _ = c.send_locked(&mut st, &w.0, false);
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod watch_tests {
    use super::*;

    #[test]
    fn silent_connection_is_declared_dead() {
        let secs = Duration::from_secs;
        let w = Watch::new();
        let t0 = w.0.lock().unwrap().0;
        // Không chờ gì: im 30 giây mới dò. Đang chờ trả lời: dò sau 6 giây.
        assert_eq!(w.pulse(t0 + secs(20), None), Pulse::Fine);
        assert_eq!(w.pulse(t0 + secs(6), Some(100)), Pulse::Ping);
        assert_eq!(w.pulse(t0 + secs(12), Some(100)), Pulse::Fine);
        // Đang gửi phần tệp lớn → kiên nhẫn hơn.
        assert_eq!(w.pulse(t0 + secs(17), Some(5 << 20)), Pulse::Fine);
        assert_eq!(w.pulse(t0 + secs(17), Some(100)), Pulse::Dead);
        // Có byte về → sống lại.
        w.heard();
        assert_eq!(w.pulse(Instant::now(), Some(100)), Pulse::Fine);
    }
}
