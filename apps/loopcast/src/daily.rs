//! 日常使用的常驻推送：命令行的 `loopcast run` 和托盘程序 `loopcast-tray` 共用这里的引擎。
//!
//! 引擎（[`serve`]）不直接碰屏幕和键盘：指令从一个通道进来（[`Command`]），
//! 要说的话和状态变化交给调用方提供的 [`Observer`]。命令行把指令接到标准输入、
//! 把话打印出来；托盘程序把指令接到菜单、把话写进日志文件。
//!
//! 和 `stream` 的区别：`stream` 是调试用的，跑一次，每两秒打印一行状态，出错就退出。
//! `run` 一直运行：连接断了自己重连，系统的默认输出设备换了自己跟过去，
//! 平时只在有事发生时说话，另外每十分钟报一次平安。
//!
//! 音量：回环采到的声音不受系统音量影响，所以 `run` 自己把系统音量同步给音箱。
//! 连上时先把系统音量对齐到音箱当前的音量（响度不变），之后系统音量一变就告诉音箱。
//! 反过来做（连上时把音箱设成系统音量）可能让音箱突然变得很响，所以不那么做。
//!
//! 有一种情况不自动重连：音箱自己结束了会话。这多半是别的设备（比如手机）
//! 开始往它播放，自动抢回来会打断人家，所以停下来等用户发话。

use std::fmt::Display;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use loopcast_airplay::WireLog;
use loopcast_airplay::discovery;
use loopcast_airplay::proto::bplist::Value;
use loopcast_airplay::pump::Pump;
use loopcast_airplay::session::{Session, SessionOptions};
use loopcast_capture::SAMPLE_RATE;
use loopcast_capture::loopback::{Loopback, Volume};
use loopcast_capture::ring::{Monitor, ring};

use crate::playback::start_capture;
use crate::sources::LiveSource;
use crate::{CommandResult, flag, number, option, pick_device, resolve, wire_log};

/// 多久醒一次，检查各处的状态。
const WATCH_INTERVAL: Duration = Duration::from_millis(100);
/// 保活的间隔。
const FEEDBACK_INTERVAL: Duration = Duration::from_secs(2);
/// 一切正常时多久报一次平安。
const REPORT_INTERVAL: Duration = Duration::from_secs(600);
/// 一次睡眠多睡了这么久，就认为整个程序被冻住过。
const STALL_THRESHOLD: Duration = Duration::from_millis(500);
/// 一次连接撑过这么久，就算"连上过"，之后再断时重试的等待从头算起。
const STABLE_AFTER: Duration = Duration::from_secs(30);
/// 保活失败后等这么久，再看是不是音箱主动结束了会话。
const TAKEOVER_GRACE: Duration = Duration::from_millis(300);
/// 默认的播放延迟。100 毫秒在真机上连续跑过 30 分钟，没有出现重传请求。
const DEFAULT_DELAY_MS: u64 = 100;
const DEFAULT_BUFFER_MS: u64 = 40;
/// AirPlay 音量的范围：0 分贝最响，-30 最轻，-144 表示静音。
const QUIETEST_DB: f64 = -30.0;
const MUTED_DB: f64 = -144.0;

pub const USAGE: &str =
    "[--to <名称或IP>] [--delay-ms 100] [--buffer-ms 40] [--no-volume-sync] [--wire-log]";

#[derive(Clone)]
pub struct Settings {
    pub target: String,
    pub delay: Duration,
    pub buffer_ms: u64,
    pub volume_sync: bool,
    pub wire_log: Option<WireLog>,
}

impl Settings {
    /// 从命令行参数里读出设置；命令行程序和托盘程序用同一套参数。
    /// 推送到哪台音箱由调用方决定（`--to` 给的，或者扫描后选的）。
    pub fn from_args(target: String, args: &[String]) -> Result<Self, String> {
        Ok(Self {
            target,
            delay: Duration::from_millis(number(args, "--delay-ms", DEFAULT_DELAY_MS)?),
            buffer_ms: number(args, "--buffer-ms", DEFAULT_BUFFER_MS)?,
            volume_sync: !flag(args, "--no-volume-sync"),
            wire_log: wire_log(args),
        })
    }
}

/// 给引擎的指令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// 命令行里单独一个回车：推送时表示退出，停着的时候表示"现在就连"。
    Enter,
    /// 停止推送，把音箱让出来，等 [`Command::Resume`]。
    Pause,
    /// 从暂停、被接管或等待重试的状态里立刻重新连接。
    Resume,
    /// 退出。
    Quit,
}

/// 引擎当前在做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Streaming,
    /// 出了故障，正在等下一次重试。
    Retrying,
    /// 音箱被别的设备占用，停着等用户发话。
    TakenOver,
    Paused,
    Stopped,
}

impl Status {
    /// 一句给人看的话，比如用作托盘图标的提示文字。
    pub fn describe(self, target: &str) -> String {
        match self {
            Status::Connecting => format!("正在连接 {target}"),
            Status::Streaming => format!("正在推送到 {target}"),
            Status::Retrying => format!("连不上 {target}，稍后重试"),
            Status::TakenOver => format!("{target} 被别的设备占用，已停下"),
            Status::Paused => "已暂停".to_string(),
            Status::Stopped => "已停止".to_string(),
        }
    }
}

/// 引擎把要说的话和状态变化交给它。
pub trait Observer {
    fn log(&self, message: &str);
    fn status(&self, _status: Status) {}
}

/// 一次连接是怎么结束的。
#[derive(Debug, PartialEq, Eq)]
enum Ending {
    /// 用户要求退出。
    Quit,
    /// 用户要求暂停。
    Paused,
    /// 系统的默认输出设备换了，要重新打开采集。
    DeviceChanged,
    /// 音箱自己结束了会话。
    TakenOver,
    /// 其他原因：找不到音箱、网络断了、采集出错……
    Failed(String),
}

/// 命令行的输出：每句话前面带"已运行时间"。事件稀疏，没有时间就看不出先后和间隔。
struct Console {
    started: Instant,
}

impl Observer for Console {
    fn log(&self, message: &str) {
        println!("[{}] {message}", clock(self.started.elapsed()));
    }
}

/// 把时长写成 `时:分:秒`。
fn clock(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    format!(
        "{}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

/// 第 `failures` 次连续失败之后等多久再试。
fn backoff(failures: u32) -> Duration {
    Duration::from_secs(match failures {
        0 | 1 => 2,
        2 => 5,
        3 => 10,
        _ => 30,
    })
}

/// 系统音量对应的音箱音量：滑块的 0% 到 100% 线性对应 -30 到 0 分贝。
fn speaker_db(volume: Volume) -> f64 {
    if volume.muted || volume.scalar <= 0.0 {
        return MUTED_DB;
    }
    QUIETEST_DB * (1.0 - f64::from(volume.scalar.min(1.0)))
}

/// 反过来：音箱音量对应的系统音量滑块位置（0 到 1）。
fn system_scalar(db: f64) -> f32 {
    (1.0 - db / QUIETEST_DB).clamp(0.0, 1.0) as f32
}

/// 两次读到的系统音量是否算"变了"。滑块每格是 1% 或 2%，比这个阈值大得多。
fn volume_differs(a: Volume, b: Volume) -> bool {
    a.muted != b.muted || (a.scalar - b.scalar).abs() > 0.002
}

/// 把一行输入解释成指令；认不出来的（比如误粘贴的命令）返回 `None`。
fn parse_command(line: &str) -> Option<Command> {
    match line.trim() {
        "" => Some(Command::Enter),
        "q" | "Q" | "quit" | "exit" => Some(Command::Quit),
        _ => None,
    }
}

/// 起一个线程读标准输入，把指令送进通道。标准输入关闭后线程结束，通道随之断开。
fn listen_for_commands() -> Receiver<Command> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut line = String::new();
        loop {
            line.clear();
            match stdin.read_line(&mut line) {
                Ok(count) if count > 0 => {}
                _ => return,
            }
            match parse_command(&line) {
                Some(command) => {
                    if sender.send(command).is_err() {
                        return;
                    }
                }
                None => println!("（没看懂这行输入：单独按回车，或者输入 q 再回车。）"),
            }
        }
    });
    receiver
}

/// 命令行的 `run` 子命令：把系统的声音持续推送到音箱，直到用户退出。
pub fn run(args: &[String]) -> CommandResult {
    let target = match option(args, "--to") {
        Some(target) => target.to_string(),
        None => {
            println!("没有用 --to 指定音箱，先扫描局域网（3 秒）……");
            let devices = discovery::discover(Duration::from_secs(3))?;
            pick_device(&devices)?.name.clone()
        }
    };
    let settings = Settings::from_args(target, args)
        .map_err(|error| format!("{error}\n用法：loopcast run {USAGE}"))?;
    println!(
        "常驻运行：把电脑的声音推送到 `{}`，播放延迟 {} 毫秒。",
        settings.target,
        settings.delay.as_millis()
    );
    println!("连接断了会自动重连；系统的默认输出设备换了会自动跟过去。");
    if settings.volume_sync {
        println!(
            "音量：连上时把系统音量对齐到音箱当前的音量，之后调系统音量就是调音箱。不想要可以加 --no-volume-sync。"
        );
    }
    println!("单独按回车退出。");

    let commands = listen_for_commands();
    let console = Console {
        started: Instant::now(),
    };
    serve(&settings, &commands, &console);
    Ok(())
}

/// 引擎：一直推送，直到收到退出的指令。断了就重连，该停的时候停下等指令。
pub fn serve(settings: &Settings, commands: &Receiver<Command>, observer: &dyn Observer) {
    let mut failures = 0;
    loop {
        observer.status(Status::Connecting);
        let (ending, streamed) = attempt(settings, commands, observer);
        let carry_on = match ending {
            Ending::Quit => false,
            Ending::DeviceChanged => {
                observer.log("系统的默认输出设备换了，重新打开采集并重连。");
                failures = 0;
                true
            }
            Ending::Paused => {
                observer.status(Status::Paused);
                observer.log("已暂停，音箱已让出。");
                failures = 0;
                wait_for_resume(commands)
            }
            Ending::TakenOver => {
                observer.status(Status::TakenOver);
                observer.log("音箱结束了这次会话，多半是别的设备开始往它播放。不会自动抢回来。");
                observer.log("要重新连接：命令行里单独按回车，托盘里点“继续”。");
                failures = 0;
                wait_for_resume(commands)
            }
            Ending::Failed(reason) => {
                if streamed >= STABLE_AFTER {
                    failures = 0;
                }
                failures += 1;
                let wait = backoff(failures);
                observer.status(Status::Retrying);
                observer.log(&format!(
                    "{reason}。{} 秒后重试（连续第 {failures} 次）。",
                    wait.as_secs()
                ));
                wait_for_retry(commands, wait, observer)
            }
        };
        if !carry_on {
            break;
        }
    }
    observer.status(Status::Stopped);
    observer.log("已退出。");
}

/// 停着等用户发话。返回 `true` 表示重新连接，`false` 表示退出。
fn wait_for_resume(commands: &Receiver<Command>) -> bool {
    loop {
        match commands.recv() {
            Ok(Command::Enter | Command::Resume) => return true,
            Ok(Command::Pause) => {}
            // 没有人能再发指令了（标准输入已关闭）：停在这里没有意义。
            Ok(Command::Quit) | Err(_) => return false,
        }
    }
}

/// 等 `wait` 这么久再重试；期间用户可以要求立刻重试、暂停或退出。返回值同 [`wait_for_resume`]。
fn wait_for_retry(commands: &Receiver<Command>, wait: Duration, observer: &dyn Observer) -> bool {
    match commands.recv_timeout(wait) {
        Ok(Command::Enter | Command::Resume) | Err(RecvTimeoutError::Timeout) => true,
        Ok(Command::Quit) => false,
        Ok(Command::Pause) => {
            observer.status(Status::Paused);
            observer.log("已暂停。");
            wait_for_resume(commands)
        }
        // 没有标准输入时，老老实实等够时间。
        Err(RecvTimeoutError::Disconnected) => {
            std::thread::sleep(wait);
            true
        }
    }
}

/// 连一次、推一次，直到出事或用户退出。返回结束的原因，以及这次实际推送了多久。
fn attempt(
    settings: &Settings,
    commands: &Receiver<Command>,
    observer: &dyn Observer,
) -> (Ending, Duration) {
    let failed = |what: &str, error: &dyn Display| {
        (Ending::Failed(format!("{what}：{error}")), Duration::ZERO)
    };

    // 每次都重新按名称找：音箱的地址可能变。
    let address = match resolve(&settings.target) {
        Ok(address) => address,
        Err(error) => return failed("找不到音箱", &error),
    };

    let target_frames = (settings.buffer_ms * u64::from(SAMPLE_RATE) / 1000) as usize;
    let (writer, reader) = ring(SAMPLE_RATE as usize, target_frames);
    let monitor = writer.monitor();
    let loopback = match start_capture(writer, Some(target_frames)) {
        Ok((loopback, _)) => loopback,
        Err(error) => return failed("打开采集失败", &error),
    };

    let options = SessionOptions {
        wire_log: settings.wire_log.clone(),
        ..SessionOptions::default()
    };
    let mut session = match Session::connect(address, options, |_| {}) {
        Ok(session) => session,
        Err(error) => return failed("连接音箱失败", &error),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let source = LiveSource::new(reader, stop.clone());
    let pump = match session.play(Box::new(source), settings.delay) {
        Ok(pump) => pump,
        Err(error) => return failed("开播失败", &error),
    };
    observer.status(Status::Streaming);
    observer.log(&format!(
        "已连接 {address}，正在推送“{}”（{} Hz）的声音。",
        loopback.info().name,
        loopback.info().sample_rate
    ));

    // 音量：先让系统音量迁就音箱，再开始把系统音量的变化同步过去。
    let mut volume_sync = settings.volume_sync;
    if volume_sync {
        match session.info().get("initialVolume").and_then(Value::as_f64) {
            Some(db) => {
                let scalar = system_scalar(db);
                loopback.set_volume(scalar);
                observer.log(&format!(
                    "音箱当前音量 {db:.1} dB，系统音量对齐到 {:.0}%。",
                    scalar * 100.0
                ));
            }
            None => {
                volume_sync = false;
                observer.log("音箱没有报告当前音量，这次连接不同步音量。");
            }
        }
    }

    let streaming = Instant::now();
    let mut ending = supervise(
        &mut session,
        &pump,
        &loopback,
        &monitor,
        volume_sync,
        commands,
        observer,
    );
    let streamed = streaming.elapsed();

    stop.store(true, Ordering::Relaxed);
    drop(loopback);
    let stats = pump.stop();
    match &ending {
        // 我们主动结束：正常道别，把音箱让出来。
        Ending::Quit | Ending::Paused | Ending::DeviceChanged => {
            let _ = session.teardown();
        }
        // 连接已经坏了，或者是音箱先挂断的：道别多半送不到，丢掉会话即可。
        Ending::TakenOver | Ending::Failed(_) => drop(session),
    }
    match stats {
        Ok(stats) => observer.log(&format!(
            "这次连接推送了 {}：发出 {} 包，放弃 {} 包，重传请求 {} 次，断音 {} 次。",
            clock(streamed),
            stats.packets_sent,
            stats.skipped_packets,
            stats.retransmit_requests,
            monitor.underruns(),
        )),
        Err(error) => {
            // 发送线程是因为出错才停的：把它的原因补进去。
            if let Ending::Failed(reason) = &mut ending {
                *reason = format!("{reason}（{error}）");
            }
        }
    }
    (ending, streamed)
}

/// 守着一次正在进行的推送，直到它该结束。
fn supervise(
    session: &mut Session,
    pump: &Pump,
    loopback: &Loopback,
    monitor: &Monitor,
    volume_sync: bool,
    commands: &Receiver<Command>,
    observer: &dyn Observer,
) -> Ending {
    // 第一次读到的系统音量只当基线（那是刚对齐过的值），之后有变化才发给音箱。
    let mut volume_sent: Option<Volume> = None;
    let mut last_feedback = Instant::now();
    let mut last_report = Instant::now();
    let mut skipped_before = 0;
    let mut underruns_before = 0;
    loop {
        // 等指令的同时也就是在睡眠。
        let asleep = Instant::now();
        match commands.recv_timeout(WATCH_INTERVAL) {
            Ok(Command::Enter | Command::Quit) => return Ending::Quit,
            Ok(Command::Pause) => return Ending::Paused,
            Ok(Command::Resume) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(WATCH_INTERVAL),
        }
        let overslept = asleep.elapsed().saturating_sub(WATCH_INTERVAL);
        if overslept >= STALL_THRESHOLD {
            observer.log(&format!(
                "注意：主线程睡 0.1 秒却多睡了 {:.1} 秒，整个程序（或整台电脑）在这段时间里停住了。",
                overslept.as_secs_f64()
            ));
        }

        let stats = pump.stats();
        if stats.skipped_packets > skipped_before {
            let missed = stats.skipped_packets - skipped_before;
            observer.log(&format!(
                "注意：发送线程被卡住过，放弃了 {missed} 包（约 {:.1} 秒的声音）。",
                missed as f64 * 352.0 / f64::from(SAMPLE_RATE)
            ));
            skipped_before = stats.skipped_packets;
        }
        let underruns = monitor.underruns();
        if underruns > underruns_before {
            observer.log(&format!(
                "注意：缓冲读空了 {} 次，声音会断一下。",
                underruns - underruns_before
            ));
            underruns_before = underruns;
        }

        if let Some(error) = loopback.error() {
            return Ending::Failed(format!("采集中断：{error}"));
        }
        if loopback.device_changed() {
            return Ending::DeviceChanged;
        }
        if session.events().closed_by_receiver() {
            return Ending::TakenOver;
        }
        if pump.is_finished() {
            return Ending::Failed("发送线程停了".into());
        }

        if volume_sync && let Some(volume) = loopback.volume() {
            match volume_sent {
                Some(sent) if !volume_differs(sent, volume) => {}
                None => volume_sent = Some(volume),
                Some(_) => {
                    if let Err(error) = session.set_volume(speaker_db(volume)) {
                        return Ending::Failed(format!("设置音量失败：{error}"));
                    }
                    volume_sent = Some(volume);
                }
            }
        }

        if last_feedback.elapsed() >= FEEDBACK_INTERVAL {
            last_feedback = Instant::now();
            if let Err(error) = session.feedback() {
                // 音箱主动结束会话时，控制连接和事件通道几乎同时被关。
                // 给事件线程一点时间，免得把"被接管"误判成"网络断了"。
                std::thread::sleep(TAKEOVER_GRACE);
                return if session.events().closed_by_receiver() {
                    Ending::TakenOver
                } else {
                    Ending::Failed(format!("保活失败：{error}"))
                };
            }
        }

        if last_report.elapsed() >= REPORT_INTERVAL {
            last_report = Instant::now();
            observer.log(&format!(
                "一切正常：已发 {} 包，重传请求 {} 次，缓冲 {} 毫秒，断音 {} 次。",
                stats.packets_sent,
                stats.retransmit_requests,
                monitor.fill_frames() as u64 * 1000 / u64::from(SAMPLE_RATE),
                underruns,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_enter_and_q_are_commands_but_pasted_text_is_not() {
        assert_eq!(parse_command("\r\n"), Some(Command::Enter));
        assert_eq!(parse_command("\n"), Some(Command::Enter));
        assert_eq!(parse_command("q\r\n"), Some(Command::Quit));
        assert_eq!(parse_command("  quit \n"), Some(Command::Quit));
        assert_eq!(parse_command("cargo run -p loopcast -- run\r\n"), None);
    }

    #[test]
    fn system_volume_maps_onto_the_speaker_range_and_back() {
        let at = |scalar, muted| speaker_db(Volume { scalar, muted });
        assert_eq!(at(1.0, false), 0.0);
        assert!((at(0.5, false) - -15.0).abs() < 1e-6);
        assert_eq!(at(0.0, false), MUTED_DB);
        assert_eq!(at(0.8, true), MUTED_DB);

        // 音箱报告的 -19.5 dB 对应滑块的 35%，再换回去还是 -19.5。
        let scalar = system_scalar(-19.5);
        assert!((scalar - 0.35).abs() < 1e-6);
        assert!((at(scalar, false) - -19.5).abs() < 1e-4);
        assert_eq!(system_scalar(0.0), 1.0);
        assert_eq!(system_scalar(MUTED_DB), 0.0);
    }

    #[test]
    fn only_a_real_change_of_volume_counts() {
        let base = Volume {
            scalar: 0.35,
            muted: false,
        };
        assert!(!volume_differs(
            base,
            Volume {
                scalar: 0.3501,
                ..base
            }
        ));
        assert!(volume_differs(
            base,
            Volume {
                scalar: 0.36,
                ..base
            }
        ));
        assert!(volume_differs(
            base,
            Volume {
                muted: true,
                ..base
            }
        ));
    }

    #[test]
    fn waiting_obeys_resume_pause_and_quit() {
        struct Silent;
        impl Observer for Silent {
            fn log(&self, _: &str) {}
        }
        let long = Duration::from_secs(60);

        let (sender, commands) = mpsc::channel();
        sender.send(Command::Pause).unwrap();
        sender.send(Command::Resume).unwrap();
        assert!(wait_for_resume(&commands), "暂停被忽略，继续才算数");

        sender.send(Command::Quit).unwrap();
        assert!(!wait_for_resume(&commands));

        // 等重试的时候：暂停之后要一直等到"继续"，不会因为时间到了就自己重连。
        sender.send(Command::Pause).unwrap();
        sender.send(Command::Enter).unwrap();
        assert!(wait_for_retry(&commands, long, &Silent));

        sender.send(Command::Quit).unwrap();
        assert!(!wait_for_retry(&commands, long, &Silent));

        // 时间到了就重试。
        assert!(wait_for_retry(
            &commands,
            Duration::from_millis(10),
            &Silent
        ));

        // 发指令的一方没了：停着等的就退出。
        drop(sender);
        assert!(!wait_for_resume(&commands));
    }

    #[test]
    fn settings_come_from_the_same_arguments_everywhere() {
        let args = |text: &str| -> Vec<String> { text.split(' ').map(String::from).collect() };
        let settings =
            Settings::from_args("卧室".into(), &args("--delay-ms 60 --no-volume-sync")).unwrap();
        assert_eq!(settings.target, "卧室");
        assert_eq!(settings.delay, Duration::from_millis(60));
        assert_eq!(settings.buffer_ms, DEFAULT_BUFFER_MS);
        assert!(!settings.volume_sync);

        let defaults = Settings::from_args("卧室".into(), &[]).unwrap();
        assert_eq!(defaults.delay, Duration::from_millis(DEFAULT_DELAY_MS));
        assert!(defaults.volume_sync);

        assert!(Settings::from_args("卧室".into(), &args("--delay-ms 很快")).is_err());
    }

    #[test]
    fn retries_start_quickly_and_settle_at_half_a_minute() {
        let waits: Vec<u64> = (1..=6).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(waits, [2, 5, 10, 30, 30, 30]);
    }

    #[test]
    fn elapsed_time_reads_as_a_clock() {
        assert_eq!(clock(Duration::from_secs(5)), "0:00:05");
        assert_eq!(clock(Duration::from_secs(3_725)), "1:02:05");
        assert_eq!(clock(Duration::from_secs(100 * 3600 + 59)), "100:00:59");
    }

    /// 没有采集设备（或者找不到音箱）时，一次尝试应当干净地以"失败"收场，而不是崩溃。
    #[test]
    fn an_attempt_that_cannot_start_reports_why() {
        let settings = Settings {
            // 本机的 7000 端口上没有音箱：要么采集打不开，要么连接被拒绝。
            target: "127.0.0.1".into(),
            delay: Duration::from_millis(100),
            buffer_ms: 40,
            volume_sync: true,
            wire_log: None,
        };
        let (_sender, commands) = mpsc::channel();
        let console = Console {
            started: Instant::now(),
        };
        let (ending, streamed) = attempt(&settings, &commands, &console);
        assert!(matches!(ending, Ending::Failed(_)), "{ending:?}");
        assert_eq!(streamed, Duration::ZERO);
    }
}
