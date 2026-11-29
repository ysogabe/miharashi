//! 生の配信(3D プリンタのカメラ: `http://<IP>:18088/flv`)を CPU でデコードして RGBA にする(Issue #105 T7)。
//!
//! `CpuDecoder`(ファイル用。先頭に戻る・止められない・寸法の上限が無い)とは別に、**信頼しない相手の長い配信**
//! を安全に読むための形にしてある(docs/printer/design.md「カメラ」)。
//! - 宛先は `(Ipv4Addr, port)` だけを受け、URL は中で `http://<IP>:<port>/flv` に組む(呼び出し側が URL を作らない)
//! - 入力の形式は `flv` に固定し、`protocol_whitelist=http,tcp`・`format_whitelist=flv` を `AVFormatContext` の
//!   欄に直接入れる。`max_redirects=0`(リダイレクトを追わない)・`http_proxy=""`(環境変数のプロキシを使わない)・
//!   `rw_timeout`。`avformat_open_input` に渡した辞書に**使われなかったものが残れば開かない**
//! - デコーダは `h264` を名前で選ぶ。`max_pixels` を `find_stream_info` の各ストリームの辞書と `avcodec_open2` の
//!   辞書の両方に渡す。映像以外のストリームは `discard = AVDISCARD_ALL`
//! - 中断のコールバックが、止める印と期限(`open` + `find_stream_info` は合わせて `open_timeout`、フレームは
//!   `frame_timeout`)の両方を見る。コールバックの中は atomic と時刻の比較だけ(panic すると abort になる)
//! - 最後まで来たら先頭に戻らず `Ended` で終わる
//! - エラーは種類だけ(`LiveError`)。URL・IP を含めない。ffmpeg のログも `silence_logs` で捨てる
use crate::{Rgba, frame_to_rgba, libc_eagain};
use ffmpeg_sys_next as ff;
use std::ffi::{CStr, CString, c_int, c_void};
use std::net::Ipv4Addr;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

/// 失敗の種類(エラー文は固定の文で、URL・IP・ffmpeg のメッセージを含めない)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveError {
    /// つながらない・応答の形が違う・リダイレクトなど、開けなかった
    Open,
    /// 期限内に開けなかった・フレームが来なかった
    Timeout,
    /// 止める印が立った
    Stopped,
    /// 使われなかったオプションが残った(版の違い・綴りの誤りで、制限が効かない恐れがある)
    Options,
    /// 映像のストリームが無い・寸法が分からない
    NoVideo,
    /// h264 ではない・画素形式が違う・デコーダを用意できない
    Codec,
    /// 寸法が `max_pixels` を超える
    TooLarge,
    /// デコードの失敗
    Decode,
    /// 読み取りの失敗(切断など)
    Read,
    /// 配信が最後まで来て終わった(先頭には戻らない)
    Ended,
}

impl LiveError {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Timeout => "timeout",
            Self::Stopped => "stopped",
            Self::Options => "options",
            Self::NoVideo => "no_video",
            Self::Codec => "codec",
            Self::TooLarge => "too_large",
            Self::Decode => "decode",
            Self::Read => "read",
            Self::Ended => "ended",
        }
    }
}

impl std::fmt::Display for LiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `LiveDecoder::open` の設定。
#[derive(Debug, Clone)]
pub struct LiveOptions {
    /// 許す画素数(幅 × 高さ)。超える配信は開かない・途中で超えたら止める
    pub max_pixels: u32,
    /// `open` と `find_stream_info` を合わせた期限
    pub open_timeout: Duration,
    /// フレームが 1 枚も来ない期限(`next_frame` ごと)
    pub frame_timeout: Duration,
    /// 1 回の読み書きの期限(`rw_timeout`)
    pub rw_timeout: Duration,
    /// 探査の上限(バイト)
    pub probesize: i64,
    /// 探査の長さの上限(マイクロ秒)
    pub analyzeduration: i64,
}

impl Default for LiveOptions {
    /// 設計書の数: 1920×1080 まで・open と find_stream_info で 10 秒・フレームは 5 秒・rw 5 秒。
    fn default() -> Self {
        Self {
            max_pixels: 1920 * 1080,
            open_timeout: Duration::from_secs(10),
            frame_timeout: Duration::from_secs(5),
            rw_timeout: Duration::from_secs(5),
            // 寸法・画素形式は先頭のパケットの設定(extradata)で分かるので、長く探査しない(探査の間は映像が出ない)
            probesize: 1024 * 1024,
            analyzeduration: 1_000_000,
        }
    }
}

/// 中断のコールバックに渡す共有値。**コールバックは atomic と時刻の比較だけ**(`extern "C"` の中の panic は abort)。
struct Interrupt {
    stop: Arc<AtomicBool>,
    base: Instant,
    /// `base` からのミリ秒。これを過ぎたら中断する
    deadline_ms: AtomicU64,
}

impl Interrupt {
    fn new(stop: Arc<AtomicBool>) -> Self {
        Self {
            stop,
            base: Instant::now(),
            deadline_ms: AtomicU64::new(u64::MAX),
        }
    }

    /// いまから `d` 後を期限にする。
    fn set_in(&self, d: Duration) {
        let ms = self
            .base
            .elapsed()
            .as_millis()
            .saturating_add(d.as_millis());
        self.deadline_ms
            .store(u64::try_from(ms).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    fn expired(&self) -> bool {
        u64::try_from(self.base.elapsed().as_millis()).unwrap_or(u64::MAX)
            >= self.deadline_ms.load(Ordering::Relaxed)
    }
}

extern "C" fn interrupt_cb(opaque: *mut c_void) -> c_int {
    // SAFETY: opaque は `LiveDecoder` が `Arc` で最後まで持つ `Interrupt`(ffmpeg が使い終わるまで生きている)
    let i = unsafe { &*(opaque as *const Interrupt) };
    c_int::from(i.stop.load(Ordering::Relaxed) || i.expired())
}

/// ffmpeg のログを全部捨てる(プロセス全体に効く)。カメラの URL の IP が journal に出ないようにする。
/// ログを戻す手段は作らない。何度呼んでもよい(`LiveDecoder::open` も呼ぶ)。だいだいの動画のログも出なくなる。
pub fn silence_logs() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: コールバックは何もしない。ログのレベルは文字列を触らず、整数を入れるだけ
        unsafe {
            #[cfg(target_arch = "x86_64")]
            ff::av_log_set_callback(Some(discard_log));
            ff::av_log_set_level(ff::AV_LOG_QUIET);
        }
    });
}

#[cfg(target_arch = "x86_64")]
unsafe extern "C" fn discard_log(
    _: *mut c_void,
    _: c_int,
    _: *const std::ffi::c_char,
    _: *mut ff::__va_list_tag,
) {
}

/// `src`(幅, 高さ)を縦横比を保って `max` に収める大きさ。収まっていればそのまま。どちらも 1 以上。
pub fn fit_within(src: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let (sw, sh) = (src.0.max(1), src.1.max(1));
    let (mw, mh) = (max.0.max(1), max.1.max(1));
    if sw <= mw && sh <= mh {
        return (sw, sh);
    }
    let s = (mw as f64 / sw as f64).min(mh as f64 / sh as f64);
    (
        ((sw as f64 * s).round() as u32).clamp(1, mw),
        ((sh as f64 * s).round() as u32).clamp(1, mh),
    )
}

/// 生の配信を CPU でデコードする。
pub struct LiveDecoder {
    fmt: *mut ff::AVFormatContext,
    codec: *mut ff::AVCodecContext,
    pkt: *mut ff::AVPacket,
    frame: *mut ff::AVFrame,
    stream: i32,
    draining: bool,
    /// 吐き出し終わったあとの失敗の種類(`Ended` か、読み取りの失敗の `Read`)
    end: LiveError,
    /// まだ 1 枚もデコードしていない
    empty: bool,
    max_pixels: u32,
    frame_timeout: Duration,
    stop: Arc<AtomicBool>,
    /// コールバックの共有値。`fmt` を閉じるまで生きている(宣言順で `fmt` より後に落ちる)
    intr: Arc<Interrupt>,
    pub width: u32,
    pub height: u32,
}

// SAFETY: ffmpeg のコンテキストは持ち主(この構造体)だけが触る。スレッドをまたいで動かしてよい(同時には使わない)
unsafe impl Send for LiveDecoder {}

impl LiveDecoder {
    /// `http://<ip>:<port>/flv` を開く。`stop` が立つと、開いている間も読んでいる間もすぐ戻る。
    pub fn open(
        ip: Ipv4Addr,
        port: u16,
        stop: Arc<AtomicBool>,
        opts: &LiveOptions,
    ) -> Result<Self, LiveError> {
        Self::open_with(ip, port, stop, opts, &[])
    }

    /// `open` の本体。`extra` は追加のオプション(試験が「知らないオプションで開かない」を確かめるために使う)。
    pub(crate) fn open_with(
        ip: Ipv4Addr,
        port: u16,
        stop: Arc<AtomicBool>,
        opts: &LiveOptions,
        extra: &[(&str, &str)],
    ) -> Result<Self, LiveError> {
        silence_logs();
        let url = CString::new(format!("http://{ip}:{port}/flv")).map_err(|_| LiveError::Open)?;
        let intr = Arc::new(Interrupt::new(stop.clone()));
        intr.set_in(opts.open_timeout);
        let mut d = Self {
            fmt: ptr::null_mut(),
            codec: ptr::null_mut(),
            pkt: ptr::null_mut(),
            frame: ptr::null_mut(),
            stream: -1,
            draining: false,
            end: LiveError::Ended,
            empty: true,
            max_pixels: opts.max_pixels,
            frame_timeout: opts.frame_timeout,
            stop,
            intr,
            width: 0,
            height: 0,
        };
        // 途中で失敗しても Drop が後片付けする(`avformat_open_input` の失敗は、渡したコンテキストを自分で解放する)
        unsafe {
            d.open_input(&url, opts, extra)?;
            d.open_decoder(opts)?;
        }
        Ok(d)
    }

    /// 失敗の種類を決める(止める印・期限を先に見る)。
    fn classify(&self, code: i32, fallback: LiveError) -> LiveError {
        if self.stop.load(Ordering::Relaxed) {
            LiveError::Stopped
        } else if code == ff::AVERROR_EXIT || self.intr.expired() || code == ff::AVERROR(110) {
            // 110 = ETIMEDOUT(`rw_timeout` が切れた)
            LiveError::Timeout
        } else {
            fallback
        }
    }

    /// # Safety
    /// `self` の ffmpeg のポインタが、ここまでの手順で作ったものだけであること。
    unsafe fn open_input(
        &mut self,
        url: &CStr,
        opts: &LiveOptions,
        extra: &[(&str, &str)],
    ) -> Result<(), LiveError> {
        unsafe {
            let mut fmt = ff::avformat_alloc_context();
            if fmt.is_null() {
                return Err(LiveError::Open);
            }
            (*fmt).interrupt_callback = ff::AVIOInterruptCB {
                callback: Some(interrupt_cb),
                opaque: Arc::as_ptr(&self.intr) as *mut c_void,
            };
            // ホワイトリストなどは、ffmpeg が管理する欄に `av_opt_set` で入れる(Rust の文字列を直接入れない)
            let set = |name: &CStr, val: &CStr| {
                ff::av_opt_set(fmt as *mut c_void, name.as_ptr(), val.as_ptr(), 0)
            };
            let set_int = |name: &CStr, val: i64| {
                ff::av_opt_set_int(fmt as *mut c_void, name.as_ptr(), val, 0)
            };
            if set(c"protocol_whitelist", c"http,tcp") < 0
                || set(c"format_whitelist", c"flv") < 0
                || set_int(c"probesize", opts.probesize) < 0
                || set_int(c"analyzeduration", opts.analyzeduration) < 0
            {
                ff::avformat_free_context(fmt);
                return Err(LiveError::Options);
            }
            let iformat = ff::av_find_input_format(c"flv".as_ptr());
            if iformat.is_null() {
                ff::avformat_free_context(fmt);
                return Err(LiveError::Open);
            }
            let mut dict: *mut ff::AVDictionary = ptr::null_mut();
            let rw_us = opts.rw_timeout.as_micros().to_string();
            let mut pairs: Vec<(&str, &str)> = vec![
                ("max_redirects", "0"),
                ("http_proxy", ""),
                ("rw_timeout", rw_us.as_str()),
            ];
            pairs.extend_from_slice(extra);
            for (k, v) in pairs {
                let (Ok(k), Ok(v)) = (CString::new(k), CString::new(v)) else {
                    ff::av_dict_free(&mut dict);
                    ff::avformat_free_context(fmt);
                    return Err(LiveError::Options);
                };
                if ff::av_dict_set(&mut dict, k.as_ptr(), v.as_ptr(), 0) < 0 {
                    ff::av_dict_free(&mut dict);
                    ff::avformat_free_context(fmt);
                    return Err(LiveError::Options);
                }
            }
            let r = ff::avformat_open_input(&mut fmt, url.as_ptr(), iformat, &mut dict);
            // 使われたオプションは取り除かれる。残っていれば、制限が効いていないかもしれない
            let leftover = ff::av_dict_count(dict);
            ff::av_dict_free(&mut dict);
            if r < 0 {
                // fmt は解放されて null になっている
                return Err(self.classify(r, LiveError::Open));
            }
            self.fmt = fmt;
            if leftover > 0 {
                return Err(LiveError::Options);
            }
            // 各ストリームの辞書(`max_pixels`)。FLV はストリームを後から作ることがあり、そのときは 0 本で
            // 渡せない(寸法はあとの codecpar と各フレームの検査で守る)
            let n = (*self.fmt).nb_streams as usize;
            let mut dicts: Vec<*mut ff::AVDictionary> = vec![ptr::null_mut(); n];
            let mp = CString::new(opts.max_pixels.to_string()).map_err(|_| LiveError::Options)?;
            for d in &mut dicts {
                ff::av_dict_set(d, c"max_pixels".as_ptr(), mp.as_ptr(), 0);
            }
            let r = ff::avformat_find_stream_info(
                self.fmt,
                if n == 0 {
                    ptr::null_mut()
                } else {
                    dicts.as_mut_ptr()
                },
            );
            for d in &mut dicts {
                ff::av_dict_free(d);
            }
            if r < 0 {
                return Err(self.classify(r, LiveError::NoVideo));
            }
            Ok(())
        }
    }

    /// # Safety
    /// `open_input` が成功したあとにだけ呼ぶ。
    unsafe fn open_decoder(&mut self, opts: &LiveOptions) -> Result<(), LiveError> {
        unsafe {
            // h264 の映像を 1 本だけ選び、ほかは全部読み捨てる
            let mut video = None;
            let mut other_video = false;
            for i in 0..(*self.fmt).nb_streams as usize {
                let st = *(*self.fmt).streams.add(i);
                let par = (*st).codecpar;
                let is_video = (*par).codec_type == ff::AVMediaType::AVMEDIA_TYPE_VIDEO;
                if is_video && video.is_none() && (*par).codec_id == ff::AVCodecID::AV_CODEC_ID_H264
                {
                    video = Some(i);
                } else {
                    (*st).discard = ff::AVDiscard::AVDISCARD_ALL;
                    other_video |= is_video;
                }
            }
            let Some(i) = video else {
                return Err(if other_video {
                    LiveError::Codec
                } else {
                    LiveError::NoVideo
                });
            };
            self.stream = i as i32;
            let st = *(*self.fmt).streams.add(i);
            let par = (*st).codecpar;
            let (w, h) = ((*par).width, (*par).height);
            if w <= 0 || h <= 0 {
                return Err(LiveError::NoVideo);
            }
            if (w as u64) * (h as u64) > u64::from(self.max_pixels) {
                return Err(LiveError::TooLarge);
            }
            let dec = ff::avcodec_find_decoder_by_name(c"h264".as_ptr());
            if dec.is_null() {
                return Err(LiveError::Codec);
            }
            self.codec = ff::avcodec_alloc_context3(dec);
            if self.codec.is_null() {
                return Err(LiveError::Codec);
            }
            if ff::avcodec_parameters_to_context(self.codec, par) < 0 {
                return Err(LiveError::Codec);
            }
            // 1 スレッド・低遅延: 専用スレッドの中で順に読む(CPU を散らさない)
            (*self.codec).thread_count = 1;
            (*self.codec).flags |= ff::AV_CODEC_FLAG_LOW_DELAY as i32;
            let mut cdict: *mut ff::AVDictionary = ptr::null_mut();
            let mp = CString::new(opts.max_pixels.to_string()).map_err(|_| LiveError::Options)?;
            ff::av_dict_set(&mut cdict, c"max_pixels".as_ptr(), mp.as_ptr(), 0);
            let r = ff::avcodec_open2(self.codec, dec, &mut cdict);
            let leftover = ff::av_dict_count(cdict);
            ff::av_dict_free(&mut cdict);
            if r < 0 {
                return Err(LiveError::Codec);
            }
            if leftover > 0 {
                return Err(LiveError::Options);
            }
            self.pkt = ff::av_packet_alloc();
            self.frame = ff::av_frame_alloc();
            if self.pkt.is_null() || self.frame.is_null() {
                return Err(LiveError::Codec);
            }
            self.width = w as u32;
            self.height = h as u32;
            Ok(())
        }
    }

    /// 次の 1 枚をデコードする(画素への変換はしない)。`frame_timeout` 内に来なければ `Timeout`、止める印が立てば
    /// `Stopped`、最後まで来たら先頭に戻らず `Ended`。
    pub fn next_frame(&mut self) -> Result<(), LiveError> {
        self.intr.set_in(self.frame_timeout);
        // SAFETY: open が成功したあとの有効なポインタ。ここでだけ触る
        unsafe {
            ff::av_frame_unref(self.frame);
            loop {
                let r = ff::avcodec_receive_frame(self.codec, self.frame);
                if r == 0 {
                    return self.check_frame();
                }
                if r == ff::AVERROR_EOF {
                    return Err(self.end);
                }
                if r != ff::AVERROR(libc_eagain()) {
                    // 途中で止まって読み取りが中断されたときの、切れた断片のデコード失敗は、期限・止める印として扱う
                    return Err(self.classify(r, LiveError::Decode));
                }
                if self.draining {
                    return Err(self.end);
                }
                let r = ff::av_read_frame(self.fmt, self.pkt);
                if r == ff::AVERROR_EOF {
                    // 最後まで来た。残りを吐き出させて、先頭には戻らない
                    ff::avcodec_send_packet(self.codec, ptr::null());
                    self.draining = true;
                    self.end = LiveError::Ended;
                    continue;
                }
                if r < 0 {
                    // 止める印・期限は、すぐ失敗にする。それ以外(切断で途中の読み取りが切れたなど)は、デコーダに残った
                    // ぶんを吐き出させてから終わる(最後の数枚を落とさない)
                    let kind = self.classify(r, LiveError::Read);
                    if matches!(kind, LiveError::Stopped | LiveError::Timeout) {
                        return Err(kind);
                    }
                    ff::avcodec_send_packet(self.codec, ptr::null());
                    self.draining = true;
                    self.end = kind;
                    continue;
                }
                if (*self.pkt).stream_index == self.stream {
                    let s = ff::avcodec_send_packet(self.codec, self.pkt);
                    if s < 0 && s != ff::AVERROR(libc_eagain()) {
                        ff::av_packet_unref(self.pkt);
                        return Err(self.classify(s, LiveError::Decode));
                    }
                }
                ff::av_packet_unref(self.pkt);
            }
        }
    }

    /// デコードした 1 枚が、YUV420P で、寸法の上限の内側か。
    ///
    /// # Safety
    /// `receive_frame` が成功した直後に呼ぶ。
    unsafe fn check_frame(&mut self) -> Result<(), LiveError> {
        unsafe {
            let f = &*self.frame;
            if f.format != ff::AVPixelFormat::AV_PIX_FMT_YUV420P as i32
                && f.format != ff::AVPixelFormat::AV_PIX_FMT_YUVJ420P as i32
            {
                return Err(LiveError::Codec);
            }
            if f.width <= 0
                || f.height <= 0
                || (f.width as u64) * (f.height as u64) > u64::from(self.max_pixels)
            {
                return Err(LiveError::TooLarge);
            }
            self.width = f.width as u32;
            self.height = f.height as u32;
        }
        self.empty = false;
        Ok(())
    }

    /// 直近に `next_frame` した 1 枚を `out`(幅, 高さ)の RGBA にする(大きさが違えば双線形で拡大縮小する)。
    pub fn rgba(&self, out: (u32, u32)) -> Result<Rgba, LiveError> {
        if self.empty {
            return Err(LiveError::Decode);
        }
        // SAFETY: next_frame が成功した frame は YUV420P で、data / linesize が有効
        unsafe { frame_to_rgba(&*self.frame, out) }.map_err(|_| LiveError::Decode)
    }
}

impl Drop for LiveDecoder {
    fn drop(&mut self) {
        // SAFETY: どれも ffmpeg で確保し、ここでだけ解放する(null でもよい関数だけを使う)。
        // 閉じている間も中断のコールバックが呼ばれうるので、`intr`(後から落ちる)は生きている
        unsafe {
            ff::av_frame_free(&mut self.frame);
            ff::av_packet_free(&mut self.pkt);
            ff::avcodec_free_context(&mut self.codec);
            ff::avformat_close_input(&mut self.fmt);
        }
    }
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
