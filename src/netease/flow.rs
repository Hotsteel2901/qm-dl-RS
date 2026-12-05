//! 网易云下载流程：取流（含 VIP 签发）→ 断点续传 → 时长校验 → 标签/歌词写入。
//!
//! 与 QQ 的 flow 模块共用同一套 FlowEvent / Outcome，CLI 的进度渲染可以直接复用。

use anyhow::{bail, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::api::Quality;
use crate::download::{self, DownloadResult};
use crate::flow::{FlowEvent, Level, Outcome};
use crate::lyric;
use crate::metadata;
use crate::probe;
use crate::util;

use super::client::{Client, Song, Stream, StreamLookup};

/// 一次网易云下载请求。
pub struct Request {
    pub quality: Quality,
    pub out: PathBuf,
    pub dry_run: bool,
    /// 下载后按详情里的时长校验整曲。
    pub verify: bool,
    /// 写入标签与封面。
    pub metadata: bool,
    /// 拉取并保存 .lrc 歌词。
    pub lyrics: bool,
    pub cancel: Option<Arc<AtomicBool>>,
}

static NEVER_CANCEL: AtomicBool = AtomicBool::new(false);

pub fn execute(
    client: &Client,
    song: &Song,
    req: &Request,
    on_event: &mut dyn FnMut(FlowEvent),
) -> Result<Outcome> {
    check_cancel(req)?;
    if !song.playable {
        warn(
            on_event,
            "服务端标记该曲目当前不可播放（可能下架或无版权），仍尝试取流".to_string(),
        );
    }
    let stream = match client.stream(song, req.quality)? {
        StreamLookup::Found(stream) => stream,
        StreamLookup::Unavailable { code, message } => {
            let hint = if !client.auth().logged_in() {
                "该曲目需要网易云会员账号：先执行 qqmusic-dl login netease，或用 --netease-cookie 提供 MUSIC_U。"
            } else if code == -110 || song.fee == 1 {
                "当前账号没有该曲目的播放权益（可能需要黑胶 VIP）。"
            } else {
                "服务端没有返回可用直链，可稍后重试或换一首。"
            };
            bail!("取流失败（code={code}）：{message}。{hint}");
        }
    };
    let quality = quality_for_level(&stream.level);
    let path = target_path(&req.out, song, &stream);

    on_event(FlowEvent::Resolved {
        quality,
        source: source_label(&stream, song),
        preview: stream.preview,
        degraded: quality != req.quality,
        expected_size: stream.size,
    });
    on_event(FlowEvent::Target {
        path: path.clone(),
        url: stream.url.clone(),
    });

    if req.dry_run {
        return Ok(Outcome::DryRun {
            path,
            url: stream.url,
        });
    }

    let cancel = req.cancel.as_deref().unwrap_or(&NEVER_CANCEL);
    let expected = stream.size;
    let resume_key = format!(
        "netease|{}|{}|{}|{}",
        song.id, stream.level, stream.br, stream.size
    );
    if download::existing_mismatch(&path, expected) {
        if download::existing_will_overwrite(&path, expected) {
            warn(
                on_event,
                "已存在更小的同名文件（可能是低音质），本次将下载并覆盖".to_string(),
            );
        } else {
            warn(
                on_event,
                "已存在同名文件且不小于本次目标；为免覆盖更高音质，本次保留原文件。如需强制替换请先删除它。".to_string(),
            );
        }
    }
    if download::resume_will_restart(&path, &resume_key) {
        warn(
            on_event,
            "音源或音质已变化，旧的 .part 已丢弃，从头下载".to_string(),
        );
    }

    let mut last_downloaded = 0u64;
    let result = download::download_with(
        client.http(),
        &stream.url,
        "https://music.163.com/",
        &path,
        quality,
        expected,
        &resume_key,
        cancel,
        &mut |downloaded, total| {
            last_downloaded = downloaded;
            on_event(FlowEvent::Progress { downloaded, total });
        },
    )?;

    let downloaded_now = matches!(result, DownloadResult::Downloaded { .. });
    match result {
        DownloadResult::Skipped { bytes } => {
            on_event(FlowEvent::Message {
                level: Level::Warn,
                text: format!("已存在，跳过（未重新下载）: {}", path.display()),
            });
            on_event(FlowEvent::Saved {
                path: path.clone(),
                bytes,
            });
            last_downloaded = bytes;
        }
        DownloadResult::Downloaded { bytes } => {
            on_event(FlowEvent::Saved {
                path: path.clone(),
                bytes,
            });
            last_downloaded = bytes;
        }
    }

    let mut verified = None;
    if req.verify && !stream.preview && song.duration > 0 {
        match probe::duration_of(&path) {
            Ok(actual) => {
                let diff = (actual - song.duration as f64).abs();
                if diff > 2.5 {
                    if downloaded_now {
                        let _ = std::fs::remove_file(&path);
                        bail!(
                            "时长校验失败：文件 {:.1}s，歌曲 {}s —— 拿到的是片段或别的版本，已删除",
                            actual,
                            song.duration
                        );
                    }
                    bail!(
                        "已有文件时长校验失败：文件 {:.1}s，歌曲 {}s；为避免误删，文件已保留",
                        actual,
                        song.duration
                    );
                }
                verified = Some(actual);
                on_event(FlowEvent::Verified {
                    actual,
                    expected: song.duration,
                });
            }
            Err(error) => on_event(FlowEvent::Message {
                level: Level::Warn,
                text: format!("校验跳过: {error}"),
            }),
        }
    }

    if downloaded_now && expected > 0 && last_downloaded != expected {
        on_event(FlowEvent::Message {
            level: Level::Warn,
            text: format!(
                "实际大小 {} 字节，与接口给的大小 {} 字节不一致（可能被服务端转码）",
                last_downloaded, expected
            ),
        });
    }

    let mut lyric_path = None;
    let mut embedded_lrc: Option<String> = None;
    if req.lyrics {
        check_cancel(req)?;
        let target_lrc = lyric::lyric_path_for(&path);
        let existing = if !downloaded_now {
            std::fs::read_to_string(&target_lrc)
                .ok()
                .filter(|text| !text.trim().is_empty())
        } else {
            None
        };
        if let Some(content) = existing {
            let parsed = lyric::parse_lrc_file(&content);
            embedded_lrc = Some(content);
            lyric_path = Some(target_lrc.clone());
            on_event(FlowEvent::LyricsSaved {
                path: target_lrc,
                lines: parsed.lines.len(),
            });
        } else {
            match client.lyric(song.id) {
                Ok(Some(data)) => {
                    let line_count = data.lines.len();
                    match lyric::save_lrc(&path, &data) {
                        Ok(saved) => {
                            embedded_lrc = Some(data.lrc);
                            lyric_path = Some(saved.clone());
                            on_event(FlowEvent::LyricsSaved {
                                path: saved,
                                lines: line_count,
                            });
                        }
                        Err(error) => warn(on_event, format!("保存歌词失败: {error:#}")),
                    }
                }
                Ok(None) => dim(on_event, "该曲目暂无歌词".to_string()),
                Err(error) => warn(on_event, format!("获取歌词失败: {error:#}")),
            }
        }
    }

    let mut metadata_written = false;
    if req.metadata {
        check_cancel(req)?;
        let need_write = downloaded_now || !metadata::has_basic_tags(&path);
        if need_write {
            let cover = song.cover_url().and_then(|url| {
                metadata::fetch_cover_url(client.http(), &url, "https://music.163.com/")
            });
            match metadata::embed_track(
                &path,
                &song.track_meta(),
                cover.as_deref(),
                embedded_lrc.as_deref(),
            ) {
                Ok(report) => {
                    metadata_written = true;
                    if let Ok(meta) = std::fs::metadata(&path) {
                        last_downloaded = meta.len();
                    }
                    on_event(FlowEvent::MetadataWritten {
                        cover: report.cover_embedded,
                        lyrics: report.lyrics_embedded,
                    });
                }
                Err(error) => warn(on_event, format!("写入元数据失败: {error:#}")),
            }
        } else {
            dim(on_event, "已有音频已含元数据，跳过写入".to_string());
        }
    }

    Ok(Outcome::Downloaded {
        path,
        bytes: last_downloaded,
        quality,
        source: source_label(&stream, song),
        preview: stream.preview,
        verified,
        metadata_written,
        lyric_path,
    })
}

fn check_cancel(req: &Request) -> Result<()> {
    if req
        .cancel
        .as_deref()
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
    {
        return Err(download::Cancelled.into());
    }
    Ok(())
}

/// level → 对外的 Quality（用于进度条与 .part 标记）。
pub fn quality_for_level(level: &str) -> Quality {
    match level {
        "lossless" | "hires" => Quality::Flac,
        "exhigh" => Quality::Mp3_320,
        _ => Quality::Mp3_128,
    }
}

fn level_display(stream: &Stream) -> String {
    match stream.level.as_str() {
        "hires" => format!("HiRes FLAC {}kbps", stream.br / 1000),
        "lossless" => format!("无损 FLAC {}kbps", stream.br / 1000),
        "exhigh" => format!("320k MP3（{}kbps）", stream.br / 1000),
        "higher" => format!("192k MP3（{}kbps）", stream.br / 1000),
        "standard" => format!("128k MP3（{}kbps）", stream.br / 1000),
        other => format!("{other}（{}kbps）", stream.br / 1000),
    }
}

fn source_label(stream: &Stream, song: &Song) -> String {
    let mut label = format!("网易云音乐 · {}", level_display(stream));
    if stream.payed && song.fee == 1 {
        label.push_str(" · 会员签发");
    }
    if stream.preview {
        label.push_str(" · 试听");
    }
    label
}

fn warn(on_event: &mut dyn FnMut(FlowEvent), text: String) {
    on_event(FlowEvent::Message {
        level: Level::Warn,
        text,
    });
}

fn dim(on_event: &mut dyn FnMut(FlowEvent), text: String) {
    on_event(FlowEvent::Message {
        level: Level::Dim,
        text,
    });
}

/// 按「歌手 - 歌名.扩展名」生成落盘路径。
pub fn target_path(out: &Path, song: &Song, stream: &Stream) -> PathBuf {
    let artist = util::sanitize(&song.artist_str());
    let title = util::sanitize(&song.name);
    let mut base = if artist.is_empty() {
        title
    } else {
        format!("{artist} - {title}")
    };
    if stream.preview {
        base.push_str(" [试听]");
    }
    if base.trim().is_empty() {
        base = song.id.to_string();
    }
    let base = util::truncate_bytes(&base, 180);
    out.join(format!("{base}.{}", stream.ext))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_song() -> Song {
        Song {
            id: 109198,
            name: "恋曲1990".to_string(),
            artists: vec!["罗大佑".to_string()],
            fee: 1,
            ..Song::default()
        }
    }

    fn sample_stream(level: &str, ext: &'static str, br: u64) -> Stream {
        Stream {
            url: "https://example.com/a.flac".to_string(),
            br,
            size: 100,
            ext,
            level: level.to_string(),
            payed: true,
            preview: false,
        }
    }

    #[test]
    fn maps_levels_to_quality() {
        assert_eq!(quality_for_level("lossless"), Quality::Flac);
        assert_eq!(quality_for_level("hires"), Quality::Flac);
        assert_eq!(quality_for_level("exhigh"), Quality::Mp3_320);
        assert_eq!(quality_for_level("standard"), Quality::Mp3_128);
    }

    #[test]
    fn builds_target_path_with_extension() {
        let stream = sample_stream("lossless", "flac", 763324);
        let path = target_path(Path::new("."), &sample_song(), &stream);
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            "罗大佑 - 恋曲1990.flac"
        );
    }

    #[test]
    fn preview_path_is_tagged() {
        let mut stream = sample_stream("standard", "mp3", 128000);
        stream.preview = true;
        let path = target_path(Path::new("out"), &sample_song(), &stream);
        assert!(path.to_string_lossy().ends_with(" [试听].mp3"));
    }
}
