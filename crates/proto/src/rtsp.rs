//! 控制通道上的文本协议：请求的编码和响应的解析。
//!
//! 同一条 TCP 连接上先后跑两种写法：配对阶段是 `HTTP/1.1`，之后是 `RTSP/1.0`。
//! 两者的格式相同（起始行、若干头部、空行、可选的正文），区别只在起始行里的
//! 协议名，所以用同一套代码处理。

use std::fmt::Write as _;

use crate::bplist;

/// 头部最多这么长；超过就认为对端不正常。
const MAX_HEAD: usize = 64 * 1024;
/// 正文最多这么长。控制消息都是很小的 plist。
const MAX_BODY: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Http11,
    Rtsp10,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Http11 => "HTTP/1.1",
            Protocol::Rtsp10 => "RTSP/1.0",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub uri: String,
    pub protocol: Protocol,
    /// 按发送顺序排列。
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn new(method: &str, uri: &str, protocol: Protocol) -> Self {
        Self {
            method: method.into(),
            uri: uri.into(),
            protocol,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// 追加一个头部。
    pub fn header(mut self, name: &str, value: impl ToString) -> Self {
        self.headers.push((name.into(), value.to_string()));
        self
    }

    /// 设置正文及其 Content-Type。Content-Length 在编码时自动加。
    pub fn body(mut self, content_type: &str, body: Vec<u8>) -> Self {
        self.headers
            .push(("Content-Type".into(), content_type.into()));
        self.body = body;
        self
    }

    pub fn has_header(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case(name))
    }

    /// 用在日志和报错里，例如 `POST /pair-setup`。
    pub fn summary(&self) -> String {
        format!("{} {}", self.method, self.uri)
    }

    /// 线路上的字节。正文为空时不带 Content-Length。
    pub fn encode(&self) -> Vec<u8> {
        let mut head = format!(
            "{} {} {}\r\n",
            self.method,
            self.uri,
            self.protocol.as_str()
        );
        for (name, value) in &self.headers {
            let _ = write!(head, "{name}: {value}\r\n");
        }
        if !self.body.is_empty() {
            let _ = write!(head, "Content-Length: {}\r\n", self.body.len());
        }
        head.push_str("\r\n");
        let mut out = head.into_bytes();
        out.extend_from_slice(&self.body);
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// 按名字取头部，不区分大小写。
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    HeadTooLarge,
    BodyTooLarge,
    /// 起始行或头部不是预期的格式。
    Malformed(&'static str),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::HeadTooLarge => f.write_str("响应头部过长"),
            ParseError::BodyTooLarge => f.write_str("响应正文过长"),
            ParseError::Malformed(what) => write!(f, "响应格式不对：{what}"),
        }
    }
}

impl std::error::Error for ParseError {}

/// 一条还没解释起始行的消息：请求和响应都长这样。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub start_line: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Message {
    /// 按名字取头部，不区分大小写。
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }
}

fn find_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// 从 `data` 开头切出一条完整的消息，返回它和用掉的字节数。
/// 数据还不够时返回 `Ok(None)`，调用方再读一些接着试。
pub fn parse_message(data: &[u8]) -> Result<Option<(Message, usize)>, ParseError> {
    let Some(head_end) = data.windows(4).position(|window| window == b"\r\n\r\n") else {
        if data.len() > MAX_HEAD {
            return Err(ParseError::HeadTooLarge);
        }
        return Ok(None);
    };
    if head_end > MAX_HEAD {
        return Err(ParseError::HeadTooLarge);
    }
    let head = std::str::from_utf8(&data[..head_end])
        .map_err(|_| ParseError::Malformed("头部不是 UTF-8"))?;
    let mut lines = head.split("\r\n");
    let start_line = lines.next().unwrap_or_default().to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect();

    let body_len = match find_header(&headers, "Content-Length") {
        Some(text) => text
            .parse::<usize>()
            .map_err(|_| ParseError::Malformed("Content-Length 不是数字"))?,
        None => 0,
    };
    if body_len > MAX_BODY {
        return Err(ParseError::BodyTooLarge);
    }
    let body_start = head_end + 4;
    let body_end = body_start + body_len;
    if data.len() < body_end {
        return Ok(None);
    }
    let message = Message {
        start_line,
        headers,
        body: data[body_start..body_end].to_vec(),
    };
    Ok(Some((message, body_end)))
}

/// 从 `data` 开头解析一个完整的响应，返回它和用掉的字节数。
/// 数据还不够时返回 `Ok(None)`。
pub fn parse_response(data: &[u8]) -> Result<Option<(Response, usize)>, ParseError> {
    let Some((message, used)) = parse_message(data)? else {
        return Ok(None);
    };
    // 起始行：`RTSP/1.0 200 OK`。
    let mut start = message.start_line.splitn(3, ' ');
    let protocol = start.next().unwrap_or_default();
    if !protocol.starts_with("RTSP/") && !protocol.starts_with("HTTP/") {
        return Err(ParseError::Malformed("起始行不是 RTSP 或 HTTP 响应"));
    }
    let status = start
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or(ParseError::Malformed("状态码不是数字"))?;
    let reason = start.next().unwrap_or_default().to_string();
    let response = Response {
        status,
        reason,
        headers: message.headers,
        body: message.body,
    };
    Ok(Some((response, used)))
}

/// 事件通道上给音箱的回复：只带 `Server` 和 `CSeq` 的 `200 OK`。
///
/// 事件通道是音箱向我们发请求的那条连接。多个项目的经验是这里不能加别的头
/// （比如 `Content-Length: 0`、`Audio-Latency`），否则有的接收端会"连上但没声"。
pub fn event_reply(cseq: Option<&str>, server: Option<&str>) -> Vec<u8> {
    let mut out = String::from("RTSP/1.0 200 OK\r\n");
    if let Some(server) = server {
        let _ = write!(out, "Server: {server}\r\n");
    }
    if let Some(cseq) = cseq {
        let _ = write!(out, "CSeq: {cseq}\r\n");
    }
    out.push_str("\r\n");
    out.into_bytes()
}

/// 把一条完整的消息（请求或响应）整理成便于阅读的多行文本，给明文日志用。
/// 头部原样输出；正文是二进制 plist 就展开，是文本就原样，否则输出十六进制。
pub fn dump(message: &[u8]) -> String {
    let (head, body) = match message.windows(4).position(|window| window == b"\r\n\r\n") {
        Some(end) => (&message[..end], &message[end + 4..]),
        None => (message, &[][..]),
    };
    let mut out = String::new();
    for line in String::from_utf8_lossy(head).split("\r\n") {
        out.push_str(line);
        out.push('\n');
    }
    if body.is_empty() {
        return out;
    }
    if let Ok(value) = bplist::parse(body) {
        let _ = writeln!(out, "[二进制 plist，{} 字节]\n{value}", body.len());
    } else if let Some(text) = printable(body) {
        let _ = writeln!(out, "[文本，{} 字节]\n{text}", body.len());
    } else {
        let _ = writeln!(
            out,
            "[二进制，{} 字节]\n{}",
            body.len(),
            hex_preview(body, 96)
        );
    }
    out
}

fn printable(body: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(body).ok()?;
    text.chars()
        .all(|c| !c.is_control() || c == '\r' || c == '\n' || c == '\t')
        .then_some(text)
}

/// 前 `limit` 个字节的十六进制，超出部分用省略号表示。
pub fn hex_preview(bytes: &[u8], limit: usize) -> String {
    let mut out = String::with_capacity(limit.min(bytes.len()) * 2 + 1);
    for byte in bytes.iter().take(limit) {
        let _ = write!(out, "{byte:02x}");
    }
    if bytes.len() > limit {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_pairing_request() {
        let wire = Request::new("POST", "/pair-setup", Protocol::Http11)
            .header("User-Agent", "AirPlay/320.20")
            .header("X-Apple-HKP", 4)
            .body("application/octet-stream", vec![1, 2, 3])
            .encode();
        assert_eq!(
            wire,
            b"POST /pair-setup HTTP/1.1\r\nUser-Agent: AirPlay/320.20\r\nX-Apple-HKP: 4\r\n\
              Content-Type: application/octet-stream\r\nContent-Length: 3\r\n\r\n\x01\x02\x03"
        );
    }

    #[test]
    fn empty_body_has_no_content_length() {
        let request = Request::new("GET", "/info", Protocol::Rtsp10).header("CSeq", 0);
        assert_eq!(request.encode(), b"GET /info RTSP/1.0\r\nCSeq: 0\r\n\r\n");
        assert_eq!(request.summary(), "GET /info");
        assert!(request.has_header("cseq"));
        assert!(!request.has_header("User-Agent"));
    }

    #[test]
    fn parses_response_with_body() {
        let wire = b"RTSP/1.0 200 OK\r\nContent-Length: 4\r\nServer: AirTunes/1005.13.2\r\nCSeq: 7\r\n\r\nabcdNEXT";
        let (response, used) = parse_response(wire).unwrap().unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.reason, "OK");
        assert_eq!(response.header("server"), Some("AirTunes/1005.13.2"));
        assert_eq!(response.header("CSEQ"), Some("7"));
        assert_eq!(response.body, b"abcd");
        assert!(response.is_success());
        assert_eq!(&wire[used..], b"NEXT");
    }

    #[test]
    fn parses_response_without_body_and_multiword_reason() {
        let wire =
            b"HTTP/1.1 470 Connection Authorization Required\r\nServer: AirTunes/1005.13.2\r\n\r\n";
        let (response, used) = parse_response(wire).unwrap().unwrap();
        assert_eq!(response.status, 470);
        assert_eq!(response.reason, "Connection Authorization Required");
        assert!(response.body.is_empty());
        assert!(!response.is_success());
        assert_eq!(used, wire.len());
    }

    #[test]
    fn incomplete_data_asks_for_more() {
        let wire = b"RTSP/1.0 200 OK\r\nContent-Length: 4\r\n\r\nabcd";
        for cut in 0..wire.len() {
            assert_eq!(parse_response(&wire[..cut]), Ok(None), "截到 {cut} 字节");
        }
        assert!(parse_response(wire).unwrap().is_some());
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(
            parse_response(b"hello world\r\n\r\n"),
            Err(ParseError::Malformed("起始行不是 RTSP 或 HTTP 响应"))
        );
        assert_eq!(
            parse_response(b"RTSP/1.0 abc OK\r\n\r\n"),
            Err(ParseError::Malformed("状态码不是数字"))
        );
        assert_eq!(
            parse_response(b"RTSP/1.0 200 OK\r\nContent-Length: x\r\n\r\n"),
            Err(ParseError::Malformed("Content-Length 不是数字"))
        );
        assert_eq!(
            parse_response(b"RTSP/1.0 200 OK\r\nContent-Length: 99999999\r\n\r\n"),
            Err(ParseError::BodyTooLarge)
        );
        assert_eq!(
            parse_response(&vec![b'a'; MAX_HEAD + 1]),
            Err(ParseError::HeadTooLarge)
        );
    }

    #[test]
    fn dump_shows_head_and_hex_body() {
        let wire = Request::new("POST", "/pair-setup", Protocol::Http11)
            .body("application/octet-stream", vec![0x00, 0x01, 0xff])
            .encode();
        let text = dump(&wire);
        assert!(
            text.starts_with("POST /pair-setup HTTP/1.1\nContent-Type: application/octet-stream\n")
        );
        assert!(text.contains("[二进制，3 字节]\n0001ff\n"));
    }

    #[test]
    fn dump_shows_text_body_and_handles_no_body() {
        let wire = Request::new("SET_PARAMETER", "rtsp://x/1", Protocol::Rtsp10)
            .body("text/parameters", b"volume: -20.000000".to_vec())
            .encode();
        assert!(dump(&wire).contains("[文本，18 字节]\nvolume: -20.000000\n"));
        assert_eq!(
            dump(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n"),
            "RTSP/1.0 200 OK\nCSeq: 1\n"
        );
    }

    #[test]
    fn parses_a_request_from_the_speaker() {
        let wire = b"POST /command RTSP/1.0\r\nContent-Length: 2\r\nCSeq: 3\r\nServer: AirTunes/1005.13.2\r\n\r\nhiMORE";
        let (message, used) = parse_message(wire).unwrap().unwrap();
        assert_eq!(message.start_line, "POST /command RTSP/1.0");
        assert_eq!(message.header("cseq"), Some("3"));
        assert_eq!(message.body, b"hi");
        assert_eq!(&wire[used..], b"MORE");
    }

    #[test]
    fn event_reply_is_bare() {
        assert_eq!(
            event_reply(Some("3"), Some("AirTunes/1005.13.2")),
            b"RTSP/1.0 200 OK\r\nServer: AirTunes/1005.13.2\r\nCSeq: 3\r\n\r\n"
        );
        assert_eq!(event_reply(None, None), b"RTSP/1.0 200 OK\r\n\r\n");
    }

    #[test]
    fn hex_preview_truncates() {
        assert_eq!(hex_preview(&[0xab, 0xcd, 0xef], 2), "abcd…");
        assert_eq!(hex_preview(&[0xab], 2), "ab");
    }
}
