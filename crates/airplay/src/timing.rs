//! 对时应答：音箱来问时间，我们回答。
//!
//! 第一段 SETUP 里我们声明 `timingProtocol: NTP` 和本机的对时端口，音箱随即开始
//! 向这个端口发对时请求。两点要紧：
//!
//! - 必须在发第一段 SETUP 之前就开始监听。
//! - **音箱在对时请求得到应答之前不会回复第二段 SETUP，也不报错，只是挂住。**
//!   Windows 防火墙拦掉这些 UDP 包时，现象就是第二段 SETUP 超时。
//!
//! 正常情况下音箱大约每秒问一次，所以"多久没来问了"也能当作会话是否还活着的信号。

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use loopcast_proto::{ntp, rtsp};

use crate::{Result, WireLog, clock};

/// 线程每隔这么久醒一次，看看是否该退出。
const POLL: Duration = Duration::from_millis(200);

pub struct TimingResponder {
    port: u16,
    state: Arc<State>,
    thread: Option<JoinHandle<()>>,
}

struct State {
    answered: AtomicU64,
    last_request: Mutex<Option<Instant>>,
    stop: AtomicBool,
}

impl TimingResponder {
    /// 在 `local_ip` 上监听 `preferred_port`（被占用时退到任意空闲端口），
    /// 只应答来自 `peer` 的请求。
    pub fn bind(
        local_ip: IpAddr,
        preferred_port: u16,
        peer: IpAddr,
        wire_log: Option<WireLog>,
    ) -> Result<Self> {
        let socket = bind_udp(local_ip, preferred_port)?;
        socket.set_read_timeout(Some(POLL))?;
        let port = socket.local_addr()?.port();
        let state = Arc::new(State {
            answered: AtomicU64::new(0),
            last_request: Mutex::new(None),
            stop: AtomicBool::new(false),
        });
        let thread = std::thread::Builder::new()
            .name("loopcast-timing".into())
            .spawn({
                let state = state.clone();
                move || serve(socket, peer, &state, wire_log)
            })?;
        Ok(Self {
            port,
            state,
            thread: Some(thread),
        })
    }

    /// 实际监听的端口，要写进第一段 SETUP。
    pub fn port(&self) -> u16 {
        self.port
    }

    /// 已经应答了多少个对时请求。
    pub fn answered(&self) -> u64 {
        self.state.answered.load(Ordering::Relaxed)
    }

    /// 距离音箱上一次来对时过了多久；还没来过时为 `None`。
    pub fn since_last_request(&self) -> Option<Duration> {
        let last = *self
            .state
            .last_request
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        last.map(|instant| instant.elapsed())
    }
}

impl Drop for TimingResponder {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve(socket: UdpSocket, peer: IpAddr, state: &State, wire_log: Option<WireLog>) {
    let mut buffer = [0u8; 128];
    while !state.stop.load(Ordering::Relaxed) {
        let (len, from) = match socket.recv_from(&mut buffer) {
            Ok(received) => received,
            // 超时只是为了回头检查退出标志。
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            // Windows 会把对端的 ICMP 错误报成接收失败。忽略，但别空转。
            Err(_) => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
        };
        // 尽早取时间：应答里的时间戳越接近真正收到的时刻，音箱算出的偏差越准。
        let now = clock::ntp_now();
        if from.ip() != peer {
            continue;
        }
        let Some(reply) = ntp::timing_reply(&buffer[..len], now) else {
            continue;
        };
        if socket.send_to(&reply, from).is_err() {
            continue;
        }
        *state
            .last_request
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
        let total = state.answered.fetch_add(1, Ordering::Relaxed) + 1;
        if total == 1
            && let Some(sink) = &wire_log
        {
            sink(&format!(
                "<<< 收到（对时端口，UDP，来自 {from}）第一个对时请求\n{}\n>>> 发送（对时端口，UDP）应答\n{}\n",
                rtsp::hex_preview(&buffer[..len], 64),
                rtsp::hex_preview(&reply, 64),
            ));
        }
    }
}

/// 优先绑定指定端口（方便防火墙规则写死端口），不行就让系统挑一个。
pub(crate) fn bind_udp(local_ip: IpAddr, preferred_port: u16) -> std::io::Result<UdpSocket> {
    if preferred_port != 0
        && let Ok(socket) = UdpSocket::bind(SocketAddr::new(local_ip, preferred_port))
    {
        return Ok(socket);
    }
    UdpSocket::bind(SocketAddr::new(local_ip, 0))
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    /// 应答是先发出、后计数的，所以收到应答的那一刻计数可能还没加上，稍等一下。
    fn wait_for_answered(responder: &TimingResponder, expected: u64) {
        for _ in 0..200 {
            if responder.answered() == expected {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(responder.answered(), expected);
    }

    fn request() -> [u8; 32] {
        let mut packet = [0u8; 32];
        packet[..4].copy_from_slice(&[0x80, 0xD2, 0x00, 0x07]);
        packet[24..].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        packet
    }

    #[test]
    fn answers_timing_requests_from_the_peer() {
        let responder = TimingResponder::bind(LOCALHOST, 0, LOCALHOST, None).unwrap();
        assert_eq!(responder.answered(), 0);
        assert_eq!(responder.since_last_request(), None);

        let client = UdpSocket::bind((LOCALHOST, 0)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let before = clock::ntp_now();
        client
            .send_to(&request(), (LOCALHOST, responder.port()))
            .unwrap();
        let mut reply = [0u8; 64];
        let (len, _) = client.recv_from(&mut reply).unwrap();
        let after = clock::ntp_now();

        assert_eq!(len, 32);
        assert_eq!(reply[..4], [0x80, 0xD3, 0x00, 0x07]);
        assert_eq!(reply[8..16], [1, 2, 3, 4, 5, 6, 7, 8]);
        let stamped = u64::from_be_bytes(reply[16..24].try_into().unwrap());
        assert!(before <= stamped && stamped <= after);
        wait_for_answered(&responder, 1);
        assert!(responder.since_last_request().unwrap() < Duration::from_secs(2));
    }

    #[test]
    fn ignores_garbage_and_keeps_serving() {
        let responder = TimingResponder::bind(LOCALHOST, 0, LOCALHOST, None).unwrap();
        let client = UdpSocket::bind((LOCALHOST, 0)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let target = (LOCALHOST, responder.port());
        client.send_to(b"not a timing packet", target).unwrap();
        client.send_to(&request(), target).unwrap();
        let mut reply = [0u8; 64];
        assert_eq!(client.recv_from(&mut reply).unwrap().0, 32);
        wait_for_answered(&responder, 1);
    }

    #[test]
    fn falls_back_when_the_preferred_port_is_taken() {
        let taken = UdpSocket::bind((LOCALHOST, 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let socket = bind_udp(LOCALHOST, port).unwrap();
        assert_ne!(socket.local_addr().unwrap().port(), port);
    }

    #[test]
    fn stops_promptly_when_dropped() {
        let started = Instant::now();
        drop(TimingResponder::bind(LOCALHOST, 0, LOCALHOST, None).unwrap());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
