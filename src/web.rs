//! 网页界面：首页（订阅进度、最近动作）、问题列表、单季页面（含手动补集）、设置。
//! 服务端直接拼 HTML，不用前端框架。封面直接引用 Bangumi 图床，不存本地。

use crate::bangumi::{self, Episode, Subject};
use crate::config::{
    Config, EmailConfig, FeedEntry, QbConfig, QqConfig, Secrets, parse_feed_line, parse_subject,
};
use crate::decide::{self, Prefs, Verdict};
use crate::http::Http;
use crate::library::LibraryIndex;
use crate::notify;
use crate::parse::{self, EpNo};
use crate::store::{ClaimRow, DecisionRow, Store, SubRow};
use crate::torrent;
use axum::extract::{Multipart, Path, State};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use maud::{DOCTYPE, Markup, PreEscaped, html};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Notify;

#[derive(Clone)]
pub struct AppState {
    pub data: PathBuf,
    pub store: Arc<Store>,
    pub http: Arc<Http>,
    pub kick: Arc<Notify>,
    pub interval_min: u64,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(home))
        .route("/api/status", get(api_status))
        .route("/favicon.svg", get(favicon))
        .route("/scan-now", post(scan_now))
        .route("/problems", get(problems))
        .route("/problems/{id}/ignore", post(ignore))
        .route("/season/{sid}", get(season))
        .route("/season/{sid}/manual", post(manual_upload))
        .route("/season/{sid}/manual/confirm", post(manual_confirm))
        .route("/subscription/{b}/{g}/state", post(sub_state))
        .route("/season/{sid}/state", post(subject_state))
        .route("/subscription/{b}/{g}/ignore", post(ignore_unsubscribed))
        .route("/settings", get(settings).post(save_settings))
        .route("/settings/access", post(save_access))
        .route("/settings/notify/email", post(save_email))
        .route("/settings/notify/qq", post(save_qq))
        .route("/settings/notify/{channel}/test", post(test_notice))
        .route("/settings/feed", post(add_feed))
        .route(
            "/settings/feed/{index}/edit",
            get(edit_feed).post(update_feed),
        )
        .route("/settings/feed/{index}/delete", post(delete_feed))
        .layer(axum::middleware::from_fn_with_state(
            state.data.clone(),
            crate::gate::guard,
        ))
        .with_state(state)
}

// ---------------- 通用 ----------------

/// 处理函数里的错误统一显示成一页，不让服务崩。
#[derive(Debug)]
struct WebError(anyhow::Error, axum::http::StatusCode);

impl WebError {
    fn bad_request(error: impl Into<anyhow::Error>) -> Self {
        Self(error.into(), axum::http::StatusCode::BAD_REQUEST)
    }
}

impl<E: Into<anyhow::Error>> From<E> for WebError {
    fn from(e: E) -> Self {
        WebError(e.into(), axum::http::StatusCode::INTERNAL_SERVER_ERROR)
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        let body = layout(
            "出错了",
            "",
            0,
            html! {
                div.notice.bad { b { "出错了" } div { (format!("{:#}", self.0)) } }
                p { a.link href="javascript:history.back()" { "← 返回" } }
            },
        );
        (self.1, body).into_response()
    }
}

type R<T> = Result<T, WebError>;

fn web_check(ok: bool, msg: &'static str) -> R<()> {
    if ok {
        Ok(())
    } else {
        Err(anyhow::anyhow!(msg).into())
    }
}

const CSS: &str = r#"
:root{
  --bg:#f6f4f1;--card:#fff;--fg:#26221e;--mute:#8b847b;--faint:#b9b2a9;--line:#ebe6e0;--soft:#f3efea;
  --acc:#d9577f;--acc-soft:#fbe8ee;--ok:#2e9a68;--ok-soft:#e3f4ec;--warn:#c9821b;--warn-soft:#fcf1df;--bad:#cf4444;--bad-soft:#fbe6e6;
  --shadow:0 1px 2px rgba(40,30,20,.05),0 2px 8px rgba(40,30,20,.04);--r:12px
}
@media (prefers-color-scheme:dark){:root:not([data-theme="light"]){
  --bg:#141312;--card:#1d1b19;--fg:#ece7e1;--mute:#9b948b;--faint:#5f5953;--line:#2c2926;--soft:#25221f;
  --acc:#f08aaa;--acc-soft:#3a2229;--ok:#5cc995;--ok-soft:#18302a;--warn:#e8b04f;--warn-soft:#352a17;--bad:#f07a7a;--bad-soft:#3a1d1d;
  --shadow:0 1px 2px rgba(0,0,0,.3)
}}
:root[data-theme="dark"]{
  --bg:#141312;--card:#1d1b19;--fg:#ece7e1;--mute:#9b948b;--faint:#5f5953;--line:#2c2926;--soft:#25221f;
  --acc:#f08aaa;--acc-soft:#3a2229;--ok:#5cc995;--ok-soft:#18302a;--warn:#e8b04f;--warn-soft:#352a17;--bad:#f07a7a;--bad-soft:#3a1d1d;
  --shadow:0 1px 2px rgba(0,0,0,.3)
}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--fg);font:15px/1.6 system-ui,-apple-system,"PingFang SC","Hiragino Sans GB","Noto Sans CJK SC",sans-serif;-webkit-font-smoothing:antialiased}
a{color:inherit;text-decoration:none}a.link{color:var(--acc)}a.link:hover{text-decoration:underline}
code{font-family:ui-monospace,Menlo,monospace;font-size:12.5px;background:var(--soft);padding:1px 6px;border-radius:5px}
.top{position:sticky;top:0;z-index:5;background:color-mix(in srgb,var(--bg) 88%,transparent);backdrop-filter:blur(8px);border-bottom:1px solid var(--line)}
.top-in{max-width:1080px;margin:0 auto;padding:10px 16px;display:flex;align-items:center;gap:6px;flex-wrap:wrap}
.logo{display:flex;align-items:center;gap:8px;font-weight:700;margin-right:14px;letter-spacing:.2px}
.logo svg{width:24px;height:24px;flex:none}
.nav{padding:5px 12px;border-radius:999px;color:var(--mute)}.nav:hover{color:var(--fg);background:var(--soft)}
.nav.on{color:var(--fg);background:var(--card);box-shadow:var(--shadow);font-weight:600}
.count{display:inline-block;min-width:18px;padding:0 5px;margin-left:4px;border-radius:9px;background:var(--bad);color:#fff;font-size:12px;line-height:18px;text-align:center}
main{max-width:1080px;margin:0 auto;padding:20px 16px 48px}
h1{font-size:22px;margin:0 0 4px}h2{font-size:14px;margin:28px 0 12px;color:var(--mute);font-weight:600;letter-spacing:.5px}
.card{background:var(--card);border:1px solid var(--line);border-radius:var(--r);box-shadow:var(--shadow)}
.pad{padding:16px 18px}
.mute{color:var(--mute)}.small{font-size:13px}.tiny{font-size:12px}.wrap{word-break:break-all}.nw{white-space:nowrap}
.ok{color:var(--ok)}.warn{color:var(--warn)}.bad{color:var(--bad)}
.chip{display:inline-flex;align-items:center;gap:5px;padding:1px 9px;border-radius:999px;font-size:12px;line-height:20px;background:var(--soft);color:var(--mute);white-space:nowrap}
.chip.ok{background:var(--ok-soft);color:var(--ok)}.chip.warn{background:var(--warn-soft);color:var(--warn)}.chip.bad{background:var(--bad-soft);color:var(--bad)}.chip.acc{background:var(--acc-soft);color:var(--acc)}
.chip.ok::before,.chip.warn::before,.chip.bad::before,.chip.acc::before{content:"";width:6px;height:6px;border-radius:50%;background:currentColor}
button,.btn{font:inherit;font-size:14px;color:var(--fg);background:var(--card);border:1px solid var(--line);border-radius:8px;padding:6px 14px;cursor:pointer;transition:.15s;display:inline-block}
button:hover,.btn:hover{border-color:var(--faint)}
button.primary{background:var(--acc);border-color:var(--acc);color:#fff;font-weight:600}button.primary:hover{filter:brightness(1.05)}
button.ghost{background:transparent;border-color:transparent;color:var(--mute);padding:4px 8px;font-size:13px}button.ghost:hover{background:var(--soft);color:var(--fg)}
input,select,textarea{font:inherit;color:var(--fg);background:var(--bg);border:1px solid var(--line);border-radius:8px;padding:7px 10px;outline:none;max-width:100%}
input:focus,select:focus,textarea:focus{border-color:var(--acc);box-shadow:0 0 0 3px var(--acc-soft)}
textarea{width:100%;min-height:76px;font-family:ui-monospace,Menlo,monospace;font-size:13px}
form.inline{display:inline}
.status{display:flex;align-items:center;gap:18px;flex-wrap:wrap;padding:14px 18px}
.stat{display:flex;flex-direction:column;min-width:56px}.stat b{font-size:24px;line-height:1.2;font-variant-numeric:tabular-nums}.stat span{font-size:12px;color:var(--mute)}
.status .sep{width:1px;align-self:stretch;background:var(--line)}
.status .grow{flex:1;min-width:200px}
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(320px,1fr));gap:12px}
.sub{display:flex;gap:14px;padding:14px;transition:.15s}.sub:hover{border-color:var(--faint)}
.cover{flex:none;width:64px;height:90px;border-radius:8px;object-fit:cover;background:var(--soft);display:block}
.cover.big{width:120px;height:170px;border-radius:10px}
.sub-body{flex:1;min-width:0;display:flex;flex-direction:column;gap:6px}
.sub-title{font-weight:600;line-height:1.35;display:-webkit-box;-webkit-line-clamp:2;-webkit-box-orient:vertical;overflow:hidden}
.sub-title:hover{color:var(--acc)}
.sub-foot{display:flex;align-items:center;gap:8px;margin-top:auto;flex-wrap:wrap}
.dots{display:flex;flex-wrap:wrap;gap:3px}
.dot{width:12px;height:12px;border-radius:3px;background:var(--soft);border:1px solid var(--line)}
.dot.done{background:var(--ok);border-color:var(--ok)}.dot.pend{background:var(--acc);border-color:var(--acc)}
.dot.miss{background:var(--warn-soft);border-color:var(--warn)}.dot.wait{background:var(--soft);border:1px dashed var(--mute)}.dot.fail{background:var(--bad);border-color:var(--bad)}
details.arch{margin-top:12px}details.arch summary{cursor:pointer;color:var(--mute);font-size:14px;padding:6px 0}
details.arch .sub{opacity:.75}
.feed{list-style:none;margin:0;padding:4px 0}
.feed li{display:flex;gap:12px;padding:10px 18px;border-bottom:1px solid var(--line)}.feed li:last-child{border-bottom:0}
.feed .when{flex:none;width:86px;color:var(--mute);font-size:13px;padding-top:1px}
.feed .what{flex:1;min-width:0}.action-target{min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.empty{padding:28px;text-align:center;color:var(--mute)}
.hero{display:flex;gap:20px;padding:18px;align-items:flex-start}
.hero .meta{display:flex;flex-wrap:wrap;gap:6px 16px;margin-top:8px;font-size:13px;color:var(--mute)}
.eps{width:100%;border-collapse:collapse}
.eps td,.eps th{padding:9px 14px;border-bottom:1px solid var(--line);text-align:left;vertical-align:middle}
.eps th{font-size:12px;color:var(--mute);font-weight:500}.eps tr:last-child td{border-bottom:0}
.eps .no{width:72px;font-variant-numeric:tabular-nums;font-weight:600;white-space:nowrap}
.drop{display:flex;flex-direction:column;gap:10px}
.row{display:flex;gap:10px;align-items:center;flex-wrap:wrap}
.notice{border-radius:var(--r);padding:12px 16px;border:1px solid var(--line);background:var(--card)}
.notice.warn{background:var(--warn-soft);border-color:transparent}
.notice.bad{background:var(--bad-soft);border-color:transparent;color:var(--bad)}
.prob{padding:14px 18px;border-left:3px solid var(--warn);display:flex;flex-direction:column;gap:6px;margin-bottom:10px}
.prob.bad{border-left-color:var(--bad)}
.set{display:grid;grid-template-columns:160px 1fr;gap:16px 18px;align-items:start}
.set>label{padding-top:7px;color:var(--mute);font-size:14px}
.top-in .ver{margin-left:auto;font-size:12px;color:var(--mute);font-variant-numeric:tabular-nums;white-space:nowrap}
@media(max-width:480px){.top-in .ver{display:none}}
.app-ver{margin:28px 0 8px;text-align:center;font-size:12px;color:var(--mute)}
.prio{display:flex;flex-wrap:wrap;gap:8px;position:relative}
.prio .tag{position:relative;display:inline-flex;align-items:center;gap:6px;background:var(--soft);border:1px solid var(--line);border-radius:8px;padding:6px 12px 6px 8px;font-size:14px;cursor:grab;user-select:none;-webkit-user-select:none;touch-action:none;will-change:transform}
.prio .tag .n{font-size:11px;color:var(--mute);min-width:14px;text-align:center}
.prio .tag:hover{border-color:var(--acc)}
.prio .tag:focus-visible{outline:2px solid var(--acc);outline-offset:1px}
.prio .tag.dragging{z-index:2;cursor:grabbing;background:var(--acc-soft);border-color:var(--acc);box-shadow:var(--shadow)}
.check{display:flex;align-items:center;gap:8px;padding-top:6px}
.check input{width:16px;height:16px;accent-color:var(--acc)}
.feed-list{display:flex;flex-direction:column}
.feed-item{display:flex;gap:12px;align-items:center;padding:12px 0;border-bottom:1px solid var(--line)}
.feed-item:last-child{border-bottom:0}
.feed-info{flex:1;min-width:0}.feed-info strong{display:block;font-size:14px}
.feed-url{font:12px/1.5 ui-monospace,Menlo,monospace;color:var(--mute);overflow-wrap:anywhere}
.feed-actions{display:flex;gap:4px;flex:none}
.feed-form{display:grid;gap:10px;width:100%}.feed-form label{display:grid;gap:4px;font-size:13px;color:var(--mute)}
.feed-form input{width:100%}
@media (max-width:640px){
  .set{grid-template-columns:1fr;gap:4px}.set>label{padding-top:12px}
  .hero{flex-direction:column}.cover.big{width:96px;height:136px}
  .grid{grid-template-columns:1fr}.status{gap:14px}.status .sep{display:none}
  .feed li{padding:10px 14px}.feed .when{width:64px}
  .eps td,.eps th{padding:8px 10px}
}
"#;

/// 同一份内嵌 SVG：网页左上角与浏览器标签页共用，完全不依赖静态文件。
const ICON: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" role="img" aria-label="番之理">
<rect width="32" height="32" rx="8" fill="#372735"/>
<path d="M9.5 7v15.5" stroke="#fff1f4" stroke-width="3.4" stroke-linecap="round"/>
<circle cx="15.3" cy="19" r="5.8" fill="none" stroke="#fff1f4" stroke-width="3.4"/>
<path d="M18.5 6.5a7 7 0 0 1 7 7" fill="none" stroke="#ff9db9" stroke-width="2.6" stroke-linecap="round"/>
<circle cx="19.2" cy="12.8" r="1.7" fill="#ff9db9"/>
</svg>"##;

/// 设置页的标签拖动排序：鼠标和触屏都用 pointer 事件；键盘 ← → 也能移动。
/// 每次移动后把顺序写回隐藏的输入框，表单照旧按数字提交。
const SORT_JS: &str = r#"
(function(){
var EASE='transform .22s cubic-bezier(.2,.8,.2,1)';
var still=window.matchMedia&&matchMedia('(prefers-reduced-motion: reduce)').matches;
// FLIP：记下移动前的位置，改完 DOM 后从旧位置滑到新位置
function slide(box,skip,change){
  var kids=Array.prototype.slice.call(box.children),first=new Map();
  kids.forEach(function(k){if(k!==skip)first.set(k,k.getBoundingClientRect());});
  change();
  if(still)return;
  kids.forEach(function(k){
    if(k===skip)return;
    var a=first.get(k);k.style.transition='none';k.style.transform='';
    var b=k.getBoundingClientRect(),dx=a.left-b.left,dy=a.top-b.top;
    if(!dx&&!dy)return;
    k.style.transform='translate('+dx+'px,'+dy+'px)';k.getBoundingClientRect();
    k.style.transition=EASE;k.style.transform='';
  });
}
document.querySelectorAll('.prio[data-sort]').forEach(function(box){
  var drag=null,gx=0,gy=0;
  function renum(){Array.prototype.forEach.call(box.children,function(c,i){c.querySelector('input').value=i+1;c.querySelector('.n').textContent=i+1;});}
  function follow(e){
    var r=box.getBoundingClientRect();
    drag.style.transform='translate('+(e.clientX-r.left-gx-drag.offsetLeft)+'px,'+(e.clientY-r.top-gy-drag.offsetTop)+'px) scale(1.06)';
  }
  box.addEventListener('pointerdown',function(e){
    var c=e.target.closest('.tag');if(!c||e.button>0)return;
    var r=box.getBoundingClientRect();drag=c;gx=e.clientX-r.left-c.offsetLeft;gy=e.clientY-r.top-c.offsetTop;
    c.classList.add('dragging');c.style.transition='box-shadow .2s';c.setPointerCapture(e.pointerId);e.preventDefault();c.focus();follow(e);
  });
  box.addEventListener('pointermove',function(e){
    if(!drag)return;
    var r=box.getBoundingClientRect(),x=e.clientX-r.left,y=e.clientY-r.top;
    // 按排版位置（不含动画中的位移）找指针下面的标签，动画进行中也不会抖
    var kids=Array.prototype.slice.call(box.children);
    for(var i=0;i<kids.length;i++){
      var o=kids[i];if(o===drag)continue;
      if(x<o.offsetLeft||x>o.offsetLeft+o.offsetWidth||y<o.offsetTop||y>o.offsetTop+o.offsetHeight)continue;
      var ref=x>o.offsetLeft+o.offsetWidth/2?o.nextSibling:o;
      if(ref!==drag&&ref!==drag.nextSibling){slide(box,drag,function(){box.insertBefore(drag,ref);});renum();}
      break;
    }
    follow(e);
  });
  function end(){
    if(!drag)return;var d=drag;drag=null;
    d.style.transition=still?'none':EASE+', box-shadow .2s';d.style.transform='';d.classList.remove('dragging');
  }
  box.addEventListener('pointerup',end);box.addEventListener('pointercancel',end);
  box.addEventListener('keydown',function(e){
    var c=e.target.closest('.tag');if(!c)return;var ref;
    if(e.key==='ArrowLeft'&&c.previousElementSibling)ref=c.previousElementSibling;
    else if(e.key==='ArrowRight'&&c.nextElementSibling)ref=c.nextElementSibling.nextSibling;
    else return;
    e.preventDefault();slide(box,null,function(){box.insertBefore(c,ref);});c.focus();renum();
  });
});
})();
"#;

async fn favicon() -> impl IntoResponse {
    ([(axum::http::header::CONTENT_TYPE, "image/svg+xml")], ICON)
}

fn layout(title: &str, nav: &str, problems: usize, body: Markup) -> Html<String> {
    let item = |href: &str, key: &str, text: &str, badge: usize| {
        html! { a.nav.on[nav == key] href=(href) { (text) @if badge > 0 { span.count { (badge) } } } }
    };
    let newer = crate::update::newer_available();
    Html(
        html! {
            (DOCTYPE)
            html lang="zh-CN" {
                head {
                    meta charset="utf-8";
                    meta name="viewport" content="width=device-width,initial-scale=1";
                    title { (title) " · 番之理" }
                    link rel="icon" type="image/svg+xml" href="/favicon.svg";
                    style { (PreEscaped(CSS)) }
                }
                body {
                    div.top { div.top-in {
                        a.logo href="/" { (PreEscaped(ICON)) "番之理" }
                        (item("/", "home", "追番", 0))
                        (item("/problems", "problems", "问题", problems))
                        (item("/settings", "settings", "设置", 0))
                        span.ver {
                            a href=(crate::update::REPO_URL) target="_blank" rel="noopener noreferrer" title="番之理 GitHub：反馈问题、查看更新" { "v" (env!("CARGO_PKG_VERSION")) }
                            @if let Some(v) = &newer {
                                " · " a.link href=(crate::update::release_url(v)) target="_blank" rel="noopener noreferrer" title="点击查看更新内容" { "有新版本 v" (v) }
                            }
                        }
                    } }
                    main { (body) }
                    script { (PreEscaped(SORT_JS)) }
                }
            }
        }
        .into_string(),
    )
}

fn fmt_ts(ts: i64) -> String {
    let Some(t) = chrono::DateTime::from_timestamp(ts, 0) else {
        return String::new();
    };
    let t = t.with_timezone(&chrono::Local);
    match (chrono::Local::now().date_naive() - t.date_naive()).num_days() {
        0 => t.format("今天 %H:%M").to_string(),
        1 => t.format("昨天 %H:%M").to_string(),
        _ => t.format("%m-%d %H:%M").to_string(),
    }
}

fn cached_subject(store: &Store, id: u32) -> Option<Subject> {
    serde_json::from_str(
        &store
            .cache_get_any(&format!("bgm:subject:v2:{id}"))
            .ok()??,
    )
    .ok()
}

fn cached_episodes(store: &Store, id: u32) -> Vec<Episode> {
    store
        .cache_get_any(&format!("bgm:episodes:{id}"))
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn aired(e: &Episode) -> bool {
    chrono::NaiveDate::parse_from_str(&e.airdate, "%Y-%m-%d")
        .is_ok_and(|d| d <= chrono::Local::now().date_naive())
}

fn ep_title(e: &Episode) -> &str {
    if e.name_cn.is_empty() {
        &e.name
    } else {
        &e.name_cn
    }
}

fn cover(s: Option<&Subject>, big: bool) -> Markup {
    let url = s
        .and_then(|s| s.images.as_ref())
        .map(|i| if big { &i.common } else { &i.small })
        .filter(|u| !u.is_empty());
    html! {
        @if let Some(u) = url {
            img.cover.big[big] src=(u) loading="lazy" referrerpolicy="no-referrer" alt="";
        } @else {
            div.cover.big[big] {}
        }
    }
}

/// 一集的状态
enum EpState<'a> {
    Done(&'a ClaimRow),
    Pending,
    Failed(&'a str),
    /// 断档：比已下到的最新一集更早却没有；或整季播完两周后仍没有
    Missing,
    /// 已播出、在最新一集之后，字幕组还没发（不算缺）
    Waiting,
    /// SP 没下（SP 不算缺）
    SpNotGot,
    Future,
}

/// 整季播完多少天后，最后几集仍没出才算缺
const TAIL_GRACE_DAYS: u64 = 14;

/// 判断缺集需要的上下文：已下到的最新一集、整季是否已播完足够久
struct Progress<'a> {
    claims: &'a [ClaimRow],
    latest: Option<f64>,
    tail_overdue: bool,
    /// 字幕组疑似停更：已下到的最新一集之后，下一集播出已超过 TAIL_GRACE_DAYS 天还没有。
    /// (那一集的编号, 播出至今的天数)
    stalled: Option<(f64, i64)>,
}

impl<'a> Progress<'a> {
    fn new<'e>(main: impl Iterator<Item = &'e Episode> + Clone, claims: &'a [ClaimRow]) -> Self {
        let latest = main
            .clone()
            .filter(|e| claims.iter().any(|c| c.episode_id == e.id))
            .map(|e| e.sort)
            .fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x))));
        let last_air = main
            .clone()
            .filter_map(|e| chrono::NaiveDate::parse_from_str(&e.airdate, "%Y-%m-%d").ok())
            .max();
        let all_dated = main.clone().all(|e| !e.airdate.is_empty());
        let tail_overdue = all_dated
            && last_air.is_some_and(|d| {
                d + chrono::Days::new(TAIL_GRACE_DAYS) < chrono::Local::now().date_naive()
            });
        let today = chrono::Local::now().date_naive();
        let stalled = latest.and_then(|l| {
            let next = main
                .clone()
                .filter(|e| e.sort > l && !claims.iter().any(|c| c.episode_id == e.id))
                .min_by(|a, b| a.sort.total_cmp(&b.sort))?;
            let air = chrono::NaiveDate::parse_from_str(&next.airdate, "%Y-%m-%d").ok()?;
            let days = (today - air).num_days();
            (days > TAIL_GRACE_DAYS as i64).then_some((next.sort, days))
        });
        Progress {
            claims,
            latest,
            tail_overdue,
            stalled,
        }
    }
}

fn ep_state<'a>(e: &Episode, p: &Progress<'a>) -> EpState<'a> {
    match p.claims.iter().find(|c| c.episode_id == e.id) {
        Some(c)
            if !c.pushed
                && c.push_error
                    .as_deref()
                    .is_some_and(|e| !e.starts_with(crate::health::WAIT_PUSH_PREFIX)) =>
        {
            EpState::Failed(c.push_error.as_deref().unwrap_or(""))
        }
        Some(c) if c.pushed => EpState::Done(c),
        Some(_) => EpState::Pending,
        None if e.kind != 0 => EpState::SpNotGot,
        None if !aired(e) => EpState::Future,
        None if p.latest.is_some_and(|l| e.sort < l) || p.tail_overdue => EpState::Missing,
        None => EpState::Waiting,
    }
}

fn dot_class(st: &EpState) -> (&'static str, &'static str) {
    match st {
        EpState::Done(_) => ("dot done", "已下"),
        EpState::Pending => ("dot pend", "待推送"),
        EpState::Failed(_) => ("dot fail", "推送失败"),
        EpState::Missing => ("dot miss", "缺"),
        EpState::Waiting => ("dot wait", "已播出，字幕组还没发"),
        EpState::SpNotGot => ("dot", "未下"),
        EpState::Future => ("dot", "未播出"),
    }
}

fn state_chip(st: &EpState) -> Markup {
    match st {
        EpState::Done(c) => match c.push_mode.as_deref() {
            Some("dry") => html! { span.chip.ok { "已模拟推送" } },
            Some("baseline") => html! { span.chip { "接手前已有" } },
            Some("library") => {
                html! { span.chip title="季文件夹里已有同名文件，没有再推" { "库里已有" } }
            }
            _ => html! { span.chip.ok { "已推送" } },
        },
        EpState::Pending => html! { span.chip.acc { "待推送" } },
        EpState::Failed(e) => html! { span.chip.bad title=(e) { "推送失败" } },
        EpState::Missing => html! { span.chip.warn { "缺" } },
        EpState::Waiting => html! { span.chip title="已播出，字幕组还没发" { "等更新" } },
        EpState::SpNotGot => html! { span.chip { "未下" } },
        EpState::Future => html! { span.chip { "未播出" } },
    }
}

fn kind_chip(d: &DecisionRow) -> Markup {
    match d.kind.as_str() {
        "download"
            if d.push_error
                .as_deref()
                .is_some_and(|e| e.starts_with(crate::health::WAIT_PUSH_PREFIX)) =>
        {
            html! { span.chip { "等网络恢复" } }
        }
        "download" if d.push_error.is_some() => html! { span.chip.bad { "推送失败" } },
        "download" => html! { span.chip.ok { "下载" } },
        "hold" => html! { span.chip.warn { "挂起" } },
        _ => html! { span.chip { "跳过" } },
    }
}

// ---------------- n8n 状态接口 ----------------

async fn api_status(State(st): State<AppState>) -> R<axum::Json<serde_json::Value>> {
    Ok(axum::Json(status_snapshot(
        &st.data,
        &st.store,
        st.interval_min,
    )?))
}

fn qb_version_issue(cfg: Option<&Config>, store: &Store) -> anyhow::Result<Option<(String, i64)>> {
    match cfg.and_then(|c| c.qb.as_ref()) {
        Some(q) => crate::qb::version_issue(store, &q.url),
        None => Ok(None),
    }
}

fn qb_credentials_issue(cfg: Option<&Config>, data: &std::path::Path) -> Option<String> {
    let q = cfg?.qb.as_ref()?;
    q.validate_password_file(data)
        .err()
        .map(|e| format!("qB 认证配置无效：{e}"))
}

fn monitored_rss_urls(cfg: Option<&Config>, store: &Store) -> anyhow::Result<BTreeSet<String>> {
    let Some(cfg) = cfg else {
        return Ok(BTreeSet::new());
    };
    let mut urls: BTreeSet<String> = cfg.feed_entries().into_iter().map(|f| f.url).collect();
    for (b, g) in store.active_subscriptions()? {
        urls.insert(crate::mikan::subgroup_rss(&cfg.mikan_base(), b, g));
    }
    Ok(urls)
}

fn connections(
    cfg: Option<&Config>,
    store: &Store,
) -> anyhow::Result<Vec<crate::health::Connection>> {
    let urls = monitored_rss_urls(cfg, store)?;
    crate::health::overview(
        store,
        cfg.is_some_and(|c| c.qb.is_some()),
        urls.iter().map(String::as_str),
    )
}

fn connection_line(connections: &[crate::health::Connection]) -> Markup {
    html! {
        div.small.mute style="margin-top:4px" {
            @for (i, dep) in connections.iter().enumerate() {
                @if i != 0 { " · " }
                span {
                    (dep.name) " "
                    @match dep.state {
                        "ok" => { "✓" @if let Some(at) = dep.status.last_success { span title="上次真实请求成功" { " " (fmt_ts(at)) } } },
                        "failed" => {
                            span.warn {
                                "✗ " @if let Some(error) = &dep.status.error { (&error.summary) }
                                @if let Some(since) = dep.status.failed_since { "（" (fmt_ts(since)) " 起）" }
                            }
                            @if let Some(hint) = dep.hint { " " (hint) }
                        },
                        "not_configured" => { "未配置" },
                        _ => { "尚无请求记录" },
                    }
                }
            }
        }
    }
}

fn dependency_problems(
    cfg: Option<&Config>,
    store: &Store,
    now: i64,
) -> anyhow::Result<Vec<crate::health::Issue>> {
    let urls = monitored_rss_urls(cfg, store)?;
    let mut issues = crate::health::network_issues(
        store,
        cfg.is_some_and(|c| c.qb.is_some()),
        now,
        urls.iter().map(String::as_str),
    )?;
    if let Some((title, since)) = crate::mikan::page_issue(store)? {
        let kind = crate::mikan::PAGE_ISSUE;
        issues.push(crate::health::Issue {
            id: kind.into(),
            kind,
            title,
            since,
        });
    }
    Ok(issues)
}

pub(crate) fn status_snapshot(
    data: &std::path::Path,
    store: &Store,
    interval_min: u64,
) -> anyhow::Result<serde_json::Value> {
    use serde_json::{Value, json};
    let cfg = Config::load_or_new(data)?;
    let now = crate::store::now();
    let subs = store.subscriptions()?;
    let downloads = store.week_downloads(now)?;
    let episode_re = regex::Regex::new(r"S\d{2}E\d+(?:\.\d+)?")?;
    let recent: Vec<Value> = downloads
        .iter()
        .map(|(target, at, sid)| {
            let filename = target.rsplit('/').next().unwrap_or(target);
            let series = sid
                .and_then(|id| cached_subject(store, id))
                .map(|s| s.display_name().to_string())
                .unwrap_or_default();
            json!({"target": crate::http::redact(filename), "at": at,
            "series": crate::http::redact(&series),
            "episode": episode_re.find(filename).map(|m| m.as_str()).unwrap_or(""),
            "subject_id": sid})
        })
        .collect();
    let mut problems: Vec<Value> = Vec::new();
    for d in store.status_decisions()? {
        let kind = if d.kind == "hold" {
            "hold"
        } else {
            "push_failed"
        };
        let id = crate::store::rss_key(&d.guid);
        let detail = if kind == "hold" {
            d.reason.as_deref()
        } else {
            d.push_error.as_deref()
        };
        problems.push(json!({"id": format!("{kind}:{id}"), "kind": kind,
            "title": crate::http::redact(&d.title),
            "detail": crate::http::redact(detail.unwrap_or("")), "since": d.created_at}));
    }
    let mut counted = HashSet::new();
    let mut missing = 0usize;
    let mut stalled = 0usize;
    for s in subs
        .iter()
        .filter(|s| !s.archived && s.unsubscribed_at.is_none())
    {
        let Some(sid) = s.subject_id.filter(|id| counted.insert(*id)) else {
            continue;
        };
        let name = crate::http::redact(
            &cached_subject(store, sid)
                .map(|s| s.display_name().to_string())
                .unwrap_or_else(|| format!("Bangumi #{sid}")),
        );
        let claims = store.claims_for(sid)?;
        let episodes = cached_episodes(store, sid);
        let main: Vec<&Episode> = episodes.iter().filter(|e| e.kind == 0).collect();
        let p = Progress::new(main.iter().copied(), &claims);
        for ep in main {
            if matches!(ep_state(ep, &p), EpState::Missing) {
                missing += 1;
                problems.push(json!({"id": format!("missing:{sid}:{}", ep.id),
                    "kind": "missing", "title": format!("{name} · 第 {} 集缺集", ep.sort),
                    "detail": "已下载集数断档，或整季播完两周后仍未补齐", "since": now}));
            }
        }
        if let Some((number, days)) = p.stalled {
            stalled += 1;
            problems.push(json!({"id": format!("stalled:{sid}:{number}"),
                "kind": "stalled", "title": format!("{name} · 第 {number} 集疑似停更"),
                "detail": format!("播出 {days} 天仍未发布"), "since": now - days * 86400}));
        }
    }
    let dynamic_ids: Vec<String> = problems
        .iter()
        .filter(|p| matches!(p["kind"].as_str(), Some("missing" | "stalled")))
        .filter_map(|p| p["id"].as_str().map(str::to_string))
        .collect();
    let since = store.issue_since(&dynamic_ids, now)?;
    for p in &mut problems {
        if let Some(at) = p["id"].as_str().and_then(|id| since.get(id)) {
            p["since"] = json!(at);
        }
    }
    for s in subs
        .iter()
        .filter(|s| s.unsubscribed_at.is_some() && !s.unsubscribed_ignored)
    {
        let name = s
            .subject_id
            .and_then(|id| cached_subject(store, id))
            .map(|x| x.display_name().to_string())
            .or_else(|| s.mikan_title.clone())
            .unwrap_or_else(|| format!("Mikan #{}", s.mikan_bangumi_id));
        let name = crate::http::redact(&name);
        problems.push(
            json!({"id": format!("unsubscribed:{}:{}", s.mikan_bangumi_id, s.subgroup_id),
            "kind": "unsubscribed", "title": format!("{name} · {} 已在 Mikan 退订",
                crate::http::redact(s.subgroup_name.as_deref().unwrap_or("字幕组"))),
            "detail": "新集在单番 RSS 出现超过 6 小时，聚合 RSS 成功读取但缺席；已停止自动收集",
            "since": s.unsubscribed_at}),
        );
    }
    for url in monitored_rss_urls(Some(&cfg), store)? {
        // Mikan 的网络类 RSS 故障并入依赖问题；4xx / RSS 格式错误留在原来的逐源宽限内。
        if crate::health::is_mikan_rss(&url)
            && crate::health::mikan_rss_status(store, &url)?
                .network_since
                .is_some()
        {
            continue;
        }
        if let Some((label, since)) = store.rss_failure(&url, now)? {
            problems.push(json!({"id": format!("rss_failed:{}", crate::store::rss_key(&url)),
                "kind": "rss_failed", "title": format!("RSS 持续读取失败：{}", crate::http::redact(&label)),
                "detail": "连续读取失败超过 2 小时", "since": since}));
        }
    }
    for issue in dependency_problems(Some(&cfg), store, now)? {
        problems.push(
            json!({"id": issue.id, "kind": issue.kind, "title": issue.title,
            "detail": issue.title, "since": issue.since}),
        );
    }
    if let Some(title) = qb_credentials_issue(Some(&cfg), data) {
        let kind = crate::config::QB_PASSWORD_ISSUE;
        problems.push(json!({"id": kind, "kind": kind, "title": title,
            "detail": "将 qB 密码文件放到番之理数据目录，再更新 qB 设置。"}));
    }
    if let Some((title, since)) = qb_version_issue(Some(&cfg), store)? {
        let kind = crate::qb::VERSION_ISSUE;
        problems.push(
            json!({"id": kind, "kind": kind, "title": title, "since": since,
            "detail": "磁力链接需要 qB 支持在取得元数据后停止"}),
        );
    }
    // 同一季订了几个字幕组只算一部，和首页卡片数一致
    let mut seen = HashSet::new();
    let active = subs
        .iter()
        .filter(|s| !s.archived && s.unsubscribed_at.is_none())
        .filter(|s| s.subject_id.is_none_or(|id| seen.insert(id)))
        .count();
    let last = store.status("last_scan")?;
    let response = json!({
        "version": 1, "app_version": env!("CARGO_PKG_VERSION"), "now": now,
        "last_scan_at": last.as_ref().map(|(_, at)| *at),
        "last_scan": last.map(|(line, _)| crate::http::redact(&line)).unwrap_or_default(),
        "interval_min": interval_min,
        "push_mode": if cfg.qb.is_some() { "real" } else { "dry" },
        "counts": {"active": active,
            "week_new": downloads.len(), "missing": missing, "stalled": stalled,
            "problems": problems.len()},
        "problems": problems, "recent": recent,
        "dependencies": connections(Some(&cfg), store)?,
    });
    Ok(response)
}

// ---------------- 首页 ----------------

struct SubView<'a> {
    row: &'a SubRow,
    subject: Option<Subject>,
    main: Vec<Episode>,
    claims: Vec<ClaimRow>,
}

impl SubView<'_> {
    fn prog(&self) -> Progress<'_> {
        Progress::new(self.main.iter(), &self.claims)
    }
    fn count(&self, f: impl Fn(&EpState) -> bool) -> usize {
        let p = self.prog();
        self.main.iter().filter(|e| f(&ep_state(e, &p))).count()
    }
}

/// 同一季订了几个字幕组时只出一张卡片，进度按这一季算（认领不分字幕组）。
/// 没对上 Bangumi 条目的订阅各自一张。
fn group_views<'a, 'b>(views: &[&'b SubView<'a>]) -> Vec<Vec<&'b SubView<'a>>> {
    let mut groups: Vec<Vec<&SubView>> = Vec::new();
    for v in views {
        match v
            .row
            .subject_id
            .and_then(|id| groups.iter().position(|g| g[0].row.subject_id == Some(id)))
        {
            Some(i) => groups[i].push(v),
            None => groups.push(vec![v]),
        }
    }
    groups
}

fn sub_card(group: &[&SubView]) -> Markup {
    let v = group[0];
    let s = v.row;
    let name = v
        .subject
        .as_ref()
        .map(|x| x.display_name().to_string())
        .or(s.mikan_title.clone())
        .unwrap_or_else(|| "（未识别）".into());
    let got = v.count(|st| matches!(st, EpState::Done(_) | EpState::Pending));
    let missing: Vec<String> = v
        .main
        .iter()
        .filter(|e| matches!(ep_state(e, &v.prog()), EpState::Missing))
        .map(|e| e.sort.to_string())
        .collect();
    let href = s
        .subject_id
        .map(|id| format!("/season/{id}"))
        .unwrap_or_else(|| "#".into());
    html! {
        div.card.sub {
            a href=(href) { (cover(v.subject.as_ref(), false)) }
            div.sub-body {
                a.sub-title href=(href) { (name) }
                div.small.mute {
                    @for (i, g) in group.iter().enumerate() {
                        @if i != 0 { " · " }
                        (source_label(g.row))
                    }
                }
                @if !v.main.is_empty() {
                    div.dots {
                        @for e in &v.main {
                            @let (cls, tip) = dot_class(&ep_state(e, &v.prog()));
                            span class=(cls) title={"第 " (e.sort) " 集 · " (tip)} {}
                        }
                    }
                }
                div.sub-foot {
                    @if !v.main.is_empty() { span.small { b { (got) } span.mute { " / " (v.main.len()) " 集" } } }
                    @if !missing.is_empty() { span.chip.warn { "缺 " (missing.join("、")) } }
                    @if s.unsubscribed_at.is_some() { span.chip.warn { "已在 Mikan 退订" } }
                    @if !s.archived && s.unsubscribed_at.is_none() { @if let Some((n, days)) = v.prog().stalled {
                        span.chip.warn title={"第 " (n) " 集播出 " (days) " 天了还没发。可以在 Mikan 上改订别的字幕组，已下的集不会重下。"} { "疑似停更" }
                    } }
                    @if s.archived { span.chip { "已归档" } }
                    span style="margin-left:auto" {}
                    @if s.unsubscribed_at.is_some() && !s.unsubscribed_ignored {
                        form.inline method="post" action={"/subscription/" (s.mikan_bangumi_id) "/" (s.subgroup_id) "/ignore"} {
                            button.ghost { "忽略提醒" }
                        }
                    }
                    @let state_url = match (s.subject_id, s.unsubscribed_at) {
                        (Some(sid), None) => format!("/season/{sid}/state"),
                        _ => format!("/subscription/{}/{}/state", s.mikan_bangumi_id, s.subgroup_id),
                    };
                    form.inline method="post" action=(state_url) {
                        input type="hidden" name="archived" value=(if s.archived { "0" } else { "1" });
                        button.ghost { (if s.archived { "恢复追番" } else { "归档" }) }
                    }
                }
            }
        }
    }
}

fn source_label(s: &SubRow) -> String {
    if s.mikan_bangumi_id == 0 {
        s.source
            .as_deref()
            .and_then(|u| u.split("://").nth(1))
            .and_then(|r| r.split('/').next())
            .unwrap_or("其他 RSS")
            .to_string()
    } else {
        s.subgroup_name
            .clone()
            .unwrap_or_else(|| format!("字幕组 #{}", s.subgroup_id))
    }
}

async fn home(State(st): State<AppState>) -> R<Html<String>> {
    let store = &st.store;
    let cfg = Config::load(&st.data);
    let (mode_cls, mode) = match &cfg {
        Ok(c) if c.qb.is_some() => ("chip ok", "真推送"),
        Ok(_) => ("chip acc", "模拟推送 · 不碰 qB"),
        Err(_) => ("chip bad", "配置读不到"),
    };
    let last = store.status("last_scan")?;
    let dependencies = connections(cfg.as_ref().ok(), store)?;
    let subs = store.subscriptions()?;
    let week_ago = chrono::Utc::now().timestamp() - 7 * 86400;
    let recent: Vec<DecisionRow> = store
        .recent_decisions(80)?
        .into_iter()
        .filter(|d| d.created_at >= week_ago)
        .take(8)
        .collect();
    let problems = store.problem_count()?
        + usize::from(qb_version_issue(cfg.as_ref().ok(), store)?.is_some())
        + usize::from(qb_credentials_issue(cfg.as_ref().ok(), &st.data).is_some())
        + dependency_problems(cfg.as_ref().ok(), store, crate::store::now())?.len();

    let views: Vec<SubView> = subs
        .iter()
        .map(|row| SubView {
            row,
            subject: row.subject_id.and_then(|id| cached_subject(store, id)),
            main: row
                .subject_id
                .map(|id| cached_episodes(store, id))
                .unwrap_or_default()
                .into_iter()
                .filter(|e| e.kind == 0)
                .collect(),
            claims: row
                .subject_id
                .map(|id| store.claims_for(id).unwrap_or_default())
                .unwrap_or_default(),
        })
        .collect();
    let active: Vec<&SubView> = views
        .iter()
        .filter(|v| !v.row.archived && v.row.unsubscribed_at.is_none())
        .collect();
    let unsubscribed: Vec<&SubView> = views
        .iter()
        .filter(|v| v.row.unsubscribed_at.is_some())
        .collect();
    let archived: Vec<&SubView> = views.iter().filter(|v| v.row.archived).collect();
    let mut counted = HashSet::new();
    let missing_total: usize = active
        .iter()
        .filter(|v| v.row.subject_id.is_none_or(|id| counted.insert(id)))
        .map(|v| v.count(|st| matches!(st, EpState::Missing)))
        .sum();
    let mut counted = HashSet::new();
    let stalled_total = active
        .iter()
        .filter(|v| v.row.subject_id.is_none_or(|id| counted.insert(id)))
        .filter(|v| v.prog().stalled.is_some())
        .count();
    let week_new = store.week_downloads(crate::store::now())?.len();
    let active_cards = group_views(&active);
    let archived_cards = group_views(&archived);

    let body = html! {
        div.card.status {
            div.stat { b { (active_cards.len()) } span { "追番中" } }
            div.stat { b { (week_new) } span { "近 7 天新集" } }
            div.stat { b.warn[missing_total > 0] { (missing_total) } span { "缺集" } }
            @if stalled_total > 0 { div.stat title="字幕组超过两周没发下一集" { b.warn { (stalled_total) } span { "疑似停更" } } }
            a.stat href="/problems" { b.bad[problems > 0] { (problems) } span { "问题" } }
            div.sep {}
            div.grow {
                span class=(mode_cls) { (mode) }
                @if let Some((line, at)) = &last { div.small.mute style="margin-top:4px" { "上一轮 " (fmt_ts(*at)) " · " (line) } }
                (connection_line(&dependencies))
            }
            form.inline method="post" action="/scan-now" { button { "立即扫描" } }
        }

        h2 { "追番中" }
        @if active.is_empty() { div.card.empty { "还没有订阅。在 Mikan 上订阅后，下一轮扫描就会出现在这里。" } }
        div.grid {
            @for g in &active_cards { (sub_card(g)) }
        }
        @if !unsubscribed.is_empty() {
            h2 { "已在 Mikan 退订" }
            div.grid { @for v in &unsubscribed { (sub_card(&[*v])) } }
        }
        @if !archived.is_empty() {
            details.arch {
                summary { "已归档（" (archived_cards.len()) "）" }
                div.grid style="margin-top:8px" { @for g in &archived_cards { (sub_card(g)) } }
            }
        }

        h2 { "最近动作" }
        div.card {
            @if recent.is_empty() { div.empty { "还没有新的动作" } }
            ul.feed {
                @for d in &recent {
                    li title=(d.title) {
                        div.when { (fmt_ts(d.created_at)) }
                        div.what {
                            div.row style="gap:8px" {
                                (kind_chip(d))
                                @if let Some(t) = &d.target { span class="action-target" { (t.rsplit('/').next().unwrap_or(t)) } }
                                @if d.reason.as_deref() == Some("手动补集") { span.chip.acc { "手动补集" } }
                            }
                            @if d.kind == "hold" { @if let Some(r) = &d.reason { div.small.warn { (r) } } }
                        }
                    }
                }
            }
        }
    };
    Ok(layout("追番", "home", problems, body))
}

async fn scan_now(State(st): State<AppState>) -> Redirect {
    st.kick.notify_one();
    Redirect::to("/")
}

async fn sub_state(
    State(st): State<AppState>,
    Path((b, g)): Path<(u32, u32)>,
    Form(f): Form<HashMap<String, String>>,
) -> R<Redirect> {
    st.store
        .set_subscription_state(b, g, f.get("archived").map(String::as_str) == Some("1"))?;
    Ok(Redirect::to("/"))
}

async fn subject_state(
    State(st): State<AppState>,
    Path(sid): Path<u32>,
    Form(f): Form<HashMap<String, String>>,
) -> R<Redirect> {
    st.store
        .set_subject_state(sid, f.get("archived").map(String::as_str) == Some("1"))?;
    Ok(Redirect::to("/"))
}

async fn ignore_unsubscribed(
    State(st): State<AppState>,
    Path((b, g)): Path<(u32, u32)>,
) -> R<Redirect> {
    st.store.ignore_unsubscribed(b, g)?;
    Ok(Redirect::to("/"))
}

// ---------------- 问题 ----------------

async fn problems(State(st): State<AppState>) -> R<Html<String>> {
    let rows = st.store.problems()?;
    let cfg = Config::load(&st.data).ok();
    let qb_issue = qb_version_issue(cfg.as_ref(), &st.store)?;
    let dependencies = dependency_problems(cfg.as_ref(), &st.store, crate::store::now())?;
    let qb_credentials = qb_credentials_issue(cfg.as_ref(), &st.data);
    let count = rows.len()
        + usize::from(qb_issue.is_some())
        + usize::from(qb_credentials.is_some())
        + dependencies.len();
    let body = html! {
        h1 { "问题" }
        p.mute.small { "挂起的种子每轮都会重新判断，规则修好后会自动消失。确定不要的可以忽略。" }
        @if count == 0 { div.card.empty { "一切正常，没有需要处理的问题" } }
        @if let Some((title, at)) = &qb_issue {
            div.card.prob.bad {
                span.chip.bad { "qB 版本" }
                span.small.mute { (fmt_ts(*at)) }
                div { b { (title) } }
            }
        }
        @if let Some(title) = &qb_credentials {
            div.card.prob.bad { div { b { (title) } } a.link href="/settings" { "去设置 →" } }
        }
        @for issue in &dependencies {
            div.card.prob.bad { div { b { (&issue.title) } } }
        }
        @for d in &rows {
            div.card.prob.bad[d.kind != "hold"] {
                div.row style="gap:8px" {
                    @if d.kind == "hold" { span.chip.warn { "挂起" } } @else { span.chip.bad { "推送失败" } }
                    span.small.mute { (fmt_ts(d.created_at)) }
                    span style="margin-left:auto" {}
                    @if let Some(sid) = d.subject_id { a.link.small href={"/season/" (sid)} { "去这一季 →" } }
                    @if d.kind == "hold" {
                        form.inline method="post" action={"/problems/" (d.id) "/ignore"} { button.ghost { "忽略" } }
                    }
                }
                @if d.kind == "hold" {
                    div { b { (d.reason.clone().unwrap_or_default()) } }
                } @else if let Some(e) = &d.push_error {
                    div.small.bad.wrap { (e) }
                }
                @if let Some(t) = &d.target { div.small.mute.wrap { (t) } }
                div.tiny.mute.wrap { (d.title) }
            }
        }
    };
    Ok(layout("问题", "problems", count, body))
}

async fn ignore(State(st): State<AppState>, Path(id): Path<i64>) -> R<Redirect> {
    st.store.ignore(id)?;
    Ok(Redirect::to("/problems"))
}

// ---------------- 单季 ----------------

async fn season(State(st): State<AppState>, Path(sid): Path<u32>) -> R<Html<String>> {
    let store = &st.store;
    let mikan_base = Config::load_or_new(&st.data)
        .map(|c| c.mikan_base())
        .unwrap_or_else(|_| crate::mikan::DEFAULT_BASE.to_string());
    let subject = bangumi::subject_view(&st.http, &st.store, sid).await?;
    let (eps, eps_err) = match bangumi::episodes_view(&st.http, &st.store, sid).await {
        Ok(v) => (v, None),
        Err(e) => (Vec::new(), Some(format!("{e:#}"))),
    };
    let claims = store.claims_for(sid)?;
    let main: Vec<&Episode> = eps.iter().filter(|e| e.kind == 0).collect();
    let prog = Progress::new(main.iter().copied(), &claims);
    let got = main
        .iter()
        .filter(|e| matches!(ep_state(e, &prog), EpState::Done(_) | EpState::Pending))
        .count();
    let subscriptions = store.subscriptions()?;
    let unsubscribed: Vec<&SubRow> = subscriptions
        .iter()
        .filter(|r| r.subject_id == Some(sid) && r.unsubscribed_at.is_some())
        .collect();
    let mikan_ids: Vec<u32> = subscriptions
        .iter()
        .filter(|r| r.subject_id == Some(sid) && r.mikan_bangumi_id != 0)
        .map(|r| r.mikan_bangumi_id)
        .collect();
    let folder = claims
        .iter()
        .find_map(|c| c.target.as_ref())
        .and_then(|t| t.rsplit_once('/'))
        .map(|(d, _)| d.to_string());
    let body = html! {
        div.card.hero {
            (cover(Some(&subject), true))
            div style="flex:1;min-width:0" {
                h1 { (subject.display_name()) }
                @if !subject.name_cn.is_empty() && subject.name != subject.name_cn { div.mute { (subject.name) } }
                div.meta {
                    @if let Some(d) = &subject.date { span { "开播 " (d) } }
                    span { "正片 " (main.len()) " 集" }
                    span { "已下 " b style="color:var(--fg)" { (got) } " 集" }
                    a.link href={"https://bgm.tv/subject/" (sid)} target="_blank" rel="noreferrer" { "Bangumi ↗" }
                }
                @if let Some(f) = &folder { div.small.mute.wrap style="margin-top:10px" { "存放在 " code { (f) } } }
                div.dots style="margin-top:12px" {
                    @for e in &main {
                        @let (cls, tip) = dot_class(&ep_state(e, &prog));
                        span class=(cls) title={"第 " (e.sort) " 集 · " (tip)} {}
                    }
                }
            }
        }

        @if !unsubscribed.is_empty() {
            div.notice.warn style="margin-top:16px" {
                b { "已在 Mikan 退订" }
                @for row in &unsubscribed {
                    div.small { (row.subgroup_name.as_deref().unwrap_or("字幕组")) " · 停止读取单番 RSS，已下的集不动。" }
                }
            }
        }
        @if let Some((n, days)) = prog.stalled {
            div.notice.warn style="margin-top:16px" {
                b { "字幕组疑似停更" }
                " · 第 " (n) " 集播出 " (days) " 天了还没发。可以在 Mikan 上改订别的字幕组，新字幕组接着下后面的集，已下的不会重下。"
                @if let Some(m) = mikan_ids.first() {
                    " " a.link href={(mikan_base) "/Home/Bangumi/" (m)} target="_blank" rel="noreferrer" { "去 Mikan 看看 ↗" }
                }
            }
        }

        h2 { "剧集" }
        @if let Some(e) = &eps_err {
            div.notice.warn style="margin-bottom:12px" {
                b { "暂时拿不到 Bangumi 的集数列表" }
                div.small.wrap { (e) }
            }
        }
        div.card style="overflow-x:auto" {
            table.eps {
                tr { th { "#" } th { "标题" } th.nw { "放送" } th { "状态" } }
                @for e in eps.iter().filter(|e| e.kind <= 1) {
                    @let stt = ep_state(e, &prog);
                    tr {
                        td.no { @if e.kind == 1 { span.chip { "SP" } " " } (e.sort) }
                        td {
                            (ep_title(e))
                            @if let EpState::Done(c) = &stt {
                                @if let Some(t) = &c.target { div.tiny.mute.wrap { (t.rsplit('/').next().unwrap_or(t)) } }
                            }
                        }
                        td.small.mute.nw { (e.airdate) }
                        td { (state_chip(&stt)) }
                    }
                }
            }
        }

        h2 { "手动补集" }
        div.card.pad {
            p.small.mute style="margin-top:0" { "粘贴磁力链接或上传种子文件，工具会认出是第几集。确认后和自动下载一样处理：改名、放进本季文件夹、推给 qB、计入集数。" }
            form.drop method="post" action={"/season/" (sid) "/manual"} enctype="multipart/form-data" {
                input type="text" name="magnet" placeholder="magnet:?xt=urn:btih:…";
                div.row { span.small.mute { "或者" } input type="file" name="torrent" accept=".torrent"; }
                div { button.primary { "下一步：确认集数" } }
            }
        }
    };
    Ok(layout(
        subject.display_name(),
        "",
        store.problem_count()?,
        body,
    ))
}

/// 手动补集第一步：收下磁力链接或种子文件，猜集数，给 Akari 确认。
async fn manual_upload(
    State(st): State<AppState>,
    Path(sid): Path<u32>,
    mut mp: Multipart,
) -> R<Html<String>> {
    let mut magnet = String::new();
    let mut file: Option<Vec<u8>> = None;
    while let Some(field) = mp.next_field().await? {
        match field.name() {
            Some("magnet") => magnet = field.text().await?.trim().to_string(),
            Some("torrent") => {
                let b = field.bytes().await?;
                if !b.is_empty() {
                    file = Some(b.to_vec());
                }
            }
            _ => {}
        }
    }
    // token：之后确认时用来找回这个种子
    let (token, name, files) = if let Some(bytes) = file {
        let meta = torrent::parse(&bytes)?;
        let dir = st.data.join("uploads");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(format!("{}.torrent", meta.info_hash)), &bytes)?;
        let names: Vec<String> = meta.files.iter().map(|(n, _)| n.clone()).collect();
        (format!("upload:{}", meta.info_hash), meta.name, names)
    } else if magnet.starts_with("magnet:") {
        let (_, dn) =
            torrent::magnet_info(&magnet).ok_or_else(|| anyhow::anyhow!("磁力链接格式不对"))?;
        (magnet.clone(), dn.unwrap_or_default(), vec![])
    } else {
        return Err(anyhow::anyhow!("没有收到磁力链接或种子文件").into());
    };

    let subject = bangumi::subject_view(&st.http, &st.store, sid).await?;
    let eps = bangumi::episodes_view(&st.http, &st.store, sid).await?;
    let claims = st.store.claims_for(sid)?;
    // 用种子名或视频文件名猜集数
    let guess = std::iter::once(name.clone())
        .chain(files.iter().filter(|f| torrent::is_video(f)).cloned())
        .find_map(|n| {
            decide::map_episode(&parse::parse_title(&n), &eps, None, &n)
                .ok()
                .map(|e| e.id)
        });
    let body = html! {
        div.card.hero {
            (cover(Some(&subject), false))
            div style="flex:1;min-width:0" {
                div.small.mute { "手动补集 · " (subject.display_name()) }
                h1.wrap style="font-size:17px;margin-top:4px" { (if name.is_empty() { "（磁力链接没有名字）" } else { &name }) }
                @if !files.is_empty() {
                    div.small.mute style="margin-top:6px" { "种子里有 " (files.len()) " 个文件：" }
                    ul.small.mute style="margin:4px 0 0;padding-left:18px" { @for f in &files { li.wrap { (f) } } }
                }
                @if token.starts_with("magnet:") {
                    p.small.mute { "磁力链接要等 qB 拿到元数据后才知道里面有哪些文件，到时再按这一集改名。" }
                }
            }
        }
        div.card.pad style="margin-top:12px" {
            form method="post" action={"/season/" (sid) "/manual/confirm"} {
                input type="hidden" name="token" value=(token);
                input type="hidden" name="title" value=(name);
                div.row {
                    span { "这是第几集" }
                    select name="episode" {
                        @for e in eps.iter().filter(|e| e.kind <= 1) {
                            @let taken = claims.iter().any(|c| c.episode_id == e.id);
                            option value=(e.id) selected[guess == Some(e.id)] disabled[taken] {
                                @if e.kind == 1 { "SP " } (e.sort) " · " (ep_title(e)) @if taken { "（已有）" }
                            }
                        }
                    }
                    @if guess.is_some() { span.chip.ok { "已自动认出" } } @else { span.chip.warn { "没认出来，请手动选" } }
                }
                div.row style="margin-top:14px" {
                    button.primary { "确认补这一集" }
                    a.btn href={"/season/" (sid)} { "取消" }
                }
            }
        }
    };
    Ok(layout("确认手动补集", "", st.store.problem_count()?, body))
}

async fn manual_confirm(
    State(st): State<AppState>,
    Path(sid): Path<u32>,
    Form(f): Form<HashMap<String, String>>,
) -> R<Redirect> {
    let token = f.get("token").cloned().unwrap_or_default();
    let title = f.get("title").cloned().unwrap_or_default();
    let ep_id: u32 = f
        .get("episode")
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("没选集数"))?;
    let cfg = Config::load(&st.data)?;
    let lib = LibraryIndex::load(std::path::Path::new(&cfg.library_root), &st.data);
    let subject = bangumi::subject_view(&st.http, &st.store, sid).await?;
    let eps = bangumi::episodes_view(&st.http, &st.store, sid).await?;
    let ep = eps
        .iter()
        .find(|e| e.id == ep_id)
        .ok_or_else(|| anyhow::anyhow!("Bangumi 上没有这一集"))?;
    let info = decide::season_info(&st.http, &st.store, &lib, &subject)
        .await?
        .map_err(|r| anyhow::anyhow!(r))?;
    // 手动补的 SP 也直接按建议路径放（Akari 已经亲自确认过是哪一集）
    let target = match decide::target(&cfg.library_root, &info, ep) {
        Verdict::Download { target } => target,
        Verdict::Hold {
            proposed: Some(p), ..
        } => p,
        Verdict::Hold { reason, .. } | Verdict::Skip(reason) | Verdict::WaitDependency(reason) => {
            return Err(anyhow::anyhow!(reason).into());
        }
    };
    let hash = token
        .strip_prefix("upload:")
        .map(str::to_string)
        .or_else(|| torrent::magnet_info(&token).map(|(h, _)| h));
    let guid = format!("manual:{}", hash.unwrap_or_else(|| token.clone()));
    if st
        .store
        .record_manual(&guid, &title, &token, sid, ep_id, &target)?
        .is_none()
    {
        let n = EpNo::from_f64(ep.sort)
            .map(|n| n.to_string())
            .unwrap_or_default();
        return Err(anyhow::anyhow!("第 {n} 集已经有了").into());
    }
    st.kick.notify_one(); // 马上推送，不等下一轮
    crate::scan::archive_if_complete(&st.store, sid, &eps)?;
    Ok(Redirect::to(&format!("/season/{sid}")))
}

// ---------------- 设置 ----------------

const LANGS: [&str; 6] = ["简日", "简繁日", "简繁", "简", "繁日", "繁"];
const FORMS: [&str; 3] = ["内封", "内嵌", "外挂"];
const CONTAINERS: [&str; 2] = ["MKV", "MP4"];

/// 描述仅依赖现有缓存，设置页不为展示触发外网请求。
fn feed_description(feed: &FeedEntry, store: &Store) -> String {
    let Ok(url) = reqwest::Url::parse(&feed.url) else {
        return "RSS 链接".into();
    };
    let host = url.host_str().unwrap_or("RSS");
    let params: HashMap<String, String> = url
        .query_pairs()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.into_owned()))
        .collect();
    if crate::mikan::is_mikan_host(host) {
        if url.path().eq_ignore_ascii_case("/RSS/MyBangumi") {
            return "Mikan · 我的番组（聚合 RSS）".into();
        }
        if url.path().eq_ignore_ascii_case("/RSS/Bangumi") {
            let title = params
                .get("bangumiid")
                .and_then(|id| id.parse::<u32>().ok())
                .and_then(|id| store.mikan_bangumi(id).ok().flatten().and_then(|(_, t)| t))
                .unwrap_or_else(|| "单番（未缓存番名）".into());
            let group = params
                .get("bangumiid")
                .and_then(|id| id.parse::<u32>().ok())
                .zip(
                    params
                        .get("subgroupid")
                        .and_then(|id| id.parse::<u32>().ok()),
                )
                .and_then(|(b, g)| store.mikan_subgroup_name(b, g).ok().flatten())
                .unwrap_or_else(|| "字幕组未缓存".into());
            return format!("Mikan · {title} · {group}");
        }
    }
    let mut parts = vec![host.to_string()];
    if let Some(id) = feed.subject {
        let name = cached_subject(store, id)
            .map(|s| s.display_name().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Bangumi #{id}"));
        parts.push(name);
    }
    if let Some(keyword) = ["q", "keyword", "keywords", "search", "query"]
        .into_iter()
        .find_map(|key| params.get(key).filter(|v| !v.is_empty()))
    {
        parts.push(format!("关键词：{keyword}"));
    }
    parts.join(" · ")
}

fn feed_from_form(f: &HashMap<String, String>) -> anyhow::Result<FeedEntry> {
    let raw = f.get("url").map(|s| s.trim()).unwrap_or_default();
    let parsed = parse_feed_line(raw).ok_or_else(|| anyhow::anyhow!("请填写 RSS 链接"))?;
    let url = reqwest::Url::parse(&parsed.url).map_err(|_| anyhow::anyhow!("RSS 链接格式不对"))?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
        "请填写 http(s) RSS 链接"
    );
    let binding = f.get("subject").map(|s| s.trim()).unwrap_or_default();
    let subject = if binding.is_empty() {
        parsed.subject
    } else {
        Some(
            parse_subject(binding)
                .ok_or_else(|| anyhow::anyhow!("Bangumi 条目请填 ID 或 bgm.tv/subject/ID 链接"))?,
        )
    };
    Ok(FeedEntry {
        url: parsed.url,
        name: f
            .get("name")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        subject,
    })
}

async fn add_feed(
    State(st): State<AppState>,
    Form(f): Form<HashMap<String, String>>,
) -> R<Redirect> {
    let entry = feed_from_form(&f)?;
    let mut cfg = Config::load_or_new(&st.data)?;
    cfg.feeds.push(entry);
    cfg.save(&st.data)?;
    Ok(Redirect::to("/settings"))
}

async fn edit_feed(State(st): State<AppState>, Path(index): Path<usize>) -> R<Html<String>> {
    let cfg = Config::load(&st.data)?;
    let feed = cfg
        .feeds
        .get(index)
        .ok_or_else(|| anyhow::anyhow!("RSS 条目不存在"))?;
    let body = html! {
        h1 { "编辑 RSS" }
        p.small.mute { "完整链接仅在此编辑框显示。" }
        form.feed-form.card.pad method="post" action={"/settings/feed/" (index) "/edit"} {
            label { "RSS 链接" input type="text" name="url" required value=(&feed.url); }
            label { "备注名（可选）" input type="text" name="name" value=(feed.name.as_deref().unwrap_or_default()); }
            label { "绑定 Bangumi 条目（非 Mikan 可选）" input type="text" name="subject" value=(feed.subject.map(|s| s.to_string()).unwrap_or_default()) placeholder="ID 或 bgm.tv/subject/ID"; }
            div.row { button.primary { "保存这条 RSS" } a.btn href="/settings" { "取消" } }
        }
    };
    Ok(layout(
        "编辑 RSS",
        "settings",
        st.store.problem_count()?,
        body,
    ))
}

async fn update_feed(
    State(st): State<AppState>,
    Path(index): Path<usize>,
    Form(f): Form<HashMap<String, String>>,
) -> R<Redirect> {
    let entry = feed_from_form(&f)?;
    let mut cfg = Config::load(&st.data)?;
    let feed = cfg
        .feeds
        .get_mut(index)
        .ok_or_else(|| anyhow::anyhow!("RSS 条目不存在"))?;
    *feed = entry;
    cfg.save(&st.data)?;
    Ok(Redirect::to("/settings"))
}

async fn delete_feed(State(st): State<AppState>, Path(index): Path<usize>) -> R<Redirect> {
    let mut cfg = Config::load(&st.data)?;
    cfg.feeds
        .get(index)
        .ok_or_else(|| anyhow::anyhow!("RSS 条目不存在"))?;
    cfg.feeds.remove(index);
    cfg.save(&st.data)?;
    Ok(Redirect::to("/settings"))
}

async fn settings(State(st): State<AppState>) -> R<Html<String>> {
    let cfg = Config::load_or_new(&st.data)?;
    // 按当前偏好排好的顺序；偏好里没有的排在最后
    let sorted = |list: &[String], all: &[&'static str]| -> Vec<&'static str> {
        let mut v: Vec<&'static str> = list
            .iter()
            .filter_map(|x| all.iter().find(|a| **a == x.as_str()).copied())
            .collect();
        let rest: Vec<&'static str> = all.iter().filter(|a| !v.contains(a)).copied().collect();
        v.extend(rest);
        v
    };
    let tags = |name: &str, items: Vec<&'static str>| {
        html! {
            div.prio data-sort="" {
                @for (i, l) in items.iter().enumerate() {
                    span.tag tabindex="0" title="拖动排序；也可以选中后按 ← → 移动" {
                        span.n { (i + 1) }
                        (l)
                        input type="hidden" name={(name) "_" (l)} value=(i + 1);
                    }
                }
            }
        }
    };
    let q = cfg.qb.clone();
    let secrets = Secrets::load(&st.data)?;
    let email = cfg.notify.email.as_ref();
    let qq = cfg.notify.qq.as_ref();
    let email_status = st.store.notice_channel_status("email")?;
    let qq_status = st.store.notice_channel_status("qq")?;
    let body = html! {
        h1 { "设置" }
        p.small.mute { "保存后下一轮扫描生效，不用重启。" }
        h2 { "RSS 订阅源" }
        div.card.pad {
            @if cfg.feeds.is_empty() { div.mute { "还没有 RSS 订阅源。" } }
            div.feed-list {
                @for (index, feed) in cfg.feeds.iter().enumerate() {
                    div.feed-item {
                        div.feed-info {
                            strong { (feed.name.as_deref().unwrap_or(&feed_description(feed, &st.store))) }
                            @if feed.name.is_some() { div.small.mute { (feed_description(feed, &st.store)) } }
                            div.feed-url { (crate::http::redact(&feed.url)) }
                        }
                        div.feed-actions {
                            a.btn href={"/settings/feed/" (index) "/edit"} { "编辑" }
                            form.inline method="post" action={"/settings/feed/" (index) "/delete"} onsubmit="return confirm('删除这条 RSS 订阅源？')" {
                                button type="submit" { "删除" }
                            }
                        }
                    }
                }
            }
        }
        h2 { "添加 RSS" }
        form.feed-form.card.pad method="post" action="/settings/feed" {
            label { "RSS 链接" input type="text" name="url" required placeholder="https://…"; }
            label { "备注名（可选）" input type="text" name="name" placeholder="例如：周日追番"; }
            label { "绑定 Bangumi 条目（其他站点可选）" input type="text" name="subject" placeholder="ID 或 bgm.tv/subject/ID"; }
            div.tiny.mute { "Mikan「我的番组」直接贴链接；其他站点可指定 Bangumi 条目。也支持旧写法：链接后空一格接条目链接。" }
            div { button.primary { "添加订阅源" } }
        }
        form method="post" action="/settings" {
            h2 { "媒体库" }
            div.card.pad { div.set {
                label { "媒体库目录" }
                div {
                    input type="text" name="library_root" value=(cfg.library_root) style="width:100%";
                    div.tiny.mute { "番之理看到的本地路径，用于扫描和检查库里已有的文件。" }
                }
            } }

            h2 { "版本偏好" }
            div.card.pad { div.set {
                label { "语言" }
                div {
                    (tags("lang", sorted(&cfg.prefs.lang_order, &LANGS)))
                    div.tiny.mute style="margin-top:6px" { "同一集有多个版本时按这里挑。拖动标签排序，越靠前越优先。" }
                }
                label { "字幕形式" }
                (tags("form", sorted(&cfg.prefs.sub_form_order, &FORMS)))
                label { "封装格式" }
                (tags("container", sorted(&cfg.prefs.container_order, &CONTAINERS)))
                label { "最低分辨率" }
                div { select name="min_resolution" { @for r in [480u32, 720, 1080, 2160] { option value=(r) selected[cfg.prefs.min_resolution == r] { (r) "p" } } } }
                label { "其他" }
                div {
                    label.check { input type="checkbox" name="prefer_10bit" checked[cfg.prefs.prefer_10bit]; "优先 10bit" }
                    label.check { input type="checkbox" name="skip_preview" checked[cfg.prefs.skip_preview]; "跳过先行版" }
                }
            } }

            h2 { "qBittorrent" }
            div.card.pad { div.set {
                label { "地址" }
                div {
                    input type="text" name="qb_url" value=(q.as_ref().map(|q| q.url.clone()).unwrap_or_default()) placeholder="http://127.0.0.1:8080" style="width:100%";
                    div.tiny.mute { "留空 = 模拟推送：只算改名方案，不碰 qB。" }
                }
                label for="qb_library_root" { "qB 里的媒体库路径" }
                div {
                    input type="text" id="qb_library_root" name="qb_library_root" value=(q.as_ref().and_then(|q| q.library_root.as_deref()).unwrap_or_default()) style="width:100%";
                    div.tiny.mute { "qB 和番之理挂载的路径不同时才填。" }
                }
                label { "账号" }
                div {
                    input type="text" name="qb_username" value=(q.as_ref().and_then(|q| q.username.clone()).unwrap_or_default());
                    div.tiny.mute { "留空时依赖 qB 的 IP 白名单免认证（推荐，不会产生登录记录）。" }
                }
                label { "密码文件" }
                div {
                    input type="text" name="qb_password_file" value=(q.as_ref().and_then(|q| q.password_file.clone()).unwrap_or_default()) style="width:100%";
                    div.tiny.mute { "文件须在番之理数据目录内；相对路径从数据目录起算。" }
                }
            } }
            div style="margin-top:20px" { button.primary { "保存设置" } }
        }
        h2 { "访问密码" }
        div.card.pad {
            p.small.mute {
                @if secrets.access_password.is_some() { "已设置。网页和 API 均需此密码，用户名随意。" }
                @else { "未设置。默认只允许内网访问；使用反代时务必设置密码。" }
            }
            form method="post" action="/settings/access" {
                label for="access_password" { "新访问密码" }
                input type="password" id="access_password" name="password" autocomplete="new-password" required;
                button.primary type="submit" name="action" value="set" {
                    @if secrets.access_password.is_some() { "修改密码" } @else { "设置密码" }
                }
            }
            @if secrets.access_password.is_some() {
                form method="post" action="/settings/access" {
                    button type="submit" name="action" value="clear" { "清除密码" }
                }
            }
        }
        h2 { "通知 · 邮件" }
        div.card.pad {
            form.feed-form method="post" action="/settings/notify/email" {
                div.set {
                    label { "SMTP 服务器" }
                    div { input type="text" name="server" value=(email.map(|e| e.server.as_str()).unwrap_or("")) placeholder="smtp.example.com" style="width:100%"; }
                    label { "端口 / 加密" }
                    div.row {
                        input type="number" min="1" max="65535" name="port" value=(email.map(|e| e.port).unwrap_or(465));
                        select name="encryption" {
                            option value="ssl" selected[email.is_none_or(|e| e.encryption == "ssl")] { "SSL" }
                            option value="starttls" selected[email.is_some_and(|e| e.encryption == "starttls")] { "STARTTLS" }
                        }
                    }
                    label { "SMTP 用户名" }
                    div { input type="text" name="username" value=(email.map(|e| e.username.as_str()).unwrap_or("")) style="width:100%"; }
                    label { "SMTP 密码" }
                    div { input type="password" name="password" autocomplete="new-password" placeholder=(if secrets.smtp_password.is_some() { "已设置 · 留空不修改" } else { "未设置" }) style="width:100%"; }
                    label { "发件人" }
                    div { input type="email" name="from" value=(email.map(|e| e.from.as_str()).unwrap_or("")) style="width:100%"; }
                    label { "收件人" }
                    div { input type="email" name="to" value=(email.map(|e| e.to.as_str()).unwrap_or("")) style="width:100%"; }
                }
                div.small.mute { "服务器留空即关闭邮件通知；密码独立存于 600 权限文件。" }
                div.row { button.primary type="submit" { "保存邮件通知" } }
            }
            form method="post" action="/settings/notify/email/test" style="margin-top:10px" {
                button type="submit" disabled[email.is_none()] { "发送测试邮件" }
            }
            @if let Some((at, result)) = &email_status {
                div.small class=(if result == "发送成功" { "ok" } else { "bad" }) { "上次发送 " (fmt_ts(*at)) " · " (result) }
            }
        }
        h2 { "通知 · QQ 官方机器人" }
        div.card.pad {
            form.feed-form method="post" action="/settings/notify/qq" {
                div.set {
                    label { "AppID" }
                    div { input type="text" name="app_id" value=(qq.map(|q| q.app_id.as_str()).unwrap_or("")) style="width:100%"; }
                    label { "AppSecret" }
                    div { input type="password" name="app_secret" autocomplete="new-password" placeholder=(if secrets.qq_app_secret.is_some() { "已设置 · 留空不修改" } else { "未设置" }) style="width:100%"; }
                    label { "接收人 user_openid" }
                    div { input type="text" name="openid" value=(qq.map(|q| q.user_openid.as_str()).unwrap_or("")) style="width:100%"; }
                }
                div.small.mute { "AppID 留空即关闭 QQ 通知；平台拒绝主动发送时，原因显示在下方。" }
                div.row { button.primary type="submit" { "保存 QQ 通知" } }
            }
            form method="post" action="/settings/notify/qq/test" style="margin-top:10px" {
                button type="submit" disabled[qq.is_none()] { "发送测试 QQ 消息" }
            }
            @if let Some((at, result)) = &qq_status {
                div.small class=(if result == "发送成功" { "ok" } else { "bad" }) { "上次发送 " (fmt_ts(*at)) " · " (result) }
            }
        }
        div.app-ver {
            a.link href=(crate::update::REPO_URL) target="_blank" rel="noopener noreferrer" { "番之理 v" (env!("CARGO_PKG_VERSION")) }
            @if let Some(v) = crate::update::newer_available() {
                " · " a.link href=(crate::update::release_url(&v)) target="_blank" rel="noopener noreferrer" { "有新版本 v" (v) }
            }
        }
    };
    Ok(layout("设置", "settings", st.store.problem_count()?, body))
}

async fn save_email(
    State(st): State<AppState>,
    Form(f): Form<HashMap<String, String>>,
) -> R<Redirect> {
    let val = |key: &str| f.get(key).map(|s| s.trim()).unwrap_or("");
    let mut cfg = Config::load_or_new(&st.data)?;
    let mut secrets = Secrets::load(&st.data)?;
    if !val("password").is_empty() {
        secrets.smtp_password = Some(val("password").to_owned());
    }
    cfg.notify.email = if val("server").is_empty() {
        None
    } else {
        web_check(
            !val("server").contains(['/', '@', '\n']),
            "SMTP 服务器只能填写主机名",
        )?;
        web_check(
            secrets.smtp_password.is_some() || val("username").is_empty(),
            "请填写 SMTP 密码",
        )?;
        web_check(
            matches!(val("encryption"), "ssl" | "starttls"),
            "请选择 SSL 或 STARTTLS",
        )?;
        val("from").parse::<lettre::message::Mailbox>()?;
        val("to").parse::<lettre::message::Mailbox>()?;
        Some(EmailConfig {
            server: val("server").into(),
            port: val("port")
                .parse()
                .map_err(|_| anyhow::anyhow!("SMTP 端口不正确"))?,
            encryption: val("encryption").into(),
            username: val("username").into(),
            from: val("from").into(),
            to: val("to").into(),
        })
    };
    secrets.save(&st.data)?;
    cfg.save(&st.data)?;
    Ok(Redirect::to("/settings"))
}

async fn save_qq(
    State(st): State<AppState>,
    Form(f): Form<HashMap<String, String>>,
) -> R<Redirect> {
    let val = |key: &str| f.get(key).map(|s| s.trim()).unwrap_or("");
    let mut cfg = Config::load_or_new(&st.data)?;
    let mut secrets = Secrets::load(&st.data)?;
    if !val("app_secret").is_empty() {
        secrets.qq_app_secret = Some(val("app_secret").to_owned());
    }
    cfg.notify.qq = if val("app_id").is_empty() {
        None
    } else {
        web_check(
            val("app_id").bytes().all(|c| c.is_ascii_digit()) && val("app_id").len() < 32,
            "AppID 应为数字",
        )?;
        web_check(
            !val("openid").is_empty()
                && val("openid").len() <= 128
                && val("openid")
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
            "user_openid 格式不正确",
        )?;
        web_check(secrets.qq_app_secret.is_some(), "请填写 AppSecret")?;
        Some(QqConfig {
            app_id: val("app_id").into(),
            user_openid: val("openid").into(),
        })
    };
    secrets.save(&st.data)?;
    cfg.save(&st.data)?;
    Ok(Redirect::to("/settings"))
}

async fn test_notice(State(st): State<AppState>, Path(channel): Path<String>) -> R<Redirect> {
    web_check(matches!(channel.as_str(), "email" | "qq"), "未知通知渠道")?;
    let _ = notify::test(&st.data, &st.store, &channel).await;
    Ok(Redirect::to("/settings"))
}

async fn save_access(
    State(st): State<AppState>,
    Form(mut fields): Form<HashMap<String, String>>,
) -> R<Redirect> {
    let password = match fields.remove("action").as_deref() {
        Some("set") => {
            let password = fields.remove("password").unwrap_or_default();
            crate::gate::validate_new_password(&password).map_err(WebError::bad_request)?;
            Some(crate::gate::hash_password(password).await?)
        }
        Some("clear") => None,
        _ => return Err(WebError::bad_request(anyhow::anyhow!("未知的访问密码操作"))),
    };
    // 先算哈希再读取当前 secrets，避免覆盖算哈希期间更新的通知凭据。
    let mut secrets = Secrets::load(&st.data)?;
    secrets.access_password = password;
    secrets.save(&st.data)?;
    Ok(Redirect::to("/settings"))
}

async fn save_settings(
    State(st): State<AppState>,
    Form(f): Form<HashMap<String, String>>,
) -> R<Redirect> {
    let get = |k: &str| f.get(k).map(|s| s.trim().to_string()).unwrap_or_default();
    let order = |prefix: &str, items: &[&str]| {
        let mut v: Vec<(u32, usize, String)> = items
            .iter()
            .enumerate()
            .filter_map(|(i, x)| {
                get(&format!("{prefix}{x}"))
                    .parse::<u32>()
                    .ok()
                    .map(|n| (n, i, x.to_string()))
            })
            .collect();
        v.sort();
        v.into_iter().map(|(_, _, x)| x).collect::<Vec<_>>()
    };
    let opt = |s: String| (!s.is_empty()).then_some(s);
    let mut cfg = Config::load_or_new(&st.data)?;
    cfg.library_root = opt(get("library_root")).unwrap_or_else(|| "/media/Animation".into());
    cfg.prefs = Prefs {
        min_resolution: get("min_resolution").parse().unwrap_or(1080),
        skip_preview: f.contains_key("skip_preview"),
        lang_order: order("lang_", &LANGS),
        sub_form_order: order("form_", &FORMS),
        container_order: order("container_", &CONTAINERS),
        prefer_10bit: f.contains_key("prefer_10bit"),
    };
    cfg.qb = opt(get("qb_url")).map(|url| QbConfig {
        url,
        username: opt(get("qb_username")),
        password_file: opt(get("qb_password_file")),
        library_root: opt(get("qb_library_root")),
    });
    if let Some(q) = &cfg.qb {
        q.validate_password_file(&st.data)
            .map_err(WebError::bad_request)?;
    }
    cfg.save(&st.data)?;
    Ok(Redirect::to("/settings"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn manual_confirm_archives_after_last_episode() {
        let dir = std::env::temp_dir().join(format!(
            "banri-manual-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Config::default().save(&dir).unwrap();
        let store = Arc::new(Store::open(std::path::Path::new(":memory:")).unwrap());
        store.touch_subscription(1, 1, Some(10), None).unwrap();
        store.claim(101, 10, 1).unwrap();
        store
            .cache_put(
                "bgm:subject:v2:10",
                r#"{"id":10,"name":"Example","platform":"TV","type":2}"#,
            )
            .unwrap();
        store.cache_put("bgm:relations:10", "[]").unwrap();
        store
            .cache_put(
                "bgm:episodes:10",
                r#"[{"id":101,"type":0,"sort":1},{"id":102,"type":0,"sort":2}]"#,
            )
            .unwrap();
        let st = AppState {
            data: dir.clone(),
            store: store.clone(),
            http: Arc::new(Http::new().unwrap()),
            kick: Arc::new(Notify::new()),
            interval_min: 15,
        };
        let form = [
            ("token".to_string(), "upload:test".to_string()),
            ("title".to_string(), "Example".to_string()),
            ("episode".to_string(), "102".to_string()),
        ]
        .into_iter()
        .collect();
        assert!(
            manual_confirm(State(st), Path(10), Form(form))
                .await
                .is_ok()
        );
        assert!(store.claimed(102).unwrap());
        assert!(store.subscriptions().unwrap()[0].archived);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn access_password_guards_real_routes_and_can_rotate_or_clear() {
        use axum::{
            body::{Body, to_bytes},
            extract::ConnectInfo,
            http::{Request, StatusCode},
        };
        use base64::{Engine, engine::general_purpose::STANDARD};
        use std::net::SocketAddr;
        use tower::ServiceExt;
        let dir = std::env::temp_dir().join(format!(
            "banri-access-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Config::default().save(&dir).unwrap();
        Secrets {
            smtp_password: Some("keep-smtp".into()),
            ..Secrets::default()
        }
        .save(&dir)
        .unwrap();
        let app = router(AppState {
            data: dir.clone(),
            store: Arc::new(Store::open(std::path::Path::new(":memory:")).unwrap()),
            http: Arc::new(Http::new().unwrap()),
            kick: Arc::new(Notify::new()),
            interval_min: 15,
        });
        let request = |peer: &str,
                       path: &str,
                       pass: Option<&str>,
                       form: Option<&str>,
                       origin: Option<&str>| {
            let mut b = Request::builder()
                .uri(path)
                .header("host", "banri.local")
                .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
            if let Some(pass) = pass {
                b = b.header(
                    "authorization",
                    format!("Basic {}", STANDARD.encode(format!("any-name:{pass}"))),
                );
            }
            if let Some(origin) = origin {
                b = b.header("origin", origin);
            }
            if form.is_some() {
                b = b
                    .method("POST")
                    .header("content-type", "application/x-www-form-urlencoded");
            }
            app.clone().oneshot(
                b.body(Body::from(form.unwrap_or_default().to_owned()))
                    .unwrap(),
            )
        };
        let lan = "100.64.1.2:1234";
        let public = "8.8.8.8:1234";
        assert_eq!(
            request(public, "/api/status", None, None, None)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(
                lan,
                "/settings/access",
                None,
                Some("action=set&password=first-secret"),
                Some("http://banri.local")
            )
            .await
            .unwrap()
            .status(),
            StatusCode::SEE_OTHER
        );
        let denied = request(public, "/api/status", None, None, None)
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        assert!(
            denied.headers()["www-authenticate"]
                .to_str()
                .unwrap()
                .starts_with("Basic")
        );
        assert_eq!(
            request(lan, "/api/status", Some("wrong"), None, None)
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let page = request(public, "/settings", Some("first-secret"), None, None)
            .await
            .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        assert_eq!(page.headers()["cache-control"], "no-store");
        let text = String::from_utf8(
            to_bytes(page.into_body(), 1_000_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            text.contains("已设置")
                && !text.contains("first-secret")
                && !text.contains("pbkdf2_sha256")
        );
        let stored = std::fs::read_to_string(dir.join("secrets.json")).unwrap();
        assert!(!stored.contains("first-secret") && stored.contains("pbkdf2_sha256"));
        assert_eq!(
            request(
                public,
                "/settings/access",
                Some("first-secret"),
                Some("action=clear"),
                Some("https://other.invalid")
            )
            .await
            .unwrap()
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(
                public,
                "/settings/access",
                Some("first-secret"),
                Some("action=set&password=second-secret"),
                None
            )
            .await
            .unwrap()
            .status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            request(public, "/api/status", Some("first-secret"), None, None)
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            request(
                public,
                "/settings/access",
                Some("second-secret"),
                Some("action=clear"),
                None
            )
            .await
            .unwrap()
            .status(),
            StatusCode::SEE_OTHER
        );
        let secrets = Secrets::load(&dir).unwrap();
        assert!(
            secrets.access_password.is_none()
                && secrets.smtp_password.as_deref() == Some("keep-smtp")
        );
        assert_eq!(
            request(public, "/api/status", Some("second-secret"), None, None)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(lan, "/api/status", None, None, None)
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        std::fs::write(dir.join("secrets.json"), "not JSON").unwrap();
        assert_eq!(
            request(lan, "/api/status", None, None, None)
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn qb_library_root_settings_round_trip_and_clear() {
        let dir = std::env::temp_dir().join(format!(
            "banri-qb-path-settings-{}-{}",
            std::process::id(),
            crate::store::now()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let st = AppState {
            data: dir.clone(),
            store: Arc::new(Store::open(std::path::Path::new(":memory:")).unwrap()),
            http: Arc::new(Http::new().unwrap()),
            kick: Arc::new(Notify::new()),
            interval_min: 15,
        };
        let form = |value: &str| {
            Form(HashMap::from([
                ("library_root".into(), "/local/Anime".into()),
                ("qb_url".into(), "http://qb.local".into()),
                ("qb_library_root".into(), value.into()),
            ]))
        };
        let saved = save_settings(State(st.clone()), form(" /downloads/Anime "))
            .await
            .unwrap();
        assert_eq!(
            saved.into_response().status(),
            axum::http::StatusCode::SEE_OTHER
        );
        let cfg = Config::load(&dir).unwrap();
        assert_eq!(cfg.library_root, "/local/Anime");
        assert_eq!(
            cfg.qb.unwrap().library_root.as_deref(),
            Some("/downloads/Anime")
        );
        let page = settings(State(st.clone())).await.unwrap().0;
        assert!(page.contains("qB 里的媒体库路径"));
        assert!(page.contains("value=\"/downloads/Anime\""));
        let rejected = save_settings(
            State(st.clone()),
            Form(HashMap::from([
                ("qb_url".into(), "http://qb.local".into()),
                ("qb_password_file".into(), "../not-a-password-file".into()),
            ])),
        )
        .await
        .unwrap_err();
        assert_eq!(
            rejected.into_response().status(),
            axum::http::StatusCode::BAD_REQUEST
        );
        assert!(
            Config::load(&dir)
                .unwrap()
                .qb
                .unwrap()
                .password_file
                .is_none()
        );
        // 旧版已经存在的不合规配置仍能打开网页，并作为一个问题出现。
        let mut legacy = Config::load(&dir).unwrap();
        legacy.qb.as_mut().unwrap().password_file = Some("../not-a-password-file".into());
        legacy.save(&dir).unwrap();
        let snapshot = status_snapshot(&dir, &st.store, st.interval_min).unwrap();
        assert!(
            snapshot["problems"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["kind"] == crate::config::QB_PASSWORD_ISSUE)
        );
        assert!(
            problems(State(st.clone()))
                .await
                .unwrap()
                .0
                .contains("qB 认证配置无效")
        );
        let cleared = save_settings(State(st), form("   ")).await.unwrap();
        assert_eq!(
            cleared.into_response().status(),
            axum::http::StatusCode::SEE_OTHER
        );
        assert!(
            Config::load(&dir)
                .unwrap()
                .qb
                .unwrap()
                .library_root
                .is_none()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn settings_keep_secrets_on_blank_and_never_echo_them() {
        let dir = std::env::temp_dir().join(format!(
            "banri-notify-settings-{}-{}",
            std::process::id(),
            crate::store::now()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let st = AppState {
            data: dir.clone(),
            store: Arc::new(Store::open(std::path::Path::new(":memory:")).unwrap()),
            http: Arc::new(Http::new().unwrap()),
            kick: Arc::new(Notify::new()),
            interval_min: 15,
        };
        let fields = HashMap::from([
            ("app_id".into(), "12345".into()),
            ("openid".into(), "fake_openid".into()),
            ("app_secret".into(), "test-private-key".into()),
        ]);
        let _ = save_qq(State(st.clone()), Form(fields)).await.unwrap();
        let second = HashMap::from([
            ("app_id".into(), "12345".into()),
            ("openid".into(), "fake_openid".into()),
            ("app_secret".into(), "".into()),
        ]);
        let _ = save_qq(State(st.clone()), Form(second)).await.unwrap();
        assert_eq!(
            Secrets::load(&dir).unwrap().qq_app_secret.as_deref(),
            Some("test-private-key")
        );
        assert!(
            !std::fs::read_to_string(dir.join("config.json"))
                .unwrap()
                .contains("test-private-key")
        );
        let page = settings(State(st)).await.unwrap().0;
        assert!(page.contains("已设置 · 留空不修改"));
        assert!(!page.contains("test-private-key"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn status_schema_recent_and_current_problems_are_token_free() {
        let dir = std::env::temp_dir().join(format!(
            "banri-status-{}-{}",
            std::process::id(),
            crate::store::now()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let url = "https://example.org/rss?token=private-secret";
        let mut cfg = Config::default();
        cfg.feeds.push(FeedEntry {
            url: url.into(),
            name: None,
            subject: None,
        });
        cfg.save(&dir).unwrap();
        let store = Arc::new(Store::open(std::path::Path::new(":memory:")).unwrap());
        store
            .cache_put(
                "bgm:subject:v2:123",
                r#"{"id":123,"name_cn":"中文番名","type":2}"#,
            )
            .unwrap();
        let record = |guid: &str, kind: &str, target: Option<&str>| {
            store
                .record(&crate::store::NewDecision {
                    guid,
                    source: "feed",
                    title: "中文番名 第 7 集",
                    torrent_url: None,
                    pub_date: None,
                    pub_raw: None,
                    mikan_bangumi_id: None,
                    subgroup_id: None,
                    bgm_subject_id: Some(123),
                    bgm_episode_id: None,
                    parsed: None,
                    kind,
                    reason: Some("待确认"),
                    target,
                })
                .unwrap()
        };
        record("one", "download", Some("/media/中文番名 S02E07.mkv"));
        let hold = record("two", "hold", None);
        store
            .rss_result(url, url, false, crate::store::now() - 7201)
            .unwrap();
        let st = AppState {
            data: dir.clone(),
            store: store.clone(),
            http: Arc::new(Http::new().unwrap()),
            kick: Arc::new(Notify::new()),
            interval_min: 15,
        };
        use crate::health::{self, Dependency};
        health::observe(&store, Dependency::Mikan, Ok(())).unwrap();
        let _: anyhow::Result<()> = health::observe(
            &store,
            Dependency::Bangumi,
            Err(crate::http::UpstreamStatus(reqwest::StatusCode::BAD_GATEWAY).into()),
        );
        let axum::Json(first) = api_status(State(st.clone())).await.unwrap();
        assert_eq!(first["version"], 1);
        assert_eq!(first["dependencies"][0]["state"], "ok");
        assert!(first["dependencies"][0]["last_success"].is_i64());
        assert_eq!(first["dependencies"][1]["state"], "failed");
        assert_eq!(first["dependencies"][1]["error"]["kind"], "network");
        assert_eq!(first["dependencies"][2]["state"], "not_configured");
        let page = home(State(st.clone())).await.unwrap().0;
        assert!(page.contains("上次真实请求成功"));
        assert!(page.contains("服务端返回 HTTP 502") && page.contains("HTTP(S)_PROXY"));
        assert_eq!(first["app_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(first["recent"][0]["series"], "中文番名");
        assert_eq!(first["recent"][0]["episode"], "S02E07");
        assert_eq!(first["recent"][0]["subject_id"], 123);
        assert_eq!(first["counts"]["problems"], 2);
        assert!(!first.to_string().contains("private-secret"));
        store.ignore(hold).unwrap();
        store
            .rss_result(url, url, true, crate::store::now())
            .unwrap();
        let axum::Json(second) = api_status(State(st)).await.unwrap();
        assert_eq!(second["counts"]["problems"], 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn feed_titles_from_cache_and_decoded_query() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        store
            .put_mikan_bangumi(4106, Some(123), Some("药屋 第三季"))
            .unwrap();
        store
            .put_mikan_episode(
                "hash",
                &crate::store::MikanEpisode {
                    bangumi_id: 4106,
                    subgroup_id: Some(382),
                    subgroup_name: Some("北宇治字幕组".into()),
                },
            )
            .unwrap();
        let feed = |url: &str, subject| FeedEntry {
            url: url.into(),
            name: None,
            subject,
        };
        assert_eq!(
            feed_description(
                &feed("https://mikanani.me/RSS/MyBangumi?token=fake", None),
                &store
            ),
            "Mikan · 我的番组（聚合 RSS）"
        );
        assert_eq!(
            feed_description(
                &feed(
                    "https://mikanani.me/RSS/Bangumi?bangumiId=4106&subgroupid=382",
                    None
                ),
                &store
            ),
            "Mikan · 药屋 第三季 · 北宇治字幕组"
        );
        assert_eq!(
            feed_description(
                &feed(
                    "https://nyaa.si/?page=rss&q=%E8%8D%AF%E5%B1%8B+%E7%AC%AC%E4%B8%89%E5%AD%A3",
                    Some(123)
                ),
                &store
            ),
            "nyaa.si · Bangumi #123 · 关键词：药屋 第三季"
        );
    }

    #[test]
    fn feed_form_keeps_legacy_subject_and_rejects_bad_binding() {
        let mut f = HashMap::from([
            (
                "url".into(),
                "https://nyaa.si/?page=rss&q=x https://bgm.tv/subject/123".into(),
            ),
            ("name".into(), "测试".into()),
        ]);
        let entry = feed_from_form(&f).unwrap();
        assert_eq!(entry.url, "https://nyaa.si/?page=rss&q=x");
        assert_eq!(entry.subject, Some(123));
        assert_eq!(entry.name.as_deref(), Some("测试"));
        f.insert("subject".into(), "invalid".into());
        assert!(feed_from_form(&f).is_err());
    }

    fn ep(id: u32, kind: u8, sort: f64, days_ago: i64) -> Episode {
        let d = chrono::Local::now().date_naive() - chrono::Days::new(days_ago.max(0) as u64)
            + chrono::Days::new((-days_ago).max(0) as u64);
        Episode {
            id,
            kind,
            sort,
            ep: Some(sort),
            airdate: d.to_string(),
            name: String::new(),
            name_cn: String::new(),
        }
    }

    fn claim(id: u32) -> ClaimRow {
        ClaimRow {
            episode_id: id,
            target: None,
            push_mode: Some("dry".into()),
            pushed: true,
            push_error: None,
        }
    }

    fn states(eps: &[Episode], claims: &[ClaimRow]) -> String {
        let main: Vec<&Episode> = eps.iter().filter(|e| e.kind == 0).collect();
        let p = Progress::new(main.iter().copied(), claims);
        eps.iter()
            .map(|e| match ep_state(e, &p) {
                EpState::Done(_) => 'D',
                EpState::Missing => 'M',
                EpState::Waiting => 'W',
                EpState::Future => 'F',
                EpState::SpNotGot => 'S',
                _ => '?',
            })
            .collect()
    }

    #[test]
    fn gap_is_missing_tail_is_waiting() {
        // 1–7 已播，8 未播；有 1 2 3 5 6 → 4 缺，7 等更新
        let eps: Vec<Episode> = (1..=8)
            .map(|i| ep(i, 0, i as f64, (8 - i as i64) * 7 - 7))
            .collect();
        let claims: Vec<ClaimRow> = [1, 2, 3, 5, 6].into_iter().map(claim).collect();
        assert_eq!(states(&eps, &claims), "DDDMDDWF");
    }

    #[test]
    fn tail_becomes_missing_after_season_over() {
        // 整季 3 集，最后一集一个月前就播完了，第 3 集一直没出 → 算缺
        let eps: Vec<Episode> = (1..=3)
            .map(|i| ep(i, 0, i as f64, 50 - i as i64 * 7))
            .collect();
        let claims: Vec<ClaimRow> = [1, 2].into_iter().map(claim).collect();
        assert_eq!(states(&eps, &claims), "DDM");
    }

    fn stalled(eps: &[Episode], claims: &[ClaimRow]) -> Option<f64> {
        let main: Vec<&Episode> = eps.iter().filter(|e| e.kind == 0).collect();
        Progress::new(main.iter().copied(), claims)
            .stalled
            .map(|(n, _)| n)
    }

    #[test]
    fn stalled_group() {
        // 每周一集，第 1–8 集都播了（第 8 集 3 天前），只有 1 2：第 3 集 45 天前就播了 → 疑似停更
        let eps: Vec<Episode> = (1..=12)
            .map(|i| ep(i, 0, i as f64, 3 + (8 - i as i64) * 7))
            .collect();
        assert_eq!(stalled(&eps, &[claim(1), claim(2)]), Some(3.0));
        // 下到第 7 集，第 8 集才播 3 天 → 只是慢
        let got: Vec<ClaimRow> = (1..=7).map(claim).collect();
        assert_eq!(stalled(&eps, &got), None);
        // 下到第 6 集，第 7 集播了 10 天 → 还在宽限内
        let got: Vec<ClaimRow> = (1..=6).map(claim).collect();
        assert_eq!(stalled(&eps, &got), None);
    }

    #[test]
    fn sp_never_missing() {
        let mut eps: Vec<Episode> = (1..=3)
            .map(|i| ep(i, 0, i as f64, 50 - i as i64 * 7))
            .collect();
        eps.push(ep(99, 1, 1.0, 40));
        let claims: Vec<ClaimRow> = [1, 2, 3].into_iter().map(claim).collect();
        assert_eq!(states(&eps, &claims), "DDDS");
    }

    #[tokio::test]
    async fn one_card_per_season_even_with_two_subgroups() {
        let dir = std::env::temp_dir().join(format!(
            "banri-group-cards-{}-{}",
            std::process::id(),
            crate::store::now()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let st = AppState {
            data: dir.clone(),
            store: Arc::new(Store::open(std::path::Path::new(":memory:")).unwrap()),
            http: Arc::new(Http::new().unwrap()),
            kick: Arc::new(Notify::new()),
            interval_min: 15,
        };
        st.store
            .touch_subscription(4056, 615, Some(123), None)
            .unwrap();
        st.store
            .touch_subscription(4056, 370, Some(123), None)
            .unwrap();
        st.store
            .touch_subscription(4062, 370, Some(456), None)
            .unwrap();
        let page = home(State(st.clone())).await.unwrap().0;
        assert_eq!(page.matches(r#"class="card sub""#).count(), 2);
        assert!(page.contains("字幕组 #"));
        assert!(page.contains(" · 字幕组 #"), "两个字幕组写在同一张卡片上");
        assert!(page.contains(r#"action="/season/123/state""#));
        let status = status_snapshot(&dir, &st.store, 15).unwrap();
        assert_eq!(status["counts"]["active"], 2);

        // 归档、恢复都是整季一起
        let archive = HashMap::from([("archived".to_string(), "1".to_string())]);
        subject_state(State(st.clone()), Path(123), Form(archive))
            .await
            .unwrap();
        let rows = st.store.subscriptions().unwrap();
        assert!(
            rows.iter()
                .filter(|r| r.subject_id == Some(123))
                .all(|r| r.archived)
        );
        assert!(st.store.subject_archived(123).unwrap());
        let page = home(State(st.clone())).await.unwrap().0;
        assert!(page.contains("已归档（1）"));
        let restore = HashMap::from([("archived".to_string(), "0".to_string())]);
        subject_state(State(st.clone()), Path(123), Form(restore))
            .await
            .unwrap();
        assert!(!st.store.subject_archived(123).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
