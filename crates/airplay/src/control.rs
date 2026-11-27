//! 到音箱的控制连接（TCP，通常是 7000 端口）。
//!
//! 一条连接先后有两个阶段：配对完成前是明文，之后切换到加密分帧。
//! 这里用阻塞 socket：发一个请求，等它的响应，再发下一个。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use loopcast_crypto::ChaCha;
use loopcast_proto::frame::{FrameReader, FrameWriter};
use loopcast_proto::rtsp::{self, Protocol, Request, Response};

use crate::{Error, Result, WireLog};

/// AirPlay 控制端口的惯例值。实际端口以 mDNS 的 SRV 记录为准。
pub const AIRPLAY_PORT: u16 = 7000;

/// 系统 27 的音箱会拒绝 User-Agent 不像苹果软件的请求（回 403）。
/// 取值与 pyatv 相同，已在 HomePod mini 27.2.1 上验证。
pub const USER_AGENT_RTSP: &str = "AirPlay/550.10";

/// 局域网里建立 TCP 连接应该很快；地址过期时尽早失败。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// 单个请求等响应的默认时间。
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Connection {
    stream: TcpStream,
    /// 配对完成后才有。两个方向各有自己的密钥和计数器。
    writer: Option<FrameWriter<ChaCha>>,
    reader: Option<FrameReader<ChaCha>>,
    /// 已收到（并已解密）但还没解析成响应的字节。
    inbox: Vec<u8>,
    cseq: u32,
    /// 每个 RTSP 请求都带上的头部，紧跟在 CSeq 后面。
    session_headers: Vec<(String, String)>,
    wire_log: Option<WireLog>,
}

impl Connection {
    pub fn connect(addr: SocketAddr) -> Result<Self> {
        let stream =
            TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(
                |error| match Error::from(error) {
                    Error::Timeout(_) => Error::Timeout("连接音箱"),
                    other => other,
                },
            )?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(RESPONSE_TIMEOUT))?;
        stream.set_write_timeout(Some(RESPONSE_TIMEOUT))?;
        Ok(Self {
            stream,
            writer: None,
            reader: None,
            inbox: Vec::new(),
            cseq: 0,
            session_headers: Vec::new(),
            wire_log: None,
        })
    }

    /// 打开明文日志：之后每条请求和响应都会在加密前、解密后交给 `log`。
    pub fn set_wire_log(&mut self, log: WireLog) {
        self.wire_log = Some(log);
    }

    /// 设置之后每个 RTSP 请求都带的头部（例如 `DACP-ID`、`Active-Remote`）。
    pub fn set_session_headers(&mut self, headers: Vec<(String, String)>) {
        self.session_headers = headers;
    }

    /// 改变等响应的时间上限，对之后的请求生效。
    pub fn set_response_timeout(&mut self, timeout: Duration) -> Result<()> {
        self.stream.set_read_timeout(Some(timeout))?;
        Ok(())
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.stream.local_addr()?)
    }

    pub fn peer_addr(&self) -> Result<SocketAddr> {
        Ok(self.stream.peer_addr()?)
    }

    /// 两个方向同时切换到加密分帧。配对完成后立即调用。
    pub fn enable_encryption(&mut self, write_key: &[u8; 32], read_key: &[u8; 32]) {
        self.writer = Some(FrameWriter::new(ChaCha::new(write_key)));
        self.reader = Some(FrameReader::new(ChaCha::new(read_key)));
    }

    pub fn is_encrypted(&self) -> bool {
        self.writer.is_some()
    }

    /// 发一个请求并等它的响应，不检查状态码。
    /// RTSP 请求会自动加上 `CSeq`（放在最前）、会话头部和 `User-Agent`。
    pub fn request(&mut self, mut request: Request) -> Result<Response> {
        if request.protocol == Protocol::Rtsp10 {
            let mut headers = vec![("CSeq".to_string(), self.cseq.to_string())];
            self.cseq += 1;
            headers.extend(self.session_headers.iter().cloned());
            headers.append(&mut request.headers);
            request.headers = headers;
            if !request.has_header("User-Agent") {
                request = request.header("User-Agent", USER_AGENT_RTSP);
            }
        }

        let plain = request.encode();
        let channel = if self.is_encrypted() {
            "控制通道，加密"
        } else {
            "控制通道，明文"
        };
        log(&self.wire_log, ">>> 发送", channel, &plain);
        let wire = match &mut self.writer {
            Some(writer) => writer.seal(&plain),
            None => plain,
        };
        self.stream.write_all(&wire)?;
        self.read_response(channel)
    }

    /// 同 [`request`](Self::request)，但状态码不是 2xx 时返回错误。
    pub fn request_ok(&mut self, request: Request) -> Result<Response> {
        let summary = request.summary();
        let response = self.request(request)?;
        if !response.is_success() {
            return Err(Error::Status {
                request: summary,
                status: response.status,
                reason: response.reason,
            });
        }
        Ok(response)
    }

    fn read_response(&mut self, channel: &str) -> Result<Response> {
        let mut buffer = [0u8; 8192];
        loop {
            if let Some((response, used)) = rtsp::parse_response(&self.inbox)? {
                log(&self.wire_log, "<<< 收到", channel, &self.inbox[..used]);
                self.inbox.drain(..used);
                return Ok(response);
            }
            let count = self.stream.read(&mut buffer)?;
            if count == 0 {
                return Err(Error::Closed);
            }
            match &mut self.reader {
                Some(reader) => {
                    let plain = reader.feed(&buffer[..count])?;
                    self.inbox.extend_from_slice(&plain);
                }
                None => self.inbox.extend_from_slice(&buffer[..count]),
            }
        }
    }
}

/// 把一条完整的消息排版后交给明文日志。
pub(crate) fn log(wire_log: &Option<WireLog>, direction: &str, channel: &str, message: &[u8]) {
    if let Some(sink) = wire_log {
        sink(&format!(
            "{direction}（{channel}）\n{}",
            rtsp::dump(message)
        ));
    }
}
