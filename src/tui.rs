//! 全屏终端界面（ratatui）。
//!
//! 设计目标：搜索、分页、结果多选、下载队列实时进度、重试/取消、扫码登录、播放/打开文件，
//! 全部在一个进程里完成，下载流程与 CLI / WebUI 共用 [`crate::flow`]。
//!
//! 线程模型：
//!   - 主线程只负责输入（键盘/鼠标）、状态和渲染；
//!   - 搜索每次起一个短线程；
//!   - 下载只有一个常驻 worker，按队列串行处理，避免同时压垮接口；
//!   - worker 通过 mpsc 发结构化事件，绝不直接打印到终端。

use anyhow::{bail, Context, Result};
use crossterm::cursor::Show;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Layout, Margin, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Padding, Paragraph, Row,
    Scrollbar, ScrollbarOrientation, ScrollbarState, Table, TableState, Wrap,
};
use ratatui::{DefaultTerminal, Frame, Terminal};
use std::collections::HashSet;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Once, OnceLock};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::api::{QqClient, Quality, Song};
use crate::auth::{Auth, SessionStatus};
use crate::download::Cancelled;
use crate::flow;
use crate::login::{self, LoginKind, LoginOpts};
use crate::netease::{self, Client as NeteaseClient, NeteaseAuth};
use crate::util;

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

// 现代翡翠暗色主题色板
const BG: Color = Color::Rgb(11, 17, 16);
const BG_SURFACE: Color = Color::Rgb(16, 25, 23);
const BG_HEADER: Color = Color::Rgb(14, 23, 20);
const BG_SELECTED: Color = Color::Rgb(24, 52, 40);
const BG_PILL: Color = Color::Rgb(22, 35, 31);
const BG_KEYCAP: Color = Color::Rgb(28, 44, 38);

const ACCENT: Color = Color::Rgb(49, 194, 124);
const ACCENT_BRIGHT: Color = Color::Rgb(92, 226, 158);
const ACCENT_DIM: Color = Color::Rgb(42, 82, 66);
const BORDER_IDLE: Color = Color::Rgb(36, 56, 48);

const FG: Color = Color::Rgb(230, 240, 235);
const FG_SOFT: Color = Color::Rgb(176, 194, 186);
const FG_DIM: Color = Color::Rgb(114, 132, 125);
const FG_CYAN: Color = Color::Rgb(98, 196, 234);
const FG_FLAC: Color = Color::Rgb(196, 142, 255);
const FG_WARN: Color = Color::Rgb(240, 185, 85);
const FG_ERR: Color = Color::Rgb(242, 108, 108);
const FG_NETEASE: Color = Color::Rgb(244, 108, 114);

const PAGE_SIZE: usize = 25;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TuiSource {
    Qq,
    Netease,
}

impl TuiSource {
    fn label(self) -> &'static str {
        match self {
            TuiSource::Qq => "QQ音乐",
            TuiSource::Netease => "网易云",
        }
    }

    fn toggle(self) -> Self {
        match self {
            TuiSource::Qq => TuiSource::Netease,
            TuiSource::Netease => TuiSource::Qq,
        }
    }

    fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "netease" | "163" | "wy" | "wangyi" => TuiSource::Netease,
            _ => TuiSource::Qq,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum TuiLoginChoice {
    QqMusic,
    Wx,
    Qq,
    Netease,
}

#[derive(Clone, Debug)]
struct AuthBadgeState {
    text: String,
    color: Color,
}

pub struct Options {
    pub out: PathBuf,
    pub quality: Quality,
    pub mirror: String,
    pub source: String,
    pub verify: bool,
    pub metadata: bool,
    pub lyrics: bool,
    pub bridge: Option<String>,
    pub proxy: Option<String>,
    pub insecure: bool,
    pub anon: bool,
    pub cookie: Option<String>,
    pub cookie_file: Option<PathBuf>,
    pub netease_cookie: Option<String>,
    pub netease_cookie_file: Option<PathBuf>,
}

impl Options {
    fn load_auth(&self) -> Result<Auth> {
        if self.anon {
            Ok(Auth::anonymous())
        } else {
            Auth::load(self.cookie.as_deref(), self.cookie_file.as_deref())
        }
    }

    fn load_netease_auth(&self) -> Result<NeteaseAuth> {
        if self.anon {
            Ok(NeteaseAuth::anonymous())
        } else {
            NeteaseAuth::load(
                self.netease_cookie.as_deref(),
                self.netease_cookie_file.as_deref(),
            )
        }
    }
}

fn netease_song_to_song(s: netease::Song) -> Song {
    let release_date = s.year().map(|y| format!("{y:04}")).unwrap_or_default();
    Song {
        mid: s.id.to_string(),
        media_mid: s.id.to_string(),
        name: s.name,
        subtitle: s.subtitle,
        artists: s.artists,
        album: s.album,
        album_mid: s.album_id.to_string(),
        release_date,
        track_number: s.track_number,
        disc_number: s.disc_number,
        duration: s.duration,
        size_128: if s.has_128 { 1 } else { 0 },
        size_320: if s.has_320 { 1 } else { 0 },
        size_flac: if s.has_lossless || s.has_hires { 1 } else { 0 },
        preview_size: 0,
    }
}

pub fn run(options: Options) -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("TUI 需要在交互式终端中运行；脚本环境请用 CLI 子命令，或使用 `qqmusic-dl web`");
    }
    let auth = options.load_auth()?;
    let ne_auth = options.load_netease_auth()?;
    let mut app = App::new(options, auth, ne_auth)?;
    app.spawn_auth_verify();

    UI_THREAD.set(thread::current().id()).ok();
    install_panic_hook();
    install_signal_handlers();

    let mut terminal = match init_terminal() {
        Ok(terminal) => terminal,
        Err(e) => {
            leave_terminal();
            return Err(e);
        }
    };
    let result = app.run(&mut terminal);
    leave_terminal();
    result
}

static UI_THREAD: OnceLock<ThreadId> = OnceLock::new();
static TERMINATE: AtomicBool = AtomicBool::new(false);

fn init_terminal() -> Result<DefaultTerminal> {
    enable_raw_mode().context("启用终端 raw mode 失败")?;
    execute!(
        std::io::stdout(),
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableMouseCapture
    )
    .context("进入备用屏幕失败")?;
    let backend = CrosstermBackend::new(std::io::stdout());
    let mut terminal = Terminal::new(backend).context("创建终端失败")?;
    terminal.hide_cursor().context("隐藏光标失败")?;
    terminal.clear().context("清屏失败")?;
    Ok(terminal)
}

fn leave_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(
        std::io::stdout(),
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        Show
    );
}

fn install_panic_hook() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let original = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if UI_THREAD.get() == Some(&thread::current().id()) {
                leave_terminal();
                original(info);
            } else {
                log_worker_panic(info);
            }
        }));
    });
}

fn log_worker_panic(info: &std::panic::PanicHookInfo<'_>) {
    use std::io::Write;
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")
        });
    let path = base.join("qqmusic-dl").join("tui-panic.log");
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(
            file,
            "[{}] worker panic: {info}",
            thread::current().name().unwrap_or("unnamed")
        );
    }
}

#[cfg(unix)]
fn install_signal_handlers() {
    unsafe {
        for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
            libc::signal(sig, handle_signal as *const () as libc::sighandler_t);
        }
    }
}

#[cfg(not(unix))]
fn install_signal_handlers() {}

#[cfg(unix)]
extern "C" fn handle_signal(_: libc::c_int) {
    TERMINATE.store(true, Ordering::Relaxed);
}

// ==================== 状态 ====================

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Focus {
    Search,
    Results,
    Jobs,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ToastLevel {
    Info,
    Ok,
    Warn,
    Err,
}

struct Toast {
    text: String,
    level: ToastLevel,
    until: Instant,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum JobStatus {
    Queued,
    Resolving,
    Downloading,
    Verifying,
    Done,
    Failed,
    Cancelled,
}

impl JobStatus {
    fn is_active(self) -> bool {
        matches!(
            self,
            JobStatus::Queued
                | JobStatus::Resolving
                | JobStatus::Downloading
                | JobStatus::Verifying
        )
    }

    fn can_cancel(self) -> bool {
        matches!(
            self,
            JobStatus::Queued | JobStatus::Resolving | JobStatus::Downloading
        )
    }

    fn is_terminal(self) -> bool {
        matches!(
            self,
            JobStatus::Done | JobStatus::Failed | JobStatus::Cancelled
        )
    }
}

struct TuiJob {
    id: u64,
    platform: TuiSource,
    mid: String,
    name: String,
    artist: String,
    requested_quality: Quality,
    requested_preview: bool,
    quality: Quality,
    status: JobStatus,
    downloaded: u64,
    total: u64,
    speed: f64,
    source: String,
    preview: bool,
    path: Option<PathBuf>,
    url: Option<String>,
    verified: Option<f64>,
    metadata_written: bool,
    lyric_path: Option<PathBuf>,
    lyric_lines: usize,
    error: Option<String>,
    messages: Vec<String>,
    cancel: Arc<AtomicBool>,
}

impl TuiJob {
    fn new(
        id: u64,
        platform: TuiSource,
        song: &Song,
        quality: Quality,
        preview_only: bool,
        cancel: Arc<AtomicBool>,
    ) -> Self {
        Self {
            id,
            platform,
            mid: song.mid.clone(),
            name: song.name.clone(),
            artist: song.artist_str(),
            requested_quality: quality,
            requested_preview: preview_only,
            quality,
            status: JobStatus::Queued,
            downloaded: 0,
            total: 0,
            speed: 0.0,
            source: String::new(),
            preview: preview_only,
            path: None,
            url: None,
            verified: None,
            metadata_written: false,
            lyric_path: None,
            lyric_lines: 0,
            error: None,
            messages: Vec::new(),
            cancel,
        }
    }

    fn display_name(&self) -> String {
        if self.artist.is_empty() {
            self.name.clone()
        } else {
            format!("{} · {}", self.name, self.artist)
        }
    }

    fn ratio(&self) -> Option<f64> {
        if self.total > 0 {
            Some((self.downloaded as f64 / self.total as f64).clamp(0.0, 1.0))
        } else if self.status == JobStatus::Done {
            Some(1.0)
        } else {
            None
        }
    }

    fn eta_text(&self) -> Option<String> {
        if self.status != JobStatus::Downloading || self.total <= self.downloaded || self.speed <= 1.0
        {
            return None;
        }
        let rem = (self.total - self.downloaded) as f64 / self.speed;
        if !rem.is_finite() || rem > 3600.0 {
            return None;
        }
        let secs = rem.ceil() as u64;
        if secs < 60 {
            Some(format!("{secs}s"))
        } else {
            Some(format!("{}:{:02}", secs / 60, secs % 60))
        }
    }

    fn push_message(&mut self, text: String) {
        if text.trim().is_empty() {
            return;
        }
        if self.messages.last().map(String::as_str) == Some(text.as_str()) {
            return;
        }
        self.messages.push(text);
        if self.messages.len() > 40 {
            self.messages.remove(0);
        }
    }
}

enum Popup {
    Help,
    Login { index: usize },
    OutDir(TextInput),
    JobDetail,
    ConfirmQuit,
}

#[derive(Default, Copy, Clone)]
struct LayoutAreas {
    search: Rect,
    results: Rect,
    results_rows: Rect,
    jobs: Rect,
    jobs_inner: Rect,
}

// ==================== 输入框 ====================

struct TextInput {
    text: String,
    /// 字节位置，始终落在 char 边界。
    cursor: usize,
}

impl TextInput {
    fn new(text: String) -> Self {
        let cursor = text.len();
        Self { text, cursor }
    }

    fn set(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
    }

    fn insert(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    fn insert_str(&mut self, s: &str) {
        let s: String = s
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        self.text.insert_str(self.cursor, &s);
        self.cursor += s.len();
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.previous_char_start();
        self.text.replace_range(prev..self.cursor, "");
        self.cursor = prev;
    }

    fn delete(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        let next = self.text[self.cursor..]
            .char_indices()
            .nth(1)
            .map(|(i, _)| self.cursor + i)
            .unwrap_or(self.text.len());
        self.text.replace_range(self.cursor..next, "");
    }

    fn left(&mut self) {
        if let Some((i, _)) = self.text[..self.cursor].char_indices().last() {
            self.cursor = i;
        }
    }

    fn right(&mut self) {
        if let Some((i, c)) = self.text[self.cursor..].char_indices().next() {
            self.cursor = self.cursor + i + c.len_utf8();
        }
    }

    fn home(&mut self) {
        self.cursor = 0;
    }

    fn end(&mut self) {
        self.cursor = self.text.len();
    }

    fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    fn word_backspace(&mut self) {
        while self.cursor > 0 {
            let prev = self.previous_char_start();
            let ch = self.text[prev..self.cursor].chars().next().unwrap_or(' ');
            if !ch.is_whitespace() {
                break;
            }
            self.text.replace_range(prev..self.cursor, "");
            self.cursor = prev;
        }
        while self.cursor > 0 {
            let prev = self.previous_char_start();
            let ch = self.text[prev..self.cursor].chars().next().unwrap_or(' ');
            if ch.is_whitespace() {
                break;
            }
            self.text.replace_range(prev..self.cursor, "");
            self.cursor = prev;
        }
    }

    fn previous_char_start(&self) -> usize {
        self.text[..self.cursor]
            .char_indices()
            .last()
            .map(|(i, _)| i)
            .unwrap_or(0)
    }
}

// ==================== worker 消息 ====================

struct JobRequest {
    id: u64,
    platform: TuiSource,
    mid: String,
    name: String,
    artist: String,
    quality: Quality,
    preview_only: bool,
    no_preview: bool,
    mirror: String,
    verify: bool,
    metadata: bool,
    lyrics: bool,
    bridge: Option<String>,
    anon: bool,
    cookie: Option<String>,
    cookie_file: Option<PathBuf>,
    netease_cookie: Option<String>,
    netease_cookie_file: Option<PathBuf>,
    proxy: Option<String>,
    insecure: bool,
    out: PathBuf,
    cancel: Arc<AtomicBool>,
}

enum WorkerCommand {
    Job(JobRequest),
}

enum WorkerEvent {
    SearchDone {
        source: TuiSource,
        page: usize,
        keyword: String,
        result: Result<Vec<Song>, String>,
    },
    AuthVerified {
        qq_badge: AuthBadgeState,
        netease_badge: AuthBadgeState,
        summary: String,
    },
    LyricSavedManual {
        result: Result<String, String>,
    },
    Job {
        id: u64,
        update: JobUpdate,
    },
}

enum JobUpdate {
    Started {
        name: String,
        artist: String,
    },
    SongInfo {
        name: String,
        artist: String,
    },
    Message {
        text: String,
    },
    Source {
        quality: Quality,
        source: String,
        preview: bool,
        expected_size: u64,
    },
    Path {
        path: PathBuf,
        url: String,
    },
    Progress {
        downloaded: u64,
        total: u64,
        speed: f64,
    },
    Saved {
        bytes: u64,
    },
    Verified {
        actual: f64,
    },
    MetadataWritten {
        cover: bool,
        lyrics: bool,
    },
    LyricsSaved {
        path: PathBuf,
        lines: usize,
    },
    Finished {
        path: PathBuf,
        bytes: u64,
        verified: Option<f64>,
        metadata_written: bool,
        lyric_path: Option<PathBuf>,
    },
    Cancelled,
    Failed(String),
}

fn spawn_worker(event_tx: Sender<WorkerEvent>, cmd_rx: Receiver<WorkerCommand>) {
    thread::spawn(move || {
        while let Ok(WorkerCommand::Job(req)) = cmd_rx.recv() {
            let id = req.id;
            let tx = event_tx.clone();
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_job(req, &event_tx)));
            if result.is_err() {
                let _ = tx.send(WorkerEvent::Job {
                    id,
                    update: JobUpdate::Failed(
                        "下载线程异常退出（详见 ~/.cache/qqmusic-dl/tui-panic.log）".to_string(),
                    ),
                });
            }
        }
    });
}

fn run_job(req: JobRequest, event_tx: &Sender<WorkerEvent>) {
    let send = |update: JobUpdate| {
        let _ = event_tx.send(WorkerEvent::Job { id: req.id, update });
    };

    if req.cancel.load(Ordering::Relaxed) {
        send(JobUpdate::Cancelled);
        return;
    }
    send(JobUpdate::Started {
        name: req.name.clone(),
        artist: req.artist.clone(),
    });

    let outcome = (|| -> Result<flow::Outcome> {
        let mut meter = flow::SpeedMeter::new();
        let mut last_progress = Instant::now();
        let mut on_event = |ev: flow::FlowEvent| match ev {
            flow::FlowEvent::Message { text, .. } => send(JobUpdate::Message { text }),
            flow::FlowEvent::Resolved {
                quality,
                source,
                preview,
                expected_size,
                ..
            } => send(JobUpdate::Source {
                quality,
                source,
                preview,
                expected_size,
            }),
            flow::FlowEvent::Target { path, url } => send(JobUpdate::Path { path, url }),
            flow::FlowEvent::Progress { downloaded, total } => {
                let speed = meter.update(downloaded);
                let finished = total > 0 && downloaded >= total;
                if last_progress.elapsed() >= Duration::from_millis(90) || finished {
                    last_progress = Instant::now();
                    send(JobUpdate::Progress {
                        downloaded,
                        total,
                        speed,
                    });
                }
            }
            flow::FlowEvent::Saved { bytes, .. } => send(JobUpdate::Saved { bytes }),
            flow::FlowEvent::Verified { actual, .. } => send(JobUpdate::Verified { actual }),
            flow::FlowEvent::MetadataWritten { cover, lyrics } => {
                send(JobUpdate::MetadataWritten { cover, lyrics })
            }
            flow::FlowEvent::LyricsSaved { path, lines } => {
                send(JobUpdate::LyricsSaved { path, lines })
            }
        };

        match req.platform {
            TuiSource::Netease => {
                let song_id = netease::parse_song_id(&req.mid)
                    .ok_or_else(|| anyhow::anyhow!("非法网易云歌曲 ID: {}", req.mid))?;
                let auth = if req.anon {
                    NeteaseAuth::anonymous()
                } else {
                    NeteaseAuth::load(
                        req.netease_cookie.as_deref(),
                        req.netease_cookie_file.as_deref(),
                    )?
                };
                let client = NeteaseClient::new(auth, req.proxy.as_deref(), req.insecure)?;
                let song = client.detail(song_id)?;
                send(JobUpdate::SongInfo {
                    name: song.name.clone(),
                    artist: song.artist_str(),
                });
                let request = netease::flow::Request {
                    quality: req.quality,
                    out: req.out.clone(),
                    dry_run: false,
                    verify: req.verify,
                    metadata: req.metadata,
                    lyrics: req.lyrics,
                    cancel: Some(req.cancel.clone()),
                };
                netease::flow::execute(&client, &song, &request, &mut on_event)
            }
            TuiSource::Qq => {
                let auth = if req.anon {
                    Auth::anonymous()
                } else {
                    Auth::load(req.cookie.as_deref(), req.cookie_file.as_deref())?
                };
                let client = QqClient::new(auth, req.proxy.as_deref(), req.insecure)?;
                let song = client.detail(&req.mid)?;
                send(JobUpdate::SongInfo {
                    name: song.name.clone(),
                    artist: song.artist_str(),
                });
                let request = flow::Request {
                    quality: req.quality,
                    out: req.out.clone(),
                    dry_run: false,
                    preview_only: req.preview_only,
                    no_preview: req.no_preview,
                    mirror: req.mirror.clone(),
                    bridge: req.bridge.clone(),
                    verify: req.verify,
                    metadata: req.metadata,
                    lyrics: req.lyrics,
                    cancel: Some(req.cancel.clone()),
                };
                flow::execute(&client, &song, &request, &mut on_event)
            }
        }
    })();

    match outcome {
        Ok(flow::Outcome::Downloaded {
            path,
            bytes,
            verified,
            metadata_written,
            lyric_path,
            ..
        }) => send(JobUpdate::Finished {
            path,
            bytes,
            verified,
            metadata_written,
            lyric_path,
        }),
        Ok(flow::Outcome::DryRun { path, .. }) => send(JobUpdate::Finished {
            path,
            bytes: 0,
            verified: None,
            metadata_written: false,
            lyric_path: None,
        }),
        Err(e) => {
            if e.downcast_ref::<Cancelled>().is_some() {
                send(JobUpdate::Cancelled);
            } else {
                send(JobUpdate::Failed(format!("{e:#}")));
            }
        }
    }
}

// ==================== App ====================

struct App {
    options: Options,
    auth: Auth,
    netease_auth: NeteaseAuth,
    qq_badge: AuthBadgeState,
    netease_badge: AuthBadgeState,
    source: TuiSource,
    results_source: TuiSource,
    input: TextInput,
    history: Vec<String>,
    history_idx: Option<usize>,
    last_query: String,
    page: usize,
    focus: Focus,
    results: Vec<Song>,
    selected: HashSet<String>,
    table_state: TableState,
    jobs: Vec<TuiJob>,
    job_state: ListState,
    quality: Quality,
    mirror: String,
    preview_only: bool,
    no_preview: bool,
    verify: bool,
    metadata: bool,
    lyrics: bool,
    searching: bool,
    toast: Option<Toast>,
    last_hint: String,
    popup: Option<Popup>,
    areas: LayoutAreas,
    worker_tx: Sender<WorkerCommand>,
    event_tx: Sender<WorkerEvent>,
    event_rx: Receiver<WorkerEvent>,
    next_job_id: u64,
    spin: usize,
    quit: bool,
}

impl App {
    fn new(options: Options, auth: Auth, netease_auth: NeteaseAuth) -> Result<Self> {
        let (event_tx, event_rx) = mpsc::channel();
        let (worker_tx, worker_rx) = mpsc::channel();
        spawn_worker(event_tx.clone(), worker_rx);
        let mirror = options.mirror.clone();
        let source = TuiSource::from_str_loose(&options.source);
        let quality = options.quality;
        let verify = options.verify;
        let metadata = options.metadata;
        let lyrics = options.lyrics;
        let qq_badge = if auth.logged_in {
            AuthBadgeState {
                text: format!("● QQ {}", util::mask(&auth.uin)),
                color: ACCENT_BRIGHT,
            }
        } else {
            AuthBadgeState {
                text: "○ QQ匿名".to_string(),
                color: FG_WARN,
            }
        };
        let netease_badge = if netease_auth.logged_in() {
            AuthBadgeState {
                text: "● 网易已登录".to_string(),
                color: ACCENT_BRIGHT,
            }
        } else {
            AuthBadgeState {
                text: "○ 网易匿名".to_string(),
                color: FG_WARN,
            }
        };
        Ok(Self {
            options,
            auth,
            netease_auth,
            qq_badge,
            netease_badge,
            source,
            results_source: source,
            input: TextInput::new(String::new()),
            history: Vec::new(),
            history_idx: None,
            last_query: String::new(),
            page: 1,
            focus: Focus::Search,
            results: Vec::new(),
            selected: HashSet::new(),
            table_state: TableState::default(),
            jobs: Vec::new(),
            job_state: ListState::default(),
            quality,
            mirror,
            preview_only: false,
            no_preview: false,
            verify,
            metadata,
            lyrics,
            searching: false,
            toast: None,
            last_hint: "输入歌名/歌手或粘贴 QQ/网易云链接 · s 切曲库 · Y 下载歌词 · r 在线校验".to_string(),
            popup: None,
            areas: LayoutAreas::default(),
            worker_tx,
            event_tx,
            event_rx,
            next_job_id: 1,
            spin: 0,
            quit: false,
        })
    }

    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        while !self.quit {
            if TERMINATE.load(Ordering::Relaxed) {
                self.quit = true;
                break;
            }
            self.drain_events();
            terminal.draw(|frame| self.draw(frame))?;
            self.spin = self.spin.wrapping_add(1);

            if event::poll(Duration::from_millis(80))? {
                match event::read()? {
                    Event::Key(key)
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                    {
                        match self.on_key(key) {
                            Action::None => {}
                            Action::Quit => self.quit = true,
                            Action::Login(kind) => self.suspend_and_login(terminal, kind)?,
                        }
                    }
                    Event::Mouse(mouse) => self.on_mouse(mouse),
                    Event::Paste(text) => self.on_paste(&text),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn drain_events(&mut self) {
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                WorkerEvent::SearchDone {
                    source,
                    page,
                    keyword,
                    result,
                } => {
                    self.searching = false;
                    match result {
                        Ok(songs) => {
                            let count = songs.len();
                            self.results_source = source;
                            self.page = page;
                            self.last_query = keyword;
                            let keep: HashSet<String> =
                                songs.iter().map(|s| s.mid.clone()).collect();
                            self.selected.retain(|mid| keep.contains(mid));
                            self.results = songs;
                            if self.results.is_empty() {
                                self.table_state.select(None);
                                self.set_toast(ToastLevel::Warn, "没有找到结果，试试更短的关键词");
                            } else {
                                self.table_state.select(Some(0));
                                self.focus = Focus::Results;
                                self.set_toast(
                                    ToastLevel::Ok,
                                    format!("{} · 第 {page} 页 · 找到 {count} 首", source.label()),
                                );
                            }
                        }
                        Err(e) => {
                            self.set_toast(ToastLevel::Err, format!("搜索失败: {e}"));
                        }
                    }
                }
                WorkerEvent::AuthVerified {
                    qq_badge,
                    netease_badge,
                    summary,
                } => {
                    self.qq_badge = qq_badge;
                    self.netease_badge = netease_badge;
                    self.set_toast(ToastLevel::Info, summary);
                }
                WorkerEvent::LyricSavedManual { result } => match result {
                    Ok(msg) => self.set_toast(ToastLevel::Ok, msg),
                    Err(err) => self.set_toast(ToastLevel::Err, err),
                },
                WorkerEvent::Job { id, update } => self.on_job_update(id, update),
            }
        }
    }

    fn on_job_update(&mut self, id: u64, update: JobUpdate) {
        let mut toast: Option<(ToastLevel, String)> = None;
        let mut hint: Option<String> = None;
        {
            let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) else {
                return;
            };
            match update {
                JobUpdate::Started { name, artist } => {
                    if !name.is_empty() {
                        job.name = name;
                    }
                    if !artist.is_empty() {
                        job.artist = artist;
                    }
                    job.status = JobStatus::Resolving;
                    hint = Some(format!("正在解析: {}", job.display_name()));
                }
                JobUpdate::SongInfo { name, artist } => {
                    job.name = name;
                    job.artist = artist;
                }
                JobUpdate::Message { text } => {
                    job.push_message(text.clone());
                    hint = Some(text);
                }
                JobUpdate::Source {
                    quality,
                    source,
                    preview,
                    expected_size,
                } => {
                    job.quality = quality;
                    job.source = source;
                    job.preview = preview;
                    if job.total == 0 && expected_size > 0 {
                        job.total = expected_size;
                    }
                }
                JobUpdate::Path { path, url } => {
                    job.path = Some(path);
                    job.url = Some(url);
                }
                JobUpdate::Progress {
                    downloaded,
                    total,
                    speed,
                } => {
                    job.status = JobStatus::Downloading;
                    job.downloaded = downloaded;
                    if total > 0 {
                        job.total = total;
                    }
                    job.speed = speed;
                }
                JobUpdate::Saved { bytes } => {
                    job.status = JobStatus::Verifying;
                    job.downloaded = bytes;
                    if job.total == 0 {
                        job.total = bytes;
                    }
                }
                JobUpdate::Verified { actual } => job.verified = Some(actual),
                JobUpdate::MetadataWritten { cover, lyrics } => {
                    job.metadata_written = true;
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
                    job.push_message(msg.clone());
                    hint = Some(msg);
                }
                JobUpdate::LyricsSaved { path, lines } => {
                    job.lyric_path = Some(path.clone());
                    job.lyric_lines = lines;
                    let msg = format!("已保存逐行歌词: {}（{lines} 行）", path.display());
                    job.push_message(msg.clone());
                    hint = Some(msg);
                }
                JobUpdate::Finished {
                    path,
                    bytes,
                    verified,
                    metadata_written,
                    lyric_path,
                } => {
                    job.status = JobStatus::Done;
                    job.path = Some(path.clone());
                    job.downloaded = bytes;
                    if job.total == 0 {
                        job.total = bytes;
                    }
                    job.verified = verified;
                    if metadata_written {
                        job.metadata_written = true;
                    }
                    if lyric_path.is_some() {
                        job.lyric_path = lyric_path;
                    }
                    job.speed = 0.0;
                    let skipped = job.messages.iter().any(|m| m.starts_with("已存在，跳过"));
                    toast = Some(if skipped {
                        (
                            ToastLevel::Info,
                            format!("文件已存在，未重新下载: {}", path.display()),
                        )
                    } else {
                        (ToastLevel::Ok, format!("下载完成: {}", path.display()))
                    });
                    hint = Some(format!("完成: {}", job.display_name()));
                }
                JobUpdate::Cancelled => {
                    job.status = JobStatus::Cancelled;
                    job.speed = 0.0;
                    hint = Some(format!("已取消: {}", job.display_name()));
                }
                JobUpdate::Failed(error) => {
                    job.status = JobStatus::Failed;
                    job.error = Some(error.clone());
                    job.speed = 0.0;
                    job.push_message(error);
                    toast = Some((ToastLevel::Err, format!("下载失败: {}", job.display_name())));
                }
            }
        }
        if let Some(text) = hint {
            self.last_hint = text;
        }
        if let Some((level, text)) = toast {
            self.set_toast(level, text);
        }
    }

    fn set_toast(&mut self, level: ToastLevel, text: impl Into<String>) {
        let secs = match level {
            ToastLevel::Info | ToastLevel::Ok => 4,
            ToastLevel::Warn => 6,
            ToastLevel::Err => 9,
        };
        self.toast = Some(Toast {
            text: text.into(),
            level,
            until: Instant::now() + Duration::from_secs(secs),
        });
    }

    // ==================== 鼠标交互 ====================

    fn on_mouse(&mut self, mouse: MouseEvent) {
        if self.popup.is_some() {
            if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Right)) {
                self.popup = None;
            }
            return;
        }
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if self.areas.jobs.contains(pos) {
                    self.focus = Focus::Jobs;
                    self.move_job(-1);
                } else if self.areas.results.contains(pos) {
                    self.focus = Focus::Results;
                    self.move_result(-2);
                }
            }
            MouseEventKind::ScrollDown => {
                if self.areas.jobs.contains(pos) {
                    self.focus = Focus::Jobs;
                    self.move_job(1);
                } else if self.areas.results.contains(pos) {
                    self.focus = Focus::Results;
                    self.move_result(2);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.areas.search.contains(pos) {
                    self.focus = Focus::Search;
                } else if self.areas.results.contains(pos) {
                    self.focus = Focus::Results;
                    if self.areas.results_rows.contains(pos) && !self.results.is_empty() {
                        // 表头占 1 行
                        let rel = pos.y.saturating_sub(self.areas.results_rows.y);
                        if rel >= 1 {
                            let idx = self.table_state.offset() + (rel - 1) as usize;
                            if idx < self.results.len() {
                                let same = self.table_state.selected() == Some(idx);
                                self.table_state.select(Some(idx));
                                if same {
                                    self.toggle_current();
                                }
                            }
                        }
                    }
                } else if self.areas.jobs.contains(pos) {
                    self.focus = Focus::Jobs;
                    if self.areas.jobs_inner.contains(pos) && !self.jobs.is_empty() {
                        // 每个队列项占 2 行
                        let rel = pos.y.saturating_sub(self.areas.jobs_inner.y) as usize;
                        let idx = self.job_state.offset() + (rel / 2);
                        if idx < self.jobs.len() {
                            self.job_state.select(Some(idx));
                        }
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if self.areas.results_rows.contains(pos) && !self.results.is_empty() {
                    self.focus = Focus::Results;
                    let rel = pos.y.saturating_sub(self.areas.results_rows.y);
                    if rel >= 1 {
                        let idx = self.table_state.offset() + (rel - 1) as usize;
                        if idx < self.results.len() {
                            self.table_state.select(Some(idx));
                            self.toggle_current();
                        }
                    }
                } else if self.areas.jobs.contains(pos) && self.current_job().is_some() {
                    self.focus = Focus::Jobs;
                    self.popup = Some(Popup::JobDetail);
                }
            }
            _ => {}
        }
    }

    // ==================== 键盘输入 ====================

    fn on_paste(&mut self, text: &str) {
        match &mut self.popup {
            Some(Popup::OutDir(input)) => input.insert_str(text),
            Some(_) => {}
            None if self.focus == Focus::Search => self.input.insert_str(text),
            None => {}
        }
    }

    fn on_key(&mut self, key: KeyEvent) -> Action {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Action::Quit;
        }
        if key.code == KeyCode::F(1) {
            self.popup = Some(Popup::Help);
            return Action::None;
        }
        if self.popup.is_some() {
            return self.on_popup_key(key);
        }
        if key.code == KeyCode::Char('?') && key.modifiers.is_empty() {
            self.popup = Some(Popup::Help);
            return Action::None;
        }
        if self.focus == Focus::Search {
            return self.on_search_key(key);
        }
        self.on_global_key(key)
    }

    fn on_search_key(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Enter => {
                self.history_idx = None;
                self.start_search(1);
            }
            KeyCode::Up => self.history_prev(),
            KeyCode::Down => self.history_next(),
            KeyCode::Esc => self.focus = Focus::Results,
            KeyCode::Tab => self.focus = Focus::Results,
            KeyCode::BackTab => self.focus = Focus::Jobs,
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input.home()
            }
            KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => self.input.end(),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input.clear();
                self.history_idx = None;
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input.word_backspace();
                self.history_idx = None;
            }
            KeyCode::Backspace => {
                self.input.backspace();
                self.history_idx = None;
            }
            KeyCode::Delete => {
                self.input.delete();
                self.history_idx = None;
            }
            KeyCode::Left => self.input.left(),
            KeyCode::Right => self.input.right(),
            KeyCode::Home => self.input.home(),
            KeyCode::End => self.input.end(),
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.input.insert(c);
                self.history_idx = None;
            }
            _ => {}
        }
        Action::None
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_idx {
            None => 0,
            Some(i) => (i + 1).min(self.history.len() - 1),
        };
        self.history_idx = Some(next);
        let q = self.history[next].clone();
        self.input.set(q);
    }

    fn history_next(&mut self) {
        let Some(i) = self.history_idx else {
            return;
        };
        if i == 0 {
            self.history_idx = None;
            self.input.clear();
        } else {
            let next = i - 1;
            self.history_idx = Some(next);
            let q = self.history[next].clone();
            self.input.set(q);
        }
    }

    fn on_global_key(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Char('q') => return self.request_quit(),
            KeyCode::Char('?') => self.popup = Some(Popup::Help),
            KeyCode::Char('1') => self.focus = Focus::Search,
            KeyCode::Char('2') => self.focus = Focus::Results,
            KeyCode::Char('3') => self.focus = Focus::Jobs,
            KeyCode::Char('s') => {
                self.source = self.source.toggle();
                self.set_toast(
                    ToastLevel::Info,
                    format!("曲库已切换: {}", self.source.label()),
                );
            }
            KeyCode::Char('L') => return self.start_login_popup(),
            KeyCode::Char('r') => self.refresh_auth(),
            KeyCode::Char('t') => {
                self.quality = self.quality.cycle_next();
                self.set_toast(
                    ToastLevel::Info,
                    format!("下载音质: {}", self.quality.label()),
                );
            }
            KeyCode::Char('m') => {
                self.mirror = next_mirror(&self.mirror);
                self.set_toast(ToastLevel::Info, format!("匿名镜像: {}", self.mirror));
            }
            KeyCode::Char('v') => {
                self.preview_only = !self.preview_only;
                self.set_toast(
                    ToastLevel::Info,
                    if self.preview_only {
                        "模式: 仅下载官方 60 秒试听"
                    } else {
                        "模式: 下载整曲"
                    },
                );
            }
            KeyCode::Char('V') => {
                self.verify = !self.verify;
                self.set_toast(
                    ToastLevel::Info,
                    if self.verify {
                        "时长校验: 已开启"
                    } else {
                        "时长校验: 已关闭"
                    },
                );
            }
            KeyCode::Char('f') => {
                self.no_preview = !self.no_preview;
                self.set_toast(
                    ToastLevel::Info,
                    if self.no_preview {
                        "整曲失败时: 不回落 60s 试听"
                    } else {
                        "整曲失败时: 自动回落 60s 试听"
                    },
                );
            }
            KeyCode::Char('M') => {
                self.metadata = !self.metadata;
                self.set_toast(
                    ToastLevel::Info,
                    if self.metadata {
                        "歌曲元数据写入（标签+封面）: 已开启"
                    } else {
                        "歌曲元数据写入（标签+封面）: 已关闭"
                    },
                );
            }
            KeyCode::Char('y') => {
                self.lyrics = !self.lyrics;
                self.set_toast(
                    ToastLevel::Info,
                    if self.lyrics {
                        "逐行歌词下载 (.lrc): 已开启"
                    } else {
                        "逐行歌词下载 (.lrc): 已关闭"
                    },
                );
            }
            KeyCode::Char('o') => {
                self.popup = Some(Popup::OutDir(TextInput::new(
                    self.options.out.display().to_string(),
                )));
            }
            KeyCode::Char('/') => self.focus = Focus::Search,
            KeyCode::Tab => self.focus = self.next_focus(),
            KeyCode::BackTab => self.focus = self.prev_focus(),
            KeyCode::Esc => self.focus = Focus::Results,
            _ => match self.focus {
                Focus::Results => self.on_results_key(key),
                Focus::Jobs => self.on_jobs_key(key),
                Focus::Search => {}
            },
        }
        Action::None
    }

    fn on_results_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_result(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_result(1),
            KeyCode::Right | KeyCode::Char('l') => self.focus = Focus::Jobs,
            KeyCode::PageUp => self.move_result(-10),
            KeyCode::PageDown => self.move_result(10),
            KeyCode::Home | KeyCode::Char('g') => self.select_result(0),
            KeyCode::End | KeyCode::Char('G') => {
                if !self.results.is_empty() {
                    self.select_result(self.results.len() - 1);
                }
            }
            KeyCode::Char('[') => {
                if self.page > 1 && !self.last_query.is_empty() {
                    self.start_search_for(self.last_query.clone(), self.page - 1);
                }
            }
            KeyCode::Char(']') => {
                if self.results.len() >= PAGE_SIZE && !self.last_query.is_empty() {
                    self.start_search_for(self.last_query.clone(), self.page + 1);
                }
            }
            KeyCode::Char(' ') => self.toggle_current(),
            KeyCode::Char('a') => self.toggle_all(),
            KeyCode::Char('d') | KeyCode::Enter => self.enqueue_downloads(),
            KeyCode::Char('Y') => self.download_current_lyric(),
            KeyCode::Char('/') => self.focus = Focus::Search,
            _ => {}
        }
    }

    fn on_jobs_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_job(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_job(1),
            KeyCode::Left | KeyCode::Char('h') => self.focus = Focus::Results,
            KeyCode::Home | KeyCode::Char('g') => {
                if !self.jobs.is_empty() {
                    self.job_state.select(Some(0));
                }
            }
            KeyCode::End | KeyCode::Char('G') => {
                if !self.jobs.is_empty() {
                    self.job_state.select(Some(self.jobs.len() - 1));
                }
            }
            KeyCode::Enter => {
                if self.current_job().is_some() {
                    self.popup = Some(Popup::JobDetail);
                }
            }
            KeyCode::Char('x') => self.cancel_current_job(),
            KeyCode::Char('R') => self.retry_current_job(),
            KeyCode::Char('p') => self.play_current_job(),
            KeyCode::Char('c') => self.clear_finished_jobs(),
            _ => {}
        }
    }

    fn on_popup_key(&mut self, key: KeyEvent) -> Action {
        let Some(popup) = self.popup.take() else {
            return Action::None;
        };
        match popup {
            Popup::Help => {
                if !matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char('?')
                ) {
                    self.popup = Some(Popup::Help);
                }
                Action::None
            }
            Popup::Login { mut index } => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => Action::None,
                KeyCode::Up | KeyCode::Char('k') => {
                    index = index.saturating_sub(1);
                    self.popup = Some(Popup::Login { index });
                    Action::None
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    index = (index + 1).min(3);
                    self.popup = Some(Popup::Login { index });
                    Action::None
                }
                KeyCode::Enter => {
                    let kind = match index {
                        0 => TuiLoginChoice::QqMusic,
                        1 => TuiLoginChoice::Wx,
                        2 => TuiLoginChoice::Qq,
                        _ => TuiLoginChoice::Netease,
                    };
                    Action::Login(kind)
                }
                _ => {
                    self.popup = Some(Popup::Login { index });
                    Action::None
                }
            },
            Popup::OutDir(mut input) => {
                match key.code {
                    KeyCode::Esc => return Action::None,
                    KeyCode::Enter => {
                        let path = util::expand_tilde(&input.text);
                        if path.as_os_str().is_empty() {
                            self.set_toast(ToastLevel::Warn, "下载目录不能为空");
                            self.popup = Some(Popup::OutDir(input));
                            return Action::None;
                        }
                        if path.exists() && !path.is_dir() {
                            self.set_toast(
                                ToastLevel::Err,
                                format!("不是目录: {}", path.display()),
                            );
                            self.popup = Some(Popup::OutDir(input));
                            return Action::None;
                        }
                        self.options.out = path.clone();
                        self.set_toast(ToastLevel::Ok, format!("下载目录: {}", path.display()));
                        return Action::None;
                    }
                    KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        input.home()
                    }
                    KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        input.end()
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        input.clear()
                    }
                    KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        input.word_backspace()
                    }
                    KeyCode::Backspace => input.backspace(),
                    KeyCode::Delete => input.delete(),
                    KeyCode::Left => input.left(),
                    KeyCode::Right => input.right(),
                    KeyCode::Home => input.home(),
                    KeyCode::End => input.end(),
                    KeyCode::Char(c)
                        if !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !key.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        input.insert(c)
                    }
                    _ => {}
                }
                self.popup = Some(Popup::OutDir(input));
                Action::None
            }
            Popup::JobDetail => {
                match key.code {
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                        return Action::None;
                    }
                    KeyCode::Char('p') => self.play_current_job(),
                    KeyCode::Char('o') => self.open_current_job_dir(),
                    KeyCode::Char('R') => {
                        self.retry_current_job();
                        return Action::None;
                    }
                    _ => {}
                }
                self.popup = Some(Popup::JobDetail);
                Action::None
            }
            Popup::ConfirmQuit => match key.code {
                KeyCode::Char('y') | KeyCode::Enter => Action::Quit,
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => Action::None,
                _ => {
                    self.popup = Some(Popup::ConfirmQuit);
                    Action::None
                }
            },
        }
    }

    // ==================== 动作 ====================

    fn start_search(&mut self, page: usize) {
        let keyword = self.input.text.trim().to_string();
        if keyword.is_empty() {
            self.set_toast(ToastLevel::Warn, "请输入歌名、歌手，或粘贴 QQ / 网易云链接");
            return;
        }
        // 支持直接粘贴网易云音乐链接，立即加入队列
        if netease::is_netease_link(&keyword) {
            if let Some(id) = netease::parse_song_id(&keyword) {
                let mid = id.to_string();
                let placeholder = Song {
                    mid: mid.clone(),
                    media_mid: mid.clone(),
                    name: format!("网易云 #{mid}"),
                    ..Default::default()
                };
                self.push_history(&keyword);
                self.enqueue_song(TuiSource::Netease, &placeholder, self.quality, false);
                self.focus = Focus::Jobs;
                self.set_toast(ToastLevel::Ok, format!("检测到网易云链接，已入队: {mid}"));
                return;
            }
        }
        // 支持直接粘贴 QQ 音乐歌曲链接，立即加入队列
        if keyword.contains("/songDetail/") || keyword.contains("songmid=") {
            let mid = util::parse_mid(&keyword);
            if !mid.is_empty() && mid.chars().all(|c| c.is_ascii_alphanumeric()) {
                let placeholder = Song {
                    mid: mid.clone(),
                    media_mid: mid.clone(),
                    name: mid.clone(),
                    ..Default::default()
                };
                self.push_history(&keyword);
                self.enqueue_song(TuiSource::Qq, &placeholder, self.quality, self.preview_only);
                self.focus = Focus::Jobs;
                self.set_toast(ToastLevel::Ok, format!("检测到 QQ 歌曲链接，已入队: {mid}"));
                return;
            }
        }
        self.push_history(&keyword);
        self.start_search_for(keyword, page);
    }

    fn push_history(&mut self, keyword: &str) {
        self.history.retain(|h| h != keyword);
        self.history.insert(0, keyword.to_string());
        if self.history.len() > 25 {
            self.history.truncate(25);
        }
    }

    fn start_search_for(&mut self, keyword: String, page: usize) {
        if self.searching {
            return;
        }
        let source = self.source;
        self.searching = true;
        self.set_toast(
            ToastLevel::Info,
            format!("正在搜索 {} 第 {page} 页…", source.label()),
        );
        let tx = self.event_sender();
        let auth = self.auth.clone();
        let ne_auth = self.netease_auth.clone();
        let proxy = self.options.proxy.clone();
        let insecure = self.options.insecure;
        let kw_clone = keyword.clone();
        thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match source {
                TuiSource::Qq => {
                    let client = QqClient::new(auth, proxy.as_deref(), insecure)?;
                    client.search_page(&keyword, PAGE_SIZE, page)
                }
                TuiSource::Netease => {
                    let client = NeteaseClient::new(ne_auth, proxy.as_deref(), insecure)?;
                    if let Some(id) = netease::parse_song_id(&keyword) {
                        return Ok(vec![netease_song_to_song(client.detail(id)?)]);
                    }
                    let list = client.search_page(&keyword, PAGE_SIZE, page)?;
                    Ok(list.into_iter().map(netease_song_to_song).collect())
                }
            }));
            let result = match result {
                Ok(Ok(songs)) => Ok(songs),
                Ok(Err(e)) => Err(format!("{e:#}")),
                Err(_) => Err("搜索线程异常退出".to_string()),
            };
            let _ = tx.send(WorkerEvent::SearchDone {
                source,
                page,
                keyword: kw_clone,
                result,
            });
        });
    }

    fn event_sender(&self) -> Sender<WorkerEvent> {
        self.event_tx.clone()
    }

    fn spawn_auth_verify(&self) {
        let tx = self.event_sender();
        let auth = self.auth.clone();
        let ne_auth = self.netease_auth.clone();
        let proxy = self.options.proxy.clone();
        let insecure = self.options.insecure;
        thread::spawn(move || {
            let qq_badge = if !auth.logged_in {
                AuthBadgeState {
                    text: "○ QQ匿名".to_string(),
                    color: FG_WARN,
                }
            } else {
                match auth.verify(proxy.as_deref(), insecure) {
                    Ok(SessionStatus::Valid { nick, vip_type, .. }) => {
                        let vip = match vip_type {
                            2 => "豪华绿钻",
                            1 => "绿钻",
                            _ => "已登录",
                        };
                        let who = if nick.is_empty() {
                            vip.to_string()
                        } else {
                            format!("{}·{}", shorten_right(&nick, 8), vip)
                        };
                        AuthBadgeState {
                            text: format!("● QQ {who}"),
                            color: ACCENT_BRIGHT,
                        }
                    }
                    Ok(SessionStatus::Invalid { code, .. }) => AuthBadgeState {
                        text: format!("✗ QQ失效({code})"),
                        color: FG_ERR,
                    },
                    Ok(SessionStatus::Anonymous) => AuthBadgeState {
                        text: "○ QQ匿名".to_string(),
                        color: FG_WARN,
                    },
                    Err(_) => AuthBadgeState {
                        text: format!("● QQ {}", util::mask(&auth.uin)),
                        color: FG_WARN,
                    },
                }
            };

            let netease_badge = if !ne_auth.logged_in() {
                AuthBadgeState {
                    text: "○ 网易匿名".to_string(),
                    color: FG_WARN,
                }
            } else {
                match NeteaseClient::new(ne_auth, proxy.as_deref(), insecure)
                    .and_then(|c| c.account())
                {
                    Ok(acc) if acc.logged_in => {
                        let who = if acc.nickname.is_empty() {
                            acc.vip_label().to_string()
                        } else {
                            format!("{}·{}", shorten_right(&acc.nickname, 8), acc.vip_label())
                        };
                        AuthBadgeState {
                            text: format!("● 网易 {who}"),
                            color: ACCENT_BRIGHT,
                        }
                    }
                    Ok(_) => AuthBadgeState {
                        text: "✗ 网易失效".to_string(),
                        color: FG_ERR,
                    },
                    Err(_) => AuthBadgeState {
                        text: "● 网易(待校验)".to_string(),
                        color: FG_WARN,
                    },
                }
            };
            let summary = format!("在线校验完成：{} | {}", qq_badge.text, netease_badge.text);
            let _ = tx.send(WorkerEvent::AuthVerified {
                qq_badge,
                netease_badge,
                summary,
            });
        });
    }

    fn refresh_auth(&mut self) {
        if let Ok(auth) = self.options.load_auth() {
            self.auth = auth;
        }
        if let Ok(ne_auth) = self.options.load_netease_auth() {
            self.netease_auth = ne_auth;
        }
        self.set_toast(ToastLevel::Info, "正在在线校验 QQ 与网易云登录态…");
        self.spawn_auth_verify();
    }

    fn download_current_lyric(&mut self) {
        let Some(idx) = self.table_state.selected() else {
            self.set_toast(ToastLevel::Warn, "请先选择一首歌曲再下载歌词");
            return;
        };
        let Some(song) = self.results.get(idx).cloned() else {
            return;
        };
        let source = self.results_source;
        let out_dir = self.options.out.clone();
        let tx = self.event_sender();
        let auth = self.auth.clone();
        let ne_auth = self.netease_auth.clone();
        let proxy = self.options.proxy.clone();
        let insecure = self.options.insecure;
        self.set_toast(ToastLevel::Info, format!("正在下载歌词: {}…", song.name));
        thread::spawn(move || {
            let res = (|| -> Result<String> {
                let data = match source {
                    TuiSource::Qq => {
                        let client = QqClient::new(auth, proxy.as_deref(), insecure)?;
                        crate::lyric::fetch(&client, &song.mid)?
                    }
                    TuiSource::Netease => {
                        let id = netease::parse_song_id(&song.mid)
                            .ok_or_else(|| anyhow::anyhow!("非法网易云 ID"))?;
                        let client = NeteaseClient::new(ne_auth, proxy.as_deref(), insecure)?;
                        client.lyric(id)?
                    }
                };
                let Some(data) = data else {
                    bail!("《{}》暂无可用歌词", song.name);
                };
                std::fs::create_dir_all(&out_dir)?;
                let artist = util::sanitize(&song.artist_str());
                let title = util::sanitize(&song.name);
                let base = if artist.is_empty() {
                    title
                } else {
                    format!("{artist} - {title}")
                };
                let target = out_dir.join(format!("{}.lrc", util::truncate_bytes(&base, 180)));
                let content = if data.lrc.ends_with('\n') {
                    data.lrc
                } else {
                    format!("{}\n", data.lrc)
                };
                std::fs::write(&target, content.as_bytes())?;
                Ok(format!(
                    "已保存歌词: {}（{} 行）",
                    target
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| target.display().to_string()),
                    data.lines.len()
                ))
            })();
            let _ = tx.send(WorkerEvent::LyricSavedManual {
                result: res.map_err(|e| format!("{e:#}")),
            });
        });
    }

    fn start_login_popup(&mut self) -> Action {
        if self.options.anon {
            self.set_toast(ToastLevel::Warn, "当前是 --anon 纯匿名模式，登录不会生效");
            return Action::None;
        }
        let default_idx = if self.source == TuiSource::Netease { 3 } else { 0 };
        self.popup = Some(Popup::Login { index: default_idx });
        Action::None
    }

    fn suspend_and_login(
        &mut self,
        terminal: &mut DefaultTerminal,
        choice: TuiLoginChoice,
    ) -> Result<()> {
        leave_terminal();
        println!();
        println!("{}", crate::ui::bold("扫码登录（完成后按 Enter 返回界面）"));
        println!();
        #[cfg(unix)]
        unsafe {
            for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
                libc::signal(sig, libc::SIG_DFL);
            }
        }

        let outcome: Result<(bool, String)> = match choice {
            TuiLoginChoice::Netease => {
                let opts = netease::login::LoginOptions {
                    timeout: Duration::from_secs(180),
                    proxy: self.options.proxy.clone(),
                    insecure: self.options.insecure,
                };
                netease::login::login(&opts).and_then(|auth| {
                    let target = self
                        .options
                        .netease_cookie_file
                        .clone()
                        .unwrap_or_else(netease::default_cookie_path);
                    netease::write_cookie_file(&target, &auth.cookie)?;
                    Ok((true, auth.cookie))
                })
            }
            qq_choice => {
                let kind = match qq_choice {
                    TuiLoginChoice::QqMusic => LoginKind::QqMusic,
                    TuiLoginChoice::Wx => LoginKind::Wx,
                    _ => LoginKind::Qq,
                };
                let opts = LoginOpts {
                    open_browser: true,
                    timeout: Duration::from_secs(180),
                    proxy: self.options.proxy.clone(),
                    insecure: self.options.insecure,
                };
                login::login(kind, &opts).map(|auth| {
                    if let Some(path) = &self.options.cookie_file {
                        let _ = write_cookie_file(path, &auth.cookie);
                    }
                    (false, auth.cookie)
                })
            }
        };

        install_signal_handlers();
        if let Err(e) = &outcome {
            eprintln!("{} {e:#}", crate::ui::err("登录失败:"));
        }
        println!();
        println!("{}", crate::ui::dim("按 Enter 返回 TUI…"));
        let mut buf = [0u8; 1];
        let _ = std::io::stdin().read(&mut buf);

        *terminal = init_terminal()?;

        match outcome {
            Ok((is_netease, _)) => {
                if let Ok(a) = self.options.load_auth() {
                    self.auth = a;
                }
                if let Ok(na) = self.options.load_netease_auth() {
                    self.netease_auth = na;
                }
                self.set_toast(
                    ToastLevel::Ok,
                    if is_netease {
                        "网易云登录成功，正在在线校验会员状态…"
                    } else {
                        "QQ 音乐登录成功，正在在线校验会员状态…"
                    },
                );
                self.spawn_auth_verify();
            }
            Err(e) => self.set_toast(ToastLevel::Err, format!("登录失败: {e:#}")),
        }
        Ok(())
    }

    fn request_quit(&mut self) -> Action {
        let active = self.jobs.iter().filter(|j| j.status.is_active()).count();
        if active > 0 {
            self.popup = Some(Popup::ConfirmQuit);
            Action::None
        } else {
            Action::Quit
        }
    }

    fn next_focus(&self) -> Focus {
        match self.focus {
            Focus::Search => Focus::Results,
            Focus::Results => Focus::Jobs,
            Focus::Jobs => Focus::Search,
        }
    }

    fn prev_focus(&self) -> Focus {
        match self.focus {
            Focus::Search => Focus::Jobs,
            Focus::Results => Focus::Search,
            Focus::Jobs => Focus::Results,
        }
    }

    fn move_result(&mut self, delta: isize) {
        if self.results.is_empty() {
            return;
        }
        let current = self.table_state.selected().unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, self.results.len() as isize - 1);
        self.table_state.select(Some(next as usize));
    }

    fn move_job(&mut self, delta: isize) {
        if self.jobs.is_empty() {
            return;
        }
        let current = self.job_state.selected().unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, self.jobs.len() as isize - 1);
        self.job_state.select(Some(next as usize));
    }

    fn select_result(&mut self, index: usize) {
        if self.results.is_empty() {
            self.table_state.select(None);
        } else {
            self.table_state
                .select(Some(index.min(self.results.len() - 1)));
        }
    }

    fn toggle_current(&mut self) {
        let Some(index) = self.table_state.selected() else {
            return;
        };
        let Some(song) = self.results.get(index) else {
            return;
        };
        let mid = song.mid.clone();
        if !self.selected.remove(&mid) {
            self.selected.insert(mid);
        }
    }

    fn toggle_all(&mut self) {
        if self.results.is_empty() {
            return;
        }
        if self.selected.len() == self.results.len() {
            self.selected.clear();
        } else {
            self.selected = self.results.iter().map(|s| s.mid.clone()).collect();
        }
    }

    fn enqueue_song(
        &mut self,
        platform: TuiSource,
        song: &Song,
        quality: Quality,
        preview_only: bool,
    ) -> bool {
        let id = self.next_job_id;
        self.next_job_id += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let eff_preview = if platform == TuiSource::Netease {
            false
        } else {
            preview_only
        };
        let job = TuiJob::new(id, platform, song, quality, eff_preview, cancel.clone());
        self.jobs.insert(0, job);
        let request = JobRequest {
            id,
            platform,
            mid: song.mid.clone(),
            name: song.name.clone(),
            artist: song.artist_str(),
            quality,
            preview_only: eff_preview,
            no_preview: self.no_preview,
            mirror: self.mirror.clone(),
            verify: self.verify,
            metadata: self.metadata,
            lyrics: self.lyrics,
            bridge: self.options.bridge.clone(),
            anon: self.options.anon,
            cookie: self.options.cookie.clone(),
            cookie_file: self.options.cookie_file.clone(),
            netease_cookie: self.options.netease_cookie.clone(),
            netease_cookie_file: self.options.netease_cookie_file.clone(),
            proxy: self.options.proxy.clone(),
            insecure: self.options.insecure,
            out: self.options.out.clone(),
            cancel,
        };
        if self.worker_tx.send(WorkerCommand::Job(request)).is_err() {
            self.set_toast(ToastLevel::Err, "下载 worker 已退出");
            return false;
        }
        self.job_state.select(Some(0));
        true
    }

    fn enqueue_downloads(&mut self) {
        let indices: Vec<usize> = if !self.selected.is_empty() {
            self.results
                .iter()
                .enumerate()
                .filter(|(_, s)| self.selected.contains(&s.mid))
                .map(|(i, _)| i)
                .collect()
        } else if let Some(i) = self.table_state.selected() {
            vec![i]
        } else {
            Vec::new()
        };
        if indices.is_empty() {
            self.set_toast(ToastLevel::Warn, "先选中歌曲（Space 选择 / ↑↓ 移动）");
            return;
        }

        let mut count = 0;
        let source = self.results_source;
        let songs: Vec<Song> = indices
            .into_iter()
            .filter_map(|i| self.results.get(i).cloned())
            .collect();
        for song in songs {
            if !self.enqueue_song(source, &song, self.quality, self.preview_only) {
                break;
            }
            count += 1;
        }

        self.selected.clear();
        if count > 0 {
            self.set_toast(
                ToastLevel::Ok,
                format!("已加入队列: {count} 首（{}）", self.quality.label()),
            );
        }
    }

    fn retry_current_job(&mut self) {
        let Some(job) = self.current_job() else {
            return;
        };
        if !matches!(job.status, JobStatus::Failed | JobStatus::Cancelled) {
            self.set_toast(ToastLevel::Warn, "只有失败或已取消的任务可以重试");
            return;
        }
        let song = Song {
            mid: job.mid.clone(),
            media_mid: job.mid.clone(),
            name: job.name.clone(),
            artists: if job.artist.is_empty() {
                Vec::new()
            } else {
                job.artist.split('/').map(str::to_string).collect()
            },
            ..Default::default()
        };
        let platform = job.platform;
        let q = job.requested_quality;
        let p = job.requested_preview;
        let name = job.name.clone();
        if self.enqueue_song(platform, &song, q, p) {
            self.set_toast(ToastLevel::Ok, format!("已重新入队: {name}（{}）", q.label()));
        }
    }

    fn current_job(&self) -> Option<&TuiJob> {
        self.job_state.selected().and_then(|i| self.jobs.get(i))
    }

    fn current_job_mut(&mut self) -> Option<&mut TuiJob> {
        self.job_state
            .selected()
            .and_then(move |i| self.jobs.get_mut(i))
    }

    fn cancel_current_job(&mut self) {
        let (name, status) = match self.current_job_mut() {
            Some(job) if job.status.can_cancel() => {
                job.cancel.store(true, Ordering::Relaxed);
                (job.display_name(), job.status)
            }
            Some(job) => (job.display_name(), job.status),
            None => return,
        };
        match status {
            JobStatus::Verifying => self.set_toast(
                ToastLevel::Info,
                format!("{name} 已下载完成，正在校验，无法取消"),
            ),
            JobStatus::Queued | JobStatus::Resolving | JobStatus::Downloading => {
                self.set_toast(ToastLevel::Info, format!("正在取消: {name}"))
            }
            _ => self.set_toast(ToastLevel::Info, "该任务已经结束"),
        }
    }

    fn play_current_job(&mut self) {
        let Some(job) = self.current_job() else {
            return;
        };
        if job.status != JobStatus::Done {
            self.set_toast(ToastLevel::Warn, "只有已完成的任务可以播放");
            return;
        }
        let Some(path) = job.path.clone() else {
            return;
        };
        match util::spawn_player(&path) {
            Ok(player) => self.set_toast(
                ToastLevel::Ok,
                format!("正在用 {player} 播放: {}", path.display()),
            ),
            Err(e) => self.set_toast(ToastLevel::Err, format!("播放失败: {e:#}")),
        }
    }

    fn open_current_job_dir(&mut self) {
        let Some(path) = self.current_job().and_then(|j| j.path.clone()) else {
            return;
        };
        let dir = path.parent().unwrap_or(&path).to_path_buf();
        match util::open_path(&dir) {
            Ok(()) => self.set_toast(ToastLevel::Ok, format!("已打开: {}", dir.display())),
            Err(e) => self.set_toast(ToastLevel::Err, format!("打开目录失败: {e:#}")),
        }
    }

    fn clear_finished_jobs(&mut self) {
        let before = self.jobs.len();
        self.jobs.retain(|j| !j.status.is_terminal());
        if self.jobs.len() != before {
            self.job_state
                .select(if self.jobs.is_empty() { None } else { Some(0) });
            self.set_toast(
                ToastLevel::Info,
                format!("已清理 {} 个结束的任务", before - self.jobs.len()),
            );
        }
    }

    // ==================== 绘制 ====================

    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        fill_bg(frame, area, BG);
        if area.width < 52 || area.height < 16 {
            let msg = Paragraph::new(vec![
                Line::from(Span::styled(
                    "终端窗口太小",
                    Style::default().fg(FG_WARN).add_modifier(Modifier::BOLD),
                )),
                Line::from(format!(
                    "当前 {}x{}，至少需要 52x16",
                    area.width, area.height
                )),
                Line::from(Span::styled("Ctrl+C 退出", Style::default().fg(FG_DIM))),
            ])
            .style(Style::default().fg(FG))
            .alignment(Alignment::Center)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(BORDER_IDLE)),
            );
            frame.render_widget(msg, area);
            return;
        }

        let [header, input, main, status, footer] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Length(3),
            Constraint::Min(6),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);

        self.areas.search = input;
        self.draw_header(frame, header);
        self.draw_input(frame, input);

        if area.width >= 102 {
            let [left, right] =
                Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)])
                    .areas(main);
            self.areas.results = left;
            self.areas.jobs = right;
            self.draw_results(frame, left);
            self.draw_jobs(frame, right);
        } else {
            let [top, bottom] =
                Layout::vertical([Constraint::Percentage(56), Constraint::Percentage(44)])
                    .areas(main);
            self.areas.results = top;
            self.areas.jobs = bottom;
            self.draw_results(frame, top);
            self.draw_jobs(frame, bottom);
        }

        self.draw_status(frame, status);
        self.draw_footer(frame, footer);

        match &self.popup {
            Some(Popup::Help) => self.draw_help(frame, area),
            Some(Popup::Login { index }) => self.draw_login(frame, area, *index),
            Some(Popup::OutDir(_)) => self.draw_outdir(frame, area),
            Some(Popup::JobDetail) => self.draw_job_detail(frame, area),
            Some(Popup::ConfirmQuit) => self.draw_confirm_quit(frame, area),
            None => {}
        }
    }

    fn draw_header(&self, frame: &mut Frame, area: Rect) {
        fill_bg(frame, area, BG_HEADER);
        let [row1, row2] =
            Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);

        let right_w = (area.width / 4).clamp(16, 34);
        let [left1, right1] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(right_w)]).areas(row1);

        let (src_fg, src_bg) = match self.source {
            TuiSource::Qq => (Color::Rgb(8, 22, 16), ACCENT),
            TuiSource::Netease => (Color::Rgb(255, 240, 240), Color::Rgb(198, 52, 62)),
        };
        let mut brand_spans = vec![
            Span::styled(
                format!(" ♫ {} ", self.source.label()),
                Style::default()
                    .fg(src_fg)
                    .bg(src_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
        ];
        let active_badge = match self.source {
            TuiSource::Qq => &self.qq_badge,
            TuiSource::Netease => &self.netease_badge,
        };
        brand_spans.push(pill(&active_badge.text, active_badge.color, BG_PILL));
        brand_spans.push(Span::raw(" "));
        let q_color = match self.quality {
            Quality::Flac => FG_FLAC,
            Quality::Mp3_320 => ACCENT_BRIGHT,
            Quality::Mp3_128 => FG_CYAN,
        };
        brand_spans.push(pill(self.quality.label(), q_color, BG_PILL));
        if self.source == TuiSource::Qq {
            brand_spans.push(Span::raw(" "));
            brand_spans.push(pill(&format!("镜像:{}", self.mirror), FG_CYAN, BG_PILL));
            if self.preview_only {
                brand_spans.push(Span::raw(" "));
                brand_spans.push(pill("60s试听", FG_WARN, BG_PILL));
            } else if self.no_preview {
                brand_spans.push(Span::raw(" "));
                brand_spans.push(pill("禁试听", FG_DIM, BG_PILL));
            }
            if self.options.bridge.is_some() {
                brand_spans.push(Span::raw(" "));
                brand_spans.push(pill("票据桥", FG_FLAC, BG_PILL));
            }
        }
        if !self.verify {
            brand_spans.push(Span::raw(" "));
            brand_spans.push(pill("免校验", FG_DIM, BG_PILL));
        }
        brand_spans.push(Span::raw(" "));
        brand_spans.push(pill(
            if self.metadata { "元数据" } else { "无元数据" },
            if self.metadata { ACCENT_BRIGHT } else { FG_DIM },
            BG_PILL,
        ));
        brand_spans.push(Span::raw(" "));
        brand_spans.push(pill(
            if self.lyrics { "LRC" } else { "无LRC" },
            if self.lyrics { FG_CYAN } else { FG_DIM },
            BG_PILL,
        ));
        if self.searching || self.jobs.iter().any(|j| j.status.is_active()) {
            brand_spans.push(Span::styled(
                format!("  {}", SPINNER[self.spin % SPINNER.len()]),
                Style::default().fg(ACCENT_BRIGHT),
            ));
        }
        frame.render_widget(Paragraph::new(Line::from(brand_spans)), left1);

        let dir = self.options.out.display().to_string();
        let dir = shorten_left(&dir, right1.width.saturating_sub(6) as usize);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("目录 ", Style::default().fg(FG_DIM)),
                Span::styled(format!("{dir} "), Style::default().fg(FG_SOFT)),
            ]))
            .alignment(Alignment::Right),
            right1,
        );

        // 第二行：精致分隔线 + 区域焦点标签
        let active = self.jobs.iter().filter(|j| j.status.is_active()).count();
        let done = self
            .jobs
            .iter()
            .filter(|j| j.status == JobStatus::Done)
            .count();
        let mut tab_spans = vec![Span::raw(" ")];
        for (idx, (f, label)) in [
            (Focus::Search, "1 搜索"),
            (Focus::Results, "2 结果"),
            (Focus::Jobs, "3 队列"),
        ]
        .iter()
        .enumerate()
        {
            if idx > 0 {
                tab_spans.push(Span::styled(" · ", Style::default().fg(BORDER_IDLE)));
            }
            if self.focus == *f {
                tab_spans.push(Span::styled(
                    format!("▸ {label}"),
                    Style::default()
                        .fg(ACCENT_BRIGHT)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                tab_spans.push(Span::styled(*label, Style::default().fg(FG_DIM)));
            }
        }
        let [left2, right2] =
            Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
                .areas(row2);
        frame.render_widget(Paragraph::new(Line::from(tab_spans)), left2);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!("已选 {}  ", self.selected.len()),
                    Style::default().fg(if self.selected.is_empty() {
                        FG_DIM
                    } else {
                        ACCENT_BRIGHT
                    }),
                ),
                Span::styled(
                    format!("进行中 {active}  "),
                    Style::default().fg(if active > 0 { FG_CYAN } else { FG_DIM }),
                ),
                Span::styled(
                    format!("完成 {done} "),
                    Style::default().fg(if done > 0 { ACCENT } else { FG_DIM }),
                ),
            ]))
            .alignment(Alignment::Right),
            right2,
        );
    }

    fn draw_input(&self, frame: &mut Frame, area: Rect) {
        let focused = self.focus == Focus::Search;
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .style(Style::default().bg(BG_SURFACE))
            .border_style(if focused {
                Style::default().fg(ACCENT)
            } else {
                Style::default().fg(BORDER_IDLE)
            })
            .title(Line::from(vec![
                Span::styled(
                    format!(" ⌕ 搜索 [{}] ", self.source.label()),
                    Style::default()
                        .fg(if self.source == TuiSource::Netease {
                            FG_NETEASE
                        } else if focused {
                            ACCENT_BRIGHT
                        } else {
                            FG_SOFT
                        })
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    if focused {
                        "Enter 搜索 · ↑↓ 历史 · Esc 离开 "
                    } else {
                        "/ 聚焦 "
                    },
                    Style::default().fg(FG_DIM),
                ),
            ]));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let width = inner.width as usize;
        if width == 0 {
            return;
        }
        if self.input.text.is_empty() {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    "输入歌名 / 歌手，或粘贴 QQ / 网易云歌曲链接（s 切换曲库）",
                    Style::default().fg(FG_DIM),
                )),
                inner,
            );
            if focused && self.popup.is_none() {
                frame.set_cursor_position((inner.x, inner.y));
            }
            return;
        }

        let cursor_cols = self.input.text[..self.input.cursor].width();
        let scroll = cursor_cols.saturating_sub(width.saturating_sub(1));
        let visible = display_slice_scrolled(&self.input.text, scroll, width);
        frame.render_widget(
            Paragraph::new(visible).style(Style::default().fg(FG)),
            inner,
        );
        if focused && self.popup.is_none() {
            let x = inner.x + (cursor_cols - scroll).min(width.saturating_sub(1)) as u16;
            frame.set_cursor_position((x, inner.y));
        }
    }

    fn draw_results(&mut self, frame: &mut Frame, area: Rect) {
        let focused = self.focus == Focus::Results;
        let title = if self.searching {
            format!(
                " 搜索结果  {} 搜索中… ",
                SPINNER[self.spin % SPINNER.len()]
            )
        } else if self.results.is_empty() {
            " 搜索结果 ".to_string()
        } else if self.selected.is_empty() {
            format!(
                " 搜索结果 · 第 {} 页 · {} 首 ",
                self.page,
                self.results.len()
            )
        } else {
            format!(
                " 搜索结果 · 第 {} 页 · {} 首 · 已选 {} ",
                self.page,
                self.results.len(),
                self.selected.len()
            )
        };
        let block = panel_block(title, focused);
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if self.results.is_empty() {
            self.areas.results_rows = Rect::default();
            let lines = if self.searching {
                vec![
                    Line::from(""),
                    Line::from(Span::styled(
                        format!("{} 正在向曲库检索…", SPINNER[self.spin % SPINNER.len()]),
                        Style::default().fg(ACCENT_BRIGHT),
                    )),
                ]
            } else {
                vec![
                    Line::from(""),
                    Line::from(Span::styled(
                        "♪  探索与发现音乐",
                        Style::default()
                            .fg(FG_SOFT)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        "在上方搜索框输入歌名或「歌名 歌手」按 Enter",
                        Style::default().fg(FG_DIM),
                    )),
                    Line::from(Span::styled(
                        "支持 Space 多选 · a 全选 · d/Enter 入队 · [ ] 翻页",
                        Style::default().fg(FG_DIM),
                    )),
                ]
            };
            frame.render_widget(
                Paragraph::new(lines)
                    .alignment(Alignment::Center)
                    .wrap(Wrap { trim: true }),
                inner,
            );
            return;
        }

        // 底部留 1 行做当前光标歌曲详情摘要条
        let (table_area, info_area) = if inner.height >= 5 {
            let [t, info] =
                Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(inner);
            (t, Some(info))
        } else {
            (inner, None)
        };
        self.areas.results_rows = table_area;

        let show_album = table_area.width >= 82;
        let show_id = table_area.width >= 68;
        let mut widths = vec![
            Constraint::Length(2),
            Constraint::Length(3),
            Constraint::Min(14),
            Constraint::Length(if table_area.width >= 76 { 14 } else { 10 }),
        ];
        if show_album {
            widths.push(Constraint::Length(15));
        }
        widths.push(Constraint::Length(5));
        widths.push(Constraint::Length(6));
        if show_id {
            widths.push(Constraint::Length(14));
        }

        let mut header_cells = vec!["", "#", "歌名", "歌手"];
        if show_album {
            header_cells.push("专辑");
        }
        header_cells.push("时长");
        header_cells.push("最高");
        if show_id {
            header_cells.push("歌曲ID");
        }
        let header = Row::new(header_cells)
            .style(
                Style::default()
                    .fg(FG_DIM)
                    .bg(BG_HEADER)
                    .add_modifier(Modifier::BOLD),
            )
            .height(1);

        let rows: Vec<Row> = self
            .results
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let selected = self.selected.contains(&s.mid);
                let mut cells = vec![
                    ratatui::widgets::Cell::from(if selected { "◉" } else { "○" })
                        .style(Style::default().fg(if selected { ACCENT_BRIGHT } else { FG_DIM })),
                    ratatui::widgets::Cell::from(format!("{:>2}", i + 1))
                        .style(Style::default().fg(FG_DIM)),
                    ratatui::widgets::Cell::from(s.name.clone()),
                    ratatui::widgets::Cell::from(s.artist_str())
                        .style(Style::default().fg(FG_SOFT)),
                ];
                if show_album {
                    cells.push(
                        ratatui::widgets::Cell::from(s.album.clone())
                            .style(Style::default().fg(FG_DIM)),
                    );
                }
                cells.push(
                    ratatui::widgets::Cell::from(s.duration_str())
                        .style(Style::default().fg(FG_DIM)),
                );
                let (badge, b_style) = best_quality_badge(s);
                cells.push(ratatui::widgets::Cell::from(badge).style(b_style));
                if show_id {
                    cells.push(
                        ratatui::widgets::Cell::from(s.mid.clone())
                            .style(Style::default().fg(FG_DIM)),
                    );
                }
                let base_bg = if selected {
                    Color::Rgb(19, 39, 31)
                } else {
                    BG_SURFACE
                };
                Row::new(cells).style(
                    Style::default()
                        .fg(if selected { ACCENT_BRIGHT } else { FG })
                        .bg(base_bg),
                )
            })
            .collect();

        let table = Table::new(rows, widths)
            .header(header)
            .column_spacing(1)
            .row_highlight_style(
                Style::default()
                    .bg(BG_SELECTED)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▸ ");
        frame.render_stateful_widget(table, table_area, &mut self.table_state);

        // 右侧滚动条
        let mut sb_state = ScrollbarState::new(self.results.len())
            .position(self.table_state.selected().unwrap_or(0));
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .thumb_symbol("┃")
                .track_symbol(Some("│"))
                .style(Style::default().fg(BORDER_IDLE))
                .thumb_style(Style::default().fg(if focused { ACCENT } else { ACCENT_DIM })),
            area.inner(Margin {
                vertical: 1,
                horizontal: 0,
            }),
            &mut sb_state,
        );

        // 光标行歌曲音质体积详情条
        if let (Some(info_rect), Some(idx)) = (info_area, self.table_state.selected()) {
            if let Some(song) = self.results.get(idx) {
                let mut sizes = Vec::new();
                if song.size_128 > 0 {
                    sizes.push(format!("128k:{}", util::human_bytes(song.size_128)));
                }
                if song.size_320 > 0 {
                    sizes.push(format!("320k:{}", util::human_bytes(song.size_320)));
                }
                if song.size_flac > 0 {
                    sizes.push(format!("FLAC:{}", util::human_bytes(song.size_flac)));
                }
                let size_str = if sizes.is_empty() {
                    "入队时探测体积".to_string()
                } else {
                    sizes.join(" · ")
                };
                let album = if song.album.is_empty() {
                    "-".to_string()
                } else {
                    song.album.clone()
                };
                let summary = format!(" 专辑: {album}  |  {size_str}");
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        shorten_right(&summary, info_rect.width as usize),
                        Style::default().fg(FG_DIM).bg(BG_HEADER),
                    ))
                    .style(Style::default().bg(BG_HEADER)),
                    info_rect,
                );
            }
        }
    }

    fn draw_jobs(&mut self, frame: &mut Frame, area: Rect) {
        let focused = self.focus == Focus::Jobs;
        let active = self.jobs.iter().filter(|j| j.status.is_active()).count();
        let failed = self
            .jobs
            .iter()
            .filter(|j| j.status == JobStatus::Failed)
            .count();
        let title = if active > 0 {
            format!(
                " 下载队列 · {} 进行中 / 共 {} ",
                active,
                self.jobs.len()
            )
        } else if failed > 0 {
            format!(" 下载队列 · 共 {} · {} 失败 ", self.jobs.len(), failed)
        } else {
            format!(" 下载队列 · {} 个 ", self.jobs.len())
        };
        let block = panel_block(title, focused);
        let inner = block.inner(area);
        self.areas.jobs_inner = inner;
        frame.render_widget(block, area);

        if self.jobs.is_empty() {
            frame.render_widget(
                Paragraph::new(vec![
                    Line::from(""),
                    Line::from(Span::styled(
                        "队列是空的",
                        Style::default().fg(FG_SOFT).add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        "在搜索结果里按 d 或 Enter 入队",
                        Style::default().fg(FG_DIM),
                    )),
                    Line::from(Span::styled(
                        "支持断点续传 · 完成后按 p 播放",
                        Style::default().fg(FG_DIM),
                    )),
                ])
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: true }),
                inner,
            );
            return;
        }

        let bar_width = (inner.width as usize).saturating_sub(36).clamp(8, 18);
        let items: Vec<ListItem> = self
            .jobs
            .iter()
            .map(|job| {
                let (icon, color) = match job.status {
                    JobStatus::Queued => ("◌", FG_DIM),
                    JobStatus::Resolving => (SPINNER[self.spin % SPINNER.len()], FG_CYAN),
                    JobStatus::Downloading => (SPINNER[self.spin % SPINNER.len()], ACCENT_BRIGHT),
                    JobStatus::Verifying => (SPINNER[self.spin % SPINNER.len()], FG_CYAN),
                    JobStatus::Done => ("✓", ACCENT_BRIGHT),
                    JobStatus::Failed => ("✗", FG_ERR),
                    JobStatus::Cancelled => ("⊘", FG_WARN),
                };
                let quality = job.quality.label();
                let mut line1 = vec![
                    Span::styled(format!("{icon} "), Style::default().fg(color)),
                    Span::styled(format!("#{:02} ", job.id), Style::default().fg(FG_DIM)),
                    Span::styled(
                        job.display_name(),
                        Style::default()
                            .fg(
                                if job.status.is_terminal() && job.status != JobStatus::Done {
                                    FG_DIM
                                } else {
                                    FG
                                },
                            )
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("  {quality}{}", if job.preview { " 试听" } else { "" }),
                        Style::default().fg(if job.preview { FG_WARN } else { FG_DIM }),
                    ),
                ];
                if job.status == JobStatus::Done {
                    if let Some(v) = job.verified {
                        line1.push(Span::styled(
                            format!("  {v:.0}s ✓"),
                            Style::default().fg(ACCENT),
                        ));
                    }
                }
                let line2 = job_detail_line(job, bar_width);
                ListItem::new(vec![Line::from(line1), line2])
            })
            .collect();

        let list = List::new(items)
            .highlight_style(Style::default().bg(BG_SELECTED))
            .highlight_symbol("▌ ");
        frame.render_stateful_widget(list, inner, &mut self.job_state);

        let mut sb_state = ScrollbarState::new(self.jobs.len())
            .position(self.job_state.selected().unwrap_or(0));
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .thumb_symbol("┃")
                .track_symbol(Some("│"))
                .style(Style::default().fg(BORDER_IDLE))
                .thumb_style(Style::default().fg(if focused { ACCENT } else { ACCENT_DIM })),
            area.inner(Margin {
                vertical: 1,
                horizontal: 0,
            }),
            &mut sb_state,
        );
    }

    fn draw_status(&self, frame: &mut Frame, area: Rect) {
        let (icon, text, color) = if let Some(toast) = &self.toast {
            if toast.until > Instant::now() {
                match toast.level {
                    ToastLevel::Info => ("ℹ ", toast.text.clone(), FG_CYAN),
                    ToastLevel::Ok => ("✓ ", toast.text.clone(), ACCENT_BRIGHT),
                    ToastLevel::Warn => ("! ", toast.text.clone(), FG_WARN),
                    ToastLevel::Err => ("✗ ", toast.text.clone(), FG_ERR),
                }
            } else {
                ("· ", self.last_hint.clone(), FG_DIM)
            }
        } else {
            ("· ", self.last_hint.clone(), FG_DIM)
        };
        let full = format!(" {icon}{text}");
        let trimmed = shorten_right(&full, area.width as usize);
        frame.render_widget(
            Paragraph::new(Span::styled(
                trimmed,
                Style::default()
                    .fg(color)
                    .add_modifier(if color == FG_DIM {
                        Modifier::empty()
                    } else {
                        Modifier::BOLD
                    }),
            )),
            area,
        );
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        fill_bg(frame, area, BG_HEADER);
        let hints: &[(&str, &str)] = match self.focus {
            Focus::Search => &[
                ("Enter", "搜索/直链入队"),
                ("↑↓", "历史"),
                ("Ctrl+U", "清空"),
                ("Tab", "结果"),
                ("Esc", "离开"),
                ("?", "帮助"),
            ],
            Focus::Results => &[
                ("s", "切曲库"),
                ("Space", "勾选"),
                ("d/Enter", "下载"),
                ("Y", "下歌词"),
                ("[ ]", "翻页"),
                ("t", "音质"),
                ("L", "登录"),
                ("r", "校验"),
                ("?", "帮助"),
                ("q", "退出"),
            ],
            Focus::Jobs => &[
                ("Enter", "详情"),
                ("p", "播放"),
                ("x", "取消"),
                ("R", "重试"),
                ("c", "清理"),
                ("t", "音质"),
                ("L", "登录"),
                ("?", "帮助"),
                ("q", "退出"),
            ],
        };
        let mut spans = vec![Span::raw(" ")];
        for (i, (k, desc)) in hints.iter().enumerate() {
            if i > 0 {
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled(
                format!(" {k} "),
                Style::default()
                    .fg(ACCENT_BRIGHT)
                    .bg(BG_KEYCAP)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(format!(" {desc}"), Style::default().fg(FG_DIM)));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    // ==================== 弹窗 ====================

    fn draw_help(&self, frame: &mut Frame, area: Rect) {
        let popup = centered_rect(area, 82, 92);
        frame.render_widget(Clear, popup);
        fill_bg(frame, popup, BG_SURFACE);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(Style::default().fg(ACCENT))
            .title(Span::styled(
                " 帮助 · 快捷键与交互 ",
                Style::default()
                    .fg(ACCENT_BRIGHT)
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);

        let lines = vec![
            Line::from(Span::styled(
                "搜索与结果",
                Style::default()
                    .fg(ACCENT_BRIGHT)
                    .add_modifier(Modifier::BOLD),
            )),
            help_row("/", "聚焦搜索框（支持粘贴 QQ音乐链接直接入队）"),
            help_row("↑ / ↓", "搜索框内切换历史记录；列表内上下移动"),
            help_row("[ / ]", "搜索结果上一页 / 下一页"),
            help_row("Space / a", "勾选当前歌曲 / 全选或取消全选"),
            help_row("d / Enter", "下载选中歌曲（未勾选时下载光标行）"),
            help_row("鼠标", "单击聚焦/选择，再次单击或右键勾选，滚轮翻阅"),
            Line::from(""),
            Line::from(Span::styled(
                "下载队列",
                Style::default()
                    .fg(ACCENT_BRIGHT)
                    .add_modifier(Modifier::BOLD),
            )),
            help_row("Tab / 1 2 3", "在搜索、结果、队列之间快速切换（h/l 左右切）"),
            help_row("Enter", "查看任务详情（详情里 p 播放、o 打开目录、R 重试）"),
            help_row("x / R", "取消进行中的任务（保留 .part）/ 重试失败任务"),
            help_row("p / c", "播放已完成文件（ffplay/mpv）/ 清理已结束任务"),
            Line::from(""),
            Line::from(Span::styled(
                "全局设置",
                Style::default()
                    .fg(ACCENT_BRIGHT)
                    .add_modifier(Modifier::BOLD),
            )),
            help_row("s / Y", "切换曲库（QQ音乐 ⇄ 网易云）/ 单独下载当前曲目 .lrc 歌词"),
            help_row("t / m", "切换音质（128→320→FLAC）/ QQ 匿名镜像源"),
            help_row("v / f / V", "仅试听 60s / 禁止回落试听 / 开关时长校验"),
            help_row("M / y", "开关写入元数据（标签+封面）/ 下载逐行歌词 (.lrc)"),
            help_row("L / r / o", "扫码登录（含网易云）/ 在线校验登录态 / 修改下载目录"),
            help_row("q / Ctrl+C", "退出（有任务进行中时会确认）/ 立即退出"),
            Line::from(""),
            Line::from(Span::styled(
                "Esc / Enter / q 关闭帮助",
                Style::default().fg(FG_DIM),
            )),
        ];
        frame.render_widget(
            Paragraph::new(lines)
                .style(Style::default().fg(FG_SOFT))
                .wrap(Wrap { trim: false }),
            inner,
        );
    }

    fn draw_login(&self, frame: &mut Frame, area: Rect, index: usize) {
        let popup = centered_rect(area, 60, 44);
        frame.render_widget(Clear, popup);
        fill_bg(frame, popup, BG_SURFACE);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(Style::default().fg(ACCENT))
            .title(Span::styled(
                " 扫码登录 ",
                Style::default()
                    .fg(ACCENT_BRIGHT)
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);

        let options = [
            ("QQ音乐 App 扫码", "推荐 · 同一个码也支持手机 QQ / 微信"),
            ("微信扫码", "open.weixin.qq.com"),
            ("QQ 扫码", "手机 QQ 扫一扫"),
            ("网易云音乐 App 扫码", "music.163.com · 解锁黑胶 VIP 320k / FLAC"),
        ];
        let mut lines = vec![Line::from(Span::styled(
            "登录后，VIP 曲目可走账号直链（320k / FLAC）。",
            Style::default().fg(FG_DIM),
        ))];
        lines.push(Line::from(""));
        for (i, (name, hint)) in options.iter().enumerate() {
            let selected = i == index;
            lines.push(Line::from(vec![
                Span::styled(
                    if selected { "▸ " } else { "  " },
                    Style::default().fg(ACCENT_BRIGHT),
                ),
                Span::styled(
                    *name,
                    if selected {
                        Style::default()
                            .fg(ACCENT_BRIGHT)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(FG)
                    },
                ),
                Span::styled(format!("  {hint}"), Style::default().fg(FG_DIM)),
            ]));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "↑↓ 选择 · Enter 开始 · Esc 取消",
            Style::default().fg(FG_DIM),
        )));
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }

    fn draw_outdir(&self, frame: &mut Frame, area: Rect) {
        let popup = centered_rect(area, 70, 32);
        frame.render_widget(Clear, popup);
        fill_bg(frame, popup, BG_SURFACE);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(Style::default().fg(ACCENT))
            .title(Span::styled(
                " 设置下载目录 ",
                Style::default()
                    .fg(ACCENT_BRIGHT)
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);

        let input = match &self.popup {
            Some(Popup::OutDir(input)) => input,
            _ => return,
        };
        let width = inner.width as usize;
        let cursor_cols = input.text[..input.cursor].width();
        let scroll = cursor_cols.saturating_sub(width.saturating_sub(1));
        let visible = display_slice_scrolled(&input.text, scroll, width);
        frame.render_widget(
            Paragraph::new(visible).style(Style::default().fg(FG)),
            inner,
        );
        if inner.height > 2 {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    "支持 ~ 展开；Enter 确认 · Esc 取消",
                    Style::default().fg(FG_DIM),
                )),
                Rect {
                    x: inner.x,
                    y: inner.y + inner.height - 1,
                    width: inner.width,
                    height: 1,
                },
            );
        }
        let x = inner.x + (cursor_cols - scroll).min(width.saturating_sub(1)) as u16;
        frame.set_cursor_position((x, inner.y));
    }

    fn draw_job_detail(&self, frame: &mut Frame, area: Rect) {
        let Some(job) = self.current_job() else {
            return;
        };
        let popup = centered_rect(area, 78, 82);
        frame.render_widget(Clear, popup);
        fill_bg(frame, popup, BG_SURFACE);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(Style::default().fg(ACCENT))
            .title(Span::styled(
                format!(" 任务 #{} · 详情 ", job.id),
                Style::default()
                    .fg(ACCENT_BRIGHT)
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);

        let (status_text, color) = match job.status {
            JobStatus::Queued => ("等待中", FG_DIM),
            JobStatus::Resolving => ("解析地址中", FG_CYAN),
            JobStatus::Downloading => ("下载中", ACCENT_BRIGHT),
            JobStatus::Verifying => ("校验中", FG_CYAN),
            JobStatus::Done => ("完成", ACCENT_BRIGHT),
            JobStatus::Failed => ("失败", FG_ERR),
            JobStatus::Cancelled => ("已取消", FG_WARN),
        };
        let mut lines = vec![
            Line::from(Span::styled(
                job.display_name(),
                Style::default().fg(FG).add_modifier(Modifier::BOLD),
            )),
            Line::from(vec![
                Span::styled("状态: ", Style::default().fg(FG_DIM)),
                Span::styled(status_text, Style::default().fg(color)),
                Span::styled(
                    format!("  ·  {}", job.quality.label()),
                    Style::default().fg(FG_SOFT),
                ),
                if job.preview {
                    Span::styled("  ·  官方试听", Style::default().fg(FG_WARN))
                } else {
                    Span::raw("")
                },
            ]),
            Line::from(vec![
                Span::styled("歌曲ID: ", Style::default().fg(FG_DIM)),
                Span::styled(job.mid.clone(), Style::default().fg(FG_CYAN)),
            ]),
        ];
        if !job.source.is_empty() {
            lines.push(Line::from(vec![
                Span::styled("来源: ", Style::default().fg(FG_DIM)),
                Span::styled(job.source.clone(), Style::default().fg(FG_SOFT)),
            ]));
        }
        if job.total > 0 {
            lines.push(Line::from(format!(
                "进度: {} / {}  ({:.0}%)  {}",
                util::human_bytes(job.downloaded),
                util::human_bytes(job.total),
                job.ratio().unwrap_or(0.0) * 100.0,
                util::human_speed(job.speed)
            )));
        }
        if let Some(path) = &job.path {
            lines.push(Line::from(vec![
                Span::styled("文件: ", Style::default().fg(FG_DIM)),
                Span::styled(path.display().to_string(), Style::default().fg(FG_SOFT)),
            ]));
        }
        if let Some(url) = &job.url {
            lines.push(Line::from(vec![
                Span::styled("直链: ", Style::default().fg(FG_DIM)),
                Span::styled(url.clone(), Style::default().fg(FG_DIM)),
            ]));
            lines.push(Line::from(Span::styled(
                "      直链约 2 小时有效，请勿公开分享",
                Style::default().fg(FG_DIM),
            )));
        }
        if let Some(v) = job.verified {
            lines.push(Line::from(vec![
                Span::styled("时长校验: ", Style::default().fg(FG_DIM)),
                Span::styled(format!("{v:.1}s ✓"), Style::default().fg(ACCENT_BRIGHT)),
            ]));
        }
        if job.metadata_written {
            lines.push(Line::from(vec![
                Span::styled("元数据: ", Style::default().fg(FG_DIM)),
                Span::styled("已写入标签与封面 ✓", Style::default().fg(ACCENT_BRIGHT)),
            ]));
        }
        if let Some(lrc) = &job.lyric_path {
            let line_note = if job.lyric_lines > 0 {
                format!("（{} 行）", job.lyric_lines)
            } else {
                String::new()
            };
            lines.push(Line::from(vec![
                Span::styled("逐行歌词: ", Style::default().fg(FG_DIM)),
                Span::styled(
                    format!("{}{line_note}", lrc.display()),
                    Style::default().fg(FG_CYAN),
                ),
            ]));
        }
        if let Some(err) = &job.error {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                err.clone(),
                Style::default().fg(FG_ERR),
            )));
        }
        if !job.messages.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "过程日志",
                Style::default().fg(FG_SOFT).add_modifier(Modifier::BOLD),
            )));
            for message in job.messages.iter().rev().take(12).rev() {
                lines.push(Line::from(Span::styled(
                    format!("  {message}"),
                    Style::default().fg(FG_DIM),
                )));
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "p 播放 · o 打开目录 · R 重试 · Esc 关闭",
            Style::default().fg(FG_DIM),
        )));
        frame.render_widget(
            Paragraph::new(lines)
                .style(Style::default().fg(FG_SOFT))
                .wrap(Wrap { trim: false }),
            inner,
        );
    }

    fn draw_confirm_quit(&self, frame: &mut Frame, area: Rect) {
        let active = self.jobs.iter().filter(|j| j.status.is_active()).count();
        let popup = centered_rect(area, 56, 30);
        frame.render_widget(Clear, popup);
        fill_bg(frame, popup, BG_SURFACE);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(FG_WARN))
            .title(Span::styled(
                " 确认退出 ",
                Style::default().fg(FG_WARN).add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from(format!("还有 {active} 个任务未完成。")),
                Line::from(Span::styled(
                    "退出会中断下载；.part 文件会保留，下次可续传。",
                    Style::default().fg(FG_DIM),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "y / Enter 退出 · n / Esc 返回",
                    Style::default().fg(FG_WARN).add_modifier(Modifier::BOLD),
                )),
            ])
            .style(Style::default().fg(FG))
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
            inner,
        );
    }
}

enum Action {
    None,
    Quit,
    Login(TuiLoginChoice),
}

// ==================== 小工具 ====================

fn pill(text: &str, fg: Color, bg: Color) -> Span<'static> {
    Span::styled(format!(" {text} "), Style::default().fg(fg).bg(bg))
}

fn help_row(key: &'static str, desc: &'static str) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("  {key:<12}"),
            Style::default()
                .fg(ACCENT_BRIGHT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(desc, Style::default().fg(FG_SOFT)),
    ])
}

fn best_quality_badge(song: &Song) -> (&'static str, Style) {
    if song.size_flac > 0 {
        ("FLAC", Style::default().fg(FG_FLAC).add_modifier(Modifier::BOLD))
    } else if song.size_320 > 0 {
        ("320k", Style::default().fg(ACCENT_BRIGHT))
    } else if song.size_128 > 0 {
        ("128k", Style::default().fg(FG_CYAN))
    } else {
        ("-", Style::default().fg(FG_DIM))
    }
}

fn panel_block(title: String, focused: bool) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(Style::default().bg(BG_SURFACE))
        .border_style(if focused {
            Style::default().fg(ACCENT)
        } else {
            Style::default().fg(BORDER_IDLE)
        })
        .title(Span::styled(
            title,
            Style::default()
                .fg(if focused { ACCENT_BRIGHT } else { FG_SOFT })
                .add_modifier(Modifier::BOLD),
        ))
}

fn next_mirror(current: &str) -> String {
    let i = crate::mirror::POLICIES
        .iter()
        .position(|p| *p == current)
        .unwrap_or(0);
    crate::mirror::POLICIES[(i + 1) % crate::mirror::POLICIES.len()].to_string()
}

fn write_cookie_file(path: &Path, cookie: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".cookie-{}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        std::fs::write(&tmp, cookie)?;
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

fn short_source(source: &str) -> &str {
    source.split(" · ").next().unwrap_or(source)
}

fn job_detail_line(job: &TuiJob, bar_width: usize) -> Line<'static> {
    let dim = Style::default().fg(FG_DIM);
    match job.status {
        JobStatus::Queued => Line::from(Span::styled("     等待调度…", dim)),
        JobStatus::Resolving => Line::from(Span::styled(
            format!(
                "     解析音源{}",
                if job.source.is_empty() { "…" } else { "" }
            ),
            Style::default().fg(FG_CYAN),
        )),
        JobStatus::Downloading => {
            let ratio = job.ratio().unwrap_or(0.0);
            let filled = (ratio * bar_width as f64).round() as usize;
            let filled = filled.min(bar_width);
            let done_bar = "━".repeat(filled);
            let rem_bar = "─".repeat(bar_width - filled);
            let pct = format!("{:>3.0}%", ratio * 100.0);
            let speed = util::human_speed(job.speed);
            let mut spans = vec![
                Span::raw("     "),
                Span::styled(done_bar, Style::default().fg(ACCENT_BRIGHT)),
                Span::styled(rem_bar, Style::default().fg(BORDER_IDLE)),
                Span::styled(format!(" {pct}"), Style::default().fg(FG_SOFT)),
                Span::styled(format!("  {}", util::human_bytes(job.downloaded)), dim),
                Span::styled(format!("  {speed}"), Style::default().fg(FG_CYAN)),
            ];
            if let Some(eta) = job.eta_text() {
                spans.push(Span::styled(format!("  ETA {eta}"), dim));
            }
            let source = short_source(&job.source);
            if !source.is_empty() {
                spans.push(Span::styled(format!("  · {source}"), dim));
            }
            Line::from(spans)
        }
        JobStatus::Verifying => Line::from(Span::styled(
            "     下载完成，正在核对音频时长…",
            Style::default().fg(FG_CYAN),
        )),
        JobStatus::Done => {
            let path = job
                .path
                .as_ref()
                .map(|p| {
                    p.file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_else(|| p.display().to_string())
                })
                .unwrap_or_default();
            Line::from(vec![
                Span::styled("     ✓ 完成", Style::default().fg(ACCENT_BRIGHT)),
                Span::styled(
                    format!("  {}  {path}", util::human_bytes(job.downloaded)),
                    dim,
                ),
            ])
        }
        JobStatus::Failed => Line::from(Span::styled(
            format!(
                "     ✗ {}",
                job.error
                    .as_deref()
                    .unwrap_or("未知错误")
                    .lines()
                    .next()
                    .unwrap_or("未知错误")
            ),
            Style::default().fg(FG_ERR),
        )),
        JobStatus::Cancelled => Line::from(Span::styled(
            "     ⊘ 已取消（.part 保留，按 R 重试续传）",
            Style::default().fg(FG_WARN),
        )),
    }
}

fn fill_bg(frame: &mut Frame, area: Rect, color: Color) {
    frame.render_widget(Block::default().style(Style::default().bg(color)), area);
}

fn centered_rect(area: Rect, percent_x: u16, percent_y: u16) -> Rect {
    let [_, mid_v, _] = Layout::vertical([
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
    ])
    .areas(area);
    let [_, mid_h, _] = Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ])
    .areas(mid_v);
    mid_h
}

fn display_slice_scrolled(s: &str, scroll: usize, width: usize) -> String {
    let mut out = String::new();
    let mut skipped = 0usize;
    let mut used = 0usize;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if skipped + w <= scroll {
            skipped += w;
            continue;
        }
        if used + w > width {
            break;
        }
        out.push(c);
        used += w;
    }
    out
}

fn shorten_left(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.width() <= max {
        return s.to_string();
    }
    let target = max.saturating_sub(1);
    let tail = display_slice_scrolled(s, s.width().saturating_sub(target), target);
    format!("…{tail}")
}

fn shorten_right(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > max.saturating_sub(1) {
            out.push('…');
            break;
        }
        out.push(c);
        used += w;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app() -> App {
        let options = Options {
            out: PathBuf::from("."),
            quality: Quality::Mp3_320,
            mirror: "auto".to_string(),
            source: "qq".to_string(),
            verify: true,
            metadata: true,
            lyrics: true,
            bridge: None,
            proxy: None,
            insecure: false,
            anon: true,
            cookie: None,
            cookie_file: None,
            netease_cookie: None,
            netease_cookie_file: None,
        };
        App::new(options, Auth::anonymous(), NeteaseAuth::anonymous()).expect("app")
    }

    #[test]
    fn metadata_and_lyrics_hotkeys_toggle_flags() {
        let mut app = test_app();
        app.focus = Focus::Results;
        assert!(app.metadata);
        assert!(app.lyrics);
        app.on_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::SHIFT));
        assert!(!app.metadata);
        app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(!app.lyrics);
        app.on_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::SHIFT));
        app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(app.metadata);
        assert!(app.lyrics);
    }

    #[test]
    fn question_mark_opens_help_even_in_search_focus() {
        let mut app = test_app();
        assert_eq!(app.focus, Focus::Search);
        app.on_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        assert!(matches!(app.popup, Some(Popup::Help)));
    }

    #[test]
    fn tab_cycles_focus_from_search_to_results() {
        let mut app = test_app();
        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Results);
        app.on_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Jobs);
        app.on_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Search);
    }

    #[test]
    fn search_history_navigation_works() {
        let mut app = test_app();
        app.push_history("晴天");
        app.push_history("稻香");
        app.history_prev();
        assert_eq!(app.input.text, "稻香");
        app.history_prev();
        assert_eq!(app.input.text, "晴天");
        app.history_next();
        assert_eq!(app.input.text, "稻香");
        app.history_next();
        assert_eq!(app.input.text, "");
    }

    #[test]
    fn text_input_handles_chinese_cursor() {
        let mut input = TextInput::new(String::new());
        for c in "晴天".chars() {
            input.insert(c);
        }
        assert_eq!(input.text, "晴天");
        input.left();
        input.insert('A');
        assert_eq!(input.text, "晴A天");
        input.backspace();
        assert_eq!(input.text, "晴天");
        input.delete();
        assert_eq!(input.text, "晴");
    }

    #[test]
    fn ctrl_w_deletes_previous_word() {
        let mut input = TextInput::new("foo bar".into());
        input.word_backspace();
        assert_eq!(input.text, "foo ");
        let mut input = TextInput::new("晴天 周杰伦".into());
        input.word_backspace();
        assert_eq!(input.text, "晴天 ");
        let mut input = TextInput::new("abc".into());
        input.word_backspace();
        assert_eq!(input.text, "");
        let mut input = TextInput::new("foo bar  ".into());
        input.word_backspace();
        assert_eq!(input.text, "foo ");
    }

    #[test]
    fn text_input_paste_flattens_newlines() {
        let mut input = TextInput::new("a".into());
        input.insert_str("\r\nb");
        assert_eq!(input.text, "a  b");
    }

    #[test]
    fn mirror_cycles_through_all_policies() {
        let mut value = "auto".to_string();
        let mut seen = vec![value.clone()];
        for _ in 0..crate::mirror::POLICIES.len() {
            value = next_mirror(&value);
            seen.push(value.clone());
        }
        assert_eq!(seen.first(), seen.last());
        assert!(seen.contains(&"off".to_string()));
    }

    #[test]
    fn scrolling_slice_keeps_tail() {
        let s = "abcdef";
        assert_eq!(display_slice_scrolled(s, 2, 3), "cde");
        assert_eq!(display_slice_scrolled(s, 0, 10), "abcdef");
    }

    #[test]
    fn shorten_does_not_split_chinese() {
        let s = shorten_right("周杰伦的晴天哦", 5);
        assert!(s.width() <= 5);
        assert!(s.ends_with('…'));
    }
}
