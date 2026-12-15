//! 内置通知：当前问题快照 -> SQLite 待发事件 -> 邮件/QQ 各自确认投递。
//! 所有状态持久化；进程重启只重试尚未确认的投递。

use crate::config::{Config, EmailConfig, QqConfig, Secrets};
use crate::store::{self, Store};
use crate::web;
use anyhow::{Context, Result, bail, ensure};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::Mutex;

const REMIND_SECS: i64 = 6 * 3600;
const QQ_LIMIT: usize = 1800; // 留出平台 2000 字上限的余量
static QQ_TOKEN: OnceLock<Mutex<Option<(String, String, i64)>>> = OnceLock::new();

fn safe_error(error: &anyhow::Error, secrets: &Secrets) -> String {
    let mut text = format!("{error:#}");
    for secret in [
        secrets.smtp_password.as_deref(),
        secrets.qq_app_secret.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|x| !x.is_empty())
    {
        text = text.replace(secret, "***");
    }
    // access_token 可能被异常的上游原样带回；按 JSON 字段名和 URL 参数名二次清洗。
    if let Ok(mut v) = serde_json::from_str::<Value>(&text) {
        for key in ["access_token", "clientSecret", "client_secret"] {
            if let Some(slot) = v.get_mut(key) {
                *slot = json!("***");
            }
        }
        text = v.to_string();
    }
    let token = QQ_TOKEN
        .get()
        .and_then(|lock| lock.try_lock().ok())
        .and_then(|guard| guard.as_ref().map(|(_, t, _)| t.clone()));
    if let Some(t) = token.filter(|t| !t.is_empty()) {
        text = text.replace(&t, "***");
    }
    crate::http::redact(&text).chars().take(600).collect()
}

fn parts(text: &str, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut part = String::new();
    for line in text.split_inclusive('\n') {
        if part.chars().count() + line.chars().count() > limit && !part.is_empty() {
            out.push(std::mem::take(&mut part));
        }
        for c in line.chars() {
            if part.chars().count() == limit {
                out.push(std::mem::take(&mut part));
            }
            part.push(c);
        }
    }
    if !part.is_empty() {
        out.push(part);
    }
    out
}

fn event_key(prefix: &str, ids: &[String], at: i64) -> String {
    let mut ids = ids.to_vec();
    ids.sort();
    format!("{prefix}:{at}:{}", store::rss_key(&ids.join("\n")))
}

fn queue_changes(store: &Store, snapshot: &Value, at: i64) -> Result<()> {
    let current: HashMap<String, (String, String)> = snapshot["problems"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            Some((
                p["id"].as_str()?.to_owned(),
                (
                    p["kind"].as_str()?.to_owned(),
                    p["title"].as_str()?.to_owned(),
                ),
            ))
        })
        .collect();
    let issued_at: HashMap<&str, i64> = snapshot["problems"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p["id"].as_str()?, p["since"].as_i64()?)))
        .collect();
    let old = store.notification_open()?;
    let old_ids: HashSet<&str> = old.iter().map(|p| p.id.as_str()).collect();
    let silent_holds = if old
        .iter()
        .any(|p| p.kind == "hold" && !current.contains_key(&p.id))
    {
        store.silent_hold_notice_ids()?
    } else {
        HashSet::new()
    };
    let silent_pushes = if old
        .iter()
        .any(|p| p.kind == "push_failed" && !current.contains_key(&p.id))
    {
        store.silent_push_notice_ids()?
    } else {
        HashSet::new()
    };
    let mut opened: Vec<String> = current
        .keys()
        .filter(|id| !old_ids.contains(id.as_str()))
        .cloned()
        .collect();
    opened.sort();
    let mut recovered = Vec::new();
    let mut recovered_keys = Vec::new();
    let mut to_close = Vec::new();
    let mut reminders = Vec::new();
    let mut to_remind = Vec::new();
    let mut reminder_ids = Vec::new();
    for p in &old {
        if !current.contains_key(&p.id) {
            if silent_holds.contains(&p.id)
                || silent_pushes.contains(&p.id)
                || crate::health::rss_issue_now_grouped(store, &p.id)?
            {
                // 问题只是转由依赖层跟踪；关闭旧的逐项通知，不误报恢复。
                store.notice_close(&p.id)?;
                continue;
            }
            recovered.push(resolved_line(store, p));
            recovered_keys.push(format!("{}:{}", p.id, p.since));
            to_close.push(p.id.clone());
        } else if at - p.reminded_at >= REMIND_SECS
            && (matches!(p.kind.as_str(), "rss_failed" | crate::qb::VERSION_ISSUE)
                || p.id == "dependency_network:qb"
                || (p.kind == "push_failed"
                    && snapshot["problems"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|v| {
                            v["id"] == p.id
                                && v["detail"]
                                    .as_str()
                                    .is_some_and(|d| d.contains("qB") || d.contains("qbittorrent"))
                        })))
        {
            reminders.push(p.title.clone());
            reminder_ids.push(format!("{}:{}", p.id, at / REMIND_SECS));
            to_remind.push(p.id.clone());
        }
    }
    if !opened.is_empty() {
        let body = format!(
            "番之理 出现 {} 个新问题：\n{}",
            opened.len(),
            opened
                .iter()
                .map(|id| current.get(id).unwrap().1.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        );
        // 事件先入库再标记为已观察，重启后未发的仍可补发。
        let keys: Vec<String> = opened
            .iter()
            .map(|id| {
                format!(
                    "{}:{}",
                    id,
                    issued_at.get(id.as_str()).copied().unwrap_or(at)
                )
            })
            .collect();
        store.queue_notice(&event_key("new", &keys, 0), "problem", &body, at)?;
        for id in opened {
            let (kind, title) = &current[&id];
            store.notice_open(&id, kind, title, at)?;
        }
    }
    if !recovered.is_empty() {
        recovered.sort();
        let body = format!(
            "番之理：{} 个问题已解除\n{}",
            recovered.len(),
            recovered.join("\n")
        );
        store.queue_notice(
            &event_key("resolved", &recovered_keys, 0),
            "recovered",
            &body,
            at,
        )?;
        for id in to_close {
            store.notice_close(&id)?;
        }
    }
    if !reminders.is_empty() {
        store.queue_notice(
            &event_key("reminder", &reminder_ids, 0),
            "reminder",
            &format!("持续故障（每 6 小时提醒）：\n{}", reminders.join("\n")),
            at,
        )?;
        for id in to_remind {
            store.notice_reminded(&id, at)?;
        }
    }
    Ok(())
}

/// 恢复通知的一条：先复述原问题，再说现在的状态，避免"已退订 · 已恢复"这种读起来矛盾的写法。
fn resolved_line(store: &Store, p: &store::NoticeOpen) -> String {
    let now = match p.kind.as_str() {
        "hold" => "已处理，不再挂起".to_string(),
        "push_failed" => "已重新推送成功或已处理".to_string(),
        "missing" => "不再缺集（已补上，或订阅已停）".to_string(),
        "stalled" => "已有新集发布，或订阅已停".to_string(),
        "rss_failed" => "RSS 已恢复正常读取".to_string(),
        crate::qb::VERSION_ISSUE => "当前 qB 配置的版本过旧提醒已解除".to_string(),
        crate::config::QB_PASSWORD_ISSUE => "当前 qB 配置的密码文件问题已解除".to_string(),
        crate::health::NETWORK_ISSUE => "连续网络故障状态已解除".to_string(),
        crate::mikan::PAGE_ISSUE => "Mikan 页面已恢复解析，或只剩零星失败".to_string(),
        "unsubscribed" => unsubscribed_now(store, &p.id),
        _ => "问题已不存在".to_string(),
    };
    format!("· 之前：{}\n  现在：{now}", p.title)
}

fn unsubscribed_now(store: &Store, id: &str) -> String {
    let mut it = id.split(':').skip(1).map(|x| x.parse::<u32>().ok());
    let (Some(Some(b)), Some(Some(g))) = (it.next(), it.next()) else {
        return "退订提醒已解除".into();
    };
    let sub = store.subscriptions().ok().and_then(|subs| {
        subs.into_iter()
            .find(|s| s.mikan_bangumi_id == b && s.subgroup_id == g)
    });
    match sub {
        Some(s) if s.unsubscribed_at.is_none() && !s.archived => {
            "正常收集中（重新出现在聚合 RSS，之前是误判）".into()
        }
        Some(s) if s.unsubscribed_ignored => "仍停止收集（已在工具里忽略这条提醒）".into(),
        _ => "已停止收集（订阅已删除或归档）".into(),
    }
}

fn build_email(cfg: &EmailConfig, body: &str) -> Result<Message> {
    Ok(Message::builder()
        .from(cfg.from.parse()?)
        .to(cfg.to.parse()?)
        .subject("番之理 通知")
        .body(body.to_string())?)
}

async fn send_email(cfg: &EmailConfig, secret: &str, body: &str) -> Result<()> {
    ensure!(
        matches!(cfg.encryption.as_str(), "ssl" | "starttls"),
        "SMTP 加密方式无效"
    );
    let message = build_email(cfg, body)?;
    let builder = if cfg.encryption == "ssl" {
        AsyncSmtpTransport::<Tokio1Executor>::relay(&cfg.server)?
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&cfg.server)?
    };
    let mut builder = builder
        .port(cfg.port)
        .timeout(Some(Duration::from_secs(25)));
    if !cfg.username.is_empty() {
        builder = builder.credentials(Credentials::new(cfg.username.clone(), secret.to_owned()));
    }
    tokio::time::timeout(Duration::from_secs(40), builder.build().send(message)).await??;
    Ok(())
}

fn qq_error(status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let code = v.get("code").or_else(|| v.get("err_code"));
    let message = v
        .get("message")
        .or_else(|| v.get("msg"))
        .and_then(Value::as_str)
        .unwrap_or("QQ 平台返回未知错误（响应内容已省略）");
    anyhow::anyhow!(
        "QQ 平台 HTTP {status}{}：{}",
        code.map(|c| format!(" / {c}")).unwrap_or_default(),
        message
    )
}

async fn qq_post(
    client: &reqwest::Client,
    url: &str,
    value: Value,
    token: Option<&str>,
) -> Result<Value> {
    for attempt in 0..3 {
        let mut request = client.post(url).json(&value);
        if let Some(token) = token {
            request = request.header("Authorization", format!("QQBot {token}"));
        }
        match request.send().await {
            Ok(response) => {
                let status = response.status();
                let text = response.text().await?;
                if status.is_success() {
                    let value: Value =
                        serde_json::from_str(&text).context("QQ 平台响应格式错误")?;
                    // 有些 HTTP 200 响应仍携带业务错误码。
                    if value
                        .get("code")
                        .and_then(Value::as_i64)
                        .is_some_and(|n| n != 0)
                        || value
                            .get("err_code")
                            .and_then(Value::as_i64)
                            .is_some_and(|n| n != 0)
                    {
                        return Err(qq_error(status, &text));
                    }
                    return Ok(value);
                }
                if status == reqwest::StatusCode::UNAUTHORIZED
                    || status == reqwest::StatusCode::FORBIDDEN
                    || (!status.is_server_error()
                        && status != reqwest::StatusCode::TOO_MANY_REQUESTS)
                    || attempt == 2
                {
                    return Err(qq_error(status, &text));
                }
            }
            Err(e) if attempt == 2 => return Err(e.without_url().into()),
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_secs(2 * (attempt + 1))).await;
    }
    bail!("QQ 投递重试次数已耗尽")
}

async fn qq_token(client: &reqwest::Client, cfg: &QqConfig, secret: &str) -> Result<String> {
    let fingerprint = store::rss_key(&format!("{}:{secret}", cfg.app_id));
    let cache = QQ_TOKEN.get_or_init(|| Mutex::new(None));
    let mut cached = cache.lock().await;
    let now = store::now();
    if let Some((id, token, expiry)) = cached.as_ref() {
        if id == &fingerprint && *expiry > now + 300 {
            return Ok(token.clone());
        }
    }
    let response = qq_post(
        client,
        "https://bots.qq.com/app/getAppAccessToken",
        json!({"appId":cfg.app_id, "clientSecret":secret}),
        None,
    )
    .await?;
    let token = response["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("QQ 平台未返回 access_token")?
        .to_string();
    let expires = response["expires_in"]
        .as_i64()
        .or_else(|| response["expires_in"].as_str().and_then(|s| s.parse().ok()))
        .context("QQ 平台未返回 expires_in")?;
    *cached = Some((fingerprint, token.clone(), now + expires.max(0)));
    Ok(token)
}

async fn send_qq(client: &reqwest::Client, cfg: &QqConfig, secret: &str, part: &str) -> Result<()> {
    let token = qq_token(client, cfg, secret).await?;
    let url = format!(
        "https://api.sgroup.qq.com/v2/users/{}/messages",
        cfg.user_openid
    );
    let value = qq_post(
        client,
        &url,
        json!({"content":" ", "msg_type":2, "markdown":{"content":part}}),
        Some(&token),
    )
    .await?;
    ensure!(
        value
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty()),
        "QQ 平台未返回消息 ID"
    );
    Ok(())
}

async fn deliver(
    data: &Path,
    store: &Store,
    channel: &str,
    key: Option<&str>,
    body: &str,
    part_start: usize,
    cfg: &Config,
    secrets: &Secrets,
    client: &reqwest::Client,
) -> Result<()> {
    let result = match channel {
        "email" => match &cfg.notify.email {
            Some(c) if c.username.is_empty() || secrets.smtp_password.is_some() => {
                send_email(c, secrets.smtp_password.as_deref().unwrap_or(""), body).await
            }
            _ => Err(anyhow::anyhow!("邮件通知配置或密码缺失")),
        },
        "qq" => match (&cfg.notify.qq, &secrets.qq_app_secret) {
            (Some(c), Some(p)) => {
                let mut result = Ok(());
                for (i, part) in parts(body, QQ_LIMIT).iter().enumerate().skip(part_start) {
                    if let Err(e) = send_qq(client, c, p, part).await {
                        result = Err(e);
                        break;
                    }
                    if let Some(key) = key {
                        store.notice_progress(channel, key, i + 1)?;
                    }
                }
                result
            }
            _ => Err(anyhow::anyhow!("QQ 通知配置或 AppSecret 缺失")),
        },
        _ => Err(anyhow::anyhow!("未知通知渠道")),
    };
    let error = result.as_ref().err().map(|e| safe_error(e, secrets));
    store.notice_result(channel, key, error.as_deref(), store::now())?;
    if let Some(e) = error {
        eprintln!("通知 {channel} 发送失败：{e}");
    }
    let _ = data;
    result
}

fn qq_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(12))
        .connect_timeout(Duration::from_secs(5))
        .build()
}

pub async fn tick(data: &Path, store: &Store, interval_min: u64) -> Result<()> {
    let cfg = Config::load_or_new(data)?;
    if cfg.notify.email.is_none() && cfg.notify.qq.is_none() {
        return Ok(());
    }
    let snapshot = web::status_snapshot(data, store, interval_min)?;
    let at = store::now();
    queue_changes(store, &snapshot, at)?;
    let secrets = Secrets::load(data)?;
    let client = qq_client()?;
    for channel in ["email", "qq"] {
        if (channel == "email" && cfg.notify.email.is_none())
            || (channel == "qq" && cfg.notify.qq.is_none())
        {
            continue;
        }
        for (key, body, part) in store.pending_notices(channel)? {
            let _ = deliver(
                data,
                store,
                channel,
                Some(&key),
                &body,
                part,
                &cfg,
                &secrets,
                &client,
            )
            .await;
        }
    }
    Ok(())
}

pub async fn test(data: &Path, store: &Store, channel: &str) -> Result<()> {
    let cfg = Config::load_or_new(data)?;
    let secrets = Secrets::load(data)?;
    let client = qq_client()?;
    deliver(
        data,
        store,
        channel,
        None,
        "番之理 测试通知：投递链路正常。",
        0,
        &cfg,
        &secrets,
        &client,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn email_uses_stub_transport_without_real_delivery() {
        use lettre::transport::stub::AsyncStubTransport;
        let cfg = EmailConfig {
            server: "127.0.0.1".into(),
            port: 465,
            encryption: "ssl".into(),
            username: "fake".into(),
            from: "example@example.org".into(),
            to: "recipient@example.org".into(),
        };
        let email = build_email(&cfg, "通知测试").unwrap();
        let subject = email
            .headers()
            .get::<lettre::message::header::Subject>()
            .unwrap()
            .as_ref()
            .to_string();
        assert!(subject.contains("番之理"));
        let stub = AsyncStubTransport::new_ok();
        stub.send(email).await.unwrap();
        let messages = stub.messages().await;
        assert_eq!(messages.len(), 1);
        assert!(messages[0].1.contains("Subject:"));
        assert_eq!(messages[0].0.to().len(), 1);
    }

    #[test]
    fn qq_chunks_preserve_text_and_limit() {
        let text = "中".repeat(4001);
        let chunks = parts(&text, QQ_LIMIT);
        assert_eq!(chunks.concat(), text);
        assert!(chunks.iter().all(|c| c.chars().count() <= QQ_LIMIT));
    }

    #[tokio::test]
    async fn qq_fake_server_rejects_and_surfaces_both_error_shapes() {
        use std::io::{Read, Write};
        for body in [
            r#"{"code":304001,"message":"不允许主动发送"}"#,
            r#"{"err_code":11244,"msg":"平台拒绝主动消息"}"#,
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/messages", listener.local_addr().unwrap());
            let expected = body.to_string();
            let thread = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut req = [0u8; 4096];
                let n = stream.read(&mut req).unwrap();
                let data = String::from_utf8_lossy(&req[..n]);
                assert!(data.contains("POST /messages"));
                let response = format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    expected.len(),
                    expected
                );
                stream.write_all(response.as_bytes()).unwrap();
            });
            let client = qq_client().unwrap();
            let error = qq_post(
                &client,
                &url,
                json!({"content":" ", "msg_type":2,
                "markdown":{"content":"测试"}}),
                Some("fake-token"),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(error.contains("401"));
            assert!(error.contains(if body.contains("304001") {
                "不允许主动发送"
            } else {
                "平台拒绝主动消息"
            }));
            assert!(!error.contains("fake-token"));
            thread.join().unwrap();
        }
    }

    #[test]
    fn successful_delivery_is_persisted_across_restart() {
        let path = std::env::temp_dir().join(format!("banri-notify-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let store = Store::open(&path).unwrap();
            store
                .queue_notice("issue:fixed", "problem", "示例问题", 100)
                .unwrap();
            store
                .notice_result("qq", Some("issue:fixed"), None, 101)
                .unwrap();
        }
        {
            let store = Store::open(&path).unwrap();
            assert!(store.pending_notices("qq").unwrap().is_empty());
            assert_eq!(
                store.notice_channel_status("qq").unwrap().unwrap().1,
                "发送成功"
            );
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn upgrading_legacy_network_holds_and_waiting_seeds_stays_quiet() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let at = crate::store::now();
        let record = |guid, kind, reason| {
            store
                .record(&crate::store::NewDecision {
                    guid,
                    kind,
                    reason,
                    source: "test",
                    title: guid,
                    torrent_url: None,
                    pub_date: None,
                    pub_raw: None,
                    mikan_bangumi_id: None,
                    subgroup_id: None,
                    bgm_subject_id: None,
                    bgm_episode_id: None,
                    parsed: None,
                    target: None,
                })
                .unwrap()
        };
        let legacy = "出错：请求失败：https://api.bgm.tv/v0/subjects/123: error sending request: client error (Connect)";
        for (guid, reason) in [
            ("legacy-resolved", legacy),
            ("legacy-not-seen", legacy),
            (
                "legacy-backoff",
                "出错：Bangumi 几分钟前连不上，这个条目还没有缓存",
            ),
            ("genuine", "出错：https://api.bgm.tv/subject/1 返回 404"),
            ("new-wait", "对不上集数"),
        ] {
            record(guid, "hold", Some(reason));
            store
                .notice_open(&format!("hold:{}", store::rss_key(guid)), "hold", guid, at)
                .unwrap();
        }
        assert_eq!(store.status_decisions().unwrap().len(), 2);
        assert_eq!(store.open_problems().unwrap().len(), 2);
        record("legacy-resolved", "skip", None);
        record("legacy-backoff", "wait_dependency", Some("等网络恢复"));
        record("new-wait", "wait_dependency", Some("等网络恢复"));
        assert!(!store.finally_decided("new-wait").unwrap());
        record("genuine", "skip", None);
        let push = record("push-wait", "download", None);
        store
            .notice_open(
                &format!("push_failed:{}", store::rss_key("push-wait")),
                "push_failed",
                "push-wait",
                at,
            )
            .unwrap();
        store
            .mark_push_error(
                push,
                &format!("{} qB 超时", crate::health::WAIT_PUSH_PREFIX),
            )
            .unwrap();
        assert!(store.status_decisions().unwrap().is_empty());
        queue_changes(&store, &json!({"problems":[]}), at + 1).unwrap();
        assert!(store.notification_open().unwrap().is_empty());
        let notices = store.pending_notices("qq").unwrap();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].1.contains("genuine"));
        assert!(
            !notices[0].1.contains("legacy")
                && !notices[0].1.contains("new-wait")
                && !notices[0].1.contains("push-wait")
        );
        record("new-wait", "skip", None);
        queue_changes(&store, &json!({"problems":[]}), at + 2).unwrap();
        assert_eq!(store.pending_notices("qq").unwrap().len(), 1);
    }

    #[test]
    fn queued_dependency_problem_and_recovery_each_emit_once() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let at = store::now();
        let active = json!({"problems":[{"id":"dependency_network:bangumi", "kind":"dependency_network", "title":"Bangumi 连不上", "since":at - 7300}]});
        let clear = json!({"problems":[]});
        for (i, snapshot) in [&active, &active, &clear, &clear].into_iter().enumerate() {
            queue_changes(&store, snapshot, at + i as i64).unwrap();
        }
        let notices = store.pending_notices("qq").unwrap();
        assert_eq!(notices.len(), 2);
        assert!(notices[0].1.contains("1 个新问题") && notices[0].1.contains("Bangumi 连不上"));
        assert!(notices[1].1.contains("连续网络故障状态已解除"));
    }

    #[test]
    fn queue_once_and_recovery_once_across_reopen() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let active = json!({"problems":[{"id":"hold:one", "kind":"hold", "title":"番名 第1集"}]});
        let clear = json!({"problems":[]});
        let t = crate::store::now(); // 一天以前的通知不再投递，所以用当前时间
        queue_changes(&store, &active, t).unwrap();
        queue_changes(&store, &active, t + 1).unwrap();
        assert_eq!(store.pending_notices("qq").unwrap().len(), 1);
        queue_changes(&store, &clear, t + 2).unwrap();
        queue_changes(&store, &clear, t + 3).unwrap();
        let pending = store.pending_notices("qq").unwrap();
        assert_eq!(pending.len(), 2);
        assert!(pending[1].1.contains("之前：番名 第1集"));
        assert!(pending[1].1.contains("现在："));
        store.notice_progress("qq", &pending[0].0, 1).unwrap();
        store
            .notice_result("qq", Some(&pending[0].0), Some("fake network"), 500)
            .unwrap();
        assert_eq!(store.pending_notices("qq").unwrap()[0].2, 1);
        store
            .notice_result("qq", Some(&pending[0].0), None, 501)
            .unwrap();
        assert_eq!(store.pending_notices("qq").unwrap().len(), 1);
    }
}
