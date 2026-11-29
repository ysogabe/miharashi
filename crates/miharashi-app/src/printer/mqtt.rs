//! 最小の MQTT 3.1.1(QoS 0 だけ)と、プリンタへの TLS の設定。
//!
//! 使う範囲を絞った自前の実装(rumqttc は tokio を連れてくるので使わない)。
//! - 符号化: CONNECT / SUBSCRIBE(パケット ID 1・QoS 0)/ PUBLISH(QoS 0)/ PINGREQ / DISCONNECT
//! - 受信: `Framer` が受けたバイトを溜めて 1 パケットずつ取り出す(途中で切れても、1 バイトずつでも同じ)。
//!   パケットは 256 KiB まで。残りの長さが上限を超えると、ヘッダが読めた時点で拒否する。溜める量は、足す分を
//!   含めて 1 パケット分(上限 + ヘッダ)を超えない(`push` は入る分だけ受け取り、取り出してから続きを入れる)。
//! - `Packet`・`Incoming`・`Framer` の `Debug` は種類と長さだけを出す(トピックの deviceId や本文を出さない)。
//! - 送れるもの: `Outgoing`(問い合わせ 4 種とカメラの開始・停止)だけ。トピックは `encode_outgoing` だけが
//!   組み立て、生の publish はこのモジュールの外から呼べない。`modelId`・`deviceId` はトピックに入れる前に
//!   文字を検査する(`/`・`+`・`#` を入れさせない)。
//! - TLS: 証明書は検証しない(自己署名)verifier をこのモジュールの中に閉じ込める。TLS のハンドシェイクの
//!   署名は検証する(相手が鍵を持っていることの確認にしかならない)。

use super::LinkError;
use super::handshake::{is_device_id, is_model_id};
use serde_json::json;
use std::sync::Arc;

/// パケット 1 つ(残りの長さ)の上限。
pub const MAX_PACKET_BYTES: usize = 256 * 1024;
/// 残りの長さの符号化は最大 4 バイト。固定ヘッダは最大 1 + 4 バイト。
const MAX_HEADER_BYTES: usize = 5;
/// 残りの長さの最大値(MQTT の規格: 4 バイトで表せる値)。
const MAX_REMAINING_LENGTH: usize = 268_435_455;
/// SUBSCRIBE のパケット ID(1 つしか購読しない)。
pub const SUBSCRIBE_PACKET_ID: u16 = 1;

const TOPIC_PREFIX: &str = "anycubic/anycubicCloud/v1";

// ---- 符号化 ----

/// 残りの長さを MQTT の可変長で書く。268,435,455 を超えたらエラー。
pub fn encode_remaining_length(n: usize, out: &mut Vec<u8>) -> Result<(), LinkError> {
    if n > MAX_REMAINING_LENGTH {
        return Err(LinkError::Mqtt);
    }
    let mut n = n;
    loop {
        let mut b = (n % 128) as u8;
        n /= 128;
        if n > 0 {
            b |= 0x80;
        }
        out.push(b);
        if n == 0 {
            return Ok(());
        }
    }
}

/// 残りの長さを読む。戻りは `(値, 使ったバイト数)`。バイトが足りなければ `None`。
/// 4 バイト目にまだ続きがある(5 バイト以上になる)ものは不正。
pub fn decode_remaining_length(bytes: &[u8]) -> Result<Option<(usize, usize)>, LinkError> {
    let mut value = 0usize;
    let mut mul = 1usize;
    for i in 0..4 {
        let Some(&b) = bytes.get(i) else {
            return Ok(None);
        };
        value += usize::from(b & 0x7f) * mul;
        if b & 0x80 == 0 {
            return Ok(Some((value, i + 1)));
        }
        mul *= 128;
    }
    Err(LinkError::Mqtt)
}

fn put_str(s: &str, out: &mut Vec<u8>) -> Result<(), LinkError> {
    let len = u16::try_from(s.len()).map_err(|_| LinkError::Mqtt)?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn packet(first: u8, body: &[u8]) -> Result<Vec<u8>, LinkError> {
    let mut p = Vec::with_capacity(body.len() + MAX_HEADER_BYTES);
    p.push(first);
    encode_remaining_length(body.len(), &mut p)?;
    p.extend_from_slice(body);
    Ok(p)
}

/// CONNECT(3.1.1、clean session、ユーザー名とパスワードあり)。
pub fn connect(
    client_id: &str,
    username: &str,
    password: &str,
    keepalive_secs: u16,
) -> Result<Vec<u8>, LinkError> {
    let mut b = Vec::new();
    put_str("MQTT", &mut b)?;
    b.push(4); // プロトコルレベル 3.1.1
    b.push(0xC2); // ユーザー名 + パスワード + clean session
    b.extend_from_slice(&keepalive_secs.to_be_bytes());
    put_str(client_id, &mut b)?;
    put_str(username, &mut b)?;
    put_str(password, &mut b)?;
    packet(0x10, &b)
}

/// SUBSCRIBE(パケット ID 1、QoS 0、フィルタ 1 つ)。
pub fn subscribe(filter: &str) -> Result<Vec<u8>, LinkError> {
    let mut b = Vec::new();
    b.extend_from_slice(&SUBSCRIBE_PACKET_ID.to_be_bytes());
    put_str(filter, &mut b)?;
    b.push(0); // 要求する QoS 0
    packet(0x82, &b)
}

pub fn pingreq() -> Vec<u8> {
    vec![0xC0, 0x00]
}

pub fn disconnect() -> Vec<u8> {
    vec![0xE0, 0x00]
}

/// PUBLISH(QoS 0、retain なし)。**このモジュールの外から呼べない**(トピックは `encode_outgoing` だけが作る)。
fn publish_qos0(topic: &str, payload: &[u8]) -> Result<Vec<u8>, LinkError> {
    let mut b = Vec::new();
    put_str(topic, &mut b)?;
    b.extend_from_slice(payload);
    packet(0x30, &b)
}

// ---- 送るもの ----

/// 問い合わせの種類。プリンタの読み取りだけ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryKind {
    Info,
    Tempature,
    MultiColorBox,
    Peripherie,
}

impl QueryKind {
    /// トピックの末尾と、本文の `type`(プリンタの原文のつづり)。
    fn name(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Tempature => "tempature",
            Self::MultiColorBox => "multiColorBox",
            Self::Peripherie => "peripherie",
        }
    }

    fn action(self) -> &'static str {
        match self {
            Self::MultiColorBox => "getInfo",
            _ => "query",
        }
    }
}

/// プリンタへ送ってよいものの全部。任意の JSON や任意のトピックを送る手段は作らない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outgoing {
    Query(QueryKind),
    /// カメラの映像の開始(`type = video`、`action = startCapture`)。形は公開資料に無く実機で未確認
    #[allow(dead_code)] // カメラ(T7)が使う
    CameraStart,
    #[allow(dead_code)] // カメラ(T7)が使う
    CameraStop,
}

/// トピックに入る識別子。文字を検査済みの値だけを持つ。`Debug` は伏せる(deviceId を含むため)。
#[derive(Clone)]
pub struct TopicIds {
    model_id: String,
    device_id: String,
}

impl std::fmt::Debug for TopicIds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TopicIds").finish_non_exhaustive()
    }
}

impl TopicIds {
    /// `modelId` は数字 1〜10 桁、`deviceId` は 16 進 32 文字。それ以外(`/`・`+`・`#`・空白・NUL を含む)は拒否。
    pub fn new(model_id: &str, device_id: &str) -> Result<Self, LinkError> {
        if !is_model_id(model_id) || !is_device_id(device_id) {
            return Err(LinkError::Unsupported);
        }
        Ok(Self {
            model_id: model_id.to_string(),
            device_id: device_id.to_string(),
        })
    }

    /// 購読のフィルタ `…/printer/public/<modelId>/<deviceId>/#`。
    pub fn subscribe_filter(&self) -> String {
        format!("{}/#", self.subscribe_base())
    }

    fn subscribe_base(&self) -> String {
        format!(
            "{TOPIC_PREFIX}/printer/public/{}/{}",
            self.model_id, self.device_id
        )
    }

    /// 受けたトピックが購読の下か。`+`・`#`・NUL を含むトピックは下ではないとする。
    pub fn is_under_subscription(&self, topic: &str) -> bool {
        if topic.contains(['+', '#', '\0']) {
            return false;
        }
        let base = self.subscribe_base();
        topic
            .strip_prefix(&base)
            .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
    }

    /// 送るトピック `…/web/printer/<modelId>/<deviceId>/<kind>`。
    fn command_topic(&self, kind: &str) -> String {
        format!(
            "{TOPIC_PREFIX}/web/printer/{}/{}/{kind}",
            self.model_id, self.device_id
        )
    }
}

/// カメラのコマンドに付ける値(問い合わせには付けない)。
#[derive(Debug, Clone, Copy)]
pub struct CommandMeta<'a> {
    /// 壁時計のミリ秒
    pub timestamp_ms: u64,
    /// 16 進と `-` だけ・36 文字まで(UUID の形)
    pub msgid: &'a str,
}

fn is_msgid(s: &str) -> bool {
    (1..=36).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// `Outgoing` から PUBLISH のパケットを作る。問い合わせの本文は PoC で確かめた
/// `{"type","action","data":{}}`、カメラは設計の形(`timestamp`・`msgid` つき)。
pub fn encode_outgoing(
    out: &Outgoing,
    ids: &TopicIds,
    meta: &CommandMeta<'_>,
) -> Result<Vec<u8>, LinkError> {
    let (topic_kind, body) = match out {
        Outgoing::Query(q) => (
            q.name(),
            json!({"type": q.name(), "action": q.action(), "data": {}}),
        ),
        Outgoing::CameraStart | Outgoing::CameraStop => {
            if !is_msgid(meta.msgid) {
                return Err(LinkError::Internal);
            }
            let action = if matches!(out, Outgoing::CameraStart) {
                "startCapture"
            } else {
                "stopCapture"
            };
            (
                "video",
                json!({
                    "type": "video",
                    "action": action,
                    "timestamp": meta.timestamp_ms,
                    "msgid": meta.msgid,
                    "data": {},
                }),
            )
        }
    };
    let payload = serde_json::to_vec(&body).map_err(|_| LinkError::Internal)?;
    publish_qos0(&ids.command_topic(topic_kind), &payload)
}

// ---- 受信 ----

/// 取り出した 1 パケット。`Debug` は種類と本文の長さだけ。
#[derive(Clone, PartialEq, Eq)]
pub struct Packet {
    /// 固定ヘッダの 1 バイト目(上位 4 ビットが種類、下位 4 ビットがフラグ)
    pub first: u8,
    pub body: Vec<u8>,
}

impl std::fmt::Debug for Packet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Packet")
            .field("kind", &self.kind())
            .field("body_len", &self.body.len())
            .finish()
    }
}

impl Packet {
    pub fn kind(&self) -> u8 {
        self.first >> 4
    }
}

/// 溜めてよい量の上限: 1 パケット分(256 KiB + ヘッダ 5 バイト)。有効なパケットは、これより短い。
const FRAMER_CAPACITY: usize = MAX_PACKET_BYTES + MAX_HEADER_BYTES;

/// 受けたバイトを溜めて、1 パケットずつ取り出す。`Debug` は溜まったバイト数だけ。
#[derive(Default)]
pub struct Framer {
    buf: Vec<u8>,
}

impl std::fmt::Debug for Framer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Framer")
            .field("buffered", &self.buf.len())
            .finish()
    }
}

impl Framer {
    pub fn new() -> Self {
        Self::default()
    }

    /// 受けたバイトの先頭から、入る分だけ足す。戻りは受け取ったバイト数(`bytes` の長さより小さいことがある。
    /// 溜まる量は、足したあとも `FRAMER_CAPACITY` を超えない)。残りは `next_packet` で取り出してから、
    /// 続きを `push` する(`feed` がこの繰り返しをする)。すでに満杯(取り出さずに足し続けた)ならエラー。
    pub fn push(&mut self, bytes: &[u8]) -> Result<usize, LinkError> {
        let room = FRAMER_CAPACITY.saturating_sub(self.buf.len());
        if room == 0 && !bytes.is_empty() {
            return Err(LinkError::Mqtt);
        }
        let n = room.min(bytes.len());
        self.buf.extend_from_slice(bytes.get(..n).unwrap_or(&[]));
        Ok(n)
    }

    /// `bytes` を全部受け取り、そろったパケットを 1 つずつ `on_packet` に渡す(1 回の読み取りに上限ちょうどの
    /// パケットと次のパケットが続いていても、溜まる量は上限を超えない)。不正なヘッダ・満杯に達した時点で
    /// `Err` を返すが、それまでに取り出せた正常なパケットは渡し済み(同じ読み取りの正常分を捨てない)。
    pub fn feed(
        &mut self,
        bytes: &[u8],
        mut on_packet: impl FnMut(Packet),
    ) -> Result<(), LinkError> {
        let mut rest = bytes;
        while !rest.is_empty() {
            let n = self.push(rest)?;
            rest = rest.get(n..).unwrap_or(&[]);
            let mut taken = false;
            while let Some(p) = self.next_packet()? {
                taken = true;
                on_packet(p);
            }
            // 受け取れず、取り出せるものも無い(溜めたものが有効なパケットになりえない)
            if n == 0 && !taken {
                return Err(LinkError::Mqtt);
            }
        }
        Ok(())
    }

    /// 1 パケットそろっていれば取り出す。足りなければ `None`。
    /// 残りの長さが 256 KiB を超えるもの・長さの符号化が 5 バイト以上のもの・種類が 0 / 15 のものは
    /// ヘッダが読めた時点でエラー(本文を待たない)。
    pub fn next_packet(&mut self) -> Result<Option<Packet>, LinkError> {
        let Some(&first) = self.buf.first() else {
            return Ok(None);
        };
        if matches!(first >> 4, 0 | 15) {
            return Err(LinkError::Mqtt);
        }
        let Some((len, used)) = decode_remaining_length(self.buf.get(1..).unwrap_or(&[]))? else {
            return Ok(None);
        };
        if len > MAX_PACKET_BYTES {
            return Err(LinkError::Mqtt);
        }
        let total = 1 + used + len;
        if self.buf.len() < total {
            return Ok(None);
        }
        let body = self
            .buf
            .get(1 + used..total)
            .ok_or(LinkError::Mqtt)?
            .to_vec();
        self.buf.drain(..total);
        Ok(Some(Packet { first, body }))
    }

    /// 溜まっているバイト数(試験用)。
    #[cfg(test)]
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }
}

/// 検証を通した受信の種類。`Debug` は種類と長さだけ(トピックの deviceId や本文を出さない)。
#[derive(Clone, PartialEq, Eq)]
pub enum Incoming {
    /// 受け付けられた CONNACK
    ConnAck,
    /// 受け付けられた SUBACK(パケット ID 1・戻り値 1 つ・0x00)
    SubAck,
    PingResp,
    /// QoS 0 の PUBLISH
    Publish {
        topic: String,
        payload: Vec<u8>,
    },
    /// 使わないもの(QoS 1・2 の PUBLISH、知らない種類)
    Ignored,
}

impl std::fmt::Debug for Incoming {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConnAck => f.write_str("ConnAck"),
            Self::SubAck => f.write_str("SubAck"),
            Self::PingResp => f.write_str("PingResp"),
            Self::Publish { topic, payload } => f
                .debug_struct("Publish")
                .field("topic_len", &topic.len())
                .field("payload_len", &payload.len())
                .finish(),
            Self::Ignored => f.write_str("Ignored"),
        }
    }
}

/// パケットの意味を見て検証する。CONNACK・SUBACK は、成功と確かめられたときだけ `Ok`。
/// 断られたら `Rejected`、形が不正なら `Mqtt`。
pub fn decode_incoming(p: &Packet) -> Result<Incoming, LinkError> {
    match p.kind() {
        2 => verify_connack(p.first, &p.body).map(|()| Incoming::ConnAck),
        9 => verify_suback(p.first, &p.body).map(|()| Incoming::SubAck),
        13 => Ok(Incoming::PingResp),
        3 => decode_publish(p),
        _ => Ok(Incoming::Ignored),
    }
}

/// CONNACK: 固定ヘッダの 1 バイト目が 0x20 ちょうど(予約のフラグは 0)、本文は 2 バイト(フラグ、戻りコード)。
/// CONNECT は Clean Session なので、Session Present が 1 なら不正(`Mqtt`)。戻りコードが 0 のときだけ成功。
pub fn verify_connack(first: u8, body: &[u8]) -> Result<(), LinkError> {
    if first != 0x20 {
        return Err(LinkError::Mqtt);
    }
    match body {
        [flags, code] if flags & 0xFE == 0 && flags & 0x01 == 0 => {
            if *code == 0 {
                Ok(())
            } else {
                Err(LinkError::Rejected)
            }
        }
        _ => Err(LinkError::Mqtt),
    }
}

/// SUBACK: 固定ヘッダの 1 バイト目が 0x90 ちょうど(予約のフラグは 0)で、パケット ID が 1・戻り値が 1 つで
/// 0x00 のときだけ成功。0x80 は `Rejected`、それ以外(QoS 1・2 の許可、ID 違い、戻り値の数が違う)は `Mqtt`。
pub fn verify_suback(first: u8, body: &[u8]) -> Result<(), LinkError> {
    if first != 0x90 {
        return Err(LinkError::Mqtt);
    }
    match body {
        [hi, lo, code] if u16::from_be_bytes([*hi, *lo]) == SUBSCRIBE_PACKET_ID => match code {
            0x00 => Ok(()),
            0x80 => Err(LinkError::Rejected),
            _ => Err(LinkError::Mqtt),
        },
        _ => Err(LinkError::Mqtt),
    }
}

fn decode_publish(p: &Packet) -> Result<Incoming, LinkError> {
    let qos = (p.first >> 1) & 3;
    match qos {
        0 => {}
        1 | 2 => return Ok(Incoming::Ignored),
        _ => return Err(LinkError::Mqtt),
    }
    let len_bytes = p.body.get(..2).ok_or(LinkError::Mqtt)?;
    let topic_len = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
    let topic_bytes = p.body.get(2..2 + topic_len).ok_or(LinkError::Mqtt)?;
    let topic = std::str::from_utf8(topic_bytes)
        .map_err(|_| LinkError::Mqtt)?
        .to_string();
    let payload = p.body.get(2 + topic_len..).unwrap_or(&[]).to_vec();
    Ok(Incoming::Publish { topic, payload })
}

// ---- TLS ----

/// 証明書を検証しない verifier。プリンタの証明書は自己署名なので、証明書の連鎖は見ない。
/// ハンドシェイクの署名(`CertificateVerify`)は検証するが、それは相手がその証明書の鍵を持っていることの
/// 確認にしかならない(なりすましは防げない。設計の「脅威モデル」)。このモジュールの外には出さない。
#[derive(Debug)]
struct NoCertVerify {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for NoCertVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// プリンタの接続だけに使う `ClientConfig`。provider は ring を明示し、`install_default` は呼ばない
/// (ほかの通信に影響しない)。TLS 1.2 と 1.3 の安全な既定。
pub fn tls_client_config() -> Result<Arc<rustls::ClientConfig>, LinkError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|_| LinkError::Tls)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoCertVerify { provider }))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::client::danger::ServerCertVerifier;

    const MODEL: &str = "20024";
    const DEVICE: &str = "00112233445566778899aabbccddeeff";

    fn ids() -> TopicIds {
        TopicIds::new(MODEL, DEVICE).unwrap()
    }

    fn meta() -> CommandMeta<'static> {
        CommandMeta {
            timestamp_ms: 1_700_000_000_000,
            msgid: "00000000-0000-4000-8000-000000000001",
        }
    }

    fn rl(n: usize) -> Vec<u8> {
        let mut v = Vec::new();
        encode_remaining_length(n, &mut v).unwrap();
        v
    }

    #[test]
    fn remaining_length_boundaries() {
        assert_eq!(rl(0), [0x00]);
        assert_eq!(rl(127), [0x7F]);
        assert_eq!(rl(128), [0x80, 0x01]);
        assert_eq!(rl(16_383), [0xFF, 0x7F]);
        assert_eq!(rl(16_384), [0x80, 0x80, 0x01]);
        assert_eq!(rl(2_097_151), [0xFF, 0xFF, 0x7F]);
        assert_eq!(rl(2_097_152), [0x80, 0x80, 0x80, 0x01]);
        assert_eq!(rl(268_435_455), [0xFF, 0xFF, 0xFF, 0x7F]);
        assert_eq!(
            encode_remaining_length(268_435_456, &mut Vec::new()),
            Err(LinkError::Mqtt)
        );
        // 復号は符号化と往復し、使ったバイト数を返す
        for n in [
            0,
            1,
            127,
            128,
            16_383,
            16_384,
            2_097_151,
            2_097_152,
            268_435_455,
        ] {
            let e = rl(n);
            let mut with_tail = e.clone();
            with_tail.extend_from_slice(&[0xAA, 0xBB]);
            assert_eq!(
                decode_remaining_length(&with_tail).unwrap(),
                Some((n, e.len())),
                "{n}"
            );
        }
        // 足りない
        assert_eq!(decode_remaining_length(&[]).unwrap(), None);
        assert_eq!(decode_remaining_length(&[0x80]).unwrap(), None);
        assert_eq!(decode_remaining_length(&[0xFF, 0xFF, 0xFF]).unwrap(), None);
        // 4 バイト目に続きがある(5 バイト以上)は不正
        assert_eq!(
            decode_remaining_length(&[0x80, 0x80, 0x80, 0x80]),
            Err(LinkError::Mqtt)
        );
        assert_eq!(
            decode_remaining_length(&[0xFF, 0xFF, 0xFF, 0xFF, 0x7F]),
            Err(LinkError::Mqtt)
        );
    }

    #[test]
    fn packet_bytes() {
        // CONNECT: "MQTT" 4 0xC2 keepalive=60, "c", "u", "p"
        let c = connect("c", "u", "p", 60).unwrap();
        assert_eq!(
            c,
            [
                0x10, 0x13, 0x00, 0x04, b'M', b'Q', b'T', b'T', 0x04, 0xC2, 0x00, 0x3C, 0x00, 0x01,
                b'c', 0x00, 0x01, b'u', 0x00, 0x01, b'p'
            ]
        );
        // SUBSCRIBE: id=1, "a/#", QoS 0
        assert_eq!(
            subscribe("a/#").unwrap(),
            [0x82, 0x08, 0x00, 0x01, 0x00, 0x03, b'a', b'/', b'#', 0x00]
        );
        assert_eq!(pingreq(), [0xC0, 0x00]);
        assert_eq!(disconnect(), [0xE0, 0x00]);
        assert_eq!(
            publish_qos0("t", b"xy").unwrap(),
            [0x30, 0x05, 0x00, 0x01, b't', b'x', b'y']
        );
        // 長い本文は残りの長さが 2 バイトになる
        let long = publish_qos0("t", &[b'z'; 200]).unwrap();
        assert_eq!(&long[..3], [0x30, 0xCB, 0x01]);
        assert_eq!(long.len(), 3 + 2 + 1 + 200);
        // 文字列が 65535 バイトを超えたら作らない
        assert_eq!(
            connect(&"x".repeat(70_000), "u", "p", 60),
            Err(LinkError::Mqtt)
        );
    }

    #[test]
    fn outgoing_packets_have_the_expected_topics_and_bodies() {
        let queries = [
            (QueryKind::Info, "info", "query"),
            (QueryKind::Tempature, "tempature", "query"),
            (QueryKind::MultiColorBox, "multiColorBox", "getInfo"),
            (QueryKind::Peripherie, "peripherie", "query"),
        ];
        for (q, name, action) in queries {
            let bytes = encode_outgoing(&Outgoing::Query(q), &ids(), &meta()).unwrap();
            let (topic, payload) = split_publish(&bytes);
            assert_eq!(
                topic,
                format!("anycubic/anycubicCloud/v1/web/printer/{MODEL}/{DEVICE}/{name}")
            );
            let v: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(v, json!({"type": name, "action": action, "data": {}}));
        }
        for (o, action) in [
            (Outgoing::CameraStart, "startCapture"),
            (Outgoing::CameraStop, "stopCapture"),
        ] {
            let bytes = encode_outgoing(&o, &ids(), &meta()).unwrap();
            let (topic, payload) = split_publish(&bytes);
            assert_eq!(
                topic,
                format!("anycubic/anycubicCloud/v1/web/printer/{MODEL}/{DEVICE}/video")
            );
            let v: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(
                v,
                json!({
                    "type": "video", "action": action, "timestamp": 1_700_000_000_000u64,
                    "msgid": "00000000-0000-4000-8000-000000000001", "data": {}
                })
            );
        }
        // msgid が不正ならカメラのコマンドは作らない(問い合わせは msgid を使わない)
        let bad = CommandMeta {
            timestamp_ms: 1,
            msgid: "a/b",
        };
        assert_eq!(
            encode_outgoing(&Outgoing::CameraStart, &ids(), &bad),
            Err(LinkError::Internal)
        );
        assert!(encode_outgoing(&Outgoing::Query(QueryKind::Info), &ids(), &bad).is_ok());
    }

    /// PUBLISH(QoS 0)のバイト列からトピックと本文を取り出す(試験用の独立した読み方)。
    fn split_publish(bytes: &[u8]) -> (String, Vec<u8>) {
        assert_eq!(bytes[0], 0x30);
        let (len, used) = decode_remaining_length(&bytes[1..]).unwrap().unwrap();
        let body = &bytes[1 + used..];
        assert_eq!(body.len(), len);
        let tl = usize::from(u16::from_be_bytes([body[0], body[1]]));
        (
            String::from_utf8(body[2..2 + tl].to_vec()).unwrap(),
            body[2 + tl..].to_vec(),
        )
    }

    #[test]
    fn topic_ids_are_checked() {
        for model in ["", "1/2", "12+3", "#", "12 3", "12345678901", "abc", "1\0"] {
            assert!(TopicIds::new(model, DEVICE).is_err(), "{model:?}");
        }
        for dev in [
            "",
            "short",
            "00112233445566778899aabbccddee/f",
            "00112233445566778899aabbccddee+f",
            "00112233445566778899aabbccddee#f",
            "00112233445566778899aabbccddeeff0",
            "00112233445566778899aabbccddeegg",
            "00112233445566778899aabbccddee\0f",
        ] {
            assert!(TopicIds::new(MODEL, dev).is_err(), "{dev:?}");
        }
        // Debug に deviceId が出ない
        assert!(!format!("{:?}", ids()).contains(DEVICE));
    }

    #[test]
    fn subscription_filter_and_membership() {
        let i = ids();
        assert_eq!(
            i.subscribe_filter(),
            format!("anycubic/anycubicCloud/v1/printer/public/{MODEL}/{DEVICE}/#")
        );
        let base = format!("anycubic/anycubicCloud/v1/printer/public/{MODEL}/{DEVICE}");
        assert!(i.is_under_subscription(&format!("{base}/info/report")));
        assert!(i.is_under_subscription(&format!("{base}/x")));
        for t in [
            base.clone(),
            format!("{base}/"),
            format!("{base}x/info"),
            format!("{base}/info/+"),
            format!("{base}/#"),
            format!("{base}/in\0fo"),
            format!(
                "anycubic/anycubicCloud/v1/printer/public/{MODEL}/ffffffffffffffffffffffffffffffff/info"
            ),
            format!("anycubic/anycubicCloud/v1/printer/public/99999/{DEVICE}/info"),
            format!("other/{base}/info"),
            String::new(),
        ] {
            assert!(!i.is_under_subscription(&t), "{t:?}");
        }
    }

    fn feed_all(f: &mut Framer, bytes: &[u8], step: usize) -> Vec<Packet> {
        let mut out = Vec::new();
        for chunk in bytes.chunks(step) {
            f.feed(chunk, |p| out.push(p)).unwrap();
        }
        out
    }

    /// 取り出せたパケットと、`feed` の結果(エラーでも、それまでの正常なパケットは渡されている)。
    fn feed_collect(f: &mut Framer, bytes: &[u8]) -> (Vec<Packet>, Result<(), LinkError>) {
        let mut out = Vec::new();
        let r = f.feed(bytes, |p| out.push(p));
        (out, r)
    }

    #[test]
    fn feed_hands_over_the_good_packets_before_an_invalid_header() {
        let a = publish_qos0("topic/a", b"hello").unwrap();
        let b = pingreq();
        // 正常なパケット 2 つのあとに、不正なヘッダ(種類 15)が同じ読み取りで続く
        let mut stream = a.clone();
        stream.extend_from_slice(&b);
        stream.extend_from_slice(&[0xF0, 0x00]);
        let (got, r) = feed_collect(&mut Framer::new(), &stream);
        assert_eq!(r, Err(LinkError::Mqtt));
        assert_eq!(
            got.iter().map(|p| p.kind()).collect::<Vec<_>>(),
            [3, 12],
            "正常な 2 つは渡し済み"
        );
        // 長さの符号化が 5 バイト以上の不正も同じ
        let mut stream = a.clone();
        stream.extend_from_slice(&[0x30, 0xFF, 0xFF, 0xFF, 0xFF, 0x01]);
        let (got, r) = feed_collect(&mut Framer::new(), &stream);
        assert_eq!((got.len(), r), (1, Err(LinkError::Mqtt)));
    }

    #[test]
    fn framer_yields_the_same_packets_however_the_bytes_arrive() {
        let a = publish_qos0("topic/a", b"hello").unwrap();
        let b = pingreq();
        let c = publish_qos0("topic/b", &[b'x'; 300]).unwrap(); // 残りの長さが 2 バイト
        let d = vec![0xD0, 0x00]; // PINGRESP
        let mut stream = Vec::new();
        for p in [&a, &b, &c, &d] {
            stream.extend_from_slice(p);
        }
        let expect: Vec<Packet> = [&a, &b, &c, &d]
            .iter()
            .map(|p| {
                let (len, used) = decode_remaining_length(&p[1..]).unwrap().unwrap();
                Packet {
                    first: p[0],
                    body: p[1 + used..1 + used + len].to_vec(),
                }
            })
            .collect();
        for step in [1, 2, 3, 7, 64, stream.len()] {
            let got = feed_all(&mut Framer::new(), &stream, step);
            assert_eq!(got, expect, "step {step}");
        }
        let mut f = Framer::new();
        assert_eq!(feed_all(&mut f, &stream, 5).len(), 4);
        assert_eq!(f.buffered(), 0);
        // 途中までしか来ていなければ取り出さない
        let mut f = Framer::new();
        f.push(&c[..c.len() - 1]).unwrap();
        assert_eq!(f.next_packet().unwrap(), None);
        f.push(&c[c.len() - 1..]).unwrap();
        assert!(f.next_packet().unwrap().is_some());
    }

    #[test]
    fn framer_enforces_the_packet_limit_from_the_header() {
        // ちょうど 256 KiB は通る
        let body = vec![b'p'; MAX_PACKET_BYTES - 2 - 1];
        let ok = publish_qos0("t", &body).unwrap();
        assert_eq!(ok.len(), 1 + 3 + MAX_PACKET_BYTES);
        let got = feed_all(&mut Framer::new(), &ok, 4096);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].body.len(), MAX_PACKET_BYTES);
        // 256 KiB + 1 は、ヘッダだけで拒否する(本文を待たない)
        let mut header = vec![0x30];
        encode_remaining_length(MAX_PACKET_BYTES + 1, &mut header).unwrap();
        let mut f = Framer::new();
        f.push(&header).unwrap();
        assert_eq!(f.next_packet(), Err(LinkError::Mqtt));
        // 長さの符号化が 5 バイト以上
        let mut f = Framer::new();
        f.push(&[0x30, 0x80, 0x80, 0x80, 0x80, 0x01]).unwrap();
        assert_eq!(f.next_packet(), Err(LinkError::Mqtt));
        // 種類が 0 / 15(予約)
        for first in [0x00u8, 0xF0] {
            let mut f = Framer::new();
            f.push(&[first, 0x00]).unwrap();
            assert_eq!(f.next_packet(), Err(LinkError::Mqtt));
        }
        // 取り出さずに足し続けると、入る分だけ受け取って、満杯になったら打ち止め
        let mut f = Framer::new();
        let chunk = vec![0u8; 64 * 1024];
        let mut total = 0;
        let mut result = Ok(0);
        for _ in 0..8 {
            result = f.push(&chunk);
            match result {
                Ok(n) => total += n,
                Err(_) => break,
            }
        }
        assert_eq!(result, Err(LinkError::Mqtt));
        assert_eq!(total, FRAMER_CAPACITY);
        assert_eq!(f.buffered(), FRAMER_CAPACITY);
        // 1 回の追加が巨大でも、上限を超えて保持しない(入る分だけ受け取る)
        let mut f = Framer::new();
        assert_eq!(f.push(&vec![0u8; 1_000_000]), Ok(FRAMER_CAPACITY));
        assert_eq!(f.buffered(), FRAMER_CAPACITY);
        // 取り出してから続きを入れられる: 上限ちょうどのパケットのすぐ後に次のパケットが同じ読み取りで続く
        let mut stream = ok.clone();
        stream.extend_from_slice(&pingreq());
        let mut f = Framer::new();
        let n = f.push(&stream).unwrap();
        assert_eq!(n, FRAMER_CAPACITY); // 次のパケットの先頭 1 バイトまでが入る
        assert!(f.buffered() <= FRAMER_CAPACITY);
        let first = f.next_packet().unwrap().unwrap();
        assert_eq!(first.body.len(), MAX_PACKET_BYTES);
        assert_eq!(f.next_packet().unwrap(), None);
        assert_eq!(f.push(&stream[n..]), Ok(stream.len() - n));
        assert_eq!(f.next_packet().unwrap().map(|p| p.first), Some(0xC0));
        // `feed` は同じことを 1 回の呼び出しでする(1 回の読み取りが上限のパケット 2 つ以上でも)
        let (got, r) = feed_collect(&mut Framer::new(), &stream);
        assert_eq!(r, Ok(()));
        assert_eq!(
            got.iter().map(|p| p.first).collect::<Vec<_>>(),
            [0x30, 0xC0]
        );
        let mut two = ok.clone();
        two.extend_from_slice(&ok);
        let mut f = Framer::new();
        let (got, r) = feed_collect(&mut f, &two);
        assert_eq!((got.len(), r), (2, Ok(())));
        assert_eq!(f.buffered(), 0);
        // 上限ちょうどのあとに続くバイトが不正ならエラー
        let mut bad = ok.clone();
        bad.extend_from_slice(&[0xF0, 0x00]);
        let (got, r) = feed_collect(&mut Framer::new(), &bad);
        assert_eq!(r, Err(LinkError::Mqtt));
        // 不正に達するまでに取り出せた正常なパケットは、捨てずに渡している
        assert_eq!(got.len(), 1);
        assert_eq!(got.first().map(|p| p.body.len()), Some(MAX_PACKET_BYTES));
        // 満杯のまま(取り出していない)足そうとしたらエラー。空の追加は何も受け取らない
        let mut f = Framer::new();
        f.push(&vec![0u8; FRAMER_CAPACITY]).unwrap();
        assert_eq!(feed_collect(&mut f, &[1]), (vec![], Err(LinkError::Mqtt)));
        assert_eq!(f.push(&[]), Ok(0));
    }

    #[test]
    fn connack_and_suback_are_verified() {
        assert_eq!(verify_connack(0x20, &[0, 0]), Ok(()));
        // CONNECT は Clean Session なので、Session Present が 1 なら失敗(戻りコードが何でも)
        assert_eq!(verify_connack(0x20, &[1, 0]), Err(LinkError::Mqtt));
        assert_eq!(verify_connack(0x20, &[1, 5]), Err(LinkError::Mqtt));
        for (b, e) in [
            (&[0u8, 4][..], LinkError::Rejected), // 認証の失敗
            (&[0, 5], LinkError::Rejected),
            (&[0, 1], LinkError::Rejected),
            (&[2, 0], LinkError::Mqtt), // 予約のフラグ
            (&[0], LinkError::Mqtt),
            (&[], LinkError::Mqtt),
            (&[0, 0, 0], LinkError::Mqtt),
        ] {
            assert_eq!(verify_connack(0x20, b), Err(e), "{b:?}");
        }
        // 固定ヘッダの予約フラグは 0(0x20 ちょうど)
        for first in [0x21u8, 0x22, 0x24, 0x28, 0x2F, 0x00, 0x30] {
            assert_eq!(
                verify_connack(first, &[0, 0]),
                Err(LinkError::Mqtt),
                "{first:#x}"
            );
        }
        assert_eq!(verify_suback(0x90, &[0, 1, 0x00]), Ok(()));
        assert_eq!(verify_suback(0x90, &[0, 1, 0x80]), Err(LinkError::Rejected));
        assert_eq!(verify_suback(0x90, &[0, 2, 0x00]), Err(LinkError::Mqtt)); // パケット ID 違い
        assert_eq!(verify_suback(0x90, &[1, 1, 0x00]), Err(LinkError::Mqtt));
        assert_eq!(verify_suback(0x90, &[0, 1, 0x01]), Err(LinkError::Mqtt)); // QoS 1 を許可された
        assert_eq!(verify_suback(0x90, &[0, 1, 0x02]), Err(LinkError::Mqtt));
        assert_eq!(
            verify_suback(0x90, &[0, 1, 0x00, 0x00]),
            Err(LinkError::Mqtt)
        ); // 戻り値が 2 つ
        assert_eq!(verify_suback(0x90, &[0, 1]), Err(LinkError::Mqtt)); // 戻り値なし
        assert_eq!(verify_suback(0x90, &[0]), Err(LinkError::Mqtt));
        assert_eq!(verify_suback(0x90, &[]), Err(LinkError::Mqtt));
        for first in [0x91u8, 0x92, 0x98, 0x9F, 0x80, 0xA0] {
            assert_eq!(
                verify_suback(first, &[0, 1, 0x00]),
                Err(LinkError::Mqtt),
                "{first:#x}"
            );
        }
    }

    fn incoming(bytes: &[u8]) -> Result<Incoming, LinkError> {
        let mut f = Framer::new();
        f.push(bytes).unwrap();
        decode_incoming(&f.next_packet().unwrap().unwrap())
    }

    #[test]
    fn incoming_packets_are_classified() {
        assert_eq!(incoming(&[0x20, 0x02, 0x00, 0x00]), Ok(Incoming::ConnAck));
        // 固定ヘッダの予約フラグ・Session Present は、パケットの経路でも検査する
        assert_eq!(incoming(&[0x21, 0x02, 0x00, 0x00]), Err(LinkError::Mqtt));
        assert_eq!(incoming(&[0x20, 0x02, 0x01, 0x00]), Err(LinkError::Mqtt));
        assert_eq!(
            incoming(&[0x91, 0x03, 0x00, 0x01, 0x00]),
            Err(LinkError::Mqtt)
        );
        assert_eq!(
            incoming(&[0x20, 0x02, 0x00, 0x05]),
            Err(LinkError::Rejected)
        );
        assert_eq!(
            incoming(&[0x90, 0x03, 0x00, 0x01, 0x00]),
            Ok(Incoming::SubAck)
        );
        assert_eq!(
            incoming(&[0x90, 0x03, 0x00, 0x01, 0x80]),
            Err(LinkError::Rejected)
        );
        assert_eq!(incoming(&[0xD0, 0x00]), Ok(Incoming::PingResp));
        assert_eq!(incoming(&[0x40, 0x02, 0x00, 0x01]), Ok(Incoming::Ignored)); // PUBACK
        // QoS 0 の PUBLISH
        assert_eq!(
            incoming(&publish_qos0("a/b", b"{}").unwrap()),
            Ok(Incoming::Publish {
                topic: "a/b".into(),
                payload: b"{}".to_vec()
            })
        );
        // 本文が空でもよい
        assert_eq!(
            incoming(&publish_qos0("a/b", b"").unwrap()),
            Ok(Incoming::Publish {
                topic: "a/b".into(),
                payload: vec![]
            })
        );
        // QoS 1・2 は捨てる(パケット ID を読まずに無視)
        assert_eq!(
            incoming(&[0x32, 0x07, 0x00, 0x01, b'a', 0x00, 0x09, b'x', b'y']),
            Ok(Incoming::Ignored)
        );
        assert_eq!(
            incoming(&[0x34, 0x07, 0x00, 0x01, b'a', 0x00, 0x09, b'x', b'y']),
            Ok(Incoming::Ignored)
        );
        // QoS 3 は不正・トピックの長さが本文より長い・UTF-8 でない・本文が短すぎる
        assert_eq!(
            incoming(&[0x36, 0x03, 0x00, 0x01, b'a']),
            Err(LinkError::Mqtt)
        );
        assert_eq!(
            incoming(&[0x30, 0x03, 0x00, 0x09, b'a']),
            Err(LinkError::Mqtt)
        );
        assert_eq!(
            incoming(&[0x30, 0x03, 0x00, 0x01, 0xFF]),
            Err(LinkError::Mqtt)
        );
        assert_eq!(incoming(&[0x30, 0x01, 0x00]), Err(LinkError::Mqtt));
        assert_eq!(incoming(&[0x30, 0x00]), Err(LinkError::Mqtt));
    }

    #[test]
    fn debug_of_received_data_shows_only_kinds_and_lengths() {
        let topic =
            format!("anycubic/anycubicCloud/v1/printer/public/{MODEL}/{DEVICE}/info/report");
        let payload = br#"{"token":"SECRETPAYLOADTOKEN"}"#;
        let bytes = publish_qos0(&topic, payload).unwrap();
        let mut f = Framer::new();
        f.push(&bytes).unwrap();
        let framer_dbg = format!("{f:?}");
        assert_eq!(
            framer_dbg,
            format!("Framer {{ buffered: {} }}", bytes.len())
        );
        let p = f.next_packet().unwrap().unwrap();
        let inc = decode_incoming(&p).unwrap();
        assert_eq!(
            format!("{p:?}"),
            format!("Packet {{ kind: 3, body_len: {} }}", p.body.len())
        );
        assert_eq!(
            format!("{inc:?}"),
            format!(
                "Publish {{ topic_len: {}, payload_len: {} }}",
                topic.len(),
                payload.len()
            )
        );
        for text in [
            framer_dbg,
            format!("{p:?}"),
            format!("{p:#?}"),
            format!("{inc:?}"),
            format!("{inc:#?}"),
            format!("{:?}", Some(&inc)),
            format!("{:?}", vec![p.clone()]),
        ] {
            for secret in [DEVICE, "SECRETPAYLOADTOKEN", "anycubic", "token"] {
                assert!(!text.contains(secret), "{secret} が Debug に出た: {text}");
            }
        }
        // 本文のバイト列(10 進の並び)も出ない
        assert!(!format!("{p:?}").contains('['));
    }

    #[test]
    fn tls_config_is_built_and_the_verifier_checks_nothing_about_the_chain() {
        // provider は ring を明示して渡す(`install_default` は呼ばない。プロセス全体の既定は別の試験が
        // 触りうるので、ここでは確かめない)
        assert!(tls_client_config().is_ok());
        // verifier は証明書を見ないが、署名の検証と対応する方式の一覧は provider のものを使う
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let v = NoCertVerify { provider };
        assert!(!v.supported_verify_schemes().is_empty());
        let der = rustls::pki_types::CertificateDer::from(vec![0u8; 4]);
        let name = rustls::pki_types::ServerName::try_from("192.0.2.10").unwrap();
        assert!(
            v.verify_server_cert(&der, &[], &name, &[], rustls::pki_types::UnixTime::now())
                .is_ok()
        );
    }
}
