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

use crate::api::{QqClient, Song};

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

/// 下载专辑封面原图（优先 500×500，失败回退 300×300）。
pub fn fetch_cover(client: &QqClient, song: &Song) -> Option<Vec<u8>> {
    for size in [500u32, 300u32] {
        let Some(url) = song.cover_url_sized(size) else {
            return None;
        };
        let Ok(resp) = client
            .client()
            .get(&url)
            .header("Referer", "https://y.qq.com/")
            .timeout(Duration::from_secs(15))
            .send()
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(bytes) = resp.bytes() else {
            continue;
        };
        if bytes.len() < MIN_COVER_BYTES || bytes.len() > MAX_COVER_BYTES {
            continue;
        }
        if detect_image_mime(&bytes).is_some() {
            return Some(bytes.to_vec());
        }
    }
    None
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

/// 将歌曲元数据、可选专辑封面与可选 LRC 歌词写入音频文件。
pub fn embed(
    path: &Path,
    song: &Song,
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

    if !song.name.trim().is_empty() {
        tag.set_title(song.name.trim().to_string());
    }
    let artist = song.artist_str();
    if !artist.trim().is_empty() {
        tag.set_artist(artist.trim().to_string());
        let album_artist = song
            .artists
            .first()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(artist.trim());
        tag.insert_text(ItemKey::AlbumArtist, album_artist.to_string());
    }
    if !song.album.trim().is_empty() {
        tag.set_album(song.album.trim().to_string());
    }
    if let Some(ts) = parse_release_timestamp(song) {
        tag.set_date(ts);
    }
    if song.track_number > 0 {
        tag.set_track(song.track_number);
    }
    if song.disc_number > 0 {
        tag.set_disk(song.disc_number);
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

fn parse_release_timestamp(song: &Song) -> Option<Timestamp> {
    let trimmed = song.release_date.trim();
    if !trimmed.is_empty() {
        if let Ok(ts) = trimmed.parse::<Timestamp>() {
            if ts.year >= 1900 {
                return Some(ts);
            }
        }
    }
    song.year().map(|y| Timestamp {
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
}
