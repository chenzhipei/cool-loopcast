//! AirPlay 2 发送端里有 IO 的部分：网络、线程、时钟都在这里。
//!
//! 字节格式交给 `loopcast-proto`，密码学交给 `loopcast-crypto`，这个 crate 只管
//! "什么时候、往哪里、按什么顺序"发。
//!
//! 模块（详见 `docs/architecture.md` 第 3、4 节）：
//!
//! | 模块 | 内容 | 里程碑 |
//! | --- | --- | --- |
//! | [`discovery`] | mDNS 浏览，产出设备列表 | 已有 |
//! | [`control`] | TCP 控制连接：明文阶段和加密阶段 | 已有 |
//! | [`pairing`] | transient 配对流程 | 已有 |
//! | [`clock`] | 主时钟：单调时钟 ↔ NTP 时间 | 已有 |
//! | [`timing`] | 对时应答线程 | 已有 |
//! | [`events`] | 事件通道：应答音箱发来的请求 | 已有 |
//! | [`session`] | 会话：两段 SETUP、RECORD、保活、TEARDOWN | 已有 |
//! | [`pump`] | 发送泵线程：定时、封装、同步包、历史包缓存、重传 | 已有 |

pub mod clock;
pub mod control;
pub mod discovery;
pub mod events;
pub mod pairing;
pub mod pump;
pub mod session;
pub mod timing;

pub use loopcast_proto as proto;

use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;

/// 明文日志的出口：每收发一条完整的消息调用一次，参数是排好版的多行文本。
/// 几个线程（控制、事件、对时）会共用同一个出口。
pub type WireLog = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Debug)]
pub enum Error {
    /// 网络读写失败。
    Io(std::io::Error),
    /// 等了规定的时间没有结果；参数说明在等什么。
    Timeout(&'static str),
    /// 第二段 SETUP 没有回应，而且音箱的对时请求一个都没到：UDP 被拦住了。
    TimingBlocked { port: u16, peer: IpAddr },
    /// 音箱主动关闭了连接。HomePod 遇到不认识的请求时通常就是这样，不给原因。
    Closed,
    /// 音箱回了非 2xx 的状态码。
    Status {
        request: String,
        status: u16,
        reason: String,
    },
    /// 收到的数据不符合协议。
    Protocol(String),
    /// 配对握手失败。
    Pairing(String),
    /// mDNS 发现失败。
    Discovery(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(error) => write!(f, "网络错误：{error}"),
            Error::Timeout(what) => write!(f, "超时：{what}"),
            Error::TimingBlocked { port, peer } => write!(
                f,
                "音箱没有回应第二段 SETUP，而且它的对时请求一个都没有到达本机。\n\
                 多半是 Windows 防火墙拦住了从 {peer} 发往本机 UDP {port} 端口的包。\n\
                 请确认网络类型是\"专用\"，并在防火墙里允许 loopcast.exe 接收专用网络的连接。"
            ),
            Error::Closed => f.write_str("音箱关闭了连接"),
            Error::Status {
                request,
                status,
                reason,
            } => write!(f, "{request} 被拒绝：{status} {reason}"),
            Error::Protocol(what) => write!(f, "协议错误：{what}"),
            Error::Pairing(what) => write!(f, "配对失败：{what}"),
            Error::Discovery(what) => write!(f, "设备发现失败：{what}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        use std::io::ErrorKind;
        match error.kind() {
            // 阻塞 socket 读超时：Windows 报 TimedOut，其他系统报 WouldBlock。
            ErrorKind::TimedOut | ErrorKind::WouldBlock => Error::Timeout("等待音箱回应"),
            _ => Error::Io(error),
        }
    }
}

impl From<proto::rtsp::ParseError> for Error {
    fn from(error: proto::rtsp::ParseError) -> Self {
        Error::Protocol(error.to_string())
    }
}

impl From<proto::frame::FrameError> for Error {
    fn from(error: proto::frame::FrameError) -> Self {
        Error::Protocol(error.to_string())
    }
}

impl From<proto::bplist::Error> for Error {
    fn from(error: proto::bplist::Error) -> Self {
        Error::Protocol(error.to_string())
    }
}

impl From<proto::tlv8::Truncated> for Error {
    fn from(error: proto::tlv8::Truncated) -> Self {
        Error::Protocol(error.to_string())
    }
}
