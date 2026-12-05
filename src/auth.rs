use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::api::USER_AGENT;

/// 登录态。默认匿名；仅当显式提供 Cookie 时才带上账号。
#[derive(Clone, Debug)]
pub struct Auth {
    pub cookie: String,
    pub uin: String,
    pub g_tk: u64,
    pub logged_in: bool,
    pub source: String,
    /// 登录渠道：1=微信，2=QQ，6=QQ音乐 App（扫码/客户端）；匿名时为 None。
    ///
    /// 它决定 Auth::verify 使用哪套 musicu 公参（App 走 Android 公参，
    /// 微信/QQ 走 Web 公参），api 层也可据此为 App 票据选择请求风格。
    pub login_type: Option<u8>,
    /// App 登录签发的原始 musickey（Cookie 里的 musickey 字段；App 链路下
    /// 回退到 qm_keyst / qqmusic_key）。部分 Web 登录 Cookie 里也可能带 musickey。
    pub musickey: Option<String>,
}

/// Auth::verify 的返回值：登录态到底是「真可用」还是「只是看起来有 Cookie」。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionStatus {
    /// 票据被服务端接受（能用来取 vkey）。
    ///
    /// nick 可能为空、vip_type 可能为 0：取决于用户信息接口是否返回，
    /// 不影响「登录态有效」这个结论。vip_type：0=非会员，1=绿钻，2=豪华绿钻。
    Valid {
        nick: String,
        vip_type: i64,
        uin: String,
    },
    /// 票据已失效/被服务端拒绝。code 是 musicu 原始错误码（如 104009=invalidq），
    /// msg 是去掉出口 IP 等噪声后的错误标记（如 invalidq）。
    Invalid { code: i64, msg: String },
    /// 匿名：没有登录 Cookie（不会发起网络请求，可用于免费曲目）。
    Anonymous,
}

impl SessionStatus {
    /// 是否确认登录态可用（主程序/TUI 展示时可直接用）。
    #[allow(dead_code)] // 供 main.rs / TUI 集成与单测使用；release 构建单独编译时会短暂未引用。
    pub fn is_valid(&self) -> bool {
        matches!(self, SessionStatus::Valid { .. })
    }
}

impl std::fmt::Display for SessionStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionStatus::Valid {
                nick,
                vip_type,
                uin,
            } => {
                if nick.is_empty() {
                    write!(f, "有效（uin={uin}，VIP 等级 {vip_type}）")
                } else {
                    write!(f, "有效（{nick}，uin={uin}，VIP 等级 {vip_type}）")
                }
            }
            SessionStatus::Invalid { code, msg } if msg.is_empty() => {
                write!(f, "无效（code={code}）")
            }
            SessionStatus::Invalid { code, msg } => write!(f, "无效（code={code}，{msg}）"),
            SessionStatus::Anonymous => write!(f, "匿名"),
        }
    }
}

impl Auth {
    /// 优先级：--cookie > QQMUSIC_COOKIE > --cookie-file > 默认配置文件。
    /// 找不到任何 Cookie 时返回匿名状态（可用于免费曲目）。
    pub fn load(explicit: Option<&str>, cookie_file: Option<&Path>) -> Result<Self> {
        if let Some(c) = explicit {
            if !c.trim().is_empty() {
                return Ok(Self::from_cookie(c, "--cookie"));
            }
        }
        if let Some(env) = std::env::var_os("QQMUSIC_COOKIE") {
            let s = env.to_string_lossy().to_string();
            if !s.trim().is_empty() {
                return Ok(Self::from_cookie(&s, "QQMUSIC_COOKIE"));
            }
        }
        let path = cookie_file
            .map(Path::to_path_buf)
            .unwrap_or_else(default_cookie_path);
        if path.exists() {
            let s = std::fs::read_to_string(&path)
                .with_context(|| format!("读取 Cookie 文件失败: {}", path.display()))?;
            if !s.trim().is_empty() {
                return Ok(Self::from_cookie(&s, &path.display().to_string()));
            }
        }
        Ok(Self::anonymous())
    }

    pub fn anonymous() -> Self {
        Self {
            cookie: String::new(),
            uin: "0".to_string(),
            g_tk: 5381,
            logged_in: false,
            source: "匿名（未登录）".to_string(),
            login_type: None,
            musickey: None,
        }
    }

    pub fn from_cookie(raw: &str, source: &str) -> Self {
        let cookie = raw
            .trim()
            .replace(['\r', '\n'], "")
            .trim_end_matches(';')
            .to_string();
        let map = parse_cookie(&cookie);

        let key = map
            .get("qqmusic_key")
            .filter(|v| !v.is_empty())
            .or_else(|| map.get("qm_keyst").filter(|v| !v.is_empty()));

        let uin = map
            .get("wxuin")
            .filter(|v| !v.is_empty())
            .map(|v| normalize_uin(v))
            .or_else(|| {
                map.get("uin")
                    .filter(|v| !v.is_empty())
                    .map(|v| normalize_uin(v))
            })
            .or_else(|| {
                map.get("pt2gguin")
                    .filter(|v| !v.is_empty())
                    .map(|v| normalize_uin(v))
            })
            .unwrap_or_else(|| "0".to_string());

        // 登录渠道：显式 login_type= 最可信；老 Cookie 按自有字段推断。
        // 有 musickey/euin 说明是 App 客户端登录，有 wxuin 说明是微信登录，
        // 其余按 QQ 处理。
        let explicit_login_type = map
            .get("login_type")
            .and_then(|v| v.trim().parse::<u8>().ok());
        let raw_musickey = map.get("musickey").filter(|v| !v.is_empty()).cloned();
        let login_type = explicit_login_type.or_else(|| {
            if !cookie.is_empty() && (raw_musickey.is_some() || has_value(&map, "euin")) {
                Some(6)
            } else if has_value(&map, "wxuin") {
                Some(1)
            } else if !cookie.is_empty() {
                Some(2)
            } else {
                None
            }
        });
        // App 登录的票据就是 qm_keyst/qqmusic_key；缺 musickey 字段时回退过去，
        // 保证 App 请求风格（comm.authst）永远有票据可用。
        let musickey = raw_musickey.or_else(|| match login_type {
            Some(6) => key.map(|k| k.clone()),
            _ => None,
        });

        let g_tk = key.map(|k| hash33(k)).unwrap_or(5381);
        let logged_in = key.is_some() && uin != "0";
        Self {
            cookie,
            uin,
            g_tk,
            logged_in,
            source: source.to_string(),
            login_type,
            musickey,
        }
    }

    /// 把登录渠道显式写进 Cookie（登录成功、落盘前调用）。
    ///
    /// 下次启动时就不必再从 musickey/euin/wxuin 猜，api 层也能知道该用
    /// QQ / 微信 / App 哪套请求风格。
    pub fn with_login_type(mut self, login_type: u8) -> Self {
        self.login_type = Some(login_type);
        let mut parts: Vec<String> = self
            .cookie
            .split(';')
            .map(str::trim)
            .filter(|p| !p.is_empty() && !p.to_ascii_lowercase().starts_with("login_type="))
            .map(str::to_string)
            .collect();
        parts.push(format!("login_type={login_type}"));
        self.cookie = parts.join("; ");
        self
    }
}

fn has_value(map: &HashMap<String, String>, key: &str) -> bool {
    map.get(key).is_some_and(|v| !v.is_empty())
}

// ==================== 登录态在线校验 ====================

/// musicu 网关：与 api 层取播放地址用的是同一个入口。
const MUSICU_URL: &str = "https://u.y.qq.com/cgi-bin/musicu.fcg";
/// App（login_type=6）请求公参，与 login/mobile.rs 的 Android 客户端保持一致。
const ANDROID_CT: u64 = 11;
const ANDROID_CV: u64 = 13_020_508;
const ANDROID_UID: &str = "3931641530";
const ANDROID_QIMEI36: &str = "6c9d3cd110abca9b16311cee10001e717614";
/// vkey 探针用的公开曲目：只用来确认服务端是否接受票据，不下载。
const PROBE_SONGMID: &str = "000Jd2XU1i8Dpj";
const PROBE_FILENAME: &str = "M500000Jd2XU1i8Dpj.mp3";
/// vkey 探针的 GUID。实测（2026-12）CgiGetVkey 对普通 GUID 会命中服务端的
/// 文件名缓存、直接返回 retcode=0 而跳过登录校验；这个公开测试 GUID 会强制
/// 走完整校验，过期票据才会拿到准确的 104009 invalidq。
const PROBE_GUID: &str = "1234567890";
/// musicu 明确表示「登录票据失效 / 未登录」的错误码。
const AUTH_FAILURE_CODES: [i64; 4] = [1000, 104009, 104400, 104401];

impl Auth {
    /// 用真实网络校验登录态是否仍然可用。
    ///
    /// 一次 musicu 批量请求三个只读模块：
    /// - music.UserInfo.userInfoServer / GetLoginUserInfo：账号信息（昵称/VIP）；
    /// - vkey.GetVkeyServer / CgiGetVkey：票据探针，服务端会真正校验 musickey /
    ///   qm_keyst，失效时返回 retcode=104009（invalidq）；
    /// - VipLogin.VipLoginInter / vip_login_base：VIP 身份（绿钻/豪华绿钻）。
    ///
    /// 为什么必须带 vkey 探针：用户信息接口对「没登录」和「票据过期」都只回
    /// code=1000，无法区分；只有 vkey 探针会返回精确的 104009 invalidq。
    ///
    /// 请求风格按 login_type 决定（与官方网页/客户端一致）：
    /// - 6（App）：Android 公参 ct=11/tmeLoginType=6，票据放 comm.authst；
    /// - 1（微信）：Web 公参 + tmeAppID=qqmusic/tmeLoginType=1；
    /// - 2（QQ）/未知：Web 公参，不带 tmeAppID/tmeLoginType（同
    ///   y.qq.com/portal/wx_redirect.html 的 QQ 分支）。
    ///
    /// 返回 Ok(Anonymous) 表示没有登录 Cookie（不发起网络请求）；
    /// 网络失败 / 响应无法判定时返回 Err，调用方不要当成有效登录态。
    pub fn verify(&self, proxy: Option<&str>, insecure: bool) -> Result<SessionStatus> {
        if !self.logged_in || self.cookie.trim().is_empty() {
            return Ok(SessionStatus::Anonymous);
        }
        let client = verify_client(proxy, insecure)?;
        let first = self.verify_with_body(&client, self.verify_body());
        if std::env::var_os("QQMUSIC_DEBUG").is_some() {
            eprintln!("[verify] style={:?} first={first:?}", self.login_type);
        }
        if let Ok(status @ SessionStatus::Valid { .. }) = &first {
            return Ok(status.clone());
        }
        // App / 微信票据的请求风格依赖登录端；首次失效或请求异常时再用普通
        // Web 公参复核一次，避免风格不匹配/单次抖动把有效票据误判为失效
        // （微信 Cookie 在 Web 公参下同样可用）。只有复核确认有效才采信，
        // 否则保留首次结果（含错误）。
        if matches!(self.login_type, Some(1) | Some(6)) {
            if let Ok(status @ SessionStatus::Valid { .. }) =
                self.verify_with_body(&client, self.web_verify_body())
            {
                return Ok(status);
            }
        }
        first
    }

    /// 发一次 musicu 批量校验请求并解析结果。
    fn verify_with_body(
        &self,
        client: &reqwest::blocking::Client,
        body: Value,
    ) -> Result<SessionStatus> {
        let resp = client
            .post(MUSICU_URL)
            .header("Referer", "https://y.qq.com/")
            .header("Origin", "https://y.qq.com")
            .header("Accept", "*/*")
            .header("Content-Type", "application/json")
            .header("Cookie", &self.cookie)
            .body(body.to_string())
            .send()
            .context("登录态校验请求失败")?;
        let http_status = resp.status();
        let text = resp.text().context("读取登录态校验响应失败")?;
        if !http_status.is_success() {
            bail!("登录态校验接口返回 HTTP {http_status}");
        }
        if std::env::var_os("QQMUSIC_DEBUG").is_some() {
            let mut body_text = body.to_string();
            if let Some(key) = self.musickey.as_deref().filter(|k| !k.is_empty()) {
                body_text = body_text.replace(key, "<redacted>");
            }
            eprintln!("[verify] body={body_text}");
            eprintln!("[verify] resp={}", snippet(&text));
        }
        let value: Value = serde_json::from_str(&text)
            .with_context(|| format!("登录态校验响应不是 JSON：{}", snippet(&text)))?;
        classify_verify_response(&value, self)
    }

    /// 构造 musicu 批量校验请求体（登录渠道决定公参风格）。
    fn verify_body(&self) -> Value {
        let comm = match self.login_type.unwrap_or(2) {
            6 => {
                let mut comm = json!({
                    "ct": ANDROID_CT.to_string(),
                    "cv": ANDROID_CV.to_string(),
                    "v": ANDROID_CV.to_string(),
                    "chid": "10003505",
                    "tmeAppID": "qqmusic",
                    "tmeLoginType": "6",
                    "format": "json",
                    "inCharset": "utf-8",
                    "outCharset": "utf-8",
                    "QIMEI36": ANDROID_QIMEI36,
                    "uid": ANDROID_UID,
                });
                if let Some(key) = self.musickey.as_deref().filter(|k| !k.is_empty()) {
                    comm["authst"] = json!(key);
                }
                if self.uin != "0" && !self.uin.is_empty() {
                    comm["qq"] = json!(self.uin);
                }
                comm
            }
            1 => {
                let mut comm = self.web_comm();
                comm["tmeAppID"] = json!("qqmusic");
                comm["tmeLoginType"] = json!("1");
                comm
            }
            _ => self.web_comm(),
        };
        self.verify_body_with_comm(comm)
    }

    /// 普通 Web 公参版本：非 QQ 登录首次判定失效时的复核请求用它。
    fn web_verify_body(&self) -> Value {
        self.verify_body_with_comm(self.web_comm())
    }

    /// 组装批量模块请求（req_0 用户信息 / req_1 vkey 探针 / req_2 VIP 身份）。
    fn verify_body_with_comm(&self, comm: Value) -> Value {
        json!({
            "comm": comm,
            "req_0": {
                "module": "music.UserInfo.userInfoServer",
                "method": "GetLoginUserInfo",
                "param": {},
            },
            "req_1": {
                "module": "vkey.GetVkeyServer",
                "method": "CgiGetVkey",
                "param": {
                    "guid": PROBE_GUID,
                    "songmid": [PROBE_SONGMID],
                    "songtype": [0],
                    "uin": self.uin,
                    "loginflag": 1,
                    "platform": "20",
                    "filename": [PROBE_FILENAME],
                },
            },
            "req_2": {
                "module": "VipLogin.VipLoginInter",
                "method": "vip_login_base",
                "param": {},
            },
        })
    }

    /// Web 公参（QQ / 微信登录用它从 Cookie 里验票据）。
    fn web_comm(&self) -> Value {
        json!({
            "ct": 24,
            "cv": 0,
            "format": "json",
            "inCharset": "utf-8",
            "outCharset": "utf-8",
            "platform": "yqq.json",
            "uin": self.uin,
            "g_tk": self.g_tk,
            "g_tk_new_20200303": self.g_tk,
        })
    }
}

fn verify_client(proxy: Option<&str>, insecure: bool) -> Result<reqwest::blocking::Client> {
    let mut builder = reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(10));
    if let Some(p) = proxy {
        builder = builder.proxy(reqwest::Proxy::all(p).with_context(|| format!("无效代理: {p}"))?);
    }
    if insecure {
        builder = builder.danger_accept_invalid_certs(true);
    }
    builder.build().context("创建登录态校验 HTTP 客户端失败")
}

/// 解析 musicu 批量响应。
///
/// 判定规则（实测归纳）：
/// - 用户信息接口 code=0 才是「票据有效」的权威信号（QQMusicApi 的
///   check_expired 也用它判断过期）；
/// - vkey 探针的 104009/invalidq 能给出精确的失效原因，但它的 retcode=0
///   不能证明有效——服务端命中文件名缓存时会跳过登录校验直接回 0；
/// - 任何一处出现 1000/104009/104400/104401 都按失效处理。
fn classify_verify_response(value: &Value, auth: &Auth) -> Result<SessionStatus> {
    let vkey = value.get("req_1").filter(|v| v.is_object());
    let vkey_code = vkey
        .and_then(|node| node.get("code"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let vkey_data = vkey.and_then(|node| node.get("data"));
    let retcode = vkey_data
        .and_then(|data| data.get("retcode"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let top_code = value.get("code").and_then(Value::as_i64).unwrap_or(0);
    let user_code = value.pointer("/req_0/code").and_then(Value::as_i64);

    // 1) 用户信息接口 code=0 是票据有效的权威信号：即使 vkey 探针因 GUID/IP 风控
    //    返回 104009 invalidq，只要用户信息接口确认已登录，就应判定为有效。
    if user_code == Some(0) {
        return Ok(SessionStatus::Valid {
            nick: parse_nick(value),
            vip_type: parse_vip_type(value),
            uin: parse_uin(value).unwrap_or_else(|| auth.uin.clone()),
        });
    }

    // 2) 用户信息未通过时，检查明确的失效信号（104009 invalidq / 1000 未登录等）。
    if let Some(code) = [retcode, vkey_code, top_code]
        .into_iter()
        .find(|c| AUTH_FAILURE_CODES.contains(c))
    {
        return Ok(SessionStatus::Invalid {
            code,
            msg: error_msg(value, vkey_data),
        });
    }

    // 3) vkey 成功且服务端回填了 uin：说明票据确实解析出了账号，可判有效。
    let vkey_uin = vkey_data
        .and_then(|data| data.get("uin"))
        .and_then(json_scalar)
        .filter(|s| !s.is_empty() && s != "0");
    if vkey_code == 0 && retcode == 0 {
        if let Some(uin) = vkey_uin {
            return Ok(SessionStatus::Valid {
                nick: parse_nick(value),
                vip_type: parse_vip_type(value),
                uin,
            });
        }
    }

    match user_code {
        Some(0) => Ok(SessionStatus::Valid {
            nick: parse_nick(value),
            vip_type: parse_vip_type(value),
            uin: parse_uin(value).unwrap_or_else(|| auth.uin.clone()),
        }),
        Some(code) if AUTH_FAILURE_CODES.contains(&code) => Ok(SessionStatus::Invalid {
            code,
            msg: error_msg(value, None),
        }),
        Some(code) => bail!(
            "无法判断登录态：用户信息接口返回 code={code}，响应: {}",
            snippet(&value.to_string())
        ),
        None => bail!(
            "无法判断登录态：响应缺少用户信息节点（vkey 的 retcode=0 可能只是缓存命中），响应: {}",
            snippet(&value.to_string())
        ),
    }
}

/// 有效登录态下优先取 vkey 回填的 uin，其次取用户信息接口的账号字段。
fn parse_uin(value: &Value) -> Option<String> {
    let from_vkey = value
        .pointer("/req_1/data/uin")
        .and_then(json_scalar)
        .filter(|s| !s.is_empty() && s != "0");
    from_vkey.or_else(|| {
        let user = value.get("req_0")?;
        find_value_by_keys(
            user,
            &["uin", "musicid", "musicId", "str_musicid", "strMusicid"],
            0,
        )
        .and_then(json_scalar)
        .filter(|s| !s.is_empty() && s != "0")
    })
}

/// vkey 的 msg 形如 "121.13.131.178;invalidq;"，只保留最后一段错误标记，
/// 避免把用户出口 IP 带进界面 / 日志。
fn error_msg(value: &Value, vkey_data: Option<&Value>) -> String {
    let raw = vkey_data
        .and_then(|d| d.get("msg").and_then(Value::as_str))
        .or_else(|| value.pointer("/req_0/data/errtip").and_then(Value::as_str))
        .or_else(|| value.pointer("/req_0/data/errMsg").and_then(Value::as_str))
        .unwrap_or("");
    raw.split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .last()
        .unwrap_or(raw)
        .to_string()
}

fn parse_nick(value: &Value) -> String {
    let user = value.get("req_0").unwrap_or(&Value::Null);
    find_value_by_keys(
        user,
        &[
            "nick", "nickname", "nickName", "NickName", "strNick", "Name", "name",
        ],
        0,
    )
    .and_then(json_scalar)
    .unwrap_or_default()
}

/// VIP 等级归一化：0=非会员，1=绿钻，2=豪华绿钻（含 SVIP）。
fn parse_vip_type(value: &Value) -> i64 {
    if let Some(user) = value.get("req_0") {
        if let Some(vip) =
            find_value_by_keys(user, &["vipType", "vip_type", "viptype", "VipType"], 0)
                .and_then(json_i64)
        {
            return vip;
        }
    }
    let Some(data) = value.get("req_2").and_then(|n| n.get("data")) else {
        return 0;
    };
    let huge = data
        .pointer("/identity/HugeVip")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let vip = data
        .pointer("/identity/vip")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let svip = data.get("svip").and_then(Value::as_i64).unwrap_or(0);
    if huge > 0 || svip > 0 {
        2
    } else if vip > 0 {
        1
    } else {
        0
    }
}

/// 在 JSON 对象树里按候选字段名找第一个非空值（限深，避免误命中无关字段）。
fn find_value_by_keys<'a>(value: &'a Value, keys: &[&str], depth: usize) -> Option<&'a Value> {
    if depth > 4 {
        return None;
    }
    let obj = value.as_object()?;
    for key in keys {
        if let Some(found) = obj.get(*key).filter(|v| !v.is_null()) {
            return Some(found);
        }
    }
    for child in obj.values().filter(|v| v.is_object()) {
        if let Some(found) = find_value_by_keys(child, keys, depth + 1) {
            return Some(found);
        }
    }
    None
}

fn json_scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn json_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn snippet(text: &str) -> String {
    if text.chars().count() > 200 {
        format!("{}…", text.chars().take(200).collect::<String>())
    } else {
        text.to_string()
    }
}

pub fn default_cookie_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
        });
    base.join("qqmusic-dl").join("cookie.txt")
}

fn parse_cookie(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for part in raw.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            let k = k.trim();
            if !k.is_empty() {
                map.insert(k.to_string(), v.trim().to_string());
            }
        }
    }
    map
}

fn normalize_uin(v: &str) -> String {
    let v = v.trim();
    let v = v
        .strip_prefix('o')
        .or_else(|| v.strip_prefix('O'))
        .unwrap_or(v);
    if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) {
        let trimmed = v.trim_start_matches('0');
        if trimmed.is_empty() {
            "0".to_string()
        } else {
            trimmed.to_string()
        }
    } else if v.is_empty() {
        "0".to_string()
    } else {
        v.to_string()
    }
}

/// 原子写入 Cookie 文件（0600），供 --cookie-file 同步和登录流程使用。
pub fn write_cookie_file(path: &Path, cookie: &str) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("创建目录失败: {}", dir.display()))?;
    let tmp = dir.join(format!(".cookie-{}.tmp", std::process::id()));
    let result = (|| -> Result<()> {
        std::fs::write(&tmp, cookie)
            .with_context(|| format!("写入 Cookie 临时文件失败: {}", tmp.display()))?;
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

/// QQ 音乐 g_tk 算法（hash33）。
fn hash33(s: &str) -> u64 {
    let mut h: u32 = 5381;
    for b in s.as_bytes() {
        h = h.wrapping_mul(33).wrapping_add(*b as u32);
    }
    (h & 0x7fff_ffff) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gtk_hash33_known_value() {
        // hash33("abc") = 193485963，按 u32 累加后取低 31 位。
        assert_eq!(hash33("abc"), 193_485_963);
    }

    #[test]
    fn uin_normalization() {
        assert_eq!(normalize_uin("o1186975266"), "1186975266");
        assert_eq!(normalize_uin("o01186975266"), "1186975266");
        assert_eq!(normalize_uin("1152921505192837541"), "1152921505192837541");
        assert_eq!(normalize_uin(""), "0");
    }

    #[test]
    fn login_type_inference_matches_cookie_shape() {
        // 显式 login_type= 优先。
        assert_eq!(
            Auth::from_cookie("login_type=1; qm_keyst=k; uin=1", "t").login_type,
            Some(1)
        );
        // App 登录：有 musickey（或 euin）→ 6。
        assert_eq!(
            Auth::from_cookie("musickey=W_Xk; uin=1", "t").login_type,
            Some(6)
        );
        assert_eq!(
            Auth::from_cookie("euin=oK6kow; qm_keyst=k; uin=1", "t").login_type,
            Some(6)
        );
        // 微信登录：有 wxuin → 1。
        assert_eq!(
            Auth::from_cookie("wxuin=o123; qm_keyst=k", "t").login_type,
            Some(1)
        );
        // 其余（普通 QQ Web Cookie）→ 2。
        assert_eq!(
            Auth::from_cookie("qm_keyst=k; uin=1", "t").login_type,
            Some(2)
        );
        // 空 Cookie / 匿名没有渠道。
        assert_eq!(Auth::from_cookie("", "t").login_type, None);
        assert_eq!(Auth::anonymous().login_type, None);
        assert_eq!(Auth::anonymous().musickey, None);
    }

    #[test]
    fn musickey_parsed_and_app_falls_back_to_cookie_key() {
        let explicit = Auth::from_cookie("login_type=6; musickey=W_X_abc; euin=oK; uin=1", "t");
        assert_eq!(explicit.musickey.as_deref(), Some("W_X_abc"));
        // 老 App Cookie 没有 musickey 字段时，用 qm_keyst 当 App 票据。
        let fallback = Auth::from_cookie("euin=oK; qm_keyst=W_X_fallback; uin=1", "t");
        assert_eq!(fallback.login_type, Some(6));
        assert_eq!(fallback.musickey.as_deref(), Some("W_X_fallback"));
        // 普通 Web QQ Cookie 不把 qm_keyst 当 App 票据。
        let web = Auth::from_cookie("qm_keyst=k; uin=1", "t");
        assert_eq!(web.musickey, None);
        // 原有 uin / g_tk / logged_in 行为不变。
        assert_eq!(web.uin, "1");
        assert_eq!(web.g_tk, hash33("k"));
        assert!(web.logged_in);
    }

    #[test]
    fn with_login_type_rewrites_cookie_field() {
        let auth = Auth::from_cookie("qm_keyst=k; uin=1; login_type=2", "t");
        assert_eq!(auth.login_type, Some(2));
        let auth = auth.with_login_type(6);
        assert_eq!(auth.login_type, Some(6));
        assert!(auth.cookie.contains("login_type=6"));
        assert!(!auth.cookie.contains("login_type=2"));
        // 再解析一次仍然一致，且 App 票据回退到 qm_keyst。
        let again = Auth::from_cookie(&auth.cookie, "t");
        assert_eq!(again.login_type, Some(6));
        assert_eq!(again.musickey.as_deref(), Some("k"));
    }

    #[test]
    fn verify_body_uses_android_style_for_app_login() {
        let auth = Auth::from_cookie("login_type=6; musickey=W_Xk; uin=123", "t");
        let body = auth.verify_body();
        assert_eq!(body["comm"]["ct"], "11");
        assert_eq!(body["comm"]["tmeAppID"], "qqmusic");
        assert_eq!(body["comm"]["tmeLoginType"], "6");
        assert_eq!(body["comm"]["authst"], "W_Xk");
        assert_eq!(body["comm"]["qq"], "123");
        assert!(body["comm"].get("g_tk").is_none());
        assert_eq!(body["req_0"]["module"], "music.UserInfo.userInfoServer");
        assert_eq!(body["req_1"]["module"], "vkey.GetVkeyServer");
    }

    #[test]
    fn verify_body_web_style_matches_official_redirect_js() {
        // QQ 分支：comm 不带 tmeAppID / tmeLoginType。
        let qq = Auth::from_cookie("qm_keyst=k; uin=123", "t").verify_body();
        assert_eq!(qq["comm"]["ct"], 24);
        assert_eq!(qq["comm"]["g_tk"], hash33("k"));
        assert!(qq["comm"].get("tmeAppID").is_none());
        assert!(qq["comm"].get("tmeLoginType").is_none());
        // 微信分支：带 tmeAppID=qqmusic / tmeLoginType=1。
        let wx = Auth::from_cookie("login_type=1; qm_keyst=k; wxuin=o123", "t").verify_body();
        assert_eq!(wx["comm"]["tmeAppID"], "qqmusic");
        assert_eq!(wx["comm"]["tmeLoginType"], "1");
    }

    #[test]
    fn expired_cookie_is_invalid_104009() {
        // 实测（脱敏）：过期 musickey 在 vkey 探针上返回 invalidq。
        let web: Value = serde_json::from_str(
            r#"{"code":0,"req_0":{"code":1000},"req_1":{"code":1000,"data":{"uin":"","retcode":104009,"msg":"1.2.3.4;invalidq;"}}}"#,
        )
        .unwrap();
        let auth = Auth::from_cookie("qm_keyst=W_Xexpired; uin=123", "t");
        assert_eq!(
            classify_verify_response(&web, &auth).unwrap(),
            SessionStatus::Invalid {
                code: 104009,
                msg: "invalidq".to_string(),
            }
        );

        // App 公参下 vkey 节点自身 code 就是 104009。
        let app: Value = serde_json::from_str(
            r#"{"code":0,"req_0":{"code":1000},"req_1":{"code":104009,"data":{"uin":"","retcode":104009,"msg":"1.2.3.4;invalidq;"}}}"#,
        )
        .unwrap();
        let app_auth = Auth::from_cookie("login_type=6; musickey=W_Xexpired; uin=123", "t");
        let status = classify_verify_response(&app, &app_auth).unwrap();
        assert_eq!(
            status,
            SessionStatus::Invalid {
                code: 104009,
                msg: "invalidq".to_string(),
            }
        );
        assert!(!status.is_valid());
    }

    #[test]
    fn invalid_from_userinfo_code_without_vkey_node() {
        let value: Value = serde_json::from_str(
            r#"{"code":0,"req_0":{"code":1000,"data":{"errtip":"登录态已过期"}}}"#,
        )
        .unwrap();
        let auth = Auth::from_cookie("qm_keyst=k; uin=1", "t");
        assert_eq!(
            classify_verify_response(&value, &auth).unwrap(),
            SessionStatus::Invalid {
                code: 1000,
                msg: "登录态已过期".to_string(),
            }
        );
    }

    #[test]
    fn valid_response_maps_user_and_vip() {
        let value: Value = serde_json::from_str(
            r#"{"code":0,"req_0":{"code":0,"data":{"nick":"测试昵称","vipType":2,"uin":123456}},"req_1":{"code":0,"data":{"uin":"123456","retcode":0,"msg":""}},"req_2":{"code":0,"data":{"svip":0,"identity":{"vip":1,"HugeVip":1}}}}"#,
        )
        .unwrap();
        let auth = Auth::from_cookie("login_type=6; musickey=W_Xk; uin=123456", "t");
        let status = classify_verify_response(&value, &auth).unwrap();
        assert_eq!(
            status,
            SessionStatus::Valid {
                nick: "测试昵称".to_string(),
                vip_type: 2,
                uin: "123456".to_string(),
            }
        );
        assert!(status.is_valid());
        assert!(status.to_string().contains("测试昵称"));
    }

    #[test]
    fn valid_response_derives_vip_from_identity_when_userinfo_lacks_it() {
        let value: Value = serde_json::from_str(
            r#"{"code":0,"req_0":{"code":0,"data":{"baseInfo":{"Name":"n"}}},"req_1":{"code":0,"data":{"uin":"42","retcode":0}},"req_2":{"code":0,"data":{"identity":{"vip":0,"HugeVip":1},"svip":0}}}"#,
        )
        .unwrap();
        let auth = Auth::from_cookie("qm_keyst=k; uin=42", "t");
        assert_eq!(
            classify_verify_response(&value, &auth).unwrap(),
            SessionStatus::Valid {
                nick: "n".to_string(),
                vip_type: 2,
                uin: "42".to_string(),
            }
        );
    }

    #[test]
    fn vkey_resolved_uin_is_positive_even_if_userinfo_style_mismatches() {
        // App 公共参数下用户信息模块可能不认（code=1000），但 vkey 探针回填了
        // uin，说明票据被服务端解析成账号了，仍应判有效。
        let value: Value = serde_json::from_str(
            r#"{"code":0,"req_0":{"code":1000},"req_1":{"code":0,"data":{"uin":"123456","retcode":0}}}"#,
        )
        .unwrap();
        let auth = Auth::from_cookie("login_type=6; musickey=W_Xk; uin=123456", "t");
        assert_eq!(
            classify_verify_response(&value, &auth).unwrap(),
            SessionStatus::Valid {
                nick: String::new(),
                vip_type: 0,
                uin: "123456".to_string(),
            }
        );
    }

    #[test]
    fn cached_vkey_zero_does_not_mask_expired_cookie() {
        // 实测：vkey 命中服务端文件名缓存时会跳过登录校验、直接回 retcode=0，
        // 此时必须靠用户信息接口的 code=1000 判失效，绝不能当有效。
        let value: Value = serde_json::from_str(
            r#"{"code":0,"req_0":{"code":1000},"req_1":{"code":0,"data":{"uin":"","retcode":0,"msg":"1.2.3.4;fnameHitCache_200"}},"req_2":{"code":0}}"#,
        )
        .unwrap();
        let auth = Auth::from_cookie("login_type=6; musickey=W_Xexpired; uin=123", "t");
        assert_eq!(
            classify_verify_response(&value, &auth).unwrap(),
            SessionStatus::Invalid {
                code: 1000,
                msg: String::new(),
            }
        );
    }

    #[test]
    fn unknown_response_is_an_error_not_valid() {
        let value: Value = serde_json::from_str(
            r#"{"code":0,"req_0":{"code":42},"req_1":{"code":7,"data":{"retcode":7}}}"#,
        )
        .unwrap();
        let auth = Auth::from_cookie("qm_keyst=k; uin=1", "t");
        assert!(classify_verify_response(&value, &auth).is_err());
    }

    #[test]
    fn anonymous_and_empty_cookie_verify_as_anonymous_without_network() {
        assert_eq!(
            Auth::anonymous().verify(None, false).unwrap(),
            SessionStatus::Anonymous
        );
        assert_eq!(
            Auth::from_cookie("", "t").verify(None, false).unwrap(),
            SessionStatus::Anonymous
        );
    }
}
