//! Pusher / Soketi / Laravel Reverb protocol helpers for PhpWorkbench WebSocket client.
//!
//! Supports:
//! - Parsing `PUSHER_*` and `REVERB_*` variables from `.env` files or pasted snippets
//! - Building Pusher Protocol v7 WebSocket URLs (`wss://` and `ws://`)
//! - RFC 2104 HMAC-SHA256 channel auth signing for `private-*` and `presence-*` channels
//! - RFC 1321 MD5 + HMAC-SHA256 request signing for Pusher HTTP REST API event triggers
//! - Extracting `socket_id` from `pusher:connection_established` and detecting `pusher:ping`

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const PUSHER_PONG_FRAME: &str = r#"{"event":"pusher:pong","data":{}}"#;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PusherConfig {
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub app_key: String,
    #[serde(default)]
    pub app_secret: String,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_pusher_port")]
    pub port: String,
    #[serde(default = "default_pusher_scheme")]
    pub scheme: String,
    #[serde(default = "default_pusher_cluster")]
    pub cluster: String,
    #[serde(default)]
    pub channel: String,
    #[serde(default = "default_pusher_event")]
    pub event_name: String,
    #[serde(default = "default_presence_user_id")]
    pub presence_user_id: String,
    #[serde(default = "default_presence_user_info")]
    pub presence_user_info: String,
}

fn default_pusher_port() -> String {
    "443".to_string()
}

fn default_pusher_scheme() -> String {
    "https".to_string()
}

fn default_pusher_cluster() -> String {
    "mt1".to_string()
}

fn default_pusher_event() -> String {
    "client-message".to_string()
}

fn default_presence_user_id() -> String {
    "1".to_string()
}

fn default_presence_user_info() -> String {
    r#"{"name":"PhpWorkbench"}"#.to_string()
}

impl Default for PusherConfig {
    fn default() -> Self {
        Self {
            app_id: String::new(),
            app_key: String::new(),
            app_secret: String::new(),
            host: String::new(),
            port: default_pusher_port(),
            scheme: default_pusher_scheme(),
            cluster: default_pusher_cluster(),
            channel: String::new(),
            event_name: default_pusher_event(),
            presence_user_id: default_presence_user_id(),
            presence_user_info: default_presence_user_info(),
        }
    }
}

impl PusherConfig {
    pub fn uses_tls(&self) -> bool {
        let scheme = self.scheme.trim().to_ascii_lowercase();
        if scheme == "http" || scheme == "ws" {
            return false;
        }
        if scheme == "https" || scheme == "wss" {
            return true;
        }
        self.port.trim() == "443" || self.port.trim().is_empty()
    }

    pub fn normalized_host(&self) -> String {
        let raw = self.host.trim();
        if !raw.is_empty() {
            let without_scheme = raw
                .strip_prefix("wss://")
                .or_else(|| raw.strip_prefix("ws://"))
                .or_else(|| raw.strip_prefix("https://"))
                .or_else(|| raw.strip_prefix("http://"))
                .unwrap_or(raw);
            return without_scheme.trim_end_matches('/').to_string();
        }
        let cluster = self.cluster.trim();
        let cluster = if cluster.is_empty() { "mt1" } else { cluster };
        format!("ws-{cluster}.pusher.com")
    }

    pub fn http_host(&self) -> String {
        let raw = self.host.trim();
        if !raw.is_empty() {
            return self.normalized_host();
        }
        let cluster = self.cluster.trim();
        let cluster = if cluster.is_empty() { "mt1" } else { cluster };
        format!("api-{cluster}.pusher.com")
    }
}

/// Parse `PUSHER_*` / `REVERB_*` lines from a `.env` file or pasted text and merge into `target`.
/// Returns the number of recognized keys that were applied.
pub fn merge_pusher_env(target: &mut PusherConfig, contents: &str) -> usize {
    let mut matched = 0usize;
    let mut primary_set = [false; 7];

    for raw_line in contents.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim).unwrap_or(line);
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        let val = parse_env_value(raw_val);

        // Skip unresolved Laravel `.env` variable references like "${PUSHER_APP_KEY}"
        if val.contains("${") && val.contains('}') {
            continue;
        }

        let (slot, is_primary) = match key {
            "PUSHER_APP_ID" | "REVERB_APP_ID" => (0, true),
            "PUSHER_APP_KEY" | "REVERB_APP_KEY" => (1, true),
            "VITE_PUSHER_APP_KEY" | "VITE_REVERB_APP_KEY" | "MIX_PUSHER_APP_KEY" => (1, false),
            "PUSHER_APP_SECRET" | "REVERB_APP_SECRET" => (2, true),
            "PUSHER_HOST" | "REVERB_HOST" => (3, true),
            "VITE_PUSHER_HOST" | "VITE_REVERB_HOST" | "MIX_PUSHER_HOST" => (3, false),
            "PUSHER_PORT" | "REVERB_PORT" => (4, true),
            "VITE_PUSHER_PORT" | "VITE_REVERB_PORT" | "MIX_PUSHER_PORT" => (4, false),
            "PUSHER_SCHEME" | "REVERB_SCHEME" => (5, true),
            "VITE_PUSHER_SCHEME" | "VITE_REVERB_SCHEME" | "MIX_PUSHER_SCHEME" => (5, false),
            "PUSHER_APP_CLUSTER" => (6, true),
            "VITE_PUSHER_APP_CLUSTER" | "MIX_PUSHER_APP_CLUSTER" => (6, false),
            _ => continue,
        };

        if !is_primary && primary_set[slot] {
            continue;
        }
        if is_primary {
            primary_set[slot] = true;
        }

        match slot {
            0 => target.app_id = val,
            1 => target.app_key = val,
            2 => target.app_secret = val,
            3 => target.host = val,
            4 => target.port = val,
            5 => target.scheme = normalize_scheme(&val),
            6 => target.cluster = val,
            _ => unreachable!(),
        }
        matched += 1;
    }

    matched
}

fn parse_env_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        return trimmed[1..trimmed.len() - 1].to_string();
    }
    // Strip unquoted trailing inline comment (`value # comment`)
    if let Some(hash_idx) = trimmed.find(" #") {
        return trimmed[..hash_idx].trim().to_string();
    }
    trimmed.to_string()
}

fn normalize_scheme(scheme: &str) -> String {
    match scheme.trim().to_ascii_lowercase().as_str() {
        "http" | "ws" => "http".to_string(),
        "https" | "wss" => "https".to_string(),
        other if !other.is_empty() => other.to_string(),
        _ => "https".to_string(),
    }
}

/// Build the Pusher Protocol v7 WebSocket URL (`wss://` or `ws://`).
pub fn build_pusher_ws_url(cfg: &PusherConfig) -> Result<String, String> {
    let app_key = cfg.app_key.trim();
    if app_key.is_empty() {
        return Err("PUSHER_APP_KEY is required to build the Pusher WebSocket URL.".to_string());
    }

    let use_tls = cfg.uses_tls();
    let ws_scheme = if use_tls { "wss" } else { "ws" };
    let host = cfg.normalized_host();
    let port = cfg.port.trim();
    let port_part = if port.is_empty()
        || (use_tls && port == "443")
        || (!use_tls && port == "80")
        || host.contains(':')
    {
        String::new()
    } else {
        format!(":{port}")
    };

    Ok(format!(
        "{ws_scheme}://{host}{port_part}/app/{app_key}?protocol=7&client=phpworkbench&version=1.0&flash=false"
    ))
}

/// RFC 2104 HMAC-SHA256 returning lowercase hexadecimal digest.
pub fn hmac_sha256_hex(secret: &str, data: &str) -> String {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    let secret_bytes = secret.as_bytes();
    if secret_bytes.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(secret_bytes);
        key_block[..hashed.len()].copy_from_slice(&hashed);
    } else {
        key_block[..secret_bytes.len()].copy_from_slice(secret_bytes);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data.as_bytes());
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    hex::encode(outer.finalize())
}

/// RFC 1321 MD5 returning lowercase hexadecimal digest (used by Pusher HTTP API `body_md5`).
pub fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let off = i * 4;
            *word = u32::from_le_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }

        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }

        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    hex::encode(digest)
}

/// Sign a Pusher private or presence channel auth token (`"{app_key}:{signature}"`).
pub fn sign_pusher_channel_auth(
    app_key: &str,
    app_secret: &str,
    socket_id: &str,
    channel: &str,
    channel_data: Option<&str>,
) -> String {
    let string_to_sign = match channel_data {
        Some(data) => format!("{socket_id}:{channel}:{data}"),
        None => format!("{socket_id}:{channel}"),
    };
    let sig = hmac_sha256_hex(app_secret, &string_to_sign);
    format!("{app_key}:{sig}")
}

/// Build a `pusher:subscribe` JSON frame, automatically signing `private-*` and `presence-*` channels.
pub fn build_subscribe_frame(
    cfg: &PusherConfig,
    socket_id: Option<&str>,
    channel: &str,
) -> Result<String, String> {
    let channel = channel.trim();
    if channel.is_empty() {
        return Err("Channel name is required.".to_string());
    }

    let is_presence = channel.starts_with("presence-");
    let is_private = channel.starts_with("private-");

    if !is_presence && !is_private {
        return Ok(json!({
            "event": "pusher:subscribe",
            "data": {
                "channel": channel,
            }
        })
        .to_string());
    }

    let socket_id = socket_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "Waiting for socket_id from pusher:connection_established before signing private/presence channel.".to_string()
        })?;
    let app_key = cfg.app_key.trim();
    let app_secret = cfg.app_secret.trim();
    if app_key.is_empty() || app_secret.is_empty() {
        return Err(
            "PUSHER_APP_KEY and PUSHER_APP_SECRET are required to subscribe to private/presence channels."
                .to_string(),
        );
    }

    if is_presence {
        let user_id = if cfg.presence_user_id.trim().is_empty() {
            "1"
        } else {
            cfg.presence_user_id.trim()
        };
        let user_info: Value = serde_json::from_str(cfg.presence_user_info.trim())
            .unwrap_or_else(|_| json!({ "name": "PhpWorkbench" }));
        let channel_data = json!({
            "user_id": user_id,
            "user_info": user_info,
        })
        .to_string();
        let auth = sign_pusher_channel_auth(
            app_key,
            app_secret,
            socket_id,
            channel,
            Some(&channel_data),
        );
        Ok(json!({
            "event": "pusher:subscribe",
            "data": {
                "auth": auth,
                "channel": channel,
                "channel_data": channel_data,
            }
        })
        .to_string())
    } else {
        let auth = sign_pusher_channel_auth(app_key, app_secret, socket_id, channel, None);
        Ok(json!({
            "event": "pusher:subscribe",
            "data": {
                "auth": auth,
                "channel": channel,
            }
        })
        .to_string())
    }
}

/// Build a `pusher:unsubscribe` JSON frame.
pub fn build_unsubscribe_frame(channel: &str) -> Result<String, String> {
    let channel = channel.trim();
    if channel.is_empty() {
        return Err("Channel name is required.".to_string());
    }
    Ok(json!({
        "event": "pusher:unsubscribe",
        "data": {
            "channel": channel,
        }
    })
    .to_string())
}

/// Build a client event WebSocket frame (`client-*` on private/presence channels).
pub fn build_client_event_frame(
    channel: &str,
    event_name: &str,
    payload_text: &str,
) -> Result<String, String> {
    let channel = channel.trim();
    if channel.is_empty() {
        return Err("Channel name is required to send a client event.".to_string());
    }
    let raw_event = event_name.trim();
    if raw_event.is_empty() {
        return Err("Event name is required.".to_string());
    }
    let event = if raw_event.starts_with("client-") {
        raw_event.to_string()
    } else {
        format!("client-{raw_event}")
    };

    let trimmed_payload = payload_text.trim();
    let data: Value = if trimmed_payload.is_empty() {
        json!({})
    } else {
        serde_json::from_str(trimmed_payload)
            .unwrap_or_else(|_| Value::String(trimmed_payload.to_string()))
    };

    Ok(json!({
        "event": event,
        "channel": channel,
        "data": data,
    })
    .to_string())
}

/// Build a signed Pusher HTTP REST API event trigger request (`POST /apps/{app_id}/events`).
/// Returns `(signed_url, json_body)`.
pub fn build_pusher_http_trigger_request(
    cfg: &PusherConfig,
    channel: &str,
    event_name: &str,
    payload_text: &str,
    timestamp: u64,
) -> Result<(String, String), String> {
    let app_id = cfg.app_id.trim();
    let app_key = cfg.app_key.trim();
    let app_secret = cfg.app_secret.trim();
    let channel = channel.trim();
    let event_name = event_name.trim();

    if app_id.is_empty() || app_key.is_empty() || app_secret.is_empty() {
        return Err(
            "PUSHER_APP_ID, PUSHER_APP_KEY, and PUSHER_APP_SECRET are required to trigger HTTP events."
                .to_string(),
        );
    }
    if channel.is_empty() {
        return Err("Channel name is required.".to_string());
    }
    if event_name.is_empty() {
        return Err("Event name is required.".to_string());
    }

    let trimmed_payload = payload_text.trim();
    let data_string = if trimmed_payload.is_empty() {
        "{}".to_string()
    } else if let Ok(parsed) = serde_json::from_str::<Value>(trimmed_payload) {
        parsed.to_string()
    } else {
        trimmed_payload.to_string()
    };

    let body = json!({
        "name": event_name,
        "channels": [channel],
        "data": data_string,
    })
    .to_string();

    let body_md5 = md5_hex(body.as_bytes());
    let path = format!("/apps/{app_id}/events");
    let query = format!(
        "auth_key={app_key}&auth_timestamp={timestamp}&auth_version=1.0&body_md5={body_md5}"
    );
    let string_to_sign = format!("POST\n{path}\n{query}");
    let auth_signature = hmac_sha256_hex(app_secret, &string_to_sign);

    let use_tls = cfg.uses_tls();
    let http_scheme = if use_tls { "https" } else { "http" };
    let host = cfg.http_host();
    let port = cfg.port.trim();
    let port_part = if port.is_empty()
        || (use_tls && port == "443")
        || (!use_tls && port == "80")
        || host.contains(':')
    {
        String::new()
    } else {
        format!(":{port}")
    };

    let url = format!("{http_scheme}://{host}{port_part}{path}?{query}&auth_signature={auth_signature}");
    Ok((url, body))
}

/// Extract `socket_id` from an incoming `pusher:connection_established` frame.
pub fn extract_pusher_socket_id(frame: &str) -> Option<String> {
    let val: Value = serde_json::from_str(frame).ok()?;
    if val.get("event").and_then(Value::as_str) != Some("pusher:connection_established") {
        return None;
    }
    let data = val.get("data")?;
    if let Some(obj) = data.as_object() {
        return obj
            .get("socket_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
    }
    if let Some(raw_str) = data.as_str() {
        let nested: Value = serde_json::from_str(raw_str).ok()?;
        return nested
            .get("socket_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
    }
    None
}

/// Returns true if the incoming frame is a `pusher:ping` keep-alive event.
pub fn is_pusher_ping(frame: &str) -> bool {
    serde_json::from_str::<Value>(frame)
        .ok()
        .and_then(|v| v.get("event").and_then(Value::as_str).map(|s| s == "pusher:ping"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pusher_and_reverb_env_ignoring_vite_placeholders() {
        let env_text = r#"
            # Broadcasting config
            PUSHER_APP_ID=appid123
            PUSHER_APP_KEY="appkey123"
            PUSHER_APP_SECRET='appsecret123'
            PUSHER_HOST=ws.newsystems.pl
            PUSHER_PORT=443
            PUSHER_SCHEME=https
            PUSHER_APP_CLUSTER=mt1
            VITE_PUSHER_APP_KEY="${PUSHER_APP_KEY}"
            VITE_PUSHER_HOST="${PUSHER_HOST}"
        "#;

        let mut cfg = PusherConfig::default();
        let count = merge_pusher_env(&mut cfg, env_text);
        assert_eq!(count, 7);
        assert_eq!(cfg.app_id, "appid123");
        assert_eq!(cfg.app_key, "appkey123");
        assert_eq!(cfg.app_secret, "appsecret123");
        assert_eq!(cfg.host, "ws.newsystems.pl");
        assert_eq!(cfg.port, "443");
        assert_eq!(cfg.scheme, "https");
        assert_eq!(cfg.cluster, "mt1");

        let url = build_pusher_ws_url(&cfg).unwrap();
        assert_eq!(
            url,
            "wss://ws.newsystems.pl/app/appkey123?protocol=7&client=phpworkbench&version=1.0&flash=false"
        );
    }

    #[test]
    fn builds_ws_url_with_custom_port_and_cluster_fallback() {
        let cfg = PusherConfig {
            app_key: "reverb_key".into(),
            host: "127.0.0.1".into(),
            port: "8080".into(),
            scheme: "http".into(),
            ..Default::default()
        };
        assert_eq!(
            build_pusher_ws_url(&cfg).unwrap(),
            "ws://127.0.0.1:8080/app/reverb_key?protocol=7&client=phpworkbench&version=1.0&flash=false"
        );

        let cloud = PusherConfig {
            app_key: "cloud_key".into(),
            host: String::new(),
            port: "443".into(),
            scheme: "https".into(),
            cluster: "eu".into(),
            ..Default::default()
        };
        assert_eq!(
            build_pusher_ws_url(&cloud).unwrap(),
            "wss://ws-eu.pusher.com/app/cloud_key?protocol=7&client=phpworkbench&version=1.0&flash=false"
        );
    }

    #[test]
    fn hmac_sha256_matches_pusher_official_vector() {
        // Official Pusher auth docs vector:
        // key="278d425bdf160c739803", secret="7ad3773142a6692b25b8",
        // socket_id="1234.1234", channel="private-foobar"
        let auth = sign_pusher_channel_auth(
            "278d425bdf160c739803",
            "7ad3773142a6692b25b8",
            "1234.1234",
            "private-foobar",
            None,
        );
        assert_eq!(
            auth,
            "278d425bdf160c739803:58df8b0c36d6982b82c3ecf6b4662e34fe8c25bba48f5369f135bf843651c3a4"
        );
    }

    #[test]
    fn md5_matches_rfc_1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            md5_hex(b"abcdefghijklmnopqrstuvwxyz"),
            "c3fcd3d76192e4007dfb496cca67e13b"
        );
    }

    #[test]
    fn builds_private_and_presence_subscribe_frames() {
        let cfg = PusherConfig {
            app_key: "appkey123".into(),
            app_secret: "appsecret123".into(),
            presence_user_id: "42".into(),
            presence_user_info: r#"{"name":"Alex"}"#.into(),
            ..Default::default()
        };

        let public_frame: Value =
            serde_json::from_str(&build_subscribe_frame(&cfg, None, "orders").unwrap()).unwrap();
        assert_eq!(public_frame["event"], "pusher:subscribe");
        assert_eq!(public_frame["data"]["channel"], "orders");

        let private_frame: Value = serde_json::from_str(
            &build_subscribe_frame(&cfg, Some("123.456"), "private-orders").unwrap(),
        )
        .unwrap();
        assert_eq!(private_frame["data"]["channel"], "private-orders");
        assert!(
            private_frame["data"]["auth"]
                .as_str()
                .unwrap()
                .starts_with("appkey123:")
        );

        let presence_frame: Value = serde_json::from_str(
            &build_subscribe_frame(&cfg, Some("123.456"), "presence-chat").unwrap(),
        )
        .unwrap();
        assert_eq!(presence_frame["data"]["channel"], "presence-chat");
        assert!(
            presence_frame["data"]["channel_data"]
                .as_str()
                .unwrap()
                .contains("\"user_id\":\"42\"")
        );
    }

    #[test]
    fn builds_signed_http_event_trigger_request() {
        let cfg = PusherConfig {
            app_id: "appid123".into(),
            app_key: "appkey123".into(),
            app_secret: "appsecret123".into(),
            host: "ws.newsystems.pl".into(),
            port: "443".into(),
            scheme: "https".into(),
            ..Default::default()
        };

        let (url, body) = build_pusher_http_trigger_request(
            &cfg,
            "my-channel",
            "my-event",
            r#"{"hello":"world"}"#,
            1700000000,
        )
        .unwrap();

        assert!(url.starts_with("https://ws.newsystems.pl/apps/appid123/events?auth_key=appkey123&auth_timestamp=1700000000&auth_version=1.0&body_md5="));
        assert!(url.contains("&auth_signature="));
        let parsed_body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed_body["name"], "my-event");
        assert_eq!(parsed_body["channels"][0], "my-channel");
        assert_eq!(parsed_body["data"], r#"{"hello":"world"}"#);
    }

    #[test]
    fn extracts_socket_id_and_detects_ping() {
        let established = r#"{"event":"pusher:connection_established","data":"{\"socket_id\":\"98765.43210\",\"activity_timeout\":120}"}"#;
        assert_eq!(
            extract_pusher_socket_id(established).as_deref(),
            Some("98765.43210")
        );
        assert!(!is_pusher_ping(established));

        let ping = r#"{"event":"pusher:ping","data":{}}"#;
        assert!(is_pusher_ping(ping));
        assert_eq!(extract_pusher_socket_id(ping), None);
    }
}
