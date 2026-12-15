//! Bangumi API：条目、剧集列表、关联条目。带过期时间缓存（规则见「缓存」一节）。

use crate::health::{self, Dependency, DependencyError, Failure, Kind};
use crate::http::Http;
use crate::store::{Store, now};
use anyhow::Result;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

pub const DEFAULT_API: &str = "https://api.bgm.tv";

fn normalize_api_base(value: &str) -> Result<String, &'static str> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(DEFAULT_API.into());
    }
    const INVALID: &str = "BANRI_BGM_API 须是无凭据、查询串和片段的 HTTP(S) 基础地址";
    if value.chars().any(|c| c.is_control()) {
        return Err(INVALID);
    }
    let url = reqwest::Url::parse(value).map_err(|_| INVALID)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(INVALID);
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

pub fn api_base() -> Result<&'static str> {
    static BASE: LazyLock<Result<String, &'static str>> =
        LazyLock::new(|| match std::env::var("BANRI_BGM_API") {
            Ok(value) => normalize_api_base(&value),
            Err(std::env::VarError::NotPresent) => Ok(DEFAULT_API.into()),
            Err(std::env::VarError::NotUnicode(_)) => Err("BANRI_BGM_API 不是有效的 UTF-8"),
        });
    BASE.as_deref().map_err(|msg| anyhow::anyhow!(msg))
}

fn api_url(base: &str, endpoint: &str) -> String {
    format!("{base}/v0/{endpoint}")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Images {
    #[serde(default)]
    pub large: String,
    #[serde(default)]
    pub common: String,
    #[serde(default)]
    pub medium: String,
    #[serde(default)]
    pub small: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subject {
    pub id: u32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub name_cn: String,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub platform: String,
    #[serde(rename = "type")]
    pub kind: u8,
    #[serde(default)]
    pub total_episodes: u32,
    /// 封面（界面显示用，直接引用 Bangumi 图床，不存本地）
    #[serde(default)]
    pub images: Option<Images>,
}

impl Subject {
    pub fn display_name(&self) -> &str {
        if self.name_cn.trim().is_empty() {
            &self.name
        } else {
            &self.name_cn
        }
    }
    pub fn is_series(&self) -> bool {
        matches!(self.platform.as_str(), "TV" | "WEB")
    }
}

/// 剧集类型：0 正片，1 SP，2 OP，3 ED，4 预告，5 MAD，6 其他。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Episode {
    pub id: u32,
    #[serde(rename = "type")]
    pub kind: u8,
    /// 网页上显示的编号
    pub sort: f64,
    /// 条目内从 1 开始的编号；非正片无意义
    #[serde(default)]
    pub ep: Option<f64>,
    #[serde(default)]
    pub airdate: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub name_cn: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Relation {
    pub id: u32,
    pub relation: String,
    #[serde(rename = "type")]
    pub kind: u8,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub name_cn: String,
}

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<T>,
    total: usize,
}

const HOUR: i64 = 3600;
const DAY: i64 = 86400;

// ---------------- 缓存 ----------------
//
// 判断（扫描）用 `subject` / `episodes` / `relations`：缓存没过期就用缓存，过期了联网重拉。
// 网页用 `subject_view` / `episodes_view`：有缓存就立刻出页面，过期的放到后台刷新，
// 只有完全没缓存（第一次见到的条目）才等联网。
// Bangumi 连不上（不是 4xx）之后的几分钟里一律只用缓存，免得每个条目都等一遍超时（一次约 40 秒）。

/// 连不上之后多久内不再联网
const DOWN_FOR: i64 = 5 * 60;
static DOWN_UNTIL: AtomicI64 = AtomicI64::new(0);
/// 正在后台刷新的缓存键：同一条目同时只刷新一次
static REFRESHING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

fn reachable() -> bool {
    DOWN_UNTIL.load(Ordering::Relaxed) <= now()
}

fn note_failure(e: &anyhow::Error) {
    if health::dependency_error(e).is_some_and(|error| error.1.kind == Kind::Network) {
        DOWN_UNTIL.store(now() + DOWN_FOR, Ordering::Relaxed);
    }
}

async fn fetch_json<T: DeserializeOwned>(http: &Http, store: &Store, url: &str) -> Result<T> {
    health::observe(store, Dependency::Bangumi, http.get_json(url).await)
}

/// 读缓存（不管过没过期）：内容和是否已过期
fn peek<T: DeserializeOwned>(
    store: &Store,
    key: &str,
    max_age: impl Fn(&T) -> i64,
) -> Result<Option<(T, bool)>> {
    Ok(store.cache_entry(key)?.and_then(|(v, at)| {
        let t: T = serde_json::from_str(&v).ok()?;
        let stale = at < now() - max_age(&t);
        Some((t, stale))
    }))
}

async fn cached<T: DeserializeOwned + Serialize>(
    http: &Http,
    store: &Store,
    key: &str,
    max_age: impl Fn(&T) -> i64,
    allow_stale: bool,
    fetch: impl AsyncFnOnce(&Http) -> Result<T>,
) -> Result<T> {
    let old = match peek(store, key, max_age)? {
        Some((t, false)) => return Ok(t),
        Some((t, true)) if allow_stale => Some(t),
        _ => None,
    };
    if !reachable() {
        return old.ok_or_else(|| {
            DependencyError(
                Dependency::Bangumi,
                Failure::network("暂处于退避期，这个条目还没有缓存"),
            )
            .into()
        });
    }
    match fetch(http).await {
        Ok(t) => {
            store.cache_put(key, &serde_json::to_string(&t)?)?;
            Ok(t)
        }
        // Bangumi 连不上或整段接口 502：有旧缓存就先用旧的，别让页面和判断跟着挂
        Err(e) => {
            note_failure(&e);
            if let Some(t) = old {
                eprintln!("Bangumi 请求失败，先用过期缓存（{key}）：{e:#}");
                return Ok(t);
            }
            Err(e)
        }
    }
}

/// 在后台刷新一个过期的缓存；Bangumi 刚连不上时不刷，同一个键正在刷时不重复刷。
fn refresh_later(key: String, fut: impl Future<Output = Result<()>> + Send + 'static) {
    if !reachable() || !REFRESHING.lock().unwrap().insert(key.clone()) {
        return;
    }
    tokio::spawn(async move {
        if let Err(e) = fut.await {
            eprintln!("后台刷新 Bangumi 缓存失败（{key}）：{e:#}");
        }
        REFRESHING.lock().unwrap().remove(&key);
    });
}

fn subject_key(id: u32) -> String {
    format!("bgm:subject:v2:{id}")
}

fn episodes_key(id: u32) -> String {
    format!("bgm:episodes:{id}")
}

pub async fn subject(http: &Http, store: &Store, id: u32) -> Result<Subject> {
    cached(
        http,
        store,
        &subject_key(id),
        |_| DAY,
        true,
        async |h: &Http| {
            fetch_json(h, store, &api_url(api_base()?, &format!("subjects/{id}"))).await
        },
    )
    .await
}

/// 网页用：有缓存就立刻用（过期的在后台刷新），完全没缓存才等联网。
pub async fn subject_view(http: &Arc<Http>, store: &Arc<Store>, id: u32) -> Result<Subject> {
    if let Some((s, stale)) = peek(store, &subject_key(id), |_| DAY)? {
        if stale {
            let (h, st) = (http.clone(), store.clone());
            refresh_later(subject_key(id), async move {
                subject(&h, &st, id).await.map(drop)
            });
        }
        return Ok(s);
    }
    subject(http, store, id).await
}

/// 剧集列表的缓存时间看播出状态：还在播的（有正片没播或刚播完两周内）几个小时就重拉，
/// 新集、改编号都在这时候；播完的基本不会再变，放一个月。
/// 判断时对不上集数还会用 30 分钟的缓存重拿（scan），所以这里不用太短。
fn episodes_ttl(eps: &[Episode]) -> i64 {
    let today = chrono::Local::now().date_naive();
    let mut main = eps.iter().filter(|e| e.kind == 0).peekable();
    if main.peek().is_none() {
        return 6 * HOUR;
    }
    let airing = main.any(|e| {
        match chrono::NaiveDate::parse_from_str(&e.airdate, "%Y-%m-%d") {
            Ok(d) => d >= today - chrono::Days::new(14),
            Err(_) => true, // 还没定播出日期
        }
    });
    if airing { 6 * HOUR } else { 30 * DAY }
}

pub async fn episodes(http: &Http, store: &Store, subject_id: u32) -> Result<Vec<Episode>> {
    fetch_episodes(http, store, subject_id, |e| episodes_ttl(e), true).await
}

/// 指定缓存最长多久。对不上集数时用较短的时间强制刷新（新番的集数列表可能刚补上）。
pub async fn episodes_max_age(
    http: &Http,
    store: &Store,
    subject_id: u32,
    max_age: i64,
) -> Result<Vec<Episode>> {
    // 集数对不上后要求新数据；网络失败不能用同一份旧列表断言「没有这集」。
    fetch_episodes(http, store, subject_id, |_| max_age, false).await
}

/// 网页用：有缓存就立刻用（过期的在后台刷新），完全没缓存才等联网。
pub async fn episodes_view(
    http: &Arc<Http>,
    store: &Arc<Store>,
    subject_id: u32,
) -> Result<Vec<Episode>> {
    if let Some((eps, stale)) = peek(store, &episodes_key(subject_id), |e: &Vec<Episode>| {
        episodes_ttl(e)
    })? {
        if stale {
            let (h, st) = (http.clone(), store.clone());
            refresh_later(episodes_key(subject_id), async move {
                episodes(&h, &st, subject_id).await.map(drop)
            });
        }
        return Ok(eps);
    }
    episodes(http, store, subject_id).await
}

async fn fetch_episodes(
    http: &Http,
    store: &Store,
    subject_id: u32,
    max_age: impl Fn(&Vec<Episode>) -> i64,
    allow_stale: bool,
) -> Result<Vec<Episode>> {
    cached(
        http,
        store,
        &episodes_key(subject_id),
        max_age,
        allow_stale,
        async |h: &Http| {
            let base = api_base()?;
            let mut all = Vec::new();
            loop {
                let url = api_url(
                    base,
                    &format!(
                        "episodes?subject_id={subject_id}&limit=100&offset={}",
                        all.len()
                    ),
                );
                let page: Page<Episode> = fetch_json(h, store, &url).await?;
                let got = page.data.len();
                all.extend(page.data);
                if got == 0 || all.len() >= page.total {
                    break;
                }
            }
            Ok(all)
        },
    )
    .await
}

pub async fn relations(http: &Http, store: &Store, subject_id: u32) -> Result<Vec<Relation>> {
    cached(
        http,
        store,
        &format!("bgm:relations:{subject_id}"),
        |_| 7 * DAY,
        true,
        async |h: &Http| {
            fetch_json(
                h,
                store,
                &api_url(api_base()?, &format!("subjects/{subject_id}/subjects")),
            )
            .await
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_base_supports_default_and_path_prefix() {
        assert_eq!(normalize_api_base("").unwrap(), DEFAULT_API);
        assert_eq!(
            normalize_api_base("https://api.bgm.tv/").unwrap(),
            DEFAULT_API
        );
        let base = normalize_api_base("  http://127.0.0.1:9000/bangumi///  ").unwrap();
        for endpoint in [
            "subjects/123",
            "subjects/123/subjects",
            "episodes?subject_id=123&offset=0",
        ] {
            assert_eq!(
                api_url(&base, endpoint),
                format!("http://127.0.0.1:9000/bangumi/v0/{endpoint}")
            );
        }
    }

    #[test]
    fn api_base_rejects_invalid_or_secret_bearing_values() {
        for value in [
            "mirror.invalid",
            "ftp://example.invalid",
            "http://",
            "https://u:p@example.invalid",
            "https://example.invalid/?token=secret",
            "https://example.invalid/#secret",
        ] {
            let error = normalize_api_base(value).unwrap_err();
            assert!(error.contains("BANRI_BGM_API"));
            assert!(!error.contains(value));
        }
    }

    fn ep(kind: u8, airdate: &str) -> Episode {
        Episode {
            id: 1,
            kind,
            sort: 1.0,
            ep: None,
            airdate: airdate.into(),
            name: String::new(),
            name_cn: String::new(),
        }
    }

    fn days_ago(n: i64) -> String {
        (chrono::Local::now().date_naive() - chrono::Duration::days(n))
            .format("%Y-%m-%d")
            .to_string()
    }

    #[test]
    fn episodes_ttl_by_airing_state() {
        // 还没有集数列表、没定播出日期、下周才播、刚播完：都算还在播
        assert_eq!(episodes_ttl(&[]), 6 * HOUR);
        assert_eq!(episodes_ttl(&[ep(0, &days_ago(100)), ep(0, "")]), 6 * HOUR);
        assert_eq!(episodes_ttl(&[ep(0, &days_ago(-7))]), 6 * HOUR);
        assert_eq!(
            episodes_ttl(&[ep(0, &days_ago(100)), ep(0, &days_ago(3))]),
            6 * HOUR
        );
        // 正片都播完很久了；SP 没定日期不影响
        assert_eq!(
            episodes_ttl(&[ep(0, &days_ago(100)), ep(0, &days_ago(30)), ep(1, "")]),
            30 * DAY
        );
    }
}
