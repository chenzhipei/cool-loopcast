# cool-loopcast 开发记录

> 这份文档是开发过程中写给接手者（人或 AI）的交接说明，原先是仓库的 README。
> 它记录的是作者自己的设备、网络和当时的决定，按时间累积，没有为普通读者整理过。
> 想用这个程序，请看仓库根目录的 [README](../README.md)。

将 Windows 系统音频低延迟串流到 HomePod 的 AirPlay 2 发送端（开发中：协议部分已打通，能让 HomePod 播放提示音；系统声音的采集和推送已写好，待真机验证）。

> 本文是项目交接摘要，整理于 2026-11-24，用于在新的对话或新的协作者之间衔接进度。
>
> 架构、里程碑和待核对的协议细节见 [docs/architecture.md](architecture.md)。两处冲突时以该文档为准。

## 项目目标与背景

cool-loopcast 是一个从零自研的 Windows 程序，把电脑的系统声音通过 AirPlay 2 低延迟推送到 HomePod mini，让它当电脑音箱用。

- **起因**：现用的 AirStereo 兼容性差，经常放不出声音。
- **硬性要求**：低延迟（用途包含游戏）；不使用收费软件。
- **为什么自研**：希望全部代码可控、可调试，包括底层协议栈。代码由 Claude 生成，用户在真机上测试并反馈。
- **仓库**：GitHub 私有仓库 `cool-loopcast`，已创建并克隆到本地 `D:\Github\cool-loopcast`，许可证为 MIT。
- **后续安排**：调试工作会转到另一个 Claude 项目进行，本文用于衔接。

## 设备与环境

| 项目 | 情况 |
| --- | --- |
| 音箱 | HomePod mini 第一代，深空灰，销售型号 MHY43CH/A（对应 A2374） |
| 音箱系统 | 27.2.1 (24K157) |
| 音箱网络 | Wi-Fi，5GHz 频段 |
| 电脑系统 | Windows 11 |
| 音箱数量 | 单只（用户 2026-11-24 确认） |
| 电脑联网方式 | 未确认：网线还是 Wi-Fi |

型号依据是"家庭"App 截图里的销售型号，对照 [The Apple Wiki 的型号表](https://theapplewiki.com/wiki/Models/HomePod) 得出。

## 已确定的决定

| 事项 | 结论 | 状态 |
| --- | --- | --- |
| 项目名 | 仓库名 `cool-loopcast`，显示名 CoolLoopCast | 用户已确认 |
| 仓库可见性 | 先作为 GitHub 私有仓库 | 用户已确认 |
| 收费软件 | 不考虑，WinAirCast 排除 | 用户已确认 |
| 开发路线 | 从零写，底层协议栈也自己实现 | 用户提出，已按此规划 |
| 自研边界 | 协议层自己写；密码学原语用成熟的库，不手写 | 用户已确认 |
| 第一版范围 | 单只 HomePod、NTP 对时、PCM；不做立体声组 | 用户已确认 |
| 先跑基线 | 写协议前，先审 simonaircast 源码并在这台 mini 上运行（M0） | 用户已确认 |
| 参考资料 | 代码自己写，卡住时对照公开的协议文档和 MIT 项目源码 | Claude 建议，用户未表态 |
| 开发语言 | Rust，最终编译成单个 exe | 用户已同意按 Rust 搭工程骨架 |
| 调试场所 | 换到另一个 Claude 项目进行 | 用户已确认 |

用户的编程基础和熟悉的语言问过两次，尚未回答。这会影响语言选择和讲解的详细程度。

## 技术方案

整体链路：WASAPI loopback 抓系统声音 → 转成 44.1kHz 16 位立体声 → 分包、编码、逐包加密 → RTP 发给 HomePod，控制面走加密的类 RTSP 会话。低延迟要用实时流（stream type 96，UDP），不能用缓冲流（type 103，TCP，延迟为秒级）。

### 要实现的模块

| 模块 | 内容 | 难度 |
| --- | --- | --- |
| 设备发现 | mDNS 找到 HomePod，解析它声明的能力 | 低 |
| 配对与加密 | transient pair-setup（SRP 握手）、pair-verify、密钥派生、加密控制通道 | 高 |
| 会话控制 | 类 RTSP 指令，两段式 SETUP 协商音频流 | 高 |
| 时钟同步 | 与 HomePod 对时，定期发同步包 | 中 |
| 音频采集 | WASAPI loopback，重采样 | 低 |
| 编码与发送 | ALAC 或 PCM，ChaCha20-Poly1305 逐包加密，RTP 发送，响应重传请求 | 中 |
| 时钟漂移补偿 | 电脑与音箱时钟速率不同，长时间播放要修正 | 中 |
| 界面 | 托盘、设备选择、延迟调节 | 低 |

### 可调参数

| 参数 | 作用 | 调低的代价 |
| --- | --- | --- |
| 延迟窗口 | HomePod 收到后等多久再播，影响最大 | 丢包来不及重传，出现爆音 |
| 采集缓冲 | WASAPI 每次取多少音频 | CPU 占用升高，容易欠载 |
| 编码方式 | ALAC 压缩或 PCM 直传 | PCM 省编码时间但占带宽 |
| 线程优先级 | 发送线程是否抢占（MMCSS Pro Audio） | 设太高会影响游戏帧率 |
| 同步包间隔 | 多久对一次时钟 | 影响长时间播放的漂移 |

## 开发阶段计划

本节的四个阶段已细化为 [docs/architecture.md](architecture.md) 第 8 节的 M0–M5，以那里为准。下表保留作为最初的估计。

合计预计两到四周，时间主要花在真机测试的往返上。这是 Claude 的估计，第 2 阶段可能更长。尚未开工。

| 阶段 | 目标 | 预计 | 说明 |
| --- | --- | --- | --- |
| 1 | 发现设备，完成配对握手 | 1–3 天 | 几百行代码，用来验证这台 mini 在 27.2.1 上是否允许第三方配对。走不通则后续不必投入 |
| 2 | 会话建立，HomePod 第一次出声 | 3–7 天 | 最难，需要抓包反复试 |
| 3 | 连续播放不断音，处理丢包和漂移 | 约 1 周 | |
| 4 | 压低延迟，做托盘界面 | 几天 | 目标是稳定贴近 100 毫秒 |

## 关键事实与约束

自研不会比现有开源项目延迟更低，下限卡在 HomePod 接收端，大约 100 毫秒。

### 延迟

- 软件路线的现实范围是 100–250 毫秒。100 毫秒这个下限来自 simonaircast 作者的实测，其余数字是各项目自报，均未经我们验证。
- 100–150 毫秒对视频、RPG、策略和多数单机游戏够用。FPS 听声辨位、音游、格斗需要 50 毫秒以内，软件路线达不到。
- 游戏级低延迟只有硬件路线：电脑 HDMI 接电视，经 eARC 和 Apple TV 4K 输出到 HomePod。
- 用户还没有说明主要玩哪类游戏。

### 协议与兼容性

- AirPlay 2 没有官方文档，全部来自逆向。第一版几乎肯定连不上，需要对着真机抓包迭代。
- Claude 写协议细节依据的是已有知识，某个字段或步骤顺序不对，HomePod 会直接断开且不给原因。
- HomePod 系统升级后可能失效。TuneBlade 在 HomePod 软件 27 上已不能用；AirStereo 没声可能是同一原因，未证实。
- 第三方配对可能要求在"家庭"App 里把扬声器访问权限设为"同一网络上的任何人"。这条是凭记忆说的，第 1 阶段验证。

### 网络

- HomePod 需要向电脑回传时钟和重传请求（UDP）。Windows 防火墙拦截会造成"连上但没声"。
- Windows 网络类型设为"专用"，电脑与 HomePod 在同一网段，路由器不能隔离 mDNS。
- 电脑尽量插网线，延迟可以压得更低更稳。

### 协作方式

- Claude 听不到 HomePod，"有没有爆音"靠用户反馈，或靠麦克风录音测量。
- Claude 需要用户把本地项目文件夹连接过来，才能读写代码。
- 参考的开源项目多为无签名的小众程序，运行别人的成品前先审源码。

## 参考资料

延迟和状态都是各项目页面自述，2026-11-24 查阅，没有实测。

### 同类开源项目

| 项目 | 协议与语言 | 自报延迟 | 对本项目的用处 |
| --- | --- | --- | --- |
| [simonaircast](https://github.com/SimonRen/simonaircast) | MIT，Rust | 约 125 毫秒，默认延迟 100 毫秒 | 结构最接近我们的目标：发送和采集分成两个 crate，自带用麦克风测真实延迟的 latency-test。入站 UDP 用 50610–50611。只有 5 次提交，多项功能标着待实测 |
| [airplay-fox](https://github.com/priteshkedar789/airplay-fox) | MIT，C# / .NET 8 | 0–4 秒可调，作者在 mini 上稳定用 250 毫秒 | 唯一明确在 HomePod mini 上测过的项目，用未压缩 PCM。只测过 Windows 10 |
| [StreamToSpeaker](https://github.com/Mihonarium/StreamToSpeaker) | 源码 MPL-2.0，Rust | HomePod 实时档默认 200 毫秒（[PR #98](https://github.com/Mihonarium/StreamToSpeaker/pull/98)） | 完成度最高，虚拟声卡形式，驱动经微软认证。PR #98 记录了 HomePod 实时档的做法 |
| [AirSend](https://github.com/Pabldi08/AirSend) | GPL-2.0，Rust + Tauri | 500 毫秒到 3 秒 | 列出了走通的组合：ALAC、ChaCha20-Poly1305、transient pair-setup 加 pair-verify。只在二代 HomePod 上测过。GPL 代码不能直接拷贝进本项目（本项目为 MIT） |

### 协议资料（尚未打开细读）

- [airplay2-rs 的 AIRPLAY_2_SPEC.md](https://github.com/lmcgartland/airplay2-rs/blob/master/AIRPLAY_2_SPEC.md)：非官方的 AirPlay 2 发送端协议说明。
- [pyatv 文档](https://postlund.github.io/pyatv/documentation/supported_features)：Python 实现，只支持旧式 RAOP 配对，可对照基础流程。

### 已排除的方案

- [WinAirCast](https://sspai.com/post/113002)：收费（2.99 美元买断），宣称低至 45 毫秒但没有说明测量方法。
- pyatv + ffmpeg 管道：缓冲模式，延迟约 2 秒（凭经验，未实测），不满足低延迟。

## 待确认事项与下一步

M0 已完成（2026-11-24）：Rust 工具链装好，`cargo test` 通过；simonaircast v0.2.1 在这台 mini（系统 27.2.1）上配对成功并出声，记录见 [docs/protocol-notes.md](protocol-notes.md)。M1 也已完成（同日）：自己写的代码完成了发现、transient 配对和加密的 GET /info。M2 也已完成：M2a 建立会话，M2b 让 HomePod 播出了我们自己送去的 440Hz 提示音，平稳无杂音。M2′（采集系统声音）和 M3（把采集接到发送上）于 2026-11-25 第一次在真机上跑通：`play`、`capture`、`stream` 都正常，系统声音能连续推到音箱。同一次运行暴露了一个让延迟多出约 1 秒的缺陷（开播前采集到的声音积压在缓冲里），当晚修复并复测通过；`--delay-ms 100` 跑过 30 分钟，没有重传请求，听感几乎没有延迟；但日志里有一次约 5 秒的整体停顿，原因还不清楚。接下来是弄清这次停顿，以及继续压延迟（M4）。

### 用户要做的准备

- [x] 在 GitHub 创建私有仓库 `cool-loopcast`
- [x] 克隆到本地（`D:\Github\cool-loopcast`）
- [x] 添加 Rust 的 `.gitignore`
- [x] 在新对话里把该文件夹连接给 Claude
- [x] 安装 Rust 工具链（rustup）和 Visual Studio 的 C++ 生成工具
- [ ] 安装 Wireshark，准备一个麦克风
- [ ] 在"家庭"App 里查看 HomePod 的扬声器访问权限设置，记下当前值

### 需要用户回答的问题

- [ ] 主要玩哪类游戏？决定 100–150 毫秒够不够用
- [x] HomePod mini 是单只还是立体声组？单只
- [ ] 电脑是插网线还是 Wi-Fi？
- [ ] 有没有编程基础，熟悉哪种语言？
- [x] 是否同意用 Rust？同意
- [ ] 卡住时是否参考公开的协议文档和 MIT 项目源码？

自研期间如果需要临时能用的方案，Windows 11 上建议先装 StreamToSpeaker，默认延迟约 200–250 毫秒（后半是估算）。

## 构建与运行

装好 Rust 工具链后，在仓库根目录执行：

```
cargo test --workspace
cargo run -p loopcast
cargo run -p loopcast -- features 0x4A7FCA00,0x3C356BD0
```

第一条跑单元测试，第二条列出子命令和各自计划的里程碑，第三条解读 mDNS TXT 里的 features 值。

M1 起可以对着真机运行：

```
cargo run -p loopcast -- discover
cargo run -p loopcast -- pair --to 卧室 --wire-log
cargo run -p loopcast -- session --to 卧室 --wire-log
cargo run -p loopcast -- tone --to 卧室
cargo run -p loopcast -- play --to 卧室 --file 某个文件.wav
cargo run -p loopcast -- capture
cargo run -p loopcast -- stream --to 卧室
cargo run -p loopcast -- run --to 卧室
```

`discover` 列出局域网里的 AirPlay 设备；`pair` 做 transient 配对并读取音箱的 /info；`session` 建立一次播放会话但不发声音，保持 15 秒后结束；`tone` 让音箱播放 5 秒 440Hz 的提示音；`play` 把一个 WAV 文件播放到音箱；`capture` 把电脑正在播放的声音录 5 秒存成 `capture.wav`（不连接音箱）；`stream` 把电脑正在播放的声音实时推送到音箱，单独按回车停止（运行中不要往窗口里粘贴别的命令）；它每秒打印一行状态，其中"缓冲"应当停在目标值附近，"漂移修正"应当是几十 ppm 以内的小数。连接音箱的命令都会打断它正在播放的内容。

`run` 是日常使用的命令：一直推送，默认播放延迟 100 毫秒；连接断了自动重连，系统的默认输出设备换了自动跟过去；平时只在有事发生时打印，另外每十分钟报一次平安。单独按回车退出。如果音箱自己结束了会话（多半是手机等别的设备开始往它播放），`run` 不会抢回来，而是停下等你按回车再连。出声、被接管、换设备这三项已在真机上验证（2026-11-27）；断线重连还没有测到。

托盘程序 `loopcast-tray` 和 `run` 是同一个引擎、同样的参数，只是没有命令行窗口，常驻在任务栏右下角的通知区域：

```
cargo run --bin loopcast-tray
```

不需要告诉它音箱叫什么：启动时它扫描局域网，把找到的 AirPlay 设备列在菜单里，点哪台就推到哪台，选择会记住（存在 `%LOCALAPPDATA%\loopcast\device.txt`）。第一次运行时如果恰好只有一台可用的，就直接用它。不支持免密码配对的设备会列出来但点不了。想强行指定可以加 `--to 名称或IP`。`run` 也一样：不给 `--to` 时先扫描，恰好只有一台可用的就用它，否则列出名称让你指定。

图标是一个圆点：绿色在推送，黄色在连接、重试或扫描，灰色停着。点它出菜单：音箱列表、重新扫描、暂停（把音箱让出来）/继续、开机自启、打开日志、退出。图标、暂停/继续、打开日志、退出已在真机上验证（2026-11-27）；扫描和选择音箱是之后加的，尚未验证。日志在 `%LOCALAPPDATA%\loopcast\loopcast.log`。开机自启登记的是当时运行的那个程序文件的路径和参数，所以正式使用时先 `cargo build --release`，从 `target\release\loopcast-tray.exe` 启动，再在菜单里开启自启。托盘这部分如果编译不过，命令行程序可以单独编译：`cargo run --no-default-features --features wasapi -- run --to 卧室`。

`run` 还会同步音量（2026-11-27 在真机上验证）：连上时把 Windows 的音量滑块对齐到音箱当前的音量，之后调 Windows 的音量就是调音箱。注意它会改动 Windows 的音量滑块；不想要可以加 `--no-volume-sync`。

`capture` 和 `stream` 要调用 Windows 的音频接口。这部分已在真机上跑通（2026-11-25）；如果哪天在别的机器上编译不过，可以先关掉这个特性，其余命令照常可用：

```
cargo run -p loopcast --no-default-features -- play --to 卧室 --file 某个文件.wav
```

`--wire-log` 会把每条请求和响应的明文打印出来，调试时把它贴给 Claude。

`session` 第一次运行时 Windows 防火墙可能弹窗，要允许 loopcast 在专用网络上通信：音箱需要向电脑的 UDP 50610、50611 端口回传对时和重传请求。

## 新对话的开场提示

在新对话里连接本仓库文件夹后，把下面这段话作为第一条消息发出即可接上进度。发之前把括号里的内容换成实际情况。

```
我在做一个叫 cool-loopcast 的项目：从零自研一个 Windows 11 程序，把系统声音通过 AirPlay 2 实时流低延迟推送到我的 HomePod mini（第一代，系统 27.2.1）。背景、已做的决定和参考资料在仓库的 README.md 里，架构和里程碑在 docs/architecture.md 里，本地路径是 D:\Github\cool-loopcast，请先读这两个文件。

当前进度：（做到了哪个里程碑，M0–M5）。开发环境（已装好 Rust、Git、Wireshark / 还缺什么）。

补充信息：我主要玩（游戏类型）；HomePod mini 是单只；电脑用（网线 / Wi-Fi）；我的编程基础是（情况）。

请从当前里程碑继续。README 和 architecture.md 里标注"未验证"或"凭记忆"的内容，用到时请先核对。
```
