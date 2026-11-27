//! 音频的采集和处理：从声卡拿到系统正在播放的声音，变成发送端要的格式。
//!
//! 产出固定格式的音频：44.1kHz、16 位、立体声。这个 crate 不知道 AirPlay 的存在。
//!
//! 除了 [`loopback`] 里调用 Windows 接口的那一小块，其余模块都与平台无关、
//! 没有外部依赖，可以在任何系统上测试。
//!
//! | 模块 | 内容 |
//! | --- | --- |
//! | [`loopback`] | WASAPI loopback：采集默认输出设备正在播放的声音（仅 Windows） |
//! | [`decode`] | 声卡的原始字节 → 立体声浮点 |
//! | [`resample`] | 带窗 sinc 重采样，速率可微调 |
//! | [`drift`] | 漂移控制：根据缓冲水位算出速率修正量 |
//! | [`ring`] | 采集线程与发送线程之间的缓冲 |
//! | [`pipeline`] | 把上面几样串起来：重采样、转 16 位、写缓冲、调漂移 |
//! | [`wav`] | WAV 文件读写 |

pub mod decode;
pub mod drift;
pub mod loopback;
pub mod pipeline;
pub mod resample;
pub mod ring;
pub mod wav;

/// 输出采样率。
pub const SAMPLE_RATE: u32 = pipeline::OUTPUT_RATE;
/// 输出声道数。
pub const CHANNELS: u16 = 2;
