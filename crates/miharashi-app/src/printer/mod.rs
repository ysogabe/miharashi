//! 3D プリンタ(Anycubic Kobra 3 + ACE Pro)の状態の取得(Issue #105、設計は docs/printer/design.md)。
//!
//! この段(T1)は「取得の土台」だけ: 探索と認証情報の取得(`handshake`)、MQTT 3.1.1 と TLS(`mqtt`)、
//! レポートの解析と状態への合成(`report`)。worker・Provider・設定・サブコマンドは T2 以降。
//!
//! 秘密(token・MQTT の認証情報・deviceId・IP)は、エラー・`Debug`・ログに出さない。エラーは種類だけの
//! `LinkError` で、宛先や受けた値・serde や ureq のエラー文を入れない。
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
// T1 の間はまだ呼び手(worker)が無い。T2 で外す。
#![allow(dead_code)]

pub mod handshake;
pub mod mqtt;
pub mod report;

/// つながらない・状態が取れない理由。種類だけで、宛先や受けた値は含めない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    /// 探索の口(:18910)につながらない・応答が無い
    Unreachable,
    /// プリンタが LAN モードではない
    LanModeOff,
    /// 知らない形・別の宛先・範囲外(使わない)
    Unsupported,
    /// 認証・購読を断られた(制御の応答の code、CONNACK・SUBACK の拒否)
    Rejected,
    /// 応答の形が不正(JSON・暗号文・パディング・型)
    BadResponse,
    /// TLS の失敗
    Tls,
    /// MQTT のパケットが不正・上限超え
    Mqtt,
    /// 期限内に応答が無い
    Timeout,
    /// 内部の失敗(panic・乱数が取れない)
    Internal,
}

impl LinkError {
    /// ログと stats に出す短い種類名(値を含まない)。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unreachable => "unreachable",
            Self::LanModeOff => "lan_mode_off",
            Self::Unsupported => "unsupported",
            Self::Rejected => "rejected",
            Self::BadResponse => "bad_response",
            Self::Tls => "tls",
            Self::Mqtt => "mqtt",
            Self::Timeout => "timeout",
            Self::Internal => "internal",
        }
    }
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
