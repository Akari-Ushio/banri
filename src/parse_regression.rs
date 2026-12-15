use super::{EpNo, EpisodeField, parse_title};

fn expected_episode(value: &str) -> Option<EpisodeField> {
    if value == "-" {
        Some(EpisodeField::Missing)
    } else if let Some((start, end)) = value.split_once('-') {
        let (start, end) = (EpNo::parse(start)?, EpNo::parse(end)?);
        (start < end).then_some(EpisodeField::Range(start, end))
    } else {
        EpNo::parse(value).map(EpisodeField::Single)
    }
}

fn describe(episode: &EpisodeField) -> String {
    match episode {
        EpisodeField::Missing => "空".into(),
        EpisodeField::Single(ep) => ep.to_string(),
        EpisodeField::Range(start, end) => format!("{start}-{end}"),
    }
}

#[test]
fn title_fixture() {
    let mut failures = Vec::new();
    let mut known = Vec::new();
    for (index, row) in include_str!("../tests/titles.txt").lines().enumerate() {
        if row.trim().is_empty() || row.trim_start().starts_with('#') {
            continue;
        }
        let at = format!("tests/titles.txt:{}", index + 1);
        let (marked, row) = match row.strip_prefix('!') {
            Some(row) => (true, row),
            None => (false, row),
        };
        let Some((title, expected)) = row.rsplit_once('\t') else {
            failures.push(format!("{at}：缺少 Tab 分隔符：{row}"));
            continue;
        };
        let Some(expected) = expected_episode(expected.trim()).filter(|_| !title.trim().is_empty())
        else {
            failures.push(format!("{at}：标题或期望集数无效：{row}"));
            continue;
        };
        let actual = parse_title(title).episode;
        if actual == expected {
            if marked {
                known.push(format!("{at}：现已符合预期，可去掉 !：{title}"));
            }
            continue;
        }
        let kind = if actual == EpisodeField::Missing {
            "未识别"
        } else {
            "识别错误"
        };
        let message = format!(
            "{at}：{kind}，期望 {}，实得 {}：{title}",
            describe(&expected),
            describe(&actual),
        );
        if marked {
            known.push(message);
        } else {
            failures.push(message);
        }
    }
    if !known.is_empty() {
        eprintln!("标题回归已知项（不计失败）：\n{}", known.join("\n"));
    }
    assert!(
        failures.is_empty(),
        "标题回归失败：\n{}",
        failures.join("\n")
    );
}
