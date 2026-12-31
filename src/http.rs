//! 共享的 HTTP 客户端：统一 UA、超时和重试。

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use std::time::Duration;

const UA: &str = concat!("banri/", env!("CARGO_PKG_VERSION"), " (self-hosted)");

/// 日志和报错里用的链接：把 token 之类的私密参数打码（Mikan 聚合 RSS 的 token 等于账号凭证）。
pub fn redact(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_string();
    };
    let q: Vec<String> = query
        .split('&')
        .map(|kv| match kv.split_once('=') {
            Some((k, _))
                if matches!(
                    k.to_ascii_lowercase().as_str(),
                    "token" | "key" | "passkey" | "apikey"
                ) =>
            {
                format!("{k}=***")
            }
            _ => kv.to_string(),
        })
        .collect();
    format!("{base}?{}", q.join("&"))
}

/// 只展示代理的来源地址；用户名、密码、路径和查询串不进入日志。
fn proxy_address_for_log(value: &str) -> Option<String> {
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let url = if value.contains("://") {
        reqwest::Url::parse(value).ok()?
    } else {
        reqwest::Url::parse(&format!("http://{value}")).ok()?
    };
    matches!(url.scheme(), "http" | "https").then(|| url.origin().ascii_serialization())
}

fn proxy_env(name: &str) -> Option<String> {
    std::env::var(name)
        .or_else(|_| std::env::var(name.to_ascii_lowercase()))
        .ok()
        .filter(|value| !value.is_empty())
}

/// 只报告环境配置，不探测连通性，也不替 reqwest 判定每个请求是否命中代理。
pub fn proxy_summary() -> String {
    let configured: Vec<_> = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"]
        .into_iter()
        .filter_map(|name| {
            let value = proxy_env(name)?;
            let address =
                proxy_address_for_log(&value).unwrap_or_else(|| "地址无效或协议不支持".into());
            Some(format!("{name}={address}"))
        })
        .collect();
    let summary = if configured.is_empty() {
        "外部 HTTP 请求未设代理".into()
    } else if std::env::var_os("REQUEST_METHOD").is_some() {
        "已设代理变量，但 reqwest 在 CGI 环境下忽略它们".into()
    } else {
        let exclusions = if proxy_env("NO_PROXY").is_some() {
            "，按 NO_PROXY 排除"
        } else {
            ""
        };
        format!(
            "外部 HTTP 请求代理配置：{}{exclusions}",
            configured.join("，")
        )
    };
    format!("{summary}；qB 和 QQ 直连")
}

/// 对方明确回了 4xx：请求本身有问题（比如条目不存在），不是网络或对方故障。
#[derive(Debug)]
pub struct ClientError(pub String);

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ClientError {}

/// 错误是不是明确拒绝（通常是 HTTP 4xx）。
pub fn is_client_error(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<ClientError>())
}

#[derive(Debug)]
pub struct UpstreamStatus(pub reqwest::StatusCode);
impl std::fmt::Display for UpstreamStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}", self.0)
    }
}
impl std::error::Error for UpstreamStatus {}

pub struct Http {
    client: reqwest::Client,
}

impl Http {
    pub fn new() -> Result<Self> {
        // reqwest 0.12 的环境变量匹配无需默认 feature；保留其按目标选择代理的逻辑。
        let client = reqwest::Client::builder()
            .user_agent(UA)
            .timeout(Duration::from_secs(45)) // nyaa 等站点的搜索 RSS 有时要十几秒
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Http { client })
    }

    pub async fn get_text(&self, url: &str) -> Result<String> {
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..3u64 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(attempt * 3)).await;
            }
            match self.client.get(url).send().await {
                Ok(r) if r.status().is_success() => return Ok(r.text().await?),
                // 4xx 重试也没用
                Ok(r) if r.status().is_client_error() => {
                    return Err(ClientError(format!("{} 返回 {}", redact(url), r.status())).into());
                }
                Ok(r) => last_err = Some(UpstreamStatus(r.status()).into()),
                Err(e) => last_err = Some(e.without_url().into()),
            }
        }
        Err(last_err.unwrap()).with_context(|| format!("请求失败：{}", redact(url)))
    }

    /// 下载种子文件等二进制内容；和 get_text 一样失败会重试（nyaa 偶尔 502）。
    pub async fn get_bytes(&self, url: &str) -> Result<Vec<u8>> {
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..3u64 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(attempt * 3)).await;
            }
            match self.client.get(url).send().await {
                Ok(r) if r.status().is_success() => {
                    return Ok(r
                        .bytes()
                        .await
                        .map_err(reqwest::Error::without_url)?
                        .to_vec());
                }
                Ok(r) if r.status().is_client_error() => {
                    return Err(ClientError(format!("{} 返回 {}", redact(url), r.status())).into());
                }
                Ok(r) => last_err = Some(UpstreamStatus(r.status()).into()),
                Err(e) => last_err = Some(e.without_url().into()),
            }
        }
        Err(last_err.unwrap()).with_context(|| format!("下载失败：{}", redact(url)))
    }

    pub async fn get_json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        let text = self.get_text(url).await?;
        serde_json::from_str(&text).context(crate::health::ParseFailure("解析 JSON 失败"))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn proxy_log_omits_credentials_and_other_url_parts() {
        use super::proxy_address_for_log;
        for (value, expected) in [
            (
                "http://user:p%40ss@192.168.1.2:7890/path?token=secret#fragment",
                Some("http://192.168.1.2:7890"),
            ),
            ("user:pass@[::1]:7890", Some("http://[::1]:7890")),
            (
                "https://user@proxy.example:8443",
                Some("https://proxy.example:8443"),
            ),
            ("http://user:secret@", None),
            ("http://user:secret\n@proxy.example", None),
            ("socks5h://user:secret@proxy.example:7890", None),
        ] {
            assert_eq!(proxy_address_for_log(value).as_deref(), expected);
        }
    }

    #[test]
    fn redacts_token() {
        assert_eq!(
            super::redact("https://mikanani.me/RSS/MyBangumi?token=abc%3d%3d"),
            "https://mikanani.me/RSS/MyBangumi?token=***"
        );
        let u = "https://mikanani.me/RSS/Bangumi?bangumiId=4104&subgroupid=370";
        assert_eq!(super::redact(u), u);
    }
}
