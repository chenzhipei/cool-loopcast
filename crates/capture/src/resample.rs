//! 立体声重采样：把声卡的采样率（通常 48kHz）变成 AirPlay 要的 44.1kHz，
//! 并且允许运行中微调速率，用来抵消声卡时钟和主时钟之间的漂移。
//!
//! 方法是带窗的 sinc 插值：每个输出采样落在输入时间轴上的某个（一般不是整数的）
//! 位置，取它前后各 [`HALF_WIDTH`] 个输入采样，按 sinc 核加权求和。sinc 核同时
//! 充当低通滤波器：降采样时把截止频率压到新采样率的一半以下，避免混叠。
//!
//! 核函数预先算成一张过采样的表，取值时在表里线性插值。每个输出采样的权重
//! 再归一化一次，保证直流增益恰好是 1。

/// 每侧取多少个输入采样。64 对应约 2kHz 的过渡带和约 90dB 的阻带衰减。
const HALF_WIDTH: usize = 64;
/// 核函数表在每个输入采样间隔里的细分数。
const OVERSAMPLE: usize = 256;
/// Kaiser 窗的形状参数，决定阻带衰减。
const KAISER_BETA: f64 = 9.0;
/// 截止频率相对于"较低的那个奈奎斯特频率"的比例，给过渡带留出位置。
const CUTOFF_MARGIN: f64 = 0.952;
const CHANNELS: usize = 2;

pub struct Resampler {
    /// 标称情况下，每输出一帧在输入时间轴上前进多少帧。
    step: f64,
    /// 输出速率的修正倍数：1.0 为标称，大于 1 表示多产出一点。
    correction: f64,
    /// 半边核函数表，下标是"离中心的距离 × OVERSAMPLE"。
    table: Vec<f32>,
    /// 还可能用到的输入采样（交错立体声）。
    history: Vec<f32>,
    /// 下一个输出采样在 `history` 里的位置，单位是帧，可以是小数。
    position: f64,
}

impl Resampler {
    pub fn new(input_rate: u32, output_rate: u32) -> Self {
        let ratio = f64::from(output_rate) / f64::from(input_rate);
        let cutoff = ratio.min(1.0) * CUTOFF_MARGIN;
        Self {
            step: 1.0 / ratio,
            correction: 1.0,
            table: kernel_table(cutoff),
            // 开头垫上一段静音作为"过去"，这样第一个输出采样就对应第一个输入采样。
            history: vec![0.0; HALF_WIDTH * CHANNELS],
            position: HALF_WIDTH as f64,
        }
    }

    /// 微调输出速率，单位是百万分之一。正数表示多产出，负数表示少产出。
    pub fn set_correction_ppm(&mut self, ppm: f64) {
        self.correction = 1.0 + ppm * 1e-6;
    }

    /// 喂入一段交错立体声，把能算出来的输出帧追加到 `output`。
    /// 末尾还不够算的输入会留到下次。
    pub fn process(&mut self, input: &[f32], output: &mut Vec<f32>) {
        debug_assert_eq!(input.len() % CHANNELS, 0);
        self.history.extend_from_slice(input);
        let frames = self.history.len() / CHANNELS;
        let advance = self.step / self.correction;

        // 算一个输出采样要用到下标 floor(position) + HALF_WIDTH 的输入帧。
        while (self.position as usize) + HALF_WIDTH < frames {
            let center = self.position as usize;
            let fraction = self.position - center as f64;
            let first = center + 1 - HALF_WIDTH;

            let mut left = 0.0f32;
            let mut right = 0.0f32;
            let mut weight_sum = 0.0f32;
            for tap in 0..2 * HALF_WIDTH {
                // 这个输入帧离输出位置有多远（单位：输入帧）。
                let distance = (tap as f64 - (HALF_WIDTH as f64 - 1.0) - fraction).abs();
                let weight = self.kernel(distance);
                let index = (first + tap) * CHANNELS;
                left += self.history[index] * weight;
                right += self.history[index + 1] * weight;
                weight_sum += weight;
            }
            output.push(left / weight_sum);
            output.push(right / weight_sum);
            self.position += advance;
        }

        // 丢掉再也用不到的旧输入。
        let keep_from = (self.position as usize).saturating_sub(HALF_WIDTH);
        if keep_from > 0 {
            self.history.drain(..keep_from * CHANNELS);
            self.position -= keep_from as f64;
        }
    }

    /// 查表并线性插值。`distance` 小于 [`HALF_WIDTH`]。
    fn kernel(&self, distance: f64) -> f32 {
        let scaled = distance * OVERSAMPLE as f64;
        let index = scaled as usize;
        let fraction = (scaled - index as f64) as f32;
        let low = self.table[index];
        let high = self.table[index + 1];
        low + (high - low) * fraction
    }
}

/// 半边核函数：`cutoff · sinc(cutoff · x) · kaiser(x / HALF_WIDTH)`，x 从 0 到 HALF_WIDTH。
/// 多算两项，方便插值时取"下一项"而不越界。
fn kernel_table(cutoff: f64) -> Vec<f32> {
    let length = HALF_WIDTH * OVERSAMPLE + 2;
    let window_scale = bessel_i0(KAISER_BETA);
    (0..length)
        .map(|index| {
            let x = index as f64 / OVERSAMPLE as f64;
            if x >= HALF_WIDTH as f64 {
                return 0.0;
            }
            let argument = std::f64::consts::PI * cutoff * x;
            let sinc = if argument == 0.0 {
                1.0
            } else {
                argument.sin() / argument
            };
            let relative = x / HALF_WIDTH as f64;
            let window = bessel_i0(KAISER_BETA * (1.0 - relative * relative).sqrt()) / window_scale;
            (cutoff * sinc * window) as f32
        })
        .collect()
}

/// 第一类零阶修正贝塞尔函数，用幂级数计算（Kaiser 窗要用）。
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half = x / 2.0;
    for k in 1..50 {
        term *= (half / k as f64) * (half / k as f64);
        sum += term;
        if term < sum * 1e-16 {
            break;
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;

    use super::*;

    /// 生成 `frames` 帧立体声正弦波：左声道 `frequency`，右声道是它的负值。
    fn sine(rate: u32, frequency: f64, frames: usize, amplitude: f64) -> Vec<f32> {
        (0..frames)
            .flat_map(|n| {
                let value =
                    (amplitude * (TAU * frequency * n as f64 / f64::from(rate)).sin()) as f32;
                [value, -value]
            })
            .collect()
    }

    fn resample(input_rate: u32, output_rate: u32, input: &[f32]) -> Vec<f32> {
        let mut resampler = Resampler::new(input_rate, output_rate);
        let mut output = Vec::new();
        resampler.process(input, &mut output);
        output
    }

    fn left(samples: &[f32]) -> Vec<f64> {
        samples.iter().step_by(2).map(|s| f64::from(*s)).collect()
    }

    /// 把 `signal` 拟合成频率为 `frequency` 的正弦波，返回（振幅，信噪比 dB）。
    fn fit_sine(signal: &[f64], rate: u32, frequency: f64) -> (f64, f64) {
        let (mut ss, mut cc, mut sc, mut ys, mut yc) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (n, y) in signal.iter().enumerate() {
            let phase = TAU * frequency * n as f64 / f64::from(rate);
            let (s, c) = phase.sin_cos();
            ss += s * s;
            cc += c * c;
            sc += s * c;
            ys += y * s;
            yc += y * c;
        }
        let det = ss * cc - sc * sc;
        let a = (ys * cc - yc * sc) / det;
        let b = (yc * ss - ys * sc) / det;
        let mut signal_power = 0.0;
        let mut noise_power = 0.0;
        for (n, y) in signal.iter().enumerate() {
            let phase = TAU * frequency * n as f64 / f64::from(rate);
            let fitted = a * phase.sin() + b * phase.cos();
            signal_power += fitted * fitted;
            noise_power += (y - fitted) * (y - fitted);
        }
        let amplitude = (a * a + b * b).sqrt();
        (
            amplitude,
            10.0 * (signal_power / noise_power.max(1e-30)).log10(),
        )
    }

    fn rms(signal: &[f64]) -> f64 {
        (signal.iter().map(|v| v * v).sum::<f64>() / signal.len() as f64).sqrt()
    }

    #[test]
    fn a_1khz_tone_survives_48k_to_44k1_cleanly() {
        let output = resample(48_000, 44_100, &sine(48_000, 1000.0, 48_000, 0.5));
        let body = &left(&output)[2000..40_000];
        let (amplitude, snr) = fit_sine(body, 44_100, 1000.0);
        assert!((amplitude - 0.5).abs() < 0.001, "振幅 {amplitude}");
        assert!(snr > 80.0, "信噪比只有 {snr:.1} dB");
    }

    #[test]
    fn high_treble_passes_and_out_of_band_content_is_removed() {
        // 19kHz 在可听范围内，应该基本不衰减。
        let output = resample(48_000, 44_100, &sine(48_000, 19_000.0, 48_000, 0.5));
        let (amplitude, _) = fit_sine(&left(&output)[2000..40_000], 44_100, 19_000.0);
        assert!(amplitude > 0.5 * 0.9, "19kHz 衰减到了 {amplitude}");

        // 23kHz 超过了 44.1kHz 的奈奎斯特频率，留下来会折叠成别的音。必须压掉 60dB 以上。
        let output = resample(48_000, 44_100, &sine(48_000, 23_000.0, 48_000, 0.5));
        let residual = rms(&left(&output)[2000..40_000]);
        let input_rms = 0.5 / 2f64.sqrt();
        let attenuation = 20.0 * (input_rms / residual.max(1e-12)).log10();
        assert!(attenuation > 60.0, "只衰减了 {attenuation:.1} dB");
    }

    #[test]
    fn dc_gain_is_exactly_one_and_channels_stay_separate() {
        let input: Vec<f32> = (0..10_000).flat_map(|_| [0.25f32, -0.5]).collect();
        let output = resample(48_000, 44_100, &input);
        for frame in output[2000..].chunks_exact(2) {
            assert!((frame[0] - 0.25).abs() < 1e-5);
            assert!((frame[1] + 0.5).abs() < 1e-5);
        }
    }

    #[test]
    fn produces_the_expected_number_of_frames() {
        let output = resample(48_000, 44_100, &vec![0.0; 2 * 480_000]);
        let frames = output.len() / 2;
        // 10 秒的输入应得 441000 帧，末尾有不到一个核宽度的输入还留在内部。
        assert!((440_900..=441_000).contains(&frames), "得到 {frames} 帧");
    }

    #[test]
    fn output_does_not_depend_on_how_input_is_chunked() {
        let input = sine(48_000, 440.0, 20_000, 0.3);
        let whole = resample(48_000, 44_100, &input);

        let mut resampler = Resampler::new(48_000, 44_100);
        let mut pieces = Vec::new();
        let mut rest = input.as_slice();
        for size in [2, 14, 480, 962, 2, 3000].iter().cycle() {
            if rest.is_empty() {
                break;
            }
            let take = (*size).min(rest.len());
            resampler.process(&rest[..take], &mut pieces);
            rest = &rest[take..];
        }
        // 内部位置是浮点数，分段方式不同会带来末位的舍入差别，所以比较数值而不是逐位相等。
        assert!(whole.len().abs_diff(pieces.len()) <= 2);
        let largest = whole
            .iter()
            .zip(&pieces)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(largest < 1e-5, "最大相差 {largest}");
    }

    #[test]
    fn correction_changes_the_output_rate() {
        let input = vec![0.0f32; 2 * 480_000];
        let count = |ppm: f64| {
            let mut resampler = Resampler::new(48_000, 44_100);
            resampler.set_correction_ppm(ppm);
            let mut output = Vec::new();
            resampler.process(&input, &mut output);
            (output.len() / 2) as i64
        };
        let nominal = count(0.0);
        // 千分之一的修正，10 秒里应该多出或少出约 441 帧。
        assert!((count(1000.0) - nominal - 441).abs() <= 2);
        assert!((count(-1000.0) - nominal + 441).abs() <= 2);
    }

    #[test]
    fn same_rate_is_transparent() {
        let output = resample(44_100, 44_100, &sine(44_100, 1000.0, 44_100, 0.5));
        let (amplitude, snr) = fit_sine(&left(&output)[2000..40_000], 44_100, 1000.0);
        assert!((amplitude - 0.5).abs() < 0.001);
        assert!(snr > 80.0, "信噪比只有 {snr:.1} dB");
    }

    #[test]
    fn upsampling_works_too() {
        let output = resample(32_000, 44_100, &sine(32_000, 1000.0, 32_000, 0.5));
        let (amplitude, snr) = fit_sine(&left(&output)[2000..40_000], 44_100, 1000.0);
        assert!((amplitude - 0.5).abs() < 0.001);
        assert!(snr > 80.0, "信噪比只有 {snr:.1} dB");
    }

    #[test]
    fn bessel_matches_known_values() {
        assert!((bessel_i0(0.0) - 1.0).abs() < 1e-12);
        assert!((bessel_i0(1.0) - 1.266_065_877_752_008).abs() < 1e-12);
        assert!((bessel_i0(9.0) - 1_093.588_354_511_374_7).abs() < 1e-6);
    }
}
