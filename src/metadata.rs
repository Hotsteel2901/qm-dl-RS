//! 音频文件元数据（ID3v2 / Vorbis Comment / MP4 标签）与专辑封面写入。
//!
//! 基于纯 Rust 的 `lofty` 库，零外部工具依赖，支持 MP3 / FLAC / M4A 等常见格式。

use anyhow::{Context, Result};
use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::TaggedFileExt;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::items::Timestamp;
use lofty::tag::{Accessor, ItemKey, Tag, TagExt, TagType};
use std::path::Path;
use std::time::Duration;

use crate::api::{QqClient, Song, USER_AGENT};

const MAX_COVER_BYTES: usize = 8 * 1024 * 1024;
const MIN_COVER_BYTES: usize = 256;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EmbedReport {
    pub cover_embedded: bool,
    pub lyrics_embedded: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TagSummary {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub year: Option<u32>,
    pub has_cover: bool,
}

/// 与平台无关的曲目元数据，供 QQ 音乐、网易云等模块共用。
///
/// QQ 音乐可通过 [`Song::track_meta`] 转换，网易云模块可直接构造。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackMeta {
    pub title: String,
    pub artists: Vec<String>,
    pub album: String,
    pub release_date: String,
    pub track_number: u32,
    pub disc_number: u32,
}

impl TrackMeta {
    /// 多位歌手用 `/` 连接（与 [`Song::artist_str`] 的展示习惯一致）。
    pub fn artist_str(&self) -> String {
        self.artists.join("/")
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
}

impl Song {
    /// 提取平台无关的曲目元数据，供 [`embed_track`] 等通用逻辑使用。
    pub fn track_meta(&self) -> TrackMeta {
        TrackMeta {
            title: self.name.clone(),
            artists: self.artists.clone(),
            album: self.album.clone(),
            release_date: self.release_date.clone(),
            track_number: self.track_number,
            disc_number: self.disc_number,
        }
    }
}

/// 下载专辑封面原图（优先 500×500，失败回退 300×300）。
pub fn fetch_cover(client: &QqClient, song: &Song) -> Option<Vec<u8>> {
    for size in [500u32, 300u32] {
        let Some(url) = song.cover_url_sized(size) else {
            return None;
        };
        if let Some(bytes) = fetch_cover_url(client.client(), &url, "https://y.qq.com/") {
            return Some(bytes);
        }
    }
    None
}

/// 通用封面下载：按 `url` 拉取图片，失败、体积异常或不是 JPEG/PNG 时返回 `None`。
///
/// 不绑定平台：`url` 与 `referer` 均由调用方按平台传入
/// （QQ 音乐 `https://y.qq.com/`，网易云 `https://music.163.com/`）。
pub fn fetch_cover_url(
    client: &reqwest::blocking::Client,
    url: &str,
    referer: &str,
) -> Option<Vec<u8>> {
    let resp = cover_request(client, url, referer).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().ok()?;
    if accepted_cover_mime(&bytes).is_none() {
        return None;
    }
    Some(bytes.to_vec())
}

/// 构造封面请求：统一 UA + 平台 Referer，15s 停顿超时。
fn cover_request(
    client: &reqwest::blocking::Client,
    url: &str,
    referer: &str,
) -> reqwest::blocking::RequestBuilder {
    let mut req = client
        .get(url)
        .header("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(15));
    if !referer.trim().is_empty() {
        req = req.header("Referer", referer);
    }
    req
}

/// 封面体积与图片格式校验：太小/太大或不是 JPEG/PNG 时返回 `None`。
fn accepted_cover_mime(bytes: &[u8]) -> Option<MimeType> {
    if bytes.len() < MIN_COVER_BYTES || bytes.len() > MAX_COVER_BYTES {
        return None;
    }
    detect_image_mime(bytes)
}

/// 快速检查音频文件是否已包含基础标签（标题 + 歌手）。
pub fn has_basic_tags(path: &Path) -> bool {
    let Ok(probe) = Probe::open(path) else {
        return false;
    };
    let Ok(tagged) = probe
        .options(ParseOptions::new().read_properties(false))
        .read()
    else {
        return false;
    };
    tagged
        .primary_tag()
        .or_else(|| tagged.first_tag())
        .is_some_and(|t| {
            t.title().is_some_and(|s| !s.trim().is_empty())
                && t.artist().is_some_and(|s| !s.trim().is_empty())
        })
}

/// 快速读取音频文件内嵌标签摘要（不解析音频帧，供本地曲库展示）。
pub fn read_summary(path: &Path) -> Option<TagSummary> {
    let tagged = Probe::open(path)
        .ok()?
        .options(ParseOptions::new().read_properties(false))
        .read()
        .ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    let title = tag
        .title()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let artist = tag
        .artist()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let album = tag
        .album()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let year = tag.date().map(|ts| ts.year as u32).filter(|&y| y > 0);
    let has_cover = !tag.pictures().is_empty();
    Some(TagSummary {
        title,
        artist,
        album,
        year,
        has_cover,
    })
}

/// 将曲目元数据、可选专辑封面与可选 LRC 歌词写入音频文件（平台无关）。
///
/// 元数据来自 [`TrackMeta`]：QQ 音乐用 [`Song::track_meta`] 转换，
/// 网易云等模块直接构造。
pub fn embed_track(
    path: &Path,
    meta: &TrackMeta,
    cover: Option<&[u8]>,
    lrc: Option<&str>,
) -> Result<EmbedReport> {
    let mut tagged = Probe::open(path)
        .with_context(|| format!("打开音频文件失败: {}", path.display()))?
        .options(ParseOptions::new().read_properties(false))
        .read()
        .with_context(|| format!("识别音频格式失败: {}", path.display()))?;

    let tag_type = tagged.primary_tag_type();
    if tagged.primary_tag().is_none() {
        tagged.insert_tag(Tag::new(tag_type));
    }
    let tag = tagged
        .primary_tag_mut()
        .context("该音频格式不支持写入元数据标签")?;

    if !meta.title.trim().is_empty() {
        tag.set_title(meta.title.trim().to_string());
    }
    let artist = meta.artist_str();
    if !artist.trim().is_empty() {
        tag.set_artist(artist.trim().to_string());
        let album_artist = meta
            .artists
            .first()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(artist.trim());
        tag.insert_text(ItemKey::AlbumArtist, album_artist.to_string());
    }
    if !meta.album.trim().is_empty() {
        tag.set_album(meta.album.trim().to_string());
    }
    if let Some(ts) = parse_release_timestamp(meta) {
        tag.set_date(ts);
    }
    if meta.track_number > 0 {
        tag.set_track(meta.track_number);
    }
    if meta.disc_number > 0 {
        tag.set_disk(meta.disc_number);
    }

    let mut report = EmbedReport::default();

    if let Some(lrc_text) = lrc.map(str::trim).filter(|s| !s.is_empty()) {
        // lofty 0.25: ID3v2 仅支持 UnsyncLyrics (USLT)，Vorbis 使用标准 LYRICS。
        let key = match tag_type {
            TagType::VorbisComments => ItemKey::Lyrics,
            _ => ItemKey::UnsyncLyrics,
        };
        if tag.insert_text(key, lrc_text.to_string()) {
            report.lyrics_embedded = true;
        }
    }

    if let Some(bytes) = cover {
        if let Some(mime) = detect_image_mime(bytes) {
            tag.remove_picture_type(PictureType::CoverFront);
            let pic = Picture::unchecked(bytes.to_vec())
                .pic_type(PictureType::CoverFront)
                .mime_type(mime)
                .build();
            tag.push_picture(pic);
            report.cover_embedded = true;
        }
    }

    tag.save_to_path(path, WriteOptions::default())
        .with_context(|| format!("写入音频元数据失败: {}", path.display()))?;

    Ok(report)
}

/// 将 QQ 歌曲的元数据、专辑封面与歌词写入音频文件。
///
/// [`embed_track`] 的薄包装，保持 flow 等调用方原有用法不变。
pub fn embed(
    path: &Path,
    song: &Song,
    cover: Option<&[u8]>,
    lrc: Option<&str>,
) -> Result<EmbedReport> {
    embed_track(path, &song.track_meta(), cover, lrc)
}

fn parse_release_timestamp(meta: &TrackMeta) -> Option<Timestamp> {
    let trimmed = meta.release_date.trim();
    if !trimmed.is_empty() {
        if let Ok(ts) = trimmed.parse::<Timestamp>() {
            if ts.year >= 1900 {
                return Some(ts);
            }
        }
    }
    meta.year().map(|y| Timestamp {
        year: y as u16,
        ..Timestamp::default()
    })
}

fn detect_image_mime(bytes: &[u8]) -> Option<MimeType> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some(MimeType::Jpeg)
    } else if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        Some(MimeType::Png)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("qqmusic-dl-meta-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn sample_song() -> Song {
        Song {
            mid: "0039MnYb0qxYhV".into(),
            media_mid: "003Qui1q2u1Zho".into(),
            name: "晴天".into(),
            artists: vec!["周杰伦".into()],
            album: "叶惠美".into(),
            album_mid: "000MkMni19ClKG".into(),
            release_date: "2003-07-31".into(),
            track_number: 3,
            disc_number: 1,
            duration: 269,
            ..Default::default()
        }
    }

    /// 构造若干个有效的 MPEG1 Layer III 128kbps 44.1kHz 帧（每帧 417 字节）。
    fn minimal_mp3_bytes(frames: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(frames * 417);
        for _ in 0..frames {
            let mut frame = vec![0u8; 417];
            frame[0] = 0xFF;
            frame[1] = 0xFB; // MPEG1, Layer III, no CRC
            frame[2] = 0x90; // 128kbps, 44100Hz, no padding
            frame[3] = 0x00;
            out.extend_from_slice(&frame);
        }
        out
    }

    /// 构造一个最小的合法 FLAC 文件（44.1kHz, 44100 samples = 1.0s）。
    fn minimal_flac_bytes() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"fLaC");
        // Last metadata block (0x80) | STREAMINFO (0), length = 34
        out.extend_from_slice(&[0x80, 0x00, 0x00, 34]);
        let mut si = [0u8; 34];
        // min/max block size = 4096
        si[0..2].copy_from_slice(&4096u16.to_be_bytes());
        si[2..4].copy_from_slice(&4096u16.to_be_bytes());
        // sample_rate=44100 (20 bits), channels-1=1 (3 bits), bps-1=15 (5 bits), total_samples=44100 (36 bits)
        let packed: u64 = (44100u64 << 44) | (1u64 << 41) | (15u64 << 36) | 44100u64;
        si[10..18].copy_from_slice(&packed.to_be_bytes());
        out.extend_from_slice(&si);
        out
    }

    fn fake_jpeg() -> Vec<u8> {
        let mut b = vec![0xFF, 0xD8, 0xFF, 0xE0];
        b.extend_from_slice(&[0u8; 300]);
        b.extend_from_slice(&[0xFF, 0xD9]);
        b
    }

    #[test]
    fn embeds_mp3_tags_cover_and_lyrics_without_breaking_duration_probe() {
        let dir = temp_dir("mp3");
        let path = dir.join("song.mp3");
        fs::write(&path, minimal_mp3_bytes(40)).expect("write mp3");
        let before = crate::probe::duration_of(&path).expect("duration before");

        let song = sample_song();
        let cover = fake_jpeg();
        let report =
            embed(&path, &song, Some(&cover), Some("[00:01.00]故事的小黄花")).expect("embed mp3");
        assert!(report.cover_embedded);
        assert!(report.lyrics_embedded);
        assert!(has_basic_tags(&path));

        let summary = read_summary(&path).expect("summary");
        assert_eq!(summary.title.as_deref(), Some("晴天"));
        assert_eq!(summary.artist.as_deref(), Some("周杰伦"));
        assert_eq!(summary.album.as_deref(), Some("叶惠美"));
        assert_eq!(summary.year, Some(2003));
        assert!(summary.has_cover);

        let after = crate::probe::duration_of(&path).expect("duration after");
        assert!((before - after).abs() < 0.05);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn embeds_flac_tags_cover_and_lyrics_without_breaking_duration_probe() {
        let dir = temp_dir("flac");
        let path = dir.join("song.flac");
        fs::write(&path, minimal_flac_bytes()).expect("write flac");
        let before = crate::probe::duration_of(&path).expect("duration before");

        let song = sample_song();
        let cover = fake_jpeg();
        let report =
            embed(&path, &song, Some(&cover), Some("[00:01.00]故事的小黄花")).expect("embed flac");
        assert!(report.cover_embedded);
        assert!(report.lyrics_embedded);
        assert!(has_basic_tags(&path));

        let summary = read_summary(&path).expect("summary");
        assert_eq!(summary.title.as_deref(), Some("晴天"));
        assert_eq!(summary.artist.as_deref(), Some("周杰伦"));
        assert_eq!(summary.album.as_deref(), Some("叶惠美"));
        assert_eq!(summary.year, Some(2003));
        assert!(summary.has_cover);

        let after = crate::probe::duration_of(&path).expect("duration after");
        assert!((before - after).abs() < 0.01);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn track_meta_maps_song_fields_and_artist_str() {
        let song = sample_song();
        let meta = song.track_meta();
        assert_eq!(meta.title, "晴天");
        assert_eq!(meta.artists, vec!["周杰伦".to_string()]);
        assert_eq!(meta.album, "叶惠美");
        assert_eq!(meta.release_date, "2003-07-31");
        assert_eq!(meta.track_number, 3);
        assert_eq!(meta.disc_number, 1);
        assert_eq!(meta.artist_str(), "周杰伦");
        assert_eq!(meta.year(), Some(2003));

        // 多歌手用 / 连接。
        let mut multi = meta.clone();
        multi.artists = vec!["A".into(), "B".into()];
        assert_eq!(multi.artist_str(), "A/B");

        // 发行日期为空或非法时没有年份。
        multi.release_date = String::new();
        assert_eq!(multi.year(), None);
        multi.release_date = "不是日期".into();
        assert_eq!(multi.year(), None);
    }

    /// 通用嵌入：直接用 TrackMeta 写标签 / 封面 / 歌词（模拟网易云等模块的用法）。
    #[test]
    fn embed_track_writes_meta_cover_and_lyrics() {
        let dir = temp_dir("track-meta");
        let path = dir.join("song.flac");
        fs::write(&path, minimal_flac_bytes()).expect("write flac");

        let meta = TrackMeta {
            title: "晴天".into(),
            artists: vec!["周杰伦".into()],
            album: "叶惠美".into(),
            release_date: "2003-07-31".into(),
            track_number: 3,
            disc_number: 2,
        };
        let cover = fake_jpeg();
        let report = embed_track(&path, &meta, Some(&cover), Some("[00:01.00]故事的小黄花"))
            .expect("embed_track");
        assert!(report.cover_embedded);
        assert!(report.lyrics_embedded);

        let summary = read_summary(&path).expect("summary");
        assert_eq!(summary.title.as_deref(), Some("晴天"));
        assert_eq!(summary.artist.as_deref(), Some("周杰伦"));
        assert_eq!(summary.album.as_deref(), Some("叶惠美"));
        assert_eq!(summary.year, Some(2003));
        assert!(summary.has_cover);

        let _ = fs::remove_dir_all(&dir);
    }

    /// embed 薄包装与 embed_track 的写入结果一致。
    #[test]
    fn embed_wrapper_matches_embed_track() {
        let dir = temp_dir("wrapper-parity");
        let via_song = dir.join("song.mp3");
        let via_meta = dir.join("meta.mp3");
        fs::write(&via_song, minimal_mp3_bytes(20)).expect("write song mp3");
        fs::write(&via_meta, minimal_mp3_bytes(20)).expect("write meta mp3");

        let song = sample_song();
        let meta = song.track_meta();
        let cover = fake_jpeg();
        let lrc = "[00:01.00]故事的小黄花";
        let a = embed(&via_song, &song, Some(&cover), Some(lrc)).expect("embed");
        let b = embed_track(&via_meta, &meta, Some(&cover), Some(lrc)).expect("embed_track");
        assert_eq!(a, b);
        assert!(a.cover_embedded && a.lyrics_embedded);

        let sa = read_summary(&via_song).expect("summary a");
        let sb = read_summary(&via_meta).expect("summary b");
        assert_eq!(sa.title, sb.title);
        assert_eq!(sa.artist, sb.artist);
        assert_eq!(sa.album, sb.album);
        assert_eq!(sa.year, sb.year);
        assert_eq!(sa.has_cover, sb.has_cover);

        let _ = fs::remove_dir_all(&dir);
    }

    /// 封面请求按平台拼装 Referer；未提供 Referer 时省略该头。
    #[test]
    fn cover_request_carries_platform_referer() {
        let client = reqwest::blocking::Client::new();
        let req = cover_request(
            &client,
            "https://p1.music.126.net/cover.jpg",
            "https://music.163.com/",
        )
        .build()
        .expect("build cover request");
        assert_eq!(
            req.headers().get("Referer").and_then(|v| v.to_str().ok()),
            Some("https://music.163.com/")
        );
        assert_eq!(
            req.headers()
                .get("User-Agent")
                .and_then(|v| v.to_str().ok()),
            Some(USER_AGENT)
        );

        let req = cover_request(&client, "https://y.gtimg.cn/cover.jpg", "  ")
            .build()
            .expect("build cover request without referer");
        assert!(req.headers().get("Referer").is_none());
    }

    #[test]
    fn cover_mime_validation_rejects_bad_payloads() {
        let cover = fake_jpeg();
        assert!(matches!(accepted_cover_mime(&cover), Some(MimeType::Jpeg)));
        assert!(accepted_cover_mime(&vec![0u8; MIN_COVER_BYTES - 1]).is_none());
        assert!(accepted_cover_mime(&vec![0u8; MAX_COVER_BYTES + 1]).is_none());
        // 体积合法但不是 JPEG/PNG。
        assert!(accepted_cover_mime(&vec![0u8; MIN_COVER_BYTES + 10]).is_none());
    }
}
