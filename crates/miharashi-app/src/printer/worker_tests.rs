//! worker・`printer-check` の試験(AC4・AC5・AC12・AC15)。
//!
//! 本番と同じ worker・ureq の Agent・`Framer` を、ローカルの HTTP サーバー(`tiny_http`)と平文の TCP の
//! 「ブローカー」につなぐ。宛先の IP は 127.0.0.1(口だけ `Ports` で差し替える)。待ちは記録して即座に返し、
//! 時間は短い値(`test_timings`)にして、実時間で何十秒も待たない。

use super::*;
use crate::printer::check;
use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use base64::Engine as _;
use serde_json::{Value, json};
use std::net::TcpListener;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU16, AtomicUsize};

// 偽の秘密(実機に似せない形)
const TOKEN: &str = "TESTTOKEN0123456789ABCDEFGHIJKLM";
const USER: &str = "TESTUSERNAME";
const PASS: &str = "TESTPASSWORD";
const DEVICE_ID: &str = "00112233445566778899aabbccddeeff";
const MODEL_ID: &str = "20024";
const MAC: &str = "AA:BB:CC:DD:EE:FF";
const LOCAL: &str = "127.0.0.1";

fn secrets() -> [&'static str; 6] {
    [TOKEN, USER, PASS, DEVICE_ID, LOCAL, MAC]
}

fn assert_no_secret(what: &str, text: &str) {
    for s in secrets() {
        assert!(!text.contains(s), "{what} に {s} が出ている: {text}");
    }
}

/// 試験用の短い時間。待ちの最初と上限は本番の数のまま(待ちは記録して即座に返すので、実時間はかからない)。
fn test_timings() -> Timings {
    Timings {
        tcp_connect: Duration::from_secs(2),
        tls_handshake: Duration::from_secs(2),
        connack_wait: Duration::from_millis(250),
        suback_wait: Duration::from_millis(250),
        read_tick: Duration::from_millis(20),
        write_timeout: Duration::from_secs(1),
        ping_every: Duration::from_millis(100),
        poll_every: Duration::from_millis(100),
        info_dead: Duration::from_millis(350),
        temp_every: Duration::from_millis(40),
        backoff_start: Duration::from_secs(5),
        backoff_max: Duration::from_secs(60),
        keepalive_secs: 60,
    }
}

// ---- 試験用の HTTP サーバー(探索と制御) ----

#[derive(Clone)]
enum HttpMode {
    Normal,
    /// 探索に 302 で別の URL を返す
    Redirect(String),
    /// 64 KiB を超える本文
    Huge,
    BadJson,
    /// 探索の文書の ctrlInfoUrl が別の宛先
    OtherDest,
    Status(u16),
    /// 制御の応答が code = 401
    CtrlRejected,
}

fn encrypt(plain: &[u8], iv_src: &str, key: &str) -> String {
    let mut iv = [0u8; 16];
    let n = iv_src.len().min(16);
    iv[..n].copy_from_slice(&iv_src.as_bytes()[..n]);
    let mut buf = vec![0u8; plain.len() + 16];
    buf[..plain.len()].copy_from_slice(plain);
    let enc = cbc::Encryptor::<aes::Aes128>::new_from_slices(key.as_bytes(), &iv).unwrap();
    let ct = enc
        .encrypt_padded_mut::<Pkcs7>(&mut buf, plain.len())
        .unwrap();
    base64::engine::general_purpose::STANDARD.encode(ct)
}

fn respond(req: tiny_http::Request, status: u16, body: String, header: Option<(&str, String)>) {
    let mut r = tiny_http::Response::from_string(body).with_status_code(status);
    if let Some((k, v)) = header {
        r = r.with_header(tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap());
    }
    let _ = req.respond(r);
}

// ---- 試験用のブローカー(平文の TCP) ----

type ReportFn = Arc<dyn Fn(&str) -> Vec<Value> + Send + Sync>;

/// ブローカーが受けた `video`(カメラ)のコマンドの (トピック, 本文)。カメラの試験が 1 本だけ使う。
static VIDEO_LOG: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

#[derive(Clone)]
enum Sc {
    /// CONNECT を読んで、何も返さずに切る
    Drop,
    ConnAckRefused,
    /// SUBACK の戻り値(0x80 = 拒否、0x01 = QoS 1 を許可)
    SubAck(u8),
    SubAckWrongId,
    /// CONNECT を読んだあと何も返さない
    Silent,
    /// SUBACK は正しい。問い合わせには ack(`{"msgid":""}`)だけ返し、PINGREQ には PINGRESP を返す。`info` は来ない
    AcksOnly,
    /// 問い合わせに本物のレポートを返す。`true` なら、最初の問い合わせの組(peripherie まで)に答えたあと切る
    Serve(ReportFn, bool),
    /// `Serve` と同じだが、ブローカーが送るパケット(CONNACK・SUBACK・PUBLISH)を途中で分けて送る
    ServeSplit(ReportFn, Split),
    /// `Serve` と同じだが、最初の問い合わせに答えるまで遅らせる(`info` の到着を遅らせる)
    Delayed(Duration, ReportFn),
    /// SUBACK と有効な `info` を 1 回の書き込みで送り、続けて `Tail` を送る
    SubAckWithInfo(Tail),
}

/// パケットの分け方(TCP の 1 回の読み取りに、パケットの途中までしか入らない状況を作る)。
#[derive(Clone, Copy)]
enum Split {
    /// 1 バイトずつ
    OneByte,
    /// ヘッダの途中(固定ヘッダ・残りの長さ・トピックの長さ・トピックの途中)と本文の途中で分ける
    Header,
}

/// `SubAckWithInfo` のあとに続けるもの。
#[derive(Clone, Copy)]
enum Tail {
    /// 問い合わせを読んだあと、何も送らずに切る
    Eof,
    /// 不正なパケット(種類 0)
    Garbage,
}

/// `bytes` を `split` に従って送る(送るたびに少し待つので、相手は別々の読み取りで受ける)。
fn put(s: &mut TcpStream, bytes: &[u8], split: Option<Split>) {
    match split {
        None => {
            let _ = s.write_all(bytes);
        }
        Some(Split::OneByte) => {
            for b in bytes {
                if s.write_all(&[*b]).is_err() {
                    return;
                }
                let _ = s.flush();
                std::thread::sleep(Duration::from_micros(300));
            }
        }
        Some(Split::Header) => {
            let mut cuts = vec![0usize, 1, 2, 3, 5, bytes.len() / 2, bytes.len()];
            cuts.retain(|c| *c <= bytes.len());
            cuts.sort_unstable();
            cuts.dedup();
            for w in cuts.windows(2) {
                if s.write_all(&bytes[w[0]..w[1]]).is_err() {
                    return;
                }
                let _ = s.flush();
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    }
}

/// HTTP のパスの前置きと、そのとき立てる停止の印。
type StopHook = Arc<Mutex<Option<(String, Arc<AtomicBool>)>>>;

struct Rig {
    http_port: u16,
    broker_port: u16,
    /// 制御の応答の `broker` に書く口(既定は `broker_port`。TLS の中継を前に置く試験が変える)
    advertised_broker: Arc<AtomicU16>,
    info_hits: Arc<AtomicUsize>,
    ctrl_hits: Arc<AtomicUsize>,
    broker_conns: Arc<AtomicUsize>,
    other_hits: Arc<AtomicUsize>,
    other_url: String,
    mode: Arc<Mutex<HttpMode>>,
    /// HTTP のパスがこの前置きで始まる要求を受けたら、(応答の前に)この停止の印を立てる
    stop_hook: StopHook,
    done: Arc<AtomicBool>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
    }
}

fn read_packet(s: &mut TcpStream, done: &AtomicBool) -> Option<(u8, Vec<u8>)> {
    fn byte(s: &mut TcpStream, done: &AtomicBool) -> Option<u8> {
        let mut b = [0u8; 1];
        loop {
            if done.load(Ordering::Relaxed) {
                return None;
            }
            match s.read(&mut b) {
                Ok(0) => return None,
                Ok(_) => return Some(b[0]),
                Err(e) if is_timeout(&e) => {}
                Err(_) => return None,
            }
        }
    }
    let first = byte(s, done)?;
    let mut len = 0usize;
    let mut mul = 1usize;
    loop {
        let b = byte(s, done)?;
        len += usize::from(b & 0x7f) * mul;
        mul *= 128;
        if b & 0x80 == 0 {
            break;
        }
    }
    let mut body = Vec::with_capacity(len);
    while body.len() < len {
        body.push(byte(s, done)?);
    }
    Some((first, body))
}

fn publish_packet(kind: &str, payload: &str) -> Vec<u8> {
    let topic = format!("anycubic/anycubicCloud/v1/printer/public/{MODEL_ID}/{DEVICE_ID}/{kind}");
    let mut body = Vec::new();
    body.extend_from_slice(&(topic.len() as u16).to_be_bytes());
    body.extend_from_slice(topic.as_bytes());
    body.extend_from_slice(payload.as_bytes());
    let mut p = vec![0x30];
    mqtt::encode_remaining_length(body.len(), &mut p).unwrap();
    p.extend_from_slice(&body);
    p
}

fn broker_session(mut s: TcpStream, sc: Sc, done: Arc<AtomicBool>) {
    let _ = s.set_read_timeout(Some(Duration::from_millis(50)));
    let _ = s.set_nodelay(true);
    let split = match &sc {
        Sc::ServeSplit(_, sp) => Some(*sp),
        _ => None,
    };
    let Some((first, _)) = read_packet(&mut s, &done) else {
        return;
    };
    if first != 0x10 {
        return;
    }
    match &sc {
        Sc::Drop => return,
        Sc::Silent => {
            // 何も返さず、相手が閉じるか試験が終わるまで持つ
            while read_packet(&mut s, &done).is_some() {}
            return;
        }
        Sc::ConnAckRefused => {
            let _ = s.write_all(&[0x20, 0x02, 0x00, 0x05]);
            return;
        }
        _ => put(&mut s, &[0x20, 0x02, 0x00, 0x00], split),
    }
    let Some((sub, body)) = read_packet(&mut s, &done) else {
        return;
    };
    if sub != 0x82 || body.len() < 2 {
        return;
    }
    let (id_hi, id_lo) = (body[0], body[1]);
    let (id_lo, code) = match &sc {
        Sc::SubAck(c) => (id_lo, *c),
        Sc::SubAckWrongId => (id_lo.wrapping_add(1), 0),
        _ => (id_lo, 0),
    };
    if let Sc::SubAckWithInfo(tail) = &sc {
        // SUBACK・有効な info・続きを、1 回の書き込みで送る
        let mut all = vec![0x90, 0x03, id_hi, id_lo, 0];
        let info = info_report(200, "done", "example-part.gcode.3mf", "Anycubic Kobra 3");
        all.extend(publish_packet("info", &info.to_string()));
        if matches!(tail, Tail::Garbage) {
            all.extend([0x00, 0x00]);
        }
        let _ = s.write_all(&all);
        match tail {
            // 問い合わせ 4 つを読んだあと、切る
            Tail::Eof => {
                for _ in 0..4 {
                    if read_packet(&mut s, &done).is_none() {
                        return;
                    }
                }
                return;
            }
            Tail::Garbage => {
                while read_packet(&mut s, &done).is_some() {}
                return;
            }
        }
    }
    put(&mut s, &[0x90, 0x03, id_hi, id_lo, code], split);
    if code != 0 || matches!(sc, Sc::SubAckWrongId) {
        return;
    }
    let mut delayed = matches!(sc, Sc::Delayed(..));
    while let Some((first, body)) = read_packet(&mut s, &done) {
        match first >> 4 {
            // PUBLISH: トピックの最後の語が問い合わせの種類
            3 => {
                let tlen = usize::from(u16::from_be_bytes([body[0], body[1]]));
                let topic = String::from_utf8_lossy(&body[2..2 + tlen]).to_string();
                let kind = topic.rsplit('/').next().unwrap_or("").to_string();
                if kind == "video" {
                    let payload = String::from_utf8_lossy(&body[2 + tlen..]).to_string();
                    VIDEO_LOG.lock().unwrap().push((topic.clone(), payload));
                }
                match &sc {
                    Sc::AcksOnly => {
                        let _ = s.write_all(&publish_packet(&kind, r#"{"msgid":""}"#));
                    }
                    Sc::Serve(reports, drop_after) => {
                        for r in reports(&kind) {
                            let _ = s.write_all(&publish_packet(&kind, &r.to_string()));
                        }
                        if *drop_after && kind == "peripherie" {
                            return;
                        }
                    }
                    Sc::ServeSplit(reports, sp) => {
                        for r in reports(&kind) {
                            put(&mut s, &publish_packet(&kind, &r.to_string()), Some(*sp));
                        }
                    }
                    Sc::Delayed(delay, reports) => {
                        if delayed {
                            std::thread::sleep(*delay);
                            delayed = false;
                        }
                        for r in reports(&kind) {
                            let _ = s.write_all(&publish_packet(&kind, &r.to_string()));
                        }
                    }
                    _ => {}
                }
            }
            12 => {
                let _ = s.write_all(&[0xD0, 0x00]);
            }
            14 => return,
            _ => {}
        }
    }
}

impl Rig {
    /// `script`: 接続の順に使う筋書き(最後のものを使い続ける)。`broker_up = false` なら、ブローカーの口は閉じている。
    fn new(broker_up: bool, script: Vec<Sc>) -> Self {
        let done = Arc::new(AtomicBool::new(false));
        let broker_conns = Arc::new(AtomicUsize::new(0));
        // ブローカー
        let listener = TcpListener::bind((LOCAL, 0)).unwrap();
        let broker_port = listener.local_addr().unwrap().port();
        if broker_up {
            listener.set_nonblocking(true).unwrap();
            let done = done.clone();
            let conns = broker_conns.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((s, _)) => {
                            s.set_nonblocking(false).unwrap();
                            let n = conns.fetch_add(1, Ordering::Relaxed);
                            let sc = script[n.min(script.len() - 1)].clone();
                            let done = done.clone();
                            std::thread::spawn(move || broker_session(s, sc, done));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
        } else {
            drop(listener);
        }
        // リダイレクト先(1 回でも来たら失敗)
        let other = tiny_http::Server::http((LOCAL, 0)).unwrap();
        let other_port = other.server_addr().to_ip().unwrap().port();
        let other_hits = Arc::new(AtomicUsize::new(0));
        {
            let hits = other_hits.clone();
            let done = done.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    if let Ok(Some(req)) = other.recv_timeout(Duration::from_millis(20)) {
                        hits.fetch_add(1, Ordering::Relaxed);
                        respond(req, 200, "{}".into(), None);
                    }
                }
            });
        }
        // 探索と制御
        let server = tiny_http::Server::http((LOCAL, 0)).unwrap();
        let http_port = server.server_addr().to_ip().unwrap().port();
        let info_hits = Arc::new(AtomicUsize::new(0));
        let ctrl_hits = Arc::new(AtomicUsize::new(0));
        let mode = Arc::new(Mutex::new(HttpMode::Normal));
        let stop_hook: StopHook = Arc::new(Mutex::new(None));
        let advertised_broker = Arc::new(AtomicU16::new(broker_port));
        let other_url = format!("http://{LOCAL}:{other_port}/stolen");
        {
            let (info_hits, ctrl_hits, mode, done, stop_hook, advertised) = (
                info_hits.clone(),
                ctrl_hits.clone(),
                mode.clone(),
                done.clone(),
                stop_hook.clone(),
                advertised_broker.clone(),
            );
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(20)) else {
                        continue;
                    };
                    let mode = mode.lock().unwrap().clone();
                    if let Some((prefix, flag)) = stop_hook.lock().unwrap().clone()
                        && req.url().starts_with(&prefix)
                    {
                        flag.store(true, Ordering::Relaxed);
                    }
                    if req.url().starts_with("/info") {
                        info_hits.fetch_add(1, Ordering::Relaxed);
                        let doc = |ctrl_host: &str| {
                            json!({
                                "ctrlType": "lan", "token": TOKEN, "modelId": MODEL_ID,
                                "ctrlInfoUrl": format!("http://{ctrl_host}:{http_port}/ctrl"),
                                "fileUploadurl": format!("http://{LOCAL}:1/upload?k={TOKEN}"),
                                "ip": LOCAL, "usn": DEVICE_ID, "cn": USER,
                            })
                            .to_string()
                        };
                        match mode {
                            HttpMode::Redirect(to) => {
                                respond(req, 302, String::new(), Some(("Location", to)))
                            }
                            HttpMode::Huge => respond(req, 200, "A".repeat(200_000), None),
                            HttpMode::BadJson => {
                                respond(req, 200, format!("{TOKEN} {{ not json"), None)
                            }
                            HttpMode::OtherDest => respond(req, 200, doc("192.0.2.99"), None),
                            HttpMode::Status(s) => respond(req, s, TOKEN.to_string(), None),
                            _ => respond(req, 200, doc(LOCAL), None),
                        }
                    } else if req.url().starts_with("/ctrl") {
                        ctrl_hits.fetch_add(1, Ordering::Relaxed);
                        if matches!(mode, HttpMode::CtrlRejected) {
                            respond(req, 200, json!({"code": 401}).to_string(), None);
                            continue;
                        }
                        let creds = json!({
                            "broker": format!("mqtts://{LOCAL}:{}", advertised.load(Ordering::Relaxed)),
                            "username": USER, "password": PASS, "deviceId": DEVICE_ID,
                        })
                        .to_string();
                        let iv = "TESTIV0123456789";
                        let info = encrypt(creds.as_bytes(), iv, &TOKEN[16..32]);
                        let body = json!({"code": 200, "data": {"info": info, "token": iv}});
                        respond(req, 200, body.to_string(), None);
                    } else {
                        respond(req, 404, String::new(), None);
                    }
                }
            });
        }
        Self {
            http_port,
            broker_port,
            advertised_broker,
            info_hits,
            ctrl_hits,
            broker_conns,
            other_hits,
            other_url,
            mode,
            stop_hook,
            done,
        }
    }

    /// `prefix` で始まる HTTP の要求を受けたら、`flag` を立てる(探索・制御の途中で止める試験に使う)。
    fn stop_on(&self, prefix: &str, flag: Arc<AtomicBool>) {
        *self.stop_hook.lock().unwrap() = Some((prefix.to_string(), flag));
    }

    fn set_mode(&self, m: HttpMode) {
        *self.mode.lock().unwrap() = m;
    }

    fn wiring(&self, t: &Harness) -> Wiring {
        let log = t.log.clone();
        let sleeps = t.sleeps.clone();
        let stop = t.stop.clone();
        let stop_after = t.stop_after;
        let hold = t.hold_first_sleep.clone();
        Wiring {
            connector: Box::new(TestConnector {
                calls: 0,
                panic_on: t.panic_on,
                panic_apply: t.panic_apply,
            }),
            ports: Ports {
                discovery: self.http_port,
                broker: self.broker_port,
            },
            timings: test_timings(),
            log: Arc::new(move |l| log.lock().unwrap().push(l.to_string())),
            sleep: Box::new(move |d| {
                let first = {
                    let mut v = sleeps.lock().unwrap();
                    v.push(d);
                    if v.len() >= stop_after {
                        stop.store(true, Ordering::Relaxed);
                    }
                    v.len() == 1
                };
                // 最初の待ちで止まり、試験が最新の公開を確かめて放すまで次の接続に進まない
                if first && let Some(h) = &hold {
                    h.wait_released();
                }
            }),
            gate: Arc::new(Gate::default()),
            camera: None,
        }
    }
}

/// 平文の TCP をそのまま返す `Connector`。`panic_on` 番目の呼び出しで panic する。
struct TestConnector {
    calls: usize,
    panic_on: Option<usize>,
    /// 1 回目の接続のあと、worker のスレッドで `n` 番目のレポートの合成の途中で panic させる
    panic_apply: Option<usize>,
}

impl Connector for TestConnector {
    fn connect(
        &mut self,
        ip: Ipv4Addr,
        port: u16,
        t: &Timings,
    ) -> Result<Box<dyn Conn>, LinkError> {
        self.calls += 1;
        if self.calls == 1
            && let Some(n) = self.panic_apply
        {
            // この関数は worker のスレッドで動く。`Collector::apply` の試験用の差し込みはスレッドごと
            super::PANIC_AT_APPLY.with(|c| c.set(Some(n)));
        }
        if self.panic_on == Some(self.calls) {
            panic!("test: connect panics with {TOKEN} {PASS} {DEVICE_ID}");
        }
        let s = TcpStream::connect_timeout(&SocketAddr::new(ip.into(), port), t.tcp_connect)
            .map_err(|_| LinkError::Unreachable)?;
        s.set_read_timeout(Some(t.read_tick)).unwrap();
        s.set_write_timeout(Some(t.write_timeout)).unwrap();
        Ok(Box::new(s))
    }
}

/// 最初の再試行の待ちで worker を止める仕掛け。`Shared` は最新の公開だけを持つので、待ちを即座に返すと、
/// 試験が読む前に次の接続の状態が上書きしうる。待ちに入った(`reached`)のを確かめ、読んだら `release` で放す。
struct SleepHold {
    state: Mutex<(bool, bool, bool)>, // (待ちに入った, 放された, 20 秒の安全弁で時間切れになった)
    cv: std::sync::Condvar,
}

impl SleepHold {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((false, false, false)),
            cv: std::sync::Condvar::new(),
        })
    }

    /// worker 側: 待ちに入ったことを知らせ、放されるまで止まる(試験が壊れても 20 秒で諦める)
    fn wait_released(&self) {
        let mut g = self.state.lock().unwrap();
        g.0 = true;
        self.cv.notify_all();
        let (mut g, r) = self
            .cv
            .wait_timeout_while(g, Duration::from_secs(20), |s| !s.1)
            .unwrap();
        if r.timed_out() {
            // 放されないまま安全弁が働いた(試験側の assert が見つけられるよう、同じミューテックスの中に残す)
            g.2 = true;
        }
    }

    /// 試験側: worker が最初の待ちに入るまで待つ
    fn wait_reached(&self) {
        let g = self.state.lock().unwrap();
        let (g, r) = self
            .cv
            .wait_timeout_while(g, Duration::from_secs(20), |s| !s.0)
            .unwrap();
        assert!(!r.timed_out() && g.0, "待ちきれない: 最初の再試行の待ち");
    }

    fn release(&self) {
        let mut g = self.state.lock().unwrap();
        assert!(!g.2, "worker の待ちが 20 秒の安全弁で時間切れになっていた");
        g.1 = true;
        drop(g);
        self.cv.notify_all();
    }
}

/// 試験ごとの記録(ログ・待ち・停止)。
struct Harness {
    log: Arc<Mutex<Vec<String>>>,
    sleeps: Arc<Mutex<Vec<Duration>>>,
    stop: Arc<AtomicBool>,
    stop_after: usize,
    panic_on: Option<usize>,
    panic_apply: Option<usize>,
    hold_first_sleep: Option<Arc<SleepHold>>,
}

impl Harness {
    fn new() -> Self {
        Self {
            log: Arc::new(Mutex::new(Vec::new())),
            sleeps: Arc::new(Mutex::new(Vec::new())),
            stop: Arc::new(AtomicBool::new(false)),
            stop_after: usize::MAX,
            panic_on: None,
            panic_apply: None,
            hold_first_sleep: None,
        }
    }

    fn log_lines(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn sleeps(&self) -> Vec<u64> {
        self.sleeps
            .lock()
            .unwrap()
            .iter()
            .map(Duration::as_secs)
            .collect()
    }
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < end, "待ちきれない: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 接続を 1 回だけ試す(再試行なし)。戻りは (切れた理由、途中経過、最後の公開)。
fn one_attempt(rig: &Rig) -> (LinkError, Vec<Event>, Arc<PrinterSnapshot>) {
    one_attempt_with(rig, &Harness::new())
}

fn one_attempt_with(rig: &Rig, h: &Harness) -> (LinkError, Vec<Event>, Arc<PrinterSnapshot>) {
    let wiring = rig.wiring(h);
    one_attempt_wiring(wiring, h.stop.clone())
}

fn one_attempt_wiring(
    wiring: Wiring,
    stop: Arc<AtomicBool>,
) -> (LinkError, Vec<Event>, Arc<PrinterSnapshot>) {
    let shared = Shared::new();
    let mut publisher = Publisher::new(
        shared.clone(),
        wiring.log.clone(),
        60,
        Duration::from_secs(10),
    );
    let mut col = Collector::new(Arc::new(AtomicU64::new(0)));
    let mut worker = Worker::new(LOCAL.into(), wiring, stop);
    let mut events = Vec::new();
    let reason = worker.attempt(&mut col, &mut |ev, c| {
        events.push(ev);
        publisher.on_event(ev, c);
    });
    col.mark_unconfirmed();
    publisher.set_offline(reason, &col);
    (reason, events, shared.load())
}

// ---- レポートの見本 ----

fn info_report(code: i64, msg: &str, file: &str, model: &str) -> Value {
    info_report_fw(code, msg, file, model, "2.4.6")
}

fn info_report_fw(code: i64, msg: &str, file: &str, model: &str, fw: &str) -> Value {
    json!({
        "type": "info", "action": "report", "code": code, "msg": msg,
        "data": {
            "printerName": "Anycubic Kobra 3", "model": model, "version": fw, "state": "busy",
            "project": {
                "filename": file, "progress": 38, "state": "printing", "print_status": 1,
                "curr_layer": 231, "total_layers": 712, "remain_time": 536, "print_time": 288,
                "pause": 0, "task_id": -1
            },
            "temp": {"curr_hotbed_temp": 80, "curr_nozzle_temp": 240, "target_hotbed_temp": 80, "target_nozzle_temp": 240}
        }
    })
}

fn tempature_report(code: i64) -> Value {
    json!({"type": "tempature", "action": "query", "code": code, "msg": "",
        "data": {"curr_hotbed_temp": 80, "curr_nozzle_temp": 240, "target_hotbed_temp": 80, "target_nozzle_temp": 240}})
}

fn box_report(material: &str) -> Value {
    json!({"type": "multiColorBox", "action": "getInfo", "code": 200, "msg": "done",
    "data": {"multi_color_box": [{
        "id": 0, "loaded_slot": 1, "temp": 27,
        "feed_status": {"code": 200},
        "drying_status": {"status": 0, "target_temp": 0, "duration": 0, "remain_time": 0},
        "slots": [
            {"index": 0, "type": material, "color": [255, 0, 0], "status": 5},
            {"index": 1, "type": "PETG", "color": [0, 128, 255], "status": 5}
        ]
    }]}})
}

fn peripherie_report() -> Value {
    json!({"type": "peripherie", "action": "query", "code": 200, "data": {"camera": 1}})
}

/// 問い合わせの種類ごとに返すレポートの組。
fn reports(info: Value, temp: Value, material: &str) -> ReportFn {
    let material = material.to_string();
    Arc::new(move |kind| match kind {
        "info" => vec![info.clone()],
        "tempature" => vec![temp.clone()],
        "multiColorBox" => vec![box_report(&material)],
        "peripherie" => vec![peripherie_report()],
        _ => vec![],
    })
}

fn good() -> ReportFn {
    reports(
        info_report(200, "done", "example-part.gcode.3mf", "Anycubic Kobra 3"),
        tempature_report(200),
        "PLA",
    )
}

fn local_config() -> ConfigPrinter {
    ConfigPrinter {
        enabled: true,
        host: LOCAL.into(),
        ..ConfigPrinter::default()
    }
}

// ---- AC4: 接続の失敗はすべて Offline になり、次の試行でハンドシェイクからやり直す ----

#[test]
fn every_failure_kind_ends_the_attempt_with_its_own_reason() {
    // 接続の拒否(ブローカーの口が閉じている)
    let rig = Rig::new(false, vec![Sc::Drop]);
    let (reason, events, snap) = one_attempt(&rig);
    assert_eq!(reason, LinkError::Unreachable);
    assert!(events.is_empty());
    assert_eq!(
        rig.info_hits.load(Ordering::Relaxed),
        1,
        "ハンドシェイクは呼ばれた"
    );
    assert!(matches!(
        snap.link,
        Link::Offline {
            reason: LinkError::Unreachable,
            ..
        }
    ));

    let cases: Vec<(&str, Sc, LinkError)> = vec![
        ("途中の切断", Sc::Drop, LinkError::Unreachable),
        ("CONNACK の拒否", Sc::ConnAckRefused, LinkError::Rejected),
        ("SUBACK の拒否(0x80)", Sc::SubAck(0x80), LinkError::Rejected),
        ("SUBACK の戻り値が QoS 1", Sc::SubAck(0x01), LinkError::Mqtt),
        (
            "SUBACK のパケット ID 違い",
            Sc::SubAckWrongId,
            LinkError::Mqtt,
        ),
        ("無応答", Sc::Silent, LinkError::Timeout),
        ("ack と PINGRESP だけ", Sc::AcksOnly, LinkError::Timeout),
    ];
    for (name, sc, want) in cases {
        let rig = Rig::new(true, vec![sc]);
        let (reason, events, snap) = one_attempt(&rig);
        assert_eq!(reason, want, "{name}");
        assert_eq!(
            rig.info_hits.load(Ordering::Relaxed),
            1,
            "{name}: ハンドシェイク"
        );
        assert_eq!(rig.ctrl_hits.load(Ordering::Relaxed), 1, "{name}: 制御");
        assert!(
            matches!(snap.link, Link::Offline { reason: r, .. } if r == want),
            "{name}: {:?}",
            snap.link
        );
        assert!(!snap.subscribed && snap.last_info_at.is_none(), "{name}");
        // 購読できたのは、SUBACK が正しかった ack だけの場合だけ
        assert_eq!(
            events.contains(&Event::Subscribed),
            name == "ack と PINGRESP だけ",
            "{name}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, Event::Changed { .. })),
            "{name}: info は来ていない"
        );
    }
}

#[test]
fn acks_and_pingresp_alone_do_not_keep_the_connection_alive_or_make_it_online() {
    let rig = Rig::new(true, vec![Sc::AcksOnly]);
    let started = Instant::now();
    let (reason, events, snap) = one_attempt(&rig);
    assert_eq!(reason, LinkError::Timeout);
    // 購読できても Online にはならない
    assert!(events.contains(&Event::Subscribed));
    assert!(snap.last_info_at.is_none());
    assert!(!matches!(snap.link, Link::Online));
    // info の期限(350ms)で切れる。ack と PINGRESP が続いていても延びない
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn the_worker_retries_with_doubling_waits_and_only_a_valid_info_resets_them() {
    let script = vec![
        Sc::Drop,
        Sc::ConnAckRefused,
        Sc::SubAck(0x80),
        Sc::Silent,
        Sc::AcksOnly,
        // ここで有効な info を受けて切れる(待ちが 5 秒に戻る)
        Sc::Serve(good(), true),
        Sc::AcksOnly,
    ];
    let rig = Rig::new(true, script);
    let mut h = Harness::new();
    h.stop_after = 12;
    let shared = Shared::new();
    let wiring = rig.wiring(&h);
    let handle = spawn(&local_config(), wiring, shared.clone(), h.stop.clone()).unwrap();
    handle.join().unwrap();
    // info が来ない接続(AcksOnly)を繰り返しても戻らない。上限は 60 秒
    assert_eq!(h.sleeps(), [5, 10, 20, 40, 60, 5, 10, 20, 40, 60, 60, 60]);
    // 試行のたびに、探索と制御(ハンドシェイク)が呼ばれた
    assert_eq!(rig.info_hits.load(Ordering::Relaxed), 12);
    assert_eq!(rig.ctrl_hits.load(Ordering::Relaxed), 12);
    assert_eq!(rig.broker_conns.load(Ordering::Relaxed), 12);
    // ログは理由が変わったときだけ(同じ理由は続けて出さない)
    assert_eq!(
        h.log_lines(),
        [
            "printer: 切れた(unreachable)",
            "printer: 切れた(rejected)",
            "printer: 切れた(timeout)",
            "printer: つながった",
            "printer: 切れた(unreachable)",
            "printer: 切れた(timeout)",
        ]
    );
    // 最後は Offline(最後の値は残る)
    let snap = shared.load();
    assert!(matches!(
        snap.link,
        Link::Offline {
            reason: LinkError::Timeout,
            ..
        }
    ));
    assert!(snap.last_info_at.is_some(), "切れても最後の値と時刻は残す");
    assert_eq!(snap.state.model_name.as_deref(), Some("Anycubic Kobra 3"));
}

#[test]
fn a_valid_info_makes_the_link_online_and_the_temperature_history_grows_only_while_fresh() {
    let rig = Rig::new(true, vec![Sc::Serve(good(), false)]);
    let h = Harness::new();
    let shared = Shared::new();
    let handle = spawn(
        &local_config(),
        rig.wiring(&h),
        shared.clone(),
        h.stop.clone(),
    )
    .unwrap();
    wait_until("温度の履歴が 3 点たまる", || {
        let s = shared.load();
        matches!(s.link, Link::Online) && s.temps.len() >= 3
    });
    let snap = shared.load();
    assert!(snap.subscribed && snap.camera_present);
    assert_eq!(snap.state.nozzle.current, Some(240));
    assert_eq!(snap.state.ace.first().map(|b| b.slots.len()), Some(2));
    assert!(snap.report_counts.contains_key(&ReportType::Peripherie));
    h.stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();
    assert_eq!(h.log_lines(), ["printer: つながった"]);
}

#[test]
fn a_panic_restarts_through_the_same_wait_and_the_occurrence_counter_does_not_reset() {
    install_panic_hook();
    // 1 回目: info の code = 5 でエラー(発生番号 1)を開いて切れる。2 回目: connect が panic。
    // 3 回目: info は 200(1 を閉じる)、tempature が code = 7(新しい発生)
    let first = reports(
        info_report(
            5,
            "first failure",
            "example-part.gcode.3mf",
            "Anycubic Kobra 3",
        ),
        tempature_report(200),
        "PLA",
    );
    let third = reports(
        info_report(200, "done", "example-part.gcode.3mf", "Anycubic Kobra 3"),
        tempature_report(7),
        "PLA",
    );
    let rig = Rig::new(
        true,
        vec![Sc::Serve(first, true), Sc::Drop, Sc::Serve(third, false)],
    );
    let mut h = Harness::new();
    h.panic_on = Some(2);
    // 最初の待ちで止めて、1 回目のエラー(発生番号 1)を確かめてから 2 回目以降へ進める
    let hold = SleepHold::new();
    h.hold_first_sleep = Some(hold.clone());
    let shared = Shared::new();
    let handle = spawn(
        &local_config(),
        rig.wiring(&h),
        shared.clone(),
        h.stop.clone(),
    )
    .unwrap();
    hold.wait_reached();
    let first_errors: Vec<u64> = shared
        .load()
        .state
        .errors
        .iter()
        .map(|e| e.occurrence)
        .collect();
    assert_eq!(first_errors, [1], "1 回目のエラーは発生番号 1");
    assert_eq!(h.sleeps(), [5], "最初の待ちは 5 秒");
    hold.release();
    wait_until("panic のあとに新しい発生", || {
        shared.load().state.errors.iter().any(|e| e.occurrence == 2)
    });
    let snap = shared.load();
    assert_eq!(
        snap.state
            .errors
            .iter()
            .map(|e| e.occurrence)
            .collect::<Vec<_>>(),
        [2],
        "発生番号は panic で戻らない(1 は閉じ、新しい発生は 2)"
    );
    h.stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();
    let log = h.log_lines();
    assert!(
        log.contains(&"printer: 内部のエラーでやり直す".to_string()),
        "{log:?}"
    );
    // panic のメッセージ(偽の秘密を含めた)は、hook が捨てて場所だけにしている
    let lines: Vec<String> = HOOK_LINES.lock().unwrap().clone();
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("printer: panic(printer)")),
        "{lines:?}"
    );
    for l in &lines {
        assert_no_secret("panic の hook の出力", l);
    }
    for l in &log {
        assert_no_secret("ログ", l);
    }
    // 待ちは「ふつうの切断」と同じ 5 秒から(panic でも飛ばない)
    let sleeps = h.sleeps();
    assert_eq!(&sleeps[..2], [5, 10], "{sleeps:?}");
}

// ---- つなぎ直したあとのエラーの確かめ直し ----

fn collector_with_secrets() -> Collector {
    let mut c = Collector::new(Arc::new(AtomicU64::new(0)));
    c.begin_session(Redactor::new([TOKEN, PASS]));
    c
}

fn apply(c: &mut Collector, v: Value) -> ApplyResult {
    c.apply(
        v.to_string().as_bytes(),
        Instant::now(),
        SystemTime::UNIX_EPOCH,
    )
}

fn no_code(mut v: Value) -> Value {
    v.as_object_mut().unwrap().remove("code");
    v
}

#[test]
fn a_reconnect_marks_open_errors_unconfirmed_and_the_same_report_confirms_them_with_the_same_number()
 {
    let mut c = collector_with_secrets();
    apply(
        &mut c,
        info_report(5, "e", "f.gcode.3mf", "Anycubic Kobra 3"),
    );
    assert_eq!(c.state.errors.len(), 1);
    let occ = c.state.errors[0].occurrence;
    assert!(c.unconfirmed.is_empty());
    // つなぎ直す
    c.mark_unconfirmed();
    c.begin_session(Redactor::without_secrets());
    assert!(c.unconfirmed.contains(&occ));
    // 同じコードで届けば、確かめられたエラーとして同じ発生番号のまま戻る
    let r = apply(
        &mut c,
        info_report(5, "e", "f.gcode.3mf", "Anycubic Kobra 3"),
    );
    assert!(r.valid_info);
    assert!(c.unconfirmed.is_empty());
    assert_eq!(c.state.errors[0].occurrence, occ);
    // 確かめ直しは終わっている: 後から別のレポートが来ても、エラーは閉じない
    apply(&mut c, tempature_report(200));
    apply(&mut c, box_report("PLA"));
    assert_eq!(c.state.errors.len(), 1);
}

/// 発生元ごとの根拠: `tempature` 由来のエラーは、`tempature` で `code` を読めたレポートでだけ閉じる。
/// `info`・`multiColorBox`・`peripherie` が届いても、`code` の無い `tempature` が届いても閉じない。
#[test]
fn a_tempature_error_is_closed_only_by_a_tempature_report_that_has_a_code() {
    let mut c = collector_with_secrets();
    apply(&mut c, tempature_report(7));
    let occ = c.state.errors[0].occurrence;
    c.mark_unconfirmed();
    c.begin_session(Redactor::without_secrets());
    apply(
        &mut c,
        no_code(info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3")),
    );
    apply(
        &mut c,
        info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3"),
    );
    apply(&mut c, box_report("PLA"));
    apply(&mut c, peripherie_report());
    apply(&mut c, no_code(tempature_report(200)));
    assert!(c.unconfirmed.contains(&occ));
    assert_eq!(c.state.errors.len(), 1, "根拠が届くまで閉じない");
    // code を読めた tempature(正常)で閉じる
    apply(&mut c, tempature_report(200));
    assert!(c.state.errors.is_empty());
    assert!(c.unconfirmed.is_empty());
    // もう一度 7 で届けば、新しい発生(番号は進む)
    apply(&mut c, tempature_report(7));
    assert_ne!(c.state.errors[0].occurrence, occ);
}

/// `tempature` 由来のエラーが同じコードで届けば、同じ発生番号のまま確かめられる。
#[test]
fn a_tempature_error_with_the_same_code_keeps_its_number() {
    let mut c = collector_with_secrets();
    apply(&mut c, tempature_report(7));
    let occ = c.state.errors[0].occurrence;
    c.mark_unconfirmed();
    c.begin_session(Redactor::without_secrets());
    apply(&mut c, tempature_report(7));
    assert!(c.unconfirmed.is_empty());
    assert_eq!(c.state.errors[0].occurrence, occ);
}

/// `info` 由来のエラーは、`code` を読めた `info`(0 / 200)でだけ閉じる。有効な `info` でも、`code` が無い・型違いなら
/// 閉じず、未確認のまま元の発生番号を残す(同じエラーが次に届いたとき、発生番号が変わらない)。
#[test]
fn an_info_error_is_closed_only_by_an_info_whose_code_is_read() {
    let mut c = collector_with_secrets();
    apply(
        &mut c,
        info_report(5, "e", "f.gcode.3mf", "Anycubic Kobra 3"),
    );
    let occ = c.state.errors[0].occurrence;
    c.mark_unconfirmed();
    c.begin_session(Redactor::without_secrets());
    apply(&mut c, tempature_report(200));
    apply(&mut c, box_report("PLA"));
    // 読める項目が 1 つも無い info(有効ではない)・code の無い空の data
    apply(&mut c, json!({"type": "info", "data": {}}));
    apply(&mut c, json!({"type": "info", "data": "x"}));
    assert!(c.unconfirmed.contains(&occ));
    // 有効な info でも、code が無い・型違い(文字列・小数・null・真偽値)なら閉じない
    for bad in [
        json!(null),
        json!("200"),
        json!(200.5),
        json!(true),
        json!([200]),
    ] {
        let mut v = info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3");
        v["code"] = bad;
        let r = apply(&mut c, v);
        assert!(r.valid_info);
        assert_eq!(c.state.errors.len(), 1, "{:?}", c.state.errors);
        assert_eq!(c.state.errors[0].occurrence, occ);
        assert!(c.unconfirmed.contains(&occ), "未確認のまま");
    }
    let r = apply(
        &mut c,
        no_code(info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3")),
    );
    assert!(r.valid_info);
    assert_eq!(c.state.errors.len(), 1, "{:?}", c.state.errors);
    assert!(c.unconfirmed.contains(&occ));
    // 同じエラーが次に届いたとき、発生番号は元のまま(確かめられて未確認が外れる)
    apply(
        &mut c,
        info_report(5, "e", "f.gcode.3mf", "Anycubic Kobra 3"),
    );
    assert_eq!(c.state.errors.len(), 1);
    assert_eq!(c.state.errors[0].occurrence, occ);
    assert!(c.unconfirmed.is_empty());
    // code を読めた info(正常)で閉じる(別の接続で、同じことをもう一度)
    c.mark_unconfirmed();
    c.begin_session(Redactor::without_secrets());
    apply(
        &mut c,
        info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3"),
    );
    assert!(c.state.errors.is_empty(), "{:?}", c.state.errors);
    assert!(c.unconfirmed.is_empty());
}

/// `print` 由来のエラーは、`print` で `code` を読めたレポートでだけ閉じる。
#[test]
fn a_print_error_is_closed_only_by_a_print_report_with_a_code() {
    let mut c = collector_with_secrets();
    apply(&mut c, json!({"type": "print", "code": 9, "msg": ""}));
    let occ = c.state.errors[0].occurrence;
    c.mark_unconfirmed();
    c.begin_session(Redactor::without_secrets());
    apply(
        &mut c,
        info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3"),
    );
    apply(&mut c, tempature_report(200));
    apply(&mut c, box_report("PLA"));
    apply(&mut c, json!({"type": "print", "msg": ""}));
    assert!(c.unconfirmed.contains(&occ) && c.state.errors.len() == 1);
    apply(&mut c, json!({"type": "print", "code": 200}));
    assert!(c.state.errors.is_empty() && c.unconfirmed.is_empty());
}

/// つなぎ直した直後の `print` の 10401(`用户发起`)は、確かめ直しも解消の根拠にもしない。切断前の 10107 や、
/// 別のコードで開いていた print のエラーは未確認のまま元の発生番号を残し、同じ 10107 が届けば同じ番号で確かめられる
/// (10401 で閉じて、次の 10107 を新しい発生番号で開き直さない)。
#[test]
fn a_print_user_pause_after_reconnecting_does_not_settle_an_unconfirmed_print_error() {
    for code in [10107, 9] {
        let mut c = collector_with_secrets();
        apply(
            &mut c,
            json!({"type": "print", "action": "pause", "code": code, "msg": "Filament is runout"}),
        );
        let occ = c.state.errors[0].occurrence;
        c.mark_unconfirmed();
        c.begin_session(Redactor::without_secrets());
        assert!(c.unconfirmed.contains(&occ));
        // つなぎ直した直後の 10401: 届いたことは数えるが、閉じない・確かめたことにしない
        for _ in 0..2 {
            apply(
                &mut c,
                json!({"type": "print", "action": "pause", "code": 10401, "msg": "用户发起"}),
            );
            assert_eq!(c.state.errors.len(), 1, "code={code}");
            assert_eq!(c.state.errors[0].occurrence, occ, "code={code}");
            assert!(c.unconfirmed.contains(&occ), "未確認のまま code={code}");
        }
        // 同じコードが届けば、同じ発生番号のまま確かめられる(開き直さない)
        apply(
            &mut c,
            json!({"type": "print", "action": "pause", "code": code, "msg": "Filament is runout"}),
        );
        assert_eq!(c.state.errors.len(), 1);
        assert_eq!(c.state.errors[0].occurrence, occ, "code={code}");
        assert!(c.unconfirmed.is_empty());
    }
}

/// ジョブの失敗は、`project` を読めた `info` で確かめる・閉じる。`project` の無い `info` や `project: {}` では動かさない。
#[test]
fn a_failed_job_is_settled_only_by_an_info_whose_project_is_readable() {
    let failed = json!({"type": "info", "action": "report", "code": 200, "data": {
        "state": "free",
        "project": {"filename": "f.gcode.3mf", "state": "failed", "print_status": 3, "progress": 10, "task_id": 3}}});
    let mut c = collector_with_secrets();
    apply(&mut c, failed);
    assert_eq!(c.state.errors.len(), 1);
    c.mark_unconfirmed();
    c.begin_session(Redactor::without_secrets());
    // project の鍵が無い・空・型違いの info は有効でも、ジョブの失敗は動かさない
    for data in [
        json!({"state": "free"}),
        json!({"state": "free", "project": {}}),
        json!({"state": "free", "project": 5}),
    ] {
        let r = apply(
            &mut c,
            json!({"type": "info", "action": "report", "code": 200, "data": data}),
        );
        assert!(r.valid_info);
        assert_eq!(c.state.errors.len(), 1, "{:?}", c.state.errors);
        assert!(!c.unconfirmed.is_empty());
    }
    // project が null(ジョブなし)なら閉じる
    apply(
        &mut c,
        json!({"type": "info", "action": "report", "code": 200, "data": {"state": "free", "project": null}}),
    );
    assert!(c.state.errors.is_empty());
    assert!(c.state.failed_job.is_none());
    assert!(c.unconfirmed.is_empty());
}

#[test]
fn a_new_job_after_reconnecting_closes_the_failed_job() {
    let mut c = collector_with_secrets();
    let failed = json!({"type": "info", "action": "report", "code": 200, "data": {
        "state": "free",
        "project": {"filename": "f.gcode.3mf", "state": "failed", "print_status": 3, "progress": 10, "task_id": 3}}});
    apply(&mut c, failed);
    c.mark_unconfirmed();
    c.begin_session(Redactor::without_secrets());
    let other = json!({"type": "info", "action": "report", "code": 200, "data": {
        "state": "busy",
        "project": {"filename": "other.gcode.3mf", "state": "printing", "print_status": 1, "progress": 1, "task_id": 4}}});
    apply(&mut c, other);
    assert!(c.state.errors.is_empty(), "{:?}", c.state.errors);
    assert!(c.state.failed_job.is_none());
    assert!(c.unconfirmed.is_empty());
}

#[test]
fn a_failed_job_that_is_reported_again_after_reconnecting_keeps_its_occurrence() {
    let mut c = collector_with_secrets();
    let failed = json!({"type": "info", "action": "report", "code": 200, "data": {
        "state": "free",
        "project": {"filename": "f.gcode.3mf", "state": "failed", "print_status": 3, "progress": 10, "task_id": 3}}});
    apply(&mut c, failed.clone());
    let occ = c.state.errors[0].occurrence;
    c.mark_unconfirmed();
    c.begin_session(Redactor::without_secrets());
    assert!(c.unconfirmed.contains(&occ));
    apply(&mut c, failed);
    assert!(c.unconfirmed.is_empty());
    assert_eq!(c.state.errors[0].occurrence, occ);
    assert!(c.state.failed_job.is_some());
}

fn ace_get_info(boxes: Value) -> Value {
    json!({"type": "multiColorBox", "action": "getInfo", "code": 200, "data": {"multi_color_box": boxes}})
}

fn ace_partial(action: &str, boxes: Value) -> Value {
    json!({"type": "multiColorBox", "action": action, "code": 200, "data": {"multi_color_box": boxes}})
}

fn ace_feed_error(c: &Collector) -> Option<(u64, i64)> {
    c.state
        .errors
        .iter()
        .find(|e| e.source == ErrorSource::AceFeed)
        .map(|e| (e.occurrence, e.code))
}

/// 給紙のエラーのあとでつなぎ直す。箱の値(古い接続のもの)は残るが、この接続で届くまで確かめたことにしない。
fn reconnected_with_ace_error(boxes: Value) -> (Collector, u64) {
    let mut c = collector_with_secrets();
    apply(&mut c, ace_get_info(boxes));
    let (occ, _) = ace_feed_error(&c).expect("給紙のエラーが開く");
    c.mark_unconfirmed();
    c.begin_session(Redactor::without_secrets());
    assert!(c.unconfirmed.contains(&occ));
    (c, occ)
}

#[test]
fn an_ace_partial_update_does_not_settle_the_feed_error_before_get_info() {
    let (mut c, occ) = reconnected_with_ace_error(json!([{"id": 0, "feed_status": {"code": 31}}]));
    // feed_status を含まない部分更新(autoUpdateInfo・autoUpdateDryStatus・id なし)・読めない箱
    for r in [
        ace_partial("autoUpdateInfo", json!([{"id": 0, "loaded_slot": 2}])),
        ace_partial("autoUpdateDryStatus", json!([{"id": 0, "temp": 40}])),
        ace_partial("autoUpdateInfo", json!([{"loaded_slot": 1}])),
        ace_partial("autoUpdateInfo", json!([{"id": "x"}])),
        // 箱が 1 つも読めない getInfo(箱全体の状態はわからない)
        ace_get_info(json!([])),
        json!({"type": "multiColorBox", "action": "getInfo", "code": 200, "data": {}}),
        json!({"type": "multiColorBox", "action": "getInfo", "code": 200}),
        // 返事の形が違う(action が getInfo でない)箱の一覧
        ace_partial("setInfo", json!([{"id": 0, "slots": []}])),
    ] {
        apply(&mut c, r);
        assert_eq!(
            ace_feed_error(&c).map(|e| e.0),
            Some(occ),
            "閉じない・番号が変わらない"
        );
        assert!(c.unconfirmed.contains(&occ), "未確認のまま");
    }
    // getInfo が同じコードを返せば、同じ発生番号のまま確かめられる
    apply(
        &mut c,
        ace_get_info(json!([{"id": 0, "feed_status": {"code": 31}}])),
    );
    assert_eq!(ace_feed_error(&c), Some((occ, 31)));
    assert!(c.unconfirmed.is_empty());
}

#[test]
fn an_ace_partial_update_with_the_old_error_code_confirms_it_for_that_box() {
    // 給紙の部分更新(feedFilament)が、同じ箱の feed_status.code を同じ値で届けた: 確かめられる
    let (mut c, occ) = reconnected_with_ace_error(json!([{"id": 0, "feed_status": {"code": 31}}]));
    apply(
        &mut c,
        ace_partial(
            "feedFilament",
            json!([{"id": 0, "feed_status": {"code": 31}}]),
        ),
    );
    assert_eq!(ace_feed_error(&c), Some((occ, 31)));
    assert!(c.unconfirmed.is_empty());
}

#[test]
fn a_get_info_without_the_error_closes_it_and_old_codes_do_not_reopen_it() {
    let (mut c, occ) = reconnected_with_ace_error(json!([{"id": 0, "feed_status": {"code": 31}}]));
    // 返事に feed_status が無い(箱は読めた): 箱全体の状態がわかる返事なので、確かめられなかったエラーは閉じる
    apply(&mut c, ace_get_info(json!([{"id": 0, "loaded_slot": 1}])));
    assert!(ace_feed_error(&c).is_none(), "{:?}", c.state.errors);
    assert!(c.unconfirmed.is_empty());
    // 古い code は捨てている: 次の部分更新で、同じエラーを新しい番号で開き直さない
    apply(
        &mut c,
        ace_partial("autoUpdateInfo", json!([{"id": 0, "loaded_slot": 2}])),
    );
    assert!(ace_feed_error(&c).is_none(), "{occ}: {:?}", c.state.errors);
    // 明示的な正常値(200)が部分更新で届いても閉じない(閉じるのは getInfo だけ)。getInfo が正常値で届いたら閉じる
    let (mut c, occ) = reconnected_with_ace_error(json!([{"id": 0, "feed_status": {"code": 31}}]));
    apply(
        &mut c,
        ace_partial(
            "feedFilament",
            json!([{"id": 0, "feed_status": {"code": 200}}]),
        ),
    );
    assert_eq!(ace_feed_error(&c), Some((occ, 31)));
    assert!(
        c.unconfirmed.contains(&occ),
        "部分更新の 200 では未確認のまま"
    );
    apply(
        &mut c,
        ace_get_info(json!([{"id": 0, "feed_status": {"code": 200}}])),
    );
    assert!(ace_feed_error(&c).is_none());
    assert!(c.unconfirmed.is_empty());
}

/// 複数の箱: 正常な箱だけ更新されても、別の箱のエラーは閉じない・確かめられない。
#[test]
fn a_normal_box_update_does_not_close_another_boxs_feed_error() {
    for (bad, ok) in [(0u8, 1u8), (1, 0)] {
        let boxes = json!([
            {"id": bad, "feed_status": {"code": 31}},
            {"id": ok, "feed_status": {"code": 200}},
        ]);
        let (mut c, occ) = reconnected_with_ace_error(boxes);
        // 正常な箱の部分更新(feed_status.code = 200 を明示)
        apply(
            &mut c,
            ace_partial(
                "feedFilament",
                json!([{"id": ok, "feed_status": {"code": 200}}]),
            ),
        );
        assert_eq!(ace_feed_error(&c), Some((occ, 31)), "bad={bad}");
        assert!(
            c.unconfirmed.contains(&occ),
            "bad={bad}: 確かめられていない"
        );
        // 正常な箱が feed_status を含まない部分更新でも同じ
        apply(
            &mut c,
            ace_partial("autoUpdateInfo", json!([{"id": ok, "loaded_slot": 0}])),
        );
        assert_eq!(ace_feed_error(&c).map(|e| e.0), Some(occ), "bad={bad}");
        assert!(c.unconfirmed.contains(&occ));
        // エラーの箱が明示的な正常値を部分更新で届けても、未確認のエラーは閉じない
        apply(
            &mut c,
            ace_partial(
                "feedFilament",
                json!([{"id": bad, "feed_status": {"code": 200}}]),
            ),
        );
        assert_eq!(ace_feed_error(&c), Some((occ, 31)), "bad={bad}");
        assert!(c.unconfirmed.contains(&occ), "bad={bad}");
        // getInfo が箱全体を返せば閉じる
        apply(
            &mut c,
            ace_get_info(json!([
                {"id": bad, "feed_status": {"code": 200}},
                {"id": ok, "feed_status": {"code": 200}},
            ])),
        );
        assert!(
            ace_feed_error(&c).is_none(),
            "bad={bad}: {:?}",
            c.state.errors
        );
        assert!(c.unconfirmed.is_empty());
    }
}

/// 2 つの箱がどちらもエラー: 片方が正常になると、残ったもう片方のコードで新しい発生になる(確かめられるまで未確認)。
#[test]
fn when_one_of_two_failing_boxes_recovers_the_remaining_error_is_not_confirmed_by_old_values() {
    let boxes = json!([
        {"id": 0, "feed_status": {"code": 31}},
        {"id": 1, "feed_status": {"code": 32}},
    ]);
    let (mut c, occ) = reconnected_with_ace_error(boxes);
    apply(
        &mut c,
        ace_partial(
            "feedFilament",
            json!([{"id": 0, "feed_status": {"code": 200}}]),
        ),
    );
    // 残るのは箱 1 の古い値(32)。新しい発生でも、確かめられるまでは未確認
    let (new_occ, code) = ace_feed_error(&c).expect("箱 1 のエラーが残る");
    assert_eq!(code, 32);
    assert_ne!(new_occ, occ);
    assert!(c.unconfirmed.contains(&new_occ));
    // 箱 1 が同じコードを届ければ確かめられる
    apply(
        &mut c,
        ace_partial(
            "feedFilament",
            json!([{"id": 1, "feed_status": {"code": 32}}]),
        ),
    );
    assert_eq!(ace_feed_error(&c), Some((new_occ, 32)));
    assert!(c.unconfirmed.is_empty());
}

/// 箱 0 に古い異常があり、`getInfo` が箱 1 の異常だけを返したとき: 同じレポートの処理の中で、箱 1 の異常が
/// 公開される(箱 0 の古い値で元の箱が選ばれて、箱 1 の異常が次のレポートまで出ない、ということがない)。
#[test]
fn a_get_info_with_only_the_other_boxs_error_publishes_that_error_in_the_same_report() {
    let (mut c, old) = reconnected_with_ace_error(json!([{"id": 0, "feed_status": {"code": 31}}]));
    apply(
        &mut c,
        ace_get_info(json!([{"id": 1, "feed_status": {"code": 32}}])),
    );
    let (occ, code) = ace_feed_error(&c).expect("箱 1 の異常が、このレポートで公開される");
    assert_eq!(code, 32);
    assert_ne!(occ, old, "箱 0 の古い異常は閉じて、新しい発生になる");
    assert!(
        !c.unconfirmed.contains(&occ),
        "この接続で届いた値なので確かめられている"
    );
    assert!(c.unconfirmed.is_empty());
    // 箱 0 の古い値は無効になっている(次の部分更新で開き直さない)
    assert_eq!(
        c.state.ace.iter().find(|b| b.id == 0).unwrap().feed_code,
        None
    );
    apply(
        &mut c,
        ace_partial("autoUpdateInfo", json!([{"id": 0, "loaded_slot": 2}])),
    );
    assert_eq!(ace_feed_error(&c), Some((occ, 32)));
    // 箱 1 が正常に戻れば閉じる(この接続で届いた値なので、部分更新でも閉じる)
    apply(
        &mut c,
        ace_partial(
            "feedFilament",
            json!([{"id": 1, "feed_status": {"code": 200}}]),
        ),
    );
    assert!(ace_feed_error(&c).is_none(), "{:?}", c.state.errors);
}

/// (a) 前の接続で箱 0 が 31、つなぎ直したあとの部分更新で箱 1 が 32: 箱 0 の古い 31 で元の箱が選ばれて、箱 1 の 32 が
/// 隠れない。届いた 32 が、そのレポートの処理の中で新しい発生として公開され、確かめられている。
#[test]
fn a_partial_update_with_a_new_error_on_another_box_beats_the_old_error_of_a_lower_box() {
    let (mut c, old) = reconnected_with_ace_error(json!([{"id": 0, "feed_status": {"code": 31}}]));
    apply(
        &mut c,
        ace_partial(
            "feedFilament",
            json!([{"id": 1, "feed_status": {"code": 32}}]),
        ),
    );
    let (occ, code) = ace_feed_error(&c).expect("箱 1 の異常が公開される");
    assert_eq!(code, 32, "{:?}", c.state.errors);
    assert_ne!(occ, old, "箱 0 の古い 31 は閉じて、新しい発生になる");
    assert!(
        !c.unconfirmed.contains(&occ),
        "この接続で届いた値なので確かめられている"
    );
    // 箱 0 の古い値は、箱を読めた getInfo が値を返さなければ捨てられる(箱 1 は同じコードで確かめられる)
    apply(
        &mut c,
        ace_get_info(json!([{"id": 1, "feed_status": {"code": 32}}])),
    );
    assert_eq!(ace_feed_error(&c), Some((occ, 32)));
    assert_eq!(
        c.state.ace.iter().find(|b| b.id == 0).unwrap().feed_code,
        None
    );
}

/// (b) 前の接続で両箱が異常。部分更新で箱 0 の異常を確かめたあと(箱 0 のエラーは確かめ済み)、`getInfo` が箱 0 の
/// 200 だけを返した: 箱 0 は閉じ、箱 1 の古い異常は、今のエラーが確かめ済みでも捨てられて、新しい発生番号で開かない。
#[test]
fn a_get_info_with_only_one_box_does_not_reopen_the_other_boxs_old_error_as_a_new_occurrence() {
    let boxes = json!([
        {"id": 0, "feed_status": {"code": 31}},
        {"id": 1, "feed_status": {"code": 32}},
    ]);
    let (mut c, occ) = reconnected_with_ace_error(boxes);
    // 部分更新で、箱 0 が同じ異常を届けて確かめられる(箱 1 の値はまだ古い)
    apply(
        &mut c,
        ace_partial(
            "feedFilament",
            json!([{"id": 0, "feed_status": {"code": 31}}]),
        ),
    );
    assert_eq!(ace_feed_error(&c), Some((occ, 31)));
    assert!(c.unconfirmed.is_empty(), "確かめ済み");
    let before = c.state.errors.clone();
    apply(
        &mut c,
        ace_get_info(json!([{"id": 0, "feed_status": {"code": 200}}])),
    );
    assert!(
        ace_feed_error(&c).is_none(),
        "箱 1 の古い 32 は新しい発生で開かない: {before:?} -> {:?}",
        c.state.errors
    );
    assert!(c.unconfirmed.is_empty());
    assert_eq!(
        c.state.ace.iter().find(|b| b.id == 1).unwrap().feed_code,
        None
    );
}

/// (b の変形) 箱 0 が正常になる部分更新(未確認の 31 は箱 1 の古い 32 に開き直る)のあと、`getInfo` が箱 0 の 200
/// だけを返したら、その未確認のエラーは閉じる。
#[test]
fn a_get_info_with_only_one_box_closes_the_unconfirmed_error_of_the_other_box() {
    let boxes = json!([
        {"id": 0, "feed_status": {"code": 31}},
        {"id": 1, "feed_status": {"code": 32}},
    ]);
    let (mut c, _) = reconnected_with_ace_error(boxes);
    apply(
        &mut c,
        ace_partial(
            "feedFilament",
            json!([{"id": 0, "feed_status": {"code": 200}}]),
        ),
    );
    let (mid, code) = ace_feed_error(&c).expect("箱 1 の古い値が未確認で残る");
    assert_eq!(code, 32);
    assert!(c.unconfirmed.contains(&mid));
    apply(
        &mut c,
        ace_get_info(json!([{"id": 0, "feed_status": {"code": 200}}])),
    );
    assert!(ace_feed_error(&c).is_none(), "{:?}", c.state.errors);
    assert!(c.unconfirmed.is_empty());
}

/// 未確認の給紙のエラーは、別の箱の正常値の部分更新でも、そのエラーの箱の正常値の部分更新でも閉じない。
/// 閉じるのは `getInfo` が箱を読めた返事で、そのエラーを確かめなかったときだけ。
#[test]
fn an_unconfirmed_feed_error_is_not_closed_by_any_partial_update_even_with_200() {
    for partial_box in [0u8, 1] {
        let (mut c, occ) = reconnected_with_ace_error(json!([
            {"id": 0, "feed_status": {"code": 31}},
            {"id": 1, "feed_status": {"code": 200}},
        ]));
        for action in ["feedFilament", "autoUpdateInfo", "setInfo"] {
            let r = apply(
                &mut c,
                ace_partial(
                    action,
                    json!([{"id": partial_box, "feed_status": {"code": 200}}]),
                ),
            );
            assert!(r.changed);
            assert_eq!(
                ace_feed_error(&c),
                Some((occ, 31)),
                "{action} box={partial_box}: {:?}",
                c.state.errors
            );
            assert!(c.unconfirmed.contains(&occ), "{action} box={partial_box}");
        }
        // 箱を読めた getInfo が、そのエラーを確かめなければ閉じる
        apply(
            &mut c,
            ace_get_info(json!([{"id": partial_box, "feed_status": {"code": 200}}])),
        );
        assert!(ace_feed_error(&c).is_none(), "box={partial_box}");
        assert!(c.unconfirmed.is_empty());
    }
}

#[test]
fn the_first_valid_info_time_is_recorded_once() {
    let mut c = collector_with_secrets();
    let t0 = Instant::now();
    c.apply(
        tempature_report(200).to_string().as_bytes(),
        t0,
        SystemTime::UNIX_EPOCH,
    );
    assert!(c.first_info_at.is_none());
    let t1 = t0 + Duration::from_millis(5);
    let t2 = t0 + Duration::from_millis(9);
    let info = info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3").to_string();
    c.apply(info.as_bytes(), t1, SystemTime::UNIX_EPOCH);
    c.apply(info.as_bytes(), t2, SystemTime::UNIX_EPOCH);
    assert_eq!((c.first_info_at, c.last_info_at), (Some(t1), Some(t2)));
}

/// 初回の接続に失敗(`Offline`)したあと、再購読できたら、スナップショットは `Offline` のまま
/// `subscribed` になり、画面は「接続できません」ではなく「状態を待っています」になる。
#[test]
fn a_resubscribe_after_a_first_failure_waits_for_the_first_info() {
    use crate::printer::view::{Clock, view_of};
    use miharashi_render::printer::{CenterView, Phase};
    let shared = Shared::new();
    let log: LogFn = Arc::new(|_| {});
    let mut publisher = Publisher::new(shared, log, 60, Duration::from_secs(10));
    let c = collector_with_secrets();
    let clock = Clock {
        now: Instant::now(),
        wall: chrono::Local::now(),
    };
    let phase = |p: &Publisher| view_of(&p.last, &clock, 60, CenterView::Plain, false).phase;
    publisher.set_offline(LinkError::Unreachable, &c);
    assert!(matches!(
        phase(&publisher),
        Phase::Connecting { failure: Some(_) }
    ));
    // 次の試行が購読まで届いた(最初の info はまだ)
    publisher.on_event(Event::Subscribed, &c);
    assert!(matches!(publisher.last.link, Link::Offline { .. }));
    assert!(publisher.last.subscribed);
    assert_eq!(phase(&publisher), Phase::WaitingInfo);
    // また切れたら、接続できない
    publisher.set_offline(LinkError::Timeout, &c);
    assert!(matches!(
        phase(&publisher),
        Phase::Connecting { failure: Some(_) }
    ));
}

/// 切断の通し番号(`disconnects`)は、`Offline` に変わるたびに 1 つ進み、再試行の失敗では進まない(世代も進めない)。
/// つなぎ直してまた切れたら、もう 1 つ進む。アラートの枠は、周期が止まっている間に切断をまたいだことをこれで知る。
#[test]
fn the_disconnect_counter_advances_once_per_drop_and_not_per_retry() {
    let shared = Shared::new();
    let log: LogFn = Arc::new(|_| {});
    let mut publisher = Publisher::new(shared.clone(), log, 60, Duration::from_secs(10));
    let c = collector_with_secrets();
    assert_eq!(shared.load().disconnects, 0);
    publisher.set_offline(LinkError::Unreachable, &c);
    let first = shared.load();
    assert_eq!(first.disconnects, 1);
    // 再試行の失敗(理由が同じ)では、通し番号も世代も進めない
    publisher.set_offline(LinkError::Unreachable, &c);
    assert_eq!(shared.load().disconnects, 1);
    assert_eq!(shared.load().generation, first.generation);
    // 理由が変わっても、`Offline` のままなら同じ切断
    publisher.set_offline(LinkError::Timeout, &c);
    assert_eq!(shared.load().disconnects, 1);
    // つながって、また切れたら進む
    let mut c2 = collector_with_secrets();
    let info = info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3").to_string();
    let r = c2.apply(info.as_bytes(), Instant::now(), SystemTime::UNIX_EPOCH);
    publisher.on_event(
        Event::Changed {
            valid_info: r.valid_info,
        },
        &c2,
    );
    assert!(matches!(shared.load().link, Link::Online));
    assert_eq!(shared.load().disconnects, 1, "つながっただけでは進めない");
    publisher.set_offline(LinkError::Timeout, &c2);
    assert_eq!(shared.load().disconnects, 2);
}

/// 終了予定の基準(`remain_at`)は、残り時間の値と揃える。有効な `remain_time` を持つ `info` で更新し、
/// `project` を読めて残り時間が無い `info`(`remain_time` なし・`project` が null)では捨てる。
/// 温度などほかのレポートでは動かさず、panic のあとの復元でも戻る。
#[test]
fn the_remain_time_stamp_moves_only_with_a_valid_remain_time() {
    let mut c = collector_with_secrets();
    let t0 = Instant::now();
    let at = |c: &mut Collector, v: Value, t: Instant| {
        c.apply(v.to_string().as_bytes(), t, SystemTime::UNIX_EPOCH);
    };
    at(&mut c, tempature_report(200), t0);
    assert_eq!(c.remain_at, None);
    let t1 = t0 + Duration::from_secs(5);
    at(
        &mut c,
        info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3"),
        t1,
    );
    assert_eq!(c.remain_at, Some(t1));
    // 温度だけのレポートでは動かさない
    at(&mut c, tempature_report(200), t1 + Duration::from_secs(10));
    assert_eq!(c.remain_at, Some(t1));
    // `remain_time` が無い(読めない)`info` は、残り時間と一緒に基準も捨てる(古い基準に新しい値が
    // 乗って、終了予定が出続けることがない)
    let mut no_remain = info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3");
    no_remain["data"]["project"]
        .as_object_mut()
        .unwrap()
        .remove("remain_time");
    at(&mut c, no_remain, t1 + Duration::from_secs(20));
    assert_eq!(c.remain_at, None);
    assert_eq!(c.state.job.as_ref().unwrap().remain_time_min, None);
    // 温度だけのレポートでは、基準が無いままも動かさない
    at(&mut c, tempature_report(200), t1 + Duration::from_secs(25));
    assert_eq!(c.remain_at, None);
    // 新しい値で更新する
    let t2 = t1 + Duration::from_secs(30);
    at(
        &mut c,
        info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3"),
        t2,
    );
    assert_eq!(c.remain_at, Some(t2));
    // ジョブが無くなった(`project` が null)`info` でも基準を捨てる
    let mut idle = info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3");
    idle["data"]["project"] = Value::Null;
    at(&mut c, idle, t2 + Duration::from_secs(1));
    assert_eq!(c.remain_at, None);
    assert!(c.state.job.is_none());
    at(
        &mut c,
        info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3"),
        t2,
    );
    assert_eq!(c.remain_at, Some(t2));
    // 公開したスナップショットに入り、復元でも戻る
    let shared = Shared::new();
    let log: LogFn = Arc::new(|_| {});
    let mut publisher = Publisher::new(shared, log, 60, Duration::from_secs(10));
    publisher.on_event(Event::Changed { valid_info: true }, &c);
    assert_eq!(publisher.last.remain_at, Some(t2));
    c.remain_at = None;
    c.restore_from(&publisher.last.clone());
    assert_eq!(c.remain_at, Some(t2));
}

#[test]
fn restoring_after_a_panic_returns_to_the_last_published_value() {
    let shared = Shared::new();
    let log: LogFn = Arc::new(|_| {});
    let mut publisher = Publisher::new(shared, log, 60, Duration::from_secs(10));
    let mut c = collector_with_secrets();
    apply(
        &mut c,
        info_report(5, "e", "f.gcode.3mf", "Anycubic Kobra 3"),
    );
    publisher.on_event(Event::Changed { valid_info: true }, &c);
    let published = publisher.last.clone();
    // 公開したあとに、途中まで書き換わった状態
    c.state.model_name = Some("half written".into());
    c.state.errors.clear();
    c.restore_from(&published);
    assert_eq!(c.state, published.state);
    assert_eq!(c.last_info_at, published.last_info_at);
}

// ---- 単体 ----

#[test]
fn backoff_doubles_up_to_the_cap_and_resets() {
    let mut b = Backoff::new(Duration::from_secs(5), Duration::from_secs(60));
    let waits: Vec<u64> = (0..8).map(|_| b.take().as_secs()).collect();
    assert_eq!(waits, [5, 10, 20, 40, 60, 60, 60, 60]);
    b.reset();
    assert_eq!(b.take().as_secs(), 5);
    assert_eq!(b.take().as_secs(), 10);
}

#[test]
fn production_timings_match_the_design() {
    let t = Timings::production(5, 60);
    assert_eq!(t.tcp_connect, Duration::from_secs(5));
    assert_eq!(t.tls_handshake, Duration::from_secs(10));
    assert_eq!(t.connack_wait, Duration::from_secs(15));
    assert_eq!(t.read_tick, Duration::from_secs(1));
    assert_eq!(t.write_timeout, Duration::from_secs(5));
    assert_eq!(t.ping_every, Duration::from_secs(30));
    assert_eq!(t.temp_every, Duration::from_secs(10));
    assert_eq!(t.backoff_start, Duration::from_secs(5));
    assert_eq!(t.backoff_max, Duration::from_secs(60));
    assert_eq!(t.keepalive_secs, 60);
    // 切断の条件は max(poll × 6, 30, stale + 30) 秒。既定(poll 5・stale 60)では STALE(60 秒)が先、OFFLINE(90 秒)が後
    assert_eq!(t.info_dead, Duration::from_secs(90));
    assert!(t.info_dead > Duration::from_secs(60));
    assert_eq!(Timings::production(2, 4).info_dead, Duration::from_secs(34));
    assert_eq!(
        Timings::production(5, 10).info_dead,
        Duration::from_secs(40)
    );
    assert_eq!(
        Timings::production(5, 10).poll_every,
        Duration::from_secs(5)
    );
    assert_eq!(
        Timings::production(10, 20).info_dead,
        Duration::from_secs(60)
    );
    assert_eq!(
        Timings::production(60, 120).info_dead,
        Duration::from_secs(360)
    );
    assert_eq!(
        Timings::production(60, 3600).info_dead,
        Duration::from_secs(3630)
    );
}

/// AC5: どの `poll_secs` と `stale_secs`(検証を通る組)でも、無応答の切断は STALE より後。
#[test]
fn info_dead_is_always_after_stale() {
    let d = crate::config::ConfigPrinter::default();
    assert!(
        Timings::production(d.poll_secs, d.stale_secs).info_dead
            > Duration::from_secs(d.stale_secs)
    );
    for poll in 2..=60u64 {
        for stale in [poll * 2, 60.max(poll * 2), 600, 3600] {
            assert!(
                Timings::production(poll, stale).info_dead >= Duration::from_secs(stale + 30),
                "poll={poll} stale={stale}"
            );
        }
    }
}

#[test]
fn the_panic_line_has_only_the_thread_and_the_place() {
    let line = panic_line("printer", Some(std::panic::Location::caller()));
    assert!(line.starts_with("printer: panic(printer) "), "{line}");
    assert!(line.contains("worker_tests.rs:"), "{line}");
    assert_eq!(
        panic_line("printer-check", None),
        "printer: panic(printer-check)"
    );
}

#[test]
fn the_hook_prints_only_the_place_for_printer_threads() {
    install_panic_hook();
    install_panic_hook(); // 2 回目は何もしない
    let r = std::thread::Builder::new()
        .name("printer-hooktest".into())
        .spawn(|| {
            panic!("secret message {TOKEN} {PASS} {DEVICE_ID}");
        })
        .unwrap()
        .join();
    assert!(r.is_err());
    let lines: Vec<String> = HOOK_LINES
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains("printer-hooktest"))
        .cloned()
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_no_secret("panic の hook", &lines[0]);
    assert!(lines[0].contains("worker_tests.rs:"), "{}", lines[0]);
}

#[test]
fn a_tls_connection_to_a_plaintext_peer_or_a_closed_port_fails_with_a_kind_only() {
    let t = test_timings();
    let mut c = TlsConnector::new().unwrap();
    // 閉じた口
    let closed = TcpListener::bind((LOCAL, 0)).unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    assert_eq!(
        c.connect(Ipv4Addr::LOCALHOST, port, &t).err(),
        Some(LinkError::Unreachable)
    );
    // TLS ではない相手(平文の文字列を返して閉じる)
    let l = TcpListener::bind((LOCAL, 0)).unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((mut s, _)) = l.accept() {
            let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\nnot tls at all");
        }
    });
    assert_eq!(
        c.connect(Ipv4Addr::LOCALHOST, port, &t).err(),
        Some(LinkError::Tls)
    );
}

// ---- AC12: 秘密を出さない ----

/// 偽の秘密(token・password・user・deviceId・IP・MAC・URL)を混ぜた値を返すブローカーで worker を動かし、取り込んだ値
/// (`PrinterState`・`PrinterSnapshot` の `Debug`)と出力(ログ・`LinkError`・`ConfigPrinter` の `Debug`・
/// `printer-check`)のどちらにも出ないことを確かめる。混ぜる場所は、エラーの原文(`msg`)に加えて、
/// ファイル名・機種名・FW・材質。
fn ac12_case(name: &str, msg: &str, file: &str, model: &str, fw: &str, material: &str) {
    ac12_case_extra(name, msg, file, model, fw, material, &[]);
}

/// 試験の値を入れた材質の欄(箱 0 のスロット 0)。16 文字までの `[A-Za-z0-9 ._+-]` の外の値は、欄ごと捨てられて
/// 空になる(先頭の一部だけ残さない)。
fn first_material(snap: &PrinterSnapshot) -> Option<String> {
    snap.state
        .ace
        .iter()
        .find(|b| b.id == 0)
        .and_then(|b| b.slots.iter().find(|s| s.index == 0))
        .and_then(|s| s.material.clone())
}

/// `extra`: `secrets()` のほかに、どこにも出てはいけない文字列(形だけで伏せる値の断片)。
fn ac12_case_extra(
    name: &str,
    msg: &str,
    file: &str,
    model: &str,
    fw: &str,
    material: &str,
    extra: &[&str],
) -> Arc<PrinterSnapshot> {
    let no_secret = |what: &str, text: &str| {
        assert_no_secret(what, text);
        for e in extra {
            assert!(!text.contains(e), "{what} に {e} が出ている: {text}");
        }
    };
    let dirty = reports(
        info_report_fw(5, msg, file, model, fw),
        tempature_report(200),
        material,
    );
    let rig = Rig::new(true, vec![Sc::Serve(dirty.clone(), false)]);
    let h = Harness::new();
    let shared = Shared::new();
    let handle = spawn(
        &local_config(),
        rig.wiring(&h),
        shared.clone(),
        h.stop.clone(),
    )
    .unwrap();
    wait_until("エラーが開く", || {
        let s = shared.load();
        matches!(s.link, Link::Online) && !s.state.errors.is_empty() && s.state.ace.len() == 1
    });
    h.stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();
    let snap = shared.load();
    // 取り込んだ状態の時点で消えている(値そのものを調べる。Debug だけに頼らない)
    let st = &snap.state;
    let fields: Vec<String> = [
        st.model_name.clone(),
        st.firmware.clone(),
        st.printer_state.clone(),
        st.job.as_ref().and_then(|j| j.filename.clone()),
    ]
    .into_iter()
    .flatten()
    .chain(st.errors.iter().map(|e| e.msg.clone()))
    .chain(
        st.ace
            .iter()
            .flat_map(|b| b.slots.iter().filter_map(|s| s.material.clone())),
    )
    .collect();
    for f in &fields {
        no_secret(&format!("{name}: 取り込んだ値"), f);
    }
    no_secret(
        &format!("{name}: PrinterState の Debug"),
        &format!("{:?}", snap.state),
    );
    no_secret(
        &format!("{name}: PrinterSnapshot の Debug"),
        &format!("{snap:?}"),
    );
    assert!(
        !st.errors[0].msg.is_empty(),
        "{name}: エラーの原文は伏せて残す"
    );
    for l in h.log_lines() {
        no_secret("ログ", &l);
    }
    for e in [
        LinkError::Unreachable,
        LinkError::LanModeOff,
        LinkError::Unsupported,
        LinkError::Rejected,
        LinkError::BadResponse,
        LinkError::Tls,
        LinkError::Mqtt,
        LinkError::Timeout,
        LinkError::Internal,
    ] {
        no_secret("LinkError", &format!("{e:?} {e}"));
    }
    // 設定の Debug は host を出さない
    no_secret("ConfigPrinter の Debug", &format!("{:?}", local_config()));

    // printer-check の出力
    let rig = Rig::new(true, vec![Sc::Serve(dirty, false)]);
    let h = Harness::new();
    let out = check::run_with(
        LOCAL.into(),
        60,
        rig.wiring(&h),
        h.stop.clone(),
        Duration::from_secs(10),
    );
    assert_eq!(out.code, 0, "{name}: {}", out.text);
    no_secret(&format!("{name}: printer-check の出力"), &out.text);
    assert!(
        out.text.contains("error source=info code=5 confirmed=yes"),
        "{}",
        out.text
    );
    assert!(out.text.contains("filename_len="), "{}", out.text);
    assert!(
        !out.text.contains(".gcode.3mf"),
        "ファイル名は出さない: {}",
        out.text
    );
    for h in h.log_lines() {
        no_secret("ログ(printer-check)", &h);
    }
    snap
}

#[test]
fn nothing_the_printer_sends_leaks_into_logs_debug_snapshots_or_check_output() {
    // 認証の欄に加えて、msg・filename・機種名・FW・材質のすべてに、秘密と IP・MAC・URL を混ぜる
    let url = format!("http://{LOCAL}:9/x?k={TOKEN}");
    let mixed = format!("{TOKEN} {PASS} {USER} {DEVICE_ID} {LOCAL} {MAC} {url}");
    ac12_case(
        "全部混ぜる",
        &mixed,
        &format!("{TOKEN}-{DEVICE_ID}-{MAC}.gcode.3mf"),
        &format!("Model {TOKEN}"),
        &format!("2.4.6 {PASS} {mixed}"),
        &format!("PLA {mixed}"),
    );
    // 秘密の値そのものではなく、IP・MAC・URL だけが入ったもの(値ではなく形で伏せる)
    let net = format!("{LOCAL} {MAC} http://{LOCAL}:9/x");
    ac12_case(
        "IP・MAC・URL だけ",
        &net,
        &format!("{LOCAL}-{MAC}.gcode.3mf"),
        &format!("Model {net}"),
        &format!("2.4.6 {net}"),
        &format!("PLA {net}"),
    );
    // 材質・FW・機種名だけが秘密そのもの
    ac12_case(
        "FW・材質・機種名だけ",
        "ok",
        "plain.gcode.3mf",
        TOKEN,
        DEVICE_ID,
        USER,
    );
}

/// 各欄(`msg`・ファイル名・機種名・FW・材質)に、各種の偽の秘密を 1 つずつ入れる。欄の長さの内側に置く
/// (長さで切られて消えたものを、伏せられたことにしない)。機種名・FW・材質は `[A-Za-z0-9 ._+-]` だけが値に
/// なるので、`:` や `/` を含むもの(コロン区切りの MAC・URL)は、伏せる前に文字の制限で落ちる。その欄では
/// 文字の制限を通る形(ハイフン区切りの MAC)で、形による伏せを確かめる。
#[test]
fn every_kind_of_fake_secret_in_every_field_is_gone_from_the_state_and_the_outputs() {
    #[derive(Clone, Copy, PartialEq)]
    enum Field {
        Msg,
        File,
        Model,
        Fw,
        Material,
    }
    // (欄の名前, 欄, 上限の文字数, 欄の中身)
    type FieldRow = (&'static str, Field, usize, fn(&str) -> String);
    let fields: [FieldRow; 5] = [
        ("msg", Field::Msg, 200, |s| format!("ok {s}")),
        ("filename", Field::File, 255, |s| {
            format!("part-{s}.gcode.3mf")
        }),
        ("model", Field::Model, 64, |s| format!("Kobra {s}")),
        ("fw", Field::Fw, 64, |s| s.to_string()),
        ("material", Field::Material, 16, |s| s.to_string()),
    ];
    let url = "https://example.invalid/a?b=c";
    // (名前, 値, 機種名・FW・材質の欄に入れられるか(文字の制限を通る形か), 出てはいけない断片)
    let kinds: [(&str, &str, bool, &[&str]); 7] = [
        ("token", TOKEN, true, &[]),
        ("password", PASS, true, &[]),
        ("deviceId", DEVICE_ID, true, &[]),
        ("IP", LOCAL, true, &[]),
        ("MAC(コロン)", MAC, false, &[]),
        (
            "MAC(ハイフン)",
            "AA-BB-CC-DD-EE-FF",
            true,
            &["AA-BB-CC-DD-EE-FF"],
        ),
        ("URL", url, false, &["example.invalid", "://"]),
    ];
    let mut ran = 0;
    for (fname, field, limit, wrap) in fields {
        for (kname, secret, identifier_ok, extra) in kinds {
            let identifier_field = matches!(field, Field::Model | Field::Fw | Field::Material);
            if identifier_field && !identifier_ok {
                continue;
            }
            let put = wrap(secret);
            if put.chars().count() > limit {
                // 欄に入りきらない(長さで切られて消えるので、この欄では確かめられない)
                assert!(
                    field == Field::Material,
                    "{fname} の欄に {kname} が入りきらない: {put}"
                );
                continue;
            }
            let (mut msg, mut file, mut model, mut fw, mut material) = (
                "ok".to_string(),
                "plain.gcode.3mf".to_string(),
                "Kobra".to_string(),
                "2.4.6".to_string(),
                "PLA".to_string(),
            );
            match field {
                Field::Msg => msg = put,
                Field::File => file = put,
                Field::Model => model = put,
                Field::Fw => fw = put,
                Field::Material => material = put,
            }
            ac12_case_extra(
                &format!("{fname} に {kname}"),
                &msg,
                &file,
                &model,
                &fw,
                &material,
                extra,
            );
            ran += 1;
        }
    }
    // 材質(16 文字)に入るのは、password と IP だけ。確かめた組み合わせが減ったら気づく
    assert!(ran >= 25, "確かめた組み合わせが減った: {ran}");
}

/// 材質の欄(16 文字・`[A-Za-z0-9 ._+-]`)の内側に入る MAC(ドット区切り)は、形で伏せる。欄の外(32 文字の token・
/// deviceId)は、欄ごと捨てられて空になり、先頭の 16 文字も出ない。機種名・FW・材質に URL だけを入れたときも、
/// 文字の制限で欄が捨てられて空になる(IP・MAC などの値は、`every_kind_of_fake_secret_...` の試験が見ている)。
/// 値はすべて偽物。
#[test]
fn values_outside_the_field_limits_leave_the_field_empty_and_leak_no_piece() {
    // 材質に、16 文字以内のドット区切りの MAC
    let snap = ac12_case_extra(
        "材質に MAC(ドット区切り)",
        "ok",
        "plain.gcode.3mf",
        "Kobra",
        "2.4.6",
        "aabb.ccdd.eeff",
        &["aabb.ccdd.eeff", "aabb.ccdd"],
    );
    assert!(
        first_material(&snap).is_none_or(|m| !m.contains("aabb")),
        "{:?}",
        first_material(&snap)
    );
    // 材質に 32 文字の token・deviceId: 欄が空になり、先頭の 16 文字も出ない
    for (name, secret) in [("token", TOKEN), ("deviceId", DEVICE_ID)] {
        assert_eq!(secret.chars().count(), 32);
        let head = &secret[..16];
        let snap = ac12_case_extra(
            &format!("材質に 32 文字の {name}"),
            "ok",
            "plain.gcode.3mf",
            "Kobra",
            "2.4.6",
            secret,
            &[head, &secret[16..]],
        );
        assert_eq!(first_material(&snap), None, "{name}: 欄が空になる");
    }
    // URL を単独で入れる(`:` と `/` は文字の制限の外): 機種名・FW・材質のそれぞれで、欄が捨てられる
    let long_url = "https://example.invalid/a?b=c";
    let short_url = "http://a.invalid"; // 16 文字(材質の長さの内側。落ちるのは文字の制限のため)
    assert_eq!(short_url.chars().count(), 16);
    let pieces: &[&str] = &["example.invalid", "a.invalid", "://"];
    let snap = ac12_case_extra(
        "機種名に URL だけ",
        "ok",
        "plain.gcode.3mf",
        long_url,
        "2.4.6",
        "PLA",
        pieces,
    );
    // 機種名は `model` を捨てて、次の候補(`printerName`)になる。URL の値は入らない
    assert_eq!(
        snap.state.model_name.as_deref(),
        Some("Anycubic Kobra 3"),
        "機種名の URL は捨てられる"
    );
    let snap = ac12_case_extra(
        "FW に URL だけ",
        "ok",
        "plain.gcode.3mf",
        "Kobra",
        long_url,
        "PLA",
        pieces,
    );
    assert_eq!(snap.state.firmware, None, "FW の欄が空になる");
    let snap = ac12_case_extra(
        "材質に URL だけ",
        "ok",
        "plain.gcode.3mf",
        "Kobra",
        "2.4.6",
        short_url,
        pieces,
    );
    assert_eq!(first_material(&snap), None, "材質の欄が空になる");
}

#[test]
fn abnormal_http_answers_fail_with_a_kind_and_never_follow_or_leak() {
    type ModeFn = fn(&Rig) -> HttpMode;
    let cases: Vec<(&str, ModeFn, LinkError)> = vec![
        (
            "リダイレクト",
            |r| HttpMode::Redirect(r.other_url.clone()),
            LinkError::BadResponse,
        ),
        ("巨大な本文", |_| HttpMode::Huge, LinkError::BadResponse),
        ("不正な JSON", |_| HttpMode::BadJson, LinkError::BadResponse),
        (
            "別の宛先の探索の文書",
            |_| HttpMode::OtherDest,
            LinkError::Unsupported,
        ),
        (
            "HTTP 500",
            |_| HttpMode::Status(500),
            LinkError::BadResponse,
        ),
        (
            "HTTP 403",
            |_| HttpMode::Status(403),
            LinkError::BadResponse,
        ),
        (
            "HTTP 204",
            |_| HttpMode::Status(204),
            LinkError::BadResponse,
        ),
        (
            "制御の拒否(code 401)",
            |_| HttpMode::CtrlRejected,
            LinkError::Rejected,
        ),
    ];
    for (name, mode, want) in cases {
        let rig = Rig::new(true, vec![Sc::Serve(good(), false)]);
        rig.set_mode(mode(&rig));
        let (reason, events, snap) = one_attempt(&rig);
        assert_eq!(reason, want, "{name}");
        assert!(events.is_empty(), "{name}: MQTT にはつながない");
        assert_eq!(rig.broker_conns.load(Ordering::Relaxed), 0, "{name}");
        assert_eq!(
            rig.other_hits.load(Ordering::Relaxed),
            0,
            "{name}: リダイレクト先・別の宛先へは一度も行かない"
        );
        assert_no_secret(name, &format!("{reason:?} {snap:?}"));
    }
}

// ---- AC15: printer-check ----

#[test]
fn printer_check_times_out_when_only_acks_arrive_and_prints_no_secret() {
    let rig = Rig::new(true, vec![Sc::AcksOnly]);
    let h = Harness::new();
    let out = check::run_with(
        LOCAL.into(),
        60,
        rig.wiring(&h),
        h.stop.clone(),
        Duration::from_secs(10),
    );
    assert_eq!(out.code, 1, "{}", out.text);
    assert!(out.text.contains("failed reason=timeout"), "{}", out.text);
    assert!(
        out.text.contains("subscribed=yes"),
        "購読はできた: {}",
        out.text
    );
    assert_no_secret("printer-check の出力", &out.text);
}

#[test]
fn printer_check_stops_at_its_own_deadline_even_when_the_attempt_is_stuck() {
    // 無応答のブローカー。接続の期限(試験では 250ms)より先に、check の期限(100ms)が来る
    let rig = Rig::new(true, vec![Sc::Silent]);
    let h = Harness::new();
    let mut wiring = rig.wiring(&h);
    // 接続の期限(CONNACK 待ち)は check の期限より十分長くして、止めるのは check の期限だけにする
    wiring.timings.connack_wait = Duration::from_secs(30);
    let limit = Duration::from_millis(300);
    let started = Instant::now();
    let out = check::run_with(LOCAL.into(), 60, wiring, h.stop.clone(), limit);
    let elapsed = started.elapsed();
    // 期限ちょうどから、確認の間隔(50ms)と実行の揺れを足した上限までに戻る
    assert!(elapsed >= limit, "期限より早く終わった: {elapsed:?}");
    assert!(
        elapsed < limit + Duration::from_millis(800),
        "期限に近い時間で戻る: {elapsed:?}"
    );
    assert_eq!(out.code, 1);
    assert!(out.text.contains("failed reason=timeout"), "{}", out.text);
}

#[test]
fn printer_check_names_the_link_error_when_it_cannot_connect() {
    let rig = Rig::new(true, vec![Sc::ConnAckRefused]);
    let h = Harness::new();
    let out = check::run_with(
        LOCAL.into(),
        60,
        rig.wiring(&h),
        h.stop.clone(),
        Duration::from_secs(10),
    );
    assert_eq!(out.code, 1);
    assert!(out.text.contains("failed reason=rejected"), "{}", out.text);
    // 探索の口が閉じている
    let rig = Rig::new(true, vec![Sc::Serve(good(), false)]);
    let h = Harness::new();
    let mut wiring = rig.wiring(&h);
    wiring.ports.discovery = {
        let l = TcpListener::bind((LOCAL, 0)).unwrap();
        l.local_addr().unwrap().port()
    };
    let out = check::run_with(
        LOCAL.into(),
        60,
        wiring,
        h.stop.clone(),
        Duration::from_secs(10),
    );
    assert_eq!(out.code, 1);
    assert!(
        out.text.contains("failed reason=unreachable"),
        "{}",
        out.text
    );
}

#[test]
fn printer_check_summarizes_a_good_printer() {
    let rig = Rig::new(true, vec![Sc::Serve(good(), false)]);
    let h = Harness::new();
    let out = check::run_with(
        LOCAL.into(),
        60,
        rig.wiring(&h),
        h.stop.clone(),
        Duration::from_secs(10),
    );
    assert_eq!(out.code, 0, "{}", out.text);
    let t = &out.text;
    for want in [
        "printer-check: ok",
        "connected=yes",
        "model=\"Anycubic Kobra 3\"",
        "firmware=\"2.4.6\"",
        "state=\"busy\"",
        "progress=38 layer=231/712",
        "nozzle=240/240 bed=80/80",
        "[slot=0 material=\"PLA\" color=#FF0000]",
        "[slot=1 material=\"PETG\" color=#0080FF]",
        "info=",
        "tempature=",
        "multiColorBox=",
        "peripherie=",
        "errors=0",
    ] {
        assert!(t.contains(want), "{want} が無い: {t}");
    }
    assert_no_secret("printer-check の出力", t);
}

/// AC15: 実機で確認済みの FW `2.4.6.7`(IPv4 の形)は、掃除を通っても `printer-check` の出力に出る。別の 4 つの
/// 数字の版や、知っている IP と一致する版は「不明」(`-`)のまま。
#[test]
fn printer_check_shows_the_confirmed_firmware_but_not_other_ipv4_shaped_versions() {
    let started = Instant::now();
    let limit = Duration::from_secs(10);
    let render = |version: &str| {
        let mut c = collector_with_secrets();
        let mut info = info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3");
        info["data"]["version"] = json!(version);
        assert!(apply(&mut c, info).valid_info);
        let snap = crate::printer::PrinterSnapshot {
            generation: 1,
            link: Link::Online,
            subscribed: true,
            last_info_at: c.last_info_at,
            first_info_at: Some(started + Duration::from_millis(100)),
            state: c.state.clone(),
            ..crate::printer::PrinterSnapshot::initial()
        };
        let out = check::render_snapshot(&snap, started, limit);
        assert_eq!(out.code, 0, "{}", out.text);
        assert_no_secret("printer-check の出力", &out.text);
        out.text
    };
    assert!(render("2.4.6.7").contains("firmware=\"2.4.6.7\""));
    assert!(render("2.4.6.8").contains("firmware=-"));
    assert!(render(LOCAL).contains("firmware=-"));
}

/// 公開は、レポートが届くたびに行う(温度の履歴の点や次の `info` に頼らない)。問い合わせが 1 巡しかない長い間隔と、
/// 点が足されない長い温度の間隔でも、`peripherie`(状態を変えない)まで要約に入り、すぐ終わる。
#[test]
fn every_report_is_published_even_when_it_changes_nothing_else() {
    let rig = Rig::new(true, vec![Sc::Serve(good(), false)]);
    let h = Harness::new();
    let mut wiring = rig.wiring(&h);
    wiring.timings.poll_every = Duration::from_secs(10);
    wiring.timings.temp_every = Duration::from_secs(3600);
    wiring.timings.ping_every = Duration::from_secs(3600);
    wiring.timings.info_dead = Duration::from_secs(3600);
    let started = Instant::now();
    let out = check::run_with(
        LOCAL.into(),
        60,
        wiring,
        h.stop.clone(),
        Duration::from_secs(10),
    );
    assert_eq!(out.code, 0, "{}", out.text);
    assert!(out.text.contains("peripherie=1"), "{}", out.text);
    assert!(out.text.contains("tempature=1"), "{}", out.text);
    assert!(out.text.contains("multiColorBox=1"), "{}", out.text);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "そろったらすぐ終わる(猶予を待たない): {:?}",
        started.elapsed()
    );
    // 状態を変えない peripherie だけの更新も、スナップショットに載る
    let shared = Shared::new();
    let mut publisher = Publisher::new(shared, Arc::new(|_| {}), 60, Duration::from_secs(3600));
    let mut c = collector_with_secrets();
    let r = apply(
        &mut c,
        info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3"),
    );
    publisher.on_event(
        Event::Changed {
            valid_info: r.valid_info,
        },
        &c,
    );
    assert!(!publisher.last.camera_present);
    let r = apply(&mut c, peripherie_report());
    assert!(r.changed && !r.valid_info);
    publisher.on_event(Event::Changed { valid_info: false }, &c);
    assert!(publisher.last.camera_present);
}

/// AC10: カメラの有無は接続ごとに未確認に戻る(新しい `peripherie` の返答を受けるまで、コマンドを許さない)。
#[test]
fn camera_presence_is_unconfirmed_again_on_every_new_session() {
    let mut c = collector_with_secrets();
    apply(&mut c, peripherie_report());
    assert!(c.camera_present);
    c.end_session();
    c.begin_session(Redactor::without_secrets());
    assert!(!c.camera_present);
    apply(&mut c, peripherie_report());
    assert!(c.camera_present);
}

#[test]
fn printer_check_rejects_a_bad_config_before_touching_the_network() {
    let mut cfg = local_config();
    cfg.host = "a b".into();
    assert_eq!(check::run(&cfg, 1), 2);
    cfg.host = LOCAL.into();
    cfg.poll_secs = 1;
    assert_eq!(check::run(&cfg, 1), 2);
}

// ---- printer-check の期限(最初の有効な info の受信時刻で決める) ----

fn snap_with_first_info(at: Option<Instant>) -> PrinterSnapshot {
    PrinterSnapshot {
        first_info_at: at,
        last_info_at: at,
        link: if at.is_some() {
            Link::Online
        } else {
            Link::Connecting
        },
        ..PrinterSnapshot::initial()
    }
}

/// 期限の直前・ちょうど・直後(時計は渡した `Instant`)。経過時間も受信時刻から出す。
#[test]
fn printer_check_decides_by_the_time_the_first_valid_info_was_received() {
    let started = Instant::now();
    let limit = Duration::from_secs(10);
    let ms = Duration::from_millis;
    let before = snap_with_first_info(Some(started + limit - ms(1)));
    let at = snap_with_first_info(Some(started + limit));
    let after = snap_with_first_info(Some(started + limit + ms(1)));
    assert_eq!(
        check::info_after(&before, started, limit),
        Some(limit - ms(1))
    );
    assert_eq!(check::info_after(&at, started, limit), Some(limit));
    assert_eq!(check::info_after(&after, started, limit), None);
    assert_eq!(
        check::info_after(&snap_with_first_info(None), started, limit),
        None
    );
    // 期限のあとに読んだスナップショットでも、受信が期限の直前なら成功の出力、直後なら失敗の出力
    let late = started + limit + ms(30);
    assert!(check::is_done(&before, started, late, limit, false));
    assert!(check::is_done(&after, started, late, limit, false));
    // 期限の前に info を受けていて、まだ猶予(3 秒)も返事の組もそろわないあいだは終わらない
    let early = snap_with_first_info(Some(started + ms(100)));
    assert!(!check::is_done(
        &early,
        started,
        started + ms(200),
        limit,
        false
    ));
    assert!(check::is_done(
        &early,
        started,
        started + ms(200),
        limit,
        true
    ));
    assert!(check::is_done(
        &early,
        started,
        started + ms(100) + Duration::from_secs(3),
        limit,
        false
    ));
    // info がまだ無いときは、期限か接続の終わりまで待つ
    let none = snap_with_first_info(None);
    assert!(!check::is_done(
        &none,
        started,
        started + limit - ms(1),
        limit,
        false
    ));
    assert!(check::is_done(
        &none,
        started,
        started + limit,
        limit,
        false
    ));
    assert!(check::is_done(&none, started, started + ms(1), limit, true));
    // 期限のあとに届いた info は、読んだ時点で何があっても失敗の出力になる
    let out = check::render_snapshot(&after, started, limit);
    assert_eq!(out.code, 1, "{}", out.text);
    let out = check::render_snapshot(&before, started, limit);
    assert_eq!(out.code, 0, "{}", out.text);
    assert!(
        out.text
            .contains(&format!("elapsed_ms={}", (limit - ms(1)).as_millis())),
        "{}",
        out.text
    );
}

/// 遅れて返すブローカー: 期限より前に届けば成功し、経過時間はおおよそその遅れ。期限より後なら失敗。
#[test]
fn printer_check_with_a_delayed_info_succeeds_before_the_limit_and_fails_after_it() {
    let delay = Duration::from_millis(400);
    let rig = Rig::new(true, vec![Sc::Delayed(delay, good())]);
    let h = Harness::new();
    let mut wiring = rig.wiring(&h);
    wiring.timings.info_dead = Duration::from_secs(20);
    wiring.timings.connack_wait = Duration::from_secs(20);
    let out = check::run_with(
        LOCAL.into(),
        60,
        wiring,
        h.stop.clone(),
        Duration::from_secs(15),
    );
    assert_eq!(out.code, 0, "{}", out.text);
    let ms: u64 = out
        .text
        .split("elapsed_ms=")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.parse().ok())
        .expect("elapsed_ms");
    assert!(
        (400..=5_000).contains(&ms),
        "遅れの分だけかかった(受信時刻から出す): {ms}ms"
    );
    // 期限(300ms)より遅れて届く
    let rig = Rig::new(true, vec![Sc::Delayed(Duration::from_millis(900), good())]);
    let h = Harness::new();
    let mut wiring = rig.wiring(&h);
    wiring.timings.info_dead = Duration::from_secs(20);
    wiring.timings.connack_wait = Duration::from_secs(20);
    let started = Instant::now();
    let out = check::run_with(
        LOCAL.into(),
        60,
        wiring,
        h.stop.clone(),
        Duration::from_millis(300),
    );
    assert!(started.elapsed() < Duration::from_millis(300 + 800));
    assert_eq!(out.code, 1, "{}", out.text);
    assert!(out.text.contains("failed reason=timeout"), "{}", out.text);
    assert!(!out.text.contains("printer-check: ok"), "{}", out.text);
}

/// 期限の直前に `info` を受け、その解析と公開が期限をまたいで続く(試験用の遅れ)。期限を確定する `printer-check` は、
/// 受けた処理の公開が終わるのを待ってからスナップショットを読むので、成功になる。停止の `Internal` は理由にならない。
#[test]
fn printer_check_waits_for_the_processing_of_an_info_received_before_the_limit() {
    let rig = Rig::new(true, vec![Sc::Delayed(Duration::from_millis(250), good())]);
    let h = Harness::new();
    let mut wiring = rig.wiring(&h);
    wiring.timings.info_dead = Duration::from_secs(20);
    wiring.timings.connack_wait = Duration::from_secs(20);
    // 受けてから合成・公開するまで 1500ms かかる。check の期限(900ms)はその途中に来る(受信 + 遅れが期限 + 2 秒の内側)
    wiring.gate.apply_delay_ms.store(1500, Ordering::Relaxed);
    let started = Instant::now();
    let out = check::run_with(
        LOCAL.into(),
        60,
        wiring,
        h.stop.clone(),
        Duration::from_millis(900),
    );
    assert_eq!(out.code, 0, "{}", out.text);
    assert!(out.text.starts_with("printer-check: ok"), "{}", out.text);
    assert!(!out.text.contains("internal"), "{}", out.text);
    let ms: u64 = out
        .text
        .split("elapsed_ms=")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.parse().ok())
        .expect("elapsed_ms");
    assert!(
        (250..=900).contains(&ms),
        "経過時間は受けた時刻(処理の遅れを含まない): {ms}ms"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "処理の終わりまでしか待たない: {:?}",
        started.elapsed()
    );
    assert_no_secret("printer-check", &out.text);
}

/// 期限の確定のあとに受けた `info` は、期限のあとのもの。失敗の理由は `timeout` で、停止による `internal` ではない
/// (確定のあと worker は停止の印で止まり、`Internal` を公開するが、その前に読んだスナップショットで決める)。
#[test]
fn printer_check_does_not_report_its_own_stop_as_the_reason() {
    for (name, delay) in [("受信が期限の後", 900u64), ("無応答のまま期限", 60_000)] {
        let rig = Rig::new(
            true,
            vec![Sc::Delayed(Duration::from_millis(delay), good())],
        );
        let h = Harness::new();
        let mut wiring = rig.wiring(&h);
        wiring.timings.info_dead = Duration::from_secs(20);
        wiring.timings.connack_wait = Duration::from_secs(20);
        wiring.gate.apply_delay_ms.store(200, Ordering::Relaxed);
        let out = check::run_with(
            LOCAL.into(),
            60,
            wiring,
            h.stop.clone(),
            Duration::from_millis(400),
        );
        assert_eq!(out.code, 1, "{name}: {}", out.text);
        assert!(
            out.text.contains("failed reason=timeout"),
            "{name}: {}",
            out.text
        );
        assert!(!out.text.contains("internal"), "{name}: {}", out.text);
    }
}

/// 有効な `info` がまだ無く、期限の時点で worker が `info` 以外(tempature)を処理中。`printer-check` が封印して待っている
/// あいだに、worker がバッチを終えて次のパケット(multiColorBox)を読むと、断られたことが接続の失敗(`internal`)として
/// 公開されて、最終出力が `timeout` から `internal` に変わった。封印による終わりは切れた理由を公開しない。
#[test]
fn printer_check_reports_timeout_when_sealed_while_a_non_info_batch_is_processed() {
    let reports: ReportFn = Arc::new(|kind| match kind {
        "tempature" => vec![tempature_report(200)],
        // 最初のバッチ(tempature)の処理中に届き、処理が終わったあとの最初の読み取りで受ける
        "multiColorBox" => {
            std::thread::sleep(Duration::from_millis(150));
            vec![box_report("PLA")]
        }
        _ => Vec::new(),
    });
    let rig = Rig::new(true, vec![Sc::Serve(reports, false)]);
    let h = Harness::new();
    let mut wiring = rig.wiring(&h);
    wiring.timings.info_dead = Duration::from_secs(20);
    wiring.timings.connack_wait = Duration::from_secs(20);
    // tempature を受けてから合成・公開するまで 1000ms。check の期限(300ms)はその途中に来る
    wiring.gate.apply_delay_ms.store(1000, Ordering::Relaxed);
    // 処理を終えた worker が、check のロックの取り直しより先に次のパケットを読む(250ms ごとにしか取り直さない)
    wiring
        .gate
        .seal_relock_delay_ms
        .store(250, Ordering::Relaxed);
    let started = Instant::now();
    let out = check::run_with(
        LOCAL.into(),
        60,
        wiring,
        h.stop.clone(),
        Duration::from_millis(300),
    );
    assert_eq!(out.code, 1, "{}", out.text);
    assert!(
        out.text.contains("failed reason=timeout"),
        "封印による終わりを接続の失敗にしない: {}",
        out.text
    );
    assert!(!out.text.contains("internal"), "{}", out.text);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "処理の終わりまでしか待たない: {:?}",
        started.elapsed()
    );
}

/// 封印のあとの受信を断ると、それが残る(`attempt_guarded` はこれを見て、`Internal` を `Ended::Sealed` として返す)。
#[test]
fn a_connection_ended_by_the_seal_is_not_a_link_failure() {
    let gate = Gate::default();
    assert!(!gate.refused());
    // 封印のあとに受けたパケットを断ると、断ったことが残る
    gate.seal(Duration::from_millis(10), || ());
    assert!(!gate.enter());
    assert!(gate.refused());
}

/// 「つながった」のログは、受けた値の公開より後に出す(ログの出力が遅くても、公開を待たせない)。
#[test]
fn the_snapshot_is_published_before_the_connected_line_is_logged() {
    let shared = Shared::new();
    let seen: Arc<Mutex<Option<Arc<PrinterSnapshot>>>> = Arc::new(Mutex::new(None));
    let log: LogFn = {
        let (shared, seen) = (shared.clone(), seen.clone());
        Arc::new(move |l| {
            if l.contains("つながった") {
                *seen.lock().unwrap() = Some(shared.load());
            }
        })
    };
    let mut publisher = Publisher::new(shared, log, 60, Duration::from_secs(10));
    let mut c = collector_with_secrets();
    apply(
        &mut c,
        info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3"),
    );
    publisher.on_event(Event::Changed { valid_info: true }, &c);
    // バッチを公開して受信済みの処理から出る(`Released`)までは、出さない
    assert!(seen.lock().unwrap().is_none(), "公開の前にログを出した");
    publisher.on_event(Event::Released, &c);
    let snap = seen.lock().unwrap().clone().expect("ログが出た");
    assert!(matches!(snap.link, Link::Online), "{:?}", snap.link);
    assert!(snap.first_info_at.is_some());
}

/// 切れたときも、理由の公開がログより先(ログの出力が遅くても、`printer-check` が読む理由を待たせない)。
#[test]
fn the_offline_reason_is_published_before_the_disconnected_line_is_logged() {
    let shared = Shared::new();
    let seen: Arc<Mutex<Option<Arc<PrinterSnapshot>>>> = Arc::new(Mutex::new(None));
    let log: LogFn = {
        let (shared, seen) = (shared.clone(), seen.clone());
        Arc::new(move |l| {
            if l.contains("切れた") {
                *seen.lock().unwrap() = Some(shared.load());
            }
        })
    };
    let mut publisher = Publisher::new(shared, log, 60, Duration::from_secs(10));
    let c = collector_with_secrets();
    publisher.set_offline(LinkError::Unreachable, &c);
    let snap = seen.lock().unwrap().clone().expect("ログが出た");
    assert!(
        matches!(
            snap.link,
            Link::Offline {
                reason: LinkError::Unreachable,
                ..
            }
        ),
        "{:?}",
        snap.link
    );
}

// ---- TLS: ハンドシェイクのあとの読み取り ----

/// 試験専用の自己署名の証明書と鍵(127.0.0.1 用、期限は 100 年。どこにも使わない。クライアントは証明書を
/// 検証しないので、中身は問わない)。
const TEST_CERT_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBkDCCATagAwIBAgIUUSReGbGsVbSub/eO+xBXRyGtP+cwCgYIKoZIzj0EAwIw
FDESMBAGA1UEAwwJMTI3LjAuMC4xMCAXDTI2MTEyOTAzMzkzMVoYDzIxMjYxMTA1
MDMzOTMxWjAUMRIwEAYDVQQDDAkxMjcuMC4wLjEwWTATBgcqhkjOPQIBBggqhkjO
PQMBBwNCAASQilhP4SPhODNKL724sjdP+2IqYSOmsRx+pxUuR/B0dUkZmzyAPb0g
3Ew6D6doUmmKbtCw/5gZNsKU3Es91lIdo2QwYjAdBgNVHQ4EFgQUEk2ErKorX4gD
dUecyLRJFCBUDJAwHwYDVR0jBBgwFoAUEk2ErKorX4gDdUecyLRJFCBUDJAwDwYD
VR0TAQH/BAUwAwEB/zAPBgNVHREECDAGhwR/AAABMAoGCCqGSM49BAMCA0gAMEUC
IC1Yj0CrlOXK7lUbWLd0R1RzNRediywzipi0uXRzGd87AiEA9YrTGIfnYDsfMjFa
R/EmLUPFzw67oPu5W+1xmtm0gmw=
-----END CERTIFICATE-----
";
const TEST_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgQ6Qdb8ndUdY+nWkS
rt2bfT6w29d0572p+7ScTILlbpahRANCAASQilhP4SPhODNKL724sjdP+2IqYSOm
sRx+pxUuR/B0dUkZmzyAPb0g3Ew6D6doUmmKbtCw/5gZNsKU3Es91lId
-----END PRIVATE KEY-----
";

fn tls_server_config() -> Arc<rustls::ServerConfig> {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let certs = vec![CertificateDer::from_pem_slice(TEST_CERT_PEM.as_bytes()).unwrap()];
    let key = PrivateKeyDer::from_pem_slice(TEST_KEY_PEM.as_bytes()).unwrap();
    Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap(),
    )
}

/// ハンドシェイクのあと、書き込みを 1 バイトずつ `drip` の間隔で送るソケット(レコードが少しずつ届く相手)。
struct DripSock {
    inner: TcpStream,
    /// 1 バイトごとの間隔(マイクロ秒。0 なら普通に送る)
    drip_us: Arc<AtomicU64>,
    done: Arc<AtomicBool>,
}

impl Read for DripSock {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for DripSock {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let us = self.drip_us.load(Ordering::Relaxed);
        if us == 0 {
            return self.inner.write(buf);
        }
        for b in buf {
            if self.done.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.inner.write_all(&[*b])?;
            self.inner.flush()?;
            std::thread::sleep(Duration::from_micros(us));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct TlsProxy {
    port: u16,
    /// TLS 1.3 でハンドシェイクが済んだか
    tls13: Arc<AtomicBool>,
}

/// TLS を終端して、平文のブローカー(`Rig` のもの)へつなぐ試験用の中継。`drip` が 0 でなければ、ハンドシェイクの
/// あとの書き込み(セッションチケット・CONNACK など)を 1 バイトずつその間隔で送る。
fn tls_proxy(backend_port: u16, drip: Duration, done: Arc<AtomicBool>) -> TlsProxy {
    let listener = TcpListener::bind((LOCAL, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let tls13 = Arc::new(AtomicBool::new(false));
    {
        let (done, tls13) = (done.clone(), tls13.clone());
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((s, _)) => {
                        let (done, tls13) = (done.clone(), tls13.clone());
                        std::thread::spawn(move || {
                            proxy_session(s, backend_port, drip, done, tls13);
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
    }
    TlsProxy { port, tls13 }
}

fn proxy_session(
    client: TcpStream,
    backend_port: u16,
    drip: Duration,
    done: Arc<AtomicBool>,
    tls13: Arc<AtomicBool>,
) {
    client.set_nonblocking(false).unwrap();
    let _ = client.set_nodelay(true);
    client
        .set_read_timeout(Some(Duration::from_millis(10)))
        .unwrap();
    let drip_us = Arc::new(AtomicU64::new(0));
    let sock = DripSock {
        inner: client,
        drip_us: drip_us.clone(),
        done: done.clone(),
    };
    let conn = rustls::ServerConnection::new(tls_server_config()).unwrap();
    let mut tls = rustls::StreamOwned::new(conn, sock);
    while tls.conn.is_handshaking() {
        if done.load(Ordering::Relaxed) {
            return;
        }
        match tls.conn.complete_io(&mut tls.sock) {
            Ok(_) => {}
            Err(e) if is_timeout(&e) => {}
            Err(_) => return,
        }
    }
    tls13.store(
        tls.conn.protocol_version() == Some(rustls::ProtocolVersion::TLSv1_3),
        Ordering::Relaxed,
    );
    drip_us.store(u64::try_from(drip.as_micros()).unwrap(), Ordering::Relaxed);
    let Ok(mut backend) = TcpStream::connect((LOCAL, backend_port)) else {
        return;
    };
    backend
        .set_read_timeout(Some(Duration::from_millis(10)))
        .unwrap();
    let mut buf = [0u8; 4096];
    loop {
        if done.load(Ordering::Relaxed) {
            return;
        }
        match tls.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if backend.write_all(&buf[..n]).is_err() {
                    return;
                }
            }
            Err(e) if is_timeout(&e) => {}
            Err(_) => return,
        }
        match backend.read(&mut buf) {
            Ok(0) => {
                tls.conn.send_close_notify();
                let _ = tls.flush();
                return;
            }
            Ok(n) => {
                if tls.write_all(&buf[..n]).is_err() || tls.flush().is_err() {
                    return;
                }
            }
            Err(e) if is_timeout(&e) => {}
            Err(_) => return,
        }
    }
}

/// 本番の TLS の接続(`TlsConnector`)で、TLS 1.3 のハンドシェイクのあとに続くセッションチケットを受けてから、
/// MQTT(CONNECT → SUBSCRIBE → 問い合わせ → `info` など)が通る。
#[test]
fn mqtt_works_over_the_production_tls_connection_after_the_tls_1_3_session_tickets() {
    let rig = Rig::new(true, vec![Sc::Serve(good(), true)]);
    let proxy = tls_proxy(rig.broker_port, Duration::ZERO, rig.done.clone());
    let h = Harness::new();
    let mut wiring = rig.wiring(&h);
    wiring.connector = Box::new(TlsConnector::new().unwrap());
    wiring.ports.broker = proxy.port;
    rig.advertised_broker.store(proxy.port, Ordering::Relaxed);
    wiring.timings.connack_wait = Duration::from_secs(10);
    wiring.timings.suback_wait = Duration::from_secs(10);
    wiring.timings.info_dead = Duration::from_secs(10);
    let (reason, events, snap) = one_attempt_wiring(wiring, h.stop.clone());
    assert!(
        proxy.tls13.load(Ordering::Relaxed),
        "TLS 1.3 で試験している"
    );
    assert!(events.contains(&Event::Subscribed), "{reason:?}");
    assert!(snap.first_info_at.is_some() && snap.last_info_at.is_some());
    for t in [
        ReportType::Info,
        ReportType::Tempature,
        ReportType::MultiColorBox,
        ReportType::Peripherie,
    ] {
        assert!(snap.report_counts.contains_key(&t), "{t:?}");
    }
    // 中継が、peripherie に答えたあと切る
    assert_eq!(reason, LinkError::Unreachable);
}

/// ハンドシェイクだけ済ませて、`close_notify` を送る(`clean`)か送らずに TCP を閉じる相手へ、本番の TLS の接続でつなぐ。
fn tls_peer_that_closes(clean: bool) -> (Box<dyn Conn>, std::thread::JoinHandle<()>) {
    let l = TcpListener::bind((LOCAL, 0)).unwrap();
    let port = l.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut conn = rustls::ServerConnection::new(tls_server_config()).unwrap();
        while conn.is_handshaking() {
            conn.complete_io(&mut s).unwrap();
        }
        if clean {
            conn.send_close_notify();
        }
        // 溜まっている出力(セッションチケット・close_notify)だけ書く(読みには戻らない)
        while conn.wants_write() {
            if conn.write_tls(&mut s).is_err() {
                break;
            }
        }
        // `s` を落として TCP を閉じる
    });
    let c = TlsConnector::new()
        .unwrap()
        .connect(Ipv4Addr::LOCALHOST, port, &test_timings())
        .unwrap();
    (c, server)
}

/// 相手が TCP を閉じたときの読み取りは、rustls の判断のとおり: `close_notify` があれば `Ok(0)`、無ければ
/// `UnexpectedEof`(どちらも worker では `Unreachable`)。
#[test]
fn a_tls_connection_closed_by_the_peer_ends_the_read_like_rustls_does() {
    for (clean, name) in [(true, "close_notify あり"), (false, "close_notify なし")] {
        let (mut c, server) = tls_peer_that_closes(clean);
        let mut buf = [0u8; 64];
        let end = Instant::now() + Duration::from_secs(5);
        let r = loop {
            match c.read(&mut buf) {
                Err(e) if is_timeout(&e) => assert!(Instant::now() < end, "{name}: 閉じを読めない"),
                other => break other,
            }
        };
        server.join().unwrap();
        if clean {
            assert_eq!(r.unwrap(), 0, "{name}");
        } else {
            let e = r.expect_err(name);
            assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof, "{name}: {e:?}");
            assert_eq!(io_error(&e), LinkError::Unreachable);
        }
    }
}

/// `write` は受け入れた平文のバイト数を返す(ソケットへは書かない)。暗号文の送信の失敗は `flush` から返る。
#[test]
fn a_tls_write_accepts_the_bytes_and_a_failed_send_comes_from_flush() {
    let (mut c, server) = tls_peer_that_closes(false);
    server.join().unwrap();
    // 相手は閉じている。それでも `write` は受け入れた数を返す
    let data = [0x42u8; 1000];
    assert_eq!(c.write(&data).unwrap(), data.len());
    let mut failed = None;
    for _ in 0..50 {
        assert_eq!(
            c.write(&data).unwrap(),
            data.len(),
            "write はソケットに触れない"
        );
        if let Err(e) = c.flush() {
            failed = Some(e);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let e = failed.expect("送信の失敗は flush から返る");
    assert_eq!(io_error(&e), LinkError::Unreachable, "{e:?}");
}

/// TLS のレコードが 1 バイトずつ届く相手でも、読み取りは 1 回ごとに戻り、停止の印(1 秒ごとの確認)と
/// 各段の期限(CONNACK の 15 秒など)を見られる。
#[test]
fn a_tls_record_that_arrives_a_byte_at_a_time_does_not_hold_the_stop_check_or_the_deadlines() {
    // (a) 停止の印
    let rig = Rig::new(true, vec![Sc::Serve(good(), false)]);
    // 8 ms / バイト(読み取りのタイムアウト 20 ms より短い間隔で届き続ける): ハンドシェイクのあとのセッション
    // チケットだけで数秒かかる。`StreamOwned` は、この間ずっと 1 回の `read` から戻らない
    let proxy = tls_proxy(rig.broker_port, Duration::from_millis(8), rig.done.clone());
    let h = Harness::new();
    let mut wiring = rig.wiring(&h);
    wiring.connector = Box::new(TlsConnector::new().unwrap());
    wiring.ports.broker = proxy.port;
    rig.advertised_broker.store(proxy.port, Ordering::Relaxed);
    wiring.timings.connack_wait = Duration::from_secs(60);
    wiring.timings.info_dead = Duration::from_secs(60);
    let stop = h.stop.clone();
    let started = Instant::now();
    std::thread::spawn({
        let stop = stop.clone();
        move || {
            std::thread::sleep(Duration::from_millis(500));
            stop.store(true, Ordering::Relaxed);
        }
    });
    let (reason, events, _) = one_attempt_wiring(wiring, stop);
    assert_eq!(reason, LinkError::Internal);
    assert!(
        started.elapsed() < Duration::from_millis(500 + 1000),
        "停止の印のあと、すぐ戻る: {:?}",
        started.elapsed()
    );
    // 少しずつ届くあいだも、読み取りの 1 周(`Tick`)が回っていた
    let ticks = events.iter().filter(|e| **e == Event::Tick).count();
    assert!(ticks >= 5, "Tick が回っていない: {ticks}");

    // (b) CONNACK の期限
    let rig = Rig::new(true, vec![Sc::Serve(good(), false)]);
    let proxy = tls_proxy(rig.broker_port, Duration::from_millis(8), rig.done.clone());
    let h = Harness::new();
    let mut wiring = rig.wiring(&h);
    wiring.connector = Box::new(TlsConnector::new().unwrap());
    wiring.ports.broker = proxy.port;
    rig.advertised_broker.store(proxy.port, Ordering::Relaxed);
    wiring.timings.connack_wait = Duration::from_millis(600);
    let started = Instant::now();
    let (reason, _, _) = one_attempt_wiring(wiring, h.stop.clone());
    assert_eq!(reason, LinkError::Timeout);
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "期限で戻る: {:?}",
        started.elapsed()
    );
}

/// 接続(TLS を含む)が済んだ直後に停止の印が立っていれば、CONNECT を送らずに終わる。
#[test]
fn a_stop_flag_set_right_after_the_connection_is_made_stops_before_connect_is_sent() {
    struct StopAfter {
        inner: Box<dyn Connector>,
        stop: Arc<AtomicBool>,
    }
    impl Connector for StopAfter {
        fn connect(
            &mut self,
            ip: Ipv4Addr,
            port: u16,
            t: &Timings,
        ) -> Result<Box<dyn Conn>, LinkError> {
            let c = self.inner.connect(ip, port, t)?;
            self.stop.store(true, Ordering::Relaxed);
            Ok(c)
        }
    }
    let rig = Rig::new(true, vec![Sc::Silent]);
    let h = Harness::new();
    let mut wiring = rig.wiring(&h);
    let began = Arc::new(Mutex::new(None));
    let slow = SlowConnector {
        inner: wiring.connector,
        // 最初の書き込み(CONNECT)が始まったら記録する
        after: 0,
        delay: Duration::ZERO,
        began: began.clone(),
    };
    wiring.connector = Box::new(StopAfter {
        inner: Box::new(slow),
        stop: h.stop.clone(),
    });
    let (reason, events, _) = one_attempt_wiring(wiring, h.stop.clone());
    assert_eq!(reason, LinkError::Internal);
    assert!(began.lock().unwrap().is_none(), "CONNECT を書いていない");
    assert!(!events.contains(&Event::Subscribed));
}

// ---- 受信時刻: 書き込みの待ちを含めない ----

/// `after` 回目までの書き込みはそのまま通し、そのあとの最初の書き込みだけ `delay` 待ってから通す接続
/// (CONNECT・SUBSCRIBE のあと、最初の問い合わせの書き込みが遅い、という状況を作る)。遅れ始めた時刻を記録する。
struct SlowWrite {
    inner: Box<dyn Conn>,
    writes: usize,
    after: usize,
    delay: Duration,
    began: Arc<Mutex<Option<Instant>>>,
}

impl Read for SlowWrite {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for SlowWrite {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writes += 1;
        if self.writes == self.after + 1 {
            *self.began.lock().unwrap() = Some(Instant::now());
            std::thread::sleep(self.delay);
        }
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct SlowConnector {
    inner: Box<dyn Connector>,
    after: usize,
    delay: Duration,
    began: Arc<Mutex<Option<Instant>>>,
}

impl Connector for SlowConnector {
    fn connect(
        &mut self,
        ip: Ipv4Addr,
        port: u16,
        t: &Timings,
    ) -> Result<Box<dyn Conn>, LinkError> {
        let inner = self.inner.connect(ip, port, t)?;
        Ok(Box::new(SlowWrite {
            inner,
            writes: 0,
            after: self.after,
            delay: self.delay,
            began: self.began.clone(),
        }))
    }
}

/// SUBACK と同じ読み取りで `info` を受けたあと、最初の問い合わせの書き込みが遅れても、`info` の受信時刻は
/// 読み取った直後(書き込みの待ちより前)。
#[test]
fn the_time_of_an_info_that_came_with_the_suback_does_not_include_the_slow_first_write() {
    let rig = Rig::new(true, vec![Sc::SubAckWithInfo(Tail::Eof)]);
    let h = Harness::new();
    let mut wiring = rig.wiring(&h);
    wiring.timings.info_dead = Duration::from_secs(20);
    let began = Arc::new(Mutex::new(None));
    wiring.connector = Box::new(SlowConnector {
        inner: wiring.connector,
        // CONNECT・SUBSCRIBE の 2 回のあと、最初の問い合わせ
        after: 2,
        delay: Duration::from_millis(600),
        began: began.clone(),
    });
    let (_reason, _events, snap) = one_attempt_wiring(wiring, h.stop.clone());
    let began = began.lock().unwrap().expect("遅い書き込みまで進んだ");
    let first = snap.first_info_at.expect("info を受けた");
    assert!(
        first <= began,
        "受信時刻は、問い合わせの書き込みが始まるより前: {:?} 遅い",
        first.saturating_duration_since(began)
    );
    assert!(snap.reached_subscribe);
}

/// 期限(`--seconds`)の内側で `info` を受けていれば、そのあとの書き込みの待ちが期限をまたいでも、
/// `printer-check` は成功する(期限に達したあとに最後のスナップショットを読み直して決める)。
#[test]
fn printer_check_succeeds_when_the_info_arrived_in_time_but_the_next_write_crosses_the_limit() {
    let rig = Rig::new(true, vec![Sc::SubAckWithInfo(Tail::Eof)]);
    let h = Harness::new();
    let mut wiring = rig.wiring(&h);
    wiring.timings.info_dead = Duration::from_secs(20);
    wiring.timings.connack_wait = Duration::from_secs(5);
    wiring.timings.suback_wait = Duration::from_secs(5);
    wiring.connector = Box::new(SlowConnector {
        inner: wiring.connector,
        after: 2,
        delay: Duration::from_millis(2500),
        began: Arc::new(Mutex::new(None)),
    });
    let started = Instant::now();
    let out = check::run_with(
        LOCAL.into(),
        60,
        wiring,
        h.stop.clone(),
        Duration::from_millis(1500),
    );
    assert_eq!(out.code, 0, "{}", out.text);
    assert!(out.text.starts_with("printer-check: ok"), "{}", out.text);
    assert!(
        started.elapsed() < Duration::from_millis(2500),
        "期限で終える(書き込みの待ちは待たない)"
    );
    assert_no_secret("printer-check", &out.text);
}

// ---- TLS の期限: ハンドシェイク全体 ----

/// 平文の TCP で ClientHello を受け、(a) 何も返さない (b) TLS のレコードのヘッダを送って本文を 1 バイトずつ
/// 遅らせて返す。どちらも、1 回の読み取りのタイムアウトではなく、ハンドシェイク全体の期限(`tls_handshake`)で戻る。
#[test]
fn the_tls_deadline_covers_the_whole_handshake() {
    for (name, drip) in [
        ("何も返さない", None),
        ("1 バイトずつ遅らせる", Some(Duration::from_millis(50))),
    ] {
        let l = TcpListener::bind((LOCAL, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        let done = Arc::new(AtomicBool::new(false));
        let d = done.clone();
        let server = std::thread::spawn(move || {
            let Ok((mut s, _)) = l.accept() else {
                return;
            };
            let _ = s.set_read_timeout(Some(Duration::from_millis(50)));
            let _ = s.set_nodelay(true);
            let mut buf = [0u8; 4096];
            // ClientHello を 1 回読む
            while !d.load(Ordering::Relaxed) {
                match s.read(&mut buf) {
                    Ok(_) => break,
                    Err(e) if is_timeout(&e) => {}
                    Err(_) => return,
                }
            }
            match drip {
                None => {
                    while !d.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                Some(gap) => {
                    // handshake のレコード(長さ 16000)のヘッダ。本文は 1 バイトずつ、`tls_handshake` より短い間隔で
                    let mut bytes = vec![0x16, 0x03, 0x03, 0x3E, 0x80];
                    bytes.extend(std::iter::repeat_n(0x02u8, 4000));
                    for b in bytes {
                        if d.load(Ordering::Relaxed) || s.write_all(&[b]).is_err() {
                            return;
                        }
                        std::thread::sleep(gap);
                    }
                }
            }
        });
        let t = Timings {
            tls_handshake: Duration::from_millis(400),
            ..test_timings()
        };
        let started = Instant::now();
        let r = TlsConnector::new()
            .unwrap()
            .connect(Ipv4Addr::LOCALHOST, port, &t)
            .err();
        let elapsed = started.elapsed();
        done.store(true, Ordering::Relaxed);
        server.join().unwrap();
        assert_eq!(r, Some(LinkError::Timeout), "{name}");
        assert!(elapsed >= Duration::from_millis(350), "{name}: {elapsed:?}");
        assert!(
            elapsed < Duration::from_millis(400 + 700),
            "{name}: 期限に近い時間で戻る: {elapsed:?}"
        );
    }
}

// ---- AC4: panic はレポートの合成の途中でも Offline(Internal) になり、次の試行へ進む ----

/// 待ちに入る時点ごとの公開(`Offline` の理由を見る)を集めながら、`rounds` 回の「試す → 待つ」を回す。
fn run_rounds(rig: &Rig, h: &Harness, rounds: usize) -> Vec<Arc<PrinterSnapshot>> {
    let shared = Shared::new();
    let mut wiring = rig.wiring(h);
    let seen: Arc<Mutex<Vec<Arc<PrinterSnapshot>>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let (shared, seen, stop, sleeps) = (
            shared.clone(),
            seen.clone(),
            h.stop.clone(),
            h.sleeps.clone(),
        );
        wiring.sleep = Box::new(move |d| {
            sleeps.lock().unwrap().push(d);
            let mut v = seen.lock().unwrap();
            v.push(shared.load());
            if v.len() >= rounds {
                stop.store(true, Ordering::Relaxed);
            }
        });
    }
    let handle = spawn(&local_config(), wiring, shared, h.stop.clone()).unwrap();
    handle.join().unwrap();
    seen.lock().unwrap().clone()
}

#[test]
fn a_panic_while_composing_a_report_restores_the_state_and_the_next_round_hits_discovery_and_control()
 {
    install_panic_hook();
    // 1 つ目(info)は公開され、2 つ目(tempature: ノズル 111 度)の合成の途中で panic する
    let temp = json!({"type": "tempature", "action": "query", "code": 200, "msg": "",
        "data": {"curr_hotbed_temp": 50, "curr_nozzle_temp": 111, "target_hotbed_temp": 50, "target_nozzle_temp": 111}});
    let reports_ = reports(
        info_report(200, "done", "example-part.gcode.3mf", "Anycubic Kobra 3"),
        temp,
        "PLA",
    );
    let rig = Rig::new(true, vec![Sc::Serve(reports_, true)]);
    let mut h = Harness::new();
    h.panic_apply = Some(2);
    let seen = run_rounds(&rig, &h, 2);
    assert_eq!(seen.len(), 2);
    // 待ちに入る時点: Offline(Internal)。途中まで書き換えた値(ノズル 111・tempature の数)は公開に残らない
    let first = &seen[0];
    assert!(
        matches!(
            first.link,
            Link::Offline {
                reason: LinkError::Internal,
                ..
            }
        ),
        "{:?}",
        first.link
    );
    assert_eq!(
        first.state.nozzle.current,
        Some(240),
        "info の値に戻っている"
    );
    assert_eq!(first.report_counts.get(&ReportType::Info), Some(&1));
    assert!(!first.report_counts.contains_key(&ReportType::Tempature));
    assert!(first.last_info_at.is_some());
    // 次の探索の GET と制御の POST が来て、次の試行は最後まで動く(panic の差し込みは 1 回だけ)
    assert_eq!(rig.info_hits.load(Ordering::Relaxed), 2);
    assert_eq!(rig.ctrl_hits.load(Ordering::Relaxed), 2);
    assert_eq!(rig.broker_conns.load(Ordering::Relaxed), 2);
    assert_eq!(seen[1].state.nozzle.current, Some(111));
    assert!(matches!(
        seen[1].link,
        Link::Offline {
            reason: LinkError::Unreachable,
            ..
        }
    ));
    // 待ちは「ふつうの切断」と同じ通り道(どちらの試行も有効な info を受けているので、5 秒に戻っている)
    assert_eq!(h.sleeps(), [5, 5]);
    assert!(
        h.log_lines()
            .contains(&"printer: 内部のエラーでやり直す".to_string())
    );
}

/// 単発の失敗(不正な SUBACK など)も、本番のループで「待ちに入る時点の Offline」と「次の探索・制御」まで確かめる。
#[test]
fn every_failure_kind_goes_offline_at_the_wait_and_the_loop_tries_discovery_and_control_again() {
    // (名前, ブローカーの口が開いているか, 筋書き, 切れた理由)
    let cases: Vec<(&str, bool, Sc, LinkError)> = vec![
        // TCP の接続の拒否(閉じた口。筋書きは使われない)
        ("接続の拒否", false, Sc::Drop, LinkError::Unreachable),
        ("途中の切断", true, Sc::Drop, LinkError::Unreachable),
        (
            "CONNACK の拒否",
            true,
            Sc::ConnAckRefused,
            LinkError::Rejected,
        ),
        (
            "SUBACK の拒否(0x80)",
            true,
            Sc::SubAck(0x80),
            LinkError::Rejected,
        ),
        (
            "SUBACK の戻り値が QoS 1",
            true,
            Sc::SubAck(0x01),
            LinkError::Mqtt,
        ),
        (
            "SUBACK のパケット ID 違い",
            true,
            Sc::SubAckWrongId,
            LinkError::Mqtt,
        ),
        ("無応答", true, Sc::Silent, LinkError::Timeout),
        (
            "ack と PINGRESP だけ",
            true,
            Sc::AcksOnly,
            LinkError::Timeout,
        ),
        (
            "info のあと不正なパケット",
            true,
            Sc::SubAckWithInfo(Tail::Garbage),
            LinkError::Mqtt,
        ),
    ];
    for (name, broker_up, sc, want) in cases {
        let rig = Rig::new(broker_up, vec![sc]);
        let h = Harness::new();
        let seen = run_rounds(&rig, &h, 2);
        assert_eq!(seen.len(), 2, "{name}");
        for (i, s) in seen.iter().enumerate() {
            assert!(
                matches!(s.link, Link::Offline { reason, .. } if reason == want),
                "{name} {i} 回目: {:?}",
                s.link
            );
            assert!(!s.subscribed, "{name}");
        }
        assert_eq!(
            rig.info_hits.load(Ordering::Relaxed),
            2,
            "{name}: 探索の GET"
        );
        assert_eq!(
            rig.ctrl_hits.load(Ordering::Relaxed),
            2,
            "{name}: 制御の POST"
        );
        assert_eq!(
            rig.broker_conns.load(Ordering::Relaxed),
            if broker_up { 2 } else { 0 },
            "{name}"
        );
        // 待ちは 5 秒から倍(有効な info を受けた試行のあとだけ 5 秒に戻る)
        let want: [u64; 2] = if matches!(want, LinkError::Mqtt) && name.starts_with("info") {
            [5, 5]
        } else {
            [5, 10]
        };
        assert_eq!(h.sleeps(), want, "{name}");
    }
}

// ---- パケットの分割 ----

/// ブローカーが CONNACK・SUBACK・PUBLISH を途中で分けて送る(1 バイトずつ、ヘッダの途中・本文の途中)。
/// どちらも、分けなかったときと同じ状態になり、`Offline` にならない。
#[test]
fn packets_split_across_reads_are_assembled_into_the_same_state() {
    for (name, split) in [
        ("1 バイトずつ", Split::OneByte),
        ("ヘッダの途中", Split::Header),
    ] {
        let rig = Rig::new(true, vec![Sc::ServeSplit(good(), split)]);
        let h = Harness::new();
        let mut wiring = rig.wiring(&h);
        wiring.timings.connack_wait = Duration::from_secs(10);
        wiring.timings.suback_wait = Duration::from_secs(10);
        wiring.timings.info_dead = Duration::from_secs(20);
        wiring.timings.ping_every = Duration::from_secs(60);
        wiring.timings.poll_every = Duration::from_secs(60);
        let shared = Shared::new();
        let handle = spawn(&local_config(), wiring, shared.clone(), h.stop.clone()).unwrap();
        wait_until(name, || {
            let s = shared.load();
            matches!(s.link, Link::Online)
                && s.camera_present
                && s.state.ace.len() == 1
                && s.report_counts.len() == 4
        });
        let snap = shared.load();
        h.stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        assert_eq!(snap.state.nozzle.current, Some(240), "{name}");
        assert_eq!(
            snap.state.model_name.as_deref(),
            Some("Anycubic Kobra 3"),
            "{name}"
        );
        assert_eq!(snap.state.ace[0].slots.len(), 2, "{name}");
        assert_eq!(
            rig.broker_conns.load(Ordering::Relaxed),
            1,
            "{name}: 切れていない"
        );
        assert_eq!(h.log_lines(), ["printer: つながった"], "{name}");
    }
}

/// SUBACK と有効な `info` が同じ読み取りに入り、そのあとすぐ切れても、受け取った `info` は捨てない
/// (先にパケットを処理し、そのあとで EOF を反映する)。
#[test]
fn an_info_that_arrives_with_the_suback_is_kept_when_the_peer_closes_right_after() {
    let rig = Rig::new(true, vec![Sc::SubAckWithInfo(Tail::Eof)]);
    let (reason, events, snap) = one_attempt(&rig);
    assert_eq!(reason, LinkError::Unreachable);
    assert!(events.contains(&Event::Subscribed));
    assert!(
        events.contains(&Event::Changed { valid_info: true }),
        "{events:?}"
    );
    assert!(snap.last_info_at.is_some() && snap.first_info_at.is_some());
    assert_eq!(snap.state.model_name.as_deref(), Some("Anycubic Kobra 3"));
    assert!(matches!(
        snap.link,
        Link::Offline {
            reason: LinkError::Unreachable,
            ..
        }
    ));
}

/// 同じ読み取りの後半でフレームが壊れていても、前半の正常なパケット(SUBACK と `info`)は先に処理する。
#[test]
fn a_broken_frame_after_good_packets_in_one_read_does_not_drop_them() {
    let rig = Rig::new(true, vec![Sc::SubAckWithInfo(Tail::Garbage)]);
    let (reason, events, snap) = one_attempt(&rig);
    assert_eq!(reason, LinkError::Mqtt);
    assert!(events.contains(&Event::Subscribed), "{events:?}");
    assert!(
        events.contains(&Event::Changed { valid_info: true }),
        "{events:?}"
    );
    assert!(snap.last_info_at.is_some());
}

/// `Wire::fill` 単体: 良いパケットのあとに壊れたフレームが続く読み取りは、良いパケットを `queue` に積み、
/// 失敗は `queue` が空になってから返す。
#[test]
fn wire_fill_queues_the_good_packets_before_reporting_a_broken_frame() {
    struct Once(Option<Vec<u8>>);
    impl Read for Once {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0.take() {
                Some(b) => {
                    buf[..b.len()].copy_from_slice(&b);
                    Ok(b.len())
                }
                None => Ok(0),
            }
        }
    }
    impl Write for Once {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut bytes = vec![0x90, 0x03, 0x00, 0x01, 0x00];
    bytes.extend(publish_packet("info", r#"{"type":"info"}"#));
    bytes.extend([0x00, 0x00]);
    let mut w = Wire::new(Box::new(Once(Some(bytes))), Arc::new(Gate::default()));
    assert_eq!(
        w.fill(),
        Ok(false),
        "良いパケットがあるので、失敗はまだ返さない"
    );
    assert_eq!(w.queue.len(), 2);
    // 溜まっているあいだは読まない(先に処理させる)
    assert_eq!(w.fill(), Ok(false));
    assert_eq!(w.queue.len(), 2);
    w.queue.clear();
    assert_eq!(
        w.fill(),
        Err(LinkError::Mqtt),
        "queue が空になってから失敗を返す"
    );
    // 壊れたものだけなら、すぐ返す
    let mut w = Wire::new(
        Box::new(Once(Some(vec![0x00, 0x00]))),
        Arc::new(Gate::default()),
    );
    assert_eq!(w.fill(), Err(LinkError::Mqtt));
    // 切断(EOF)は queue が空のときだけ返す
    let mut w = Wire::new(Box::new(Once(None)), Arc::new(Gate::default()));
    assert_eq!(w.fill(), Err(LinkError::Unreachable));
}

// ---- 停止の印(探索・制御・接続の前に確かめる) ----

#[test]
fn a_stop_flag_set_during_discovery_stops_before_control_and_before_mqtt() {
    let rig = Rig::new(true, vec![Sc::Serve(good(), false)]);
    let h = Harness::new();
    rig.stop_on("/info", h.stop.clone());
    let (reason, events, _) = one_attempt_with(&rig, &h);
    assert_eq!(reason, LinkError::Internal);
    assert!(events.is_empty());
    assert_eq!(rig.info_hits.load(Ordering::Relaxed), 1);
    assert_eq!(
        rig.ctrl_hits.load(Ordering::Relaxed),
        0,
        "制御の POST は送らない"
    );
    assert_eq!(rig.broker_conns.load(Ordering::Relaxed), 0);
}

#[test]
fn a_stop_flag_set_during_control_stops_before_the_mqtt_connection() {
    let rig = Rig::new(true, vec![Sc::Serve(good(), false)]);
    let h = Harness::new();
    rig.stop_on("/ctrl", h.stop.clone());
    let (reason, events, _) = one_attempt_with(&rig, &h);
    assert_eq!(reason, LinkError::Internal);
    assert!(events.is_empty());
    assert_eq!(rig.ctrl_hits.load(Ordering::Relaxed), 1);
    assert_eq!(
        rig.broker_conns.load(Ordering::Relaxed),
        0,
        "MQTT にはつながない"
    );
}

/// Provider(キオスクと同じ寿命)を捨てると、worker の停止の印が立ち、worker のスレッドが終わる。
#[test]
fn dropping_the_provider_stops_the_worker() {
    let rig = Rig::new(true, vec![Sc::Serve(good(), false)]);
    let h = Harness::new();
    let shared = Shared::new();
    let handle = spawn(
        &local_config(),
        rig.wiring(&h),
        shared.clone(),
        h.stop.clone(),
    )
    .unwrap();
    let provider = crate::printer::PrinterProvider::with_stop(shared.clone(), h.stop.clone());
    wait_until("つながる", || {
        matches!(shared.load().link, Link::Online)
    });
    assert!(!h.stop.load(Ordering::Relaxed));
    drop(provider);
    assert!(h.stop.load(Ordering::Relaxed));
    let t = Instant::now();
    handle.join().unwrap();
    assert!(t.elapsed() < Duration::from_secs(5));
}

// ---- 画面の値(T4。AC12: PrinterView・Debug・stats) ----

/// 偽の秘密を、認証の欄だけでなく `msg`・ファイル名・機種名・材質にも混ぜて取り込み、そこから作る描画の値・
/// アラートの値・`Debug`・画面の `stats` に、どの秘密も出ないこと。伏せた形が残っていること(空の確認にしない)。
#[test]
fn secrets_do_not_reach_the_printer_view_the_alert_view_debug_or_stats() {
    use crate::app::screens::printer::PrinterScreen;
    use crate::printer::report::MASK;
    use crate::printer::view::{Clock, alert_view, view_of};
    use crate::screen::{Screen, World};
    use miharashi_render::printer::{CenterView, Phase};

    let mut c = Collector::new(Arc::new(AtomicU64::new(0)));
    c.begin_session(Redactor::new(secrets()));
    let dirty = format!(
        "{TOKEN} {USER}/{PASS} dev={DEVICE_ID} ip={LOCAL} mac={MAC} url=http://evil.example/up?k=1 \
         rtsp://{LOCAL}:8554/live"
    );
    let file = format!("{USER}-{TOKEN}-{DEVICE_ID}-{MAC}.gcode.3mf");
    let mut info = info_report(321, &dirty, &file, &format!("Kobra {USER}"));
    info["data"]["printerName"] = json!(format!("Kobra {LOCAL}"));
    info["data"]["version"] = json!(format!("2.4.6.7 {LOCAL}"));
    info["data"]["last_project"] =
        json!({"filename": format!("{PASS}-{MAC}.gcode"), "state": "finished", "print_status": 2});
    assert!(apply(&mut c, info).valid_info);
    apply(&mut c, box_report(&format!("PLA{TOKEN}")));
    assert!(!c.state.errors.is_empty(), "エラーが開いている");

    let now = Instant::now();
    let snap = crate::printer::PrinterSnapshot {
        generation: 1,
        link: Link::Online,
        subscribed: true,
        last_info_at: c.last_info_at,
        remain_at: c.remain_at,
        state: c.state.clone(),
        unconfirmed: c.unconfirmed.clone(),
        camera_present: c.camera_present,
        ..crate::printer::PrinterSnapshot::initial()
    };
    let clock = Clock {
        now,
        wall: chrono::Local::now(),
    };
    let view = view_of(&snap, &clock, 60, CenterView::Plain, false);

    // 伏せた形が残っている(混ぜたものは、取り込みで消えたのであって、そもそも無かったのではない)
    let Phase::Printing(job) = &view.phase else {
        panic!("印刷中のはず: {:?}", view.phase);
    };
    assert!(job.name.contains(MASK), "{}", job.name);
    let card = &view.error.as_ref().expect("エラーのカード").card;
    assert!(card.message.contains(MASK), "{}", card.message);
    assert!(card.filename.as_deref().is_some_and(|f| f.contains(MASK)));
    assert_eq!(view.model_name, None, "混ぜ物のある機種名は「不明」");

    let alert = alert_view(&snap.state.errors[0], true);
    for (what, text) in [
        ("PrinterView の Debug", format!("{view:?}")),
        ("PrinterAlertView の Debug", format!("{alert:?}")),
        ("PrinterSnapshot の Debug", format!("{snap:?}")),
        ("描画の値のカード", format!("{card:?}")),
    ] {
        assert_no_secret(what, &text);
    }

    // 画面の stats と page(状態ログ・操作パネルに出るもの)
    let mut screen = PrinterScreen::new(60);
    let world = World {
        printer: Some(Arc::new(snap)),
        ..World::default()
    };
    // 本番と同じ順(ScreenManager::tick): observe → tick。observe を通さないと World が画面に反映されず、
    // 初期値(printer_link=none・page=PLAIN)のまま検査が通ってしまう
    screen.observe(&world, now);
    screen.tick(&world, now);
    let mut out = Vec::new();
    screen.stats_tail(&mut out);
    assert_eq!(out.len(), 2, "{out:?}");
    assert!(
        out.iter()
            .any(|(k, v)| *k == "printer_link" && v == "online"),
        "World が画面に反映されている(printer_link=online): {out:?}"
    );
    assert_eq!(screen.page(), Some("PLAIN"), "カメラ無しなので PLAIN");
    assert_no_secret("stats", &format!("{out:?}"));
    assert_no_secret("page", screen.page().unwrap_or_default());
}

// ---- カメラ(T7): worker が状態機械の決めたコマンドだけを送る ----

/// 止める印まで動くだけの映像の元(フレームは出さない)。
struct IdleSource;

impl crate::printer::camera::VideoSource for IdleSource {
    fn run(
        &self,
        _ip: Ipv4Addr,
        ctl: &crate::printer::camera::SessionCtl,
    ) -> Result<(), crate::printer::camera::CameraFail> {
        while !ctl.stopped() {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
}

/// `camera = "off"` 相当(状態機械が無い)では、希望が on でもコマンドは 1 つも送らない。状態機械があり、希望が
/// 2 秒続いて `camera_present`(`peripherie`)が報告されていれば、`video` へ `startCapture` が 1 つだけ届く
/// (本文は `type`・`action`・`timestamp`・`msgid`・`data`)。希望が下りたら映像のスレッドは止まる。
#[test]
fn the_worker_sends_the_camera_start_only_with_a_controller_and_a_two_second_want() {
    use crate::printer::camera::{CameraController, CameraShared};
    VIDEO_LOG.lock().unwrap().clear();
    // (1) 状態機械なし
    {
        let rig = Rig::new(true, vec![Sc::Serve(good(), false)]);
        let h = Harness::new();
        let shared = Shared::new();
        let wiring = rig.wiring(&h);
        assert!(wiring.camera.is_none());
        let handle = spawn(&local_config(), wiring, shared.clone(), h.stop.clone()).unwrap();
        wait_until("つながる", || {
            matches!(shared.load().link, Link::Online)
        });
        std::thread::sleep(Duration::from_millis(2600));
        h.stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        assert!(shared.load().camera_present, "カメラありと報告された");
        assert!(VIDEO_LOG.lock().unwrap().is_empty(), "コマンドは送らない");
    }
    // (2) 状態機械あり
    let rig = Rig::new(true, vec![Sc::Serve(good(), false)]);
    let h = Harness::new();
    let shared = Shared::new();
    let cam = CameraShared::new();
    let mut wiring = rig.wiring(&h);
    wiring.camera = Some(CameraController::new(cam.clone(), Arc::new(IdleSource)));
    let handle = spawn(&local_config(), wiring, shared.clone(), h.stop.clone()).unwrap();
    wait_until("つながる", || {
        matches!(shared.load().link, Link::Online)
    });
    // 希望を 2 秒に満たない間だけ置く: まだ送らない
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(1000) {
        cam.set_want(true, Instant::now());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(VIDEO_LOG.lock().unwrap().is_empty(), "2 秒のため");
    // 2 秒を超えて置き続ける
    wait_until("開始のコマンド", || {
        cam.set_want(true, Instant::now());
        std::thread::sleep(Duration::from_millis(20));
        !VIDEO_LOG.lock().unwrap().is_empty()
    });
    // もう少し置き続けても、開始は重ねて送らない
    let t1 = Instant::now();
    while t1.elapsed() < Duration::from_millis(500) {
        cam.set_want(true, Instant::now());
        std::thread::sleep(Duration::from_millis(50));
    }
    // 希望を下ろす(映像のスレッドは止まる)。Stop は 10 秒の間隔のあと(この試験では待たない)
    cam.set_want(false, Instant::now());
    h.stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();
    let log = VIDEO_LOG.lock().unwrap().clone();
    assert_eq!(log.len(), 1, "{log:?}");
    let (topic, payload) = &log[0];
    assert!(
        topic.ends_with(&format!("/web/printer/{MODEL_ID}/{DEVICE_ID}/video")),
        "{topic}"
    );
    let v: Value = serde_json::from_str(payload).unwrap();
    assert_eq!(v["type"], "video");
    assert_eq!(v["action"], "startCapture");
    assert_eq!(v["data"], json!({}));
    assert!(
        v["timestamp"]
            .as_u64()
            .is_some_and(|t| t > 1_700_000_000_000)
    );
    let id = v["msgid"].as_str().unwrap();
    assert_eq!(id.len(), 36, "{id}");
    assert!(id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'));
    // 切断のあとも映像は動いていない(worker が終わった)
    assert!(!cam.want(Instant::now() + Duration::from_secs(10)));
    // ログ・panic の行にも、秘密(IP・deviceId・token)は出ない
    assert_no_secret("ログ", &h.log_lines().join("\n"));
}
