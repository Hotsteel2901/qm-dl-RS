# 网易云音乐「黑胶 VIP」接口逆向记录

抓包时间：2026-12-05
工具：Reqable 3.3.10（Linux）+ Reqable MCP（stdio: /usr/lib/reqable/mcp-server --scope all）
会话：Chrome 158（复制已登录 profile 的 Cookie 后 headless 运行），music.163.com 已登录黑胶 VIP（vipType=11）
抓包记录：Reqable live 列表 record id 471–480（见文末「抓包记录对照」）

本文只记录**实测结果**。所有结论后面都跟着可复现的请求/返回，没有猜的成分。

---

## 0. 抓包方法（可复现）

Reqable 的 MCP 服务是一个 stdio 程序，任何支持 MCP 的 agent 都能直接接：

~~~json
{
  "mcpServers": {
    "reqable": {
      "command": "/usr/lib/reqable/mcp-server",
      "args": ["--scope", "all"],
      "env": { "REQABLE_TOKEN": "<在 Reqable 管理访问令牌里新建>" }
    }
  }
}
~~~

这次没有改系统代理，而是给一个**复制了登录 Cookie 的 Chrome** 单独加 --proxy-server：

~~~bash
# 1) 复制运行中 Chrome 的 Local State + Cookies 到临时 profile（同机同用户，密钥可用）
cp ~/.config/google-chrome/'Local State' /tmp/ne-cap/'Local State'
cp ~/.config/google-chrome/Default/Cookies /tmp/ne-cap/Default/Cookies

# 2) headless 启动，流量全部进 Reqable
/opt/google/chrome/chrome --headless=new --user-data-dir=/tmp/ne-cap \
  --proxy-server=http://127.0.0.1:9000 --remote-debugging-port=9222 about:blank

# 3) 用 CDP 打开歌曲页并点播放按钮，触发 /weapi/song/enhance/player/url/v1
# 4) 再用 MCP 拉记录：
#    capture_record_filter {"tabId":"live","filters":[{"type":"keyword","pattern":"player/url"}]}
#    capture_record_get_by_id {"tabId":"live","id":476}
~~~

注意事项：

1. Reqable 「次级代理 / 上游代理」是付费功能，本机免费账号不能用；本机是直连
   （music.163.com 国内可达）。
2. Reqable 默认开启数据脱敏：抓包记录里的 Cookie 值显示为 ****，这是产品行为，
   不是没抓到。需要 Cookie 时从浏览器侧取（CDP Network.getAllCookies）。
3. 网页版播放器把内容页放在 about:blank 的同源 iframe 里，DOM 里的播放按钮是
   iframe 内的 .u-btni-vipply / .play，不是顶层文档的。

---

## 1. weapi 请求签名机制

音乐网页端所有写接口都是 POST /weapi/<path>，body 只有两个字段：

    Content-Type: application/x-www-form-urlencoded
    params=<base64>&encSecKey=<256 位十六进制>

签名算法（前端 core.js 里写死，本仓库 src/netease/crypto.rs 为纯 Rust 重写）：

| 常量 | 值 |
| --- | --- |
| 预设 AES key | 0CoJUm6Qyw8W8jud（16 字节 ASCII） |
| 固定 IV | 0102030405060708（16 字节 ASCII） |
| RSA 模数 | 1024 位，见 crypto.rs 的 MODULUS 常量（公钥指数 65537） |
| key2 | 每次请求随机 16 个 [A-Za-z0-9] |

加密步骤：

    first  = base64( AES-128-CBC(预设key, JSON(data)) )        # PKCS#7
    params = base64( AES-128-CBC(key2, first) )
    encSecKey = RSA(key2 反转后的字节按大端解释为整数, e=65537, n=固定模数) → 256 位 hex 补零

请求 URL 上还要带 csrf_token，值与 Cookie 里的 __csrf 相同：

    POST /weapi/song/enhance/player/url/v1?csrf_token=<__csrf>
    Cookie: MUSIC_U=<登录票据>; __csrf=<csrf>; ...
    Referer: https://music.163.com/
    Origin: https://music.163.com
    User-Agent: Mozilla/5.0 ... Chrome/...

实测：签名任何一步做错（例如 RSA 大小端写反、AES 没补 padding、key2 长度不对）
服务端都**返回 HTTP 200 + 空 body**，不报错——这是排查时最容易踩的坑。
本仓库用一条独立 Python 实现生成的参考向量锁死在单测里
（netease::crypto::weapi_form_matches_reference_vector），改算法会立刻挂测试。

---

## 2. 取流与 VIP 签发（最关键）

### 2.1 端点

    POST https://music.163.com/weapi/song/enhance/player/url/v1?csrf_token=<csrf>
    data = {"ids":"[109198]","level":"exhigh","encodeType":"flac","csrf_token":""}

- ids 是 JSON 数组的**字符串**（"[" + id + "]"）；
- level：standard / higher / exhigh / lossless / hires；
- encodeType 传 "flac" 与 "mp3" 实测等价，服务端按 level 返回 mp3 或 flac；
  传 "aac" 则返回 m4a（AAC），码率见下表。

### 2.2 实测返回（黑胶 VIP，恋曲1990 / id=109198）

    {
      "data": [{
        "id": 109198,
        "url": "http://m704.music.126.net/20261205165321/<16hex>/jdymusic/obj/.../ec69...flac?vuutv=<签名>&authSecret=<32hex>&cdntag=bWFyaz1vc193ZWIscXVhbGl0eV9sb3NzbGVzcw",
        "br": 763324,
        "size": 30142409,
        "md5": "ec69e6cbdfae1dd95198d803bc083ff5",
        "code": 200,
        "expi": 1200,
        "type": "flac",
        "fee": 1,
        "uf": null,
        "payed": 1,
        "flag": 260,
        "freeTrialInfo": null,
        "level": "lossless",
        "encodeType": "mp3",
        "sr": 44100,
        "freeTrialPrivilege": { "resConsumable": false, "userConsumable": false, ... }
      }],
      "code": 200
    }

「VIP 签发机制」可以拆成 4 层：

1. **权限判定在服务端，按 Cookie 上叠加的会员权益**：同一请求，带黑胶 VIP 的
   MUSIC_U 返回 fee=1 / payed=1 / freeTrialInfo=null 的整曲直链；不带 Cookie 返回
   url=null、br=0、code=-110、payed=0。客户端没有任何可伪造的开关。
2. **直链本身就是凭证（bearer token）**：拿到 url 后，无 Cookie、换 UA、裸 curl
   直接 GET，实测 HTTP 206 + Content-Type: application/octet-stream（flac），
   前 1KB 正常返回。不需要再带任何登录态。
3. **URL 自带时效与签名**：
   - 路径里的 /20261205165321/ 是签发时间戳（约等于本机时间）；
   - vuutv 是 CDN 侧租约签名（base64，含时间/资源信息）；
   - authSecret 是 32 位十六进制验证串；
   - cdntag 是 base64 后的策略串，解开分别是
     mark=os_web,quality_lossless / quality_exhigh / quality_standard，
     决定 CDN 回源与限速策略；
   - 响应里的 expi=1200 表示这套直链 **20 分钟**内有效（与 QQ 的 2 小时不同）。
4. **音质档位对应表（实测同一首歌）**：

| level | encodeType | 返回 br | 返回 type | 大小 |
| --- | --- | --- | --- | --- |
| standard | flac/mp3 | 128000 | mp3 | 5.06 MB |
| standard | aac | 96001 | m4a | 3.85 MB |
| higher | flac/mp3 | 192000 | mp3 | 7.58 MB |
| higher | aac | 160001 | m4a | 6.37 MB |
| exhigh | flac/mp3 | 320000 | mp3 | 12.64 MB |
| exhigh | aac | 256001 | m4a | 10.17 MB |
| lossless | 任意 | 763324 | flac | 30.14 MB |
| hires | 任意 | 763324 | flac | 30.14 MB（该曲无 HiRes，回落 lossless） |

匿名（无 Cookie）行为实测：

- fee=1（VIP）曲目：code=-110，url=null，br=0，payed=0，**没有试听片段**；
- fee=8（低音质免费）：返回 128k MP3 整曲；
- fee=0（免费）：返回 128k MP3 整曲。

所以本仓库网易云通道的回退顺序是：用户要求音质 → 逐级降档（lossless → exhigh →
higher → standard）；无权益时直接报错并提示 login netease，不会用试听冒充整曲。

### 2.3 旧版明文接口（对照用，不依赖）

    GET https://music.163.com/api/song/enhance/player/url?ids=[109198]&br=320000

同一 Cookie 下同样返回 320k 直链（br=320000、payed=1），字段更少、没有 level
语义。本仓库只把它作为抓包对照，实际走 weapi，避免依赖未文档化的旧入口。

---

## 3. 登录（二维码）

    POST /weapi/login/qrcode/unikey?type=1   {"type":1}
      -> {"code":200,"unikey":"b1d6b26c-...-ed451bc2f805"}

二维码内容（App 扫码识别）：

    https://music.163.com/login?codekey=<unikey>

    POST /weapi/login/qrcode/client/login?type=1   {"key":"<unikey>","type":1}
      -> {"code":801,"message":"等待扫码"}      # 等待
      -> {"code":802,...}                        # 已扫码待确认
      -> {"code":800,...}                        # 二维码过期
      -> {"code":803,...} + Set-Cookie           # 成功

成功那次响应通过 Set-Cookie 下发登录票据（MUSIC_U 等），把 Set-Cookie 里的
name=value 收成 Cookie 串保存即可。本仓库写入
~/.config/qqmusic-dl/netease-cookie.txt（0600），也支持 --netease-cookie /
NETEASE_COOKIE 直接传。

登录态校验用明文接口（无需签名）：

    GET https://music.163.com/api/nuser/account/get
      -> {"code":200,"account":{"id":3337161776,"vipType":11,...},
          "profile":{"nickname":"hotsteel",...}}

vipType：0 无会员 / 1 音乐包 / 11 黑胶 VIP。

---

## 4. 其它接口

| 用途 | 接口 | 说明 |
| --- | --- | --- |
| 搜索（登录态） | POST /weapi/cloudsearch/get/web  {"s":kw,"type":1,"limit":n,"offset":0,"total":true} | 匿名调用返回 code=50000005 |
| 搜索（匿名兜底） | GET /api/search/get?s=kw&type=1&limit=n&offset=0 | 匿名可用，字段名不同 |
| 详情 | POST /weapi/v3/song/detail  {"c":"[{\"id\":109198}]"} | 匿名可用，含 ar/al/dt/fee/publishTime/no/cd/h/m/l/sq |
| 歌词 | POST /weapi/song/lyric?lv=-1&kv=-1&tv=-1  {"id":109198,"lv":-1,"kv":-1,"tv":-1} | lrc.lyric 原文，tlyric.lyric 翻译 |

搜索响应里 privilege 字段给出权益：
privilege.maxBrLevel / dlLevel / plLevel（lossless/exhigh/standard）、payed、fee。
本仓库用 h/m/l/sq/hr 是否存在来展示「320k/128k/FLAC」并做音质降级。

---

## 5. 复现命令（本仓库）

    # 看当前登录态与会员等级（会调 /api/nuser/account/get 在线校验）
    qqmusic-dl auth

    # 扫码登录网易云（Cookie 落盘 ~/.config/qqmusic-dl/netease-cookie.txt）
    qqmusic-dl login netease

    # 搜索 / 看详情（--source netease 切换曲库）
    qqmusic-dl --source netease search "恋曲1990" -n 5
    qqmusic-dl --source netease download 109198 --dry-run
    qqmusic-dl --source netease download 109198 -q flac -o ~/Music

    # 也可以直接贴网易云链接 / 数字 ID，自动识别平台
    qqmusic-dl download "https://music.163.com/#/song?id=109198" -q 320 -o ~/Music
    qqmusic-dl get "恋曲1990 罗大佑" -n 1          # get 需要 --source netease

    # 歌词
    qqmusic-dl --source netease lyric 109198 -o 恋曲1990.lrc
    qqmusic-dl --source netease lyric 109198 --json

---

## 6. 与 QQ 音乐直链的对比

| 维度 | QQ 音乐 vkey | 网易云 weapi |
| --- | --- | --- |
| 签名 | comm + g_tk（hash33），musics.fcg 另有 ag-1/AES-GCM | params/encSecKey（AES-128-CBC ×2 + RSA-1024） |
| 权限判定 | Cookie 上的会员权益（vkey 服务端） | Cookie 上的会员权益（player/url 服务端） |
| 直链性质 | bearer URL，2 小时 | bearer URL + vuutv/authSecret/cdntag 签名，20 分钟（expi=1200） |
| 匿名能力 | 只有 RS02 试听 | VIP 曲目完全无流；fee=0/8 有 128k 整曲 |
| 会员音质 | M800 320k / F000 FLAC | exhigh 320k / lossless FLAC（黑胶） |

---

## 7. 抓包记录对照（Reqable live tab，可复现核对）

| record id | 请求 | 结果 |
| --- | --- | --- |
| 471 | POST /weapi/login/qrcode/unikey?type=1 | 200，返回 unikey |
| 472 | POST /weapi/login/qrcode/client/login?type=1 | 200，code=801 等待扫码 |
| 473 | POST /weapi/cloudsearch/get/web | 200，命中 3 首 |
| 474 | POST /weapi/v3/song/detail | 200，恋曲1990 详情 |
| 475 | POST /weapi/song/lyric?lv=-1&kv=-1&tv=-1 | 200，32 行 LRC |
| 476 | POST /weapi/song/enhance/player/url/v1（level=lossless） | 200，FLAC 763kbps / 30.1MB |
| 477 | GET /api/nuser/account/get | 200，vipType=11 |
| 478 | GET /api/song/enhance/player/url?ids=[109198]&br=320000 | 200，320k MP3 |
| 479 | POST /weapi/pl/count | 200（页面自身请求） |
| 480 | POST /weapi/feedback/weblog | 200（页面自身请求） |

另有一条更早的网页播放器原生请求（在 Chrome 直接点播放触发的）：

    record 425/427  POST /weapi/song/enhance/player/url/v1
      -> 200，level=exhigh，encodeType=aac，br=256001，m4a，freeTrialInfo=null

这条证明网页播放器默认按 exhigh + aac 取流；本仓库默认 -q 320 走 exhigh +
encodeType=flac，拿到 320k MP3，音质更高且兼容性最好。

---

## 8. 已知边界

- 网易云对「无版权 / 下架」曲目返回 code=-110 或 privilege.st<0，本仓库直接报错。
- 扫码登录接口对 UA/Referer 有校验，本仓库统一用桌面 Chrome UA。
- 未实现：云盘曲目（需要额外登录态）、DJ/播客、HiRes 真无损（曲库有 hr 才返回）。
