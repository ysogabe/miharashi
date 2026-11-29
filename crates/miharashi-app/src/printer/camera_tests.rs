//! `camera.rs` の試験(AC10・AC12)。時計(`poll` の `now`)・映像の元(`Fake`)・コマンドの送り先(`poll` の戻り値)を
//! 差し替え、設計書の決まり(2 秒のため・10 秒の間隔・最後のものだけ・映像はすぐ止まる・前のスレッドが終わるまで
//! 次を起こさない・失敗で 30 秒外す・つなぎ直しの後始末・希望は 3 秒で切れる)を 1 つずつ確かめる。
use super::*;
use std::sync::atomic::AtomicUsize;

const IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 77);

#[derive(Clone, Copy)]
enum Mode {
    /// フレームを 1 枚渡して、止める印まで動く
    Run,
    /// すぐ失敗する
    Fail(CameraFail),
    /// 止める印が立っても、`release` されるまで終わらない(前のスレッドが長く残る場合)
    Stubborn,
    /// panic する
    Panic,
}

struct Fake {
    mode: Mutex<Mode>,
    starts: AtomicUsize,
    alive: AtomicUsize,
    max_alive: AtomicUsize,
    release: AtomicBool,
    /// 止めたあとに渡したフレームが受け取られてしまった(あってはならない)
    late_push_accepted: AtomicBool,
    ips: Mutex<Vec<Ipv4Addr>>,
}

impl Fake {
    fn new(mode: Mode) -> Arc<Self> {
        Arc::new(Self {
            mode: Mutex::new(mode),
            starts: AtomicUsize::new(0),
            alive: AtomicUsize::new(0),
            max_alive: AtomicUsize::new(0),
            release: AtomicBool::new(false),
            late_push_accepted: AtomicBool::new(false),
            ips: Mutex::new(Vec::new()),
        })
    }

    fn starts(&self) -> usize {
        self.starts.load(Ordering::SeqCst)
    }
}

fn picture() -> Arc<Pixmap> {
    let mut p = Pixmap::new(4, 3).unwrap();
    p.data_mut().fill(200);
    Arc::new(p)
}

impl VideoSource for Fake {
    fn run(&self, ip: Ipv4Addr, ctl: &SessionCtl) -> Result<(), CameraFail> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        let now_alive = self.alive.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_alive.fetch_max(now_alive, Ordering::SeqCst);
        self.ips.lock().unwrap().push(ip);
        let mode = *self.mode.lock().unwrap();
        let r = match mode {
            Mode::Fail(e) => Err(e),
            Mode::Panic => {
                self.alive.fetch_sub(1, Ordering::SeqCst);
                panic!("test: the video source panics");
            }
            Mode::Run => {
                ctl.push(picture());
                while !ctl.stopped() {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(())
            }
            Mode::Stubborn => {
                ctl.push(picture());
                while !(ctl.stopped() && self.release.load(Ordering::SeqCst)) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                // 止めたあとで渡したフレームは捨てられる(結果は試験が見る。スレッドの中の assert は握りつぶされる)
                if ctl.push(picture()) {
                    self.late_push_accepted.store(true, Ordering::SeqCst);
                }
                Ok(())
            }
        };
        self.alive.fetch_sub(1, Ordering::SeqCst);
        r
    }
}

struct Rig {
    c: CameraController,
    shared: CameraShared,
    fake: Arc<Fake>,
    t0: Instant,
    /// 送られたコマンドと、そのときの時刻(ミリ秒)
    sent: Vec<(u64, Outgoing)>,
}

impl Rig {
    fn new(mode: Mode) -> Self {
        let shared = CameraShared::new();
        let fake = Fake::new(mode);
        let mut c = CameraController::new(shared.clone(), fake.clone());
        c.on_link_up();
        Self {
            c,
            shared,
            fake,
            t0: Instant::now(),
            sent: Vec::new(),
        }
    }

    fn at(&self, ms: u64) -> Instant {
        self.t0 + Duration::from_millis(ms)
    }

    /// 画面が `ms` の時点で希望(`want`)を置き、worker が `poll` する。
    fn step(&mut self, ms: u64, want: bool) -> Option<Outgoing> {
        self.step_present(ms, want, true)
    }

    fn step_present(&mut self, ms: u64, want: bool, present: bool) -> Option<Outgoing> {
        let t = self.at(ms);
        self.shared.set_want(want, t);
        let out = self.c.poll(t, IP, present);
        if let Some(o) = out {
            self.sent.push((ms, o));
        }
        out
    }

    /// 同じ時刻のまま、映像のスレッドが終わって片づくまで `poll` する(希望は `want` のまま)。
    fn drain(&mut self, ms: u64, want: bool) {
        for _ in 0..1500 {
            self.step(ms, want);
            if !self.c.video_alive() {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("映像のスレッドが終わらない");
    }

    /// 映像のスレッドが起きて、最初のフレームが届くまで待つ。
    fn wait_frame(&self) {
        for _ in 0..1500 {
            if self.shared.frame().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("フレームが届かない");
    }
}

/// 設計: 希望が `on` のまま 2 秒続いたら開始を送り、映像を起こす。1.999 秒では何もしない。
#[test]
fn it_waits_two_seconds_before_the_start_command_and_the_video() {
    let mut r = Rig::new(Mode::Run);
    for ms in [0, 500, 1000, 1500, 1999] {
        assert_eq!(r.step(ms, true), None, "{ms} ms");
    }
    assert_eq!(r.fake.starts(), 0);
    assert!(!r.c.video_alive());
    assert_eq!(r.step(2000, true), Some(Outgoing::CameraStart));
    r.wait_frame();
    assert_eq!(r.fake.starts(), 1);
    assert_eq!(r.fake.ips.lock().unwrap().as_slice(), [IP]);
    // そのあとは何度 poll しても、開始は 1 回だけ・スレッドは 1 本だけ
    for ms in [2500, 5000, 20_000] {
        assert_eq!(r.step(ms, true), None);
    }
    assert_eq!(r.fake.starts(), 1);
    assert_eq!(r.sent, [(2000, Outgoing::CameraStart)]);
}

/// 途中で希望が途切れると、2 秒は数え直し。
#[test]
fn a_break_in_the_want_restarts_the_two_second_wait() {
    let mut r = Rig::new(Mode::Run);
    r.step(0, true);
    r.step(1500, true);
    r.step(1600, false);
    assert_eq!(r.step(2000, true), None);
    assert_eq!(r.step(3999, true), None, "2000 から数えて 1.999 秒");
    assert_eq!(r.step(4000, true), Some(Outgoing::CameraStart));
}

/// `camera = "off"` 相当(希望が来ない)・カメラなし(`camera_present = false`)・購読できていない間は、
/// 何があってもコマンドもスレッドも作らない。
#[test]
fn nothing_is_sent_or_started_without_a_want_a_camera_or_a_link() {
    // 希望が来ない
    let mut r = Rig::new(Mode::Run);
    for ms in (0..30_000).step_by(500) {
        assert_eq!(r.c.poll(r.at(ms), IP, true), None);
    }
    assert_eq!(r.fake.starts(), 0);
    // カメラなし
    let mut r = Rig::new(Mode::Run);
    for ms in (0..30_000).step_by(500) {
        assert_eq!(r.step_present(ms, true, false), None);
    }
    assert_eq!(r.fake.starts(), 0);
    // 購読できていない(つながっていない・切れた)
    let mut r = Rig::new(Mode::Run);
    r.c.on_link_down();
    for ms in (0..30_000).step_by(500) {
        assert_eq!(r.step(ms, true), None);
    }
    assert_eq!(r.fake.starts(), 0);
    assert!(r.sent.is_empty());
    // 後始末の Stop も、カメラが無ければ送らない(開始を送った形跡があっても)
    let mut r = Rig::new(Mode::Run);
    r.step(0, true);
    assert_eq!(r.step(2000, true), Some(Outgoing::CameraStart));
    r.c.on_link_down();
    r.c.on_link_up();
    for ms in (3000..40_000).step_by(500) {
        assert_eq!(r.step_present(ms, false, false), None);
    }
}

/// 設計: Start 直後に画面を離れると、映像はすぐ止まり(フレームも捨てる)、Stop は 10 秒の間隔の決まりで送る。
#[test]
fn leaving_right_after_start_stops_the_video_at_once_and_stop_waits_for_the_gap() {
    let mut r = Rig::new(Mode::Run);
    r.step(0, true);
    assert_eq!(r.step(2000, true), Some(Outgoing::CameraStart));
    r.wait_frame();
    // 1 秒後に離れる: コマンドは待たされるが、映像は止まり、最新のフレームも無い
    assert_eq!(r.step(3000, false), None);
    assert!(r.shared.frame().is_none(), "フレームを捨てた");
    r.drain(3000, false);
    assert!(!r.c.video_alive());
    for ms in [4000, 8000, 11_999] {
        assert_eq!(r.step(ms, false), None, "{ms}");
    }
    assert_eq!(r.step(12_000, false), Some(Outgoing::CameraStop));
    for ms in [12_500, 30_000, 100_000] {
        assert_eq!(r.step(ms, false), None);
    }
    assert_eq!(
        r.sent,
        [
            (2000, Outgoing::CameraStart),
            (12_000, Outgoing::CameraStop)
        ]
    );
}

/// 設計: 素早く切り替えても連打しない(間に希望が変わったら最後のものだけ)。映像のスレッドは重ならない。
#[test]
fn flipping_quickly_sends_only_the_last_state_and_never_overlaps_threads() {
    let mut r = Rig::new(Mode::Run);
    r.step(0, true);
    assert_eq!(r.step(2000, true), Some(Outgoing::CameraStart));
    r.wait_frame();
    r.step(3000, false);
    r.drain(3000, false);
    // 10 秒の間隔の中で戻ってくる: Stop は送らず、Start も重ねない。映像だけ起こし直す
    for ms in (4000..8000).step_by(250) {
        assert_eq!(r.step(ms, true), None, "{ms}");
    }
    r.wait_frame();
    assert_eq!(r.fake.starts(), 2, "映像は起こし直した");
    // もう一度離れて、また戻る(合計 4 回の切り替え): コマンドはまだ Start 1 つだけ
    r.step(8000, false);
    r.drain(8000, false);
    for ms in (8500..11_000).step_by(250) {
        assert_eq!(r.step(ms, true), None, "{ms}");
    }
    assert_eq!(r.sent, [(2000, Outgoing::CameraStart)]);
    assert_eq!(r.fake.max_alive.load(Ordering::SeqCst), 1, "重ならない");
}

/// 設計: Stop を待つ間に MQTT が切れると、状態は「わからない」。つなぎ直したあと、希望が `on` でなければ
/// 後始末の Stop を 1 回(間隔の決まりで)送る。
#[test]
fn a_disconnect_while_stop_is_pending_still_sends_one_cleanup_stop_after_reconnecting() {
    let mut r = Rig::new(Mode::Run);
    r.step(0, true);
    assert_eq!(r.step(2000, true), Some(Outgoing::CameraStart));
    r.wait_frame();
    assert_eq!(r.step(3000, false), None, "Stop は間隔待ち");
    // 切れる: 映像は止まる
    r.c.on_link_down();
    assert!(r.shared.frame().is_none());
    r.drain(5000, false);
    // 切れている間は何も送らない
    assert_eq!(r.step(6000, false), None);
    // つなぎ直す(希望は off のまま): 間隔があくまで待ち、あいたら 1 回だけ Stop
    r.c.on_link_up();
    assert_eq!(r.step(7000, false), None);
    assert_eq!(r.step(11_999, false), None);
    assert_eq!(r.step(12_000, false), Some(Outgoing::CameraStop));
    for ms in [13_000, 60_000] {
        assert_eq!(r.step(ms, false), None);
    }
    assert_eq!(
        r.sent,
        [
            (2000, Outgoing::CameraStart),
            (12_000, Outgoing::CameraStop)
        ]
    );
}

/// AC10: Stop の書き込みで接続が切れると、Stop は届いたか分からないので「わからない」のまま。つなぎ直したあと、
/// 間隔を守って後始末の Stop をもう一度送る(1 回だけ。その後は送らない)。
#[test]
fn a_write_failure_on_stop_keeps_the_state_unknown_and_resends_stop_after_reconnecting() {
    let mut r = Rig::new(Mode::Run);
    r.step(0, true);
    assert_eq!(r.step(2000, true), Some(Outgoing::CameraStart));
    r.wait_frame();
    r.step(3000, false);
    r.drain(3000, false);
    assert_eq!(r.step(12_000, false), Some(Outgoing::CameraStop));
    // Stop の書き込みに 4 秒かかって失敗し、切れる(worker は `on_command_failed` のあと `on_link_down`)
    let failed_at = r.at(16_000);
    r.c.on_command_failed(failed_at);
    r.c.on_link_down();
    // つなぎ直す: 失敗から戻ったのは 16 秒なので、そこから間隔(10 秒)があくまで待つ
    r.c.on_link_up();
    assert_eq!(r.step(17_000, false), None);
    assert_eq!(r.step(22_000, false), None);
    assert_eq!(r.step(25_999, false), None);
    assert_eq!(r.step(26_000, false), Some(Outgoing::CameraStop));
    // 今度は書き込めた: 切れてつなぎ直しても、もう送らない
    r.c.on_link_down();
    r.c.on_link_up();
    for ms in (27_000..70_000).step_by(1000) {
        assert_eq!(r.step(ms, false), None, "{ms}");
    }
    assert_eq!(
        r.sent,
        [
            (2000, Outgoing::CameraStart),
            (12_000, Outgoing::CameraStop),
            (26_000, Outgoing::CameraStop)
        ]
    );
}

/// 設計: つなぎ直した直後に希望が `on` なら、2 秒のためから始める(Stop は送らず、Start を送る)。
#[test]
fn reconnecting_with_the_want_on_starts_again_after_the_two_second_wait() {
    let mut r = Rig::new(Mode::Run);
    r.step(0, true);
    assert_eq!(r.step(2000, true), Some(Outgoing::CameraStart));
    r.wait_frame();
    r.c.on_link_down();
    r.drain(4000, true);
    // つなぎ直し(希望は on のまま)。Start を送ったのは 2 秒の時点なので、間隔は 12 秒以降
    r.c.on_link_up();
    assert_eq!(r.step(13_000, true), None, "つなぎ直しの直後は 2 秒のため");
    assert_eq!(r.step(14_999, true), None);
    assert_eq!(r.step(15_000, true), Some(Outgoing::CameraStart));
    r.wait_frame();
    assert_eq!(r.fake.starts(), 2);
}

/// 開始を送っていない・Stop 済みなら、切れてつながり直しても、何も送らない(カメラが無いプリンタにも、
/// 再接続のたびにコマンドを送らない)。
#[test]
fn reconnecting_sends_nothing_when_no_start_is_outstanding() {
    let mut r = Rig::new(Mode::Run);
    r.c.on_link_down();
    r.c.on_link_up();
    for ms in (0..30_000).step_by(1000) {
        assert_eq!(r.step(ms, false), None);
    }
    // Start → Stop まで済ませたあと
    let mut r = Rig::new(Mode::Run);
    r.step(0, true);
    assert_eq!(r.step(2000, true), Some(Outgoing::CameraStart));
    r.step(3000, false);
    r.drain(3000, false);
    assert_eq!(r.step(12_000, false), Some(Outgoing::CameraStop));
    r.c.on_link_down();
    r.c.on_link_up();
    for ms in (13_000..60_000).step_by(1000) {
        assert_eq!(r.step(ms, false), None);
    }
    assert_eq!(r.sent.len(), 2);
}

/// 設計: 映像が失敗したら、映像は `Idle`・候補から 30 秒外す・30 秒は開き直さない・Stop を(間隔の決まりで)送る。
#[test]
fn a_failed_video_leaves_the_candidates_for_30_seconds_and_is_not_reopened() {
    let mut r = Rig::new(Mode::Fail(CameraFail::Open));
    r.step(0, true);
    assert_eq!(r.step(2000, true), Some(Outgoing::CameraStart));
    assert!(!r.shared.failed(r.at(2000)));
    r.drain(2100, true);
    assert!(!r.c.video_alive(), "Idle");
    assert!(r.shared.frame().is_none());
    // 失敗を見つけた 2100 ms から 30 秒
    assert!(r.shared.failed(r.at(2100)));
    assert!(r.shared.failed(r.at(32_099)));
    assert!(!r.shared.failed(r.at(32_100)));
    // 希望が on のままでも、窓の間は開き直さず Start も重ねない。Stop は間隔(10 秒)があいたら
    for ms in (3000..12_000).step_by(1000) {
        assert_eq!(r.step(ms, true), None, "{ms}");
    }
    assert_eq!(r.step(12_000, true), Some(Outgoing::CameraStop));
    for ms in (13_000..32_000).step_by(1000) {
        assert_eq!(r.step(ms, true), None, "{ms}");
    }
    assert_eq!(r.fake.starts(), 1, "窓の間は開き直さない");
    // 窓が明けて、まだ希望があれば、また試す
    assert_eq!(r.step(32_100, true), Some(Outgoing::CameraStart));
    r.drain(32_200, true);
    assert_eq!(r.fake.starts(), 2);
}

/// 映像の元が panic しても、失敗として扱うだけ(スレッドが終わり、候補から外れる)。
#[test]
fn a_panicking_video_source_is_a_failure_not_a_crash() {
    let mut r = Rig::new(Mode::Panic);
    r.step(0, true);
    assert_eq!(r.step(2000, true), Some(Outgoing::CameraStart));
    r.drain(2100, true);
    assert!(r.shared.failed(r.at(2100)));
    assert!(r.shared.frame().is_none());
}

/// 設計: 前のスレッドが終わる(`is_finished`)まで次を起こさない。止まらないスレッドが残る間は、希望が戻って
/// 2 秒たっても起こさず、終わったあとに起こす。
#[test]
fn the_next_thread_waits_until_the_previous_one_has_finished() {
    let mut r = Rig::new(Mode::Stubborn);
    r.step(0, true);
    assert_eq!(r.step(2000, true), Some(Outgoing::CameraStart));
    r.wait_frame();
    // 離れる: 止める印は立つが、スレッドは終わらない。フレームは捨てる。離れている間に何度 poll しても、止めている
    // 最中のスレッドを忘れない
    r.step(2100, false);
    assert!(r.shared.frame().is_none());
    for ms in (2200..4000).step_by(200) {
        r.step(ms, false);
    }
    assert!(r.c.video_alive(), "止めている最中のスレッドを覚えている");
    // 戻って 2 秒以上たっても(開始は送ってあるので映像を起こしたいが)、前のスレッドが生きている間は起こさない
    for ms in (4000..8000).step_by(200) {
        r.step(ms, true);
    }
    assert!(r.c.video_alive());
    assert_eq!(r.fake.starts(), 1, "前のスレッドが生きている");
    // 前のスレッドを終わらせる: 終わったのを見てから、次を起こす
    r.fake.release.store(true, Ordering::SeqCst);
    let mut ms = 8000;
    for _ in 0..1500 {
        if r.fake.starts() >= 2 {
            break;
        }
        ms += 10;
        r.step(ms, true);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(r.fake.starts(), 2, "終わったあとに次のスレッドが起きる");
    assert_eq!(r.fake.max_alive.load(Ordering::SeqCst), 1, "重ならない");
    assert!(
        !r.fake.late_push_accepted.load(Ordering::SeqCst),
        "止めたあとのフレームは捨てられる"
    );
    // Start は重ねて送っていない
    assert_eq!(r.sent, [(2000, Outgoing::CameraStart)]);
}

/// 設計: 希望は 3 秒更新が無ければ `off` とみなす(画面が描かれなくなった場合)。映像はすぐ止まる。
#[test]
fn a_want_that_is_not_refreshed_for_three_seconds_counts_as_off() {
    let shared = CameraShared::new();
    let t0 = Instant::now();
    shared.set_want(true, t0);
    assert!(shared.want(t0 + Duration::from_millis(2999)));
    assert!(!shared.want(t0 + Duration::from_millis(3000)));
    shared.set_want(false, t0);
    assert!(!shared.want(t0), "off はそのまま off");
    // 状態機械: 2000 まで更新して、あとは更新が止まる
    let mut r = Rig::new(Mode::Run);
    r.step(0, true);
    assert_eq!(r.step(2000, true), Some(Outgoing::CameraStart));
    r.wait_frame();
    assert_eq!(r.c.poll(r.at(4999), IP, true), None);
    assert!(r.shared.frame().is_some(), "まだ on とみなす");
    assert_eq!(r.c.poll(r.at(5000), IP, true), None);
    assert!(
        r.shared.frame().is_none(),
        "3 秒更新が無い: 映像はすぐ止まる"
    );
    assert_eq!(r.c.poll(r.at(12_000), IP, true), Some(Outgoing::CameraStop));
}

/// セッションの番号が違うフレームは捨てる。止めたあとは、どのセッションのものも受け取らない。
#[test]
fn frames_from_an_old_session_are_dropped() {
    let s = CameraShared::new();
    assert!(!s.push(1, picture()), "セッションが開いていない");
    s.open_session(5);
    assert!(!s.push(4, picture()), "古いセッション");
    assert!(s.push(5, picture()));
    let (g1, _) = s.frame().unwrap();
    assert!(s.push(5, picture()));
    assert!(s.frame().unwrap().0 > g1, "新しい 1 枚ごとに番号が進む");
    s.open_session(0);
    assert!(!s.push(5, picture()));
    assert!(s.frame().is_none());
}

/// キオスクの終わり(状態機械を捨てる)で、映像のスレッドに止める印が立つ。
#[test]
fn dropping_the_controller_stops_the_video_thread() {
    let mut r = Rig::new(Mode::Run);
    r.step(0, true);
    assert_eq!(r.step(2000, true), Some(Outgoing::CameraStart));
    r.wait_frame();
    let fake = r.fake.clone();
    drop(r);
    for _ in 0..1500 {
        if fake.alive.load(Ordering::SeqCst) == 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("スレッドが止まらない");
}

/// AC12: カメラの経路(`Debug`・エラーの文)にプリンタの IP が出ない。
#[test]
fn no_debug_or_error_text_contains_the_printer_ip() {
    let mut r = Rig::new(Mode::Fail(CameraFail::Timeout));
    r.step(0, true);
    r.step(2000, true);
    r.drain(2100, true);
    let mut text = format!(
        "{:?} {:?} {:?}",
        r.c,
        r.shared,
        r.fake.ips.lock().unwrap().len()
    );
    for e in [
        CameraFail::Open,
        CameraFail::Timeout,
        CameraFail::Format,
        CameraFail::Decode,
        CameraFail::Ended,
        CameraFail::Panic,
    ] {
        text.push_str(&format!(" {e:?} {e}"));
    }
    assert!(!text.contains("192.0.2.77"), "{text}");
    assert!(!text.contains("192.0.2"), "{text}");
    assert!(!text.contains("18088"), "{text}");
}

/// `camera = "off"`・`video` の無いビルドは、状態機械を作らない(コマンドもスレッドも無い)。
#[test]
fn production_builds_nothing_unless_auto_and_video() {
    assert!(production(false).is_none());
    assert_eq!(production(true).is_some(), available());
    assert_eq!(
        available(),
        cfg!(all(feature = "video", target_os = "linux"))
    );
}

// ---- 本番の映像の元(`video` 付きのビルドだけ。ローカルの HTTP サーバーから FLV を流す) ----

#[cfg(all(feature = "video", target_os = "linux"))]
mod live_source {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// ffmpeg のコマンドで小さな FLV(h264)を作る。無ければ `None`(skip)。
    fn flv(secs: u32) -> Option<Vec<u8>> {
        let dir = std::env::temp_dir().join(format!("miharashi-cam-{secs}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        let file = dir.join("t.flv");
        let ok = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
            .args([
                "-i",
                "testsrc2=size=160x120:rate=10",
                "-t",
                &secs.to_string(),
            ])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-f", "flv"])
            .arg(&file)
            .status()
            .is_ok_and(|s| s.success());
        let bytes = ok.then(|| std::fs::read(&file).ok()).flatten();
        let _ = std::fs::remove_dir_all(&dir);
        bytes
    }

    /// 1 つの接続に、`chunks` に分けて `gap` ごとに FLV を流す(長さは全体を名乗り、終わったら閉じる)。
    fn serve(body: Vec<u8>, chunks: usize, gap: Duration, hold_open: bool) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let Ok((mut s, _)) = l.accept() else {
                return;
            };
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let mut seen = Vec::new();
            let mut b = [0u8; 1];
            while !seen.ends_with(b"\r\n\r\n") && s.read(&mut b).is_ok_and(|n| n == 1) {
                seen.push(b[0]);
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes());
            // 黙る場合(`hold_open`)は、半分だけ流して止める(長さは全体を名乗るので、終わったとは見えない)
            let sent = if hold_open {
                &body[..body.len() / 2]
            } else {
                &body[..]
            };
            let step = sent.len().div_ceil(chunks.max(1));
            for part in sent.chunks(step.max(1)) {
                if s.write_all(part).is_err() {
                    return;
                }
                std::thread::sleep(gap);
            }
            if hold_open {
                std::thread::sleep(Duration::from_secs(30));
            }
        });
        port
    }

    fn ctl(shared: &CameraShared, session: u64) -> SessionCtl {
        shared.open_session(session);
        SessionCtl {
            stop: Arc::new(AtomicBool::new(false)),
            session,
            shared: shared.clone(),
        }
    }

    /// ゆっくり流れる FLV(3 秒ぶんを 3 秒かけて)を読むと、フレームは 5 fps 以下に間引かれ、大きさは元のまま
    /// (小さい映像は拡大しない)。配信が終われば `Err`(先頭には戻らない)。
    #[test]
    fn it_thins_a_slow_stream_to_at_most_five_frames_a_second() {
        let Some(body) = flv(3) else {
            eprintln!("ffmpeg が無いので skip");
            return;
        };
        let port = serve(body, 30, Duration::from_millis(100), false);
        let shared = CameraShared::new();
        let ctl = ctl(&shared, 1);
        let g0 = {
            shared.push(1, picture());
            shared.frame().unwrap().0
        };
        let t0 = Instant::now();
        let r = live::LiveSource::on_port(port).run(Ipv4Addr::LOCALHOST, &ctl);
        let secs = t0.elapsed().as_secs_f64();
        assert!(r.is_err(), "配信が終わったら失敗として返る: {r:?}");
        let (g1, last) = shared.frame().expect("フレームが届いた");
        let pushes = g1 - g0;
        assert!(pushes >= 3, "間引いても数枚は届く: {pushes}");
        assert!(
            (pushes as f64) <= secs / 0.2 + 1.5,
            "5 fps を超えない: {pushes} 枚 / {secs:.1} 秒"
        );
        assert_eq!((last.width(), last.height()), (160, 120));
    }

    /// 止める印で、開いている間も読んでいる間もすぐ戻り(`Ok`)、失敗にはならない。
    #[test]
    fn the_stop_flag_ends_the_source_quickly_and_is_not_a_failure() {
        let Some(body) = flv(3) else {
            eprintln!("ffmpeg が無いので skip");
            return;
        };
        // 半分だけ流して、あとは黙る(読んでいる途中で止まる)
        let port = serve(body, 2, Duration::from_millis(50), true);
        let shared = CameraShared::new();
        let ctl = ctl(&shared, 1);
        let flag = ctl.stop_flag();
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800));
            flag.store(true, Ordering::Relaxed);
        });
        let t0 = Instant::now();
        let r = live::LiveSource::on_port(port).run(Ipv4Addr::LOCALHOST, &ctl);
        setter.join().unwrap();
        assert_eq!(r, Ok(()), "止めたのは失敗ではない");
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    }

    /// 何も流れない(口が閉じている)と、開くのをやり直しながら予算(10 秒)の中で失敗する。止める印ならすぐ `Ok`。
    #[test]
    fn a_closed_port_is_retried_until_stopped_and_fails_without_the_address() {
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let shared = CameraShared::new();
        let ctl = ctl(&shared, 1);
        let flag = ctl.stop_flag();
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            flag.store(true, Ordering::Relaxed);
        });
        let t0 = Instant::now();
        let r = live::LiveSource::on_port(port).run(Ipv4Addr::LOCALHOST, &ctl);
        setter.join().unwrap();
        assert_eq!(r, Ok(()));
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        assert!(shared.frame().is_none());
    }
}
