//! 只解析种子标题：集数、版本、语言、字幕形式、位深、分辨率、合集标记。
//! 纯函数，不联网。认番不靠这里（见设计说明“关键决定 1”）。

use regex::Regex;
use serde::Serialize;
use std::fmt;
use std::sync::LazyLock;

/// 集数，以 0.1 为单位保存，避免浮点误差：12 → 120，12.5 → 125。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct EpNo(u32);

impl EpNo {
    pub fn parse(s: &str) -> Option<EpNo> {
        let (int, frac) = match s.split_once('.') {
            Some((i, f)) => (i, f),
            None => (s, "0"),
        };
        if frac.len() != 1 {
            return None;
        }
        let i: u32 = int.parse().ok()?;
        let f: u32 = frac.parse().ok()?;
        Some(EpNo(i * 10 + f))
    }

    /// 由 Bangumi 的 sort（JSON 数字）转换；非 0.1 的整数倍时返回 None。
    pub fn from_f64(v: f64) -> Option<EpNo> {
        if !(0.0..100000.0).contains(&v) {
            return None;
        }
        let t = (v * 10.0).round();
        if (t - v * 10.0).abs() > 1e-6 {
            return None;
        }
        Some(EpNo(t as u32))
    }

    pub fn whole(self) -> Option<u32> {
        (self.0 % 10 == 0).then_some(self.0 / 10)
    }
}

impl fmt::Display for EpNo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.whole() {
            Some(w) => write!(f, "{w}"),
            None => write!(f, "{}.{}", self.0 / 10, self.0 % 10),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum EpisodeField {
    Single(EpNo),
    Range(EpNo, EpNo),
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SubForm {
    /// 内封：字幕是独立轨道
    Muxed,
    /// 内嵌：字幕烧在画面里
    Hardsub,
    /// 外挂：字幕是单独文件
    External,
}

/// 封装格式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Container {
    Mkv,
    Mp4,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Langs {
    pub hans: bool,
    pub hant: bool,
    pub ja: bool,
}

impl Langs {
    pub fn label(&self) -> String {
        let mut s = String::new();
        if self.hans {
            s.push('简');
        }
        if self.hant {
            s.push('繁');
        }
        if self.ja {
            s.push('日');
        }
        if s.is_empty() {
            s.push('?');
        }
        s
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParsedTitle {
    pub episode: EpisodeField,
    /// 标题里 SxxEyy 写法给出的季号；这种写法的集数是季内编号。
    pub season_hint: Option<u32>,
    /// 同一集的另一种编号，例如豌豆字幕组的 `[01(73)]`：季内第 1 集、连续编号第 73 集。
    pub alt_episode: Option<EpNo>,
    pub version: u8,
    pub langs: Langs,
    pub sub_form: Option<SubForm>,
    pub container: Option<Container>,
    pub bit_depth: Option<u8>,
    pub resolution: Option<u32>,
    pub preview: bool,
    pub batch: bool,
}

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).unwrap());
    };
}

re!(RE_SXXEYY, r"(?i)\bS(\d{1,2})E(\d{1,4}(?:\.5)?)(?:v(\d))?\b");
// 方括号或圆括号里的集数范围，后面可以跟 TV、Fin、(73-96) 之类的尾巴
re!(
    RE_RANGE_BRACKET,
    r"[\[(](\d{1,4})\s*[-~]\s*(\d{1,4})(?:[^\])\d][^\])]*(?:\([^)]*\))?[^\])]*)?[\])]"
);
re!(
    RE_RANGE_DASH,
    r" - (\d{1,4})\s*[-~]\s*(\d{1,4})(?:\s|\[|\(|$)"
);
re!(
    RE_DASH,
    r" - (\d{1,4}(?:\.\d)?)(?:[vV](\d))?(?:\s*(?:END|Fin|完))?(?:\s|\[|\(|【|$)"
);
re!(
    RE_BRACKET,
    r"\[(\d{1,4}(?:\.\d)?)(?:[vV](\d))?(?:\s*(?:END|Fin|完))?\]"
);
re!(
    RE_DUAL,
    r"(?:\[|\s-\s)(\d{1,4}(?:\.\d)?)\s*\((\d{1,4}(?:\.\d)?)\)(?:\]|\s|\[|$)"
);
re!(RE_CN, r"第(\d{1,4}(?:\.\d)?)[话話集]");
re!(RE_VERSION_TAG, r"(?i)\[v(\d)\]");
re!(RE_BATCH_WORD, r"(?i)合集|全集|\bbatch\b|BDBOX|BD-?BOX");
// 没写集数的蓝光整季包
re!(
    RE_BD_PACK,
    r"(?i)BD-?Rip|Remux|\bBOX\s*\d|\bVol\.\s*\d|\bBD\b"
);
re!(RE_SEGMENT, r"\[([^\[\]]*)\]");
re!(RE_TEN_BIT, r"(?i)10[-_ ]?bit|Ma10p|Hi10p");
re!(RE_EIGHT_BIT, r"(?i)\b8[-_ ]?bit");
re!(RE_RES_P, r"(?i)\b(2160|1080|720|480)p\b");
re!(
    RE_RES_WXH,
    r"\b\d{3,4}\s*[x×]\s*(2160|1080|816|800|720|480)\b"
);
re!(RE_4K, r"(?i)\b4K\b");
re!(RE_CONTAINER, r"(?i)\b(MKV|MP4)\b");
re!(RE_LANG_LATIN, r"(?i)\b(CHS|CHT|GB|BIG5|JPN|JP|SC|TC)\b");

/// 把各种括号统一成半角方括号，方便后面的规则。
fn normalize(title: &str) -> String {
    title
        .replace(['【', '［'], "[")
        .replace(['】', '］'], "]")
        .replace('　', " ")
        .replace(['\n', '\r'], " ")
}

pub fn parse_title(raw: &str) -> ParsedTitle {
    let t = normalize(raw);

    let mut season_hint = None;
    let mut alt_episode = None;
    let mut version: u8 = 1;
    let mut batch = RE_BATCH_WORD.is_match(&t);

    let episode = if let Some(c) = RE_SXXEYY.captures(&t) {
        season_hint = c[1].parse().ok();
        if let Some(v) = c.get(3) {
            version = v.as_str().parse().unwrap_or(1);
        }
        EpNo::parse(&c[2]).map_or(EpisodeField::Missing, EpisodeField::Single)
    } else if let Some(c) = RE_DUAL.captures(&t) {
        alt_episode = EpNo::parse(&c[2]);
        EpNo::parse(&c[1]).map_or(EpisodeField::Missing, EpisodeField::Single)
    } else if let Some(c) = RE_RANGE_BRACKET
        .captures(&t)
        .or_else(|| RE_RANGE_DASH.captures(&t))
    {
        batch = true;
        match (EpNo::parse(&c[1]), EpNo::parse(&c[2])) {
            (Some(a), Some(b)) if a < b => EpisodeField::Range(a, b),
            _ => EpisodeField::Missing,
        }
    } else if let Some(c) = RE_DASH
        .captures(&t)
        .or_else(|| RE_BRACKET.captures(&t))
        .or_else(|| RE_CN.captures(&t))
    {
        if let Some(v) = c.get(2) {
            version = v.as_str().parse().unwrap_or(1);
        }
        EpNo::parse(&c[1]).map_or(EpisodeField::Missing, EpisodeField::Single)
    } else {
        EpisodeField::Missing
    };

    if episode == EpisodeField::Missing && RE_BD_PACK.is_match(&t) {
        batch = true;
    }

    if let Some(c) = RE_VERSION_TAG.captures(&t) {
        version = version.max(c[1].parse().unwrap_or(1));
    }

    ParsedTitle {
        episode,
        season_hint,
        alt_episode,
        version,
        langs: parse_langs(&t),
        sub_form: parse_sub_form(&t),
        container: RE_CONTAINER.captures(&t).map(|c| {
            if c[1].eq_ignore_ascii_case("mkv") {
                Container::Mkv
            } else {
                Container::Mp4
            }
        }),
        bit_depth: if RE_TEN_BIT.is_match(&t) {
            Some(10)
        } else if RE_EIGHT_BIT.is_match(&t) {
            Some(8)
        } else {
            None
        },
        resolution: parse_resolution(&t),
        preview: t.contains("先行"),
        batch,
    }
}

fn parse_sub_form(t: &str) -> Option<SubForm> {
    if t.contains("内封") || t.contains("內封") {
        Some(SubForm::Muxed)
    } else if t.contains("内嵌") || t.contains("內嵌") {
        Some(SubForm::Hardsub)
    } else if t.contains("外挂") || t.contains("外掛") {
        Some(SubForm::External)
    } else {
        None
    }
}

fn parse_resolution(t: &str) -> Option<u32> {
    if let Some(c) = RE_RES_P.captures(t) {
        return c[1].parse().ok();
    }
    if let Some(c) = RE_RES_WXH.captures(t) {
        let h: u32 = c[1].parse().ok()?;
        // 1920×816 之类的宽银幕裁切仍算 1080
        return Some(if (800..1080).contains(&h) { 1080 } else { h });
    }
    RE_4K.is_match(t).then_some(2160)
}

/// 语言只在方括号片段里找，避免把片名里的“日”“繁”当成语言。
fn parse_langs(t: &str) -> Langs {
    let mut l = Langs::default();
    for seg in RE_SEGMENT.captures_iter(t) {
        let s = &seg[1];
        let latin: Vec<String> = RE_LANG_LATIN
            .captures_iter(s)
            .map(|c| c[1].to_ascii_uppercase())
            .collect();
        let cjk_lang = ["简", "繁", "簡", "双语", "雙語", "字幕", "中文", "中字"]
            .iter()
            .any(|k| s.contains(k));
        if !cjk_lang && latin.is_empty() {
            continue;
        }
        if s.contains('简') || s.contains('簡') || s.contains("中日") {
            l.hans = true;
        }
        if s.contains('繁') {
            l.hant = true;
        }
        if cjk_lang && s.contains('日') {
            l.ja = true;
        }
        for x in &latin {
            match x.as_str() {
                "CHS" | "GB" | "SC" => l.hans = true,
                "CHT" | "BIG5" | "TC" => l.hant = true,
                "JPN" | "JP" => l.ja = true,
                _ => {}
            }
        }
    }
    l
}

#[cfg(test)]
#[path = "parse_regression.rs"]
mod regression;

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(s: &str) -> EpisodeField {
        EpisodeField::Single(EpNo::parse(s).unwrap())
    }

    #[test]
    fn epno() {
        assert_eq!(EpNo::parse("12.5").unwrap().to_string(), "12.5");
        assert_eq!(EpNo::parse("07").unwrap().whole(), Some(7));
        assert_eq!(EpNo::from_f64(49.0), EpNo::parse("49"));
        assert_eq!(EpNo::from_f64(12.5), EpNo::parse("12.5"));
        assert!(EpNo::parse("1.25").is_none());
    }

    #[test]
    fn loli_house_dash() {
        let p = parse_title(
            "[喵萌奶茶屋&LoliHouse] 乱马 1/2 2024年版 / Ranma ½ / Ranma 1/2 (2024) - 31 [WebRip 1080p HEVC-10bit AAC][简繁日内封字幕]",
        );
        assert_eq!(p.episode, ep("31"));
        assert_eq!(
            p.langs,
            Langs {
                hans: true,
                hant: true,
                ja: true
            }
        );
        assert_eq!(p.sub_form, Some(SubForm::Muxed));
        assert_eq!(p.bit_depth, Some(10));
        assert_eq!(p.resolution, Some(1080));
    }

    #[test]
    fn bracket_style() {
        let p = parse_title(
            "【喵萌奶茶屋】★10月新番★[药师少女的独语 / 药屋少女的呢喃 / Kusuriya no Hitorigoto][55][1080p][简日双语]",
        );
        assert_eq!(p.episode, ep("55"));
        assert_eq!(
            p.langs,
            Langs {
                hans: true,
                hant: false,
                ja: true
            }
        );
        let p = parse_title(
            "【今晚月色真美】[青之箱 第二季 / アオのハコ Season 2 / Ao no Hako Season 2][06][WebRip][1080P][AVC-8bit][AAC][简日内嵌]",
        );
        assert_eq!(p.episode, ep("6"));
        assert_eq!(p.sub_form, Some(SubForm::Hardsub));
        assert_eq!(p.bit_depth, Some(8));
    }

    #[test]
    fn sxxeyy() {
        let p = parse_title(
            "[Nix-Raws] 重生者的魔法一定要特别 第二季 / 帰还者の魔法は特别です 第2期 / Kikansha no Mahou wa Tokubetsu desu S02E06 [CR WEB-DL 1080p AVC AAC][简繁内封]",
        );
        assert_eq!(p.episode, ep("6"));
        assert_eq!(p.season_hint, Some(2));
        assert_eq!(
            p.langs,
            Langs {
                hans: true,
                hant: true,
                ja: false
            }
        );
    }

    #[test]
    fn ani_cht_and_version() {
        let p = parse_title(
            "[ANi]  鸭乃桥论的禁忌推理 - 09 [1080P][Baha][WEB-DL][AAC AVC][CHT][V2][MP4]",
        );
        assert_eq!(p.episode, ep("9"));
        assert_eq!(p.version, 2);
        assert_eq!(
            p.langs,
            Langs {
                hans: false,
                hant: true,
                ja: false
            }
        );
        let p =
            parse_title("[LoliHouse] Some Show - 05v2 [WebRip 1080p HEVC-10bit AAC][简繁内封字幕]");
        assert_eq!(p.episode, ep("5"));
        assert_eq!(p.version, 2);
    }

    #[test]
    fn half_and_zero() {
        assert_eq!(
            parse_title("[LoliHouse] Some Show - 12.5 [WebRip 1080p][简繁内封字幕]").episode,
            ep("12.5")
        );
        assert_eq!(
            parse_title("[北宇治字幕组] Some Show [00][WebRip][HEVC_AAC][简日内嵌]").episode,
            ep("0")
        );
    }

    #[test]
    fn dual_numbering() {
        let p = parse_title(
            "【豌豆字幕组】[关于我转生变成史莱姆这档事 第四季 / Tensei Shitara Slime Datta Ken S4][01(73)][简体][1080P][MP4]",
        );
        assert_eq!(p.episode, ep("1"));
        assert_eq!(p.alt_episode, EpNo::parse("73"));
        assert!(p.langs.hans);
        let p = parse_title(
            "[豌豆字幕组&LoliHouse] 关于我转生变成史莱姆这档事 第四季 / Tensei Shitara Slime Datta Ken 4th Season - 24(96) [WebRip 1080p HEVC-10bit AAC][简繁外挂字幕]",
        );
        assert_eq!(p.episode, ep("24"));
        assert_eq!(p.alt_episode, EpNo::parse("96"));
        // 序号带小数：第三季的 48.5（季内写成 00）
        let p = parse_title(
            "[LoliHouse] 关于我转生变成史莱姆这档事 第三季 / Tensei Shitara Slime Datta Ken 3rd Season - 00(48.5) [WebRip 1080p HEVC-10bit AAC][简繁内封字幕]",
        );
        assert_eq!(p.episode, ep("0"));
        assert_eq!(p.alt_episode, EpNo::parse("48.5"));
    }

    #[test]
    fn batch() {
        let p = parse_title(
            "[LoliHouse] Some Show [01-12 精校合集][WebRip 1080p HEVC-10bit AAC][简繁内封字幕][Fin]",
        );
        assert!(p.batch);
        let p = parse_title("[Sakurato] Some Show [01-12][1080p][简体内嵌]");
        assert_eq!(
            p.episode,
            EpisodeField::Range(EpNo::parse("1").unwrap(), EpNo::parse("12").unwrap())
        );
        assert!(p.batch);
    }

    #[test]
    fn batch_variants() {
        for t in [
            "[DBD-Raws][败犬女主太多了！/Make Heroine ga Oosugiru!][01-02TV+特典映像][BOX1][1080P][BDRip][HEVC-10bit][FLACx2][MKV]",
            "[漫猫字幕社&猫恋汉化组] 物语系列 外传季 怪物季/Monogatari Series Off Monster Season (01-14Fin WEBRIP 1080p AVC AAC MP4 2024年7月 简中)",
            "【豌豆字幕组】[关于我转生变成史莱姆这档事 第四季 / Tensei Shitara Slime Datta Ken S4][01-24(73-96)][简体][1080P][MP4]",
            "[H-Enc] 葬送的芙莉莲 第二季 / Sousou no Frieren 2nd Season (BDRip 1080p HEVC FLAC)",
        ] {
            assert!(parse_title(t).batch, "{t}");
        }
        // 单集的 BDRip 不算合集
        let p =
            parse_title("[千夏&LoliHouse] Show - 03 [BDRip 1080p HEVC-10bit FLAC][简繁外挂字幕]");
        assert!(!p.batch);
        assert_eq!(p.episode, ep("3"));
    }

    #[test]
    fn year_in_title_is_not_episode() {
        let p = parse_title(
            "【今晚月色真美】[青之箱 第二季 / アオのハコ Season 2 / Ao no Hako (2026)][26][WebRip][1080P][AVC-8bit][AAC][简日内嵌]",
        );
        assert_eq!(p.episode, ep("26"));
    }

    #[test]
    fn title_chars_not_lang() {
        // 片名里的“日”（日常）不应被当成日语
        let p = parse_title(
            "[LoliHouse] 小城日常 / CITY THE ANIMATION - 03 [WebRip 1080p HEVC-10bit AAC][简繁内封字幕]",
        );
        assert_eq!(
            p.langs,
            Langs {
                hans: true,
                hant: true,
                ja: false
            }
        );
    }
}
