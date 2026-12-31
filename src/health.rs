//! 仅从真实请求记录依赖状态，缓存命中与退避不更新观测时间。

use crate::{
    http,
    store::{self, Store},
};
use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dependency {
    Mikan,
    MikanRss,
    Bangumi,
    Qb,
}

impl Dependency {
    pub fn key(self) -> &'static str {
        match self {
            Self::Mikan => "mikan",
            Self::MikanRss => "mikan_rss",
            Self::Bangumi => "bangumi",
            Self::Qb => "qb",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Mikan | Self::MikanRss => "Mikan",
            Self::Bangumi => "Bangumi",
            Self::Qb => "qB",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Network,
    Rejected,
    Parse,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub kind: Kind,
    pub summary: String,
}

impl Failure {
    pub fn network(summary: impl Into<String>) -> Self {
        Self {
            kind: Kind::Network,
            summary: summary.into(),
        }
    }
}

#[derive(Debug)]
pub struct DependencyError(pub Dependency, pub Failure);
impl std::fmt::Display for DependencyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}：{}", self.0.name(), self.1.summary)
    }
}
impl std::error::Error for DependencyError {}

#[derive(Debug)]
pub struct ParseFailure(pub &'static str);
impl std::fmt::Display for ParseFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for ParseFailure {}

pub(crate) fn classify(e: &anyhow::Error) -> Option<Failure> {
    let failure = |kind, summary: &str| {
        Some(Failure {
            kind,
            summary: summary.into(),
        })
    };
    if http::is_client_error(e) {
        return failure(Kind::Rejected, "对方拒绝请求（检查地址、权限或凭据）");
    }
    // anyhow 的带类型 context 需要从 anyhow::Error 上 downcast。
    if let Some(e) = e.downcast_ref::<ParseFailure>() {
        return failure(Kind::Parse, e.0);
    }
    let mut decode = false;
    for cause in e.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::*;
            if matches!(
                io.kind(),
                ConnectionReset
                    | ConnectionAborted
                    | BrokenPipe
                    | UnexpectedEof
                    | NotConnected
                    | TimedOut
            ) {
                return failure(Kind::Network, "响应读取中断");
            }
        }
        if let Some(e) = cause.downcast_ref::<http::UpstreamStatus>() {
            if e.0.is_server_error() {
                return failure(Kind::Network, &format!("服务端返回 HTTP {}", e.0.as_u16()));
            }
        }
        if cause.is::<tokio::time::error::Elapsed>() {
            return failure(Kind::Network, "请求超时");
        }
        if let Some(req) = cause.downcast_ref::<reqwest::Error>() {
            if req.is_timeout() {
                return failure(Kind::Network, "请求超时");
            }
            if req.is_connect() {
                return failure(Kind::Network, "连接失败（网络或 DNS）");
            }
            if req.is_body() || req.is_request() {
                return failure(Kind::Network, "连接中断或请求失败");
            }
            decode |= req.is_decode();
        }
    }
    if decode {
        return failure(Kind::Parse, "无法解码响应");
    }
    None
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Status {
    pub last_success: Option<i64>,
    pub last_failure: Option<i64>,
    pub failed_since: Option<i64>,
    pub network_since: Option<i64>,
    pub error: Option<Failure>,
}

fn key(dep: Dependency) -> String {
    format!("dependency:{}", dep.key())
}

pub fn load(store: &Store, dep: Dependency) -> Result<Status> {
    load_key(store, &key(dep))
}

fn load_key(store: &Store, key: &str) -> Result<Status> {
    store
        .cache_get_any(key)?
        .map_or_else(|| Ok(Status::default()), |s| Ok(serde_json::from_str(&s)?))
}

fn record(store: &Store, dep: Dependency, failure: Option<Failure>, at: i64) -> Result<()> {
    record_key(store, &key(dep), failure, at)
}

fn record_key(store: &Store, key: &str, failure: Option<Failure>, at: i64) -> Result<()> {
    let mut status = load_key(store, key)?;
    if let Some(failure) = failure {
        status.last_failure = Some(at);
        status.failed_since.get_or_insert(at);
        if failure.kind == Kind::Network {
            status.network_since.get_or_insert(at);
        } else {
            status.network_since = None;
        }
        status.error = Some(failure);
    } else {
        status.last_success = Some(at);
        status.failed_since = None;
        status.network_since = None;
        status.error = None;
    }
    store.cache_put(key, &serde_json::to_string(&status)?)
}

/// 保留原错误链；可分类的错误附上依赖和安全摘要，不写入 URL 或服务端正文。
pub fn observe<T>(store: &Store, dep: Dependency, result: Result<T>) -> Result<T> {
    match result {
        Ok(value) => {
            record(store, dep, None, store::now())?;
            Ok(value)
        }
        Err(error) => {
            let Some(failure) = classify(&error) else {
                return Err(error);
            };
            record(store, dep, Some(failure.clone()), store::now())?;
            Err(error.context(DependencyError(dep, failure)))
        }
    }
}

fn mikan_rss_key(url: &str) -> String {
    format!("dependency:mikan_rss:{}", store::rss_key(url))
}

pub fn is_mikan_rss(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(crate::mikan::is_mikan_host))
        .unwrap_or(false)
}

pub fn mikan_rss_status(store: &Store, url: &str) -> Result<Status> {
    load_key(store, &mikan_rss_key(url))
}

pub fn rss_issue_now_grouped(store: &Store, notice_id: &str) -> Result<bool> {
    match notice_id.strip_prefix("rss_failed:") {
        Some(hash) => Ok(load_key(store, &format!("dependency:mikan_rss:{hash}"))?
            .network_since
            .is_some()),
        None => Ok(false),
    }
}

pub fn observe_mikan_rss<T>(store: &Store, url: &str, result: Result<T>) -> Result<T> {
    let dep = Dependency::MikanRss;
    match &result {
        Ok(_) => record_key(store, &mikan_rss_key(url), None, store::now())?,
        Err(e) => {
            if let Some(failure) = classify(e) {
                record_key(store, &mikan_rss_key(url), Some(failure), store::now())?;
            }
        }
    }
    observe(store, dep, result)
}

pub fn dependency_error(e: &anyhow::Error) -> Option<&DependencyError> {
    e.downcast_ref()
}

pub fn is_network_error(e: &anyhow::Error) -> bool {
    dependency_error(e).is_some_and(|e| e.1.kind == Kind::Network)
}

pub const WAIT_PUSH_PREFIX: &str = "等依赖网络恢复：";
const NETWORK_GRACE: i64 = 2 * 3600;
pub const NETWORK_ISSUE: &str = "dependency_network";

pub struct Issue {
    pub id: String,
    pub kind: &'static str,
    pub title: String,
    pub since: i64,
}

#[derive(Serialize)]
pub struct Connection {
    pub id: &'static str,
    pub name: &'static str,
    pub state: &'static str,
    pub hint: Option<&'static str>,
    #[serde(flatten)]
    pub status: Status,
}

fn mikan_status<'a>(store: &Store, rss_urls: impl IntoIterator<Item = &'a str>) -> Result<Status> {
    let mut status = load(store, Dependency::Mikan)?;
    let mut active_at = status.error.as_ref().and(status.last_failure);
    for url in rss_urls.into_iter().filter(|url| is_mikan_rss(url)) {
        let rss = mikan_rss_status(store, url)?;
        status.last_success = status.last_success.max(rss.last_success);
        status.last_failure = status.last_failure.max(rss.last_failure);
        // 选当前仍失败的最近观测；其他 RSS 的成功不会盖住这个错误。
        if rss.error.is_some() && rss.last_failure > active_at {
            active_at = rss.last_failure;
            status.failed_since = rss.failed_since;
            status.network_since = rss.network_since;
            status.error = rss.error;
        }
    }
    if status.error.is_none() {
        if let Some((summary, since)) = crate::mikan::page_issue(store)? {
            status.error = Some(Failure {
                kind: Kind::Parse,
                summary,
            });
            status.failed_since = Some(since);
        }
    }
    Ok(status)
}

pub fn overview<'a>(
    store: &Store,
    has_qb: bool,
    rss_urls: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<Connection>> {
    let mikan = mikan_status(store, rss_urls)?;
    let bangumi = load(store, Dependency::Bangumi)?;
    let qb = if has_qb {
        load(store, Dependency::Qb)?
    } else {
        Status::default()
    };
    Ok([
        (Dependency::Mikan, mikan),
        (Dependency::Bangumi, bangumi),
        (Dependency::Qb, qb),
    ]
    .into_iter()
    .map(|(dep, status)| {
        let (state, hint) = if dep == Dependency::Qb && !has_qb {
            ("not_configured", None)
        } else if let Some(e) = &status.error {
            let hint = match (dep, e.kind) {
                (Dependency::Qb, _) => "检查 qB 地址、IP 白名单或账号。",
                (_, Kind::Parse) => "确认站点能正常返回页面或 API 数据，再看问题页。",
                (_, Kind::Rejected) => {
                    "确认地址可访问；检查网络或代理 HTTP(S)_PROXY，以及站点权限。"
                }
                (_, Kind::Network) => "检查网络或代理设置 HTTP(S)_PROXY。",
            };
            ("failed", Some(hint))
        } else if status.last_success.is_some() {
            ("ok", None)
        } else {
            ("unobserved", None)
        };
        Connection {
            id: dep.key(),
            name: dep.name(),
            state,
            hint,
            status,
        }
    })
    .collect())
}

impl Status {
    fn confirmed_network_failure(self, now: i64) -> Option<(i64, Failure)> {
        // 单次短暂故障后没有新请求时，只保留上次观测，不让时间流逝凭空升级成持续故障。
        let since = self.network_since?;
        (self.last_failure?.min(now).saturating_sub(since) > NETWORK_GRACE)
            .then_some((since, self.error?))
    }
}

pub fn network_issues<'a>(
    store: &Store,
    has_qb: bool,
    now: i64,
    rss_urls: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<Issue>> {
    let mut issues = Vec::new();
    let mut mikan_rss = None;
    for url in rss_urls.into_iter().filter(|url| is_mikan_rss(url)) {
        let status = mikan_rss_status(store, url)?;
        if let Some((since, failure)) = status.confirmed_network_failure(now) {
            if mikan_rss.as_ref().is_none_or(|(at, _)| since < *at) {
                mikan_rss = Some((since, failure));
            }
        }
    }
    for dep in [Dependency::Mikan, Dependency::Bangumi, Dependency::Qb] {
        if dep == Dependency::Qb && !has_qb {
            continue;
        }
        let status = load(store, dep)?;
        let mut current = status.confirmed_network_failure(now);
        // 逐源计时。某条 RSS 成功不会掩盖另一个地址或页面的网络故障。
        if dep == Dependency::Mikan
            && current
                .as_ref()
                .is_none_or(|(at, _)| mikan_rss.as_ref().is_some_and(|(rss_at, _)| rss_at < at))
        {
            current = mikan_rss.take();
        }
        if let Some((since, error)) = current {
            let clock = chrono::DateTime::from_timestamp(since, 0)
                .map(|t| {
                    t.with_timezone(&chrono::Local)
                        .format("%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_else(|| "时间未知".into());
            issues.push(Issue {
                id: format!("{NETWORK_ISSUE}:{}", dep.key()),
                kind: NETWORK_ISSUE,
                since,
                title: format!("{} 连不上（从 {clock} 起）：{}", dep.name(), error.summary),
            });
        }
    }
    Ok(issues)
}

/// 1.7 及更早的网络挂起没有结构化类型；仅匹配旧代码可辨认的传输错误。
pub fn is_legacy_network_hold(reason: &str) -> bool {
    let Some(reason) = reason.strip_prefix("出错：") else {
        return false;
    };
    if reason.starts_with("Bangumi 几分钟前连不上") {
        return true;
    }
    if reason.starts_with("请求失败：") {
        // 旧 HTTP 层给发送失败加了固定上下文，4xx / JSON 解码走的是别的分支。
        if reason.contains(": error sending request")
            || reason.contains(": operation timed out")
            || reason.contains(": client error (Connect)")
        {
            return true;
        }
        if let Some((_, status)) = reason.rsplit_once(" 返回 ") {
            return status
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u16>().ok())
                .is_some_and(|s| (500..600).contains(&s));
        }
    }
    reason.starts_with("error decoding response body:")
        && (reason.contains("timed out")
            || reason.contains("connection")
            || reason.contains("error reading a body"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependency_errors_are_classified_without_raw_response_or_url() {
        let transport = anyhow::Error::new(http::UpstreamStatus(reqwest::StatusCode::BAD_GATEWAY));
        assert_eq!(
            classify(&transport),
            Some(Failure::network("服务端返回 HTTP 502"))
        );
        let denied = anyhow::Error::new(http::ClientError(
            "http://user:pass@host/?token=secret 返回 403".into(),
        ));
        let failure = classify(&denied).unwrap();
        assert_eq!(failure.kind, Kind::Rejected);
        assert!(!failure.summary.contains("secret") && !failure.summary.contains("pass"));
        assert_eq!(
            classify(&anyhow::Error::new(ParseFailure("缺少标题")))
                .unwrap()
                .kind,
            Kind::Parse
        );
        assert!(classify(&anyhow::anyhow!("SQLite error")).is_none());
    }

    #[test]
    fn groups_only_after_two_hours_and_clears_on_real_success() {
        let st = Store::open(std::path::Path::new(":memory:")).unwrap();
        let d = Dependency::Bangumi;
        record(&st, d, Some(Failure::network("超时")), 100).unwrap();
        record(&st, d, Some(Failure::network("超时")), 500).unwrap();
        assert!(network_issues(&st, false, 7299, []).unwrap().is_empty());
        assert!(network_issues(&st, false, 7300, []).unwrap().is_empty());
        assert!(network_issues(&st, false, 9999, []).unwrap().is_empty());
        record(&st, d, Some(Failure::network("超时")), 7301).unwrap();
        let issues = network_issues(&st, false, 7301, []).unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].id, "dependency_network:bangumi");
        assert_eq!(issues[0].since, 100);
        record(&st, d, None, 7302).unwrap();
        assert!(network_issues(&st, false, 7302, []).unwrap().is_empty());
    }

    #[test]
    fn mikan_network_groups_across_rss_and_pages_without_cross_reset() {
        let st = Store::open(std::path::Path::new(":memory:")).unwrap();
        let a = "https://mikanani.me/RSS/MyBangumi?token=a";
        let b = "https://mikanime.tv/RSS/MyBangumi?token=b";
        record_key(&st, &mikan_rss_key(a), Some(Failure::network("超时")), 20).unwrap();
        record_key(&st, &mikan_rss_key(b), None, 100).unwrap();
        record(
            &st,
            Dependency::Mikan,
            Some(Failure::network("页面超时")),
            30,
        )
        .unwrap();
        // 更早开始但没有新观测的 RSS 不会覆盖已经确认的页面故障。
        record(
            &st,
            Dependency::Mikan,
            Some(Failure::network("页面超时")),
            7900,
        )
        .unwrap();
        assert_eq!(
            network_issues(&st, false, 7900, [a, b]).unwrap()[0].since,
            30
        );
        record_key(&st, &mikan_rss_key(a), Some(Failure::network("超时")), 8000).unwrap();
        let issues = network_issues(&st, false, 8000, [a, b]).unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(
            (issues[0].id.as_str(), issues[0].since),
            ("dependency_network:mikan", 20)
        );
        record(&st, Dependency::Mikan, None, 8001).unwrap();
        assert_eq!(network_issues(&st, false, 8001, [a, b]).unwrap().len(), 1);
        record_key(&st, &mikan_rss_key(a), None, 8002).unwrap();
        assert!(network_issues(&st, false, 8002, [a, b]).unwrap().is_empty());
    }

    #[test]
    fn records_real_observations_and_separate_network_window() {
        let st = Store::open(std::path::Path::new(":memory:")).unwrap();
        let d = Dependency::Bangumi;
        record(&st, d, None, 10).unwrap();
        record(&st, d, Some(Failure::network("超时")), 20).unwrap();
        record(&st, d, Some(Failure::network("连接失败")), 30).unwrap();
        let state = load(&st, d).unwrap();
        assert_eq!(
            (
                state.last_success,
                state.last_failure,
                state.failed_since,
                state.network_since
            ),
            (Some(10), Some(30), Some(20), Some(20))
        );
        record(
            &st,
            d,
            Some(Failure {
                kind: Kind::Rejected,
                summary: "403".into(),
            }),
            40,
        )
        .unwrap();
        let state = load(&st, d).unwrap();
        assert_eq!((state.failed_since, state.network_since), (Some(20), None));
        record(&st, d, None, 50).unwrap();
        let state = load(&st, d).unwrap();
        assert_eq!(
            (state.last_success, state.last_failure, state.failed_since),
            (Some(50), Some(40), None)
        );
        assert!(state.error.is_none());
    }
}
