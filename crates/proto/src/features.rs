//! mDNS TXT 记录里的 `features` 字段。
//!
//! 形如 `0x4A7FCA00,0x3C356BD0`：逗号前是低 32 位，逗号后是高 32 位，
//! 拼成一个 64 位的能力位图。老设备可能只有低 32 位。
//!
//! 位的含义来自 airplay2-rs 的 AIRPLAY_2_SPEC.md，尚未在真机上验证。

/// 设备声明的能力位图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Features(pub u64);

impl Features {
    /// 支持音频。
    pub const AUDIO: u8 = 9;
    /// 支持缓冲流（stream type 103）。
    pub const BUFFERED_AUDIO: u8 = 40;
    /// 支持 PTP 对时。
    pub const PTP: u8 = 41;
    /// 系统配对。与 [`Self::TRANSIENT_PAIRING`] 任一置位即可走 transient 配对。
    pub const SYSTEM_PAIRING: u8 = 43;
    /// HomeKit 配对与访问控制。
    pub const HOMEKIT_PAIRING: u8 = 46;
    /// transient 配对。
    pub const TRANSIENT_PAIRING: u8 = 48;

    /// 解析 TXT 里的字符串。格式不对时返回 `None`。
    pub fn parse(text: &str) -> Option<Self> {
        let mut words = text.trim().split(',');
        let low = parse_hex_u32(words.next()?)?;
        let high = match words.next() {
            Some(word) => parse_hex_u32(word)?,
            None => 0,
        };
        if words.next().is_some() {
            return None;
        }
        Some(Self((u64::from(high) << 32) | u64::from(low)))
    }

    /// 第 `n` 位是否置位。`n` 超出 0–63 时返回 `false`。
    pub fn bit(self, n: u8) -> bool {
        n < 64 && (self.0 >> n) & 1 == 1
    }

    /// 是否可以走 transient 配对（位 48 或位 43）。
    pub fn supports_transient_pairing(self) -> bool {
        self.bit(Self::TRANSIENT_PAIRING) || self.bit(Self::SYSTEM_PAIRING)
    }
}

fn parse_hex_u32(word: &str) -> Option<u32> {
    let word = word.trim();
    let digits = word
        .strip_prefix("0x")
        .or_else(|| word.strip_prefix("0X"))?;
    u32::from_str_radix(digits, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 规范里给的 HomePod 示例值。
    const HOMEPOD: &str = "0x4A7FCA00,0x3C356BD0";

    #[test]
    fn parses_low_and_high_words() {
        let features = Features::parse(HOMEPOD).unwrap();
        assert_eq!(features.0, 0x3C35_6BD0_4A7F_CA00);
    }

    #[test]
    fn homepod_example_bits() {
        let features = Features::parse(HOMEPOD).unwrap();
        assert!(features.bit(Features::AUDIO));
        assert!(features.bit(Features::BUFFERED_AUDIO));
        assert!(features.bit(Features::PTP));
        assert!(features.bit(Features::SYSTEM_PAIRING));
        assert!(features.bit(Features::HOMEKIT_PAIRING));
        assert!(features.bit(Features::TRANSIENT_PAIRING));
        assert!(!features.bit(51));
        assert!(features.supports_transient_pairing());
    }

    #[test]
    fn low_word_only() {
        let features = Features::parse("0x00000200").unwrap();
        assert_eq!(features.0, 0x200);
        assert!(features.bit(Features::AUDIO));
        assert!(!features.supports_transient_pairing());
    }

    #[test]
    fn tolerates_whitespace_and_upper_case_prefix() {
        assert_eq!(
            Features::parse(" 0X1 , 0x1 "),
            Some(Features(0x1_0000_0001))
        );
    }

    #[test]
    fn rejects_malformed_input() {
        assert_eq!(Features::parse(""), None);
        assert_eq!(Features::parse("4A7FCA00"), None);
        assert_eq!(Features::parse("0x1,0x2,0x3"), None);
        assert_eq!(Features::parse("0xZZ"), None);
        assert_eq!(Features::parse("0x123456789"), None);
    }

    #[test]
    fn out_of_range_bit_is_false() {
        assert!(!Features(u64::MAX).bit(64));
    }
}
