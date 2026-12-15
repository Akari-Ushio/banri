//! 决定：把解析结果对到 Bangumi 的某一集，给出下载、跳过或挂起。
//! 除 `season_info` 需要联网外，其余都是纯函数。

use crate::bangumi::{self, Episode, Subject};
use crate::http::Http;
use crate::library::LibraryIndex;
use crate::parse::{Container, EpNo, EpisodeField, ParsedTitle, SubForm};
use crate::store::Store;
use anyhow::Result;
use chrono::NaiveDate;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Download {
        target: String,
    },
    Skip(String),
    WaitDependency(String),
    Hold {
        reason: String,
        proposed: Option<String>,
    },
}

impl Verdict {
    pub fn kind(&self) -> &'static str {
        match self {
            Verdict::Download { .. } => "download",
            Verdict::Skip(_) => "skip",
            Verdict::WaitDependency(_) => "wait_dependency",
            Verdict::Hold { .. } => "hold",
        }
    }
    pub fn hold(reason: impl Into<String>) -> Verdict {
        Verdict::Hold {
            reason: reason.into(),
            proposed: None,
        }
    }
}

// ---------------- 偏好 ----------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// 低于这个分辨率的跳过（标题里没写分辨率的不跳）
    pub min_resolution: u32,
    pub skip_preview: bool,
    /// 语言优先级，写法同 Langs::label()，如 "简日"、"简繁日"
    pub lang_order: Vec<String>,
    /// "内封" / "内嵌" / "外挂"
    pub sub_form_order: Vec<String>,
    /// "MKV" / "MP4"；标题里没写封装的排在最后
    pub container_order: Vec<String>,
    pub prefer_10bit: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        // 暂定顺序，等 Akari 拍板
        Prefs {
            min_resolution: 1080,
            skip_preview: true,
            lang_order: ["简日", "简繁日", "简繁", "简", "繁日", "繁"]
                .map(String::from)
                .to_vec(),
            sub_form_order: ["内封", "内嵌", "外挂"].map(String::from).to_vec(),
            container_order: ["MKV", "MP4"].map(String::from).to_vec(),
            prefer_10bit: true,
        }
    }
}

fn sub_form_label(f: Option<SubForm>) -> &'static str {
    match f {
        Some(SubForm::Muxed) => "内封",
        Some(SubForm::Hardsub) => "内嵌",
        Some(SubForm::External) => "外挂",
        None => "?",
    }
}

fn container_label(c: Option<Container>) -> &'static str {
    match c {
        Some(Container::Mkv) => "MKV",
        Some(Container::Mp4) => "MP4",
        None => "?",
    }
}

/// 数值越小越好。只在同一集有多个候选时用来挑选。
pub fn rank(p: &ParsedTitle, prefs: &Prefs) -> (usize, usize, usize, usize) {
    let pos = |list: &[String], v: &str| list.iter().position(|x| x == v).unwrap_or(list.len());
    let lang = pos(&prefs.lang_order, &p.langs.label());
    let form = pos(&prefs.sub_form_order, sub_form_label(p.sub_form));
    let container = pos(&prefs.container_order, container_label(p.container));
    let bit = match (prefs.prefer_10bit, p.bit_depth) {
        (true, Some(10)) => 0,
        (true, None) => 1,
        (true, _) => 2,
        (false, _) => 0,
    };
    (lang, form, container, bit)
}

/// 只看标题就能决定跳过的情况。
pub fn prefilter(p: &ParsedTitle, prefs: &Prefs) -> Option<Verdict> {
    if p.batch {
        return Some(Verdict::Skip("合集，第一版不处理".into()));
    }
    if p.preview && prefs.skip_preview {
        return Some(Verdict::Skip("先行版".into()));
    }
    if let Some(r) = p.resolution {
        if r < prefs.min_resolution {
            return Some(Verdict::Skip(format!(
                "{r}p 低于设定的 {}p",
                prefs.min_resolution
            )));
        }
    }
    None
}

// ---------------- 对集数 ----------------

fn airdate(e: &Episode) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(&e.airdate, "%Y-%m-%d").ok()
}

/// 本季编号相对“季内第几集”的偏移：最小整数编号 - 1。本季从 0 或 1 开始时为 0（没有第二种解释）。
pub fn season_offset(eps: &[Episode]) -> f64 {
    eps.iter()
        .filter(|e| e.kind == 0 && e.sort.fract() == 0.0)
        .map(|e| e.sort)
        .fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.min(x))))
        .map_or(0.0, |min| (min - 1.0).max(0.0))
}

/// 发布时间离放送多近，才算“刚播出的那一集”
const RECENT_DAYS: u64 = 14;

fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// 把标题里的集数对到 Bangumi 的某一集。
///
/// 同一个数字最多两种解释：网页上的连续序号（sort），或季内集数（ep）。不猜字幕组的习惯，
/// 每个种子单独拿 Bangumi 的事实核对（设计说明“关键决定 2”）：
/// 1. 发布时还没播出的排除；
/// 2. 只有一集是最近 14 天内播出的 → 就是它（在追的新番基本都靠这条定下来，字幕组中途换写法也不影响）；
/// 3. 标题里出现了某一集的集名 → 就是它；
/// 4. 仍有多个 → 挂起，不猜。
/// `SxxEyy` 是明写的季内集数，直接按季内集数认。
pub fn map_episode<'a>(
    p: &ParsedTitle,
    eps: &'a [Episode],
    pub_date: Option<NaiveDate>,
    raw_title: &str,
) -> Result<&'a Episode, String> {
    let n = match p.episode {
        EpisodeField::Single(n) => n,
        EpisodeField::Range(..) => return Err("标题是一段集数范围".into()),
        EpisodeField::Missing => return Err("标题里认不出集数".into()),
    };
    let numbers: Vec<EpNo> = std::iter::once(n).chain(p.alt_episode).collect();

    fn push<'b>(cands: &mut Vec<&'b Episode>, it: impl Iterator<Item = &'b Episode>) {
        for e in it {
            if !cands.iter().any(|c| c.id == e.id) {
                cands.push(e);
            }
        }
    }
    let by_sort = |kind: u8, num: EpNo| {
        eps.iter()
            .filter(move |e| e.kind == kind && EpNo::from_f64(e.sort) == Some(num))
    };
    // 季内集数：不用 Bangumi 的 ep 字段（它把第 0 集、.5 集也算进序号里，没有字幕组这么数），
    // 按这一季的编号自己算：本季最小整数编号算第 1 集；本季从第 0 集开始的，季内集数就等于编号
    let offset = season_offset(eps);
    let by_ep = move |num: EpNo| {
        // SP 里的 .5 集（如 65.5）也有季内写法（17.5）
        eps.iter().filter(move |e| {
            (e.kind == 0 || (e.kind == 1 && e.sort.fract() != 0.0))
                && offset > 0.0
                && EpNo::from_f64(e.sort - offset) == Some(num)
        })
    };
    let mut cands: Vec<&Episode> = Vec::new();
    for &num in &numbers {
        if p.season_hint.is_some() {
            push(&mut cands, by_ep(num));
        }
        if cands.is_empty() {
            push(&mut cands, by_sort(0, num));
            push(&mut cands, by_ep(num));
        }
        if cands.is_empty() {
            push(&mut cands, by_sort(1, num));
        }
    }

    let narrow = |cands: &mut Vec<&'a Episode>, keep: &dyn Fn(&Episode) -> bool| {
        let v: Vec<&Episode> = cands.iter().copied().filter(|e| keep(e)).collect();
        if !v.is_empty() {
            *cands = v;
        }
    };
    if cands.len() > 1 {
        if let Some(pd) = pub_date {
            // 1. 发布时还没播出的不可能是
            narrow(&mut cands, &|e| {
                airdate(e).is_none_or(|a| a <= pd + chrono::Days::new(1))
            });
            // 2. 刚播出的那一集
            if cands.len() > 1 {
                let recent: Vec<&Episode> = cands
                    .iter()
                    .copied()
                    .filter(|e| {
                        airdate(e).is_some_and(|a| a + chrono::Days::new(RECENT_DAYS) >= pd)
                    })
                    .collect();
                if recent.len() == 1 {
                    cands = recent;
                }
            }
        }
    }
    if cands.len() > 1 {
        // 3. 标题里出现了集名
        let t = norm(raw_title);
        let named: Vec<&Episode> = cands
            .iter()
            .copied()
            .filter(|e| {
                [&e.name_cn, &e.name]
                    .iter()
                    .map(|x| norm(x))
                    .any(|x| x.chars().count() >= 2 && t.contains(&x))
            })
            .collect();
        if named.len() == 1 {
            cands = named;
        }
    }
    match cands.as_slice() {
        [one] => Ok(one),
        [] => Err(format!("Bangumi 上找不到第 {n} 集")),
        many => Err(format!(
            "「{n}」有歧义，可能是 {}；发布时间和集名都没法确定是哪一集",
            many.iter()
                .map(|e| match e.kind {
                    0 if offset > 0.0 =>
                        format!("序号 {}（季内第 {} 集）", e.sort, e.sort - offset),
                    _ => format!("序号 {}", e.sort),
                })
                .collect::<Vec<_>>()
                .join(" 或 ")
        )),
    }
}

// ---------------- 季数和系列 ----------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeasonInfo {
    /// 系列文件夹名：沿用媒体库里已有的；没有时用第一部的名字
    pub series: String,
    pub season: u32,
    /// 系列第一部的 Bangumi 条目 ID
    pub root_id: u32,
}

static RE_SPLIT_COUR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)第\s*[2-9二三四]\s*部分|第\s*[2-9二三四]\s*クール|\bpart\s*[2-9]\b|分割")
        .unwrap()
});

pub fn is_split_cour(s: &Subject) -> bool {
    RE_SPLIT_COUR.is_match(&s.name_cn) || RE_SPLIT_COUR.is_match(&s.name)
}

/// 顺着“前传”往前追到第一部：系列名用第一部的名字，季数按 TV/WEB 条目计数（分割番不单独算一季）。
pub async fn season_info(
    http: &Http,
    store: &Store,
    lib: &LibraryIndex,
    subj: &Subject,
) -> Result<Result<SeasonInfo, String>> {
    // chain 只放 TV/WEB 的前传（计季用）；中间隔着的剧场版、OVA 可以穿过去，但不计季。
    // 例：为美好的世界献上祝福！第三季 ← 剧场版 红传说 ← 第二季
    let mut chain: Vec<Subject> = Vec::new();
    let mut seen = vec![subj.id];
    let mut cur = subj.id;
    for _ in 0..30 {
        let rels = bangumi::relations(http, store, cur).await?;
        let mut series = Vec::new();
        let mut others = Vec::new();
        for r in rels.iter().filter(|r| r.relation == "前传" && r.kind == 2) {
            let s = bangumi::subject(http, store, r.id).await?;
            if s.is_series() {
                series.push(s);
            } else {
                others.push(s);
            }
        }
        let next = match (series.len(), others.len()) {
            (1, _) => series.pop().unwrap(),
            (0, 1) => others.pop().unwrap(),
            (0, _) => break,
            _ => {
                let names: Vec<_> = series
                    .iter()
                    .map(|s| s.display_name().to_string())
                    .collect();
                return Ok(Err(format!("有多个前传：{}", names.join("、"))));
            }
        };
        if seen.contains(&next.id) {
            return Ok(Err("前传关系成环".into()));
        }
        seen.push(next.id);
        cur = next.id;
        if next.is_series() {
            chain.push(next);
        }
    }
    // 分割番（「第2部分」等）和前一部分算同一季：自己不加一，链上的分割番也不计数。
    // 例：无职转生第二季 第2部分 → 第 2 季，集数按 Bangumi 编号接着排（库里就是 S02E13–24）
    let own = if is_split_cour(subj) { 0 } else { 1 };
    let seasons = (own + chain.iter().filter(|s| !is_split_cour(s)).count() as u32).max(1);
    let root = chain.last().unwrap_or(subj);
    // 库里的 tvshow.nfo 记的不一定是第一部（如夏目友人帐记的是「柒」）：从第一部往后、最后是本季自己，逐个找
    let series = std::iter::once(root)
        .chain(chain.iter().rev())
        .chain(std::iter::once(subj))
        .find_map(|s| lib.folder_for(s.id))
        .map(str::to_string)
        .unwrap_or_else(|| root.display_name().to_string());
    Ok(Ok(SeasonInfo {
        series,
        season: seasons,
        root_id: root.id,
    }))
}

// ---------------- 目标路径 ----------------

/// 文件名里不能用的字符换成全角，保留原意（例如 1/2 → 1／2）。
pub fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| match c {
            '/' => '／',
            '\\' => '＼',
            ':' => '：',
            '*' => '＊',
            '?' => '？',
            '"' => '＂',
            '<' => '＜',
            '>' => '＞',
            '|' => '｜',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    s.trim().trim_end_matches('.').trim().to_string()
}

/// 目标路径（不含扩展名，扩展名推送时由种子里的文件决定）。
pub fn target(library: &str, info: &SeasonInfo, ep: &Episode) -> Verdict {
    let series = sanitize(&info.series);
    let Some(sort) = EpNo::from_f64(ep.sort) else {
        return Verdict::hold(format!("Bangumi 编号 {} 不规则", ep.sort));
    };
    let dir = format!("{library}/{series}/Season {s}", s = info.season);
    match (ep.kind, sort.whole()) {
        (0, Some(n)) => Verdict::Download {
            target: format!("{dir}/{series} S{s:02}E{n:02}", s = info.season),
        },
        // 正片里的 .5 集算正片，和库里已有的写法一致（如 S03E48.5），Jellyfin 的 Bangumi 插件能认
        // .5 集：正片里的算正片；SP 里的（如史莱姆第三季的 48.5）也照库里的先例 S03E48.5 放进本季文件夹，
        // Jellyfin 的 Bangumi 插件会认成插在第 48、49 集之间的特别篇
        (0 | 1, None) => {
            let t = sort.to_string();
            let (int, frac) = t.split_once('.').unwrap_or((&t, "0"));
            let int: u32 = int.parse().unwrap_or(0);
            Verdict::Download {
                target: format!("{dir}/{series} S{s:02}E{int:02}.{frac}", s = info.season),
            }
        }
        (1, Some(n)) => Verdict::Hold {
            reason: "特别篇（SP），放进 Season 0 的命名规则待和 Jellyfin 实测确认".into(),
            proposed: Some(format!("{library}/{series}/Season 0/{series} S00E{n:02}")),
        },
        _ => Verdict::hold(format!("Bangumi 剧集类型 {} 暂不处理", ep.kind)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 往缓存里塞假的 Bangumi 数据，season_info 就不用联网
    fn fake_bgm(store: &Store, subjects: &[(u32, &str, &str)], prequels: &[(u32, u32)]) {
        for (id, name, platform) in subjects {
            let v = serde_json::json!({"id": id, "name": name, "name_cn": name, "platform": platform, "type": 2});
            store
                .cache_put(&format!("bgm:subject:v2:{id}"), &v.to_string())
                .unwrap();
            let rels: Vec<_> = prequels
                .iter()
                .filter(|(a, _)| a == id)
                .map(|(_, b)| serde_json::json!({"id": b, "relation": "前传", "type": 2}))
                .collect();
            store
                .cache_put(
                    &format!("bgm:relations:{id}"),
                    &serde_json::Value::from(rels).to_string(),
                )
                .unwrap();
        }
    }

    #[tokio::test]
    async fn season_chain_passes_through_movies_and_finds_folder_by_any_part() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        // 第三季 ← 剧场版 ← 第二季 ← 第一季；库里的 tvshow.nfo 记的是第二季
        fake_bgm(
            &store,
            &[
                (1, "示例", "TV"),
                (2, "示例 第二季", "TV"),
                (5, "示例 剧场版", "剧场版"),
                (3, "示例 第三季", "TV"),
            ],
            &[(3, 5), (5, 2), (2, 1)],
        );
        let lib = LibraryIndex::from_pairs(&[(2, "示例番剧")]);
        let http = Http::new().unwrap();
        let s3 = bangumi::subject(&http, &store, 3).await.unwrap();
        let info = season_info(&http, &store, &lib, &s3)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(info.season, 3); // 剧场版不计季
        assert_eq!(info.root_id, 1);
        assert_eq!(info.series, "示例番剧");
    }
    use crate::parse::parse_title;

    fn e(id: u32, kind: u8, sort: f64, ep: Option<f64>, airdate: &str) -> Episode {
        Episode {
            id,
            kind,
            sort,
            ep,
            airdate: airdate.into(),
            name: String::new(),
            name_cn: String::new(),
        }
    }

    /// 药屋第三季：sort 49–60，ep 1–12
    fn kusuriya() -> Vec<Episode> {
        (0..12)
            .map(|i| {
                let d =
                    NaiveDate::from_ymd_opt(2026, 10, 2).unwrap() + chrono::Days::new(7 * i as u64);
                e(
                    1000 + i,
                    0,
                    49.0 + i as f64,
                    Some(1.0 + i as f64),
                    &d.to_string(),
                )
            })
            .collect()
    }

    fn d(s: &str) -> Option<NaiveDate> {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
    }

    #[test]
    fn continuous_numbering_matches_sort() {
        let p = parse_title("【喵萌奶茶屋】★10月新番★[药屋少女的呢喃][55][1080p][简日双语]");
        let eps = kusuriya();
        let got = map_episode(&p, &eps, d("2026-11-18"), "").unwrap();
        assert_eq!(got.sort, 55.0);
    }

    #[test]
    fn per_season_numbering_maps_via_ep() {
        let p = parse_title("[Nix-Raws] 药屋 S03E06 [CR WEB-DL 1080p AVC AAC][简繁内封]");
        let eps = kusuriya();
        assert_eq!(
            map_episode(&p, &eps, d("2026-11-07"), "").unwrap().sort,
            54.0
        );
        let p = parse_title("[XX] 药屋 - 06 [1080p][简繁内封]");
        assert_eq!(
            map_episode(&p, &eps, d("2026-11-07"), "").unwrap().sort,
            54.0
        );
    }

    #[test]
    fn ambiguity_resolved_by_airdate() {
        // sort 10–21 与 ep 1–12 重叠：标题写 11，可能是 sort 11（第 2 集）或 ep 11（sort 20）
        let eps: Vec<Episode> = (0..12)
            .map(|i| {
                let d =
                    NaiveDate::from_ymd_opt(2026, 1, 1).unwrap() + chrono::Days::new(7 * i as u64);
                e(i, 0, 10.0 + i as f64, Some(1.0 + i as f64), &d.to_string())
            })
            .collect();
        let p = parse_title("[XX] Show - 11 [1080p][简繁内封]");
        // 1 月 9 日发布：sort 20 那集还没播，只能是 sort 11
        assert_eq!(
            map_episode(&p, &eps, d("2026-01-09"), "").unwrap().sort,
            11.0
        );
    }

    /// 前一季只有 6 集：这一季序号 7–18、季内 1–12，7–12 两种解释都说得通
    fn overlapping() -> Vec<Episode> {
        (0..12)
            .map(|i| {
                let d =
                    NaiveDate::from_ymd_opt(2026, 1, 1).unwrap() + chrono::Days::new(7 * i as u64);
                e(
                    500 + i,
                    0,
                    7.0 + i as f64,
                    Some(1.0 + i as f64),
                    &d.to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn episode_zero_season_has_no_second_reading() {
        // 无职转生第二季：编号 0–12；Bangumi 的 ep 字段是 1–13（把第 0 集算成第 1 个）
        let eps: Vec<Episode> = (0..13)
            .map(|i| {
                e(
                    700 + i,
                    0,
                    i as f64,
                    Some(i as f64 + 1.0),
                    &format!("2026-0{}-0{}", 1 + i / 9, 1 + i % 9),
                )
            })
            .collect();
        assert_eq!(season_offset(&eps), 0.0);
        let p = parse_title("[LoliHouse] 无职转生Ⅱ - 08 [WebRip 1080p][简繁内封字幕]");
        assert_eq!(
            map_episode(&p, &eps, d("2026-09-01"), "").unwrap().sort,
            8.0
        );
    }

    #[test]
    fn half_episode_does_not_shift_local_numbers() {
        // 编号 13–24，中间夹一个 18.5：季内第 7 集仍是编号 19
        let mut eps: Vec<Episode> = (13..=24)
            .map(|i| e(i, 0, i as f64, None, "2026-01-01"))
            .collect();
        eps.push(e(99, 0, 18.5, None, "2026-01-01"));
        assert_eq!(season_offset(&eps), 12.0);
        let p = parse_title("[XX] Show - 07 [1080p]");
        assert_eq!(map_episode(&p, &eps, None, "").unwrap().sort, 19.0);
    }

    #[test]
    fn sp_half_episode_local_and_target() {
        // 史莱姆第三季：正片 49–72，SP 48.5、65.5；字幕组写 “17.5” = 65.5 - 48
        let mut eps: Vec<Episode> = (49..=72)
            .map(|i| e(i, 0, i as f64, None, "2024-04-05"))
            .collect();
        eps.push(e(1000, 1, 48.5, None, "2024-03-30"));
        eps.push(e(1001, 1, 65.5, None, "2024-08-01"));
        let p = parse_title("[XX] Slime 3rd Season - 17.5 [1080p]");
        let got = map_episode(&p, &eps, None, "").unwrap();
        assert_eq!(got.id, 1001);
        let p = parse_title("[Up to 21°C] Slime 3rd Season - 48.5 (CR 1920x1080 AVC AAC MKV)");
        let sp = map_episode(&p, &eps, None, "").unwrap();
        let info = SeasonInfo {
            series: "史莱姆".into(),
            season: 3,
            root_id: 1,
        };
        assert_eq!(
            target("/m", &info, sp),
            Verdict::Download {
                target: "/m/史莱姆/Season 3/史莱姆 S03E48.5".into()
            }
        );
    }

    #[test]
    fn group_switching_style_mid_season() {
        // 同一个字幕组中途换写法：每个种子单独看放送时间，都能认对
        let eps = overlapping(); // 序号 7–18，季内 1–12，第 k 集在 1 月 1 日后第 k-1 周播出
        // 第 4 集刚播出（1-22）时发布，标题写 “10” → 只能是序号 10（季内第 10 集还没播）
        let p = parse_title("[XX] Show - 10 [1080p][简繁内封]");
        assert_eq!(
            map_episode(&p, &eps, d("2026-01-23"), "").unwrap().sort,
            10.0
        );
        // 后来换成按季编号：第 10 集刚播出（3-05）时发布，标题也写 “10” → 季内第 10 集，序号 16
        assert_eq!(
            map_episode(&p, &eps, d("2026-03-06"), "").unwrap().sort,
            16.0
        );
    }

    #[test]
    fn backfill_uses_episode_name_or_holds() {
        let mut eps = overlapping();
        eps[3].name_cn = "浴室密室事件".into(); // 序号 10
        eps[9].name_cn = "天气预报小姐".into(); // 序号 16
        let late = d("2026-09-01"); // 补番：两集都早已播出，放送时间帮不上忙
        let p = parse_title("[XX][Show][第10集 天气预报小姐][1080p]");
        assert_eq!(
            map_episode(&p, &eps, late, "[XX][Show][第10集 天气预报小姐][1080p]")
                .unwrap()
                .sort,
            16.0
        );
        // 集名也没有 → 挂起，不猜
        let p = parse_title("[XX] Show - 10 [1080p]");
        let err = map_episode(&p, &eps, late, "[XX] Show - 10 [1080p]").unwrap_err();
        assert!(err.contains("歧义"), "{err}");
    }

    #[test]
    fn special_found_in_sp() {
        let mut eps = kusuriya();
        eps.push(e(2000, 1, 0.0, None, "2026-09-25"));
        let p = parse_title("[北宇治字幕组] Show [00][WebRip][HEVC_AAC][简日内嵌]");
        let got = map_episode(&p, &eps, d("2026-09-26"), "").unwrap();
        assert_eq!((got.kind, got.id), (1, 2000));
    }

    #[test]
    fn empty_episode_list_holds() {
        // 新番刚开播、Bangumi 还没有集数列表：挂起，不瞎猜
        let p = parse_title("[LoliHouse] New Show - 01 [WebRip 1080p][简繁内封字幕]");
        assert!(map_episode(&p, &[], d("2027-01-05"), "").is_err());
    }

    #[test]
    fn missing_episode_holds() {
        let p = parse_title("[XX] Show - 99 [1080p]");
        assert!(map_episode(&p, &kusuriya(), None, "").is_err());
    }

    #[test]
    fn target_paths() {
        let info = SeasonInfo {
            series: "乱马1/2".into(),
            season: 3,
            root_id: 489820,
        };
        let ep = e(1, 0, 31.0, Some(7.0), "");
        assert_eq!(
            target("/media/Animation", &info, &ep),
            Verdict::Download {
                target: "/media/Animation/乱马1／2/Season 3/乱马1／2 S03E31".into()
            }
        );
        assert!(matches!(
            target("/m", &info, &e(2, 1, 1.0, None, "")),
            Verdict::Hold {
                proposed: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn ranking() {
        let prefs = Prefs::default();
        let a = parse_title("[北宇治字幕组] 小市民系列 [15][WebRip][HEVC_AAC][简繁日内封]");
        let b = parse_title("[北宇治字幕组] 小市民系列 [15][WebRip][HEVC_AAC][简日内嵌]");
        assert!(
            rank(&b, &prefs) < rank(&a, &prefs),
            "默认语言优先级里简日排在简繁日前面"
        );
    }

    #[test]
    fn ranking_by_container() {
        let mkv = parse_title(
            "[黒ネズミたち] 转生就是剑 第二季 / Tensei shitara Ken deshita II - 10 (B-Global 1920x1080 HEVC AAC MKV)",
        );
        let mp4 = parse_title(
            "[黒ネズミたち] 转生就是剑 第二季 / Tensei shitara Ken deshita II - 10 (Baha 1920x1080 AVC AAC MP4)",
        );
        let bare = parse_title(
            "[黒ネズミたち] 转生就是剑 第二季 / Tensei shitara Ken deshita II - 10 (1920x1080)",
        );
        assert_eq!(mkv.container, Some(Container::Mkv));
        assert_eq!(mp4.container, Some(Container::Mp4));
        let mut prefs = Prefs::default();
        assert!(rank(&mkv, &prefs) < rank(&mp4, &prefs), "默认 MKV 优先");
        assert!(rank(&mp4, &prefs) < rank(&bare, &prefs), "没写封装的排最后");
        prefs.container_order = vec!["MP4".into(), "MKV".into()];
        assert!(rank(&mp4, &prefs) < rank(&mkv, &prefs));
    }

    #[test]
    fn split_cour() {
        let s = Subject {
            id: 1,
            name: String::new(),
            name_cn: "药屋少女的呢喃 第三季 第2部分".into(),
            date: None,
            platform: "TV".into(),
            kind: 2,
            total_episodes: 12,
            images: None,
        };
        assert!(is_split_cour(&s));
    }
}
