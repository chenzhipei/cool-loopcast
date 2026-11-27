//! loopcast 命令行入口。
//!
//! 子命令按里程碑逐个实现；还没实现的会说明计划在哪个里程碑完成。
//! 参数很少，暂时手写解析，不引入命令行库。

use std::process::ExitCode;
use std::time::{Duration, Instant};

use loopcast::{CommandResult, daily, option, playback, resolve, wire_log};
use loopcast_airplay::control::Connection;
use loopcast_airplay::discovery::{self, Device};
use loopcast_airplay::pairing;
use loopcast_airplay::proto::bplist::{self, Value};
use loopcast_airplay::proto::features::Features;
use loopcast_airplay::proto::rtsp::{Protocol, Request};
use loopcast_airplay::session::{Session, SessionOptions};

/// 子命令、说明、状态。
const COMMANDS: &[(&str, &str, &str)] = &[
    ("discover", "列出局域网里的 AirPlay 设备", "已有"),
    (
        "pair --to <名称或IP>",
        "transient 配对并打印设备的 /info",
        "已有",
    ),
    (
        "session --to <名称或IP>",
        "建立播放会话但不发声音，保持一会儿再结束",
        "已有",
    ),
    ("features <值>", "解读 mDNS TXT 里的 features 值", "已有"),
    (
        "tone --to <名称或IP>",
        "让音箱播放几秒 440Hz 的提示音",
        "已有",
    ),
    (
        "play --to <名称或IP> --file <文件.wav>",
        "把一个 WAV 文件播放到音箱",
        "已有",
    ),
    (
        "capture",
        "把电脑正在播放的声音录成 WAV（不连接音箱）",
        "已有",
    ),
    (
        "stream --to <名称或IP>",
        "把电脑正在播放的声音实时推送到音箱，每两秒打印状态（调试用）",
        "已有",
    ),
    (
        "run [--to <名称或IP>]",
        "日常使用：一直推送，断线自动重连，跟随默认输出设备，同步音量；不给 --to 时自动找局域网里唯一可用的音箱",
        "已有",
    ),
    ("latency-test", "用麦克风实测延迟", "M4"),
];

const OPTIONS: &str = "\
选项：
  discover --timeout <秒>   浏览多久，默认 3
  session --seconds <秒>    会话保持多久，默认 15
  tone --seconds <秒>       提示音响多久，默认 5
  capture --seconds <秒>    录多久，默认 5
  capture --out <文件>      存到哪里，默认 capture.wav
  stream --seconds <秒>     推送多久后自动停止；不给就一直推到按回车
  stream --buffer-ms <毫秒> 采集与发送之间的缓冲水位，默认 40
  run --buffer-ms <毫秒>    同上，默认 40
  --delay-ms <毫秒>         tone、play、stream、run 可用：播放延迟（每一包发出后多久播放），
                            run 默认 100，其余默认 250
  --wire-log                连接音箱的命令都可用：把每条请求和响应的明文打印到标准错误";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or_default();

    let result = match args.first().map(String::as_str) {
        None | Some("help" | "--help" | "-h") => {
            print_usage();
            return ExitCode::SUCCESS;
        }
        Some("features") => return features(rest.first().map(String::as_str)),
        Some("discover") => discover(rest),
        Some("pair") => pair(rest),
        Some("session") => session(rest),
        Some("tone") => playback::tone(rest),
        Some("play") => playback::play(rest),
        Some("capture") => playback::capture(rest),
        Some("stream") => playback::stream(rest),
        Some("run") => daily::run(rest),
        Some(name) => {
            match planned_milestone(name) {
                Some(milestone) => eprintln!("`{name}` 尚未实现，计划在 {milestone} 完成。"),
                None => {
                    eprintln!("未知的子命令 `{name}`。\n");
                    print_usage();
                }
            }
            return ExitCode::from(2);
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("失败：{error}");
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    println!("loopcast {}", env!("CARGO_PKG_VERSION"));
    println!("{}\n", env!("CARGO_PKG_DESCRIPTION"));
    println!("用法：loopcast <子命令>\n");
    for (name, about, status) in COMMANDS {
        println!("  {name}\n      {about}（{status}）");
    }
    println!("\n{OPTIONS}");
}

fn planned_milestone(name: &str) -> Option<&'static str> {
    COMMANDS
        .iter()
        .find(|(command, _, _)| command.split(' ').next() == Some(name))
        .map(|(_, _, status)| *status)
}

fn discover(args: &[String]) -> CommandResult {
    let seconds = match option(args, "--timeout") {
        Some(text) => text
            .parse::<u64>()
            .map_err(|_| format!("--timeout 需要一个整数秒数，收到的是 `{text}`"))?,
        None => 3,
    };
    let devices = discovery::discover(Duration::from_secs(seconds))?;
    if devices.is_empty() {
        println!("没有找到 AirPlay 设备。");
        println!(
            "请确认电脑和音箱在同一个网段，Windows 的网络类型是\"专用\"，路由器没有隔离 mDNS。"
        );
        return Ok(());
    }
    for device in &devices {
        print_device(device);
    }
    Ok(())
}

fn print_device(device: &Device) {
    println!("{}  [{}]", device.name, device.model);
    let address = device
        .address()
        .map_or_else(|| "（没有地址）".to_string(), |ip| ip.to_string());
    println!(
        "    地址 {address}:{}  系统 {}",
        device.port, device.os_version
    );
    match device.features {
        Some(features) => {
            let labels: Vec<&str> = [
                (Features::TRANSIENT_PAIRING, "transient 配对"),
                (Features::HOMEKIT_PAIRING, "HomeKit 配对"),
                (Features::BUFFERED_AUDIO, "缓冲流"),
                (Features::PTP, "PTP"),
            ]
            .into_iter()
            .filter(|(bit, _)| features.bit(*bit))
            .map(|(_, label)| label)
            .collect();
            println!("    features {:#018x}  {}", features.0, labels.join("、"));
            if !device.supports_transient_pairing() {
                println!("    注意：没有声明 transient 配对，`pair` 很可能失败。");
            }
        }
        None => println!("    features 无法解析：{:?}", device.features_text),
    }
}

fn pair(args: &[String]) -> CommandResult {
    let target = option(args, "--to").ok_or("用法：loopcast pair --to <名称或IP> [--wire-log]")?;
    let address = resolve(target)?;

    println!("连接 {address} …");
    let mut connection = Connection::connect(address)?;
    if let Some(log) = wire_log(args) {
        connection.set_wire_log(log);
    }

    pairing::pair_transient(&mut connection)?;
    println!("配对成功（transient），控制通道已加密。");

    let response = connection.request_ok(Request::new("GET", "/info", Protocol::Rtsp10))?;
    let info = bplist::parse(&response.body)?;
    println!("加密的 GET /info 成功，音箱自述：");
    for (label, key) in [
        ("名称", "name"),
        ("型号", "model"),
        ("系统 build", "osBuildVersion"),
        ("AirTunes 版本", "sourceVersion"),
        ("设备标识", "deviceID"),
    ] {
        let text = info.get(key).and_then(Value::as_str).unwrap_or("（无）");
        println!("    {label}：{text}");
    }
    if let Some(volume) = info.get("initialVolume").and_then(Value::as_f64) {
        println!("    当前音量：{volume:.1} dB（0 最大，-30 最小）");
    }
    if let Value::Dict(entries) = &info {
        println!(
            "    /info 共 {} 个字段；加 --wire-log 可以看到全部。",
            entries.len()
        );
    }
    Ok(())
}

/// 建立会话、开播（不发音频）、保持一段时间、结束。用来单独验证会话建立这一段。
fn session(args: &[String]) -> CommandResult {
    let target = option(args, "--to")
        .ok_or("用法：loopcast session --to <名称或IP> [--seconds 15] [--wire-log]")?;
    let seconds = match option(args, "--seconds") {
        Some(text) => text
            .parse::<u64>()
            .map_err(|_| format!("--seconds 需要一个整数秒数，收到的是 `{text}`"))?,
        None => 15,
    };
    let address = resolve(target)?;

    println!("注意：这会接管音箱，打断它正在播放的内容。");
    let options = SessionOptions {
        wire_log: wire_log(args),
        ..SessionOptions::default()
    };
    let mut step = 0;
    let mut session = Session::connect(address, options, |message| {
        step += 1;
        println!("[{step}] {message}");
    })?;

    // 还没有音频，序号和时间戳随便给一个起点。
    session.record(0, 0)?;
    println!("[{}] RECORD 和 FLUSH 成功，会话已开播（无音频）", step + 1);
    println!("保持 {seconds} 秒，每 2 秒发一次保活：");

    let started = Instant::now();
    let hold = Duration::from_secs(seconds);
    let mut control_packets = 0;
    while started.elapsed() < hold {
        std::thread::sleep(Duration::from_secs(2).min(hold.saturating_sub(started.elapsed())));
        session.feedback()?;
        control_packets += session.drain_control();
        let since = session.timing().since_last_request().map_or_else(
            || "从未".to_string(),
            |age| format!("{} 毫秒前", age.as_millis()),
        );
        println!(
            "    {:>3} 秒：保活成功；对时应答累计 {} 次（上一次 {since}）；事件 {} 条；控制端口收到 {control_packets} 个包",
            started.elapsed().as_secs(),
            session.timing().answered(),
            session.events().received(),
        );
        if session.events().closed_by_receiver() {
            println!("音箱关闭了事件通道：会话被它结束了（可能有别的设备开始播放）。");
            break;
        }
    }

    let answered = session.timing().answered();
    session.teardown()?;
    println!("TEARDOWN 成功，会话已结束。");
    if answered == 0 {
        println!("警告：整个过程中没有应答过对时请求，这不正常，请把完整输出贴给 Claude。");
    } else {
        println!("M2a 通过：会话建立、对时、保活、结束都正常。");
    }
    Ok(())
}

fn features(value: Option<&str>) -> ExitCode {
    let Some(value) = value else {
        eprintln!("用法：loopcast features 0x4A7FCA00,0x3C356BD0");
        return ExitCode::from(2);
    };
    let Some(features) = Features::parse(value) else {
        eprintln!("看不懂 `{value}`，应形如 0x4A7FCA00,0x3C356BD0。");
        return ExitCode::from(2);
    };

    println!("features = {:#018x}", features.0);
    let bits = [
        (Features::AUDIO, "音频"),
        (Features::BUFFERED_AUDIO, "缓冲流"),
        (Features::PTP, "PTP 对时"),
        (Features::SYSTEM_PAIRING, "系统配对"),
        (Features::HOMEKIT_PAIRING, "HomeKit 配对与访问控制"),
        (Features::TRANSIENT_PAIRING, "transient 配对"),
    ];
    for (bit, label) in bits {
        let mark = if features.bit(bit) { "有" } else { "无" };
        println!("  位 {bit:>2}  {mark}  {label}");
    }
    let verdict = if features.supports_transient_pairing() {
        "可以"
    } else {
        "不可以"
    };
    println!("结论：{verdict}走 transient 配对。");
    ExitCode::SUCCESS
}
