//! 新版本提醒：每天问一次 GitHub 最新 release，只记录，不自动升级。

use crate::{http::Http, store::Store};
use anyhow::Result;

pub const REPO_URL: &str = "https://github.com/Akari-Ushio/banri";
const API_URL: &str = "https://api.github.com/repos/Akari-Ushio/banri/releases/latest";
const KEY: &str = "latest_release";

/// "v1.11.2" / "1.11.2" → [1,11,2]；解析不了返回 None。
fn parse_ver(s: &str) -> Option<Vec<u64>> {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let core = s.split(['-', '+']).next()?;
    let v: Option<Vec<u64>> = core.split('.').map(|p| p.parse().ok()).collect();
    v.filter(|v| !v.is_empty())
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_ver(latest), parse_ver(current)) {
        (Some(mut a), Some(mut b)) => {
            let n = a.len().max(b.len());
            a.resize(n, 0);
            b.resize(n, 0);
            a > b
        }
        _ => false,
    }
}

static LATEST: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

fn remember(tag: &str) {
    let newer = is_newer(tag, env!("CARGO_PKG_VERSION"))
        .then(|| tag.trim().trim_start_matches(['v', 'V']).to_string());
    if let Ok(mut g) = LATEST.write() {
        *g = newer;
    }
}

/// 启动时把上次记录的结果读进内存，离线时也能继续提醒。
pub fn load(store: &Store) {
    if let Ok(Some((tag, _))) = store.status(KEY) {
        remember(&tag);
    }
}

/// 比当前运行版本更新的版本号（不含 v 前缀）。页面渲染只读内存，不碰网络。
pub fn newer_available() -> Option<String> {
    LATEST.read().ok()?.clone()
}

pub fn release_url(version: &str) -> String {
    format!("{REPO_URL}/releases/tag/v{version}")
}

/// 查一次并记录；失败不影响别的流程，下次再试。
pub async fn check(store: &Store, http: &Http) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct Rel {
        tag_name: String,
    }
    let rel: Rel = tokio::time::timeout(std::time::Duration::from_secs(10), http.get_json(API_URL))
        .await??;
    remember(&rel.tag_name);
    store.set_status(KEY, &rel.tag_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("v1.11.2", "1.11.0"));
        assert!(is_newer("1.12", "1.11.9"));
        assert!(!is_newer("v1.11.0", "1.11.0"));
        assert!(!is_newer("v1.10.9", "1.11.0"));
        assert!(!is_newer("nightly", "1.11.0"));
    }
}
