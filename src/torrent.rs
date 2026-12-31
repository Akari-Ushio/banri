//! 解析 .torrent 文件：info-hash 和文件列表。只实现需要的那部分 bencode。

use anyhow::{Result, anyhow, bail};

#[derive(Debug, Clone)]
pub struct TorrentMeta {
    pub info_hash: String,
    pub name: String,
    /// 种子里的文件，路径不含顶层文件夹（与 qB 的“不创建子文件夹”布局一致）
    pub files: Vec<(String, u64)>,
}

enum Val<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    List(Vec<Val<'a>>),
    Dict(Vec<(&'a [u8], Val<'a>, (usize, usize))>),
}

struct P<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> P<'a> {
    fn val(&mut self) -> Result<Val<'a>> {
        match self.b.get(self.i).copied() {
            Some(b'i') => {
                self.i += 1;
                let end = self.find(b'e')?;
                let n = std::str::from_utf8(&self.b[self.i..end])?.parse()?;
                self.i = end + 1;
                Ok(Val::Int(n))
            }
            Some(b'l') => {
                self.i += 1;
                let mut v = Vec::new();
                while self.b.get(self.i) != Some(&b'e') {
                    v.push(self.val()?);
                }
                self.i += 1;
                Ok(Val::List(v))
            }
            Some(b'd') => {
                self.i += 1;
                let mut v = Vec::new();
                while self.b.get(self.i) != Some(&b'e') {
                    let Val::Bytes(k) = self.val()? else {
                        bail!("字典键不是字符串")
                    };
                    let start = self.i;
                    let val = self.val()?;
                    v.push((k, val, (start, self.i)));
                }
                self.i += 1;
                Ok(Val::Dict(v))
            }
            Some(c) if c.is_ascii_digit() => {
                let colon = self.find(b':')?;
                let len: usize = std::str::from_utf8(&self.b[self.i..colon])?.parse()?;
                let start = colon + 1;
                let end = start
                    .checked_add(len)
                    .filter(|&e| e <= self.b.len())
                    .ok_or_else(|| anyhow!("字符串越界"))?;
                self.i = end;
                Ok(Val::Bytes(&self.b[start..end]))
            }
            _ => bail!("bencode 格式错误（位置 {}）", self.i),
        }
    }

    fn find(&self, c: u8) -> Result<usize> {
        self.b[self.i..]
            .iter()
            .position(|&x| x == c)
            .map(|p| p + self.i)
            .ok_or_else(|| anyhow!("bencode 截断"))
    }
}

fn get<'v, 'a>(d: &'v [(&'a [u8], Val<'a>, (usize, usize))], key: &str) -> Option<&'v Val<'a>> {
    d.iter()
        .find(|(k, _, _)| *k == key.as_bytes())
        .map(|(_, v, _)| v)
}

fn text(v: Option<&Val>) -> Option<String> {
    match v {
        Some(Val::Bytes(b)) => Some(String::from_utf8_lossy(b).into_owned()),
        _ => None,
    }
}

pub fn parse(bytes: &[u8]) -> Result<TorrentMeta> {
    let mut p = P { b: bytes, i: 0 };
    let Val::Dict(top) = p.val()? else {
        bail!("种子顶层不是字典")
    };
    let (info, span) = top
        .iter()
        .find(|(k, _, _)| *k == b"info")
        .map(|(_, v, s)| (v, *s))
        .ok_or_else(|| anyhow!("种子里没有 info"))?;
    let Val::Dict(info) = info else {
        bail!("info 不是字典")
    };
    let info_hash = sha1_smol::Sha1::from(&bytes[span.0..span.1])
        .digest()
        .to_string();
    let name = text(get(info, "name.utf-8"))
        .or_else(|| text(get(info, "name")))
        .unwrap_or_default();
    let mut files = Vec::new();
    match get(info, "files") {
        Some(Val::List(list)) => {
            for f in list {
                let Val::Dict(f) = f else { continue };
                let len = match get(f, "length") {
                    Some(Val::Int(n)) => *n as u64,
                    _ => 0,
                };
                let path = get(f, "path.utf-8").or_else(|| get(f, "path"));
                if let Some(Val::List(parts)) = path {
                    let parts: Vec<String> = parts.iter().filter_map(|x| text(Some(x))).collect();
                    files.push((parts.join("/"), len));
                }
            }
        }
        _ => {
            let len = match get(info, "length") {
                Some(Val::Int(n)) => *n as u64,
                _ => 0,
            };
            files.push((name.clone(), len));
        }
    }
    Ok(TorrentMeta {
        info_hash,
        name,
        files,
    })
}

/// 解析磁力链接，返回 (十六进制 info-hash, 显示名)。
pub fn magnet_info(url: &str) -> Option<(String, Option<String>)> {
    let q = url.strip_prefix("magnet:?")?;
    let mut hash = None;
    let mut dn = None;
    for kv in q.split('&') {
        let (k, v) = kv.split_once('=')?;
        match k {
            "xt" => {
                let h = v.strip_prefix("urn:btih:")?;
                hash = match h.len() {
                    40 if h.bytes().all(|b| b.is_ascii_hexdigit()) => Some(h.to_ascii_lowercase()),
                    32 => base32_to_hex(h),
                    _ => None,
                };
            }
            "dn" => dn = Some(percent_decode(v)),
            _ => {}
        }
    }
    Some((hash?, dn))
}

fn base32_to_hex(s: &str) -> Option<String> {
    let mut bits: u64 = 0;
    let mut n = 0;
    let mut out = String::new();
    for c in s.bytes() {
        let v = match c.to_ascii_uppercase() {
            c @ b'A'..=b'Z' => c - b'A',
            c @ b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        } as u64;
        bits = (bits << 5) | v;
        n += 5;
        while n >= 8 {
            n -= 8;
            out.push_str(&format!("{:02x}", (bits >> n) & 0xff));
        }
    }
    (out.len() == 40).then_some(out)
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                if let Ok(v) =
                    u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16)
                {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b'%');
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn ext(path: &str) -> String {
    path.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

pub fn is_video(path: &str) -> bool {
    matches!(
        ext(path).as_str(),
        "mkv" | "mp4" | "avi" | "webm" | "m2ts" | "ts" | "mov"
    )
}

/// RSS 回退只数正片。附带文件用独立标记识别，不能按子串过滤番名。
pub(crate) fn is_episode_video(path: &str) -> bool {
    use regex::Regex;
    use std::sync::LazyLock;

    static EXTRA_DIR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:(?:NCOP|NCED|OP|ED|Menu|PV|CM|预告|預告|特典|Sample)(?:s|[ _-]*[0-9]+)?|Extras|Bonus)$").unwrap()
    });
    static EXTRA_FILE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?ix)(?: ^ | [\[\(【] | [\s_.-]+ )
            (?:NCOP|NCED|OP|ED|Menu|PV|CM|预告|預告|特典|Sample)
            (?:(?:[\s_.]*|-)[0-9]+)? [\]\)】]?
            (?:[\s_.-]*(?:\[[^\]]*\]|\([^\)]*\)|【[^】]*】))* \s*$",
        )
        .unwrap()
    });
    if !is_video(path) {
        return false;
    }
    let mut parts = path.rsplit('/');
    let stem = parts
        .next()
        .unwrap_or_default()
        .rsplit_once('.')
        .map_or("", |(stem, _)| stem);
    // 「Show OP - 01」中的带空格横线是集数分隔符，不算 OP 的编号。
    !EXTRA_FILE.is_match(stem) && !parts.any(|dir| EXTRA_DIR.is_match(dir.trim()))
}

pub fn is_subtitle(path: &str) -> bool {
    matches!(ext(path).as_str(), "ass" | "ssa" | "srt" | "sup" | "vtt")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn episode_video_ignores_only_distinct_extra_markers() {
        for path in [
            "Show - NCOP01 [1080p].mp4",
            "Example.NCOP01.mkv",
            "Example.NCED.01.[1080p].mkv",
            "NCED/creditless.mkv",
            "Show [OP].mp4",
            "Show [ED2].mp4",
            "Menu.m2ts",
            "PV1.mp4",
            "CM/Show - 01.mp4",
            "Show/预告.mp4",
            "特典/making of.mp4",
            "Sample.mp4",
            "Show - 01.ass",
        ] {
            assert!(!is_episode_video(path), "{path}");
        }
        for path in [
            "OP Brigade/Show - 01.mp4",
            "EDENS ZERO - 01.mp4",
            "Example.OPERA - 01.mp4",
            "Show OP - 01.mp4",
            "Special Menu - 01.mp4",
            "PV River - 01.mp4",
        ] {
            assert!(is_episode_video(path), "{path}");
        }
    }

    #[test]
    fn single_file() {
        // d4:infod6:lengthi5e4:name5:a.mkv12:piece lengthi1e6:pieces0:ee
        let b = b"d4:infod6:lengthi5e4:name5:a.mkv12:piece lengthi1e6:pieces0:ee";
        let m = parse(b).unwrap();
        assert_eq!(m.name, "a.mkv");
        assert_eq!(m.files, vec![("a.mkv".to_string(), 5)]);
        let info = b"d6:lengthi5e4:name5:a.mkv12:piece lengthi1e6:pieces0:e";
        assert_eq!(
            m.info_hash,
            sha1_smol::Sha1::from(&info[..]).digest().to_string()
        );
    }

    #[test]
    fn magnet() {
        let (h, dn) = magnet_info("magnet:?xt=urn:btih:947E5C3D8E5FC9EBB7DA091CA1560447CDFB4D36&dn=%5BLoliHouse%5D%20Show%20-%2005&tr=x").unwrap();
        assert_eq!(h, "947e5c3d8e5fc9ebb7da091ca1560447cdfb4d36");
        assert_eq!(dn.as_deref(), Some("[LoliHouse] Show - 05"));
        // base32 形式
        let (h2, _) = magnet_info("magnet:?xt=urn:btih:SR7FYPMOL7E6XN62BEOKCVQEI7G7WTJW").unwrap();
        assert_eq!(h2, "947e5c3d8e5fc9ebb7da091ca1560447cdfb4d36");
    }

    #[test]
    fn multi_file() {
        let b = b"d4:infod5:filesld6:lengthi3e4:pathl5:a.mkveed6:lengthi1e4:pathl4:subs5:a.asseee4:name3:dir12:piece lengthi1e6:pieces0:ee";
        let m = parse(b).unwrap();
        assert_eq!(
            m.files,
            vec![("a.mkv".to_string(), 3), ("subs/a.ass".to_string(), 1)]
        );
    }
}
