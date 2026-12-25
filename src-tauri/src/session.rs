use crate::asr::{RealtimeSession, TranscriptUpdate, VolcAsrConfig, ASR_ENGINE_NAME};
use crate::audio::{self, AudioCapture, InputDeviceInfo, InputDevicePreference};
use crate::credentials::{CredentialMode, CredentialSource};
use crate::delivery::{self, DeliveryResult};
use crate::history::{
    AudioRecorder, DeliveryStatus, HistoryAppend, RecognitionContext, RecognitionPatch,
};
use crate::input_signal::{InputActivity, InputSignal};
use crate::local_asr::{
    AutoPreference, AutoReason, Engine, LocalTake, Mode, Plan, Route, Router, Vocabulary,
};
use crate::output_mute::OutputMuteGuard;
use crate::settings::{self, AppSettings};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum VolcCredentialStatus {
    Missing,
    Configured,
    Verified,
    Failed,
    Unavailable,
}

/// Upper bound for the user-facing digital input gain (dB).
pub const MAX_INPUT_GAIN_DB: f32 = 24.0;
const LOCAL_AUDIO_QUEUE_CAPACITY: usize = 4_096;
const ASR_AUDIO_QUEUE_CAPACITY: usize = 8_192;
const MAX_CONNECT_BACKLOG_BYTES: usize = 2 * 1024 * 1024;
const MIC_START_TIMEOUT: Duration = audio::INPUT_START_LIMIT;
const MIC_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const ASR_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const ASR_FINISH_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_DICTATION_DURATION: Duration = Duration::from_secs(30 * 60);
const MAX_DICTATION_DURATION_LABEL: &str = "30 分钟";
/// 连续这么久没有新的语音，胶囊开始提醒「即将自动结束」。
/// 正常说话时想事情的停顿很少超过一分钟，两分钟足够宽容。
const SILENCE_WARNING_AFTER: Duration = Duration::from_secs(2 * 60);
/// 连续这么久没有新的语音就自动结束。比提醒晚一分钟，留出回来接着说的余地。
const SILENCE_AUTO_STOP_AFTER: Duration = Duration::from_secs(3 * 60);
/// 实时识别没连上时，退回用音量判断「有没有在说话」。
/// 约 -36 dBFS：高于风扇、空调这类底噪，低于正常说话。
const SPEECH_LEVEL_THRESHOLD: f32 = 0.05;

/// 不是用户亲手结束、而是到点自动停下的原因。
///
/// 自动结束时用户多半已经离开了：文字不往任何窗口里粘贴，只留在结果卡片
/// 和历史记录里，免得几十分钟后一大段话砸进一个他早已不在的输入框。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoStop {
    /// 连续 `SILENCE_AUTO_STOP_AFTER` 没有新的语音。
    Silence,
    /// 单次听写达到 `MAX_DICTATION_DURATION`。
    DurationLimit,
}

impl AutoStop {
    /// 给前端的稳定标识。
    fn key(self) -> &'static str {
        match self {
            AutoStop::Silence => "silence",
            AutoStop::DurationLimit => "durationLimit",
        }
    }

    /// 状态栏里「为什么停了」的那半句。
    fn describe(self) -> String {
        match self {
            AutoStop::Silence => "长时间无语音，已自动结束".into(),
            AutoStop::DurationLimit => {
                format!("已达到单次听写 {MAX_DICTATION_DURATION_LABEL}上限并自动结束")
            }
        }
    }

    /// 录音刚停、文字还在整理时的状态栏文案。
    fn finalizing_status(self) -> String {
        match self {
            AutoStop::Silence => "长时间无语音，录音已自动停止，正在整理文字…".into(),
            AutoStop::DurationLimit => format!(
                "已达到单次听写 {MAX_DICTATION_DURATION_LABEL}上限，录音已停止，正在整理文字…"
            ),
        }
    }
}

/// 每秒检查一次「已经多久没说话」的结论。
#[derive(Debug, PartialEq, Eq)]
enum SilenceCheck {
    /// 还在正常范围内。
    Fine,
    /// 该提醒了，再过 `stop_in` 就自动结束。
    Warn { stop_in: Duration },
    /// 该自动结束了。
    Stop,
}

fn check_silence(silent_for: Duration) -> SilenceCheck {
    if silent_for >= SILENCE_AUTO_STOP_AFTER {
        SilenceCheck::Stop
    } else if silent_for >= SILENCE_WARNING_AFTER {
        SilenceCheck::Warn {
            stop_in: SILENCE_AUTO_STOP_AFTER - silent_for,
        }
    } else {
        SilenceCheck::Fine
    }
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveHotwordsResult {
    pub words: Vec<String>,
    /// 是否已成功同步到火山云端词表。
    pub synced: bool,
    /// 给人看的状态文案（本地保存 / 同步成功 / 同步跳过 / 同步失败）。
    pub message: String,
    pub sync_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiState {
    pub recognition_mode: Mode,
    pub auto_preference: AutoPreference,
    pub phase: String,
    /// idle / connecting / streaming / unavailable / error / finalizing。
    /// 录音生命周期由 `phase` 表达，识别状态绝不能反向控制本地录音。
    pub recognition_phase: String,
    pub auto_reason: Option<AutoReason>,
    pub status: String,
    pub transcript: String,
    pub has_volc_api_key: bool,
    /// 凭据与真实服务连接是两回事：configured 只表示已安全读取，
    /// verified 必须来自本进程内成功的真实连接测试或听写连接。
    pub volc_credential_status: VolcCredentialStatus,
    pub masked_volc_api_key: String,
    pub volc_credential_source: String,
    pub volc_credential_warning: String,
    pub volc_resource_id: String,
    pub volc_boosting_table_id: String,
    pub semantic_punctuation_enabled: bool,
    pub semantic_smoothing_enabled: bool,
    pub max_sentence_silence_ms: u32,
    pub input_gain_db: f32,
    pub selected_input_device_id: String,
    pub selected_input_device_name: String,
    pub selected_input_device_available: bool,
    pub input_devices: Vec<InputDeviceInfo>,
    /// 只在尝试打开时使用，不能把待连接设备当作正在录音的设备。
    pub opening_input_device_name: String,
    /// The device currently capturing, or the device that would be selected
    /// if capture started now after the latest device refresh.
    pub active_input_device_id: String,
    pub active_input_device_name: String,
    pub using_input_device_fallback: bool,
    pub audio_level: f32,
    /// 只在 phase=recording 时用于输入健康提示。
    pub input_signal: InputSignal,
    #[serde(skip)]
    input_activity: InputActivity,
    pub mic_testing: bool,
    pub last_delivery_message: String,
    /// True when the last dictation ended without a detected insertion,
    /// so the overlay should offer retry and explicit-copy actions.
    pub needs_copy_prompt: bool,
    /// Only actions for the currently visible result may modify it.
    pub result_id: Option<String>,
    pub result_status: Option<DeliveryStatus>,
    /// Transient microphone notice (fallback / disconnect / restore) shown
    /// as a toast on the capsule. `mic_notice_seq` increments on every new
    /// notice so the frontend can re-trigger its timer.
    pub mic_notice: String,
    pub mic_notice_seq: u32,
    pub shortcut: String,
    /// 把剪贴板文字收入待办的全局快捷键；留空表示不注册。
    pub capture_shortcut: String,
    pub launch_at_login: bool,
    pub mute_system_audio_during_dictation: bool,
    pub system_audio_mute_supported: bool,
    /// Whether the first-run onboarding walkthrough has been completed.
    pub onboarding_completed: bool,
    pub history_text_size: String,
    pub session_pinned: bool,
    /// 这一轮开始录音的时刻（Unix 毫秒），胶囊据此显示已录时长。不在录音时为 0。
    pub recording_started_at_ms: u64,
    /// 长时间无语音、即将自动结束的时刻（Unix 毫秒）。没有在提醒时为 0。
    pub silence_stop_at_ms: u64,
    /// 上一轮是怎么自动结束的："silence" / "durationLimit"；手动结束时为空。
    pub auto_stop_reason: String,
}

impl UiState {
    /// 麦克风还开着、文字还在往外冒的那一段。
    ///
    /// `finalizing` 故意不算在内：录音一停麦克风就放了手，剩下的整理文字是
    /// 后台的事，用户可以立刻开下一轮。把 `finalizing` 算进来的话，收尾拖
    /// 一秒，快捷键就跟着哑一秒。
    #[allow(dead_code)]
    pub fn is_live_dictation(&self) -> bool {
        matches!(self.phase.as_str(), "starting" | "connecting" | "recording")
    }
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            recognition_mode: Mode::Auto,
            auto_preference: AutoPreference::default(),
            phase: "idle".into(),
            recognition_phase: "idle".into(),
            auto_reason: None,
            status: "准备就绪。按 Option+Space 开始听写。".into(),
            transcript: String::new(),
            has_volc_api_key: false,
            volc_credential_status: VolcCredentialStatus::Missing,
            masked_volc_api_key: String::new(),
            volc_credential_source: CredentialSource::Missing.as_str().into(),
            volc_credential_warning: String::new(),
            volc_resource_id: "volc.seedasr.sauc.duration".into(),
            volc_boosting_table_id: String::new(),
            semantic_punctuation_enabled: true,
            semantic_smoothing_enabled: false,
            max_sentence_silence_ms: 0,
            input_gain_db: 0.0,
            selected_input_device_id: String::new(),
            selected_input_device_name: String::new(),
            selected_input_device_available: true,
            input_devices: Vec::new(),
            opening_input_device_name: String::new(),
            active_input_device_id: String::new(),
            active_input_device_name: String::new(),
            using_input_device_fallback: false,
            audio_level: 0.0,
            input_signal: InputSignal::Quiet,
            input_activity: InputActivity::default(),
            mic_testing: false,
            last_delivery_message: String::new(),
            needs_copy_prompt: false,
            result_id: None,
            result_status: None,
            mic_notice: String::new(),
            mic_notice_seq: 0,
            shortcut: "Alt+Space".into(),
            capture_shortcut: crate::settings::default_capture_shortcut(),
            launch_at_login: false,
            mute_system_audio_during_dictation: false,
            system_audio_mute_supported: crate::output_mute::supported(),
            onboarding_completed: false,
            history_text_size: "standard".into(),
            session_pinned: false,
            recording_started_at_ms: 0,
            silence_stop_at_ms: 0,
            auto_stop_reason: String::new(),
        }
    }
}

struct MicTest {
    id: uuid::Uuid,
    _capture: AudioCapture,
    _cancel: oneshot::Sender<()>,
}

struct ActiveSession {
    id: u64,
    stop_tx: mpsc::Sender<SessionControl>,
    capture: Option<AudioCapture>,
    /// Owns only the mute state applied by this dictation session.
    output_mute: Option<OutputMuteGuard>,
    started_at: Option<Instant>,
}

/// 交出麦克风之前把本轮数据一起交给录音任务。此后全局 UI 可能已属于下一轮。
struct StoppedTake {
    live_transcript: String,
    pinned: bool,
    is_cancel: bool,
    duration_ms: u64,
    auto_stop: Option<AutoStop>,
}

struct RecordingSession {
    session_id: u64,
    record_id: String,
    recorder: AudioRecorder,
    audio_rx: mpsc::Receiver<Vec<u8>>,
    control_rx: mpsc::Receiver<SessionControl>,
    settings: AppSettings,
    plan: Plan,
    actual_input_device_id: String,
    _busy: TakeGuard,
}

enum SessionControl {
    Stop(StoppedTake),
    RecordingFailed(String),
}

enum AsrCommand {
    Audio(Vec<u8>),
    Finish(oneshot::Sender<Result<String, String>>),
}

type ConnectFuture = Pin<Box<dyn Future<Output = Result<RealtimeSession, String>> + Send>>;

#[derive(Default)]
struct MicFallbackState {
    /// Set for one continuous offline episode. Repeated dictations while the
    /// same preferred device is absent must not repeat the same toast.
    unavailable_preference_id: Option<String>,
    lost_active_device_id: Option<String>,
}

/// 从开始录音到历史写入、投递完成都不能插入自动补转写。任务提前退出也要归还计数。
struct TakeGuard(Arc<AtomicUsize>);

impl TakeGuard {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Self(count.clone())
    }
}

impl Drop for TakeGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A new take is never blocked by an earlier paste. If that paste did not
/// complete, keep the text for manual recovery once the capsule is free.
/// Access only under the UI lock, never while calling AppKit.
#[derive(Default)]
struct PendingResults {
    interrupted: HashSet<u64>,
    ready: VecDeque<(String, String, DeliveryStatus)>,
}

impl PendingResults {
    fn start_next(&mut self, previous: u64, ui: &mut UiState) {
        if ui.phase == "finalizing" {
            self.interrupted.insert(previous);
        }
        ui.needs_copy_prompt = false;
        ui.result_id = None;
        ui.result_status = None;
    }

    fn finish_interrupted(
        &mut self,
        session_id: u64,
        id: String,
        text: String,
        outcome: Option<DeliveryStatus>,
    ) {
        if !self.interrupted.remove(&session_id) || text.trim().is_empty() {
            return;
        }
        let status = match outcome {
            Some(DeliveryStatus::Preview) => DeliveryStatus::Preview,
            Some(
                DeliveryStatus::Interrupted | DeliveryStatus::Unconfirmed | DeliveryStatus::Manual,
            ) => DeliveryStatus::Interrupted,
            // Confirmed, pinned or explicitly cancelled results must not resurface.
            _ => return,
        };
        self.ready.push_back((id, text, status));
    }

    fn promote(&mut self, ui: &mut UiState) -> bool {
        if ui.phase != "idle" || ui.needs_copy_prompt {
            return false;
        }
        let Some((id, text, status)) = self.ready.pop_front() else {
            return false;
        };
        ui.transcript = text;
        ui.result_id = Some(id);
        ui.result_status = Some(status);
        ui.needs_copy_prompt = true;
        ui.auto_stop_reason.clear();
        ui.last_delivery_message = "上一条听写未确认插入".into();
        true
    }
}

pub struct AppState {
    pub local_engine: Engine,
    router: Router,
    shared_data_dir: PathBuf,
    variant_data_dir: PathBuf,
    credential_mode: CredentialMode,
    settings: Mutex<AppSettings>,
    ui: Mutex<UiState>,
    active: Mutex<Option<ActiveSession>>,
    monitor: Mutex<Option<MicTest>>,
    mic_fallback_state: Mutex<MicFallbackState>,
    /// Prevents overlapping background sweeps of failed transcripts.
    retry_in_flight: AtomicBool,
    /// Record ids currently being re-transcribed, whether manual or automatic.
    retrying_records: Mutex<HashSet<String>>,
    /// File transcription shares one ASR connection at a time.
    retry_gate: tokio::sync::Mutex<()>,
    /// 后台收尾串行化。收尾可以慢，但不能两轮同时往同一个输入位置粘贴。
    finish_gate: tokio::sync::Mutex<()>,
    pending_results: Mutex<PendingResults>,
    /// 最近一次已经完成投递的轮次。用它保证文字按轮次顺序落地：
    /// 更近的一轮先粘贴成功时，更早的一轮不再插队。
    last_delivered_session: AtomicU64,
    takes_in_flight: Arc<AtomicUsize>,
    /// Serializes TOS glossary sync so a focus refresh cannot race a save-triggered sync.
    glossary_sync_gate: tokio::sync::Mutex<()>,
    /// 新听写和取消后台整理都会使上一轮的界面与自动粘贴失效。
    session_epoch: AtomicU64,
}

impl AppState {
    pub fn new(
        shared_data_dir: PathBuf,
        variant_data_dir: PathBuf,
        production_variant_data_dir: PathBuf,
        credential_mode: CredentialMode,
    ) -> Result<Self, String> {
        let mut settings = settings::load_settings(
            &shared_data_dir,
            &variant_data_dir,
            &production_variant_data_dir,
        )?;
        let legacy_api_key = settings.volc_api_key.trim().to_string();
        let loaded = crate::credentials::load_volc_api_key(credential_mode, &variant_data_dir);
        let mut credential_source = loaded.source;
        let mut credential_warning = loaded.warning;
        let mut legacy_migration_complete = legacy_api_key.is_empty();

        if !loaded.value.is_empty() {
            settings.volc_api_key = loaded.value;
            if !legacy_api_key.is_empty() {
                settings::save_settings(&shared_data_dir, &variant_data_dir, &settings)?;
                legacy_migration_complete = true;
            }
        } else if !legacy_api_key.is_empty() {
            // Very early builds wrote the key to settings.json. Move it to the
            // credential entry for the current build identity. Failure remains
            // recoverable and never aborts startup.
            match crate::credentials::save_volc_api_key(
                credential_mode,
                &variant_data_dir,
                &legacy_api_key,
            ) {
                Ok(source) => {
                    settings.volc_api_key = legacy_api_key;
                    credential_source = source;
                    settings::save_settings(&shared_data_dir, &variant_data_dir, &settings)?;
                    legacy_migration_complete = true;
                }
                Err(error) => {
                    settings.volc_api_key = legacy_api_key;
                    credential_source = CredentialSource::Session;
                    credential_warning =
                        format!("API Key 本次仍可使用，但暂时无法保存到系统凭据库：{error}");
                }
            }
        } else {
            settings.volc_api_key.clear();
        }
        if legacy_migration_complete {
            settings::remove_legacy_settings_backup(&shared_data_dir)?;
        }
        match crate::history::recover_partial_audio_files(&shared_data_dir) {
            Ok(count) if count > 0 => {
                eprintln!("[history] 已恢复 {count} 个异常退出遗留的本地录音")
            }
            Ok(_) => {}
            Err(error) => eprintln!("[history] 恢复未完成录音失败：{error}"),
        }
        match crate::output_mute::restore_stale(&shared_data_dir) {
            Ok(true) => eprintln!("[output-mute] 已恢复上次异常退出遗留的系统音频状态"),
            Ok(false) => {}
            Err(error) => eprintln!("[output-mute] 启动恢复失败：{error}"),
        }
        let mut ui = UiState::default();
        apply_settings_to_ui(&mut ui, &settings);
        ui.volc_credential_source = credential_source.as_str().into();
        ui.volc_credential_warning = credential_warning;
        ui.volc_credential_status =
            initial_volc_credential_status(&settings.volc_api_key, &ui.volc_credential_warning);
        // NOTE: intentionally do NOT enumerate audio devices at startup. On
        // macOS, touching CoreAudio input devices (even just listing them)
        // triggers the system microphone permission prompt. The user should
        // only see that prompt when they reach the mic setup step or start a
        // mic test / dictation, not the moment the app opens. Devices are
        // populated lazily: onboarding mic step, settings, or mic test.
        let state = Self {
            local_engine: Engine::new(&shared_data_dir),
            router: Router::default(),
            shared_data_dir,
            variant_data_dir,
            credential_mode,
            settings: Mutex::new(settings),
            ui: Mutex::new(ui),
            active: Mutex::new(None),
            monitor: Mutex::new(None),
            mic_fallback_state: Mutex::new(MicFallbackState::default()),
            retry_in_flight: AtomicBool::new(false),
            retrying_records: Mutex::new(HashSet::new()),
            retry_gate: tokio::sync::Mutex::new(()),
            finish_gate: tokio::sync::Mutex::new(()),
            pending_results: Mutex::default(),
            last_delivered_session: AtomicU64::new(0),
            takes_in_flight: Arc::new(AtomicUsize::new(0)),
            glossary_sync_gate: tokio::sync::Mutex::new(()),
            session_epoch: AtomicU64::new(0),
        };
        state.refresh_auto_monitor();
        Ok(state)
    }

    pub fn refresh_auto_monitor(&self) {
        self.configure_auto_monitor(&self.settings.lock());
    }

    fn configure_auto_monitor(&self, settings: &AppSettings) {
        self.router.configure(
            settings.recognition_mode,
            settings.auto_preference,
            !settings.volc_api_key.trim().is_empty(),
            self.local_engine.ready(),
        );
    }

    fn recognition_plan(&self, settings: &AppSettings) -> Plan {
        self.router.plan(
            settings.recognition_mode,
            settings.auto_preference,
            !settings.volc_api_key.trim().is_empty(),
            settings.recognition_mode != Mode::Cloud && self.local_engine.ready(),
        )
    }

    fn prepare_take(&self, settings: &AppSettings) -> Plan {
        let plan = self.recognition_plan(settings);
        if plan.route == Route::Local {
            self.local_engine.prewarm();
        } else if plan.offloaded() && self.takes_in_flight.load(Ordering::Acquire) == 0 {
            self.local_engine.release_idle();
        }
        plan
    }

    /// 是否有一轮听写正在进行（录音中，或刚停表还在后台整理文字）。
    ///
    /// 自动补转写、麦克风切换这类"只有空闲时才能做"的操作都用它判断。
    /// 只看 `active` 不够：录音一停 `active` 就释放了，但后台收尾还在跑，
    /// 这时插进去会把两路识别和两次 history.json 读改写叠在一起。
    fn busy_with_a_take(&self) -> bool {
        self.active.lock().is_some() || self.takes_in_flight.load(Ordering::Acquire) > 0
    }

    /// 麦克风正在启动或录音。停止后即可开始下一轮。
    pub fn dictation_running(&self) -> bool {
        self.active.lock().is_some()
    }

    pub fn snapshot(&self) -> UiState {
        self.ui.lock().clone()
    }

    /// 菜单仅预判能否切换，真正写入时仍须在锁内检查，防止菜单打开后开始听写。
    #[cfg(target_os = "macos")]
    pub fn can_switch_recognition_mode(&self) -> bool {
        self.retry_gate.try_lock().is_ok() && !self.busy_with_a_take()
    }

    pub fn set_recognition_mode(
        &self,
        mode: Mode,
        auto_preference: Option<AutoPreference>,
    ) -> Result<UiState, String> {
        // Serialize mode changes with upload decisions, including manual retries.
        let _retry = self
            .retry_gate
            .try_lock()
            .map_err(|_| "正在重新转写，请稍后切换")?;
        let active = self.active.lock();
        if active.is_some() || self.takes_in_flight.load(Ordering::Acquire) > 0 {
            return Err("请在听写结束后切换识别方式".into());
        }
        if mode == Mode::Local && !self.local_engine.ready() {
            return Err("请先下载离线模型".into());
        }
        let mut settings = self.settings.lock();
        let mut updated = settings.clone();
        updated.recognition_mode = mode;
        if let Some(preference) = auto_preference {
            updated.auto_preference = preference;
        }
        self.save_settings(&updated)?;
        *settings = updated;
        self.configure_auto_monitor(&settings);
        let mut ui = self.ui.lock();
        ui.recognition_mode = mode;
        ui.auto_preference = settings.auto_preference;
        if mode == Mode::Local {
            self.local_engine.prewarm();
        }
        if mode == Mode::Cloud {
            let local = self.local_engine.clone();
            tauri::async_runtime::spawn(async move {
                local.shutdown().await;
            });
        }
        Ok(ui.clone())
    }

    pub fn toggle_session_pin(&self) -> bool {
        let mut ui = self.ui.lock();
        let next = !ui.session_pinned;
        ui.session_pinned = next;
        next
    }

    pub fn set_session_pin(&self, pinned: bool) {
        let mut ui = self.ui.lock();
        ui.session_pinned = pinned;
    }

    pub fn prompt_text(&self, id: &str) -> Result<String, String> {
        let ui = self.ui.lock();
        if !is_prompt(&ui, id) {
            return Err("这条听写已收起".into());
        }
        Ok(ui.transcript.trim().to_string())
    }

    pub fn record_delivery(&self, app: &AppHandle, id: &str, status: DeliveryStatus) {
        if let Err(error) = crate::history::set_delivery_status(&self.shared_data_dir, id, status) {
            eprintln!("[history] 更新插入状态失败：{error}");
        } else {
            let _ = app.emit("jackvoice://history", true);
        }
    }

    pub fn dismiss_prompt(&self, app: &AppHandle, id: &str) {
        let mut ui = self.ui.lock();
        if !is_prompt(&ui, id) {
            return;
        }
        ui.needs_copy_prompt = false;
        ui.result_id = None;
        ui.result_status = None;
        self.pending_results.lock().promote(&mut ui);
        let _ = app.emit("jackvoice://state", ui.clone());
        drop(ui);
        sync_finished_overlay(app);
    }

    pub async fn retry_prompt(
        &self,
        app: &AppHandle,
        id: String,
    ) -> Result<DeliveryResult, String> {
        let _gate = self.finish_gate.lock().await;
        let text = self.prompt_text(&id)?;
        let target = crate::overlay::remembered_frontmost_app();
        if let Some(target_app) = target.as_ref() {
            crate::overlay::bring_target_forward(app, target_app);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let handle = app.clone();
        let retry_id = id.clone();
        let result = delivery::deliver_text_if_current(
            app,
            &text,
            delivery::InsertionProbe::Unknown,
            target.as_ref(),
            move || is_prompt(&handle.state::<AppState>().ui.lock(), &retry_id),
        )
        .await;
        if matches!(
            result.status,
            DeliveryStatus::Inserted | DeliveryStatus::PasteSent
        ) {
            self.dismiss_prompt(app, &id);
            self.record_delivery(app, &id, result.status);
        }
        Ok(result)
    }

    pub fn shortcut(&self) -> String {
        self.settings.lock().shortcut.clone()
    }

    pub fn capture_shortcut(&self) -> String {
        self.settings.lock().capture_shortcut.clone()
    }

    pub fn data_dir(&self) -> PathBuf {
        self.shared_data_dir.clone()
    }

    fn save_settings(&self, settings: &AppSettings) -> Result<(), String> {
        settings::save_settings(&self.shared_data_dir, &self.variant_data_dir, settings)
    }

    /// Update runtime device state without mutating the saved preference.
    /// `show_overlay_notice` is false for the settings mic test, where the
    /// same information belongs in the settings status instead of the capsule.
    fn apply_audio_notice(
        &self,
        notice: &audio::AudioNotice,
        show_overlay_notice: bool,
    ) -> UiState {
        let settings = self.settings.lock().clone();
        let preference = input_device_preference(&settings);
        let mut ui = self.ui.lock();
        let mut fallback_state = self.mic_fallback_state.lock();
        let message =
            update_audio_device_state(&mut ui, &mut fallback_state, preference.as_ref(), notice);
        if show_overlay_notice {
            if let Some(message) = message {
                ui.mic_notice = message;
                ui.mic_notice_seq = ui.mic_notice_seq.wrapping_add(1);
            }
        } else if let Some(message) = message {
            ui.status = message;
        }
        ui.clone()
    }

    pub fn refresh_input_devices(&self) -> Result<UiState, String> {
        let devices = AudioCapture::list_input_devices().map_err(|e| e.to_string())?;
        let mut settings = self.settings.lock();
        let mut ui = self.ui.lock();
        ui.input_devices = devices;

        // Upgrade legacy name-based selections to a stable platform ID as
        // soon as that device is online. If it is offline, preserve the old
        // value; a temporary disconnect must never rewrite user intent.
        let selected = find_selected_input_device(&ui.input_devices, &settings);
        let mut settings_changed = false;
        if let Some(device) = selected {
            if settings.selected_input_device_id != device.id {
                settings.selected_input_device_id = device.id.clone();
                settings_changed = true;
            }
            if settings.selected_input_device_name != device.name {
                settings.selected_input_device_name = device.name.clone();
                settings_changed = true;
            }
        } else if !settings.selected_input_device_id.is_empty()
            && settings.selected_input_device_name.is_empty()
        {
            // Older settings stored only a device name. Keep it available for
            // the offline option and for a later stable-ID migration.
            settings.selected_input_device_name = settings.selected_input_device_id.clone();
            settings_changed = true;
        }
        if settings_changed {
            self.save_settings(&settings)?;
        }

        apply_settings_to_ui(&mut ui, &settings);
        sync_resolved_input_device(&mut ui, &settings);
        Ok(ui.clone())
    }

    pub fn set_input_device(&self, device_id: String) -> Result<UiState, String> {
        let mut devices = {
            let ui = self.ui.lock();
            ui.input_devices.clone()
        };
        let device_id = device_id.trim().to_string();
        if !device_id.is_empty() && !devices.iter().any(|d| d.id == device_id) {
            // Refresh once in case wireless mic just appeared.
            let refreshed = AudioCapture::list_input_devices().map_err(|e| e.to_string())?;
            if !refreshed.iter().any(|d| d.id == device_id) {
                return Err(format!("找不到麦克风：{device_id}"));
            }
            devices = refreshed;
        }

        let selected_name = devices
            .iter()
            .find(|device| device.id == device_id)
            .map(|device| device.name.clone())
            .unwrap_or_default();
        let active = self.active.lock();
        if active.is_some() {
            return Err("正在听写中，请结束本次听写后再切换麦克风。".into());
        }
        if self.monitor.lock().is_some() {
            return Err("请先停止麦克风测试再切换设备。".into());
        }
        let mut settings = self.settings.lock();
        let mut next = settings.clone();
        next.selected_input_device_id = device_id;
        next.selected_input_device_name = selected_name;
        self.save_settings(&next)?;
        *settings = next;
        let mut ui = self.ui.lock();
        ui.opening_input_device_name.clear();
        ui.input_devices = devices;
        apply_settings_to_ui(&mut ui, &settings);
        sync_resolved_input_device(&mut ui, &settings);
        self.mic_fallback_state.lock().unavailable_preference_id = None;
        if ui.phase == "idle" {
            ui.status = if settings.selected_input_device_id.is_empty() {
                "已设为自动选择，将跟随系统默认麦克风。".into()
            } else {
                format!("已优先选择麦克风：{}", settings.selected_input_device_name)
            };
        }
        Ok(ui.clone())
    }

    pub async fn start_mic_test(&self, app: AppHandle) -> Result<Option<UiState>, String> {
        // 首次测试可能要等用户在系统对话框授权，日常听写不需要等这么久。
        let start_timeout = if crate::onboarding::microphone_authorization()
            == crate::onboarding::MicrophoneAuthorization::NotDetermined
        {
            Duration::from_secs(30)
        } else {
            MIC_START_TIMEOUT
        };
        let id = uuid::Uuid::new_v4();
        let (ready_tx, ready_rx) = oneshot::channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        {
            let active = self.active.lock();
            if active.is_some() {
                return Err("请先结束听写再测试麦克风。".into());
            }
            let mut monitor = self.monitor.lock();
            if monitor.is_some() {
                return Err("麦克风正在测试中。".into());
            }
            let settings = self.settings.lock();
            let meter_app = app.clone();
            let notice_app = app.clone();
            let mut last_emit = Instant::now() - Duration::from_millis(100);
            let capture = AudioCapture::start_with_device(
                input_device_preference(&settings),
                start_timeout,
                settings.input_gain_db,
                move |pcm| {
                    // 回调由协调线程派发，设备的实时音频回调不做界面更新。
                    if last_emit.elapsed() < Duration::from_millis(50) {
                        return;
                    }
                    last_emit = Instant::now();
                    let Some(state) = meter_app.try_state::<AppState>() else {
                        return;
                    };
                    let monitor = state.monitor.lock();
                    if monitor.as_ref().is_none_or(|test| test.id != id) {
                        return;
                    }
                    let mut ui = state.ui.lock();
                    ui.audio_level = audio::pcm16_level(&pcm);
                    let _ = meter_app.emit("jackvoice://level", ui.audio_level);
                    let _ = meter_app.emit("jackvoice://state", ui.clone());
                },
                move |notice| {
                    let Some(state) = notice_app.try_state::<AppState>() else {
                        return;
                    };
                    let monitor = state.monitor.lock();
                    if monitor.as_ref().is_some_and(|test| test.id == id) {
                        let ui = state.apply_audio_notice(&notice, false);
                        let _ = notice_app.emit("jackvoice://state", ui);
                    }
                },
                move |result| {
                    let _ = ready_tx.send(result);
                },
            )
            .map_err(|error| error.to_string())?;
            *monitor = Some(MicTest {
                id,
                _capture: capture,
                _cancel: cancel_tx,
            });
            let mut ui = self.ui.lock();
            ui.mic_testing = true;
            ui.active_input_device_name.clear();
            ui.active_input_device_id.clear();
            ui.opening_input_device_name.clear();
            ui.audio_level = 0.0;
            let _ = app.emit("jackvoice://state", ui.clone());
        }

        // 测试启动也必须能取消。停止、切到听写、新测试都不能被迟到的结果覆盖。
        let result = tokio::select! {
            biased;
            _ = cancel_rx => return Ok(None),
            result = ready_rx => result.unwrap_or_else(|_| Err("麦克风测试启动失败。".into())),
            _ = tokio::time::sleep(start_timeout) => Err("麦克风测试启动超时。".into()),
        };
        let authorization = crate::onboarding::microphone_authorization();
        if !authorization.is_authorized() || result.is_err() {
            if !self.end_mic_test(Some(id), &app) {
                return Ok(None);
            }
            // 部分 CoreAudio 驱动在权限被拒后仍返回静音帧，必须以系统授权为准。
            if !authorization.is_authorized() {
                let message = crate::onboarding::microphone_permission_error(authorization);
                let ui = self.require_onboarding(&message)?;
                let _ = app.emit("jackvoice://state", ui);
                if let Err(error) = crate::main_window::show_main_window(&app) {
                    eprintln!("[main-window] 麦克风权限恢复窗口显示失败：{error}");
                }
                return Err(message);
            }
            result?;
        }
        // 首次授权通过后再填充下拉列表。刷新不得改写正在测试的实际输入。
        let _ = self.refresh_input_devices();
        let monitor = self.monitor.lock();
        Ok(monitor
            .as_ref()
            .filter(|test| test.id == id)
            .map(|_| self.snapshot()))
    }

    pub fn stop_mic_test<R: tauri::Runtime>(&self, app: &AppHandle<R>) -> UiState {
        self.end_mic_test(None, app);
        self.snapshot()
    }

    fn end_mic_test<R: tauri::Runtime>(
        &self,
        expected: Option<uuid::Uuid>,
        app: &AppHandle<R>,
    ) -> bool {
        let mut monitor = self.monitor.lock();
        if monitor
            .as_ref()
            .is_none_or(|test| expected.is_some_and(|id| id != test.id))
        {
            return false;
        }
        monitor.take();
        let settings = self.settings.lock();
        let mut ui = self.ui.lock();
        ui.mic_testing = false;
        ui.audio_level = 0.0;
        ui.opening_input_device_name.clear();
        sync_resolved_input_device(&mut ui, &settings);
        if ui.phase == "idle" {
            ui.status = "麦克风测试已停止。".into();
        }
        let _ = app.emit("jackvoice://level", 0.0_f32);
        let _ = app.emit("jackvoice://state", ui.clone());
        true
    }

    /// 保存当前唯一识别服务（豆包流式录音识别）的连接配置。
    pub async fn save_volc_settings(
        &self,
        api_key: String,
        resource_id: String,
        boosting_table_id: String,
    ) -> Result<UiState, String> {
        if self.active.lock().is_some() {
            return Err("正在听写中，请先结束听写再修改豆包识别配置。".into());
        }
        let api_key = api_key.trim().to_string();
        if api_key.is_empty() {
            return Err("请输入豆包语音 API Key。".into());
        }
        let resource_id = if resource_id.trim().is_empty() {
            "volc.seedasr.sauc.duration".to_string()
        } else {
            resource_id.trim().to_string()
        };

        if let Err(error) = verify_volc_service(&api_key, &resource_id).await {
            let is_saved_key = self.settings.lock().volc_api_key.trim() == api_key;
            let mut ui = self.ui.lock();
            if is_saved_key {
                self.router.cloud_outcome(false);
                ui.volc_credential_status = VolcCredentialStatus::Failed;
            }
            ui.status = error.clone();
            return Err(error);
        }

        if self.active.lock().is_some() {
            return Err("正在听写中，请先结束听写再修改豆包识别配置。".into());
        }
        let credential_source = crate::credentials::save_volc_api_key(
            self.credential_mode,
            &self.variant_data_dir,
            &api_key,
        )?;
        let mut settings = self.settings.lock();
        settings.volc_api_key = api_key;
        settings.volc_resource_id = resource_id;
        settings.volc_boosting_table_id = boosting_table_id.trim().to_string();
        self.save_settings(&settings)?;
        self.router.cloud_outcome(true);
        self.configure_auto_monitor(&settings);
        let mut ui = self.ui.lock();
        apply_settings_to_ui(&mut ui, &settings);
        ui.volc_credential_source = credential_source.as_str().into();
        ui.volc_credential_status = VolcCredentialStatus::Verified;
        ui.volc_credential_warning.clear();
        ui.status = "豆包语音 API Key 已验证并安全保存。".into();
        Ok(ui.clone())
    }

    /// 显式移除当前应用身份保存的凭据，避免空输入框被误当成删除操作。
    pub fn remove_volc_api_key(&self) -> Result<UiState, String> {
        if self.active.lock().is_some() {
            return Err("正在听写中，请先结束听写再移除 API Key。".into());
        }
        let mut settings = self.settings.lock();
        let credential_source = crate::credentials::save_volc_api_key(
            self.credential_mode,
            &self.variant_data_dir,
            "",
        )?;
        settings.volc_api_key.clear();
        self.save_settings(&settings)?;
        self.configure_auto_monitor(&settings);
        let mut ui = self.ui.lock();
        apply_settings_to_ui(&mut ui, &settings);
        ui.volc_credential_source = credential_source.as_str().into();
        ui.volc_credential_status = VolcCredentialStatus::Missing;
        ui.volc_credential_warning.clear();
        ui.status = "豆包语音 API Key 已移除。".into();
        Ok(ui.clone())
    }

    /// 使用真实识别服务验证 API Key 与资源 ID，但不打开麦克风或发送音频。
    /// 输入框为空时测试当前已保存的 API Key，便于用户随时重新验证。
    pub async fn test_volc_connection(
        &self,
        api_key: String,
        resource_id: String,
    ) -> Result<String, String> {
        if self.active.lock().is_some() {
            return Err("正在听写中，请先结束听写再测试识别连接。".into());
        }

        let settings = self.settings.lock().clone();
        let supplied_api_key = api_key.trim().to_string();
        let testing_saved_key =
            supplied_api_key.is_empty() || supplied_api_key == settings.volc_api_key.trim();
        let api_key = if supplied_api_key.is_empty() {
            settings.volc_api_key.trim().to_string()
        } else {
            supplied_api_key
        };
        if api_key.is_empty() {
            return Err("请先填写或保存豆包语音 API Key。".into());
        }
        let resource_id = if resource_id.trim().is_empty() {
            settings.volc_resource_id.trim().to_string()
        } else {
            resource_id.trim().to_string()
        };
        match verify_volc_service(&api_key, &resource_id).await {
            Ok(message) => {
                let mut ui = self.ui.lock();
                if testing_saved_key {
                    self.router.cloud_outcome(true);
                    ui.volc_credential_status = VolcCredentialStatus::Verified;
                }
                ui.status = message.clone();
                Ok(message)
            }
            Err(message) => {
                let mut ui = self.ui.lock();
                if testing_saved_key {
                    self.router.cloud_outcome(false);
                    ui.volc_credential_status = VolcCredentialStatus::Failed;
                }
                ui.status = message.clone();
                Err(message)
            }
        }
    }

    /// 保存本地热词；若当前是火山引擎且已配置热词表 ID，则自动同步热词表。
    /// 本地保存成功后，云端同步失败不会回滚本地结果。
    pub async fn save_hotwords_and_maybe_sync(
        &self,
        words: Vec<String>,
    ) -> Result<SaveHotwordsResult, String> {
        let cleaned = crate::hotwords::display_words(&words);
        let previous = crate::hotwords::load(&self.shared_data_dir);
        crate::hotwords::save(&self.shared_data_dir, &cleaned)?;
        if previous != cleaned {
            if let Err(error) = crate::tos_sync::mark_local_change(&self.shared_data_dir) {
                eprintln!("[glossary-sync] 记录本地改动失败：{error}");
            }
        }

        let settings = self.settings.lock().clone();
        let should_sync = settings
            .recognition_mode
            .cloud(!settings.volc_api_key.trim().is_empty())
            && !settings.volc_boosting_table_id.trim().is_empty();

        if !should_sync {
            let message = format!("热词已保存（{} 个）。", cleaned.len());
            let mut ui = self.ui.lock();
            ui.status = message.clone();
            return Ok(SaveHotwordsResult {
                words: cleaned,
                synced: false,
                message,
                sync_error: None,
            });
        }

        if self.active.lock().is_some() {
            let message = format!(
                "热词已保存（{} 个）；听写中，云端同步将在结束后手动执行。",
                cleaned.len()
            );
            let mut ui = self.ui.lock();
            ui.status = message.clone();
            return Ok(SaveHotwordsResult {
                words: cleaned,
                synced: false,
                message,
                sync_error: Some("正在听写中，已跳过自动同步。".into()),
            });
        }

        let boosting_file = crate::hotwords::format_volc_boosting_table_file(&cleaned);
        if boosting_file.trim().is_empty() {
            let message = format!("热词已保存（{} 个）；没有可同步的有效热词。", cleaned.len());
            let mut ui = self.ui.lock();
            ui.status = message.clone();
            return Ok(SaveHotwordsResult {
                words: cleaned,
                synced: false,
                message,
                sync_error: Some("没有可同步的火山热词。".into()),
            });
        }

        {
            let mut ui = self.ui.lock();
            ui.status = format!("热词已保存（{} 个），正在同步云端热词表…", cleaned.len());
        }

        match crate::volc_hotword_api::update_boosting_table(
            &settings.volc_api_key,
            &settings.volc_boosting_table_id,
            None,
            &boosting_file,
        )
        .await
        {
            Ok(sync) => {
                let table_label = if sync.table_name.is_empty() {
                    sync.table_id
                } else {
                    sync.table_name
                };
                let message = format!(
                    "热词已保存，并同步到云端热词表「{}」：{} 个。",
                    table_label, sync.word_count
                );
                let mut ui = self.ui.lock();
                ui.status = message.clone();
                Ok(SaveHotwordsResult {
                    words: cleaned,
                    synced: true,
                    message,
                    sync_error: None,
                })
            }
            Err(err) => {
                let message = format!(
                    "热词已保存（{} 个）；同步云端热词表失败：{err}",
                    cleaned.len()
                );
                let mut ui = self.ui.lock();
                ui.status = message.clone();
                Ok(SaveHotwordsResult {
                    words: cleaned,
                    synced: false,
                    message,
                    sync_error: Some(err),
                })
            }
        }
    }

    /// 保存用户配置的替换词。
    /// 替换是听写后的本地确定性后处理，不依赖云端替换词表。
    pub async fn save_replacements_and_maybe_sync(
        &self,
        rules: Vec<crate::hotwords::ReplacementRule>,
    ) -> Result<SaveHotwordsResult, String> {
        let cleaned = crate::hotwords::sanitize_replacements(&rules);
        let previous = crate::hotwords::sanitize_replacements(&crate::hotwords::load_replacements(
            &self.shared_data_dir,
        ));
        crate::hotwords::save_replacements(&self.shared_data_dir, &cleaned)?;
        if previous != cleaned {
            if let Err(error) = crate::tos_sync::mark_local_change(&self.shared_data_dir) {
                eprintln!("[glossary-sync] 记录本地改动失败：{error}");
            }
        }

        let message = format!("替换词已保存（{} 条）；听写时本地生效。", cleaned.len());
        let mut ui = self.ui.lock();
        ui.status = message.clone();
        Ok(SaveHotwordsResult {
            words: cleaned
                .iter()
                .map(|r| format!("{}→{}", r.from, r.to))
                .collect(),
            synced: false,
            message,
            sync_error: None,
        })
    }

    /// 手动同步云端热词表。
    /// 替换词只在本地生效，不再同步火山替换词表。
    pub async fn sync_volc_hotword_table(&self) -> Result<UiState, String> {
        if self.active.lock().is_some() {
            return Err("正在听写中，请先结束听写再同步云端。".into());
        }
        let settings = self.settings.lock().clone();
        if settings.recognition_mode == Mode::Local {
            return Ok(self.snapshot());
        }
        if settings.volc_api_key.trim().is_empty() {
            return Err("请先填写豆包语音 API Key。".into());
        }

        let local_words = crate::hotwords::load(&self.shared_data_dir);
        let cleaned_words = crate::hotwords::sanitize(&local_words);

        let local_rules = crate::hotwords::sanitize_replacements(
            &crate::hotwords::load_replacements(&self.shared_data_dir),
        );
        // 本地替换词只做规范化落盘，不推云端。
        crate::hotwords::save_replacements(&self.shared_data_dir, &local_rules)?;

        let mut parts = Vec::new();
        {
            let mut ui = self.ui.lock();
            ui.status = "正在同步热词表到火山…".into();
        }

        if settings.volc_boosting_table_id.trim().is_empty() {
            parts.push("未配置热词表 ID，跳过热词同步".into());
        } else {
            let boosting_file = crate::hotwords::format_volc_boosting_table_file(&cleaned_words);
            if boosting_file.trim().is_empty() {
                parts.push("没有可同步的热词".into());
            } else {
                match crate::volc_hotword_api::update_boosting_table(
                    &settings.volc_api_key,
                    &settings.volc_boosting_table_id,
                    None,
                    &boosting_file,
                )
                .await
                {
                    Ok(sync) => parts.push(format!(
                        "热词表「{}」{} 个",
                        if sync.table_name.is_empty() {
                            sync.table_id
                        } else {
                            sync.table_name
                        },
                        sync.word_count
                    )),
                    Err(err) => parts.push(format!("热词表同步失败：{err}")),
                }
            }
        }

        parts.push(format!("替换词本地 {} 条（不走云端）", local_rules.len()));

        let settings = self.settings.lock().clone();
        let mut ui = self.ui.lock();
        apply_settings_to_ui(&mut ui, &settings);
        ui.status = format!("已同步：{}", parts.join("；"));
        Ok(ui.clone())
    }

    /// 手机 ↔ Mac 的词库自动同步。TOS 是整份快照，合并逻辑在 tos_sync 里。
    pub async fn sync_glossary(&self) -> Result<crate::tos_sync::SyncReport, String> {
        let _guard = self.glossary_sync_gate.lock().await;
        let report = crate::tos_sync::sync(&self.shared_data_dir).await?;
        if report.hotwords_changed {
            if let Err(error) = self.sync_volc_hotword_table().await {
                eprintln!("[glossary-sync] 热词表同步失败：{error}");
            }
        }
        Ok(report)
    }

    pub async fn force_pull_glossary(&self) -> Result<crate::tos_sync::SyncSummary, String> {
        let _guard = self.glossary_sync_gate.lock().await;
        let summary = crate::tos_sync::force_pull(&self.shared_data_dir).await?;
        if let Err(error) = self.sync_volc_hotword_table().await {
            eprintln!("[glossary-sync] 热词表同步失败：{error}");
        }
        Ok(summary)
    }

    pub async fn force_push_glossary(&self) -> Result<crate::tos_sync::SyncSummary, String> {
        let _guard = self.glossary_sync_gate.lock().await;
        let summary = crate::tos_sync::force_push(&self.shared_data_dir).await?;
        if let Err(error) = self.sync_volc_hotword_table().await {
            eprintln!("[glossary-sync] 热词表同步失败：{error}");
        }
        Ok(summary)
    }

    pub fn glossary_sync_status(&self) -> crate::tos_sync::TosSyncStatus {
        crate::tos_sync::status(&self.shared_data_dir)
    }

    pub fn set_input_gain(&self, gain_db: f32) -> Result<UiState, String> {
        let clamped = gain_db.clamp(0.0, MAX_INPUT_GAIN_DB);
        let mut settings = self.settings.lock();
        settings.input_gain_db = clamped;
        self.save_settings(&settings)?;
        let mut ui = self.ui.lock();
        apply_settings_to_ui(&mut ui, &settings);
        ui.status = if clamped <= 0.0 {
            "麦克风音量增强已恢复为默认。".into()
        } else {
            format!("麦克风音量增强已设为 +{clamped:.0} dB。")
        };
        Ok(ui.clone())
    }

    pub fn update_recognition_options(
        &self,
        semantic_punctuation_enabled: bool,
        semantic_smoothing_enabled: bool,
        max_sentence_silence_ms: u32,
    ) -> Result<UiState, String> {
        let mut settings = self.settings.lock();
        settings.semantic_punctuation_enabled = semantic_punctuation_enabled;
        settings.semantic_smoothing_enabled = semantic_smoothing_enabled;
        settings.max_sentence_silence_ms = if max_sentence_silence_ms == 0 {
            0
        } else {
            max_sentence_silence_ms.max(200)
        };
        self.save_settings(&settings)?;
        let mut ui = self.ui.lock();
        apply_settings_to_ui(&mut ui, &settings);
        ui.status = "识别参数已保存。".into();
        Ok(ui.clone())
    }

    pub fn set_history_text_size(&self, size: String) -> Result<UiState, String> {
        let mut settings = self.settings.lock();
        settings.history_text_size = settings::normalize_history_text_size(size.trim());
        self.save_settings(&settings)?;
        let mut ui = self.ui.lock();
        apply_settings_to_ui(&mut ui, &settings);
        ui.status = "听写文字大小已更新。".into();
        Ok(ui.clone())
    }

    pub fn set_shortcut(&self, shortcut: String) -> Result<UiState, String> {
        let mut settings = self.settings.lock();
        settings.shortcut = shortcut.clone();
        self.save_settings(&settings)?;
        let mut ui = self.ui.lock();
        ui.shortcut = shortcut.clone();
        ui.status = format!("免按模式快捷键已更新为 {shortcut}。");
        Ok(ui.clone())
    }

    pub fn set_capture_shortcut(&self, capture_shortcut: String) -> Result<UiState, String> {
        let mut settings = self.settings.lock();
        settings.capture_shortcut = capture_shortcut.clone();
        self.save_settings(&settings)?;
        let mut ui = self.ui.lock();
        ui.capture_shortcut = capture_shortcut.clone();
        ui.status = if capture_shortcut.trim().is_empty() {
            "已关闭「存入待办」快捷键。".into()
        } else {
            format!("「存入待办」快捷键已更新为 {capture_shortcut}。")
        };
        Ok(ui.clone())
    }

    pub fn set_launch_at_login_flag(&self, enabled: bool) -> Result<UiState, String> {
        let mut settings = self.settings.lock();
        settings.launch_at_login = enabled;
        self.save_settings(&settings)?;
        let mut ui = self.ui.lock();
        ui.launch_at_login = enabled;
        ui.status = if enabled {
            "已开启开机时启动应用。".into()
        } else {
            "已关闭开机时启动应用。".into()
        };
        Ok(ui.clone())
    }

    pub fn set_mute_system_audio_during_dictation(&self, enabled: bool) -> Result<UiState, String> {
        if enabled && !crate::output_mute::supported() {
            return Err("当前系统暂不支持听写时自动静音。".into());
        }
        if self.active.lock().is_some() {
            return Err("正在听写中，请结束后再修改系统音频设置。".into());
        }
        let mut settings = self.settings.lock();
        settings.mute_system_audio_during_dictation = enabled;
        self.save_settings(&settings)?;
        let mut ui = self.ui.lock();
        apply_settings_to_ui(&mut ui, &settings);
        ui.status = if enabled {
            "已开启听写时临时静音系统音频。".into()
        } else {
            "已关闭听写时临时静音系统音频。".into()
        };
        Ok(ui.clone())
    }

    /// Best-effort process-exit cleanup. Session stop paths call the same
    /// guard earlier, immediately after microphone capture ends.
    pub fn restore_output_audio(&self) {
        let guard = self
            .active
            .lock()
            .as_mut()
            .and_then(|active| active.output_mute.take());
        restore_output_mute(guard);
    }

    /// Persist the "onboarding finished" flag so future launches go straight
    /// to the main UI.
    pub fn complete_onboarding(&self) -> Result<UiState, String> {
        let mut settings = self.settings.lock();
        settings.onboarding_completed = true;
        self.save_settings(&settings)?;
        let mut ui = self.ui.lock();
        ui.onboarding_completed = true;
        ui.status = "设置完成，开始使用 JackVoice。".into();
        Ok(ui.clone())
    }

    /// Return the app to the permission walkthrough when a required system
    /// permission has been revoked after onboarding was previously completed.
    pub fn require_onboarding(&self, message: &str) -> Result<UiState, String> {
        let mut settings = self.settings.lock();
        if settings.onboarding_completed {
            settings.onboarding_completed = false;
            self.save_settings(&settings)?;
        }
        let mut ui = self.ui.lock();
        ui.onboarding_completed = false;
        ui.status = message.into();
        Ok(ui.clone())
    }

    pub async fn cancel(&self, app: AppHandle) -> Result<UiState, String> {
        let id = self.session_epoch.load(Ordering::SeqCst);
        self.stop_capture(&app, id, true, None);
        Ok(self.snapshot())
    }

    pub async fn retry_history_recognition(
        &self,
        app: AppHandle,
        record_id: String,
    ) -> Result<crate::history::HistoryData, String> {
        self.transcribe_history_record(&app, record_id.trim(), false)
            .await?;
        Ok(crate::history::load(&self.shared_data_dir))
    }

    fn cloud_retry_allowed(&self) -> bool {
        let s = self.settings.lock();
        s.recognition_mode.cloud(!s.volc_api_key.trim().is_empty())
    }
    pub async fn retry_pending_history_recognitions(
        &self,
        app: AppHandle,
    ) -> Result<crate::history::HistoryData, String> {
        if self.busy_with_a_take() {
            return Ok(crate::history::load(&self.shared_data_dir));
        }
        if !self.cloud_retry_allowed() {
            return Ok(crate::history::load(&self.shared_data_dir));
        }
        if self.retry_in_flight.swap(true, Ordering::AcqRel) {
            return Ok(crate::history::load(&self.shared_data_dir));
        }
        let result = async {
            let pending = crate::history::pending_auto_retry_records(&self.shared_data_dir);
            for record in pending {
                if self.busy_with_a_take() {
                    break;
                }
                if self.retrying_records.lock().contains(&record.id) {
                    continue;
                }
                match self.transcribe_history_record(&app, &record.id, true).await {
                    Ok(_) => {}
                    Err(error) => {
                        eprintln!("[history] 自动重试转写失败 {}：{error}", record.id);
                        if crate::history::is_auto_retryable_recognition_error(&error) {
                            break;
                        }
                    }
                }
            }
            crate::history::load(&self.shared_data_dir)
        }
        .await;
        self.retry_in_flight.store(false, Ordering::Release);
        Ok(result)
    }

    async fn transcribe_history_record<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        record_id: &str,
        automatic: bool,
    ) -> Result<crate::history::HistoryRecord, String> {
        if record_id.is_empty() {
            return Err("记录编号无效。".into());
        }
        if self.active.lock().is_some() {
            return Err("正在听写中，请先结束听写再重试转写。".into());
        }

        let record = crate::history::record_by_id(&self.shared_data_dir, record_id)?;
        if !crate::history::record_has_playable_audio(&record) {
            return Err("这条记录没有可重试的本地录音。".into());
        }
        if automatic && !crate::history::record_is_pending_auto_retry(&record) {
            return Ok(record);
        }
        if !automatic && !record_allows_manual_retry(&record) {
            return Err("这条记录没有可重新转写的本地录音。".into());
        }

        let _gate = self.retry_gate.lock().await;
        let settings = self.settings.lock().clone();
        if automatic && settings.recognition_mode == Mode::Local {
            return Ok(record);
        }
        if self.active.lock().is_some() {
            return Err("正在听写中，请先结束听写再重试转写。".into());
        }
        let record = crate::history::record_by_id(&self.shared_data_dir, record_id)?;
        if automatic && !crate::history::record_is_pending_auto_retry(&record) {
            return Ok(record);
        }
        if !automatic && !record_allows_manual_retry(&record) {
            return Err("这条记录没有可重新转写的本地录音。".into());
        }

        let protected = crate::history::local_record(&record);
        if protected && settings.recognition_mode == Mode::Cloud {
            return Err("这条录音仅限本地转写，请先切换识别方式".into());
        }
        // Protected recordings never consult the cloud, even under pressure.
        let plan = if protected {
            Plan {
                route: Route::Local,
                reason: None,
            }
        } else {
            self.recognition_plan(&settings)
        };
        let use_local = plan.route == Route::Local;
        if (use_local && !self.local_engine.ready())
            || (plan.route == Route::RecordOnly && settings.recognition_mode == Mode::Local)
        {
            return Err("请先下载离线模型".into());
        }
        if plan.route == Route::RecordOnly {
            return Err(if plan.reason == Some(AutoReason::Offline) {
                "网络不可用，联网后可重新转写".into()
            } else {
                "请配置豆包语音或下载离线模型".into()
            });
        }

        {
            let mut retrying = self.retrying_records.lock();
            if !retrying.insert(record.id.clone()) {
                return Err("这条记录正在重新转写。".into());
            }
        }

        let dictionary = crate::hotwords::load(&self.shared_data_dir);
        let mut recognition = record
            .recognition
            .clone()
            .unwrap_or_else(|| RecognitionContext {
                local_only: false,
                local_result: false,
                auto_reason: None,
                hotwords: crate::hotwords::recognition_words(&dictionary),
                semantic_punctuation_enabled: settings.semantic_punctuation_enabled,
                semantic_smoothing_enabled: settings.semantic_smoothing_enabled,
                max_sentence_silence_ms: settings.max_sentence_silence_ms,
                input_gain_db: settings.input_gain_db,
                input_device_id: String::new(),
            });
        recognition.local_result = use_local;
        recognition.local_only |= settings.recognition_mode == Mode::Local;
        if !protected {
            recognition.auto_reason = plan.reason;
        }
        // Mark the selected path before decoding, including a later local takeover.
        // An interrupted local retry must never rejoin the cloud queue.
        let mark_retrying = |context: &RecognitionContext| {
            crate::history::update_recognition(
                &self.shared_data_dir,
                record_id,
                RecognitionPatch {
                    text: None,
                    recognition: Some(context.clone()),
                    recognition_status: "retrying".into(),
                    recognition_error: record.recognition_error.clone(),
                },
            )
        };
        if let Err(error) = mark_retrying(&recognition) {
            self.retrying_records.lock().remove(&record.id);
            return Err(error);
        }
        let _ = app.emit("jackvoice://history", true);

        let pcm = match crate::history::read_pcm(&self.shared_data_dir, record_id) {
            Ok(pcm) => pcm,
            Err(error) => {
                self.finish_failed_retry(app, record_id, &record, error.clone());
                return Err(error);
            }
        };

        let punctuation = recognition.semantic_punctuation_enabled;
        let replacement_rules = crate::hotwords::user_replacement_rules(&self.shared_data_dir);
        let retry_local = || {
            let vocab = Vocabulary::new(
                &self.shared_data_dir,
                &dictionary,
                &replacement_rules,
                punctuation,
            );
            self.local_engine.retry(vocab, &pcm, !automatic)
        };
        let result = if use_local {
            retry_local().await
        } else {
            let config = VolcAsrConfig {
                api_key: settings.volc_api_key.clone(),
                resource_id: settings.volc_resource_id.clone(),
                boosting_table_id: settings.volc_boosting_table_id.clone(),
            };
            let cloud = crate::asr::transcribe_pcm(
                config,
                punctuation,
                recognition.semantic_smoothing_enabled,
                recognition.max_sentence_silence_ms,
                recognition.hotwords.clone(),
                &pcm,
                |_| {},
            )
            .await;
            self.router.cloud_outcome(cloud.is_ok());
            match cloud {
                Ok(text) => Ok(crate::hotwords::apply_replacements(
                    &text,
                    &replacement_rules,
                )),
                Err(_) if settings.recognition_mode == Mode::Auto && self.local_engine.ready() => {
                    recognition.take_over_locally(AutoReason::CloudInterrupted);
                    match mark_retrying(&recognition) {
                        Ok(_) => retry_local().await,
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(format_volc_connection_error(&error.to_string())),
            }
        };
        let outcome = match result {
            Ok(final_text) => {
                let recognition_status = if final_text.trim().is_empty() {
                    "noSpeech"
                } else {
                    "completed"
                };
                crate::history::update_recognition(
                    &self.shared_data_dir,
                    record_id,
                    RecognitionPatch {
                        text: Some(final_text),
                        recognition: Some(recognition),
                        recognition_status: recognition_status.into(),
                        recognition_error: String::new(),
                    },
                )
            }
            Err(error) => {
                let _ = crate::history::update_recognition(
                    &self.shared_data_dir,
                    record_id,
                    RecognitionPatch {
                        text: None,
                        recognition: None,
                        recognition_status: "failed".into(),
                        recognition_error: error.clone(),
                    },
                );
                Err(error)
            }
        };

        self.retrying_records.lock().remove(&record.id);
        let _ = app.emit("jackvoice://history", true);

        match outcome {
            Ok(updated) => {
                let mut ui = self.ui.lock();
                if !crate::history::local_record(&updated) {
                    ui.volc_credential_status = VolcCredentialStatus::Verified;
                }
                if ui.phase == "idle" && !updated.text.trim().is_empty() {
                    if ui.transcript.trim().is_empty() {
                        ui.transcript = updated.text.clone();
                    }
                    ui.status = "已根据本地录音完成转写。".into();
                }
                let _ = app.emit("jackvoice://state", ui.clone());
                Ok(updated)
            }
            Err(error) => Err(error),
        }
    }

    fn finish_failed_retry<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        record_id: &str,
        record: &crate::history::HistoryRecord,
        error: String,
    ) {
        let _ = crate::history::update_recognition(
            &self.shared_data_dir,
            record_id,
            RecognitionPatch {
                text: None,
                recognition: None,
                recognition_status: "failed".into(),
                recognition_error: error,
            },
        );
        self.retrying_records.lock().remove(&record.id);
        let _ = app.emit("jackvoice://history", true);
    }

    pub async fn toggle(&self, app: AppHandle) -> Result<UiState, String> {
        let active_id = self.active.lock().as_ref().map(|session| session.id);
        if let Some(id) = active_id {
            self.stop_capture(&app, id, false, None);
            Ok(self.snapshot())
        } else {
            if !self.snapshot().onboarding_completed {
                if let Err(error) = crate::main_window::show_main_window(&app) {
                    eprintln!("[main-window] 首次设置窗口显示失败：{error}");
                }
                return Err("请先完成必需权限设置，再开始使用 JackVoice。".into());
            }
            let permissions = crate::onboarding::current_status();
            if !permissions.required_permissions_granted() {
                let message = permissions.missing_permissions_message();
                let ui = self.require_onboarding(&message)?;
                let _ = app.emit("jackvoice://state", ui);
                if let Err(error) = crate::main_window::show_main_window(&app) {
                    eprintln!("[main-window] 权限恢复窗口显示失败：{error}");
                }
                return Err(message);
            }
            self.start(app).await
        }
    }

    async fn start(&self, app: AppHandle) -> Result<UiState, String> {
        let (stop_tx, mut stop_rx) = mpsc::channel::<SessionControl>(4);
        let (session_id, settings, plan) = {
            let mut active = self.active.lock();
            if active.is_some() {
                return Ok(self.snapshot());
            }
            self.monitor.lock().take();
            let settings = self.settings.lock().clone();
            // Freeze the route before capture. An increase in load while speaking
            // must never turn a take that started locally into a cloud upload.
            let plan = self.prepare_take(&settings);
            // 只有成功占用麦克风的请求才能更新轮次，重复按键不能让当前会话失效。
            let mut ui = self.ui.lock();
            let id = self.session_epoch.fetch_add(1, Ordering::SeqCst) + 1;
            self.pending_results.lock().start_next(id - 1, &mut ui);
            *active = Some(ActiveSession {
                id,
                stop_tx: stop_tx.clone(),
                capture: None,
                output_mute: None,
                started_at: None,
            });
            ui.session_pinned = false;
            ui.phase = "starting".into();
            ui.mic_testing = false;
            ui.active_input_device_id.clear();
            ui.active_input_device_name.clear();
            ui.opening_input_device_name.clear();
            ui.using_input_device_fallback = false;
            ui.input_activity = InputActivity::default();
            ui.input_signal = InputSignal::Quiet;
            ui.recognition_phase = plan.phase().into();
            ui.auto_reason = plan.reason;
            ui.status = "等待音频输入…".into();
            ui.transcript.clear();
            ui.last_delivery_message.clear();
            ui.audio_level = 0.0;
            ui.recording_started_at_ms = 0;
            ui.silence_stop_at_ms = 0;
            ui.auto_stop_reason.clear();
            let _ = app.emit("jackvoice://state", ui.clone());
            (id, settings, plan)
        };

        // The recorder exists before CoreAudio starts. Once the first PCM frame
        // arrives there is already a durable local destination for it.
        let record_id = uuid::Uuid::new_v4().to_string();
        let recorder = match AudioRecorder::create(&self.shared_data_dir, &record_id) {
            Ok(recorder) => recorder,
            Err(error) => return self.fail_start(&app, session_id, error),
        };

        let (audio_tx, audio_rx) = mpsc::channel::<Vec<u8>>(LOCAL_AUDIO_QUEUE_CAPACITY);
        let (audio_ready_tx, audio_ready_rx) = oneshot::channel::<Result<(), String>>();
        let (first_frame_tx, first_frame_rx) = oneshot::channel();
        let mut first_frame_tx = Some(first_frame_tx);
        let selected_device = input_device_preference(&settings);
        let dictation_gain_db = settings.input_gain_db;

        // Microphone fault notices become a transient toast on the capsule.
        let app_for_notice = app.clone();
        let on_notice = move |notice: audio::AudioNotice| {
            if let Some(state) = app_for_notice.try_state::<AppState>() {
                let active = state.active.lock();
                if active
                    .as_ref()
                    .is_none_or(|session| session.id != session_id)
                {
                    return;
                }
                let ui = state.apply_audio_notice(&notice, true);
                let _ = app_for_notice.emit("jackvoice://state", ui);
            }
        };

        let mut overflow_reported = false;
        let capture = AudioCapture::start_with_device(
            selected_device,
            MIC_START_TIMEOUT,
            dictation_gain_db,
            move |pcm| match audio_tx.try_send(pcm) {
                Ok(()) => {
                    if let Some(tx) = first_frame_tx.take() {
                        let _ = tx.send(());
                    }
                }
                Err(mpsc::error::TrySendError::Full(_)) if !overflow_reported => {
                    overflow_reported = true;
                    let _ = stop_tx.try_send(SessionControl::RecordingFailed(
                        "本地录音缓冲区已满，录音可能不完整，已停止本次听写。".into(),
                    ));
                }
                Err(_) => {}
            },
            on_notice,
            move |result| {
                let _ = audio_ready_tx.send(result);
            },
        );
        let capture = match capture {
            Ok(capture) => capture,
            Err(error) => return self.fail_start(&app, session_id, error.to_string()),
        };
        {
            let mut active = self.active.lock();
            let Some(session) = active.as_mut().filter(|session| session.id == session_id) else {
                return Ok(self.snapshot());
            };
            session.capture = Some(capture);
        }

        // 正常启动和短暂的音频恢复直接进录音态。较慢时提前显示可取消的胶囊。
        let (ready, shown) = {
            let wait = wait_for_microphone(
                audio_ready_rx,
                first_frame_rx,
                &mut stop_rx,
                MIC_START_TIMEOUT,
            );
            tokio::pin!(wait);
            let mut shown = false;
            let ready = tokio::select! {
                result = &mut wait => result,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {
                    if self.is_active(session_id) {
                        crate::overlay::show_overlay(&app);
                        shown = true;
                    }
                    wait.await
                }
            };
            (ready, shown)
        };
        match ready {
            Ok(false) => return Ok(self.snapshot()),
            Err(error) => return self.fail_start(&app, session_id, error),
            Ok(true) => {}
        }

        let (actual_input_device_id, busy) = {
            let mut active = self.active.lock();
            let Some(session) = active.as_mut().filter(|session| session.id == session_id) else {
                // 设备启动成功和停止可能同时到达。已结束的轮次不得复活。
                return Ok(self.snapshot());
            };
            session.started_at = Some(Instant::now());
            let mut ui = self.ui.lock();
            ui.phase = "recording".into();
            ui.recording_started_at_ms = unix_now_ms();
            ui.status = if ui.recognition_phase == "connecting" {
                format!("正在录音 · 正在连接{ASR_ENGINE_NAME}…")
            } else if ui.recognition_phase == "local" {
                "正在录音 · 本地识别".into()
            } else if plan.reason == Some(AutoReason::Offline) {
                "正在本地录音 · 网络不可用".into()
            } else {
                "正在本地录音 · 实时识别不可用".into()
            };
            let _ = app.emit("jackvoice://state", ui.clone());
            (
                ui.active_input_device_id.clone(),
                TakeGuard::new(&self.takes_in_flight),
            )
        };

        tokio::spawn(run_recording_session(
            app.clone(),
            RecordingSession {
                session_id,
                record_id,
                recorder,
                audio_rx,
                control_rx: stop_rx,
                settings: settings.clone(),
                plan,
                actual_input_device_id,
                _busy: busy,
            },
        ));

        let output_mute =
            if settings.mute_system_audio_during_dictation && self.is_active(session_id) {
                match OutputMuteGuard::engage(&self.shared_data_dir) {
                    Ok(guard) => Some(guard),
                    Err(error) => {
                        eprintln!("[output-mute] 本次听写未能静音系统音频：{error}");
                        let mut ui = self.ui.lock();
                        if self.session_epoch.load(Ordering::SeqCst) != session_id
                            || ui.phase != "recording"
                        {
                            return Ok(ui.clone());
                        }
                        ui.mic_notice = format!("系统音频未静音：{error}");
                        ui.mic_notice_seq = ui.mic_notice_seq.wrapping_add(1);
                        let _ = app.emit("jackvoice://state", ui.clone());
                        None
                    }
                }
            } else {
                None
            };

        if let Some(guard) = output_mute {
            let mut active = self.active.lock();
            if let Some(active) = active.as_mut().filter(|active| active.id == session_id) {
                active.output_mute = Some(guard);
            } else {
                drop(active);
                restore_output_mute(Some(guard));
            }
        }

        if !shown && self.is_active(session_id) {
            // Any relatively slow positioning/frontmost-app work happens only
            // after the microphone and recorder are already live.
            crate::overlay::show_overlay(&app);
        }

        Ok(self.snapshot())
    }

    fn is_active(&self, id: u64) -> bool {
        self.active
            .lock()
            .as_ref()
            .is_some_and(|session| session.id == id)
    }

    fn fail_start(&self, app: &AppHandle, id: u64, error: String) -> Result<UiState, String> {
        {
            let mut active = self.active.lock();
            if active.as_ref().is_none_or(|session| session.id != id) {
                return Ok(self.snapshot());
            }
            active.take();
            let mut ui = self.ui.lock();
            ui.session_pinned = false;
            ui.phase = "error".into();
            ui.recognition_phase = "idle".into();
            ui.status = error.clone();
            ui.audio_level = 0.0;
            let _ = app.emit("jackvoice://state", ui.clone());
        }
        if still_the_latest_session(app, id) {
            crate::overlay::show_overlay(app);
            schedule_error_overlay_hide(app, id);
        }
        Err(error)
    }

    /// 在同一次加锁内冻结本轮数据、通知录音任务、释放快捷键。
    /// 不等待设备线程退出、文件落盘或识别服务返回。
    fn stop_capture(&self, app: &AppHandle, id: u64, cancel: bool, auto: Option<AutoStop>) {
        let (released, epoch) = {
            let mut active = self.active.lock();
            if self.session_epoch.load(Ordering::SeqCst) != id {
                return;
            }
            let mut ui = self.ui.lock();
            let epoch = if active.is_none() && cancel {
                // 整理期间取消：历史继续保存，但本轮不能再粘贴或弹出结果。
                self.session_epoch.fetch_add(1, Ordering::SeqCst) + 1
            } else {
                id
            };
            let Some(released) = release_capture(&mut active, &mut ui, id, cancel, auto) else {
                return;
            };
            if released.hide {
                self.pending_results.lock().promote(&mut ui);
            }
            let _ = app.emit("jackvoice://level", 0.0_f32);
            let _ = app.emit("jackvoice://state", ui.clone());
            (released, epoch)
        };
        restore_output_mute(released.mute);
        if released.hide && still_the_latest_session(app, epoch) {
            sync_finished_overlay(app);
        }
    }
}

struct ReleasedCapture {
    mute: Option<OutputMuteGuard>,
    hide: bool,
}

/// 调用时同时持有 active 和 ui。重复停止或旧录音任务迟到时不改动当前轮次。
fn release_capture(
    active: &mut Option<ActiveSession>,
    ui: &mut UiState,
    id: u64,
    cancel: bool,
    auto: Option<AutoStop>,
) -> Option<ReleasedCapture> {
    if active.as_ref().is_some_and(|session| session.id != id) || (active.is_none() && !cancel) {
        return None;
    }
    let mut session = active.take();
    let started_at = session.as_ref().and_then(|s| s.started_at);
    let hide = cancel || started_at.is_none();
    if let Some(session) = session.as_mut() {
        let stopped = StoppedTake {
            live_transcript: ui.transcript.clone(),
            pinned: ui.session_pinned && !cancel,
            is_cancel: cancel,
            duration_ms: started_at
                .map(|start| start.elapsed().as_millis() as u64)
                .unwrap_or(0),
            auto_stop: auto,
        };
        // 控制队列只有一次溢出通知和一次停止，先入队再关设备，避免误报意外断流。
        let _ = session.stop_tx.try_send(SessionControl::Stop(stopped));
        drop(session.capture.take());
    }
    ui.session_pinned = false;
    ui.opening_input_device_name.clear();
    ui.phase = if hide { "idle" } else { "finalizing" }.into();
    ui.recognition_phase = ui.phase.clone();
    ui.status = if hide {
        "已取消本次听写。".into()
    } else {
        auto.map(AutoStop::finalizing_status)
            .unwrap_or_else(|| "正在整理文字…".into())
    };
    ui.recording_started_at_ms = 0;
    ui.silence_stop_at_ms = 0;
    ui.audio_level = 0.0;
    ui.needs_copy_prompt = false;
    Some(ReleasedCapture {
        mute: session.and_then(|s| s.output_mute),
        hide,
    })
}

/// 启动期间也消费停止信号。即使系统音频调用一直不返回，用户也可以立即重试。
async fn wait_for_microphone(
    ready: oneshot::Receiver<Result<(), String>>,
    first_frame: oneshot::Receiver<()>,
    controls: &mut mpsc::Receiver<SessionControl>,
    timeout: Duration,
) -> Result<bool, String> {
    tokio::select! {
        biased;
        control = controls.recv() => match control {
            Some(SessionControl::RecordingFailed(error)) => Err(error),
            Some(SessionControl::Stop(_)) | None => Ok(false),
        },
        result = async {
            ready.await.map_err(|_| "录音线程启动失败。".to_string())??;
            // 系统可能报告启动成功却没有任何数据。静音帧也是有效的输入。
            first_frame.await.map_err(|_| "麦克风没有返回音频。".to_string())?;
            Ok(true)
        } => result,
        _ = tokio::time::sleep(timeout) => Err("麦克风启动超时，请重试或切换麦克风。".into()),
    }
}

fn connect_failure_reason(error: &str) -> AutoReason {
    if error.contains("超时") {
        AutoReason::ConnectTimeout
    } else {
        AutoReason::ConnectFailed
    }
}

fn stream_stalled(cloud_first: bool, last_voice_ms: u64, last_response_ms: u64) -> bool {
    let limit = if cloud_first { 10_000 } else { 5_000 };
    last_voice_ms.saturating_sub(last_response_ms) > limit
}

async fn finish_short_connection(
    connecting: ConnectFuture,
    backlog: &mut VecDeque<Vec<u8>>,
    errors: mpsc::UnboundedSender<String>,
    grace: Duration,
) -> Result<mpsc::Sender<AsrCommand>, (AutoReason, String)> {
    let session = tokio::time::timeout(grace, connecting)
        .await
        .map_err(|_| (AutoReason::ConnectTimeout, "连接豆包语音超时".into()))?
        .map_err(|error| (connect_failure_reason(&error), error))?;
    start_asr_sender(session, backlog, errors).ok_or_else(|| {
        (
            AutoReason::StreamBacklog,
            "实时识别无法追赶连接前的录音".into(),
        )
    })
}

fn start_asr_sender(
    session: RealtimeSession,
    backlog: &mut VecDeque<Vec<u8>>,
    errors: mpsc::UnboundedSender<String>,
) -> Option<mpsc::Sender<AsrCommand>> {
    let (tx, rx) = mpsc::channel(ASR_AUDIO_QUEUE_CAPACITY);
    tokio::spawn(run_asr_sender(session, rx, errors));
    for pcm in backlog.drain(..) {
        tx.try_send(AsrCommand::Audio(pcm)).ok()?;
    }
    Some(tx)
}

async fn run_asr_sender(
    mut session: RealtimeSession,
    mut commands: mpsc::Receiver<AsrCommand>,
    error_tx: mpsc::UnboundedSender<String>,
) {
    loop {
        let command = tokio::select! {
            err=session.interrupted()=>{
                let _=error_tx.send(format_volc_connection_error(&err));
                return;
            }
            command=commands.recv()=>command,
        };
        let Some(command) = command else { break };
        match command {
            AsrCommand::Audio(pcm) => {
                if let Err(error) = session.send_audio(pcm).await {
                    let _ = error_tx.send(format_volc_connection_error(&error.to_string()));
                    session.cancel().await;
                    return;
                }
            }
            AsrCommand::Finish(mut result_tx) => {
                tokio::select! {
                    _=result_tx.closed()=>{},
                    result=session.finish()=>{let _=result_tx.send(result.map_err(|e|format_volc_connection_error(&e.to_string())));}
                }
                return;
            }
        }
    }
    session.cancel().await;
}

fn persist_local_pcm(
    app: &AppHandle,
    session_id: u64,
    recorder: &mut AudioRecorder,
    pcm: &[u8],
    last_level_emit: &mut Instant,
) -> Result<f32, String> {
    // Local persistence always happens before the chunk is offered to ASR.
    recorder.write_pcm(pcm)?;
    let level = audio::pcm16_level(pcm);
    if let Some(state) = app.try_state::<AppState>() {
        let active = state.active.lock();
        let is_current = active
            .as_ref()
            .is_some_and(|session| session.id == session_id);
        if is_current {
            let mut ui = state.ui.lock();
            ui.audio_level = level;
            ui.input_activity.frame(level, Instant::now());
            ui.input_signal = ui.input_activity.signal(Instant::now());
            if last_level_emit.elapsed() >= Duration::from_millis(50) {
                *last_level_emit = Instant::now();
                let _ = app.emit("jackvoice://level", level);
                let _ = app.emit("jackvoice://state", ui.clone());
            }
        }
    }
    Ok(level)
}

/// 进入或退出「长时间无语音」提醒。只在这一轮仍是用户眼前那一轮时改界面。
fn set_silence_warning(app: &AppHandle, session_id: u64, stop_at_ms: u64) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let active = state.active.lock();
    let is_current = active
        .as_ref()
        .is_some_and(|session| session.id == session_id);
    if !is_current {
        return;
    }
    let mut ui = state.ui.lock();
    if ui.silence_stop_at_ms != stop_at_ms {
        ui.silence_stop_at_ms = stop_at_ms;
        let _ = app.emit("jackvoice://state", ui.clone());
    }
}

fn mark_recognition_unavailable(app: &AppHandle, session_id: u64, message: &str) {
    if let Some(state) = app.try_state::<AppState>() {
        state.router.cloud_outcome(false);
        let active = state.active.lock();
        let is_current = active
            .as_ref()
            .is_some_and(|session| session.id == session_id);
        if !is_current {
            return;
        }
        let mut ui = state.ui.lock();
        ui.recognition_phase = "error".into();
        if ui.has_volc_api_key {
            ui.volc_credential_status = VolcCredentialStatus::Failed;
        }
        ui.status = format!("正在本地录音 · 实时识别不可用：{message}");
        let _ = app.emit("jackvoice://state", ui.clone());
    }
}

async fn run_recording_session(app: AppHandle, session: RecordingSession) {
    let RecordingSession {
        session_id,
        record_id,
        mut recorder,
        mut audio_rx,
        mut control_rx,
        settings,
        plan,
        actual_input_device_id,
        _busy,
    } = session;
    let punctuation = settings.semantic_punctuation_enabled;
    let smoothing = settings.semantic_smoothing_enabled;
    let silence = settings.max_sentence_silence_ms;
    let dictionary = app
        .try_state::<AppState>()
        .map(|state| crate::hotwords::load(&state.shared_data_dir))
        .unwrap_or_default();
    let hotwords = crate::hotwords::recognition_words(&dictionary);
    let replacement_rules = app
        .try_state::<AppState>()
        .map(|state| crate::hotwords::user_replacement_rules(&state.shared_data_dir))
        .unwrap_or_default();
    let local = app.try_state::<AppState>().and_then(|state| {
        let engine = state.local_engine.clone();
        if plan.route == Route::RecordOnly || !settings.recognition_mode.local(engine.ready()) {
            return None;
        }
        let file = recorder.open_reader().ok()?;
        let data = state.shared_data_dir.clone();
        let local_rules = replacement_rules.clone();
        let words = move || Vocabulary::new(&data, &dictionary, &local_rules, punctuation);
        let view = app.clone();
        Some(LocalTake::new(engine, file, words, move |text| {
            if let Some(state) = view.try_state::<AppState>() {
                let active = state.active.lock();
                if active.as_ref().is_some_and(|s| s.id == session_id) {
                    let mut ui = state.ui.lock();
                    if ui.recognition_phase == "local" && ui.transcript != text {
                        ui.transcript = text;
                        let _ = view.emit("jackvoice://state", ui.clone());
                    }
                }
            }
        }))
    });
    let use_cloud = plan.route == Route::Cloud;
    let cloud_first = settings.recognition_mode == Mode::Auto
        && settings.auto_preference == AutoPreference::Cloud;
    let mut interruption = AutoReason::CloudInterrupted;
    let mut recognition_context = RecognitionContext {
        local_only: settings.recognition_mode == Mode::Local,
        // Mark a local start before any error, cancellation or retry can occur.
        local_result: plan.route == Route::Local,
        auto_reason: plan.reason,
        hotwords: hotwords.clone(),
        semantic_punctuation_enabled: punctuation,
        semantic_smoothing_enabled: smoothing,
        max_sentence_silence_ms: silence,
        input_gain_db: settings.input_gain_db,
        input_device_id: actual_input_device_id,
    };

    // 「最后一次听到说话」距本轮开始的毫秒数。实时识别连上时以「识别出的
    // 文字有没有变多」为准——风扇、空调、背景音乐会让音量一直不为零，靠音量
    // 判断静音会被骗；识别没连上时才退回看音量。
    let recording_started = Instant::now();
    let last_speech_ms = Arc::new(AtomicU64::new(0));
    let last_server_ms = Arc::new(AtomicU64::new(0));
    let mut recognition_error = match plan.route {
        Route::Cloud => None,
        Route::Local if local.is_some() => None,
        _ if plan.route == Route::Local || settings.recognition_mode == Mode::Local => {
            Some("离线模型不可用".to_owned())
        }
        Route::RecordOnly if plan.reason == Some(AutoReason::Offline) => {
            Some("网络不可用，录音已保留".to_owned())
        }
        _ => Some("尚未配置豆包语音 API Key".to_owned()),
    };
    let mut connect_future: Option<ConnectFuture> = if use_cloud {
        let config = VolcAsrConfig {
            api_key: settings.volc_api_key.clone(),
            resource_id: settings.volc_resource_id.clone(),
            boosting_table_id: settings.volc_boosting_table_id.clone(),
        };
        let connect_hotwords = hotwords.clone();
        let app_for_updates = app.clone();
        let replacement_rules_for_updates = replacement_rules.clone();
        let last_speech_for_updates = last_speech_ms.clone();
        let server_activity = last_server_ms.clone();
        let connect_timeout = if local.is_some() && cloud_first {
            Duration::from_secs(5)
        } else if local.is_some() {
            Duration::from_secs(3)
        } else {
            ASR_CONNECT_TIMEOUT
        };
        Some(Box::pin(async move {
            tokio::time::timeout(
                connect_timeout,
                RealtimeSession::connect(
                    config,
                    punctuation,
                    smoothing,
                    silence,
                    connect_hotwords,
                    move |update: TranscriptUpdate| {
                        server_activity.store(
                            recording_started.elapsed().as_millis() as u64,
                            Ordering::Relaxed,
                        );
                        if let Some(state) = app_for_updates.try_state::<AppState>() {
                            let active = state.active.lock();
                            if active
                                .as_ref()
                                .is_none_or(|session| session.id != session_id)
                            {
                                return;
                            }
                            let mut ui = state.ui.lock();
                            if ui.recognition_phase != "streaming" {
                                return;
                            }
                            let text = crate::hotwords::apply_replacements(
                                &update.text,
                                &replacement_rules_for_updates,
                            );
                            if text != ui.transcript {
                                last_speech_for_updates.store(
                                    recording_started.elapsed().as_millis() as u64,
                                    Ordering::Relaxed,
                                );
                            }
                            ui.transcript = text;
                            ui.status = if update.is_final_sentence {
                                "正在录音 · 已生成句子".into()
                            } else {
                                "正在录音 · 实时转写中".into()
                            };
                            let _ = app_for_updates.emit("jackvoice://state", ui.clone());
                        }
                    },
                ),
            )
            .await
            .map_err(|_| "连接豆包语音超时".to_string())?
            .map_err(|error| format_volc_connection_error(&error.to_string()))
        }))
    } else {
        None
    };

    let mut connect_backlog = VecDeque::<Vec<u8>>::new();
    let mut connect_backlog_bytes = 0usize;
    let mut asr_tx: Option<mpsc::Sender<AsrCommand>> = None;
    let (asr_error_tx, mut asr_error_rx) = mpsc::unbounded_channel::<String>();
    let mut asr_error_tx = Some(asr_error_tx);
    let mut local_error: Option<String> = None;
    let mut last_level_emit = Instant::now() - Duration::from_millis(100);
    let mut stopped = None;
    let mut auto_stop = None;
    let duration_limit = tokio::time::sleep(MAX_DICTATION_DURATION);
    tokio::pin!(duration_limit);
    let mut silence_tick = tokio::time::interval(Duration::from_secs(1));
    silence_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut silence_warning_shown = false;
    let mut listening_local = false;
    let mut recent_voice_ms = 0;

    loop {
        if !listening_local && (!use_cloud || recognition_error.is_some()) {
            if let Some(local) = local.as_ref() {
                if use_cloud {
                    recognition_context.take_over_locally(interruption);
                    if let Some(state) = app.try_state::<AppState>() {
                        state.router.cloud_outcome(false);
                    }
                }
                local.listen();
                listening_local = true;
                if let Some(state) = app.try_state::<AppState>() {
                    let active = state.active.lock();
                    if active.as_ref().is_some_and(|s| s.id == session_id) {
                        let mut ui = state.ui.lock();
                        ui.recognition_phase = "local".into();
                        ui.auto_reason = recognition_context.auto_reason;
                        ui.status = "正在录音 · 本地识别".into();
                        let _ = app.emit("jackvoice://state", ui.clone());
                    }
                }
            }
        }
        tokio::select! {
            _ = &mut duration_limit => {
                auto_stop = Some(AutoStop::DurationLimit);
                if connect_future.is_some() && recognition_error.is_none() {
                    recognition_error = Some("达到时长上限前实时识别尚未连接完成".into());
                }
                drop(connect_future.take());
                break;
            }
            _ = silence_tick.tick() => {
                if local.is_some() && asr_tx.is_some()
                    && stream_stalled(cloud_first, recent_voice_ms, last_server_ms.load(Ordering::Relaxed))
                {
                    interruption = AutoReason::StreamStalled;
                    recognition_error = Some("实时识别响应中断".into());
                    asr_tx = None;
                    last_speech_ms.store(recent_voice_ms, Ordering::Relaxed);
                }
                // 即使设备不再发送 PCM，也要更新断流提示，不能永久停在「有声」。
                if let Some(state) = app.try_state::<AppState>() {
                    let mut ui = state.ui.lock();
                    if state.session_epoch.load(Ordering::SeqCst) == session_id
                        && ui.phase == "recording"
                    {
                        let signal = ui.input_activity.signal(Instant::now());
                        if signal != ui.input_signal {
                            ui.input_signal = signal;
                            let _ = app.emit("jackvoice://state", ui.clone());
                        }
                    }
                }
                let silent_for = recording_started
                    .elapsed()
                    .saturating_sub(Duration::from_millis(last_speech_ms.load(Ordering::Relaxed)));
                match check_silence(silent_for) {
                    SilenceCheck::Stop => {
                        auto_stop = Some(AutoStop::Silence);
                        if connect_future.is_some() && recognition_error.is_none() {
                            recognition_error = Some("自动结束前实时识别尚未连接完成".into());
                        }
                        drop(connect_future.take());
                        break;
                    }
                    SilenceCheck::Warn { stop_in } => {
                        // 只在刚进入提醒时定一次截止时刻，之后每秒重算会让倒计时抖动。
                        if !silence_warning_shown {
                            silence_warning_shown = true;
                            set_silence_warning(
                                &app,
                                session_id,
                                unix_now_ms() + stop_in.as_millis() as u64,
                            );
                        }
                    }
                    SilenceCheck::Fine => {
                        if silence_warning_shown {
                            silence_warning_shown = false;
                            set_silence_warning(&app, session_id, 0);
                        }
                    }
                }
            }
            control = control_rx.recv() => {
                match control {
                    Some(SessionControl::Stop(take)) => stopped = Some(take),
                    None => {}
                    Some(SessionControl::RecordingFailed(error)) => local_error = Some(error),
                }
                break;
            }
            maybe_pcm = audio_rx.recv() => {
                let Some(pcm) = maybe_pcm else {
                    if app.try_state::<AppState>().is_some_and(|state| state.is_active(session_id)) {
                        local_error = Some("麦克风录音线程意外结束".into());
                    }
                    break;
                };
                match persist_local_pcm(
                    &app,
                    session_id,
                    &mut recorder,
                    &pcm,
                    &mut last_level_emit,
                ) {
                    Ok(level) => {
                        if level >= SPEECH_LEVEL_THRESHOLD {
                            let now = recording_started.elapsed().as_millis() as u64;
                            // A deliberate pause must not look like a stalled socket.
                            if now.saturating_sub(recent_voice_ms) > 1500 {
                                last_server_ms.store(now, Ordering::Relaxed);
                            }
                            recent_voice_ms = now;
                            if asr_tx.is_none() {
                                last_speech_ms.store(recent_voice_ms, Ordering::Relaxed);
                            }
                        }
                    }
                    Err(error) => {
                        local_error = Some(error);
                        drop(connect_future.take());
                        break;
                    }
                }

                if let Some(tx) = asr_tx.as_ref() {
                    if tx.try_send(AsrCommand::Audio(pcm)).is_err() {
                        interruption = AutoReason::StreamBacklog;
                        let error = "实时识别发送缓冲区已满".to_string();
                        recognition_error = Some(error.clone());
                        asr_tx = None;
                        if local.is_none() { mark_recognition_unavailable(&app, session_id, &error); }
                    }
                } else if connect_future.is_some() {
                    connect_backlog_bytes = connect_backlog_bytes.saturating_add(pcm.len());
                    if connect_backlog_bytes > MAX_CONNECT_BACKLOG_BYTES {
                        interruption = AutoReason::StreamBacklog;
                        let error = "实时识别连接过慢，已停止本次实时预览".to_string();
                        recognition_error = Some(error.clone());
                        connect_future = None;
                        connect_backlog.clear();
                        connect_backlog_bytes = 0;
                        if local.is_none() { mark_recognition_unavailable(&app, session_id, &error); }
                    } else {
                        connect_backlog.push_back(pcm);
                    }
                }
            }
            connect_result = async {
                connect_future.as_mut().expect("guarded connect future").as_mut().await
            }, if connect_future.is_some() => {
                connect_future = None;
                match connect_result {
                    Ok(session) => {
                        connect_backlog_bytes = 0;
                        if let Some(tx) = start_asr_sender(session, &mut connect_backlog, asr_error_tx.take().expect("pending connection")) {
                            asr_tx = Some(tx);
                            last_server_ms.store(recording_started.elapsed().as_millis() as u64, Ordering::Relaxed);
                            if let Some(state) = app.try_state::<AppState>() {
                                let active = state.active.lock();
                                if active.as_ref().is_some_and(|session| session.id == session_id) {
                                    let mut ui = state.ui.lock();
                                    ui.recognition_phase = "streaming".into();
                                    ui.volc_credential_status = VolcCredentialStatus::Verified;
                                    ui.status = "正在录音 · 实时识别已连接".into();
                                    let _ = app.emit("jackvoice://state", ui.clone());
                                }
                            }
                        } else {
                            interruption = AutoReason::StreamBacklog;
                            let error = "实时识别无法追赶连接前的录音".to_string();
                            if local.is_none() { mark_recognition_unavailable(&app, session_id, &error); }
                            recognition_error = Some(error);
                        }
                    }
                    Err(error) => {
                        interruption = connect_failure_reason(&error);
                        recognition_error = Some(error.clone());
                        connect_backlog.clear();
                        connect_backlog_bytes = 0;
                        if local.is_none() { mark_recognition_unavailable(&app, session_id, &error); }
                    }
                }
            }
            maybe_error = asr_error_rx.recv(), if asr_tx.is_some() => {
                let error = maybe_error.unwrap_or_else(||"实时识别进程提前结束".to_owned());
                if local.is_none() {
                    mark_recognition_unavailable(&app, session_id, &error);
                }
                recognition_error = Some(error);
                asr_tx = None;
            }
        }
    }

    // 自动停止、断流和写盘失败也走同一个交接点。如果手动停止刚好抢先，
    // 控制队列里已有它冻结的快照，不得再读下一轮的 UI。
    if stopped.is_none() {
        if let Some(state) = app.try_state::<AppState>() {
            state.stop_capture(&app, session_id, false, auto_stop);
        }
        while let Ok(control) = control_rx.try_recv() {
            match control {
                SessionControl::Stop(take) => stopped = Some(take),
                SessionControl::RecordingFailed(error) => local_error = Some(error),
            }
        }
    }
    let StoppedTake {
        live_transcript,
        pinned,
        is_cancel,
        duration_ms,
        auto_stop,
    } = stopped.unwrap_or_else(|| StoppedTake {
        live_transcript: String::new(),
        pinned: false,
        is_cancel: true,
        duration_ms: recording_started.elapsed().as_millis() as u64,
        auto_stop: None,
    });
    let target = if !is_cancel && still_the_latest_session(&app, session_id) {
        delivery::freeze_delivery_target(
            crate::overlay::current_input_target(&app),
            crate::overlay::remembered_frontmost_app(),
        )
    } else {
        None
    };

    // 正常等设备送完尾帧。驱动迟迟不退出时关闭接收端，仍把已排队的音频全部写完。
    let deadline = tokio::time::Instant::now() + MIC_DRAIN_TIMEOUT;
    while let Some(pcm) = next_tail_frame(&mut audio_rx, deadline).await {
        if let Err(error) =
            persist_local_pcm(&app, session_id, &mut recorder, &pcm, &mut last_level_emit)
        {
            local_error.get_or_insert(error);
            break;
        }
        if let Some(tx) = asr_tx.as_ref() {
            if tx.try_send(AsrCommand::Audio(pcm)).is_err() {
                interruption = AutoReason::StreamBacklog;
                let error = "实时识别发送缓冲区已满".to_string();
                recognition_error = Some(error);
                asr_tx = None;
            }
        } else if cloud_first && connect_future.is_some() {
            connect_backlog.push_back(pcm);
        }
    }

    if is_cancel {
        drop(asr_tx.take());
        recognition_error = Some("用户已取消文字识别".into());
    }

    // 本地 WAV 先落地：写完这一轮的录音就已经安全了，后面的文字整理
    // 一律在后台做，不再占着快捷键的通道。
    let saved_audio = match recorder.finish() {
        Ok(audio) => Some(audio),
        Err(error) => {
            local_error.get_or_insert(error);
            None
        }
    };

    let duration_ms = saved_audio
        .as_ref()
        .map(|audio| audio.duration_ms)
        .unwrap_or(duration_ms);

    // Short takes often stop during the handshake. Keep the original connection
    // alive briefly after closing the recorder and send the entire buffered take.
    if let Some(connecting) = connect_future {
        if !is_cancel && local_error.is_none() && recognition_error.is_none() {
            if cloud_first {
                match finish_short_connection(
                    connecting,
                    &mut connect_backlog,
                    asr_error_tx.take().expect("pending connection"),
                    Duration::from_millis(1500),
                )
                .await
                {
                    Ok(tx) => asr_tx = Some(tx),
                    Err((reason, error)) => {
                        interruption = reason;
                        recognition_error = Some(error);
                    }
                }
            } else {
                recognition_error = Some("录音结束前实时识别尚未连接完成".into());
            }
        }
    }

    // 此任务已不占用快捷键，继续持有 _busy 直到本轮历史和投递都处理完。
    finalize_and_report(
        &app,
        FinalizeJob {
            session_id,
            record_id,
            duration_ms,
            live_transcript,
            pinned,
            saved_audio,
            local,
            recognition_context,
            interruption,
            cloud_first,
            replacement_rules,
            target,
            local_error,
            recognition_error,
            auto_stop,
            is_cancel,
            asr_tx,
        },
    )
    .await;
}

async fn next_tail_frame(
    audio: &mut mpsc::Receiver<Vec<u8>>,
    deadline: tokio::time::Instant,
) -> Option<Vec<u8>> {
    if !audio.is_closed() {
        if tokio::time::Instant::now() < deadline {
            if let Ok(frame) = tokio::time::timeout_at(deadline, audio.recv()).await {
                return frame;
            }
        }
        audio.close();
    }
    audio.recv().await
}

/// 一场听写里「录音结束之后」的全部素材：把收尾从录音任务里整个摘出来，
/// 让它能在后台独立跑完。
struct FinalizeJob {
    session_id: u64,
    record_id: String,
    duration_ms: u64,
    /// 停表那一刻的实时转写快照。必须在放行下一轮之前抄好：新一轮的
    /// start() 会清空并重写 ui.transcript，晚一步读到就是别的这一轮的话。
    live_transcript: String,
    /// 停表那一刻的置顶状态。同样必须在放行下一轮之前取走。
    pinned: bool,
    saved_audio: Option<crate::history::AudioArtifact>,
    local: Option<LocalTake>,
    recognition_context: RecognitionContext,
    interruption: AutoReason,
    cloud_first: bool,
    replacement_rules: Vec<(String, String)>,
    /// 文字要落到哪里。必须在停表那一刻定格：收尾拖得久时用户很可能已经
    /// 换了应用，到投递时再读当前前台就会粘进错误的窗口。
    target: Option<crate::overlay::FrontmostApp>,
    local_error: Option<String>,
    recognition_error: Option<String>,
    /// 到点自动停下的原因；用户亲手结束时为 `None`。
    auto_stop: Option<AutoStop>,
    is_cancel: bool,
    asr_tx: Option<mpsc::Sender<AsrCommand>>,
}

/// 发送队列可能先于识别服务阻塞。把入队和等待最终结果纳入同一时限。
async fn finish_asr(tx: mpsc::Sender<AsrCommand>, timeout: Duration) -> Result<String, String> {
    tokio::time::timeout(timeout, async {
        let (result_tx, result_rx) = oneshot::channel();
        tx.send(AsrCommand::Finish(result_tx))
            .await
            .map_err(|_| "实时识别会话已经关闭".to_string())?;
        result_rx
            .await
            .map_err(|_| "实时识别收尾任务意外结束".to_string())?
    })
    .await
    .map_err(|_| "实时识别收尾超时".to_string())?
}

fn would_drop_preview(preview: &str, result: &str) -> bool {
    !preview.trim().is_empty() && result.trim().is_empty()
}

/// 一轮听写的完整收尾：等 ASR 最终结果 → 写历史 → 投递 → 报界面。
///
/// 全程不碰 `active`，也不假定自己还是当前会话：录音已经结束，用户随时
/// 可能又按了一次 Option+Space。界面归属由 `session_epoch` 判定。
async fn finalize_and_report(app: &AppHandle, job: FinalizeJob) {
    let session_id = job.session_id;
    let is_cancel = job.is_cancel;
    let auto_stop = job.auto_stop;

    let FinalizeJob {
        record_id,
        duration_ms,
        live_transcript,
        pinned,
        saved_audio,
        local,
        mut recognition_context,
        mut interruption,
        cloud_first,
        replacement_rules,
        target,
        mut local_error,
        mut recognition_error,
        asr_tx,
        ..
    } = job;

    // 识别超时时保留停表时已有的实时文字，历史记录仍可用本地录音重试。
    let mut final_text = live_transcript;
    if local_error.is_none() && !is_cancel {
        if let Some(tx) = asr_tx {
            // The transport can legitimately wait up to 6s for the final frame.
            let timeout = if local.is_some() && cloud_first {
                Duration::from_millis(6500)
            } else if local.is_some() {
                Duration::from_millis(2800)
            } else {
                ASR_FINISH_TIMEOUT
            };
            let mut finished = finish_asr(tx, timeout).await;
            if finished
                .as_ref()
                .is_ok_and(|t| would_drop_preview(&final_text, t))
            {
                interruption = AutoReason::EmptyCloudResult;
                finished = Err("云端未返回有效终稿".into());
            } else if let Err(error) = &finished {
                interruption = if error.contains("超时") {
                    AutoReason::FinishTimeout
                } else {
                    AutoReason::FinishFailed
                };
            }
            if let Some(state) = app.try_state::<AppState>() {
                state.router.cloud_outcome(finished.is_ok());
            }
            match finished {
                Ok(text) => {
                    final_text = crate::hotwords::apply_replacements(&text, &replacement_rules);
                    recognition_error = None;
                }
                Err(error) => recognition_error = Some(error),
            }
        }
        if let Some(local) = local {
            if recognition_context.local_result || recognition_error.is_some() {
                if !recognition_context.local_result {
                    recognition_context.take_over_locally(interruption);
                    publish_finalizing(app, session_id, "localFallback", Some(interruption), None);
                }
                // Never concatenate the cloud preview with the complete local decode.
                // Each route returns here, before the single history/memo/paste gate.
                match local.finish().await {
                    Ok(text) if would_drop_preview(&final_text, &text) => {
                        recognition_error = Some("本地未生成终稿，已保留预览".into());
                    }
                    Ok(text) => {
                        final_text = text;
                        recognition_error = None;
                    }
                    Err(error) => {
                        recognition_error = Some(error);
                    }
                }
            }
        }
    }

    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let local_route = recognition_context.local_only || recognition_context.local_result;
    let history_result = crate::history::append(
        &state.shared_data_dir,
        HistoryAppend {
            id: record_id.clone(),
            text: &final_text,
            duration_ms,
            audio: saved_audio,
            recognition: Some(recognition_context),
            recording_error: local_error.clone(),
            recognition_error: recognition_error.clone(),
        },
    );
    if let Err(error) = history_result {
        eprintln!("[history] 保存听写记录失败：{error}");
        local_error.get_or_insert(format!("录音文件已保存，但写入历史记录失败：{error}"));
    } else {
        let _ = app.emit("jackvoice://history", true);
        if !local_route
            && recognition_error
                .as_ref()
                .is_some_and(|error| crate::history::is_auto_retryable_recognition_error(error))
        {
            schedule_pending_recognition_retries(app);
        }
    }

    let mut delivery_result = None;
    let mut saved_to_memo = false;
    let has_text = !final_text.trim().is_empty();
    let can_deliver =
        !is_cancel && has_text && local_error.is_none() && recognition_error.is_none();

    if can_deliver {
        // Pin means this take is a todo memo: file it and dismiss the capsule.
        // It must not paste into a focused field.
        if route_finished_transcript(pinned) == FinishedTranscriptRoute::MemoOnly {
            match crate::memos::add_memo(app, &final_text, crate::memos::SOURCE_VOICE) {
                Ok(_) => saved_to_memo = true,
                Err(error) => eprintln!("[memos] 自动加入待办失败，改走粘贴: {error}"),
            }
        }
    }

    if can_deliver && !saved_to_memo {
        // Only the current take can post Cmd+V. A later take may have started
        // while we were waiting for the previous clipboard transaction.
        let _gate = state.finish_gate.lock().await;
        if matches!(delivery_turn(&state, session_id), DeliveryTurn::Go)
            && auto_stop.is_none()
            && still_the_latest_session(app, session_id)
        {
            let current = crate::overlay::current_input_target(app);
            let selected = target.as_ref().map(|a| a.pid);
            let now = current.as_ref().map(|a| a.pid);
            // A new foreground application after stop must never receive a
            // delayed paste. Missing focus on a local decode is also unsafe.
            if same_input_app(selected, now) || (!local_route && now.is_none()) {
                delivery_result =
                    deliver_finalized_text(app, session_id, &final_text, target.as_ref()).await;
            }
        }
        mark_delivered(&state, session_id);
    } else if saved_to_memo {
        mark_delivered(&state, session_id);
    }

    let delivery_status = if is_cancel || !has_text {
        None
    } else if saved_to_memo {
        Some(DeliveryStatus::Memo)
    } else if !can_deliver {
        Some(DeliveryStatus::Preview)
    } else if let Some(result) = &delivery_result {
        Some(result.status)
    } else if still_the_latest_session(app, session_id) {
        Some(DeliveryStatus::Manual)
    } else {
        Some(DeliveryStatus::Interrupted)
    };

    report_finalize(
        app,
        FinalizeReport {
            session_id,
            record_id: record_id.clone(),
            delivery_status,
            final_text,
            local_error,
            recognition_error,
            delivery_result,
            saved_to_memo,
            is_cancel,
            auto_stop,
        },
    );
    if let Some(status) = delivery_status {
        state.record_delivery(app, &record_id, status);
    }
}

fn publish_finalizing(
    app: &AppHandle,
    id: u64,
    phase: &str,
    reason: Option<AutoReason>,
    text: Option<&str>,
) {
    let state = app.state::<AppState>();
    let mut ui = state.ui.lock();
    if state.session_epoch.load(Ordering::SeqCst) != id || ui.phase != "finalizing" {
        return;
    }
    ui.recognition_phase = phase.into();
    if let Some(reason) = reason {
        ui.auto_reason = Some(reason);
    }
    if let Some(text) = text {
        ui.transcript = text.into();
    }
    let _ = app.emit("jackvoice://state", ui.clone());
}

fn same_input_app(target: Option<i32>, now: Option<i32>) -> bool {
    target.is_some() && target == now
}

/// 实际把文字送进目标应用。调用方已经确认过「轮到这一轮了」。
///
/// 返回 `None` 表示中途让给了新一轮：投递要花上一两秒，这期间用户完全可能
/// 已经按下 Option+Space 开始说话。上一条留作手动恢复，不再自动发送。
async fn deliver_finalized_text(
    app: &AppHandle,
    session_id: u64,
    text: &str,
    target: Option<&crate::overlay::FrontmostApp>,
) -> Option<DeliveryResult> {
    if !still_the_latest_session(app, session_id) {
        return None;
    }
    let current_target = crate::overlay::current_input_target(app);
    if !still_the_latest_session(app, session_id) {
        return None;
    }
    let reactivate_target = delivery::needs_reactivation(target, current_target.as_ref());
    crate::overlay::set_remembered_frontmost_app(target.cloned());
    // Keep the capsule visible until the paste has been verified. In particular,
    // do not hide a new take that starts while waiting for the shortcut release.
    publish_finalizing(app, session_id, "inserting", None, Some(text));
    // 目标本来就是前台时不要再激活：NSRunningApplication 的激活会重新
    // 排列该应用的窗口，多窗口应用里带光标的窗口会被顶掉。
    if reactivate_target {
        if let Some(target_app) = target {
            crate::overlay::bring_target_forward(app, target_app);
        }
    }
    // Keep a short delay so physical Option/Space keys have time to be
    // released; deliver_text waits for modifiers as well.
    tokio::time::sleep(Duration::from_millis(120)).await;
    // 激活目标、等修饰键都要时间；真正按键之前再确认一次，
    // 别把上一轮的话打进新一轮正在录的那句话里。
    if !still_the_latest_session(app, session_id) {
        return None;
    }
    let probe_target = target.cloned();
    let probe = tokio::task::spawn_blocking(move || {
        delivery::probe_insertion_target(probe_target.as_ref())
    })
    .await
    .unwrap_or(delivery::InsertionProbe::Unknown);
    if !still_the_latest_session(app, session_id) {
        return None;
    }
    let app_for_check = app.clone();
    Some(
        delivery::deliver_text_if_current(app, text, probe, target, move || {
            still_the_latest_session(&app_for_check, session_id)
        })
        .await,
    )
}

/// 这一轮还是不是最后开的那一轮？
fn still_the_latest_session(app: &AppHandle, session_id: u64) -> bool {
    match app.try_state::<AppState>() {
        Some(state) => state.session_epoch.load(Ordering::SeqCst) == session_id,
        None => false,
    }
}

/// 一轮收尾投递文字之前要拿到的结果。
enum DeliveryTurn {
    /// 轮到了，可以往外粘贴。
    Go,
    /// 用户已经在说下一轮，这次不插队：文字留给胶囊上的结果卡片。
    Held,
    /// 更新的轮次已经投递过，旧结果只能手动恢复。
    Superseded,
}

/// 轮到这一轮投递了吗？调用方必须已经持有 `finish_gate`。
///
/// 收尾是并发的：两轮同时往一个光标里粘贴必然互相踩，而它们又是不同时间
/// 说的话，落地顺序必须是说话的先后顺序。
fn delivery_turn(state: &AppState, session_id: u64) -> DeliveryTurn {
    decide_delivery_turn(
        state.last_delivered_session.load(Ordering::Acquire),
        state.active.lock().is_some(),
        session_id,
    )
}

/// `delivery_turn` 的判定本体，抽出来便于单独验证。
///
/// - 更新的轮次已经落地：禁止自动插入上一条，避免打乱文字顺序。
/// - 用户正在说下一轮：这次不抢他的光标，文字停在结果卡片上等他点。
fn decide_delivery_turn(
    last_delivered: u64,
    dictation_running: bool,
    session_id: u64,
) -> DeliveryTurn {
    if last_delivered > session_id {
        return DeliveryTurn::Superseded;
    }
    if dictation_running {
        return DeliveryTurn::Held;
    }
    DeliveryTurn::Go
}

/// 这一轮的收尾结果还能不能改界面？
///
/// 判据就必须是「它还是最后开的那一轮」。光看 phase 不够：两轮收尾前后
/// 脚都落在 `idle`，谁都可能把对方的结果盖掉。
fn owns_ui(current_epoch: u64, dictation_running: bool, session_id: u64) -> bool {
    current_epoch == session_id && !dictation_running
}

/// 记下「这一轮的文字已经落地」。粘贴成功、留结果卡片、进待办都算。
fn mark_delivered(state: &AppState, session_id: u64) {
    let mut delivered = state.last_delivered_session.load(Ordering::Acquire);
    while delivered < session_id {
        match state.last_delivered_session.compare_exchange(
            delivered,
            session_id,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return,
            Err(current) => delivered = current,
        }
    }
}

/// 一轮收尾之后胶囊的去留。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinishedOverlay {
    /// 出错：叫回屏幕让人看清原因，几秒后自己收起。
    ShowError,
    /// 有文字没送到（没插进去、或自动结束不粘贴）：留结果卡片等人取。
    ShowResult,
    /// 已插入、已收入待办、用户取消或没有语音时收起。
    Hide,
}

/// `report_finalize` 的胶囊判定本体，抽出来便于单独验证。
///
/// 收尾挪进后台那次重构只留了「叫回来」的两条，把「收起」整个丢了：置顶
/// 听写收入待办后胶囊停在「待命」不走。默认必须是收起，只有确实还有事要人
/// 处理时才留着。
fn finished_overlay(
    phase_is_error: bool,
    needs_copy_prompt: bool,
    has_text: bool,
) -> FinishedOverlay {
    if phase_is_error {
        FinishedOverlay::ShowError
    } else if needs_copy_prompt && has_text {
        FinishedOverlay::ShowResult
    } else {
        FinishedOverlay::Hide
    }
}

/// 一轮收尾的结论，交给 `report_finalize` 写回界面。
struct FinalizeReport {
    session_id: u64,
    record_id: String,
    delivery_status: Option<DeliveryStatus>,
    final_text: String,
    local_error: Option<String>,
    recognition_error: Option<String>,
    delivery_result: Option<DeliveryResult>,
    saved_to_memo: bool,
    is_cancel: bool,
    auto_stop: Option<AutoStop>,
}

/// 把收尾结论写回界面。
///
/// 只有「这一轮就是用户眼前那一轮」时才动胶囊和状态栏：旧一轮的收尾哪怕
/// 晚到十几秒，也不能把新一轮的录音界面换掉。判据是 `session_epoch` ——
/// 它每开一轮就加一，当前值正好是最后那一轮的 id；光看 phase 分不清
/// 同样是 idle 的两轮。
fn report_finalize(app: &AppHandle, report: FinalizeReport) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let FinalizeReport {
        session_id,
        record_id,
        delivery_status,
        final_text,
        local_error,
        recognition_error,
        delivery_result,
        saved_to_memo,
        is_cancel,
        auto_stop,
    } = report;

    let active = state.active.lock();
    let mut ui = state.ui.lock();
    let mut pending = state.pending_results.lock();
    if !owns_ui(
        state.session_epoch.load(Ordering::SeqCst),
        active.is_some(),
        session_id,
    ) {
        pending.finish_interrupted(session_id, record_id, final_text, delivery_status);
        if pending.promote(&mut ui) {
            let _ = app.emit("jackvoice://state", ui.clone());
            drop(pending);
            drop(ui);
            drop(active);
            sync_finished_overlay(app);
        }
        return;
    }
    // Stop already dismissed the cancelled take and may have restored an older card.
    if is_cancel {
        return;
    }
    let has_text = !final_text.trim().is_empty();
    let prompt = has_text && needs_result_card(delivery_status);
    ui.audio_level = 0.0;
    ui.transcript = final_text;
    ui.needs_copy_prompt = prompt;
    ui.result_id = prompt.then_some(record_id);
    ui.result_status = delivery_status;
    ui.recognition_phase = "idle".into();
    if let Some(error) = local_error {
        ui.phase = if prompt { "idle" } else { "error" }.into();
        ui.status = error;
    } else if !has_text && recognition_error.is_some() {
        ui.phase = "error".into();
        ui.status = "识别未完成，录音已保存".into();
    } else {
        ui.phase = "idle".into();
        let auto_label = auto_stop.map(AutoStop::describe);
        ui.status = if let Some(error) = recognition_error {
            match auto_label {
                Some(label) => {
                    format!("{label}；本地录音已保存；实时识别未完成：{error}")
                }
                None => format!("本地录音已保存；实时识别未完成：{error}"),
            }
        } else if saved_to_memo {
            match auto_label {
                Some(label) => format!("{label}，已收入待办事项。"),
                None => "已收入待办事项。".into(),
            }
        } else if ui.transcript.trim().is_empty() {
            match auto_label {
                Some(label) => format!("{label}；本地录音已保存，本次未识别到文字。"),
                None => "本地录音已保存，本次未识别到文字。".into(),
            }
        } else if let Some(label) = auto_label {
            format!("{label}，文字未粘贴，已存入历史记录。")
        } else {
            "听写结束，本地录音已保存。".into()
        };
    }
    ui.auto_stop_reason = auto_stop.map(AutoStop::key).unwrap_or_default().into();
    if saved_to_memo {
        ui.last_delivery_message = "已收入待办事项，未粘贴。".into();
    } else if let Some(delivery) = delivery_result.as_ref() {
        ui.last_delivery_message = delivery.message.clone();
    } else if auto_stop.is_some() && prompt {
        ui.last_delivery_message = "已自动结束，未粘贴。".into();
    }
    pending.promote(&mut ui);
    let phase_is_error = ui.phase == "error";
    let _ = app.emit("jackvoice://state", ui.clone());
    drop(pending);
    drop(ui);
    drop(active);
    sync_finished_overlay(app);
    if phase_is_error {
        schedule_error_overlay_hide(app, session_id);
    }
}

fn needs_result_card(status: Option<DeliveryStatus>) -> bool {
    matches!(
        status,
        Some(
            DeliveryStatus::Unconfirmed
                | DeliveryStatus::Preview
                | DeliveryStatus::Manual
                | DeliveryStatus::Interrupted
        )
    )
}

fn is_prompt(ui: &UiState, id: &str) -> bool {
    ui.phase == "idle"
        && ui.needs_copy_prompt
        && ui.result_id.as_deref() == Some(id)
        && !ui.transcript.trim().is_empty()
}

/// Re-read the current state on the window thread. A delayed hide must not
/// dismiss a newer recording or a result restored from the pending queue.
fn sync_finished_overlay(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let state = handle.state::<AppState>();
        let action = {
            let ui = state.ui.lock();
            if !matches!(ui.phase.as_str(), "idle" | "error") {
                return;
            }
            finished_overlay(
                ui.phase == "error",
                ui.needs_copy_prompt,
                !ui.transcript.trim().is_empty(),
            )
        };
        match action {
            FinishedOverlay::ShowError | FinishedOverlay::ShowResult => {
                crate::overlay::ensure_result_visible(&handle)
            }
            FinishedOverlay::Hide => crate::overlay::hide_overlay(&handle),
        }
    });
}

fn apply_settings_to_ui(ui: &mut UiState, settings: &AppSettings) {
    ui.recognition_mode = settings.recognition_mode;
    ui.auto_preference = settings.auto_preference;
    let previously_had_key = ui.has_volc_api_key;
    ui.has_volc_api_key = !settings.volc_api_key.trim().is_empty();
    if !ui.has_volc_api_key {
        ui.volc_credential_status = VolcCredentialStatus::Missing;
    } else if !previously_had_key {
        ui.volc_credential_status = VolcCredentialStatus::Configured;
    }
    ui.masked_volc_api_key = settings::mask_api_key(&settings.volc_api_key);
    ui.volc_resource_id = settings.volc_resource_id.clone();
    ui.volc_boosting_table_id = settings.volc_boosting_table_id.clone();
    ui.semantic_punctuation_enabled = settings.semantic_punctuation_enabled;
    ui.semantic_smoothing_enabled = settings.semantic_smoothing_enabled;
    ui.max_sentence_silence_ms = settings.max_sentence_silence_ms;
    ui.input_gain_db = settings.input_gain_db;
    ui.selected_input_device_id = settings.selected_input_device_id.clone();
    ui.selected_input_device_name = selected_input_device_display_name(settings).to_string();
    ui.shortcut = settings.shortcut.clone();
    ui.capture_shortcut = settings.capture_shortcut.clone();
    ui.launch_at_login = settings.launch_at_login;
    ui.mute_system_audio_during_dictation = settings.mute_system_audio_during_dictation;
    ui.system_audio_mute_supported = crate::output_mute::supported();
    ui.onboarding_completed = settings.onboarding_completed;
    ui.history_text_size = settings.history_text_size.clone();
}

fn input_device_preference(settings: &AppSettings) -> Option<InputDevicePreference> {
    let id = settings.selected_input_device_id.trim();
    if id.is_empty() {
        None
    } else {
        Some(InputDevicePreference {
            id: id.to_string(),
            name: selected_input_device_display_name(settings).to_string(),
        })
    }
}

fn selected_input_device_display_name(settings: &AppSettings) -> &str {
    if settings.selected_input_device_name.trim().is_empty() {
        settings.selected_input_device_id.trim()
    } else {
        settings.selected_input_device_name.trim()
    }
}

fn find_selected_input_device<'a>(
    devices: &'a [InputDeviceInfo],
    settings: &AppSettings,
) -> Option<&'a InputDeviceInfo> {
    let selected_id = settings.selected_input_device_id.trim();
    if selected_id.is_empty() {
        return None;
    }
    devices
        .iter()
        .find(|device| device.id == selected_id)
        .or_else(|| {
            // Pre-stable-ID releases persisted the display name as the ID.
            (!selected_id.starts_with("coreaudio:"))
                .then(|| devices.iter().find(|device| device.name == selected_id))
                .flatten()
        })
}

fn sync_resolved_input_device(ui: &mut UiState, settings: &AppSettings) {
    // 刷新列表只能预测空闲时的下次输入，不能覆盖录音线程报告的实际设备。
    if ui.is_live_dictation() || ui.mic_testing {
        return;
    }
    let selected = find_selected_input_device(&ui.input_devices, settings);
    ui.selected_input_device_available =
        settings.selected_input_device_id.is_empty() || selected.is_some();
    let resolved = selected.or_else(|| {
        ui.input_devices
            .iter()
            .find(|device| device.is_default)
            .or_else(|| ui.input_devices.iter().find(|device| !device.is_virtual))
    });
    if let Some(device) = resolved {
        ui.active_input_device_id = device.id.clone();
        ui.active_input_device_name = device.name.clone();
    } else {
        ui.active_input_device_id.clear();
        ui.active_input_device_name.clear();
    }
    ui.using_input_device_fallback =
        !settings.selected_input_device_id.is_empty() && selected.is_none() && resolved.is_some();
}

fn active_matches_preference(
    preference: &InputDevicePreference,
    device: &audio::ActiveInputDevice,
) -> bool {
    device.id == preference.id
        || (!preference.id.starts_with("coreaudio:") && device.name == preference.id)
}

fn fallback_notice(
    preference: &InputDevicePreference,
    actual: &audio::ActiveInputDevice,
) -> String {
    format!("{} 暂不可用，已切换到 {}", preference.name, actual.name)
}

fn update_audio_device_state(
    ui: &mut UiState,
    fallback_state: &mut MicFallbackState,
    preference: Option<&InputDevicePreference>,
    notice: &audio::AudioNotice,
) -> Option<String> {
    match notice {
        audio::AudioNotice::Opening { .. } => {}
        audio::AudioNotice::DeviceLost { .. } => ui.input_activity.disconnected(),
        audio::AudioNotice::CaptureStarted { .. } | audio::AudioNotice::DeviceChanged { .. } => {
            ui.input_activity.connected(Instant::now());
        }
    }
    ui.input_signal = ui.input_activity.signal(Instant::now());
    ui.opening_input_device_name.clear();
    match notice {
        audio::AudioNotice::Opening {
            device,
            using_fallback,
        } => {
            ui.opening_input_device_name = device.name.clone();
            if ui.phase == "starting" {
                ui.status = if *using_fallback && preference.is_some() {
                    format!("正在尝试备用 · {}", device.name)
                } else {
                    "等待音频输入…".into()
                };
            }
            None
        }
        audio::AudioNotice::CaptureStarted {
            actual,
            using_fallback,
        } => {
            ui.active_input_device_id = actual.id.clone();
            ui.active_input_device_name = actual.name.clone();
            ui.using_input_device_fallback = *using_fallback;
            ui.selected_input_device_available = preference.is_none() || !using_fallback;
            fallback_state.lost_active_device_id = None;
            if *using_fallback {
                let preference = preference?;
                if fallback_state.unavailable_preference_id.as_deref()
                    == Some(preference.id.as_str())
                {
                    None
                } else {
                    fallback_state.unavailable_preference_id = Some(preference.id.clone());
                    Some(fallback_notice(preference, actual))
                }
            } else {
                fallback_state.unavailable_preference_id = None;
                None
            }
        }
        audio::AudioNotice::DeviceLost { previous } => {
            ui.active_input_device_id.clear();
            ui.active_input_device_name.clear();
            ui.using_input_device_fallback = false;
            if preference.is_some_and(|preferred| active_matches_preference(preferred, previous)) {
                ui.selected_input_device_available = false;
            }
            fallback_state.lost_active_device_id = Some(previous.id.clone());
            Some(format!(
                "麦克风「{}」已断开，正在寻找可用麦克风…",
                previous.name
            ))
        }
        audio::AudioNotice::DeviceChanged {
            previous,
            actual,
            using_fallback,
        } => {
            let recovering_from_loss = fallback_state.lost_active_device_id.take().is_some();
            let preference_was_unavailable = fallback_state.unavailable_preference_id.is_some();
            ui.active_input_device_id = actual.id.clone();
            ui.active_input_device_name = actual.name.clone();
            ui.using_input_device_fallback = *using_fallback;
            ui.selected_input_device_available = preference.is_none() || !using_fallback;

            if *using_fallback {
                let preference = preference?;
                let first_fallback_notice = fallback_state.unavailable_preference_id.as_deref()
                    != Some(preference.id.as_str());
                fallback_state.unavailable_preference_id = Some(preference.id.clone());
                if first_fallback_notice {
                    Some(fallback_notice(preference, actual))
                } else if recovering_from_loss || previous != actual {
                    Some(if previous == actual {
                        format!("备用麦克风「{}」已恢复", actual.name)
                    } else {
                        format!("已继续使用备用麦克风「{}」", actual.name)
                    })
                } else {
                    None
                }
            } else {
                fallback_state.unavailable_preference_id = None;
                if previous == actual {
                    recovering_from_loss.then(|| format!("麦克风「{}」已恢复", actual.name))
                } else if preference_was_unavailable
                    && preference
                        .is_some_and(|preferred| active_matches_preference(preferred, actual))
                {
                    Some(format!("首选麦克风「{}」已恢复", actual.name))
                } else {
                    Some(format!("已切换到麦克风「{}」", actual.name))
                }
            }
        }
    }
}

fn initial_volc_credential_status(api_key: &str, warning: &str) -> VolcCredentialStatus {
    if !api_key.trim().is_empty() {
        VolcCredentialStatus::Configured
    } else if !warning.trim().is_empty() {
        VolcCredentialStatus::Unavailable
    } else {
        VolcCredentialStatus::Missing
    }
}

async fn verify_volc_service(api_key: &str, resource_id: &str) -> Result<String, String> {
    let config = VolcAsrConfig {
        api_key: api_key.trim().to_string(),
        resource_id: resource_id.trim().to_string(),
        // 连接测试只验证 Key 与识别资源，不让可选热词表影响结果。
        boosting_table_id: String::new(),
    };
    match crate::asr::test_connection(config).await {
        Ok(()) => Ok("豆包语音服务验证通过。".into()),
        Err(error) => {
            let raw = error.to_string();
            eprintln!("[volc-connection-test] {raw}");
            Err(format_volc_connection_error(&raw))
        }
    }
}

fn restore_output_mute(mut guard: Option<OutputMuteGuard>) {
    if let Some(guard) = guard.as_mut() {
        if let Err(error) = guard.restore() {
            eprintln!("[output-mute] 恢复系统音频失败：{error}");
        }
    }
}

fn record_allows_manual_retry(record: &crate::history::HistoryRecord) -> bool {
    crate::history::record_has_playable_audio(record)
}

pub fn start_pending_recognition_retries(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        loop {
            if let Some(state) = app.try_state::<AppState>() {
                let _ = state.retry_pending_history_recognitions(app.clone()).await;
            }
            tokio::time::sleep(Duration::from_secs(45)).await;
        }
    });
}

fn schedule_pending_recognition_retries(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        for delay_secs in [8_u64, 20, 45] {
            tokio::time::sleep(Duration::from_secs(delay_secs)).await;
            let Some(state) = app.try_state::<AppState>() else {
                continue;
            };
            if state.busy_with_a_take() {
                continue;
            }
            if crate::history::pending_auto_retry_records(&state.shared_data_dir).is_empty() {
                return;
            }
            let _ = state.retry_pending_history_recognitions(app.clone()).await;
        }
    });
}

/// 将服务端/网络层的原始连接错误转成用户能采取行动的提示。
/// 原始错误仍写入开发日志，便于定位火山引擎返回的具体状态。
fn format_volc_connection_error(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("401")
        || lower.contains("unauthorized")
        || lower.contains("unauthenticated")
        || raw.contains("未认证")
        || raw.contains("鉴权失败")
    {
        return format!(
            "API Key 未通过认证。请确认填写的是豆包语音控制台“API Key 管理”中的 API Key，而不是 Access Key、Secret Key 或其他产品的凭据。服务端错误：{raw}"
        );
    }
    if lower.contains("403")
        || lower.contains("requested grant not found")
        || raw.contains("服务未授权")
    {
        return format!(
            "豆包语音服务拒绝访问。请确认当前账号已经开通所需的语音识别套餐。服务端错误：{raw}"
        );
    }
    if lower.contains("timed out") || raw.contains("超时") {
        return format!("连接豆包语音服务超时，请检查网络后重试。原始错误：{raw}");
    }
    if raw.contains("资源 ID") {
        return "豆包语音服务配置异常，请重新连接后再试。".into();
    }
    format!("豆包语音连接测试失败：{raw}")
}

/// Where a finished, non-empty transcript goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinishedTranscriptRoute {
    /// Pinned as a todo memo: file it and dismiss the capsule.
    /// Never paste, and never raise the "no caret" result capsule.
    MemoOnly,
    /// Normal dictation: paste into the focused field, or show the copy capsule.
    InsertOrPrompt,
}

fn route_finished_transcript(session_pinned: bool) -> FinishedTranscriptRoute {
    if session_pinned {
        FinishedTranscriptRoute::MemoOnly
    } else {
        FinishedTranscriptRoute::InsertOrPrompt
    }
}

/// Keep an error capsule visible long enough to read, then hide it. If a
/// newer session started in the meantime (epoch changed) or the phase moved
/// on, do nothing.
fn schedule_error_overlay_hide(app: &AppHandle, epoch: u64) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(6)).await;
        if let Some(state) = app.try_state::<AppState>() {
            let mut ui = state.ui.lock();
            if state.session_epoch.load(Ordering::SeqCst) != epoch || ui.phase != "error" {
                return;
            }
            ui.phase = "idle".into();
            ui.recognition_phase = "idle".into();
            state.pending_results.lock().promote(&mut ui);
            let _ = app.emit("jackvoice://state", ui.clone());
            drop(ui);
            sync_finished_overlay(&app);
        }
    });
}

#[allow(dead_code)]
pub type SharedDelivery = DeliveryResult;

#[cfg(test)]
mod capture_tests {
    use super::*;

    #[test]
    fn cloud_first_tolerates_a_pause_in_responses_but_not_an_indefinite_stall() {
        assert!(stream_stalled(false, 6100, 1000));
        assert!(!stream_stalled(true, 6100, 1000));
        assert!(stream_stalled(true, 11001, 1000));
        assert!(!stream_stalled(true, 12000, 13000));
    }

    #[tokio::test]
    async fn stop_during_handshake_preserves_the_buffer_and_tail_in_order() {
        use crate::asr::volc_protocol_tests::{server_response_frame, test_pair};
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let (client, mut server) = test_pair(|_| {}).await;
        let (errors, _rx) = mpsc::unbounded_channel();
        let mut frames = VecDeque::from([vec![1, 2], vec![3, 4]]);
        let tx = finish_short_connection(
            Box::pin(async move {
                tokio::task::yield_now().await;
                Ok(client)
            }),
            &mut frames,
            errors,
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert!(frames.is_empty());
        let response = tokio::spawn(async move {
            for chunk in [[1, 2], [3, 4]] {
                let packet = server.next().await.unwrap().unwrap().into_data();
                assert_eq!(&packet[8..], &chunk);
            }
            let end = server.next().await.unwrap().unwrap().into_data();
            assert_eq!(end[1] & 15, 2);
            server
                .send(Message::Binary(
                    server_response_frame(3, -1, br#"{"result":{"text":"complete"}}"#).into(),
                ))
                .await
                .unwrap();
        });
        assert_eq!(
            finish_asr(tx, Duration::from_secs(2)).await.unwrap(),
            "complete"
        );
        response.await.unwrap();
    }

    #[tokio::test]
    async fn short_connection_deadline_and_rejection_have_distinct_fallback_reasons() {
        let (errors, _rx) = mpsc::unbounded_channel();
        let mut frames = VecDeque::from([vec![1, 2]]);
        let (reason, _) = finish_short_connection(
            Box::pin(std::future::pending()),
            &mut frames,
            errors.clone(),
            Duration::ZERO,
        )
        .await
        .unwrap_err();
        assert_eq!(reason, AutoReason::ConnectTimeout);
        let (reason, _) = finish_short_connection(
            Box::pin(async { Err("服务暂不可用".into()) }),
            &mut frames,
            errors,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert_eq!(reason, AutoReason::ConnectFailed);
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn confirmed_and_sent_pastes_hide_the_card_but_missing_feedback_preserves_it() {
        for status in [DeliveryStatus::Inserted, DeliveryStatus::PasteSent] {
            assert_eq!(
                finished_overlay(false, needs_result_card(Some(status)), true),
                FinishedOverlay::Hide
            );
        }
        for status in [
            DeliveryStatus::Unconfirmed,
            DeliveryStatus::Interrupted,
            DeliveryStatus::Manual,
            DeliveryStatus::Preview,
        ] {
            assert_eq!(
                finished_overlay(false, needs_result_card(Some(status)), true),
                FinishedOverlay::ShowResult
            );
        }
    }

    #[test]
    fn rapid_restart_and_cancel_restore_the_first_unconfirmed_take() {
        let mut queue = PendingResults::default();
        let mut ui = UiState {
            phase: "finalizing".into(),
            ..UiState::default()
        };
        queue.start_next(1, &mut ui);
        ui.phase = "recording".into();
        ui.transcript = "下一轮".into();
        queue.finish_interrupted(
            1,
            "first".into(),
            "上一条文字".into(),
            Some(DeliveryStatus::Interrupted),
        );
        assert!(!queue.promote(&mut ui));
        assert_eq!(ui.transcript, "下一轮");
        let (mut active, _rx) = session(2, true);
        assert!(
            release_capture(&mut active, &mut ui, 2, true, None)
                .unwrap()
                .hide
        );
        assert!(queue.promote(&mut ui));
        assert!(is_prompt(&ui, "first"));
        assert!(!is_prompt(&ui, "other"));
        assert_eq!(ui.result_status, Some(DeliveryStatus::Interrupted));
        assert_eq!(ui.transcript, "上一条文字");
        assert_eq!(
            finished_overlay(false, ui.needs_copy_prompt, true),
            FinishedOverlay::ShowResult
        );
        assert!(!queue.promote(&mut ui));
        queue.start_next(2, &mut ui);
        assert!(!is_prompt(&ui, "first"));
    }

    #[test]
    fn late_callbacks_never_resurrect_cancelled_pasted_or_pinned_takes() {
        let mut queue = PendingResults::default();
        let mut ui = UiState::default();
        for outcome in [
            None,
            Some(DeliveryStatus::Inserted),
            Some(DeliveryStatus::PasteSent),
            Some(DeliveryStatus::Memo),
        ] {
            ui.phase = "finalizing".into();
            queue.start_next(1, &mut ui);
            ui.phase = "idle".into();
            queue.finish_interrupted(1, "a".into(), "旧文字".into(), outcome);
            assert!(!queue.promote(&mut ui));
            assert!(queue.interrupted.is_empty());
        }
        queue.finish_interrupted(
            3,
            "cancelled".into(),
            "已取消".into(),
            Some(DeliveryStatus::Interrupted),
        );
        assert!(!queue.promote(&mut ui));
    }

    #[test]
    fn a_pending_preview_cannot_overwrite_a_newer_result_card() {
        let mut queue = PendingResults::default();
        let mut ui = UiState {
            phase: "finalizing".into(),
            ..UiState::default()
        };
        queue.start_next(4, &mut ui);
        ui.phase = "idle".into();
        ui.result_id = Some("current".into());
        ui.needs_copy_prompt = true;
        ui.transcript = "新文字".into();
        queue.finish_interrupted(
            4,
            "older".into(),
            "预览".into(),
            Some(DeliveryStatus::Preview),
        );
        assert!(!queue.promote(&mut ui));
        assert!(is_prompt(&ui, "current"));
        ui.needs_copy_prompt = false;
        assert!(queue.promote(&mut ui));
        assert!(is_prompt(&ui, "older"));
        assert_eq!(ui.result_status, Some(DeliveryStatus::Preview));
        assert!(!is_prompt(&ui, "current"));
    }

    #[test]
    fn empty_finals_never_erase_a_nonempty_preview() {
        assert!(would_drop_preview("还在说话", "  "));
        assert!(!would_drop_preview("", ""));
        assert!(!would_drop_preview("预览", "终稿"));
        assert_eq!(
            connect_failure_reason("连接豆包语音超时"),
            AutoReason::ConnectTimeout
        );
        assert_eq!(
            connect_failure_reason("连接失败"),
            AutoReason::ConnectFailed
        );
    }

    #[tokio::test]
    #[ignore = "requires local ASR bundle, pinned model and PCM16 test fixture under JACKVOICE_QA_ROOT"]
    async fn cloud_first_retry_falls_back_and_protects_the_recording() {
        let root = PathBuf::from(std::env::var_os("JACKVOICE_QA_ROOT").unwrap());
        assert!(root.join(".qa").is_file());
        let dev = CredentialMode::Development;
        crate::credentials::save_volc_api_key(dev, &root, "mock-key").unwrap();
        let state = AppState::new(root.clone(), root.clone(), root.clone(), dev).unwrap();
        assert!(state.local_engine.ready());
        state
            .set_recognition_mode(Mode::Auto, Some(AutoPreference::Cloud))
            .unwrap();
        // Invalid header values fail locally, before any WebSocket can be opened.
        state.settings.lock().volc_api_key = "invalid\nheader".into();
        assert_eq!(
            state.recognition_plan(&state.settings.lock()).reason,
            Some(AutoReason::CloudPreferred)
        );
        let id = uuid::Uuid::new_v4().to_string();
        let mut recorder = AudioRecorder::create(&root, &id).unwrap();
        recorder
            .write_pcm(&std::fs::read(root.join("test.raw")).unwrap())
            .unwrap();
        let audio = recorder.finish().unwrap();
        crate::history::append(
            &root,
            HistoryAppend {
                id: id.clone(),
                text: "",
                duration_ms: audio.duration_ms,
                audio: Some(audio),
                recognition: None,
                recording_error: None,
                recognition_error: Some("连接中断".into()),
            },
        )
        .unwrap();
        let app = tauri::test::mock_app();
        let retry = || state.transcribe_history_record(app.handle(), &id, false);
        let updated = retry().await.unwrap();
        assert!(!updated.text.is_empty());
        assert!(crate::history::local_record(&updated));
        assert_eq!(
            updated.recognition.unwrap().auto_reason,
            Some(AutoReason::CloudInterrupted)
        );
        assert_eq!(
            state.recognition_plan(&state.settings.lock()).reason,
            Some(AutoReason::CloudPreferred)
        );
        state.router.cloud_outcome(true);
        assert_eq!(retry().await.unwrap().text, updated.text);
        assert_eq!(
            state.recognition_plan(&state.settings.lock()).reason,
            Some(AutoReason::CloudPreferred)
        );
        state.local_engine.shutdown().await;
    }

    #[test]
    fn automatic_preference_survives_mode_changes_and_restart_but_is_locked_during_work() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dev = CredentialMode::Development;
        std::fs::create_dir_all(&dir).unwrap();
        crate::credentials::save_volc_api_key(dev, &dir, "mock-key").unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"recognitionMode":"cloud"}"#).unwrap();
        let load = || AppState::new(dir.clone(), dir.clone(), dir.clone(), dev).unwrap();
        let state = load();
        assert_eq!(state.snapshot().recognition_mode, Mode::Cloud);
        assert_eq!(state.snapshot().auto_preference, AutoPreference::Local);
        let ui = state
            .set_recognition_mode(Mode::Auto, Some(AutoPreference::Cloud))
            .unwrap();
        let json = serde_json::to_value(ui).unwrap();
        assert_eq!(json["recognitionMode"], "auto");
        assert_eq!(json["autoPreference"], "cloud");
        state.set_recognition_mode(Mode::Cloud, None).unwrap();
        drop(state);

        let state = load();
        let ui = state.set_recognition_mode(Mode::Auto, None).unwrap();
        assert_eq!(ui.auto_preference, AutoPreference::Cloud);
        let change = || state.set_recognition_mode(Mode::Auto, Some(AutoPreference::Local));
        let retry = state.retry_gate.try_lock().unwrap();
        assert!(change().is_err());
        drop(retry);
        let busy = TakeGuard::new(&state.takes_in_flight);
        assert!(change().is_err());
        drop(busy);
        assert_eq!(load().snapshot().auto_preference, AutoPreference::Cloud);
        assert_eq!(change().unwrap().auto_preference, AutoPreference::Local);
        assert_eq!(load().snapshot().auto_preference, AutoPreference::Local);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn session(
        id: u64,
        recording: bool,
    ) -> (Option<ActiveSession>, mpsc::Receiver<SessionControl>) {
        let (stop_tx, rx) = mpsc::channel(4);
        (
            Some(ActiveSession {
                id,
                stop_tx,
                capture: None,
                output_mute: None,
                started_at: recording.then(Instant::now),
            }),
            rx,
        )
    }

    #[tokio::test]
    async fn stop_interrupts_a_hung_start_and_late_ready_cannot_revive_it() {
        let (mut active, mut controls) = session(1, false);
        let mut ui = UiState {
            phase: "starting".into(),
            ..UiState::default()
        };
        let (tx, ready) = oneshot::channel();
        let (_frame_tx, frame) = oneshot::channel();
        let waiting = wait_for_microphone(ready, frame, &mut controls, MIC_START_TIMEOUT);
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        assert!(
            release_capture(&mut active, &mut ui, 1, false, None)
                .unwrap()
                .hide
        );
        assert!(active.is_none());
        assert_eq!(ui.phase, "idle");
        assert_eq!(ui.recognition_phase, "idle");
        assert!(!tokio::time::timeout(Duration::from_millis(100), waiting)
            .await
            .unwrap()
            .unwrap());
        assert!(tx.send(Ok(())).is_err());
    }

    #[tokio::test]
    async fn startup_needs_real_input_and_has_a_deadline_even_after_device_ready() {
        for device_ready in [false, true] {
            let (_active, mut controls) = session(1, false);
            let (tx, ready) = oneshot::channel();
            let (_frame_tx, frame) = oneshot::channel();
            if device_ready {
                tx.send(Ok(())).unwrap();
            }
            let error = wait_for_microphone(ready, frame, &mut controls, Duration::ZERO)
                .await
                .unwrap_err();
            assert!(error.contains("启动超时"));
        }
        let (_active, mut controls) = session(2, false);
        let (tx, ready) = oneshot::channel();
        let (frame_tx, frame) = oneshot::channel();
        tx.send(Ok(())).unwrap();
        frame_tx.send(()).unwrap();
        assert!(
            wait_for_microphone(ready, frame, &mut controls, MIC_START_TIMEOUT)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn stop_wins_when_a_device_becomes_ready_at_the_same_time() {
        let (mut active, mut controls) = session(1, false);
        let (tx, ready) = oneshot::channel();
        let (frame_tx, frame) = oneshot::channel();
        tx.send(Ok(())).unwrap();
        frame_tx.send(()).unwrap();
        release_capture(&mut active, &mut UiState::default(), 1, true, None).unwrap();
        assert!(
            !wait_for_microphone(ready, frame, &mut controls, MIC_START_TIMEOUT)
                .await
                .unwrap()
        );
    }

    #[test]
    fn background_tasks_block_retries_only_until_the_last_one_finishes() {
        let counter = Arc::new(AtomicUsize::new(0));
        let first = TakeGuard::new(&counter);
        let second = TakeGuard::new(&counter);
        drop(second);
        assert_eq!(counter.load(Ordering::Acquire), 1);
        drop(first);
        assert_eq!(counter.load(Ordering::Acquire), 0);
    }

    #[test]
    fn stop_releases_the_slot_before_drain_and_freezes_the_correct_take() {
        let (mut active, mut controls) = session(7, true);
        let mut ui = UiState {
            phase: "recording".into(),
            transcript: "上一轮".into(),
            session_pinned: true,
            recording_started_at_ms: 100,
            audio_level: 0.5,
            ..UiState::default()
        };
        let result = release_capture(&mut active, &mut ui, 7, false, None).unwrap();
        assert!(!result.hide);
        assert!(active.is_none());
        assert_eq!(ui.phase, "finalizing");
        assert_eq!(ui.recording_started_at_ms, 0);
        assert_eq!(ui.audio_level, 0.0);
        assert!(!ui.session_pinned);
        assert!(release_capture(&mut active, &mut ui, 7, false, None).is_none());
        let (next, _next_rx) = session(8, true);
        active = next;
        ui.phase = "recording".into();
        ui.transcript = "下一轮".into();
        ui.session_pinned = true;
        assert!(release_capture(&mut active, &mut ui, 7, true, None).is_none());
        assert_eq!(active.unwrap().id, 8);
        assert_eq!(ui.phase, "recording");
        assert!(ui.session_pinned);
        let SessionControl::Stop(take) = controls.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(take.live_transcript, "上一轮");
        assert!(take.pinned && !take.is_cancel);
    }

    #[test]
    fn cancel_and_auto_stop_have_distinct_delivery_and_ui_states() {
        for cancel in [true, false] {
            let (mut active, mut controls) = session(1, true);
            let mut ui = UiState {
                session_pinned: true,
                ..UiState::default()
            };
            let auto = (!cancel).then_some(AutoStop::Silence);
            let result = release_capture(&mut active, &mut ui, 1, cancel, auto).unwrap();
            assert!(active.is_none());
            assert_eq!(result.hide, cancel);
            assert_eq!(ui.phase, if cancel { "idle" } else { "finalizing" });
            let SessionControl::Stop(take) = controls.try_recv().unwrap() else {
                panic!()
            };
            assert_eq!(take.is_cancel, cancel);
            assert_eq!(take.pinned, !cancel);
            assert_eq!(take.auto_stop, auto);
        }
    }

    #[tokio::test]
    async fn stuck_audio_thread_cannot_hold_the_last_frames_hostage() {
        let (tx, mut rx) = mpsc::channel(3);
        tx.try_send(vec![1, 2]).unwrap();
        tx.try_send(vec![3, 4]).unwrap();
        let deadline = tokio::time::Instant::now();
        assert_eq!(next_tail_frame(&mut rx, deadline).await, Some(vec![1, 2]));
        assert!(tx.is_closed());
        assert_eq!(next_tail_frame(&mut rx, deadline).await, Some(vec![3, 4]));
        assert_eq!(next_tail_frame(&mut rx, deadline).await, None);
    }

    #[tokio::test]
    async fn a_normal_stop_accepts_the_device_tail_before_close() {
        let (tx, mut rx) = mpsc::channel(3);
        let deadline = tokio::time::Instant::now() + MIC_DRAIN_TIMEOUT;
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            tx.send(vec![2, 4]).await.unwrap();
        });
        assert_eq!(next_tail_frame(&mut rx, deadline).await, Some(vec![2, 4]));
        assert_eq!(next_tail_frame(&mut rx, deadline).await, None);
    }

    #[tokio::test]
    async fn asr_deadline_covers_both_a_full_queue_and_a_missing_reply() {
        for full in [false, true] {
            let (tx, _rx) = mpsc::channel(1);
            if full {
                tx.try_send(AsrCommand::Audio(vec![1, 2])).unwrap();
            }
            let error = finish_asr(tx, Duration::ZERO).await.unwrap_err();
            assert!(error.contains("超时"));
        }
    }
}

#[cfg(test)]
mod volc_connection_error_tests {
    use super::{check_silence, AutoStop, SilenceCheck, SPEECH_LEVEL_THRESHOLD};
    use super::{
        format_volc_connection_error, initial_volc_credential_status, route_finished_transcript,
        sync_resolved_input_device, update_audio_device_state, AppSettings,
        FinishedTranscriptRoute, MicFallbackState, UiState, VolcCredentialStatus,
        MAX_DICTATION_DURATION,
    };
    use crate::audio::{ActiveInputDevice, AudioNotice, InputDeviceInfo, InputDevicePreference};
    use crate::session::{
        decide_delivery_turn, finished_overlay, owns_ui, DeliveryTurn, FinishedOverlay,
    };
    use std::time::Duration;

    #[test]
    fn pinned_dictation_is_filed_as_a_memo_and_not_pasted() {
        assert_eq!(
            route_finished_transcript(true),
            FinishedTranscriptRoute::MemoOnly
        );
        assert_eq!(
            route_finished_transcript(false),
            FinishedTranscriptRoute::InsertOrPrompt
        );
    }

    /// 置顶听写收入待办之后胶囊必须收起，不能停在「待命」挂着一颗 ✓。
    #[test]
    fn capsule_hides_once_nothing_is_left_for_the_user() {
        // 收入待办 / 已粘贴：有文字，但不需要人去取。
        assert_eq!(finished_overlay(false, false, true), FinishedOverlay::Hide);
        // 一句没说。
        assert_eq!(finished_overlay(false, false, false), FinishedOverlay::Hide);
        // 要提示复制却没有文字，也没什么可取的。
        assert_eq!(finished_overlay(false, true, false), FinishedOverlay::Hide);
    }

    #[test]
    fn capsule_stays_when_text_waits_or_something_failed() {
        assert_eq!(
            finished_overlay(false, true, true),
            FinishedOverlay::ShowResult
        );
        assert_eq!(
            finished_overlay(true, false, false),
            FinishedOverlay::ShowError
        );
        // 出错优先于结果卡片：状态行要先把原因摆出来。
        assert_eq!(
            finished_overlay(true, true, true),
            FinishedOverlay::ShowError
        );
    }

    /// 后台整理文字不能再算「麦克风还开着」。
    ///
    /// 这是这次修复的核心：`finalizing` 曾经让快捷键整段时间没有反应，
    /// 因为用户按下去被当成了「对同一个会话再喊一次 stop」。
    #[test]
    fn background_finalizing_does_not_block_the_next_dictation() {
        let mut ui = UiState::default();
        for live in ["starting", "connecting", "recording"] {
            ui.phase = live.into();
            assert!(ui.is_live_dictation(), "{live} 仍然占用麦克风");
        }
        ui.phase = "finalizing".into();
        assert!(
            !ui.is_live_dictation(),
            "整理文字属于后台收尾，不该再锁住快捷键"
        );
        ui.phase = "idle".into();
        assert!(!ui.is_live_dictation());
        ui.phase = "error".into();
        assert!(!ui.is_live_dictation());
    }

    /// 收尾要按说话的先后顺序落地。
    ///
    /// 第 2 轮已经粘好了，第 1 轮才整理完——这时第 1 轮不能再往光标里插，
    /// 否则用户会看到文字倒着出现。
    #[test]
    fn an_older_finish_never_outserts_a_newer_one() {
        assert!(matches!(
            decide_delivery_turn(2, false, 1),
            DeliveryTurn::Superseded
        ));
        // 同一轮重复收尾不算插队，交给自己去判。
        assert!(matches!(
            decide_delivery_turn(1, false, 1),
            DeliveryTurn::Go
        ));
        assert!(matches!(
            decide_delivery_turn(0, false, 1),
            DeliveryTurn::Go
        ));
    }

    /// 用户已经在说下一轮时，上一轮不能抢他现在说话的光标。
    #[test]
    fn a_finish_holds_back_while_the_user_is_already_talking_again() {
        assert!(matches!(
            decide_delivery_turn(0, true, 1),
            DeliveryTurn::Held
        ));
        // 但更新的一轮已经落地时，连「留着给他点」都不需要了。
        assert!(matches!(
            decide_delivery_turn(5, true, 1),
            DeliveryTurn::Superseded
        ));
    }

    /// 上一轮的收尾不许改写新一轮的界面。这是「按 Option+Space 没反应」
    /// 之外最容易复发的那个问题：上一轮整理完把新一轮的胶囊换成结果卡片。
    #[test]
    fn only_the_latest_session_may_touch_the_ui() {
        assert!(owns_ui(3, false, 3));
        // 更新的一轮已经开了。
        assert!(!owns_ui(4, false, 3));
        // 用户正在录音。
        assert!(!owns_ui(3, true, 3));
        // 更早的一轮永远不拥有界面。
        assert!(!owns_ui(3, false, 2));
    }

    #[test]
    fn limits_each_dictation_to_thirty_minutes() {
        assert_eq!(MAX_DICTATION_DURATION, Duration::from_secs(30 * 60));
    }

    #[test]
    fn a_thinking_pause_is_not_treated_as_forgotten() {
        assert_eq!(check_silence(Duration::ZERO), SilenceCheck::Fine);
        assert_eq!(check_silence(Duration::from_secs(60)), SilenceCheck::Fine);
        assert_eq!(check_silence(Duration::from_secs(119)), SilenceCheck::Fine);
    }

    #[test]
    fn warns_after_two_silent_minutes_and_counts_down_to_the_stop() {
        assert_eq!(
            check_silence(Duration::from_secs(120)),
            SilenceCheck::Warn {
                stop_in: Duration::from_secs(60)
            }
        );
        assert_eq!(
            check_silence(Duration::from_secs(150)),
            SilenceCheck::Warn {
                stop_in: Duration::from_secs(30)
            }
        );
    }

    #[test]
    fn stops_after_three_silent_minutes() {
        assert_eq!(check_silence(Duration::from_secs(180)), SilenceCheck::Stop);
        assert_eq!(
            check_silence(Duration::from_secs(45 * 60)),
            SilenceCheck::Stop
        );
    }

    #[test]
    fn auto_stop_reasons_are_stable_for_the_capsule() {
        assert_eq!(AutoStop::Silence.key(), "silence");
        assert_eq!(AutoStop::DurationLimit.key(), "durationLimit");
        assert!(AutoStop::Silence.describe().contains("无语音"));
        assert!(AutoStop::DurationLimit.describe().contains("30 分钟"));
    }

    #[test]
    fn level_fallback_ignores_room_noise_but_hears_speech() {
        // 约 -50 dBFS 的底噪（风扇、空调）不算说话。
        let noise = pcm_at_rms(0.003);
        assert!(crate::audio::pcm16_level(&noise) < SPEECH_LEVEL_THRESHOLD);
        // 约 -30 dBFS 的正常说话要算。
        let speech = pcm_at_rms(0.03);
        assert!(crate::audio::pcm16_level(&speech) >= SPEECH_LEVEL_THRESHOLD);
    }

    /// 一段方波 PCM16，均方根等于 `rms`（满幅为 1.0）。
    fn pcm_at_rms(rms: f64) -> Vec<u8> {
        let amplitude = (rms * i16::MAX as f64) as i16;
        (0..1600)
            .flat_map(|i| {
                let sample = if i % 2 == 0 { amplitude } else { -amplitude };
                sample.to_le_bytes()
            })
            .collect()
    }

    #[test]
    fn credential_status_distinguishes_missing_unavailable_and_configured() {
        assert_eq!(
            initial_volc_credential_status("", ""),
            VolcCredentialStatus::Missing
        );
        assert_eq!(
            initial_volc_credential_status("", "keychain unavailable"),
            VolcCredentialStatus::Unavailable
        );
        assert_eq!(
            initial_volc_credential_status("stored-key", "migration warning"),
            VolcCredentialStatus::Configured
        );
    }

    #[test]
    fn explains_unauthenticated_key() {
        let message = format_volc_connection_error("HTTP error: 401 Unauthorized");
        assert!(message.contains("API Key 未通过认证"));
        assert!(message.contains("豆包语音控制台"));
    }

    #[test]
    fn explains_missing_resource_grant() {
        let message = format_volc_connection_error("requested grant not found (403)");
        assert!(message.contains("服务拒绝访问"));
        assert!(message.contains("语音识别套餐"));
    }

    #[test]
    fn preserves_unknown_service_error() {
        let message = format_volc_connection_error("remote closed the connection");
        assert!(message.contains("remote closed the connection"));
    }

    #[test]
    fn opening_does_not_claim_recording_and_refresh_keeps_the_actual_input() {
        let settings = AppSettings {
            selected_input_device_id: "coreaudio:dji".into(),
            selected_input_device_name: "DJI MIC MINI".into(),
            ..Default::default()
        };
        let preferred = super::input_device_preference(&settings).unwrap();
        let mut ui = UiState {
            phase: "starting".into(),
            input_devices: vec![InputDeviceInfo {
                id: preferred.id.clone(),
                name: preferred.name.clone(),
                is_default: true,
                is_virtual: false,
            }],
            ..Default::default()
        };
        let mut fallback = MicFallbackState::default();
        let backup = ActiveInputDevice {
            id: "coreaudio:built-in".into(),
            name: "MacBook Pro麦克风".into(),
        };
        update_audio_device_state(
            &mut ui,
            &mut fallback,
            Some(&preferred),
            &AudioNotice::Opening {
                device: backup.clone(),
                using_fallback: true,
            },
        );
        sync_resolved_input_device(&mut ui, &settings);
        assert!(ui.active_input_device_id.is_empty());
        assert_eq!(ui.opening_input_device_name, backup.name);
        assert_eq!(ui.status, "正在尝试备用 · MacBook Pro麦克风");
        update_audio_device_state(
            &mut ui,
            &mut fallback,
            Some(&preferred),
            &AudioNotice::CaptureStarted {
                actual: backup.clone(),
                using_fallback: true,
            },
        );
        assert!(ui.opening_input_device_name.is_empty());
        ui.phase = "recording".into();
        sync_resolved_input_device(&mut ui, &settings);
        assert_eq!(ui.active_input_device_id, backup.id);
        assert!(ui.using_input_device_fallback);
        ui.phase = "idle".into();
        ui.mic_testing = true;
        sync_resolved_input_device(&mut ui, &settings);
        assert_eq!(ui.active_input_device_id, backup.id);
        ui.mic_testing = false;
        sync_resolved_input_device(&mut ui, &settings);
        assert_eq!(ui.active_input_device_id, preferred.id);
    }

    #[test]
    fn input_signal_tracks_device_loss_and_fallback_recovery() {
        use super::{InputSignal, Instant};

        let mut ui = UiState::default();
        let mut fallback = MicFallbackState::default();
        let device = ActiveInputDevice {
            id: "test:mic".into(),
            name: "Test Mic".into(),
        };
        update_audio_device_state(
            &mut ui,
            &mut fallback,
            None,
            &AudioNotice::CaptureStarted {
                actual: device.clone(),
                using_fallback: false,
            },
        );
        ui.input_activity.frame(0.2, Instant::now());
        assert_eq!(ui.input_activity.signal(Instant::now()), InputSignal::Sound);
        update_audio_device_state(
            &mut ui,
            &mut fallback,
            None,
            &AudioNotice::DeviceLost {
                previous: device.clone(),
            },
        );
        assert_eq!(ui.input_signal, InputSignal::Disconnected);
        assert!(ui.active_input_device_id.is_empty());
        update_audio_device_state(
            &mut ui,
            &mut fallback,
            None,
            &AudioNotice::DeviceChanged {
                previous: device,
                actual: ActiveInputDevice {
                    id: "test:backup".into(),
                    name: "Backup Mic".into(),
                },
                using_fallback: true,
            },
        );
        assert_eq!(ui.input_signal, InputSignal::Quiet);
        assert_eq!(ui.active_input_device_name, "Backup Mic");
        assert!(ui.using_input_device_fallback);
    }

    #[test]
    fn offline_preference_is_preserved_while_default_becomes_runtime_fallback() {
        let settings = AppSettings {
            selected_input_device_id: "coreaudio:wireless".into(),
            selected_input_device_name: "Wireless Mic".into(),
            ..AppSettings::default()
        };
        let mut ui = UiState {
            input_devices: vec![InputDeviceInfo {
                id: "coreaudio:macbook".into(),
                name: "MacBook Pro 麦克风".into(),
                is_default: true,
                is_virtual: false,
            }],
            ..UiState::default()
        };

        sync_resolved_input_device(&mut ui, &settings);

        assert_eq!(settings.selected_input_device_id, "coreaudio:wireless");
        assert!(!ui.selected_input_device_available);
        assert!(ui.using_input_device_fallback);
        assert_eq!(ui.active_input_device_id, "coreaudio:macbook");
    }

    #[test]
    fn fallback_notice_is_emitted_once_per_offline_episode() {
        let preference = InputDevicePreference {
            id: "coreaudio:wireless".into(),
            name: "Wireless Mic".into(),
        };
        let fallback = ActiveInputDevice {
            id: "coreaudio:macbook".into(),
            name: "MacBook Pro 麦克风".into(),
        };
        let preferred = ActiveInputDevice {
            id: preference.id.clone(),
            name: preference.name.clone(),
        };
        let notice = AudioNotice::CaptureStarted {
            actual: fallback.clone(),
            using_fallback: true,
        };
        let mut ui = UiState::default();
        let mut state = MicFallbackState::default();

        assert!(
            update_audio_device_state(&mut ui, &mut state, Some(&preference), &notice).is_some()
        );
        assert!(
            update_audio_device_state(&mut ui, &mut state, Some(&preference), &notice).is_none()
        );

        let alternate_fallback = AudioNotice::DeviceChanged {
            previous: fallback,
            actual: ActiveInputDevice {
                id: "coreaudio:usb-backup".into(),
                name: "USB 备用麦克风".into(),
            },
            using_fallback: true,
        };
        assert!(update_audio_device_state(
            &mut ui,
            &mut state,
            Some(&preference),
            &alternate_fallback
        )
        .is_some());

        let restored = AudioNotice::CaptureStarted {
            actual: preferred,
            using_fallback: false,
        };
        assert!(
            update_audio_device_state(&mut ui, &mut state, Some(&preference), &restored).is_none()
        );
        assert!(
            update_audio_device_state(&mut ui, &mut state, Some(&preference), &notice).is_some()
        );
    }

    #[test]
    fn manual_retry_is_allowed_whenever_playable_audio_exists() {
        use crate::history::{AudioArtifact, HistoryRecord};
        let mut record = HistoryRecord {
            id: "rec-1".into(),
            finished_at_ms: 1000,
            text: "已经有完整的听写文字".into(),
            char_count: 10,
            duration_ms: 5000,
            audio: Some(AudioArtifact {
                file_name: "rec-1.wav".into(),
                mime_type: "audio/wav".into(),
                sample_rate_hz: 16000,
                channels: 1,
                bits_per_sample: 16,
                duration_ms: 5000,
                size_bytes: 160000,
            }),
            audio_missing: false,
            recognition: None,
            recording_error: String::new(),
            recognition_status: "completed".into(),
            delivery_status: None,
            recognition_error: String::new(),
        };
        // 就算已经有完整文字，也允许手动重新转写
        assert!(super::record_allows_manual_retry(&record));

        // 没有文字时同样允许重试
        record.text = String::new();
        record.char_count = 0;
        record.recognition_status = "noSpeech".into();
        assert!(super::record_allows_manual_retry(&record));

        // 音频丢失时不允许重新转写
        record.audio_missing = true;
        assert!(!super::record_allows_manual_retry(&record));

        // 没有本地录音时不允许重新转写
        record.audio = None;
        record.audio_missing = false;
        assert!(!super::record_allows_manual_retry(&record));
    }
}

#[cfg(test)]
mod local_delivery_tests {
    #[test]
    fn a_late_local_result_must_not_reactivate_an_old_application() {
        assert!(!super::same_input_app(Some(1), Some(2)));
        assert!(!super::same_input_app(None, None));
        assert!(!super::same_input_app(Some(1), None));
        assert!(super::same_input_app(Some(1), Some(1)));
    }
}
