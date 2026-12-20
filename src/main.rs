mod bangumi;
mod config;
mod daemon;
mod decide;
mod gate;
mod health;
mod http;
mod library;
mod mikan;
mod notify;
mod parse;
mod push;
mod qb;
mod scan;
mod source;
mod store;
mod torrent;
mod update;
mod web;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "banri",
    about = "番之理：Mikan 订阅 + Bangumi 识别 + qBittorrent 保种入库"
)]
struct Cli {
    /// 数据目录（放 config.json 和数据库）；也认改名前的 BANGUMI_SUB_DATA
    #[arg(long, env = "BANRI_DATA")]
    data: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 扫描一轮：读 RSS、做出决定并记录（第 1 阶段只看不推）
    Scan {
        /// 不额外读取每个订阅的单番 RSS
        #[arg(long)]
        no_expand: bool,
        /// 只打印需要关注的（挂起的）
        #[arg(long)]
        quiet: bool,
        /// 本轮最多推送几个（测试用）
        #[arg(long)]
        max_push: Option<usize>,
    },
    /// 常驻运行：每隔一段时间扫描一轮并推送（没配 qB 时模拟推送）
    Run {
        /// 扫描间隔（分钟，最少 5 分钟）
        #[arg(long, default_value_t = 15)]
        interval: u64,
    },
    /// 常驻运行并提供网页界面
    Serve {
        /// 扫描间隔（分钟，最少 5 分钟）
        #[arg(long, default_value_t = 15)]
        interval: u64,
        #[arg(long, default_value = "0.0.0.0:7893")]
        listen: String,
    },
    /// 接手时用：把目前所有“已决定下载”的标记为已推送但不真的推（避免重复下载已有的集）
    Baseline,
    /// 列出当前挂起、等人看的问题
    Problems,
}

const MIN_INTERVAL_MIN: u64 = 5;

impl Cmd {
    /// 返回被修正的原值；启动时只在这里做一次归一化。
    fn apply_min_interval(&mut self) -> Option<u64> {
        match self {
            Self::Run { interval } | Self::Serve { interval, .. }
                if *interval < MIN_INTERVAL_MIN =>
            {
                Some(std::mem::replace(interval, MIN_INTERVAL_MIN))
            }
            _ => None,
        }
    }
}

struct Resolved {
    data: PathBuf,
    cmd: Cmd,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut cli = Cli::parse();
    // 改名前（Bangumi-Sub）用的环境变量，仍然认
    let data = cli
        .data
        .take()
        .or_else(|| std::env::var_os("BANGUMI_SUB_DATA").map(PathBuf::from))
        .ok_or_else(|| anyhow::anyhow!("没有指定数据目录：用 --data 或环境变量 BANRI_DATA"))?;
    if let Some(requested) = cli.cmd.apply_min_interval() {
        eprintln!("警告：--interval {requested} 分钟低于下限，按 {MIN_INTERVAL_MIN} 分钟运行。");
    }
    let cli = Resolved { data, cmd: cli.cmd };
    let network_command = matches!(
        &cli.cmd,
        Cmd::Scan { .. } | Cmd::Run { .. } | Cmd::Serve { .. }
    );
    let api = if network_command {
        Some(bangumi::api_base()?)
    } else {
        None
    };
    std::fs::create_dir_all(&cli.data)?;
    let store = store::Store::open(&cli.data.join("banri.db"))?;
    if let Some(api) = api {
        let mut summary = http::proxy_summary();
        if api != bangumi::DEFAULT_API {
            summary.push_str(&format!("；Bangumi API：{api}"));
        }
        eprintln!("{summary}");
    }
    match cli.cmd {
        Cmd::Scan {
            no_expand,
            quiet,
            max_push,
        } => {
            let cfg = config::Config::load(&cli.data)?;
            let http = http::Http::new()?;
            let lib =
                library::LibraryIndex::load(std::path::Path::new(&cfg.library_root), &cli.data);
            eprintln!("媒体库索引：{} 个系列文件夹", lib.len());
            let outcomes = scan::run(&cfg, &http, &store, &lib, !no_expand).await?;
            print_outcomes(&outcomes, quiet);
            let qb = match &cfg.qb {
                Some(q) => Some(qb::Qb::new(&q.url, q.creds(&cli.data)?)?.tracked(&store)),
                None => None,
            };
            let (ok, failed) = push::run(
                &cfg,
                &http,
                qb.as_ref(),
                &store,
                &cli.data.join("uploads"),
                max_push,
            )
            .await?;
            println!(
                "{}：成功 {ok}，失败 {failed}",
                if qb.is_some() {
                    "推送"
                } else {
                    "模拟推送"
                }
            );
        }
        Cmd::Run { interval } => {
            let http = http::Http::new()?;
            tokio::select! {
                _ = daemon::run_forever(&cli.data, &store, &http, interval, Default::default()) => {}
                _ = shutdown() => {}
            }
        }
        Cmd::Serve { interval, listen } => {
            let http = http::Http::new()?;
            let kick = std::sync::Arc::new(tokio::sync::Notify::new());
            let store = std::sync::Arc::new(store);
            let state = web::AppState {
                data: cli.data.clone(),
                store: store.clone(),
                http: std::sync::Arc::new(http),
                kick: kick.clone(),
                interval_min: interval,
            };
            let listener = tokio::net::TcpListener::bind(&listen).await?;
            println!("网页界面：http://{listen}");
            let app = web::router(state.clone());
            let server = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            );
            tokio::select! {
                r = server => r?,
                _ = daemon::run_forever(&state.data, &state.store, &state.http, interval, kick) => {}
                _ = shutdown() => {}
            }
        }
        Cmd::Baseline => {
            let n = store.mark_all_pushed_without_pushing()?;
            println!("已把 {n} 个下载决定标记为已推送（未真的推送）");
        }
        Cmd::Problems => {
            for (title, reason, date) in store.open_problems()? {
                println!("{date}  {reason}\n            {title}");
            }
        }
    }
    Ok(())
}

/// 等停止信号（docker stop 发的 SIGTERM，或 Ctrl-C）。
/// 推送做到一半被停也没关系：重新启动后种子已在 qB 里就不再添加，接着改名、开始。
async fn shutdown() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    println!("收到停止信号，退出");
}

fn print_outcomes(outcomes: &[scan::Outcome], quiet: bool) {
    let (mut d, mut s, mut h, mut waiting) = (0, 0, 0, 0);
    for o in outcomes {
        let (mark, detail) = match &o.verdict {
            decide::Verdict::Download { target } => {
                d += 1;
                ("下载", target.clone())
            }
            decide::Verdict::Skip(r) => {
                s += 1;
                ("跳过", r.clone())
            }
            decide::Verdict::WaitDependency(_) => {
                waiting += 1;
                continue;
            }
            decide::Verdict::Hold { reason, proposed } => {
                h += 1;
                let p = proposed
                    .as_ref()
                    .map(|p| format!("（建议 {p}）"))
                    .unwrap_or_default();
                ("挂起", format!("{reason}{p}"))
            }
        };
        if quiet && mark != "挂起" {
            continue;
        }
        let name = o
            .subject
            .as_ref()
            .map(|s| s.display_name().to_string())
            .unwrap_or_else(|| "?".into());
        let ep = o
            .episode
            .as_ref()
            .map(|e| format!(" #{}", e.sort))
            .unwrap_or_default();
        let group = o.subgroup_name.as_deref().unwrap_or("");
        println!(
            "[{mark}] {name}{ep} {group}\n        {detail}\n        {}",
            o.item.title
        );
    }
    let waiting = if waiting > 0 {
        format!("，等待依赖 {waiting}")
    } else {
        String::new()
    };
    println!(
        "\n共 {} 条：下载 {d}，跳过 {s}，挂起 {h}{waiting}",
        outcomes.len()
    );
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn run_and_serve_apply_minimum_interval_once() {
        for command in ["run", "serve"] {
            for (input, expected, original) in [
                ("0", 5, Some(0)),
                ("4", 5, Some(4)),
                ("5", 5, None),
                ("15", 15, None),
            ] {
                let mut cmd = Cli::try_parse_from(["banri", command, "--interval", input])
                    .unwrap()
                    .cmd;
                assert_eq!(cmd.apply_min_interval(), original);
                assert_eq!(cmd.apply_min_interval(), None);
                let interval = match cmd {
                    Cmd::Run { interval } | Cmd::Serve { interval, .. } => interval,
                    _ => unreachable!(),
                };
                assert_eq!(interval, expected);
            }
        }
    }
}
