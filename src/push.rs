//! 推送：把“下载”决定交给 qB。推送那一刻就定好保存目录和文件名，之后不再回来改名。

use crate::config::Config;
use crate::http::Http;
use crate::qb::Qb;
use crate::store::{PendingPush, Store};
use crate::torrent;
use anyhow::{Context, Result, bail, ensure};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Component, Path};
use std::time::Duration;

pub const TAG: &str = "banri";

/// 文件名改名计划：(qB 里的旧路径, 新文件名)
pub fn plan_renames(files: &[String], target_base: &str) -> Result<Vec<(String, String)>> {
    let videos: Vec<&String> = files.iter().filter(|f| torrent::is_video(f)).collect();
    let [video] = videos.as_slice() else {
        bail!("种子里有 {} 个视频文件，不知道哪个是这一集", videos.len());
    };
    let video_stem = video.rsplit_once('.').map_or(video.as_str(), |(s, _)| s);
    let mut out = vec![(
        (*video).clone(),
        format!("{target_base}.{}", torrent::ext(video)),
    )];
    for f in files.iter().filter(|f| torrent::is_subtitle(f)) {
        // 字幕保留视频文件名之后的部分（如 .sc.ass），这样 Jellyfin 能认出语言
        let suffix = f
            .strip_prefix(video_stem)
            .map(str::to_string)
            .unwrap_or_else(|| format!(".{}", torrent::ext(f)));
        out.push((f.clone(), format!("{target_base}{suffix}")));
    }
    // 其他附带文件（字体包等）挪进隐藏目录：Jellyfin 不扫，每集各一份不会撞名，照样做种
    for f in files
        .iter()
        .filter(|f| !torrent::is_video(f) && !torrent::is_subtitle(f))
    {
        let fname = f.rsplit('/').next().unwrap_or(f);
        out.push((f.clone(), format!(".extras/{target_base}/{fname}")));
    }
    Ok(out)
}

/// 季文件夹里已经有同名的视频（换字幕组后新组从第 1 集发起、AutoBangumi 留下的同名文件……），
/// 返回那个文件名。这种不推：库里的文件不是本工具的就不碰，同名推下去会撞。
/// 读不到季文件夹（还没建、开发机上没有媒体库）就当没有。
pub fn existing_video(dir: &str, base: &str) -> Option<String> {
    std::fs::read_dir(dir).ok()?.flatten().find_map(|ent| {
        let name = ent.file_name().into_string().ok()?;
        let (stem, _) = name.rsplit_once('.')?;
        (stem == base && torrent::is_video(&name)).then_some(name)
    })
}

fn split_target(target: &str) -> (&str, &str) {
    match target.rsplit_once('/') {
        Some(("", base)) => ("/", base),
        Some(pair) => pair,
        None => ("", target),
    }
}

fn library_relative_dir<'a>(dir: &'a str, base: &str, local_root: &str) -> Result<&'a Path> {
    let relative = Path::new(dir)
        .strip_prefix(local_root)
        .with_context(|| format!("推送目标「{dir}/{base}」不在本地媒体库「{local_root}」下"))?;
    ensure!(
        !local_root.is_empty()
            && !base.is_empty()
            && !matches!(base, "." | "..")
            && !relative.components().any(|c| c == Component::ParentDir),
        "推送目标「{dir}/{base}」不是本地媒体库「{local_root}」下的有效路径"
    );
    Ok(relative)
}

fn qb_save_dir<'a>(
    local_dir: &'a str,
    relative: &Path,
    qb_root: Option<&str>,
) -> Result<Cow<'a, str>> {
    let Some(root) = qb_root.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(Cow::Borrowed(local_dir));
    };
    let root = Path::new(root);
    ensure!(
        root.is_absolute() && !root.components().any(|c| c == Component::ParentDir),
        "qB 里的媒体库路径须为绝对路径，且不能含 .."
    );
    // 按组件重建根路径，吸收配置末尾的斜杠；远端路径不查本地文件系统。
    let dir: std::path::PathBuf = root.components().chain(relative.components()).collect();
    Ok(Cow::Owned(
        dir.to_str().context("qB 保存路径不是 UTF-8")?.to_owned(),
    ))
}

/// 推送一个。qb 为 None 时是模拟：做到算出改名方案为止，不碰 qB。
/// torrent_url 可以是 http(s) 种子链接、`upload:<hash>`（手动上传的种子）或磁力链接。
/// 返回 (info-hash, 改名方案 JSON)。
async fn push_one(
    http: &Http,
    qb: Option<(&Qb<'_>, &str)>,
    uploads: &Path,
    p: &PendingPush,
) -> Result<(String, String)> {
    let (dir, base) = split_target(&p.target);
    if p.torrent_url.starts_with("magnet:") {
        return push_magnet(qb, p, dir, base).await;
    }
    let bytes = if let Some(h) = p.torrent_url.strip_prefix("upload:") {
        std::fs::read(uploads.join(format!("{h}.torrent")))?
    } else {
        http.get_bytes(&p.torrent_url).await?
    };
    let meta = torrent::parse(&bytes)?;
    let names: Vec<String> = meta.files.iter().map(|(n, _)| n.clone()).collect();
    let plan = plan_renames(&names, base)?; // 先在本地检查一遍，不行就不推
    let plan_json =
        serde_json::to_string(&serde_json::json!({ "save_path": dir, "renames": plan }))?;
    let Some((qb, qb_dir)) = qb else {
        return Ok((meta.info_hash, plan_json));
    };

    if qb.torrent(&meta.info_hash).await?.is_none() {
        qb.add_stopped(&bytes, qb_dir, TAG).await?;
    }
    rename_and_start(qb, &meta.info_hash, base, 10).await?;
    Ok((meta.info_hash, plan_json))
}

async fn push_magnet(
    qb: Option<(&Qb<'_>, &str)>,
    p: &PendingPush,
    dir: &str,
    base: &str,
) -> Result<(String, String)> {
    let (hash, _) =
        torrent::magnet_info(&p.torrent_url).ok_or_else(|| anyhow::anyhow!("磁力链接格式不对"))?;
    let Some((qb, qb_dir)) = qb else {
        let plan = serde_json::json!({ "save_path": dir, "renames": [], "note": "磁力链接：文件列表要等 qB 拿到元数据后才知道" });
        return Ok((hash, plan.to_string()));
    };
    if qb.torrent(&hash).await?.is_none() {
        qb.add_magnet(&p.torrent_url, qb_dir, TAG).await?;
    }
    // 元数据可能要等一阵；这次等不到就报错，下一轮重试（那时种子已在 qB 里，不会重复添加）
    let plan = rename_and_start(qb, &hash, base, 60).await?;
    Ok((
        hash,
        serde_json::to_string(&serde_json::json!({ "save_path": dir, "renames": plan }))?,
    ))
}

/// 等 qB 里出现文件列表，按计划改名，然后开始下载。
async fn rename_and_start(
    qb: &Qb<'_>,
    hash: &str,
    base: &str,
    wait_secs: u64,
) -> Result<Vec<(String, String)>> {
    let mut files = Vec::new();
    for _ in 0..wait_secs * 2 {
        files = match qb.files(hash).await {
            Ok(files) => files,
            Err(e) if crate::health::is_network_error(&e) => return Err(e),
            Err(_) => Vec::new(),
        };
        if !files.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    if files.is_empty() {
        bail!("qB 里还没有这个种子的文件列表（磁力链接可能还在找元数据）");
    }
    let qnames: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
    let plan = plan_renames(&qnames, base)?;
    let original_indices: HashMap<_, _> =
        files.iter().map(|f| (f.name.as_str(), f.index)).collect();
    for (old, new) in &plan {
        if old != new {
            qb.rename_file(hash, old, new)
                .await
                .with_context(|| format!("qB 改名失败：「{old}」→「{new}」"))?;
        }
    }
    // qB 的改名由 libtorrent 异步完成，接口返回时文件名不一定已经变了：回读几次再下结论。
    let mut mismatch = None;
    for (attempt, wait_ms) in [0u64, 500, 1000, 2000, 4000].into_iter().enumerate() {
        if wait_ms > 0 {
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }
        let updated = match qb.files(hash).await {
            Ok(v) => v,
            Err(e) if attempt < 4 => {
                mismatch = Some(format!("qB 改名后回读文件列表失败：{e:#}"));
                continue;
            }
            Err(e) => return Err(e).context("qB 改名后回读文件列表失败"),
        };
        let actual: HashMap<_, _> = updated.iter().map(|f| (f.index, f.name.as_str())).collect();
        mismatch = plan.iter().find_map(|(old, expected)| {
            let index = original_indices[old.as_str()];
            match actual.get(&index) {
                Some(&name) if name == expected => None,
                Some(name) => Some(format!(
                    "qB 改名未生效：「{old}」应改为「{expected}」，回读为「{name}」"
                )),
                None => Some(format!(
                    "qB 改名回读缺少文件：「{old}」应改为「{expected}」（文件编号 {index}）"
                )),
            }
        });
        if mismatch.is_none() {
            break;
        }
    }
    if let Some(m) = mismatch {
        bail!("{m}");
    }
    qb.start(hash).await?;
    Ok(plan)
}

enum PushOutcome {
    InLibrary(String),
    Pushed { hash: String, plan: String },
}

pub async fn run(
    cfg: &Config,
    http: &Http,
    qb: Option<&Qb<'_>>,
    store: &Store,
    uploads: &Path,
    limit: Option<usize>,
) -> Result<(usize, usize)> {
    let pending = store.pending_pushes(limit)?;
    let (mut ok, mut failed) = (0, 0);
    let (mode, label) = if qb.is_some() {
        ("real", "推送")
    } else {
        ("dry", "模拟推送")
    };
    for p in pending {
        let (dir, base) = split_target(&p.target);
        let result = async {
            let relative = library_relative_dir(dir, base, &cfg.library_root)?;
            if let Some(name) = existing_video(dir, base) {
                return Ok(PushOutcome::InLibrary(name));
            }
            let qb_dir = match qb {
                Some(_) => qb_save_dir(
                    dir,
                    relative,
                    cfg.qb.as_ref().and_then(|q| q.library_root.as_deref()),
                )?,
                None => Cow::Borrowed(dir),
            };
            let (hash, plan) = push_one(
                http,
                qb.map(|client| (client, qb_dir.as_ref())),
                uploads,
                &p,
            )
            .await?;
            Ok::<_, anyhow::Error>(PushOutcome::Pushed { hash, plan })
        }
        .await;
        match result {
            Ok(PushOutcome::InLibrary(name)) => {
                let plan = serde_json::json!({ "save_path": dir, "existing": name }).to_string();
                store.mark_pushed(p.decision_id, "", "library", &plan)?;
                println!("[库里已有] {dir}/{name}，不推");
            }
            Ok(PushOutcome::Pushed { hash, plan }) => {
                store.mark_pushed(p.decision_id, &hash, mode, &plan)?;
                // 真推成功后，上传的种子文件就不用留了
                if mode == "real" {
                    if let Some(h) = p.torrent_url.strip_prefix("upload:") {
                        let _ = std::fs::remove_file(uploads.join(format!("{h}.torrent")));
                    }
                }
                println!("[{label}] {}", p.target);
                ok += 1;
            }
            Err(e) => {
                if let Some(error) = crate::health::dependency_error(&e)
                    .filter(|e| e.1.kind == crate::health::Kind::Network)
                {
                    store.mark_push_error(
                        p.decision_id,
                        &format!("{} {error}", crate::health::WAIT_PUSH_PREFIX),
                    )?;
                } else {
                    let msg = format!("{e:#}");
                    store.mark_push_error(p.decision_id, &msg)?;
                    eprintln!("[{label}失败] {}：{msg}", p.target);
                }
                failed += 1;
            }
        }
    }
    Ok((ok, failed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_only_a_component_prefix_of_local_library() {
        let map = |local, dir, remote| {
            let relative = library_relative_dir(dir, "Show S01E01", local)?;
            qb_save_dir(dir, relative, remote).map(Cow::into_owned)
        };
        let dir = "/media/Anime/Show/Season 1";
        assert_eq!(map("/media/Anime", dir, None).unwrap(), dir);
        assert_eq!(map("/media/Anime/", dir, Some(" ")).unwrap(), dir);
        assert_eq!(map("/media/Anime", dir, Some("/media/Anime")).unwrap(), dir);
        assert_eq!(
            map("/media/Anime/", dir, Some("/downloads/Anime///")).unwrap(),
            "/downloads/Anime/Show/Season 1"
        );
        assert_eq!(
            map("/media/Anime/", "/media/Anime", Some("/downloads/Anime/")).unwrap(),
            "/downloads/Anime"
        );
        assert_eq!(map("/", "/Show", Some("/")).unwrap(), "/Show");
        for outside in [
            "/media/Animation2/Show",
            "/other/Show",
            "/media/Anime/../Show",
        ] {
            assert!(
                map("/media/Anime", outside, Some("/downloads/Anime")).is_err(),
                "{outside}"
            );
        }
        assert!(map("/media/Anime", dir, Some("relative/qb")).is_err());
    }

    #[tokio::test]
    async fn push_maps_only_qb_destination_and_keeps_local_checks_and_records() {
        use axum::{
            Router,
            extract::Multipart,
            routing::{get, post},
        };
        use std::sync::{Arc, Mutex};
        let adds = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route("/api/v2/torrents/info", get(|| async { "[]" }))
            .route(
                "/api/v2/torrents/add",
                post({
                    let adds = adds.clone();
                    move |mut form: Multipart| async move {
                        let (mut path, mut kind) = (None, None);
                        while let Some(field) = form.next_field().await.unwrap() {
                            match field.name() {
                                Some("savepath") => path = Some(field.text().await.unwrap()),
                                Some("torrents") => kind = Some("种子"),
                                Some("urls") => kind = Some("磁力"),
                                _ => {}
                            }
                        }
                        adds.lock().unwrap().push((kind.unwrap(), path.unwrap()));
                        "Ok."
                    }
                }),
            )
            .route(
                "/api/v2/torrents/files",
                get(|| async { r#"[{"index":0,"name":"Show S01E01.mkv"}]"# }),
            )
            .route("/api/v2/torrents/start", post(|| async {}));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temp = std::env::temp_dir().join(format!(
            "banri-push-paths-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let local = temp.join("local/Anime");
        let library_dir = local.join("已有/Season 1");
        let uploads = temp.join("uploads");
        std::fs::create_dir_all(&library_dir).unwrap();
        std::fs::create_dir_all(&uploads).unwrap();
        std::fs::write(library_dir.join("Show S01E01.mkv"), []).unwrap();
        std::fs::write(
            uploads.join("test.torrent"),
            b"d4:infod6:lengthi5e4:name5:a.mkv12:piece lengthi1e6:pieces0:ee",
        )
        .unwrap();
        let db = temp.join("test.db");
        let store = Store::open(&db).unwrap();
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "library_root": local, "qb": {"url": url, "library_root": "/qb/Animation/"},
        }))
        .unwrap();
        let qb = Qb::new(&url, None).unwrap();
        let magnet = "magnet:?xt=urn:btih:947e5c3d8e5fc9ebb7da091ca1560447cdfb4d36";
        let outside = temp.join("local/Animation2/Season 1");
        // 即使库外恰好有同名文件，也必须先拒绝库外目标。
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("Show S01E01.mkv"), []).unwrap();
        for (n, dir, torrent) in [
            (1, local.join("种子/Season 1"), "upload:test"),
            (2, local.join("磁力/Season 1"), magnet),
            (3, library_dir, magnet),
            (4, outside, magnet),
        ] {
            let target = dir.join("Show S01E01");
            let id = store
                .record(&crate::store::NewDecision {
                    guid: &n.to_string(),
                    source: "test",
                    title: "Show",
                    torrent_url: Some(torrent),
                    pub_date: None,
                    pub_raw: None,
                    mikan_bangumi_id: None,
                    subgroup_id: None,
                    bgm_subject_id: Some(1),
                    bgm_episode_id: Some(n),
                    parsed: None,
                    kind: "download",
                    reason: None,
                    target: target.to_str(),
                })
                .unwrap();
            store.claim(n, 1, id).unwrap();
        }
        assert_eq!(
            run(
                &cfg,
                &Http::new().unwrap(),
                Some(&qb),
                &store,
                &uploads,
                None
            )
            .await
            .unwrap(),
            (2, 1)
        );
        assert_eq!(
            *adds.lock().unwrap(),
            [
                ("种子", "/qb/Animation/种子/Season 1".into()),
                ("磁力", "/qb/Animation/磁力/Season 1".into())
            ]
        );
        let conn = rusqlite::Connection::open(db).unwrap();
        for (n, kind, mode) in [
            (1, "种子", "real"),
            (2, "磁力", "real"),
            (3, "已有", "library"),
        ] {
            let (target, saved_mode, plan): (String, String, String) = conn
                .query_row(
                    "SELECT target, push_mode, push_plan FROM decision WHERE bgm_episode_id=?1",
                    [n],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            let dir = local.join(kind).join("Season 1");
            assert_eq!(saved_mode, mode);
            assert_eq!(target, dir.join("Show S01E01").to_str().unwrap());
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&plan).unwrap()["save_path"],
                dir.to_str().unwrap()
            );
        }
        let issues = store.problems().unwrap();
        assert_eq!(issues.len(), 1);
        assert!(
            issues[0]
                .push_error
                .as_deref()
                .unwrap()
                .contains("不在本地媒体库")
        );
        drop(conn);
        drop(store);
        server.abort();
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// `stale_readbacks`：前几次回读字幕仍是旧名（模拟 qB 异步改名）；usize::MAX 表示一直没改成。
    async fn check_rename_readback(stale_readbacks: usize) {
        let subtitle_updated = stale_readbacks != usize::MAX;
        use axum::{
            Router,
            routing::{get, post},
        };
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route("/api/v2/torrents/files", get({
                let calls = calls.clone();
                move || async move {
                    let mut calls = calls.lock().unwrap();
                    let readback = !calls.is_empty();
                    calls.push(if readback { "回读" } else { "读取" });
                    let readbacks = calls.iter().filter(|c| **c == "回读").count();
                    if readback {
                        // 改名后顺序可能变，必须按 index 核对。
                        match readbacks > stale_readbacks {
                            true => r#"[{"index":1,"name":"Show S01E05.sc.ass"},{"index":0,"name":"Show S01E05.mkv"}]"#,
                            false => r#"[{"index":1,"name":"old.sc.ass"},{"index":0,"name":"Show S01E05.mkv"}]"#,
                        }
                    } else {
                        r#"[{"index":0,"name":"old.mkv"},{"index":1,"name":"old.sc.ass"}]"#
                    }
                }
            }))
            .route("/api/v2/torrents/renameFile", post({
                let calls = calls.clone();
                move || async move { calls.lock().unwrap().push("改名"); }
            }))
            .route("/api/v2/torrents/start", post({
                let calls = calls.clone();
                move || async move { calls.lock().unwrap().push("开始"); }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let qb = Qb::new(&format!("http://{}", listener.local_addr().unwrap()), None).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let result = rename_and_start(&qb, "fake-hash", "Show S01E05", 1).await;
        if subtitle_updated {
            assert_eq!(result.unwrap().len(), 2);
            let mut expected = vec!["读取", "改名", "改名"];
            expected.extend(std::iter::repeat_n("回读", stale_readbacks + 1));
            expected.push("开始");
            assert_eq!(*calls.lock().unwrap(), expected);
        } else {
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.contains("改名未生效")
                    && msg.contains("old.sc.ass")
                    && msg.contains("Show S01E05.sc.ass"),
                "{msg}"
            );
            assert_eq!(
                *calls.lock().unwrap(),
                [
                    "读取", "改名", "改名", "回读", "回读", "回读", "回读", "回读"
                ]
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn starts_after_verified_rename() {
        check_rename_readback(0).await;
    }

    #[tokio::test]
    async fn waits_for_async_rename_before_start() {
        check_rename_readback(2).await;
    }

    #[tokio::test]
    async fn does_not_start_after_partial_rename() {
        check_rename_readback(usize::MAX).await;
    }

    #[test]
    fn renames_video_and_subs() {
        let files = vec![
            "[LoliHouse] Show - 05 [1080p].mkv".to_string(),
            "[LoliHouse] Show - 05 [1080p].sc.ass".to_string(),
            "readme.txt".to_string(),
        ];
        let r = plan_renames(&files, "Show S01E05").unwrap();
        assert_eq!(r[0].1, "Show S01E05.mkv");
        assert_eq!(r[1].1, "Show S01E05.sc.ass");
        assert_eq!(r[2].1, ".extras/Show S01E05/readme.txt");
        assert_eq!(r.len(), 3);
    }

    #[test]
    fn finds_existing_video() {
        let dir = std::env::temp_dir().join(format!("banri-ex-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["Show S01E01.mkv", "Show S01E02.nfo", "Show S01E03.5.mkv"] {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        let d = dir.to_str().unwrap();
        assert_eq!(
            existing_video(d, "Show S01E01").as_deref(),
            Some("Show S01E01.mkv")
        );
        assert_eq!(existing_video(d, "Show S01E02"), None); // 只有 nfo 不算
        assert_eq!(existing_video(d, "Show S01E03"), None); // E03.5 不是 E03
        assert_eq!(
            existing_video(d, "Show S01E03.5").as_deref(),
            Some("Show S01E03.5.mkv")
        );
        assert_eq!(existing_video("/nonexistent/x", "Show S01E01"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_multiple_videos() {
        let files = vec!["a.mkv".to_string(), "b.mkv".to_string()];
        assert!(plan_renames(&files, "x").is_err());
    }
}
