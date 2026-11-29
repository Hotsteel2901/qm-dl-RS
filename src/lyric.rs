//! 逐行歌词拉取、解析、双语合并与 LRC 落盘。
//!
//! 优先走 QQ 音乐 `musicu.fcg`（`PlayLyricInfo.GetPlayLyricInfo`），
//! 匿名即可同时拿到原文与中文翻译；失败或为空时回落到旧版 `fcg_query_lyric_new.fcg`。

use anyhow::{bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::api::QqClient;

const MUSICU_URL: &str = "https://u.y.qq.com/cgi-bin/musicu.fcg";
const LEGACY_LYRIC_URL: &str = "https://c.y.qq.com/lyric/fcgi-bin/fcg_query_lyric_new.fcg";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LyricLine {
    pub time_ms: u64,
    pub time: String,
    pub text: String,
    pub trans: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LyricData {
    /// 原始 LRC 文本（已解码 HTML 实体）。
    pub raw: String,
    /// 原始翻译 LRC 文本（若无则为空串）。
    pub trans: String,
    /// 最终标准 UTF-8 LRC（有翻译时按同时间戳逐行合并）。
    pub lrc: String,
    /// 结构化逐行歌词（按时间戳升序）。
    pub lines: Vec<LyricLine>,
    /// 是否包含有效中文翻译行。
    pub has_trans: bool,
}

impl LyricData {
    pub fn to_json(&self, mid: &str) -> Value {
        let lines: Vec<Value> = self
            .lines
            .iter()
            .map(|l| {
                json!({
                    "time_ms": l.time_ms,
                    "time": l.time,
                    "text": l.text,
                    "trans": l.trans,
                })
            })
            .collect();
        json!({
            "ok": true,
            "mid": mid,
            "has_lyric": !self.lrc.trim().is_empty(),
            "has_trans": self.has_trans,
            "line_count": self.lines.len(),
            "lyric": self.raw,
            "trans": self.trans,
            "lrc": self.lrc,
            "lines": lines,
        })
    }
}

/// 对应音频文件的同目录 `.lrc` 路径。
pub fn lyric_path_for(audio_path: &Path) -> PathBuf {
    audio_path.with_extension("lrc")
}

/// 原子写入 `.lrc` 文件（UTF-8，换行统一 `\n`）。
pub fn save_lrc(audio_path: &Path, data: &LyricData) -> Result<PathBuf> {
    let dest = lyric_path_for(audio_path);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建歌词目录失败: {}", parent.display()))?;
    }
    let tmp = PathBuf::from(format!("{}.{}.tmp", dest.display(), std::process::id()));
    let content = if data.lrc.ends_with('\n') {
        data.lrc.clone()
    } else {
        format!("{}\n", data.lrc)
    };
    let write_res = (|| -> Result<()> {
        fs::write(&tmp, content.as_bytes())
            .with_context(|| format!("写入临时歌词文件失败: {}", tmp.display()))?;
        #[cfg(windows)]
        if dest.exists() {
            let _ = fs::remove_file(&dest);
        }
        fs::rename(&tmp, &dest)
            .with_context(|| format!("保存歌词文件失败: {}", dest.display()))?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res?;
    Ok(dest)
}

/// 拉取歌曲逐行歌词（匿名可用）。无歌词时返回 `Ok(None)`。
pub fn fetch(client: &QqClient, mid: &str) -> Result<Option<LyricData>> {
    let mut last_err = None;
    match fetch_musicu(client, mid) {
        Ok(Some(data)) => return Ok(Some(data)),
        Ok(None) => {}
        Err(e) => last_err = Some(e),
    }
    match fetch_legacy(client, mid) {
        Ok(Some(data)) => Ok(Some(data)),
        Ok(None) => {
            if let Some(e) = last_err {
                // 主通道报错且兜底也无歌词时返回 None 还是 Err？
                // 旧接口已正常应答（只是无歌词），说明歌曲确实没有歌词，而非网络故障。
                let _ = e;
            }
            Ok(None)
        }
        Err(e) => {
            if let Some(first) = last_err {
                bail!("获取歌词失败（主通道: {first:#}；兜底: {e:#}）")
            } else {
                Err(e)
            }
        }
    }
}

fn fetch_musicu(client: &QqClient, mid: &str) -> Result<Option<LyricData>> {
    let body = json!({
        "comm": {
            "ct": 24,
            "cv": 0,
            "format": "json"
        },
        "req_0": {
            "module": "music.musichallSong.PlayLyricInfo",
            "method": "GetPlayLyricInfo",
            "param": {
                "songMID": mid,
                "crypt": 0,
                "lyric": 1,
                "trans": 1,
                "roma": 0,
                "qrc": 0
            }
        }
    });
    let resp = client
        .client()
        .post(MUSICU_URL)
        .header("Referer", "https://y.qq.com/")
        .header("Origin", "https://y.qq.com")
        .json(&body)
        .send()
        .context("请求 PlayLyricInfo 失败")?;
    let status = resp.status();
    let text = resp.text().context("读取歌词响应失败")?;
    if !status.is_success() {
        bail!("PlayLyricInfo 返回 HTTP {status}");
    }
    let v: Value = serde_json::from_str(&text).context("解析 PlayLyricInfo JSON 失败")?;
    let data = match v.pointer("/req_0/data") {
        Some(d) => d,
        None => return Ok(None),
    };
    let raw_b64 = data.get("lyric").and_then(Value::as_str).unwrap_or("");
    let trans_b64 = data.get("trans").and_then(Value::as_str).unwrap_or("");
    build_from_base64(raw_b64, trans_b64)
}

fn fetch_legacy(client: &QqClient, mid: &str) -> Result<Option<LyricData>> {
    let resp = client
        .client()
        .get(LEGACY_LYRIC_URL)
        .query(&[("songmid", mid), ("format", "json"), ("nobase64", "0")])
        .header("Referer", "https://y.qq.com/")
        .send()
        .context("请求 fcg_query_lyric_new 失败")?;
    let status = resp.status();
    let text = resp.text().context("读取旧版歌词响应失败")?;
    if !status.is_success() {
        bail!("旧版歌词接口返回 HTTP {status}");
    }
    let v: Value = serde_json::from_str(&text).context("解析旧版歌词 JSON 失败")?;
    let retcode = v.get("retcode").and_then(Value::as_i64).unwrap_or(-1);
    let code = v.get("code").and_then(Value::as_i64).unwrap_or(0);
    if retcode != 0 || code != 0 {
        return Ok(None);
    }
    let raw_b64 = v.get("lyric").and_then(Value::as_str).unwrap_or("");
    let trans_b64 = v.get("trans").and_then(Value::as_str).unwrap_or("");
    build_from_base64(raw_b64, trans_b64)
}

fn build_from_base64(raw_b64: &str, trans_b64: &str) -> Result<Option<LyricData>> {
    let raw = decode_b64_text(raw_b64)?;
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let trans = decode_b64_text(trans_b64).unwrap_or_default();
    Ok(Some(parse_lrc(&raw, &trans)))
}

fn decode_b64_text(b64: &str) -> Result<String> {
    let compact: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return Ok(String::new());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .context("歌词 Base64 解码失败")?;
    let decoded = String::from_utf8_lossy(&bytes).into_owned();
    Ok(unescape_html(&decoded).replace("\r\n", "\n").replace('\r', "\n"))
}

/// 解析原文 LRC 与可选翻译 LRC，合并为逐行结构与标准 LRC 文本。
pub fn parse_lrc(raw: &str, trans: &str) -> LyricData {
    let raw_clean = raw.replace("\r\n", "\n").replace('\r', "\n");
    let trans_clean = trans.replace("\r\n", "\n").replace('\r', "\n");

    let (headers, mut main_lines) = extract_lrc_lines(&raw_clean);
    let (_, trans_raw_lines) = extract_lrc_lines(&trans_clean);

    // 过滤翻译中的空行与 QQ 占位符 `//`
    let mut trans_map: HashMap<u64, Vec<String>> = HashMap::new();
    let mut trans_list: Vec<(u64, String)> = Vec::new();
    for (ms, text) in trans_raw_lines {
        let t = text.trim();
        if t.is_empty() || t == "//" {
            continue;
        }
        trans_map.entry(ms).or_default().push(t.to_string());
        trans_list.push((ms, t.to_string()));
    }

    if main_lines.is_empty() {
        // 兜底：无时间戳的纯文本歌词
        let plain: Vec<LyricLine> = raw_clean
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| LyricLine {
                time_ms: 0,
                time: String::new(),
                text: l.to_string(),
                trans: None,
            })
            .collect();
        return LyricData {
            raw: raw_clean.trim().to_string(),
            trans: trans_clean.trim().to_string(),
            lrc: raw_clean.trim().to_string(),
            lines: plain,
            has_trans: false,
        };
    }

    main_lines.sort_by_key(|(ms, _)| *ms);

    let mut has_trans = false;
    let mut lines = Vec::with_capacity(main_lines.len());
    for (ms, text) in main_lines {
        let matched = if let Some(exact) = trans_map.get(&ms).and_then(|v| v.first()) {
            Some(exact.clone())
        } else {
            // 允许 <= 120ms 的微小时间偏差
            trans_list
                .iter()
                .filter(|(tms, _)| tms.abs_diff(ms) <= 120)
                .min_by_key(|(tms, _)| tms.abs_diff(ms))
                .map(|(_, s)| s.clone())
        };
        if matched.is_some() {
            has_trans = true;
        }
        lines.push(LyricLine {
            time_ms: ms,
            time: format_timestamp(ms),
            text,
            trans: matched,
        });
    }

    let mut out = String::new();
    for h in &headers {
        out.push_str(h);
        out.push('\n');
    }
    for line in &lines {
        out.push('[');
        out.push_str(&line.time);
        out.push(']');
        out.push_str(&line.text);
        out.push('\n');
        if let Some(t) = &line.trans {
            out.push('[');
            out.push_str(&line.time);
            out.push(']');
            out.push_str(t);
            out.push('\n');
        }
    }

    LyricData {
        raw: raw_clean.trim().to_string(),
        trans: trans_clean.trim().to_string(),
        lrc: out.trim_end_matches('\n').to_string(),
        lines,
        has_trans,
    }
}

/// 解析已落盘的本地 `.lrc` 文件（兼容同时间戳双语行）。
pub fn parse_lrc_file(content: &str) -> LyricData {
    let clean = content.replace("\r\n", "\n").replace('\r', "\n");
    let (_, mut entries) = extract_lrc_lines(&clean);
    if entries.is_empty() {
        return parse_lrc(&clean, "");
    }
    entries.sort_by_key(|(ms, _)| *ms);

    let mut lines: Vec<LyricLine> = Vec::with_capacity(entries.len());
    let mut has_trans = false;
    for (ms, text) in entries {
        if let Some(last) = lines.last_mut() {
            if last.time_ms == ms && last.trans.is_none() && !text.trim().is_empty() {
                last.trans = Some(text);
                has_trans = true;
                continue;
            }
        }
        lines.push(LyricLine {
            time_ms: ms,
            time: format_timestamp(ms),
            text,
            trans: None,
        });
    }

    LyricData {
        raw: clean.trim().to_string(),
        trans: String::new(),
        lrc: clean.trim().to_string(),
        lines,
        has_trans,
    }
}

fn extract_lrc_lines(input: &str) -> (Vec<String>, Vec<(u64, String)>) {
    let mut headers = Vec::new();
    let mut lines = Vec::new();

    for raw_line in input.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut rest = line;
        let mut stamps = Vec::new();
        while rest.starts_with('[') {
            let Some(end) = rest.find(']') else {
                break;
            };
            let tag = &rest[1..end];
            if let Some(ms) = parse_timestamp(tag) {
                stamps.push(ms);
                rest = &rest[end + 1..];
            } else {
                break;
            }
        }
        if !stamps.is_empty() {
            let text = rest.trim().to_string();
            for ms in stamps {
                lines.push((ms, text.clone()));
            }
        } else if is_meta_tag(line) {
            headers.push(line.to_string());
        }
    }
    (headers, lines)
}

fn is_meta_tag(line: &str) -> bool {
    if !(line.starts_with('[') && line.ends_with(']')) {
        return false;
    }
    let inner = &line[1..line.len() - 1];
    let Some((key, _)) = inner.split_once(':') else {
        return false;
    };
    matches!(
        key.to_ascii_lowercase().as_str(),
        "ti" | "ar" | "al" | "au" | "by" | "offset" | "re" | "ve" | "length"
    )
}

/// 解析 `mm:ss.xx` / `mm:ss.xxx` / `mm:ss:xx` / `mm:ss` 为毫秒。
fn parse_timestamp(tag: &str) -> Option<u64> {
    let (min_s, sec_part) = tag.split_once(':')?;
    if min_s.is_empty() || !min_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mins: u64 = min_s.parse().ok()?;
    let (sec_s, frac_s) = match sec_part.split_once('.').or_else(|| sec_part.split_once(':')) {
        Some((s, f)) => (s, f),
        None => (sec_part, ""),
    };
    if sec_s.is_empty() || !sec_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs: u64 = sec_s.parse().ok()?;
    let ms = if frac_s.is_empty() {
        0
    } else if !frac_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    } else {
        match frac_s.len() {
            1 => frac_s.parse::<u64>().ok()? * 100,
            2 => frac_s.parse::<u64>().ok()? * 10,
            _ => frac_s[..3].parse::<u64>().ok()?,
        }
    };
    Some(mins * 60_000 + secs * 1000 + ms)
}

fn format_timestamp(ms: u64) -> String {
    let mins = ms / 60_000;
    let secs = (ms % 60_000) / 1000;
    let centis = (ms % 1000) / 10;
    format!("{mins:02}:{secs:02}.{centis:02}")
}

fn unescape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let Some(semi) = rest.find(';') else {
            out.push_str(rest);
            return out;
        };
        let entity = &rest[1..semi];
        let decoded = match entity {
            "apos" => Some('\''),
            "quot" => Some('"'),
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "nbsp" => Some(' '),
            s if s.starts_with("#x") || s.starts_with("#X") => {
                u32::from_str_radix(&s[2..], 16).ok().and_then(char::from_u32)
            }
            s if s.starts_with('#') => s[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        if let Some(ch) = decoded {
            out.push(ch);
            rest = &rest[semi + 1..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_merges_bilingual_lrc() {
        let raw = "[ti:Shape of You]\n[ar:Ed Sheeran]\n[00:00.00]Shape of You - Ed Sheeran\n[00:09.55]The club isn't the best place\n[00:11.99]So the bar is where I go\n";
        let trans = "[ti:Shape of You]\n[00:00.00]//\n[00:09.55]俱乐部不是最佳场所\n[00:12.01]所以酒吧很适合我\n";
        let data = parse_lrc(raw, trans);
        assert!(data.has_trans);
        assert_eq!(data.lines.len(), 3);
        assert_eq!(data.lines[0].trans, None);
        assert_eq!(data.lines[1].time_ms, 9550);
        assert_eq!(data.lines[1].time, "00:09.55");
        assert_eq!(data.lines[1].trans.as_deref(), Some("俱乐部不是最佳场所"));
        assert_eq!(data.lines[2].trans.as_deref(), Some("所以酒吧很适合我"));
        assert!(data.lrc.contains("[ti:Shape of You]\n"));
        assert!(data
            .lrc
            .contains("[00:09.55]The club isn't the best place\n[00:09.55]俱乐部不是最佳场所\n"));

        // 落盘后再读回能够还原双语逐行结构
        let reparsed = parse_lrc_file(&data.lrc);
        assert!(reparsed.has_trans);
        assert_eq!(reparsed.lines.len(), 3);
        assert_eq!(reparsed.lines[1].text, "The club isn't the best place");
        assert_eq!(
            reparsed.lines[1].trans.as_deref(),
            Some("俱乐部不是最佳场所")
        );
    }

    #[test]
    fn expands_multi_timestamp_lines_and_unescapes_entities() {
        let raw = unescape_html("[00:10.50][01:02.005]Don&apos;t stop &amp; &#39;go&#39;");
        let data = parse_lrc(&raw, "");
        assert!(!data.has_trans);
        assert_eq!(data.lines.len(), 2);
        assert_eq!(data.lines[0].time_ms, 10_500);
        assert_eq!(data.lines[1].time_ms, 62_005);
        assert_eq!(data.lines[0].text, "Don't stop & 'go'");
        assert_eq!(data.lines[1].text, "Don't stop & 'go'");
    }

    #[test]
    fn lyric_path_replaces_audio_extension() {
        assert_eq!(
            lyric_path_for(Path::new("/tmp/周杰伦 - 晴天.flac")),
            PathBuf::from("/tmp/周杰伦 - 晴天.lrc")
        );
    }
}
