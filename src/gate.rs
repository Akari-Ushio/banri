//! 网页与 HTTP API 共用的访问边界；来源使用 TCP 对端，不信任转发头。

use crate::config::Secrets;
use anyhow::{Result, anyhow, ensure};
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, Method, StatusCode, Uri, header, uri::Authority},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::{
    hmac, pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::{
    net::{IpAddr, SocketAddr},
    num::NonZeroU32,
    path::PathBuf,
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

const ROUNDS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();
const MAX_PASSWORD_BYTES: usize = 1024;
static HASH_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
static PROXY_WARNED: AtomicBool = AtomicBool::new(false);

/// 验证通过的密码记一个 HMAC 指纹，之后同一密码不再跑 600k 轮的慢哈希：Basic 认证下浏览器
/// 每个请求都带密码，逐个慢哈希会让页面变慢、并发请求被 429。密钥每次启动随机生成、只在内存；
/// 指纹绑定当前的盐和摘要，改密码或清除后旧指纹自然失效。
static VERIFIED_KEY: LazyLock<hmac::Key> = LazyLock::new(|| {
    hmac::Key::generate(hmac::HMAC_SHA256, &SystemRandom::new()).expect("系统随机数不可用")
});
static VERIFIED: Mutex<Vec<hmac::Tag>> = Mutex::new(Vec::new());
const MAX_VERIFIED: usize = 8;

/// 版本化参数；V1 固定 600k 轮、16 字节随机盐、32 字节摘要，只保存盐和摘要。
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "scheme", rename_all = "snake_case")]
pub enum AccessPassword {
    Pbkdf2Sha256V1 { salt: [u8; 16], digest: [u8; 32] },
}

impl AccessPassword {
    fn hash(password: &[u8]) -> Result<Self> {
        let mut salt = [0; 16];
        SystemRandom::new()
            .fill(&mut salt)
            .map_err(|_| anyhow!("无法生成访问密码随机盐"))?;
        let mut digest = [0; 32];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            ROUNDS,
            &salt,
            password,
            &mut digest,
        );
        Ok(Self::Pbkdf2Sha256V1 { salt, digest })
    }

    fn fingerprint_message(&self, password: &[u8]) -> Vec<u8> {
        let Self::Pbkdf2Sha256V1 { salt, digest } = self;
        [&salt[..], &digest[..], password].concat()
    }

    /// 这个密码最近验证通过过（hmac::verify 常量时间比较）。
    fn remembered(&self, password: &[u8]) -> bool {
        let msg = self.fingerprint_message(password);
        let tags = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
        tags.iter().fold(false, |hit, tag| {
            hmac::verify(&VERIFIED_KEY, &msg, tag.as_ref()).is_ok() | hit
        })
    }

    fn remember(&self, password: &[u8]) {
        let tag = hmac::sign(&VERIFIED_KEY, &self.fingerprint_message(password));
        let mut tags = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
        if tags.len() >= MAX_VERIFIED {
            tags.remove(0);
        }
        tags.push(tag);
    }

    fn verify(&self, password: &[u8]) -> bool {
        match self {
            // ring::pbkdf2::verify 内部按常量时间比较等长派生摘要。
            Self::Pbkdf2Sha256V1 { salt, digest } => {
                pbkdf2::verify(pbkdf2::PBKDF2_HMAC_SHA256, ROUNDS, salt, password, digest).is_ok()
            }
        }
    }
}

pub fn validate_new_password(password: &str) -> Result<()> {
    ensure!(
        !password.trim().is_empty(),
        "请填写新访问密码；清除请使用清除按钮"
    );
    ensure!(password.len() <= MAX_PASSWORD_BYTES, "访问密码过长");
    Ok(())
}

pub async fn hash_password(password: String) -> Result<AccessPassword> {
    let slot = HASH_SLOTS
        .try_acquire()
        .map_err(|_| anyhow!("访问密码处理繁忙，请稍后重试"))?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        AccessPassword::hash(password.as_bytes())
    })
    .await?
}

fn basic_password(headers: &HeaderMap) -> Option<Vec<u8>> {
    let header = single_header(headers, header::AUTHORIZATION)
        .ok()
        .flatten()?;
    let (scheme, encoded) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Basic") || encoded.len() > 8192 {
        return None;
    }
    let decoded = STANDARD.decode(encoded.trim_start_matches(' ')).ok()?;
    let index = decoded.iter().position(|&b| b == b':')?;
    let pass = &decoded[index + 1..];
    (!pass.is_empty() && pass.len() <= MAX_PASSWORD_BYTES).then(|| pass.to_vec())
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [
            (
                header::WWW_AUTHENTICATE,
                "Basic realm=\"Banri\", charset=\"UTF-8\"",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        "请输入番之理访问密码（用户名随意）。",
    )
        .into_response()
}

fn has_proxy_headers(headers: &HeaderMap) -> bool {
    headers.keys().any(|name| {
        matches!(name.as_str(), "forwarded" | "x-real-ip" | "x-forwarded")
            || name.as_str().starts_with("x-forwarded-")
    })
}

pub fn is_local(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            matches!(
                (a, b),
                (127 | 10, _) | (172, 16..=31) | (192, 168) | (100, 64..=127) | (169, 254)
            )
        }
        IpAddr::V6(ip) => {
            ip.is_loopback() || matches!(ip.segments()[0], 0xfc00..=0xfdff | 0xfe80..=0xfebf)
        }
    }
}

fn single_header(headers: &HeaderMap, name: header::HeaderName) -> Result<Option<&str>, ()> {
    let values = headers.get_all(name);
    let mut values = values.iter();
    match (values.next(), values.next()) {
        (None, _) => Ok(None),
        (Some(value), None) => value.to_str().map(Some).map_err(|_| ()),
        _ => Err(()),
    }
}

fn endpoint(authority: &Authority, default_port: u16) -> Option<(&str, u16)> {
    if authority.host().is_empty() || authority.as_str().contains('@') {
        return None;
    }
    // Authority 允许无法转换为 u16 的端口，不能把这种端口当成省略。
    let port = match authority.as_str().get(authority.host().len()..) {
        Some("") => default_port,
        Some(suffix) => suffix.strip_prefix(':')?.parse().ok()?,
        None => return None,
    };
    Some((authority.host(), port))
}

fn check_same_site(request: &Request) -> Result<(), ()> {
    if request.method() != Method::POST {
        return Ok(());
    }
    let (source, is_origin) = match single_header(request.headers(), header::ORIGIN)? {
        Some(value) => (value, true),
        None => match single_header(request.headers(), header::REFERER)? {
            Some(value) => (value, false),
            None => return Ok(()),
        },
    };
    let uri = source.parse::<Uri>().map_err(|_| ())?;
    let default_port = match uri.scheme_str() {
        Some("http") => 80,
        Some("https") => 443,
        _ => return Err(()),
    };
    if is_origin
        && (source.contains('#') || uri.path_and_query().is_some_and(|p| p.as_str() != "/"))
    {
        return Err(());
    }
    let origin = uri.authority().ok_or(())?;
    let host = match single_header(request.headers(), header::HOST)? {
        Some(value) => value.parse::<Authority>().map_err(|_| ())?,
        None => request.uri().authority().cloned().ok_or(())?,
    };
    let (a_host, a_port) = endpoint(origin, default_port).ok_or(())?;
    let (b_host, b_port) = endpoint(&host, default_port).ok_or(())?;
    if a_host.eq_ignore_ascii_case(b_host) && a_port == b_port {
        Ok(())
    } else {
        Err(())
    }
}

pub async fn guard(State(data): State<PathBuf>, request: Request, next: Next) -> Response {
    let secrets = match Secrets::load(&data) {
        Ok(secrets) => secrets,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "无法读取访问控制配置，请在数据目录检查 secrets.json。",
            )
                .into_response();
        }
    };
    if secrets.access_password.is_none()
        && has_proxy_headers(request.headers())
        && !PROXY_WARNED.swap(true, Ordering::Relaxed)
    {
        eprintln!(
            "警告：检测到反向代理头且未设置访问密码。内网反代可能让外网访客通过来源检查，请在设置中启用访问密码。"
        );
    }
    if secrets.access_password.is_none()
        && !request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .is_some_and(|peer| is_local(peer.0.ip()))
    {
        return (
            StatusCode::FORBIDDEN,
            "番之理默认只允许内网访问；要从外网使用，请走 Tailscale / WireGuard，或设置访问密码。",
        )
            .into_response();
    }
    if check_same_site(&request).is_err() {
        return (
            StatusCode::FORBIDDEN,
            "请求来源与当前网页地址不一致，已拒绝修改。反代时请保留原始 Host。",
        )
            .into_response();
    }
    if let Some(stored) = secrets.access_password {
        let Some(password) = basic_password(request.headers()) else {
            return unauthorized();
        };
        if stored.remembered(&password) {
            let mut response = next.run(request).await;
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            return response;
        }
        let Ok(slot) = HASH_SLOTS.try_acquire() else {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, "1")],
                "访问密码验证繁忙，请稍后重试。",
            )
                .into_response();
        };
        let valid = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let ok = stored.verify(&password);
            if ok {
                stored.remember(&password);
            }
            ok
        })
        .await
        .unwrap_or(false);
        if !valid {
            return unauthorized();
        }
        let mut response = next.run(request).await;
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        return response;
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, middleware, routing::post};
    use tower::ServiceExt;

    #[test]
    fn verified_password_is_remembered_and_forgotten_on_change() {
        let first = AccessPassword::hash(b"key-one").unwrap();
        assert!(!first.remembered(b"key-one"));
        first.remember(b"key-one");
        assert!(first.remembered(b"key-one"));
        assert!(!first.remembered(b"key-two"));
        // 同一密码重新设置会换盐，旧指纹不再算数
        let again = AccessPassword::hash(b"key-one").unwrap();
        assert!(!again.remembered(b"key-one"));
    }

    #[test]
    fn salted_hash_round_trip_through_ring_verify() {
        let pass = "私人:key with spaces ";
        let first = AccessPassword::hash(pass.as_bytes()).unwrap();
        let second = AccessPassword::hash(pass.as_bytes()).unwrap();
        let a = serde_json::to_value(&first).unwrap();
        let b = serde_json::to_value(&second).unwrap();
        assert_ne!(a["salt"], b["salt"]);
        assert_ne!(a["digest"], b["digest"]);
        assert!(!a.to_string().contains(pass));
        let loaded: AccessPassword = serde_json::from_value(a).unwrap();
        // 覆盖生产代码走的 ring 常量时间验证路径，不做不稳定的计时断言。
        assert!(loaded.verify(pass.as_bytes()));
        assert!(!loaded.verify(pass.trim().as_bytes()));
        assert!(!loaded.verify("另一把钥匙".as_bytes()));
    }

    #[test]
    fn basic_username_is_ignored_and_proxy_headers_are_only_a_signal() {
        let mut headers = HeaderMap::new();
        let encoded = STANDARD.encode(":密码:with-colon");
        headers.insert(
            header::AUTHORIZATION,
            format!("bAsIc {encoded}").parse().unwrap(),
        );
        assert_eq!(
            basic_password(&headers),
            Some("密码:with-colon".as_bytes().to_vec())
        );
        headers.append(header::AUTHORIZATION, "Basic Zm9vOmJhcg==".parse().unwrap());
        assert!(basic_password(&headers).is_none());
        assert!(!has_proxy_headers(&headers));
        for name in [
            "forwarded",
            "x-real-ip",
            "x-forwarded-host",
            "x-forwarded-for",
        ] {
            headers.insert(name, "192.168.1.1".parse().unwrap());
            assert!(has_proxy_headers(&headers));
            headers.remove(name);
        }
    }

    #[test]
    fn source_ranges_and_mapped_ipv6() {
        for ip in [
            "127.255.255.255",
            "10.255.0.1",
            "172.16.0.0",
            "172.31.255.255",
            "192.168.0.1",
            "100.64.0.0",
            "100.127.255.255",
            "169.254.0.1",
            "::1",
            "fc00::1",
            "fdff::1",
            "fe80::1",
            "febf::1",
            "::ffff:192.168.0.1",
        ] {
            assert!(is_local(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "8.8.8.8",
            "0.0.0.0",
            "128.0.0.1",
            "172.15.255.255",
            "172.32.0.0",
            "192.169.0.1",
            "100.63.255.255",
            "100.128.0.0",
            "169.255.0.1",
            "::",
            "2001:4860::1",
            "fe7f::1",
            "fec0::1",
            "::ffff:8.8.8.8",
            "::192.168.0.1",
        ] {
            assert!(!is_local(ip.parse().unwrap()), "{ip}");
        }
    }

    fn request(host: &str, origin: Option<&str>, referer: Option<&str>) -> Request {
        let mut b = Request::builder()
            .method(Method::POST)
            .uri("/")
            .header(header::HOST, host);
        if let Some(value) = origin {
            b = b.header(header::ORIGIN, value);
        }
        if let Some(value) = referer {
            b = b.header(header::REFERER, value);
        }
        b.body(Body::empty()).unwrap()
    }

    #[test]
    fn post_checks_origin_first_and_then_referer() {
        for (host, origin, referer, ok) in [
            (
                "home:7893",
                Some("http://HOME:7893"),
                Some("https://elsewhere/"),
                true,
            ),
            (
                "home:7893",
                Some("http://home:7894"),
                Some("http://home:7893/"),
                false,
            ),
            (
                "home:7893",
                None,
                Some("http://home:7893/settings?x=1"),
                true,
            ),
            ("home:7893", None, Some("https://elsewhere/"), false),
            ("home:7893", None, None, true),
            ("home", Some("null"), None, false),
            ("home", Some("file://home"), None, false),
            ("home", Some("http://user@home"), None, false),
            ("home", Some("http://home/settings"), None, false),
            ("home:65536", Some("http://home"), None, false),
            ("home:443", Some("https://home"), None, true),
            ("[::1]:7893", Some("http://[::1]:7893"), None, true),
        ] {
            assert_eq!(
                check_same_site(&request(host, origin, referer)).is_ok(),
                ok,
                "{host} {origin:?} {referer:?}"
            );
        }
        let mut request = request("home", Some("http://home"), None);
        request
            .headers_mut()
            .append(header::ORIGIN, "http://home".parse().unwrap());
        assert!(check_same_site(&request).is_err());
        *request.method_mut() = Method::GET;
        assert!(check_same_site(&request).is_ok());
    }

    #[tokio::test]
    async fn middleware_filters_before_route() {
        let app = Router::new()
            .route("/", post(|| async { StatusCode::NO_CONTENT }))
            .layer(middleware::from_fn_with_state(
                std::env::temp_dir().join("banri-test-missing-auth-dir"),
                guard,
            ));
        for (peer, origin, expected) in [
            ("8.8.8.8:31337", None, StatusCode::FORBIDDEN),
            (
                "100.64.2.3:31337",
                Some("http://away"),
                StatusCode::FORBIDDEN,
            ),
            (
                "100.64.2.3:31337",
                Some("http://home"),
                StatusCode::NO_CONTENT,
            ),
        ] {
            let mut req = request("home", origin, None);
            req.extensions_mut()
                .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
            req.headers_mut()
                .insert("x-forwarded-for", "127.0.0.1".parse().unwrap());
            assert_eq!(app.clone().oneshot(req).await.unwrap().status(), expected);
        }
    }
}
