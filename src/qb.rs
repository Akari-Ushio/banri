//! qBittorrent WebAPI（v5）。用于推送，以及低频版本探测。
//! 优先用 qB 的“IP 白名单免认证”；配了账号时登录一次复用会话，过期（403）才重新登录。

use crate::{
    health::{self, Dependency, ParseFailure},
    http::{ClientError, UpstreamStatus},
    store::Store,
};
use anyhow::{Context, Result};
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub struct Qb<'a> {
    store: Option<&'a Store>,
    client: reqwest::Client,
    base: String,
    creds: Option<(String, String)>,
    logged_in: AtomicBool,
}

#[derive(Debug, Deserialize)]
pub struct QbFile {
    pub index: u32,
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub struct QbTorrent {
    pub hash: String,
    pub state: String,
    pub progress: f64,
    pub save_path: String,
}

impl<'a> Qb<'a> {
    pub fn new(base: &str, creds: Option<(String, String)>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .cookie_store(true)
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Qb {
            store: None,
            client,
            base: base.trim_end_matches('/').to_string(),
            creds,
            logged_in: AtomicBool::new(false),
        })
    }

    pub fn tracked(mut self, store: &'a Store) -> Self {
        self.store = Some(store);
        self
    }

    pub fn observe<T>(&self, result: Result<T>) -> Result<T> {
        match self.store {
            Some(store) => health::observe(store, Dependency::Qb, result),
            None => result,
        }
    }

    async fn login(&self) -> Result<()> {
        let Some((u, p)) = &self.creds else {
            return Err(
                ClientError("qB 拒绝访问，且没有配置账号（检查 qB 的 IP 白名单）".into()).into(),
            );
        };
        let r = self
            .client
            .post(format!("{}/api/v2/auth/login", self.base))
            .header("Referer", &self.base)
            .form(&[("username", u.as_str()), ("password", p.as_str())])
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let status = r.status();
        if status.is_server_error() {
            return Err(UpstreamStatus(status)).context("qB 登录失败");
        }
        if status.is_client_error() {
            return Err(ClientError(format!("qB 登录失败（{status}）")).into());
        }
        let body = r.text().await.map_err(reqwest::Error::without_url)?;
        if !login_ok(status.as_u16(), &body) {
            return Err(ClientError(format!("qB 登录失败（{status}）")).into());
        }
        self.logged_in.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// 发请求；遇到 403 登录一次再重试。
    async fn send<T>(
        &self,
        build: impl Fn() -> reqwest::RequestBuilder,
        decode: impl FnOnce(String) -> Result<T>,
    ) -> Result<T> {
        self.observe(self.send_raw(build).await.and_then(decode))
    }

    async fn send_raw(&self, build: impl Fn() -> reqwest::RequestBuilder) -> Result<String> {
        for attempt in 0..2 {
            let r = build()
                .header("Referer", &self.base)
                .send()
                .await
                .map_err(reqwest::Error::without_url)?;
            if r.status() == reqwest::StatusCode::FORBIDDEN && attempt == 0 {
                self.login().await?;
                continue;
            }
            let status = r.status();
            if status.is_client_error() {
                return Err(ClientError(format!("qB 返回 {status}")).into());
            }
            if !status.is_success() {
                return Err(UpstreamStatus(status)).context("qB 请求失败");
            }
            return Ok(r.text().await.map_err(reqwest::Error::without_url)?);
        }
        unreachable!()
    }

    fn url(&self, path: &str) -> String {
        format!("{}/api/v2/{path}", self.base)
    }

    pub async fn version(&self) -> Result<AppVersion> {
        self.send(
            || self.client.get(self.url("app/version")),
            |body| parse_app_version(&body).context(ParseFailure("qB app/version 返回格式不对")),
        )
        .await
    }

    pub async fn torrent(&self, hash: &str) -> Result<Option<QbTorrent>> {
        self.send(
            || {
                self.client
                    .get(self.url("torrents/info"))
                    .query(&[("hashes", hash)])
            },
            |body| {
                let mut v: Vec<QbTorrent> = serde_json::from_str(&body)
                    .context(ParseFailure("qB torrents/info 返回格式不对"))?;
                Ok(v.pop())
            },
        )
        .await
    }

    /// 以暂停状态添加种子，指定保存目录，不创建子文件夹。
    pub async fn add_stopped(&self, torrent: &[u8], save_path: &str, tags: &str) -> Result<()> {
        self.send(
            || {
                let form = Form::new()
                    .part(
                        "torrents",
                        Part::bytes(torrent.to_vec()).file_name("t.torrent"),
                    )
                    .text("savepath", save_path.to_string())
                    .text("stopped", "true")
                    .text("contentLayout", "NoSubfolder")
                    .text("autoTMM", "false")
                    .text("tags", tags.to_string());
                self.client.post(self.url("torrents/add")).multipart(form)
            },
            |body| {
                if body.trim() == "Fails." {
                    return Err(ClientError("qB 拒绝添加种子".into()).into());
                }
                Ok(())
            },
        )
        .await
    }

    /// 添加磁力链接：拿到元数据（文件列表）后 qB 自动停下，等改好名再开始。
    pub async fn add_magnet(&self, magnet: &str, save_path: &str, tags: &str) -> Result<()> {
        self.send(
            || {
                let form = Form::new()
                    .text("urls", magnet.to_string())
                    .text("savepath", save_path.to_string())
                    .text("stopCondition", "MetadataReceived")
                    .text("contentLayout", "NoSubfolder")
                    .text("autoTMM", "false")
                    .text("tags", tags.to_string());
                self.client.post(self.url("torrents/add")).multipart(form)
            },
            |body| {
                if body.trim() == "Fails." {
                    return Err(ClientError("qB 拒绝添加磁力链接".into()).into());
                }
                Ok(())
            },
        )
        .await
    }

    pub async fn files(&self, hash: &str) -> Result<Vec<QbFile>> {
        self.send(
            || {
                self.client
                    .get(self.url("torrents/files"))
                    .query(&[("hash", hash)])
            },
            |body| {
                serde_json::from_str(&body).context(ParseFailure("qB torrents/files 返回格式不对"))
            },
        )
        .await
    }

    pub async fn rename_file(&self, hash: &str, old: &str, new: &str) -> Result<()> {
        self.send(
            || {
                self.client.post(self.url("torrents/renameFile")).form(&[
                    ("hash", hash),
                    ("oldPath", old),
                    ("newPath", new),
                ])
            },
            |_| Ok(()),
        )
        .await
    }

    pub async fn start(&self, hash: &str) -> Result<()> {
        self.send(
            || {
                self.client
                    .post(self.url("torrents/start"))
                    .form(&[("hashes", hash)])
            },
            |_| Ok(()),
        )
        .await
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct AppVersion {
    parts: Vec<u32>,
    label: String,
}

impl AppVersion {
    pub fn too_old(&self) -> bool {
        (self.parts[0], self.parts[1]) < (4, 6)
    }
}

fn parse_app_version(body: &str) -> Option<AppVersion> {
    let label = body.trim();
    let numbers = label.strip_prefix(['v', 'V']).unwrap_or(label);
    let parts: Vec<u32> = numbers
        .split('.')
        .map(|s| {
            s.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| s.parse().ok())
                .flatten()
        })
        .collect::<Option<_>>()?;
    (2..=4).contains(&parts.len()).then(|| AppVersion {
        parts,
        label: label.into(),
    })
}

pub const VERSION_ISSUE: &str = "qb_version";

fn version_key(url: &str) -> String {
    format!(
        "{VERSION_ISSUE}:{}",
        crate::store::rss_key(url.trim_end_matches('/'))
    )
}

pub fn version_issue(store: &crate::store::Store, url: &str) -> Result<Option<(String, i64)>> {
    Ok(store
        .status(&version_key(url))?
        .filter(|(message, _)| !message.is_empty()))
}

pub fn record_version(store: &crate::store::Store, url: &str, version: &AppVersion) -> Result<()> {
    let current = version_issue(store, url)?;
    if version.too_old() {
        let message = format!("qB 版本 {} 太旧，需要 4.6 以上", version.label);
        if current.as_ref().is_none_or(|(old, _)| old != &message) {
            store.set_status(&version_key(url), &message)?;
        }
    } else if current.is_some() {
        store.set_status(&version_key(url), "")?;
    }
    Ok(())
}

/// 登录是否成功：qB 4.x 返回 200 "Ok."；5.2 返回 204 空内容。失败是 200 "Fails." 或 401。
fn login_ok(status: u16, body: &str) -> bool {
    (200..300).contains(&status) && matches!(body.trim(), "Ok." | "")
}

#[cfg(test)]
mod login_tests {
    use super::*;

    #[test]
    fn version_parses_numeric_components() {
        for (text, old) in [
            ("v5.2.4.10", false),
            ("v4.5.2", true),
            ("v4.6.0", false),
            (" 4.10\n", false),
        ] {
            assert_eq!(parse_app_version(text).unwrap().too_old(), old);
        }
        for text in ["", "v4", "v4..6", "v4.+6", "<html>4.6</html>"] {
            assert!(parse_app_version(text).is_none(), "{text:?}");
        }
    }

    #[test]
    fn q_b_version_issue_persists_until_supported_version_is_observed() {
        let store = crate::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let url = "http://qb.local";
        let old = parse_app_version("v4.5.2").unwrap();
        record_version(&store, url, &old).unwrap();
        let issue = version_issue(&store, url).unwrap().unwrap();
        assert_eq!(issue.0, "qB 版本 v4.5.2 太旧，需要 4.6 以上");
        record_version(&store, "http://qb.local/", &old).unwrap();
        assert_eq!(version_issue(&store, url).unwrap(), Some(issue));
        assert!(
            version_issue(&store, "http://other.local")
                .unwrap()
                .is_none()
        );
        record_version(&store, url, &parse_app_version("v4.6.0").unwrap()).unwrap();
        assert!(version_issue(&store, url).unwrap().is_none());
    }

    #[test]
    fn login_responses() {
        assert!(super::login_ok(200, "Ok."));
        assert!(super::login_ok(204, ""));
        assert!(!super::login_ok(200, "Fails."));
        assert!(!super::login_ok(401, "Unauthorized"));
        assert!(!super::login_ok(403, ""));
    }
}
