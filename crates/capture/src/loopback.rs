//! 采集系统正在播放的声音（WASAPI loopback）。
//!
//! Windows 允许以"回环"方式打开一个输出设备：读到的就是系统混音之后、送往这个
//! 设备的声音。我们打开默认输出设备，在一个专门的线程里不断读取，把每一段数据
//! 转成立体声浮点后交给调用方提供的处理函数。
//!
//! 两个细节：
//!
//! - **静音保活。** 没有任何程序出声时，回环流不产出数据，时间轴上就出现空洞。
//!   所以我们同时往这个设备播放一路静音，让它一直处于工作状态，回环流也就
//!   一直按声卡的时钟出数据。
//! - **COM 对象不能跨线程。** 所有 Windows 音频对象都在采集线程里创建和使用。
//!
//! 调用 Windows 接口的代码只在 Windows 上、并且开启 `wasapi` 特性时才编译。
//! 其他情况下 [`Loopback::start`] 直接返回"不支持"。
//!
//! - **跟随默认设备。** 采集线程每秒看一次系统的默认输出设备是不是还是打开的
//!   这一个；换了就通过 [`Loopback::device_changed`] 告诉调用方，由调用方重新打开。
//! - **系统音量。** 回环采到的声音不受系统音量影响，所以调音量键音箱不会跟着变。
//!   采集线程顺带每 0.1 秒读一次这个设备的主音量（[`Loopback::volume`]），
//!   也可以替调用方改它（[`Loopback::set_volume`]），由调用方决定怎么同步到音箱。
//!
//! 注意：这部分代码无法在 Claude 的开发环境里编译或运行，只用替身库检查过类型。
//! 采集、"跟随默认设备"和读写系统音量都已在真机上跑通（截至 2026-11-27）。

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::decode::SampleFormat;

/// 采集线程把数据交给它：交错的立体声浮点，采样率是设备的采样率。
pub type Sink = Box<dyn FnMut(&[f32]) + Send>;

/// 等采集线程打开设备的时间上限。
const START_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// 设备的显示名称，例如"扬声器 (Realtek Audio)"。
    pub name: String,
    pub sample_rate: u32,
    /// 设备混音格式的声道数。交给处理函数的数据已经统一成立体声。
    pub channels: usize,
    pub format: SampleFormat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// 不是 Windows，或者编译时关掉了 `wasapi` 特性。
    Unsupported,
    /// 系统里没有可用的默认输出设备。
    NoOutputDevice,
    /// 设备的采样格式不在支持范围内。
    Format(String),
    /// 调用 Windows 音频接口失败。
    Device(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unsupported => {
                f.write_str("当前的构建不支持采集系统声音（需要 Windows，并开启 wasapi 特性）")
            }
            Error::NoOutputDevice => f.write_str("没有找到默认的音频输出设备"),
            Error::Format(what) => write!(f, "不支持输出设备的采样格式：{what}"),
            Error::Device(what) => write!(f, "音频设备出错：{what}"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    /// 采集线程在运行中途出错时，把原因留在这里。
    error: Mutex<Option<String>>,
    /// 系统报告"数据不连续"的次数（采集端来不及读，丢了数据）。
    discontinuities: AtomicU64,
    /// 系统的默认输出设备已经不是我们打开的这一个了。
    device_changed: AtomicBool,
    volume: Mutex<VolumeState>,
}

/// 系统的主音量。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Volume {
    /// 0 到 1，对应音量滑块的 0% 到 100%。
    pub scalar: f32,
    pub muted: bool,
}

#[derive(Default)]
struct VolumeState {
    /// 采集线程最近一次读到的音量；读不到时为 `None`。
    current: Option<Volume>,
    /// 调用方要求改成的音量，等采集线程去执行。
    request: Option<f32>,
}

pub struct Loopback {
    info: DeviceInfo,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Loopback {
    /// 打开默认输出设备并开始采集。
    ///
    /// `make_sink` 在设备打开之后、采集开始之前被调用一次（在采集线程里），
    /// 拿到设备信息（主要是采样率），返回处理数据的函数。
    pub fn start(
        make_sink: impl FnOnce(&DeviceInfo) -> Sink + Send + 'static,
    ) -> Result<Self, Error> {
        let shared = Arc::new(Shared::default());
        let (ready_sender, ready_receiver) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("loopcast-capture".into())
            .spawn({
                let shared = shared.clone();
                move || {
                    let mut ready = Some(ready_sender);
                    let result = platform::run(Box::new(make_sink), &shared, &mut ready);
                    if let Err(error) = result {
                        match ready.take() {
                            // 还没开始采集就失败了：直接告诉 start 的调用方。
                            Some(sender) => {
                                let _ = sender.send(Err(error));
                            }
                            // 采集中途失败：留给 error() 查询。
                            None => {
                                *shared
                                    .error
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                                    Some(error.to_string());
                            }
                        }
                    }
                }
            })
            .map_err(|error| Error::Device(format!("启动采集线程：{error}")))?;

        match ready_receiver.recv_timeout(START_TIMEOUT) {
            Ok(Ok(info)) => Ok(Self {
                info,
                shared,
                thread: Some(thread),
            }),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                shared.stop.store(true, Ordering::Relaxed);
                Err(Error::Device("打开音频设备超时".into()))
            }
        }
    }

    pub fn info(&self) -> &DeviceInfo {
        &self.info
    }

    /// 采集线程如果中途出错停下了，这里给出原因；仍在正常采集时为 `None`。
    pub fn error(&self) -> Option<String> {
        self.shared
            .error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn discontinuities(&self) -> u64 {
        self.shared.discontinuities.load(Ordering::Relaxed)
    }

    /// 系统的默认输出设备是否已经换成了别的。换了之后这里仍在采集旧设备
    /// （多半只剩静音），调用方应当丢掉这个对象，重新 [`Loopback::start`]。
    pub fn device_changed(&self) -> bool {
        self.shared.device_changed.load(Ordering::Relaxed)
    }

    /// 正在采集的这个设备的主音量。读不到（设备不支持，或者这个构建不调用
    /// Windows 接口）时为 `None`。[`Loopback::set_volume`] 的请求还没执行完时
    /// 也是 `None`，免得调用方把改之前的旧值当成新值。
    pub fn volume(&self) -> Option<Volume> {
        let state = self.volume_state();
        if state.request.is_some() {
            None
        } else {
            state.current
        }
    }

    /// 要求把这个设备的主音量改成 `scalar`（0 到 1）。由采集线程在 0.1 秒内执行。
    pub fn set_volume(&self, scalar: f32) {
        self.volume_state().request = Some(scalar.clamp(0.0, 1.0));
    }

    fn volume_state(&self) -> std::sync::MutexGuard<'_, VolumeState> {
        self.shared
            .volume
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

type MakeSink = Box<dyn FnOnce(&DeviceInfo) -> Sink + Send>;
type Ready = Option<Sender<Result<DeviceInfo, Error>>>;

#[cfg(not(all(windows, feature = "wasapi")))]
mod platform {
    use super::{Error, MakeSink, Ready, Shared};

    pub(super) fn run(_: MakeSink, _: &Shared, _: &mut Ready) -> Result<(), Error> {
        Err(Error::Unsupported)
    }
}

#[cfg(all(windows, feature = "wasapi"))]
mod platform {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use wasapi::{BufferFlags, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::System::Com::CLSCTX_ALL;

    use super::{DeviceInfo, Error, MakeSink, Ready, Shared, Volume};
    use crate::decode::{self, SampleFormat};

    /// 每隔这么久看一次有没有新数据。
    const POLL: Duration = Duration::from_millis(2);
    /// WASAPI 的缓冲时长，单位是 100 纳秒。采集端留 200 毫秒，防止我们偶尔来不及读。
    const CAPTURE_BUFFER_HNS: i64 = 2_000_000;
    /// 静音保活流的缓冲，40 毫秒。
    const RENDER_BUFFER_HNS: i64 = 400_000;
    /// 每隔这么久看一次系统的默认输出设备有没有换。
    const DEVICE_CHECK: Duration = Duration::from_secs(1);
    /// 每隔这么久读一次系统音量，顺带执行改音量的请求。
    const VOLUME_CHECK: Duration = Duration::from_millis(100);

    /// 执行调用方改音量的请求（如果有），然后把当前的系统音量记下来。
    /// 任何一步失败都当作"这个设备的音量读写不了"，之后不再尝试。
    fn sync_volume(endpoint: &mut Option<IAudioEndpointVolume>, shared: &Shared) {
        let mut state = shared
            .volume
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let request = state.request.take();
        state.current = None;
        let Some(volume) = endpoint.as_ref() else {
            return;
        };
        match apply_and_read(volume, request) {
            Ok(volume) => state.current = Some(volume),
            Err(_) => *endpoint = None,
        }
    }

    fn apply_and_read(
        volume: &IAudioEndpointVolume,
        request: Option<f32>,
    ) -> windows::core::Result<Volume> {
        // SAFETY：`volume` 是采集线程在自己初始化的 COM 环境里取得的接口，只在该线程使用；
        // "事件上下文"指针按接口约定可以为空。
        unsafe {
            if let Some(scalar) = request {
                volume.SetMasterVolumeLevelScalar(scalar, std::ptr::null())?;
            }
            Ok(Volume {
                scalar: volume.GetMasterVolumeLevelScalar()?,
                muted: volume.GetMute()?.as_bool(),
            })
        }
    }

    /// 把 Windows 接口的错误包上一句说明。
    fn device<E: std::fmt::Display>(context: &'static str) -> impl FnOnce(E) -> Error {
        move |error| Error::Device(format!("{context}：{error}"))
    }

    fn sample_format(mix: &WaveFormat) -> Result<SampleFormat, Error> {
        let kind = mix
            .get_subformat()
            .map_err(|error| Error::Format(error.to_string()))?;
        match (kind, mix.get_bitspersample()) {
            (SampleType::Float, 32) => Ok(SampleFormat::Float32),
            (SampleType::Int, 16) => Ok(SampleFormat::Int16),
            (SampleType::Int, 24) => Ok(SampleFormat::Int24),
            (SampleType::Int, 32) => Ok(SampleFormat::Int32),
            (_, bits) => Err(Error::Format(format!("{bits} 位"))),
        }
    }

    pub(super) fn run(
        make_sink: MakeSink,
        shared: &Shared,
        ready: &mut Ready,
    ) -> Result<(), Error> {
        wasapi::initialize_mta()
            .ok()
            .map_err(device("初始化 COM"))?;
        let enumerator = DeviceEnumerator::new().map_err(device("枚举音频设备"))?;
        let output = enumerator
            .get_default_device(&Direction::Render)
            .map_err(|_| Error::NoOutputDevice)?;
        let name = output
            .get_friendlyname()
            .unwrap_or_else(|_| "（未知设备）".into());
        // 读不到标识时就不做"默认设备换了没有"的检查。
        let opened_id = output.get_id().ok();
        // 取不到音量接口时，音量就一直是"读不到"，其余功能不受影响。
        // SAFETY：`output` 是本线程刚取得的设备对象；Activate 只是向它要另一个接口。
        let mut endpoint_volume = unsafe {
            output
                .as_immdevice()
                .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
        }
        .ok();

        // 静音保活流：往设备播放静音，让回环流持续出数据。
        let mut render = output.get_iaudioclient().map_err(device("打开输出设备"))?;
        let mix = render.get_mixformat().map_err(device("读取混音格式"))?;
        let format = sample_format(&mix)?;
        let sample_rate: u32 = mix.get_samplespersec();
        let channels = usize::from(mix.get_nchannels());
        let block_align = mix.get_blockalign() as usize;
        render
            .initialize_client(
                &mix,
                &Direction::Render,
                &StreamMode::PollingShared {
                    autoconvert: false,
                    buffer_duration_hns: RENDER_BUFFER_HNS,
                },
            )
            .map_err(device("初始化静音保活流"))?;
        let render_client = render
            .get_audiorenderclient()
            .map_err(device("取得播放接口"))?;
        let render_frames = render
            .get_buffer_size()
            .map_err(device("读取播放缓冲大小"))? as usize;
        let silence = vec![0u8; render_frames * block_align];

        // 回环采集流：以"采集"方向打开同一个输出设备。
        let mut capture = output.get_iaudioclient().map_err(device("打开回环采集"))?;
        capture
            .initialize_client(
                &mix,
                &Direction::Capture,
                &StreamMode::PollingShared {
                    autoconvert: false,
                    buffer_duration_hns: CAPTURE_BUFFER_HNS,
                },
            )
            .map_err(device("初始化回环采集"))?;
        let capture_client = capture
            .get_audiocaptureclient()
            .map_err(device("取得采集接口"))?;
        let capture_frames = capture
            .get_buffer_size()
            .map_err(device("读取采集缓冲大小"))? as usize;
        let mut raw = vec![0u8; capture_frames * block_align];

        let info = DeviceInfo {
            name,
            sample_rate,
            channels,
            format,
        };
        let mut sink = make_sink(&info);
        render.start_stream().map_err(device("启动静音保活流"))?;
        capture.start_stream().map_err(device("启动回环采集"))?;
        if let Some(sender) = ready.take() {
            let _ = sender.send(Ok(info));
        }

        let mut stereo: Vec<f32> = Vec::new();
        let mut device_checked = Instant::now();
        let mut volume_checked = Instant::now();
        sync_volume(&mut endpoint_volume, shared);
        while !shared.stop.load(Ordering::Relaxed) {
            if volume_checked.elapsed() >= VOLUME_CHECK {
                volume_checked = Instant::now();
                sync_volume(&mut endpoint_volume, shared);
            }
            if device_checked.elapsed() >= DEVICE_CHECK {
                device_checked = Instant::now();
                // 查不到默认设备（比如设备刚被拔掉）时不下结论：采集自己会报错。
                let current = enumerator
                    .get_default_device(&Direction::Render)
                    .and_then(|device| device.get_id())
                    .ok();
                if opened_id.is_some() && current.is_some() && opened_id != current {
                    shared.device_changed.store(true, Ordering::Relaxed);
                }
            }

            // 把保活流的缓冲填满静音。
            let space = render
                .get_available_space_in_frames()
                .map_err(device("查询播放缓冲空位"))? as usize;
            let space = space.min(render_frames);
            if space > 0 {
                render_client
                    .write_to_device(
                        space,
                        &silence[..space * block_align],
                        Some(BufferFlags {
                            data_discontinuity: false,
                            silent: true,
                            timestamp_error: false,
                        }),
                    )
                    .map_err(device("写入静音"))?;
            }

            // 读走所有已经到达的数据。
            while capture_client
                .get_next_packet_size()
                .map_err(device("查询采集数据"))?
                .unwrap_or(0)
                > 0
            {
                let (frames, buffer) = capture_client
                    .read_from_device(&mut raw)
                    .map_err(device("读取采集数据"))?;
                let frames = (frames as usize).min(capture_frames);
                if buffer.flags.data_discontinuity {
                    shared.discontinuities.fetch_add(1, Ordering::Relaxed);
                }
                stereo.clear();
                if buffer.flags.silent {
                    // 系统标记这一段是静音时，缓冲里的内容不保证是零。
                    stereo.resize(frames * 2, 0.0);
                } else {
                    decode::to_stereo(format, channels, &raw[..frames * block_align], &mut stereo);
                }
                sink(&stereo);
            }

            std::thread::sleep(POLL);
        }

        let _ = capture.stop_stream();
        let _ = render.stop_stream();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(all(windows, feature = "wasapi")))]
    #[test]
    fn reports_unsupported_where_there_is_no_wasapi() {
        let result = Loopback::start(|_| Box::new(|_| {}));
        assert_eq!(result.err(), Some(Error::Unsupported));
    }

    #[test]
    fn errors_read_naturally() {
        assert!(Error::NoOutputDevice.to_string().contains("输出设备"));
        assert!(
            Error::Device("读取采集数据：0x88890004".into())
                .to_string()
                .contains("0x88890004")
        );
    }
}
