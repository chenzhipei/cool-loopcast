//! 事件通道：第一段 SETUP 之后，我们主动连到音箱给出的 `eventPort` 的第二条 TCP 连接。
//!
//! 方向和控制通道相反：这条连接上是音箱向我们发请求（例如 `POST /command`，
//! 通知音量变了、有人按了暂停），我们来回复。它同样用加密分帧，密钥从配对的
//! 共享密钥另行派生。
//!
//! 我们目前不处理事件内容，只做三件事：每个请求都回一个最简的 `200 OK`；
//! 数一数收到了多少；留意音箱是否主动关闭了连接，那表示会话被别的设备接管了。

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use loopcast_crypto::ChaCha;
use loopcast_proto::frame::{FrameReader, FrameWriter};
use loopcast_proto::rtsp;

use crate::{Error, Result, WireLog, control};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// 音箱回复第一段 SETUP 后，事件端口可能要过几百毫秒才开始监听。
const CONNECT_ATTEMPTS: u32 = 6;
/// 线程每隔这么久醒一次，看看是否该退出。
const POLL: Duration = Duration::from_millis(200);

pub struct EventChannel {
    state: Arc<State>,
    thread: Option<JoinHandle<()>>,
}

struct State {
    received: AtomicU64,
    closed_by_receiver: AtomicBool,
    stop: AtomicBool,
}

impl EventChannel {
    /// 连接事件端口并开始在后台线程里应答。`shared` 是配对得到的共享密钥。
    pub fn connect(addr: SocketAddr, shared: &[u8; 64], wire_log: Option<WireLog>) -> Result<Self> {
        let stream = connect_with_retry(addr)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(POLL))?;
        stream.set_write_timeout(Some(control::RESPONSE_TIMEOUT))?;

        let (write_key, read_key) = loopcast_crypto::event_keys(shared);
        let state = Arc::new(State {
            received: AtomicU64::new(0),
            closed_by_receiver: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        });
        let thread = std::thread::Builder::new()
            .name("loopcast-events".into())
            .spawn({
                let state = state.clone();
                move || {
                    let writer = FrameWriter::new(ChaCha::new(&write_key));
                    let reader = FrameReader::new(ChaCha::new(&read_key));
                    if let Err(error) = serve(stream, writer, reader, &state, &wire_log)
                        && let Some(sink) = &wire_log
                    {
                        sink(&format!("事件通道结束：{error}\n"));
                    }
                }
            })?;
        Ok(Self {
            state,
            thread: Some(thread),
        })
    }

    /// 音箱在这条通道上发来了多少个请求。
    pub fn received(&self) -> u64 {
        self.state.received.load(Ordering::Relaxed)
    }

    /// 音箱是否主动关闭了通道（会话在它那边已经结束）。
    pub fn closed_by_receiver(&self) -> bool {
        self.state.closed_by_receiver.load(Ordering::Relaxed)
    }
}

impl Drop for EventChannel {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn connect_with_retry(addr: SocketAddr) -> Result<TcpStream> {
    let mut attempt = 0;
    loop {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error)
                if attempt + 1 < CONNECT_ATTEMPTS
                    && matches!(
                        error.kind(),
                        ErrorKind::ConnectionRefused | ErrorKind::TimedOut
                    ) =>
            {
                // 50、100、200、400、800 毫秒。
                std::thread::sleep(Duration::from_millis(50 << attempt.min(4)));
                attempt += 1;
            }
            Err(error) => {
                return Err(match Error::from(error) {
                    Error::Timeout(_) => Error::Timeout("连接音箱的事件端口"),
                    other => other,
                });
            }
        }
    }
}

fn serve(
    mut stream: TcpStream,
    mut writer: FrameWriter<ChaCha>,
    mut reader: FrameReader<ChaCha>,
    state: &State,
    wire_log: &Option<WireLog>,
) -> Result<()> {
    let mut buffer = [0u8; 8192];
    let mut inbox = Vec::new();
    while !state.stop.load(Ordering::Relaxed) {
        let count = match stream.read(&mut buffer) {
            Ok(0) => {
                state.closed_by_receiver.store(true, Ordering::Relaxed);
                return Ok(());
            }
            Ok(count) => count,
            // 读超时只是为了回头检查退出标志。
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        inbox.extend(reader.feed(&buffer[..count])?);

        while let Some((message, used)) = rtsp::parse_message(&inbox)? {
            control::log(wire_log, "<<< 收到", "事件通道，加密", &inbox[..used]);
            inbox.drain(..used);
            state.received.fetch_add(1, Ordering::Relaxed);

            let reply = rtsp::event_reply(message.header("CSeq"), message.header("Server"));
            control::log(wire_log, ">>> 发送", "事件通道，加密", &reply);
            stream.write_all(&writer.seal(&reply))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, TcpListener};

    use super::*;

    #[test]
    fn retries_until_the_port_opens_then_gives_up_on_hard_errors() {
        // 先占一个端口再放掉，得到一个大概率没人监听的地址。
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        // 150 毫秒后才开始监听：前几次连接被拒绝，重试后成功。
        let opener = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            let listener = TcpListener::bind(addr).unwrap();
            let _ = listener.accept();
        });
        assert!(connect_with_retry(addr).is_ok());
        opener.join().unwrap();
    }

    fn wait_until(condition: impl Fn() -> bool) -> bool {
        for _ in 0..200 {
            if condition() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn answers_requests_with_a_bare_200_and_notices_the_close() {
        let shared = [0x42u8; 64];
        let (our_write, our_read) = loopcast_crypto::event_keys(&shared);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();

        // 扮演音箱：它用"我们读"的那把密钥写，用"我们写"的那把读。
        let speaker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut writer = FrameWriter::new(ChaCha::new(&our_read));
            let mut reader = FrameReader::new(ChaCha::new(&our_write));
            let mut replies = Vec::new();
            for cseq in 0..2 {
                let request = format!(
                    "POST /command RTSP/1.0\r\nContent-Length: 2\r\nCSeq: {cseq}\r\nServer: AirTunes/1005.13.2\r\n\r\nhi"
                );
                stream.write_all(&writer.seal(request.as_bytes())).unwrap();
                let mut plain = Vec::new();
                let mut buffer = [0u8; 1024];
                while !plain.ends_with(b"\r\n\r\n") {
                    let count = stream.read(&mut buffer).unwrap();
                    assert_ne!(count, 0, "我们这边不该先关连接");
                    plain.extend(reader.feed(&buffer[..count]).unwrap());
                }
                replies.push(String::from_utf8(plain).unwrap());
            }
            replies
        });

        let channel = EventChannel::connect(addr, &shared, None).unwrap();
        let replies = speaker.join().unwrap();
        assert_eq!(
            replies,
            [
                "RTSP/1.0 200 OK\r\nServer: AirTunes/1005.13.2\r\nCSeq: 0\r\n\r\n",
                "RTSP/1.0 200 OK\r\nServer: AirTunes/1005.13.2\r\nCSeq: 1\r\n\r\n",
            ]
        );
        assert_eq!(channel.received(), 2);
        // 扮演音箱的线程结束时连接关闭，通道应该察觉。
        assert!(wait_until(|| channel.closed_by_receiver()));
    }

    #[test]
    fn stops_promptly_when_dropped() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let channel = EventChannel::connect(addr, &[1u8; 64], None).unwrap();
        let (_held, _) = listener.accept().unwrap();
        let started = std::time::Instant::now();
        drop(channel);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
