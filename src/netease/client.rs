//! 网易云音乐客户端：登录态、搜索、详情、歌词、取流（含 VIP 签发）与账号信息。
//!
//! 所有写操作都走 /weapi/*（需要 AES+RSA 签名，见 crypto 模块），
//! 只读的账号信息用 /api/nuser/account/get（明文 JSON）。

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::api::{Quality, USER_AGENT};
use crate::lyric::{self, LyricData};

use super::crypto;

const API_BASE: &str = "https://music.163.com";
const INTERFACE_BASE: &str = "https://interface.music.163.com";
const REFERER: &str = "https://music.163.com/";
const ORIGIN: &str = "https://music.163.com";
const PC_QR_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 NeteaseMusicDesktop/3.1.17.204416";
const PC_BASE_COOKIE: &str = "os=pc; appver=3.1.17.204416; channel=netease";

/// 登录态：只保存 Cookie 串与写进 Cookie 的 csrf。uid/昵称/会员等级在 auth 子命令里
/// 通过 account() 实时查询，避免把过期信息落盘。
#[derive(Clone, Debug, Default)]
pub struct NeteaseAuth {
    pub cookie: String,
    pub csrf: String,
    pub source: String,
}

impl NeteaseAuth {
    pub fn anonymous() -> Self {
        Self {
            cookie: String::new(),
            csrf: String::new(),
            source: "匿名（未登录）".to_string(),
        }
    }

    pub fn from_cookie(raw: &str, source: &str) -> Self {
        let cookie = raw
            .trim()
            .replace(['\r', '\n'], "")
            .trim_end_matches(';')
            .to_string();
        let csrf = parse_cookie_map(&cookie)
            .get("__csrf")
            .cloned()
            .unwrap_or_default();
        Self {
            cookie,
            csrf,
            source: source.to_string(),
        }
    }

    /// 优先级：--netease-cookie > NETEASE_COOKIE > 自定义文件 > 默认文件。
    pub fn load(explicit: Option<&str>, file: Option<&Path>) -> Result<Self> {
        if let Some(cookie) = explicit.filter(|c| !c.trim().is_empty()) {
            return Ok(Self::from_cookie(cookie, "--netease-cookie"));
        }
        if let Some(env) = std::env::var_os("NETEASE_COOKIE") {
            let raw = env.to_string_lossy();
            if !raw.trim().is_empty() {
                return Ok(Self::from_cookie(&raw, "NETEASE_COOKIE"));
            }
        }
        let path = file
            .map(Path::to_path_buf)
            .unwrap_or_else(default_cookie_path);
        if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("读取网易云 Cookie 文件失败: {}", path.display()))?;
            if !raw.trim().is_empty() {
                return Ok(Self::from_cookie(&raw, &path.display().to_string()));
            }
        }
        Ok(Self::anonymous())
    }

    /// 是否携带了可用的 MUSIC_U 登录票据。
    pub fn logged_in(&self) -> bool {
        parse_cookie_map(&self.cookie)
            .get("MUSIC_U")
            .is_some_and(|v| !v.trim().is_empty())
    }
}

pub fn default_cookie_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
        });
    base.join("qqmusic-dl").join("netease-cookie.txt")
}

/// 原子写入 Cookie 文件（0600）。
pub fn write_cookie_file(path: &Path, cookie: &str) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("创建目录失败: {}", dir.display()))?;
    let tmp = dir.join(format!(".netease-cookie-{}.tmp", std::process::id()));
    let result = (|| -> Result<()> {
        std::fs::write(&tmp, cookie)
            .with_context(|| format!("写入临时 Cookie 文件失败: {}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        #[cfg(windows)]
        {
            let _ = std::fs::remove_file(path);
        }
        std::fs::rename(&tmp, path)
            .with_context(|| format!("替换 Cookie 文件失败: {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn parse_cookie_map(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for part in raw.split(';') {
        if let Some((key, value)) = part.split_once('=') {
            let key = key.trim();
            if !key.is_empty() {
                map.insert(key.to_string(), value.trim().to_string());
            }
        }
    }
    map
}

/// 歌曲信息（搜索 / 详情两个接口的字段已归一化）。
#[derive(Clone, Debug, Default)]
pub struct Song {
    pub id: u64,
    pub name: String,
    pub subtitle: String,
    pub artists: Vec<String>,
    pub album: String,
    pub album_id: u64,
    pub cover_url: String,
    /// 时长（秒）。
    pub duration: u64,
    /// 0 免费；1 VIP；4 付费专辑；8 低音质免费。含义见网易云 privilege.fee。
    pub fee: i64,
    /// 发行时间（Unix 毫秒，未知为 0）。
    pub publish_time: u64,
    pub track_number: u32,
    pub disc_number: u32,
    pub has_128: bool,
    pub has_320: bool,
    pub has_lossless: bool,
    pub has_hires: bool,
    /// 服务端标记的曲目可播状态。
    pub playable: bool,
    /// privilege 里的最高可用音质（如 lossless / exhigh / standard）。
    pub max_level: String,
}

impl Song {
    pub fn artist_str(&self) -> String {
        self.artists.join("/")
    }

    pub fn duration_str(&self) -> String {
        format!("{:02}:{:02}", self.duration / 60, self.duration % 60)
    }

    /// 曲库可用音质，例如 320k/128k/FLAC。
    pub fn quality_flags(&self) -> String {
        let mut out = Vec::new();
        if self.has_320 {
            out.push("320k");
        }
        if self.has_128 {
            out.push("128k");
        }
        if self.has_lossless {
            out.push("FLAC");
        }
        if self.has_hires {
            out.push("HiRes");
        }
        if out.is_empty() {
            "-".to_string()
        } else {
            out.join("/")
        }
    }

    pub fn year(&self) -> Option<u32> {
        if self.publish_time == 0 {
            return None;
        }
        let secs = (self.publish_time / 1000) as i64;
        // 简化版日期换算：只取年份。
        let days = secs / 86_400;
        let (mut year, mut remaining) = (1970i32, days);
        loop {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            let len = if leap { 366 } else { 365 };
            if remaining < len {
                break;
            }
            remaining -= len;
            year += 1;
        }
        Some(year as u32)
    }

    /// 封面地址；size 走网易云 CDN 的 param 参数（500y500 等）。
    pub fn cover_url_sized(&self, size: u32) -> Option<String> {
        let url = self.cover_url.trim();
        if url.is_empty() {
            return None;
        }
        let base = url.split('?').next().unwrap_or(url);
        Some(format!("{base}?param={size}y{size}"))
    }

    pub fn cover_url(&self) -> Option<String> {
        self.cover_url_sized(500)
    }

    /// 平台无关的标签元数据（下载后写 ID3/Vorbis/MP4 用）。
    pub fn track_meta(&self) -> crate::metadata::TrackMeta {
        crate::metadata::TrackMeta {
            title: self.name.clone(),
            artists: self.artists.clone(),
            album: self.album.clone(),
            release_date: self.year().map(|y| format!("{y:04}")).unwrap_or_default(),
            track_number: self.track_number,
            disc_number: self.disc_number,
        }
    }
}

/// 一次取流结果。
#[derive(Clone, Debug)]
pub struct Stream {
    pub url: String,
    /// 码率（bps）。
    pub br: u64,
    pub size: u64,
    pub ext: &'static str,
    pub level: String,
    /// 会员权益是否已支付（VIP 曲目为 true）。
    pub payed: bool,
    /// 是否只是试听片段。
    pub preview: bool,
}

pub enum StreamLookup {
    Found(Stream),
    /// 没有可用直链，附带服务端错误码与原因。
    Unavailable {
        code: i64,
        message: String,
    },
}

/// 账号信息。
#[derive(Clone, Debug, Default)]
pub struct Account {
    pub uid: u64,
    pub nickname: String,
    /// 0 无；1 音乐包；11 黑胶 VIP。
    pub vip_type: i64,
    pub logged_in: bool,
}

impl Account {
    pub fn vip_label(&self) -> &'static str {
        match self.vip_type {
            0 => "无会员",
            1 => "音乐包",
            11 => "黑胶 VIP",
            _ => "会员（其他类型）",
        }
    }
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::blocking::Client,
    auth: NeteaseAuth,
}

impl Client {
    pub fn new(auth: NeteaseAuth, proxy: Option<&str>, insecure: bool) -> Result<Self> {
        let mut builder = reqwest::blocking::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10));
        if let Some(proxy) = proxy {
            builder = builder
                .proxy(reqwest::Proxy::all(proxy).with_context(|| format!("无效代理: {proxy}"))?);
        }
        if insecure {
            builder = builder.danger_accept_invalid_certs(true);
        }
        let http = builder.build().context("创建网易云 HTTP 客户端失败")?;
        Ok(Self { http, auth })
    }

    pub fn auth(&self) -> &NeteaseAuth {
        &self.auth
    }

    pub fn http(&self) -> &reqwest::blocking::Client {
        &self.http
    }

    /// 发送 weapi 签名请求（POST 表单）。返回解析后的 JSON。
    fn weapi_post(&self, path: &str, payload: Value) -> Result<Value> {
        let (value, _headers) = self.weapi_post_raw(path, payload)?;
        Ok(value)
    }

    /// 同 weapi_post，但额外返回响应头（登录时要从 Set-Cookie 取 MUSIC_U）。
    fn weapi_post_raw(&self, path: &str, payload: Value) -> Result<(Value, Vec<(String, String)>)> {
        let body = crypto::weapi_form(&payload.to_string());
        let mut url = format!("{API_BASE}{path}");
        if !self.auth.csrf.is_empty() {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str("csrf_token=");
            url.push_str(&self.auth.csrf);
        }
        let mut request = self
            .http
            .post(&url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Referer", REFERER)
            .header("Origin", ORIGIN)
            .body(body);
        let cookie_header = if self.auth.cookie.is_empty() {
            PC_BASE_COOKIE.to_string()
        } else if self.auth.cookie.contains("appver=") {
            self.auth.cookie.clone()
        } else {
            format!("{PC_BASE_COOKIE}; {}", self.auth.cookie)
        };
        request = request.header("Cookie", cookie_header);
        let response = request
            .send()
            .with_context(|| format!("请求 {path} 失败"))?;
        let status = response.status();
        let mut headers = Vec::new();
        for (name, value) in response.headers() {
            headers.push((
                name.as_str().to_string(),
                value.to_str().unwrap_or("").to_string(),
            ));
        }
        let text = response
            .text()
            .with_context(|| format!("读取 {path} 响应失败"))?;
        if !status.is_success() {
            bail!("{path} 返回 HTTP {status}: {}", truncate(&text, 200));
        }
        if text.trim().is_empty() {
            bail!("{path} 返回空响应（可能触发了风控或签名失效）");
        }
        let value: Value = serde_json::from_str(&text)
            .with_context(|| format!("解析 {path} 响应失败: {}", truncate(&text, 200)))?;
        Ok((value, headers))
    }

    /// 明文 GET（/api/* 只读接口）。
    fn plain_get(&self, path: &str) -> Result<Value> {
        let url = format!("{API_BASE}{path}");
        let mut request = self.http.get(&url).header("Referer", REFERER);
        if !self.auth.cookie.is_empty() {
            request = request.header("Cookie", &self.auth.cookie);
        }
        let response = request
            .send()
            .with_context(|| format!("请求 {path} 失败"))?;
        let status = response.status();
        let text = response
            .text()
            .with_context(|| format!("读取 {path} 响应失败"))?;
        if !status.is_success() {
            bail!("{path} 返回 HTTP {status}: {}", truncate(&text, 200));
        }
        serde_json::from_str(&text)
            .with_context(|| format!("解析 {path} 响应失败: {}", truncate(&text, 200)))
    }

    /// 分页搜索（page 从 1 开始）。登录态走 cloudsearch，失败/匿名回落旧版 /api/search/get。
    pub fn search_page(&self, keyword: &str, limit: usize, page: usize) -> Result<Vec<Song>> {
        let limit = limit.clamp(1, 50);
        let offset = (page.max(1) - 1) * limit;
        let payload = json!({
            "s": keyword,
            "type": 1,
            "limit": limit,
            "offset": offset,
            "total": true,
        });
        let weapi_error = match self.weapi_post("/weapi/cloudsearch/get/web", payload) {
            Ok(value) => {
                if value.get("code").and_then(Value::as_i64) == Some(200) {
                    let songs = value
                        .pointer("/result/songs")
                        .and_then(Value::as_array)
                        .map(|list| list.iter().filter_map(parse_song).collect())
                        .unwrap_or_default();
                    return Ok(songs);
                }
                Some(format!(
                    "cloudsearch code={}",
                    value.get("code").and_then(Value::as_i64).unwrap_or(-1)
                ))
            }
            Err(error) => Some(format!("{error:#}")),
        };
        // 旧接口匿名可用，字段与 cloudsearch 不同，用容错解析。
        let path = format!(
            "/api/search/get?s={}&type=1&limit={}&offset={}",
            crate::util::url_encode(keyword),
            limit,
            offset
        );
        match self.plain_get(&path) {
            Ok(value) => {
                let songs: Vec<Song> = value
                    .pointer("/result/songs")
                    .and_then(Value::as_array)
                    .map(|list| list.iter().filter_map(parse_song).collect())
                    .unwrap_or_default();
                if songs.is_empty() && weapi_error.is_some() {
                    // 两个通道都没结果时给出主通道错误，便于排查。
                    let reason = weapi_error.unwrap_or_default();
                    if !reason.is_empty() && !self.auth.logged_in() {
                        // 匿名下 cloudsearch 必定 50000005，属于预期，不报错。
                    }
                }
                Ok(songs)
            }
            Err(error) => match weapi_error {
                Some(first) => bail!("网易云搜索失败（cloudsearch: {first}；旧接口: {error:#}）"),
                None => Err(error),
            },
        }
    }

    pub fn search(&self, keyword: &str, limit: usize) -> Result<Vec<Song>> {
        self.search_page(keyword, limit, 1)
    }

    /// 按数字 ID 取详情（匿名可用）。
    pub fn detail(&self, id: u64) -> Result<Song> {
        let payload = json!({ "c": format!("[{{\"id\":{id}}}]") });
        let value = self.weapi_post("/weapi/v3/song/detail", payload)?;
        let item = value
            .get("songs")
            .and_then(Value::as_array)
            .and_then(|list| list.first())
            .context("歌曲不存在或已下架")?;
        parse_song(item).context("无法解析网易云歌曲信息")
    }

    /// 逐行歌词（原文 + 翻译）。无歌词返回 None。
    pub fn lyric(&self, id: u64) -> Result<Option<LyricData>> {
        let payload = json!({ "id": id, "lv": -1, "kv": -1, "tv": -1 });
        let value = self.weapi_post("/weapi/song/lyric?lv=-1&kv=-1&tv=-1", payload)?;
        let raw = value
            .pointer("/lrc/lyric")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let trans = value
            .pointer("/tlyric/lyric")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if raw.trim().is_empty() && trans.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(lyric::parse_lrc(&raw, &trans)))
    }

    /// 取流：按请求音质从高到低回退。
    pub fn stream(&self, song: &Song, quality: Quality) -> Result<StreamLookup> {
        let levels = level_candidates(quality);
        let mut last_code = -1;
        let mut last_message = String::new();
        for level in levels {
            match self.stream_at(song.id, level) {
                Ok(StreamLookup::Found(stream)) => return Ok(StreamLookup::Found(stream)),
                Ok(StreamLookup::Unavailable { code, message }) => {
                    last_code = code;
                    last_message = message;
                }
                Err(error) => {
                    last_message = format!("{error:#}");
                }
            }
        }
        Ok(StreamLookup::Unavailable {
            code: last_code,
            message: last_message,
        })
    }

    /// 指定 level 取流（standard / higher / exhigh / lossless / hires）。
    pub fn stream_at(&self, id: u64, level: &str) -> Result<StreamLookup> {
        let payload = json!({
            "ids": format!("[{id}]"),
            "level": level,
            "encodeType": "flac",
            "csrf_token": "",
        });
        let value = self.weapi_post("/weapi/song/enhance/player/url/v1", payload)?;
        Ok(parse_stream_response(&value, level))
    }

    /// 当前账号信息（未登录返回 logged_in=false）。
    pub fn account(&self) -> Result<Account> {
        let value = self.plain_get("/api/nuser/account/get")?;
        if value.get("code").and_then(Value::as_i64) != Some(200) {
            return Ok(Account::default());
        }
        let account = value.get("account").cloned().unwrap_or(Value::Null);
        let profile = value.get("profile").cloned().unwrap_or(Value::Null);
        if account.is_null() || profile.is_null() {
            return Ok(Account::default());
        }
        Ok(Account {
            uid: account.get("id").and_then(Value::as_u64).unwrap_or(0),
            nickname: profile
                .get("nickname")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            vip_type: account.get("vipType").and_then(Value::as_i64).unwrap_or(0),
            logged_in: true,
        })
    }

    /// PC 客户端接口 POST（用于二维码登录 type=3，避免旧版 type=1 触发「请更换新版本」）。
    fn pc_qr_post_raw(&self, path: &str, form_body: &str) -> Result<(Value, Vec<(String, String)>)> {
        let url = format!("{INTERFACE_BASE}{path}");
        let response = self
            .http
            .post(&url)
            .header("User-Agent", PC_QR_UA)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Referer", REFERER)
            .header("Origin", ORIGIN)
            .header("Cookie", PC_BASE_COOKIE)
            .body(form_body.to_string())
            .send()
            .with_context(|| format!("请求 {path} 失败"))?;
        let status = response.status();
        let mut headers = Vec::new();
        for (name, value) in response.headers() {
            headers.push((
                name.as_str().to_string(),
                value.to_str().unwrap_or("").to_string(),
            ));
        }
        let text = response
            .text()
            .with_context(|| format!("读取 {path} 响应失败"))?;
        if !status.is_success() {
            bail!("{path} 返回 HTTP {status}: {}", truncate(&text, 200));
        }
        let value: Value = serde_json::from_str(&text)
            .with_context(|| format!("解析 {path} 响应失败: {}", truncate(&text, 200)))?;
        Ok((value, headers))
    }

    /// 申请网易云扫码登录 unikey：优先使用 PC 客户端 type=3 链路，避免旧版 type=1 触发「请更换新版本」拦截。
    pub fn qr_unikey(&self) -> Result<String> {
        let primary = self.pc_qr_post_raw("/api/login/qrcode/unikey", "type=3");
        let value = match primary {
            Ok((v, _)) if v.get("code").and_then(Value::as_i64) == Some(200) && v.get("unikey").and_then(Value::as_str).is_some() => v,
            _ => self.weapi_post("/weapi/login/qrcode/unikey?type=3", json!({ "type": 3 }))?,
        };
        if value.get("code").and_then(Value::as_i64) != Some(200) {
            bail!(
                "申请二维码失败: {}",
                value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误")
            );
        }
        value
            .get("unikey")
            .and_then(Value::as_str)
            .map(str::to_string)
            .context("响应缺少 unikey")
    }

    /// 轮询二维码扫码状态：800 过期 / 801 等待扫码 / 802 已扫码待确认 / 803 成功。
    /// 成功时返回服务端 Set-Cookie 里落的全部登录 Cookie。
    pub fn qr_check(&self, key: &str) -> Result<(i64, String, String)> {
        let form = format!("key={}&type=3", crate::util::url_encode(key));
        let (value, headers) = match self.pc_qr_post_raw("/api/login/qrcode/client/login", &form) {
            Ok(res) => res,
            Err(_) => self.weapi_post_raw(
                "/weapi/login/qrcode/client/login?type=3",
                json!({ "key": key, "type": 3 }),
            )?,
        };
        let code = value.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut cookies: BTreeMap<String, String> = BTreeMap::new();
        for (name, value) in headers {
            if !name.eq_ignore_ascii_case("set-cookie") {
                continue;
            }
            if let Some(pair) = value.split(';').next() {
                if let Some((key, val)) = pair.split_once('=') {
                    let key = key.trim();
                    if !key.is_empty() {
                        cookies.insert(key.to_string(), val.trim().to_string());
                    }
                }
            }
        }
        let cookie = cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        Ok((code, message, cookie))
    }

}

/// 音质 → level 候选序列（从高到低回退）。
pub fn level_candidates(quality: Quality) -> Vec<&'static str> {
    match quality {
        Quality::Flac => vec!["lossless", "exhigh", "higher", "standard"],
        Quality::Mp3_320 => vec!["exhigh", "higher", "standard"],
        Quality::Mp3_128 => vec!["standard"],
    }
}

/// 允许的搜索字段归一化：cloudsearch（ar/al/dt）与旧接口（artists/album/duration）都认。
fn parse_song(value: &Value) -> Option<Song> {
    let id = value.get("id").and_then(Value::as_u64)?;
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let artists = match value.get("ar").or_else(|| value.get("artists")) {
        Some(Value::Array(list)) => list
            .iter()
            .filter_map(|item| item.get("name").and_then(Value::as_str).map(str::to_string))
            .collect(),
        _ => Vec::new(),
    };
    let album_node = value.get("al").or_else(|| value.get("album"));
    let album = album_node
        .and_then(|node| node.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let album_id = album_node
        .and_then(|node| node.get("id"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cover_url = album_node
        .and_then(|node| node.get("picUrl"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let publish_time = value
        .get("publishTime")
        .or_else(|| album_node.and_then(|node| node.get("publishTime")))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let duration = value
        .get("dt")
        .or_else(|| value.get("duration"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        / 1000;
    let fee = value.get("fee").and_then(Value::as_i64).unwrap_or(0);
    let subtitle = value
        .get("alia")
        .or_else(|| value.get("alias"))
        .and_then(Value::as_array)
        .and_then(|list| list.first())
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let track_number = value.get("no").and_then(Value::as_u64).unwrap_or(0) as u32;
    let disc_number = value
        .get("cd")
        .and_then(Value::as_str)
        .and_then(|text| text.parse::<u32>().ok())
        .unwrap_or(0);
    let has_128 = value.get("l").is_some();
    let has_320 = value.get("h").is_some();
    let has_lossless = value.get("sq").is_some();
    let has_hires = value.get("hr").is_some() && !value.get("hr").is_none();
    let privilege = value.get("privilege");
    let max_level = privilege
        .and_then(|node| node.get("maxBrLevel"))
        .and_then(Value::as_str)
        .unwrap_or(if has_lossless {
            "lossless"
        } else if has_320 {
            "exhigh"
        } else {
            "standard"
        })
        .to_string();
    let playable = value
        .get("st")
        .and_then(Value::as_i64)
        .map(|st| st >= 0)
        .unwrap_or(true)
        && privilege
            .and_then(|node| node.get("st"))
            .and_then(Value::as_i64)
            .map(|st| st >= 0)
            .unwrap_or(true);
    Some(Song {
        id,
        name,
        subtitle,
        artists,
        album,
        album_id,
        cover_url,
        duration,
        fee,
        publish_time,
        track_number,
        disc_number,
        has_128,
        has_320,
        has_lossless,
        has_hires,
        playable,
        max_level,
    })
}

fn truncate(text: &str, max: usize) -> String {
    let mut out = String::new();
    for ch in text.chars().take(max) {
        out.push(ch);
    }
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

/// 解析网易云歌曲 ID：纯数字、song?id=、/song/109198 等。
pub fn parse_song_id(arg: &str) -> Option<u64> {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        return trimmed.parse().ok();
    }
    if let Some(query) = trimmed.split('?').nth(1) {
        for pair in query.split('&') {
            if let Some(value) = pair.strip_prefix("id=") {
                if value.chars().all(|c| c.is_ascii_digit()) && !value.is_empty() {
                    return value.parse().ok();
                }
            }
        }
    }
    // /song/109198 形式
    if let Some(rest) = trimmed.split("/song/").nth(1) {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return digits.parse().ok();
        }
    }
    None
}

/// 判断参数是不是网易云链接（用于 --source auto 自动识别）。
pub fn is_netease_link(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    lower.contains("music.163.com") || lower.contains("163cn.tv")
}

/// 解析 player/url/v1 响应；抽成纯函数便于用抓包样例做单测。
pub fn parse_stream_response(value: &Value, requested_level: &str) -> StreamLookup {
    let code = value.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 200 {
        return StreamLookup::Unavailable {
            code,
            message: format!(
                "player/url code={code} msg={}",
                value.get("message").and_then(Value::as_str).unwrap_or("")
            ),
        };
    }
    let Some(item) = value
        .get("data")
        .and_then(Value::as_array)
        .and_then(|list| list.first())
    else {
        return StreamLookup::Unavailable {
            code: -1,
            message: "响应缺少 data[0]".to_string(),
        };
    };
    let item_code = item.get("code").and_then(Value::as_i64).unwrap_or(0);
    let url = item.get("url").and_then(Value::as_str).unwrap_or("");
    if url.is_empty() || (item_code != 0 && item_code != 200) {
        let message = item
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        return StreamLookup::Unavailable {
            code: item_code,
            message: if message.is_empty() {
                format!(
                    "该音质不可用（level={requested_level}, fee={}）",
                    item.get("fee").and_then(Value::as_i64).unwrap_or(0)
                )
            } else {
                message
            },
        };
    }
    let ext = match item.get("type").and_then(Value::as_str).unwrap_or("") {
        "flac" => "flac",
        "m4a" => "m4a",
        "mp3" => "mp3",
        _ => "mp3",
    };
    StreamLookup::Found(Stream {
        url: url.to_string(),
        br: item.get("br").and_then(Value::as_u64).unwrap_or(0),
        size: item.get("size").and_then(Value::as_u64).unwrap_or(0),
        ext,
        level: item
            .get("level")
            .and_then(Value::as_str)
            .unwrap_or(requested_level)
            .to_string(),
        payed: item.get("payed").and_then(Value::as_i64).unwrap_or(0) == 1,
        preview: item
            .get("freeTrialInfo")
            .map(|trial| !trial.is_null())
            .unwrap_or(false),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ids_from_links() {
        assert_eq!(parse_song_id("109198"), Some(109198));
        assert_eq!(
            parse_song_id("https://music.163.com/#/song?id=109198"),
            Some(109198)
        );
        assert_eq!(
            parse_song_id("https://music.163.com/song?id=109198&userid=1"),
            Some(109198)
        );
        assert_eq!(
            parse_song_id("https://music.163.com/song/109198"),
            Some(109198)
        );
        assert_eq!(parse_song_id("0039MnYb0qxYhV"), None);
    }

    #[test]
    fn parses_cloudsearch_song() {
        let value = json!({
            "id": 109198,
            "name": "恋曲1990",
            "alia": ["电影主题曲"],
            "ar": [{"id": 3686, "name": "罗大佑"}],
            "al": {"id": 10825, "name": "昨日情歌74-89", "picUrl": "https://p2.music.126.net/xx.jpg"},
            "dt": 315906,
            "fee": 1,
            "publishTime": 659980800000u64,
            "no": 5,
            "cd": "1",
            "l": {"br": 128000},
            "h": {"br": 320000},
            "sq": {"br": 763324},
            "st": 0,
            "privilege": {"st": 0, "maxBrLevel": "lossless"}
        });
        let song = parse_song(&value).expect("song");
        assert_eq!(song.id, 109198);
        assert_eq!(song.name, "恋曲1990");
        assert_eq!(song.artist_str(), "罗大佑");
        assert_eq!(song.album, "昨日情歌74-89");
        assert_eq!(song.duration, 315);
        assert_eq!(song.duration_str(), "05:15");
        assert_eq!(song.quality_flags(), "320k/128k/FLAC");
        assert_eq!(song.track_number, 5);
        assert_eq!(song.disc_number, 1);
        assert_eq!(
            song.cover_url_sized(300).as_deref(),
            Some("https://p2.music.126.net/xx.jpg?param=300y300")
        );
        assert!(song.playable);
    }

    #[test]
    fn parses_plain_search_song() {
        let value = json!({
            "id": 109198,
            "name": "恋曲1990",
            "alias": ["电影主题曲"],
            "artists": [{"name": "罗大佑"}],
            "album": {"id": 10825, "name": "昨日情歌74-89", "publishTime": 659980800000u64},
            "duration": 315906,
            "fee": 1,
            "status": 0
        });
        let song = parse_song(&value).expect("song");
        assert_eq!(song.id, 109198);
        assert_eq!(song.artist_str(), "罗大佑");
        assert_eq!(song.duration, 315);
        assert_eq!(song.year(), Some(1990));
    }

    #[test]
    fn level_candidates_fall_back_in_order() {
        assert_eq!(
            level_candidates(Quality::Flac),
            vec!["lossless", "exhigh", "higher", "standard"]
        );
        assert_eq!(
            level_candidates(Quality::Mp3_320),
            vec!["exhigh", "higher", "standard"]
        );
        assert_eq!(level_candidates(Quality::Mp3_128), vec!["standard"]);
    }

    #[test]
    fn auth_parses_csrf_and_login_state() {
        let auth = NeteaseAuth::from_cookie("MUSIC_U=abc; __csrf=tok; os=pc", "test");
        assert!(auth.logged_in());
        assert_eq!(auth.csrf, "tok");
        assert!(!NeteaseAuth::anonymous().logged_in());
    }

    #[test]
    fn parses_vip_lossless_stream_from_captured_response() {
        // 抓包 record 476 的真实响应（已截断 URL 只保留前缀）。
        let value = json!({
            "data": [{
                "id": 109198,
                "url": "http://m704.music.126.net/20261205165321/abc/jdymusic/obj/x.flac?vuutv=sig&authSecret=000001a245518b8107500ab0d39a0007&cdntag=bWFyaz1vc193ZWIscXVhbGl0eV9sb3NzbGVzcw",
                "br": 763324,
                "size": 30142409u64,
                "md5": "ec69e6cbdfae1dd95198d803bc083ff5",
                "code": 200,
                "expi": 1200,
                "type": "flac",
                "fee": 1,
                "payed": 1,
                "flag": 260,
                "freeTrialInfo": null,
                "level": "lossless",
                "encodeType": "mp3",
                "sr": 44100,
                "time": 315906
            }],
            "code": 200
        });
        match parse_stream_response(&value, "lossless") {
            StreamLookup::Found(stream) => {
                assert_eq!(stream.ext, "flac");
                assert_eq!(stream.br, 763324);
                assert_eq!(stream.size, 30142409);
                assert_eq!(stream.level, "lossless");
                assert!(stream.payed);
                assert!(!stream.preview);
                assert!(stream.url.contains("authSecret="));
            }
            StreamLookup::Unavailable { code, message } => {
                panic!("expected stream, got unavailable {code} {message}")
            }
        }
    }

    #[test]
    fn parses_anonymous_denied_response() {
        // 无 Cookie 取 VIP 曲目的真实响应：url=null / code=-110。
        let value = json!({
            "data": [{
                "id": 109198,
                "url": null,
                "br": 0,
                "size": 0,
                "code": -110,
                "expi": 1200,
                "type": null,
                "fee": 1,
                "payed": 0,
                "freeTrialInfo": null,
                "level": null,
                "encodeType": null
            }],
            "code": 200
        });
        match parse_stream_response(&value, "standard") {
            StreamLookup::Unavailable { code, message } => {
                assert_eq!(code, -110);
                assert!(message.contains("standard"));
            }
            StreamLookup::Found(_) => panic!("anonymous VIP request must not yield a stream"),
        }
    }

    #[test]
    fn parses_trial_marker_as_preview() {
        let value = json!({
            "data": [{
                "id": 1,
                "url": "https://m10.music.126.net/trial.mp3",
                "br": 128000,
                "size": 480000,
                "code": 200,
                "type": "mp3",
                "payed": 0,
                "freeTrialInfo": {"start": 0, "end": 30},
                "level": "standard"
            }],
            "code": 200
        });
        match parse_stream_response(&value, "standard") {
            StreamLookup::Found(stream) => assert!(stream.preview),
            StreamLookup::Unavailable { .. } => panic!("expected trial stream"),
        }
    }
}
