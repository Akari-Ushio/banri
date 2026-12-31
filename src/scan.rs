//! 一轮扫描：读 RSS → 定位 → 解析 → 决定 → 记录。第 1 阶段只做决定，不推送。

use crate::bangumi::{self, Episode, Subject};
use crate::config::Config;
use crate::decide::{self, SeasonInfo, Verdict};
use crate::health::{self, ParseFailure};
use crate::http::Http;
use crate::library::LibraryIndex;
use crate::mikan;
use crate::parse::{self, EpisodeField, ParsedTitle};
use crate::source::{self, RawItem};
use crate::store::{NewDecision, Store, SubState};
use crate::torrent;
use anyhow::Result;
use std::collections::{HashMap, HashSet};

/// 一个种子的判断结果。
pub struct Outcome {
    pub item: RawItem,
    pub parsed: ParsedTitle,
    pub mikan_bangumi_id: Option<u32>,
    pub subgroup_id: Option<u32>,
    pub subgroup_name: Option<String>,
    pub subject: Option<Subject>,
    pub episode: Option<Episode>,
    pub verdict: Verdict,
    mikan_page_error: bool,
}

#[derive(Clone)]
struct Meta {
    /// 这一季所有部分的剧集合在一起（分割番的第 1、2 部分在 Bangumi 上是不同条目）
    episodes: Vec<Episode>,
    /// 剧集 ID → 它属于哪个 Bangumi 条目
    owner: HashMap<u32, u32>,
    season: Result<SeasonInfo, String>,
}

/// 已有的正片列表全部认领时归档；空列表不能视为已齐。
pub(crate) fn archive_if_complete(store: &Store, sid: u32, episodes: &[Episode]) -> Result<()> {
    let main: Vec<u32> = episodes
        .iter()
        .filter(|e| e.kind == 0)
        .map(|e| e.id)
        .collect();
    if !main.is_empty() && store.claimed_count(sid, &main)? == main.len() {
        store.archive_subject(sid)?;
    }
    Ok(())
}

fn archive_from_meta(store: &Store, sid: u32, meta: &Meta) -> Result<()> {
    let own: Vec<Episode> = meta
        .episodes
        .iter()
        .filter(|e| meta.owner.get(&e.id) == Some(&sid))
        .cloned()
        .collect();
    archive_if_complete(store, sid, &own)
}

/// 同一季的所有部分：顺着前传、续集把相邻的分割番（「第2部分」等）都找出来。
/// Mikan 常把分割番的几个部分放在同一个番组页里、只链接到第 1 部分。
async fn season_parts(http: &Http, store: &Store, subject: &Subject) -> Result<Vec<Subject>> {
    let mut parts = vec![subject.clone()];
    // 往前：自己是分割番时，前一部分属于同一季
    let mut cur = subject.clone();
    for _ in 0..6 {
        if !decide::is_split_cour(&cur) {
            break;
        }
        let rels = bangumi::relations(http, store, cur.id).await?;
        let Some(r) = rels.iter().find(|r| r.relation == "前传" && r.kind == 2) else {
            break;
        };
        let prev = bangumi::subject(http, store, r.id).await?;
        if parts.iter().any(|p| p.id == prev.id) || !prev.is_series() {
            break;
        }
        parts.insert(0, prev.clone());
        cur = prev;
    }
    // 往后：续集是分割番的，属于同一季
    let mut cur = subject.clone();
    for _ in 0..6 {
        let rels = bangumi::relations(http, store, cur.id).await?;
        let mut next = None;
        for r in rels.iter().filter(|r| r.relation == "续集" && r.kind == 2) {
            let s = bangumi::subject(http, store, r.id).await?;
            if decide::is_split_cour(&s) && !parts.iter().any(|p| p.id == s.id) {
                next = Some(s);
                break;
            }
        }
        let Some(n) = next else { break };
        parts.push(n.clone());
        cur = n;
    }
    Ok(parts)
}

// 元数据暂不可用时继续拉取，避免把待追的分割部分静默丢掉。
async fn shared_source_needed(http: &Http, store: &Store, sid: u32) -> bool {
    async fn check(http: &Http, store: &Store, sid: u32) -> Result<bool> {
        let subject = bangumi::subject(http, store, sid).await?;
        for part in season_parts(http, store, &subject)
            .await?
            .into_iter()
            .filter(|p| p.id != sid)
        {
            if store.subject_archived(part.id)? {
                continue;
            }
            let episodes = bangumi::episodes(http, store, part.id).await?;
            let main: Vec<u32> = episodes
                .iter()
                .filter(|e| e.kind == 0)
                .map(|e| e.id)
                .collect();
            if main.is_empty() || store.claimed_count(part.id, &main)? < main.len() {
                return Ok(true);
            }
        }
        Ok(false)
    }
    check(http, store, sid).await.unwrap_or(true)
}

async fn read_feed(http: &Http, store: &Store, url: &str, label: &str) -> Result<Vec<RawItem>> {
    let text = http.get_text(url).await;
    if health::is_mikan_rss(url) {
        let result = text.and_then(|xml| {
            source::parse_rss(&xml, label)
                .map_err(|e| e.context(ParseFailure("Mikan RSS 格式无效")))
        });
        health::observe_mikan_rss(store, url, result)
    } else {
        source::parse_rss(&text?, label)
    }
}

pub async fn run(
    cfg: &Config,
    http: &Http,
    store: &Store,
    lib: &LibraryIndex,
    expand: bool,
) -> Result<Vec<Outcome>> {
    run_with_base(cfg, http, store, lib, expand, &cfg.mikan_base()).await
}

async fn run_with_base(
    cfg: &Config,
    http: &Http,
    store: &Store,
    lib: &LibraryIndex,
    expand: bool,
    base: &str,
) -> Result<Vec<Outcome>> {
    let mut pages = mikan::PageRound::default();
    // 1. 读配置里的 RSS
    let mut items: Vec<RawItem> = Vec::new();
    let mut aggregate_succeeded = false;
    let mut aggregate_healthy = true;
    let mut has_aggregate = false;
    // 每条聚合 RSS 各自覆盖到的最早时刻
    let mut aggregate_oldest_each: Vec<i64> = Vec::new();
    let direct: HashSet<(u32, u32)> = cfg
        .feed_entries()
        .iter()
        .filter_map(|f| configured_solo(&f.url))
        .collect();
    for feed in cfg.feed_entries() {
        let aggregate = is_aggregate(&feed.url);
        has_aggregate |= aggregate;
        let label = if aggregate {
            "mikan:我的番组".to_string()
        } else {
            crate::http::redact(&feed.url)
        };
        match read_feed(http, store, &feed.url, &label).await {
            Ok(v) => {
                store.rss_result(&feed.url, &label, true, crate::store::now())?;
                aggregate_succeeded |= aggregate;
                if aggregate {
                    if let Some(t) = v.iter().filter_map(RawItem::pub_ts).min() {
                        aggregate_oldest_each.push(t);
                    }
                }
                items.extend(v.into_iter().map(|mut i| {
                    i.bound_subject = feed.subject;
                    i
                }));
            }
            Err(e) => {
                if aggregate {
                    aggregate_healthy = false;
                }
                store.rss_result(&feed.url, &label, false, crate::store::now())?;
                eprintln!("读取 RSS 失败（{}）：{e:#}", crate::http::redact(&label));
            }
        }
    }

    // 2. 定位每个 Mikan 种子的番组和字幕组，登记订阅
    let mut subs: HashSet<(u32, u32)> = HashSet::new();
    let mut aggregate_guids: HashSet<String> = HashSet::new();
    let mut aggregate_pairs: HashSet<(u32, u32)> = HashSet::new();
    for it in &items {
        if let Some(h) = it.mikan_hash() {
            match mikan::resolve_episode(http, store, &base, h, &mut pages).await {
                Ok(m) => {
                    if let Some(g) = m.subgroup_id {
                        let pair = (m.bangumi_id, g);
                        subs.insert(pair);
                        if it.source == "mikan:我的番组" {
                            aggregate_guids.insert(it.guid.clone());
                            aggregate_pairs.insert(pair);
                            store.aggregate_seen(m.bangumi_id, g)?;
                        }
                    } else if it.source == "mikan:我的番组" {
                        aggregate_healthy = false;
                    }
                }
                Err(_) if it.source == "mikan:我的番组" => aggregate_healthy = false,
                Err(_) => {}
            }
        } else if it.source == "mikan:我的番组" {
            aggregate_healthy = false;
        }
    }
    aggregate_succeeded &= aggregate_healthy;
    let aggregate_oldest = aggregate_window_start(&aggregate_oldest_each);
    let now_ts = crate::store::now();
    // 显式配置的单番 RSS 优先：它独立于聚合 RSS，不参与退订判定。
    for &(b, g) in &direct {
        store.direct_seen(b, g)?;
    }
    // 3. 聚合 RSS 只给最近几条；再读每个订阅的单番 RSS，补上漏掉的集
    if expand {
        let mut all: HashSet<(u32, u32)> = store.active_subscriptions()?.into_iter().collect();
        // 一个入口可能同时服务已归档的第一部分和尚未攒齐的续篇。
        for sub in store
            .subscriptions()?
            .iter()
            .filter(|s| s.archived && s.unsubscribed_at.is_none() && s.mikan_bangumi_id != 0)
        {
            if let Some(sid) = sub.subject_id {
                if shared_source_needed(http, store, sid).await {
                    all.insert((sub.mikan_bangumi_id, sub.subgroup_id));
                }
            }
        }
        all.extend(subs.iter().copied());
        all.retain(|p| !direct.contains(p));
        let mut seen: HashSet<String> = items.iter().map(|i| i.guid.clone()).collect();
        for (b, g) in all {
            let url = mikan::subgroup_rss(&base, b, g);
            match read_feed(http, store, &url, &format!("mikan:{b}/{g}")).await {
                Ok(v) => {
                    store.rss_result(&url, &format!("mikan:{b}/{g}"), true, crate::store::now())?;
                    if has_aggregate
                        && !aggregate_pairs.contains(&(b, g))
                        && !direct.contains(&(b, g))
                    {
                        if let Some(i) = v.iter().find(|i| {
                            !aggregate_guids.contains(&i.guid)
                                && inside_aggregate_window(i, aggregate_oldest, now_ts)
                        }) {
                            if store.solo_missing(
                                b,
                                g,
                                &i.guid,
                                aggregate_succeeded,
                                crate::store::now(),
                            )? {
                                println!("Mikan 已退订：{b}/{g}，停止读取单番 RSS");
                                continue;
                            }
                        }
                    }
                    items.extend(v.into_iter().filter(|i| seen.insert(i.guid.clone())));
                }
                Err(e) => {
                    store.rss_result(
                        &url,
                        &format!("mikan:{b}/{g}"),
                        false,
                        crate::store::now(),
                    )?;
                    eprintln!("读取单番 RSS 失败（{b}/{g}）：{e:#}");
                }
            }
        }
    }
    items.sort_by_key(|i| i.pub_date);

    // 4. 逐条判断
    let mut metas: HashMap<u32, Meta> = HashMap::new();
    let mut outcomes = Vec::new();
    for it in items {
        if store.finally_decided(&it.guid)? {
            continue;
        }
        outcomes.push(judge(cfg, http, store, lib, it, &mut metas, &mut pages).await?);
    }
    if pages.finish(store)? {
        for outcome in &mut outcomes {
            wait_for_mikan_page(&mut outcome.verdict, outcome.mikan_page_error);
        }
    }

    // 5. 同一集只下一份：已认领的跳过；同一轮里多个候选按偏好挑一个
    let mut by_ep: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, o) in outcomes.iter().enumerate() {
        if let (Verdict::Download { .. }, Some(ep)) = (&o.verdict, &o.episode) {
            by_ep.entry(ep.id).or_default().push(i);
        }
    }
    for (ep_id, idxs) in by_ep {
        if store.claimed(ep_id)? {
            for i in idxs {
                outcomes[i].verdict = Verdict::Skip("已有这一集".into());
            }
            continue;
        }
        let best = *idxs
            .iter()
            .min_by_key(|&&i| {
                (
                    decide::rank(&outcomes[i].parsed, &cfg.prefs),
                    outcomes[i].item.pub_date,
                )
            })
            .unwrap();
        let best_title = outcomes[best].item.title.clone();
        for i in idxs {
            if i != best {
                outcomes[i].verdict =
                    Verdict::Skip(format!("同一集已选了另一个版本：{best_title}"));
            }
        }
    }

    // 6. 记录、认领、检查是否攒齐
    let mut touched: HashSet<u32> = HashSet::new();
    for o in &outcomes {
        let (reason, target) = match &o.verdict {
            Verdict::Download { target } => (None, Some(target.as_str())),
            Verdict::Skip(r) | Verdict::WaitDependency(r) => (Some(r.as_str()), None),
            Verdict::Hold { reason, proposed } => (Some(reason.as_str()), proposed.as_deref()),
        };
        let id = store.record(&NewDecision {
            guid: &o.item.guid,
            source: &o.item.source,
            title: &o.item.title,
            torrent_url: o.item.torrent_url.as_deref(),
            pub_date: o.item.pub_date.map(|d| d.to_string()),
            pub_raw: o.item.pub_raw.as_deref(),
            mikan_bangumi_id: o.mikan_bangumi_id,
            subgroup_id: o.subgroup_id,
            bgm_subject_id: o.subject.as_ref().map(|s| s.id),
            bgm_episode_id: o.episode.as_ref().map(|e| e.id),
            parsed: serde_json::to_string(&o.parsed).ok(),
            kind: o.verdict.kind(),
            reason,
            target,
        })?;
        if let (Verdict::Download { .. }, Some(ep), Some(s)) = (&o.verdict, &o.episode, &o.subject)
        {
            store.claim(ep.id, s.id, id)?;
            touched.insert(s.id);
        }
    }
    for sid in touched {
        if let Some(m) = metas.get(&sid) {
            archive_from_meta(store, sid, m)?;
        }
    }
    // 7. 顺手刷新追番中各季的条目和集数列表（有缓存，过期才真的请求），首页的封面和缺集靠它保持新鲜
    let mut refreshed = HashSet::new();
    for s in store
        .subscriptions()?
        .iter()
        .filter(|s| !s.archived && s.unsubscribed_at.is_none())
    {
        if let Some(id) = s.subject_id.filter(|id| refreshed.insert(*id)) {
            let _ = bangumi::subject(http, store, id).await;
            if let Ok(episodes) = bangumi::episodes(http, store, id).await {
                archive_if_complete(store, id, &episodes)?;
            }
        }
    }
    Ok(outcomes)
}

async fn judge(
    cfg: &Config,
    http: &Http,
    store: &Store,
    lib: &LibraryIndex,
    item: RawItem,
    metas: &mut HashMap<u32, Meta>,
    pages: &mut mikan::PageRound,
) -> Result<Outcome> {
    let parsed = parse::parse_title(&item.title);
    let mut o = Outcome {
        item,
        parsed,
        mikan_bangumi_id: None,
        subgroup_id: None,
        subgroup_name: None,
        subject: None,
        episode: None,
        verdict: Verdict::hold("未判断"),
        mikan_page_error: false,
    };
    o.verdict = match judge_inner(cfg, http, store, lib, &mut o, metas, pages).await {
        Ok(v) => v,
        Err(e) => {
            o.mikan_page_error = mikan::is_page_parse_error(&e);
            failure_verdict(e)
        }
    };
    Ok(o)
}

fn wait_for_mikan_page(verdict: &mut Verdict, is_page_error: bool) {
    if let (true, Verdict::Hold { reason, .. }) = (is_page_error, &*verdict) {
        *verdict = Verdict::WaitDependency(format!("等待 Mikan 页面恢复：{reason}"));
    }
}

fn failure_verdict(error: anyhow::Error) -> Verdict {
    if let Some(e) = health::dependency_error(&error).filter(|e| e.1.kind == health::Kind::Network)
    {
        return Verdict::WaitDependency(format!("等网络恢复：{e}"));
    }
    Verdict::hold(format!("出错：{error:#}"))
}

/// 只有标题缺集数、且已通过现有筛选时才读种子。不缓存 HTTP 或解析失败。
async fn recover_episode(
    http: &Http,
    store: &Store,
    item: &RawItem,
    parsed: &mut ParsedTitle,
) -> Result<Option<Verdict>> {
    let hold = || Some(Verdict::hold("标题里认不出集数"));
    let Some(url) = item.torrent_url.as_deref().filter(|url| {
        reqwest::Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
    }) else {
        return Ok(hold());
    };
    let key = format!("torrent:files:{}", crate::store::rss_key(url));
    let files: Vec<(String, u64)> = if let Some(value) = store.cache_get_any(&key)? {
        serde_json::from_str(&value)?
    } else {
        let bytes = match http.get_bytes(url).await {
            Ok(bytes) => bytes,
            Err(error) => {
                return Ok(match health::classify(&error) {
                    Some(failure) if failure.kind == health::Kind::Network => {
                        Some(Verdict::WaitDependency(format!(
                            "等网络恢复：下载种子文件：{}",
                            failure.summary
                        )))
                    }
                    _ => hold(),
                });
            }
        };
        let Ok(meta) = torrent::parse(&bytes) else {
            return Ok(hold());
        };
        store.cache_put(&key, &serde_json::to_string(&meta.files)?)?;
        meta.files
    };
    let videos: Vec<_> = files
        .iter()
        .filter(|(path, _)| torrent::is_episode_video(path))
        .map(|(path, _)| {
            let name = path.rsplit('/').next().unwrap_or(path);
            let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
            parse::parse_title(stem)
        })
        .collect();
    let Some((file_title, rest)) = videos.split_first() else {
        return Ok(hold());
    };
    if !rest.is_empty() {
        // Skip 是终态：只有每个文件都有独立且可比较的集号时才判合集。
        let count = videos.len();
        let mut numbers = HashSet::new();
        let all_distinct = videos.iter().all(|p| {
            let EpisodeField::Single(n) = p.episode else {
                return false;
            };
            !p.batch
                && p.season_hint == file_title.season_hint
                && numbers.insert(n)
                && p.alt_episode
                    .is_none_or(|alt| alt == n || numbers.insert(alt))
        });
        return Ok(Some(if all_distinct {
            Verdict::Skip(format!(
                "种子文件里有 {count} 个不同集数的正片视频，判为合集"
            ))
        } else {
            Verdict::hold(format!("种子文件里有 {count} 个视频，无法确认是不同集"))
        }));
    }
    if !matches!(file_title.episode, EpisodeField::Single(_)) {
        return Ok(hold());
    }
    // 只补对集数需要的字段，偏好和候选排序仍按 RSS 标题。
    parsed.episode = file_title.episode.clone();
    parsed.alt_episode = file_title.alt_episode;
    parsed.season_hint = file_title.season_hint.or(parsed.season_hint);
    Ok(None)
}

async fn judge_inner(
    cfg: &Config,
    http: &Http,
    store: &Store,
    lib: &LibraryIndex,
    o: &mut Outcome,
    metas: &mut HashMap<u32, Meta>,
    pages: &mut mikan::PageRound,
) -> Result<Verdict> {
    let pre = decide::prefilter(&o.parsed, &cfg.prefs);
    let from_mikan = o.item.mikan_hash().is_some();
    let subject_id = if let Some(hash) = o.item.mikan_hash().map(str::to_string) {
        let base = cfg.mikan_base();
        let m = match mikan::resolve_episode(http, store, &base, &hash, pages).await {
            Ok(m) => m,
            // 不挂在任何番组下的种子（多是合集、BD 包）：标题已能判断跳过的，直接跳过
            Err(e) => return pre.map_or(Err(e), Ok),
        };
        o.mikan_bangumi_id = Some(m.bangumi_id);
        o.subgroup_id = m.subgroup_id;
        o.subgroup_name = m.subgroup_name.clone();
        let (subject_id, mikan_title) =
            mikan::resolve_bangumi(http, store, &base, m.bangumi_id, pages).await?;
        let Some(subject_id) = subject_id else {
            return Ok(Verdict::hold(format!(
                "Mikan 番组「{}」没有 Bangumi 链接",
                mikan_title.unwrap_or_default()
            )));
        };
        if let Some(g) = m.subgroup_id {
            match store.touch_subscription(m.bangumi_id, g, Some(subject_id), None)? {
                SubState::Unsubscribed => return Ok(Verdict::Skip("已在 Mikan 退订".into())),
                SubState::Archived | SubState::Active => {}
            }
        }
        subject_id
    } else {
        // 其他站点：认番靠设置里给 RSS 指定的条目，或描述里附的 bgm.tv 链接
        let Some(subject_id) = o.item.bound_subject.or(o.item.bgm_hint) else {
            return Ok(pre.unwrap_or_else(|| {
                Verdict::hold("不是 Mikan 的种子，认不出是哪部番：请在设置里这个 RSS 链接后空一格贴上 bgm.tv 链接")
            }));
        };
        let key = feed_key(&o.item.source);
        o.subgroup_id = Some(key);
        o.subgroup_name = Some(feed_host(&o.item.source));
        if store.touch_subscription(0, key, Some(subject_id), Some(&o.item.source))?
            == SubState::Unsubscribed
        {
            return Ok(Verdict::Skip("已退订".into()));
        }
        subject_id
    };
    let subject = bangumi::subject(http, store, subject_id).await?;
    o.subject = Some(subject.clone());
    // 剧场版整部就是一个种子，不能当合集跳过
    if subject.platform == "剧场版" {
        return Ok(Verdict::Skip(
            "剧场版：Akari 一般单独下载，不经过本工具".into(),
        ));
    }
    if let Some(v) = pre {
        return Ok(v);
    }
    if o.parsed.episode == EpisodeField::Missing {
        if let Some(verdict) = recover_episode(http, store, &o.item, &mut o.parsed).await? {
            return Ok(verdict);
        }
    }

    if !metas.contains_key(&subject_id) {
        let parts = season_parts(http, store, &subject).await?;
        let mut episodes = Vec::new();
        let mut owner = HashMap::new();
        for p in &parts {
            for e in bangumi::episodes(http, store, p.id).await? {
                owner.insert(e.id, p.id);
                episodes.push(e);
            }
        }
        let season = decide::season_info(http, store, lib, &subject).await?;
        let meta = Meta {
            episodes,
            owner,
            season,
        };
        for p in &parts {
            metas.insert(p.id, meta.clone());
        }
    }
    let meta = &metas[&subject_id];
    // 其他站点的关键词 RSS 常把前几季也搜进来：标题写的季数和绑定的不一致就跳过
    if !from_mikan {
        if let (Some(h), Ok(info)) = (o.parsed.season_hint, &meta.season) {
            if h != info.season {
                return Ok(Verdict::Skip(format!(
                    "标题是第 {h} 季，这一季在媒体库里是第 {} 季",
                    info.season
                )));
            }
        }
    }
    let mut mapped = decide::map_episode(&o.parsed, &meta.episodes, o.item.pub_date, &o.item.title)
        .map(Episode::clone);
    if mapped.is_err() && !o.parsed.batch {
        // 新番的集数列表可能还没补全：缓存超过 30 分钟就重新拿一次再对
        let part_ids: HashSet<u32> = meta.owner.values().copied().chain([subject_id]).collect();
        let mut fresh = Vec::new();
        let mut owner = HashMap::new();
        let mut incomplete = false;
        for pid in &part_ids {
            match bangumi::episodes_max_age(http, store, *pid, 1800).await {
                Ok(v) => {
                    for e in v {
                        owner.insert(e.id, *pid);
                        fresh.push(e);
                    }
                }
                Err(e)
                    if health::dependency_error(&e)
                        .is_some_and(|e| e.1.kind == health::Kind::Network) =>
                {
                    return Err(e);
                }
                Err(_) => incomplete = true,
            }
        }
        if !incomplete && fresh.len() != meta.episodes.len() {
            mapped = decide::map_episode(&o.parsed, &fresh, o.item.pub_date, &o.item.title)
                .map(Episode::clone);
            for pid in &part_ids {
                if let Some(m) = metas.get_mut(pid) {
                    m.episodes = fresh.clone();
                    m.owner = owner.clone();
                }
            }
        }
    }
    let meta = &metas[&subject_id];
    let ep = match mapped {
        Ok(e) => e,
        Err(r) => {
            // 其他站点的关键词 RSS 会搜进前几季（标题不写季数）：对不上集数、又比这一季开播还早的，就是前几季的
            let first_air = meta
                .episodes
                .iter()
                .filter(|e| e.kind == 0)
                .filter_map(|e| chrono::NaiveDate::parse_from_str(&e.airdate, "%Y-%m-%d").ok())
                .min();
            if !from_mikan {
                if let (Some(pd), Some(fa)) = (o.item.pub_date, first_air) {
                    if pd + chrono::Days::new(1) < fa {
                        return Ok(Verdict::Skip(format!(
                            "发布于 {pd}，早于这一季开播（{fa}），应该是前几季的"
                        )));
                    }
                }
            }
            return Ok(Verdict::hold(r));
        }
    };
    o.episode = Some(ep.clone());
    // 对上的集属于同一季的另一部分（分割番）：记到那个条目名下
    if let Some(&owner) = meta.owner.get(&ep.id) {
        if owner != subject_id {
            o.subject = Some(bangumi::subject(http, store, owner).await?);
        }
        if store.subject_archived(owner)? {
            return Ok(Verdict::Skip("这一季已攒齐并归档".into()));
        }
    }
    let info = match &meta.season {
        Ok(i) => i,
        Err(r) => return Ok(Verdict::hold(r.clone())),
    };
    Ok(decide::target(&cfg.library_root, info, &ep))
}

/// 非 Mikan 订阅的编号：RSS 链接的哈希前 4 字节
fn feed_key(url: &str) -> u32 {
    let d = sha1_smol::Sha1::from(url).digest().bytes();
    u32::from_be_bytes([d[0], d[1], d[2], d[3]]) & 0x7fff_ffff
}

fn is_aggregate(url: &str) -> bool {
    mikan::mikan_url(url, "/RSS/MyBangumi").is_some()
}

fn configured_solo(url: &str) -> Option<(u32, u32)> {
    let u = mikan::mikan_url(url, "/RSS/Bangumi")?;
    let params: HashMap<String, String> = u
        .query_pairs()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.into_owned()))
        .collect();
    Some((
        params.get("bangumiid")?.parse().ok()?,
        params.get("subgroupid")?.parse().ok()?,
    ))
}

/// 聚合 RSS 实际覆盖到的最早时刻：比它旧的单番条目不在聚合里很正常。
/// 多条聚合 RSS（多人共用）各自按条数截断，覆盖的时间长短不一；取其中最新的那个（最窄的窗口），
/// 只有所有聚合都覆盖到的时段里缺席才算证据。宁可晚发现退订，也不误判。
fn aggregate_window_start(oldest_each: &[i64]) -> Option<i64> {
    oldest_each.iter().copied().max()
}

/// 单番条目能否作为「聚合 RSS 缺席」的证据。
/// 聚合 RSS 是滚动窗口（约 7×24 小时，也可能按条数截断），条目必须比聚合里最旧的一条还新，
/// 并且离现在不超过 6 天，留出余量；聚合为空时只看 6 天。
fn inside_aggregate_window(item: &RawItem, aggregate_oldest: Option<i64>, now: i64) -> bool {
    item.pub_ts()
        .is_some_and(|t| t >= now - 6 * 86400 && aggregate_oldest.is_none_or(|oldest| t > oldest))
}

#[cfg(test)]
mod tests {
    use super::*;

    const AO_NO_HAKO: &str = "【示例字幕组】[青之箱 第二季 / アオのハコ Season 2 / Ao no Hako Season 2][WebRip][1080P][HEVC-10bit][AAC]";

    struct TorrentScan {
        cfg: Config,
        store: Store,
        requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        server: tokio::task::JoinHandle<()>,
    }

    impl TorrentScan {
        async fn new(title: &str, paths: &[&str], mikan: bool, failures: usize) -> Self {
            use std::sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            };

            let store = Store::open(std::path::Path::new(":memory:")).unwrap();
            for (key, value) in [
                (
                    "bgm:subject:v2:10",
                    r#"{"id":10,"name":"Example","platform":"TV","type":2}"#,
                ),
                ("bgm:relations:10", "[]"),
                (
                    "bgm:episodes:10",
                    r#"[{"id":101,"type":0,"sort":1},{"id":102,"type":0,"sort":2},{"id":103,"type":0,"sort":3}]"#,
                ),
            ] {
                store.cache_put(key, value).unwrap();
            }
            let link = if mikan {
                let hash = "a".repeat(40);
                store
                    .put_mikan_bangumi(1, Some(10), Some("Example"))
                    .unwrap();
                store
                    .put_mikan_episode(
                        &hash,
                        &crate::store::MikanEpisode {
                            bangumi_id: 1,
                            subgroup_id: Some(2),
                            subgroup_name: None,
                        },
                    )
                    .unwrap();
                format!("<link>https://mikanani.me/Home/Episode/{hash}</link>")
            } else {
                String::new()
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let xml = format!(
                "<rss><channel><item><guid>release</guid><title>{title}</title>{link}<enclosure url=\"{base}/release.torrent\"/></item></channel></rss>"
            );
            let requests = Arc::new(AtomicUsize::new(0));
            let count = requests.clone();
            let mut payload = String::from("d4:infod5:filesl");
            for path in paths {
                payload.push_str("d6:lengthi1e4:pathl");
                for part in path.split('/') {
                    payload.push_str(&format!("{}:{part}", part.len()));
                }
                payload.push_str("ee");
            }
            payload.push_str("e4:name7:Example12:piece lengthi1e6:pieces0:ee");
            let app = axum::Router::new()
                .route(
                    "/rss",
                    axum::routing::get(move || std::future::ready(xml.clone())),
                )
                .route(
                    "/release.torrent",
                    axum::routing::get(move || {
                        let failed = count.fetch_add(1, Ordering::SeqCst) < failures;
                        std::future::ready(if failed {
                            (axum::http::StatusCode::BAD_GATEWAY, String::new())
                        } else {
                            (axum::http::StatusCode::OK, payload.clone())
                        })
                    }),
                );
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let cfg = Config {
                feeds: vec![crate::config::FeedEntry {
                    url: format!("{base}/rss"),
                    name: None,
                    subject: Some(10),
                }],
                ..Config::default()
            };
            Self {
                cfg,
                store,
                requests,
                server,
            }
        }

        async fn round(&self) -> Outcome {
            let http = Http::new().unwrap();
            let lib = LibraryIndex::load(
                std::path::Path::new("/nonexistent"),
                std::path::Path::new("/nonexistent"),
            );
            let mut results = run(&self.cfg, &http, &self.store, &lib, false)
                .await
                .unwrap();
            assert_eq!(results.len(), 1);
            results.pop().unwrap()
        }

        fn requests(&self) -> usize {
            self.requests.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl Drop for TorrentScan {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    #[tokio::test]
    async fn both_aonohako_mikan_releases_skip_as_twelve_file_batches() {
        let paths: Vec<_> = (1..=12)
            .map(|n| format!("Ao no Hako Season 2 - {n:02} [WebRip 1080P].mp4"))
            .collect();
        let files: Vec<_> = paths.iter().map(String::as_str).collect();
        for sub in ["简日内嵌", "繁日内嵌"] {
            let title = format!("{AO_NO_HAKO}[{sub}]");
            let parsed = parse::parse_title(&title);
            assert_eq!(parsed.episode, EpisodeField::Missing);
            assert!(!parsed.batch);
            let scan = TorrentScan::new(&title, &files, true, 0).await;
            assert!(
                matches!(scan.round().await.verdict, Verdict::Skip(r) if r.contains("12 个不同集数的正片视频"))
            );
            assert!(scan.store.finally_decided("release").unwrap());
            assert_eq!(scan.requests(), 1);
        }
    }

    #[tokio::test]
    async fn partial_batch_also_skips_on_non_mikan_rss() {
        let scan = TorrentScan::new(
            "Example [1080p]",
            &["Example - 01.mp4", "Example - 02.mp4"],
            false,
            0,
        )
        .await;
        assert!(
            matches!(scan.round().await.verdict, Verdict::Skip(r) if r.contains("2 个不同集数的正片视频"))
        );
        assert!(!scan.store.claimed(101).unwrap());
    }

    #[tokio::test]
    async fn single_main_video_maps_by_filename_even_with_extras() {
        for paths in [
            vec!["Example - 01.mp4"],
            vec!["Example - 01.mkv", "Example.NCOP01.mkv"],
            vec![
                "EDENS ZERO - 01.mp4",
                "EDENS ZERO NCOP01 [1080P].mp4",
                "NCED/clean.mp4",
            ],
        ] {
            let scan = TorrentScan::new("Example [1080p]", &paths, false, 0).await;
            let outcome = scan.round().await;
            assert!(matches!(outcome.verdict, Verdict::Download { .. }));
            assert_eq!(outcome.episode.unwrap().id, 101);
            assert_eq!(scan.requests(), 1);
        }
    }

    #[tokio::test]
    async fn multiple_videos_without_distinct_episode_numbers_stay_held() {
        for paths in [
            ["Example - 01 [720p].mkv", "Example - 01 [1080p].mkv"],
            ["Example [01(73)].mkv", "Example - 73.mkv"],
            ["Example - 01.mkv", "Example - Unlabelled Extra.mkv"],
        ] {
            let scan = TorrentScan::new("Example [1080p]", &paths, false, 0).await;
            for _ in 0..2 {
                assert!(matches!(
                    scan.round().await.verdict,
                    Verdict::Hold { reason, .. } if reason.contains("无法确认是不同集")
                ));
                assert!(!scan.store.finally_decided("release").unwrap());
                assert!(!scan.store.claimed(101).unwrap());
            }
            assert_eq!(scan.requests(), 1);
        }
    }

    #[tokio::test]
    async fn held_torrent_list_is_cached_across_rounds() {
        for paths in [vec!["Example [1080p].mp4"], vec!["NCOP.mp4", "Example.ass"]] {
            let scan = TorrentScan::new("Example [1080p]", &paths, false, 0).await;
            for _ in 0..2 {
                assert!(matches!(scan.round().await.verdict, Verdict::Hold { .. }));
                assert!(!scan.store.finally_decided("release").unwrap());
            }
            assert_eq!(scan.requests(), 1);
        }
    }

    #[tokio::test]
    async fn failed_torrent_fetch_waits_and_retries_next_round() {
        let scan = TorrentScan::new("Example [1080p]", &["Example - 01.mp4"], false, 3).await;
        assert!(matches!(
            scan.round().await.verdict,
            Verdict::WaitDependency(_)
        ));
        assert!(!scan.store.finally_decided("release").unwrap());
        assert_eq!(scan.requests(), 3);
        assert!(matches!(
            scan.round().await.verdict,
            Verdict::Download { .. }
        ));
        assert_eq!(scan.requests(), 4);
    }

    #[tokio::test]
    async fn numbered_or_prefiltered_title_does_not_fetch_torrent() {
        for (title, download) in [("Example - 01 [1080p]", true), ("Example [合集]", false)] {
            let scan = TorrentScan::new(title, &["Example [1080p].mp4"], false, 0).await;
            let verdict = scan.round().await.verdict;
            if download {
                assert!(matches!(verdict, Verdict::Download { .. }));
            } else {
                assert!(matches!(verdict, Verdict::Skip(_)));
            }
            assert_eq!(scan.requests(), 0);
        }
    }

    #[tokio::test]
    async fn shared_mikan_source_keeps_fetching_after_first_part_archived() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let count = Arc::new(AtomicUsize::new(0));
        let requests = count.clone();
        let app = axum::Router::new().route("/RSS/Bangumi", axum::routing::get(move || {
            let round = requests.fetch_add(1, Ordering::SeqCst);
            async move {
                let item = |n: &str, hash: &str| format!("<item><title>[Group] Example - {n} [1080p].mkv</title><guid>{hash}</guid><link>https://mikanani.me/Home/Episode/{hash}</link><enclosure url=\"magnet:?xt=urn:btih:{hash}\"/></item>");
                let mut xml = format!("<rss><channel>{}", item("01", &"a".repeat(40)));
                if round > 0 {
                    xml.push_str(&item("01", &"b".repeat(40)));
                    xml.push_str(&item("02", &"c".repeat(40)));
                }
                xml.push_str("</channel></rss>");
                xml
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        store.aggregate_seen(1, 2).unwrap();
        store.touch_subscription(1, 2, Some(10), None).unwrap();
        store
            .put_mikan_bangumi(1, Some(10), Some("Example"))
            .unwrap();
        for hash in ["a", "b", "c"] {
            store
                .put_mikan_episode(
                    &hash.repeat(40),
                    &crate::store::MikanEpisode {
                        bangumi_id: 1,
                        subgroup_id: Some(2),
                        subgroup_name: None,
                    },
                )
                .unwrap();
        }
        store
            .cache_put(
                "bgm:subject:v2:10",
                r#"{"id":10,"name":"Example","platform":"TV","type":2}"#,
            )
            .unwrap();
        store
            .cache_put(
                "bgm:subject:v2:20",
                r#"{"id":20,"name":"Example Part 2","platform":"TV","type":2}"#,
            )
            .unwrap();
        store
            .cache_put(
                "bgm:relations:10",
                r#"[{"id":20,"relation":"续集","type":2}]"#,
            )
            .unwrap();
        store
            .cache_put(
                "bgm:relations:20",
                r#"[{"id":10,"relation":"前传","type":2}]"#,
            )
            .unwrap();
        store
            .cache_put(
                "bgm:episodes:10",
                r#"[{"id":101,"type":0,"sort":1,"ep":1}]"#,
            )
            .unwrap();
        store
            .cache_put(
                "bgm:episodes:20",
                r#"[{"id":201,"type":0,"sort":2,"ep":2},{"id":202,"type":0,"sort":3,"ep":3}]"#,
            )
            .unwrap();
        store.claim(101, 10, 1).unwrap();
        let http = Http::new().unwrap();
        let lib = LibraryIndex::load(
            std::path::Path::new("/nonexistent"),
            std::path::Path::new("/nonexistent"),
        );
        let cfg = Config::default();
        run_with_base(&cfg, &http, &store, &lib, true, &base)
            .await
            .unwrap();
        assert!(store.subscriptions().unwrap()[0].archived);
        let outcomes = run_with_base(&cfg, &http, &store, &lib, true, &base)
            .await
            .unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert!(store.claimed(201).unwrap());
        assert!(!store.claimed(202).unwrap());
        assert!(
            outcomes
                .iter()
                .any(|o| o.item.guid == "b".repeat(40) && matches!(o.verdict, Verdict::Skip(_)))
        );
        assert!(outcomes.iter().any(
            |o| o.item.guid == "c".repeat(40) && matches!(o.verdict, Verdict::Download { .. })
        ));
        let t = crate::store::now();
        assert!(!store.solo_missing(1, 2, "new", true, t).unwrap());
        assert!(store.solo_missing(1, 2, "new", true, t + 21600).unwrap());
        assert_eq!(
            store.touch_subscription(1, 2, Some(10), None).unwrap(),
            SubState::Unsubscribed
        );
        assert!(store.pending_pushes(None).unwrap().is_empty());
        run_with_base(&cfg, &http, &store, &lib, true, &base)
            .await
            .unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
        store.aggregate_seen(1, 2).unwrap();
        assert_eq!(
            store.touch_subscription(1, 2, Some(10), None).unwrap(),
            SubState::Archived
        );
        server.abort();
    }

    #[test]
    fn split_parts_archive_independently() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        store.touch_subscription(1, 1, Some(10), None).unwrap();
        store.touch_subscription(2, 1, Some(20), None).unwrap();
        let episodes: Vec<Episode> = serde_json::from_str(r#"[{"id":101,"type":0,"sort":1},{"id":102,"type":0,"sort":2},{"id":201,"type":0,"sort":3}]"#).unwrap();
        let meta = Meta {
            episodes,
            owner: [(101, 10), (102, 10), (201, 20)].into_iter().collect(),
            season: Err(String::new()),
        };
        store.claim(101, 10, 1).unwrap();
        archive_from_meta(&store, 10, &meta).unwrap();
        assert!(
            !store
                .subscriptions()
                .unwrap()
                .iter()
                .find(|s| s.subject_id == Some(10))
                .unwrap()
                .archived
        );
        store.claim(102, 10, 1).unwrap();
        archive_from_meta(&store, 10, &meta).unwrap();
        archive_from_meta(&store, 20, &meta).unwrap();
        let subs = store.subscriptions().unwrap();
        assert!(
            subs.iter()
                .find(|s| s.subject_id == Some(10))
                .unwrap()
                .archived
        );
        assert!(
            !subs
                .iter()
                .find(|s| s.subject_id == Some(20))
                .unwrap()
                .archived
        );
        store.claim(201, 20, 1).unwrap();
        archive_from_meta(&store, 20, &meta).unwrap();
        assert!(
            store
                .subscriptions()
                .unwrap()
                .iter()
                .find(|s| s.subject_id == Some(20))
                .unwrap()
                .archived
        );
    }

    #[tokio::test]
    async fn scan_archives_existing_complete_subscription() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        store.touch_subscription(1, 1, Some(10), None).unwrap();
        store.claim(101, 10, 1).unwrap();
        store
            .cache_put(
                "bgm:subject:v2:10",
                r#"{"id":10,"name":"Example","type":2}"#,
            )
            .unwrap();
        store
            .cache_put("bgm:episodes:10", r#"[{"id":101,"type":0,"sort":1}]"#)
            .unwrap();
        let http = Http::new().unwrap();
        let lib = LibraryIndex::load(
            std::path::Path::new("/nonexistent"),
            std::path::Path::new("/nonexistent"),
        );
        run(&Config::default(), &http, &store, &lib, false)
            .await
            .unwrap();
        assert!(store.subscriptions().unwrap()[0].archived);
    }

    #[test]
    fn only_network_and_grouped_page_errors_wait() {
        use crate::health::{Dependency, DependencyError, Failure, Kind};
        let network = anyhow::Error::new(DependencyError(
            Dependency::Bangumi,
            Failure::network("超时"),
        ));
        assert!(matches!(
            failure_verdict(network),
            Verdict::WaitDependency(_)
        ));
        let rejected = anyhow::Error::new(DependencyError(
            Dependency::Mikan,
            Failure {
                kind: Kind::Rejected,
                summary: "404".into(),
            },
        ));
        let mut verdict = failure_verdict(rejected);
        wait_for_mikan_page(&mut verdict, false);
        assert!(matches!(verdict, Verdict::Hold { .. }));
        let parse = anyhow::Error::new(DependencyError(
            Dependency::Mikan,
            Failure {
                kind: Kind::Parse,
                summary: "缺少番名".into(),
            },
        ));
        let mut verdict = failure_verdict(parse);
        assert!(matches!(verdict, Verdict::Hold { .. }));
        wait_for_mikan_page(&mut verdict, true);
        assert!(matches!(verdict, Verdict::WaitDependency(_)));
    }

    #[test]
    fn only_mikan_aggregate_and_explicit_solo_are_classified() {
        assert!(is_aggregate(
            "https://mikanani.me/RSS/MyBangumi?token=secret"
        ));
        assert!(!is_aggregate(
            "https://example.org/RSS/MyBangumi?token=secret"
        ));
        assert!(is_aggregate(
            "https://mikanime.tv/RSS/MyBangumi?token=secret"
        ));
        assert_eq!(
            configured_solo("https://www.mikanime.tv/RSS/Bangumi?bangumiId=12&subgroupid=34"),
            Some((12, 34))
        );
        assert_eq!(
            configured_solo("https://mikanani.me/RSS/Bangumi?bangumiId=12&subgroupid=34"),
            Some((12, 34))
        );
        assert_eq!(
            configured_solo("https://example.org/RSS/Bangumi?bangumiId=12&subgroupid=34"),
            None
        );
    }

    fn item(pub_raw: &str) -> RawItem {
        RawItem {
            guid: pub_raw.into(),
            title: String::new(),
            link: None,
            torrent_url: None,
            pub_date: None,
            pub_raw: Some(pub_raw.into()),
            source: "mikan:4062/370".into(),
            bgm_hint: None,
            bound_subject: None,
        }
    }

    #[test]
    fn solo_item_older_than_aggregate_window_is_no_evidence() {
        // 2026-11-29 07:22 JST：第 07 集（11-21 12:18 北京时间）已滑出聚合 RSS，
        // 按 UTC 日期却还算「七天内」，曾被误判为退订。
        let ts = |s| item(s).pub_ts().unwrap();
        let now = ts("2026-11-29T06:22:00");
        let oldest = Some(ts("2026-11-22T23:50:55.957237"));
        assert!(!inside_aggregate_window(
            &item("2026-11-21T12:18:00"),
            oldest,
            now
        ));
        assert!(!inside_aggregate_window(
            &item("2026-11-21T12:18:00"),
            None,
            now
        ));
        assert!(!inside_aggregate_window(
            &item("2026-11-22T23:00:00"),
            oldest,
            now
        ));
        assert!(inside_aggregate_window(
            &item("2026-11-28T20:00:00"),
            oldest,
            now
        ));
        assert!(inside_aggregate_window(
            &item("2026-11-28T20:00:00"),
            None,
            now
        ));
    }

    #[test]
    fn two_aggregates_use_the_narrowest_window() {
        // 两人共用：A 订得少，聚合覆盖 6 天；B 订得多，聚合只覆盖 2 天。
        // B 的某部番 4 天前出的一集已被 B 自己的聚合截掉，不能当作「聚合里缺了」。
        let ts = |s| item(s).pub_ts().unwrap();
        let now = ts("2026-12-04T12:00:00");
        let start = aggregate_window_start(&[ts("2026-11-28T12:00:00"), ts("2026-12-02T12:00:00")]);
        assert_eq!(start, Some(ts("2026-12-02T12:00:00")));
        assert!(!inside_aggregate_window(
            &item("2026-11-30T12:00:00"),
            start,
            now
        ));
        // 对照：两条聚合都覆盖到的时段里缺席，仍然算证据，正常退订照样能发现
        assert!(inside_aggregate_window(
            &item("2026-12-03T12:00:00"),
            start,
            now
        ));
        // 只有一条聚合时和原来一样
        assert_eq!(
            aggregate_window_start(&[ts("2026-11-28T12:00:00")]),
            Some(ts("2026-11-28T12:00:00"))
        );
        assert_eq!(aggregate_window_start(&[]), None);
    }
}

fn feed_host(url: &str) -> String {
    url.split("://")
        .nth(1)
        .and_then(|r| r.split('/').next())
        .unwrap_or(url)
        .to_string()
}
