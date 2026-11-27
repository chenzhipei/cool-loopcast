//! NTP 时间戳，以及音箱向我们对时用的请求和应答。
//!
//! NTP 时间戳是 64 位定点数：高 32 位是自 1900-01-01 起的秒数，低 32 位是秒的小数部分。
//!
//! 实时音频流里，音箱把发送端当作时钟源：它不断发来 32 字节的对时请求，
//! 我们回一个带当前时间的应答，音箱据此算出两边时钟的偏差和网络往返时间。
//! 包的布局（大端）：
//!
//! ```text
//! 字节 0      0x80
//! 字节 1      类型：请求 0x52，应答 0x53，线路上最高位通常置 1（0xD2 / 0xD3）
//! 字节 2–3    序号
//! 字节 4–7    填充
//! 字节 8–15   参考时间
//! 字节 16–23  接收时间
//! 字节 24–31  发送时间
//! ```

use std::time::Duration;

/// 1900-01-01 到 1970-01-01 的秒数。
pub const UNIX_TO_NTP_SECONDS: u64 = 0x83AA_7E80;

/// 对时请求和应答的长度。
pub const TIMING_PACKET_LEN: usize = 32;

const TIMING_REQUEST: u8 = 0x52;
const TIMING_REPLY: u8 = 0x53;

/// Unix 时间（秒 + 纳秒）换算成 NTP 时间戳。
pub fn from_unix(seconds: u64, nanos: u32) -> u64 {
    ((seconds + UNIX_TO_NTP_SECONDS) << 32) | fraction(nanos)
}

/// 在一个 NTP 时间戳上加一段时长。
pub fn add(timestamp: u64, elapsed: Duration) -> u64 {
    timestamp
        .wrapping_add(elapsed.as_secs() << 32)
        .wrapping_add(fraction(elapsed.subsec_nanos()))
}

/// 纳秒换算成 32 位的秒小数。
fn fraction(nanos: u32) -> u64 {
    (u64::from(nanos) << 32) / 1_000_000_000
}

/// 给一个对时请求生成应答；不是对时请求时返回 `None`。
///
/// 请求里的"发送时间"原样放进应答的"参考时间"，音箱靠它把应答和请求对上；
/// "接收时间"和"发送时间"都填 `now`（我们收到就立刻回，中间的耗时忽略）。
pub fn timing_reply(request: &[u8], now: u64) -> Option<[u8; TIMING_PACKET_LEN]> {
    if request.len() < TIMING_PACKET_LEN || request[1] & 0x7F != TIMING_REQUEST {
        return None;
    }
    let mut reply = [0u8; TIMING_PACKET_LEN];
    reply[0] = request[0];
    reply[1] = TIMING_REPLY | 0x80;
    reply[2..4].copy_from_slice(&7u16.to_be_bytes());
    reply[8..16].copy_from_slice(&request[24..32]);
    reply[16..24].copy_from_slice(&now.to_be_bytes());
    reply[24..32].copy_from_slice(&now.to_be_bytes());
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_epoch_maps_to_the_ntp_offset() {
        assert_eq!(from_unix(0, 0), 0x83AA_7E80_0000_0000);
        assert_eq!(from_unix(1, 500_000_000), 0x83AA_7E81_8000_0000);
    }

    #[test]
    fn fraction_is_binary_not_decimal() {
        assert_eq!(fraction(250_000_000), 0x4000_0000);
        assert_eq!(fraction(999_999_999) >> 32, 0);
    }

    #[test]
    fn adding_durations() {
        let start = from_unix(100, 0);
        assert_eq!(
            add(start, Duration::from_millis(1500)),
            from_unix(101, 500_000_000)
        );
        assert_eq!(add(start, Duration::ZERO), start);
    }

    fn request() -> [u8; 32] {
        let mut packet = [0u8; 32];
        packet[..4].copy_from_slice(&[0x80, 0xD2, 0x00, 0x07]);
        packet[24..].copy_from_slice(&[0x83, 0xAA, 0x7E, 0x80, 0x11, 0x22, 0x33, 0x44]);
        packet
    }

    #[test]
    fn reply_echoes_send_time_as_reference() {
        let now = 0xEC00_0000_8000_0000;
        let reply = timing_reply(&request(), now).unwrap();
        assert_eq!(reply[..4], [0x80, 0xD3, 0x00, 0x07]);
        assert_eq!(reply[4..8], [0; 4]);
        assert_eq!(reply[8..16], request()[24..32]);
        assert_eq!(reply[16..24], now.to_be_bytes());
        assert_eq!(reply[24..32], now.to_be_bytes());
    }

    #[test]
    fn accepts_the_type_with_or_without_the_high_bit() {
        let mut packet = request();
        packet[1] = 0x52;
        assert!(timing_reply(&packet, 1).is_some());
    }

    #[test]
    fn ignores_other_packets() {
        let mut other = request();
        other[1] = 0xD5; // 重传请求
        assert_eq!(timing_reply(&other, 1), None);
        assert_eq!(timing_reply(&request()[..31], 1), None);
        assert_eq!(timing_reply(&[], 1), None);
    }
}
