//! 会出声（或录音）的子命令：tone、play、capture、stream。

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use loopcast_airplay::proto::bplist::Value;
use loopcast_airplay::pump::{PcmSource, Pump};
use loopcast_airplay::session::{Session, SessionOptions};
use loopcast_capture::SAMPLE_RATE;
use loopcast_capture::loopback::{DeviceInfo, Loopback, Sink};
use loopcast_capture::pipeline::{Pipeline, PipelineStats};
use loopcast_capture::ring::{Writer, ring};
use loopcast_capture::wav::{self, WavWriter};

use crate::sources::{LiveSource, WavSource};
use crate::tone::Sine;
use crate::{CommandResult, number, option, resolve, wire_log};

/// 保活的间隔，也是打印状态的间隔。
const FEEDBACK_INTERVAL: Duration = Duration::from_secs(2);
/// 主线程多久醒一次，检查状态。
const WATCH_INTERVAL: Duration = Duration::from_millis(100);
/// 主线程一次睡眠多睡了这么久，就认为整个程序被冻住过，值得打印一行。
const STALL_THRESHOLD: Duration = Duration::from_millis(500);

/// 让音箱播放几秒 440Hz 的提示音。
pub fn tone(args: &[String]) -> CommandResult {
    let target = option(args, "--to")
        .ok_or("用法：loopcast tone --to <名称或IP> [--seconds 5] [--delay-ms 250] [--wire-log]")?;
    let seconds = number(args, "--seconds", 5)?;
    let delay = Duration::from_millis(number(args, "--delay-ms", 250)?);

    println!("注意：这会接管音箱，打断它正在播放的内容，然后播放 {seconds} 秒提示音。");
    let mut session = connect(args, resolve(target)?)?;
    let pump = start(&mut session, Box::new(Sine::new(440.0, seconds)), delay)?;
    watch(&mut session, &pump, &mut || {}, &mut String::new)?;
    finish(session, pump)?;
    println!("请告诉 Claude：有没有听到声音？是不是平稳的一个音，有没有断续、爆音或杂音？");
    Ok(())
}

/// 把一个 WAV 文件播放到音箱。
pub fn play(args: &[String]) -> CommandResult {
    const USAGE: &str =
        "用法：loopcast play --to <名称或IP> --file <文件.wav> [--delay-ms 250] [--wire-log]";
    let target = option(args, "--to").ok_or(USAGE)?;
    let path = option(args, "--file").ok_or(USAGE)?;
    let delay = Duration::from_millis(number(args, "--delay-ms", 250)?);

    let audio = wav::read(Path::new(path)).map_err(|error| format!("读取 {path} 失败：{error}"))?;
    println!(
        "{path}：{} Hz，{} 声道，{}，{:.1} 秒",
        audio.sample_rate,
        audio.channels,
        audio.format.describe(),
        audio.seconds()
    );
    if audio.sample_rate != SAMPLE_RATE {
        println!("采样率不是 44100，先重采样。");
    }
    if audio.channels > 2 {
        println!("声道数多于 2，只取前两个声道（前左、前右）。");
    }
    let source = WavSource::new(&audio);
    if source.seconds() == 0.0 {
        return Err("文件里没有音频数据".into());
    }

    println!("注意：这会接管音箱，打断它正在播放的内容。");
    let mut session = connect(args, resolve(target)?)?;
    let pump = start(&mut session, Box::new(source), delay)?;
    watch(&mut session, &pump, &mut || {}, &mut String::new)?;
    finish(session, pump)?;
    println!("请告诉 Claude：声音正常吗？音调和速度对不对，有没有断续或杂音？");
    Ok(())
}

/// 采集系统声音，存成 WAV。不连接音箱，用来单独验证采集这一段。
pub fn capture(args: &[String]) -> CommandResult {
    let seconds = number(args, "--seconds", 5)?;
    let path = option(args, "--out").unwrap_or("capture.wav");

    // 只录音：没有实时读取端，不做漂移控制，缓冲留 2 秒。
    let (writer, mut reader) = ring(2 * SAMPLE_RATE as usize, 0);
    let (loopback, stats) = start_capture(writer, None)?;
    print_device(loopback.info());
    println!("开始录 {seconds} 秒。请现在让电脑播放点声音（音乐、视频都行）。");

    let mut file = WavWriter::create(Path::new(path), SAMPLE_RATE, 2)
        .map_err(|error| format!("创建 {path} 失败：{error}"))?;
    let started = Instant::now();
    let mut samples = Vec::new();
    let mut total_frames = 0usize;
    let mut loudest = 0.0f32;
    for second in 1..=seconds {
        while started.elapsed() < Duration::from_secs(second) {
            std::thread::sleep(Duration::from_millis(100));
            samples.clear();
            total_frames += reader.drain_into(&mut samples);
            file.write(&samples)?;
        }
        let peak = stats.take_peak();
        loudest = loudest.max(peak);
        println!(
            "    第 {second} 秒：累计 {total_frames} 帧，这一秒的峰值 {}",
            level(peak)
        );
        if let Some(error) = loopback.error() {
            return Err(format!("采集中断：{error}").into());
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let discontinuities = loopback.discontinuities();
    drop(loopback);
    file.finish()?;

    let measured_rate = total_frames as f64 / elapsed;
    println!(
        "已保存到 {path}：{total_frames} 帧，{elapsed:.1} 秒，折合每秒 {measured_rate:.0} 帧（应接近 44100）。"
    );
    println!(
        "声卡给了 {} 帧，重采样后 {} 帧；数据不连续 {discontinuities} 次。",
        stats.input_frames(),
        stats.output_frames()
    );
    if total_frames == 0 {
        println!("没有采到任何数据（不是静音，是声卡一帧都没给）。请把这段输出贴给 Claude。");
    } else if loudest == 0.0 {
        println!("整段都是静音。如果录的时候电脑确实在出声，请把这段输出贴给 Claude。");
    } else {
        println!(
            "请用播放器打开 {path} 听一下，告诉 Claude：是不是刚才电脑播放的声音，音调和速度对不对，有没有杂音。"
        );
    }
    Ok(())
}

/// 把系统正在播放的声音实时推送到音箱。
pub fn stream(args: &[String]) -> CommandResult {
    let target = option(args, "--to").ok_or(
        "用法：loopcast stream --to <名称或IP> [--delay-ms 250] [--buffer-ms 40] [--seconds N] [--wire-log]",
    )?;
    let delay = Duration::from_millis(number(args, "--delay-ms", 250)?);
    let buffer_ms = number(args, "--buffer-ms", 40)?;
    let limit = match option(args, "--seconds") {
        Some(_) => Some(Duration::from_secs(number(args, "--seconds", 0)?)),
        None => None,
    };
    let target_frames = (buffer_ms * u64::from(SAMPLE_RATE) / 1000) as usize;

    // 按名称找音箱要花几秒，先做完，免得采集开着空等。
    let address = resolve(target)?;

    // 再打开采集：这一步失败的话，就不必去打扰音箱了。
    let (writer, reader) = ring(SAMPLE_RATE as usize, target_frames);
    let monitor = writer.monitor();
    let (loopback, stats) = start_capture(writer, Some(target_frames))?;
    print_device(loopback.info());

    println!("注意：这会接管音箱，打断它正在播放的内容。");
    let mut session = connect(args, address)?;
    let stop = Arc::new(AtomicBool::new(false));
    let source = LiveSource::new(reader, stop.clone());
    let pump = start(&mut session, Box::new(source), delay)?;
    match limit {
        Some(limit) => println!(
            "推送 {} 秒后自动停止；也可以按回车提前停止。",
            limit.as_secs()
        ),
        None => println!("正在推送。按回车停止。"),
    }
    stop_on_enter(stop.clone());

    let started = Instant::now();
    let mut capture_error = None;
    let outcome = watch(
        &mut session,
        &pump,
        &mut || {
            if limit.is_some_and(|limit| started.elapsed() >= limit) {
                stop.store(true, Ordering::Relaxed);
            }
            if capture_error.is_none() {
                capture_error = loopback.error();
                if capture_error.is_some() {
                    stop.store(true, Ordering::Relaxed);
                }
            }
        },
        &mut || {
            // 停止之后发送端不再取数据，缓冲只进不出，这时的水位和修正量没有意义。
            if stop.load(Ordering::Relaxed) {
                return "；正在收尾".to_string();
            }
            format!(
                "；缓冲 {} 毫秒（目标 {buffer_ms}），漂移修正 {:+.0} ppm，断音 {} 次，溢出 {} 帧，丢弃积压 {} 帧，电平 {}",
                monitor.fill_frames() as u64 * 1000 / u64::from(SAMPLE_RATE),
                stats.correction_ppm(),
                monitor.underruns(),
                monitor.overflow_frames(),
                monitor.trimmed_frames(),
                level(stats.take_peak()),
            )
        },
    );
    stop.store(true, Ordering::Relaxed);
    let discontinuities = loopback.discontinuities();
    drop(loopback);
    outcome?;
    finish(session, pump)?;

    println!(
        "采集：声卡给了 {} 帧，重采样后 {} 帧，数据不连续 {discontinuities} 次。",
        stats.input_frames(),
        stats.output_frames()
    );
    println!(
        "缓冲：断音 {} 次，溢出 {} 帧，开播时和运行中丢弃积压共 {} 帧。",
        monitor.underruns(),
        monitor.overflow_frames(),
        monitor.trimmed_frames()
    );
    if let Some(error) = capture_error {
        return Err(format!("采集中断：{error}").into());
    }
    println!("请告诉 Claude：声音是否连续，有没有断续、爆音；感觉延迟多少；并把上面的输出贴回来。");
    Ok(())
}

/// 建立会话，过程中逐步打印进展。
fn connect(
    args: &[String],
    address: std::net::SocketAddr,
) -> Result<Session, Box<dyn std::error::Error>> {
    let options = SessionOptions {
        wire_log: wire_log(args),
        ..SessionOptions::default()
    };
    let mut step = 0;
    let session = Session::connect(address, options, |message| {
        step += 1;
        println!("[{step}] {message}");
    })?;
    if let Some(volume) = session.info().get("initialVolume").and_then(Value::as_f64) {
        println!("音箱当前音量 {volume:.1} dB（0 最大，-30 最小）。");
    }
    Ok(session)
}

/// 开播并启动发送线程。
fn start(
    session: &mut Session,
    source: Box<dyn PcmSource>,
    delay: Duration,
) -> Result<Pump, Box<dyn std::error::Error>> {
    let pump = session.play(source, delay)?;
    println!(
        "RECORD 和 FLUSH 成功，开始发送音频，播放延迟 {} 毫秒。",
        delay.as_millis()
    );
    Ok(pump)
}

/// 播放期间守着：每 2 秒保活一次并打印一行状态，直到音源播完。
/// `tick` 每 0.1 秒调用一次；`extra` 的返回值接在状态行后面。
fn watch(
    session: &mut Session,
    pump: &Pump,
    tick: &mut dyn FnMut(),
    extra: &mut dyn FnMut() -> String,
) -> CommandResult {
    let started = Instant::now();
    let mut last_feedback = started;
    let mut skipped_before = 0;
    while !pump.is_finished() {
        let asleep = Instant::now();
        std::thread::sleep(WATCH_INTERVAL);
        let overslept = asleep.elapsed().saturating_sub(WATCH_INTERVAL);
        if overslept >= STALL_THRESHOLD {
            println!(
                "    {:>4} 秒：注意：主线程睡 0.1 秒却过了 {:.1} 秒才醒，整个程序（或整台电脑）在这段时间里停住了。",
                started.elapsed().as_secs(),
                overslept.as_secs_f64(),
            );
        }
        let skipped = pump.stats().skipped_packets;
        if skipped > skipped_before {
            let missed = skipped - skipped_before;
            println!(
                "    {:>4} 秒：注意：发送线程刚才被卡住，放弃了 {missed} 包（约 {:.1} 秒的声音）。",
                started.elapsed().as_secs(),
                missed as f64 * 352.0 / f64::from(SAMPLE_RATE),
            );
            skipped_before = skipped;
        }
        tick();
        if last_feedback.elapsed() < FEEDBACK_INTERVAL {
            continue;
        }
        last_feedback = Instant::now();
        session.feedback()?;
        let stats = pump.stats();
        println!(
            "    {:>4} 秒：已发 {} 包，最大滞后 {:.1} 毫秒，放弃 {} 包，重传请求 {} 次（重发 {} 包），对时 {} 次{}",
            started.elapsed().as_secs(),
            stats.packets_sent,
            stats.max_lag.as_secs_f64() * 1000.0,
            stats.skipped_packets,
            stats.retransmit_requests,
            stats.packets_resent,
            session.timing().answered(),
            extra(),
        );
        if session.events().closed_by_receiver() {
            println!("音箱关闭了事件通道：会话被它结束了（可能有别的设备开始播放）。");
            break;
        }
    }
    Ok(())
}

/// 停止发送，结束会话，打印合计。
fn finish(session: Session, pump: Pump) -> CommandResult {
    let stats = pump.stop()?;
    session.teardown()?;
    println!("TEARDOWN 成功，会话已结束。");
    println!(
        "合计：发出 {} 个音频包（{:.1} 秒），同步包 {} 个，最大滞后 {:.1} 毫秒，放弃 {} 包，重传请求 {} 次（重发 {} 包）。",
        stats.packets_sent,
        stats.packets_sent as f64 * 352.0 / f64::from(SAMPLE_RATE),
        stats.sync_packets,
        stats.max_lag.as_secs_f64() * 1000.0,
        stats.skipped_packets,
        stats.retransmit_requests,
        stats.packets_resent,
    );
    Ok(())
}

/// 打开回环采集，数据经过处理管线写进 `writer`。返回采集句柄和管线的统计。
pub(crate) fn start_capture(
    writer: Writer,
    drift_target_frames: Option<usize>,
) -> Result<(Loopback, Arc<PipelineStats>), Box<dyn std::error::Error>> {
    let (stats_sender, stats_receiver) = mpsc::channel();
    let loopback = Loopback::start(move |info: &DeviceInfo| -> Sink {
        // 管线要知道声卡的采样率，所以在设备打开之后才能建。
        let mut pipeline = Pipeline::new(info.sample_rate, writer, drift_target_frames);
        let _ = stats_sender.send(pipeline.stats());
        Box::new(move |stereo: &[f32]| pipeline.push(stereo))
    })?;
    let stats = stats_receiver
        .recv()
        .map_err(|_| "采集线程没有交出统计信息")?;
    Ok((loopback, stats))
}

fn print_device(info: &DeviceInfo) {
    println!(
        "采集设备：{}，{} Hz，{} 声道，{}",
        info.name,
        info.sample_rate,
        info.channels,
        info.format.describe()
    );
}

/// 峰值（0 到 1）换算成分贝的文字。
fn level(peak: f32) -> String {
    if peak <= 0.0 {
        return "静音".to_string();
    }
    let decibels = (20.0 * peak.log10()).round();
    // 四舍五入后的 -0 显示成 0。
    format!("{:.0} dBFS", decibels + 0.0)
}

/// 起一个线程等用户按回车，按了就把 `stop` 置位。
/// 只认空行：带内容的行（比如误粘贴进来的下一条命令）会被忽略，不会打断推送。
/// 标准输入不是终端（已经关闭或被重定向到空）时什么也不做。
fn stop_on_enter(stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut line = String::new();
        loop {
            line.clear();
            match stdin.read_line(&mut line) {
                Ok(count) if count > 0 => {}
                _ => return,
            }
            if is_stop_request(&line) {
                stop.store(true, Ordering::Relaxed);
                return;
            }
            println!("（忽略了输入的内容：只有单独按回车才会停止。）");
        }
    });
}

/// 单独一个回车（空行）才算要求停止。
fn is_stop_request(line: &str) -> bool {
    line.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 整条实时链路：模拟的声卡 → 处理管线 → 缓冲 → 实时音源 → 发送线程 → 本机的假接收端。
    /// 真实线程、真实时间、真实加密，只是没有声卡和音箱。
    #[test]
    fn live_chain_delivers_continuous_audio() {
        use std::f64::consts::TAU;
        use std::net::{IpAddr, Ipv4Addr, UdpSocket};

        use loopcast_airplay::proto::frame::{Aead, counter_nonce};
        use loopcast_airplay::pump::PumpConfig;
        use loopcast_crypto::ChaCha;

        const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let key = [5u8; 32];

        // 假接收端的音频端口和控制端口。
        let data = UdpSocket::bind((LOCALHOST, 0)).unwrap();
        data.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let control = UdpSocket::bind((LOCALHOST, 0)).unwrap();

        // 缓冲目标 100 毫秒，比正式使用时宽松，免得测试机器一忙就断音。
        let target = 4410;
        let (writer, reader) = ring(SAMPLE_RATE as usize, target);
        let stop = Arc::new(AtomicBool::new(false));

        // 模拟声卡：按真实时间送出 48kHz 的 1kHz 正弦波，每 10 毫秒补齐到当前应有的帧数。
        let feeder = std::thread::spawn({
            let stop = stop.clone();
            move || {
                let mut pipeline = Pipeline::new(48_000, writer, Some(target));
                let started = Instant::now();
                let mut sent_frames = 0u64;
                let mut chunk = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let due_frames = (started.elapsed().as_secs_f64() * 48_000.0) as u64;
                    chunk.clear();
                    for frame in sent_frames..due_frames {
                        let value = (0.5 * (TAU * 1000.0 * frame as f64 / 48_000.0).sin()) as f32;
                        chunk.extend_from_slice(&[value, value]);
                    }
                    pipeline.push(&chunk);
                    sent_frames = due_frames;
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        });

        let pump = Pump::start(
            PumpConfig {
                data_addr: data.local_addr().unwrap(),
                control_addr: control.local_addr().unwrap(),
                local_ip: LOCALHOST,
                audio_key: key,
                ssrc: 1,
                first_sequence: 0,
                delay_frames: 0,
            },
            UdpSocket::bind((LOCALHOST, 0)).unwrap(),
            Box::new(LiveSource::new(reader, stop.clone())),
        )
        .unwrap();

        // 收 1.5 秒的音频包，逐个解密成采样。
        let cipher = ChaCha::new(&key);
        let started = Instant::now();
        let mut packets: Vec<Vec<i16>> = Vec::new();
        let mut buffer = [0u8; 2048];
        while started.elapsed() < Duration::from_millis(1500) {
            let Ok((len, _)) = data.recv_from(&mut buffer) else {
                continue;
            };
            let packet = &buffer[..len];
            let counter = u64::from_le_bytes(packet[len - 8..].try_into().unwrap());
            let plain = cipher
                .open(
                    &counter_nonce(counter),
                    &packet[4..12],
                    &packet[12..len - 8],
                )
                .expect("音频包应该能用同一把密钥解开");
            packets.push(
                plain
                    .chunks_exact(2)
                    .map(|pair| i16::from_be_bytes([pair[0], pair[1]]))
                    .collect(),
            );
        }
        stop.store(true, Ordering::Relaxed);
        feeder.join().unwrap();
        let stats = pump.stop().unwrap();

        // 开头是蓄水期间的静音；出声之后应该一直有声、波形连续。
        let first_audible = packets
            .iter()
            .position(|packet| packet.iter().any(|sample| *sample != 0))
            .expect("应该收到有声音的包");
        let audible = &packets[first_audible..];
        assert!(audible.len() > 100, "有声音的包只有 {} 个", audible.len());
        let silent = audible
            .iter()
            .filter(|packet| packet.iter().all(|sample| *sample == 0))
            .count();
        assert_eq!(silent, 0, "出声之后又出现了 {silent} 个静音包");

        let left: Vec<i32> = audible
            .iter()
            .flatten()
            .step_by(2)
            .map(|sample| i32::from(*sample))
            .collect();
        let loudest = left.iter().map(|sample| sample.abs()).max().unwrap();
        assert!((16_000..=16_800).contains(&loudest), "最大采样 {loudest}");
        // 1kHz、半幅的正弦在 44.1kHz 下相邻采样最多差约 2330；更大的跳变说明中间断了。
        let largest_step = left
            .windows(2)
            .skip(8)
            .map(|pair| (pair[1] - pair[0]).abs())
            .max()
            .unwrap();
        assert!(largest_step < 2500, "相邻采样最大相差 {largest_step}");
        assert_eq!(stats.skipped_packets, 0);
    }

    #[test]
    fn levels_in_decibels() {
        assert_eq!(level(0.0), "静音");
        assert_eq!(level(1.0), "0 dBFS");
        assert_eq!(level(0.5), "-6 dBFS");
        assert!(is_stop_request("\r\n"));
        assert!(is_stop_request("\n"));
        assert!(!is_stop_request("cargo run -p loopcast -- stream\r\n"));
        assert_eq!(level(0.1), "-20 dBFS");
        assert_eq!(level(0.99), "0 dBFS");
        assert_eq!(level(1.2), "2 dBFS");
    }
}
