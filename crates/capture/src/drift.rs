//! 漂移控制：让缓冲的水位稳在目标值附近。
//!
//! 声卡按它自己的晶振出数据，发送线程按电脑的主时钟取数据。两个时钟标称相同，
//! 实际会差百万分之几十：不管的话，水位会缓慢地一直涨（最后溢出）或一直跌
//! （最后断音）。
//!
//! 办法是盯着水位，微调重采样器的输出速率：水位偏低就多产出一点，偏高就少产出
//! 一点。调整量是百万分之几十到几百，听不出音高变化。
//!
//! 控制器是比例加积分：比例项对当前偏差做出反应，积分项记住"长期需要多少修正"，
//! 稳定后正好抵消两个时钟的固定偏差。水位本身抖动很大（数据是一段一段来的），
//! 所以先做平滑再控制。

/// 修正量的上限，百万分之一。
const MAX_PPM: f64 = 1000.0;
/// 比例系数：水位每偏 1 帧，修正多少 ppm。
const KP: f64 = 4.0;
/// 积分系数：按临界阻尼选取，响应不振荡。1 ppm 的修正相当于每秒 0.0441 帧。
const KI: f64 = KP * (KP * 0.0441) / 4.0;
/// 水位测量的平滑时间常数，秒。
const SMOOTHING_SECONDS: f64 = 1.0;

pub struct DriftController {
    target: f64,
    smoothed: Option<f64>,
    integral: f64,
    ppm: f64,
}

impl DriftController {
    pub fn new(target_frames: usize) -> Self {
        Self {
            target: target_frames as f64,
            smoothed: None,
            integral: 0.0,
            ppm: 0.0,
        }
    }

    /// 输入这段时间里的平均水位（帧）和经过的时间（秒），返回新的修正量（ppm）。
    /// 正数表示要多产出。
    pub fn update(&mut self, fill_frames: f64, dt: f64) -> f64 {
        let smoothed = match self.smoothed {
            None => fill_frames,
            Some(previous) => {
                let alpha = (dt / SMOOTHING_SECONDS).min(1.0);
                previous + (fill_frames - previous) * alpha
            }
        };
        self.smoothed = Some(smoothed);

        let error = self.target - smoothed;
        let unclamped = KP * error + self.integral;
        self.ppm = unclamped.clamp(-MAX_PPM, MAX_PPM);
        // 输出已经顶到上限时不再累加积分，否则偏差消除后要很久才退得回来。
        if unclamped == self.ppm {
            self.integral = (self.integral + KI * error * dt).clamp(-MAX_PPM, MAX_PPM);
        }
        self.ppm
    }

    /// 当前修正量，ppm。
    pub fn ppm(&self) -> f64 {
        self.ppm
    }

    /// 平滑后的水位，帧。
    pub fn smoothed_fill(&self) -> Option<f64> {
        self.smoothed
    }

    /// 断音或重新开始之后调用：忘掉水位的历史，但保留积分项
    /// （两个时钟的固定偏差不会因为一次断音而改变）。
    pub fn restart(&mut self) {
        self.smoothed = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 模拟：水位每秒因时钟偏差变化 `skew_ppm`（正数表示数据来得偏多），
    /// 控制器每 0.1 秒调整一次。返回各时刻的（水位，修正量）。
    fn simulate(start_fill: f64, skew_ppm: f64, seconds: f64) -> Vec<(f64, f64)> {
        let mut controller = DriftController::new(1764);
        let mut fill = start_fill;
        let mut trace = Vec::new();
        let dt = 0.1;
        let mut ppm = 0.0;
        for _ in 0..(seconds / dt) as usize {
            fill += (skew_ppm + ppm) * 1e-6 * 44_100.0 * dt;
            ppm = controller.update(fill, dt);
            trace.push((fill, ppm));
        }
        trace
    }

    #[test]
    fn holds_the_target_against_a_constant_clock_offset() {
        // 数据来得比标称快 80ppm：稳定后修正量应约为 -80ppm，水位回到目标。
        let trace = simulate(1764.0, 80.0, 180.0);
        let (fill, ppm) = *trace.last().unwrap();
        assert!((fill - 1764.0).abs() < 5.0, "水位 {fill}");
        assert!((ppm + 80.0).abs() < 3.0, "修正量 {ppm}");
    }

    #[test]
    fn recovers_from_a_low_buffer_without_overshooting_much() {
        // 起始水位只有目标的一半。
        let trace = simulate(882.0, 0.0, 120.0);
        let highest = trace.iter().map(|(fill, _)| *fill).fold(f64::MIN, f64::max);
        let (fill, ppm) = *trace.last().unwrap();
        assert!((fill - 1764.0).abs() < 5.0, "水位 {fill}");
        assert!(ppm.abs() < 3.0, "修正量 {ppm}");
        // 临界阻尼：冲过目标的幅度应该很小。
        assert!(highest < 1764.0 * 1.1, "最高冲到 {highest}");
        // 30 秒内应该已经回到目标附近。
        assert!(
            (trace[300].0 - 1764.0).abs() < 200.0,
            "30 秒时 {}",
            trace[300].0
        );
    }

    #[test]
    fn output_is_clamped() {
        let mut controller = DriftController::new(1764);
        assert_eq!(controller.update(0.0, 0.1), MAX_PPM);
        assert_eq!(controller.update(100_000.0, 10.0), -MAX_PPM);
    }

    #[test]
    fn integral_does_not_wind_up_while_saturated() {
        // 长时间顶在上限之后，偏差一消失，修正量应该很快降下来，而不是继续顶着。
        let mut controller = DriftController::new(1764);
        for _ in 0..600 {
            controller.update(0.0, 0.1);
        }
        controller.restart();
        let ppm = controller.update(1764.0, 0.1);
        assert!(ppm.abs() < 50.0, "修正量 {ppm}");
    }

    #[test]
    fn measurement_jitter_is_smoothed() {
        // 水位在目标上下各 400 帧来回跳（数据一段一段到达造成的），修正量不应跟着大幅摆动。
        let mut controller = DriftController::new(1764);
        let mut swings = Vec::new();
        for step in 0..600 {
            let jitter = if step % 2 == 0 { 400.0 } else { -400.0 };
            swings.push(controller.update(1764.0 + jitter, 0.1));
        }
        let late = &swings[300..];
        let largest = late.iter().fold(0.0f64, |m, ppm| m.max(ppm.abs()));
        assert!(largest < 400.0, "修正量摆到了 {largest}");
    }

    #[test]
    fn restart_keeps_the_learned_offset() {
        let mut controller = DriftController::new(1764);
        let mut fill = 1764.0;
        let mut ppm = 0.0;
        for _ in 0..1800 {
            fill += (80.0 + ppm) * 1e-6 * 44_100.0 * 0.1;
            ppm = controller.update(fill, 0.1);
        }
        controller.restart();
        assert_eq!(controller.smoothed_fill(), None);
        // 重新开始后第一次更新（水位正好在目标上）仍然给出学到的 -80ppm 左右。
        let ppm = controller.update(1764.0, 0.1);
        assert!((ppm + 80.0).abs() < 5.0, "修正量 {ppm}");
    }
}
