//! 配置文件：放在数据目录里的 config.json，不进代码仓库（RSS 链接里有个人 token）。

use crate::decide::Prefs;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// RSS 链接：兼容旧版字符串数组，写入时统一用对象。
    #[serde(default)]
    pub feeds: Vec<FeedEntry>,
    /// 番之理看到的本地媒体库根目录。
    #[serde(default = "default_library")]
    pub library_root: String,
    #[serde(default)]
    pub prefs: Prefs,
    /// 不配就只看不推
    #[serde(default)]
    pub qb: Option<QbConfig>,
    #[serde(default)]
    pub notify: NotifyConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NotifyConfig {
    #[serde(default)]
    pub email: Option<EmailConfig>,
    #[serde(default)]
    pub qq: Option<QqConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailConfig {
    pub server: String,
    pub port: u16,
    /// "ssl" 或 "starttls"；不提供明文 SMTP。
    pub encryption: String,
    pub username: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QqConfig {
    pub app_id: String,
    pub user_openid: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Secrets {
    #[serde(default)]
    pub smtp_password: Option<String>,
    #[serde(default)]
    pub qq_app_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_password: Option<crate::gate::AccessPassword>,
}

impl Secrets {
    pub fn load(data: &Path) -> Result<Self> {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let path = data.join("secrets.json");
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).context("无法打开 secrets.json"),
        };
        let meta = file.metadata()?;
        anyhow::ensure!(
            meta.file_type().is_file() && meta.permissions().mode() & 0o077 == 0,
            "secrets.json 必须是权限 600 的普通文件"
        );
        Ok(serde_json::from_reader(std::io::BufReader::new(file))?)
    }

    pub fn save(&self, data: &Path) -> Result<()> {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        static NEXT_TMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp = data.join(format!(
            "secrets.json.tmp.{}.{}",
            std::process::id(),
            NEXT_TMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        file.write_all(serde_json::to_string(self)?.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(tmp, data.join("secrets.json"))?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbConfig {
    pub url: String,
    /// 不配账号时依赖 qB 的“IP 白名单免认证”
    #[serde(default)]
    pub username: Option<String>,
    /// 密码不写进配置，从这个文件读（权限 600）
    #[serde(default)]
    pub password_file: Option<String>,
    /// qB 看到的媒体库根目录；省略时沿用本地 library_root。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_root: Option<String>,
}

impl QbConfig {
    pub fn validate_password_file(&self, data: &Path) -> Result<()> {
        if let Some(path) = &self.password_file {
            open_qb_password(data, path)?;
        }
        Ok(())
    }

    pub fn creds(&self, data: &Path) -> Result<Option<(String, String)>> {
        use std::io::Read;
        let Some(path) = &self.password_file else {
            return Ok(None);
        };
        let mut file = open_qb_password(data, path)?;
        let Some(user) = &self.username else {
            return Ok(None);
        };
        let mut password = String::new();
        file.read_to_string(&mut password)
            .context("读不到 qB 密码文件；请使用 UTF-8 文本")?;
        Ok(Some((user.clone(), password.trim().to_owned())))
    }
}

pub const QB_PASSWORD_ISSUE: &str = "qb_credentials";

fn open_qb_password(data: &Path, configured: &str) -> Result<std::fs::File> {
    use std::ffi::CString;
    use std::fs::{File, OpenOptions};
    use std::os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    };
    let root = data.canonicalize().context("无法解析番之理数据目录")?;
    let file = root
        .join(configured)
        .canonicalize()
        .context("读不到 qB 密码文件；请先把文件放到数据目录下")?;
    let relative = file
        .strip_prefix(&root)
        .context("qB 密码文件必须在番之理数据目录下（相对路径从数据目录起算）")?;
    let mut parts = relative.components().peekable();
    anyhow::ensure!(
        parts.peek().is_some(),
        "qB 密码文件必须是数据目录中的普通文件"
    );
    let mut dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)
        .context("无法打开番之理数据目录")?;
    while let Some(part) = parts.next() {
        let last = parts.peek().is_none();
        let name = CString::new(part.as_os_str().as_bytes())?;
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | if last {
                libc::O_NONBLOCK
            } else {
                libc::O_DIRECTORY
            };
        // 检查后仍通过固定的目录 FD 逐段打开，不跟随期间被换进去的符号链接。
        // SAFETY: name 已 NUL 终止，dir 在调用期间存活；不传需要 mode 的创建标志。
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
        if fd == -1 {
            return Err(std::io::Error::last_os_error())
                .context("无法安全打开数据目录内的 qB 密码文件");
        }
        // SAFETY: 成功的 openat 返回独占的新 FD，交由 File 关闭。
        dir = unsafe { File::from_raw_fd(fd) };
    }
    anyhow::ensure!(
        dir.metadata()?.is_file(),
        "qB 密码文件必须是数据目录中的普通文件"
    );
    Ok(dir)
}

fn default_library() -> String {
    "/media/Animation".into()
}

/// 一条 RSS；旧配置中“链接 空格 Bangumi 条目”也会转换为此结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "FeedValue")]
pub struct FeedEntry {
    pub url: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub subject: Option<u32>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FeedValue {
    Legacy(String),
    Object(FeedObject),
}

#[derive(Deserialize)]
struct FeedObject {
    url: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    subject: Option<u32>,
}

impl From<FeedValue> for FeedEntry {
    fn from(value: FeedValue) -> Self {
        match value {
            FeedValue::Legacy(s) => parse_feed_line(&s).unwrap_or(FeedEntry {
                url: s,
                name: None,
                subject: None,
            }),
            FeedValue::Object(o) => FeedEntry {
                url: o.url,
                name: o.name,
                subject: o.subject,
            },
        }
    }
}

pub fn parse_subject(s: &str) -> Option<u32> {
    crate::source::single_bgm_link(s)
        .or_else(|| s.strip_prefix("bgm:").and_then(|x| x.parse().ok()))
        .or_else(|| s.parse().ok())
}

pub fn parse_feed_line(line: &str) -> Option<FeedEntry> {
    let mut parts = line.split_whitespace();
    let url = parts.next()?.to_string();
    let subject = parts.find_map(parse_subject);
    Some(FeedEntry {
        url,
        name: None,
        subject,
    })
}

impl Default for Config {
    fn default() -> Self {
        Self {
            feeds: vec![],
            library_root: default_library(),
            prefs: Prefs::default(),
            qb: None,
            notify: NotifyConfig::default(),
        }
    }
}

impl Config {
    /// 首次配置可从空设置页开始；已有但损坏的文件仍需报错。
    pub fn load_or_new(data_dir: &Path) -> Result<Config> {
        if data_dir.join("config.json").exists() {
            Self::load(data_dir)
        } else {
            Ok(Self::default())
        }
    }

    /// 访问 Mikan 用的地址，跟随 RSS 用的域名（见 mikan::base_for）。
    pub fn mikan_base(&self) -> String {
        crate::mikan::base_for(self.feeds.iter().map(|f| f.url.as_str()))
    }

    pub fn feed_entries(&self) -> Vec<FeedEntry> {
        self.feeds
            .iter()
            .filter(|f| !f.url.trim().is_empty())
            .cloned()
            .collect()
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = data_dir.join("config.json");
        let tmp = data_dir.join("config.json.tmp");
        // 配置里有 RSS token：只给属主读写
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(serde_json::to_string_pretty(self)?.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn load(data_dir: &Path) -> Result<Config> {
        let p = data_dir.join("config.json");
        let text =
            std::fs::read_to_string(&p).with_context(|| format!("读不到配置 {}", p.display()))?;
        serde_json::from_str(&text).with_context(|| format!("配置格式不对 {}", p.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_and_new_feeds_round_trip_as_objects() {
        let text = r#"{"feeds":["https://mikanani.me/RSS/MyBangumi?token=secret", "https://nyaa.si/?page=rss&q=Anime https://bgm.tv/subject/12345", {"url":"https://example.org/rss", "name":"手动订阅", "subject":456}]}"#;
        let cfg: Config = serde_json::from_str(text).unwrap();
        assert_eq!(cfg.feeds.len(), 3);
        assert_eq!(
            cfg.feeds[0].url,
            "https://mikanani.me/RSS/MyBangumi?token=secret"
        );
        assert_eq!(cfg.feeds[1].subject, Some(12345));
        assert_eq!(cfg.feeds[2].name.as_deref(), Some("手动订阅"));
        let written = serde_json::to_value(&cfg).unwrap();
        assert!(
            written["feeds"]
                .as_array()
                .unwrap()
                .iter()
                .all(|f| f.is_object())
        );
        let reloaded: Config = serde_json::from_value(written).unwrap();
        assert_eq!(cfg.feeds, reloaded.feeds);
    }

    #[test]
    fn qb_library_root_is_optional_and_round_trips() {
        let base = r#"{"library_root":"/media/Anime","qb":{"url":"http://qb.local"}}"#;
        let mut cfg: Config = serde_json::from_str(base).unwrap();
        assert_eq!(cfg.qb.as_ref().unwrap().library_root, None);
        assert!(
            serde_json::to_value(&cfg).unwrap()["qb"]
                .get("library_root")
                .is_none()
        );
        cfg.qb.as_mut().unwrap().library_root = Some("/downloads/Anime".into());
        let json = serde_json::to_value(cfg).unwrap();
        assert_eq!(json["library_root"], "/media/Anime");
        assert_eq!(json["qb"]["library_root"], "/downloads/Anime");
        assert_eq!(
            serde_json::from_value::<Config>(json)
                .unwrap()
                .qb
                .unwrap()
                .library_root
                .as_deref(),
            Some("/downloads/Anime")
        );
    }

    #[test]
    fn qb_password_only_opens_files_inside_data_dir() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!(
            "banri-qb-file-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let data = base.join("data");
        let sibling = base.join("data-other");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(data.join("qb-password"), "local-key\n").unwrap();
        std::fs::write(sibling.join("key"), "outside").unwrap();
        symlink("qb-password", data.join("internal-link")).unwrap();
        symlink("../data-other/key", data.join("escape")).unwrap();
        symlink("../data-other", data.join("escape-dir")).unwrap();
        let creds = |path: &str| {
            QbConfig {
                url: "http://qb.local".into(),
                username: Some("qb".into()),
                password_file: Some(path.into()),
                library_root: None,
            }
            .creds(&data)
        };
        for path in [
            "qb-password",
            data.join("qb-password").to_str().unwrap(),
            "internal-link",
        ] {
            assert_eq!(creds(path).unwrap().unwrap().1, "local-key");
        }
        for path in [
            "../data-other/key",
            sibling.join("key").to_str().unwrap(),
            "escape",
            "escape-dir/key",
            ".",
            "missing",
        ] {
            assert!(creds(path).is_err(), "{path}");
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn secrets_are_separate_and_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("banri-secret-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let secret = Secrets {
            smtp_password: Some("private-smtp".into()),
            qq_app_secret: Some("private-qq".into()),
            access_password: None,
        };
        secret.save(&dir).unwrap();
        let mode = std::fs::metadata(dir.join("secrets.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(
            Secrets::load(&dir).unwrap().qq_app_secret.as_deref(),
            Some("private-qq")
        );
        Config::default().save(&dir).unwrap();
        let cfg = std::fs::read_to_string(dir.join("config.json")).unwrap();
        assert!(!cfg.contains("private-qq") && !cfg.contains("private-smtp"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn feed_lines() {
        assert_eq!(
            parse_feed_line("https://nyaa.si/?page=rss&q=Gecko  https://bgm.tv/subject/12345"),
            Some(FeedEntry {
                url: "https://nyaa.si/?page=rss&q=Gecko".into(),
                name: None,
                subject: Some(12345)
            })
        );
        assert_eq!(
            parse_feed_line("https://x/rss 678").unwrap().subject,
            Some(678)
        );
        assert_eq!(
            parse_feed_line("https://mikanani.me/RSS/MyBangumi?token=a")
                .unwrap()
                .subject,
            None
        );
    }
}
