//! 读取 RSS：Mikan 的聚合 RSS、单番 RSS，以及其他站点的普通 RSS。

use anyhow::{Context, Result};
use regex::Regex;
use std::sync::LazyLock;

static RE_BGM_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:bgm\.tv|bangumi\.tv|chii\.in)/subject/(\d+)").unwrap());

/// 文本里出现的 Bangumi 条目；恰好一个不同的 ID 才返回。
pub fn single_bgm_link(text: &str) -> Option<u32> {
    let mut ids: Vec<u32> = RE_BGM_LINK
        .captures_iter(text)
        .filter_map(|c| c[1].parse().ok())
        .collect();
    ids.dedup();
    ids.sort_unstable();
    ids.dedup();
    (ids.len() == 1).then(|| ids[0])
}
use chrono::{DateTime, NaiveDate, NaiveDateTime};

#[derive(Debug, Clone)]
pub struct RawItem {
    pub guid: String,
    pub title: String,
    /// 剧集页链接（Mikan 是 /Home/Episode/<hash>）
    pub link: Option<String>,
    pub torrent_url: Option<String>,
    pub pub_date: Option<NaiveDate>,
    /// RSS 里的原始发布时间文本（用于统计及时性）
    pub pub_raw: Option<String>,
    pub source: String,
    /// 描述里带的 Bangumi 条目（萌番组等站点会附 bgm.tv 链接；只有一个时才算数）
    pub bgm_hint: Option<u32>,
    /// 设置里给这个 RSS 指定的 Bangumi 条目
    pub bound_subject: Option<u32>,
}

impl RawItem {
    /// Mikan 剧集页的 hash，即种子的 info-hash。
    pub fn mikan_hash(&self) -> Option<&str> {
        let link = self.link.as_deref()?;
        let u = reqwest::Url::parse(link).ok()?;
        if !u.host_str().is_some_and(crate::mikan::is_mikan_host)
            || !u.path().starts_with("/Home/Episode/")
        {
            return None;
        }
        let rest = link.split("/Home/Episode/").nth(1)?;
        let h = rest.split(['?', '#', '/']).next()?;
        (h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit())).then_some(h)
    }

    /// 发布时刻（Unix 秒）。Mikan 的时间不带时区，是北京时间。
    pub fn pub_ts(&self) -> Option<i64> {
        parse_ts(self.pub_raw.as_deref()?)
    }
}

fn parse_ts(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(d) = DateTime::parse_from_rfc2822(s) {
        return Some(d.timestamp());
    }
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(d.timestamp());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(d) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(d.and_utc().timestamp() - 8 * 3600);
        }
    }
    None
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    let s = s.trim();
    if let Ok(d) = DateTime::parse_from_rfc2822(s) {
        return Some(d.date_naive());
    }
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(d.date_naive());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(d) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(d.date());
        }
    }
    None
}

pub fn parse_rss(xml: &str, source: &str) -> Result<Vec<RawItem>> {
    let doc = roxmltree::Document::parse(xml).context("RSS 不是合法的 XML")?;
    let mut out = Vec::new();
    for item in doc.descendants().filter(|n| n.has_tag_name("item")) {
        let child_text = |name: &str| {
            item.children()
                .find(|c| c.tag_name().name() == name)
                .and_then(|c| c.text())
                .map(|s| s.trim().to_string())
        };
        let Some(title) = child_text("title") else {
            continue;
        };
        let link = child_text("link");
        let enclosure = item
            .children()
            .find(|c| c.has_tag_name("enclosure"))
            .and_then(|c| c.attribute("url"))
            .map(str::to_string);
        // Mikan 把发布时间放在 <torrent><pubDate>，普通 RSS 在 <pubDate>
        let pub_raw = item
            .descendants()
            .find(|c| c.tag_name().name() == "pubDate")
            .and_then(|c| c.text())
            .map(|s| s.trim().to_string());
        let pub_date = pub_raw.as_deref().and_then(parse_date);
        // nyaa 没有 enclosure，种子链接就是 <link>
        let enclosure = enclosure.or_else(|| {
            link.clone()
                .filter(|l| l.ends_with(".torrent") || l.contains("/download/"))
        });
        let bgm_hint = child_text("description")
            .as_deref()
            .and_then(single_bgm_link);
        let guid = child_text("guid")
            .or_else(|| enclosure.clone())
            .or_else(|| link.clone())
            .unwrap_or_else(|| title.clone());
        out.push(RawItem {
            guid,
            title,
            link,
            torrent_url: enclosure,
            pub_date,
            pub_raw,
            source: source.to_string(),
            bgm_hint,
            bound_subject: None,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mikan_item() {
        let xml = r#"<rss><channel><item><guid isPermaLink="false">【喵萌奶茶屋】[55][1080p][简日双语]</guid><link>https://mikanani.me/Home/Episode/947e5c3d8e5fc9ebb7da091ca1560447cdfb4d36</link><title>【喵萌奶茶屋】[55][1080p][简日双语]</title><torrent xmlns="https://mikanani.me/0.1/"><pubDate>2026-11-18T17:27:00</pubDate></torrent><enclosure type="application/x-bittorrent" length="1" url="https://mikanani.me/Download/20261118/947e5c3d8e5fc9ebb7da091ca1560447cdfb4d36.torrent" /></item></channel></rss>"#;
        let items = parse_rss(xml, "test").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].mikan_hash(),
            Some("947e5c3d8e5fc9ebb7da091ca1560447cdfb4d36")
        );
        assert_eq!(items[0].pub_date, NaiveDate::from_ymd_opt(2026, 11, 18));
        assert!(
            items[0]
                .torrent_url
                .as_deref()
                .unwrap()
                .ends_with(".torrent")
        );
    }

    #[test]
    fn mikan_hash_on_both_domains_only() {
        let it = |link: &str| RawItem {
            guid: String::new(),
            title: String::new(),
            link: Some(link.into()),
            torrent_url: None,
            pub_date: None,
            pub_raw: None,
            source: String::new(),
            bgm_hint: None,
            bound_subject: None,
        };
        let h = "947e5c3d8e5fc9ebb7da091ca1560447cdfb4d36";
        for link in [
            format!("https://mikanime.tv/Home/Episode/{h}"),
            format!("https://www.mikanani.me/Home/Episode/{h}?x=1"),
        ] {
            assert_eq!(it(&link).mikan_hash(), Some(h), "{link}");
        }
        assert_eq!(
            it(&format!("https://example.org/Home/Episode/{h}")).mikan_hash(),
            None
        );
        assert_eq!(
            it(&format!(
                "https://example.org/?u=mikanani.me/Home/Episode/{h}"
            ))
            .mikan_hash(),
            None
        );
    }

    #[test]
    fn nyaa_item_uses_link_as_torrent() {
        let xml = r#"<rss xmlns:nyaa="https://nyaa.si/xmlns/nyaa"><channel><item><title>[Gecko] Hitori No Shita - The Outcast - S06E26</title><link>https://nyaa.si/download/2123142.torrent</link><guid isPermaLink="true">https://nyaa.si/view/2123142</guid><pubDate>Fri, 19 Jun 2026 04:37:57 -0000</pubDate><nyaa:infoHash>ad6b</nyaa:infoHash></item></channel></rss>"#;
        let it = &parse_rss(xml, "nyaa").unwrap()[0];
        assert_eq!(
            it.torrent_url.as_deref(),
            Some("https://nyaa.si/download/2123142.torrent")
        );
        assert!(it.mikan_hash().is_none());
    }

    #[test]
    fn bgm_link_in_description() {
        let xml = r#"<rss><channel><item><title>x</title><description><![CDATA[<a href="https://anilist.co/anime/1">AniList</a> | <a href="https://bgm.tv/subject/630160">bangumi.tv</a>]]></description></item></channel></rss>"#;
        assert_eq!(parse_rss(xml, "moe").unwrap()[0].bgm_hint, Some(630160));
        assert_eq!(
            single_bgm_link("bgm.tv/subject/1 and bgm.tv/subject/2"),
            None
        );
    }

    #[test]
    fn rfc2822_date() {
        assert_eq!(
            parse_date("Wed, 18 Nov 2026 08:00:00 -0000"),
            NaiveDate::from_ymd_opt(2026, 11, 18)
        );
    }
}
