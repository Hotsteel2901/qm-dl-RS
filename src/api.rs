use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::auth::Auth;

pub const USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

// client_search_cp 在部分网络/时段会直接 500；search_for_qq_cp 返回同样的
// data.song.list 结构，作为首选，旧接口保留兜底。
const SEARCH_URLS: [&str; 2] = [
    "https://c.y.qq.com/soso/fcgi-bin/search_for_qq_cp",
    "https://c.y.qq.com/soso/fcgi-bin/client_search_cp",
];
const DETAIL_URL: &str = "https://c.y.qq.com/v8/fcg-bin/fcg_play_single_song.fcg";
const MUSICU_URL: &str = "https://u.y.qq.com/cgi-bin/musicu.fcg";

#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Quality {
    #[value(name = "128", alias = "mp3-128", alias = "low")]
    Mp3_128,
    #[value(name = "320", alias = "mp3", alias = "high")]
    Mp3_320,
    #[value(name = "flac", alias = "lossless", alias = "sq")]
    Flac,
}

impl Quality {
    /// QQ 音乐文件前缀：
    ///   M800 = 320kbps MP3
    ///   M500 = 128kbps MP3
    ///   F000 = FLAC 无损
    /// 已通过真实下载 + ffprobe 验证。
    pub fn prefix(self) -> (&'static str, &'static str) {
        match self {
            Quality::Mp3_128 => ("M500", "mp3"),
            Quality::Mp3_320 => ("M800", "mp3"),
            Quality::Flac => ("F000", "flac"),
        }
    }

    pub fn ext(self) -> &'static str {
        self.prefix().1
    }

    pub fn label(self) -> &'static str {
        match self {
            Quality::Mp3_128 => "128k MP3",
            Quality::Mp3_320 => "320k MP3",
            Quality::Flac => "FLAC 无损",
        }
    }

    /// 命令行 / HTTP / 前端共用的短名称。
    pub fn slug(self) -> &'static str {
        match self {
            Quality::Mp3_128 => "128",
            Quality::Mp3_320 => "320",
            Quality::Flac => "flac",
        }
    }

    /// 宽松解析 `128` / `320` / `flac` / `m500` / `sq` 等写法。
    pub fn from_str_loose(s: &str) -> Option<Quality> {
        match s.trim().to_ascii_lowercase().as_str() {
            "128" | "m500" | "mp3-128" | "low" => Some(Quality::Mp3_128),
            "320" | "m800" | "mp3" | "high" => Some(Quality::Mp3_320),
            "flac" | "lossless" | "sq" | "f000" => Some(Quality::Flac),
            _ => None,
        }
    }

    /// 在 TUI 里循环切换：128 → 320 → FLAC → 128。
    pub fn cycle_next(self) -> Quality {
        match self {
            Quality::Mp3_128 => Quality::Mp3_320,
            Quality::Mp3_320 => Quality::Flac,
            Quality::Flac => Quality::Mp3_128,
        }
    }

    /// 高音质不可用时依次降级。
    pub fn fallbacks(self) -> Vec<Quality> {
        match self {
            Quality::Flac => vec![Quality::Flac, Quality::Mp3_320, Quality::Mp3_128],
            Quality::Mp3_320 => vec![Quality::Mp3_320, Quality::Mp3_128],
            Quality::Mp3_128 => vec![Quality::Mp3_128],
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Song {
    pub mid: String,
    pub media_mid: String,
    pub name: String,
    pub subtitle: String,
    pub artists: Vec<String>,
    pub album: String,
    pub album_mid: String,
    pub release_date: String,
    pub track_number: u32,
    pub disc_number: u32,
    pub duration: u64,
    pub size_128: u64,
    pub size_320: u64,
    pub size_flac: u64,
    pub preview_size: u64,
}

impl Song {
    pub fn artist_str(&self) -> String {
        self.artists.join("/")
    }

    pub fn cover_url_sized(&self, size: u32) -> Option<String> {
        if self.album_mid.is_empty() {
            None
        } else {
            Some(format!(
                "https://y.gtimg.cn/music/photo_new/T002R{size}x{size}M000{}.jpg",
                self.album_mid
            ))
        }
    }

    pub fn cover_url(&self) -> Option<String> {
        self.cover_url_sized(300)
    }

    /// 从发行日期（如 `2003-07-31`）提取 4 位年份。
    pub fn year(&self) -> Option<u32> {
        let prefix = self.release_date.trim().get(..4)?;
        if !prefix.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let y: u32 = prefix.parse().ok()?;
        (1900..=2100).contains(&y).then_some(y)
    }

    pub fn size_for(&self, q: Quality) -> u64 {
        match q {
            Quality::Mp3_128 => self.size_128,
            Quality::Mp3_320 => self.size_320,
            Quality::Flac => self.size_flac,
        }
    }

    pub fn duration_str(&self) -> String {
        format!("{:02}:{:02}", self.duration / 60, self.duration % 60)
    }

    /// 曲库里标注的可用音质，例如 `320k/128k/FLAC`。
    pub fn quality_flags(&self) -> String {
        let mut v = Vec::new();
        if self.size_320 > 0 {
            v.push("320k");
        }
        if self.size_128 > 0 {
            v.push("128k");
        }
        if self.size_flac > 0 {
            v.push("FLAC");
        }
        if v.is_empty() {
            "-".to_string()
        } else {
            v.join("/")
        }
    }
}

#[derive(Clone, Debug)]
pub struct StreamUrl {
    pub url: String,
    pub quality: Quality,
    /// true 表示这是官方 60 秒试听片段，而非整曲。
    pub preview: bool,
}

pub enum StreamLookup {
    Found(StreamUrl),
    /// 没有可用的 purl，附带服务端 result 码（0 表示未知情况）。
    Unavailable {
        result: i64,
    },
}

#[derive(Clone)]
pub struct QqClient {
    http: reqwest::blocking::Client,
    auth: Auth,
    guid: String,
}

impl QqClient {
    pub fn new(auth: Auth, proxy: Option<&str>, insecure: bool) -> Result<Self> {
        let mut builder = reqwest::blocking::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10));
        if let Some(p) = proxy {
            builder =
                builder.proxy(reqwest::Proxy::all(p).with_context(|| format!("无效代理: {p}"))?);
        }
        if insecure {
            builder = builder.danger_accept_invalid_certs(true);
        }
        let http = builder.build().context("创建 HTTP 客户端失败")?;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mut guid = (nanos % 10_000_000_000) as u64;
        if guid < 1_000_000_000 {
            guid += 1_000_000_000;
        }

        Ok(Self {
            http,
            auth,
            guid: guid.to_string(),
        })
    }

    pub fn auth(&self) -> &Auth {
        &self.auth
    }

    pub fn client(&self) -> &reqwest::blocking::Client {
        &self.http
    }

    /// 搜索歌曲。该接口匿名可用。
    pub fn search(&self, keyword: &str, limit: usize) -> Result<Vec<Song>> {
        self.search_page(keyword, limit, 1)
    }

    /// 分页搜索歌曲（page 从 1 开始）。
    pub fn search_page(&self, keyword: &str, limit: usize, page: usize) -> Result<Vec<Song>> {
        let n = limit.clamp(1, 50).to_string();
        let p = page.max(1).to_string();
        let mut errors = Vec::new();
        let mut saw_empty = false;
        for url in SEARCH_URLS {
            match self.search_at(url, keyword, &n, &p) {
                Ok(songs) if !songs.is_empty() => return Ok(songs),
                Ok(_) => {
                    saw_empty = true;
                    errors.push(format!("{}: 无结果", short_url(url)));
                }
                Err(e) => errors.push(format!("{}: {e:#}", short_url(url))),
            }
        }
        if saw_empty {
            Ok(Vec::new())
        } else {
            bail!("搜索失败 —— {}", errors.join("；"))
        }
    }

    fn search_at(&self, url: &str, keyword: &str, n: &str, p: &str) -> Result<Vec<Song>> {
        let resp = self
            .http
            .get(url)
            .query(&[
                ("p", p),
                ("n", n),
                ("w", keyword),
                ("format", "json"),
                ("cr", "1"),
            ])
            .header("Referer", "https://y.qq.com/")
            .send()
            .context("搜索请求失败")?;
        let status = resp.status();
        let text = resp.text().context("读取搜索响应失败")?;
        if !status.is_success() {
            bail!("搜索接口返回 HTTP {}", status);
        }
        let v: Value = serde_json::from_str(&text).context("解析搜索响应失败")?;
        let list = v
            .pointer("/data/song/list")
            .and_then(Value::as_array)
            .context("响应缺少 data.song.list")?;
        Ok(list.iter().filter_map(parse_song).collect())
    }

    /// 通过 songmid 获取歌曲详情（含 media_mid 与各音质大小）。匿名可用。
    pub fn detail(&self, mid: &str) -> Result<Song> {
        let resp = self
            .http
            .get(DETAIL_URL)
            .query(&[("songmid", mid), ("format", "json"), ("platform", "yqq")])
            .header("Referer", "https://y.qq.com/")
            .send()
            .context("获取歌曲详情失败")?;
        let status = resp.status();
        let text = resp.text().context("读取歌曲详情失败")?;
        if !status.is_success() {
            bail!("歌曲详情接口返回 HTTP {}", status);
        }
        let v: Value = serde_json::from_str(&text).context("解析歌曲详情失败")?;
        let item = v
            .get("data")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .context("歌曲不存在或已下架")?;
        let mut song = parse_song(item).context("无法解析歌曲信息")?;
        if let Some(file) = item.get("file") {
            if let Some(m) = file.get("media_mid").and_then(Value::as_str) {
                if !m.is_empty() {
                    song.media_mid = m.to_string();
                }
            }
            song.size_128 = file
                .get("size_128mp3")
                .and_then(Value::as_u64)
                .unwrap_or(song.size_128);
            song.size_320 = file
                .get("size_320mp3")
                .and_then(Value::as_u64)
                .unwrap_or(song.size_320);
            song.size_flac = file
                .get("size_flac")
                .and_then(Value::as_u64)
                .unwrap_or(song.size_flac);
            if song.preview_size == 0 {
                song.preview_size = file.get("size_try").and_then(Value::as_u64).unwrap_or(0);
            }
        }
        Ok(song)
    }

    /// 获取整曲下载地址。返回 Unavailable 时调用方可尝试降级音质或试听。
    pub fn stream_url(&self, song: &Song, quality: Quality) -> Result<StreamLookup> {
        let (prefix, ext) = quality.prefix();
        let filename = format!("{}{}.{}", prefix, song.media_mid, ext);
        self.lookup(song, &filename, quality, false)
    }

    /// 获取官方 60 秒试听片段（匿名可用）。不发往付费内容，只是服务端公开的试听流。
    pub fn trial_url(&self, song: &Song) -> Result<StreamLookup> {
        let filename = format!("RS02{}.mp3", song.media_mid);
        self.lookup(song, &filename, Quality::Mp3_128, true)
    }

    fn lookup(
        &self,
        song: &Song,
        filename: &str,
        quality: Quality,
        preview: bool,
    ) -> Result<StreamLookup> {
        // 网页登录（qm_keyst / qqmusic_key）用 yqq 公参；App 扫码登录（musickey）
        // 必须用 Android 公参 + authst 查询参数。Cookie 里带 App 票据时先按 App 风格
        // 签一次，失败再回落网页风格；反之亦然。这样两种登录方式都能真正签出直链。
        let app = app_login_credentials(&self.auth);
        let first = match &app {
            Some((uin, musickey)) => {
                self.lookup_with_style(song, filename, quality, preview, Some((uin, musickey)))?
            }
            None => self.lookup_with_style(song, filename, quality, preview, None)?,
        };
        if let StreamLookup::Found(stream) = first {
            return Ok(StreamLookup::Found(stream));
        }
        let second = match &app {
            Some(_) => self.lookup_with_style(song, filename, quality, preview, None)?,
            None => return Ok(first),
        };
        if let StreamLookup::Found(stream) = second {
            return Ok(StreamLookup::Found(stream));
        }
        // 两种风格都失败：优先报网页风格的返回码（vkey 接口的主语义）。
        Ok(second)
    }

    /// 按指定登录风格请求 vkey。app=None 走网页 yqq 公参；app=Some 走 App 公参 + authst。
    fn lookup_with_style(
        &self,
        song: &Song,
        filename: &str,
        quality: Quality,
        preview: bool,
        app: Option<(&str, &str)>,
    ) -> Result<StreamLookup> {
        let (uin, url, comm, cookie_header) = match app {
            None => (
                self.auth.uin.clone(),
                MUSICU_URL.to_string(),
                json!({
                    "cv": 4747474,
                    "ct": 24,
                    "format": "json",
                    "inCharset": "utf-8",
                    "outCharset": "utf-8",
                    "notice": 0,
                    "platform": "yqq.json",
                    "needNewCode": 1,
                    "uin": self.auth.uin,
                    "g_tk_new_20200303": self.auth.g_tk,
                    "g_tk": self.auth.g_tk
                }),
                if self.auth.logged_in && !self.auth.cookie.is_empty() {
                    Some(self.auth.cookie.clone())
                } else {
                    None
                },
            ),
            Some((uin, musickey)) => (
                uin.to_string(),
                format!(
                    "{MUSICU_URL}?format=json&authst={}",
                    crate::util::url_encode(musickey)
                ),
                json!({
                    "cv": 13020508,
                    "ct": 11,
                    "format": "json",
                    "inCharset": "utf-8",
                    "outCharset": "utf-8",
                    "notice": 0,
                    "platform": "yqq.json",
                    "needNewCode": 1,
                    "uin": uin,
                    "g_tk": 0,
                    "g_tk_new_20200303": 0,
                    "tmeAppID": "qqmusic",
                    "tmeLoginType": 6
                }),
                Some(format!("qqmusic_key={musickey}; qqmusic_uin={uin}")),
            ),
        };
        let body = json!({
            "comm": comm,
            "req_0": {
                "module": "vkey.GetVkeyServer",
                "method": "CgiGetVkey",
                "param": {
                    "guid": self.guid,
                    "songmid": [song.mid],
                    "songtype": [0],
                    "uin": uin,
                    "loginflag": 1,
                    "platform": "20",
                    "filename": [filename]
                }
            }
        });

        let mut req = self
            .http
            .post(&url)
            .header("Referer", "https://y.qq.com/")
            .header("Origin", "https://y.qq.com");
        if let Some(cookie) = cookie_header {
            req = req.header("Cookie", cookie);
        }
        let resp = req.json(&body).send().context("获取播放地址失败")?;
        let status = resp.status();
        let text = resp.text().context("读取播放地址响应失败")?;
        if !status.is_success() {
            bail!("取播放地址接口返回 HTTP {}", status);
        }
        let v: Value = serde_json::from_str(&text).context("解析播放地址响应失败")?;

        if let Some(code) = v.get("code").and_then(Value::as_i64) {
            if code != 0 {
                return Ok(StreamLookup::Unavailable { result: code });
            }
        }
        if let Some(code) = v.pointer("/req_0/code").and_then(Value::as_i64) {
            if code != 0 {
                return Ok(StreamLookup::Unavailable { result: code });
            }
        }

        let result = v
            .pointer("/req_0/data/midurlinfo/0/result")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let purl = v
            .pointer("/req_0/data/midurlinfo/0/purl")
            .and_then(Value::as_str)
            .unwrap_or("");
        if purl.is_empty() {
            return Ok(StreamLookup::Unavailable { result });
        }
        let sip = v
            .pointer("/req_0/data/sip/0")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("http://dl.stream.qqmusic.qq.com/");
        let url = format!(
            "{}/{}",
            sip.trim_end_matches('/'),
            purl.trim_start_matches('/')
        );
        Ok(StreamLookup::Found(StreamUrl {
            url,
            quality,
            preview,
        }))
    }
}

/// 从 Cookie 串里取指定键的值。
fn cookie_value<'a>(cookie: &'a str, key: &str) -> Option<&'a str> {
    cookie.split(';').find_map(|part| {
        let (name, value) = part.split_once('=')?;
        (name.trim() == key && !value.trim().is_empty()).then(|| value.trim())
    })
}

/// App 扫码登录（login qqmusic）会在 Cookie 里留 musickey / musicid；
/// 网页 QQ / 微信扫码登录只有 qm_keyst / p_skey。后者不适用 App 请求风格。
fn app_login_credentials(auth: &Auth) -> Option<(String, String)> {
    let musickey = cookie_value(&auth.cookie, "musickey")?.to_string();
    let uin = cookie_value(&auth.cookie, "musicid")
        .or_else(|| cookie_value(&auth.cookie, "str_musicid"))
        .or_else(|| cookie_value(&auth.cookie, "qqmusic_uin"))
        .unwrap_or(auth.uin.as_str())
        .trim_start_matches('o')
        .to_string();
    if uin.is_empty() || uin == "0" {
        return None;
    }
    Some((uin, musickey))
}

/// 给「登录态疑似失效」的 vkey 返回码配一句可操作提示。
pub fn session_error_hint(result: i64) -> Option<&'static str> {
    match result {
        104009 => Some("QQ 登录票据已失效（104009 invalidq）：执行 qqmusic-dl auth 校验，必要时重新 login qqmusic / login qq"),
        104003 => Some("账号没有该曲目/音质的权限（104003）：可能不是会员、会员权益过期，或登录票据已失效；先 qqmusic-dl auth 校验，必要时重新 login"),
        1000 => Some("QQ 判定登录态异常（1000）：请重新执行 login qqmusic / login qq"),
        _ => None,
    }
}

fn parse_song(v: &Value) -> Option<Song> {
    let mid = get_str(v, &["songmid", "mid", "songMid", "song_mid"])?;
    let media_mid = get_str(v, &["strMediaMid", "media_mid", "mediaMid"])
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| mid.clone());
    let name = get_str(v, &["songname", "name", "title"]).unwrap_or_else(|| mid.clone());
    let album = get_str(v, &["albumname", "album_name"])
        .or_else(|| {
            v.pointer("/album/name")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let album_mid = get_str(v, &["albummid", "album_mid", "albumMid"])
        .or_else(|| {
            v.pointer("/album/mid")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let artists = v
        .get("singer")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|s| s.get("name").and_then(Value::as_str).map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let subtitle = get_str(v, &["subtitle"]).unwrap_or_default();
    let release_date = get_str(v, &["time_public"])
        .filter(|s| !s.is_empty())
        .or_else(|| {
            v.pointer("/album/time_public")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_default();
    let track_number = v
        .get("index_album")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    let disc_number = v
        .get("index_cd")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .and_then(|n| u32::try_from(n + 1).ok())
        .unwrap_or(0);
    let duration = v.get("interval").and_then(Value::as_u64).unwrap_or(0);
    let size_128 = v.get("size128").and_then(Value::as_u64).unwrap_or(0);
    let size_320 = v.get("size320").and_then(Value::as_u64).unwrap_or(0);
    let size_flac = v
        .get("sizeflac")
        .or_else(|| v.get("size_flac"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let preview_size = v
        .pointer("/preview/trysize")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    Some(Song {
        mid,
        media_mid,
        name,
        subtitle,
        artists,
        album,
        album_mid,
        release_date,
        track_number,
        disc_number,
        duration,
        size_128,
        size_320,
        size_flac,
        preview_size,
    })
}

fn short_url(url: &str) -> &str {
    url.rsplit('/').next().unwrap_or(url)
}

fn get_str(v: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_song() -> Value {
        json!({
            "songmid": "003os5gx3zLAc5",
            "songname": "茉莉花",
            "singer": [{"mid": "001ncRdP3smBmz", "name": "贝乐虎儿歌"}],
            "albumname": "童谣",
            "interval": 130,
            "size128": 2095043,
            "size320": 5237260,
            "sizeflac": 12871347,
            "preview": {"trysize": 481070}
        })
    }

    #[test]
    fn parses_search_result_song() {
        let song = parse_song(&sample_song()).expect("song");
        assert_eq!(song.mid, "003os5gx3zLAc5");
        // search_for_qq_cp 不返回 strMediaMid 时回落到 songmid；
        // 下载前会再调 detail() 拿到真正的 media_mid。
        assert_eq!(song.media_mid, song.mid);
        assert_eq!(song.name, "茉莉花");
        assert_eq!(song.artist_str(), "贝乐虎儿歌");
        assert_eq!(song.duration_str(), "02:10");
        assert_eq!(song.quality_flags(), "320k/128k/FLAC");
        assert_eq!(song.preview_size, 481070);
        assert_eq!(song.year(), None);
    }

    #[test]
    fn parses_detail_metadata_fields() {
        let v = json!({
            "mid": "0039MnYb0qxYhV",
            "name": "晴天",
            "subtitle": "电影插曲",
            "time_public": "2003-07-31",
            "index_album": 3,
            "index_cd": 1,
            "singer": [{"name": "周杰伦"}],
            "album": {"mid": "000MkMni19ClKG", "name": "叶惠美", "time_public": "2003-07-31"},
            "interval": 269
        });
        let song = parse_song(&v).expect("detail song");
        assert_eq!(song.subtitle, "电影插曲");
        assert_eq!(song.release_date, "2003-07-31");
        assert_eq!(song.year(), Some(2003));
        assert_eq!(song.track_number, 3);
        assert_eq!(song.disc_number, 2);
        assert_eq!(
            song.cover_url_sized(500).as_deref(),
            Some("https://y.gtimg.cn/music/photo_new/T002R500x500M000000MkMni19ClKG.jpg")
        );
    }

    #[test]
    fn quality_cycle_and_loose_parsing() {
        let mut q = Quality::Mp3_128;
        q = q.cycle_next();
        assert_eq!(q, Quality::Mp3_320);
        q = q.cycle_next();
        assert_eq!(q, Quality::Flac);
        q = q.cycle_next();
        assert_eq!(q, Quality::Mp3_128);
        assert_eq!(Quality::from_str_loose("M800"), Some(Quality::Mp3_320));
        assert_eq!(Quality::from_str_loose("sq"), Some(Quality::Flac));
        assert_eq!(Quality::from_str_loose("nope"), None);
    }

    #[test]
    fn endpoint_names_are_short() {
        assert_eq!(short_url(SEARCH_URLS[0]), "search_for_qq_cp");
    }
}
