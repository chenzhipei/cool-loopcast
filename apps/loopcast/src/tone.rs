//! 测试用的音源：一段正弦波。

use loopcast_airplay::proto::rtp::{PcmPacket, SAMPLE_RATE};
use loopcast_airplay::pump::PcmSource;

/// 音量：满幅的 20%（约 -14 dBFS），不刺耳。
const AMPLITUDE: f64 = 0.2;
/// 开头和结尾各用这么多帧淡入淡出（20 毫秒），避免"啪"的一声。
const FADE_FRAMES: u64 = 882;

/// 固定频率、固定时长的正弦波，左右声道相同。
pub struct Sine {
    frequency: f64,
    total_frames: u64,
    position: u64,
}

impl Sine {
    pub fn new(frequency: f64, seconds: u64) -> Self {
        Self {
            frequency,
            total_frames: seconds * u64::from(SAMPLE_RATE),
            position: 0,
        }
    }

    /// 第 `frame` 帧的采样值。
    fn sample(&self, frame: u64) -> i16 {
        if frame >= self.total_frames {
            return 0;
        }
        let from_end = self.total_frames - 1 - frame;
        let fade = (frame.min(from_end).min(FADE_FRAMES) as f64) / FADE_FRAMES as f64;
        let phase = std::f64::consts::TAU * self.frequency * frame as f64 / f64::from(SAMPLE_RATE);
        (phase.sin() * AMPLITUDE * fade * f64::from(i16::MAX)).round() as i16
    }
}

impl PcmSource for Sine {
    fn fill(&mut self, packet: &mut PcmPacket) -> bool {
        if self.position >= self.total_frames {
            return false;
        }
        for frame in packet.chunks_exact_mut(2) {
            let sample = self.sample(self.position);
            frame[0] = sample;
            frame[1] = sample;
            self.position += 1;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use loopcast_airplay::proto::rtp::{FRAMES_PER_PACKET, SAMPLES_PER_PACKET};

    use super::*;

    fn render(mut sine: Sine) -> Vec<i16> {
        let mut out = Vec::new();
        let mut packet = [0i16; SAMPLES_PER_PACKET];
        while sine.fill(&mut packet) {
            out.extend_from_slice(&packet);
        }
        out
    }

    #[test]
    fn lasts_the_requested_time_rounded_up_to_whole_packets() {
        let samples = render(Sine::new(440.0, 1));
        let frames = samples.len() / 2;
        assert!((44_100..44_100 + FRAMES_PER_PACKET).contains(&frames));
        // 超出一秒的部分是补的零。
        assert!(samples[2 * 44_100..].iter().all(|sample| *sample == 0));
    }

    #[test]
    fn stays_within_the_chosen_amplitude_and_reaches_it() {
        let samples = render(Sine::new(440.0, 1));
        let peak = samples
            .iter()
            .map(|sample| sample.unsigned_abs())
            .max()
            .unwrap();
        let limit = (AMPLITUDE * f64::from(i16::MAX)).ceil() as u16;
        assert!(peak <= limit);
        assert!(peak >= limit - 20);
    }

    #[test]
    fn both_channels_are_identical() {
        let samples = render(Sine::new(440.0, 1));
        assert!(samples.chunks_exact(2).all(|frame| frame[0] == frame[1]));
    }

    #[test]
    fn fades_in_and_out() {
        let samples = render(Sine::new(440.0, 1));
        let left: Vec<i16> = samples.iter().step_by(2).copied().take(44_100).collect();
        assert_eq!(left[0], 0);
        assert_eq!(left[44_099], 0);
        let peak = |range: std::ops::Range<usize>| {
            left[range]
                .iter()
                .map(|sample| sample.unsigned_abs())
                .max()
                .unwrap()
        };
        // 开头和结尾的 5 毫秒明显比中间轻。
        assert!(peak(0..220) < peak(22_000..22_220) / 3);
        assert!(peak(43_880..44_100) < peak(22_000..22_220) / 3);
    }

    #[test]
    fn has_the_requested_pitch() {
        // 数过零点：440Hz 一秒钟由负到正穿过零 440 次左右。
        let samples = render(Sine::new(440.0, 1));
        let left: Vec<i16> = samples.iter().step_by(2).copied().take(44_100).collect();
        let crossings = left
            .windows(2)
            .filter(|pair| pair[0] < 0 && pair[1] >= 0)
            .count();
        assert!((438..=442).contains(&crossings), "过零 {crossings} 次");
    }

    #[test]
    fn zero_seconds_is_empty() {
        assert!(render(Sine::new(440.0, 0)).is_empty());
    }
}
