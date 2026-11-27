//! WAV 文件的读写。
//!
//! 写：只写 16 位 PCM，用来把采集到的声音存下来听。
//! 读：支持 16 / 24 / 32 位整数和 32 位浮点的 PCM，任意采样率和声道数，
//! 读出来统一成交错的 32 位浮点，用来把现成的音频文件送进发送链路。
//!
//! WAV 的结构：`RIFF` 头，然后是若干个"块"，每块 4 字节名字 + 4 字节长度 + 内容
//! （长度是奇数时后面补 1 个字节）。`fmt ` 块描述格式，`data` 块是采样。

use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::decode::{self, SampleFormat};

const FORMAT_PCM: u16 = 1;
const FORMAT_FLOAT: u16 = 3;
const FORMAT_EXTENSIBLE: u16 = 0xFFFE;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

/// 边写边存的 16 位 PCM WAV。写完必须调用 [`finish`](WavWriter::finish)，
/// 它会把真实的长度填回文件头。
pub struct WavWriter {
    file: BufWriter<File>,
    data_bytes: u64,
}

impl WavWriter {
    pub fn create(path: &Path, sample_rate: u32, channels: u16) -> io::Result<Self> {
        let mut file = BufWriter::new(File::create(path)?);
        file.write_all(&header(sample_rate, channels, 0))?;
        Ok(Self {
            file,
            data_bytes: 0,
        })
    }

    /// 追加交错的采样。
    pub fn write(&mut self, samples: &[i16]) -> io::Result<()> {
        for sample in samples {
            self.file.write_all(&sample.to_le_bytes())?;
        }
        self.data_bytes += samples.len() as u64 * 2;
        Ok(())
    }

    /// 已经写了多少字节的采样数据。
    pub fn data_bytes(&self) -> u64 {
        self.data_bytes
    }

    pub fn finish(mut self) -> io::Result<()> {
        let data_len = u32::try_from(self.data_bytes).map_err(|_| invalid("WAV 超过 4GB"))?;
        self.file.seek(SeekFrom::Start(4))?;
        self.file.write_all(&(36 + data_len).to_le_bytes())?;
        self.file.seek(SeekFrom::Start(40))?;
        self.file.write_all(&data_len.to_le_bytes())?;
        self.file.flush()
    }
}

/// 44 字节的标准文件头。
fn header(sample_rate: u32, channels: u16, data_len: u32) -> [u8; 44] {
    let block_align = channels * 2;
    let mut out = [0u8; 44];
    out[0..4].copy_from_slice(b"RIFF");
    out[4..8].copy_from_slice(&(36 + data_len).to_le_bytes());
    out[8..12].copy_from_slice(b"WAVE");
    out[12..16].copy_from_slice(b"fmt ");
    out[16..20].copy_from_slice(&16u32.to_le_bytes());
    out[20..22].copy_from_slice(&FORMAT_PCM.to_le_bytes());
    out[22..24].copy_from_slice(&channels.to_le_bytes());
    out[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    out[28..32].copy_from_slice(&(sample_rate * u32::from(block_align)).to_le_bytes());
    out[32..34].copy_from_slice(&block_align.to_le_bytes());
    out[34..36].copy_from_slice(&16u16.to_le_bytes());
    out[36..40].copy_from_slice(b"data");
    out[40..44].copy_from_slice(&data_len.to_le_bytes());
    out
}

/// 读进内存的音频。
#[derive(Debug, Clone, PartialEq)]
pub struct Audio {
    pub sample_rate: u32,
    /// 文件原本的声道数。`stereo` 已经统一成两声道。
    pub channels: u16,
    pub format: SampleFormat,
    /// 交错的立体声，范围 -1 到 1。
    pub stereo: Vec<f32>,
}

impl Audio {
    pub fn frames(&self) -> usize {
        self.stereo.len() / 2
    }

    pub fn seconds(&self) -> f64 {
        self.frames() as f64 / f64::from(self.sample_rate)
    }
}

pub fn read(path: &Path) -> io::Result<Audio> {
    let mut bytes = Vec::new();
    File::open(path)?.read_to_end(&mut bytes)?;
    parse(&bytes)
}

/// 解析整个 WAV 文件的内容。
pub fn parse(bytes: &[u8]) -> io::Result<Audio> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(invalid("不是 WAV 文件"));
    }
    let mut format: Option<(SampleFormat, u16, u32)> = None;
    let mut position = 12;
    while position + 8 <= bytes.len() {
        let name = &bytes[position..position + 4];
        let length = u32::from_le_bytes([
            bytes[position + 4],
            bytes[position + 5],
            bytes[position + 6],
            bytes[position + 7],
        ]) as usize;
        let start = position + 8;
        // 有的软件写出的 data 长度比实际大（或者干脆写 0xFFFFFFFF），按文件实际长度截断。
        let end = start.saturating_add(length).min(bytes.len());
        let body = &bytes[start..end];

        match name {
            b"fmt " => format = Some(parse_format(body)?),
            b"data" => {
                let (sample_format, channels, sample_rate) =
                    format.ok_or_else(|| invalid("WAV 的 data 块出现在 fmt 块之前"))?;
                let mut stereo = Vec::with_capacity(
                    body.len() / (sample_format.bytes() * usize::from(channels)) * 2,
                );
                decode::to_stereo(sample_format, usize::from(channels), body, &mut stereo);
                return Ok(Audio {
                    sample_rate,
                    channels,
                    format: sample_format,
                    stereo,
                });
            }
            _ => {}
        }
        position = end + (length & 1);
    }
    Err(invalid("WAV 里没有 data 块"))
}

fn parse_format(body: &[u8]) -> io::Result<(SampleFormat, u16, u32)> {
    if body.len() < 16 {
        return Err(invalid("WAV 的 fmt 块太短"));
    }
    let u16_at = |offset: usize| u16::from_le_bytes([body[offset], body[offset + 1]]);
    let mut tag = u16_at(0);
    let channels = u16_at(2);
    let sample_rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
    let bits = u16_at(14);
    // "可扩展"格式把真正的格式放在后面的子格式字段里，它的前两个字节就是格式号。
    if tag == FORMAT_EXTENSIBLE {
        if body.len() < 26 {
            return Err(invalid("WAV 的可扩展 fmt 块太短"));
        }
        tag = u16_at(24);
    }
    let format = match (tag, bits) {
        (FORMAT_PCM, 16) => SampleFormat::Int16,
        (FORMAT_PCM, 24) => SampleFormat::Int24,
        (FORMAT_PCM, 32) => SampleFormat::Int32,
        (FORMAT_FLOAT, 32) => SampleFormat::Float32,
        _ => {
            return Err(invalid(
                "不支持的 WAV 格式：只支持 16/24/32 位整数和 32 位浮点的 PCM",
            ));
        }
    };
    if channels == 0 || sample_rate == 0 {
        return Err(invalid("WAV 的声道数或采样率是 0"));
    }
    Ok((format, channels, sample_rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("loopcast-test-{}-{name}", std::process::id()))
    }

    #[test]
    fn written_file_reads_back_identically() {
        let path = temp_path("roundtrip.wav");
        let samples: Vec<i16> = vec![0, 1, -1, 32_767, -32_768, 12_345, -12_345, 100];
        let mut writer = WavWriter::create(&path, 44_100, 2).unwrap();
        writer.write(&samples[..4]).unwrap();
        writer.write(&samples[4..]).unwrap();
        assert_eq!(writer.data_bytes(), 16);
        writer.finish().unwrap();

        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(bytes.len(), 44 + 16);
        assert_eq!(bytes[..4], *b"RIFF");
        assert_eq!(bytes[4..8], 52u32.to_le_bytes());
        assert_eq!(bytes[40..44], 16u32.to_le_bytes());

        let audio = parse(&bytes).unwrap();
        assert_eq!(audio.sample_rate, 44_100);
        assert_eq!(audio.channels, 2);
        assert_eq!(audio.format, SampleFormat::Int16);
        assert_eq!(audio.frames(), 4);
        let back: Vec<i16> = audio
            .stereo
            .iter()
            .map(|sample| (sample * 32_768.0) as i16)
            .collect();
        assert_eq!(back, samples);
    }

    #[test]
    fn header_fields() {
        let bytes = header(48_000, 2, 1000);
        assert_eq!(bytes[22..24], 2u16.to_le_bytes());
        assert_eq!(bytes[24..28], 48_000u32.to_le_bytes());
        assert_eq!(bytes[28..32], 192_000u32.to_le_bytes());
        assert_eq!(bytes[32..34], 4u16.to_le_bytes());
        assert_eq!(bytes[34..36], 16u16.to_le_bytes());
    }

    /// 手工拼一个 WAV：给定格式号、位数、声道数，以及 fmt 之前和之后的额外块。
    fn build(
        tag: u16,
        bits: u16,
        channels: u16,
        rate: u32,
        data: &[u8],
        extensible: bool,
    ) -> Vec<u8> {
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&(if extensible { FORMAT_EXTENSIBLE } else { tag }).to_le_bytes());
        fmt.extend_from_slice(&channels.to_le_bytes());
        fmt.extend_from_slice(&rate.to_le_bytes());
        fmt.extend_from_slice(&0u32.to_le_bytes());
        fmt.extend_from_slice(&0u16.to_le_bytes());
        fmt.extend_from_slice(&bits.to_le_bytes());
        if extensible {
            fmt.extend_from_slice(&22u16.to_le_bytes());
            fmt.extend_from_slice(&bits.to_le_bytes());
            fmt.extend_from_slice(&3u32.to_le_bytes());
            fmt.extend_from_slice(&tag.to_le_bytes());
            fmt.extend_from_slice(&[0; 14]);
        }
        let mut out = b"RIFF\0\0\0\0WAVE".to_vec();
        // 一个长度为奇数的无关块，后面要跳过 1 个补齐字节。
        out.extend_from_slice(b"LIST");
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&[1, 2, 3, 0]);
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        out.extend_from_slice(&fmt);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn reads_float_mono_48k_and_skips_unknown_chunks() {
        let data: Vec<u8> = [0.5f32, -0.25]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let audio = parse(&build(FORMAT_FLOAT, 32, 1, 48_000, &data, false)).unwrap();
        assert_eq!(audio.sample_rate, 48_000);
        assert_eq!(audio.channels, 1);
        assert_eq!(audio.format, SampleFormat::Float32);
        assert_eq!(audio.stereo, [0.5, 0.5, -0.25, -0.25]);
        assert!((audio.seconds() - 2.0 / 48_000.0).abs() < 1e-12);
    }

    #[test]
    fn reads_extensible_24_bit_surround() {
        // 一帧 6 声道 24 位：前左 0.5，前右 -1。
        let mut data = vec![0, 0, 0x40, 0, 0, 0x80];
        data.extend_from_slice(&[0; 12]);
        let audio = parse(&build(FORMAT_PCM, 24, 6, 96_000, &data, true)).unwrap();
        assert_eq!(audio.channels, 6);
        assert_eq!(audio.format, SampleFormat::Int24);
        assert_eq!(audio.stereo, [0.5, -1.0]);
    }

    #[test]
    fn tolerates_a_data_length_larger_than_the_file() {
        let mut bytes = build(FORMAT_PCM, 16, 2, 44_100, &[0, 0x40, 0, 0xC0], false);
        let len = bytes.len();
        bytes[len - 8..len - 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse(&bytes).unwrap().stereo, [0.5, -0.5]);
    }

    #[test]
    fn rejects_what_it_cannot_read() {
        assert!(parse(b"").is_err());
        assert!(parse(b"RIFF\0\0\0\0AVI LIST").is_err());
        // 8 位 PCM 不支持。
        assert!(parse(&build(FORMAT_PCM, 8, 2, 44_100, &[0, 0], false)).is_err());
        // 没有 data 块。
        let mut bytes = build(FORMAT_PCM, 16, 2, 44_100, &[], false);
        bytes.truncate(bytes.len() - 8);
        assert!(parse(&bytes).is_err());
        // 声道数为 0。
        assert!(parse(&build(FORMAT_PCM, 16, 0, 44_100, &[0, 0], false)).is_err());
    }
}
