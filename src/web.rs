//! 本地 WebUI。
//!
//! 前端是 `src/web/index.html` 单文件（内联 CSS/JS，经 `include_str!` 编进二进制），
//! 不需要 Node / npm / CDN，离线也能用。
//!
//! 后端是同步 tiny_http：每个请求一个线程，下载任务交给一个串行 worker，
//! 与 CLI / TUI 共用 [`crate::flow`] 的取流回退与整曲校验。
//!
//! 安全默认值：
//!   - 默认只监听 127.0.0.1；
//!   - POST 必须是 application/json，并校验 Origin/Host 同源；
//!   - 只允许读取任务自己记录的文件，不接受客户端传路径；
//!   - 登录通过固定参数的子进程执行，不拼接 shell。

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::api::{QqClient, Quality, Song};
use crate::auth::{Auth, SessionStatus};
use crate::flow::{self, FlowEvent, Level};
use crate::login::{self, LoginKind};
use crate::netease::{self, Client as NeteaseClient, NeteaseAuth, Song as NeteaseSong};
use crate::util;

const INDEX_HTML: &str = include_str!("web/index.html");
const FAVICON_SVG: &str = include_str!("web/favicon.svg");
const MAX_BODY: usize = 1024 * 1024;
const MAX_BATCH: usize = 50;

pub struct Options {
    pub port: u16,
    pub bind: String,
    pub out: PathBuf,
    pub quality: Quality,
    pub open: bool,
    pub bridge: Option<String>,
    pub mirror: String,
    pub source: String,
    pub verify: bool,
    pub metadata: bool,
    pub lyrics: bool,
    pub proxy: Option<String>,
    pub insecure: bool,
    pub anon: bool,
    pub cookie: Option<String>,
    pub cookie_file: Option<PathBuf>,
    pub netease_cookie: Option<String>,
    pub netease_cookie_file: Option<PathBuf>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum WebLoginKind {
    Qq,
    Wx,
    QqMusic,
    Netease,
}

impl WebLoginKind {
    fn slug(self) -> &'static str {
        match self {
            WebLoginKind::Qq => "qq",
            WebLoginKind::Wx => "wx",
            WebLoginKind::QqMusic => "qqmusic",
            WebLoginKind::Netease => "netease",
        }
    }

    fn clear_qr(self) {
        match self {
            WebLoginKind::Qq => login::clear_qr(LoginKind::Qq),
            WebLoginKind::Wx => login::clear_qr(LoginKind::Wx),
            WebLoginKind::QqMusic => login::clear_qr(LoginKind::QqMusic),
            WebLoginKind::Netease => netease::login::clear_qr(),
        }
    }

    fn qr_image(self) -> Option<(Vec<u8>, &'static str, u128)> {
        match self {
            WebLoginKind::Qq => login::qr_image(LoginKind::Qq),
            WebLoginKind::Wx => login::qr_image(LoginKind::Wx),
            WebLoginKind::QqMusic => login::qr_image(LoginKind::QqMusic),
            WebLoginKind::Netease => netease::login::qr_image(),
        }
    }

    fn is_netease(self) -> bool {
        matches!(self, WebLoginKind::Netease)
    }
}

#[derive(Clone, Debug, Default)]
struct CachedQqVerify {
    status: String,
    nick: String,
    vip_type: i64,
    vip_label: String,
    #[allow(dead_code)]
    uin: String,
    code: Option<i64>,
    message: String,
}

#[derive(Clone, Debug, Default)]
struct CachedNeteaseVerify {
    status: String,
    uid: u64,
    nickname: String,
    vip_type: i64,
    vip_label: String,
    message: String,
}

#[derive(Clone, Debug, Default)]
struct VerifyCache {
    qq: Option<CachedQqVerify>,
    netease: Option<CachedNeteaseVerify>,
}

// ==================== 任务模型 ====================

#[derive(Clone)]
struct RuntimeConfig {
    out: PathBuf,
    quality: Quality,
    mirror: String,
    source: String,
    verify: bool,
    metadata: bool,
    lyrics: bool,
    bridge: Option<String>,
}

struct JobSpec {
    platform: String,
    mid: String,
    album_mid: String,
    cover_url: Option<String>,
    quality: Quality,
    preview: bool,
    no_preview: bool,
    mirror: String,
    verify: bool,
    metadata: bool,
    lyrics: bool,
    bridge: Option<String>,
    out: PathBuf,
}

struct JobState {
    platform: String,
    name: String,
    artist: String,
    album_mid: String,
    cover_url: Option<String>,
    status: &'static str,
    stage: String,
    quality: Quality,
    preview: bool,
    source: String,
    path: Option<PathBuf>,
    url: Option<String>,
    downloaded: u64,
    total: u64,
    speed: f64,
    messages: Vec<String>,
    error: Option<String>,
    verified: Option<f64>,
    metadata_written: bool,
    lyric_path: Option<PathBuf>,
    lyric_lines: usize,
    created: Instant,
    finished: Option<Instant>,
}

struct Job {
    id: u64,
    spec: JobSpec,
    state: Mutex<JobState>,
    cancel: Arc<AtomicBool>,
}

struct State {
    options: Arc<Options>,
    config: Mutex<RuntimeConfig>,
    jobs: Mutex<HashMap<u64, Arc<Job>>>,
    next_id: AtomicU64,
    queue: Mutex<Sender<u64>>,
    login: Arc<Mutex<LoginState>>,
    cover_cache: Mutex<HashMap<String, (Vec<u8>, &'static str)>>,
    verify_cache: Arc<Mutex<VerifyCache>>,
}

#[derive(Default)]
struct LoginState {
    kind: Option<WebLoginKind>,
    running: bool,
    canceled: bool,
    success: bool,
    error: Option<String>,
    lines: Vec<String>,
    pid: Option<u32>,
}

// ==================== 启动 ====================

pub fn serve(options: Options) -> Result<()> {
    let addr = if options.bind.contains(':') && !options.bind.starts_with('[') {
        format!("[{}]:{}", options.bind, options.port)
    } else {
        format!("{}:{}", options.bind, options.port)
    };
    let server = Server::http(&addr).map_err(|e| anyhow::anyhow!("监听 {addr} 失败: {e}"))?;

    let (tx, rx) = mpsc::channel::<u64>();
    let normalized_source = normalize_platform(&options.source).to_string();
    let runtime = RuntimeConfig {
        out: options.out.clone(),
        quality: options.quality,
        mirror: options.mirror.clone(),
        source: normalized_source,
        verify: options.verify,
        metadata: options.metadata,
        lyrics: options.lyrics,
        bridge: options.bridge.clone(),
    };
    let state = Arc::new(State {
        options: Arc::new(options),
        config: Mutex::new(runtime),
        jobs: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
        queue: Mutex::new(tx),
        login: Arc::new(Mutex::new(LoginState::default())),
        cover_cache: Mutex::new(HashMap::new()),
        verify_cache: Arc::new(Mutex::new(VerifyCache::default())),
    });
    spawn_worker(state.clone(), rx);

    print_startup(&state);

    if state.options.open {
        let url = browser_url(&state.options.bind, state.options.port);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(350));
            let _ = util::open_path(Path::new(&url));
        });
    }

    loop {
        match server.recv_timeout(Duration::from_millis(500)) {
            Ok(Some(request)) => {
                let state = state.clone();
                thread::spawn(move || handle(state, request));
            }
            Ok(None) => {}
            // accept 的瞬时错误（如 EMFILE）不应让 WebUI 静默退出。
            Err(e) => {
                eprintln!("WebUI accept 错误: {e}");
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn browser_url(bind: &str, port: u16) -> String {
    let host = match bind {
        "0.0.0.0" => "127.0.0.1".to_string(),
        "::" | "[::]" => "[::1]".to_string(),
        b if b.contains(':') && !b.starts_with('[') => format!("[{b}]"),
        b => b.to_string(),
    };
    format!("http://{host}:{port}/")
}

fn print_startup(state: &State) {
    let o = &state.options;
    println!("WebUI 已启动: {}", browser_url(&o.bind, o.port));
    if o.bind == "0.0.0.0" || o.bind == "::" || o.bind == "[::]" {
        println!(
            "监听: {}（本机可用上面的地址，局域网用 http://<本机IP>:{}/）",
            o.bind, o.port
        );
        println!(
            "{}",
            crate::ui::warn(
                "注意: 任何能访问该端口的人都能使用当前登录态搜索/下载，请只在可信网络使用。"
            )
        );
    }
    println!("  {} {}", crate::ui::label("下载目录"), o.out.display());
    println!("  {} {}", crate::ui::label("默认音质"), o.quality.label());
    println!("  {} {}", crate::ui::label("匿名镜像"), o.mirror);
    println!(
        "  {} {} / {}",
        crate::ui::label("附加下载"),
        if o.metadata { "元数据写入" } else { "跳过元数据" },
        if o.lyrics { "逐行歌词 (.lrc)" } else { "跳过歌词" }
    );
    if let Some(bridge) = &o.bridge {
        println!("  {} {}", crate::ui::label("票据桥"), bridge);
    }
    match load_auth(o) {
        Ok(auth) if auth.logged_in => println!(
            "  {} {}",
            crate::ui::label("登录态"),
            crate::ui::ok(&format!(
                "已登录（uin={}, 来源: {}）",
                util::mask(&auth.uin),
                auth.source
            ))
        ),
        Ok(_) => println!(
            "  {} {}",
            crate::ui::label("登录态"),
            crate::ui::warn("匿名（VIP 曲目自动尝试匿名镜像）")
        ),
        Err(e) => println!(
            "  {} {}",
            crate::ui::label("登录态"),
            crate::ui::err(&format!("{e:#}"))
        ),
    }
    println!(
        "  {}",
        crate::ui::dim("前端为内嵌单文件，无 CDN / 无构建依赖；在该页面可直接扫码登录。")
    );
    println!("  {}", crate::ui::dim("按 Ctrl+C 停止服务。"));
}

fn normalize_platform(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "netease" | "163" | "wy" | "wangyi" | "ncm" => "netease",
        _ => "qq",
    }
}

fn qq_vip_label(vip_type: i64) -> &'static str {
    match vip_type {
        2 => "豪华绿钻",
        1 => "绿钻",
        0 => "非会员",
        _ => "会员",
    }
}

fn load_auth(options: &Options) -> Result<Auth> {
    if options.anon {
        Ok(Auth::anonymous())
    } else {
        Auth::load(options.cookie.as_deref(), options.cookie_file.as_deref())
    }
}

fn load_netease_auth(options: &Options) -> Result<NeteaseAuth> {
    if options.anon {
        Ok(NeteaseAuth::anonymous())
    } else {
        NeteaseAuth::load(
            options.netease_cookie.as_deref(),
            options.netease_cookie_file.as_deref(),
        )
    }
}

// ==================== 下载 worker ====================

fn spawn_worker(state: Arc<State>, rx: Receiver<u64>) {
    thread::spawn(move || {
        while let Ok(id) = rx.recv() {
            let job = state
                .jobs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&id)
                .cloned();
            if let Some(job) = job {
                let for_panic = job.clone();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_job(&state, &job)
                }));
                if result.is_err() {
                    finish_job(
                        &for_panic,
                        "failed",
                        "下载线程异常",
                        Some("下载线程异常退出（详见 qqmusic-dl web 服务端输出）".to_string()),
                    );
                }
            }
        }
    });
}

fn run_job(state: &State, job: &Arc<Job>) {
    if job.cancel.load(Ordering::Relaxed) {
        finish_job(job, "cancelled", "已取消（.part 保留，可续传）", None);
        return;
    }
    {
        let mut st = job.state.lock().unwrap_or_else(|e| e.into_inner());
        st.status = "resolving";
        st.stage = "读取登录态…".to_string();
    }

    let outcome = (|| -> Result<flow::Outcome> {
        let mut meter = flow::SpeedMeter::new();
        let mut on_event = |event: FlowEvent| {
            let mut st = job.state.lock().unwrap_or_else(|e| e.into_inner());
            match event {
                FlowEvent::Message { level, text } => {
                    st.stage = text.clone();
                    push_message(&mut st, text, level);
                }
                FlowEvent::Resolved {
                    quality,
                    source,
                    preview,
                    degraded,
                    expected_size,
                    ..
                } => {
                    st.quality = quality;
                    st.preview = preview;
                    st.source = source;
                    if st.total == 0 && expected_size > 0 {
                        st.total = expected_size;
                    }
                    st.stage = if degraded && !preview {
                        "已降级，准备下载…".to_string()
                    } else {
                        "准备下载…".to_string()
                    };
                }
                FlowEvent::Target { path, url } => {
                    st.path = Some(path);
                    st.url = Some(url);
                }
                FlowEvent::Progress { downloaded, total } => {
                    st.status = "downloading";
                    st.downloaded = downloaded;
                    if total > 0 {
                        st.total = total;
                    }
                    st.speed = meter.update(downloaded);
                    st.stage = "下载中…".to_string();
                }
                FlowEvent::Saved { bytes, .. } => {
                    st.status = "verifying";
                    st.downloaded = bytes;
                    if st.total == 0 {
                        st.total = bytes;
                    }
                    st.speed = 0.0;
                    st.stage = "下载完成，校验与处理元数据…".to_string();
                }
                FlowEvent::Verified { actual, .. } => {
                    st.verified = Some(actual);
                    st.stage = "时长校验通过".to_string();
                }
                FlowEvent::MetadataWritten { cover, lyrics } => {
                    st.metadata_written = true;
                    let mut extras = Vec::new();
                    if cover {
                        extras.push("封面");
                    }
                    if lyrics {
                        extras.push("内嵌歌词");
                    }
                    let msg = if extras.is_empty() {
                        "已写入歌曲元数据".to_string()
                    } else {
                        format!("已写入歌曲元数据（含{}）", extras.join("、"))
                    };
                    st.stage = msg.clone();
                    push_message(&mut st, msg, Level::Info);
                }
                FlowEvent::LyricsSaved { path, lines } => {
                    let msg = format!("已保存逐行歌词: {}（{lines} 行）", path.display());
                    st.lyric_path = Some(path);
                    st.lyric_lines = lines;
                    st.stage = msg.clone();
                    push_message(&mut st, msg, Level::Info);
                }
            }
        };

        if job.spec.platform == "netease" {
            let song_id = netease::parse_song_id(&job.spec.mid)
                .ok_or_else(|| anyhow::anyhow!("非法网易云歌曲 ID: {}", job.spec.mid))?;
            let auth = load_netease_auth(&state.options)?;
            let client = NeteaseClient::new(auth, state.options.proxy.as_deref(), state.options.insecure)?;
            let song = client.detail(song_id)?;
            {
                let mut st = job.state.lock().unwrap_or_else(|e| e.into_inner());
                st.name = song.name.clone();
                st.artist = song.artist_str();
                if let Some(cover) = song.cover_url_sized(300) {
                    st.cover_url = Some(cover);
                }
                st.stage = "解析网易云下载地址…".to_string();
            }
            let request = netease::flow::Request {
                quality: job.spec.quality,
                out: job.spec.out.clone(),
                dry_run: false,
                verify: job.spec.verify,
                metadata: job.spec.metadata,
                lyrics: job.spec.lyrics,
                cancel: Some(job.cancel.clone()),
            };
            netease::flow::execute(&client, &song, &request, &mut on_event)
        } else {
            let auth = load_auth(&state.options)?;
            let client = QqClient::new(auth, state.options.proxy.as_deref(), state.options.insecure)?;
            let song = client.detail(&job.spec.mid)?;
            {
                let mut st = job.state.lock().unwrap_or_else(|e| e.into_inner());
                st.name = song.name.clone();
                st.artist = song.artist_str();
                if !song.album_mid.is_empty() {
                    st.album_mid = song.album_mid.clone();
                }
                st.stage = "解析下载地址…".to_string();
            }
            let request = flow::Request {
                quality: job.spec.quality,
                out: job.spec.out.clone(),
                dry_run: false,
                preview_only: job.spec.preview,
                no_preview: job.spec.no_preview,
                mirror: job.spec.mirror.clone(),
                bridge: job.spec.bridge.clone(),
                verify: job.spec.verify,
                metadata: job.spec.metadata,
                lyrics: job.spec.lyrics,
                cancel: Some(job.cancel.clone()),
            };
            flow::execute(&client, &song, &request, &mut on_event)
        }
    })();

    match outcome {
        Ok(flow::Outcome::Downloaded {
            path,
            bytes,
            quality,
            source,
            preview,
            verified,
            metadata_written,
            lyric_path,
        }) => {
            let mut st = job.state.lock().unwrap_or_else(|e| e.into_inner());
            st.status = "done";
            st.stage = "完成".to_string();
            st.path = Some(path);
            st.downloaded = bytes;
            if st.total == 0 {
                st.total = bytes;
            }
            st.quality = quality;
            st.source = source;
            st.preview = preview;
            st.verified = verified;
            if metadata_written {
                st.metadata_written = true;
            }
            if lyric_path.is_some() {
                st.lyric_path = lyric_path;
            }
            st.speed = 0.0;
            st.finished = Some(Instant::now());
        }
        Ok(flow::Outcome::DryRun { .. }) => {
            finish_job(job, "done", "完成（dry-run）", None);
        }
        Err(e) => {
            if e.downcast_ref::<crate::download::Cancelled>().is_some() {
                finish_job(job, "cancelled", "已取消（.part 保留，可续传）", None);
            } else {
                let mut st = job.state.lock().unwrap_or_else(|e| e.into_inner());
                st.status = "failed";
                st.stage = "失败".to_string();
                st.speed = 0.0;
                st.error = Some(format!("{e:#}"));
                push_message(&mut st, format!("{e:#}"), Level::Warn);
                st.finished = Some(Instant::now());
            }
        }
    }
}

fn finish_job(job: &Arc<Job>, status: &'static str, stage: &str, error: Option<String>) {
    let mut st = job.state.lock().unwrap_or_else(|e| e.into_inner());
    st.status = status;
    st.stage = stage.to_string();
    st.speed = 0.0;
    if let Some(error) = error {
        st.error = Some(error);
    }
    st.finished = Some(Instant::now());
}

fn push_message(st: &mut JobState, text: String, _level: Level) {
    if text.trim().is_empty() {
        return;
    }
    if st.messages.last() == Some(&text) {
        return;
    }
    st.messages.push(text);
    if st.messages.len() > 40 {
        st.messages.remove(0);
    }
}

// ==================== HTTP 路由 ====================

fn handle(state: Arc<State>, mut request: Request) {
    if !host_allowed_request(&request) {
        respond_error(
            request,
            403,
            "Host 校验失败：请用 http://127.0.0.1 或 IP 访问，不要用自定义域名",
        );
        return;
    }
    let method = request.method().clone();
    let (path, query_text) = {
        let (path, query) = split_target(request.url());
        (path.to_string(), query.to_string())
    };
    let query = util::parse_query(&query_text);

    // 预检请求不提供 CORS 允许头：本服务只接受同源页面。
    if method == Method::Options {
        let _ = request.respond(Response::empty(StatusCode(204)));
        return;
    }

    match (method, path.as_str()) {
        // path 的所有权在本函数内，避免与 read_json(&mut request) 的借用冲突。
        (Method::Get | Method::Head, "/") => {
            respond_bytes(
                request,
                200,
                "text/html; charset=utf-8",
                INDEX_HTML.as_bytes().to_vec(),
                vec![
                    header("Cache-Control", "no-store"),
                    header("X-Content-Type-Options", "nosniff"),
                    header("X-Frame-Options", "DENY"),
                    header("Referrer-Policy", "no-referrer"),
                    header(
                        "Content-Security-Policy",
                        "default-src 'self'; img-src 'self' data: https: http:; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; connect-src 'self'; media-src 'self' http: https:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
                    ),
                ],
            );
        }
        (Method::Get | Method::Head, "/favicon.svg") => {
            respond_bytes(
                request,
                200,
                "image/svg+xml",
                FAVICON_SVG.as_bytes().to_vec(),
                vec![header("Cache-Control", "public, max-age=86400")],
            );
        }
        (Method::Get, "/api/health") => {
            let value = health_json(&state);
            respond_json(request, 200, value);
        }
        (Method::Get, "/api/config") => {
            respond_json(request, 200, config_json(&state));
        }
        (Method::Post, "/api/config") => {
            let body = match read_json(&mut request) {
                Ok(body) => body,
                Err(e) => {
                    respond_error(request, 400, format!("{e:#}"));
                    return;
                }
            };
            match update_config(&state, &body) {
                Ok(value) => respond_json(request, 200, value),
                Err(e) => respond_error(request, 400, format!("{e:#}")),
            }
        }
        (Method::Get, "/api/search") => {
            let value = search_json(&state, &query);
            let status = if value.get("ok").and_then(Value::as_bool) == Some(true) {
                200
            } else {
                400
            };
            respond_json(request, status, value);
        }
        (Method::Get, path) if path.starts_with("/api/song/") => {
            if let Some(mid) = path
                .strip_prefix("/api/song/")
                .and_then(|s| s.strip_suffix("/lyric"))
            {
                serve_remote_lyric(request, &state, mid, &query);
            } else {
                let mid = &path["/api/song/".len()..];
                let value = song_detail_json(&state, mid, &query);
                let status = if value.get("ok").and_then(Value::as_bool) == Some(true) {
                    200
                } else {
                    400
                };
                respond_json(request, status, value);
            }
        }
        (Method::Post, "/api/lyric/save") => {
            let body = match read_json(&mut request) {
                Ok(body) => body,
                Err(e) => {
                    respond_error(request, 400, format!("{e:#}"));
                    return;
                }
            };
            match save_remote_lyric_to_library(&state, &body) {
                Ok(value) => respond_json(request, 200, value),
                Err(e) => respond_error(request, 400, format!("{e:#}")),
            }
        }
        (Method::Get, path) if path.starts_with("/api/lyric/") => {
            let mid = &path["/api/lyric/".len()..];
            serve_remote_lyric(request, &state, mid, &query);
        }
        (Method::Get | Method::Head, path) if path.starts_with("/api/cover/") => {
            let album_mid = &path["/api/cover/".len()..];
            serve_cover(request, &state, album_mid);
        }
        (Method::Post, "/api/resolve") => {
            let body = match read_json(&mut request) {
                Ok(body) => body,
                Err(e) => {
                    respond_error(request, 400, format!("{e:#}"));
                    return;
                }
            };
            match resolve_stream_json(&state, &body) {
                Ok(value) => respond_json(request, 200, value),
                Err(e) => respond_error(request, 400, format!("{e:#}")),
            }
        }
        (Method::Get, "/api/library") => {
            let value = library_json(&state);
            respond_json(request, 200, value);
        }
        (Method::Get | Method::Head, "/api/library/file") => {
            let name = query.get("name").map(String::as_str).unwrap_or("");
            serve_library_file(request, &state, name, query.contains_key("download"));
        }
        (Method::Get | Method::Head, "/api/library/lyric") => {
            let name = query.get("name").map(String::as_str).unwrap_or("");
            serve_library_lyric(request, &state, name, &query);
        }
        (Method::Delete, "/api/library/file") => {
            if let Err(e) = check_same_origin(&request) {
                respond_error(request, 403, format!("{e:#}"));
                return;
            }
            let name = query.get("name").map(String::as_str).unwrap_or("");
            match delete_library_file(&state, name) {
                Ok(()) => respond_json(request, 200, json!({"ok": true})),
                Err(e) => respond_error(request, 400, format!("{e:#}")),
            }
        }
        (Method::Post, "/api/library/delete") => {
            let body = match read_json(&mut request) {
                Ok(body) => body,
                Err(e) => {
                    respond_error(request, 400, format!("{e:#}"));
                    return;
                }
            };
            let name = body.get("name").and_then(Value::as_str).unwrap_or("");
            match delete_library_file(&state, name) {
                Ok(()) => respond_json(request, 200, json!({"ok": true})),
                Err(e) => respond_error(request, 400, format!("{e:#}")),
            }
        }
        (Method::Post, "/api/auth/cookie") => {
            let body = match read_json(&mut request) {
                Ok(body) => body,
                Err(e) => {
                    respond_error(request, 400, format!("{e:#}"));
                    return;
                }
            };
            match save_auth_cookie(&state, &body) {
                Ok(value) => respond_json(request, 200, value),
                Err(e) => respond_error(request, 400, format!("{e:#}")),
            }
        }
        (Method::Post, "/api/auth/logout") => {
            let body = match read_json(&mut request) {
                Ok(body) => body,
                Err(e) => {
                    respond_error(request, 400, format!("{e:#}"));
                    return;
                }
            };
            match logout_auth(&state, &body) {
                Ok(value) => respond_json(request, 200, value),
                Err(e) => respond_error(request, 400, format!("{e:#}")),
            }
        }
        (Method::Post, "/api/auth/verify") => {
            let body = match read_json(&mut request) {
                Ok(body) => body,
                Err(e) => {
                    respond_error(request, 400, format!("{e:#}"));
                    return;
                }
            };
            match verify_auth_online(&state, &body) {
                Ok(value) => respond_json(request, 200, value),
                Err(e) => respond_error(request, 400, format!("{e:#}")),
            }
        }
        (Method::Get, "/api/jobs") => {
            let value = jobs_json(&state);
            respond_json(request, 200, value);
        }
        (Method::Post, "/api/jobs") => {
            let body = match read_json(&mut request) {
                Ok(body) => body,
                Err(e) => {
                    respond_error(request, 400, format!("{e:#}"));
                    return;
                }
            };
            match create_jobs(&state, &body) {
                Ok(ids) => respond_json(request, 200, json!({"ok": true, "ids": ids})),
                Err(e) => respond_error(request, 400, format!("{e:#}")),
            }
        }
        (Method::Post, "/api/jobs/clear") => {
            if let Err(e) = read_json(&mut request) {
                respond_error(request, 400, format!("{e:#}"));
                return;
            }
            let removed = clear_finished(&state);
            respond_json(request, 200, json!({"ok": true, "removed": removed}));
        }
        (Method::Post, "/api/login/start") => {
            let body = match read_json(&mut request) {
                Ok(body) => body,
                Err(e) => {
                    respond_error(request, 400, format!("{e:#}"));
                    return;
                }
            };
            let kind = body
                .get("kind")
                .and_then(Value::as_str)
                .and_then(parse_login_kind);
            let Some(kind) = kind else {
                respond_error(request, 400, "kind 必须是 qqmusic / wx / qq / netease");
                return;
            };
            match start_login(&state, kind) {
                Ok(()) => respond_json(request, 200, json!({"ok": true, "kind": kind.slug()})),
                Err(e) => respond_error(request, 409, format!("{e:#}")),
            }
        }
        (Method::Get, "/api/login/status") => {
            respond_json(request, 200, login_status_json(&state));
        }
        (Method::Get, "/api/login/qr") => {
            serve_login_qr(request, &query);
        }
        (Method::Post, "/api/login/cancel") => {
            if let Err(e) = read_json(&mut request) {
                respond_error(request, 400, format!("{e:#}"));
                return;
            }
            cancel_login(&state);
            respond_json(request, 200, json!({"ok": true}));
        }
        (Method::Delete, path) if path.starts_with("/api/jobs/") => {
            if let Err(e) = check_same_origin(&request) {
                respond_error(request, 403, format!("{e:#}"));
                return;
            }
            match parse_job_id(path, "") {
                Some(id) => match remove_job(&state, id) {
                    Ok(true) => respond_json(request, 200, json!({"ok": true, "removed": true})),
                    Ok(false) => respond_error(request, 404, "任务不存在"),
                    Err(e) => respond_error(request, 409, format!("{e:#}")),
                },
                None => respond_error(request, 404, "任务不存在"),
            }
        }
        (method, path) if method == Method::Post && path.starts_with("/api/jobs/") => {
            if path.ends_with("/cancel") {
                if let Err(e) = read_json(&mut request) {
                    respond_error(request, 400, format!("{e:#}"));
                    return;
                }
                match parse_job_id(path, "/cancel") {
                    Some(id) => match cancel_job(&state, id) {
                        Some(cancelled) => {
                            respond_json(request, 200, json!({"ok": true, "cancelled": cancelled}))
                        }
                        None => respond_error(request, 404, "任务不存在"),
                    },
                    None => respond_error(request, 404, "任务不存在"),
                }
            } else if path.ends_with("/retry") {
                if let Err(e) = read_json(&mut request) {
                    respond_error(request, 400, format!("{e:#}"));
                    return;
                }
                match parse_job_id(path, "/retry") {
                    Some(id) => match retry_job(&state, id) {
                        Ok(new_id) => respond_json(request, 200, json!({"ok": true, "id": new_id})),
                        Err(e) => respond_error(request, 400, format!("{e:#}")),
                    },
                    None => respond_error(request, 404, "任务不存在"),
                }
            } else if path.ends_with("/delete") {
                if let Err(e) = read_json(&mut request) {
                    respond_error(request, 400, format!("{e:#}"));
                    return;
                }
                match parse_job_id(path, "/delete") {
                    Some(id) => match remove_job(&state, id) {
                        Ok(true) => respond_json(request, 200, json!({"ok": true, "removed": true})),
                        Ok(false) => respond_error(request, 404, "任务不存在"),
                        Err(e) => respond_error(request, 409, format!("{e:#}")),
                    },
                    None => respond_error(request, 404, "任务不存在"),
                }
            } else if path.ends_with("/open") {
                if let Err(e) = read_json(&mut request) {
                    respond_error(request, 400, format!("{e:#}"));
                    return;
                }
                match parse_job_id(path, "/open") {
                    Some(id) => match open_job_dir(&state, id) {
                        Ok(dir) => respond_json(
                            request,
                            200,
                            json!({"ok": true, "path": dir.display().to_string()}),
                        ),
                        Err(e) => respond_error(request, 400, format!("{e:#}")),
                    },
                    None => respond_error(request, 404, "任务不存在"),
                }
            } else {
                respond_error(request, 404, "not found");
            }
        }
        (Method::Get | Method::Head, path) if path.starts_with("/api/jobs/") => {
            if let Some(id) = parse_job_id(path, "/file") {
                serve_job_file(request, &state, id, query.contains_key("download"));
            } else if let Some(id) = parse_job_id(path, "/lyric") {
                serve_job_lyric(request, &state, id, &query);
            } else if let Some(id) = parse_job_id(path, "") {
                match job_json_by_id(&state, id) {
                    Some(value) => respond_json(request, 200, json!({"ok": true, "job": value})),
                    None => respond_error(request, 404, "任务不存在"),
                }
            } else {
                respond_error(request, 404, "not found");
            }
        }
        (Method::Get | Method::Head, path) if path.starts_with("/api/file/") => {
            match path["/api/file/".len()..].parse::<u64>() {
                Ok(id) => serve_job_file(request, &state, id, query.contains_key("download")),
                Err(_) => respond_error(request, 404, "任务不存在"),
            }
        }
        _ => respond_error(request, 404, "not found"),
    }
}

fn split_target(url: &str) -> (&str, &str) {
    url.split_once('?').unwrap_or((url, ""))
}

/// 防 DNS rebinding：只接受 localhost / IPv4 / IPv6 字面量作为 Host。
/// 恶意域名即使解析到 127.0.0.1，浏览器发出的 Host 仍是该域名，会被拒绝。
fn host_allowed_request(request: &Request) -> bool {
    let Some(host) = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Host"))
        .map(|h| h.value.as_str().to_string())
    else {
        // HTTP/1.0 没有 Host；本机工具仍可访问。
        return true;
    };
    host_allowed(&host)
}

fn host_allowed(host: &str) -> bool {
    let host = host.trim();
    let host = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host)
    };
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok()
}

fn parse_job_id(path: &str, suffix: &str) -> Option<u64> {
    let rest = path.strip_prefix("/api/jobs/")?;
    let id = rest.strip_suffix(suffix)?;
    id.parse().ok()
}

// ==================== API 实现 ====================

fn current_config(state: &State) -> RuntimeConfig {
    state
        .config
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn auth_status_json(state: &State) -> Value {
    let cached = state
        .verify_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .qq
        .clone();
    match load_auth(&state.options) {
        Ok(auth) => {
            let verify_status = if !auth.logged_in {
                "anonymous"
            } else if let Some(ref c) = cached {
                c.status.as_str()
            } else {
                "unverified"
            };
            json!({
                "logged_in": auth.logged_in,
                "uin": if auth.logged_in { util::mask(&auth.uin) } else { String::new() },
                "source": auth.source,
                "login_type": auth.login_type,
                "verify_status": verify_status,
                "nick": cached.as_ref().map(|c| c.nick.as_str()).unwrap_or(""),
                "vip_type": cached.as_ref().map(|c| c.vip_type).unwrap_or(0),
                "vip_label": cached.as_ref().map(|c| c.vip_label.as_str()).unwrap_or(""),
                "verify_code": cached.as_ref().and_then(|c| c.code),
                "verify_message": cached.as_ref().map(|c| c.message.as_str()).unwrap_or(""),
                "error": Value::Null,
            })
        }
        Err(e) => json!({
            "logged_in": false,
            "uin": "",
            "source": "读取 Cookie 失败",
            "verify_status": "error",
            "nick": "",
            "vip_type": 0,
            "vip_label": "",
            "verify_message": format!("{e:#}"),
            "error": format!("{e:#}"),
        }),
    }
}

fn netease_auth_status_json(state: &State) -> Value {
    let cached = state
        .verify_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .netease
        .clone();
    match load_netease_auth(&state.options) {
        Ok(auth) => {
            let logged = auth.logged_in();
            let verify_status = if !logged {
                "anonymous"
            } else if let Some(ref c) = cached {
                c.status.as_str()
            } else {
                "unverified"
            };
            json!({
                "logged_in": logged,
                "source": auth.source,
                "verify_status": verify_status,
                "uid": cached.as_ref().map(|c| c.uid).unwrap_or(0),
                "nickname": cached.as_ref().map(|c| c.nickname.as_str()).unwrap_or(""),
                "vip_type": cached.as_ref().map(|c| c.vip_type).unwrap_or(0),
                "vip_label": cached.as_ref().map(|c| c.vip_label.as_str()).unwrap_or(""),
                "verify_message": cached.as_ref().map(|c| c.message.as_str()).unwrap_or(""),
                "error": Value::Null,
            })
        }
        Err(e) => json!({
            "logged_in": false,
            "source": "读取网易云 Cookie 失败",
            "verify_status": "error",
            "uid": 0,
            "nickname": "",
            "vip_type": 0,
            "vip_label": "",
            "verify_message": format!("{e:#}"),
            "error": format!("{e:#}"),
        }),
    }
}

fn verify_auth_online(state: &State, body: &Value) -> Result<Value> {
    let target = body
        .get("platform")
        .or_else(|| body.get("source"))
        .and_then(Value::as_str)
        .unwrap_or("all")
        .trim()
        .to_ascii_lowercase();
    let check_qq = target == "all" || target == "qq" || target == "qqmusic";
    let check_ne = target == "all" || target == "netease" || target == "163" || target == "wy";

    if check_qq {
        let auth = load_auth(&state.options)?;
        let entry = if !auth.logged_in {
            CachedQqVerify {
                status: "anonymous".to_string(),
                message: "未登录（匿名模式）".to_string(),
                ..CachedQqVerify::default()
            }
        } else {
            match auth.verify(state.options.proxy.as_deref(), state.options.insecure) {
                Ok(SessionStatus::Valid {
                    nick,
                    vip_type,
                    uin,
                }) => CachedQqVerify {
                    status: "valid".to_string(),
                    nick,
                    vip_type,
                    vip_label: qq_vip_label(vip_type).to_string(),
                    uin: util::mask(&uin),
                    code: None,
                    message: "登录态在线校验通过".to_string(),
                },
                Ok(SessionStatus::Invalid { code, msg }) => CachedQqVerify {
                    status: "invalid".to_string(),
                    code: Some(code),
                    message: if msg.is_empty() {
                        format!("票据已失效（code={code}），请重新扫码登录")
                    } else {
                        format!("票据已失效（code={code}，{msg}），请重新扫码登录")
                    },
                    ..CachedQqVerify::default()
                },
                Ok(SessionStatus::Anonymous) => CachedQqVerify {
                    status: "anonymous".to_string(),
                    message: "未登录（匿名模式）".to_string(),
                    ..CachedQqVerify::default()
                },
                Err(e) => CachedQqVerify {
                    status: "error".to_string(),
                    message: format!("在线校验失败：{e:#}"),
                    ..CachedQqVerify::default()
                },
            }
        };
        state
            .verify_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .qq = Some(entry);
    }

    if check_ne {
        let ne_auth = load_netease_auth(&state.options)?;
        let entry = if !ne_auth.logged_in() {
            CachedNeteaseVerify {
                status: "anonymous".to_string(),
                message: "未登录（匿名模式）".to_string(),
                ..CachedNeteaseVerify::default()
            }
        } else {
            let client =
                NeteaseClient::new(ne_auth, state.options.proxy.as_deref(), state.options.insecure)?;
            match client.account() {
                Ok(acc) if acc.logged_in => CachedNeteaseVerify {
                    status: "valid".to_string(),
                    uid: acc.uid,
                    nickname: acc.nickname.clone(),
                    vip_type: acc.vip_type,
                    vip_label: acc.vip_label().to_string(),
                    message: "网易云登录态在线校验通过".to_string(),
                },
                Ok(_) => CachedNeteaseVerify {
                    status: "invalid".to_string(),
                    message: "网易云票据已失效或未生效，请重新扫码登录".to_string(),
                    ..CachedNeteaseVerify::default()
                },
                Err(e) => CachedNeteaseVerify {
                    status: "error".to_string(),
                    message: format!("网易云在线校验失败：{e:#}"),
                    ..CachedNeteaseVerify::default()
                },
            }
        };
        state
            .verify_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .netease = Some(entry);
    }

    Ok(json!({
        "ok": true,
        "auth": auth_status_json(state),
        "netease_auth": netease_auth_status_json(state),
    }))
}

fn config_json(state: &State) -> Value {
    let cfg = current_config(state);
    json!({
        "ok": true,
        "out_dir": cfg.out.display().to_string(),
        "default_source": cfg.source,
        "default_quality": cfg.quality.slug(),
        "default_quality_label": cfg.quality.label(),
        "mirror": cfg.mirror,
        "verify": cfg.verify,
        "metadata": cfg.metadata,
        "lyrics": cfg.lyrics,
        "bridge": cfg.bridge,
    })
}

fn update_config(state: &State, body: &Value) -> Result<Value> {
    let mut cfg = state.config.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(out) = body.get("out_dir").and_then(Value::as_str) {
        let trimmed = out.trim();
        if trimmed.is_empty() {
            bail!("下载目录不能为空");
        }
        let path = util::expand_tilde(trimmed);
        if path.exists() && !path.is_dir() {
            bail!("目标路径不是目录: {}", path.display());
        }
        std::fs::create_dir_all(&path)
            .with_context(|| format!("创建下载目录失败: {}", path.display()))?;
        cfg.out = path;
    }
    if let Some(src) = body
        .get("default_source")
        .or_else(|| body.get("source"))
        .and_then(Value::as_str)
    {
        cfg.source = normalize_platform(src).to_string();
    }
    if let Some(q) = body
        .get("default_quality")
        .or_else(|| body.get("quality"))
        .and_then(Value::as_str)
    {
        cfg.quality = Quality::from_str_loose(q).context("quality 必须是 128 / 320 / flac")?;
    }
    if let Some(m) = body.get("mirror").and_then(Value::as_str) {
        if !crate::mirror::POLICIES.contains(&m) {
            bail!("mirror 必须是 auto / migu / kuwo / netease / off");
        }
        cfg.mirror = m.to_string();
    }
    if let Some(v) = body.get("verify").and_then(Value::as_bool) {
        cfg.verify = v;
    }
    if let Some(v) = body.get("metadata").and_then(Value::as_bool) {
        cfg.metadata = v;
    }
    if let Some(v) = body.get("lyrics").and_then(Value::as_bool) {
        cfg.lyrics = v;
    }
    if let Some(bridge_val) = body.get("bridge") {
        match bridge_val {
            Value::Null => cfg.bridge = None,
            Value::String(s) => {
                let s = s.trim();
                if s.is_empty() {
                    cfg.bridge = None;
                } else if s.starts_with("http://") || s.starts_with("https://") {
                    cfg.bridge = Some(s.to_string());
                } else {
                    bail!("票据桥地址必须以 http:// 或 https:// 开头");
                }
            }
            _ => bail!("bridge 必须是字符串或 null"),
        }
    }
    let snapshot = cfg.clone();
    drop(cfg);
    Ok(json!({
        "ok": true,
        "out_dir": snapshot.out.display().to_string(),
        "default_source": snapshot.source,
        "default_quality": snapshot.quality.slug(),
        "default_quality_label": snapshot.quality.label(),
        "mirror": snapshot.mirror,
        "verify": snapshot.verify,
        "metadata": snapshot.metadata,
        "lyrics": snapshot.lyrics,
        "bridge": snapshot.bridge,
    }))
}

fn health_json(state: &State) -> Value {
    let o = &state.options;
    let cfg = current_config(state);
    let login_block = login_block_reason(o);
    let ne_login_block = netease_login_block_reason(o);
    let (total_jobs, active_jobs, done_jobs, failed_jobs) = {
        let jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let mut active = 0usize;
        let mut done = 0usize;
        let mut failed = 0usize;
        for job in jobs.values() {
            let st = job.state.lock().unwrap_or_else(|e| e.into_inner());
            match st.status {
                "queued" | "resolving" | "downloading" | "verifying" => active += 1,
                "done" => done += 1,
                "failed" => failed += 1,
                _ => {}
            }
        }
        (jobs.len(), active, done, failed)
    };
    let library_count = scan_library_files(&cfg.out).len();
    json!({
        "ok": true,
        "api_version": 3,
        "version": env!("CARGO_PKG_VERSION"),
        "anon": o.anon,
        "login_available": login_block.is_none(),
        "login_blocked_reason": login_block,
        "netease_login_available": ne_login_block.is_none(),
        "netease_login_blocked_reason": ne_login_block,
        "auth": auth_status_json(state),
        "netease_auth": netease_auth_status_json(state),
        "out_dir": cfg.out.display().to_string(),
        "default_source": cfg.source,
        "bridge": cfg.bridge,
        "default_quality": cfg.quality.slug(),
        "default_quality_label": cfg.quality.label(),
        "mirror": cfg.mirror,
        "verify": cfg.verify,
        "metadata": cfg.metadata,
        "lyrics": cfg.lyrics,
        "stats": {
            "total": total_jobs,
            "active": active_jobs,
            "done": done_jobs,
            "failed": failed_jobs,
            "library": library_count,
        },
    })
}

fn resolve_query_platform(state: &State, query: &HashMap<String, String>, raw_id: Option<&str>) -> &'static str {
    if let Some(explicit) = query.get("source").or_else(|| query.get("platform")) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto") {
            return normalize_platform(trimmed);
        }
    }
    if let Some(id) = raw_id {
        if netease::is_netease_link(id) || netease::parse_song_id(id).is_some() {
            return "netease";
        }
    }
    normalize_platform(&current_config(state).source)
}

fn search_json(state: &State, query: &HashMap<String, String>) -> Value {
    let keyword = query
        .get("q")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if keyword.is_empty() {
        return json!({"ok": false, "error": "缺少搜索关键词 q"});
    }
    let limit = query
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 50);
    let page = query
        .get("page")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, 20);
    let platform = if netease::is_netease_link(&keyword) {
        "netease"
    } else if keyword.contains("y.qq.com") {
        "qq"
    } else {
        query
            .get("source")
            .or_else(|| query.get("platform"))
            .map(|s| normalize_platform(s))
            .unwrap_or_else(|| normalize_platform(&current_config(state).source))
    };

    if platform == "netease" {
        let result = (|| -> Result<Vec<NeteaseSong>> {
            let auth = load_netease_auth(&state.options)?;
            let client =
                NeteaseClient::new(auth, state.options.proxy.as_deref(), state.options.insecure)?;
            if let Some(id) = netease::parse_song_id(&keyword) {
                return Ok(vec![client.detail(id)?]);
            }
            client.search_page(&keyword, limit, page)
        })();
        return match result {
            Ok(songs) => {
                let has_more = songs.len() >= limit;
                json!({
                    "ok": true,
                    "source": "netease",
                    "platform": "netease",
                    "page": page,
                    "limit": limit,
                    "has_more": has_more,
                    "songs": songs.iter().map(netease_song_json).collect::<Vec<_>>(),
                })
            }
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        };
    }

    let result = (|| -> Result<Vec<Song>> {
        let auth = load_auth(&state.options)?;
        let client = QqClient::new(auth, state.options.proxy.as_deref(), state.options.insecure)?;
        client.search_page(&keyword, limit, page)
    })();
    match result {
        Ok(songs) => {
            let has_more = songs.len() >= limit;
            json!({
                "ok": true,
                "source": "qq",
                "platform": "qq",
                "page": page,
                "limit": limit,
                "has_more": has_more,
                "songs": songs.iter().map(song_json).collect::<Vec<_>>(),
            })
        }
        Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
    }
}

fn song_detail_json(state: &State, raw_mid: &str, query: &HashMap<String, String>) -> Value {
    let platform = resolve_query_platform(state, query, Some(raw_mid));
    if platform == "netease" {
        let Some(id) = netease::parse_song_id(raw_mid) else {
            return json!({"ok": false, "error": format!("非法网易云歌曲 ID: {raw_mid}")});
        };
        let result = (|| -> Result<NeteaseSong> {
            let auth = load_netease_auth(&state.options)?;
            let client =
                NeteaseClient::new(auth, state.options.proxy.as_deref(), state.options.insecure)?;
            client.detail(id)
        })();
        return match result {
            Ok(song) => json!({"ok": true, "platform": "netease", "song": netease_song_json(&song)}),
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        };
    }

    let mid = util::parse_mid(raw_mid);
    if !valid_mid(&mid) {
        return json!({"ok": false, "error": format!("非法 songmid: {mid}")});
    }
    let result = (|| -> Result<Song> {
        let auth = load_auth(&state.options)?;
        let client = QqClient::new(auth, state.options.proxy.as_deref(), state.options.insecure)?;
        client.detail(&mid)
    })();
    match result {
        Ok(song) => json!({"ok": true, "platform": "qq", "song": song_json(&song)}),
        Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
    }
}

fn fetch_remote_lyric_data(
    state: &State,
    platform: &str,
    raw_id: &str,
) -> Result<(String, Option<crate::lyric::LyricData>)> {
    if platform == "netease" {
        let id = netease::parse_song_id(raw_id)
            .ok_or_else(|| anyhow::anyhow!("非法网易云歌曲 ID: {raw_id}"))?;
        let auth = load_netease_auth(&state.options)?;
        let client =
            NeteaseClient::new(auth, state.options.proxy.as_deref(), state.options.insecure)?;
        let data = client.lyric(id)?;
        Ok((id.to_string(), data))
    } else {
        let mid = util::parse_mid(raw_id);
        if !valid_mid(&mid) {
            bail!("非法 songmid: {mid}");
        }
        let auth = load_auth(&state.options)?;
        let client = QqClient::new(auth, state.options.proxy.as_deref(), state.options.insecure)?;
        let data = crate::lyric::fetch(&client, &mid)?;
        Ok((mid, data))
    }
}

fn serve_remote_lyric(
    request: Request,
    state: &State,
    raw_mid: &str,
    query: &HashMap<String, String>,
) {
    let platform = resolve_query_platform(state, query, Some(raw_mid));
    let download = query.contains_key("download");
    let raw_lrc = download || query.get("format").map(String::as_str) == Some("lrc");
    match fetch_remote_lyric_data(state, platform, raw_mid) {
        Ok((id, Some(data))) => {
            if raw_lrc {
                let raw_name = query
                    .get("name")
                    .map(|s| util::sanitize(s))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| id.clone());
                let file_name = if raw_name.to_ascii_lowercase().ends_with(".lrc") {
                    raw_name
                } else {
                    format!("{raw_name}.lrc")
                };
                respond_lrc_text(request, &data.lrc, &file_name, download);
            } else {
                let mut value = data.to_json(&id);
                if let Some(obj) = value.as_object_mut() {
                    obj.insert("platform".to_string(), json!(platform));
                }
                respond_json(request, 200, value);
            }
        }
        Ok((id, None)) => {
            if raw_lrc {
                respond_error(request, 404, "该曲目暂无可用歌词");
            } else {
                respond_json(
                    request,
                    200,
                    json!({
                        "ok": true,
                        "mid": id,
                        "platform": platform,
                        "has_lyric": false,
                        "has_trans": false,
                        "line_count": 0,
                        "lyric": "",
                        "trans": "",
                        "lrc": "",
                        "lines": [],
                    }),
                );
            }
        }
        Err(e) => respond_error(request, 502, format!("{e:#}")),
    }
}

fn save_remote_lyric_to_library(state: &State, body: &Value) -> Result<Value> {
    let raw_id = body
        .get("mid")
        .or_else(|| body.get("id"))
        .or_else(|| body.get("songmid"))
        .and_then(Value::as_str)
        .context("缺少歌曲 ID（mid / id）")?;
    let explicit_platform = body
        .get("source")
        .or_else(|| body.get("platform"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let platform = if !explicit_platform.trim().is_empty() && !explicit_platform.eq_ignore_ascii_case("auto") {
        normalize_platform(explicit_platform)
    } else if netease::is_netease_link(raw_id) || netease::parse_song_id(raw_id).is_some() {
        "netease"
    } else {
        "qq"
    };

    let (id, data) = fetch_remote_lyric_data(state, platform, raw_id)?;
    let Some(data) = data else {
        bail!("该曲目暂无可用歌词");
    };
    let cfg = current_config(state);
    std::fs::create_dir_all(&cfg.out)
        .with_context(|| format!("创建下载目录失败: {}", cfg.out.display()))?;
    let raw_name = body
        .get("name")
        .and_then(Value::as_str)
        .map(util::sanitize)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| id.clone());
    let file_name = if raw_name.to_ascii_lowercase().ends_with(".lrc") {
        raw_name
    } else {
        format!("{raw_name}.lrc")
    };
    let target = cfg.out.join(&file_name);
    let content = if data.lrc.ends_with('\n') {
        data.lrc.clone()
    } else {
        format!("{}\n", data.lrc)
    };
    std::fs::write(&target, content.as_bytes())
        .with_context(|| format!("写入歌词文件失败: {}", target.display()))?;
    Ok(json!({
        "ok": true,
        "mid": id,
        "platform": platform,
        "file_name": file_name,
        "path": target.display().to_string(),
        "line_count": data.lines.len(),
        "has_trans": data.has_trans,
        "lyric_url": format!("/api/library/lyric?name={}", util::url_encode(&file_name)),
    }))
}

fn serve_cover(request: Request, state: &State, album_mid: &str) {
    if !valid_mid(album_mid) {
        respond_error(request, 400, "非法 album_mid");
        return;
    }
    if let Some((bytes, mime)) = state
        .cover_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(album_mid)
        .cloned()
    {
        respond_bytes(
            request,
            200,
            mime,
            bytes,
            vec![header("Cache-Control", "public, max-age=86400")],
        );
        return;
    }
    let url = format!("https://y.gtimg.cn/music/photo_new/T002R300x300M000{album_mid}.jpg");
    let fetched = (|| -> Result<(Vec<u8>, &'static str)> {
        let client = QqClient::new(
            Auth::anonymous(),
            state.options.proxy.as_deref(),
            state.options.insecure,
        )?;
        let resp = client
            .client()
            .get(&url)
            .header("Referer", "https://y.qq.com/")
            .send()
            .context("获取专辑封面失败")?;
        if !resp.status().is_success() {
            bail!("封面返回 HTTP {}", resp.status());
        }
        let bytes = resp.bytes().context("读取封面数据失败")?.to_vec();
        let mime = if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
            "image/png"
        } else if bytes.starts_with(b"RIFF") {
            "image/webp"
        } else {
            "image/jpeg"
        };
        Ok((bytes, mime))
    })();
    match fetched {
        Ok((bytes, mime)) => {
            {
                let mut cache = state.cover_cache.lock().unwrap_or_else(|e| e.into_inner());
                if cache.len() >= 128 {
                    cache.clear();
                }
                cache.insert(album_mid.to_string(), (bytes.clone(), mime));
            }
            respond_bytes(
                request,
                200,
                mime,
                bytes,
                vec![header("Cache-Control", "public, max-age=86400")],
            );
        }
        Err(_) => respond_error(request, 404, "封面不可用"),
    }
}

fn resolve_stream_json(state: &State, body: &Value) -> Result<Value> {
    let raw_mid = body
        .get("mid")
        .or_else(|| body.get("songmid"))
        .or_else(|| body.get("id"))
        .and_then(Value::as_str)
        .context("缺少 mid / id")?;
    let cfg = current_config(state);
    let quality = match body.get("quality").and_then(Value::as_str) {
        Some(q) => Quality::from_str_loose(q).context("quality 必须是 128 / 320 / flac")?,
        None => cfg.quality,
    };
    let explicit_platform = body
        .get("source")
        .or_else(|| body.get("platform"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let platform = if !explicit_platform.trim().is_empty() && !explicit_platform.eq_ignore_ascii_case("auto") {
        normalize_platform(explicit_platform)
    } else if netease::is_netease_link(raw_mid) || netease::parse_song_id(raw_mid).is_some() {
        "netease"
    } else {
        "qq"
    };

    if platform == "netease" {
        let song_id = netease::parse_song_id(raw_mid)
            .ok_or_else(|| anyhow::anyhow!("非法网易云歌曲 ID: {raw_mid}"))?;
        let auth = load_netease_auth(&state.options)?;
        let client =
            NeteaseClient::new(auth, state.options.proxy.as_deref(), state.options.insecure)?;
        let song = client.detail(song_id)?;
        let req = netease::flow::Request {
            quality,
            out: cfg.out,
            dry_run: true,
            verify: false,
            metadata: false,
            lyrics: false,
            cancel: None,
        };
        let mut resolved_quality = quality;
        let mut source = String::new();
        let mut is_preview = false;
        let mut degraded = false;
        let mut expected_size = 0u64;
        let mut messages = Vec::new();
        let outcome = netease::flow::execute(&client, &song, &req, &mut |ev| match ev {
            FlowEvent::Message { text, .. } => messages.push(text),
            FlowEvent::Resolved {
                quality,
                source: s,
                preview,
                degraded: d,
                expected_size: sz,
            } => {
                resolved_quality = quality;
                source = s;
                is_preview = preview;
                degraded = d;
                expected_size = sz;
            }
            _ => {}
        })?;
        let (url, file_name) = match outcome {
            flow::Outcome::DryRun { path, url } => (
                url,
                path.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
            ),
            flow::Outcome::Downloaded { path, .. } => (
                String::new(),
                path.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
            ),
        };
        return Ok(json!({
            "ok": true,
            "platform": "netease",
            "song": netease_song_json(&song),
            "quality": resolved_quality.slug(),
            "quality_label": resolved_quality.label(),
            "source": source,
            "preview": is_preview,
            "degraded": degraded,
            "expected_size": expected_size,
            "url": url,
            "file_name": file_name,
            "messages": messages,
        }));
    }

    let mid = util::parse_mid(raw_mid);
    if !valid_mid(&mid) {
        bail!("非法 songmid: {mid}");
    }
    let preview_only = body
        .get("preview")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let no_preview = body
        .get("no_preview")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mirror = body
        .get("mirror")
        .and_then(Value::as_str)
        .unwrap_or(&cfg.mirror)
        .to_string();
    if !crate::mirror::POLICIES.contains(&mirror.as_str()) {
        bail!("mirror 必须是 auto / migu / kuwo / netease / off");
    }

    let auth = load_auth(&state.options)?;
    let client = QqClient::new(auth, state.options.proxy.as_deref(), state.options.insecure)?;
    let song = client.detail(&mid)?;
    let req = flow::Request {
        quality,
        out: cfg.out,
        dry_run: true,
        preview_only,
        no_preview,
        mirror,
        bridge: cfg.bridge,
        verify: false,
        metadata: false,
        lyrics: false,
        cancel: None,
    };
    let mut resolved_quality = quality;
    let mut source = String::new();
    let mut is_preview = preview_only;
    let mut degraded = false;
    let mut expected_size = 0u64;
    let mut messages = Vec::new();
    let outcome = flow::execute(&client, &song, &req, &mut |ev| match ev {
        FlowEvent::Message { text, .. } => messages.push(text),
        FlowEvent::Resolved {
            quality,
            source: s,
            preview,
            degraded: d,
            expected_size: sz,
        } => {
            resolved_quality = quality;
            source = s;
            is_preview = preview;
            degraded = d;
            expected_size = sz;
        }
        _ => {}
    })?;
    let (url, file_name) = match outcome {
        flow::Outcome::DryRun { path, url } => (
            url,
            path.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
        ),
        flow::Outcome::Downloaded { path, .. } => (
            String::new(),
            path.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
        ),
    };
    Ok(json!({
        "ok": true,
        "platform": "qq",
        "song": song_json(&song),
        "quality": resolved_quality.slug(),
        "quality_label": resolved_quality.label(),
        "source": source,
        "preview": is_preview,
        "degraded": degraded,
        "expected_size": expected_size,
        "url": url,
        "file_name": file_name,
        "messages": messages,
    }))
}

fn save_auth_cookie(state: &State, body: &Value) -> Result<Value> {
    let platform = body
        .get("platform")
        .or_else(|| body.get("source"))
        .and_then(Value::as_str)
        .map(normalize_platform)
        .unwrap_or("qq");
    let cookie = body
        .get("cookie")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("Cookie 不能为空")?;

    if platform == "netease" {
        if let Some(reason) = netease_login_block_reason(&state.options) {
            bail!("{reason}");
        }
        let auth = NeteaseAuth::from_cookie(cookie, "手动导入");
        if !auth.logged_in() {
            bail!("网易云 Cookie 缺少 MUSIC_U 字段");
        }
        let path = state
            .options
            .netease_cookie_file
            .clone()
            .unwrap_or_else(netease::default_cookie_path);
        netease::write_cookie_file(&path, &auth.cookie)?;
        state
            .verify_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .netease = None;
        return Ok(json!({
            "ok": true,
            "platform": "netease",
            "auth": auth_status_json(state),
            "netease_auth": netease_auth_status_json(state),
        }));
    }

    if let Some(reason) = login_block_reason(&state.options) {
        bail!("{reason}");
    }
    let auth = Auth::from_cookie(cookie, "手动导入");
    if !auth.logged_in {
        bail!("Cookie 缺少有效字段（需要 qm_keyst / qqmusic_key 以及 uin / wxuin）");
    }
    let path = state
        .options
        .cookie_file
        .clone()
        .unwrap_or_else(crate::auth::default_cookie_path);
    crate::auth::write_cookie_file(&path, &auth.cookie)?;
    state
        .verify_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .qq = None;
    Ok(json!({
        "ok": true,
        "platform": "qq",
        "auth": auth_status_json(state),
        "netease_auth": netease_auth_status_json(state),
    }))
}

fn logout_auth(state: &State, body: &Value) -> Result<Value> {
    let platform = body
        .get("platform")
        .or_else(|| body.get("source"))
        .and_then(Value::as_str)
        .map(normalize_platform)
        .unwrap_or("qq");

    if platform == "netease" {
        if let Some(reason) = netease_login_block_reason(&state.options) {
            bail!("{reason}");
        }
        let path = state
            .options
            .netease_cookie_file
            .clone()
            .unwrap_or_else(netease::default_cookie_path);
        if path.exists() {
            std::fs::remove_file(&path)
                .with_context(|| format!("删除网易云 Cookie 文件失败: {}", path.display()))?;
        }
        state
            .verify_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .netease = None;
        return Ok(json!({
            "ok": true,
            "platform": "netease",
            "auth": auth_status_json(state),
            "netease_auth": netease_auth_status_json(state),
        }));
    }

    if let Some(reason) = login_block_reason(&state.options) {
        bail!("{reason}");
    }
    let path = state
        .options
        .cookie_file
        .clone()
        .unwrap_or_else(crate::auth::default_cookie_path);
    if path.exists() {
        std::fs::remove_file(&path)
            .with_context(|| format!("删除 Cookie 文件失败: {}", path.display()))?;
    }
    state
        .verify_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .qq = None;
    Ok(json!({
        "ok": true,
        "platform": "qq",
        "auth": auth_status_json(state),
        "netease_auth": netease_auth_status_json(state),
    }))
}

fn song_json(song: &Song) -> Value {
    let cover_url = if song.album_mid.is_empty() {
        Value::Null
    } else {
        json!(format!("/api/cover/{}", song.album_mid))
    };
    json!({
        "platform": "qq",
        "songmid": song.mid,
        "media_mid": song.media_mid,
        "name": song.name,
        "subtitle": song.subtitle,
        "artists": song.artists,
        "artist": song.artist_str(),
        "album": song.album,
        "album_mid": song.album_mid,
        "release_date": song.release_date,
        "year": song.year(),
        "track_number": song.track_number,
        "disc_number": song.disc_number,
        "cover_url": cover_url,
        "remote_cover_url": song.cover_url(),
        "duration": song.duration,
        "duration_text": song.duration_str(),
        "size_128": song.size_128,
        "size_320": song.size_320,
        "size_flac": song.size_flac,
        "preview_size": song.preview_size,
        "quality_flags": song.quality_flags(),
        "fee": 0,
        "playable": true,
        "max_level": "",
    })
}

fn netease_song_json(song: &NeteaseSong) -> Value {
    let cover_300 = song.cover_url_sized(300);
    let cover_500 = song.cover_url();
    json!({
        "platform": "netease",
        "songmid": song.id.to_string(),
        "media_mid": song.id.to_string(),
        "name": song.name,
        "subtitle": song.subtitle,
        "artists": song.artists,
        "artist": song.artist_str(),
        "album": song.album,
        "album_mid": song.album_id.to_string(),
        "release_date": song.year().map(|y| format!("{y:04}")).unwrap_or_default(),
        "year": song.year(),
        "track_number": song.track_number,
        "disc_number": song.disc_number,
        "cover_url": cover_300,
        "remote_cover_url": cover_500,
        "duration": song.duration,
        "duration_text": song.duration_str(),
        "size_128": if song.has_128 { 1 } else { 0 },
        "size_320": if song.has_320 { 1 } else { 0 },
        "size_flac": if song.has_lossless || song.has_hires { 1 } else { 0 },
        "preview_size": 0,
        "quality_flags": song.quality_flags(),
        "fee": song.fee,
        "playable": song.playable,
        "max_level": song.max_level,
    })
}

struct PendingJob {
    platform: String,
    mid: String,
    name: String,
    artist: String,
    album_mid: String,
    cover_url: Option<String>,
}

fn create_jobs(state: &State, body: &Value) -> Result<Vec<u64>> {
    let cfg = current_config(state);
    let quality = match body.get("quality").and_then(Value::as_str) {
        Some(q) => Quality::from_str_loose(q).context("quality 必须是 128 / 320 / flac")?,
        None => cfg.quality,
    };
    let preview = body
        .get("preview")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let no_preview = body
        .get("no_preview")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mirror = body
        .get("mirror")
        .and_then(Value::as_str)
        .unwrap_or(&cfg.mirror)
        .to_string();
    if !crate::mirror::POLICIES.contains(&mirror.as_str()) {
        bail!("mirror 必须是 auto / migu / kuwo / netease / off");
    }
    let verify = body
        .get("verify")
        .and_then(Value::as_bool)
        .unwrap_or(cfg.verify);
    let metadata = body
        .get("metadata")
        .and_then(Value::as_bool)
        .unwrap_or(cfg.metadata);
    let lyrics = body
        .get("lyrics")
        .and_then(Value::as_bool)
        .unwrap_or(cfg.lyrics);

    let songs = body
        .get("songs")
        .and_then(Value::as_array)
        .context("缺少 songs 数组")?;
    if songs.is_empty() {
        bail!("songs 不能为空");
    }
    if songs.len() > MAX_BATCH {
        bail!("一次最多提交 {MAX_BATCH} 首");
    }

    let batch_platform = body
        .get("platform")
        .or_else(|| body.get("source"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut pending = Vec::with_capacity(songs.len());
    for item in songs {
        let (raw_id, item_platform, name, artist, album_mid, cover_url) = match item {
            Value::String(s) => (
                s.as_str(),
                batch_platform,
                String::new(),
                String::new(),
                String::new(),
                None,
            ),
            Value::Object(obj) => {
                let raw_mid = obj
                    .get("mid")
                    .or_else(|| obj.get("songmid"))
                    .or_else(|| obj.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let item_plat = obj
                    .get("platform")
                    .or_else(|| obj.get("source"))
                    .and_then(Value::as_str)
                    .unwrap_or(batch_platform);
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let artist = obj
                    .get("artist")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        obj.get("artists").and_then(Value::as_array).map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join("/")
                        })
                    })
                    .unwrap_or_default();
                let album_mid = obj
                    .get("album_mid")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let cover_url = obj
                    .get("cover_url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                (raw_mid, item_plat, name, artist, album_mid, cover_url)
            }
            _ => bail!("songs 里的每一项必须是 songmid 字符串或对象"),
        };

        let platform = if !item_platform.trim().is_empty() && !item_platform.eq_ignore_ascii_case("auto") {
            normalize_platform(item_platform)
        } else if netease::is_netease_link(raw_id) || netease::parse_song_id(raw_id).is_some() {
            "netease"
        } else {
            "qq"
        };

        let mid = if platform == "netease" {
            let id = netease::parse_song_id(raw_id)
                .ok_or_else(|| anyhow::anyhow!("非法网易云歌曲 ID: {raw_id}"))?;
            id.to_string()
        } else {
            let m = util::parse_mid(raw_id);
            if !valid_mid(&m) {
                bail!("非法 songmid: {m}");
            }
            m
        };

        pending.push(PendingJob {
            platform: platform.to_string(),
            mid,
            name,
            artist,
            album_mid,
            cover_url,
        });
    }

    let mut ids = Vec::with_capacity(pending.len());
    for item in pending {
        let id = enqueue_job_spec(
            state,
            JobSpec {
                platform: item.platform,
                mid: item.mid,
                album_mid: item.album_mid.clone(),
                cover_url: item.cover_url,
                quality,
                preview,
                no_preview,
                mirror: mirror.clone(),
                verify,
                metadata,
                lyrics,
                bridge: cfg.bridge.clone(),
                out: cfg.out.clone(),
            },
            item.name,
            item.artist,
        )?;
        ids.push(id);
    }
    Ok(ids)
}

fn enqueue_job_spec(state: &State, spec: JobSpec, name: String, artist: String) -> Result<u64> {
    let id = state.next_id.fetch_add(1, Ordering::SeqCst);
    let display_name = if name.is_empty() {
        spec.mid.clone()
    } else {
        name
    };
    let platform = spec.platform.clone();
    let album_mid = spec.album_mid.clone();
    let cover_url = spec.cover_url.clone();
    let quality = spec.quality;
    let preview = spec.preview;
    let job = Arc::new(Job {
        id,
        spec,
        state: Mutex::new(JobState {
            platform,
            name: display_name,
            artist,
            album_mid,
            cover_url,
            status: "queued",
            stage: "等待中…".to_string(),
            quality,
            preview,
            source: String::new(),
            path: None,
            url: None,
            downloaded: 0,
            total: 0,
            speed: 0.0,
            messages: Vec::new(),
            error: None,
            verified: None,
            metadata_written: false,
            lyric_path: None,
            lyric_lines: 0,
            created: Instant::now(),
            finished: None,
        }),
        cancel: Arc::new(AtomicBool::new(false)),
    });
    let queue = state.queue.lock().unwrap_or_else(|e| e.into_inner());
    state
        .jobs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, job);
    if queue.send(id).is_err() {
        state
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        bail!("下载队列已关闭");
    }
    Ok(id)
}

fn retry_job(state: &State, id: u64) -> Result<u64> {
    let job = state
        .jobs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned()
        .context("任务不存在")?;
    let (name, artist, album_mid, cover_url) = {
        let st = job.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(st.status, "queued" | "resolving" | "downloading" | "verifying") {
            bail!("任务仍在运行中，无需重试");
        }
        (
            st.name.clone(),
            st.artist.clone(),
            st.album_mid.clone(),
            st.cover_url.clone(),
        )
    };
    let cfg = current_config(state);
    enqueue_job_spec(
        state,
        JobSpec {
            platform: job.spec.platform.clone(),
            mid: job.spec.mid.clone(),
            album_mid,
            cover_url,
            quality: job.spec.quality,
            preview: job.spec.preview,
            no_preview: job.spec.no_preview,
            mirror: job.spec.mirror.clone(),
            verify: job.spec.verify,
            metadata: job.spec.metadata,
            lyrics: job.spec.lyrics,
            bridge: cfg.bridge,
            out: cfg.out,
        },
        name,
        artist,
    )
}

fn remove_job(state: &State, id: u64) -> Result<bool> {
    let mut jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
    let Some(job) = jobs.get(&id) else {
        return Ok(false);
    };
    {
        let st = job.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(st.status, "queued" | "resolving" | "downloading" | "verifying") {
            bail!("进行中的任务无法直接删除，请先取消");
        }
    }
    jobs.remove(&id);
    Ok(true)
}

fn valid_mid(mid: &str) -> bool {
    !mid.is_empty() && mid.len() <= 64 && mid.chars().all(|c| c.is_ascii_alphanumeric())
}

fn jobs_json(state: &State) -> Value {
    let jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
    let mut values: Vec<Value> = jobs.values().map(|job| job_json(job)).collect();
    values.sort_by_key(|v| v.get("id").and_then(Value::as_u64).unwrap_or(0));
    json!({"ok": true, "jobs": values})
}

fn job_json_by_id(state: &State, id: u64) -> Option<Value> {
    let job = state
        .jobs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned()?;
    Some(job_json(&job))
}

fn job_json(job: &Job) -> Value {
    let st = job.state.lock().unwrap_or_else(|e| e.into_inner());
    let elapsed = st
        .finished
        .unwrap_or_else(Instant::now)
        .duration_since(st.created)
        .as_secs_f64();
    let file_name = st
        .path
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_string());
    let cover_url = if let Some(ref url) = st.cover_url {
        json!(url)
    } else if st.platform == "qq" && !st.album_mid.is_empty() {
        json!(format!("/api/cover/{}", st.album_mid))
    } else {
        Value::Null
    };
    let lyric_file_name = st
        .lyric_path
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_string());
    let lyric_url = if st.lyric_path.is_some() {
        json!(format!("/api/jobs/{}/lyric", job.id))
    } else {
        Value::Null
    };
    json!({
        "id": job.id,
        "platform": st.platform,
        "mid": job.spec.mid,
        "name": st.name,
        "artist": st.artist,
        "album_mid": st.album_mid,
        "cover_url": cover_url,
        "requested_quality": job.spec.quality.slug(),
        "quality": st.quality.slug(),
        "quality_label": st.quality.label(),
        "preview": st.preview,
        "requested_preview": job.spec.preview,
        "no_preview": job.spec.no_preview,
        "mirror": job.spec.mirror,
        "verify": job.spec.verify,
        "metadata": job.spec.metadata,
        "lyrics": job.spec.lyrics,
        "metadata_written": st.metadata_written,
        "lyric_path": st.lyric_path.as_ref().map(|p| p.display().to_string()),
        "lyric_file_name": lyric_file_name,
        "lyric_lines": st.lyric_lines,
        "lyric_url": lyric_url,
        "status": st.status,
        "stage": st.stage,
        "source": st.source,
        "downloaded": st.downloaded,
        "total": st.total,
        "speed": st.speed,
        "path": st.path.as_ref().map(|p| p.display().to_string()),
        "file_name": file_name,
        "url": st.url,
        "error": st.error,
        "verified": st.verified,
        "messages": st.messages,
        "elapsed": elapsed,
    })
}

fn cancel_job(state: &State, id: u64) -> Option<bool> {
    let job = state
        .jobs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned()?;
    let mut st = job.state.lock().unwrap_or_else(|e| e.into_inner());
    let active = matches!(st.status, "queued" | "resolving" | "downloading");
    if active {
        st.stage = "正在取消…".to_string();
    }
    drop(st);
    if active {
        job.cancel.store(true, Ordering::SeqCst);
        Some(true)
    } else {
        Some(false)
    }
}

fn open_job_dir(state: &State, id: u64) -> Result<PathBuf> {
    let job = state
        .jobs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned()
        .context("任务不存在")?;
    let path = job
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .path
        .clone()
        .context("任务还没有文件")?;
    let dir = path.parent().unwrap_or(&path).to_path_buf();
    let dir = dir.canonicalize().context("下载目录不存在")?;
    let job_root = job
        .spec
        .out
        .canonicalize()
        .unwrap_or_else(|_| job.spec.out.clone());
    let cur_root = current_config(state).out;
    let cur_root = cur_root.canonicalize().unwrap_or(cur_root);
    if !dir.starts_with(&job_root) && !dir.starts_with(&cur_root) {
        bail!("目录路径越界，已拒绝");
    }
    util::open_path(&dir)?;
    Ok(dir)
}

fn clear_finished(state: &State) -> usize {
    let mut jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
    let before = jobs.len();
    jobs.retain(|_, job| {
        let st = job.state.lock().unwrap_or_else(|e| e.into_inner());
        !matches!(st.status, "done" | "failed" | "cancelled")
    });
    before - jobs.len()
}

// ==================== 本地曲库 ====================

struct LibraryItem {
    name: String,
    title: String,
    artist: String,
    album: String,
    year: Option<u32>,
    has_cover: bool,
    has_tags: bool,
    lyric_name: Option<String>,
    ext: String,
    size: u64,
    modified_ms: u128,
    is_preview: bool,
}

fn is_audio_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp3" | "flac" | "m4a" | "mp4" | "wav" | "ogg" | "aac"
    )
}

fn is_safe_library_filename(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 {
        return false;
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') || name == "." || name == ".." {
        return false;
    }
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_audio_ext)
}

fn is_safe_lyric_filename(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 {
        return false;
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') || name == "." || name == ".." {
        return false;
    }
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("lrc"))
}

fn parse_library_filename(name: &str) -> (String, String, bool) {
    let stem = Path::new(name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| name.to_string());
    let is_preview = stem.ends_with(" [试听60s]");
    let clean = stem.strip_suffix(" [试听60s]").unwrap_or(&stem).trim();
    if let Some((artist, title)) = clean.split_once(" - ") {
        (title.trim().to_string(), artist.trim().to_string(), is_preview)
    } else {
        (clean.to_string(), String::new(), is_preview)
    }
}

fn scan_library_files(out_dir: &Path) -> Vec<LibraryItem> {
    let Ok(entries) = std::fs::read_dir(out_dir) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_safe_library_filename(&name) {
            continue;
        }
        let ext = Path::new(&name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let (fallback_title, fallback_artist, is_preview) = parse_library_filename(&name);
        let entry_path = entry.path();
        let tag_summary = crate::metadata::read_summary(&entry_path);
        let has_tags = tag_summary
            .as_ref()
            .is_some_and(|t| t.title.is_some() || t.artist.is_some() || t.album.is_some());
        let title = tag_summary
            .as_ref()
            .and_then(|t| t.title.clone())
            .unwrap_or(fallback_title);
        let artist = tag_summary
            .as_ref()
            .and_then(|t| t.artist.clone())
            .unwrap_or(fallback_artist);
        let album = tag_summary
            .as_ref()
            .and_then(|t| t.album.clone())
            .unwrap_or_default();
        let year = tag_summary.as_ref().and_then(|t| t.year);
        let has_cover = tag_summary.as_ref().is_some_and(|t| t.has_cover);

        let lrc_path = crate::lyric::lyric_path_for(&entry_path);
        let lyric_name = lrc_path
            .is_file()
            .then(|| {
                lrc_path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
            })
            .flatten();

        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        items.push(LibraryItem {
            name,
            title,
            artist,
            album,
            year,
            has_cover,
            has_tags,
            lyric_name,
            ext,
            size: meta.len(),
            modified_ms,
            is_preview,
        });
    }
    items.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms).then_with(|| a.name.cmp(&b.name)));
    items
}

fn library_json(state: &State) -> Value {
    let cfg = current_config(state);
    let items = scan_library_files(&cfg.out);
    let total_size: u64 = items.iter().map(|i| i.size).sum();
    let files: Vec<Value> = items
        .into_iter()
        .map(|item| {
            let encoded = util::url_encode(&item.name);
            let has_lyric = item.lyric_name.is_some();
            let (lyric_url, lyric_download_url) = match &item.lyric_name {
                Some(lrc) => {
                    let enc_lrc = util::url_encode(lrc);
                    (
                        json!(format!("/api/library/lyric?name={enc_lrc}")),
                        json!(format!("/api/library/lyric?name={enc_lrc}&download=1")),
                    )
                }
                None => (Value::Null, Value::Null),
            };
            json!({
                "name": item.name,
                "title": item.title,
                "artist": item.artist,
                "album": item.album,
                "year": item.year,
                "has_cover": item.has_cover,
                "has_tags": item.has_tags,
                "has_lyric": has_lyric,
                "lyric_name": item.lyric_name,
                "lyric_url": lyric_url,
                "lyric_download_url": lyric_download_url,
                "ext": item.ext,
                "size": item.size,
                "modified_ms": item.modified_ms as u64,
                "is_preview": item.is_preview,
                "url": format!("/api/library/file?name={encoded}"),
                "download_url": format!("/api/library/file?name={encoded}&download=1"),
            })
        })
        .collect();
    json!({
        "ok": true,
        "out_dir": cfg.out.display().to_string(),
        "total_size": total_size,
        "count": files.len(),
        "files": files,
    })
}

fn resolve_library_path(state: &State, name: &str) -> Result<PathBuf> {
    if !is_safe_library_filename(name) {
        bail!("非法文件名");
    }
    let out_dir = current_config(state).out;
    let out_root = out_dir.canonicalize().context("下载目录不存在")?;
    let path = out_root.join(name).canonicalize().context("文件不存在")?;
    if !path.starts_with(&out_root) || path.parent() != Some(out_root.as_path()) {
        bail!("文件路径越界，已拒绝");
    }
    Ok(path)
}

fn resolve_library_lyric_path(state: &State, name: &str) -> Result<PathBuf> {
    let lrc_name = if is_safe_lyric_filename(name) {
        name.to_string()
    } else if is_safe_library_filename(name) {
        Path::new(name)
            .with_extension("lrc")
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .context("非法文件名")?
    } else {
        bail!("非法歌词文件名");
    };
    let out_dir = current_config(state).out;
    let out_root = out_dir.canonicalize().context("下载目录不存在")?;
    let path = out_root
        .join(&lrc_name)
        .canonicalize()
        .context("歌词文件不存在")?;
    if !path.starts_with(&out_root) || path.parent() != Some(out_root.as_path()) {
        bail!("文件路径越界，已拒绝");
    }
    Ok(path)
}

fn serve_library_file(request: Request, state: &State, name: &str, download: bool) {
    match resolve_library_path(state, name) {
        Ok(path) => serve_audio_path(request, &path, download),
        Err(e) => respond_error(request, 404, format!("{e:#}")),
    }
}

fn serve_library_lyric(
    request: Request,
    state: &State,
    name: &str,
    query: &HashMap<String, String>,
) {
    match resolve_library_lyric_path(state, name) {
        Ok(path) => serve_local_lyric_path(request, &path, "", query),
        Err(e) => respond_error(request, 404, format!("{e:#}")),
    }
}

fn delete_library_file(state: &State, name: &str) -> Result<()> {
    let path = resolve_library_path(state, name)?;
    std::fs::remove_file(&path).with_context(|| format!("删除文件失败: {}", path.display()))?;
    Ok(())
}

// ==================== 文件服务（支持 Range） ====================

fn serve_job_file(request: Request, state: &State, id: u64, download: bool) {
    let job = match state
        .jobs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned()
    {
        Some(job) => job,
        None => {
            respond_error(request, 404, "任务不存在");
            return;
        }
    };
    let path = match job
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .path
        .clone()
    {
        Some(path) => path,
        None => {
            respond_error(request, 404, "任务还没有生成文件");
            return;
        }
    };
    let path = match path.canonicalize() {
        Ok(path) => path,
        Err(e) => {
            respond_error(request, 404, format!("文件不存在或不可访问: {e}"));
            return;
        }
    };
    let job_root = job
        .spec
        .out
        .canonicalize()
        .unwrap_or_else(|_| job.spec.out.clone());
    let cur_root = current_config(state).out;
    let cur_root = cur_root.canonicalize().unwrap_or(cur_root);
    if !path.starts_with(&job_root) && !path.starts_with(&cur_root) {
        respond_error(request, 403, "文件路径越界，已拒绝");
        return;
    }
    serve_audio_path(request, &path, download);
}

fn serve_job_lyric(
    request: Request,
    state: &State,
    id: u64,
    query: &HashMap<String, String>,
) {
    let job = match state
        .jobs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned()
    {
        Some(job) => job,
        None => {
            respond_error(request, 404, "任务不存在");
            return;
        }
    };
    let lrc_path = {
        let st = job.state.lock().unwrap_or_else(|e| e.into_inner());
        st.lyric_path
            .clone()
            .or_else(|| st.path.as_deref().map(crate::lyric::lyric_path_for))
    };
    let Some(path) = lrc_path else {
        respond_error(request, 404, "任务还没有歌词文件");
        return;
    };
    let path = match path.canonicalize() {
        Ok(path) => path,
        Err(_) => {
            respond_error(request, 404, "歌词文件不存在");
            return;
        }
    };
    let job_root = job
        .spec
        .out
        .canonicalize()
        .unwrap_or_else(|_| job.spec.out.clone());
    let cur_root = current_config(state).out;
    let cur_root = cur_root.canonicalize().unwrap_or(cur_root);
    if !path.starts_with(&job_root) && !path.starts_with(&cur_root) {
        respond_error(request, 403, "文件路径越界，已拒绝");
        return;
    }
    serve_local_lyric_path(request, &path, &job.spec.mid, query);
}

fn serve_local_lyric_path(
    request: Request,
    path: &Path,
    mid: &str,
    query: &HashMap<String, String>,
) {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            respond_error(request, 404, format!("读取歌词文件失败: {e}"));
            return;
        }
    };
    if query.get("format").map(String::as_str) == Some("json") {
        let data = crate::lyric::parse_lrc_file(&text);
        respond_json(request, 200, data.to_json(mid));
        return;
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "lyrics.lrc".to_string());
    respond_lrc_text(request, &text, &file_name, query.contains_key("download"));
}

fn respond_lrc_text(request: Request, lrc: &str, file_name: &str, download: bool) {
    let ascii_name: String = file_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let disposition = if download { "attachment" } else { "inline" };
    let body = if lrc.ends_with('\n') {
        lrc.as_bytes().to_vec()
    } else {
        format!("{lrc}\n").into_bytes()
    };
    respond_bytes(
        request,
        200,
        "text/plain; charset=utf-8",
        body,
        vec![
            header("Cache-Control", "no-store"),
            header(
                "Content-Disposition",
                &format!(
                    "{disposition}; filename=\"{ascii_name}\"; filename*=UTF-8''{}",
                    util::url_encode(file_name)
                ),
            ),
        ],
    );
}

fn serve_audio_path(request: Request, path: &Path, download: bool) {
    let meta = match std::fs::metadata(&path) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => {
            respond_error(request, 404, "不是文件");
            return;
        }
        Err(e) => {
            respond_error(request, 404, format!("读取文件失败: {e}"));
            return;
        }
    };
    let len = meta.len();
    let range_header = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Range"))
        .map(|h| h.value.as_str().to_string());

    let (start, end, partial) = match range_header.as_deref() {
        Some(value) => match parse_range(value, len) {
            Some((start, end)) => (start, end, true),
            None => {
                let response = Response::empty(StatusCode(416))
                    .with_header(header("Content-Range", &format!("bytes */{len}")));
                let _ = request.respond(response);
                return;
            }
        },
        None => (0, len.saturating_sub(1), false),
    };

    let count = if len == 0 { 0 } else { end - start + 1 };
    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(e) => {
            respond_error(request, 500, format!("打开文件失败: {e}"));
            return;
        }
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        respond_error(request, 500, "定位文件失败");
        return;
    }

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());
    let ascii_name: String = file_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let disposition = if download { "attachment" } else { "inline" };

    let mut headers = vec![
        header("Content-Type", audio_mime(&path)),
        header("Accept-Ranges", "bytes"),
        header("Cache-Control", "no-store"),
        header("X-Content-Type-Options", "nosniff"),
        header("Cross-Origin-Resource-Policy", "same-origin"),
        header(
            "Content-Disposition",
            &format!(
                "{disposition}; filename=\"{ascii_name}\"; filename*=UTF-8''{}",
                util::url_encode(&file_name)
            ),
        ),
    ];
    if partial {
        headers.push(header(
            "Content-Range",
            &format!("bytes {start}-{end}/{len}"),
        ));
    }
    let reader = file.take(count);
    let response = Response::new(
        StatusCode(if partial { 206 } else { 200 }),
        headers,
        reader,
        Some(count as usize),
        None,
    )
    // 强制写出精确的 Content-Length；tiny_http 默认 >=32KiB 会改用 chunked，
    // 某些播放器/下载器对 chunked 的音频 Range 支持不佳。
    .with_chunked_threshold(usize::MAX);
    let _ = request.respond(response);
}

fn audio_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp3") => "audio/mpeg",
        Some("flac") => "audio/flac",
        Some("m4a") | Some("mp4") => "audio/mp4",
        _ => "application/octet-stream",
    }
}

/// 单区间 `Range: bytes=...`。多区间或非法值返回 None（调用方回 416）。
fn parse_range(value: &str, len: u64) -> Option<(u64, u64)> {
    if len == 0 {
        return None;
    }
    let spec = value.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    if a.is_empty() {
        let suffix: u64 = b.trim().parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = len.saturating_sub(suffix);
        return Some((start, len - 1));
    }
    let start: u64 = a.trim().parse().ok()?;
    if start >= len {
        return None;
    }
    let end = if b.trim().is_empty() {
        len - 1
    } else {
        b.trim().parse::<u64>().ok()?.min(len - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

// ==================== 登录子进程 ====================

fn parse_login_kind(s: &str) -> Option<WebLoginKind> {
    match s.trim().to_ascii_lowercase().as_str() {
        "qq" => Some(WebLoginKind::Qq),
        "wx" | "wechat" => Some(WebLoginKind::Wx),
        "qqmusic" | "app" | "mobile" | "client" => Some(WebLoginKind::QqMusic),
        "netease" | "163" | "wy" | "wangyi" => Some(WebLoginKind::Netease),
        _ => None,
    }
}

fn login_block_reason(options: &Options) -> Option<&'static str> {
    if options.anon {
        Some("服务以 --anon 启动，登录不会生效")
    } else if options
        .cookie
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        Some("--cookie 指定的 Cookie 优先于扫码登录")
    } else if std::env::var_os("QQMUSIC_COOKIE")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        Some("QQMUSIC_COOKIE 环境变量优先于扫码登录")
    } else {
        None
    }
}

fn netease_login_block_reason(options: &Options) -> Option<&'static str> {
    if options.anon {
        Some("服务以 --anon 启动，登录不会生效")
    } else if options
        .netease_cookie
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        Some("--netease-cookie 指定的 Cookie 优先于扫码登录")
    } else if std::env::var_os("NETEASE_COOKIE")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        Some("NETEASE_COOKIE 环境变量优先于扫码登录")
    } else {
        None
    }
}

/// 登录子进程固定写默认 Cookie 路径；服务用自定义 cookie_file 启动时同步一份。
fn copy_cookie_from_to(default: &Path, path: &Path) -> std::io::Result<()> {
    let bytes = std::fs::read(default)?;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".cookie-{}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        std::fs::write(&tmp, &bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        #[cfg(windows)]
        {
            let _ = std::fs::remove_file(path);
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn fail_login_start(state: &State, message: String) {
    let mut st = state.login.lock().unwrap_or_else(|e| e.into_inner());
    st.running = false;
    st.pid = None;
    st.error = Some(message.clone());
    st.lines.push(message);
}

fn start_login(state: &State, kind: WebLoginKind) -> Result<()> {
    if kind.is_netease() {
        if let Some(reason) = netease_login_block_reason(&state.options) {
            bail!("{reason}");
        }
    } else if let Some(reason) = login_block_reason(&state.options) {
        bail!("{reason}");
    }
    {
        let mut login = state.login.lock().unwrap_or_else(|e| e.into_inner());
        if login.running {
            bail!("已有登录流程正在进行");
        }
        kind.clear_qr();
        *login = LoginState {
            kind: Some(kind),
            running: true,
            lines: vec!["正在申请二维码…".to_string()],
            ..LoginState::default()
        };
    }

    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            fail_login_start(state, format!("获取可执行文件路径失败: {e}"));
            return Err(e.into());
        }
    };
    let mut command = Command::new(exe);
    command
        .arg("login")
        .arg(kind.slug())
        .arg("--no-open")
        .arg("--timeout")
        .arg("240");
    if let Some(proxy) = &state.options.proxy {
        command.arg("--proxy").arg(proxy);
    }
    if state.options.insecure {
        command.arg("--insecure");
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            fail_login_start(state, format!("启动登录子进程失败: {e}"));
            return Err(e.into());
        }
    };
    let pid = child.id();
    {
        let mut login = state.login.lock().unwrap_or_else(|e| e.into_inner());
        login.pid = Some(pid);
        login
            .lines
            .push("二维码生成后会显示在下方；请用手机扫码。".to_string());
    }

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let login_state = state.login.clone();
    let verify_cache = state.verify_cache.clone();
    let cookie_file = if kind.is_netease() {
        state.options.netease_cookie_file.clone()
    } else {
        state.options.cookie_file.clone()
    };
    let default_cookie = if kind.is_netease() {
        netease::default_cookie_path()
    } else {
        crate::auth::default_cookie_path()
    };
    let out_reader = stdout.map(|s| spawn_login_reader(s, login_state.clone()));
    let err_reader = stderr.map(|s| spawn_login_reader(s, login_state.clone()));

    thread::spawn(move || {
        let status = child.wait();
        let mut st = login_state.lock().unwrap_or_else(|e| e.into_inner());
        st.running = false;
        st.pid = None;
        match status {
            Ok(status) if status.success() => {
                st.success = true;
                st.lines.push("✓ 登录成功，Cookie 已写入".to_string());
                {
                    let mut vc = verify_cache.lock().unwrap_or_else(|e| e.into_inner());
                    if kind.is_netease() {
                        vc.netease = None;
                    } else {
                        vc.qq = None;
                    }
                }
                if let Some(path) = &cookie_file {
                    if path != &default_cookie {
                        match copy_cookie_from_to(&default_cookie, path) {
                            Ok(()) => st
                                .lines
                                .push(format!("已同步 Cookie 到 {}", path.display())),
                            Err(e) => {
                                let msg = format!("同步 Cookie 到 {} 失败: {e}", path.display());
                                st.error = Some(msg.clone());
                                st.lines.push(msg);
                            }
                        }
                    }
                }
            }
            Ok(status) => {
                if st.canceled {
                    st.lines.push("登录已取消".to_string());
                } else {
                    let msg = format!("登录子进程退出: {status}");
                    st.error = Some(msg.clone());
                    st.lines.push(msg);
                }
            }
            Err(e) => {
                let msg = format!("等待登录子进程失败: {e}");
                st.error = Some(msg.clone());
                st.lines.push(msg);
            }
        }
        if st.lines.len() > 80 {
            let drain = st.lines.len() - 80;
            st.lines.drain(0..drain);
        }
        drop(st);
        // 登录子进程可能被取消/异常终止，CurlJar 的 Drop 不一定会跑；
        // 按子进程 PID 精确清掉它的临时 Cookie 罐（不等待可能被孙进程占住的管道）。
        login::cleanup_login_dirs_for_pid(pid);
        // 子进程可能留下持有管道的 curl 孙进程；不要让 running 一直挂住，
        // 先把状态置为结束，再在后台等读取线程收尾。
        if let Some(handle) = out_reader {
            let _ = handle.join();
        }
        if let Some(handle) = err_reader {
            let _ = handle.join();
        }
    });
    Ok(())
}

fn spawn_login_reader<R: Read + Send + 'static>(
    reader: R,
    login: Arc<Mutex<LoginState>>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            let line = util::strip_ansi(line.trim_end_matches('\r'));
            let line = line.trim().to_string();
            if line.is_empty() || is_qr_art(&line) {
                continue;
            }
            let mut st = login.lock().unwrap_or_else(|e| e.into_inner());
            if st.lines.last() != Some(&line) {
                st.lines.push(line);
                if st.lines.len() > 80 {
                    st.lines.remove(0);
                }
            }
        }
    })
}

/// 终端二维码由半块字符组成，WebUI 展示的是 PNG 图片，这些行直接丢弃。
fn is_qr_art(line: &str) -> bool {
    let blocks = line
        .chars()
        .filter(|c| matches!(c, '█' | '▀' | '▄' | '▌' | '▐'))
        .count();
    blocks >= 4
}

fn login_status_json(state: &State) -> Value {
    let st = state.login.lock().unwrap_or_else(|e| e.into_inner());
    let qr = st.kind.and_then(|k| k.qr_image());
    let qr_value = match (st.kind, qr) {
        (Some(kind), Some((_, mime, mtime))) => json!({
            "url": format!("/api/login/qr?kind={}&t={}", kind.slug(), mtime),
            "mime": mime,
            "mtime": mtime,
        }),
        _ => Value::Null,
    };
    let lines: Vec<&String> = st.lines.iter().rev().take(8).collect();
    let lines: Vec<&String> = lines.into_iter().rev().collect();
    json!({
        "ok": true,
        "running": st.running,
        "success": st.success,
        "kind": st.kind.map(|k| k.slug()),
        "canceled": st.canceled,
        "error": st.error,
        "lines": lines,
        "qr": qr_value,
    })
}

fn serve_login_qr(request: Request, query: &HashMap<String, String>) {
    let kind = query.get("kind").and_then(|s| parse_login_kind(s));
    let Some(kind) = kind else {
        respond_error(request, 400, "kind 必须是 qqmusic / wx / qq / netease");
        return;
    };
    match kind.qr_image() {
        Some((bytes, mime, _)) => respond_bytes(
            request,
            200,
            mime,
            bytes,
            vec![header("Cache-Control", "no-store")],
        ),
        None => respond_error(request, 404, "二维码还没生成"),
    }
}

fn cancel_login(state: &State) {
    let pid = {
        let mut st = state.login.lock().unwrap_or_else(|e| e.into_inner());
        if !st.running {
            return;
        }
        st.canceled = true;
        st.pid
    };
    if let Some(pid) = pid {
        #[cfg(unix)]
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
        #[cfg(windows)]
        {
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .status();
        }
    }
}

// ==================== HTTP 小工具 ====================

fn header(name: &'static str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("HTTP header 必须是 ASCII")
}

fn respond_json(request: Request, status: u16, value: Value) {
    let _ = request.respond(json_response(status, &value));
}

fn respond_error(request: Request, status: u16, message: impl std::fmt::Display) {
    respond_json(
        request,
        status,
        json!({"ok": false, "error": message.to_string()}),
    );
}

fn json_response(status: u16, value: &Value) -> Response<Cursor<Vec<u8>>> {
    let bytes = value.to_string().into_bytes();
    let len = bytes.len();
    Response::new(
        StatusCode(status),
        vec![
            header("Content-Type", "application/json; charset=utf-8"),
            header("Cache-Control", "no-store"),
            header("X-Content-Type-Options", "nosniff"),
            header("Cross-Origin-Resource-Policy", "same-origin"),
        ],
        Cursor::new(bytes),
        Some(len),
        None,
    )
    .with_chunked_threshold(usize::MAX)
}

fn respond_bytes(
    request: Request,
    status: u16,
    content_type: &str,
    bytes: Vec<u8>,
    extra: Vec<Header>,
) {
    let len = bytes.len();
    let mut headers = vec![
        header("Content-Type", content_type),
        header("X-Content-Type-Options", "nosniff"),
        header("Cross-Origin-Resource-Policy", "same-origin"),
    ];
    headers.extend(extra);
    let response = Response::new(
        StatusCode(status),
        headers,
        Cursor::new(bytes),
        Some(len),
        None,
    )
    .with_chunked_threshold(usize::MAX);
    let _ = request.respond(response);
}

fn read_json(request: &mut Request) -> Result<Value> {
    let content_type = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Content-Type"))
        .map(|h| h.value.as_str().to_ascii_lowercase())
        .unwrap_or_default();
    if !content_type.starts_with("application/json") {
        bail!("POST 需要 Content-Type: application/json");
    }
    check_same_origin(request)?;
    if request.body_length().unwrap_or(0) > MAX_BODY {
        bail!("请求体过大");
    }
    let mut text = String::new();
    request
        .as_reader()
        .take(MAX_BODY as u64 + 1)
        .read_to_string(&mut text)
        .context("读取请求体失败")?;
    if text.len() > MAX_BODY {
        bail!("请求体过大");
    }
    serde_json::from_str(&text).context("请求体不是合法 JSON")
}

/// 只接受同源页面发起的写操作。浏览器跨站请求会带 Origin，直接拒绝；
/// curl 等本地工具通常不带 Origin，放行。
fn check_same_origin(request: &Request) -> Result<()> {
    let origin = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Origin"))
        .map(|h| h.value.as_str().to_string());
    let Some(origin) = origin else {
        return Ok(());
    };
    let host = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Host"))
        .map(|h| h.value.as_str())
        .unwrap_or("");
    let expected = format!("http://{host}");
    if origin == expected {
        Ok(())
    } else {
        bail!("跨域写请求被拒绝")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_parsing() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=0-9999", 1000), Some((0, 999)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("bytes=10-5", 1000), None);
        assert_eq!(parse_range("bytes=0-1,5-6", 1000), None);
        assert_eq!(parse_range("items=0-1", 1000), None);
        assert_eq!(parse_range("bytes=0-0", 0), None);
    }

    #[test]
    fn job_id_paths() {
        assert_eq!(parse_job_id("/api/jobs/12", ""), Some(12));
        assert_eq!(parse_job_id("/api/jobs/12/cancel", "/cancel"), Some(12));
        assert_eq!(parse_job_id("/api/jobs/12/file", "/file"), Some(12));
        assert_eq!(parse_job_id("/api/jobs/abc", ""), None);
        assert_eq!(parse_job_id("/api/file/12", ""), None);
    }

    #[test]
    fn login_kinds() {
        assert!(matches!(
            parse_login_kind("qqmusic"),
            Some(WebLoginKind::QqMusic)
        ));
        assert!(matches!(parse_login_kind("app"), Some(WebLoginKind::QqMusic)));
        assert!(matches!(parse_login_kind("wx"), Some(WebLoginKind::Wx)));
        assert!(matches!(parse_login_kind("qq"), Some(WebLoginKind::Qq)));
        assert!(matches!(
            parse_login_kind("netease"),
            Some(WebLoginKind::Netease)
        ));
        assert!(matches!(parse_login_kind("163"), Some(WebLoginKind::Netease)));
        assert!(parse_login_kind("weibo").is_none());
    }

    #[test]
    fn mids_are_strict() {
        assert!(valid_mid("0048Ts0Q0oi3Ti"));
        assert!(!valid_mid(""));
        assert!(!valid_mid("../etc/passwd"));
        assert!(!valid_mid("中文"));
    }

    #[test]
    fn qr_art_detection() {
        assert!(is_qr_art("  ██████  ▄▄▄▄"));
        assert!(!is_qr_art("  等待扫码…"));
    }

    #[test]
    fn host_validation_blocks_dns_rebinding() {
        assert!(host_allowed("127.0.0.1:8088"));
        assert!(host_allowed("localhost:8088"));
        assert!(host_allowed("[::1]:8088"));
        assert!(host_allowed("192.168.1.5:8088"));
        assert!(!host_allowed("evil.example:8088"));
        assert!(!host_allowed("evil.example"));
    }

    #[test]
    fn library_filename_validation_and_parsing() {
        assert!(is_safe_library_filename("周杰伦 - 晴天.mp3"));
        assert!(is_safe_library_filename("周杰伦 - 晴天 [试听60s].flac"));
        assert!(!is_safe_library_filename("../secret.mp3"));
        assert!(!is_safe_library_filename("sub/song.mp3"));
        assert!(!is_safe_library_filename("notes.txt"));
        assert!(!is_safe_library_filename(""));
        assert!(is_safe_lyric_filename("周杰伦 - 晴天.lrc"));
        assert!(!is_safe_lyric_filename("../secret.lrc"));
        assert!(!is_safe_lyric_filename("周杰伦 - 晴天.mp3"));
        assert_eq!(parse_job_id("/api/jobs/12/lyric", "/lyric"), Some(12));

        let (title, artist, preview) = parse_library_filename("周杰伦 - 晴天 [试听60s].mp3");
        assert_eq!(title, "晴天");
        assert_eq!(artist, "周杰伦");
        assert!(preview);

        let (title2, artist2, preview2) = parse_library_filename("SoloTrack.flac");
        assert_eq!(title2, "SoloTrack");
        assert_eq!(artist2, "");
        assert!(!preview2);
    }
}
