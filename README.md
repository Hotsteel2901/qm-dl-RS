# qqmusic-dl

用 Rust 写的 **QQ 音乐 / 网易云音乐** 下载器，提供 **CLI / 全屏 TUI / 本地 WebUI** 三种界面。
四条取流通道：

| 通道 | 需要账号 | 音质 |
| --- | --- | --- |
| QQ 原生直链（vkey） | 免费曲目不需要；会员曲目需要 | 128k / 320k / FLAC |
| 匿名镜像（咪咕 / 酷我 / 网易） | **完全不需要** | 128k MP3 整曲 |
| 会员票据桥（serve / --bridge） | 签发端需要，下载端不需要 | 320k / FLAC |
| 网易云 weapi（黑胶 VIP） | VIP 曲目需要登录 | 128k / 320k / FLAC |

- **匿名可用**：免费曲目走 QQ 直链；QQ 判定 VIP 的曲目，自动切匿名镜像取整曲 MP3
- **整曲校验**：下载后自己解析 MP3/FLAC/M4A 帧算时长，和 QQ 的 interval 对不上就删文件报错
- **版本防串**：原曲带「伴奏 / Live / 翻唱 / DJ / KTV」等标记的候选一律淘汰
- **票据桥**：会员账号只负责签发 bearer 直链（2 小时有效），其它机器零账号消费
- **扫码登录**：QQ / 微信 / QQ音乐 App 三种二维码登录，Cookie 自动落盘，不用手动复制
- **元数据与封面写入**：下载后自动将标题、歌手、专辑、发行日期、音轨号、专辑封面与内嵌歌词写入 MP3 / FLAC / M4A 标签（`--no-metadata` 可关闭）
- **逐行歌词（.lrc）**：自动拉取并保存同目录逐行歌词，支持中英/中日双语合并（`--no-lyrics` 可关闭，也可 `lyric` 子命令单独获取）
- **网易云音乐支持**：`--source netease` 切到网易云曲库（搜索 / 详情 / 歌词 / 下载），支持 App 扫码登录（`login netease`）与黑胶 VIP 取流，纯 Rust 实现 weapi 签名（AES-128-CBC + RSA-1024），不依赖外部加密库
- **三种界面**：同一套取流引擎，CLI 适合脚本，TUI 适合终端，WebUI 适合浏览器；WebUI 是单文件内嵌前端，零构建、零 CDN、离线可用；CLI / TUI / WebUI 三端均完整支持 QQ 音乐与网易云双曲库及在线登录态校验
- **断点续传更安全**：.part 记录音源/音质标记，换源不会错拼；同名文件更大时保留、更小时才升级覆盖（避免 128k 降级版毁掉已有 320k）
- **搜索双通道**：`search_for_qq_cp` 主用，旧 `client_search_cp` 自动兜底
- **清晰的终端 UI**：搜索结果直接带歌曲 ID，窄终端自适应布局，彩色状态提示（管道自动关闭颜色），每一步都有中文说明和失败建议

---

## 构建

    cargo build --release
    # 产物：./target/release/qqmusic-dl

---

## 使用

    # 搜索（结果表直接列出「歌曲ID」，复制即可下载）
    qqmusic-dl search "茉莉花" -n 5
    qqmusic-dl search "晴天 周杰伦" -n 3 --json

    # 按 songmid / 歌曲链接下载（默认 320k MP3）
    qqmusic-dl download 0048Ts0Q0oi3Ti -o ~/Music
    qqmusic-dl download "https://y.qq.com/n/ryqq/songDetail/0048Ts0Q0oi3Ti" -q flac

    # 搜索并下载第一首
    qqmusic-dl get "茉莉花 宋祖英" -n 1 -q 320 -o ~/Music

    # 纯匿名：不读任何 Cookie，QQ 拒绝就换匿名镜像
    qqmusic-dl --anon download 000Jd2XU1i8Dpj -o ~/Music

    # 指定镜像源（auto / migu / kuwo / netease / off）
    qqmusic-dl --anon download 0039MnYb0qxYhV --mirror migu -o ~/Music

    # 只看解析结果，不下载
    qqmusic-dl download 0048Ts0Q0oi3Ti --dry-run

    # 下载后直接播放（需要 ffplay 或 mpv）
    qqmusic-dl download 0048Ts0Q0oi3Ti --play

    # 跳过写入元数据或跳过下载逐行歌词
    qqmusic-dl download 0048Ts0Q0oi3Ti --no-metadata --no-lyrics

    # 网易云音乐：搜索 / 详情 / 下载（--source netease 切换曲库）
    qqmusic-dl --source netease search "恋曲1990" -n 5
    qqmusic-dl --source netease download 109198 -q flac -o ~/Music
    qqmusic-dl --source netease download 109198 --dry-run
    qqmusic-dl --source netease get "恋曲1990 罗大佑" -n 1

    # 也可以直接贴网易云链接 / 纯数字 ID，自动识别平台
    qqmusic-dl download "https://music.163.com/#/song?id=109198" -q 320 -o ~/Music

    # 网易云扫码登录（Cookie 写入 ~/.config/qqmusic-dl/netease-cookie.txt）
    qqmusic-dl login netease

    # 单独获取逐行歌词（打印 LRC / 保存 .lrc / 输出结构化 JSON）
    qqmusic-dl lyric 0039MnYb0qxYhV
    qqmusic-dl --source netease lyric 109198 -o 恋曲1990.lrc
    qqmusic-dl lyric 0039MnYb0qxYhV -o 晴天.lrc
    qqmusic-dl lyric 0039MnYb0qxYhV --json

    # 试听 60 秒片段
    qqmusic-dl download 0039MnYb0qxYhV --preview -o ~/Music

    # 查看登录状态
    qqmusic-dl auth

    # 全屏 TUI（无子命令时，交互式终端也会直接进入）
    qqmusic-dl tui -o ~/Music -q 320

    # 本地 WebUI（默认 http://127.0.0.1:8088；--open 自动用浏览器打开）
    qqmusic-dl web --open
    qqmusic-dl --anon web -p 8088

    # TUI / WebUI 也可以消费会员票据桥（本机无需账号）
    qqmusic-dl --anon tui --bridge http://A:8080
    qqmusic-dl --anon web --bridge http://A:8080

### 全屏 TUI

`qqmusic-dl` 不带子命令时，在交互式终端里直接进入 TUI；也可以显式执行
`qqmusic-dl tui`。搜索、多选、下载队列、扫码登录都在一个界面里完成：

| 按键 | 作用 |
| --- | --- |
| `/` | 聚焦搜索框 |
| Enter | 搜索（输入框内）/ 下载光标歌曲（结果表） |
| Tab / Shift+Tab | 搜索 → 结果 → 队列 |
| Space / a | 选择当前歌曲 / 全选或取消全选 |
| d | 下载选中歌曲（没有选中则下载光标行） |
| ↑ ↓ j k / g G | 移动 / 跳到顶部或底部 |
| t | 切换音质 128 → 320 → FLAC |
| m | 切换匿名镜像 auto / migu / kuwo / netease / off |
| v / f / V | 仅试听 60s / 禁止回落试听 / 开关时长校验 |
| M / y | 开关写入歌曲元数据（标签+封面）/ 下载逐行歌词（.lrc） |
| L / r | 扫码登录 / 刷新本地 Cookie 登录态 |
| o | 设置下载目录（支持 `~`） |
| p / x / c | 队列焦点下：播放已完成 / 取消任务 / 清理结束任务 |
| Enter（队列） | 任务详情；详情里 p 播放、o 打开所在目录 |
| ? / F1 | 快捷键帮助 |
| q / Ctrl+C | 退出（有未完成任务时 q 会二次确认） |

下载队列由单个后台 worker 串行处理，进度实时刷新；取消会保留 `.part`，
下次继续。`L` 登录会暂时退出备用屏，跑完现有扫码流程后按 Enter 回到界面。
退出、Ctrl+C、SIGTERM/SIGHUP 都会恢复光标、raw mode 和备用屏。

搜索框聚焦时，可打印字符优先作为关键词输入（所以 `q`/`t`/`m`/`v` 等全局键
需要先按 Tab 离开搜索框）。`?` 和 F1 在任何焦点下都能打开帮助。

### 本地 WebUI

    qqmusic-dl web                      # http://127.0.0.1:8088
    qqmusic-dl web --open               # 启动后自动打开浏览器
    qqmusic-dl web -p 9000 -o ~/Music -q flac
    qqmusic-dl --anon web               # 纯匿名模式（禁用扫码登录）

前端是编进二进制的单文件 HTML/CSS/JS，无 Node、无 npm、无 CDN、无外部字体，
断网也能打开界面（搜索/下载仍需要联网）。功能包括：

- 搜索、勾选多首、批量入队；音质 / 镜像 / 仅试听 / 时长校验可调
- 队列实时进度、速度、来源、耗时；取消、失败重试、清理已完成
- 浏览器内播放已完成文件（支持 Range 拖动进度条），也可保存到本地
- 一键在运行服务的机器上打开下载目录（调用 xdg-open / open）
- 扫码登录弹窗：QQ音乐 App / 微信 / QQ，二维码与状态实时展示
- 支持 `/?q=晴天%20周杰伦` 直接打开一次搜索，方便收藏本地链接

![WebUI 截图](docs/webui.png)

安全默认值：只监听 `127.0.0.1`；POST 必须是同源 `application/json`；
Host 只允许 localhost / IP 字面量（防 DNS rebinding）；文件接口只接受任务 id，
不接受任意路径。需要从别的机器访问时建议用 SSH 端口转发：

    ssh -L 8088:127.0.0.1:8088 user@运行web的机器

如果确实要监听局域网，`--bind 0.0.0.0` 会打印警告：能访问该端口的人都能使用
当前登录态搜索/下载。若服务用 `--cookie` 或 `QQMUSIC_COOKIE` 启动，显式 Cookie
优先级更高，WebUI 会禁用扫码登录；用 `--cookie-file` 启动时，登录成功后会把
Cookie 同步到该文件。

常用 HTTP 接口（调试 / 二次开发）：

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| GET | /api/health | 版本、登录态、下载目录、默认音质与元数据/歌词开关 |
| GET/POST | /api/config | 读取 / 热更新下载目录、音质、镜像、校验、元数据、歌词、票据桥 |
| GET | /api/search?q=&limit=&page= | 搜索歌曲 |
| GET | /api/song/:mid | 歌曲详情（含发行日期、音轨号、封面等元数据） |
| GET | /api/lyric/:mid 或 /api/song/:mid/lyric | 获取逐行歌词 JSON（`?format=lrc` / `?download=1` 返回 `.lrc`） |
| GET/POST | /api/jobs | 任务列表 / 批量创建任务（支持 `metadata` / `lyrics` 参数） |
| GET | /api/jobs/:id | 单任务状态、日志、元数据与歌词结果 |
| POST | /api/jobs/:id/cancel | 取消任务 |
| GET | /api/jobs/:id/file[?download=1] | 音频流（Range）/ 下载 |
| GET | /api/jobs/:id/lyric[?download=1\|&format=json] | 读取 / 下载任务生成的 `.lrc` 歌词 |
| GET | /api/library | 本地曲库列表（含内嵌标签摘要与 `.lrc` 状态） |
| GET | /api/library/lyric?name=[&download=1\|&format=json] | 读取 / 下载本地曲库 `.lrc` 歌词 |
| POST | /api/login/start, /api/login/cancel | 启动 / 取消扫码登录 |
| GET | /api/login/status, /api/login/qr?kind= | 登录状态 / 二维码图片 |

### 扫码登录（可选）

    qqmusic-dl login wx        # 微信扫码
    qqmusic-dl login qq        # QQ 扫码
    qqmusic-dl login qqmusic   # QQ音乐 App 扫码（同一个码也支持手机 QQ / 微信）
    qqmusic-dl login netease   # 网易云音乐 App 扫码（写入 netease-cookie.txt）

终端里会直接把二维码画出来（半块字符渲染、行高按 2:1 折算、四周留静默区，手机能扫），
并给出 3～4 步中文操作提示；同时把服务端下发的原始图片存到
~/.cache/qqmusic-dl/qr-*.{png,jpg} 并用 xdg-open 打开。
扫完确认，Cookie 自动写入 ~/.config/qqmusic-dl/cookie.txt（权限 0600），
网易云扫码写入 ~/.config/qqmusic-dl/netease-cookie.txt（同样 0600），
之后所有命令都不用再传 --cookie。用 `--cookie-file 自定义路径` 时，登录成功后
会把 Cookie 同步到该文件；`--cookie` 或 `QQMUSIC_COOKIE` 的优先级更高，
如果设置了它们，TUI / WebUI 会禁用扫码登录，CLI 登录后也会提示这一点。

`login qqmusic` 走的是 QQ音乐客户端同款链路：本地申请二维码后，通过
MQTT 5 over WebSocket 订阅 `management.qrcode_login/<qrcodeID>` 接收扫码状态，
再用手机端下发的临时票据换正式 musickey。二维码有效期约 15 分钟。

    --no-open     不自动打开二维码图片
    --timeout N   等待扫码的秒数（默认 180）

QR 图片格式：QQ 下发 1-bit PNG（111×111），微信下发 JPEG（470×470），
QQ音乐 App 下发 PNG data URL；程序按字节魔数判断，不信扩展名；
解不出来时仍会保存图片并给出路径。

### 会员账号（手动 Cookie，可选）

    python3 tools/firefox_cookie.py --export     # 直接从 Firefox 导出
    export QQMUSIC_COOKIE='qm_keyst=...; qqmusic_key=...; wxuin=...'
    qqmusic-dl auth
    qqmusic-dl download 000Jd2XU1i8Dpj -q flac -o ~/Music

Cookie 也可以放在 ~/.config/qqmusic-dl/cookie.txt，
或用 --cookie / --cookie-file 指定。

### 网易云音乐（黑胶 VIP）

    qqmusic-dl login netease                 # 网易云音乐 App 扫码，Cookie 落盘
    qqmusic-dl auth                          # 同时显示 QQ 与网易云登录态（在线校验会员等级）
    qqmusic-dl --source netease search 恋曲1990 -n 5
    qqmusic-dl --source netease download 109198 -q flac -o ~/Music

也可以手工传 Cookie（优先级：`--netease-cookie` > `NETEASE_COOKIE` >
`--netease-cookie-file` > `~/.config/qqmusic-dl/netease-cookie.txt`）：

    export NETEASE_COOKIE='MUSIC_U=...; __csrf=...; os=pc'
    qqmusic-dl auth                          # 会调 /api/nuser/account/get 校验并显示会员类型

网易云通道的行为：

- 取流走 `/weapi/song/enhance/player/url/v1`，签名算法（AES-128-CBC ×2 +
  RSA-1024）是纯 Rust 实现，单测里锁了独立 Python 实现生成的参考向量；
- 黑胶 VIP 曲目按会员权益签发整曲直链，默认 `-q 320` 是 320k MP3，`-q flac`
  是 FLAC 无损；无权益时逐级降档，仍不可用则明确报错（不会用试听片段冒充整曲）；
- 直链带 `expi=1200`（20 分钟有效）的 CDN 签名，过期重取即可；
- 免费 / 低音质免费曲目匿名即可下载 128k MP3；
- CLI / TUI（`s` 键切换）/ WebUI（顶部双曲库切换器）三端均支持网易云搜索、详情、逐行歌词、下载、扫码登录与在线校验。

### 票据桥（把会员接口「匿名化」）

会员账号签出来的直链是 bearer token：不校验 Cookie，也不绑 IP，2 小时内谁拿到谁能下。
于是可以一台机器持号签发，其它机器完全匿名消费：

    # A 机（持有会员 Cookie）
    qqmusic-dl serve -p 8080

    # B 机（没有任何账号）
    qqmusic-dl --anon download 000Jd2XU1i8Dpj --bridge http://A:8080 -o ~/Music
    qqmusic-dl --anon get "恋曲1990 罗大佑" --bridge http://A:8080

    # 也可以只签发一条直链，贴到任何下载器
    qqmusic-dl mint 000Jd2XU1i8Dpj -q 320
    qqmusic-dl mint 000Jd2XU1i8Dpj -q flac --json

`serve` 默认监听 `0.0.0.0:8080`，供局域网里的其它机器消费；只想本机使用可加
`--bind 127.0.0.1`。注意：任何能访问该端口的人都能签发/使用直链，请只在可信网络开启。

---

## 音质

| 参数 | QQ 前缀 | 匿名镜像 | 网易云 level |
| --- | --- | --- | --- |
| -q 128 | M500 | 128k MP3 | standard（128k MP3） |
| -q 320（默认） | M800 | 128k MP3 | exhigh（320k MP3） |
| -q flac | F000 | 128k MP3 | lossless（FLAC） |

QQ 前缀映射经真实下载 + 帧解析校验。
匿名镜像只有 128k —— 咪咕 / 酷我 / 网易对匿名用户只放标准音质，
高清与无损要登录会员（咪咕 HQ 会直接返回「请升级客户端」）。

---

## 匿名能力边界（实测结论）

QQ 的取流接口 vkey.GetVkeyServer 只按 Cookie 判权限：
不带会员 Cookie 时，M500/M800/F000/C400 全部返回 result=104003、purl 为空，
CDN 直连无 vkey 一律 403，试听 vkey 换路径也 403。
**所以「QQ 服务器匿名发会员直链」这条路不存在**，客户端没有任何可伪造的开关。

工具的处理方式是：

1. 先用 QQ 原生接口（免费曲目直接整曲，最高 FLAC）；
2. 被拒绝时切匿名镜像（咪咕 / 酷我 / 网易），拿同一首歌在那边对匿名开放的 128k 整曲；
3. 镜像也没有时回落到 QQ 官方 60 秒试听。

镜像取到的不是 QQ 的音频，是同一首歌在其它平台的公开免费流；
跨平台匹配靠「曲名 + 歌手 + 版本标记 + 时长」四重校验，宁可不下载也不拿伴奏/翻唱冒充。

完整的抓包与逆向记录见 [docs/REVERSE-ENGINEERING.md](docs/REVERSE-ENGINEERING.md)
（QQ 音乐）与 [docs/REVERSE-ENGINEERING-NETEASE.md](docs/REVERSE-ENGINEERING-NETEASE.md)
（网易云音乐 weapi / 黑胶 VIP 签发 / 扫码登录）。

---

## 模块

| 文件 | 职责 |
| --- | --- |
| src/api.rs | QQ 搜索（双接口兜底）/ 详情 / vkey 取流 |
| src/netease/client.rs | 网易云登录态 / 搜索 / 详情 / 歌词 / weapi 取流 / 账号信息 |
| src/netease/crypto.rs | weapi 签名：AES-128-CBC ×2 + RSA-1024（纯 Rust，带参考向量单测） |
| src/netease/flow.rs | 网易云下载流程（取流回退 / 断点续传 / 时长校验 / 标签歌词） |
| src/netease/login.rs | 网易云 App 扫码登录（unikey + 轮询 + Set-Cookie 收票） |
| src/auth.rs | Cookie 解析、uin 归一化、g_tk（hash33） |
| src/mirror.rs | 匿名镜像：咪咕 / 酷我 / 网易 + 匹配打分 |
| src/bridge.rs | 票据桥：serve 端签发、client 端消费 |
| src/flow.rs | CLI/TUI/WebUI 共用的取流回退、下载、校验、歌词与元数据流程 |
| src/lyric.rs | QQ 逐行歌词拉取（musicu 主用 + 旧接口兜底）、双语合并与 .lrc 落盘 |
| src/metadata.rs | 专辑封面抓取与音频元数据写入（MP3 ID3v2 / FLAC Vorbis / M4A MP4） |
| src/login.rs | QQ / 微信扫码登录（二维码解码 + 终端渲染） |
| src/login/mobile.rs | QQ音乐 App 扫码登录（CreateQRCode + MQTT 5 over WSS） |
| src/tui.rs | 全屏 TUI（ratatui + crossterm） |
| src/web.rs | 本地 WebUI 服务（tiny_http）、任务队列、Range 音频、扫码登录子进程 |
| src/web/index.html | 内嵌单页前端（内联 CSS/JS，无外部资源） |
| src/web/favicon.svg | 内嵌站点图标 |
| src/ui.rs | 终端颜色与提示前缀（TTY / NO_COLOR 自适应） |
| src/util.rs | songmid 解析、文件名清洗、URL 编解码、打开/播放辅助 |
| src/probe.rs | 本地音频时长解析（MP3 / FLAC / M4A） |
| src/download.rs | 断点续传（带音源标记）、进度回调、取消、文件头校验 |
| tools/decrypt_ag1.js | 解密网页版 musics.fcg 的 ag-1 请求体 |
| tools/firefox_cookie.py | 从本机 Firefox profile 直接导出 QQ 音乐 Cookie |
| LICENSE | AGPL-3.0-or-later 全文 |

---

## 许可证

**AGPL-3.0-or-later** —— 全文见 [LICENSE](LICENSE)，SPDX 标识 `AGPL-3.0-or-later`
（GNU Affero GPL v3，或你选择的任何更新版本）。

按 AGPL 第 13 条：如果你修改本程序并作为网络服务提供给他人使用，
需要向这些使用者提供对应的完整源码。
