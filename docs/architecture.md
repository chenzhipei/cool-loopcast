# cool-loopcast 架构与路线

整理于 2026-11-24。背景、设备环境和参考项目清单见 `development.md`；本文只写"怎么做"。两处冲突时以本文为准。

## 1. 第一版范围

| 做 | 不做（以后再说） |
| --- | --- |
| 单只 HomePod mini | 立体声组、多房间（需要 PTP 主时钟和 SETPEERS） |
| 实时流（stream type 96，UDP） | 缓冲流（type 103） |
| transient 配对 | 持久配对（pair-verify、Curve25519 / Ed25519） |
| NTP 式对时 | PTP |
| 16 位 44.1kHz 立体声 PCM | ALAC 编码器（只在 HomePod 拒收 PCM 时才补） |
| 命令行，之后加托盘 | 安装包、虚拟声卡驱动 |

自研边界：协议层（TLV8、SRP 流程、RTSP、RTP、对时、同步包）全部自己写；密码学原语（ChaCha20-Poly1305、SHA-512、HKDF、大数运算）用成熟的库，不手写。

## 2. 设计原则

1. **能离线验证的都离线验证。** HomePod 出错只断开、不给原因，而且 Claude 听不到声音。所以协议里纯计算的部分单独成库，用单元测试对着已知向量验证，真机上只剩"顺序和字段对不对"这类问题。
2. **协议问题和音频问题分开查。** 先用程序生成的正弦波打通协议（M2），采集单独录成 wav 验证（M2′），两边都对了再接起来（M3）。
3. **程序自己说清楚发生了什么。** 配对之后控制通道是加密的，Wireshark 只能看到包的大小和节奏。明文日志和每秒统计是调试的主要手段（见第 7 节）。
4. **先稳再快。** 延迟窗口从 250 毫秒起步，稳定之后再逐档往下压。

## 3. 工程结构

```
cool-loopcast/
├─ Cargo.toml            workspace
├─ crates/
│  ├─ proto/             纯计算，无任何外部依赖：不开 socket、不起线程、不读时钟
│  ├─ crypto/            SRP 流程，加上对外部密码学库的薄封装
│  ├─ airplay/           有 IO 的发送端：发现、会话、对时、发送、重传
│  └─ capture/           音频采集与处理：WASAPI loopback、重采样、漂移控制、缓冲、WAV
├─ apps/
│  └─ loopcast/          应用层：公共库，加两个程序——命令行的 loopcast 和托盘的 loopcast-tray
├─ tools/                参考实现和测试向量生成脚本（Python）
└─ docs/
   ├─ architecture.md    本文
   └─ protocol-notes.md  每次真机验证后的结论
```

依赖方向：`loopcast` → `airplay`、`capture`；`airplay` → `crypto` → `proto`。`capture` 和 `airplay` 互不依赖，由 `loopcast` 里的引擎用环形缓冲接起来。

`capture` 里调用 Windows 音频接口的部分（`loopback` 模块里的一小块）在 Claude 这边无法运行：Claude 的环境是 Linux，这段代码只能对着一个接口形状相同的替身库做类型检查。它已于 2026-11-25 在真机上编译通过并跑通。为了不让它拖累别的部分，它放在 `wasapi` 特性开关后面：万一在别的机器上编译不过，`cargo run -p loopcast --no-default-features -- …` 仍然能用其余所有子命令。除它之外，`capture` 的其余模块都与平台无关，并且有模拟时钟偏差的测试；`loopcast` 里还有一个真实线程、真实时间的整链路测试（模拟声卡 → 管线 → 缓冲 → 发送线程 → 本机假接收端 → 解密核对波形连续）。

测试方面，`airplay` 里有一组对着"假音箱"的端到端测试（`session.rs` 的测试模块）：假音箱在本机用明文说 RTSP，按真机的规矩先对时再回复 SETUP，用来在没有真机的环境里验证会话流程的顺序和内容。

`proto` 和 `crypto` 分开的原因：Claude 的开发环境不能联网下载依赖，只有零依赖的代码能在交付前自测。所以凡是不需要密码学库的逻辑（包括加密分帧的切帧和计数，加解密本身通过一个 trait 注入）都放在 `proto`；`crypto` 尽量薄，靠 `tools/ref.py` 这份独立的 Python 实现生成的向量来验证。

### 各 crate 计划的模块

| crate | 模块 | 内容 | 里程碑 |
| --- | --- | --- | --- |
| proto | `features` | 解析 mDNS TXT 里的 features 位 | 已有 |
| proto | `tlv8` | 配对消息的 TLV8 编解码 | 已有 |
| proto | `frame` | 控制通道的加密分帧（切帧、计数、拼包） | 已有 |
| proto | `rtsp` | 请求编码、响应解析、明文日志排版 | 已有 |
| proto | `bplist` | 二进制 plist 读写 | 已有 |
| crypto | `srp` | SRP-6a 客户端（3072 位、SHA-512） | 已有 |
| crypto | （根模块） | SHA-512、HKDF 密钥派生、ChaCha20-Poly1305、随机数 | 已有 |
| proto | `ntp` | NTP 时间戳、对时请求与应答的格式 | 已有 |
| proto | `rtp` | 音频包、同步包、重传请求与应答的格式和封装 | 已有 |
| airplay | `discovery` | mDNS 浏览，产出设备列表 | 已有 |
| airplay | `control` | TCP 控制连接：明文阶段和加密阶段，明文日志 | 已有 |
| airplay | `pairing` | transient 配对流程 | 已有 |
| airplay | `clock` | 主时钟（单调时钟 ↔ NTP 时间） | 已有 |
| airplay | `timing` | 对时应答线程 | 已有 |
| airplay | `events` | 事件通道线程：应答音箱发来的请求 | 已有 |
| airplay | `session` | 会话：两段 SETUP、RECORD、保活、TEARDOWN | 已有 |
| airplay | `pump` | 发送泵线程：定时、封装、同步包、历史包缓存、响应重传请求 | 已有 |
| capture | `loopback` | WASAPI loopback 加静音保活，核对默认输出设备，读写系统音量（仅 Windows；都已在真机跑通） | 已有 |
| capture | `decode` | 声卡的原始字节 → 立体声浮点 | 已有 |
| capture | `resample` | 带窗 sinc 重采样（任意采样率 → 44.1kHz），速率可微调 | 已有 |
| capture | `drift` | 漂移控制：根据缓冲水位算出速率修正量 | 已有 |
| capture | `ring` | 采集线程与发送线程之间的缓冲，带"蓄水"和"丢弃积压"两条规则 | 已有 |
| capture | `pipeline` | 串联：重采样、转 16 位、写缓冲、调漂移 | 已有 |
| capture | `wav` | WAV 读写 | 已有 |
| capture | `mmcss` | 线程挂 Pro Audio | 视 M3 的实测情况再定 |
| loopcast | `playback`、`sources` | tone / play / capture / stream 子命令和它们的音源 | 已有 |
| loopcast | `daily` | 常驻推送的引擎，以及用它的 `run` 子命令：引擎从通道收指令，把日志和状态交给调用方；断线重连，默认输出设备换了之后重新采集，把系统音量同步给音箱；音箱主动结束会话时不抢回，等用户发话 | 已有（出声、被接管、换设备、音量同步已在真机验证；断线重连未验证） |
| loopcast | `loopcast-tray`（单独的程序） | 托盘图标和菜单（音箱列表、重新扫描、暂停/继续、开机自启、打开日志、退出），没有命令行窗口；引擎和 `run` 共用，日志写文件。启动时扫描局域网，选中的音箱记在 `%LOCALAPPDATA%\loopcast\device.txt` | 已有（图标、暂停/继续、日志、退出、扫描和选择音箱都已在真机验证，2026-11-27，开机自启也已验证，0.1.2 起用安装包） |

### 候选依赖

版本在引入时确定并写进 `Cargo.toml`，每次只加当前里程碑用得到的。已引入的版本与 simonaircast v0.2.1 相同（它在同一台电脑上编译通过）。

| 用途 | 候选 |
| --- | --- |
| mDNS | `mdns-sd`（已引入） |
| 密码学 | `chacha20poly1305`、`sha2`、`hkdf`、`num-bigint`、`getrandom`（已引入） |
| 二进制 plist | 不用库，自己写在 `proto::bplist` |
| Windows 音频接口 | `wasapi`（已引入；用 `wasapi` 特性开关控制，可关闭）。读写系统音量它没有包装，另外直接依赖 `windows`，版本与它用的一致 |
| 重采样 | 不用库，自己写在 `capture::resample`（这样能在交付前自测音质） |
| 环形缓冲 | 不用库，`capture::ring` 是一个带锁的队列；每秒只进出一百多次，够用，成为瓶颈再换无锁的 |
| 托盘 | `tray-icon`（已引入，`tray` 特性开关控制）。它需要所在线程转发窗口消息，这几行直接用 `windows` 库写；开机自启通过系统自带的 `reg` 命令读写注册表，没有再引入注册表的库 |
| 日志、命令行 | 暂时手写；需要时再引入 `tracing`、`clap` |

## 4. 运行时

普通线程加阻塞 socket，不用 async。控制面流量很小，音频路径要的是固定线程和确定的时序。

```mermaid
flowchart LR
  subgraph audio[实时音频路径]
    A[采集线程<br/>WASAPI loopback] --> B[环形缓冲<br/>漂移校正]
    B --> C[发送泵线程<br/>打包 加密 定时 重传]
  end
  subgraph ctl[控制与时钟]
    D[会话控制<br/>RTSP 保活]
    E[对时应答<br/>NTP]
    F[事件通道<br/>应答音箱的请求]
  end
  C -- UDP 音频 + 同步包 --> H[HomePod mini]
  H -- UDP 重传请求 --> C
  D -- TCP 加密控制 --> H
  H -- UDP 对时请求 --> E
  H -- TCP 加密事件 --> F
```

| 线程 | 职责 | 优先级 |
| --- | --- | --- |
| 采集 | 等 WASAPI 事件，取数据、重采样、写环形缓冲 | MMCSS Pro Audio |
| 发送泵 | 每 352 帧（约 7.98 毫秒）取一包，封装发送；每秒发同步包；把已发的包存进历史缓存，收到重传请求就原样重发 | MMCSS Pro Audio（M3 再设） |
| 对时应答 | 收到对时请求立刻盖时间戳并回复 | 高 |
| 事件通道 | 应答音箱发来的请求，留意它是否关闭连接 | 普通 |
| 会话控制 | RTSP 请求、/feedback 保活、事件通道、状态机 | 普通 |
| 主线程 | 命令行或托盘 | 普通 |

几条规则：

- **采集不到数据时发静音。** 系统没有声音在播时，WASAPI loopback 不产出数据。实现上有两层保障：采集端同时往设备播放一路静音（"静音保活"），让回环流一直按声卡的时钟出数据；缓冲万一读空，音源补静音包，并等水位回到目标再恢复出声（"蓄水"）。（未在真机验证。）
- **积压直接丢，不慢慢消化。** 缓冲里多出来的每一帧都是延迟。开始出声的那一刻，以及运行中水位超过目标 200 毫秒以上时，缓冲把多余的部分丢掉，只留目标水位，并让漂移控制器清零重来。漂移控制器每秒最多修正约 44 帧，只适合处理时钟的慢漂移。（2026-11-25 真机暴露的问题：采集比发送早开 3 秒多，1 秒积压全程留在缓冲里。）
- **卡顿后不补发。** 发送泵如果被系统卡住超过约 60 毫秒，跳过已经过期的时间槽，不要一口气补发一串迟到的包。（做法来自 StreamToSpeaker PR #98。）
- **重传发的是存下来的密文。** 历史缓存里存加密后的整包，重传时原样发出，不重新加密。重传请求的量很小，由发送泵在两包之间顺手处理，没有单独的线程（最初的设计里有一个"重传应答"线程，实现时合并了）。

## 5. 时钟与漂移

只有一个主时钟：进程启动时取一次系统时间作为基准，之后全部用单调时钟（QueryPerformanceCounter）推进。对时应答里的时间戳、同步包里的时间、发送泵的节拍都读它。HomePod 通过对时和同步包跟随这个时钟。

这样"漂移"只剩一种：声卡的采样时钟和主时钟走得不一样快。表现为环形缓冲的水位慢慢涨或慢慢降。校正办法是盯着水位：

实现用的是微调重采样比例：一个比例加积分的控制器（`capture::drift`），按临界阻尼整定，修正量限制在 ±1000ppm 以内。水位先做 1 秒的平滑，因为数据是一段一段到达的，瞬时水位抖动远大于漂移本身。用模拟数据测过：声卡快或慢 500ppm 时，150 秒内修正量收敛到对应的值，全程没有断音。

最初设想的"增删单个采样"没有采用：既然重采样器本来就要有（声卡通常是 48kHz），直接调它的比例更平滑。

不需要测量 HomePod 自己的时钟。

### 延迟预算

估算值，M4 用麦克风实测校正。

| 环节 | 估计 | 能不能调 |
| --- | --- | --- |
| WASAPI 采集周期 | 约 10 毫秒 | 有限 |
| 环形缓冲目标水位 | 默认 40 毫秒（`--buffer-ms`） | 能，太低会欠载 |
| 打包 | 8 毫秒 | 不能 |
| 网络 | 1–5 毫秒 | 插网线 |
| 延迟窗口（HomePod 收到后等多久再播） | 100–250 毫秒 | 能，影响最大 |

按默认缓冲 40 毫秒、窗口 100 毫秒算，合计约 160 毫秒（simonaircast 自述 125 毫秒）。音箱自报的 `arrivalToRenderLatencyMs`（70 毫秒）是否另外叠加还不清楚，M4 实测。

## 6. 协议要点与出处

本节是动手之前从公开资料整理的，保留作为出处记录。**截至 M2b（2026-11-24），配对、加密控制通道、两段 SETUP、对时、事件通道、音频包、同步包这几部分都已在这台 HomePod mini 上验证，结论和实测数值在 `protocol-notes.md`；与本节有出入的地方以那里为准。** 尚未在真机上验证的只剩重传、ALAC 备用编码，以及"已知的冲突和空白"表里还开着的条目。

S1–S4 是通过摘要读的，细节不如 S5 可靠。

出处缩写：S1 = airplay2-rs 的 AIRPLAY_2_SPEC.md；S2 = StreamToSpeaker PR #98；S3 = simonaircast README；S4 = airplay-fox README；S5 = simonaircast 源码（v0.2.1，提交 e33e05b，2026-11-24 直接读的代码，不是摘要）。

S1–S4 之间有冲突时，优先采信 S5：它的作者称在 HomePod（AudioAccessory1,1，系统 27.0）上验证过，而且我们读的是原文。

### 发现

- 服务类型 `_airplay._tcp`（控制入口）和 `_raop._tcp`（旧式音频入口）。端口从 SRV 记录取，不要写死。（S1）
- TXT 的 `features` 形如 `0x低32位,0x高32位`，拼成 64 位。位 48 或位 43 表示支持 transient 配对；位 46 表示 HomeKit 配对和访问控制；位 40 是缓冲流；位 41 是 PTP。（S1）

### 配对与控制通道

- transient pair-setup：请求头带 `X-Apple-HKP: 4`，四条消息 M1–M4，SRP 用 3072 位群、SHA-512、用户名 `Pair-Setup`。完成后直接从 SRP 会话密钥派生控制密钥，不做 pair-verify。（S1）
- 密钥派生：HKDF-SHA-512，salt `Control-Salt`，info 分别为 `Control-Write-Encryption-Key`（我们发）和 `Control-Read-Encryption-Key`（我们收），各 32 字节。（S1）
- 加密分帧：2 字节小端长度 + 密文 + 16 字节标签，ChaCha20-Poly1305，收发各一个计数器，nonce 为 4 个零字节加 64 位小端计数。（S1）

### 会话

- 顺序：GET /info → pair-setup → SETUP（会话）→ SETUP（流）→ RECORD → 周期性 POST /feedback → … → TEARDOWN。（S1）
- 第一段 SETUP 发 `deviceID`、`sessionUUID`、`timingPort`、`timingProtocol`（我们用 `NTP`），回 `eventPort`、`timingPort`。（S1）
- 第二段 SETUP 发 `streams` 数组，单个流含 `type`（96）、`ct`、`audioFormat`、`sr`、`spf`（352）、`latencyMin`、`latencyMax`、`shk`（32 字节音频密钥）、`controlPort`、`streamConnectionID`，回 `dataPort`、`controlPort`。（S1）
- `latencyMin` 和 `latencyMax` 设成同一个目标值，以 HomePod 回报的 `latencyMin` 为实际延迟。`streamConnectionID` 用 SSRC。（S2）
- /feedback 每 2 秒一次。（S2、S4）

### 音频与时钟

- RTP 头 12 字节，载荷类型 96，加入后的第一个音频包置 marker 位。（S1）
- 逐包加密：ChaCha20-Poly1305，密钥 `shk`，附加数据为 RTP 头里的时间戳和 SSRC（第 4–11 字节）；包尾依次是 16 字节标签和 8 字节 nonce。（S1）
- 同步包发到控制端口，内容是当前 NTP 时间和下一个音频包的 RTP 时间戳。（S1）HomePod 档位每 100 毫秒发一次，并且在第一个音频包之前先发。（S2）
- 重传请求：载荷类型 85，带起始序号和个数；应答类型 86，后面跟完整的音频包。（S1）
- 对时请求和应答的载荷类型是 82 和 83，NTP 纪元偏移 `0x83AA7E80`。（S1）
- PCM 在线路上是大端。（S2、S4）

### 从 simonaircast 源码读到的做法（S5）

M1、M2 按这里实现，再对照真机。

**所有请求**

- User-Agent 必须像苹果的软件。系统 27 对不认识的 User-Agent 直接回 403（作者实测：`TuneBlade/1.0`、`Music/1.0`、不带 User-Agent 都是 403；`AirPlay/320.2`、`iTunes/12.0.1` 是 200）。S5 配对请求用 `AirPlay/320.20`，之后的 RTSP 请求用 `AirPlay/550.10`。
- 同一条 TCP 连接上，配对请求走 `HTTP/1.1`，其余走 `RTSP/1.0`。

**配对**

- 先 `POST /pair-pin-start`（空请求体），再 `POST /pair-setup` 走 M1–M4。请求头带 `X-Apple-HKP: 4`，Content-Type 是 `application/octet-stream`。
- M1 的 TLV：Method = 0，State = 1，Flags = `0x10`。PIN 固定为 `3939`。
- SRP 的字节编码有讲究：整数按最短大端字节参与哈希，只有 `k` 和 `u` 按 RFC 5054 补齐到 N 的长度。会话密钥 K = H(S)，64 字节，之后所有密钥都从它派生。
- 加密分帧：明文每 1024 字节切一帧，附加数据是那 2 个长度字节。

**会话**

- 对时端口要在第一段 SETUP 之前就开始监听。**HomePod 在对时请求得到应答之前不会回复第二段 SETUP，也不报错，只是挂住。** Windows 防火墙拦掉对时包时的现象就是这个。
- 第一段 SETUP 除了 `timingPort`、`timingProtocol: NTP`，还带一组发送端身份字段（`deviceID`、`macAddress`、`sessionUUID`、`model`、`name`、`osName`、`osVersion`、`osBuildVersion`、`sourceVersion`、`isMultiSelectAirPlay` 等），取值照搬 pyatv 冒充的 iPhone。
- 拿到 `eventPort` 后，由我们主动连过去（TCP）。事件通道的密钥用 salt `Events-Salt` 派生，方向与控制通道相反：我们用 `Events-Read-Encryption-Key` 写、用 `Events-Write-Encryption-Key` 读。HomePod 发来的每个请求都回一个只带 `Server` 和 `CSeq` 的 `200 OK`，不要加别的头。HomePod 主动关闭这条连接，表示会话被别的设备抢走了。
- 第二段 SETUP：PCM 用 `ct = 1`、`audioFormat = 0x800`；回复里有 `dataPort`、`controlPort` 和 `arrivalToRenderLatencyMs`（作者的 HomePod 回 88）。
- 备用编码：把同样的采样装进 ALAC 的"未压缩"帧，`ct = 2`、`audioFormat = 0x40000`，约 20 行位打包，不需要真正的 ALAC 编码器。
- 开播：`RECORD`，紧接着 `FLUSH`，带 `Range: npt=0-`、`Session: 0`、`RTP-Info: seq=…;rtptime=…`。
- 保活：`POST /feedback`，无请求体，每 2 秒一次。
- 音量：`SET_PARAMETER`，Content-Type `text/parameters`，内容 `volume: -12.000000`。0 最大，-30 最小，-144 静音。

**音频与时钟**

- 音频包：`80 60`（首包 `80 E0`）+ 序号 + RTP 时间戳 + SSRC，然后是密文和 16 字节标签，最后 8 字节是 nonce 计数器（小端）。nonce 是每条流一个递增计数器，与 S2 一致。
- 对时：请求类型 `0x52`（线路上是 `80 D2`），应答 `0xD3`，包长 32 字节，依次是参考时间、接收时间、发送时间。未应答时 HomePod 每秒重发约 8 次；正常时约每秒 1 次，可以当作第二个存活信号。（实测：这台 mini 正常时大约每 2–3 秒一次。）
- 同步包 20 字节：`90 D4`（首个）或 `80 D4`，`00 07`，`rtptime − 延迟`，NTP 时间，`rtptime`。S5 每秒发一次。
- 重传请求 `80 D5`：第 4–5 字节是起始序号，第 6–7 字节是个数。应答是 `80 D6` + 原序号 + 原包整包。超过播放时刻的包不再重发。
- 本机 UDP 端口固定为 50610（对时）和 50611（控制），方便写一条防火墙规则。
- Windows 默认定时器粒度约 15.6 毫秒，8 毫秒一包会成对发出。需要启用高精度定时器。（实测：在这台 Windows 11 上只用 Rust 标准库的 `sleep`，发包最大滞后 1.5 毫秒，不需要额外处理。）

### 已知的冲突和空白

| 问题 | 情况 | 何时解决 |
| --- | --- | --- |
| 实际延迟由什么决定 | 两个旋钮：`latencyMin`，和同步包里 `rtptime − 延迟` 的偏移。各项目说法互相矛盾（只认 `latencyMin` / 只认同步偏移 / 两者相加）。S5 自己也列为未决问题。实测（2026-11-25）：`latencyMin` 不变，只把同步偏移从 250 改到 100 毫秒，听感延迟明显变小，所以同步偏移肯定起作用；`latencyMin` 是否也起作用未试。偏移降到 60、30 乃至 0 毫秒仍连续出声，说明音箱有自己的最小延迟，偏移低于它就不再起作用；这个最小值是多少、是否就是 `latencyMin`，没有测 | M4，用 `latency-test` 实测 |
| 同步包间隔 | S5 每秒一次；S2 每 100 毫秒一次 | M2 先用每秒一次，M4 再比较 |
| 低延迟音频流 | /info 的 `supportedFormats` 里有 `lowLatencyAudioStream`，只声明一种格式（按 S1 是 48kHz 的 AAC-ELD）。没有找到用它推音频的开源项目，用法和延迟未知 | M4，作为研究线索 |

已在真机上有了答案的条目：扬声器访问权限（没有改任何设置就能配对）、27.2.1 与 27.0 的差别（流程相同，`arrivalToRenderLatencyMs` 是 70 而不是 88）。

已由 S5 解决的旧条目：transient 的 Flags 值（`0x10`）、配对 PIN（`3939`）、音频包 nonce（递增计数器）、PCM 的 `ct` 和 `audioFormat`、RECORD 与 /feedback 的参数、事件通道的格式。

## 7. 可观测性

- `--wire-log`：控制通道每条请求和响应，在加密前、解密后记录明文（头部加 plist 内容）。密钥材料不落盘。
- 每秒一行统计：已发包数、重传请求数和重传包数、环形缓冲水位、漂移校正量、对时往返时间。
- 日志写到 `logs/`（已在 `.gitignore`）。调试时把相关片段贴给 Claude。
- `latency-test`：放一串咔哒声，同时用电脑麦克风录，算出从发出到听到的真实延迟。M4 实现。

## 8. 里程碑

代码由 Claude 写，用户在真机上运行并把输出贴回来。

| 阶段 | 内容 | 完成标准 | 状态 |
| --- | --- | --- | --- |
| M0 基线 | 审 simonaircast 源码后在这台 mini 上运行；装好 Rust 工具链 | 知道 27.2.1 能否出声；`cargo test` 通过 | 完成，2026-11-24 |
| M1 配对 | 发现、transient 配对、加密的 GET /info | `loopcast pair` 打印出 HomePod 的 /info | 完成，2026-11-24 |
| M2a 会话 | 两段 SETUP、对时应答、事件通道、RECORD、保活、TEARDOWN，不发音频 | `loopcast session` 每一步都成功，音箱持续来对时 | 完成，2026-11-24 |
| M2b 第一声 | 加密的音频包和同步包，发生成的 440Hz 正弦 | `loopcast tone` 播出平稳的提示音 | 完成，2026-11-24 |
| M2′ 采集 | WASAPI loopback 录成 wav | `loopcast capture` 录下的文件回放正常 | 真机跑通，2026-11-25（录到了声音，电平正常） |
| M3 接通 | 环形缓冲、漂移校正，把采集接到发送泵上，延迟窗口 250 毫秒 | `loopcast stream` 30 分钟无爆音 | 真机出声，缓冲和漂移修正正常（2026-11-25，修掉积压缺陷后复测）。30 分钟长跑：没有重传请求，漂移稳定，用户听感正常；但日志里有一次约 5 秒的整体停顿，原因不明，待复现 |
| M4 压延迟 | `latency-test`，250 → 150 → 100 逐档扫描 | 找到当前网络下的稳定下限 | 100 毫秒已跑过 30 分钟，没有重传请求，听感"几乎没有延迟"；缓冲 20 毫秒跑过 60 秒无断音；60 和 30 毫秒各跑 60 秒，声音连续（2026-11-25）。真实延迟没有实测：电脑没有麦克风，`latency-test` 要换办法 |
| M5 日用化 | 托盘、断线重连、输出设备切换、睡眠唤醒、防火墙规则、音量同步 | 开机自启后不用管 | 第一步 `loopcast run`：出声、被别的设备接管后停住再恢复、跟随默认输出设备，音量同步，已在真机验证（2026-11-27）；断线重连没测到。第二步托盘程序 `loopcast-tray`（无命令行窗口、暂停/继续、日志文件）已在真机验证（2026-11-27）；为了给别人用而加的"自动扫描、在菜单里选音箱"也已验证；开机自启在 0.1.2 用安装包装好后验证通过。同日以 0.1.0 在新的公开仓库发布，旧仓库改名 `cool-loopcast-dev` 留作开发历史；0.1.2 起发布的是安装包 |

M0 的结果决定后面怎么走：

- simonaircast 能出声：第三方配对在 27.2.1 上可行，且有一个可对照的正确实现，继续 M1。
- 不能出声：先查原因（权限设置、防火墙、网络）。如果确认是 27.2.1 封了第三方配对，自研同样走不通，项目在这里停。

simonaircast 源码审查结论（2026-11-24，v0.2.1）：未发现可疑行为。只连局域网里的接收端；写入仅限自己的设置和日志目录；改注册表（开机自启）和改防火墙（经 netsh，需管理员）都只在用户主动操作时发生。依赖全部来自 crates.io，未逐个审查。

## 9. 仍未回答的问题

- 主要玩哪类游戏：决定 100–150 毫秒够不够用。
- 电脑是网线还是 Wi-Fi：影响延迟窗口能压到多低。
- 编程基础：影响讲解的详细程度。
