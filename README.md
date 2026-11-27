# cool-loopcast

把 Windows 电脑正在播放的声音，实时推送到 HomePod 上播放。

Windows 没有自带的隔空播放（AirPlay）发送功能。cool-loopcast 是一个常驻在任务栏通知区域的小程序：它采集系统的声音，用 AirPlay 2 的实时音频流发给局域网里的 HomePod，延迟低到可以看视频。

> **现状：早期版本，只在作者自己的一套设备上验证过。**
> 验证环境是一只 HomePod mini（系统 27.2.1）和一台 Windows 11 电脑，同一个局域网。
> 其他型号的 HomePod、其他系统版本、Apple TV、支持 AirPlay 的电视和音箱，都**没有试过**，可能能用，也可能不能。
> 试过之后欢迎在 Issues 里告诉我们结果，不管成功还是失败。

## 它能做什么

- 把电脑上所有程序的声音（浏览器、播放器、游戏……）推送到一只 HomePod。
- 自动找到局域网里的 AirPlay 设备，在菜单里点一下就连上，下次启动记得上次的选择。
- 调 Windows 的音量（包括键盘上的音量键和静音）就是调 HomePod 的音量。
- 换了 Windows 的默认输出设备，会自己跟过去。网络断了、音箱重启了，会自己重连（重连的代码写了，但还没有在真实断网下测过）。
- 手机等别的设备开始往这只 HomePod 播放时，它会让出来，不去抢；你点"继续"它才重新连接。

## 它不能做什么

- 不支持立体声组和多房间同时播放，一次只能推送到一台设备。
- 不是零延迟。从电脑发声到 HomePod 出声估计在 0.15 到 0.25 秒之间（这是按各环节估算的，没有用仪器测过）。看视频、听音乐、玩不拼反应的游戏没有问题；需要听声辨位、对节拍的游戏不合适。
- 只有 Windows 版。

## 下载和使用

1. 到 [Releases](https://github.com/chenzhipei/cool-loopcast/releases) 下载最新的安装包 `loopcast-…-setup.exe`。
2. 运行安装包。它只给当前用户安装，不需要管理员权限；安装时可以勾选"登录 Windows 后自动启动"。装完会出现在开始菜单里，名字是 cool-loopcast。
   - 程序没有数字签名，Windows 可能提示"已保护你的电脑"。点"更多信息"，再点"仍要运行"。
   - 如果 Windows 防火墙弹窗，请允许它在专用网络上通信。HomePod 需要往电脑回传对时和重传请求（UDP 50610、50611 端口），被拦住就连不上。
3. 启动后，任务栏右下角会出现一个圆形图标，上面是一个白点和一道声波（可能收在"^"里）。它先扫描局域网几秒钟：
   - 只找到一台可用的设备时，直接连上并开始推送。
   - 找到多台时，点图标，在菜单最上面选一台。
4. 之后电脑的声音就会从 HomePod 出来。

图标的颜色：绿色表示正在推送，黄色表示正在扫描、连接或重试，灰色表示停着。

卸载：在 Windows 的"设置 → 应用 → 安装的应用"里找到 cool-loopcast 卸载。日志和记住的音箱选择留在 `%LOCALAPPDATA%\loopcast` 里，不需要的话手动删掉这个文件夹。

点图标出来的菜单：

| 菜单项 | 作用 |
| --- | --- |
| 设备列表 | 点哪台就推送到哪台。前面带 ✓ 的是当前选中的；标着"不支持免密码配对"的选不了 |
| 重新扫描 | 再找一遍局域网里的设备 |
| 暂停 / 继续 | 暂停会把 HomePod 让出来；被别的设备占用之后，也是点"继续"重新连接 |
| 开机自启 | 登录 Windows 后自动启动。安装时勾选过就已经是开启的，这里可以随时开关 |
| 打开日志 | 出问题时看这里，也请把它附在 Issue 里 |
| 退出 | 让出 HomePod 并退出 |

### 使用前需要知道的几件事

- **电脑自己的扬声器也会响。** 程序采集的是"默认输出设备"上的声音，并不会让那个设备静音。如果只想让 HomePod 出声，可以装一个虚拟声卡（比如 VB-Audio Virtual Cable），把它设成 Windows 的默认输出。作者自己就是这么用的。
- **它会改动 Windows 的音量滑块。** 连上时，程序把 Windows 的音量对齐到 HomePod 当前的音量，这样连接的瞬间响度不会突变；之后你调 Windows 音量，HomePod 跟着变。不想要这个行为，可以在启动时加参数 `--no-volume-sync`。
- **HomePod 要允许免密码的隔空播放。** 如果在"家庭"App 里把扬声器的访问权限设成了需要密码，或者限制得比较严，可能连不上。作者没有改过这项设置，默认状态下可以连接；其他设置没有试过。
- **电脑和 HomePod 要在同一个局域网**，并且路由器没有开"AP 隔离"之类阻止设备互相访问的功能。电脑用网线连接路由器会更稳。

### 可选的启动参数

在快捷方式的"目标"后面加，或者从命令行启动时带上：

| 参数 | 含义 |
| --- | --- |
| `--to <名称或IP>` | 不扫描，直接推送到指定的设备 |
| `--delay-ms <毫秒>` | 播放延迟，默认 100。网络不好、声音断续时调大（比如 250） |
| `--buffer-ms <毫秒>` | 电脑这边的缓冲，默认 40。出现"缓冲读空"时调大 |
| `--no-volume-sync` | 不同步音量 |
| `--wire-log` | 把和音箱之间每条控制消息的明文写进日志，排查问题用 |

## 命令行版本

还有一个带命令行窗口的版本 `loopcast`，主要给开发和排查问题用。为了不让人弄混，安装包里不带它，需要的话从源码编译（见下一节），然后：

```
cargo run -- discover            列出局域网里的 AirPlay 设备
cargo run -- run                 和托盘程序做同样的事，状态打印在窗口里
cargo run -- stream --to 卧室    推送，并且每两秒打印一行详细状态
cargo run -- tone --to 卧室      让音箱响 5 秒提示音，用来确认能不能连上
cargo run -- help                全部子命令和参数
```

## 已知的问题和没有验证过的地方

说在前面，免得你白花时间：

- **只在一只 HomePod mini（系统 27.2.1）上验证过。** 见本文开头。
- **断线重连的代码写了，但没有在真实断网的情况下测过。**
- **开机自启**：0.1.0 里把程序挪过位置之后自启会失效，0.1.2 改成每次启动都按当前位置重新登记，并改用安装包。改完之后还没有重新验证。
- 一次 30 分钟的连续运行里，出现过一次约 5 秒的整体停顿，之后自动恢复。原因没有查明，之后没有再出现。
- 延迟的数值是估算的，没有实测。
- 系统更新之后可能失效。AirPlay 没有公开的协议文档，这个程序是照着公开的逆向资料和同类开源项目写的，苹果改动协议时它就可能连不上。

遇到问题请到 [Issues](https://github.com/chenzhipei/cool-loopcast/issues) 反馈，并附上：设备型号和系统版本、Windows 版本、日志文件（托盘菜单里的"打开日志"，或者 `%LOCALAPPDATA%\loopcast\loopcast.log`）。日志里有设备名称和局域网地址，介意的话请先遮掉。

## 从源码编译

需要 [Rust](https://rustup.rs/)（较新的稳定版）和 Windows。

```
git clone https://github.com/chenzhipei/cool-loopcast.git
cd cool-loopcast
cargo test --workspace
cargo build --release
```

编译出的程序在 `target\release\` 下：`loopcast-tray.exe`（托盘程序）和 `loopcast.exe`（命令行版本）。

## 它是怎么工作的

```
系统声音 ──采集──▶ 重采样到 44.1kHz ──▶ 缓冲 ──▶ 打包、加密 ──UDP──▶ HomePod
（WASAPI 回环）     （并微调速率，抵消声卡                （每包 8 毫秒）
                     和电脑时钟的偏差）
```

- 用 WASAPI 回环采集默认输出设备上的声音。
- 和 HomePod 之间走 AirPlay 2 的实时音频流：免密码的 transient 配对，加密的控制通道，PCM 音频逐包加密后用 UDP 发送，HomePod 按我们给的时间戳播放。
- 协议层（配对流程、控制消息、音频包、对时）是自己写的，密码学运算用的是 RustCrypto 等成熟的库。

更多细节：

- [docs/architecture.md](docs/architecture.md)：结构、设计取舍、协议要点和出处。
- [docs/protocol-notes.md](docs/protocol-notes.md)：每次在真机上验证得到的结论和数据。
- [docs/development.md](docs/development.md)：开发过程中的交接记录。

## 致谢

这个程序能写出来，靠的是前人公开的工作：

- [simonaircast](https://github.com/SimonRen/simonaircast)：实现时的主要对照对象，开工前先用它确认了这条路走得通。
- [airplay2-rs 的协议说明](https://github.com/lmcgartland/airplay2-rs/blob/master/AIRPLAY_2_SPEC.md)、[StreamToSpeaker](https://github.com/Mihonarium/StreamToSpeaker)、[airplay-fox](https://github.com/priteshkedar789/airplay-fox)：协议细节和做法的来源。

具体哪一条来自哪里，见 `docs/architecture.md` 的"协议要点与出处"一节。

## 声明

本项目与 Apple 公司没有任何关系，也没有得到它的认可。AirPlay、HomePod 是 Apple Inc. 的商标。程序只和你自己局域网里的设备通信，不连接任何外部服务器。

## 许可

[MIT](LICENSE)
