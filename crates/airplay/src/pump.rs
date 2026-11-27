//! 发送泵：按真实时间的节拍，把音频一包一包发给音箱。
//!
//! 一个独立线程做四件事：
//!
//! - 每 352 帧（约 7.98 毫秒）从音源取一包，加密后发往音箱的音频端口；
//! - 每秒向音箱的控制端口发一个同步包，告诉它 RTP 时间戳和真实时间的对应关系；
//! - 把发过的包留在历史缓存里，音箱说丢了哪几包就原样重发；
//! - 统计：发了多少、最晚迟了多久、被要求重传了多少。
//!
//! 时钟模型：第 n 帧在"起点 + n / 44100 秒"发出，带的 RTP 时间戳是
//! `delay_frames + n`；同步包告诉音箱"RTP 时间戳 n 在起点 + n / 44100 秒播放"。
//! 两者合起来，每一包都在发出之后 `delay_frames` 帧的时刻播放。这段延迟
//! 就是留给网络抖动和重传的余量。

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use loopcast_crypto::ChaCha;
use loopcast_proto::ntp;
use loopcast_proto::rtp::{
    self, AudioSealer, FRAMES_PER_PACKET, PcmPacket, SAMPLE_RATE, SAMPLES_PER_PACKET,
};

use crate::{Error, Result, clock};

/// 同步包的间隔。
const SYNC_INTERVAL: Duration = Duration::from_secs(1);
/// 落后超过这么多就放弃已经过期的时间槽，而不是一口气补发一串迟到的包：
/// 它们到了也来不及播，补发只会挤占还来得及的包。
const SKIP_THRESHOLD: Duration = Duration::from_millis(60);
/// 历史缓存保留的包数（约 8 秒）。
const BACKLOG_PACKETS: usize = 1000;
/// 一个重传请求最多处理这么多包，防止异常请求拖住发送。
const MAX_RESEND_BATCH: u16 = 64;
/// 连续这么多包发送失败（约 2 秒）就认为连接没了。
const MAX_CONSECUTIVE_SEND_ERRORS: u32 = 250;

/// 音源：每次给出一包音频。
pub trait PcmSource: Send {
    /// 填满 `packet` 并返回 `true`；没有更多音频时返回 `false`。
    /// 最后不足一包的部分由音源自己补零。
    fn fill(&mut self, packet: &mut PcmPacket) -> bool;
}

pub struct PumpConfig {
    /// 音箱接收音频包的地址。
    pub data_addr: SocketAddr,
    /// 音箱接收同步包、发出重传请求的地址。
    pub control_addr: SocketAddr,
    pub local_ip: IpAddr,
    pub audio_key: [u8; 32],
    pub ssrc: u32,
    /// 第一个音频包的序号。必须与 FLUSH 里告诉音箱的一致。
    pub first_sequence: u16,
    /// 播放延迟，单位帧。第一个包的 RTP 时间戳就是它。
    pub delay_frames: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PumpStats {
    pub packets_sent: u64,
    pub sync_packets: u64,
    /// 因为落后太多而放弃的时间槽。
    pub skipped_packets: u64,
    pub retransmit_requests: u64,
    pub packets_resent: u64,
    /// 发包时刻比预定时刻最多晚了多少。
    pub max_lag: Duration,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    finished: AtomicBool,
    packets_sent: AtomicU64,
    sync_packets: AtomicU64,
    skipped_packets: AtomicU64,
    retransmit_requests: AtomicU64,
    packets_resent: AtomicU64,
    max_lag_micros: AtomicU64,
}

pub struct Pump {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl Pump {
    /// 启动发送线程。`control_socket` 是本机的控制端口（非阻塞），
    /// 同步包从它发出，重传请求也到达它。
    pub fn start(
        config: PumpConfig,
        control_socket: UdpSocket,
        source: Box<dyn PcmSource>,
    ) -> Result<Self> {
        let data_socket = UdpSocket::bind(SocketAddr::new(config.local_ip, 0))?;
        data_socket.connect(config.data_addr)?;
        control_socket.set_nonblocking(true)?;

        let shared = Arc::new(Shared::default());
        let thread = std::thread::Builder::new()
            .name("loopcast-pump".into())
            .spawn({
                let shared = shared.clone();
                move || {
                    let result = run(&config, &data_socket, &control_socket, source, &shared);
                    shared.finished.store(true, Ordering::Relaxed);
                    result
                }
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// 音源播完（含尾部的静音）或出错后为 `true`。
    pub fn is_finished(&self) -> bool {
        self.shared.finished.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> PumpStats {
        let shared = &self.shared;
        PumpStats {
            packets_sent: shared.packets_sent.load(Ordering::Relaxed),
            sync_packets: shared.sync_packets.load(Ordering::Relaxed),
            skipped_packets: shared.skipped_packets.load(Ordering::Relaxed),
            retransmit_requests: shared.retransmit_requests.load(Ordering::Relaxed),
            packets_resent: shared.packets_resent.load(Ordering::Relaxed),
            max_lag: Duration::from_micros(shared.max_lag_micros.load(Ordering::Relaxed)),
        }
    }

    /// 等音源自然播完，返回最终统计。
    pub fn join(mut self) -> Result<PumpStats> {
        self.wait()?;
        Ok(self.stats())
    }

    /// 立即停止，返回最终统计。
    pub fn stop(mut self) -> Result<PumpStats> {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.wait()?;
        Ok(self.stats())
    }

    fn wait(&mut self) -> Result<()> {
        match self.thread.take() {
            Some(thread) => thread
                .join()
                .unwrap_or_else(|_| Err(Error::Protocol("发送线程异常退出".into()))),
            None => Ok(()),
        }
    }
}

impl Drop for Pump {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        let _ = self.wait();
    }
}

fn run(
    config: &PumpConfig,
    data_socket: &UdpSocket,
    control_socket: &UdpSocket,
    mut source: Box<dyn PcmSource>,
    shared: &Shared,
) -> Result<()> {
    let mut sealer = AudioSealer::new(ChaCha::new(&config.audio_key));
    let mut backlog = Backlog::new(config.first_sequence);
    let mut sequence = config.first_sequence;
    let mut rtp_time = config.delay_frames;
    let mut first_packet = true;
    let mut first_sync = true;

    let start = Instant::now();
    let start_ntp = clock::ntp_at(start);
    let mut sent_frames: u64 = 0;
    let mut next_sync = start;

    let mut pcm: PcmPacket = [0; SAMPLES_PER_PACKET];
    let mut source_done = false;
    // 音源结束后再发这么多帧静音，让最后一段声音来得及播出。
    let mut padding_frames = u64::from(config.delay_frames);
    let mut consecutive_send_errors = 0;
    let mut receive_buffer = [0u8; 2048];

    while !shared.stop.load(Ordering::Relaxed) {
        // 1. 同步包：开头先发一个，之后每秒一个。
        if Instant::now() >= next_sync {
            let ntp_time = ntp::add(start_ntp, frames_duration(sent_frames));
            let packet = rtp::sync_packet(first_sync, rtp_time, config.delay_frames, ntp_time);
            if control_socket.send_to(&packet, config.control_addr).is_ok() {
                shared.sync_packets.fetch_add(1, Ordering::Relaxed);
            }
            first_sync = false;
            next_sync += SYNC_INTERVAL;
        }

        // 2. 重传请求：有就处理，没有立刻继续（socket 是非阻塞的）。
        while let Ok((len, from)) = control_socket.recv_from(&mut receive_buffer) {
            if from != config.control_addr {
                continue;
            }
            let Some((first_lost, count)) = rtp::parse_retransmit_request(&receive_buffer[..len])
            else {
                continue;
            };
            shared.retransmit_requests.fetch_add(1, Ordering::Relaxed);
            for offset in 0..count.min(MAX_RESEND_BATCH) {
                let Some(reply) = backlog
                    .get(first_lost.wrapping_add(offset))
                    .and_then(rtp::retransmit_reply)
                else {
                    continue;
                };
                if control_socket.send_to(&reply, from).is_ok() {
                    shared.packets_resent.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        // 3. 等到下一包的预定时刻。
        let due = start + frames_duration(sent_frames);
        let now = Instant::now();
        if now < due {
            std::thread::sleep(due - now);
            continue;
        }
        let lag = now - due;
        shared
            .max_lag_micros
            .fetch_max(lag.as_micros() as u64, Ordering::Relaxed);

        // 4. 落后太多：放弃过期的时间槽，序号和时间戳照常前进，并立刻重新同步。
        if lag > SKIP_THRESHOLD {
            let missed = (lag.as_nanos() / frames_duration(FRAMES_PER_PACKET as u64).as_nanos())
                .max(1) as u64;
            for _ in 0..missed {
                if !source_done && !source.fill(&mut pcm) {
                    source_done = true;
                }
                backlog.push(None);
                sequence = sequence.wrapping_add(1);
                rtp_time = rtp_time.wrapping_add(FRAMES_PER_PACKET as u32);
                sent_frames += FRAMES_PER_PACKET as u64;
            }
            shared.skipped_packets.fetch_add(missed, Ordering::Relaxed);
            next_sync = Instant::now();
            continue;
        }

        // 5. 取一包音频发出去。
        if !source_done && !source.fill(&mut pcm) {
            source_done = true;
        }
        if source_done {
            if padding_frames == 0 {
                break;
            }
            pcm = [0; SAMPLES_PER_PACKET];
            padding_frames = padding_frames.saturating_sub(FRAMES_PER_PACKET as u64);
        }
        let header = rtp::audio_header(first_packet, sequence, rtp_time, config.ssrc);
        let packet = sealer.seal(&header, &rtp::pcm_payload(&pcm));
        match data_socket.send(&packet) {
            Ok(_) => {
                consecutive_send_errors = 0;
                shared.packets_sent.fetch_add(1, Ordering::Relaxed);
            }
            // Windows 会把对端的 ICMP 错误报成发送失败，偶尔一次不要紧。
            Err(error) => {
                consecutive_send_errors += 1;
                if consecutive_send_errors > MAX_CONSECUTIVE_SEND_ERRORS {
                    return Err(error.into());
                }
            }
        }
        backlog.push(Some(packet));
        first_packet = false;
        sequence = sequence.wrapping_add(1);
        rtp_time = rtp_time.wrapping_add(FRAMES_PER_PACKET as u32);
        sent_frames += FRAMES_PER_PACKET as u64;
    }
    Ok(())
}

/// 这么多帧对应的时长。
fn frames_duration(frames: u64) -> Duration {
    Duration::from_nanos(frames * 1_000_000_000 / u64::from(SAMPLE_RATE))
}

/// 最近发出的包，按序号索引。放弃的时间槽存 `None`。
struct Backlog {
    first_sequence: u16,
    packets: VecDeque<Option<Vec<u8>>>,
}

impl Backlog {
    fn new(first_sequence: u16) -> Self {
        Self {
            first_sequence,
            packets: VecDeque::with_capacity(BACKLOG_PACKETS),
        }
    }

    /// 追加下一个序号的包。
    fn push(&mut self, packet: Option<Vec<u8>>) {
        if self.packets.len() == BACKLOG_PACKETS {
            self.packets.pop_front();
            self.first_sequence = self.first_sequence.wrapping_add(1);
        }
        self.packets.push_back(packet);
    }

    fn get(&self, sequence: u16) -> Option<&[u8]> {
        let index = usize::from(sequence.wrapping_sub(self.first_sequence));
        self.packets.get(index)?.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    /// 给出 `packets` 包音频：第 n 包的每个采样都等于 n + 1。
    struct Counting {
        produced: usize,
        packets: usize,
    }

    impl PcmSource for Counting {
        fn fill(&mut self, packet: &mut PcmPacket) -> bool {
            if self.produced == self.packets {
                return false;
            }
            self.produced += 1;
            packet.fill(self.produced as i16);
            true
        }
    }

    /// 假音箱的两个 UDP 端口，外加我们自己的控制端口。
    struct Rig {
        data: UdpSocket,
        control: UdpSocket,
        config: PumpConfig,
        local_control: UdpSocket,
    }

    fn rig(first_sequence: u16, delay_frames: u32) -> Rig {
        let data = UdpSocket::bind((LOCALHOST, 0)).unwrap();
        let control = UdpSocket::bind((LOCALHOST, 0)).unwrap();
        for socket in [&data, &control] {
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
        }
        let config = PumpConfig {
            data_addr: data.local_addr().unwrap(),
            control_addr: control.local_addr().unwrap(),
            local_ip: LOCALHOST,
            audio_key: [3; 32],
            ssrc: 0xDEAD_BEEF,
            first_sequence,
            delay_frames,
        };
        Rig {
            data,
            control,
            config,
            local_control: UdpSocket::bind((LOCALHOST, 0)).unwrap(),
        }
    }

    fn receive(socket: &UdpSocket) -> Vec<u8> {
        let mut buffer = [0u8; 2048];
        let (len, _) = socket.recv_from(&mut buffer).expect("应该收到一个包");
        buffer[..len].to_vec()
    }

    #[test]
    fn sends_packets_in_real_time_with_correct_headers() {
        // 延迟 704 帧 = 2 包，所以音源的 20 包之后还有 2 包静音。
        let rig = rig(0xFFFE, 704);
        let started = Instant::now();
        let pump = Pump::start(
            rig.config,
            rig.local_control,
            Box::new(Counting {
                produced: 0,
                packets: 20,
            }),
        )
        .unwrap();

        // 第一个同步包在任何音频之前发出，标着"第一个"，对应关系是 RTP 0 ↔ 起点。
        let sync = receive(&rig.control);
        assert_eq!(sync[..4], [0x90, 0xD4, 0x00, 0x07]);
        assert_eq!(sync[4..8], 0u32.to_be_bytes());
        assert_eq!(sync[16..20], 704u32.to_be_bytes());

        let stats = pump.join().unwrap();
        let elapsed = started.elapsed();
        // 发送线程已经结束，把收到的包全部取出来。
        rig.data
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let mut packets = Vec::new();
        let mut buffer = [0u8; 2048];
        while let Ok((len, _)) = rig.data.recv_from(&mut buffer) {
            packets.push(buffer[..len].to_vec());
        }

        // 机器特别忙时个别时间槽可能被放弃；发出的加放弃的合计必须是 22。
        assert_eq!(stats.packets_sent + stats.skipped_packets, 22);
        assert_eq!(packets.len() as u64, stats.packets_sent);
        assert!(stats.sync_packets >= 1);

        for (index, packet) in packets.iter().enumerate() {
            assert_eq!(packet.len(), 12 + 1408 + 16 + 8);
            // 只有第一个发出的包带 marker。
            assert_eq!(packet[1], if index == 0 { 0xE0 } else { 0x60 });
            // 序号从 0xFFFE 起，跨过 0xFFFF 回绕；RTP 时间戳从延迟帧数起，每个时间槽加 352。
            let slot = u16::from_be_bytes([packet[2], packet[3]]).wrapping_sub(0xFFFE);
            assert!(slot < 22);
            assert_eq!(packet[4..8], (704 + 352 * u32::from(slot)).to_be_bytes());
            assert_eq!(packet[8..12], 0xDEAD_BEEFu32.to_be_bytes());
            // 包尾是加密计数器：只有真正发出的包才消耗计数，从 0 连续递增。
            assert_eq!(packet[packet.len() - 8..], (index as u64).to_le_bytes());
        }
        if stats.skipped_packets == 0 {
            let last = &packets[21];
            assert_eq!(last[2..4], 0x0013u16.to_be_bytes());
        }

        // 22 个时间槽按节拍走完至少要 21 个间隔（约 168 毫秒）；一口气发完说明没有按时间走。
        assert!(elapsed >= Duration::from_millis(150), "只用了 {elapsed:?}");
    }

    #[test]
    fn resends_requested_packets_unchanged() {
        let rig = rig(100, 0);
        let pump = Pump::start(
            rig.config,
            rig.local_control,
            Box::new(Counting {
                produced: 0,
                packets: 250,
            }),
        )
        .unwrap();

        let (_, pump_control) = {
            let mut buffer = [0u8; 64];
            rig.control.recv_from(&mut buffer).unwrap()
        };
        let originals: Vec<Vec<u8>> = (0..5).map(|_| receive(&rig.data)).collect();

        // 假装丢了序号 102 和 103；再问一个还没发出的序号，应该被忽略。
        rig.control
            .send_to(&[0x80, 0xD5, 0, 1, 0, 102, 0, 2], pump_control)
            .unwrap();
        let first = receive(&rig.control);
        let second = receive(&rig.control);
        for (reply, original) in [(first, &originals[2]), (second, &originals[3])] {
            assert_eq!(reply[..2], [0x80, 0xD6]);
            assert_eq!(reply[2..4], original[2..4]);
            assert_eq!(&reply[4..], original.as_slice());
        }

        let stats = pump.stop().unwrap();
        assert_eq!(stats.retransmit_requests, 1);
        assert_eq!(stats.packets_resent, 2);
    }

    #[test]
    fn stop_ends_playback_early() {
        let rig = rig(0, 0);
        let pump = Pump::start(
            rig.config,
            rig.local_control,
            Box::new(Counting {
                produced: 0,
                packets: 100_000,
            }),
        )
        .unwrap();
        receive(&rig.data);
        assert!(!pump.is_finished());
        let started = Instant::now();
        let stats = pump.stop().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(stats.packets_sent >= 1);
        assert!(stats.packets_sent < 1000);
    }

    #[test]
    fn backlog_indexes_by_sequence_and_forgets_old_packets() {
        let mut backlog = Backlog::new(0xFFFF);
        backlog.push(Some(vec![1]));
        backlog.push(None);
        backlog.push(Some(vec![3]));
        assert_eq!(backlog.get(0xFFFF), Some(&[1u8][..]));
        assert_eq!(backlog.get(0), None); // 放弃的时间槽
        assert_eq!(backlog.get(1), Some(&[3u8][..]));
        assert_eq!(backlog.get(2), None); // 还没发
        assert_eq!(backlog.get(0xFFFE), None); // 起点之前

        for _ in 0..BACKLOG_PACKETS {
            backlog.push(Some(vec![9]));
        }
        assert_eq!(backlog.get(0xFFFF), None);
        assert_eq!(backlog.get(1), None);
        assert_eq!(backlog.get(2), Some(&[9u8][..]));
    }

    #[test]
    fn frame_durations() {
        assert_eq!(frames_duration(44_100), Duration::from_secs(1));
        assert_eq!(frames_duration(0), Duration::ZERO);
        let packet = frames_duration(352);
        assert!(packet > Duration::from_micros(7_981) && packet < Duration::from_micros(7_983));
    }
}
