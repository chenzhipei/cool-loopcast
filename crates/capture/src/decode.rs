//! 把声卡给出的原始字节变成统一的格式：交错的立体声 32 位浮点，范围 -1 到 1。
//!
//! Windows 的混音格式几乎总是 32 位浮点，但声道数不一定是 2（比如 5.1 或 7.1 的设备），
//! 个别驱动会给 16 位或 32 位整数。

/// 声卡的采样格式。字节序都是小端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    Float32,
    Int16,
    Int24,
    Int32,
}

impl SampleFormat {
    /// 每个采样占多少字节。
    pub fn bytes(self) -> usize {
        match self {
            SampleFormat::Int16 => 2,
            SampleFormat::Int24 => 3,
            SampleFormat::Float32 | SampleFormat::Int32 => 4,
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            SampleFormat::Float32 => "32 位浮点",
            SampleFormat::Int16 => "16 位整数",
            SampleFormat::Int24 => "24 位整数",
            SampleFormat::Int32 => "32 位整数",
        }
    }

    fn sample(self, bytes: &[u8]) -> f32 {
        match self {
            SampleFormat::Float32 => f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            SampleFormat::Int16 => f32::from(i16::from_le_bytes([bytes[0], bytes[1]])) / 32_768.0,
            SampleFormat::Int24 => {
                // 放进 32 位的高 3 字节再算术右移，符号位自然扩展。
                let value = i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]) >> 8;
                value as f32 / 8_388_608.0
            }
            SampleFormat::Int32 => {
                i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32
                    / 2_147_483_648.0
            }
        }
    }
}

/// 把 `raw`（`channels` 个声道交错）转换成立体声，追加到 `out`。
///
/// 取前两个声道，多声道设备上它们就是前左和前右；单声道则左右相同。
/// 末尾不足一帧的字节忽略。
pub fn to_stereo(format: SampleFormat, channels: usize, raw: &[u8], out: &mut Vec<f32>) {
    let width = format.bytes();
    if channels == 0 {
        return;
    }
    for frame in raw.chunks_exact(channels * width) {
        let left = format.sample(&frame[..width]);
        let right = if channels > 1 {
            format.sample(&frame[width..2 * width])
        } else {
            left
        };
        out.push(left);
        out.push(right);
    }
}

/// 浮点采样转 16 位整数，超出范围的削平。
pub fn to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * 32_767.0).round() as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(format: SampleFormat, channels: usize, raw: &[u8]) -> Vec<f32> {
        let mut out = Vec::new();
        to_stereo(format, channels, raw, &mut out);
        out
    }

    #[test]
    fn float_stereo_passes_through() {
        let raw: Vec<u8> = [0.25f32, -0.5, 1.0, -1.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(
            convert(SampleFormat::Float32, 2, &raw),
            [0.25, -0.5, 1.0, -1.0]
        );
    }

    #[test]
    fn surround_keeps_front_left_and_right() {
        // 一帧 6 声道：只取前两个。
        let raw: Vec<u8> = [0.1f32, 0.2, 0.3, 0.4, 0.5, 0.6]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(convert(SampleFormat::Float32, 6, &raw), [0.1, 0.2]);
    }

    #[test]
    fn mono_is_duplicated() {
        let raw: Vec<u8> = [16_384i16, -32_768]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(
            convert(SampleFormat::Int16, 1, &raw),
            [0.5, 0.5, -1.0, -1.0]
        );
    }

    #[test]
    fn integer_formats_scale_to_unit_range() {
        assert_eq!(
            convert(SampleFormat::Int32, 2, &[0, 0, 0, 0x40, 0, 0, 0, 0x80]),
            [0.5, -1.0]
        );
        // 24 位：0x400000 是一半，0x800000 是最小的负数。
        assert_eq!(
            convert(SampleFormat::Int24, 2, &[0, 0, 0x40, 0, 0, 0x80]),
            [0.5, -1.0]
        );
        assert_eq!(
            convert(SampleFormat::Int24, 1, &[0xFF, 0xFF, 0xFF]),
            [-1.0 / 8_388_608.0, -1.0 / 8_388_608.0]
        );
    }

    #[test]
    fn ignores_trailing_partial_frames_and_zero_channels() {
        assert_eq!(
            convert(SampleFormat::Int16, 2, &[0, 0x40, 0, 0x40, 1]).len(),
            2
        );
        assert!(convert(SampleFormat::Int16, 0, &[0, 0]).is_empty());
    }

    #[test]
    fn to_i16_rounds_and_clips() {
        assert_eq!(to_i16(0.0), 0);
        assert_eq!(to_i16(1.0), 32_767);
        assert_eq!(to_i16(-1.0), -32_767);
        assert_eq!(to_i16(2.5), 32_767);
        assert_eq!(to_i16(-7.0), -32_767);
        assert_eq!(to_i16(0.5), 16_384);
        assert_eq!(to_i16(f32::NAN), 0);
    }

    #[test]
    fn sizes() {
        assert_eq!(SampleFormat::Float32.bytes(), 4);
        assert_eq!(SampleFormat::Int16.bytes(), 2);
        assert_eq!(SampleFormat::Int24.bytes(), 3);
        assert_eq!(SampleFormat::Int32.bytes(), 4);
    }
}
