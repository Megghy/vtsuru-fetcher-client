use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyInit, KeyIvInit};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use lazy_static::lazy_static;
use md5::{Digest as Md5Digest, Md5};
use num_bigint::BigUint;
use parking_lot::RwLock;
use rand::Rng;
use reqwest::header::{HeaderMap, HeaderValue, COOKIE, REFERER, SET_COOKIE, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::secure_store;

const VAULT_KEY_NETEASE: &str = "netease_music_credential";

const WEAPI_PRESET_KEY: &[u8; 16] = b"0CoJUm6Qyw8W8jud";
const WEAPI_IV: &[u8; 16] = b"0102030405060708";
const WEAPI_MODULUS_HEX: &str = "00e0b509f6259df8642dbc35662901477df22677ec152b5ff68ace615bb7b725152b3ab17a876aea8a5aa76d2e417629ec4ee341f56135fccf695280104e0312ecbda92557c93870114af6c9d05c4f7f0c3685b7a46bee255932575cce10b424d813cfe4875d3e82047b97ddef52741d546b8e289dc6935b3ece0462db0a22b8e7";
const WEAPI_PUBKEY: u32 = 0x10001;
const EAPI_KEY: &[u8; 16] = b"e82ckenh8dichen8";
const BASE62_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

const DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const NETEASE_REFERER: &str = "https://music.163.com/";

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes128EcbEnc = ecb::Encryptor<aes::Aes128>;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredNeteaseCredential {
    music_u: String,
    csrf: String,
    #[serde(default)]
    extra_cookies: HashMap<String, String>,
    updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct NeteaseAccountStatus {
    pub logged_in: bool,
    pub is_valid: bool,
    pub user_id: Option<i64>,
    pub nickname: Option<String>,
    pub avatar_url: Option<String>,
    pub vip_type: i32,
    pub red_vip_level: i32,
    pub updated_at: Option<i64>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NeteaseQrCreateResult {
    pub unikey: String,
    pub qr_url: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NeteaseQrCheckResult {
    /// waiting | scanned | confirmed | expired | unknown
    pub status: String,
    pub code: i64,
    pub message: String,
    pub nickname: Option<String>,
    pub avatar_url: Option<String>,
    pub account: Option<NeteaseAccountStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NeteaseTrackDto {
    pub id: i64,
    pub source_id: String,
    pub name: String,
    pub author: Vec<String>,
    pub album: Option<String>,
    pub cover: Option<String>,
    pub duration_ms: Option<i64>,
    pub fee: i32,
    pub can_play: bool,
    pub vip_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NeteaseResolveResult {
    pub url: String,
    pub br: i64,
    pub size: i64,
    pub file_type: Option<String>,
    pub level: Option<String>,
    pub is_trial: bool,
    pub trial_start_ms: Option<i64>,
    pub trial_end_ms: Option<i64>,
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NeteaseLyricResult {
    pub lrc: String,
    pub tlyric: Option<String>,
    pub romalrc: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NeteasePlaylistSummary {
    pub id: i64,
    pub name: String,
    pub cover_img_url: Option<String>,
    pub track_count: i64,
    pub privacy: i32,
}

lazy_static! {
    static ref HTTP_CLIENT: reqwest::Client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(8))
        .build()
        .expect("failed to build netease http client");
    static ref WEAPI_MODULUS: BigUint =
        BigUint::parse_bytes(WEAPI_MODULUS_HEX.as_bytes(), 16).expect("valid modulus hex");
    static ref CRED_CACHE: RwLock<Option<Option<StoredNeteaseCredential>>> = RwLock::new(None);
    static ref STATUS_CACHE: RwLock<Option<NeteaseAccountStatus>> = RwLock::new(None);
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn aes_cbc_encrypt_base64(plaintext: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> String {
    let mut buf = vec![0u8; plaintext.len() + 16];
    buf[..plaintext.len()].copy_from_slice(plaintext);
    let encrypted = Aes128CbcEnc::new(key.into(), iv.into())
        .encrypt_padded_mut::<Pkcs7>(&mut buf, plaintext.len())
        .expect("aes-128-cbc encrypt");
    BASE64.encode(encrypted)
}

fn rsa_encrypt_weapi(secret_key: &[u8; 16]) -> String {
    let mut reversed = *secret_key;
    reversed.reverse();
    let base = BigUint::from_bytes_be(&reversed);
    let exp = BigUint::from(WEAPI_PUBKEY);
    let result = base.modpow(&exp, &WEAPI_MODULUS);
    format!("{:0>256x}", result)
}

fn encrypt_weapi_with_key(payload: &str, secret_key: &[u8; 16]) -> (String, String) {
    let first = aes_cbc_encrypt_base64(payload.as_bytes(), WEAPI_PRESET_KEY, WEAPI_IV);
    let params = aes_cbc_encrypt_base64(first.as_bytes(), secret_key, WEAPI_IV);
    let enc_sec_key = rsa_encrypt_weapi(secret_key);
    (params, enc_sec_key)
}

fn encrypt_weapi(payload: &str) -> (String, String) {
    let mut rng = rand::thread_rng();
    let mut secret_key = [0u8; 16];
    for slot in &mut secret_key {
        let idx = rng.gen_range(0..BASE62_ALPHABET.len());
        *slot = BASE62_ALPHABET[idx];
    }
    encrypt_weapi_with_key(payload, &secret_key)
}

fn encrypt_eapi(api_path: &str, payload: &str) -> String {
    let message = format!("nobody{api_path}use{payload}md5forencrypt");
    let mut hasher = Md5::new();
    hasher.update(message.as_bytes());
    let digest = hex::encode(hasher.finalize());
    let text = format!("{api_path}-36cd479b6b5-{payload}-36cd479b6b5-{digest}");
    let bytes = text.as_bytes();
    let mut buf = vec![0u8; bytes.len() + 16];
    buf[..bytes.len()].copy_from_slice(bytes);
    let encrypted = Aes128EcbEnc::new(EAPI_KEY.into())
        .encrypt_padded_mut::<Pkcs7>(&mut buf, bytes.len())
        .expect("aes-128-ecb encrypt");
    hex::encode_upper(encrypted)
}

fn build_cookie_header(cred: Option<&StoredNeteaseCredential>) -> String {
    let mut parts = vec![
        "os=pc".to_string(),
        "appver=3.0.18.203152".to_string(),
        "channel=netease".to_string(),
    ];
    if let Some(c) = cred {
        if !c.music_u.is_empty() {
            parts.push(format!("MUSIC_U={}", c.music_u));
        }
        if !c.csrf.is_empty() {
            parts.push(format!("__csrf={}", c.csrf));
        }
        for (k, v) in &c.extra_cookies {
            if !k.eq_ignore_ascii_case("MUSIC_U")
                && !k.eq_ignore_ascii_case("__csrf")
                && !k.eq_ignore_ascii_case("os")
                && !k.eq_ignore_ascii_case("appver")
            {
                parts.push(format!("{k}={v}"));
            }
        }
    }
    parts.join("; ")
}

fn parse_netease_cookie(raw: &str) -> Result<StoredNeteaseCredential, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Cookie 内容不能为空".to_string());
    }

    let mut music_u = String::new();
    let mut csrf = String::new();
    let mut extra = HashMap::new();

    if !trimmed.contains('=') && !trimmed.contains(';') && trimmed.len() >= 32 {
        music_u = trimmed.to_string();
    } else {
        for segment in trimmed.split(';') {
            let part = segment.trim();
            if part.is_empty() {
                continue;
            }
            if let Some((k, v)) = part.split_once('=') {
                let key = k.trim();
                let val = v.trim();
                if key.is_empty() || val.is_empty() {
                    continue;
                }
                if key.eq_ignore_ascii_case("MUSIC_U") {
                    music_u = val.to_string();
                } else if key.eq_ignore_ascii_case("__csrf") {
                    csrf = val.to_string();
                } else if matches!(key, "NMTID" | "MUSIC_A" | "WEVNSM" | "WNMCID") {
                    extra.insert(key.to_string(), val.to_string());
                }
            }
        }
    }

    if music_u.is_empty() {
        return Err("未在输入中找到 MUSIC_U 凭据，请粘贴包含 MUSIC_U 的完整 Cookie 或直接粘贴 MUSIC_U 值".to_string());
    }

    Ok(StoredNeteaseCredential {
        music_u,
        csrf,
        extra_cookies: extra,
        updated_at: now_unix_ms(),
    })
}

fn extract_credential_from_set_cookie(headers: &HeaderMap) -> Option<StoredNeteaseCredential> {
    let mut pairs = Vec::new();
    for val in headers.get_all(SET_COOKIE) {
        if let Ok(text) = val.to_str() {
            if let Some(first) = text.split(';').next() {
                let trimmed = first.trim();
                if trimmed.contains('=') {
                    pairs.push(trimmed.to_string());
                }
            }
        }
    }
    if pairs.is_empty() {
        return None;
    }
    parse_netease_cookie(&pairs.join("; ")).ok()
}

fn load_credential() -> Option<StoredNeteaseCredential> {
    if let Some(cached) = CRED_CACHE.read().clone() {
        return cached;
    }
    let loaded = match secure_store::load_secret(VAULT_KEY_NETEASE) {
        Ok(Some(json_str)) => serde_json::from_str::<StoredNeteaseCredential>(&json_str).ok(),
        Ok(None) => None,
        Err(err) => {
            log::warn!("[Netease] 读取本地加密凭据失败: {err}");
            None
        }
    };
    *CRED_CACHE.write() = Some(loaded.clone());
    loaded
}

fn save_credential(cred: &StoredNeteaseCredential) -> Result<(), String> {
    let json_str = serde_json::to_string(cred).map_err(|e| format!("序列化凭据失败: {e}"))?;
    secure_store::save_secret(VAULT_KEY_NETEASE, &json_str)?;
    *CRED_CACHE.write() = Some(Some(cred.clone()));
    Ok(())
}

fn clear_credential() -> Result<(), String> {
    secure_store::delete_secret(VAULT_KEY_NETEASE)?;
    *CRED_CACHE.write() = Some(None);
    *STATUS_CACHE.write() = None;
    Ok(())
}

fn redact_csrf_query(text: &str) -> String {
    const KEY: &str = "csrf_token=";
    let mut out = text.to_string();
    let mut search_from = 0;
    while let Some(rel) = out[search_from..].to_ascii_lowercase().find(KEY) {
        let start = search_from + rel + KEY.len();
        let end = out[start..]
            .find(|c: char| matches!(c, '&' | '#' | '"' | '\'' | ')' | ']' | '}' | ' ' | '\t' | '\r' | '\n'))
            .map(|offset| start + offset)
            .unwrap_or(out.len());
        out.replace_range(start..end, "[REDACTED]");
        search_from = start + "[REDACTED]".len();
    }
    out
}

async fn post_weapi(
    weapi_path: &str,
    mut payload: Value,
    cred: Option<&StoredNeteaseCredential>,
) -> Result<(Value, HeaderMap), String> {
    let csrf = cred.map(|c| c.csrf.as_str()).unwrap_or("");
    if let Some(obj) = payload.as_object_mut() {
        obj.entry("csrf_token".to_string())
            .or_insert_with(|| Value::String(csrf.to_string()));
    }
    let payload_str = serde_json::to_string(&payload).map_err(|e| format!("序列化请求失败: {e}"))?;
    let (params, enc_sec_key) = encrypt_weapi(&payload_str);

    let url = if csrf.is_empty() {
        format!("https://music.163.com{weapi_path}")
    } else {
        format!("https://music.163.com{weapi_path}?csrf_token={csrf}")
    };

    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(DEFAULT_UA));
    headers.insert(REFERER, HeaderValue::from_static(NETEASE_REFERER));
    headers.insert(
        "Origin",
        HeaderValue::from_static("https://music.163.com"),
    );
    let cookie_str = build_cookie_header(cred);
    if let Ok(hv) = HeaderValue::from_str(&cookie_str) {
        headers.insert(COOKIE, hv);
    }

    let resp = HTTP_CLIENT
        .post(&url)
        .headers(headers)
        .form(&[("params", params), ("encSecKey", enc_sec_key)])
        .send()
        .await
        .map_err(|e| format!("网易云请求失败: {}", redact_csrf_query(&e.to_string())))?;

    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("读取网易云响应失败: {e}"))?;

    if !status.is_success() {
        return Err(format!("网易云接口 HTTP {status}"));
    }

    let json: Value =
        serde_json::from_str(&text).map_err(|e| format!("解析网易云 JSON 失败: {e}"))?;
    Ok((json, resp_headers))
}

async fn post_eapi(
    api_path: &str,
    mut payload: Value,
    cred: Option<&StoredNeteaseCredential>,
) -> Result<Value, String> {
    let request_id = format!(
        "{}_{:04}",
        now_unix_ms(),
        rand::thread_rng().gen_range(0..10000)
    );
    let header_obj = json!({
        "os": "pc",
        "appver": "3.0.18.203152",
        "osver": "Microsoft-Windows-10-Professional-build-19045-64bit",
        "channel": "netease",
        "requestId": request_id,
        "MUSIC_U": cred.map(|c| c.music_u.as_str()).unwrap_or(""),
        "__csrf": cred.map(|c| c.csrf.as_str()).unwrap_or(""),
    });

    if let Some(obj) = payload.as_object_mut() {
        obj.insert("header".to_string(), Value::String(header_obj.to_string()));
        obj.insert("e_r".to_string(), Value::Bool(false));
    }

    let payload_str = serde_json::to_string(&payload).map_err(|e| format!("序列化 EAPI 失败: {e}"))?;
    let encrypted_params = encrypt_eapi(api_path, &payload_str);

    let eapi_path = api_path.replacen("/api/", "/eapi/", 1);
    let url = format!("https://interface3.music.163.com{eapi_path}");

    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(DEFAULT_UA));
    headers.insert(REFERER, HeaderValue::from_static(NETEASE_REFERER));
    let cookie_str = build_cookie_header(cred);
    if let Ok(hv) = HeaderValue::from_str(&cookie_str) {
        headers.insert(COOKIE, hv);
    }

    let resp = HTTP_CLIENT
        .post(&url)
        .headers(headers)
        .form(&[("params", encrypted_params)])
        .send()
        .await
        .map_err(|e| format!("网易云 EAPI 请求失败: {e}"))?;

    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("读取网易云 EAPI 响应失败: {e}"))?;
    if !status.is_success() {
        return Err(format!("网易云 EAPI HTTP {status}"));
    }
    serde_json::from_str(&text).map_err(|e| format!("解析网易云 EAPI JSON 失败: {e}"))
}

async fn verify_credential(cred: &StoredNeteaseCredential) -> Result<NeteaseAccountStatus, String> {
    let (json, _) = post_weapi("/weapi/w/nuser/account/get", json!({}), Some(cred)).await?;
    let code = json.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 200 {
        return Ok(NeteaseAccountStatus {
            logged_in: true,
            is_valid: false,
            updated_at: Some(cred.updated_at),
            message: Some(format!("凭据校验异常 (code: {code})")),
            ..Default::default()
        });
    }

    let profile = json.get("profile").filter(|v| v.is_object());
    let account = json.get("account").filter(|v| v.is_object());

    let Some(profile_obj) = profile else {
        return Ok(NeteaseAccountStatus {
            logged_in: true,
            is_valid: false,
            updated_at: Some(cred.updated_at),
            message: Some("网易云 Cookie 已失效或为游客态，请重新登录".to_string()),
            ..Default::default()
        });
    };

    let user_id = profile_obj
        .get("userId")
        .and_then(Value::as_i64)
        .or_else(|| account.and_then(|a| a.get("id")).and_then(Value::as_i64));
    let nickname = profile_obj
        .get("nickname")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let avatar_url = profile_obj
        .get("avatarUrl")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let vip_type = profile_obj
        .get("vipType")
        .and_then(Value::as_i64)
        .or_else(|| account.and_then(|a| a.get("vipType")).and_then(Value::as_i64))
        .unwrap_or(0) as i32;

    let mut red_vip_level = 0;
    if let Ok((vip_json, _)) = post_weapi("/weapi/music-vip-membership/front/vip/info", json!({}), Some(cred)).await {
        if let Some(level) = vip_json
            .pointer("/data/redVipLevel")
            .and_then(Value::as_i64)
        {
            red_vip_level = level as i32;
        }
    }

    Ok(NeteaseAccountStatus {
        logged_in: true,
        is_valid: true,
        user_id,
        nickname,
        avatar_url,
        vip_type,
        red_vip_level,
        updated_at: Some(cred.updated_at),
        message: None,
    })
}

fn current_account_has_vip() -> bool {
    STATUS_CACHE
        .read()
        .as_ref()
        .map(|s| s.is_valid && (s.vip_type > 0 || s.red_vip_level > 0))
        .unwrap_or(false)
}

fn parse_track_value(song: &Value, is_vip: bool) -> Option<NeteaseTrackDto> {
    let id = song.get("id").and_then(Value::as_i64)?;
    if id <= 0 {
        return None;
    }
    let name = song
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if name.is_empty() {
        return None;
    }

    let author = song
        .get("ar")
        .or_else(|| song.get("artists"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.get("name").and_then(Value::as_str))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let album_obj = song.get("al").or_else(|| song.get("album"));
    let album = album_obj
        .and_then(|al| al.get("name"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let cover = album_obj
        .and_then(|al| al.get("picUrl"))
        .and_then(Value::as_str)
        .map(|s| s.replace("http://", "https://"));

    let duration_ms = song
        .get("dt")
        .or_else(|| song.get("duration"))
        .and_then(Value::as_i64);
    let fee = song.get("fee").and_then(Value::as_i64).unwrap_or(0) as i32;
    let vip_only = fee == 1;
    let can_play = match fee {
        0 | 8 => true,
        1 => is_vip,
        4 => false, // 单独付费专辑
        _ => true,
    };

    Some(NeteaseTrackDto {
        id,
        source_id: id.to_string(),
        name,
        author,
        album,
        cover,
        duration_ms,
        fee,
        can_play,
        vip_only,
    })
}

#[tauri::command]
pub async fn netease_get_status(refresh: Option<bool>) -> Result<NeteaseAccountStatus, String> {
    let Some(cred) = load_credential() else {
        *STATUS_CACHE.write() = None;
        return Ok(NeteaseAccountStatus::default());
    };

    if !refresh.unwrap_or(false) {
        if let Some(cached) = STATUS_CACHE.read().clone() {
            return Ok(cached);
        }
    }

    let status = verify_credential(&cred).await?;
    *STATUS_CACHE.write() = Some(status.clone());
    Ok(status)
}

#[tauri::command]
pub async fn netease_qr_create() -> Result<NeteaseQrCreateResult, String> {
    let (json, _) = post_weapi("/weapi/login/qrcode/unikey", json!({ "type": 1 }), None).await?;
    let code = json.get("code").and_then(Value::as_i64).unwrap_or(0);
    let unikey = json
        .get("unikey")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if code != 200 || unikey.is_empty() {
        return Err(format!("获取网易云二维码失败 (code: {code})"));
    }
    Ok(NeteaseQrCreateResult {
        qr_url: format!("https://music.163.com/login?codekey={unikey}"),
        unikey,
    })
}

#[tauri::command]
pub async fn netease_qr_check(unikey: String) -> Result<NeteaseQrCheckResult, String> {
    let clean_key = unikey.trim();
    if clean_key.is_empty() {
        return Err("二维码 key 不能为空".to_string());
    }

    let (json, resp_headers) = post_weapi(
        "/weapi/login/qrcode/client/login",
        json!({ "type": 1, "key": clean_key }),
        None,
    )
    .await?;

    let code = json.get("code").and_then(Value::as_i64).unwrap_or(0);
    let message = json
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let nickname = json
        .get("nickname")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let avatar_url = json
        .get("avatarUrl")
        .and_then(Value::as_str)
        .map(|s| s.replace("http://", "https://"));

    match code {
        800 => Ok(NeteaseQrCheckResult {
            status: "expired".to_string(),
            code,
            message: if message.is_empty() {
                "二维码已过期".to_string()
            } else {
                message
            },
            nickname,
            avatar_url,
            account: None,
        }),
        801 => Ok(NeteaseQrCheckResult {
            status: "waiting".to_string(),
            code,
            message: if message.is_empty() {
                "等待扫码".to_string()
            } else {
                message
            },
            nickname,
            avatar_url,
            account: None,
        }),
        802 => Ok(NeteaseQrCheckResult {
            status: "scanned".to_string(),
            code,
            message: if message.is_empty() {
                "已扫码，请在网易云音乐 App 确认".to_string()
            } else {
                message
            },
            nickname,
            avatar_url,
            account: None,
        }),
        803 => {
            let cred = extract_credential_from_set_cookie(&resp_headers)
                .ok_or_else(|| "网易云扫码成功但未返回有效 MUSIC_U Cookie".to_string())?;
            save_credential(&cred)?;
            let account = verify_credential(&cred).await?;
            *STATUS_CACHE.write() = Some(account.clone());
            Ok(NeteaseQrCheckResult {
                status: "confirmed".to_string(),
                code,
                message: "登录成功".to_string(),
                nickname: account.nickname.clone().or(nickname),
                avatar_url: account.avatar_url.clone().or(avatar_url),
                account: Some(account),
            })
        }
        _ => Ok(NeteaseQrCheckResult {
            status: "unknown".to_string(),
            code,
            message,
            nickname,
            avatar_url,
            account: None,
        }),
    }
}

#[tauri::command]
pub async fn netease_import_cookie(cookie: String) -> Result<NeteaseAccountStatus, String> {
    let cred = parse_netease_cookie(&cookie)?;
    let status = verify_credential(&cred).await?;
    if !status.is_valid {
        return Err(status
            .message
            .unwrap_or_else(|| "Cookie 校验失败，请确认 MUSIC_U 未过期".to_string()));
    }
    save_credential(&cred)?;
    *STATUS_CACHE.write() = Some(status.clone());
    Ok(status)
}

#[tauri::command]
pub async fn netease_logout() -> Result<(), String> {
    clear_credential()
}

#[tauri::command]
pub async fn netease_search(
    keyword: String,
    limit: Option<u32>,
) -> Result<Vec<NeteaseTrackDto>, String> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Ok(Vec::new());
    }
    let clamped_limit = limit.unwrap_or(10).clamp(1, 30);
    let cred = load_credential();
    let is_vip = current_account_has_vip();

    // 优先使用 PC 端 EAPI cloudsearch（未登录/已登录均更稳定），失败再回退 WEAPI
    let eapi_payload = json!({
        "s": kw,
        "type": 1,
        "limit": clamped_limit,
        "offset": 0,
        "total": true,
    });

    let mut songs = match post_eapi("/api/cloudsearch/pc", eapi_payload, cred.as_ref()).await {
        Ok(json) => json
            .pointer("/result/songs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };

    if songs.is_empty() {
        let (json, _) = post_weapi(
            "/weapi/cloudsearch/get/web",
            json!({
                "s": kw,
                "type": 1,
                "limit": clamped_limit,
                "offset": 0,
                "total": true,
            }),
            cred.as_ref(),
        )
        .await?;
        songs = json
            .pointer("/result/songs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
    }

    let mut list: Vec<NeteaseTrackDto> = songs
        .iter()
        .filter_map(|s| parse_track_value(s, is_vip))
        .collect();
    list.sort_by_key(|s| !s.can_play);
    Ok(list)
}

#[tauri::command]
pub async fn netease_playlist(
    playlist_id: i64,
    limit: Option<u32>,
) -> Result<Vec<NeteaseTrackDto>, String> {
    if playlist_id <= 0 {
        return Err("歌单 ID 无效".to_string());
    }
    let max_tracks = limit.unwrap_or(1000).clamp(1, 2000) as usize;
    let cred = load_credential();
    let is_vip = current_account_has_vip();

    let (json, _) = post_weapi(
        "/weapi/v6/playlist/detail",
        json!({
            "id": playlist_id,
            "n": 1000,
            "s": 0,
        }),
        cred.as_ref(),
    )
    .await?;

    let code = json.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 200 {
        let msg = json
            .get("message")
            .or_else(|| json.get("msg"))
            .and_then(Value::as_str)
            .unwrap_or("获取歌单失败");
        return Err(format!("{msg} (code: {code})"));
    }

    let track_ids: Vec<i64> = json
        .pointer("/playlist/trackIds")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("id").and_then(Value::as_i64))
                .take(max_tracks)
                .collect()
        })
        .unwrap_or_default();

    if track_ids.is_empty() {
        let tracks = json
            .pointer("/playlist/tracks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        return Ok(tracks
            .iter()
            .take(max_tracks)
            .filter_map(|s| parse_track_value(s, is_vip))
            .collect());
    }

    let mut result = Vec::with_capacity(track_ids.len());
    for chunk in track_ids.chunks(400) {
        let c_param = Value::Array(chunk.iter().map(|id| json!({ "id": id })).collect()).to_string();
        let (detail_json, _) = post_weapi(
            "/weapi/v3/song/detail",
            json!({ "c": c_param }),
            cred.as_ref(),
        )
        .await?;
        if let Some(songs) = detail_json.get("songs").and_then(Value::as_array) {
            for song in songs {
                if let Some(dto) = parse_track_value(song, is_vip) {
                    result.push(dto);
                }
            }
        }
    }
    Ok(result)
}

#[tauri::command]
pub async fn netease_user_playlists() -> Result<Vec<NeteasePlaylistSummary>, String> {
    let cred = load_credential().ok_or_else(|| "尚未登录网易云账号".to_string())?;
    let cached_status = STATUS_CACHE.read().clone();
    let status = match cached_status {
        Some(s) if s.is_valid && s.user_id.is_some() => s,
        _ => {
            let refreshed = verify_credential(&cred).await?;
            *STATUS_CACHE.write() = Some(refreshed.clone());
            refreshed
        }
    };
    let uid = status
        .user_id
        .ok_or_else(|| "网易云账号状态异常，请重新登录".to_string())?;

    let (json, _) = post_weapi(
        "/weapi/user/playlist",
        json!({
            "uid": uid,
            "limit": 60,
            "offset": 0,
            "includeVideo": false,
        }),
        Some(&cred),
    )
    .await?;

    let list = json
        .get("playlist")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|p| {
                    let id = p.get("id").and_then(Value::as_i64)?;
                    let name = p.get("name").and_then(Value::as_str)?.trim().to_string();
                    let cover_img_url = p
                        .get("coverImgUrl")
                        .and_then(Value::as_str)
                        .map(|s| s.replace("http://", "https://"));
                    let track_count = p.get("trackCount").and_then(Value::as_i64).unwrap_or(0);
                    let privacy = p.get("privacy").and_then(Value::as_i64).unwrap_or(0) as i32;
                    Some(NeteasePlaylistSummary {
                        id,
                        name,
                        cover_img_url,
                        track_count,
                        privacy,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(list)
}

async fn resolve_audio_with_level(
    song_id: i64,
    level: &str,
    cred: Option<&StoredNeteaseCredential>,
) -> Result<Option<NeteaseResolveResult>, String> {
    let json = post_eapi(
        "/api/song/enhance/player/url/v1",
        json!({
            "ids": format!("[{song_id}]"),
            "level": level,
            "encodeType": "mp3",
        }),
        cred,
    )
    .await?;

    let item = json
        .get("data")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let Some(entry) = item else {
        return Ok(None);
    };
    let raw_url = entry
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if raw_url.is_empty() {
        return Ok(None);
    }

    let trial_obj = entry.get("freeTrialInfo").filter(|v| v.is_object());
    let trial_start_ms = trial_obj
        .and_then(|t| t.get("start"))
        .and_then(Value::as_i64)
        .map(|s| s * 1000);
    let trial_end_ms = trial_obj
        .and_then(|t| t.get("end"))
        .and_then(Value::as_i64)
        .map(|s| s * 1000);
    let is_trial = trial_obj.is_some();

    let mut headers = HashMap::new();
    headers.insert("Referer".to_string(), NETEASE_REFERER.to_string());
    headers.insert("User-Agent".to_string(), DEFAULT_UA.to_string());

    Ok(Some(NeteaseResolveResult {
        url: raw_url.to_string(),
        br: entry.get("br").and_then(Value::as_i64).unwrap_or(0),
        size: entry.get("size").and_then(Value::as_i64).unwrap_or(0),
        file_type: entry
            .get("type")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        level: entry
            .get("level")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        is_trial,
        trial_start_ms,
        trial_end_ms,
        headers,
    }))
}

#[tauri::command]
pub async fn netease_resolve_audio(
    song_id: i64,
    level: Option<String>,
) -> Result<NeteaseResolveResult, String> {
    if song_id <= 0 {
        return Err("歌曲 ID 无效".to_string());
    }
    let cred = load_credential();
    let preferred = level
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("exhigh");

    if let Some(hit) = resolve_audio_with_level(song_id, preferred, cred.as_ref()).await? {
        return Ok(hit);
    }
    if preferred != "standard" {
        if let Some(hit) = resolve_audio_with_level(song_id, "standard", cred.as_ref()).await? {
            return Ok(hit);
        }
    }
    Err("未能从网易云解析到可播放音频流".to_string())
}

#[tauri::command]
pub async fn netease_lyric(song_id: i64) -> Result<NeteaseLyricResult, String> {
    if song_id <= 0 {
        return Err("歌曲 ID 无效".to_string());
    }
    let cred = load_credential();
    let (json, _) = post_weapi(
        "/weapi/song/lyric",
        json!({
            "id": song_id,
            "lv": -1,
            "tv": -1,
            "rv": -1,
            "yv": -1,
        }),
        cred.as_ref(),
    )
    .await?;

    let lrc = json
        .pointer("/lrc/lyric")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let tlyric = json
        .pointer("/tlyric/lyric")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let romalrc = json
        .pointer("/romalrc/lyric")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    Ok(NeteaseLyricResult {
        lrc,
        tlyric,
        romalrc,
        source: "netease-local".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weapi_encryption_produces_expected_shapes() {
        let key = b"1234567890abcdef";
        let (params, enc_sec_key) = encrypt_weapi_with_key(r#"{"type":1}"#, key);
        assert!(!params.is_empty());
        assert_eq!(enc_sec_key.len(), 256);
        assert!(enc_sec_key.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(BASE64.decode(&params).is_ok());
    }

    #[test]
    fn eapi_encryption_roundtrip_decodes_plaintext() {
        use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyInit};
        type Aes128EcbDec = ecb::Decryptor<aes::Aes128>;

        let api_path = "/api/song/enhance/player/url/v1";
        let payload = r#"{"ids":"[186016]","level":"exhigh"}"#;
        let hex_cipher = encrypt_eapi(api_path, payload);
        let mut bytes = hex::decode(&hex_cipher).expect("valid hex");
        let plain = Aes128EcbDec::new(EAPI_KEY.into())
            .decrypt_padded_mut::<Pkcs7>(&mut bytes)
            .expect("decrypt ok");
        let text = std::str::from_utf8(plain).expect("utf8");
        assert!(text.starts_with("/api/song/enhance/player/url/v1-36cd479b6b5-"));
        assert!(text.contains(payload));
    }

    #[test]
    fn cookie_parser_accepts_full_and_raw_music_u() {
        let full = parse_netease_cookie("NMTID=abc; MUSIC_U=abcdef1234567890abcdef1234567890; __csrf=xyz987").unwrap();
        assert_eq!(full.music_u, "abcdef1234567890abcdef1234567890");
        assert_eq!(full.csrf, "xyz987");
        assert_eq!(full.extra_cookies.get("NMTID").map(String::as_str), Some("abc"));

        let bare = parse_netease_cookie("abcdef1234567890abcdef1234567890abcdef").unwrap();
        assert_eq!(bare.music_u, "abcdef1234567890abcdef1234567890abcdef");
        assert!(bare.csrf.is_empty());

        assert!(parse_netease_cookie("foo=bar").is_err());
    }

    #[test]
    fn redacts_csrf_token_from_error_text() {
        let err = "error sending request for url (https://music.163.com/weapi/test?csrf_token=secret123&foo=1)";
        let safe = redact_csrf_query(err);
        assert!(!safe.contains("secret123"));
        assert!(safe.contains("csrf_token=[REDACTED]&foo=1"));
    }

    #[tokio::test]
    async fn live_netease_public_api_smoke_test() {
        let qr = netease_qr_create().await.expect("qr create should work");
        assert!(!qr.unikey.is_empty());
        assert!(qr.qr_url.contains(&qr.unikey));
        println!("[live] qr unikey={}...", &qr.unikey[..qr.unikey.len().min(8)]);

        let tracks = netease_search("晴天".to_string(), Some(3))
            .await
            .expect("search should work");
        assert!(!tracks.is_empty(), "expected at least one track");
        assert!(!tracks[0].name.is_empty());
        println!(
            "[live] search hit: id={} name={} authors={:?}",
            tracks[0].id, tracks[0].name, tracks[0].author
        );

        let lyric = netease_lyric(tracks[0].id)
            .await
            .expect("lyric should work");
        assert!(lyric.lrc.contains('['), "expected LRC timestamps");
        println!("[live] lyric len={} source={}", lyric.lrc.len(), lyric.source);

        let audio = netease_resolve_audio(tracks[0].id, Some("standard".to_string())).await;
        println!("[live] resolve audio result: {:?}", audio.as_ref().map(|r| (&r.level, r.br, r.is_trial, !r.url.is_empty())));
        assert!(audio.is_ok(), "resolve audio should return url or trial url: {:?}", audio);

        let playlist = netease_playlist(3778678, Some(5))
            .await
            .expect("public hot playlist should load");
        assert!(!playlist.is_empty(), "expected hot playlist tracks");
        println!("[live] playlist 3778678 sample count={} first={}", playlist.len(), playlist[0].name);
    }
}
