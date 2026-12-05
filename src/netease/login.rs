//! 网易云音乐扫码登录。
//!
//! 链路（全部 weapi 签名，已用 Reqable 抓包核对）：
//!
//!   1. POST /weapi/login/qrcode/unikey?type=1   {type:1}          -> unikey
//!   2. 二维码内容 = https://music.163.com/login?codekey=<unikey>
//!   3. POST /weapi/login/qrcode/client/login    {key,type:1}
//!        code 800 二维码过期 / 801 等待扫码 / 802 已扫码待确认 / 803 登录成功
//!   4. 成功那次响应的 Set-Cookie 里带 MUSIC_U / __csrf 等票据，收下来即为登录态。

use anyhow::{bail, Context, Result};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::client::{Client, NeteaseAuth};

pub struct LoginOptions {
    pub timeout: Duration,
    pub proxy: Option<String>,
    pub insecure: bool,
}

fn qr_cache_path() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")
        });
    base.join("qqmusic-dl").join("qr-netease.png")
}

/// 开始新一轮登录前清掉旧二维码，避免 WebUI 先展示上一轮的码。
pub fn clear_qr() {
    let _ = std::fs::remove_file(qr_cache_path());
}

/// 取最近一次网易云扫码登录写下的二维码 PNG（WebUI / Android 轮询展示用）。
pub fn qr_image() -> Option<(Vec<u8>, &'static str, u128)> {
    let path = qr_cache_path();
    let meta = std::fs::metadata(&path).ok()?;
    if meta.len() == 0 {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    if !bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        return None;
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    Some((bytes, "image/png", mtime))
}

/// 将二维码内容编码为高对比度 PNG 写入缓存（原子替换，供 WebUI 与移动客户端读取）。
fn save_qr_png(content: &str) -> Result<PathBuf> {
    let code = qrcode::QrCode::with_error_correction_level(content.as_bytes(), qrcode::EcLevel::M)
        .context("二维码内容无法编码")?;
    let modules = code.width();
    let colors = code.to_colors();
    let quiet = 4usize;
    let scale = 8usize;
    let total_modules = modules + quiet * 2;
    let img_size = (total_modules * scale) as u32;
    let mut img = image::GrayImage::from_pixel(img_size, img_size, image::Luma([255u8]));

    for y in 0..modules {
        for x in 0..modules {
            if colors[y * modules + x] == qrcode::Color::Dark {
                let px0 = ((x + quiet) * scale) as u32;
                let py0 = ((y + quiet) * scale) as u32;
                for dy in 0..scale as u32 {
                    for dx in 0..scale as u32 {
                        img.put_pixel(px0 + dx, py0 + dy, image::Luma([0u8]));
                    }
                }
            }
        }
    }

    let path = qr_cache_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建二维码缓存目录失败: {}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("png.{}.tmp", std::process::id()));
    let result = (|| -> Result<()> {
        let mut buf = Vec::new();
        let dyn_img = image::DynamicImage::ImageLuma8(img);
        dyn_img
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .context("编码网易云二维码 PNG 失败")?;
        std::fs::write(&tmp, &buf)
            .with_context(|| format!("写入临时二维码失败: {}", tmp.display()))?;
        #[cfg(windows)]
        {
            let _ = std::fs::remove_file(&path);
        }
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("替换二维码缓存失败: {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result?;
    Ok(path)
}

/// 执行扫码登录，成功后返回新登录态（不落盘，由调用方决定写哪里）。
pub fn login(opts: &LoginOptions) -> Result<NeteaseAuth> {
    let anonymous = NeteaseAuth::anonymous();
    let client = Client::new(anonymous, opts.proxy.as_deref(), opts.insecure)?;

    let key = client.qr_unikey().context("获取网易云登录二维码失败")?;
    let content = format!("https://music.163.com/login?codekey={key}");
    let _ = save_qr_png(&content);
    show_qr(&content)?;

    let started = Instant::now();
    let tty = std::io::stdout().is_terminal();
    let mut scanned = false;
    loop {
        if started.elapsed() > opts.timeout {
            bail!("等待扫码超时（{}s）", opts.timeout.as_secs());
        }
        std::thread::sleep(Duration::from_secs(2));
        let (code, message, cookie) = client.qr_check(&key)?;
        match code {
            800 => bail!("二维码已过期，请重新执行 qqmusic-dl login netease"),
            801 => {
                if !scanned && tty {
                    print!("\r  等待扫码…            ");
                    let _ = std::io::stdout().flush();
                }
            }
            802 => {
                if !scanned {
                    scanned = true;
                    progress_line(tty, "已扫码，请在手机上确认…");
                }
            }
            803 => {
                progress_line(tty, "手机端已确认，正在换取登录态…");
                if cookie.trim().is_empty() {
                    bail!("登录成功但响应没有下发 Cookie（可能被风控），请重试");
                }
                let auth = NeteaseAuth::from_cookie(&cookie, "网易云扫码登录");
                if !auth.logged_in() {
                    bail!("登录响应里没有 MUSIC_U，无法作为登录态使用");
                }
                clear_qr();
                return Ok(auth);
            }
            other => {
                let message = if message.is_empty() {
                    "未知状态".to_string()
                } else {
                    message
                };
                println!("\r  状态 {other}（{message}），继续等待…");
            }
        }
    }
}

fn progress_line(tty: bool, message: &str) {
    if tty {
        println!("\r  {message}            ");
    } else {
        println!("  {message}");
    }
}

/// 把二维码内容渲染到终端（半块字符，行高 2:1 折算，四周留静默区）。
fn show_qr(content: &str) -> Result<()> {
    println!();
    println!(
        "  {} {}",
        crate::ui::bold("扫码登录"),
        crate::ui::id("网易云音乐")
    );
    match render_qr(content) {
        Ok(art) => print!("{art}"),
        Err(error) => println!("  （终端渲染失败：{error}）"),
    }
    println!(
        "  {} {}",
        crate::ui::label("二维码链接"),
        crate::ui::dim(content)
    );
    println!();
    println!("  {}", crate::ui::dim("操作步骤:"));
    println!("    1. 打开网易云音乐 App → 左上角扫一扫");
    println!("    2. 扫描二维码，并在手机上点击确认登录");
    println!("  {}", crate::ui::dim("等待扫码…"));
    Ok(())
}

fn render_qr(content: &str) -> Result<String> {
    let code = qrcode::QrCode::with_error_correction_level(content.as_bytes(), qrcode::EcLevel::M)
        .context("二维码内容无法编码")?;
    let width = code.width();
    let colors = code.to_colors();
    let dark = |x: i32, y: i32| -> bool {
        x >= 0
            && y >= 0
            && (x as usize) < width
            && (y as usize) < width
            && colors[y as usize * width + x as usize] == qrcode::Color::Dark
    };
    let margin = 2i32;
    let size = width as i32 + margin * 2;
    let mut out = String::new();
    for y in (0..size).step_by(2) {
        out.push_str("  ");
        for x in 0..size {
            let top = dark(x - margin, y - margin);
            let bottom = dark(x - margin, y + 1 - margin);
            out.push(match (top, bottom) {
                (true, true) => '\u{2588}',
                (true, false) => '\u{2580}',
                (false, true) => '\u{2584}',
                (false, false) => ' ',
            });
        }
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_qr_without_panicking() {
        let art = render_qr("https://music.163.com/login?codekey=test-key").unwrap();
        assert!(art.contains('\u{2588}') || art.contains('\u{2580}') || art.contains('\u{2584}'));
    }

    #[test]
    fn qr_art_has_silent_margin() {
        let art = render_qr("https://music.163.com/login?codekey=test-key").unwrap();
        let first = art.lines().next().unwrap();
        // 左侧有两个空格的静默区 + 至少一个模块位置。
        assert!(first.starts_with("   "));
    }

    #[test]
    fn saves_and_reads_png_qr() {
        let path = save_qr_png("https://music.163.com/login?codekey=test-png").unwrap();
        assert!(path.exists());
        let (bytes, mime, _) = qr_image().expect("qr_image should return png");
        assert_eq!(mime, "image/png");
        assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G']));
        clear_qr();
    }
}
