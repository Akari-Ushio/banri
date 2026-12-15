//! 由 Mikan 剧集页查出番组和字幕组，由番组页查出 Bangumi 条目。结果永久缓存。

use crate::health::{self, Dependency, Kind, ParseFailure};
use crate::http::Http;
use crate::store::{MikanEpisode, Store};
use anyhow::{Context, Result, ensure};
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;

/// Mikan 的两个域名：mikanani.me 和大陆可直连的 mikanime.tv。番组、字幕组、剧集 hash 在两边一样。
const HOSTS: [&str; 2] = ["mikanani.me", "mikanime.tv"];
pub const DEFAULT_BASE: &str = "https://mikanani.me";

/// 是不是 Mikan 的域名（含 www.）。
pub fn is_mikan_host(host: &str) -> bool {
    let h = host.strip_prefix("www.").unwrap_or(host);
    HOSTS.iter().any(|m| h.eq_ignore_ascii_case(m))
}

/// 链接是 Mikan 的，且路径不分大小写等于 `path` 时返回解析后的链接。
pub fn mikan_url(url: &str, path: &str) -> Option<reqwest::Url> {
    let u = reqwest::Url::parse(url).ok()?;
    (u.host_str().is_some_and(is_mikan_host) && u.path().eq_ignore_ascii_case(path)).then_some(u)
}

/// 访问 Mikan 用的地址：跟随用户 RSS 用的域名（第一条 Mikan RSS 为准），没有就用 mikanani.me。
pub fn base_for<'a>(feed_urls: impl IntoIterator<Item = &'a str>) -> String {
    feed_urls
        .into_iter()
        .filter_map(|u| reqwest::Url::parse(u).ok())
        .find(|u| u.host_str().is_some_and(is_mikan_host))
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_else(|| DEFAULT_BASE.to_string())
}

static RE_SUB_RSS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"/RSS/Bangumi\?bangumiId=(\d+)&(?:amp;)?subgroupid=(\d+)").unwrap()
});
static RE_BANGUMI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/Home/Bangumi/(\d+)").unwrap());
static RE_GROUP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"/Home/PublishGroup/\d+"[^>]*>([^<]+)</a>"#).unwrap());
static RE_BGM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"bgm\.tv/subject/(\d+)").unwrap());
static RE_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<p class="bangumi-title">([^<]+)"#).unwrap());
static RE_ENTITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"&#(x[0-9a-fA-F]+|\d+);").unwrap());

/// Mikan 页面把中文写成 &#x836F; 这样的实体。
pub fn decode_entities(s: &str) -> String {
    let s = RE_ENTITY.replace_all(s, |c: &regex::Captures| {
        let v = &c[1];
        let n = if let Some(h) = v.strip_prefix('x') {
            u32::from_str_radix(h, 16).ok()
        } else {
            v.parse().ok()
        };
        n.and_then(char::from_u32)
            .map(String::from)
            .unwrap_or_default()
    });
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .trim()
        .to_string()
}

pub fn subgroup_rss(base: &str, bangumi_id: u32, subgroup_id: u32) -> String {
    format!("{base}/RSS/Bangumi?bangumiId={bangumi_id}&subgroupid={subgroup_id}")
}

pub const PAGE_ISSUE: &str = "mikan_page_structure";

#[derive(Default)]
pub struct PageRound {
    // 同一轮同一页只计一次；缓存命中不计，重复请求以最后一次实际结果为准。
    results: HashMap<String, PageResult>,
}

#[derive(PartialEq, Eq)]
enum PageResult {
    Valid,
    ParseFailure,
    OtherFailure,
}

impl PageRound {
    fn observe<T>(&mut self, store: &Store, page: String, result: Result<T>) -> Result<T> {
        let result = health::observe(store, Dependency::Mikan, result);
        self.results.insert(
            page,
            match &result {
                Ok(_) => PageResult::Valid,
                Err(e) if is_page_parse_error(e) => PageResult::ParseFailure,
                Err(_) => PageResult::OtherFailure,
            },
        );
        result
    }

    pub fn finish(&self, store: &Store) -> Result<bool> {
        let failed = self
            .results
            .values()
            .filter(|r| **r == PageResult::ParseFailure)
            .count();
        // 至少 3 个不同页面解析失败，且至少占实际页面请求的 1/2。
        let widespread = failed >= 3 && failed * 2 >= self.results.len();
        let was_widespread = page_issue(store)?.is_some();
        if widespread {
            if !was_widespread {
                store.set_status(PAGE_ISSUE, "Mikan 页面结构可能变了")?;
            }
            return Ok(true);
        }
        // 没有成功解析的页面时（缓存命中、断网或样本太少），不宣告已解除。
        if was_widespread && !self.results.values().any(|r| *r == PageResult::Valid) {
            return Ok(true);
        }
        if was_widespread {
            store.set_status(PAGE_ISSUE, "")?;
        }
        Ok(false)
    }
}

pub fn page_issue(store: &Store) -> Result<Option<(String, i64)>> {
    Ok(store
        .status(PAGE_ISSUE)?
        .filter(|(title, _)| !title.is_empty()))
}

pub fn is_page_parse_error(error: &anyhow::Error) -> bool {
    health::dependency_error(error)
        .is_some_and(|e| e.0 == Dependency::Mikan && e.1.kind == Kind::Parse)
}

pub async fn resolve_episode(
    http: &Http,
    store: &Store,
    base: &str,
    hash: &str,
    pages: &mut PageRound,
) -> Result<MikanEpisode> {
    if let Some(e) = store.mikan_episode(hash)? {
        return Ok(e);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let url = format!("{base}/Home/Episode/{hash}");
    let result = http
        .get_text(&url)
        .await
        .and_then(|html| episode_page(&html));
    let e = pages.observe(store, url, result)?;
    store.put_mikan_episode(hash, &e)?;
    Ok(e)
}

fn episode_page(html: &str) -> Result<MikanEpisode> {
    if let Some(c) = RE_SUB_RSS.captures(html) {
        return Ok(MikanEpisode {
            bangumi_id: c[1].parse().context(ParseFailure("剧集页番组编号无效"))?,
            subgroup_id: Some(c[2].parse().context(ParseFailure("剧集页字幕组编号无效"))?),
            subgroup_name: RE_GROUP.captures(html).map(|g| decode_entities(&g[1])),
        });
    }
    let c = RE_BANGUMI
        .captures(html)
        .context(ParseFailure("剧集页里找不到番组链接"))?;
    Ok(MikanEpisode {
        bangumi_id: c[1].parse().context(ParseFailure("剧集页番组编号无效"))?,
        subgroup_id: None,
        subgroup_name: None,
    })
}

/// 返回 (Bangumi 条目 ID, Mikan 上的番名)。
pub async fn resolve_bangumi(
    http: &Http,
    store: &Store,
    base: &str,
    bangumi_id: u32,
    pages: &mut PageRound,
) -> Result<(Option<u32>, Option<String>)> {
    if let Some(v) = store.mikan_bangumi(bangumi_id)? {
        return Ok(v);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let url = format!("{base}/Home/Bangumi/{bangumi_id}");
    let result = http
        .get_text(&url)
        .await
        .and_then(|html| bangumi_page(&html));
    let (subject, title) = pages.observe(store, url, result)?;
    store.put_mikan_bangumi(bangumi_id, subject, title.as_deref())?;
    Ok((subject, title))
}

fn bangumi_page(html: &str) -> Result<(Option<u32>, Option<String>)> {
    let subject = RE_BGM
        .captures(html)
        .map(|c| {
            c[1].parse()
                .context(ParseFailure("番组页 Bangumi 编号无效"))
        })
        .transpose()?;
    let title = RE_TITLE
        .captures(html)
        .map(|c| decode_entities(&c[1]))
        .filter(|t| !t.is_empty());
    ensure!(
        subject.is_some() || title.is_some(),
        ParseFailure("番组页里找不到番名或 Bangumi 链接")
    );
    // 找得到番名却没挂 Bangumi 链接是正常页面，仍让原来的判断提示处理。
    Ok((subject, title))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_failures_group_at_three_and_half_and_wait_for_positive_recovery() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let mut pages = PageRound::default();
        let observe = |pages: &mut PageRound, n, body| {
            let _ = pages.observe(&store, format!("episode-{n}"), episode_page(body));
        };
        for n in [1, 1, 2] {
            observe(&mut pages, n, "<html>登录后访问</html>");
        }
        assert!(!pages.finish(&store).unwrap()); // 同页重试不能抬高分子。
        observe(&mut pages, 3, "<html>改版</html>");
        for n in 4..=7 {
            observe(&mut pages, n, "<a href='/Home/Bangumi/12'>番组</a>");
        }
        assert!(!pages.finish(&store).unwrap()); // 3/7。
        pages.results.remove("episode-7");
        assert!(pages.finish(&store).unwrap()); // 3/6。
        let issue = page_issue(&store).unwrap().unwrap();
        assert!(PageRound::default().finish(&store).unwrap());
        assert_eq!(page_issue(&store).unwrap(), Some(issue));
        let mut recovery = PageRound::default();
        observe(&mut recovery, 1, "<a href='/Home/Bangumi/12'>番组</a>");
        assert!(!recovery.finish(&store).unwrap());
        assert!(page_issue(&store).unwrap().is_none());
    }

    #[test]
    fn recognizable_bangumi_page_without_bgm_link_is_not_parse_failure() {
        assert_eq!(
            bangumi_page(r#"<p class="bangumi-title">某一部番</p>"#).unwrap(),
            (None, Some("某一部番".into()))
        );
        assert!(bangumi_page("<html>登录后访问</html>").is_err());
    }

    #[test]
    fn entities() {
        assert_eq!(
            decode_entities("&#x836F;&#x5C4B; &#x7B2C;&#x4E09;&#x5B63;"),
            "药屋 第三季"
        );
        assert_eq!(decode_entities("A&amp;B"), "A&B");
    }

    #[test]
    fn both_domains_and_base_follows_feed() {
        assert!(is_mikan_host("mikanime.tv"));
        assert!(is_mikan_host("www.mikanani.me"));
        assert!(!is_mikan_host("mikanime.tv.example.org"));
        assert!(
            mikan_url(
                "https://mikanime.tv/RSS/MyBangumi?token=x",
                "/RSS/MyBangumi"
            )
            .is_some()
        );
        assert!(mikan_url("https://example.org/RSS/MyBangumi", "/RSS/MyBangumi").is_none());
        let feeds = [
            "https://nyaa.si/?page=rss",
            "https://mikanime.tv/RSS/MyBangumi?token=x",
            "https://mikanani.me/RSS/Bangumi?bangumiId=1&subgroupid=2",
        ];
        assert_eq!(base_for(feeds), "https://mikanime.tv");
        assert_eq!(base_for(["https://nyaa.si/?page=rss"]), DEFAULT_BASE);
        assert_eq!(
            subgroup_rss(&base_for(feeds), 4106, 382),
            "https://mikanime.tv/RSS/Bangumi?bangumiId=4106&subgroupid=382"
        );
    }

    #[test]
    fn subgroup_link() {
        let html = r#"<a href="/RSS/Bangumi?bangumiId=4106&subgroupid=382" class="mikan-rss">"#;
        let c = RE_SUB_RSS.captures(html).unwrap();
        assert_eq!((&c[1], &c[2]), ("4106", "382"));
    }
}
