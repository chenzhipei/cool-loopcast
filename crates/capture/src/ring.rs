//! 采集线程和发送线程之间的缓冲。
//!
//! 采集线程按声卡的节奏一小段一小段地写入，发送线程每 8 毫秒取走一包。
//! 两边的节奏不同步，中间需要一段缓冲垫着；垫得越厚越不容易断音，但延迟也越大。
//!
//! 读取端有两条规则，都是为了让水位待在目标值附近：
//!
//! - **蓄水。** 缓冲从空开始（或者读空了一次）之后，要等水位回到目标值才重新开始
//!   出声，期间输出静音。否则刚有一点数据就被取走，会一直在断音的边缘。
//! - **丢弃积压。** 开始出声的那一刻，如果缓冲里的数据比目标多，多出来的旧数据直接
//!   丢掉；运行中如果水位远高于目标，也这样处理。缓冲里每多 1 毫秒数据，声音就晚
//!   1 毫秒；而漂移修正每秒最多只能消化约 1 毫秒的积压，大的积压只能丢。
//!   （采集比发送先启动几秒是常事，没有这条规则，这几秒就会全部变成延迟。）

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

const CHANNELS: usize = 2;
/// 运行中水位比目标高出这么多帧（200 毫秒）就丢弃积压，回到目标。
const RESYNC_MARGIN_FRAMES: usize = 8820;

struct Shared {
    /// 交错的立体声采样。
    queue: Mutex<VecDeque<i16>>,
    capacity_frames: usize,
    /// 因为缓冲满而丢掉的帧数。
    overflow_frames: AtomicU64,
    /// 读取端要数据而缓冲不够的次数。
    underruns: AtomicU64,
    /// 读取端是否处于正常出声状态（已经蓄够水）。
    primed: AtomicBool,
    /// 为了把水位拉回目标而丢掉的旧数据，帧。
    trimmed_frames: AtomicU64,
    /// 每次开始出声、每次丢弃积压都加一。水位的历史从这一刻起作废。
    epoch: AtomicU64,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, VecDeque<i16>> {
        // 持锁期间只做内存拷贝，不会 panic；即便中毒，里面的数据仍然可用。
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 创建一个最多容纳 `capacity_frames` 帧的缓冲，返回写入端和读取端。
/// 读取端蓄到 `target_frames` 帧才开始出声。
pub fn ring(capacity_frames: usize, target_frames: usize) -> (Writer, Reader) {
    let shared = Arc::new(Shared {
        queue: Mutex::new(VecDeque::with_capacity(capacity_frames * CHANNELS)),
        capacity_frames,
        overflow_frames: AtomicU64::new(0),
        underruns: AtomicU64::new(0),
        primed: AtomicBool::new(false),
        trimmed_frames: AtomicU64::new(0),
        epoch: AtomicU64::new(0),
    });
    (
        Writer {
            shared: shared.clone(),
        },
        Reader {
            shared,
            target_frames: target_frames.min(capacity_frames),
        },
    )
}

pub struct Writer {
    shared: Arc<Shared>,
}

impl Writer {
    /// 写入交错的立体声采样。放不下的部分丢弃并计数：
    /// 缓冲满说明读取端停了或者慢了，这时丢新数据比无限堆积好。
    pub fn push(&self, samples: &[i16]) {
        debug_assert_eq!(samples.len() % CHANNELS, 0);
        let mut queue = self.shared.lock();
        let room_frames = self.shared.capacity_frames - queue.len() / CHANNELS;
        let frames = samples.len() / CHANNELS;
        let accepted = frames.min(room_frames);
        queue.extend(&samples[..accepted * CHANNELS]);
        drop(queue);
        if accepted < frames {
            self.shared
                .overflow_frames
                .fetch_add((frames - accepted) as u64, Ordering::Relaxed);
        }
    }

    /// 当前水位，单位帧。
    pub fn fill_frames(&self) -> usize {
        self.shared.lock().len() / CHANNELS
    }

    pub fn overflow_frames(&self) -> u64 {
        self.shared.overflow_frames.load(Ordering::Relaxed)
    }

    pub fn underruns(&self) -> u64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }

    /// 读取端是否正在正常取数据。蓄水期间为 `false`，这时水位不反映时钟偏差。
    pub fn reader_primed(&self) -> bool {
        self.shared.primed.load(Ordering::Relaxed)
    }

    /// 读取端每次开始出声或丢弃积压后，这个数会变。
    pub fn epoch(&self) -> u64 {
        self.shared.epoch.load(Ordering::Relaxed)
    }

    /// 一个只读的观察口，可以交给别的线程看水位和计数。
    pub fn monitor(&self) -> Monitor {
        Monitor {
            shared: self.shared.clone(),
        }
    }
}

/// 缓冲的只读观察口。
#[derive(Clone)]
pub struct Monitor {
    shared: Arc<Shared>,
}

impl Monitor {
    /// 当前水位，帧。
    pub fn fill_frames(&self) -> usize {
        self.shared.lock().len() / CHANNELS
    }

    /// 读取端要数据而缓冲不够的次数。
    pub fn underruns(&self) -> u64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }

    /// 因为缓冲满而没能写进去的帧数。
    pub fn overflow_frames(&self) -> u64 {
        self.shared.overflow_frames.load(Ordering::Relaxed)
    }

    /// 为了把水位拉回目标而丢掉的旧数据，帧。
    pub fn trimmed_frames(&self) -> u64 {
        self.shared.trimmed_frames.load(Ordering::Relaxed)
    }
}

pub struct Reader {
    shared: Arc<Shared>,
    target_frames: usize,
}

impl Reader {
    /// 填满 `out`（交错立体声）。数据不够的部分补静音。返回实际取到的帧数。
    pub fn read(&mut self, out: &mut [i16]) -> usize {
        debug_assert_eq!(out.len() % CHANNELS, 0);
        let wanted = out.len() / CHANNELS;
        let mut queue = self.shared.lock();
        let mut available = queue.len() / CHANNELS;
        // 水位应该待在这里：目标值，但至少够这一次读取。
        let level = self.target_frames.max(wanted);

        let primed = self.shared.primed.load(Ordering::Relaxed);
        if !primed && available < level {
            drop(queue);
            out.fill(0);
            return 0;
        }
        if !primed || available > level + RESYNC_MARGIN_FRAMES {
            // 开始出声，或者积压过多：丢掉目标以上的旧数据，留下最新的。
            let excess = available - level;
            queue.drain(..excess * CHANNELS);
            available = level;
            self.shared
                .trimmed_frames
                .fetch_add(excess as u64, Ordering::Relaxed);
            self.shared.primed.store(true, Ordering::Relaxed);
            self.shared.epoch.fetch_add(1, Ordering::Relaxed);
        }

        let taken = wanted.min(available);
        for (slot, sample) in out.iter_mut().zip(queue.drain(..taken * CHANNELS)) {
            *slot = sample;
        }
        drop(queue);
        if taken < wanted {
            out[taken * CHANNELS..].fill(0);
            self.shared.underruns.fetch_add(1, Ordering::Relaxed);
            self.shared.primed.store(false, Ordering::Relaxed);
        }
        taken
    }

    /// 把缓冲里现有的数据全部取走，追加到 `out`。不受蓄水规则影响（录音用）。
    pub fn drain_into(&mut self, out: &mut Vec<i16>) -> usize {
        let mut queue = self.shared.lock();
        let frames = queue.len() / CHANNELS;
        out.extend(queue.drain(..frames * CHANNELS));
        frames
    }

    pub fn fill_frames(&self) -> usize {
        self.shared.lock().len() / CHANNELS
    }

    pub fn underruns(&self) -> u64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }

    pub fn overflow_frames(&self) -> u64 {
        self.shared.overflow_frames.load(Ordering::Relaxed)
    }

    pub fn trimmed_frames(&self) -> u64 {
        self.shared.trimmed_frames.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(range: std::ops::Range<i16>) -> Vec<i16> {
        range.flat_map(|n| [n, -n]).collect()
    }

    #[test]
    fn stays_silent_until_the_target_level_is_reached() {
        let (writer, mut reader) = ring(1000, 100);
        writer.push(&frames(0..60));
        let mut out = [7i16; 20];
        assert_eq!(reader.read(&mut out), 0);
        assert_eq!(out, [0; 20]);
        // 蓄水期间不算断音，数据也没有被取走。
        assert_eq!(reader.underruns(), 0);
        assert_eq!(reader.fill_frames(), 60);
        assert!(!writer.reader_primed());

        writer.push(&frames(60..100));
        assert_eq!(reader.read(&mut out), 10);
        assert!(writer.reader_primed());
        assert_eq!(out[..4], [0, 0, 1, -1]);
        assert_eq!(reader.fill_frames(), 90);
    }

    #[test]
    fn delivers_samples_in_order() {
        let (writer, mut reader) = ring(1000, 6);
        writer.push(&frames(0..10));
        let mut out = [0i16; 12];
        // 目标 6 帧而缓冲里有 10 帧：开始出声时丢掉最旧的 4 帧，从第 4 帧起播。
        assert_eq!(reader.read(&mut out), 6);
        assert_eq!(out, [4, -4, 5, -5, 6, -6, 7, -7, 8, -8, 9, -9]);
        assert_eq!(reader.trimmed_frames(), 4);

        writer.push(&frames(10..14));
        assert_eq!(reader.read(&mut out[..8]), 4);
        assert_eq!(out[..8], [10, -10, 11, -11, 12, -12, 13, -13]);
        assert_eq!(reader.trimmed_frames(), 4);
    }

    #[test]
    fn a_backlog_built_up_before_the_reader_starts_is_discarded() {
        // 采集先跑了一阵，缓冲已经满了（1000 帧），读取端才开始。
        let (writer, mut reader) = ring(1000, 100);
        writer.push(&frames(0..1000));
        writer.push(&frames(0..50));
        assert_eq!(writer.overflow_frames(), 50);
        let epoch = writer.epoch();

        let mut out = [0i16; 20];
        assert_eq!(reader.read(&mut out), 10);
        // 留下的是最新的 100 帧（900..1000），其余 900 帧丢弃。
        assert_eq!(out[..2], [900, -900]);
        assert_eq!(reader.trimmed_frames(), 900);
        assert_eq!(reader.fill_frames(), 90);
        assert_ne!(writer.epoch(), epoch);
    }

    #[test]
    fn a_large_backlog_while_running_is_also_discarded_but_a_small_one_is_left_alone() {
        let (writer, mut reader) = ring(100_000, 100);
        let monitor = writer.monitor();
        writer.push(&frames(0..100));
        let mut out = [0i16; 20];
        assert_eq!(reader.read(&mut out), 10);
        let epoch = writer.epoch();

        // 比目标多几百帧：属于正常波动，交给漂移修正慢慢消化。
        writer.push(&frames(0..500));
        assert_eq!(reader.read(&mut out), 10);
        assert_eq!(monitor.trimmed_frames(), 0);
        assert_eq!(writer.epoch(), epoch);

        // 比目标多出 200 毫秒以上：直接回到目标水位。
        let big: Vec<i16> = vec![1; 2 * 10_000];
        writer.push(&big);
        assert_eq!(reader.read(&mut out), 10);
        assert_eq!(monitor.fill_frames(), 90);
        assert!(monitor.trimmed_frames() > 10_000);
        assert_ne!(writer.epoch(), epoch);
        assert_eq!(monitor.underruns(), 0);
        assert_eq!(monitor.overflow_frames(), 0);
    }

    #[test]
    fn running_dry_pads_with_silence_counts_once_and_refills_before_resuming() {
        let (writer, mut reader) = ring(1000, 8);
        writer.push(&frames(0..12));
        let mut out = [9i16; 24];
        assert_eq!(reader.read(&mut out), 12);
        assert_eq!(out[22..], [11, -11]);

        // 再要 12 帧，只来了 1 帧：给出这 1 帧，其余补静音，记一次断音。
        writer.push(&frames(50..51));
        assert_eq!(reader.read(&mut out), 1);
        assert_eq!(out[..2], [50, -50]);
        assert!(out[2..].iter().all(|sample| *sample == 0));
        assert_eq!(reader.underruns(), 1);
        assert!(!writer.reader_primed());

        // 之后要重新蓄到目标水位才继续，蓄水期间不重复计数。
        writer.push(&frames(0..5));
        assert_eq!(reader.read(&mut out[..4]), 0);
        assert_eq!(out[..4], [0, 0, 0, 0]);
        assert_eq!(reader.underruns(), 1);
        writer.push(&frames(5..8));
        assert_eq!(reader.read(&mut out[..4]), 2);
        assert_eq!(out[..4], [0, 0, 1, -1]);
        assert_eq!(reader.trimmed_frames(), 0);
    }

    #[test]
    fn overflow_drops_new_data_and_counts_it() {
        let (writer, mut reader) = ring(10, 1);
        writer.push(&frames(0..8));
        writer.push(&frames(8..15));
        assert_eq!(writer.fill_frames(), 10);
        assert_eq!(writer.overflow_frames(), 5);

        let mut out = [0i16; 20];
        assert_eq!(reader.read(&mut out), 10);
        assert_eq!(out[18..], [9, -9]);
    }

    #[test]
    fn drain_takes_everything_regardless_of_priming() {
        let (writer, mut reader) = ring(1000, 500);
        writer.push(&frames(0..3));
        let mut out = vec![42i16];
        assert_eq!(reader.drain_into(&mut out), 3);
        assert_eq!(out, [42, 0, 0, 1, -1, 2, -2]);
        assert_eq!(reader.fill_frames(), 0);
    }

    #[test]
    fn target_larger_than_a_read_is_respected_and_small_targets_still_need_a_full_read() {
        // 目标水位比一次读取小时，至少要够这一次读取才开始。
        let (writer, mut reader) = ring(1000, 2);
        writer.push(&frames(0..3));
        let mut out = [0i16; 8];
        assert_eq!(reader.read(&mut out), 0);
        writer.push(&frames(3..4));
        assert_eq!(reader.read(&mut out), 4);
    }

    #[test]
    fn works_across_threads() {
        let (writer, mut reader) = ring(100_000, 1);
        let producer = std::thread::spawn(move || {
            for chunk in 0..100i16 {
                writer.push(&frames(chunk * 100..(chunk + 1) * 100));
            }
        });
        producer.join().unwrap();
        let mut all = Vec::new();
        reader.drain_into(&mut all);
        assert_eq!(all, frames(0..10_000));
    }
}
