//! 与一台音箱的一次播放会话。
//!
//! 建立顺序（与 pyatv 的实时音频流程一致，simonaircast 已在这台 HomePod mini 上跑通）：
//!
//! 1. 连接、transient 配对、`GET /info`。
//! 2. 开始监听对时端口。
//! 3. 第一段 SETUP：告诉音箱我们是谁、对时端口是多少。音箱回 `eventPort`。
//! 4. 连上事件通道。
//! 5. 第二段 SETUP：描述音频流（实时流、PCM、延迟范围、音频密钥、我们的控制端口）。
//!    音箱回它的 `dataPort` 和 `controlPort`。
//!
//! 之后调用 [`play`](Session::play) 开播（内部先 RECORD、FLUSH，再启动发送线程），
//! 播放期间每 2 秒调用一次 [`feedback`](Session::feedback) 保活，
//! 最后 [`teardown`](Session::teardown)。

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::time::Duration;

use loopcast_proto::bplist::{self, Value};
use loopcast_proto::rtp::{FRAMES_PER_PACKET, SAMPLE_RATE};
use loopcast_proto::rtsp::{Protocol, Request};

use crate::control::{Connection, RESPONSE_TIMEOUT};
use crate::events::EventChannel;
use crate::pump::{PcmSource, Pump, PumpConfig};
use crate::timing::{self, TimingResponder};
use crate::{Error, Result, WireLog, pairing};

/// 本机接收对时请求的 UDP 端口。固定下来，方便防火墙只放行这两个端口。
pub const TIMING_PORT: u16 = 50610;
/// 本机接收重传请求的 UDP 端口。
pub const CONTROL_PORT: u16 = 50611;

const BPLIST: &str = "application/x-apple-binary-plist";
/// 实时音频流的类型号。
const STREAM_TYPE_REALTIME: i32 = 96;
/// 未压缩 PCM：`ct` 和对应的 `audioFormat` 位（44.1kHz、16 位、立体声）。
const COMPRESSION_PCM: i32 = 1;
const AUDIO_FORMAT_PCM_44100_16_2: i32 = 0x800;
/// 第一段 SETUP 里的设备标识。占位值，与 pyatv 和 simonaircast 用的相同；
/// 先保持和已验证的流程一致，以后再考虑换成本机自己的标识。
const PLACEHOLDER_DEVICE_ID: &str = "AA:BB:CC:DD:EE:FF";

#[derive(Clone)]
pub struct SessionOptions {
    /// 我们的名字，会出现在第一段 SETUP 里。
    pub sender_name: String,
    /// 本机对时端口和控制端口的首选值，被占用时自动换成任意空闲端口。
    pub timing_port: u16,
    pub control_port: u16,
    /// 第二段 SETUP 里的 `latencyMin` / `latencyMax`，单位是 44.1kHz 下的帧。
    pub latency_min: u32,
    pub latency_max: u32,
    pub wire_log: Option<WireLog>,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            sender_name: "loopcast".into(),
            timing_port: TIMING_PORT,
            control_port: CONTROL_PORT,
            latency_min: frames(Duration::from_millis(100)),
            latency_max: 2 * SAMPLE_RATE,
            wire_log: None,
        }
    }
}

/// 时长换算成 44.1kHz 下的帧数。
pub fn frames(duration: Duration) -> u32 {
    (duration.as_secs_f64() * f64::from(SAMPLE_RATE)).round() as u32
}

/// 第二段 SETUP 里音箱告诉我们的东西。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamInfo {
    /// 音箱接收音频包的 UDP 端口。
    pub data_port: u16,
    /// 音箱接收同步包、发出重传请求的 UDP 端口。
    pub control_port: u16,
    /// 音箱自述的"收到到播出"耗时，毫秒。
    pub render_latency_ms: Option<i64>,
}

pub struct Session {
    connection: Connection,
    uri: String,
    session_id: u32,
    local_ip: IpAddr,
    remote_ip: IpAddr,
    info: Value,
    stream: StreamInfo,
    audio_key: [u8; 32],
    timing: TimingResponder,
    events: EventChannel,
    control_socket: UdpSocket,
    torn_down: bool,
}

impl Session {
    /// 走完上面的第 1–5 步。每完成一步调用一次 `progress`，方便在卡住时看出停在哪。
    pub fn connect(
        addr: SocketAddr,
        options: SessionOptions,
        mut progress: impl FnMut(&str),
    ) -> Result<Self> {
        let mut connection = Connection::connect(addr)?;
        if let Some(log) = &options.wire_log {
            connection.set_wire_log(log.clone());
        }
        progress(&format!(
            "已连接 {addr}，本机地址 {}",
            connection.local_addr()?.ip()
        ));

        let shared = pairing::pair_transient(&mut connection)?;
        progress("配对成功，控制通道已加密");

        Self::establish(connection, addr, &shared, options, progress)
    }

    /// 配对之后的部分（第 1 步的 `GET /info` 到第 5 步）。
    /// 单独拆出来，是为了能在测试里对着一个假音箱跑，不必先做真的配对。
    fn establish(
        mut connection: Connection,
        addr: SocketAddr,
        shared: &[u8; 64],
        options: SessionOptions,
        mut progress: impl FnMut(&str),
    ) -> Result<Self> {
        let wire_log = options.wire_log.clone();
        let local_ip = connection.local_addr()?.ip();
        let remote_ip = addr.ip();

        let session_id = random_u32()?;
        let dacp_id = format!("{:016X}", u64::from_le_bytes(random()?));
        connection.set_session_headers(vec![
            ("DACP-ID".into(), dacp_id.clone()),
            ("Active-Remote".into(), random_u32()?.to_string()),
            ("Client-Instance".into(), dacp_id),
        ]);
        let uri = format!("rtsp://{local_ip}/{session_id}");

        let response = connection.request_ok(Request::new("GET", "/info", Protocol::Rtsp10))?;
        let info = bplist::parse(&response.body)?;
        progress("GET /info 成功");

        // 必须先于第一段 SETUP 开始监听：音箱一收到 SETUP 就会来对时。
        let timing =
            TimingResponder::bind(local_ip, options.timing_port, remote_ip, wire_log.clone())?;
        progress(&format!("对时端口 UDP {} 开始监听", timing.port()));

        let setup = session_setup(&options.sender_name, &uuid()?, timing.port());
        let response = connection.request_ok(
            Request::new("SETUP", &uri, Protocol::Rtsp10).body(BPLIST, bplist::to_bytes(&setup)),
        )?;
        let reply = bplist::parse(&response.body)?;
        let event_port = port(&reply, "eventPort")?;
        progress(&format!("第一段 SETUP 成功，音箱的事件端口是 {event_port}"));

        let events = EventChannel::connect(
            SocketAddr::new(remote_ip, event_port),
            shared,
            wire_log.clone(),
        )?;
        progress("事件通道已连接");

        let control_socket = timing::bind_udp(local_ip, options.control_port)?;
        control_socket.set_nonblocking(true)?;
        let control_port = control_socket.local_addr()?.port();

        let audio_key: [u8; 32] = random()?;
        let setup = stream_setup(&options, session_id, control_port, &audio_key);
        let request =
            Request::new("SETUP", &uri, Protocol::Rtsp10).body(BPLIST, bplist::to_bytes(&setup));
        let response = match connection.request_ok(request) {
            // 音箱等不到对时应答就不回这一步。一个对时请求都没收到，基本就是被防火墙拦了。
            Err(Error::Timeout(_)) if timing.answered() == 0 => {
                return Err(Error::TimingBlocked {
                    port: timing.port(),
                    peer: remote_ip,
                });
            }
            other => other?,
        };
        let reply = bplist::parse(&response.body)?;
        let stream = stream_info(&reply)?;
        progress(&format!(
            "第二段 SETUP 成功：音箱的音频端口 {}，控制端口 {}，自述处理延迟 {}",
            stream.data_port,
            stream.control_port,
            stream
                .render_latency_ms
                .map_or_else(|| "未提供".to_string(), |ms| format!("{ms} 毫秒")),
        ));

        Ok(Self {
            connection,
            uri,
            session_id,
            local_ip,
            remote_ip,
            info,
            stream,
            audio_key,
            timing,
            events,
            control_socket,
            torn_down: false,
        })
    }

    /// 开播：`RECORD`，紧接着 `FLUSH` 指明第一个音频包的序号和 RTP 时间戳。
    pub fn record(&mut self, sequence: u16, rtp_time: u32) -> Result<()> {
        self.connection
            .request_ok(Request::new("RECORD", &self.uri, Protocol::Rtsp10))?;
        self.connection.request_ok(
            Request::new("FLUSH", &self.uri, Protocol::Rtsp10)
                .header("Range", "npt=0-")
                .header("Session", 0)
                .header("RTP-Info", format!("seq={sequence};rtptime={rtp_time}")),
        )?;
        Ok(())
    }

    /// 开播并启动发送线程：每一包在发出 `delay` 之后播放。
    ///
    /// 返回的 [`Pump`] 用来查看进度和统计；播放期间调用方仍要每 2 秒发一次
    /// [`feedback`](Self::feedback)。
    pub fn play(&mut self, source: Box<dyn PcmSource>, delay: Duration) -> Result<Pump> {
        let delay_frames = frames(delay);
        let first_sequence = u16::from_le_bytes(random()?);
        self.drain_control();
        // FLUSH 告诉音箱第一个包的序号和时间戳，必须和发送线程实际用的一致。
        self.record(first_sequence, delay_frames)?;
        Pump::start(
            PumpConfig {
                data_addr: SocketAddr::new(self.remote_ip, self.stream.data_port),
                control_addr: SocketAddr::new(self.remote_ip, self.stream.control_port),
                local_ip: self.local_ip,
                audio_key: self.audio_key,
                ssrc: self.session_id,
                first_sequence,
                delay_frames,
            },
            self.control_socket.try_clone()?,
            source,
        )
    }

    /// 保活。会话期间每 2 秒发一次，否则音箱会认为我们掉线了。
    pub fn feedback(&mut self) -> Result<()> {
        self.connection
            .request_ok(Request::new("POST", "/feedback", Protocol::Rtsp10))?;
        Ok(())
    }

    /// 设置音箱音量，单位 dB：0 最大，-30 最小，-144 静音。
    pub fn set_volume(&mut self, db: f64) -> Result<()> {
        self.connection.request_ok(
            Request::new("SET_PARAMETER", &self.uri, Protocol::Rtsp10)
                .body("text/parameters", format!("volume: {db:.6}").into_bytes()),
        )?;
        Ok(())
    }

    /// 正常结束会话，把音箱让出来。
    pub fn teardown(mut self) -> Result<()> {
        self.torn_down = true;
        self.connection.request_ok(
            Request::new("TEARDOWN", &self.uri, Protocol::Rtsp10).header("Session", 0),
        )?;
        Ok(())
    }

    /// 读掉控制端口上已经到达的包，返回个数。开播后控制端口由发送线程接管，不要再调用。
    pub fn drain_control(&self) -> usize {
        let mut buffer = [0u8; 2048];
        let mut count = 0;
        while self.control_socket.recv_from(&mut buffer).is_ok() {
            count += 1;
        }
        count
    }

    /// 音箱的 `GET /info` 回复。
    pub fn info(&self) -> &Value {
        &self.info
    }

    pub fn stream(&self) -> &StreamInfo {
        &self.stream
    }

    /// 音频包的加密密钥，由我们生成，在第二段 SETUP 里交给了音箱。
    pub fn audio_key(&self) -> &[u8; 32] {
        &self.audio_key
    }

    pub fn session_id(&self) -> u32 {
        self.session_id
    }

    pub fn local_ip(&self) -> IpAddr {
        self.local_ip
    }

    pub fn remote_ip(&self) -> IpAddr {
        self.remote_ip
    }

    pub fn timing(&self) -> &TimingResponder {
        &self.timing
    }

    pub fn events(&self) -> &EventChannel {
        &self.events
    }
}

/// 出错提前返回时也要让音箱知道会话结束了，否则它会一直占着等我们。
impl Drop for Session {
    fn drop(&mut self) {
        if self.torn_down {
            return;
        }
        let _ = self
            .connection
            .set_response_timeout(Duration::from_secs(2).min(RESPONSE_TIMEOUT));
        let _ = self
            .connection
            .request(Request::new("TEARDOWN", &self.uri, Protocol::Rtsp10).header("Session", 0));
    }
}

/// 第一段 SETUP 的正文。
///
/// 除了对时端口，其余字段是发送端的身份。取值照搬 pyatv 冒充的那台 iPhone：
/// 音箱可能按这些值走不同的分支，在没有验证过别的取值之前不改动。
fn session_setup(sender_name: &str, session_uuid: &str, timing_port: u16) -> Value {
    Value::dict([
        ("deviceID", PLACEHOLDER_DEVICE_ID.into()),
        ("sessionUUID", session_uuid.into()),
        ("timingPort", timing_port.into()),
        ("timingProtocol", "NTP".into()),
        ("isMultiSelectAirPlay", true.into()),
        ("groupContainsGroupLeader", false.into()),
        ("macAddress", PLACEHOLDER_DEVICE_ID.into()),
        ("model", "iPhone14,3".into()),
        ("name", sender_name.into()),
        ("osBuildVersion", "20F66".into()),
        ("osName", "iPhone OS".into()),
        ("osVersion", "16.5".into()),
        ("senderSupportsRelay", false.into()),
        ("sourceVersion", "690.7.1".into()),
        ("statsCollectionEnabled", false.into()),
    ])
}

/// 第二段 SETUP 的正文：一条实时 PCM 音频流。
fn stream_setup(
    options: &SessionOptions,
    session_id: u32,
    control_port: u16,
    audio_key: &[u8; 32],
) -> Value {
    let stream = Value::dict([
        ("audioFormat", AUDIO_FORMAT_PCM_44100_16_2.into()),
        ("audioMode", "default".into()),
        ("controlPort", control_port.into()),
        ("ct", COMPRESSION_PCM.into()),
        ("isMedia", true.into()),
        ("latencyMax", options.latency_max.into()),
        ("latencyMin", options.latency_min.into()),
        ("shk", audio_key.to_vec().into()),
        ("spf", (FRAMES_PER_PACKET as u32).into()),
        ("sr", SAMPLE_RATE.into()),
        ("type", STREAM_TYPE_REALTIME.into()),
        ("supportsDynamicStreamID", false.into()),
        ("streamConnectionID", session_id.into()),
    ]);
    Value::dict([("streams", vec![stream].into())])
}

/// 从第二段 SETUP 的回复里取出流的信息。
fn stream_info(reply: &Value) -> Result<StreamInfo> {
    let stream = reply
        .get("streams")
        .and_then(Value::as_array)
        .and_then(<[Value]>::first)
        .ok_or_else(|| Error::Protocol("第二段 SETUP 的回复里没有 streams".into()))?;
    Ok(StreamInfo {
        data_port: port(stream, "dataPort")?,
        control_port: port(stream, "controlPort")?,
        render_latency_ms: stream
            .get("arrivalToRenderLatencyMs")
            .and_then(Value::as_i64),
    })
}

/// 取一个端口号字段，要求在 1–65535 之间。
fn port(value: &Value, key: &str) -> Result<u16> {
    let number = value
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| Error::Protocol(format!("音箱的回复里缺少 {key}")))?;
    u16::try_from(number)
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| Error::Protocol(format!("音箱返回的 {key} 不是合法端口：{number}")))
}

fn random<const N: usize>() -> Result<[u8; N]> {
    loopcast_crypto::random().map_err(Error::Protocol)
}

fn random_u32() -> Result<u32> {
    Ok(u32::from_le_bytes(random()?))
}

/// 随机生成的 UUID（第 4 版），大写。
fn uuid() -> Result<String> {
    Ok(format_uuid(random()?))
}

fn format_uuid(mut bytes: [u8; 16]) -> String {
    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_from_durations() {
        assert_eq!(frames(Duration::from_millis(100)), 4410);
        assert_eq!(frames(Duration::from_millis(250)), 11_025);
        assert_eq!(frames(Duration::from_secs(2)), 88_200);
    }

    #[test]
    fn session_setup_survives_encoding() {
        let setup = session_setup("loopcast", "ABCD", 50610);
        let back = bplist::parse(&bplist::to_bytes(&setup)).unwrap();
        assert_eq!(back, setup);
        assert_eq!(
            back.get("timingProtocol").and_then(Value::as_str),
            Some("NTP")
        );
        assert_eq!(back.get("timingPort").and_then(Value::as_i64), Some(50610));
        assert_eq!(back.get("name").and_then(Value::as_str), Some("loopcast"));
        assert_eq!(
            back.get("sessionUUID").and_then(Value::as_str),
            Some("ABCD")
        );
    }

    #[test]
    fn stream_setup_describes_realtime_pcm() {
        let options = SessionOptions::default();
        let setup = stream_setup(&options, 0xDEAD_BEEF, 50611, &[7; 32]);
        let back = bplist::parse(&bplist::to_bytes(&setup)).unwrap();
        let stream = &back.get("streams").and_then(Value::as_array).unwrap()[0];
        let int = |key: &str| stream.get(key).and_then(Value::as_i64);
        assert_eq!(int("type"), Some(96));
        assert_eq!(int("ct"), Some(1));
        assert_eq!(int("audioFormat"), Some(0x800));
        assert_eq!(int("sr"), Some(44_100));
        assert_eq!(int("spf"), Some(352));
        assert_eq!(int("latencyMin"), Some(4410));
        assert_eq!(int("latencyMax"), Some(88_200));
        assert_eq!(int("controlPort"), Some(50611));
        assert_eq!(int("streamConnectionID"), Some(0xDEAD_BEEF));
        assert_eq!(
            stream.get("shk").and_then(Value::as_data),
            Some(&[7u8; 32][..])
        );
        assert_eq!(stream.get("isMedia").and_then(Value::as_bool), Some(true));
    }

    #[test]
    fn reads_stream_info_from_the_reply() {
        let reply = Value::dict([(
            "streams",
            vec![Value::dict([
                ("dataPort", 60001.into()),
                ("controlPort", 60002.into()),
                ("arrivalToRenderLatencyMs", 70.into()),
                ("type", 96.into()),
            ])]
            .into(),
        )]);
        assert_eq!(
            stream_info(&reply).unwrap(),
            StreamInfo {
                data_port: 60001,
                control_port: 60002,
                render_latency_ms: Some(70),
            }
        );
    }

    #[test]
    fn rejects_replies_without_usable_ports() {
        assert!(stream_info(&Value::dict([])).is_err());
        assert!(stream_info(&Value::dict([("streams", Vec::<Value>::new().into())])).is_err());
        let zero = Value::dict([("eventPort", 0.into())]);
        assert!(port(&zero, "eventPort").is_err());
        let huge = Value::dict([("eventPort", 70_000.into())]);
        assert!(port(&huge, "eventPort").is_err());
        assert!(port(&Value::dict([]), "eventPort").is_err());
        let fine = Value::dict([("eventPort", 49152.into())]);
        assert_eq!(port(&fine, "eventPort").unwrap(), 49152);
    }

    #[test]
    fn uuid_has_the_standard_shape() {
        let text = format_uuid([0xAB; 16]);
        assert_eq!(text, "ABABABAB-ABAB-4BAB-ABAB-ABABABABABAB");
        let zero = format_uuid([0; 16]);
        assert_eq!(zero, "00000000-0000-4000-8000-000000000000");
    }

    // ---- 下面的测试对着一个假音箱走完整个会话流程 ----
    //
    // 假音箱用明文说 RTSP（跳过配对），按真机的规矩行事：收到第一段 SETUP 后先来对时，
    // 得到应答才回复；记录收到的每个请求，供测试核对顺序和内容。

    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::thread::JoinHandle;

    use loopcast_proto::rtsp;

    const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    struct FakeSpeaker {
        addr: SocketAddr,
        /// 假音箱的音频端口和控制端口。
        audio: UdpSocket,
        sync: UdpSocket,
        thread: JoinHandle<Vec<rtsp::Message>>,
    }

    /// `answer_stream_setup` 为假时，假音箱既不来对时，也不回第二段 SETUP：
    /// 模拟对时包被防火墙拦住的情形。
    fn fake_speaker(answer_stream_setup: bool) -> FakeSpeaker {
        let control = TcpListener::bind((LOCALHOST, 0)).unwrap();
        let events = TcpListener::bind((LOCALHOST, 0)).unwrap();
        let udp = UdpSocket::bind((LOCALHOST, 0)).unwrap();
        udp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let addr = control.local_addr().unwrap();
        let event_port = events.local_addr().unwrap().port();
        let audio = UdpSocket::bind((LOCALHOST, 0)).unwrap();
        let sync = UdpSocket::bind((LOCALHOST, 0)).unwrap();
        for socket in [&audio, &sync] {
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
        }
        let data_port = audio.local_addr().unwrap().port();
        let control_port = sync.local_addr().unwrap().port();

        let thread = std::thread::spawn(move || {
            let _events = events; // 保持监听，直到会话结束
            let (mut stream, _) = control.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut inbox = Vec::new();
            let mut seen: Vec<rtsp::Message> = Vec::new();
            while let Some(message) = read_request(&mut stream, &mut inbox) {
                let method = message.start_line.split(' ').next().unwrap().to_string();
                let setups = seen
                    .iter()
                    .filter(|earlier| earlier.start_line.starts_with("SETUP "))
                    .count();
                let body = match (method.as_str(), setups) {
                    ("GET", _) => Some(Value::dict([("name", "假音箱".into())])),
                    ("SETUP", 0) => {
                        let setup = bplist::parse(&message.body).unwrap();
                        if answer_stream_setup {
                            let timing_port =
                                setup.get("timingPort").and_then(Value::as_i64).unwrap();
                            let mut request = [0u8; 32];
                            request[..4].copy_from_slice(&[0x80, 0xD2, 0x00, 0x07]);
                            udp.send_to(&request, (LOCALHOST, timing_port as u16))
                                .unwrap();
                            let mut reply = [0u8; 64];
                            let (len, _) = udp.recv_from(&mut reply).expect("对时请求应该得到应答");
                            assert_eq!((len, reply[1]), (32, 0xD3));
                        }
                        Some(Value::dict([("eventPort", event_port.into())]))
                    }
                    ("SETUP", _) if !answer_stream_setup => {
                        seen.push(message);
                        continue; // 不回复，等对方超时
                    }
                    ("SETUP", _) => Some(Value::dict([(
                        "streams",
                        vec![Value::dict([
                            ("dataPort", data_port.into()),
                            ("controlPort", control_port.into()),
                            ("arrivalToRenderLatencyMs", 70.into()),
                        ])]
                        .into(),
                    )])),
                    _ => None,
                };
                let cseq = message.header("CSeq").unwrap().to_string();
                let mut reply =
                    format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nServer: AirTunes/0\r\n");
                let body = body
                    .map(|value| bplist::to_bytes(&value))
                    .unwrap_or_default();
                if !body.is_empty() {
                    reply.push_str(&format!("Content-Length: {}\r\n", body.len()));
                }
                reply.push_str("\r\n");
                stream.write_all(reply.as_bytes()).unwrap();
                stream.write_all(&body).unwrap();
                seen.push(message);
            }
            seen
        });
        FakeSpeaker {
            addr,
            audio,
            sync,
            thread,
        }
    }

    /// 读一个完整的请求；连接关闭时返回 `None`。
    fn read_request(stream: &mut TcpStream, inbox: &mut Vec<u8>) -> Option<rtsp::Message> {
        let mut buffer = [0u8; 4096];
        loop {
            if let Some((message, used)) = rtsp::parse_message(inbox).unwrap() {
                inbox.drain(..used);
                return Some(message);
            }
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return None,
                Ok(count) => inbox.extend_from_slice(&buffer[..count]),
            }
        }
    }

    fn test_options() -> SessionOptions {
        SessionOptions {
            timing_port: 0,
            control_port: 0,
            ..SessionOptions::default()
        }
    }

    fn methods(seen: &[rtsp::Message]) -> Vec<&str> {
        seen.iter()
            .map(|message| message.start_line.split(' ').next().unwrap())
            .collect()
    }

    #[test]
    fn whole_session_against_a_fake_speaker() {
        let speaker = fake_speaker(true);
        let connection = Connection::connect(speaker.addr).unwrap();
        let mut steps = Vec::new();
        let mut session =
            Session::establish(connection, speaker.addr, &[9; 64], test_options(), |step| {
                steps.push(step.to_string())
            })
            .unwrap();

        assert_eq!(steps.len(), 5);
        assert_eq!(
            session.stream(),
            &StreamInfo {
                data_port: speaker.audio.local_addr().unwrap().port(),
                control_port: speaker.sync.local_addr().unwrap().port(),
                render_latency_ms: Some(70),
            }
        );
        assert_eq!(
            session.info().get("name").and_then(Value::as_str),
            Some("假音箱")
        );
        assert_eq!(session.timing().answered(), 1);
        assert_eq!(session.drain_control(), 0);

        session.record(7, 99).unwrap();
        session.feedback().unwrap();
        session.set_volume(-20.0).unwrap();
        session.teardown().unwrap();

        let seen = speaker.thread.join().unwrap();
        assert_eq!(
            methods(&seen),
            [
                "GET",
                "SETUP",
                "SETUP",
                "RECORD",
                "FLUSH",
                "POST",
                "SET_PARAMETER",
                "TEARDOWN"
            ]
        );

        // 每个请求都带递增的 CSeq、会话头部和像苹果软件的 User-Agent。
        for (index, message) in seen.iter().enumerate() {
            assert_eq!(message.header("CSeq"), Some(index.to_string().as_str()));
            assert_eq!(message.header("User-Agent"), Some("AirPlay/550.10"));
            assert_eq!(message.header("DACP-ID").map(str::len), Some(16));
            assert_eq!(message.header("Client-Instance"), message.header("DACP-ID"));
            assert!(message.header("Active-Remote").is_some());
        }

        // 第一段 SETUP 声明 NTP 对时；第二段描述实时 PCM 流，并带上我们的控制端口。
        let first = bplist::parse(&seen[1].body).unwrap();
        assert_eq!(
            first.get("timingProtocol").and_then(Value::as_str),
            Some("NTP")
        );
        assert_eq!(
            first
                .get("sessionUUID")
                .and_then(Value::as_str)
                .map(str::len),
            Some(36)
        );
        let second = bplist::parse(&seen[2].body).unwrap();
        let stream = &second.get("streams").and_then(Value::as_array).unwrap()[0];
        assert_eq!(stream.get("type").and_then(Value::as_i64), Some(96));
        assert_eq!(
            stream.get("shk").and_then(Value::as_data).map(<[u8]>::len),
            Some(32)
        );
        assert!(stream.get("controlPort").and_then(Value::as_i64).unwrap() > 0);
        assert_eq!(seen[2].header("Content-Type"), Some(BPLIST));

        // 两段 SETUP、RECORD、FLUSH、TEARDOWN 用同一个 rtsp:// 地址。
        let uri = seen[1].start_line.split(' ').nth(1).unwrap();
        assert!(uri.starts_with("rtsp://127.0.0.1/"));
        for index in [2, 3, 4, 7] {
            assert_eq!(seen[index].start_line.split(' ').nth(1), Some(uri));
        }
        assert_eq!(seen[4].header("RTP-Info"), Some("seq=7;rtptime=99"));
        assert_eq!(seen[4].header("Range"), Some("npt=0-"));
        assert_eq!(seen[5].start_line, "POST /feedback RTSP/1.0");
        assert_eq!(seen[6].body, b"volume: -20.000000");
        assert_eq!(seen[7].header("Session"), Some("0"));
    }

    #[test]
    fn playback_matches_what_setup_and_flush_announced() {
        use loopcast_proto::rtp::PcmPacket;

        /// 给出若干包静音。
        struct Silence(usize);

        impl PcmSource for Silence {
            fn fill(&mut self, packet: &mut PcmPacket) -> bool {
                if self.0 == 0 {
                    return false;
                }
                self.0 -= 1;
                packet.fill(0);
                true
            }
        }

        let speaker = fake_speaker(true);
        let connection = Connection::connect(speaker.addr).unwrap();
        let mut session =
            Session::establish(connection, speaker.addr, &[9; 64], test_options(), |_| {}).unwrap();

        // 延迟 16 毫秒 = 706 帧，音源播完后要补 3 包静音。
        let delay = Duration::from_millis(16);
        let pump = session.play(Box::new(Silence(10)), delay).unwrap();
        let mut buffer = [0u8; 2048];
        let (len, _) = speaker.sync.recv_from(&mut buffer).unwrap();
        let sync = buffer[..len].to_vec();
        let (len, _) = speaker.audio.recv_from(&mut buffer).unwrap();
        let first = buffer[..len].to_vec();
        let stats = pump.join().unwrap();
        session.teardown().unwrap();
        let seen = speaker.thread.join().unwrap();

        assert_eq!(
            methods(&seen),
            ["GET", "SETUP", "SETUP", "RECORD", "FLUSH", "TEARDOWN"]
        );
        assert_eq!(stats.packets_sent + stats.skipped_packets, 13);
        assert_eq!(sync[..2], [0x90, 0xD4]);
        assert_eq!(first[1], 0xE0);

        // FLUSH 里说的序号和时间戳，就是第一个音频包实际带的。
        let sequence = u16::from_be_bytes([first[2], first[3]]);
        let rtp_time = u32::from_be_bytes(first[4..8].try_into().unwrap());
        assert_eq!(rtp_time, frames(delay));
        assert_eq!(
            seen[4].header("RTP-Info"),
            Some(format!("seq={sequence};rtptime={rtp_time}").as_str())
        );

        // 音频包的 SSRC 就是第二段 SETUP 里的 streamConnectionID。
        let ssrc = u32::from_be_bytes(first[8..12].try_into().unwrap());
        let setup = bplist::parse(&seen[2].body).unwrap();
        let stream = &setup.get("streams").and_then(Value::as_array).unwrap()[0];
        assert_eq!(
            stream.get("streamConnectionID").and_then(Value::as_i64),
            Some(i64::from(ssrc))
        );
    }

    #[test]
    fn dropping_a_session_still_sends_teardown() {
        let speaker = fake_speaker(true);
        let connection = Connection::connect(speaker.addr).unwrap();
        let session =
            Session::establish(connection, speaker.addr, &[9; 64], test_options(), |_| {}).unwrap();
        drop(session);
        let seen = speaker.thread.join().unwrap();
        assert_eq!(methods(&seen).last(), Some(&"TEARDOWN"));
    }

    #[test]
    fn silent_stream_setup_without_timing_is_reported_as_blocked() {
        let speaker = fake_speaker(false);
        let mut connection = Connection::connect(speaker.addr).unwrap();
        connection
            .set_response_timeout(Duration::from_millis(300))
            .unwrap();
        let result = Session::establish(connection, speaker.addr, &[9; 64], test_options(), |_| {});
        match result {
            Err(Error::TimingBlocked { port, peer }) => {
                assert_ne!(port, 0);
                assert_eq!(peer, LOCALHOST);
            }
            Err(other) => panic!("期待 TimingBlocked，得到 {other}"),
            Ok(_) => panic!("期待失败"),
        }
        let seen = speaker.thread.join().unwrap();
        assert_eq!(methods(&seen), ["GET", "SETUP", "SETUP"]);
    }
}
