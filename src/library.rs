//! 媒体库索引：系列文件夹里 Jellyfin 写的 tvshow.nfo 记着系列第一部的 Bangumi ID，
//! 据此沿用已有的系列文件夹，不另起新名字。

use regex::Regex;
use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

static RE_BGM_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<bangumiid>\s*(\d+)\s*</bangumiid>").unwrap());

#[derive(Debug, Default)]
pub struct LibraryIndex {
    by_bgm: HashMap<u32, String>,
}

impl LibraryIndex {
    /// 优先直接读媒体库；读不到时（开发机上）用数据目录里的快照 library-index.tsv（每行“ID<TAB>文件夹名”）。
    pub fn load(library_root: &Path, data_dir: &Path) -> LibraryIndex {
        let mut idx = LibraryIndex::default();
        if let Ok(rd) = std::fs::read_dir(library_root) {
            for ent in rd.flatten() {
                let Ok(nfo) = std::fs::read_to_string(ent.path().join("tvshow.nfo")) else {
                    continue;
                };
                if let (Some(c), Some(name)) = (RE_BGM_ID.captures(&nfo), ent.file_name().to_str())
                {
                    if let Ok(id) = c[1].parse() {
                        idx.by_bgm.insert(id, name.to_string());
                    }
                }
            }
        } else if let Ok(text) = std::fs::read_to_string(data_dir.join("library-index.tsv")) {
            for line in text.lines() {
                if let Some((id, name)) = line.split_once('\t') {
                    if let Ok(id) = id.trim().parse() {
                        idx.by_bgm.insert(id, name.to_string());
                    }
                }
            }
        }
        idx
    }

    pub fn folder_for(&self, root_subject: u32) -> Option<&str> {
        self.by_bgm.get(&root_subject).map(String::as_str)
    }

    #[cfg(test)]
    pub fn from_pairs(pairs: &[(u32, &str)]) -> LibraryIndex {
        LibraryIndex {
            by_bgm: pairs.iter().map(|(i, n)| (*i, n.to_string())).collect(),
        }
    }

    pub fn len(&self) -> usize {
        self.by_bgm.len()
    }
}
