//! 采集之后、缓冲之前的处理：重采样到 44.1kHz，转成 16 位，写入缓冲，
//! 并根据缓冲水位调节重采样速率来抵消时钟漂移。
//!
//! 这一段不碰声卡也不读时钟："过了多久"用收到的帧数来算，所以可以在测试里
//! 用模拟的数据流完整地跑。

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};

use crate::decode::to_i16;
use crate::drift::DriftController;
use crate::resample::Resampler;
use crate::ring::Writer;

/// AirPlay 实时流要的采样率。
pub const OUTPUT_RATE: u32 = 44_100;
/// 每隔这么长时间（按输入帧数折算）调节一次漂移修正。
const CONTROL_INTERVAL_SECONDS: f64 = 0.1;

/// 处理过程中的统计，别的线程可以随时读。
#[derive(Default)]
pub struct PipelineStats {
    input_frames: AtomicU64,
    output_frames: AtomicU64,
    /// 当前漂移修正量，单位是十亿分之一。
    correction_ppb: AtomicI64,
    /// 自上次读取以来输出信号的峰值（`f32` 的位模式）。
    peak: AtomicU32,
}

impl PipelineStats {
    pub fn input_frames(&self) -> u64 {
        self.input_frames.load(Ordering::Relaxed)
    }

    pub fn output_frames(&self) -> u64 {
        self.output_frames.load(Ordering::Relaxed)
    }

    /// 当前漂移修正量，ppm。正数表示在多产出。
    pub fn correction_ppm(&self) -> f64 {
        self.correction_ppb.load(Ordering::Relaxed) as f64 / 1000.0
    }

    /// 取出自上次调用以来的峰值（0 到 1），并清零。
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak.swap(0, Ordering::Relaxed))
    }
}

pub struct Pipeline {
    input_rate: u32,
    resampler: Resampler,
    controller: Option<DriftController>,
    writer: Writer,
    stats: Arc<PipelineStats>,
    resampled: Vec<f32>,
    converted: Vec<i16>,
    /// 距离上次调节累计的输入帧数，以及这期间每次写入后水位的累计。
    frames_since_control: u64,
    fill_sum: f64,
    fill_samples: u32,
    /// 上次看到的缓冲"纪元"。变了说明读取端重新开始了，水位的历史作废。
    seen_epoch: u64,
}

impl Pipeline {
    /// `input_rate` 是声卡的采样率。`drift_target_frames` 给出水位目标时启用漂移控制；
    /// 只录音、没有实时读取端时传 `None`。
    pub fn new(input_rate: u32, writer: Writer, drift_target_frames: Option<usize>) -> Self {
        Self {
            input_rate,
            resampler: Resampler::new(input_rate, OUTPUT_RATE),
            controller: drift_target_frames.map(DriftController::new),
            writer,
            stats: Arc::new(PipelineStats::default()),
            resampled: Vec::new(),
            converted: Vec::new(),
            frames_since_control: 0,
            fill_sum: 0.0,
            fill_samples: 0,
            seen_epoch: 0,
        }
    }

    pub fn stats(&self) -> Arc<PipelineStats> {
        self.stats.clone()
    }

    /// 送入一段交错的立体声浮点采样（声卡的采样率）。
    pub fn push(&mut self, stereo: &[f32]) {
        self.resampled.clear();
        self.resampler.process(stereo, &mut self.resampled);

        self.converted.clear();
        let mut peak = 0.0f32;
        for sample in &self.resampled {
            peak = peak.max(sample.abs());
            self.converted.push(to_i16(*sample));
        }
        self.writer.push(&self.converted);

        let input_frames = (stereo.len() / 2) as u64;
        self.stats
            .input_frames
            .fetch_add(input_frames, Ordering::Relaxed);
        self.stats
            .output_frames
            .fetch_add((self.converted.len() / 2) as u64, Ordering::Relaxed);
        if peak > f32::from_bits(self.stats.peak.load(Ordering::Relaxed)) {
            self.stats.peak.store(peak.to_bits(), Ordering::Relaxed);
        }

        self.control_drift(input_frames);
    }

    fn control_drift(&mut self, input_frames: u64) {
        let Some(controller) = &mut self.controller else {
            return;
        };
        // 读取端在蓄水时水位只涨不跌，不反映时钟偏差；等它恢复正常再开始调节。
        // 它刚开始出声或刚丢弃过积压时，之前攒的水位读数也不能再用。
        let epoch = self.writer.epoch();
        if !self.writer.reader_primed() || epoch != self.seen_epoch {
            self.seen_epoch = epoch;
            controller.restart();
            self.frames_since_control = 0;
            self.fill_sum = 0.0;
            self.fill_samples = 0;
            return;
        }

        self.frames_since_control += input_frames;
        self.fill_sum += self.writer.fill_frames() as f64;
        self.fill_samples += 1;
        let elapsed = self.frames_since_control as f64 / f64::from(self.input_rate);
        if elapsed < CONTROL_INTERVAL_SECONDS {
            return;
        }

        let average_fill = self.fill_sum / f64::from(self.fill_samples);
        let ppm = controller.update(average_fill, elapsed);
        self.resampler.set_correction_ppm(ppm);
        self.stats
            .correction_ppb
            .store((ppm * 1000.0).round() as i64, Ordering::Relaxed);
        self.frames_since_control = 0;
        self.fill_sum = 0.0;
        self.fill_samples = 0;
    }
}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;

    use super::*;
    use crate::ring::{Reader, ring};

    const PACKET_SAMPLES: usize = 704;
    const TARGET: usize = 1764; // 40 毫秒

    /// 模拟一段实时运行：声卡每 10 毫秒（按它自己的时钟）给出 480 帧 48kHz 的正弦波，
    /// 发送线程每 352/44100 秒（按主时钟）取走一包。`device_ppm` 是声卡时钟比主时钟
    /// 快多少。返回（管线统计，写入端，读取端，读到的全部采样）。
    fn run(
        seconds: f64,
        device_ppm: f64,
        drift_control: bool,
    ) -> (Arc<PipelineStats>, Writer, Reader, Vec<i16>) {
        run_with_late_reader(seconds, device_ppm, drift_control, 0.0)
    }

    /// 同 [`run`]，但发送线程晚 `reader_delay` 秒才开始取数据（采集先启动的情形）。
    fn run_with_late_reader(
        seconds: f64,
        device_ppm: f64,
        drift_control: bool,
        reader_delay: f64,
    ) -> (Arc<PipelineStats>, Writer, Reader, Vec<i16>) {
        let (writer, mut reader) = ring(44_100, TARGET);
        let mut pipeline = Pipeline::new(48_000, writer, drift_control.then_some(TARGET));
        let stats = pipeline.stats();

        let push_period = 480.0 / (48_000.0 * (1.0 + device_ppm * 1e-6));
        let read_period = 352.0 / 44_100.0;
        let mut next_push = 0.0f64;
        let mut next_read = reader_delay;
        let mut phase = 0.0f64;
        let mut chunk = vec![0.0f32; 960];
        let mut packet = [0i16; PACKET_SAMPLES];
        let mut heard = Vec::new();

        while next_push.min(next_read) < seconds {
            if next_push <= next_read {
                for frame in chunk.chunks_exact_mut(2) {
                    let value = (0.5 * phase.sin()) as f32;
                    frame[0] = value;
                    frame[1] = value;
                    phase = (phase + TAU * 1000.0 / 48_000.0) % TAU;
                }
                pipeline.push(&chunk);
                next_push += push_period;
            } else {
                reader.read(&mut packet);
                heard.extend_from_slice(&packet);
                next_read += read_period;
            }
        }
        (stats, pipeline.writer, reader, heard)
    }

    #[test]
    fn resamples_to_44k1_and_reports_level() {
        let (stats, _, _, heard) = run(2.0, 0.0, false);
        // 2 秒输入 96000 帧，输出约 88200 帧。
        assert!((95_500..=96_500).contains(&stats.input_frames()));
        let ratio = stats.output_frames() as f64 / stats.input_frames() as f64;
        assert!((ratio - 0.91875).abs() < 0.002, "比例 {ratio}");
        let peak = stats.take_peak();
        assert!((peak - 0.5).abs() < 0.01, "峰值 {peak}");
        assert_eq!(stats.take_peak(), 0.0);
        // 读到的声音里确实有信号，幅度约为满幅的一半。
        let loudest = heard
            .iter()
            .map(|sample| sample.unsigned_abs())
            .max()
            .unwrap();
        assert!((16_000..=16_800).contains(&loudest), "最大采样 {loudest}");
    }

    #[test]
    fn without_drift_control_a_fast_device_slowly_fills_the_buffer() {
        // 声卡快 500ppm，60 秒里多出约 1300 帧。
        let (stats, writer, _, _) = run(60.0, 500.0, false);
        assert_eq!(stats.correction_ppm(), 0.0);
        assert!(
            writer.fill_frames() > TARGET + 700,
            "水位 {}",
            writer.fill_frames()
        );
    }

    #[test]
    fn drift_control_holds_the_level_and_learns_the_clock_offset() {
        let (stats, writer, reader, _) = run(150.0, 500.0, true);
        // 控制的是"每次写入之后"的水位；两次写入之间还会被读走一到两包，
        // 所以随便一个时刻看到的水位在目标以下 900 帧到以上 300 帧之间都正常。
        let fill = writer.fill_frames();
        assert!(
            fill > TARGET - 950 && fill < TARGET + 300,
            "水位 {fill}，目标 {TARGET}"
        );
        // 声卡快 500ppm，就要少产出 500ppm。
        assert!(
            (stats.correction_ppm() + 500.0).abs() < 25.0,
            "修正 {}",
            stats.correction_ppm()
        );
        assert_eq!(reader.underruns(), 0);
        assert_eq!(reader.overflow_frames(), 0);
    }

    #[test]
    fn drift_control_also_handles_a_slow_device_without_dropouts() {
        let (stats, _, reader, heard) = run(150.0, -500.0, true);
        assert!(
            (stats.correction_ppm() - 500.0).abs() < 25.0,
            "修正 {}",
            stats.correction_ppm()
        );
        assert_eq!(reader.underruns(), 0);
        // 蓄水结束之后不应该再出现整包的静音。
        let silent_packets = heard[PACKET_SAMPLES * 20..]
            .chunks_exact(PACKET_SAMPLES)
            .filter(|packet| packet.iter().all(|sample| *sample == 0))
            .count();
        assert_eq!(silent_packets, 0);
    }

    #[test]
    fn a_reader_that_starts_late_does_not_inherit_the_backlog() {
        // 真机上出现过的情形：采集比发送早启动 3.5 秒，1 秒容量的缓冲在发送开始前就满了。
        // 修正前，这 1 秒的积压全部变成延迟，漂移修正一直顶在 -1000ppm 也消化不完。
        let (stats, writer, reader, _) = run_with_late_reader(30.0, 0.0, true, 3.5);
        let fill = writer.fill_frames();
        assert!(fill < TARGET + 300, "水位 {fill}，目标 {TARGET}");
        assert!(
            stats.correction_ppm().abs() < 100.0,
            "修正 {}",
            stats.correction_ppm()
        );
        // 积压被丢掉了：缓冲容量 44100 帧，目标 1764 帧。
        assert!(reader.trimmed_frames() > 40_000);
        assert_eq!(reader.underruns(), 0);
    }

    #[test]
    fn the_tone_stays_continuous_through_the_whole_chain() {
        // 相邻采样的差不应该出现突变：1kHz、半幅的正弦在 44.1kHz 下相邻采样最多差约 2330。
        let (_, _, _, heard) = run(20.0, 300.0, true);
        let left: Vec<i32> = heard[PACKET_SAMPLES * 20..]
            .iter()
            .step_by(2)
            .map(|sample| i32::from(*sample))
            .collect();
        let largest_step = left
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .max()
            .unwrap();
        assert!(largest_step < 2500, "相邻采样最大相差 {largest_step}");
    }
}
