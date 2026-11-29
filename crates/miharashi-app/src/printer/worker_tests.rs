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
use std::sync::atomic::AtomicUsize;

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
}

struct Rig {
    http_port: u16,
    broker_port: u16,
    info_hits: Arc<AtomicUsize>,
    ctrl_hits: Arc<AtomicUsize>,
    broker_conns: Arc<AtomicUsize>,
    other_hits: Arc<AtomicUsize>,
    other_url: String,
    mode: Arc<Mutex<HttpMode>>,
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
        _ => {
            let _ = s.write_all(&[0x20, 0x02, 0x00, 0x00]);
        }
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
    let _ = s.write_all(&[0x90, 0x03, id_hi, id_lo, code]);
    if code != 0 || matches!(sc, Sc::SubAckWrongId) {
        return;
    }
    while let Some((first, body)) = read_packet(&mut s, &done) {
        match first >> 4 {
            // PUBLISH: トピックの最後の語が問い合わせの種類
            3 => {
                let tlen = usize::from(u16::from_be_bytes([body[0], body[1]]));
                let topic = String::from_utf8_lossy(&body[2..2 + tlen]).to_string();
                let kind = topic.rsplit('/').next().unwrap_or("").to_string();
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
        let other_url = format!("http://{LOCAL}:{other_port}/stolen");
        {
            let (info_hits, ctrl_hits, mode, done) = (
                info_hits.clone(),
                ctrl_hits.clone(),
                mode.clone(),
                done.clone(),
            );
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(20)) else {
                        continue;
                    };
                    let mode = mode.lock().unwrap().clone();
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
                            "broker": format!("mqtts://{LOCAL}:{broker_port}"),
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
            info_hits,
            ctrl_hits,
            broker_conns,
            other_hits,
            other_url,
            mode,
            done,
        }
    }

    fn set_mode(&self, m: HttpMode) {
        *self.mode.lock().unwrap() = m;
    }

    fn wiring(&self, t: &Harness) -> Wiring {
        let log = t.log.clone();
        let sleeps = t.sleeps.clone();
        let stop = t.stop.clone();
        let stop_after = t.stop_after;
        Wiring {
            connector: Box::new(TestConnector {
                calls: 0,
                panic_on: t.panic_on,
            }),
            ports: Ports {
                discovery: self.http_port,
                broker: self.broker_port,
            },
            timings: test_timings(),
            log: Arc::new(move |l| log.lock().unwrap().push(l.to_string())),
            sleep: Box::new(move |d| {
                let mut v = sleeps.lock().unwrap();
                v.push(d);
                if v.len() >= stop_after {
                    stop.store(true, Ordering::Relaxed);
                }
            }),
        }
    }
}

/// 平文の TCP をそのまま返す `Connector`。`panic_on` 番目の呼び出しで panic する。
struct TestConnector {
    calls: usize,
    panic_on: Option<usize>,
}

impl Connector for TestConnector {
    fn connect(
        &mut self,
        ip: Ipv4Addr,
        port: u16,
        t: &Timings,
    ) -> Result<Box<dyn Conn>, LinkError> {
        self.calls += 1;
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

/// 試験ごとの記録(ログ・待ち・停止)。
struct Harness {
    log: Arc<Mutex<Vec<String>>>,
    sleeps: Arc<Mutex<Vec<Duration>>>,
    stop: Arc<AtomicBool>,
    stop_after: usize,
    panic_on: Option<usize>,
}

impl Harness {
    fn new() -> Self {
        Self {
            log: Arc::new(Mutex::new(Vec::new())),
            sleeps: Arc::new(Mutex::new(Vec::new())),
            stop: Arc::new(AtomicBool::new(false)),
            stop_after: usize::MAX,
            panic_on: None,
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
    let h = Harness::new();
    let wiring = rig.wiring(&h);
    let shared = Shared::new();
    let mut publisher = Publisher::new(
        shared.clone(),
        wiring.log.clone(),
        60,
        Duration::from_secs(10),
    );
    let mut col = Collector::new(Arc::new(AtomicU64::new(0)));
    let mut worker = Worker::new(LOCAL.into(), wiring, h.stop.clone());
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
    json!({
        "type": "info", "action": "report", "code": code, "msg": msg,
        "data": {
            "printerName": "Anycubic Kobra 3", "model": model, "version": "2.4.6", "state": "busy",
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
fn reports(info: Value, temp: Value, material: &'static str) -> ReportFn {
    Arc::new(move |kind| match kind {
        "info" => vec![info.clone()],
        "tempature" => vec![temp.clone()],
        "multiColorBox" => vec![box_report(material)],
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
    let shared = Shared::new();
    let handle = spawn(
        &local_config(),
        rig.wiring(&h),
        shared.clone(),
        h.stop.clone(),
    )
    .unwrap();
    wait_until("1 回目のエラー", || {
        shared.load().state.errors.iter().any(|e| e.occurrence == 1)
    });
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

#[test]
fn an_error_that_is_not_confirmed_by_the_first_round_of_reports_is_closed() {
    let mut c = collector_with_secrets();
    apply(&mut c, tempature_report(7));
    let occ = c.state.errors[0].occurrence;
    c.mark_unconfirmed();
    c.begin_session(Redactor::without_secrets());
    // info だけでは閉じない(tempature の元のレポートがまだ届いていない)
    apply(
        &mut c,
        no_code(info_report(200, "", "f.gcode.3mf", "Anycubic Kobra 3")),
    );
    assert!(c.unconfirmed.contains(&occ));
    assert_eq!(c.state.errors.len(), 1);
    // tempature に code が無い(確かめられない)・multiColorBox が届いて、3 つがそろうと閉じる
    apply(&mut c, no_code(tempature_report(200)));
    assert_eq!(c.state.errors.len(), 1);
    apply(&mut c, box_report("PLA"));
    assert!(c.state.errors.is_empty());
    assert!(c.unconfirmed.is_empty());
    // もう一度 7 で届けば、新しい発生(番号は進む)
    apply(&mut c, tempature_report(7));
    assert_ne!(c.state.errors[0].occurrence, occ);
}

#[test]
fn two_valid_infos_settle_the_unconfirmed_errors_and_a_failed_job_is_forgotten() {
    let mut c = collector_with_secrets();
    let failed = json!({"type": "info", "action": "report", "code": 200, "data": {
        "state": "free",
        "project": {"filename": "f.gcode.3mf", "state": "failed", "print_status": 3, "progress": 10, "task_id": 3}}});
    apply(&mut c, failed.clone());
    assert_eq!(c.state.errors.len(), 1);
    assert!(c.state.failed_job.is_some());
    c.mark_unconfirmed();
    c.begin_session(Redactor::without_secrets());
    // 1 回目の info は別のジョブ(終わっていない)なので、失敗は確かめられない
    let other = json!({"type": "info", "action": "report", "code": 200, "data": {
        "state": "busy",
        "project": {"filename": "other.gcode.3mf", "state": "printing", "print_status": 1, "progress": 1, "task_id": 4}}});
    apply(&mut c, other.clone());
    apply(&mut c, other);
    // 別のジョブの開始で、ジョブの失敗は閉じる(あるいは 2 回目の info で確かめ直しが終わって閉じる)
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

#[test]
fn a_new_session_forgets_the_feed_codes_of_the_old_one() {
    let mut c = collector_with_secrets();
    let bad_box = json!({"type": "multiColorBox", "action": "getInfo", "code": 200, "data": {
        "multi_color_box": [{"id": 0, "feed_status": {"code": 31}, "slots": []}]}});
    apply(&mut c, bad_box);
    assert!(
        c.state
            .errors
            .iter()
            .any(|e| e.source == ErrorSource::AceFeed)
    );
    c.mark_unconfirmed();
    c.begin_session(Redactor::without_secrets());
    assert!(c.state.ace.iter().all(|b| b.feed_code.is_none()));
    // feed_status を含まない部分更新では、古い code で確かめられた扱いにならない
    apply(
        &mut c,
        json!({"type": "multiColorBox", "action": "autoUpdateInfo", "code": 200,
        "data": {"multi_color_box": [{"id": 0, "loaded_slot": 2}]}}),
    );
    assert_eq!(c.unconfirmed.len(), 1);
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
    let t = Timings::production(5);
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
    // 切断の条件は max(poll × 6, 30) 秒
    assert_eq!(t.info_dead, Duration::from_secs(30));
    assert_eq!(Timings::production(2).info_dead, Duration::from_secs(30));
    assert_eq!(Timings::production(5).poll_every, Duration::from_secs(5));
    assert_eq!(Timings::production(10).info_dead, Duration::from_secs(60));
    assert_eq!(Timings::production(60).info_dead, Duration::from_secs(360));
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

#[test]
fn nothing_the_printer_sends_leaks_into_logs_debug_snapshots_or_check_output() {
    // 認証の欄に加えて、msg・filename・機種名・材質にも秘密と IP・MAC・URL を混ぜる
    let mixed =
        format!("{TOKEN} {PASS} {USER} {DEVICE_ID} {LOCAL} {MAC} http://{LOCAL}:9/x?k={TOKEN}");
    let dirty = reports(
        info_report(
            5,
            &mixed,
            &format!("{TOKEN}-{DEVICE_ID}.gcode.3mf"),
            &format!("Model {TOKEN}"),
        ),
        tempature_report(200),
        "PLA",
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
    // 取り込んだ状態の時点で消えている
    let state = format!("{:?}", snap.state);
    assert_no_secret("PrinterState の Debug", &state);
    assert_no_secret("PrinterSnapshot の Debug", &format!("{snap:?}"));
    // 秘密を含む機種名(`model`)は使わず、次の候補(`printerName`)になる
    assert_eq!(snap.state.model_name.as_deref(), Some("Anycubic Kobra 3"));
    assert!(snap.state.errors[0].msg.contains("***"));
    for l in h.log_lines() {
        assert_no_secret("ログ", &l);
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
        assert_no_secret("LinkError", &format!("{e:?} {e}"));
    }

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
    assert_eq!(out.code, 0, "{}", out.text);
    assert_no_secret("printer-check の出力", &out.text);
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
    let started = Instant::now();
    let out = check::run_with(
        LOCAL.into(),
        60,
        rig.wiring(&h),
        h.stop.clone(),
        Duration::from_millis(100),
    );
    assert!(started.elapsed() < Duration::from_secs(5));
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

#[test]
fn printer_check_rejects_a_bad_config_before_touching_the_network() {
    let mut cfg = local_config();
    cfg.host = "a b".into();
    assert_eq!(check::run(&cfg, 1), 2);
    cfg.host = LOCAL.into();
    cfg.poll_secs = 1;
    assert_eq!(check::run(&cfg, 1), 2);
}
