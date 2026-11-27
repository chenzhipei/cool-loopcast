//! 发送线程的音源：WAV 文件，以及实时采集的系统声音。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use loopcast_airplay::proto::rtp::PcmPacket;
use loopcast_airplay::pump::PcmSource;
use loopcast_capture::SAMPLE_RATE;
use loopcast_capture::decode::to_i16;
use loopcast_capture::resample::Resampler;
use loopcast_capture::ring::Reader;
use loopcast_capture::wav::Audio;

/// 一段已经读进内存、转换成 44.1kHz 16 位立体声的音频。
pub struct WavSource {
    samples: Vec<i16>,
    position: usize,
}

impl WavSource {
    /// 采样率不是 44.1kHz 时先整段重采样。
    pub fn new(audio: &Audio) -> Self {
        let stereo = if audio.sample_rate == SAMPLE_RATE {
            audio.stereo.clone()
        } else {
            let mut resampler = Resampler::new(audio.sample_rate, SAMPLE_RATE);
            let mut out = Vec::with_capacity(
                (audio.stereo.len() as f64 * f64::from(SAMPLE_RATE) / f64::from(audio.sample_rate))
                    as usize
                    + 1024,
            );
            resampler.process(&audio.stereo, &mut out);
            // 重采样器手里还压着结尾的一小段，喂一点静音把它挤出来。
            resampler.process(&[0.0; 512], &mut out);
            out
        };
        Self {
            samples: stereo.into_iter().map(to_i16).collect(),
            position: 0,
        }
    }

    pub fn seconds(&self) -> f64 {
        (self.samples.len() / 2) as f64 / f64::from(SAMPLE_RATE)
    }
}

impl PcmSource for WavSource {
    fn fill(&mut self, packet: &mut PcmPacket) -> bool {
        let remaining = &self.samples[self.position..];
        if remaining.is_empty() {
            return false;
        }
        let take = remaining.len().min(packet.len());
        packet[..take].copy_from_slice(&remaining[..take]);
        packet[take..].fill(0);
        self.position += take;
        true
    }
}

/// 实时音源：从采集缓冲里取数据，直到有人把 `stop` 置位。
/// 缓冲里没有数据时给静音，保持音频流不中断。
pub struct LiveSource {
    reader: Reader,
    stop: Arc<AtomicBool>,
}

impl LiveSource {
    pub fn new(reader: Reader, stop: Arc<AtomicBool>) -> Self {
        Self { reader, stop }
    }
}

impl PcmSource for LiveSource {
    fn fill(&mut self, packet: &mut PcmPacket) -> bool {
        if self.stop.load(Ordering::Relaxed) {
            return false;
        }
        self.reader.read(packet);
        true
    }
}

#[cfg(test)]
mod tests {
    use loopcast_airplay::proto::rtp::SAMPLES_PER_PACKET;
    use loopcast_capture::decode::SampleFormat;
    use loopcast_capture::ring::ring;

    use super::*;

    fn audio(sample_rate: u32, frames: usize) -> Audio {
        Audio {
            sample_rate,
            channels: 2,
            format: SampleFormat::Int16,
            stereo: (0..frames).flat_map(|_| [0.5f32, -0.25]).collect(),
        }
    }

    fn drain(mut source: impl PcmSource) -> Vec<i16> {
        let mut out = Vec::new();
        let mut packet = [0i16; SAMPLES_PER_PACKET];
        while source.fill(&mut packet) {
            out.extend_from_slice(&packet);
        }
        out
    }

    #[test]
    fn wav_at_44k1_is_passed_through_and_padded_to_whole_packets() {
        let source = WavSource::new(&audio(44_100, 1000));
        assert!((source.seconds() - 1000.0 / 44_100.0).abs() < 1e-9);
        let out = drain(source);
        // 1000 帧占不满 3 包（1056 帧），末尾补零。
        assert_eq!(out.len(), 3 * SAMPLES_PER_PACKET);
        assert_eq!(out[..4], [16_384, -8192, 16_384, -8192]);
        assert_eq!(out[1998..2000], [16_384, -8192]);
        assert!(out[2000..].iter().all(|sample| *sample == 0));
    }

    #[test]
    fn other_rates_are_resampled_to_the_right_length() {
        // 1 秒 48kHz 的音频应该变成约 1 秒 44.1kHz。
        let source = WavSource::new(&audio(48_000, 48_000));
        assert!(
            (source.seconds() - 1.0).abs() < 0.01,
            "{} 秒",
            source.seconds()
        );
        let out = drain(source);
        // 中段应该还是原来的电平。
        assert!((out[40_000] - 16_384).abs() <= 2);
        assert!((out[40_001] + 8192).abs() <= 2);
    }

    #[test]
    fn empty_audio_ends_immediately() {
        assert!(drain(WavSource::new(&audio(44_100, 0))).is_empty());
    }

    #[test]
    fn live_source_gives_silence_when_dry_and_stops_on_request() {
        let (writer, reader) = ring(10_000, 352);
        let stop = Arc::new(AtomicBool::new(false));
        let mut source = LiveSource::new(reader, stop.clone());
        let mut packet = [7i16; SAMPLES_PER_PACKET];

        // 还没有数据：静音，但流不结束。
        assert!(source.fill(&mut packet));
        assert!(packet.iter().all(|sample| *sample == 0));

        writer.push(&[123i16; SAMPLES_PER_PACKET]);
        assert!(source.fill(&mut packet));
        assert!(packet.iter().all(|sample| *sample == 123));

        stop.store(true, Ordering::Relaxed);
        assert!(!source.fill(&mut packet));
    }
}
