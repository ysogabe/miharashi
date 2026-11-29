//! `LiveDecoder` の試験(AC10)。ローカルの HTTP サーバーを相手にする。ffmpeg のコマンドが無い環境では、
//! FLV を作る試験だけ skip する(失敗を確かめる試験だけが通って、成功する経路が壊れていても気づけなくなるので、
//! 成功する試験を 1 本入れてある)。
use super::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;

/// 環境変数 `http_proxy` を触る試験があるので、ネットワークの試験は 1 本ずつ動かす。
static NET: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    NET.lock().unwrap_or_else(|e| e.into_inner())
}

/// 接続を数えるテスト用のサーバー。接続ごとに `handler(stream, request_line)` を別スレッドで呼ぶ。
struct Server {
    port: u16,
    hits: Arc<AtomicUsize>,
    first_request: Arc<Mutex<Option<String>>>,
    quit: Arc<AtomicBool>,
}

impl Server {
    fn start(handler: impl Fn(TcpStream) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let first_request = Arc::new(Mutex::new(None));
        let quit = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(handler);
        {
            let (hits, first, quit) = (hits.clone(), first_request.clone(), quit.clone());
            std::thread::spawn(move || {
                while !quit.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((s, _)) => {
                            hits.fetch_add(1, Ordering::SeqCst);
                            let (h, first) = (handler.clone(), first.clone());
                            std::thread::spawn(move || {
                                let _ = s.set_nonblocking(false);
                                if let Some(line) = peek_request_line(&s) {
                                    first.lock().unwrap().get_or_insert(line);
                                }
                                h(s);
                            });
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
        }
        Self {
            port,
            hits,
            first_request,
            quit,
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
    }
}

/// リクエストの 1 行目を、読み捨てずに覗く。
fn peek_request_line(s: &TcpStream) -> Option<String> {
    s.set_read_timeout(Some(Duration::from_millis(1500))).ok()?;
    let mut buf = [0u8; 256];
    let n = s.peek(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
    Some(text.lines().next()?.to_string())
}

/// リクエストのヘッダを読み捨てる。
fn drain_request(s: &mut TcpStream) {
    let _ = s.set_read_timeout(Some(Duration::from_millis(1500)));
    let mut seen = Vec::new();
    let mut b = [0u8; 1];
    while !seen.ends_with(b"\r\n\r\n") {
        match s.read(&mut b) {
            Ok(1) => seen.push(b[0]),
            _ => break,
        }
        if seen.len() > 8192 {
            break;
        }
    }
}

const FLV_HEAD: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nConnection: close\r\n\r\n";

fn flv_response(body: &[u8]) -> Vec<u8> {
    let mut v = FLV_HEAD.to_vec();
    v.extend_from_slice(body);
    v
}

/// 何も返さず、サーバーが落ちるまで接続を持ち続ける。
fn silent(mut s: TcpStream) {
    drain_request(&mut s);
    std::thread::sleep(Duration::from_secs(30));
}

/// ffmpeg のコマンドで小さな FLV(h264)を作る。作れなければ None(skip)。
fn make_flv(codec: &str, secs: u32, size: &str) -> Option<Vec<u8>> {
    let dir = std::env::temp_dir().join(format!(
        "miharashi-live-{}-{}-{}",
        codec,
        size,
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).ok()?;
    let file = dir.join("t.flv");
    let ok = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
        .args(["-i", &format!("testsrc2=size={size}:rate=10")])
        .args(["-t", &secs.to_string()])
        .args(["-c:v", codec, "-pix_fmt", "yuv420p", "-f", "flv"])
        .arg(&file)
        .status()
        .is_ok_and(|s| s.success());
    let bytes = ok.then(|| std::fs::read(&file).ok()).flatten();
    let _ = std::fs::remove_dir_all(&dir);
    bytes
}

fn flv_server(body: Vec<u8>) -> Server {
    let resp = flv_response(&body);
    Server::start(move |mut s| {
        drain_request(&mut s);
        let _ = s.write_all(&resp);
        finish(s);
    })
}

/// 送り終えたら、書き込み側だけを閉じて、相手が読み終えるのを少し待つ(すぐ閉じると、読み残しが RST で消える)。
fn finish(mut s: TcpStream) {
    let _ = s.flush();
    let _ = s.shutdown(std::net::Shutdown::Write);
    std::thread::sleep(Duration::from_millis(300));
}

fn quick() -> LiveOptions {
    LiveOptions {
        open_timeout: Duration::from_millis(1500),
        frame_timeout: Duration::from_millis(800),
        rw_timeout: Duration::from_millis(500),
        ..LiveOptions::default()
    }
}

fn never_stop() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

const LOCAL: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 1);

/// 成功する経路: 本物の FLV(2 秒 × 10 fps)を流すと、開けて、20 枚出て、最後で先頭に戻らず `Ended` で終わる。
/// リクエストは `GET /flv` で、1 回だけ接続する。
#[test]
fn it_opens_a_local_flv_decodes_every_frame_and_ends_without_looping() {
    let _g = serial();
    let Some(flv) = make_flv("libx264", 2, "160x120") else {
        eprintln!("ffmpeg が無いので skip");
        return;
    };
    let server = flv_server(flv);
    let mut d = LiveDecoder::open(LOCAL, server.port, never_stop(), &LiveOptions::default())
        .expect("本物の FLV は開ける");
    assert_eq!((d.width, d.height), (160, 120));
    assert!(d.rgba((80, 60)).is_err(), "デコード前は変換できない");
    let mut n = 0;
    let end = loop {
        match d.next_frame() {
            Ok(()) => {
                n += 1;
                if n == 1 {
                    let a = d.rgba((160, 120)).unwrap();
                    assert_eq!(a.data.len(), 160 * 120 * 4);
                    assert!(a.data.iter().any(|&b| b != 0 && b != 255), "絵がある");
                    let small = d.rgba(fit_within((160, 120), (80, 80))).unwrap();
                    assert_eq!((small.width, small.height), (80, 60));
                }
            }
            Err(e) => break e,
        }
        assert!(n <= 40, "先頭に戻って読み続けている");
    };
    // FLV の終わりは、ffmpeg の版・形によって `Ended` か `Read`(読み取りが切れた)で来る。どちらも終わり
    assert_eq!(n, 20, "2 秒 × 10 fps");
    assert!(matches!(end, LiveError::Ended | LiveError::Read), "{end:?}");
    // 終わったあとも先頭には戻らない
    assert_eq!(d.next_frame(), Err(end));
    assert_eq!(server.hits(), 1);
    assert!(
        server
            .first_request
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|l| l.starts_with("GET /flv ")),
        "{:?}",
        server.first_request.lock().unwrap()
    );
}

/// 何も返さないサーバー: 期限内に失敗する(`rw_timeout` と `open_timeout`)。
#[test]
fn a_silent_server_fails_within_the_deadline() {
    let _g = serial();
    let server = Server::start(silent);
    let t0 = Instant::now();
    let r = LiveDecoder::open(LOCAL, server.port, never_stop(), &quick());
    assert!(
        matches!(r, Err(LiveError::Timeout | LiveError::Open)),
        "{:?}",
        r.err()
    );
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert_eq!(server.hits(), 1);
}

/// 応答の途中で切るサーバー(ヘッダだけ・FLV のヘッダの途中まで)は、期限内に失敗する。
#[test]
fn a_server_that_cuts_the_stream_fails_in_time() {
    let _g = serial();
    for body in [&b""[..], b"FLV\x01\x05\x00\x00"] {
        let resp = flv_response(body);
        let server = Server::start(move |mut s| {
            drain_request(&mut s);
            let _ = s.write_all(&resp);
        });
        let t0 = Instant::now();
        let r = LiveDecoder::open(LOCAL, server.port, never_stop(), &quick());
        assert!(r.is_err(), "{body:?}");
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    }
}

/// 止める印を立てると、開いている間もすぐ戻る(期限も `rw_timeout` も長くしておく)。
#[test]
fn the_stop_flag_returns_a_blocked_open_at_once() {
    let _g = serial();
    let server = Server::start(silent);
    let stop = never_stop();
    let long = LiveOptions {
        open_timeout: Duration::from_secs(60),
        rw_timeout: Duration::from_secs(60),
        ..LiveOptions::default()
    };
    let flag = stop.clone();
    let setter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::Relaxed);
    });
    let t0 = Instant::now();
    let r = LiveDecoder::open(LOCAL, server.port, stop, &long);
    setter.join().unwrap();
    assert_eq!(r.err(), Some(LiveError::Stopped));
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
}

/// 配信の途中で止まる(接続は切れない)と、`frame_timeout` で `Timeout`、止める印ですぐ `Stopped`。
#[test]
fn a_stalled_stream_times_out_and_the_stop_flag_returns_a_blocked_read_at_once() {
    let _g = serial();
    let Some(flv) = make_flv("libx264", 3, "160x120") else {
        eprintln!("ffmpeg が無いので skip");
        return;
    };
    // 先頭の半分だけを送って、あとは黙って持ち続ける(長さは全体を名乗るので、途中で終わったとは見えない)
    let part = flv[..flv.len() / 2].to_vec();
    let mut resp = flv_response(&flv);
    resp.truncate(resp.len() - flv.len() + part.len());
    let server = Server::start(move |mut s| {
        drain_request(&mut s);
        let _ = s.write_all(&resp);
        std::thread::sleep(Duration::from_secs(30));
    });
    // (1) frame_timeout で失敗する
    let mut d = LiveDecoder::open(
        LOCAL,
        server.port,
        never_stop(),
        &LiveOptions {
            frame_timeout: Duration::from_millis(600),
            rw_timeout: Duration::from_secs(60),
            analyzeduration: 500_000,
            ..LiveOptions::default()
        },
    )
    .expect("先頭の半分で開ける");
    let t0 = Instant::now();
    let e = loop {
        match d.next_frame() {
            Ok(()) => continue,
            Err(e) => break e,
        }
    };
    assert_eq!(e, LiveError::Timeout);
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    drop(d);
    // (2) 期限が長くても、止める印ですぐ戻る
    let stop = never_stop();
    let mut d = LiveDecoder::open(
        LOCAL,
        server.port,
        stop.clone(),
        &LiveOptions {
            frame_timeout: Duration::from_secs(60),
            rw_timeout: Duration::from_secs(60),
            analyzeduration: 500_000,
            ..LiveOptions::default()
        },
    )
    .expect("開ける");
    let flag = stop.clone();
    let setter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        flag.store(true, Ordering::Relaxed);
    });
    let t0 = Instant::now();
    let e = loop {
        match d.next_frame() {
            Ok(()) => continue,
            Err(e) => break e,
        }
    };
    setter.join().unwrap();
    assert_eq!(e, LiveError::Stopped);
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
}

/// リダイレクトを返されても追わない: リダイレクト先のサーバーに接続は一度も来ず、開けない(本来の宛先には来る)。
#[test]
fn a_redirect_is_not_followed() {
    let _g = serial();
    let target = flv_server(b"FLV".to_vec());
    let to = target.port;
    let origin = Server::start(move |mut s| {
        drain_request(&mut s);
        let _ = s.write_all(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{to}/flv\r\nContent-Length: 0\r\n\r\n"
            )
            .as_bytes(),
        );
    });
    let r = LiveDecoder::open(LOCAL, origin.port, never_stop(), &quick());
    assert!(r.is_err());
    assert_eq!(origin.hits(), 1, "本来の宛先には接続する");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(target.hits(), 0, "リダイレクト先には一度も来ない");
}

/// 環境変数 `http_proxy` を使わない: プロキシの役のサーバーに接続は一度も来ず、本来の宛先から読める。
/// (対照: 同じ環境変数のとき、オプションを付けない `CpuDecoder` はプロキシに接続する。この試験が空振りでないことの確認)
#[test]
fn the_http_proxy_environment_variable_is_not_used() {
    let _g = serial();
    let Some(flv) = make_flv("libx264", 1, "96x64") else {
        eprintln!("ffmpeg が無いので skip");
        return;
    };
    let origin = flv_server(flv);
    let proxy = Server::start(drop);
    let saved: Vec<(&str, Option<std::ffi::OsString>)> = ["http_proxy", "no_proxy", "NO_PROXY"]
        .into_iter()
        .map(|k| (k, std::env::var_os(k)))
        .collect();
    // SAFETY: 環境変数を触る試験は `NET` の mutex で 1 本ずつ動かす(ほかの試験は環境変数を読み書きしない)
    unsafe {
        std::env::set_var("http_proxy", format!("http://127.0.0.1:{}", proxy.port));
        std::env::remove_var("no_proxy");
        std::env::remove_var("NO_PROXY");
    }
    let mut d = LiveDecoder::open(LOCAL, origin.port, never_stop(), &LiveOptions::default());
    let ok = d.as_mut().is_ok_and(|d| d.next_frame().is_ok());
    let proxy_hits_for_live = proxy.hits();
    // 対照
    let control = crate::CpuDecoder::open(Path::new(&format!(
        "http://127.0.0.1:{}/control.flv",
        origin.port
    )));
    let proxy_hits_after_control = proxy.hits();
    // SAFETY: 同上
    unsafe {
        for (k, v) in saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
    assert!(ok, "本来の宛先から読める");
    assert_eq!(origin.hits(), 1);
    assert_eq!(proxy_hits_for_live, 0, "プロキシには一度も来ない");
    assert!(
        control.is_err() && proxy_hits_after_control >= 1,
        "対照: 環境変数のプロキシは、オプション無しなら使われる({proxy_hits_after_control})"
    );
}

/// 知らないオプションを混ぜると開かない(使われなかったものが辞書に残る)。同じ宛先で、混ぜなければ開ける。
#[test]
fn an_unknown_option_refuses_to_open() {
    let _g = serial();
    let Some(flv) = make_flv("libx264", 1, "96x64") else {
        eprintln!("ffmpeg が無いので skip");
        return;
    };
    let server = flv_server(flv);
    let r = LiveDecoder::open_with(
        LOCAL,
        server.port,
        never_stop(),
        &LiveOptions::default(),
        &[("definitely_not_an_option", "1")],
    );
    assert_eq!(r.err(), Some(LiveError::Options));
    // 対照: 混ぜなければ開ける(使われなかったものの検査が、いつも失敗する作りでないこと)
    let ok = LiveDecoder::open_with(
        LOCAL,
        server.port,
        never_stop(),
        &LiveOptions::default(),
        &[],
    );
    assert!(ok.is_ok());
}

/// 寸法の上限: `max_pixels` を超える配信は開かない。h264 でない映像は読まない。
#[test]
fn an_oversized_or_non_h264_stream_is_refused() {
    let _g = serial();
    if let Some(flv) = make_flv("libx264", 1, "320x240") {
        let server = flv_server(flv);
        let r = LiveDecoder::open(
            LOCAL,
            server.port,
            never_stop(),
            &LiveOptions {
                max_pixels: 100 * 100,
                ..LiveOptions::default()
            },
        );
        assert!(
            matches!(r.err(), Some(LiveError::TooLarge | LiveError::Codec)),
            "上限を超える"
        );
    } else {
        eprintln!("ffmpeg が無いので skip");
    }
    if let Some(flv) = make_flv("flv", 1, "96x64") {
        let server = flv_server(flv);
        let r = LiveDecoder::open(LOCAL, server.port, never_stop(), &LiveOptions::default());
        assert_eq!(r.err(), Some(LiveError::Codec), "h264 ではない");
    }
}

/// エラーの `Debug` / `Display` に宛先(IP・口・パス)が出ない(AC12)。つながらない口・黙る口・リダイレクトの全部で。
#[test]
fn errors_never_contain_the_destination() {
    let _g = serial();
    // つながらない口(閉じた口)
    let closed = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let silent_server = Server::start(silent);
    let mut shown = Vec::new();
    for port in [closed, silent_server.port] {
        let e = LiveDecoder::open(LOCAL, port, never_stop(), &quick())
            .err()
            .expect("開けない");
        shown.push((port, format!("{e:?} {e}")));
    }
    for (port, s) in shown {
        assert!(!s.contains("127.0.0.1"), "{s}");
        assert!(!s.contains(&port.to_string()), "{s}");
        assert!(!s.contains("flv"), "{s}");
    }
}

#[test]
fn fit_within_keeps_the_aspect_ratio_and_never_exceeds_the_box() {
    assert_eq!(
        fit_within((640, 360), (1280, 720)),
        (640, 360),
        "収まるならそのまま"
    );
    assert_eq!(fit_within((1920, 1080), (1280, 720)), (1280, 720));
    assert_eq!(fit_within((1920, 1440), (1280, 720)), (960, 720));
    assert_eq!(fit_within((100, 4000), (1280, 720)), (18, 720));
    assert_eq!(fit_within((0, 0), (1280, 720)), (1, 1));
    for (w, h) in [(1280, 720), (1919, 1081), (3000, 100), (7, 9000)] {
        let (ow, oh) = fit_within((w, h), (1280, 720));
        assert!(
            (1..=1280).contains(&ow) && (1..=720).contains(&oh),
            "{w}x{h} → {ow}x{oh}"
        );
    }
}

/// ログを捨てる関数は何度呼んでもよく、そのあとも CpuDecoder(だいだいの動画)は動く。
#[test]
fn silencing_the_logs_is_idempotent_and_does_not_break_the_file_decoder() {
    silence_logs();
    silence_logs();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../miharashi-render/assets/daidai");
    let mut d = crate::CpuDecoder::open(&dir.join("daidai-idle.mp4")).unwrap();
    d.decode_next().unwrap();
    assert!(d.rgba((48, 48)).is_ok());
    assert!(crate::CpuDecoder::open(Path::new("/nonexistent/x.mp4")).is_err());
}
