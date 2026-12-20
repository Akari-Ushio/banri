//! 常驻：定时扫描一轮并推送。网页上的“立即扫描”和手动补集会提前唤醒它。

use crate::{config, decide, http::Http, library, notify, push, qb, scan, store::Store};
use anyhow::Result;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Default)]
struct VersionProbe {
    next: Option<(String, tokio::time::Instant)>,
}

impl VersionProbe {
    async fn check(&mut self, store: &Store, url: &str, client: &qb::Qb<'_>) -> Result<()> {
        let now = tokio::time::Instant::now();
        if self
            .next
            .as_ref()
            .is_some_and(|(previous, at)| previous == url && now < *at)
        {
            return Ok(());
        }
        let result = match tokio::time::timeout(Duration::from_secs(5), client.version()).await {
            Ok(result) => result,
            Err(e) => client.observe(Err(e.into())),
        };
        let delay = if let Ok(version) = result {
            qb::record_version(store, url, &version)?;
            Duration::from_secs(86400) // 有事才找 qB：版本一天复查一次就够发现升级
        } else {
            // 探测失败不改变上次已知状态，也不阻塞现有推送流程。
            Duration::from_secs(300)
        };
        self.next = Some((url.into(), tokio::time::Instant::now() + delay));
        Ok(())
    }
}

/// 扫描一轮并推送，返回一行摘要。结果也写进状态，供网页显示。
async fn round(
    data: &Path,
    store: &Store,
    http: &Http,
    interval_min: u64,
    probe: &mut VersionProbe,
) -> Result<String> {
    let started = chrono::Local::now();
    let res: Result<String> = async {
        let cfg = config::Config::load(data)?;
        let lib = library::LibraryIndex::load(Path::new(&cfg.library_root), data);
        let outcomes = scan::run(&cfg, http, store, &lib, true).await?;
        for o in &outcomes {
            let name = o
                .subject
                .as_ref()
                .map(|s| s.display_name().to_string())
                .unwrap_or_else(|| "?".into());
            let what = match &o.verdict {
                decide::Verdict::Download { target } => format!("下载 → {target}"),
                decide::Verdict::Hold { reason, .. } => format!("挂起：{reason}"),
                decide::Verdict::Skip(_) | decide::Verdict::WaitDependency(_) => continue,
            };
            println!("  {name}：{what}");
        }
        let qb = match &cfg.qb {
            Some(q) => {
                // 凭据配置出错时本轮不推，daemon 仍继续；问题页独立显示文件诊断。
                let client = qb::Qb::new(&q.url, q.creds(data)?)?.tracked(store);
                probe.check(store, &q.url, &client).await?;
                Some(client)
            }
            None => {
                probe.next = None;
                None
            }
        };
        let (ok, failed) =
            push::run(&cfg, http, qb.as_ref(), store, &data.join("uploads"), None).await?;
        let skipped = outcomes
            .iter()
            .filter(|o| o.verdict.kind() == "skip")
            .count();
        let waiting = outcomes
            .iter()
            .filter(|o| matches!(o.verdict, decide::Verdict::WaitDependency(_)))
            .count();
        let waiting = if waiting > 0 {
            format!("，等待依赖 {waiting}")
        } else {
            String::new()
        };
        Ok(format!(
            "本轮 {} 条（跳过 {skipped}{waiting}），{}成功 {ok} 失败 {failed}",
            outcomes.len(),
            if qb.is_some() {
                "推送"
            } else {
                "模拟推送"
            }
        ))
    }
    .await;
    let line = match &res {
        Ok(s) => s.clone(),
        Err(e) => format!("出错：{e:#}"),
    };
    println!("[{}] {line}", started.format("%m-%d %H:%M"));
    store.set_status("last_scan", &line)?;
    if let Err(e) = notify::tick(data, store, interval_min).await {
        eprintln!("通知调度失败：{}", crate::http::redact(&format!("{e:#}")));
    }
    res
}

pub async fn run_forever(
    data: &Path,
    store: &Store,
    http: &Http,
    interval_min: u64,
    kick: Arc<Notify>,
) -> ! {
    if let Err(e) = store.prune() {
        eprintln!("启动清理决定记录失败：{e:#}");
    }
    let mut next_prune = tokio::time::Instant::now() + Duration::from_secs(86400);
    let mut probe = VersionProbe::default();
    crate::update::load(store);
    let mut next_update_check = tokio::time::Instant::now();
    loop {
        if tokio::time::Instant::now() >= next_update_check {
            let ok = crate::update::check(store, http).await.is_ok();
            // 成功一天一次；失败（离线、被限流）一小时后再试
            next_update_check = tokio::time::Instant::now()
                + Duration::from_secs(if ok { 86400 } else { 3600 });
        }
        let _ = round(data, store, http, interval_min, &mut probe).await;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(interval_min * 60)) => {}
            _ = kick.notified() => {}
            _ = tokio::time::sleep_until(next_prune) => {}
        }
        if tokio::time::Instant::now() >= next_prune {
            if let Err(e) = store.prune() {
                eprintln!("每日清理决定记录失败：{e:#}");
            }
            next_prune = tokio::time::Instant::now() + Duration::from_secs(86400);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    #[tokio::test]
    async fn q_b_version_probe_is_throttled_and_keeps_issue_on_failure() {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new().route(
            "/api/v2/app/version",
            axum::routing::get({
                let calls = calls.clone();
                move || async move {
                    use axum::http::StatusCode;
                    match calls.fetch_add(1, Relaxed) {
                        0 => (StatusCode::OK, "v4.5.2"),
                        1 => (StatusCode::SERVICE_UNAVAILABLE, "offline"),
                        _ => (StatusCode::OK, "v4.6.0"),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let store = Store::open(Path::new(":memory:")).unwrap();
        use crate::health::{self, Dependency, Kind};
        let client = qb::Qb::new(&url, None).unwrap().tracked(&store);
        let mut probe = VersionProbe::default();

        probe.check(&store, &url, &client).await.unwrap();
        let issue = qb::version_issue(&store, &url).unwrap().unwrap();
        probe.check(&store, &url, &client).await.unwrap();
        assert_eq!(calls.load(Relaxed), 1);
        probe.next = None;
        probe.check(&store, &url, &client).await.unwrap();
        assert_eq!(qb::version_issue(&store, &url).unwrap(), Some(issue));
        let status = health::load(&store, Dependency::Qb).unwrap();
        assert_eq!(status.error.unwrap().kind, Kind::Network);
        assert!(status.last_success.is_some() && status.network_since.is_some());
        probe.next = None;
        probe.check(&store, &url, &client).await.unwrap();
        assert!(qb::version_issue(&store, &url).unwrap().is_none());
        assert!(
            health::load(&store, Dependency::Qb)
                .unwrap()
                .error
                .is_none()
        );
        assert_eq!(calls.load(Relaxed), 3);
        server.abort();
    }
}
