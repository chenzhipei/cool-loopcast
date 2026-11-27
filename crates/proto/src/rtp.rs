//! 实时音频流（stream type 96）在 UDP 上的几种包。
//!
//! 发往音箱 **音频端口** 的音频包：
//!
//! ```text
//! 字节 0       0x80
//! 字节 1       0x60；一次播放的第一个包是 0xE0（marker 位）
//! 字节 2–3     序号，每包加 1
//! 字节 4–7     RTP 时间戳：这一包第一帧的帧序号，每包加 352
//! 字节 8–11    SSRC：这条流的标识
//! 之后         密文 + 16 字节认证标签
//! 最后 8 字节  加密这一包用的计数器（小端）
//! ```
//!
//! 加密是 ChaCha20-Poly1305：密钥是第二段 SETUP 里交给音箱的 `shk`，nonce 是
//! 4 个零字节加 8 字节小端计数器（每条流从 0 起，每包加 1），附加认证数据是头部的
//! 第 4–11 字节（时间戳和 SSRC）。
//!
//! 发往音箱 **控制端口** 的同步包（告诉音箱 RTP 时间戳和真实时间的对应关系），
//! 以及音箱从控制端口发回来的重传请求，见各自函数的说明。

use crate::frame::{Aead, counter_nonce};

pub const SAMPLE_RATE: u32 = 44_100;
pub const CHANNELS: usize = 2;
/// 每个音频包的帧数（一帧是左右声道各一个采样）。
pub const FRAMES_PER_PACKET: usize = 352;
/// 每个音频包的采样数。
pub const SAMPLES_PER_PACKET: usize = FRAMES_PER_PACKET * CHANNELS;

const HEADER_LEN: usize = 12;
const PAYLOAD_TYPE_AUDIO: u8 = 0x60;
const PAYLOAD_TYPE_SYNC: u8 = 0x54;
const PAYLOAD_TYPE_RETRANSMIT_REQUEST: u8 = 0x55;
const PAYLOAD_TYPE_RETRANSMIT_REPLY: u8 = 0x56;
const MARKER: u8 = 0x80;

/// 一个音频包里的采样：左右声道交错，16 位。
pub type PcmPacket = [i16; SAMPLES_PER_PACKET];

/// 采样转成线路上的字节：每个采样 2 字节，大端。
pub fn pcm_payload(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for sample in samples {
        out.extend_from_slice(&sample.to_be_bytes());
    }
    out
}

/// 音频包的 12 字节头部。
pub fn audio_header(first: bool, sequence: u16, rtp_time: u32, ssrc: u32) -> [u8; HEADER_LEN] {
    let mut header = [0u8; HEADER_LEN];
    header[0] = 0x80;
    header[1] = PAYLOAD_TYPE_AUDIO | if first { MARKER } else { 0 };
    header[2..4].copy_from_slice(&sequence.to_be_bytes());
    header[4..8].copy_from_slice(&rtp_time.to_be_bytes());
    header[8..12].copy_from_slice(&ssrc.to_be_bytes());
    header
}

/// 把音频数据加密封装成完整的包。每条流一个，内部维护加密计数器。
pub struct AudioSealer<C> {
    cipher: C,
    counter: u64,
}

impl<C: Aead> AudioSealer<C> {
    pub fn new(cipher: C) -> Self {
        Self { cipher, counter: 0 }
    }

    /// 下一个包将使用的计数值。
    pub fn counter(&self) -> u64 {
        self.counter
    }

    /// 返回可以直接发出的包：头部 + 密文 + 标签 + 计数器。
    pub fn seal(&mut self, header: &[u8; HEADER_LEN], payload: &[u8]) -> Vec<u8> {
        let sealed = self
            .cipher
            .seal(&counter_nonce(self.counter), &header[4..12], payload);
        let mut packet = Vec::with_capacity(HEADER_LEN + sealed.len() + 8);
        packet.extend_from_slice(header);
        packet.extend(sealed);
        packet.extend_from_slice(&self.counter.to_le_bytes());
        self.counter += 1;
        packet
    }
}

/// 同步包（20 字节），发往音箱的控制端口。
///
/// 含义："我们接下来要发的包的 RTP 时间戳是 `next_rtp`；RTP 时间戳
/// `next_rtp - delay_frames` 对应的播放时刻是 NTP 时间 `ntp`。"
/// 换句话说，现在发出的包会在 `delay_frames` 帧之后播放。
///
/// ```text
/// 字节 0       0x80；一次播放的第一个同步包是 0x90
/// 字节 1       0xD4
/// 字节 2–3     0x0007
/// 字节 4–7     next_rtp - delay_frames
/// 字节 8–15    ntp
/// 字节 16–19   next_rtp
/// ```
pub fn sync_packet(first: bool, next_rtp: u32, delay_frames: u32, ntp: u64) -> [u8; 20] {
    let mut packet = [0u8; 20];
    packet[0] = if first { 0x90 } else { 0x80 };
    packet[1] = PAYLOAD_TYPE_SYNC | MARKER;
    packet[2..4].copy_from_slice(&7u16.to_be_bytes());
    packet[4..8].copy_from_slice(&next_rtp.wrapping_sub(delay_frames).to_be_bytes());
    packet[8..16].copy_from_slice(&ntp.to_be_bytes());
    packet[16..20].copy_from_slice(&next_rtp.to_be_bytes());
    packet
}

/// 解析音箱发来的重传请求，返回（第一个丢失的序号，连续丢了几个）。
/// 不是重传请求时返回 `None`。
///
/// ```text
/// 字节 0–1     0x80 0xD5
/// 字节 2–3     请求自己的序号
/// 字节 4–5     第一个丢失的音频包序号
/// 字节 6–7     个数
/// ```
pub fn parse_retransmit_request(packet: &[u8]) -> Option<(u16, u16)> {
    if packet.len() < 8 || packet[1] & !MARKER != PAYLOAD_TYPE_RETRANSMIT_REQUEST {
        return None;
    }
    Some((
        u16::from_be_bytes([packet[4], packet[5]]),
        u16::from_be_bytes([packet[6], packet[7]]),
    ))
}

/// 重传应答：`0x80 0xD6`、原包的序号，后面跟原来那个音频包的全部字节
/// （密文原样重发，不重新加密）。`original` 不足 4 字节时返回 `None`。
pub fn retransmit_reply(original: &[u8]) -> Option<Vec<u8>> {
    let sequence = original.get(2..4)?;
    let mut reply = Vec::with_capacity(4 + original.len());
    reply.extend_from_slice(&[0x80, PAYLOAD_TYPE_RETRANSMIT_REPLY | MARKER]);
    reply.extend_from_slice(sequence);
    reply.extend_from_slice(original);
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::TAG_LEN;

    /// 假加密：密文等于明文，标签里记下 nonce 的后 8 字节和附加数据。
    struct Fake;

    impl Aead for Fake {
        fn seal(&self, nonce: &[u8; 12], aad: &[u8], plain: &[u8]) -> Vec<u8> {
            let mut out = plain.to_vec();
            out.extend_from_slice(&nonce[4..]);
            out.extend_from_slice(aad);
            out
        }

        fn open(&self, _: &[u8; 12], _: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
            Some(sealed[..sealed.len() - TAG_LEN].to_vec())
        }
    }

    #[test]
    fn packet_sizes() {
        assert_eq!(SAMPLES_PER_PACKET, 704);
        let payload = pcm_payload(&[0i16; SAMPLES_PER_PACKET]);
        assert_eq!(payload.len(), 1408);
        let packet = AudioSealer::new(Fake).seal(&audio_header(true, 0, 0, 0), &payload);
        assert_eq!(packet.len(), 12 + 1408 + 16 + 8);
    }

    #[test]
    fn pcm_is_big_endian_and_interleaved() {
        assert_eq!(
            pcm_payload(&[0x0102, -2, i16::MIN]),
            [0x01, 0x02, 0xFF, 0xFE, 0x80, 0x00]
        );
    }

    #[test]
    fn header_layout_and_marker() {
        assert_eq!(
            audio_header(true, 0x1234, 0x0102_0304, 0xAABB_CCDD),
            [0x80, 0xE0, 0x12, 0x34, 1, 2, 3, 4, 0xAA, 0xBB, 0xCC, 0xDD]
        );
        assert_eq!(audio_header(false, 0, 0, 0)[1], 0x60);
    }

    #[test]
    fn sealer_uses_a_rising_counter_and_binds_time_and_ssrc() {
        let mut sealer = AudioSealer::new(Fake);
        let header = audio_header(false, 9, 0x0A0B_0C0D, 0x0102_0304);
        let first = sealer.seal(&header, b"abc");
        let second = sealer.seal(&header, b"abc");
        assert_eq!(sealer.counter(), 2);

        // 头部原样在最前，载荷紧随其后。
        assert_eq!(first[..12], header);
        assert_eq!(first[12..15], *b"abc");
        // 假标签：nonce 的计数部分（小端 0），再是附加数据 = 时间戳 + SSRC。
        assert_eq!(first[15..23], 0u64.to_le_bytes());
        assert_eq!(first[23..31], [0x0A, 0x0B, 0x0C, 0x0D, 1, 2, 3, 4]);
        // 包尾是计数器本身。
        assert_eq!(first[31..], 0u64.to_le_bytes());

        assert_eq!(second[15..23], 1u64.to_le_bytes());
        assert_eq!(second[31..], 1u64.to_le_bytes());
    }

    #[test]
    fn sync_packet_layout() {
        let packet = sync_packet(true, 11_377, 11_025, 0x0102_0304_0506_0708);
        assert_eq!(packet[..4], [0x90, 0xD4, 0x00, 0x07]);
        assert_eq!(packet[4..8], 352u32.to_be_bytes());
        assert_eq!(packet[8..16], [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(packet[16..20], 11_377u32.to_be_bytes());
        assert_eq!(sync_packet(false, 0, 0, 0)[0], 0x80);
    }

    #[test]
    fn sync_packet_wraps_instead_of_underflowing() {
        let packet = sync_packet(false, 100, 300, 0);
        assert_eq!(packet[4..8], (u32::MAX - 199).to_be_bytes());
    }

    #[test]
    fn retransmit_request_parsing() {
        assert_eq!(
            parse_retransmit_request(&[0x80, 0xD5, 0, 1, 0x12, 0x34, 0, 3]),
            Some((0x1234, 3))
        );
        // 不带 marker 位的写法也接受。
        assert_eq!(
            parse_retransmit_request(&[0x80, 0x55, 0, 1, 0, 7, 0, 1]),
            Some((7, 1))
        );
        assert_eq!(
            parse_retransmit_request(&[0x80, 0xD4, 0, 1, 0, 7, 0, 1]),
            None
        );
        assert_eq!(parse_retransmit_request(&[0x80, 0xD5, 0, 1, 0, 7]), None);
        assert_eq!(parse_retransmit_request(&[]), None);
    }

    #[test]
    fn retransmit_reply_wraps_the_original_packet() {
        let original = [0x80, 0x60, 0x12, 0x34, 9, 9, 9, 9];
        let reply = retransmit_reply(&original).unwrap();
        assert_eq!(reply[..4], [0x80, 0xD6, 0x12, 0x34]);
        assert_eq!(reply[4..], original);
        assert_eq!(retransmit_reply(&[0x80, 0x60, 0x12]), None);
    }
}
