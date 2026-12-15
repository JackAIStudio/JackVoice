use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig, StreamError};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, LazyLock};
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("{0}")]
    Message(String),
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InputDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    /// 虚拟输入可以由用户或系统指定，但不在故障时盲选为备用。
    #[serde(skip)]
    pub is_virtual: bool,
}

/// The device the user wants JackVoice to prefer. An empty preference means
/// "follow the operating-system default". `name` is retained separately so
/// settings can still explain an offline device whose stable ID cannot be
/// resolved at the moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputDevicePreference {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveInputDevice {
    pub id: String,
    pub name: String,
}

/// How capture deviated from the user's chosen device. The UI turns these
/// into visible notices instead of failing (or switching) silently.
#[derive(Debug, Clone)]
pub enum AudioNotice {
    /// 仅表示尝试打开；收到音频后才能成为实际输入。
    Opening {
        device: ActiveInputDevice,
        using_fallback: bool,
    },
    /// Every successful capture reports its actual device. This is runtime
    /// state, not a request to overwrite the user's saved preference.
    CaptureStarted {
        actual: ActiveInputDevice,
        using_fallback: bool,
    },
    /// The active device failed mid-session and no replacement could be started yet.
    DeviceLost { previous: ActiveInputDevice },
    /// Capture resumed on `actual` after a mid-session failure.
    DeviceChanged {
        previous: ActiveInputDevice,
        actual: ActiveInputDevice,
        using_fallback: bool,
    },
}

enum ControlMsg {
    Stop,
    Opened(u64),
    Frame(u64, Vec<u8>),
    StreamError(u64, String),
}

// 正常启动不接触输出设备。恢复优先于改用备用设备，每轮只试一次。
const WAKE_OUTPUT_AFTER: Duration = Duration::from_millis(180);
const NEXT_INPUT_AFTER: Duration = Duration::from_millis(1500);
pub const INPUT_START_LIMIT: Duration = Duration::from_secs(5);
const INPUT_QUEUE_SIZE: usize = 512;
const INPUT_STALL: Duration = Duration::from_secs(4);

/// How long to wait between reconnect attempts after the mic disappears mid-session.
const RECONNECT_RETRY_WAIT: Duration = Duration::from_millis(500);

/// 只持有控制端。即使驱动仍卡在打开设备的系统调用里，也可以先请求停止。
pub struct AudioCapture(Arc<CaptureControl>);

struct CaptureControl {
    tx: SyncSender<ControlMsg>,
    stopped: AtomicBool,
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        // 正常运行时用消息唤醒 recv；设备打开中用标记阻止迟到的重试和通知。
        self.0.stopped.store(true, Ordering::Release);
        let _ = self.0.tx.try_send(ControlMsg::Stop);
    }
}

impl AudioCapture {
    pub fn list_input_devices() -> Result<Vec<InputDeviceInfo>, AudioError> {
        #[cfg(target_os = "macos")]
        let mut items = macos_device_ids::input_devices()
            .map_err(AudioError::Message)?
            .into_iter()
            .map(|(_, info)| info)
            .collect::<Vec<_>>();
        #[cfg(not(target_os = "macos"))]
        let mut items = enumerate_input_devices(&cpal::default_host())?
            .into_iter()
            .map(|(_, info)| info)
            .collect::<Vec<_>>();

        // Keep default first for easier selection.
        items.sort_by(|a, b| b.is_default.cmp(&a.is_default).then(a.name.cmp(&b.name)));
        Ok(items)
    }

    /// Start capture, preferring the user's chosen device.
    ///
    /// Fault tolerance lives here:
    /// - If the preferred device is missing at start (e.g. a wireless
    ///   receiver was unplugged), capture falls back to the system default
    ///   input and reports it via `on_notice` instead of failing.
    /// - If the active device disappears mid-session, the capture thread
    ///   rebuilds the stream (preferring the original device again, then the
    ///   default) so the dictation session can keep running.
    ///
    /// 返回控制端后异步通知启动结果，设备线程独占 CPAL 的 Stream。
    pub fn start_with_device<F, N>(
        preferred_device: Option<InputDevicePreference>,
        start_timeout: Duration,
        input_gain_db: f32,
        on_pcm: F,
        on_notice: N,
        ready: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Result<Self, AudioError>
    where
        F: FnMut(Vec<u8>) + Send + 'static,
        N: FnMut(AudioNotice) + Send + 'static,
    {
        let (control_tx, control_rx) = mpsc::sync_channel::<ControlMsg>(INPUT_QUEUE_SIZE);
        let preferred = preferred_device.filter(|device| !device.id.trim().is_empty());
        // The stream error callback reports into the same channel used for Stop.
        let control = Arc::new(CaptureControl {
            tx: control_tx,
            stopped: AtomicBool::new(false),
        });
        let capture = Self(control.clone());

        thread::Builder::new()
            .name("jackvoice-audio".into())
            .spawn(move || {
                CaptureThread {
                    control,
                    rx: control_rx,
                    preferred,
                    on_pcm: Box::new(on_pcm),
                    on_notice: Box::new(on_notice),
                    start_timeout,
                    #[cfg(target_os = "macos")]
                    wake_output: Some(Box::new(macos_output_wake::start)),
                    #[cfg(not(target_os = "macos"))]
                    wake_output: None,
                    next_id: 0,
                }
                .run(input_gain_db, ready);
            })
            .map_err(|e| AudioError::Message(format!("无法创建录音线程：{e}")))?;

        Ok(capture)
    }
}

/// 同一轮的设备分别启动，阻塞的系统调用不会挡住下一个候选或停止请求。
/// 只有协调线程持有会话回调。设备线程再晚返回也不能延长录音通道的寿命。
struct CaptureThread {
    control: Arc<CaptureControl>,
    rx: Receiver<ControlMsg>,
    preferred: Option<InputDevicePreference>,
    on_pcm: Box<dyn FnMut(Vec<u8>) + Send>,
    on_notice: Box<dyn FnMut(AudioNotice) + Send>,
    start_timeout: Duration,
    wake_output: Option<Box<dyn Fn() -> Option<Sender<()>> + Send>>,
    next_id: u64,
}

struct InputAttempt {
    id: u64,
    device: ActiveInputDevice,
    using_fallback: bool,
    // 最后一个发送端释放，设备线程即退出并在原线程销毁 CPAL Stream。
    _keep_alive: Sender<()>,
    expires: Instant,
}

impl CaptureThread {
    fn run(mut self, gain: f32, ready: impl FnOnce(Result<(), String>)) {
        let host = cpal::default_host();
        let mut ready = Some(ready);
        let mut previous = None;
        while !self.control.stopped.load(Ordering::Acquire) {
            let tx = self.control.tx.clone();
            let result = enumerate_input_devices(&host)
                .map_err(|e| e.to_string())
                .and_then(|devices| {
                    self.start_input(devices, |device, id, opening| {
                        open_input(device, id, opening, tx.clone(), gain)
                    })
                });
            if self.control.stopped.load(Ordering::Acquire) {
                return;
            }
            let (input, first) = match result {
                Ok(input) => input,
                Err(error) => {
                    if let Some(ready) = ready.take() {
                        ready(Err(error));
                        return;
                    }
                    if matches!(
                        self.rx.recv_timeout(RECONNECT_RETRY_WAIT),
                        Ok(ControlMsg::Stop)
                    ) {
                        return;
                    }
                    continue;
                }
            };
            let actual = input.device.clone();
            let using_fallback = input.using_fallback;
            (self.on_notice)(match previous.take() {
                Some(previous) => AudioNotice::DeviceChanged {
                    previous,
                    actual,
                    using_fallback,
                },
                None => AudioNotice::CaptureStarted {
                    actual,
                    using_fallback,
                },
            });
            (self.on_pcm)(first);
            if let Some(ready) = ready.take() {
                self.start_timeout = INPUT_START_LIMIT;
                ready(Ok(()));
            }
            if !self.forward_input(input.id) {
                return;
            }
            previous = Some(input.device.clone());
            (self.on_notice)(AudioNotice::DeviceLost {
                previous: input.device,
            });
        }
    }

    /// 优先给选中的设备单独启动的机会。如果驱动卡住，或报告成功却没数据，
    /// 下一台也可以尝试。第一台送来 PCM 的设备独占本轮，静音帧一样有效。
    fn start_input<T>(
        &mut self,
        devices: Vec<(T, InputDeviceInfo)>,
        mut open: impl FnMut(T, u64, OpeningInput) -> Result<Sender<()>, String>,
    ) -> Result<(InputAttempt, Vec<u8>), String> {
        let candidates = ordered_input_candidates(devices, self.preferred.as_ref());
        if candidates.is_empty() {
            return Err("未检测到可用麦克风，请检查连接或手动选择。".into());
        }
        let mut candidates = candidates.into_iter().enumerate().peekable();
        let mut pending = Vec::<InputAttempt>::new();
        let mut last_error = String::new();
        let mut next_attempt = Instant::now();
        let deadline = next_attempt + self.start_timeout;
        let mut wake_at = self
            .wake_output
            .as_ref()
            .map(|_| next_attempt + WAKE_OUTPUT_AFTER);
        let mut _wake_lease = None;
        while !self.control.stopped.load(Ordering::Acquire) {
            let now = Instant::now();
            if now >= deadline {
                return Err("麦克风启动超时，请重试或切换麦克风。".into());
            }
            pending.retain(|input| {
                if now < input.expires {
                    return true;
                }
                last_error = format!("{} 未返回音频，请重试或切换麦克风。", input.device.name);
                false
            });
            if pending.is_empty() || now >= next_attempt {
                if let Some((index, (device, info))) = candidates.next() {
                    let Some(opening) = OpeningInput::claim(&info.id) else {
                        last_error = format!("{} 仍在启动，请稍后重试。", info.name);
                        continue;
                    };
                    self.next_id += 1;
                    let using_fallback = index > 0
                        || self
                            .preferred
                            .as_ref()
                            .is_some_and(|pref| !preference_matches(pref, &info));
                    let actual = ActiveInputDevice {
                        id: info.id,
                        name: info.name,
                    };
                    (self.on_notice)(AudioNotice::Opening {
                        device: actual.clone(),
                        using_fallback,
                    });
                    match open(device, self.next_id, opening) {
                        Ok(keep_alive) => pending.push(InputAttempt {
                            id: self.next_id,
                            device: actual,
                            using_fallback,
                            _keep_alive: keep_alive,
                            expires: deadline,
                        }),
                        Err(error) => {
                            last_error = error;
                            continue;
                        }
                    }
                    next_attempt = Instant::now() + NEXT_INPUT_AFTER;
                } else if pending.is_empty() {
                    return Err(last_error);
                }
            }
            // 仅在没有音频时唤醒输出。先消费已经入队的首帧或停止，避免误触发。
            let expires = pending
                .iter()
                .map(|input| input.expires)
                .min()
                .unwrap_or(deadline);
            let until = if candidates.peek().is_some() {
                next_attempt.min(expires)
            } else {
                expires
            };
            let until = wake_at.map_or(until, |wake| wake.min(until));
            match self
                .rx
                .recv_timeout(until.saturating_duration_since(Instant::now()))
            {
                Ok(ControlMsg::Opened(id)) => {
                    if let Some(input) = pending.iter_mut().find(|input| input.id == id) {
                        input.expires = (Instant::now() + INPUT_START_LIMIT).min(deadline);
                    }
                }
                Ok(ControlMsg::Frame(id, pcm)) => {
                    if let Some(index) = pending.iter().position(|input| input.id == id) {
                        return Ok((pending.swap_remove(index), pcm));
                    }
                }
                Ok(ControlMsg::StreamError(id, error)) => {
                    if let Some(index) = pending.iter().position(|input| input.id == id) {
                        let failed = pending.swap_remove(index);
                        last_error = format!("{}：{error}", failed.device.name);
                        next_attempt = Instant::now();
                    }
                }
                Ok(ControlMsg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    if wake_at.is_some_and(|when| Instant::now() >= when)
                        && !self.control.stopped.load(Ordering::Acquire)
                    {
                        wake_at = None;
                        _wake_lease = self.wake_output.as_ref().and_then(|wake| wake());
                    }
                }
            }
        }
        Err("已取消录音。".into())
    }

    /// 其他设备迟到的数据和错误都不能传给已选中的流。断流时按原首选重连。
    fn forward_input(&mut self, current: u64) -> bool {
        let mut last_frame = Instant::now();
        loop {
            let event = if self.control.stopped.load(Ordering::Acquire) {
                // 只排空停止信号前的尾帧。队列满时 Stop 可能没入队，不能继续等新数据。
                for message in self.rx.try_iter().take(INPUT_QUEUE_SIZE) {
                    match message {
                        ControlMsg::Frame(id, pcm) if id == current => (self.on_pcm)(pcm),
                        ControlMsg::Stop => break,
                        _ => {}
                    }
                }
                return false;
            } else {
                self.rx
                    .recv_timeout(INPUT_STALL.saturating_sub(last_frame.elapsed()))
            };
            match event {
                Ok(ControlMsg::Frame(id, pcm)) if id == current => {
                    last_frame = Instant::now();
                    (self.on_pcm)(pcm);
                }
                Ok(ControlMsg::StreamError(id, _)) if id == current => return true,
                Err(RecvTimeoutError::Timeout) => return true,
                Ok(ControlMsg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                _ => {}
            }
        }
        false
    }
}

/// macOS 上，等待播放端的 Audio Tap 可同时卡住多台输入设备的 StartIO。
/// 只有迟迟没有第一帧时才短暂向默认输出写零；不改音量、静音、设备或采样率。
/// 输出的建立、释放也可能被 HAL 阻塞，不能放在协调线程或输入回调里执行。
#[cfg(target_os = "macos")]
mod macos_output_wake {
    use super::*;

    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);

    struct WakeGuard;
    impl Drop for WakeGuard {
        fn drop(&mut self) {
            IN_FLIGHT.store(false, Ordering::Release);
        }
    }

    pub(super) fn start() -> Option<Sender<()>> {
        if IN_FLIGHT.swap(true, Ordering::AcqRel) {
            return None;
        }
        let guard = WakeGuard;
        let (lease, released) = mpsc::channel();
        thread::Builder::new()
            .name("jackvoice-audio-wake".into())
            .spawn(move || {
                let _guard = guard;
                if let Err(error) = play_silence(&released) {
                    eprintln!("[audio] 无声输出启动失败：{error}");
                }
            })
            .ok()?;
        Some(lease)
    }

    fn play_silence(released: &Receiver<()>) -> Result<(), String> {
        let cancelled = || matches!(released.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        if cancelled() {
            return Ok(());
        }
        let Some(output) = cpal::default_host().default_output_device() else {
            return Ok(());
        };
        let config = output.default_output_config().map_err(|e| e.to_string())?;
        let format = config.sample_format();
        // 无符号采样的零点不在 0，不能直接清零。
        if cancelled() || !(format.is_float() || format.is_int()) {
            return Ok(());
        }
        let stream = output
            .build_output_stream_raw(
                &config.config(),
                format,
                |data, _| data.bytes_mut().fill(0),
                |_| {},
                None,
            )
            .map_err(|e| e.to_string())?;
        if !cancelled() {
            stream.play().map_err(|e| e.to_string())?;
            // 麦克风首帧、失败或取消都会释放 lease；兜底也只输出 200ms。
            let _ = released.recv_timeout(Duration::from_millis(200));
        }
        Ok(())
    }
}

fn open_input(
    device: Device,
    id: u64,
    opening: OpeningInput,
    tx: SyncSender<ControlMsg>,
    gain: f32,
) -> Result<Sender<()>, String> {
    let (lease, released) = mpsc::channel();
    thread::Builder::new()
        .name("jackvoice-input".into())
        .spawn(move || {
            let cancelled = || matches!(released.try_recv(), Err(mpsc::TryRecvError::Disconnected));
            let result = (|| {
                if cancelled() {
                    return Ok(());
                }
                let supported = device
                    .default_input_config()
                    .map_err(|e| format!("读取麦克风配置失败：{e}"))?;
                if cancelled() {
                    return Ok(());
                }
                let stream = build_input_stream(&device, supported, id, tx.clone(), gain)?;
                if cancelled() {
                    return Ok(());
                }
                stream
                    .play()
                    .map_err(|error| format!("启动失败（{error}）"))?;
                drop(opening);
                let _ = tx.send(ControlMsg::Opened(id));
                let _ = released.recv();
                drop(stream);
                Ok(())
            })();
            if let Err(error) = result {
                let _ = tx.send(ControlMsg::StreamError(id, error));
            }
        })
        .map_err(|error| format!("无法创建麦克风线程：{error}"))?;
    Ok(lease)
}

fn build_input_stream(
    device: &Device,
    supported: cpal::SupportedStreamConfig,
    id: u64,
    tx: SyncSender<ControlMsg>,
    input_gain_db: f32,
) -> Result<Stream, String> {
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let channels = config.channels as usize;
    let mut resampler = Resampler::new(config.sample_rate.0, 16_000, input_gain_db);
    let err_tx = tx.clone();
    // 实时回调不能因 UI 或上游队列阻塞。过载时在队列可写后通知协调线程重连。
    let mut overloaded = false;
    let mut forward = move |pcm: Vec<u8>| {
        if overloaded {
            if tx
                .try_send(ControlMsg::StreamError(id, "麦克风输入缓冲区已满".into()))
                .is_ok()
            {
                overloaded = false;
            }
        } else if !pcm.is_empty() {
            overloaded = matches!(
                tx.try_send(ControlMsg::Frame(id, pcm)),
                Err(mpsc::TrySendError::Full(_))
            );
        }
    };
    let err_fn = move |err: StreamError| {
        eprintln!("audio stream error: {err}");
        let _ = err_tx.try_send(ControlMsg::StreamError(id, err.to_string()));
    };

    match sample_format {
        SampleFormat::F32 => device.build_input_stream(
            &config,
            move |data: &[f32], _| {
                let mono = downmix_f32(data, channels);
                forward(resampler.push_f32(&mono));
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            &config,
            move |data: &[i16], _| {
                let mono = downmix_i16(data, channels);
                forward(resampler.push_i16(&mono));
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            &config,
            move |data: &[u16], _| {
                let mono: Vec<i16> = data
                    .chunks(channels)
                    .map(|frame| {
                        let sum: i32 = frame.iter().map(|s| (*s as i32) - 32768).sum();
                        (sum / channels.max(1) as i32) as i16
                    })
                    .collect();
                forward(resampler.push_i16(&mono));
            },
            err_fn,
            None,
        ),
        other => {
            return Err(format!("暂不支持的麦克风采样格式：{other:?}"));
        }
    }
    .map_err(|e| format!("创建录音流失败：{e}"))
}

/// 首选、系统默认、其余实体输入。设备离线时保留首选项，下一轮重新解析。
fn ordered_input_candidates<T>(
    mut devices: Vec<(T, InputDeviceInfo)>,
    preferred: Option<&InputDevicePreference>,
) -> Vec<(T, InputDeviceInfo)> {
    let is_preferred =
        |device: &InputDeviceInfo| preferred.is_some_and(|pref| preference_matches(pref, device));
    devices.retain(|(_, info)| is_preferred(info) || info.is_default || !info.is_virtual);
    devices.sort_by_key(|(_, info)| (!is_preferred(info), !info.is_default));
    devices
}

/// CoreAudio 打开外接麦克风时可能阻塞数十秒。重试时跳过仍在打开的那台，
/// 继续按原顺序尝试备用设备；原调用返回后即可再用，不改用户的首选项。
static OPENING_INPUTS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

struct OpeningInput(String);

impl OpeningInput {
    fn claim(id: &str) -> Option<Self> {
        OPENING_INPUTS
            .lock()
            .insert(id.to_owned())
            .then(|| Self(id.to_owned()))
    }
}

impl Drop for OpeningInput {
    fn drop(&mut self) {
        OPENING_INPUTS.lock().remove(&self.0);
    }
}

/// CPAL 的 input_devices() 会为每台设备创建 AudioUnit，任何一台卡住都会拖住
/// 整个枚举。macOS 的 Host::devices 和下方的属性查询都按 HAL 设备顺序返回，
/// 用原始序号对应 UID，并核对名称，防止热插拔期间列表错位。
#[cfg(target_os = "macos")]
fn enumerate_input_devices(
    host: &cpal::Host,
) -> Result<Vec<(Device, InputDeviceInfo)>, AudioError> {
    let inputs = macos_device_ids::input_devices().map_err(AudioError::Message)?;
    let devices = host
        .devices()
        .map_err(|error| AudioError::Message(format!("读取麦克风列表失败：{error}")))?
        .collect::<Vec<_>>();
    Ok(inputs
        .into_iter()
        .filter_map(|(index, info)| {
            let device = devices.get(index)?;
            (device.name().ok()? == info.name).then(|| (device.clone(), info))
        })
        .collect())
}

#[cfg(not(target_os = "macos"))]
fn enumerate_input_devices(
    host: &cpal::Host,
) -> Result<Vec<(Device, InputDeviceInfo)>, AudioError> {
    let default_name = host
        .default_input_device()
        .and_then(|device| device.name().ok());
    let devices = host
        .input_devices()
        .map_err(|error| AudioError::Message(format!("读取麦克风列表失败：{error}")))?;
    Ok(devices
        .filter_map(|device| {
            let name = device.name().ok()?;
            Some((
                device,
                InputDeviceInfo {
                    id: name.clone(),
                    is_default: Some(&name) == default_name.as_ref(),
                    is_virtual: false,
                    name,
                },
            ))
        })
        .collect())
}

fn preference_matches(preference: &InputDevicePreference, device: &InputDeviceInfo) -> bool {
    device.id == preference.id
        || (!preference.id.starts_with("coreaudio:") && device.name == preference.id)
}

#[cfg(target_os = "macos")]
mod macos_device_ids {
    use super::InputDeviceInfo;
    use core_foundation::base::TCFType;
    use core_foundation::string::{CFString, CFStringRef};
    use objc2_core_audio::{
        kAudioDevicePropertyDeviceUID, kAudioDevicePropertyStreams,
        kAudioDevicePropertyTransportType, kAudioDeviceTransportTypeVirtual,
        kAudioHardwarePropertyDefaultInputDevice, kAudioHardwarePropertyDevices,
        kAudioObjectPropertyElementMain, kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyScopeInput, kAudioObjectSystemObject, AudioObjectGetPropertyData,
        AudioObjectGetPropertyDataSize, AudioObjectID, AudioObjectPropertyAddress,
    };
    use std::ffi::c_void;
    use std::mem::{size_of, MaybeUninit};
    use std::ptr::{null, NonNull};

    pub(super) fn input_devices() -> Result<Vec<(usize, InputDeviceInfo)>, String> {
        let devices_address = address(kAudioHardwarePropertyDevices);
        let device_ids = get_property_vec::<AudioObjectID>(
            kAudioObjectSystemObject as AudioObjectID,
            &devices_address,
        )?;
        let default_id = get_property::<AudioObjectID>(
            kAudioObjectSystemObject as AudioObjectID,
            &address(kAudioHardwarePropertyDefaultInputDevice),
        )
        .ok();

        let mut devices = Vec::new();
        for (index, object_id) in device_ids.into_iter().enumerate() {
            if !has_input_streams(object_id) {
                continue;
            }
            let Ok(name) = string_property(object_id, kAudioObjectPropertyName) else {
                continue;
            };
            let id = string_property(object_id, kAudioDevicePropertyDeviceUID)
                .map(|uid| format!("coreaudio:{uid}"))
                .unwrap_or_else(|_| name.clone());
            let transport =
                get_property::<u32>(object_id, &address(kAudioDevicePropertyTransportType)).ok();
            devices.push((
                index,
                InputDeviceInfo {
                    id,
                    name,
                    is_default: default_id == Some(object_id),
                    is_virtual: transport == Some(kAudioDeviceTransportTypeVirtual),
                },
            ));
        }
        Ok(devices)
    }

    fn has_input_streams(object_id: AudioObjectID) -> bool {
        let streams_address = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyStreams,
            mScope: kAudioObjectPropertyScopeInput,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut size = 0_u32;
        let status = unsafe {
            AudioObjectGetPropertyDataSize(
                object_id,
                NonNull::from(&streams_address),
                0,
                null(),
                NonNull::from(&mut size),
            )
        };
        status == 0 && size >= size_of::<AudioObjectID>() as u32
    }

    fn address(selector: u32) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        }
    }

    fn string_property(object_id: AudioObjectID, selector: u32) -> Result<String, String> {
        let raw = get_property::<CFStringRef>(object_id, &address(selector))?;
        if raw.is_null() {
            return Err("CoreAudio 设备属性为空。".into());
        }
        let value = unsafe { CFString::wrap_under_create_rule(raw) };
        Ok(value.to_string())
    }

    fn get_property<T: Copy>(
        object_id: AudioObjectID,
        address: &AudioObjectPropertyAddress,
    ) -> Result<T, String> {
        let mut value = MaybeUninit::<T>::uninit();
        let mut size = size_of::<T>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                object_id,
                NonNull::from(address),
                0,
                null(),
                NonNull::from(&mut size),
                NonNull::new(value.as_mut_ptr().cast::<c_void>())
                    .ok_or_else(|| "CoreAudio 返回空地址。".to_string())?,
            )
        };
        if status != 0 || size != size_of::<T>() as u32 {
            return Err(format!("读取 CoreAudio 设备属性失败（{status}）。"));
        }
        Ok(unsafe { value.assume_init() })
    }

    fn get_property_vec<T: Copy + Default>(
        object_id: AudioObjectID,
        address: &AudioObjectPropertyAddress,
    ) -> Result<Vec<T>, String> {
        let mut size = 0_u32;
        let status = unsafe {
            AudioObjectGetPropertyDataSize(
                object_id,
                NonNull::from(address),
                0,
                null(),
                NonNull::from(&mut size),
            )
        };
        if status != 0 || !(size as usize).is_multiple_of(size_of::<T>()) {
            return Err(format!("读取 CoreAudio 设备列表大小失败（{status}）。"));
        }
        let mut values = vec![T::default(); size as usize / size_of::<T>()];
        let status = unsafe {
            AudioObjectGetPropertyData(
                object_id,
                NonNull::from(address),
                0,
                null(),
                NonNull::from(&mut size),
                NonNull::new(values.as_mut_ptr().cast::<c_void>())
                    .ok_or_else(|| "CoreAudio 返回空设备列表。".to_string())?,
            )
        };
        if status != 0 {
            return Err(format!("读取 CoreAudio 设备列表失败（{status}）。"));
        }
        Ok(values)
    }
}

fn downmix_f32(data: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return data.to_vec();
    }
    data.chunks(channels)
        .map(|frame| frame.iter().sum::<f32>() / channels as f32)
        .collect()
}

fn downmix_i16(data: &[i16], channels: usize) -> Vec<i16> {
    if channels <= 1 {
        return data.to_vec();
    }
    data.chunks(channels)
        .map(|frame| {
            let sum: i32 = frame.iter().map(|s| *s as i32).sum();
            (sum / channels as i32) as i16
        })
        .collect()
}

struct Resampler {
    in_rate: u32,
    out_rate: u32,
    /// Manual gain offset in dB applied on top of the automatic gain control
    /// (0 = no offset). The AGC always runs; this is only a user override for
    /// when recognition still feels too quiet / too loud.
    gain_offset_db: f32,
    acc: f64,
    last_sample: f32,
    has_last: bool,
    /// WebRTC AudioProcessing module running automatic gain control at 16 kHz.
    agc: Option<webrtc_audio_processing::Processor>,
    /// Accumulates 16 kHz mono f32 samples until a full 10 ms frame is ready.
    agc_pending: Vec<f32>,
    /// Samples per 10 ms frame at 16 kHz.
    agc_frame_size: usize,
}

impl Resampler {
    fn new(in_rate: u32, out_rate: u32, gain_db: f32) -> Self {
        let agc = webrtc_audio_processing::Processor::new(16_000)
            .ok()
            .inspect(|processor| {
                use webrtc_audio_processing::config::{
                    AdaptiveDigital, Config as WapConfig, GainController, GainController2,
                };
                let config = WapConfig {
                    // Newer adaptive-digital AGC (Gain Controller 2). Tuned for
                    // dictation: starts at +15 dB so the first syllables are
                    // already boosted, caps total gain at +24 dB, and lets the
                    // built-in limiter hold loud speech back.
                    gain_controller: Some(GainController::GainController2(GainController2 {
                        adaptive_digital: Some(AdaptiveDigital {
                            headroom_db: 5.0,
                            max_gain_db: 24.0,
                            initial_gain_db: 15.0,
                            max_gain_change_db_per_second: 6.0,
                            max_output_noise_level_dbfs: -50.0,
                        }),
                        ..Default::default()
                    })),
                    // Echo cancellation / noise suppression are intentionally
                    // off: this is a dictation-only capture path.
                    ..Default::default()
                };
                processor.set_config(config);
            });
        let agc_frame_size = agc
            .as_ref()
            .map(|p| p.num_samples_per_frame())
            .unwrap_or(16_000 / 100);
        Self {
            in_rate: in_rate.max(1),
            out_rate: out_rate.max(1),
            gain_offset_db: gain_db.max(0.0),
            acc: 0.0,
            last_sample: 0.0,
            has_last: false,
            agc,
            agc_pending: Vec::with_capacity(agc_frame_size),
            agc_frame_size,
        }
    }

    fn push_f32(&mut self, samples: &[f32]) -> Vec<u8> {
        let mut out_samples: Vec<f32> = if self.in_rate == self.out_rate {
            samples.to_vec()
        } else {
            let mut resampled = Vec::new();
            let step = self.in_rate as f64 / self.out_rate as f64;

            for &sample in samples {
                if !self.has_last {
                    self.last_sample = sample;
                    self.has_last = true;
                    continue;
                }

                self.acc += 1.0;
                while self.acc >= step {
                    let t = 1.0 - ((self.acc - step) / step).clamp(0.0, 1.0);
                    let value = self.last_sample + (sample - self.last_sample) * t as f32;
                    resampled.push(value);
                    self.acc -= step;
                }
                self.last_sample = sample;
            }
            resampled
        };

        self.process_agc(&mut out_samples)
    }

    fn push_i16(&mut self, samples: &[i16]) -> Vec<u8> {
        let as_f32: Vec<f32> = samples
            .iter()
            .map(|s| *s as f32 / i16::MAX as f32)
            .collect();
        self.push_f32(&as_f32)
    }

    /// Run the automatic gain controller on the resampled 16 kHz mono stream,
    /// then apply the manual offset and convert to PCM16. Returns an empty
    /// Vec until a full 10 ms frame has accumulated.
    fn process_agc(&mut self, samples: &mut [f32]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let frame_size = self.agc_frame_size;
        self.agc_pending.extend_from_slice(samples);

        let manual_linear = 10f32.powf(self.gain_offset_db / 20.0);
        let mut frame = Vec::with_capacity(frame_size);
        while self.agc_pending.len() >= frame_size {
            frame.clear();
            frame.extend(self.agc_pending.drain(..frame_size));

            if let Some(agc) = self.agc.as_ref() {
                if let Err(err) = agc.process_capture_frame(std::iter::once(&mut frame)) {
                    eprintln!("自动增益处理失败：{err}");
                }
            }

            for sample in frame.iter_mut() {
                *sample = soft_limit(*sample * manual_linear);
            }
            bytes.extend_from_slice(&f32_to_pcm16(&frame));
        }
        bytes
    }
}

/// Soft-knee limiter: linear below the knee, asymptotically approaches 1.0
/// above it, so an occasional loud peak never hard-clips into a square wave.
fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.85;
    let magnitude = x.abs();
    if magnitude <= KNEE {
        return x;
    }
    let headroom = 1.0 - KNEE;
    let over = magnitude - KNEE;
    let compressed = KNEE + headroom * (over / (over + headroom));
    x.signum() * compressed
}

fn f32_to_pcm16(samples: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for sample in samples {
        let clamped = sample.clamp(-1.0, 1.0);
        let i = (clamped * i16::MAX as f32).round() as i16;
        bytes.extend_from_slice(&i.to_le_bytes());
    }
    bytes
}

/// Rough level in 0.0..=1.0 from PCM16 mono bytes.
pub fn pcm16_level(pcm: &[u8]) -> f32 {
    if pcm.len() < 2 {
        return 0.0;
    }
    let mut sum = 0.0f64;
    let mut count = 0.0f64;
    let mut i = 0;
    while i + 1 < pcm.len() {
        let sample = i16::from_le_bytes([pcm[i], pcm[i + 1]]) as f64 / i16::MAX as f64;
        sum += sample * sample;
        count += 1.0;
        i += 2;
    }
    if count <= 0.0 {
        return 0.0;
    }
    let rms = (sum / count).sqrt();
    // Mild curve so quiet speech still moves the meter.
    (rms * 3.2).clamp(0.0, 1.0) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(id: &str, is_default: bool, is_virtual: bool) -> ((), InputDeviceInfo) {
        (
            (),
            InputDeviceInfo {
                id: id.into(),
                name: id.into(),
                is_default,
                is_virtual,
            },
        )
    }

    fn preferred(id: &str) -> InputDevicePreference {
        InputDevicePreference {
            id: id.into(),
            name: id.into(),
        }
    }

    #[test]
    fn auto_uses_default_and_never_accidentally_records_a_virtual_input() {
        let devices = vec![
            input("virtual", false, true),
            input("wireless", false, false),
            input("built-in", true, false),
        ];
        let order = |pref: Option<InputDevicePreference>| {
            ordered_input_candidates(devices.clone(), pref.as_ref())
                .into_iter()
                .map(|(_, d)| d.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(order(None), ["built-in", "wireless"]);
        assert_eq!(order(Some(preferred("wireless"))), ["wireless", "built-in"]);
        assert_eq!(
            order(Some(preferred("virtual"))),
            ["virtual", "built-in", "wireless"]
        );
        assert_eq!(order(Some(preferred("offline"))), ["built-in", "wireless"]);
        let system_virtual = vec![input("virtual", true, true)];
        assert_eq!(ordered_input_candidates(system_virtual, None).len(), 1);
    }

    fn capture_thread() -> (CaptureThread, SyncSender<ControlMsg>) {
        let (tx, rx) = mpsc::sync_channel(INPUT_QUEUE_SIZE);
        let capture = CaptureThread {
            control: Arc::new(CaptureControl {
                tx: tx.clone(),
                stopped: AtomicBool::new(false),
            }),
            rx,
            preferred: None,
            on_pcm: Box::new(|_| {}),
            on_notice: Box::new(|_| {}),
            start_timeout: INPUT_START_LIMIT,
            wake_output: None,
            next_id: 0,
        };
        (capture, tx)
    }

    #[test]
    fn output_wake_can_recover_the_preferred_mic_before_any_fallback() {
        let (mut capture, tx) = capture_thread();
        let (lease, released) = mpsc::channel::<()>();
        capture.wake_output = Some(Box::new(move || {
            tx.send(ControlMsg::Frame(1, vec![5, 6])).unwrap();
            Some(lease.clone())
        }));
        let devices = vec![
            input("primary-recovery", false, false),
            input("spare-recovery", true, false),
        ];
        capture.preferred = Some(preferred("primary-recovery"));
        let (active, first) = capture
            .start_input(devices, |_, id, _| {
                assert_eq!(id, 1, "首选已恢复，不应再打开备用设备");
                Ok(mpsc::channel().0)
            })
            .unwrap();
        assert_eq!(active.device.id, "primary-recovery");
        assert!(!active.using_fallback);
        assert_eq!(first, [5, 6]);
        drop(capture);
        assert_eq!(released.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn stalled_attempt_wakes_only_once_and_stop_releases_the_output() {
        let (mut capture, tx) = capture_thread();
        let (lease, released) = mpsc::channel::<()>();
        let (wake, woken) = mpsc::channel::<()>();
        capture.wake_output = Some(Box::new(move || {
            wake.send(()).unwrap();
            Some(lease.clone())
        }));
        let worker = thread::spawn(move || {
            capture.start_input(vec![input("waiting-for-writer", true, false)], |_, _, _| {
                Ok(mpsc::channel().0)
            })
        });
        woken.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(
            woken.recv_timeout(WAKE_OUTPUT_AFTER * 2),
            Err(RecvTimeoutError::Timeout)
        );
        tx.send(ControlMsg::Stop).unwrap();
        assert!(worker.join().unwrap().is_err());
        assert_eq!(released.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn slow_input_falls_back_in_the_same_take_and_late_callbacks_are_isolated() {
        let (mut capture, tx) = capture_thread();
        capture.preferred = Some(preferred("slow"));
        let (first_lease, released) = mpsc::channel();
        let devices = vec![
            input("backup-test", true, false),
            input("slow", false, false),
        ];
        let start = Instant::now();
        let (active, first) = capture
            .start_input(devices, |_, id, _| {
                if id == 1 {
                    tx.send(ControlMsg::Opened(id)).unwrap();
                    return Ok(first_lease.clone());
                }
                // 系统声称启动成功、但不回调的首选设备不能独占整轮。
                assert!(start.elapsed() >= NEXT_INPUT_AFTER);
                tx.send(ControlMsg::Frame(id, vec![0, 0])).unwrap();
                Ok(mpsc::channel().0)
            })
            .unwrap();
        drop(first_lease);
        assert!(released
            .try_recv()
            .is_err_and(|e| e == mpsc::TryRecvError::Disconnected));
        assert_eq!(active.device.name, "backup-test");
        assert!(active.using_fallback);
        assert_eq!(first, [0, 0]);
        assert_eq!(capture.preferred.as_ref().unwrap().id, "slow");
        let (pcm, received) = mpsc::channel();
        capture.on_pcm = Box::new(move |data| pcm.send(data).unwrap());
        tx.send(ControlMsg::Frame(1, vec![42])).unwrap();
        tx.send(ControlMsg::StreamError(1, "late".into())).unwrap();
        tx.send(ControlMsg::Frame(active.id, vec![8, 9])).unwrap();
        tx.send(ControlMsg::Stop).unwrap();
        assert!(!capture.forward_input(active.id));
        assert_eq!(received.try_iter().collect::<Vec<_>>(), [vec![8, 9]]);
    }

    #[test]
    fn stop_drains_only_the_current_stream_before_the_stop_marker() {
        let (mut capture, tx) = capture_thread();
        let (pcm, received) = mpsc::channel();
        capture.on_pcm = Box::new(move |data| pcm.send(data).unwrap());
        tx.send(ControlMsg::Frame(1, vec![99])).unwrap();
        tx.send(ControlMsg::Frame(2, vec![7])).unwrap();
        drop(AudioCapture(capture.control.clone()));
        tx.send(ControlMsg::Frame(2, vec![88])).unwrap();
        assert!(!capture.forward_input(2));
        assert_eq!(received.try_iter().collect::<Vec<_>>(), [vec![7]]);
    }

    #[test]
    fn reported_open_error_and_a_stuck_previous_take_both_skip_to_a_backup() {
        for blocked in [true, false] {
            let (mut capture, tx) = capture_thread();
            let _previous = blocked.then(|| OpeningInput::claim("input-busy").unwrap());
            let devices = vec![
                input("input-busy", true, false),
                input("other-input", false, false),
            ];
            let (active, _) = capture
                .start_input(devices, |_, id, _| {
                    if id == 1 && !blocked {
                        tx.send(ControlMsg::StreamError(id, "device gone".into()))
                            .unwrap();
                    } else {
                        tx.send(ControlMsg::Frame(id, vec![0, 0])).unwrap();
                    }
                    Ok(mpsc::channel().0)
                })
                .unwrap();
            assert_eq!(active.device.name, "other-input");
            assert!(active.using_fallback);
        }
    }

    #[test]
    fn first_silent_frame_is_preserved_and_does_not_open_another_device() {
        let (mut capture, tx) = capture_thread();
        capture.wake_output = Some(Box::new(|| panic!("正常启动或取消时不应触发输出")));
        let devices = vec![
            input("other-test", false, false),
            input("primary-test", true, false),
        ];
        let (active, first) = capture
            .start_input(devices, |_, id, _| {
                assert_eq!(id, 1);
                tx.send(ControlMsg::Frame(id, vec![0; 320])).unwrap();
                Ok(mpsc::channel().0)
            })
            .unwrap();
        assert_eq!(active.device.name, "primary-test");
        assert!(!active.using_fallback);
        assert_eq!(first, vec![0; 320]);
    }

    #[test]
    fn stopped_attempt_does_not_launch_the_backup() {
        let (mut capture, tx) = capture_thread();
        capture.wake_output = Some(Box::new(|| panic!("正常启动或取消时不应触发输出")));
        let devices = vec![
            input("cancel-a", true, false),
            input("cancel-b", false, false),
        ];
        assert!(capture
            .start_input(devices, |_, id, _| {
                assert_eq!(id, 1);
                tx.send(ControlMsg::Stop).unwrap();
                Ok(mpsc::channel().0)
            })
            .is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "仅本机检查可见输入与 CPAL 的映射，不启动音频流"]
    fn mac_device_list_matches_capture_candidates() {
        let devices = AudioCapture::list_input_devices().unwrap();
        let candidates = enumerate_input_devices(&cpal::default_host()).unwrap();
        assert!(!devices.is_empty());
        for info in devices {
            eprintln!(
                "{} default={} virtual={}",
                info.name, info.is_default, info.is_virtual
            );
            assert!(candidates
                .iter()
                .any(|(_, d)| d.id == info.id && d.name == info.name));
        }
    }

    #[test]
    fn stop_is_observable_even_while_a_device_is_opening() {
        let (tx, rx) = mpsc::sync_channel(INPUT_QUEUE_SIZE);
        let control = Arc::new(CaptureControl {
            tx,
            stopped: AtomicBool::new(false),
        });
        let capture = AudioCapture(control.clone());
        assert!(!control.stopped.load(Ordering::Acquire));
        drop(capture);
        assert!(control.stopped.load(Ordering::Acquire));
        assert!(matches!(rx.try_recv(), Ok(ControlMsg::Stop)));
    }

    #[test]
    fn retries_skip_only_the_blocked_device_and_can_reuse_it_afterwards() {
        let blocked = OpeningInput::claim("blocked").unwrap();
        assert!(OpeningInput::claim("blocked").is_none());
        assert!(OpeningInput::claim("backup").is_some());
        drop(blocked);
        assert!(OpeningInput::claim("blocked").is_some());
    }

    fn pcm16_peak(pcm: &[u8]) -> f64 {
        pcm.chunks_exact(2)
            .map(|s| {
                let v = i16::from_le_bytes([s[0], s[1]]) as f64 / i16::MAX as f64;
                v.abs()
            })
            .fold(0.0f64, f64::max)
    }

    /// A -40 dBFS tone should come out of the WebRTC AGC clearly above where
    /// it went in. A pure tone triggers the +15 dB initial gain (the adaptive
    /// stage only adds more for speech-like modulation), so expect ~+15 dB.
    #[test]
    fn agc_boosts_quiet_signal() {
        let mut resampler = Resampler::new(16_000, 16_000, 0.0);
        let mut quiet = Vec::new();
        for i in 0..(16_000 * 2) {
            let t = i as f32 * 2.0 * std::f32::consts::PI * 200.0 / 16_000.0;
            quiet.push(t.sin() * 0.01);
        }

        let mut out = Vec::new();
        for chunk in quiet.chunks(1600) {
            out.extend_from_slice(&resampler.push_f32(chunk));
        }

        assert!(
            out.len() >= quiet.len() * 2,
            "AGC stage should not drop samples"
        );
        let peak = pcm16_peak(&out);
        assert!(
            peak > 0.05,
            "AGC did not boost the quiet signal: peak={peak:.4}"
        );
    }

    /// Manual offset applies a deterministic boost on top of the pipeline.
    /// The AGC is disabled here so the assertion is about the offset alone.
    #[test]
    fn manual_offset_applies_on_top() {
        let make = |offset_db: f32| Resampler {
            in_rate: 16_000,
            out_rate: 16_000,
            gain_offset_db: offset_db,
            acc: 0.0,
            last_sample: 0.0,
            has_last: false,
            agc: None,
            agc_pending: Vec::new(),
            agc_frame_size: 160,
        };
        let sample = [0.2f32; 3200];

        let out = make(0.0).push_f32(&sample);
        let base_peak = pcm16_peak(&out);

        let out = make(12.0).push_f32(&sample);
        let boosted_peak = pcm16_peak(&out);
        assert!(
            boosted_peak > base_peak * 2.0,
            "manual offset did not raise the level: {base_peak:.4} -> {boosted_peak:.4}"
        );
    }

    #[test]
    fn legacy_name_preference_still_resolves() {
        let preference = InputDevicePreference {
            id: "Wireless Mic".into(),
            name: "Wireless Mic".into(),
        };
        let device = InputDeviceInfo {
            is_default: false,
            is_virtual: false,
            id: "coreaudio:stable-wireless-id".into(),
            name: "Wireless Mic".into(),
        };
        assert!(preference_matches(&preference, &device));
    }

    #[test]
    fn stable_id_does_not_silently_bind_to_different_hardware_with_same_name() {
        let preference = InputDevicePreference {
            id: "coreaudio:original-id".into(),
            name: "Wireless Mic".into(),
        };
        let replacement = InputDeviceInfo {
            is_default: false,
            is_virtual: false,
            id: "coreaudio:replacement-id".into(),
            name: "Wireless Mic".into(),
        };
        assert!(!preference_matches(&preference, &replacement));
    }
}
