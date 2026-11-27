//! AirPlay 2 发送端协议的纯计算部分。
//!
//! 这个 crate 的规矩：不开 socket、不起线程、不读时钟。输入字节和参数，
//! 输出字节和结构体。这样每一块都能用单元测试对着已知向量验证，不需要 HomePod。
//!
//! SRP 和密钥派生要用外部的密码学库，放在 `loopcast-crypto` 里。
//!
//! 模块（详见 `docs/architecture.md` 第 3 节）：
//!
//! | 模块 | 内容 | 里程碑 |
//! | --- | --- | --- |
//! | [`features`] | mDNS TXT 里的 features 位 | 已有 |
//! | [`tlv8`] | 配对消息的 TLV8 编解码 | 已有 |
//! | [`frame`] | 控制通道的加密分帧（加解密本身由外部提供） | 已有 |
//! | [`rtsp`] | 请求编码、消息解析、明文日志的排版 | 已有 |
//! | [`bplist`] | 二进制 plist 读写 | 已有 |
//! | [`rtp`] | 音频包、同步包、重传请求与应答 | 已有 |
//! | [`ntp`] | NTP 时间戳、对时请求与应答 | 已有 |

pub mod bplist;
pub mod features;
pub mod frame;
pub mod ntp;
pub mod rtp;
pub mod rtsp;
pub mod tlv8;
