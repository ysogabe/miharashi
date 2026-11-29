//! プリンタの探索と認証情報の取得(LAN モードのハンドシェイク)。
//!
//! 流れ: `GET http://<IP>:18910/info`(探索の文書)→ 署名つき `POST <ctrlInfoUrl>` → 応答の `data.info` を
//! AES-128-CBC で復号して MQTT の認証情報を得る。HTTP の呼び出しそのものは worker(T2)が行い、ここは
//! 受けた本文の検証・署名・復号・宛先の照合だけを持つ(ネットワークに触れない純粋な関数)。
//!
//! - 探索の文書は、要る 4 つの鍵(`ctrlType`・`token`・`ctrlInfoUrl`・`modelId`)だけを struct で受ける。
//!   `fileUploadurl`・`cn`・`usn`・`ip` などの鍵は読まず、保持しない。
//! - 宛先は設定の host を解決した IP だけ。`ctrlInfoUrl`・ブローカーの host が別の宛先を指していたら使わない。
//! - `Discovery`・`BrokerCredentials` の `Debug` は値を伏せる。エラーは `LinkError`(種類だけ)。

use super::LinkError;
use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use base64::Engine as _;
use md5::{Digest, Md5};
use serde::Deserialize;
use serde_json::Value;
use std::io::Read;
use std::net::Ipv4Addr;
use std::time::Duration;

/// 探索・制御(HTTP)の口。
pub const DISCOVERY_PORT: u16 = 18910;
/// MQTT(TLS)の口。
pub const BROKER_PORT: u16 = 9883;
/// 探索・制御の応答本文の上限(`with_config().limit(..)` に渡す)。
pub const MAX_BODY_BYTES: u64 = 64 * 1024;
/// HTTP 1 回の期限(接続から本文の読み終わりまで)。
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// 制御の署名に付ける nonce(6 文字)と did(32 文字)の文字。
pub const NONCE_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
pub const DID_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
pub const NONCE_LEN: usize = 6;
pub const DID_LEN: usize = 32;

/// 探索・制御の口と MQTT の口。本番は固定の 18910 / 9883(`Ports::STANDARD`)。口を変えられるのは、
/// テストでローカルのサーバーに向けるときだけ(宛先の IP の照合はどちらでも同じに行う)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ports {
    pub discovery: u16,
    pub broker: u16,
}

impl Ports {
    pub const STANDARD: Ports = Ports {
        discovery: DISCOVERY_PORT,
        broker: BROKER_PORT,
    };
}

const TOKEN_LEN: usize = 32;
const MAX_CRED_CHARS: usize = 256;

/// プリンタ専用の ureq の Agent(ほかの取得と共有しない)。
/// プロキシなし(環境変数のプロキシも使わない)・リダイレクト 0(3xx は追わず、そのまま返る。呼び出し側が
/// 200 以外を失敗にする)・全体 10 秒。
/// 本文は呼び出し側が `body.with_config().limit(MAX_BODY_BYTES)` で 64 KiB に切って読む。
pub fn http_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(HTTP_TIMEOUT))
        .build();
    ureq::Agent::new_with_config(config)
}

/// 探索の文書から受ける 4 つの鍵だけ。ほかの鍵は読み捨てる。`Debug` は付けない(値を持つため)。
#[derive(Deserialize)]
struct RawDiscovery {
    #[serde(default, rename = "ctrlType")]
    ctrl_type: Option<Value>,
    #[serde(default)]
    token: Option<Value>,
    #[serde(default, rename = "ctrlInfoUrl")]
    ctrl_info_url: Option<Value>,
    #[serde(default, rename = "modelId")]
    model_id: Option<Value>,
}

/// 検証済みの探索の文書。`token` は秘密。`Debug` は伏せる。
pub struct Discovery {
    token: String,
    model_id: String,
    /// 制御 URL の path と query(host・port は呼び出し側の IP と固定の口から作り直す)
    ctrl_path_and_query: String,
    ip: Ipv4Addr,
    ports: Ports,
}

impl std::fmt::Debug for Discovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Discovery").finish_non_exhaustive()
    }
}

impl Discovery {
    /// 固定の口(`Ports::STANDARD`)で検証する版。試験が使う(本番は口を渡す `parse_with_ports`)。
    #[cfg(test)]
    pub fn parse(body: &[u8], ip: Ipv4Addr) -> Result<Self, LinkError> {
        Self::parse_with_ports(body, ip, Ports::STANDARD)
    }

    /// 探索の本文を検証する。`ip` は今回の周期で解決した、設定の host の IP。本番の口は `Ports::STANDARD`で、
    /// 別の口を渡すのは試験だけ。
    /// - `ctrlType` が `lan` でなければ `LanModeOff`
    /// - `token` は 32 文字の ASCII 英数字、`modelId` は数字 1〜10 桁(文字列でも数値でも)
    /// - `ctrlInfoUrl` は scheme が http・host が `ip`・port が探索の口・userinfo なしのときだけ使う(違えば `Unsupported`)
    pub fn parse_with_ports(body: &[u8], ip: Ipv4Addr, ports: Ports) -> Result<Self, LinkError> {
        // serde のエラー文は値の断片を含みうるので、種類に畳んで捨てる
        let raw: RawDiscovery = serde_json::from_slice(body).map_err(|_| LinkError::BadResponse)?;
        match raw.ctrl_type.as_ref().and_then(Value::as_str) {
            Some("lan") => {}
            Some(_) => return Err(LinkError::LanModeOff),
            None => return Err(LinkError::BadResponse),
        }
        let token = match raw.token {
            Some(Value::String(s)) => s,
            _ => return Err(LinkError::BadResponse),
        };
        if token.len() != TOKEN_LEN || !token.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(LinkError::BadResponse);
        }
        let model_id = match raw.model_id {
            Some(Value::String(s)) => s,
            Some(Value::Number(n)) => n
                .as_u64()
                .map(|n| n.to_string())
                .ok_or(LinkError::BadResponse)?,
            _ => return Err(LinkError::BadResponse),
        };
        if !is_model_id(&model_id) {
            return Err(LinkError::BadResponse);
        }
        let url = match raw.ctrl_info_url {
            Some(Value::String(s)) => s,
            _ => return Err(LinkError::BadResponse),
        };
        let ctrl_path_and_query = check_ctrl_url(&url, ip, ports.discovery)?;
        Ok(Self {
            token,
            model_id,
            ctrl_path_and_query,
            ip,
            ports,
        })
    }

    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    /// 秘密。伏せる値の一覧に入れるために公開する(ログ・表示には使わない)。
    pub fn token(&self) -> &str {
        &self.token
    }

    /// 署名つきの制御 URL。`ts_ms` は壁時計のミリ秒、`nonce`・`did` は英数字。
    /// 署名は `md5_hex(md5_hex(token[..16]) + ts + nonce)`。
    pub fn signed_ctrl_url(&self, ts_ms: u64, nonce: &str, did: &str) -> Result<String, LinkError> {
        if !is_alnum(nonce, 1, 16) || !is_alnum(did, 1, 64) {
            return Err(LinkError::Internal);
        }
        let ts = ts_ms.to_string();
        let sign = signature(&self.token, &ts, nonce)?;
        let sep = if self.ctrl_path_and_query.contains('?') {
            '&'
        } else {
            '?'
        };
        Ok(format!(
            "http://{}:{}{}{sep}ts={ts}&nonce={nonce}&sign={sign}&did={did}",
            self.ip, self.ports.discovery, self.ctrl_path_and_query
        ))
    }

    /// 探索の URL(`GET`)。
    #[cfg(test)]
    pub fn info_url(ip: Ipv4Addr) -> String {
        Self::info_url_at(ip, DISCOVERY_PORT)
    }

    /// 探索の URL(口を指定する版。テストだけが別の口を渡す)。
    pub fn info_url_at(ip: Ipv4Addr, port: u16) -> String {
        format!("http://{ip}:{port}/info")
    }

    /// 制御の応答を検証して、MQTT の認証情報を取り出す。
    /// 順序: JSON → `code = 200`(整数)→ `data.info`・`data.token` → 復号(鍵 token[16..32])→ 認証情報の検証。
    pub fn decode_credentials(&self, ctrl_body: &[u8]) -> Result<BrokerCredentials, LinkError> {
        let resp: CtrlResponse =
            serde_json::from_slice(ctrl_body).map_err(|_| LinkError::BadResponse)?;
        match resp.code.as_ref().and_then(integer) {
            Some(200) => {}
            Some(_) => return Err(LinkError::Rejected),
            None => return Err(LinkError::BadResponse),
        }
        let data = resp.data.ok_or(LinkError::BadResponse)?;
        let (info, iv_src) = match (data.info, data.token) {
            (Some(Value::String(i)), Some(Value::String(t))) => (i, t),
            _ => return Err(LinkError::BadResponse),
        };
        let key = self.token.get(16..32).ok_or(LinkError::Internal)?;
        let plain = decrypt(&info, &iv_src, key)?;
        parse_credentials(&plain, self.ip, self.ports.broker)
    }
}

#[derive(Deserialize)]
struct CtrlResponse {
    #[serde(default)]
    code: Option<Value>,
    #[serde(default)]
    data: Option<CtrlData>,
}

#[derive(Deserialize)]
struct CtrlData {
    #[serde(default)]
    info: Option<Value>,
    #[serde(default)]
    token: Option<Value>,
}

/// MQTT の認証情報。すべて秘密。`Debug` は伏せる。メモリだけに置き、つなぎ直すたびに作り直して捨てる。
pub struct BrokerCredentials {
    pub username: String,
    pub password: String,
    pub device_id: String,
}

impl std::fmt::Debug for BrokerCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerCredentials").finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct RawCredentials {
    #[serde(default)]
    broker: Option<Value>,
    #[serde(default)]
    username: Option<Value>,
    #[serde(default)]
    password: Option<Value>,
    #[serde(default, rename = "deviceId")]
    device_id: Option<Value>,
}

/// 復号した認証情報を検証する。broker の host が `ip`・port が 9883(省略は 9883 とみなす)でなければ
/// `Unsupported`。`deviceId` は 16 進 32 文字、`username`・`password` は 1〜256 文字で制御文字なし。
fn parse_credentials(
    plain: &[u8],
    ip: Ipv4Addr,
    port: u16,
) -> Result<BrokerCredentials, LinkError> {
    let raw: RawCredentials = serde_json::from_slice(plain).map_err(|_| LinkError::BadResponse)?;
    let broker = match raw.broker {
        Some(Value::String(s)) => s,
        _ => return Err(LinkError::BadResponse),
    };
    check_broker(&broker, ip, port)?;
    let text = |v: Option<Value>| match v {
        Some(Value::String(s)) => Ok(s),
        _ => Err(LinkError::BadResponse),
    };
    let username = text(raw.username)?;
    let password = text(raw.password)?;
    let device_id = text(raw.device_id)?;
    if !is_device_id(&device_id) || !is_credential_text(&username) || !is_credential_text(&password)
    {
        return Err(LinkError::Unsupported);
    }
    Ok(BrokerCredentials {
        username,
        password,
        device_id,
    })
}

/// `scheme://host[:port]` を照合する。scheme は見ない(つなぐのは常に TLS)。userinfo・path・query は不可。
fn check_broker(broker: &str, ip: Ipv4Addr, want_port: u16) -> Result<(), LinkError> {
    let (scheme, rest) = broker.split_once("://").ok_or(LinkError::Unsupported)?;
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
    {
        return Err(LinkError::Unsupported);
    }
    if rest.is_empty() || !rest.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(LinkError::Unsupported);
    }
    if rest.contains(['/', '?', '#', '@', '\\']) {
        return Err(LinkError::Unsupported);
    }
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| LinkError::Unsupported)?),
        // port の省略は 9883 とみなす: プロトコル資料の §3.5 に「省略時は 9883」とある
        None => (rest, BROKER_PORT),
    };
    if host != ip.to_string() || port != want_port {
        return Err(LinkError::Unsupported);
    }
    Ok(())
}

/// `ctrlInfoUrl` を照合して、path と query を返す。host・port は返さない(呼び出し側が作り直す)。
fn check_ctrl_url(url: &str, ip: Ipv4Addr, want_port: u16) -> Result<String, LinkError> {
    let rest = match url.get(..7) {
        Some(p) if p.eq_ignore_ascii_case("http://") => &url[7..],
        _ => return Err(LinkError::Unsupported),
    };
    // 空白・制御文字・非 ASCII・fragment・バックスラッシュは使わない
    if !url.bytes().all(|b| (0x21..=0x7e).contains(&b)) || url.contains(['#', '\\']) {
        return Err(LinkError::Unsupported);
    }
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.contains('@') {
        return Err(LinkError::Unsupported);
    }
    let (host, port) = authority.rsplit_once(':').ok_or(LinkError::Unsupported)?;
    let port: u16 = port.parse().map_err(|_| LinkError::Unsupported)?;
    if host != ip.to_string() || port != want_port {
        return Err(LinkError::Unsupported);
    }
    Ok(match tail {
        "" => "/".to_string(),
        t if t.starts_with('?') => format!("/{t}"),
        t => t.to_string(),
    })
}

fn md5_hex(s: &str) -> String {
    let digest = Md5::digest(s.as_bytes());
    let mut out = String::with_capacity(32);
    for b in digest {
        out.push(char::from_digit(u32::from(b >> 4), 16).unwrap_or('0'));
        out.push(char::from_digit(u32::from(b & 15), 16).unwrap_or('0'));
    }
    out
}

/// 署名 `md5_hex(md5_hex(token[..16]) + ts + nonce)`。
fn signature(token: &str, ts: &str, nonce: &str) -> Result<String, LinkError> {
    let head = token.get(..16).ok_or(LinkError::Internal)?;
    Ok(md5_hex(&format!("{}{ts}{nonce}", md5_hex(head))))
}

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

/// AES-128-CBC + PKCS#7 の復号。鍵は token[16..32](16 バイト)、IV は `data.token` を 16 バイトに切り詰め、
/// 足りなければ 0 で埋める。base64 の不正・長さの不正・パディングの不正は `BadResponse`。
fn decrypt(info_b64: &str, iv_src: &str, key: &str) -> Result<Vec<u8>, LinkError> {
    let mut data = base64::engine::general_purpose::STANDARD
        .decode(info_b64)
        .map_err(|_| LinkError::BadResponse)?;
    if data.is_empty() || data.len() % 16 != 0 {
        return Err(LinkError::BadResponse);
    }
    let mut iv = [0u8; 16];
    let src = iv_src.as_bytes();
    let n = src.len().min(16);
    if let (Some(dst), Some(from)) = (iv.get_mut(..n), src.get(..n)) {
        dst.copy_from_slice(from);
    }
    let dec =
        Aes128CbcDec::new_from_slices(key.as_bytes(), &iv).map_err(|_| LinkError::BadResponse)?;
    let plain = dec
        .decrypt_padded_mut::<Pkcs7>(&mut data)
        .map_err(|_| LinkError::BadResponse)?;
    Ok(plain.to_vec())
}

/// 乱数の英数字(`alphabet` から `n` 文字)。`/dev/urandom` から読む(偏りが出ないよう、端数の値は捨てる)。
pub fn random_string(alphabet: &[u8], n: usize) -> Result<String, LinkError> {
    if alphabet.is_empty() || alphabet.len() > 256 {
        return Err(LinkError::Internal);
    }
    let limit = 256 - 256 % alphabet.len();
    let mut file = std::fs::File::open("/dev/urandom").map_err(|_| LinkError::Internal)?;
    let mut out = String::with_capacity(n);
    let mut buf = [0u8; 64];
    while out.len() < n {
        file.read_exact(&mut buf).map_err(|_| LinkError::Internal)?;
        for &b in &buf {
            if out.len() == n {
                break;
            }
            if usize::from(b) < limit
                && let Some(&c) = alphabet.get(usize::from(b) % alphabet.len())
            {
                out.push(char::from(c));
            }
        }
    }
    Ok(out)
}

/// 現在の壁時計(ミリ秒)。取れなければ `Internal`。
pub fn now_ms() -> Result<u64, LinkError> {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| LinkError::Internal)?;
    u64::try_from(d.as_millis()).map_err(|_| LinkError::Internal)
}

/// 伏せる値の一覧(token・認証情報・deviceId・その周期の IP)。`report::Redactor` に渡す。
pub fn known_secrets(d: &Discovery, c: &BrokerCredentials, ip: Ipv4Addr) -> Vec<String> {
    vec![
        d.token().to_string(),
        c.username.clone(),
        c.password.clone(),
        c.device_id.clone(),
        ip.to_string(),
    ]
}

fn integer(v: &Value) -> Option<i64> {
    v.as_i64()
}

fn is_alnum(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// `modelId`: 数字 1〜10 桁。
pub fn is_model_id(s: &str) -> bool {
    (1..=10).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

/// `deviceId`: 16 進 32 文字。
pub fn is_device_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_credential_text(s: &str) -> bool {
    let n = s.chars().count();
    (1..=MAX_CRED_CHARS).contains(&n) && !s.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncryptMut;

    // 偽の秘密(実機に似せない形)
    const TOKEN: &str = "TESTTOKEN0123456789ABCDEFGHIJKLM";
    const KEY: &str = "0123456789ABCDEFGHIJKLM"; // 使わない(下の KEY16 を使う)
    const KEY16: &str = "0123456789ABCDEF"; // TOKEN[16..32] ではなく、復号の単体試験用の鍵
    const IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);
    const DEVICE_ID: &str = "00112233445566778899aabbccddeeff";

    type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

    fn encrypt(plain: &[u8], iv_src: &str, key: &str) -> String {
        let mut iv = [0u8; 16];
        let n = iv_src.len().min(16);
        iv[..n].copy_from_slice(&iv_src.as_bytes()[..n]);
        let mut buf = vec![0u8; plain.len() + 16];
        buf[..plain.len()].copy_from_slice(plain);
        let enc = Aes128CbcEnc::new_from_slices(key.as_bytes(), &iv).unwrap();
        let ct = enc
            .encrypt_padded_mut::<Pkcs7>(&mut buf, plain.len())
            .unwrap();
        base64::engine::general_purpose::STANDARD.encode(ct)
    }

    fn discovery_json(extra: &str) -> String {
        format!(
            r#"{{"ctrlType":"lan","token":"{TOKEN}","ctrlInfoUrl":"http://192.0.2.10:18910/ctrl","modelId":"20024"{extra}}}"#
        )
    }

    fn creds_json(broker: &str) -> String {
        format!(
            r#"{{"broker":"{broker}","username":"TESTUSER","password":"TESTPASS","deviceId":"{DEVICE_ID}"}}"#
        )
    }

    fn ctrl_response(plain: &str, iv_src: &str) -> String {
        let key = &TOKEN[16..32];
        format!(
            r#"{{"code":200,"data":{{"info":"{}","token":"{iv_src}"}}}}"#,
            encrypt(plain.as_bytes(), iv_src, key)
        )
    }

    #[test]
    fn signature_matches_independently_computed_values() {
        // 期待値は Python の hashlib で別に計算した(この実装を使っていない)
        assert_eq!(md5_hex("5ba1ddf11b87a6bcfbcf4499e390a1b9").len(), 32);
        assert_eq!(
            signature(TOKEN, "1700000000000", "Ab3dE9").unwrap(),
            "ebec8f0f1cd5d541229227415c701bfa"
        );
        // 先頭 16 文字だけが効く
        let other = format!("{}ZZZZZZZZZZZZZZZZ", &TOKEN[..16]);
        assert_eq!(
            signature(&other, "1700000000000", "Ab3dE9").unwrap(),
            "ebec8f0f1cd5d541229227415c701bfa"
        );
        // md5 の既知の値
        assert_eq!(md5_hex(""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex("abc"), "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn signed_url_is_rebuilt_from_the_known_ip() {
        let d = Discovery::parse(discovery_json("").as_bytes(), IP).unwrap();
        let url = d
            .signed_ctrl_url(1_700_000_000_000, "Ab3dE9", "DID0123")
            .unwrap();
        assert_eq!(
            url,
            "http://192.0.2.10:18910/ctrl?ts=1700000000000&nonce=Ab3dE9&sign=ebec8f0f1cd5d541229227415c701bfa&did=DID0123"
        );
        // 既に query があれば & でつなぐ
        let with_q = discovery_json("").replace("/ctrl\"", "/ctrl?v=1\"");
        let d = Discovery::parse(with_q.as_bytes(), IP).unwrap();
        assert!(
            d.signed_ctrl_url(1, "n", "d")
                .unwrap()
                .starts_with("http://192.0.2.10:18910/ctrl?v=1&ts=1&nonce=n&sign=")
        );
        // nonce・did は英数字だけ(URL に別の物を混ぜさせない)
        assert!(d.signed_ctrl_url(1, "a&b", "d").is_err());
        assert!(d.signed_ctrl_url(1, "n", "d/x").is_err());
        assert_eq!(Discovery::info_url(IP), "http://192.0.2.10:18910/info");
    }

    #[test]
    fn discovery_accepts_the_four_keys_and_ignores_the_rest() {
        let extra = r#","cn":"CN-SECRET","usn":"USN-SECRET","fileUploadurl":"http://192.0.2.10/upload?k=SECRETUPLOAD","ip":"192.0.2.10","rtspUrl":"rtsp://x","deviceName":"n","env":"e","zone":"z","modelName":"Anycubic Kobra 3","deviceType":"printer""#;
        let d = Discovery::parse(discovery_json(extra).as_bytes(), IP).unwrap();
        assert_eq!(d.model_id(), "20024");
        assert_eq!(d.token(), TOKEN);
        // modelId は数値でも受ける
        let num = discovery_json("").replace(r#""modelId":"20024""#, r#""modelId":20024"#);
        assert_eq!(
            Discovery::parse(num.as_bytes(), IP).unwrap().model_id(),
            "20024"
        );
        // Debug に値が出ない
        let dbg = format!("{d:?}");
        for s in [TOKEN, "20024", "SECRETUPLOAD", "CN-SECRET", "192.0.2.10"] {
            assert!(!dbg.contains(s), "{dbg}");
        }
    }

    #[test]
    fn discovery_rejects_bad_documents() {
        let ok = discovery_json("");
        let bad = |from: &str, to: &str| ok.replace(from, to);
        let err = |s: String| Discovery::parse(s.as_bytes(), IP).unwrap_err();
        assert_eq!(err("not json".into()), LinkError::BadResponse);
        assert_eq!(err("[]".into()), LinkError::BadResponse);
        assert_eq!(err("{}".into()), LinkError::BadResponse);
        assert_eq!(
            err(bad(r#""ctrlType":"lan""#, r#""ctrlType":"cloud""#)),
            LinkError::LanModeOff
        );
        assert_eq!(err(bad(r#""ctrlType":"lan","#, "")), LinkError::BadResponse);
        // token: 長さ・文字
        assert_eq!(err(bad(TOKEN, "SHORT")), LinkError::BadResponse);
        assert_eq!(
            err(bad(TOKEN, &format!("{TOKEN}A"))),
            LinkError::BadResponse
        );
        assert_eq!(
            err(bad(TOKEN, "TESTTOKEN0123456789ABCDEFGHIJK-M")),
            LinkError::BadResponse
        );
        assert_eq!(
            err(bad(&format!("\"{TOKEN}\""), "123")),
            LinkError::BadResponse
        );
        // modelId: 空・桁数・文字・負数・小数
        for m in [
            r#""""#,
            r#""12345678901""#,
            r#""12a""#,
            "-1",
            "1.5",
            "null",
            r#""1/2""#,
        ] {
            assert_eq!(err(bad(r#""20024""#, m)), LinkError::BadResponse, "{m}");
        }
        assert!(Discovery::parse(bad(r#""20024""#, r#""1234567890""#).as_bytes(), IP).is_ok());
    }

    #[test]
    fn ctrl_url_must_point_to_the_known_ip_and_port() {
        let ok = discovery_json("");
        let url = |u: &str| ok.replace("http://192.0.2.10:18910/ctrl", u);
        let err = |s: String| Discovery::parse(s.as_bytes(), IP).unwrap_err();
        // 別の host・port・userinfo・scheme・ポートなし
        for u in [
            "http://192.0.2.11:18910/ctrl",
            "http://example.com:18910/ctrl",
            "http://192.0.2.10:18911/ctrl",
            "http://192.0.2.10:80/ctrl",
            "http://192.0.2.10/ctrl",
            "http://user:pw@192.0.2.10:18910/ctrl",
            "http://evil.example@192.0.2.10:18910/ctrl",
            "http://192.0.2.10:18910@evil.example:18910/ctrl",
            "https://192.0.2.10:18910/ctrl",
            "ftp://192.0.2.10:18910/ctrl",
            "//192.0.2.10:18910/ctrl",
            "/ctrl",
            "http://192.0.2.10:18910/ctrl#frag",
            "http://192.0.2.10:18910/c trl",
            "http://192.0.2.10:18910\\\\@evil/ctrl",
            "http://[::1]:18910/ctrl",
            "http://192.0.2.1:18910/ctrl",
            "",
        ] {
            assert_eq!(err(url(u)), LinkError::Unsupported, "{u}");
        }
        // scheme の大文字小文字は問わない・path なしは / にする
        let d = Discovery::parse(url("HTTP://192.0.2.10:18910").as_bytes(), IP).unwrap();
        assert!(
            d.signed_ctrl_url(1, "n", "d")
                .unwrap()
                .starts_with("http://192.0.2.10:18910/?ts=")
        );
        let d = Discovery::parse(url("http://192.0.2.10:18910?a=b").as_bytes(), IP).unwrap();
        assert!(
            d.signed_ctrl_url(1, "n", "d")
                .unwrap()
                .starts_with("http://192.0.2.10:18910/?a=b&ts=")
        );
        // 別の IP で呼ぶと、元の URL は使えない
        assert_eq!(
            Discovery::parse(discovery_json("").as_bytes(), Ipv4Addr::new(192, 0, 2, 99))
                .unwrap_err(),
            LinkError::Unsupported
        );
    }

    #[test]
    fn decrypts_what_was_encrypted_and_rejects_corruption() {
        for plain in [
            &b""[..],
            b"x",
            b"0123456789abcdef",
            b"0123456789abcdefg",
            &[7u8; 200],
        ] {
            let b64 = encrypt(plain, "IVSOURCE-0123456", KEY16);
            assert_eq!(decrypt(&b64, "IVSOURCE-0123456", KEY16).unwrap(), plain);
        }
        // IV の元が 16 バイトより長ければ切り詰め、短ければ 0 で埋める
        let b64 = encrypt(b"hello", "0123456789abcdefEXTRA", KEY16);
        assert_eq!(decrypt(&b64, "0123456789abcdef", KEY16).unwrap(), b"hello");
        assert_eq!(
            decrypt(&b64, "0123456789abcdefOTHER", KEY16).unwrap(),
            b"hello"
        );
        let b64 = encrypt(b"hello", "short", KEY16);
        assert_eq!(decrypt(&b64, "short", KEY16).unwrap(), b"hello");
        // 空の IV
        let b64 = encrypt(b"hello", "", KEY16);
        assert_eq!(decrypt(&b64, "", KEY16).unwrap(), b"hello");
        // IV が違うと先頭ブロックが化ける(平文は戻らない)
        let b64 = encrypt(b"hello world 1234", "AAAAAAAAAAAAAAAA", KEY16);
        assert_ne!(
            decrypt(&b64, "BBBBBBBBBBBBBBBB", KEY16).ok().as_deref(),
            Some(&b"hello world 1234"[..])
        );
        // base64 の不正・暗号文の長さが 16 の倍数でない・空
        assert_eq!(
            decrypt("!!!not base64!!!", "iv", KEY16).unwrap_err(),
            LinkError::BadResponse
        );
        assert_eq!(
            decrypt("QUJD", "iv", KEY16).unwrap_err(),
            LinkError::BadResponse
        ); // "ABC"(3 バイト)
        assert_eq!(
            decrypt("", "iv", KEY16).unwrap_err(),
            LinkError::BadResponse
        );
        // 鍵の長さが違う
        assert_eq!(
            decrypt(&b64, "iv", "short").unwrap_err(),
            LinkError::BadResponse
        );
        // パディングの不正: 16 バイトの 0 を (パディングなしで) 暗号文にした形 → 末尾が 0 は PKCS#7 で不正
        let mut raw = vec![0u8; 16];
        let enc = Aes128CbcEnc::new_from_slices(KEY16.as_bytes(), &[0u8; 16]).unwrap();
        let ct = enc
            .encrypt_padded_mut::<aes::cipher::block_padding::NoPadding>(&mut raw, 16)
            .unwrap()
            .to_vec();
        let b64 = base64::engine::general_purpose::STANDARD.encode(ct);
        assert_eq!(
            decrypt(&b64, "", KEY16).unwrap_err(),
            LinkError::BadResponse
        );
        let _ = KEY;
    }

    #[test]
    fn decode_credentials_full_path() {
        let d = Discovery::parse(discovery_json("").as_bytes(), IP).unwrap();
        let body = ctrl_response(&creds_json("ssl://192.0.2.10:9883"), "IVTOKEN-ABCDEFGH");
        let c = d.decode_credentials(body.as_bytes()).unwrap();
        assert_eq!(c.username, "TESTUSER");
        assert_eq!(c.password, "TESTPASS");
        assert_eq!(c.device_id, DEVICE_ID);
        // Debug に値が出ない
        let dbg = format!("{c:?}");
        for s in ["TESTUSER", "TESTPASS", DEVICE_ID] {
            assert!(!dbg.contains(s), "{dbg}");
        }
        // 伏せる値の一覧
        let secrets = known_secrets(&d, &c, IP);
        for s in [TOKEN, "TESTUSER", "TESTPASS", DEVICE_ID, "192.0.2.10"] {
            assert!(secrets.iter().any(|x| x == s));
        }
        // port の省略は 9883 とみなす
        let body = ctrl_response(&creds_json("ssl://192.0.2.10"), "iv");
        assert!(d.decode_credentials(body.as_bytes()).is_ok());
    }

    #[test]
    fn decode_credentials_rejects_bad_responses() {
        let d = Discovery::parse(discovery_json("").as_bytes(), IP).unwrap();
        let err = |b: &str| d.decode_credentials(b.as_bytes()).unwrap_err();
        assert_eq!(err("not json"), LinkError::BadResponse);
        assert_eq!(err("{}"), LinkError::BadResponse);
        assert_eq!(err(r#"{"code":200}"#), LinkError::BadResponse);
        assert_eq!(
            err(r#"{"code":500,"data":{"info":"QUJD","token":"x"}}"#),
            LinkError::Rejected
        );
        assert_eq!(
            err(r#"{"code":"200","data":{"info":"QUJD","token":"x"}}"#),
            LinkError::BadResponse
        );
        assert_eq!(
            err(r#"{"code":200,"data":{"info":1,"token":"x"}}"#),
            LinkError::BadResponse
        );
        assert_eq!(
            err(r#"{"code":200,"data":{"info":"QUJD"}}"#),
            LinkError::BadResponse
        );
        assert_eq!(
            err(r#"{"code":200,"data":{"info":"QUJD","token":"x"}}"#),
            LinkError::BadResponse
        );
        // 復号できても JSON ではない
        let body = ctrl_response("this is not json", "iv");
        assert_eq!(err(&body), LinkError::BadResponse);
        // 別の鍵で暗号化されている
        let wrong = format!(
            r#"{{"code":200,"data":{{"info":"{}","token":"iv"}}}}"#,
            encrypt(creds_json("ssl://192.0.2.10:9883").as_bytes(), "iv", KEY16)
        );
        assert_eq!(err(&wrong), LinkError::BadResponse);
        // 認証情報の中身: 別の host・port・userinfo・欠け・形
        let cases = [
            creds_json("ssl://192.0.2.11:9883"),
            creds_json("ssl://broker.example:9883"),
            creds_json("ssl://192.0.2.10:1883"),
            creds_json("ssl://u:p@192.0.2.10:9883"),
            creds_json("ssl://192.0.2.10:9883/path"),
            creds_json("192.0.2.10:9883"),
            creds_json("://192.0.2.10:9883"),
            creds_json("ssl://"),
            creds_json("ssl://192.0.2.10:99999"),
            creds_json("ssl://192.0.2.10:9883")
                .replace(DEVICE_ID, "zz112233445566778899aabbccddeeff"),
            creds_json("ssl://192.0.2.10:9883").replace(DEVICE_ID, "0011"),
            creds_json("ssl://192.0.2.10:9883").replace("TESTUSER", ""),
            creds_json("ssl://192.0.2.10:9883").replace("TESTPASS", &"p".repeat(257)),
            creds_json("ssl://192.0.2.10:9883").replace("TESTPASS", "bad\\u0001pass"),
            creds_json("ssl://192.0.2.10:9883").replace("TESTPASS", "bad\\npass"),
        ];
        for plain in cases {
            let body = ctrl_response(&plain, "iv");
            assert_eq!(err(&body), LinkError::Unsupported, "{plain}");
        }
        let missing = r#"{"broker":"ssl://192.0.2.10:9883","username":"u"}"#;
        assert_eq!(err(&ctrl_response(missing, "iv")), LinkError::BadResponse);
        // 256 文字ちょうどは通る
        let edge = creds_json("ssl://192.0.2.10:9883").replace("TESTPASS", &"p".repeat(256));
        assert!(
            d.decode_credentials(ctrl_response(&edge, "iv").as_bytes())
                .is_ok()
        );
    }

    #[test]
    fn ids_are_checked() {
        assert!(is_model_id("1") && is_model_id("1234567890"));
        assert!(
            !is_model_id("")
                && !is_model_id("12345678901")
                && !is_model_id("1a")
                && !is_model_id("１")
        );
        assert!(is_device_id(DEVICE_ID) && is_device_id(&DEVICE_ID.to_uppercase()));
        assert!(!is_device_id(&DEVICE_ID[1..]) && !is_device_id(&format!("{DEVICE_ID}0")));
    }

    #[test]
    fn random_strings_use_the_alphabet() {
        let s = random_string(NONCE_ALPHABET, NONCE_LEN).unwrap();
        assert_eq!(s.len(), NONCE_LEN);
        assert!(s.bytes().all(|b| NONCE_ALPHABET.contains(&b)));
        let d = random_string(DID_ALPHABET, 200).unwrap();
        assert_eq!(d.len(), 200);
        assert_ne!(
            random_string(DID_ALPHABET, 32).unwrap(),
            random_string(DID_ALPHABET, 32).unwrap()
        );
        assert_eq!(random_string(b"", 3).unwrap_err(), LinkError::Internal);
        assert!(now_ms().unwrap() > 1_700_000_000_000);
    }

    #[test]
    fn http_agent_has_no_proxy_no_redirects_and_a_deadline() {
        let agent = http_agent();
        let c = agent.config();
        assert!(c.proxy().is_none());
        assert_eq!(c.max_redirects(), 0);
        assert_eq!(c.timeouts().global, Some(HTTP_TIMEOUT));
    }
}
