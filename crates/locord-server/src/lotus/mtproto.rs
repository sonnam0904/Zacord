// SPDX-License-Identifier: GPL-3.0-or-later
//
// MTProto 2.0 tới máy chủ Lotus Chat (TCP abridged).
//
//   Client::connect(dc, auth_key?)  — tạo auth key nếu chưa có (RSA kiểu cũ + p_q_inner_data_dc)
//   client.invoke(query)             — gửi RPC, chờ rpc_result (tự gửi lại khi bad_server_salt /
//                                      lệch giờ). Lần gọi đầu bọc invokeWithLayer(145, initConnection…)
//   updates                          — mọi bản tin không phải RPC (updates, updateShort…) đẩy qua channel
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

use super::crypto::{self, RsaKey};
use super::tl::{self, Reader, Writer};
use super::{API_ID, LAYER, RSA_PUBLIC_KEYS};

/// Log chi tiết khi đặt biến môi trường LOTUS_DEBUG.
macro_rules! lotus_dbg {
    ($($t:tt)*) => {
        if std::env::var_os("LOTUS_DEBUG").is_some() {
            eprintln!("lotus: {}", format!($($t)*));
        }
    };
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Khoá tạm (PFS) sống 24 giờ; hết hạn → kết nối lại tạo khoá tạm mới.
const TEMP_KEY_TTL: i32 = 24 * 3600;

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
        let code = i32::from_le_bytes(b[..4].try_into().unwrap());
        return Err(std::io::Error::other(format!("lỗi transport {code}")));
    }
    Ok(b)
}

fn now_secs_f() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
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
    time_offset: f64,
}

impl Plain {
    fn msg_id(&mut self) -> i64 {
        let t = now_secs_f() + self.time_offset;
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

/// Tạo auth key mới (vĩnh viễn, hoặc TẠM nếu `temp_ttl` có giá trị). Trả (auth_key, server_salt,
/// lệch giờ với máy chủ, stream).
fn create_auth_key(stream: TcpStream, dc: i32, temp_ttl: Option<i32>) -> Result<([u8; 256], i64, f64, TcpStream), RpcError> {
    let mut p = Plain { stream, last: 0, time_offset: 0.0 };
    let nonce = crypto::random_bytes(16);
    let res = p.call(&Writer::new(0xbe7e8ef1).raw(&nonce).finish())?;
    let mut r = Reader::new(&res);
    let bad = |e: tl::TlError| local_err(format!("resPQ: {e}"));
    if r.u32().map_err(bad)? != 0x05162463 || r.take(16).map_err(bad)? != nonce.as_slice() {
        return Err(local_err("resPQ không hợp lệ"));
    }
    let server_nonce = r.take(16).map_err(bad)?.to_vec();
    let pq_b = r.bytes().map_err(bad)?;
    let pq = pq_b.iter().fold(0u64, |a, b| a << 8 | *b as u64);
    r.u32().map_err(bad)?;
    let fps: Vec<i64> = (0..r.i32().map_err(bad)?).filter_map(|_| r.i64().ok()).collect();
    let key = RSA_PUBLIC_KEYS
        .iter()
        .map(|k| RsaKey::from_pem(k))
        .find(|k| fps.contains(&k.fingerprint))
        .ok_or_else(|| local_err(format!("máy chủ không dùng khoá RSA nào đã biết: {fps:x?}")))?;
    let (pp, qq) = crypto::factor_pq(pq);
    let new_nonce = crypto::random_bytes(32);
    // p_q_inner_data_dc / p_q_inner_data_temp_dc (… dc:int expires_in:int)
    let mut inner = Writer::new(if temp_ttl.is_some() { 0x56fddf88 } else { 0xa9f55f95 });
    inner.bytes(pq_b).bytes(&be_trim(pp)).bytes(&be_trim(qq)).raw(&nonce).raw(&server_nonce).raw(&new_nonce).i32(dc);
    if let Some(ttl) = temp_ttl {
        inner.i32(ttl);
    }
    let enc = key.encrypt_legacy(&inner.0);
    let mut req = Writer::new(0xd712e4be);
    req.raw(&nonce).raw(&server_nonce).bytes(&be_trim(pp)).bytes(&be_trim(qq)).i64(key.fingerprint).bytes(&enc);
    let res = p.call(&req.0)?;
    let mut r = Reader::new(&res);
    let bad = |e: tl::TlError| local_err(format!("server_DH_params: {e}"));
    let ctor = r.u32().map_err(bad)?;
    if ctor != 0xd0e8075c {
        return Err(local_err(format!("req_DH_params bị từ chối ({ctor:#010x})")));
    }
    r.take(32).map_err(bad)?;
    let ea = r.bytes().map_err(bad)?;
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
    if r.u32().map_err(bad)? != 0xb5890dba {
        return Err(local_err("server_DH_inner_data sai"));
    }
    r.take(32).map_err(bad)?;
    let g = r.i32().map_err(bad)? as u32;
    let dh_prime = BigUint::from_bytes_be(r.bytes().map_err(bad)?);
    let g_a = BigUint::from_bytes_be(r.bytes().map_err(bad)?);
    let server_time = r.i32().map_err(bad)? as f64;
    let time_offset = server_time - now_secs_f();
    let b = BigUint::from_bytes_be(&crypto::random_bytes(256));
    let g_b = BigUint::from(g).modpow(&b, &dh_prime);
    let mut data = Writer::new(0x6643b654);
    data.raw(&nonce).raw(&server_nonce).i64(0).bytes(&crypto::left_pad(&g_b.to_bytes_be(), 256));
    let mut blob = crypto::sha1(&[&data.0]).to_vec();
    blob.extend_from_slice(&data.0);
    let pad = (16 - blob.len() % 16) % 16;
    blob.extend(crypto::random_bytes(pad));
    let mut req = Writer::new(0xf5045f1f);
    req.raw(&nonce).raw(&server_nonce).bytes(&crypto::ige(&blob, &tk, &tiv, true));
    let res = p.call(&req.0)?;
    let ctor = Reader::new(&res).u32().map_err(bad)?;
    if ctor != 0x3bcbf734 {
        return Err(local_err(format!("dh_gen thất bại ({ctor:#010x})")));
    }
    let key_bytes = crypto::left_pad(&g_a.modpow(&b, &dh_prime).to_bytes_be(), 256);
    let mut auth_key = [0u8; 256];
    auth_key.copy_from_slice(&key_bytes);
    let salt_bytes: Vec<u8> = new_nonce[..8].iter().zip(&server_nonce[..8]).map(|(a, b)| a ^ b).collect();
    let salt = i64::from_le_bytes(salt_bytes.try_into().unwrap());
    Ok((auth_key, salt, time_offset, p.stream))
}

// ---- phiên mã hoá ---------------------------------------------------------------------------

type Waiter = Sender<Result<Vec<u8>, RpcError>>;

struct Pending {
    body: Vec<u8>,
    tx: Waiter,
    /// false = không tự gửi lại khi bad_server_salt (bindTempAuthKey: msg_id nằm trong thân đã mã hoá)
    resendable: bool,
}

struct State {
    salt: i64,
    seq: i32,
    last_msg_id: i64,
    time_offset: f64,
    pending: HashMap<i64, Pending>,
    acks: Vec<i64>,
}

pub struct Client {
    pub dc: i32,
    /// Khoá VĨNH VIỄN — gắn với tài khoản sau khi đăng nhập; lưu xuống đĩa.
    pub perm_key: [u8; 256],
    /// Khoá đang mã hoá bản tin của kết nối này: khoá vĩnh viễn (mặc định), hoặc khoá tạm ở bước bind.
    auth_key: [u8; 256],
    key_id: [u8; 8],
    /// Mốc (giờ máy chủ, giây) khoá tạm hết hạn; vô hạn khi mã hoá bằng khoá vĩnh viễn.
    temp_expires_at: f64,
    session_id: i64,
    writer: Mutex<TcpStream>,
    st: Mutex<State>,
    inited: AtomicBool,
    watch: Watch,
    alive: Arc<AtomicBool>,
}

impl Client {
    /// Kết nối DC `dc` ở `addr`. `perm_key` = None → tạo khoá vĩnh viễn mới.
    ///
    /// Mặc định làm ĐÚNG trình tự của client Lotus chính thức (log debug bản Linux 3.9.8, bắt bằng gdb
    /// 2026-12-02 — xem docs/RE-LotusChat.md mục 8):
    ///   1. kết nối A: tạo khoá vĩnh viễn (nếu chưa có) rồi khoá tạm;
    ///   2. vẫn trên A, mã hoá bằng khoá TẠM: auth.bindTempAuthKey với `expires_at` ngoài = 0x80000000
    ///      (hằng số cứng trong DcKeyBinder::prepareRequest; bind_auth_key_inner bên trong mang hạn thật);
    ///   3. bỏ A, mở kết nối B (session_id mới) mã hoá thẳng bằng khoá VĨNH VIỄN — mọi RPC đi ở đây.
    /// Hai kiểu Locord từng thử đều bị 401 AUTH_KEY_INVALID sau khi quét QR: chỉ khoá vĩnh viễn không bind
    /// (`LOTUS_BIND=0`), và ở lại trên khoá tạm đã bind như Telegram gốc (`LOTUS_PFS=1`).
    pub fn connect(dc: i32, addr: &str, perm_key: Option<[u8; 256]>) -> Result<(Arc<Client>, Receiver<Value>), RpcError> {
        let dial = || -> Result<TcpStream, RpcError> {
            let target = addr.parse().map_err(|_| local_err(format!("địa chỉ sai: {addr}")))?;
            let mut stream =
                TcpStream::connect_timeout(&target, HANDSHAKE_TIMEOUT).map_err(|e| local_err(format!("không kết nối được {addr}: {e}")))?;
            stream.set_nodelay(true).ok();
            // Bắt tay mà máy chủ im lặng thì bỏ (`start` bỏ hạn đọc: từ đó `Watch` canh).
            stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).ok();
            stream.set_write_timeout(Some(RPC_TIMEOUT)).ok();
            stream.write_all(&[0xef]).map_err(|e| local_err(e.to_string()))?;
            Ok(stream)
        };
        let stay_on_temp = std::env::var_os("LOTUS_PFS").is_some();
        let bind = stay_on_temp || std::env::var("LOTUS_BIND").map(|v| v != "0").unwrap_or(true);
        let stream = dial()?;
        let (perm_key, perm_salt, perm_offset, stream) = match perm_key {
            // Khoá đã lưu: chưa biết salt → gửi 0, máy chủ trả bad_server_salt kèm salt đúng rồi tự gửi lại.
            Some(k) => (k, 0, 0.0, stream),
            None => create_auth_key(stream, dc, None)?,
        };
        if !bind {
            lotus_dbg!("khoá vĩnh viễn OK (không bind), lệch giờ {perm_offset:+.1}s");
            return Self::start(dc, perm_key, perm_key, perm_salt, perm_offset, f64::INFINITY, stream);
        }
        let (temp_key, temp_salt, temp_offset, stream) = create_auth_key(stream, dc, Some(TEMP_KEY_TTL))?;
        let temp_expires_at = now_secs_f() + temp_offset + TEMP_KEY_TTL as f64;
        let (temp_client, updates) = Self::start(dc, perm_key, temp_key, temp_salt, temp_offset, temp_expires_at, stream)?;
        let outer_expires_at = if stay_on_temp { None } else { Some(i32::MIN) };
        if let Err(e) = temp_client.bind_temp_key(outer_expires_at) {
            temp_client.close();
            return Err(e);
        }
        if stay_on_temp {
            lotus_dbg!("khoá tạm đã bind, ở lại trên khoá tạm (LOTUS_PFS)");
            return Ok((temp_client, updates));
        }
        temp_client.close();
        lotus_dbg!("khoá tạm đã bind → nối lại bằng khoá vĩnh viễn như Lotus chính thức");
        Self::start(dc, perm_key, perm_key, perm_salt, temp_offset, f64::INFINITY, dial()?)
    }

    /// Dựng phiên mã hoá bằng `auth_key` trên `stream` (session_id mới) và chạy luồng đọc + keepalive.
    fn start(
        dc: i32,
        perm_key: [u8; 256],
        auth_key: [u8; 256],
        salt: i64,
        time_offset: f64,
        temp_expires_at: f64,
        stream: TcpStream,
    ) -> Result<(Arc<Client>, Receiver<Value>), RpcError> {
        stream.set_read_timeout(None).ok();
        let key_id: [u8; 8] = crypto::sha1(&[&auth_key])[12..20].try_into().unwrap();
        let session_id = i64::from_le_bytes(crypto::random_bytes(8).try_into().unwrap());
        let reader = stream.try_clone().map_err(|e| local_err(e.to_string()))?;
        let client = Arc::new(Client {
            dc,
            perm_key,
            auth_key,
            key_id,
            temp_expires_at,
            session_id,
            writer: Mutex::new(stream),
            st: Mutex::new(State { salt, seq: 0, last_msg_id: 0, time_offset, pending: HashMap::new(), acks: Vec::new() }),
            inited: AtomicBool::new(false),
            watch: Watch::new(),
            alive: Arc::new(AtomicBool::new(true)),
        });
        let (utx, urx) = channel();
        let c = client.clone();
        std::thread::spawn(move || c.read_loop(reader, utx));
        let c = client.clone();
        std::thread::spawn(move || c.keepalive());
        Ok((client, urx))
    }

    /// auth.bindTempAuthKey: bind_auth_key_inner mã hoá MTProto v1 bằng khoá VĨNH VIỄN, msg_id bên trong
    /// phải trùng msg_id của chính request → không thể "gửi lại" nguyên văn; lỗi salt thì dựng lại.
    /// `outer_expires_at` = Some(v) → ghi `v` vào trường `expires_at` của chính RPC (Lotus ghi 0x80000000);
    /// None → hạn thật như Telegram gốc. bind_auth_key_inner luôn mang hạn thật.
    fn bind_temp_key(&self, outer_expires_at: Option<i32>) -> Result<(), RpcError> {
        let perm_id = i64::from_le_bytes(crypto::sha1(&[&self.perm_key])[12..20].try_into().unwrap());
        let temp_id = i64::from_le_bytes(self.key_id);
        let mut last = local_err("bindTempAuthKey thất bại");
        for _ in 0..3 {
            let (tx, rx) = channel();
            {
                let mut st = self.st.lock().unwrap();
                let msg_id = Self::next_msg_id(&mut st);
                let expires_at = (now_secs_f() + st.time_offset) as i32 + TEMP_KEY_TTL;
                let nonce = i64::from_le_bytes(crypto::random_bytes(8).try_into().unwrap());
                let mut inner = Writer::new(0x75a3f765);
                inner.i64(nonce).i64(temp_id).i64(perm_id).i64(self.session_id).i32(expires_at);
                let mut plain = Writer::default();
                plain.raw(&crypto::random_bytes(16)).i64(msg_id).i32(0).i32(inner.0.len() as i32).raw(&inner.0);
                let msg_key = crypto::sha1(&[&plain.0])[4..20].to_vec();
                let pad = (16 - plain.0.len() % 16) % 16;
                plain.raw(&crypto::random_bytes(pad));
                let (key, iv) = crypto::msg_key_aes_v1(&self.perm_key, &msg_key);
                let mut enc = perm_id.to_le_bytes().to_vec();
                enc.extend_from_slice(&msg_key);
                enc.extend(crypto::ige(&plain.0, &key, &iv, true));
                let mut req = Writer::new(0xcdd42a05);
                req.i64(perm_id).i64(nonce).i32(outer_expires_at.unwrap_or(expires_at)).bytes(&enc);
                self.send_with_id(&mut st, &req.0, true, msg_id)?;
                st.pending.insert(msg_id, Pending { body: req.0, tx, resendable: false });
            }
            match rx.recv_timeout(RPC_TIMEOUT) {
                Ok(Ok(r)) if r.get(..4) == Some(&tl::BOOL_TRUE.to_le_bytes()[..]) => {
                    lotus_dbg!("bindTempAuthKey OK");
                    return Ok(());
                }
                Ok(Ok(_)) => last = local_err("bindTempAuthKey trả kết quả lạ"),
                Ok(Err(e)) => last = e,
                Err(_) => last = local_err("bindTempAuthKey: máy chủ không trả lời"),
            }
            lotus_dbg!("bindTempAuthKey thử lại: {last}");
        }
        Err(last)
    }

    /// Còn dùng được: kết nối sống và khoá tạm còn hạn ít nhất 1 phút.
    pub fn is_alive(&self) -> bool {
        let offset = self.st.lock().map(|s| s.time_offset).unwrap_or(0.0);
        self.alive.load(Ordering::SeqCst) && now_secs_f() + offset < self.temp_expires_at - 60.0
    }

    /// Lần gọi RPC kế tiếp lại bọc invokeWithLayer(initConnection…).
    pub fn reinit(&self) {
        self.inited.store(false, Ordering::SeqCst);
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
        self.send_with_id(st, body, content, msg_id)
    }

    fn send_with_id(&self, st: &mut State, body: &[u8], content: bool, msg_id: i64) -> Result<i64, RpcError> {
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

    /// Gọi RPC (bytes của request), chờ kết quả thô (đã bỏ rpc_result; có thể là gzip_packed).
    pub fn invoke_raw(&self, query: &[u8]) -> Result<Vec<u8>, RpcError> {
        if !self.is_alive() {
            return Err(local_err("mất kết nối tới máy chủ Lotus"));
        }
        let body = if self.inited.swap(true, Ordering::SeqCst) {
            query.to_vec()
        } else {
            wrap_init(query)
        };
        let (tx, rx) = channel();
        {
            let mut st = self.st.lock().unwrap();
            self.flush_acks(&mut st);
            let id = self.send_locked(&mut st, &body, true)?;
            st.pending.insert(id, Pending { body, tx, resendable: true });
        }
        match rx.recv_timeout(RPC_TIMEOUT) {
            Ok(r) => r,
            Err(RecvTimeoutError::Timeout) => Err(local_err("máy chủ Lotus không trả lời (hết 30 giây)")),
            Err(RecvTimeoutError::Disconnected) => Err(local_err("mất kết nối tới máy chủ Lotus")),
        }
    }

    /// Như `invoke_raw` rồi giải mã theo schema.
    pub fn invoke(&self, query: &[u8]) -> Result<Value, RpcError> {
        let raw = self.invoke_raw(query)?;
        tl::decode(&raw).map_err(|e| local_err(format!("giải mã kết quả: {e}")))
    }

    fn resend(&self, st: &mut State, old: i64) {
        if let Some(p) = st.pending.remove(&old) {
            if !p.resendable {
                let _ = p.tx.send(Err(local_err("cần dựng lại request (salt / giờ)")));
                return;
            }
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
        if pkt.len() < 24 || pkt[..8] != self.key_id {
            return None;
        }
        let msg_key = &pkt[8..24];
        let (key, iv) = crypto::msg_key_aes(&self.auth_key, msg_key, 8);
        let plain = crypto::ige(&pkt[24..], &key, &iv, false);
        let check = crypto::sha256(&[&self.auth_key[96..128], &plain]);
        (check[8..24] == *msg_key).then_some(plain)
    }

    fn read_loop(self: Arc<Self>, mut stream: TcpStream, updates: Sender<Value>) {
        while self.is_alive() {
            let pkt = match recv_frame(&mut Heard(&mut stream, &self.watch)) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("lotus: luồng đọc dừng: {e}");
                    break;
                }
            };
            let Some(plain) = self.decrypt(&pkt) else {
                eprintln!("lotus: gói không giải mã được (msg_key sai) — bỏ qua");
                continue;
            };
            let msg_id = i64::from_le_bytes(plain[16..24].try_into().unwrap());
            let seq = i32::from_le_bytes(plain[24..28].try_into().unwrap());
            let len = i32::from_le_bytes(plain[28..32].try_into().unwrap()) as usize;
            let Some(body) = plain.get(32..32 + len) else { continue };
            self.handle(msg_id, seq, body, &updates);
        }
        self.alive.store(false, Ordering::SeqCst);
        let mut st = self.st.lock().unwrap();
        for (_, p) in st.pending.drain() {
            let _ = p.tx.send(Err(local_err("mất kết nối tới máy chủ Lotus")));
        }
    }

    fn handle(&self, msg_id: i64, seq: i32, body: &[u8], updates: &Sender<Value>) {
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
                    self.handle(mid, sq, inner, updates);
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
                    let mut g = Reader::new(&rest[4..]);
                    match g.bytes() {
                        Ok(packed) => {
                            let mut out = Vec::new();
                            match flate2::read::GzDecoder::new(packed).read_to_end(&mut out) {
                                Ok(_) => Ok(out),
                                Err(e) => Err(local_err(format!("gzip: {e}"))),
                            }
                        }
                        Err(e) => Err(local_err(e.0)),
                    }
                } else {
                    Ok(rest.to_vec())
                };
                if let Some(p) = self.st.lock().unwrap().pending.remove(&req) {
                    let _ = p.tx.send(result);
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
                eprintln!("lotus: bad_msg_notification {code} → gửi lại");
                self.resend(&mut st, bad);
            }
            0x9ec20908 => {
                // new_session_created first_msg_id unique_id server_salt
                if let (Ok(_), Ok(_), Ok(salt)) = (r.i64(), r.i64(), r.i64()) {
                    self.st.lock().unwrap().salt = salt;
                }
            }
            0x347773c5 | 0x62d6b459 | 0x276d3ec6 | 0x0949d9dc => {} // pong, msgs_ack, msg_detailed_info, future_salt
            _ => match tl::decode(body) {
                Ok(v) => {
                    let _ = updates.send(v);
                }
                Err(e) => eprintln!("lotus: không giải mã được bản tin {ctor:#010x}: {e}"),
            },
        }
    }

    fn keepalive(self: Arc<Self>) {
        let mut ping_id = 0i64;
        while self.is_alive() {
            std::thread::sleep(Duration::from_secs(5));
            let mut st = self.st.lock().unwrap();
            self.flush_acks(&mut st);
            let pulse = self.watch.pulse(Instant::now(), st.pending.values().map(|p| p.body.len()).max());
            if pulse == Pulse::Dead {
                drop(st);
                eprintln!("lotus: kết nối không còn phản hồi → bỏ, sẽ nối lại");
                self.close();
                return;
            }
            ping_id += 1;
            if ping_id % 10 == 0 || pulse == Pulse::Ping {
                // ping_delay_disconnect ping_id disconnect_delay=75
                let mut w = Writer::new(0xf3427b8c);
                w.i64(ping_id).i32(75);
                let _ = self.send_locked(&mut st, &w.0, false);
            }
        }
    }
}

/// invokeWithLayer(145, initConnection(api_id, thiết bị…, query)) — như Lotus.exe gửi lần đầu.
fn wrap_init(query: &[u8]) -> Vec<u8> {
    let mut w = Writer::new(0xda9b0d0d);
    w.i32(LAYER);
    w.u32(0x785188b8).i32(0).i32(API_ID);
    w.string("Locord (Linux)").string(&std::env::consts::OS.to_string()).string("4.0.0");
    // system_lang_code / lang_pack / lang_code như client chính thức gửi ("en", "pc", "vi"): lang_pack
    // của Lotus là "pc", không phải "tdesktop".
    w.string("en").string("pc").string("vi");
    w.raw(query);
    w.finish()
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
