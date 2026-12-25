import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import { initTodos } from "./todos";
import { addMemo } from "./memos-shared";
import { inputStatusLabel, type InputSignal } from "./input-signal";

type InputDeviceInfo = { id: string; name: string; isDefault: boolean };

type PermissionStatus = {
  microphone: boolean;
  microphoneAuthorization: "notDetermined" | "restricted" | "denied" | "authorized";
  accessibility: boolean;
};

type RecognitionMode = "auto" | "local" | "cloud";
type AutoPreference = "local" | "cloud";
const autoReasons = {
  localPreferred: "本地优先",
  cloudPreferred: "云端优先",
  noModel: "离线模型不可用",
  noKey: "未配置豆包",
  offline: "网络不可用",
  recentCloudFailure: "近期云端连接异常",
  memoryPressure: "系统内存压力较高",
  gpuBusy: "GPU 持续繁忙",
  cpuBusy: "CPU 持续繁忙",
  cloudInterrupted: "云端中断，已转本地",
  connectTimeout: "连接豆包超时，已转本地",
  connectFailed: "连接豆包失败，已转本地",
  streamStalled: "云端响应超时，已转本地",
  streamBacklog: "音频发送积压，已转本地",
  finishTimeout: "等待云端终稿超时，已转本地",
  finishFailed: "云端未完成收尾，已转本地",
  emptyCloudResult: "云端终稿为空，已转本地",
};
const deliveryLabels = {
  inserted: "已插入",
  pasteSent: "已发送粘贴",
  unconfirmed: "未确认插入",
  interrupted: "下一轮已开始，未自动插入",
  manual: "未自动插入",
  preview: "仅保留预览，未自动插入",
  memo: "已收入待办",
  copied: "已复制",
};
type ModelStatus = { supported: boolean; installed: boolean; downloading: boolean; bytes: number; total: number };
type UiState = {
  recognitionMode: RecognitionMode;
  autoReason?: keyof typeof autoReasons;
  autoPreference: AutoPreference;
  phase: string;
  recognitionPhase: string;
  status: string;
  transcript: string;
  hasVolcApiKey: boolean;
  volcCredentialStatus: "missing" | "configured" | "verified" | "failed" | "unavailable";
  maskedVolcApiKey: string;
  volcCredentialSource: string;
  volcCredentialWarning: string;
  volcResourceId: string;
  volcBoostingTableId: string;
  semanticPunctuationEnabled: boolean;
  semanticSmoothingEnabled: boolean;
  maxSentenceSilenceMs: number;
  inputGainDb: number;
  selectedInputDeviceId: string;
  selectedInputDeviceName: string;
  selectedInputDeviceAvailable: boolean;
  inputDevices: InputDeviceInfo[];
  activeInputDeviceId: string;
  openingInputDeviceName?: string;
  activeInputDeviceName: string;
  usingInputDeviceFallback: boolean;
  audioLevel: number;
  inputSignal: InputSignal;
  micTesting: boolean;
  lastDeliveryMessage: string;
  needsCopyPrompt: boolean;
  shortcut: string;
  captureShortcut: string;
  launchAtLogin: boolean;
  muteSystemAudioDuringDictation: boolean;
  systemAudioMuteSupported: boolean;
  onboardingCompleted: boolean;
  historyTextSize: string;
};

type SaveHotwordsResult = {
  words: string[];
  synced: boolean;
  message: string;
  syncError?: string | null;
};

type ReplacementRule = {
  from: string;
  to: string;
};

type TosSyncStatus = {
  hasCredentials: boolean;
  bucket: string;
  key: string;
  hotwordCount: number;
  replacementCount: number;
  lastSyncedAt?: string | null;
  localChangedAt?: string | null;
  lastError?: string | null;
  lastConflicts: number;
};

type TosSyncSummary = {
  hotwordCount: number;
  replacementCount: number;
  updatedAt: string;
};

type TosSyncReport = {
  hotwordCount: number;
  replacementCount: number;
  pulled: boolean;
  pushed: boolean;
  conflicts: number;
  hotwordsChanged: boolean;
  syncedAt: string;
  updatedAt: string;
};

/** 待办同步回执。与 `memos_sync::MemoSyncReport` 对应。 */
type MemoSyncReport = {
  /** 从手机拉回来的条数。 */
  pulled: number;
  /** 推到云端的条数。 */
  pushed: number;
  /** 因为本地删过而被跳过的条数。 */
  skipped: number;
  syncedAt: string;
};

type MemoSyncStatus = {
  hasCredentials: boolean;
  key: string;
  lastSyncedAt: string | null;
  lastError: string | null;
  deletedCount: number;
};

type HistoryRecord = {
  id: string;
  finishedAtMs: number;
  text: string;
  durationMs: number;
  charCount: number;
  audio?: {
    fileName: string;
    mimeType: string;
    sampleRateHz: number;
    channels: number;
    bitsPerSample: number;
    durationMs: number;
    sizeBytes: number;
  };
  recognition?: {
    localOnly?: boolean;
    localResult?: boolean;
    autoReason?: keyof typeof autoReasons;
    hotwords: string[];
    semanticPunctuationEnabled: boolean;
    semanticSmoothingEnabled: boolean;
    maxSentenceSilenceMs: number;
    inputGainDb: number;
    inputDeviceId: string;
  };
  deliveryStatus?: keyof typeof deliveryLabels;
  recognitionStatus?: "completed" | "noSpeech" | "failed" | "localFailed" | "retrying";
  recognitionError?: string;
  recordingError?: string;
  audioMissing?: boolean;
};

type HistoryStats = {
  sessions: number;
  totalDurationMs: number;
  totalChars: number;
};

type HistoryData = { records: HistoryRecord[]; stats: HistoryStats };

// 火山引擎热词文本规范：识别形去空格/标点，最长 32 字。
const VOLC_HOTWORD_MAX_CHARS = 32;
// 火山平台热词表上限。
const HOTWORD_LIMIT = 5000;
const WEEKDAYS = ["星期日", "星期一", "星期二", "星期三", "星期四", "星期五", "星期六"];

const $ = <T extends Element = HTMLElement>(selector: string) =>
  document.querySelector<T>(selector) as T | null;

let currentState: UiState | null = null;
let hotwords: string[] = [];
let hotwordFilter = "";
let replacements: ReplacementRule[] = [];
let replacementFilter = "";
let glossarySyncInFlight = false;
let glossarySyncQueued = false;
let glossarySyncTimer: number | undefined;
/**
 * 待办同步的独立闸门。
 *
 * 不跟词库共用一套 in-flight 标记：两者请求不同对象、失败原因也不同
 * （词库 401 和待办 401 是同一件事，但词库冲突和待办冲突的处理不一样）。
 * 共用会让「词库正在同步」把待办那次请求直接吞掉。
 */
let memosSyncInFlight = false;
let memosSyncQueued = false;
let memosSyncTimer: number | undefined;
let editingReplacementSource: string | null = null;
let recordingShortcut: ShortcutTarget | null = null;
let historyRecords: HistoryRecord[] = [];
let selectedHistoryId: string | null = null;
let historyQuery = "";
const historyMemoStates = new Map<string, {
  phase: "saving" | "added" | "error";
  message?: string;
}>();
let historyPlaybackRate = 1;
let historyPlaybackLoadingId: string | null = null;
let historyPlaybackLoadGeneration = 0;
let historyPlayback: {
  recordId: string;
  audio: HTMLAudioElement;
  objectUrl: string;
} | null = null;
let toastTimer: number | undefined;
let dictationElapsedTimer: number | undefined;
let micDeviceRefreshTimer: number | undefined;
let micDeviceRefreshInFlight = false;
let dictationRecordingStartedAt: number | null = null;
let lastDictationPhase = "idle";
let credentialEditorOpen = false;
let onboardingCredentialEditorOpen = false;
let onboardingMicVerified = false;
let onboardingMicNeedsManualRecovery = false;
let onboardingAccessibilityGranted = false;

const COPY_SUCCESS_ICON =
  '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><path d="m5 12 4 4L19 6"/></svg>';
const COPY_ERROR_ICON =
  '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round"><path d="M12 7v6"/><path d="M12 17h.01"/></svg>';

function showToast(message: string, kind: "success" | "error") {
  const toast = $("#app-toast");
  if (!toast) return;

  if (toastTimer) window.clearTimeout(toastTimer);
  toast.textContent = message;
  toast.className = `app-toast ${kind}`;
  toastTimer = window.setTimeout(() => {
    toast.classList.add("hidden");
    toastTimer = undefined;
  }, 1800);
}

const HISTORY_MEMO_ICON =
  '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M9 6h11M9 12h5M9 18h3M18 15v6M15 18h6M4 6h.01M4 12h.01M4 18h.01"/></svg>';

function updateHistoryMemoButton(button: HTMLButtonElement) {
  const state = historyMemoStates.get(button.dataset.historyMemo ?? "");
  const label = state?.phase === "saving" ? "正在添加…"
    : state?.phase === "added" ? "已转为待办"
    : state?.phase === "error" ? "重试添加" : "转为待办";
  const icon = state?.phase === "added" ? COPY_SUCCESS_ICON
    : state?.phase === "error" ? COPY_ERROR_ICON : HISTORY_MEMO_ICON;
  button.innerHTML = `${icon}<span>${label}</span>`;
  button.disabled = state?.phase === "saving" || state?.phase === "added";
  button.title = state?.message ?? label;
  button.setAttribute("aria-label", label);
  button.setAttribute("aria-busy", String(state?.phase === "saving"));
  button.classList.toggle("memo-added", state?.phase === "added");
  button.classList.toggle("memo-error", state?.phase === "error");
}

function syncHistoryMemoUi() {
  document.querySelectorAll<HTMLButtonElement>("[data-history-memo]")
    .forEach(updateHistoryMemoButton);
}

function createHistoryMemoButton(record: HistoryRecord, className: string): HTMLButtonElement {
  const button = document.createElement("button");
  button.type = "button";
  button.className = `${className} history-memo-action`;
  button.dataset.historyMemo = record.id;
  updateHistoryMemoButton(button);
  button.addEventListener("click", (event) => {
    event.stopPropagation();
    void convertHistoryToMemo(record);
  });
  return button;
}

async function convertHistoryToMemo(record: HistoryRecord) {
  const phase = historyMemoStates.get(record.id)?.phase;
  if (!record.text.trim() || phase === "saving" || phase === "added") return;

  // 列表、详情和刷新后的按钮共用状态，避免连点生成重复待办。
  historyMemoStates.set(record.id, { phase: "saving" });
  syncHistoryMemoUi();
  try {
    await addMemo(record.text, "voice");
    const added = { phase: "added" } as const;
    historyMemoStates.set(record.id, added);
    syncHistoryMemoUi();
    showToast("已转为待办", "success");
    window.setTimeout(() => {
      if (historyMemoStates.get(record.id) !== added) return;
      historyMemoStates.delete(record.id);
      syncHistoryMemoUi();
    }, 2000);
  } catch (error) {
    const message = `转为待办失败：${error instanceof Error ? error.message : String(error)}`;
    historyMemoStates.set(record.id, { phase: "error", message });
    syncHistoryMemoUi();
    showToast(message, "error");
  }
}

async function copyHistoryText(text: string, button: HTMLButtonElement) {
  const original = button.innerHTML;
  const textButton = button.classList.contains("detail-action");
  button.disabled = true;
  button.title = "正在复制";

  try {
    await writeText(text);
    button.innerHTML = textButton ? "已复制" : COPY_SUCCESS_ICON;
    button.classList.add("copied");
    button.title = "已复制";
    showToast("已复制到剪贴板", "success");
  } catch (error) {
    console.error("copy history text failed", error);
    button.innerHTML = textButton ? "复制失败" : COPY_ERROR_ICON;
    button.classList.add("copy-failed");
    button.title = "复制失败，请重试";
    showToast("复制失败，请重试", "error");
  } finally {
    button.disabled = false;
    window.setTimeout(() => {
      button.innerHTML = original;
      button.classList.remove("copied", "copy-failed");
      button.title = "复制";
    }, 1500);
  }
}

function canRetryHistoryRecognition(record: HistoryRecord) {
  return !!record.audio && !record.audioMissing;
}

function isHistoryRecordPendingOrFailed(record: HistoryRecord) {
  return (
    canRetryHistoryRecognition(record) &&
    (record.recognitionStatus === "failed" ||
      record.recognitionStatus === "retrying" ||
      record.recognitionStatus === "noSpeech" ||
      !!record.recognitionError ||
      !record.text.trim())
  );
}

function historyPreviewText(record: HistoryRecord) {
  if (record.text.trim()) return record.text;
  if (record.recognitionStatus === "retrying") return "正在根据本地录音重新转写…";
  if (record.recordingError) return "本地录音异常 · 文件可能不完整";
  if (record.recognitionStatus === "localFailed") return "录音已保存 · 本地识别未完成";
  if (record.recognitionError) return "录音已保存 · 实时识别未完成";
  return "本次录音未生成文字";
}

async function retryHistoryRecognition(recordId: string, button?: HTMLButtonElement) {
  const previousRecord = historyRecords.find((record) => record.id === recordId);
  const hadText = !!previousRecord?.text.trim();
  if (button) {
    button.disabled = true;
    button.textContent = "正在转写";
  }
  try {
    const data = await invoke<HistoryData>("retry_history_recognition", { recordId });
    renderStats(data.stats);
    renderHistory(data.records);
    const updated = data.records.find((record) => record.id === recordId);
    if (updated && selectedHistoryId === recordId) {
      renderHistoryDetail(updated);
    }
    if (updated?.text.trim()) {
      showToast(hadText ? "已根据本地录音重新生成听写文字" : "已根据本地录音补全听写文字", "success");
    } else if (updated?.recognitionStatus === "noSpeech") {
      showToast("重新转写完成，仍未识别到文字", "success");
    } else {
      showToast(updated?.recognitionError || "重新转写未完成", "error");
    }
  } catch (error) {
    await refreshHistory();
    showToast(`重新转写失败：${String(error)}`, "error");
  } finally {
    if (button) button.disabled = false;
  }
}

/* ---------------- 热词规范（火山引擎） ---------------- */

/** 火山热词条数上限。 */
function hotwordLimit(): number {
  return HOTWORD_LIMIT;
}

/** 按火山热词文本规范判断单条热词是否合法。 */
function isValidHotword(text: string): boolean {
  const t = text.trim();
  if (!t) return false;
  const recognition = Array.from(t)
    .filter((c) => /[\p{L}\p{N}]/u.test(c))
    .join("");
  return (
    recognition.length > 0 &&
    Array.from(recognition).length <= VOLC_HOTWORD_MAX_CHARS
  );
}

/* ---------------- 通用格式化 ---------------- */

function modLabel(token: string): string {
  switch (token) {
    case "Alt":
    case "Option":
      return "⌥";
    case "Meta":
    case "Cmd":
    case "Command":
    case "Super":
      return "⌘";
    case "CommandOrControl":
    case "CmdOrCtrl":
      return /Mac|iPhone|iPad/.test(navigator.userAgent) ? "⌘" : "⌃";
    case "Ctrl":
    case "Control":
      return "⌃";
    case "Shift":
      return "⇧";
    case "Fn":
      return "Fn";
    case "Equal":
      return "=";
    default:
      return token;
  }
}

function formatShortcut(accelerator: string): string {
  const trimmed = accelerator.trim();
  if (!trimmed) return "未设置";
  return trimmed
    .split("+")
    .map((t) => modLabel(t.trim()))
    .join(" + ");
}

function formatDuration(ms: number): string {
  const totalMin = Math.floor(ms / 60000);
  const h = Math.floor(totalMin / 60);
  const m = totalMin % 60;
  if (h <= 0 && m <= 0) return ms > 0 ? "不足 1 分" : "0 分";
  return `${h} 时 ${m} 分`;
}

function formatChars(n: number): string {
  if (n >= 10000) return `${(n / 10000).toFixed(1)}w 字`;
  return `${n} 字`;
}

function dayLabel(d: Date): string {
  return `${d.getMonth() + 1}月${d.getDate()}日 ${WEEKDAYS[d.getDay()]}`;
}

function timeLabel(d: Date): string {
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  return `${hh}:${mm}`;
}

function formatClipDuration(ms: number): string {
  const totalSeconds = Math.max(0, Math.round(ms / 1000));
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = String(totalSeconds % 60).padStart(2, "0");
  return `${minutes}:${seconds}`;
}

function formatPlaybackTime(seconds: number): string {
  return formatClipDuration(Math.max(0, seconds) * 1000);
}

function formatFileSize(bytes: number): string {
  if (bytes >= 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
  return `${Math.max(1, Math.round(bytes / 1024))} KB`;
}

function phaseLabel(phase: string): string {
  switch (phase) {
    case "recording":
      return "正在听写";
    case "starting":
      return "正在启动录音";
    case "connecting":
      return "连接中";
    case "finalizing":
      return "收尾中";
    case "error":
      return "出错";
    default:
      return "准备就绪";
  }
}

function formatDictationElapsed(elapsedMs: number): string {
  const totalSeconds = Math.max(0, Math.floor(elapsedMs / 1000));
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  return `${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`;
}

function updateDictationElapsed() {
  const elapsed = $("#dictation-elapsed");
  if (!elapsed || dictationRecordingStartedAt === null) return;
  elapsed.textContent = formatDictationElapsed(Date.now() - dictationRecordingStartedAt);
}

function syncDictationElapsed(phase: string) {
  const elapsed = $("#dictation-elapsed");
  const isRecording = phase === "recording";

  if (isRecording && lastDictationPhase !== "recording") {
    dictationRecordingStartedAt = Date.now();
  }

  if (isRecording) {
    elapsed?.classList.remove("hidden");
    updateDictationElapsed();
    if (!dictationElapsedTimer) {
      dictationElapsedTimer = window.setInterval(updateDictationElapsed, 1000);
    }
  } else {
    elapsed?.classList.add("hidden");
    if (dictationElapsedTimer) {
      window.clearInterval(dictationElapsedTimer);
      dictationElapsedTimer = undefined;
    }
    if (phase === "idle" || phase === "error") {
      dictationRecordingStartedAt = null;
      if (elapsed) elapsed.textContent = "00:00";
    }
  }

  lastDictationPhase = phase;
}

function renderDictationError(message: string) {
  const notice = $("#dictation-notice");
  const noticeText = $("#dictation-notice-text");
  if (noticeText) noticeText.textContent = message;
  notice?.classList.remove("hidden");

  const control = $("#toggle-btn") as HTMLButtonElement | null;
  const label = $("#console-title");
  const shortcut = $("#shortcut-kbd");
  if (control) {
    control.className = "dictation-control error";
    control.disabled = false;
    control.title = message;
    control.setAttribute("aria-label", `重试听写：${message}`);
  }
  if (label) label.textContent = "重试听写";
  shortcut?.classList.add("hidden");
  syncDictationElapsed("error");
}

/* ---------------- 状态渲染 ---------------- */

function applyState(state: UiState) {
  const permissionsWereComplete = currentState?.onboardingCompleted === true;
  currentState = state;
  renderRecognitionMode();

  const historyTextSize = ["compact", "standard", "large"].includes(state.historyTextSize)
    ? state.historyTextSize
    : "standard";
  document.documentElement.dataset.historyTextSize = historyTextSize;
  const historyTextSizeSelect = $("#history-text-size") as HTMLSelectElement | null;
  if (historyTextSizeSelect && document.activeElement !== historyTextSizeSelect) {
    historyTextSizeSelect.value = historyTextSize;
  }

  const kbd = $("#shortcut-kbd");
  if (kbd) kbd.textContent = formatShortcut(state.shortcut || "Alt+Space");

  const phase = state.phase || "idle";
  const canStart = phase === "idle" || phase === "finalizing";
  const consoleTitle = $("#console-title");
  const inputLabel = inputStatusLabel(state);
  if (consoleTitle) {
    if (inputLabel && phase !== "error") consoleTitle.textContent = inputLabel;
    else if (phase === "finalizing") consoleTitle.textContent = "开始新听写";
    else if (phase === "error") consoleTitle.textContent = "重试听写";
    else consoleTitle.textContent = "开始听写";
  }

  const toggle = $("#toggle-btn") as HTMLButtonElement | null;
  if (toggle) {
    // 停止后立即恢复快捷键。上一轮的进度由胶囊和悬停提示显示。
    toggle.className = `dictation-control ${canStart ? "idle" : phase}`;
    toggle.disabled = false;
    toggle.title = phase === "starting" ? `${inputLabel} · 取消启动`
      : phase === "finalizing" ? "上一轮正在后台整理文字"
      : phase === "recording" && inputLabel ? inputLabel : state.status || phaseLabel(phase);
    toggle.setAttribute("aria-pressed", String(phase === "starting" || phase === "recording"));
    toggle.setAttribute(
      "aria-label",
      phase === "starting" ? "取消启动" : phase === "recording"
        ? "结束听写"
        : phase === "error"
            ? `重试听写：${state.status || "上次听写出错"}`
            : phase === "finalizing"
                ? "开始新一轮听写（上一轮在后台整理）"
                : state.status || "开始听写",
    );
  }

  kbd?.classList.toggle("hidden", !canStart);
  syncDictationElapsed(phase);

  const notice = $("#dictation-notice");
  const noticeText = $("#dictation-notice-text");
  if (phase === "error") {
    if (noticeText) noticeText.textContent = state.status || "请检查听写设置后重试。";
    notice?.classList.remove("hidden");
  } else {
    notice?.classList.add("hidden");
  }

  const autostart = $("#autostart-toggle") as HTMLInputElement | null;
  if (autostart && document.activeElement !== autostart) {
    autostart.checked = !!state.launchAtLogin;
  }

  const outputMuteRow = $("#output-mute-row");
  outputMuteRow?.classList.toggle("hidden", !state.systemAudioMuteSupported);
  const outputMute = $("#output-mute-toggle") as HTMLInputElement | null;
  if (outputMute && document.activeElement !== outputMute) {
    outputMute.checked = !!state.muteSystemAudioDuringDictation;
  }

  if (!recordingShortcut) {
    const scBtn = $("#shortcut-btn");
    if (scBtn) scBtn.textContent = formatShortcut(state.shortcut || "Alt+Space");
    const captureBtn = $("#capture-shortcut-btn");
    if (captureBtn) {
      captureBtn.textContent = currentShortcutLabel("capture");
      captureBtn.classList.toggle("unset", !state.captureShortcut?.trim());
    }
  }

  const credentialStatus = state.volcCredentialStatus ||
    (state.hasVolcApiKey ? "configured" : "missing");
  const credentialPresentation = {
    missing: {
      className: "disconnected",
      label: "未配置",
      description: "首次使用需要配置你自己的豆包语音 API Key。",
    },
    configured: {
      className: "configured",
      label: "已配置 · 待验证",
      description: "API Key 已安全读取；请验证当前仍可使用。",
    },
    verified: {
      className: "connected",
      label: "验证通过",
      description: "最近一次豆包语音服务连接验证通过。",
    },
    failed: {
      className: "failed",
      label: "验证失败",
      description: "最近一次连接失败；请重新验证或更换 API Key。",
    },
    unavailable: {
      className: "failed",
      label: "凭据不可用",
      description: "无法读取已保存的 API Key，请重新配置。",
    },
  }[credentialStatus];
  const volcMasked = $("#masked-volc-key");
  if (volcMasked) {
    volcMasked.className = `service-status ${credentialPresentation.className}`;
    volcMasked.innerHTML = `<i></i>${credentialPresentation.label}`;
  }
  const credentialDescription = state.volcCredentialWarning || credentialPresentation.description;
  const credentialHint = $("#volc-credential-hint");
  if (credentialHint) {
    credentialHint.textContent = credentialDescription;
    credentialHint.classList.toggle("warn", !!state.volcCredentialWarning);
  }
  const environmentManaged = state.volcCredentialSource === "environment";
  const editVolcButton = $("#edit-volc-btn") as HTMLButtonElement | null;
  if (editVolcButton) {
    editVolcButton.textContent = environmentManaged
      ? "由开发环境管理"
      : "更换 API Key";
    editVolcButton.disabled = environmentManaged;
    editVolcButton.classList.toggle("hidden", !state.hasVolcApiKey);
  }
  $("#test-volc-btn")?.classList.toggle("hidden", !state.hasVolcApiKey);
  $("#remove-volc-btn")?.classList.toggle(
    "hidden",
    !state.hasVolcApiKey || environmentManaged,
  );
  $("#volc-credential-editor")?.classList.toggle(
    "hidden",
    environmentManaged || (state.hasVolcApiKey && !credentialEditorOpen),
  );
  $("#cancel-volc-btn")?.classList.toggle(
    "hidden",
    !state.hasVolcApiKey || !credentialEditorOpen,
  );

  const onboardingHint = $("#ob-key-desc");
  if (onboardingHint) {
    onboardingHint.textContent = state.volcCredentialWarning || (credentialStatus === "missing"
      ? "可以跳过，稍后再到设置中配置；本地录音不受影响。"
      : credentialPresentation.description);
    onboardingHint.classList.toggle(
      "warn",
      !!state.volcCredentialWarning || ["failed", "unavailable"].includes(credentialStatus),
    );
  }
  const onboardingStatus = $("#ob-key-status");
  if (onboardingStatus) {
    onboardingStatus.className = `service-status ${credentialPresentation.className}`;
    onboardingStatus.innerHTML = `<i></i>${credentialPresentation.label}`;
  }
  const onboardingEditButton = $("#ob-edit-volc-key") as HTMLButtonElement | null;
  if (onboardingEditButton) {
    onboardingEditButton.textContent = environmentManaged ? "由开发环境管理" : "更换 API Key";
    onboardingEditButton.disabled = environmentManaged;
  }
  if (environmentManaged) onboardingCredentialEditorOpen = false;
  $("#ob-key-summary")?.classList.toggle(
    "hidden",
    !state.hasVolcApiKey || onboardingCredentialEditorOpen,
  );
  $("#ob-key-editor")?.classList.toggle(
    "hidden",
    state.hasVolcApiKey && !onboardingCredentialEditorOpen,
  );
  $("#ob-cancel-volc-key")?.classList.toggle(
    "hidden",
    !state.hasVolcApiKey || !onboardingCredentialEditorOpen,
  );

  renderOnboardingCompletion(state);
  updateOnboardingNextLabel();
  const volcResource = $("#volc-resource-id") as HTMLInputElement | null;
  if (volcResource && document.activeElement !== volcResource) {
    volcResource.value = state.volcResourceId || "volc.seedasr.sauc.duration";
  }
  const volcTable = $("#volc-table-id") as HTMLInputElement | null;
  if (volcTable && document.activeElement !== volcTable) {
    volcTable.value = state.volcBoostingTableId || "";
  }
  const syncBtn = $("#hotwords-sync-volc") as HTMLButtonElement | null;
  if (syncBtn) {
    const canSync =
      state.recognitionMode !== "local" && !!state.hasVolcApiKey && !!(state.volcBoostingTableId || "").trim();
    syncBtn.classList.toggle("hidden", !canSync);
    syncBtn.disabled = !canSync;
    syncBtn.title = canSync
      ? "把本地热词整体覆盖到火山识别热词表（不影响手机/Mac 词库同步）"
      : "需要先连接豆包语音并配置云端热词表";
  }

  const punctuation = $("#semantic-punctuation") as HTMLInputElement | null;
  if (punctuation && document.activeElement !== punctuation) {
    punctuation.checked = !!state.semanticPunctuationEnabled;
  }
  const smoothing = $("#semantic-smoothing") as HTMLInputElement | null;
  if (smoothing && document.activeElement !== smoothing) {
    smoothing.checked = !!state.semanticSmoothingEnabled;
  }
  const silence = $("#silence-ms") as HTMLSelectElement | null;
  if (silence && document.activeElement !== silence) {
    silence.querySelector("option[data-current-value]")?.remove();
    const value = String(state.maxSentenceSilenceMs ?? 0);
    if (!Array.from(silence.options).some((option) => option.value === value)) {
      const seconds = (Number(value) / 1000).toLocaleString("zh-CN", {
        maximumFractionDigits: 1,
      });
      const currentOption = new Option(`当前 · ${seconds} 秒`, value);
      currentOption.dataset.currentValue = "true";
      silence.add(currentOption, 0);
    }
    silence.value = value;
  }

  const gain = $("#gain-db") as HTMLInputElement | null;
  if (gain && document.activeElement !== gain) {
    gain.value = String(state.inputGainDb || 0);
  }
  const gainLabel = $("#gain-db-label");
  if (gainLabel) {
    gainLabel.textContent = state.inputGainDb > 0 ? `增强 +${state.inputGainDb} dB` : "默认";
  }

  const ob = $("#onboarding");
  if (ob) ob.classList.toggle("hidden", !!state.onboardingCompleted);
  if (permissionsWereComplete && !state.onboardingCompleted) {
    onboardingMicVerified = false;
    onboardingMicNeedsManualRecovery = false;
    onboardingAccessibilityGranted = false;
    goObStep(state.status.includes("辅助功能") && !state.status.includes("麦克风") ? 2 : 1);
  }

  applyMicUi(state);
}

function applyMicUi(state: UiState) {
  // 「正在整理文字」属于后台收尾：麦克风已经放手了，用户随时可以开下一轮，
  // 所以这一刻不该再把设备选择锁死。
  const dictationActive = !["idle", "error", "finalizing"].includes(state.phase);
  const selectionLocked = dictationActive || state.micTesting;
  const select = $("#mic-select") as HTMLSelectElement | null;
  if (select) select.disabled = selectionLocked;
  if (select && (document.activeElement !== select || select.value !== state.selectedInputDeviceId)) {
    const devices = state.inputDevices || [];
    select.innerHTML = "";
    const automatic = document.createElement("option");
    automatic.value = "";
    automatic.textContent = "自动选择（跟随系统默认）";
    select.appendChild(automatic);

    const selectedExists = devices.some((device) => device.id === state.selectedInputDeviceId);
    if (state.selectedInputDeviceId && !selectedExists) {
      const offline = document.createElement("option");
      offline.value = state.selectedInputDeviceId;
      offline.textContent = `${state.selectedInputDeviceName || "已选麦克风"}（未连接）`;
      offline.disabled = true;
      select.appendChild(offline);
    }
    for (const device of devices) {
      const opt = document.createElement("option");
      opt.value = device.id;
      opt.textContent = device.isDefault ? `${device.name}（系统默认）` : device.name;
      select.appendChild(opt);
    }
    select.value = state.selectedInputDeviceId || "";
  }

  const deviceStatus = $("#mic-device-status");
  if (deviceStatus) {
    const actualName = state.activeInputDeviceName;
    const actualLabel = dictationActive || state.micTesting ? "当前使用" : "当前将使用";
    let message = "自动选择会跟随 macOS 当前的系统默认麦克风。";
    let warning = false;
    if (state.openingInputDeviceName && (dictationActive || state.micTesting)) {
      message = state.selectedInputDeviceName && state.selectedInputDeviceName !== state.openingInputDeviceName
        ? `首选「${state.selectedInputDeviceName}」，正在尝试备用「${state.openingInputDeviceName}」…`
        : `正在连接「${state.openingInputDeviceName}」…`;
    } else if (!actualName && (dictationActive || state.micTesting)) {
      message = state.inputSignal === "disconnected" ? "麦克风已断开，正在重新连接…" : "等待音频输入…";
    } else if (state.selectedInputDeviceId) {
      const preferredName = state.selectedInputDeviceName || "首选麦克风";
      if (!state.selectedInputDeviceAvailable || state.usingInputDeviceFallback) {
        warning = true;
        message = actualName
          ? `首选「${preferredName}」暂不可用，${actualLabel}「${actualName}」。`
          : `首选「${preferredName}」未连接，暂未检测到可用的备用麦克风。`;
      } else {
        message = actualName
          ? `首选「${preferredName}」已连接，${actualLabel}「${actualName}」。`
          : `已优先选择「${preferredName}」。`;
      }
    } else if (actualName) {
      message = `自动选择，${actualLabel}「${actualName}」。`;
    } else {
      warning = true;
      message = "未检测到可用麦克风；连接设备后会自动更新。";
    }
    deviceStatus.textContent = message;
    deviceStatus.classList.toggle("warn", warning);
  }

  const meter = $("#mic-meter");
  if (meter) meter.classList.toggle("hidden", !state.micTesting);

  const testBtn = $("#mic-test-btn") as HTMLButtonElement | null;
  if (testBtn) {
    testBtn.textContent = state.micTesting ? "测试中" : "测试";
    testBtn.disabled = state.micTesting || dictationActive || !state.activeInputDeviceName;
    testBtn.title = state.activeInputDeviceName
      ? `测试当前设备：${state.activeInputDeviceName}`
      : "当前没有可测试的麦克风";
  }
  const stopBtn = $("#mic-test-stop-btn");
  if (stopBtn) stopBtn.classList.toggle("hidden", !state.micTesting);

  if (!state.micTesting) renderLevel(0);

  // Onboarding 麦克风控件与主设置保持一致
  const obSelect = $("#ob-mic-select") as HTMLSelectElement | null;
  if (obSelect && state.inputDevices.length > 0) obSelect.disabled = selectionLocked;
  if (obSelect && document.activeElement !== obSelect) {
    const devices = state.inputDevices || [];
    obSelect.innerHTML = "";
    if (devices.length === 0) {
      const opt = document.createElement("option");
      opt.value = "";
      opt.textContent = state.onboardingCompleted
        ? "未检测到麦克风"
        : "授权并开始测试后可选择麦克风";
      obSelect.appendChild(opt);
      obSelect.disabled = true;
    } else {
      const automatic = document.createElement("option");
      automatic.value = "";
      automatic.textContent = "自动选择（跟随系统默认）";
      obSelect.appendChild(automatic);
      const selectedExists = devices.some((device) => device.id === state.selectedInputDeviceId);
      if (state.selectedInputDeviceId && !selectedExists) {
        const offline = document.createElement("option");
        offline.value = state.selectedInputDeviceId;
        offline.textContent = `${state.selectedInputDeviceName || "已选麦克风"}（未连接）`;
        offline.disabled = true;
        obSelect.appendChild(offline);
      }
      for (const device of devices) {
        const opt = document.createElement("option");
        opt.value = device.id;
        opt.textContent = device.isDefault ? `${device.name}（系统默认）` : device.name;
        obSelect.appendChild(opt);
      }
      obSelect.value = state.selectedInputDeviceId || "";
    }
  }

  const obMeter = $("#ob-mic-meter");
  if (obMeter) obMeter.classList.toggle("hidden", !state.micTesting);

  const obTestBtn = $("#ob-mic-test-btn") as HTMLButtonElement | null;
  if (obTestBtn) {
    obTestBtn.textContent = state.micTesting ? "测试中…" : "测试麦克风";
    obTestBtn.disabled = state.micTesting;
    obTestBtn.classList.toggle("hidden", onboardingMicNeedsManualRecovery);
  }
  const obStopBtn = $("#ob-mic-stop-btn");
  if (obStopBtn) obStopBtn.classList.toggle("hidden", !state.micTesting);
  $("#ob-mic-recovery")?.classList.toggle(
    "hidden",
    !onboardingMicNeedsManualRecovery || state.micTesting,
  );

  if (!state.micTesting) renderLevel(0, $("#ob-level-segments"));
}

/* ---------------- 电平段条 ---------------- */

function ensureSegments() {
  const host = $("#level-segments");
  if (!host || host.childElementCount > 0) return;
  for (let i = 0; i < 12; i++) {
    const seg = document.createElement("div");
    seg.className = "seg";
    host.appendChild(seg);
  }
}

function ensureSegmentsIn(host: Element | null | undefined) {
  if (!host || host.childElementCount > 0) return;
  for (let i = 0; i < 12; i++) {
    const seg = document.createElement("div");
    seg.className = "seg";
    host.appendChild(seg);
  }
}

function renderLevel(level: number, host?: Element | null) {
  const target = host ?? $("#level-segments");
  ensureSegmentsIn(target);
  if (!target) return;
  const active = Math.round(Math.max(0, Math.min(1, level)) * 12);
  Array.from(target.children).forEach((child, index) => {
    child.classList.toggle("on", index < active);
  });
}

/* ---------------- 首页：统计 + 历史 ---------------- */

async function refreshHistory() {
  try {
    const data = await invoke<HistoryData>("get_history");
    renderStats(data.stats);
    renderHistory(data.records);
    if (selectedHistoryId) {
      const selected = data.records.find((record) => record.id === selectedHistoryId);
      const detail = $("#history-detail") as HTMLDialogElement | null;
      if (selected && detail?.open) renderHistoryDetail(selected);
    }
  } catch (error) {
    console.error("load history failed", error);
  }
}

function renderStats(stats: HistoryStats) {
  const sessions = $("#stat-sessions");
  if (sessions) sessions.textContent = `${stats.sessions} 次`;
  const duration = $("#stat-duration");
  if (duration) duration.textContent = formatDuration(stats.totalDurationMs);
  const chars = $("#stat-chars");
  if (chars) chars.textContent = formatChars(stats.totalChars);
}

function renderHistory(records: HistoryRecord[]) {
  const host = $("#history");
  if (!host) return;
  historyRecords = records;
  if (selectedHistoryId && !records.some((record) => record.id === selectedHistoryId)) {
    selectedHistoryId = null;
    const detail = $("#history-detail") as HTMLDialogElement | null;
    if (detail?.open) detail.close();
  }
  if (historyPlayback && !records.some((record) => record.id === historyPlayback?.recordId)) {
    stopHistoryPlayback();
  }
  host.innerHTML = "";

  const query = historyQuery.trim().toLocaleLowerCase();
  const visibleRecords = query
    ? records.filter((record) => record.text.toLocaleLowerCase().includes(query))
    : records;
  const count = $("#history-count");
  if (count) {
    count.textContent = query ? `${visibleRecords.length} / ${records.length} 条` : `${records.length} 条`;
  }
  if (visibleRecords.length === 0) {
    const empty = document.createElement("div");
    empty.className = "history-empty";
    const title = document.createElement("strong");
    title.textContent = query ? "没有找到相关记录" : "还没有听写记录";
    const hint = document.createElement("span");
    hint.textContent = query
      ? "换一个关键词再试试。"
      : "按下快捷键，说出你的第一段文字。";
    empty.append(title, hint);
    host.appendChild(empty);
    return;
  }

  const groups: { key: string; label: string; items: HistoryRecord[] }[] = [];
  for (const record of visibleRecords) {
    const d = new Date(record.finishedAtMs);
    const key = `${d.getFullYear()}-${d.getMonth()}-${d.getDate()}`;
    let group = groups.find((g) => g.key === key);
    if (!group) {
      group = { key, label: dayLabel(d), items: [] };
      groups.push(group);
    }
    group.items.push(record);
  }

  for (const group of groups) {
    const day = document.createElement("div");
    const label = document.createElement("div");
    label.className = "history-group-label";
    label.textContent = group.label;
    day.appendChild(label);

    for (const record of group.items) {
      const hasPlayableAudio = !!record.audio && !record.audioMissing;
      const row = document.createElement("div");
      row.className = `history-row${record.id === selectedHistoryId ? " active" : ""}${isHistoryRecordPendingOrFailed(record) ? " needs-retry" : ""}`;
      row.dataset.historyRow = record.id;
      row.tabIndex = 0;
      row.setAttribute("role", "button");
      row.setAttribute("aria-label", `查看 ${timeLabel(new Date(record.finishedAtMs))} 的听写记录`);
      const openDetail = () => openHistoryDetail(record);
      row.addEventListener("click", openDetail);
      row.addEventListener("keydown", (event) => {
        if (event.target !== row) return;
        if (event.key !== "Enter" && event.key !== " ") return;
        event.preventDefault();
        openDetail();
      });

      const meta = document.createElement("div");
      meta.className = "history-row-meta";
      const time = document.createElement("span");
      time.className = "history-row-time";
      time.textContent = timeLabel(new Date(record.finishedAtMs));
      const duration = document.createElement("span");
      duration.className = `history-row-duration${hasPlayableAudio ? " audio" : ""}`;
      duration.textContent = formatClipDuration(record.durationMs);
      meta.append(time, duration);

      const text = document.createElement("div");
      text.className = "history-row-text";
      text.textContent = historyPreviewText(record);

      const actions = document.createElement("div");
      actions.className = "history-row-actions";
      if (record.text.trim()) {
        actions.appendChild(createHistoryMemoButton(record, "history-row-action"));
        const copy = document.createElement("button");
        copy.type = "button";
        copy.className = "history-row-action";
        copy.textContent = "复制";
        copy.addEventListener("click", (event) => {
          event.stopPropagation();
          void copyHistoryText(record.text, copy);
        });
        actions.appendChild(copy);
      }

      if (canRetryHistoryRecognition(record)) {
        const retry = document.createElement("button");
        retry.type = "button";
        retry.className = "history-row-action";
        const isRetrying = record.recognitionStatus === "retrying";
        retry.textContent = isRetrying
          ? "转写中"
          : (record.text.trim() ? "重新转写" : "重试转写");
        retry.disabled = isRetrying;
        retry.addEventListener("click", (event) => {
          event.stopPropagation();
          void retryHistoryRecognition(record.id, retry);
        });
        actions.appendChild(retry);
      }

      if (hasPlayableAudio) {
        const play = document.createElement("button");
        play.type = "button";
        play.className = "history-row-action";
        play.dataset.historyPlay = record.id;
        play.textContent = "播放";
        play.addEventListener("click", (event) => {
          event.stopPropagation();
          void toggleHistoryPlayback(record.id);
        });
        actions.appendChild(play);
      }

      row.append(meta, text, actions);
      day.appendChild(row);
    }
    host.appendChild(day);
  }
  syncPlaybackUi();
}

function openHistoryDetail(record: HistoryRecord) {
  selectedHistoryId = record.id;
  document.querySelectorAll<HTMLElement>("[data-history-row]").forEach((row) => {
    row.classList.toggle("active", row.dataset.historyRow === record.id);
  });
  renderHistoryDetail(record);
}

function renderHistoryDetail(record: HistoryRecord) {
  const host = $("#history-detail") as HTMLDialogElement | null;
  if (!host) return;
  host.innerHTML = "";

  const date = new Date(record.finishedAtMs);
  const head = document.createElement("header");
  head.className = "detail-head";
  const heading = document.createElement("div");
  const title = document.createElement("h2");
  title.textContent = `${dayLabel(date)} ${timeLabel(date)}`;
  const meta = document.createElement("div");
  meta.className = "detail-meta";
  meta.textContent = [
    formatClipDuration(record.durationMs),
    `${record.charCount} 字`,
  ].filter(Boolean).join(" · ");
  heading.append(title, meta);

  const actions = document.createElement("div");
  actions.className = "detail-actions";
  if (record.text.trim()) {
    actions.appendChild(createHistoryMemoButton(record, "detail-action"));
    const copy = document.createElement("button");
    copy.type = "button";
    copy.className = "detail-action";
    copy.textContent = "复制文字";
    copy.addEventListener("click", () => void copyHistoryText(record.text, copy));
    actions.appendChild(copy);
  }
  const close = document.createElement("button");
  close.type = "button";
  close.className = "detail-close";
  close.setAttribute("aria-label", "关闭详情");
  close.textContent = "×";
  close.addEventListener("click", () => host.close());
  actions.appendChild(close);
  head.append(heading, actions);

  const content = document.createElement("div");
  content.className = "detail-content";

  if (record.audio && !record.audioMissing) {
    const player = document.createElement("div");
    player.className = "detail-player";
    const playerMain = document.createElement("div");
    playerMain.className = "detail-player-main";
    const play = document.createElement("button");
    play.type = "button";
    play.className = "detail-play";
    play.dataset.historyPlay = record.id;
    play.setAttribute("aria-label", "播放录音");
    play.textContent = "▶";
    play.addEventListener("click", () => void toggleHistoryPlayback(record.id));

    const timeline = document.createElement("div");
    timeline.className = "detail-timeline";
    const progress = document.createElement("input");
    progress.type = "range";
    progress.className = "detail-progress";
    progress.id = "detail-progress";
    progress.dataset.recordId = record.id;
    progress.min = "0";
    progress.max = String(Math.max(0.1, record.audio.durationMs / 1000));
    progress.step = "0.1";
    progress.value = "0";
    progress.setAttribute("aria-label", "录音播放进度");
    const times = document.createElement("div");
    times.className = "detail-times";
    const elapsed = document.createElement("span");
    elapsed.id = "detail-elapsed";
    elapsed.textContent = "0:00";
    const total = document.createElement("span");
    total.id = "detail-total";
    total.textContent = formatClipDuration(record.audio.durationMs);
    times.append(elapsed, total);
    timeline.append(progress, times);
    progress.addEventListener("input", () => {
      elapsed.textContent = formatPlaybackTime(Number(progress.value));
      if (historyPlayback?.recordId === record.id) {
        historyPlayback.audio.currentTime = Number(progress.value);
      }
    });
    progress.addEventListener("change", () => {
      void seekHistoryPlayback(record.id, Number(progress.value));
    });

    const speed = document.createElement("button");
    speed.type = "button";
    speed.className = "detail-speed";
    speed.id = "detail-speed";
    speed.textContent = `${historyPlaybackRate}×`;
    speed.setAttribute("aria-label", "切换播放速度");
    speed.addEventListener("click", cycleHistoryPlaybackRate);
    playerMain.append(play, timeline, speed);
    player.appendChild(playerMain);
    content.appendChild(player);
  } else {
    const noAudio = document.createElement("div");
    noAudio.className = "detail-no-audio";
    noAudio.textContent = record.audioMissing
      ? "录音文件已在本地录音文件夹中被删除或移动"
      : "这是一条旧版文字记录，没有关联的本地录音";
    content.appendChild(noAudio);
  }

  if (record.recordingError) {
    const recordingNotice = document.createElement("div");
    recordingNotice.className = "detail-no-audio";
    recordingNotice.textContent = `本地录音异常：${record.recordingError}`;
    content.appendChild(recordingNotice);
  }

  if (record.recognitionStatus === "retrying") {
    const recognitionNotice = document.createElement("div");
    recognitionNotice.className = "detail-no-audio retrying";
    recognitionNotice.textContent = "正在根据本地录音重新转写，完成后会自动更新这条记录。";
    content.appendChild(recognitionNotice);
  } else if (record.recognitionError) {
    const recognitionNotice = document.createElement("div");
    recognitionNotice.className = "detail-no-audio";
    recognitionNotice.textContent = `实时识别未完成：${record.recognitionError}`;
    content.appendChild(recognitionNotice);
  }

  const transcriptLabel = document.createElement("div");
  transcriptLabel.className = "detail-section-label";
  transcriptLabel.textContent = "听写文字";
  const transcript = document.createElement("div");
  transcript.className = "detail-transcript";
  transcript.textContent = record.text
    || (record.recognitionStatus === "retrying"
      ? "正在重新转写…"
      : "本次录音未生成听写文字。");
  content.append(transcriptLabel, transcript);

  const info = document.createElement("details");
  info.className = "detail-info";
  const infoSummary = document.createElement("summary");
  infoSummary.textContent = "记录信息";
  const infoGrid = document.createElement("dl");
  infoGrid.className = "detail-info-grid";
  const addInfo = (label: string, value: string) => {
    const term = document.createElement("dt");
    term.textContent = label;
    const description = document.createElement("dd");
    description.textContent = value;
    infoGrid.append(term, description);
  };
  addInfo("完成时间", date.toLocaleString("zh-CN"));
  const recognition = record.recognition;
  if (recognition?.localResult || recognition?.localOnly) {
    addInfo("识别", recognition.localOnly ? "仅本地" : "本地 · 有道 R2T2");
  } else if (recognition?.autoReason && ["completed", "noSpeech"].includes(record.recognitionStatus ?? "")) {
    addInfo("识别", "云端 · 豆包");
  }
  if (recognition?.autoReason && autoReasons[recognition.autoReason]) {
    addInfo("自动选择", autoReasons[recognition.autoReason]);
  }
  if (record.deliveryStatus && deliveryLabels[record.deliveryStatus]) {
    addInfo("听写结束时", deliveryLabels[record.deliveryStatus]);
  }
  addInfo("文字", `${record.charCount} 字`);
  if (record.audio && !record.audioMissing) {
    addInfo(
      "本地录音",
      `WAV · ${record.audio.sampleRateHz / 1000} kHz · ${formatFileSize(record.audio.sizeBytes)}`,
    );
  } else if (record.audioMissing) {
    addInfo("本地录音", "文件已被删除或移动");
  } else {
    addInfo("本地录音", "旧版记录未关联录音");
  }
  info.append(infoSummary, infoGrid);
  content.appendChild(info);

  const footer = document.createElement("div");
  footer.className = "detail-footer";
  const footerStart = document.createElement("div");
  if (record.audio && !record.audioMissing) {
    const reveal = document.createElement("button");
    reveal.type = "button";
    reveal.className = "detail-action";
    reveal.textContent = "显示录音文件";
    reveal.addEventListener("click", () => {
      reveal.disabled = true;
      void invoke("reveal_history_audio", { recordId: record.id })
        .catch((error) => showToast(String(error), "error"))
        .finally(() => (reveal.disabled = false));
    });
    footerStart.appendChild(reveal);
    if (canRetryHistoryRecognition(record)) {
      const retry = document.createElement("button");
      retry.type = "button";
      retry.className = "detail-action primary";
      retry.textContent = record.recognitionStatus === "retrying" ? "正在转写…" : "重新转写";
      retry.disabled = record.recognitionStatus === "retrying";
      retry.addEventListener("click", () => void retryHistoryRecognition(record.id, retry));
      footerStart.appendChild(retry);
    }
  }
  const remove = document.createElement("button");
  remove.type = "button";
  remove.className = "detail-action danger";
  remove.textContent = "删除这条记录";
  remove.addEventListener("click", () => void deleteHistoryRecord(record.id));
  footer.append(footerStart, remove);
  content.appendChild(footer);

  host.append(head, content);
  if (!host.open) host.showModal();
  syncPlaybackUi();
}

async function deleteHistoryRecord(recordId: string) {
  if (!window.confirm("删除这条应用内听写记录？本地录音文件会继续保留。")) return;
  if (historyPlayback?.recordId === recordId) stopHistoryPlayback();
  try {
    const data = await invoke<HistoryData>("delete_history_record", { recordId });
    const detail = $("#history-detail") as HTMLDialogElement | null;
    if (detail?.open) detail.close();
    selectedHistoryId = null;
    renderStats(data.stats);
    renderHistory(data.records);
    showToast("听写记录已删除", "success");
  } catch (error) {
    await refreshHistory();
    showToast(`删除失败：${String(error)}`, "error");
  }
}

function stopHistoryPlayback() {
  historyPlaybackLoadGeneration += 1;
  historyPlaybackLoadingId = null;
  if (historyPlayback) {
    historyPlayback.audio.pause();
    historyPlayback.audio.currentTime = 0;
    URL.revokeObjectURL(historyPlayback.objectUrl);
  }
  historyPlayback = null;
  syncPlaybackUi();
}

function syncPlaybackUi() {
  const activeId = historyPlayback?.recordId ?? null;
  const playing = !!historyPlayback && !historyPlayback.audio.paused;

  document.querySelectorAll<HTMLButtonElement>("[data-history-play]").forEach((button) => {
    const recordId = button.dataset.historyPlay ?? "";
    const current = recordId === activeId;
    const loading = recordId === historyPlaybackLoadingId;
    const detailButton = button.classList.contains("detail-play");
    button.disabled = loading;
    button.textContent = loading ? (detailButton ? "…" : "加载中") : current && playing
      ? (detailButton ? "Ⅱ" : "暂停")
      : (detailButton ? "▶" : "播放");
    button.setAttribute("aria-label", current && playing ? "暂停录音" : "播放录音");
  });

  document.querySelectorAll<HTMLElement>("[data-history-row]").forEach((row) => {
    row.classList.toggle("playing", row.dataset.historyRow === activeId && playing);
  });

  const progress = $("#detail-progress") as HTMLInputElement | null;
  if (progress) {
    const recordId = progress.dataset.recordId ?? "";
    const record = historyRecords.find((item) => item.id === recordId);
    const current = recordId === activeId;
    const fallbackDuration = (record?.audio?.durationMs ?? record?.durationMs ?? 0) / 1000;
    const audioDuration = current && Number.isFinite(historyPlayback?.audio.duration)
      ? historyPlayback?.audio.duration ?? fallbackDuration
      : fallbackDuration;
    progress.max = String(Math.max(0.1, audioDuration));
    progress.value = String(current ? historyPlayback?.audio.currentTime ?? 0 : 0);
    const elapsed = $("#detail-elapsed");
    if (elapsed) elapsed.textContent = formatPlaybackTime(Number(progress.value));
    const total = $("#detail-total");
    if (total) total.textContent = formatPlaybackTime(audioDuration);
  }

  const speed = $("#detail-speed");
  if (speed) speed.textContent = `${historyPlaybackRate}×`;
}

async function loadHistoryPlayback(recordId: string): Promise<HTMLAudioElement | null> {
  if (historyPlayback?.recordId === recordId) return historyPlayback.audio;
  stopHistoryPlayback();
  const loadGeneration = historyPlaybackLoadGeneration;
  historyPlaybackLoadingId = recordId;
  syncPlaybackUi();
  try {
    const wav = await invoke<ArrayBuffer>("get_history_audio", { recordId });
    if (loadGeneration !== historyPlaybackLoadGeneration) return null;
    const objectUrl = URL.createObjectURL(new Blob([wav], { type: "audio/wav" }));
    const audio = new Audio(objectUrl);
    audio.preload = "metadata";
    audio.playbackRate = historyPlaybackRate;
    historyPlayback = { recordId, audio, objectUrl };
    audio.addEventListener("play", syncPlaybackUi);
    audio.addEventListener("pause", syncPlaybackUi);
    audio.addEventListener("timeupdate", syncPlaybackUi);
    audio.addEventListener("loadedmetadata", syncPlaybackUi);
    audio.addEventListener("ratechange", syncPlaybackUi);
    audio.addEventListener("ended", stopHistoryPlayback, { once: true });
    audio.addEventListener(
      "error",
      () => {
        console.error("play history audio failed", audio.error);
        showToast("录音播放失败", "error");
        stopHistoryPlayback();
      },
      { once: true },
    );
    return audio;
  } catch (error) {
    if (loadGeneration !== historyPlaybackLoadGeneration) return null;
    console.error("load history audio failed", error);
    showToast(`录音加载失败：${String(error)}`, "error");
    return null;
  } finally {
    if (loadGeneration === historyPlaybackLoadGeneration) {
      historyPlaybackLoadingId = null;
      syncPlaybackUi();
    }
  }
}

async function toggleHistoryPlayback(recordId: string) {
  if (historyPlayback?.recordId === recordId) {
    if (historyPlayback.audio.paused) {
      try {
        await historyPlayback.audio.play();
      } catch (error) {
        console.error("resume history audio failed", error);
        showToast("录音播放失败", "error");
        stopHistoryPlayback();
      }
    } else {
      historyPlayback.audio.pause();
    }
    syncPlaybackUi();
    return;
  }

  const audio = await loadHistoryPlayback(recordId);
  if (!audio) return;
  try {
    await audio.play();
  } catch (error) {
    console.error("play history audio failed", error);
    showToast("录音播放失败", "error");
    stopHistoryPlayback();
  }
  syncPlaybackUi();
}

async function seekHistoryPlayback(recordId: string, seconds: number) {
  const audio = await loadHistoryPlayback(recordId);
  if (!audio) return;
  audio.currentTime = Math.max(0, Math.min(seconds, Number.isFinite(audio.duration) ? audio.duration : seconds));
  syncPlaybackUi();
}

function cycleHistoryPlaybackRate() {
  const rates = [1, 1.5, 2];
  const index = rates.indexOf(historyPlaybackRate);
  historyPlaybackRate = rates[(index + 1) % rates.length];
  if (historyPlayback) historyPlayback.audio.playbackRate = historyPlaybackRate;
  syncPlaybackUi();
}

/* ---------------- 词库 ---------------- */

async function refreshHotwords() {
  try {
    hotwords = await invoke<string[]>("get_hotwords");
    renderHotwords();
  } catch (error) {
    console.error("load hotwords failed", error);
  }
}

function renderHotwords() {
  const grid = $("#hotwords-grid");
  const count = $("#hotwords-count");
  if (count) count.textContent = `${hotwords.length}/${hotwordLimit()} 热词`;
  const textarea = $("#hotwords-input") as HTMLTextAreaElement | null;
  if (textarea) {
    textarea.placeholder = "每行一个热词，例如 Claude Code";
  }
  if (!grid) return;
  grid.innerHTML = "";

  const query = hotwordFilter.trim().toLowerCase();
  const list = query ? hotwords.filter((w) => w.toLowerCase().includes(query)) : hotwords;

  if (list.length === 0) {
    const empty = document.createElement("div");
    empty.className = "empty-hint";
    empty.style.gridColumn = "1 / -1";
    empty.textContent = query ? "没有匹配的热词" : "还没有热词，在上方输入框添加吧。";
    grid.appendChild(empty);
    return;
  }

  for (const word of list) {
    const card = document.createElement("div");
    card.className = "word-card";
    const label = document.createElement("span");
    label.textContent = word;
    const del = document.createElement("button");
    del.className = "word-del";
    del.title = "删除";
    del.textContent = "×";
    del.addEventListener("click", () => void removeHotword(word));
    card.append(label, del);
    grid.appendChild(card);
  }
}

function normalizeHotwordForEngine(word: string): string {
  return word.trim();
}

function parseHotwordInput(): string[] {
  const textarea = $("#hotwords-input") as HTMLTextAreaElement | null;
  if (!textarea) return [];
  return textarea.value
    .split("\n")
    .map((line) => normalizeHotwordForEngine(line))
    .filter(isValidHotword);
}

function syncEditorButtons() {
  const textarea = $("#hotwords-input") as HTMLTextAreaElement | null;
  const has = !!textarea && textarea.value.trim().length > 0;
  const save = $("#hotwords-save") as HTMLButtonElement | null;
  const clear = $("#hotwords-clear") as HTMLButtonElement | null;
  if (save) save.disabled = !has;
  if (clear) clear.disabled = !has;
}


async function persistHotwords(
  words: string[],
  opts?: { quiet?: boolean },
): Promise<SaveHotwordsResult> {
  const result = await invoke<SaveHotwordsResult>("save_hotwords", { words });
  hotwords = result.words;
  renderHotwords();
  if (!opts?.quiet) {
    try {
      const state = await invoke<UiState>("get_state");
      applyState(state);
    } catch {
      // ignore
    }
  }
  if (result.syncError) {
    console.warn("auto sync volc hotwords failed:", result.syncError);
    if (result.words.length === 0) {
      showToast("热词已清空；火山热词表不支持空表，云端旧表未清空。", "error");
    }
  }
  scheduleGlossarySync();
  return result;
}

async function saveHotwordsFromEditor() {
  const incoming = parseHotwordInput();
  if (incoming.length === 0) return;
  const merged = [...hotwords];
  for (const word of incoming) {
    if (!merged.includes(word)) merged.push(word);
  }
  try {
    await persistHotwords(merged.slice(0, hotwordLimit()));
    const textarea = $("#hotwords-input") as HTMLTextAreaElement | null;
    if (textarea) textarea.value = "";
    syncEditorButtons();
  } catch (error) {
    console.error("save hotwords failed", error);
    window.alert(`保存词库失败：${error}`);
  }
}


async function syncVolcHotwordTable() {
  const btn = $("#hotwords-sync-volc") as HTMLButtonElement | null;
  if (btn) btn.disabled = true;
  try {
    // 手动同步：先规范化保存（会自动同步一次），再强制再同步一次确保最新。
    const result = await invoke<SaveHotwordsResult>("save_hotwords", { words: hotwords });
    hotwords = result.words;
    renderHotwords();
    if (result.synced) {
      const state = await invoke<UiState>("get_state");
      applyState(state);
      window.alert(result.message || "已同步到火山识别热词表。");
      return;
    }
    const state = await invoke<UiState>("sync_volc_hotword_table");
    applyState(state);
    window.alert(state.status || "已同步到火山识别热词表。");
  } catch (error) {
    console.error("sync volc hotword table failed", error);
    window.alert(`同步失败：${error}`);
  } finally {
    if (btn) btn.disabled = false;
  }
}

/* ---------------- 词库文件批量导入 ---------------- */

/** 读取文件文本，自动识别 UTF-8 / GBK 编码。 */
async function readHotwordFile(file: File): Promise<string> {
  const buffer = await file.arrayBuffer();
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(buffer);
  } catch {
    // 中文环境常见的 GBK 编码降级（仅在 UTF-8 解码失败时使用）。
    return new TextDecoder("gbk").decode(buffer);
  }
}

/**
 * 按行解析词库文件：一行一个词。
 * 自动去掉 BOM、统一换行符、忽略空行，并把不符合官方规范的行单独挑出来。
 */
function parseHotwordFile(
  text: string,
): { valid: string[]; invalid: string[] } {
  const valid: string[] = [];
  const invalid: string[] = [];
  const normalized = text.replace(/\uFEFF/g, "").replace(/\r\n?/g, "\n");
  for (const raw of normalized.split("\n")) {
    const word = normalizeHotwordForEngine(raw);
    if (!word) continue; // 空行 / 纯空白行直接忽略
    if (isValidHotword(word)) valid.push(word);
    else invalid.push(word);
  }
  return { valid, invalid };
}

/** 从 txt 文件批量导入词库，与现有词去重合并后保存。 */
async function importHotwordsFromFile(file: File) {
  const text = await readHotwordFile(file);
  const { valid, invalid } = parseHotwordFile(text);
  if (valid.length === 0) {
    window.alert("文件中没有找到有效词条。请使用 txt 文件，每行一个词。");
    return;
  }

  const originalCount = hotwords.length;
  const merged = [...hotwords];
  let duplicate = 0;
  for (const word of valid) {
    if (!merged.includes(word)) merged.push(word);
    else duplicate += 1;
  }
  const limit = hotwordLimit();
  const overflow = Math.max(0, merged.length - limit);
  const finalWords = merged.slice(0, limit);

  const saveResult = await persistHotwords(finalWords);

  const added = Math.max(0, hotwords.length - originalCount);
  const messages: string[] = [`导入完成：新增 ${added} 条，共 ${hotwords.length}/${limit} 条。`];
  if (saveResult.message) {
    messages.push(`- ${saveResult.message}`);
  }
  if (invalid.length > 0) {
    const sample = invalid.slice(0, 10).join("、");
    const more = invalid.length > 10 ? ` 等 ${invalid.length} 条` : "";
    messages.push(`- ${invalid.length} 条不符合规范：${sample}${more}`);
  }
  if (duplicate > 0) {
    messages.push(`- ${duplicate} 条与已有词重复，已跳过。`);
  }
  if (overflow > 0) {
    messages.push(`- 超出热词上限（${limit} 条），最后 ${overflow} 条未导入。`);
  }
  window.alert(messages.join("\n"));
}

async function removeHotword(word: string) {
  try {
    await persistHotwords(hotwords.filter((w) => w !== word));
  } catch (error) {
    console.error("remove hotword failed", error);
  }
}


/* ---------------- 替换词（用户手动配置） ---------------- */

async function refreshReplacements() {
  try {
    replacements = await invoke<ReplacementRule[]>("get_replacements");
    renderReplacements();
  } catch (error) {
    console.error("load replacements failed", error);
  }
}

function renderReplacements() {
  const grid = $("#replacements-grid");
  const count = $("#replacements-count");
  if (count) count.textContent = `${replacements.length} 条`;
  if (!grid) return;
  grid.innerHTML = "";
  const query = replacementFilter.trim().toLowerCase();
  const list = query
    ? replacements.filter(
        (r) =>
          r.from.toLowerCase().includes(query) ||
          r.to.toLowerCase().includes(query),
      )
    : replacements;
  if (list.length === 0) {
    const empty = document.createElement("div");
    empty.className = "empty-hint";
    empty.style.gridColumn = "1 / -1";
    empty.textContent = query
      ? "没有匹配的替换词"
      : "还没有替换词，在上方填写识别结果和正确写法吧。";
    grid.appendChild(empty);
    return;
  }
  for (const rule of list) {
    const card = document.createElement("div");
    card.className = "word-card replacement-card";
    const body = document.createElement("div");
    const from = document.createElement("div");
    from.className = "rep-from";
    from.textContent = rule.from;
    const to = document.createElement("div");
    to.className = "rep-to";
    to.textContent = rule.to;
    body.append(from, to);
    const actions = document.createElement("div");
    actions.className = "word-actions";
    const edit = document.createElement("button");
    edit.className = "word-edit";
    edit.type = "button";
    edit.title = "编辑";
    edit.setAttribute("aria-label", `编辑替换词：${rule.from}`);
    edit.textContent = "编辑";
    edit.addEventListener("click", () => startReplacementEdit(rule));
    const del = document.createElement("button");
    del.className = "word-del";
    del.type = "button";
    del.title = "删除";
    del.setAttribute("aria-label", `删除替换词：${rule.from}`);
    del.textContent = "×";
    del.addEventListener("click", () => void removeReplacement(rule.from));
    actions.append(edit, del);
    card.append(body, actions);
    grid.appendChild(card);
  }
}

function replacementSourceKey(value: string): string {
  return value.trim().toLowerCase();
}

function replacementInputs() {
  return {
    from: $("#replacement-from") as HTMLInputElement | null,
    to: $("#replacement-to") as HTMLInputElement | null,
  };
}

function setReplacementFormError(message = "") {
  const error = $("#replacement-form-error");
  if (!error) return;
  error.textContent = message;
  error.classList.toggle("hidden", !message);
}

function syncReplacementEditorButtons() {
  const inputs = replacementInputs();
  const complete = !!inputs.from?.value.trim() && !!inputs.to?.value.trim();
  const save = $("#replacements-save") as HTMLButtonElement | null;
  if (save) save.disabled = !complete;
  if (complete) setReplacementFormError();
}

function resetReplacementEditor() {
  const inputs = replacementInputs();
  if (inputs.from) inputs.from.value = "";
  if (inputs.to) inputs.to.value = "";
  editingReplacementSource = null;
  const title = $("#replacement-form-title");
  const save = $("#replacements-save") as HTMLButtonElement | null;
  const cancel = $("#replacement-cancel");
  if (title) title.textContent = "添加替换词";
  if (save) save.textContent = "添加替换词";
  cancel?.classList.add("hidden");
  setReplacementFormError();
  syncReplacementEditorButtons();
}

function startReplacementEdit(rule: ReplacementRule) {
  const inputs = replacementInputs();
  if (!inputs.from || !inputs.to) return;
  editingReplacementSource = rule.from;
  inputs.from.value = rule.from;
  inputs.to.value = rule.to;
  const title = $("#replacement-form-title");
  const save = $("#replacements-save") as HTMLButtonElement | null;
  if (title) title.textContent = "编辑替换词";
  if (save) save.textContent = "保存修改";
  $("#replacement-cancel")?.classList.remove("hidden");
  setReplacementFormError();
  syncReplacementEditorButtons();
  $("#replacement-form")?.scrollIntoView({ behavior: "smooth", block: "nearest" });
  inputs.from.focus();
  inputs.from.select();
}

async function persistReplacements(rules: ReplacementRule[]) {
  const result = await invoke<SaveHotwordsResult>("save_replacements", { rules });
  // 重新读取规范化后的规则
  await refreshReplacements();
  try {
    const state = await invoke<UiState>("get_state");
    applyState(state);
  } catch {
    // ignore
  }
  if (result.syncError) {
    console.warn("auto sync replacements failed:", result.syncError);
  }
  scheduleGlossarySync();
  return result;
}

async function saveReplacementFromEditor() {
  const inputs = replacementInputs();
  const from = inputs.from?.value.trim() ?? "";
  const to = inputs.to?.value.trim() ?? "";
  if (!from || !to) {
    setReplacementFormError("请把“识别结果”和“替换为”都填写完整。");
    (from ? inputs.to : inputs.from)?.focus();
    return;
  }

  const wasEditing = editingReplacementSource !== null;
  const merged = [...replacements];
  if (editingReplacementSource !== null) {
    const originalKey = replacementSourceKey(editingReplacementSource);
    const originalIndex = merged.findIndex(
      (rule) => replacementSourceKey(rule.from) === originalKey,
    );
    if (originalIndex >= 0) merged.splice(originalIndex, 1);
  }

  const sourceKey = replacementSourceKey(from);
  const existingIndex = merged.findIndex(
    (rule) => replacementSourceKey(rule.from) === sourceKey,
  );
  if (existingIndex >= 0) {
    // 匹配本身忽略大小写：保留首次录入的展示写法，只更新替换目标。
    merged[existingIndex] = { from: merged[existingIndex].from, to };
  } else {
    merged.push({ from, to });
  }

  try {
    await persistReplacements(merged);
    resetReplacementEditor();
    showToast(wasEditing || existingIndex >= 0 ? "替换词已更新" : "替换词已添加", "success");
  } catch (error) {
    console.error("save replacements failed", error);
    setReplacementFormError(`保存失败：${error instanceof Error ? error.message : String(error)}`);
  }
}

async function removeReplacement(from: string) {
  try {
    await persistReplacements(replacements.filter((r) => r.from !== from));
  } catch (error) {
    console.error("remove replacement failed", error);
  }
}

/* ---------------- 设置弹窗 ---------------- */

let modelStatus: ModelStatus | null = null;
let modelError = "";
let pendingModelAction = false;
let savingRecognition = false;
let statusTimer: number | undefined;

function autoPreferenceHint(preference: AutoPreference, installed: boolean, hasKey: boolean) {
  if (!hasKey) return installed ? "未连接豆包，使用本地识别" : "下载离线模型或连接豆包即可听写";
  if (!installed) return preference === "cloud"
    ? "当前使用豆包，下载离线模型后可在断网时接管"
    : "当前使用豆包，下载离线模型后优先使用本地";
  return preference === "cloud"
    ? "每次优先使用豆包，断网或识别失败时转为本地"
    : "使用本地识别，电脑繁忙时使用豆包";
}

function renderRecognitionMode() {
  if (!currentState || !modelStatus) return;
  const { supported, installed, downloading, bytes, total } = modelStatus;
  const mode = currentState.recognitionMode;
  const locked = savingRecognition || !["idle", "error"].includes(currentState.phase);
  $("#recognition-mode-row")?.classList.toggle("hidden", !supported && mode !== "local");
  $("#auto-preference-row")?.classList.toggle("hidden", !supported || mode !== "auto");
  $("#offline-model-row")?.classList.toggle("hidden", !supported);
  $("#cloud-credential-row")?.classList.toggle("hidden", mode === "local");
  for (const id of ["#semantic-smoothing", "#silence-ms"]) {
    $(id)?.closest(".set-row")?.classList.toggle("hidden", mode === "local");
  }
  const hint = $("#recognition-mode-hint");
  if (hint) {
    hint.textContent = mode === "local"
      ? installed ? "听写音频仅在本机处理" : "离线模型不可用，仅保存录音"
      : mode === "cloud" ? "通过豆包识别，断网时保留录音" : "";
  }
  const preferenceHint = $("#auto-preference-hint");
  if (preferenceHint) {
    preferenceHint.textContent = autoPreferenceHint(currentState.autoPreference, installed, currentState.hasVolcApiKey);
  }
  for (const el of document.querySelectorAll<HTMLButtonElement>("[data-asr-mode]")) {
    el.setAttribute("aria-pressed", String(el.dataset.asrMode === mode));
    el.disabled = locked || (el.dataset.asrMode === "local" && !installed);
    el.title = el.disabled && el.dataset.asrMode === "local" && !installed ? "需先下载离线模型" : "";
  }
  for (const el of document.querySelectorAll<HTMLButtonElement>("[data-auto-preference]")) {
    el.setAttribute("aria-pressed", String(el.dataset.autoPreference === currentState.autoPreference));
    el.disabled = locked || mode !== "auto" || !supported;
  }
  const action = $("#offline-model-action") as HTMLButtonElement | null;
  const status = $("#offline-model-status");
  const verifying = downloading && bytes === total;
  if (action) {
    action.disabled = verifying || (pendingModelAction && !downloading);
    action.textContent = downloading ? "暂停" : installed ? "验证" : bytes > 0 ? "继续下载" : "下载";
  }
  if (status) {
    status.classList.toggle("warn", Boolean(modelError));
    status.textContent = modelError || (verifying ? "正在校验" : downloading
      ? Math.floor(100 * bytes / total) + "%" : pendingModelAction ? "正在准备" : installed
      ? "已安装" : bytes > 0 ? "已暂停" : "");
  }
}

async function checkModelStatus() {
  if (statusTimer !== undefined) window.clearTimeout(statusTimer);
  try {
    modelStatus = await invoke<ModelStatus>("local_model_status");
    renderRecognitionMode();
    if (modelStatus.downloading || pendingModelAction) {
      statusTimer = window.setTimeout(() => void checkModelStatus(), 600);
    }
  } catch (error) { console.error("offline model status", error); }
}

async function modelAction() {
  if (!modelStatus) return;
  modelError = "";
  if (modelStatus.downloading) {
    await invoke("pause_local_download");
    return;
  }
  if (pendingModelAction) return;
  const verify = modelStatus.installed;
  if (!verify && !modelStatus.bytes && !window.confirm("下载约 2.48 GB 的离线模型并接受有道模型使用许可？")) return;
  pendingModelAction = true;
  renderRecognitionMode();
  try {
    const work = invoke(verify ? "verify_local_model" : "download_local_model");
    void checkModelStatus();
    await work;
    showToast(verify ? "本地识别可用" : "离线模型已安装", "success");
  } catch (error) {
    if (!String(error).includes("已暂停")) {
      modelError = verify ? "验证失败" : "下载中断";
      showToast(String(error), "error");
    }
  } finally {
    pendingModelAction = false;
    await checkModelStatus();
  }
}

function openSettings() {
  void checkModelStatus();
  credentialEditorOpen = !currentState?.hasVolcApiKey;
  if (currentState) applyState(currentState);
  $("#settings-modal")?.classList.remove("hidden");
  void refreshMicDevices();
  if (micDeviceRefreshTimer) window.clearInterval(micDeviceRefreshTimer);
  micDeviceRefreshTimer = window.setInterval(() => {
    if (!currentState?.micTesting && ["idle", "error"].includes(currentState?.phase || "")) {
      void refreshMicDevices();
    }
  }, 2000);
}

function closeSettings() {
  if (currentState?.micTesting && !$("#settings-modal")?.classList.contains("hidden")) {
    void stopMicTest();
  }
  if (micDeviceRefreshTimer) {
    window.clearInterval(micDeviceRefreshTimer);
    micDeviceRefreshTimer = undefined;
  }
  if (recordingShortcut) stopRecording();
  credentialEditorOpen = false;
  const input = $("#volc-api-key") as HTMLInputElement | null;
  if (input) input.value = "";
  $("#settings-modal")?.classList.add("hidden");
}

/** 两个可录制快捷键共用一套录制流程，靠这张表区分按钮、错误位和保存命令。 */
const SHORTCUT_TARGETS = {
  dictation: {
    button: "#shortcut-btn",
    error: "#shortcut-error",
    fallback: "Alt+Space",
    command: "update_shortcut",
    // 「存入待办」允许留空表示关闭，听写快捷键不允许。
    clearable: false,
  },
  capture: {
    button: "#capture-shortcut-btn",
    error: "#capture-shortcut-error",
    fallback: "CommandOrControl+Shift+M",
    command: "update_capture_shortcut",
    clearable: true,
  },
} as const;

type ShortcutTarget = keyof typeof SHORTCUT_TARGETS;

function shortcutButton(target: ShortcutTarget): HTMLButtonElement | null {
  return $(SHORTCUT_TARGETS[target].button);
}

function currentShortcutLabel(target: ShortcutTarget): string {
  const config = SHORTCUT_TARGETS[target];
  const configured = target === "dictation" ? currentState?.shortcut : currentState?.captureShortcut;
  return formatShortcut(configured || config.fallback);
}

function showShortcutError(target: ShortcutTarget, message: string) {
  const el = $(SHORTCUT_TARGETS[target].error);
  if (el) {
    el.textContent = message;
    el.classList.remove("hidden");
  }
}

function hideShortcutError(target: ShortcutTarget) {
  $(SHORTCUT_TARGETS[target].error)?.classList.add("hidden");
}

function startRecording(target: ShortcutTarget) {
  recordingShortcut = target;
  hideShortcutError(target);
  void invoke("start_shortcut_recording").catch((error) =>
    console.error("start native shortcut recording failed", error),
  );
  const btn = shortcutButton(target);
  if (btn) {
    btn.classList.add("recording");
    btn.textContent = "按下快捷键（Esc 取消）";
  }
}

function stopRecording() {
  const target = recordingShortcut;
  recordingShortcut = null;
  void invoke("cancel_shortcut_recording").catch((error) =>
    console.error("cancel native shortcut recording failed", error),
  );
  if (!target) return;
  const btn = shortcutButton(target);
  if (btn) {
    btn.classList.remove("recording");
    btn.textContent = currentShortcutLabel(target);
  }
}

function acceleratorFromEvent(e: KeyboardEvent): string | null {
  const mods: string[] = [];
  if (e.ctrlKey) mods.push("Control");
  if (e.altKey) mods.push("Alt");
  if (e.shiftKey) mods.push("Shift");
  // ⌘ 写成 Super：全局快捷键插件不认 Meta，写成 Meta 会让录制结果被判为格式无效。
  if (e.metaKey) mods.push("Super");

  const code = e.code;
  let key: string | null = null;
  if (code === "Space") key = "Space";
  else if (/^Key[A-Z]$/.test(code)) key = code.slice(3);
  else if (/^Digit[0-9]$/.test(code)) key = code.slice(5);
  else if (/^F([1-9]|1[0-2])$/.test(code)) key = code;
  else if (code === "ArrowLeft") key = "Left";
  else if (code === "ArrowRight") key = "Right";
  else if (code === "ArrowUp") key = "Up";
  else if (code === "ArrowDown") key = "Down";
  else if (code === "Minus") key = "-";
  else if (code === "Equal") key = "Equal";
  else if (code === "Comma") key = ",";
  else if (code === "Period") key = ".";
  else if (code === "Semicolon") key = ";";
  else if (code === "Quote") key = "'";
  else if (code === "BracketLeft") key = "[";
  else if (code === "BracketRight") key = "]";
  else if (code === "Backquote") key = "`";
  else if (code === "Enter") key = "Enter";
  else if (code === "Tab") key = "Tab";

  if (!key) return null; // 只按了修饰键，继续等待
  if (mods.length === 0 && !/^F([1-9]|1[0-2])$/.test(key)) return "";
  return [...mods, key].join("+");
}

function onRecordKeydown(e: KeyboardEvent) {
  const target = recordingShortcut;
  if (!target) return;
  e.preventDefault();
  e.stopPropagation();
  if (e.key === "Escape") {
    stopRecording();
    return;
  }
  // Backspace 关掉「存入待办」快捷键；听写快捷键不能为空。
  if (SHORTCUT_TARGETS[target].clearable && (e.key === "Backspace" || e.key === "Delete")) {
    stopRecording();
    saveShortcut(target, "");
    return;
  }
  const accelerator = acceleratorFromEvent(e);
  if (accelerator === null) return;
  stopRecording();
  if (accelerator === "") {
    showShortcutError(target, "请至少包含一个修饰键（Fn / ⌘ / ⌥ / ⌃ / ⇧），或单独使用 F1–F12。");
    return;
  }
  saveShortcut(target, accelerator);
}

function saveShortcut(target: ShortcutTarget, accelerator: string) {
  invoke<UiState>(SHORTCUT_TARGETS[target].command, { shortcut: accelerator })
    .then((state) => applyState(state))
    .catch((error) =>
      showShortcutError(target, error instanceof Error ? error.message : String(error)),
    );
}

type ShortcutCaptureEvent = { accelerator: string; error: string };

function onNativeShortcutCaptured(payload: ShortcutCaptureEvent) {
  const target = recordingShortcut;
  if (!target) return;
  stopRecording();
  if (payload.error) {
    showShortcutError(target, payload.error);
    return;
  }
  if (payload.accelerator) saveShortcut(target, payload.accelerator);
}

/* ---------------- 命令调用 ---------------- */

async function refreshState() {
  const state = await invoke<UiState>("get_state");
  applyState(state);
}

async function toggleDictation() {
  try {
    // 与全局快捷键共用后端状态事件，避免较早的命令回包把界面改回上一轮。
    await invoke("toggle_dictation");
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    renderDictationError(message);
  }
}

async function openExternalLink(url: string) {
  try {
    await invoke("open_external_url", { url });
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    window.alert(`无法打开链接：${message}`);
  }
}

async function saveVolcSettings() {
  const apiKey = (($("#volc-api-key") as HTMLInputElement | null)?.value ?? "").trim();
  const resourceId = (($("#volc-resource-id") as HTMLInputElement | null)?.value ?? "").trim();
  const boostingTableId = (($("#volc-table-id") as HTMLInputElement | null)?.value ?? "").trim();
  if (!apiKey) {
    setVolcConnectionStatus("#volc-connection-status", "请先粘贴豆包语音 API Key。", "warn");
    return;
  }
  const button = $("#save-volc-btn") as HTMLButtonElement | null;
  const originalLabel = button?.textContent || "验证并保存";
  if (button) {
    button.disabled = true;
    button.textContent = "验证中…";
  }
  setVolcConnectionStatus(
    "#volc-connection-status",
    "正在验证服务并安全保存 API Key…",
    "testing",
  );
  try {
    const state = await invoke<UiState>("save_volc_settings", {
      apiKey,
      resourceId,
      boostingTableId,
    });
    credentialEditorOpen = false;
    applyState(state);
    const input = $("#volc-api-key") as HTMLInputElement | null;
    if (input) input.value = "";
    setVolcConnectionStatus("#volc-connection-status", "✓ 验证通过并已安全保存。", "ok");
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    await refreshState().catch((stateError) =>
      console.error("refresh failed saved credential status failed", stateError),
    );
    setVolcConnectionStatus("#volc-connection-status", message, "warn");
  } finally {
    if (button) {
      button.disabled = false;
      button.textContent = originalLabel;
    }
  }
}

function setVolcCredentialEditor(open: boolean) {
  credentialEditorOpen = open;
  clearVolcConnectionStatus("#volc-connection-status");
  if (!open) {
    const input = $("#volc-api-key") as HTMLInputElement | null;
    if (input) input.value = "";
  }
  if (currentState) applyState(currentState);
  if (open) {
    window.setTimeout(() => ($("#volc-api-key") as HTMLInputElement | null)?.focus(), 0);
  }
}

async function removeVolcApiKey() {
  if (!window.confirm("移除豆包语音 API Key 后将无法继续听写。确定移除吗？")) return;
  try {
    const state = await invoke<UiState>("remove_volc_api_key");
    credentialEditorOpen = true;
    applyState(state);
    setVolcConnectionStatus(
      "#volc-connection-status",
      "豆包语音 API Key 已移除。",
      "warn",
    );
  } catch (error) {
    setVolcConnectionStatus(
      "#volc-connection-status",
      error instanceof Error ? error.message : String(error),
      "warn",
    );
  }
}

type VolcConnectionTestOptions = {
  inputSelector: string;
  resourceSelector?: string;
  statusSelector: string;
  buttonSelector: string;
};

function setVolcConnectionStatus(
  selector: string,
  message: string,
  kind: "testing" | "ok" | "warn",
) {
  const status = $(selector);
  if (!status) return;
  status.className = `connection-test-status ${kind}`;
  status.textContent = message;
}

function clearVolcConnectionStatus(selector: string) {
  const status = $(selector);
  if (!status) return;
  status.className = "connection-test-status";
  status.textContent = "";
}

async function testVolcConnection(options: VolcConnectionTestOptions): Promise<boolean> {
  const input = $(options.inputSelector) as HTMLInputElement | null;
  const resourceInput = options.resourceSelector
    ? ($(options.resourceSelector) as HTMLInputElement | null)
    : null;
  const button = $(options.buttonSelector) as HTMLButtonElement | null;
  const apiKey = (input?.value ?? "").trim();
  const resourceId = (resourceInput?.value || currentState?.volcResourceId || "").trim();
  const originalLabel = button?.textContent || "验证";

  if (button) {
    button.disabled = true;
    button.textContent = "验证中…";
  }
  setVolcConnectionStatus(
    options.statusSelector,
    "正在验证豆包语音服务连接…",
    "testing",
  );

  try {
    const message = await invoke<string>("test_volc_connection", { apiKey, resourceId });
    await refreshState().catch((error) => console.error("refresh credential status failed", error));
    setVolcConnectionStatus(options.statusSelector, `✓ ${message}`, "ok");
    return true;
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    await refreshState().catch((stateError) =>
      console.error("refresh failed credential status failed", stateError),
    );
    setVolcConnectionStatus(options.statusSelector, message, "warn");
    return false;
  } finally {
    if (button) {
      button.disabled = false;
      button.textContent = originalLabel;
    }
  }
}

async function onGainChanged() {
  const gain = Number(($("#gain-db") as HTMLInputElement | null)?.value || 0);
  const gainLabel = $("#gain-db-label");
  if (gainLabel) gainLabel.textContent = gain > 0 ? `增强 +${gain} dB` : "默认";
  try {
    const state = await invoke<UiState>("set_input_gain", { gainDb: gain });
    applyState(state);
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    window.alert(message);
    if (currentState) applyState(currentState);
  }
}

async function setHistoryTextSize(size: string) {
  try {
    const state = await invoke<UiState>("set_history_text_size", { size });
    applyState(state);
  } catch (error) {
    console.error("set history text size failed", error);
    if (currentState) applyState(currentState);
  }
}

async function resetOverlayPosition() {
  const button = $("#reset-overlay-position") as HTMLButtonElement | null;
  const originalLabel = button?.textContent || "移到屏幕中央";
  if (button) {
    button.disabled = true;
    button.textContent = "正在移动…";
  }
  try {
    await invoke("reset_overlay_position");
    showToast("实时预览胶囊已移到屏幕中央", "success");
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    showToast(`移动失败：${message}`, "error");
  } finally {
    if (button) {
      button.disabled = false;
      button.textContent = originalLabel;
    }
  }
}

async function saveRecognitionOptions() {
  const semanticPunctuationEnabled =
    ($("#semantic-punctuation") as HTMLInputElement | null)?.checked ?? true;
  const semanticSmoothingEnabled =
    ($("#semantic-smoothing") as HTMLInputElement | null)?.checked ?? false;
  const maxSentenceSilenceMs = Number(
    ($("#silence-ms") as HTMLSelectElement | null)?.value || 0,
  );
  try {
    const state = await invoke<UiState>("update_recognition_options", {
      semanticPunctuationEnabled,
      semanticSmoothingEnabled,
      maxSentenceSilenceMs,
    });
    applyState(state);
  } catch (error) {
    window.alert(error instanceof Error ? error.message : String(error));
    if (currentState) applyState(currentState);
  }
}

async function onMicChanged() {
  const deviceId = ($("#mic-select") as HTMLSelectElement | null)?.value ?? "";
  try {
    const state = await invoke<UiState>("set_input_device", { deviceId });
    applyState(state);
  } catch (error) {
    console.error("set mic failed", error);
    showToast(`切换麦克风失败：${error instanceof Error ? error.message : String(error)}`, "error");
    ($("#mic-select") as HTMLSelectElement | null)?.blur();
    if (currentState) applyState(currentState);
  }
}

async function startMicTest() {
  const onboardingVisible = !$("#onboarding")?.classList.contains("hidden");
  if (onboardingVisible) {
    setOnboardingMicHint(
      onboardingMicNeedsManualRecovery
        ? "正在重新检测麦克风权限…"
        : "正在请求麦克风权限，请在系统弹窗中选择「允许」。",
      "warn",
    );
    // 在 macOS 弹出授权对话框之前显示权限说明。
    await waitForNextPaint();
  }
  try {
    const state = await invoke<UiState | null>("start_mic_test");
    if (!state?.micTesting) return;
    onboardingMicVerified = true;
    onboardingMicNeedsManualRecovery = false;
    applyState(state);
    if (onboardingVisible) {
      setOnboardingMicHint("✓ 麦克风已授权。对着麦克风说话，确认音量条会跳动。", "ok");
    }
  } catch (error) {
    onboardingMicVerified = false;
    console.error("mic test failed", error);
    const message = error instanceof Error ? error.message : String(error);
    try {
      const permissions = await invoke<PermissionStatus>("get_permissions");
      onboardingMicNeedsManualRecovery = !permissions.microphone;
    } catch (permissionError) {
      console.error("read microphone permission after test failure failed", permissionError);
      onboardingMicNeedsManualRecovery =
        message.includes("已被拒绝") ||
        message.includes("系统限制") ||
        message.includes("尚未授权");
    }
    if (onboardingMicNeedsManualRecovery) {
      try {
        applyState(await invoke<UiState>("get_state"));
        onboardingMicNeedsManualRecovery = true;
      } catch (stateError) {
        console.error("refresh state after microphone denial failed", stateError);
      }
    }
    const onboardingNowVisible = !$("#onboarding")?.classList.contains("hidden");
    if (onboardingVisible || onboardingNowVisible) {
      updateOnboardingNextLabel();
      if (currentState) applyMicUi(currentState);
      setOnboardingMicHint(
        onboardingMicNeedsManualRecovery
          ? `未能使用麦克风：${message} 请点击「打开麦克风设置」，手动开启 JackVoice 后再回来重新检测。`
          : `未能使用麦克风：${message}`,
        "warn",
      );
    } else {
      window.alert(`未能使用麦克风：${message}`);
    }
  }
}

function setOnboardingMicHint(message: string, tone: "ok" | "warn") {
  const hint = $("#ob-mic-hint");
  if (!hint) return;
  hint.className = `ob-hint ${tone}`;
  hint.textContent = message;
}

function waitForNextPaint(): Promise<void> {
  return new Promise((resolve) => {
    window.requestAnimationFrame(() => window.requestAnimationFrame(() => resolve()));
  });
}

async function stopMicTest() {
  try {
    const state = await invoke<UiState>("stop_mic_test");
    applyState(state);
  } catch (error) {
    console.error("stop mic test failed", error);
  }
}

async function setLaunchAtLogin(enabled: boolean) {
  try {
    const state = await invoke<UiState>("set_launch_at_login", { enabled });
    applyState(state);
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    window.alert(message);
    const toggle = $("#autostart-toggle") as HTMLInputElement | null;
    if (toggle) toggle.checked = !enabled;
  }
}

async function setMuteSystemAudioDuringDictation(enabled: boolean) {
  try {
    const state = await invoke<UiState>("set_mute_system_audio_during_dictation", { enabled });
    applyState(state);
    showToast(enabled ? "已开启听写时自动静音" : "已关闭听写时自动静音", "success");
  } catch (error) {
    window.alert(error instanceof Error ? error.message : String(error));
    if (currentState) applyState(currentState);
  }
}

/* ---------------- 首次启动引导（Onboarding） ---------------- */

const OB_STEP_COUNT = 6;
let obStep = 0;
let obBound = false;

function updateOnboardingNextLabel() {
  const next = $("#ob-next") as HTMLButtonElement | null;
  if (!next) return;
  next.disabled =
    (obStep === 1 && !onboardingMicVerified) ||
    (obStep === 2 && !onboardingAccessibilityGranted);
  if (obStep === OB_STEP_COUNT - 1) {
    next.textContent = "开始使用";
  } else if (
    obStep === 4 &&
    (currentState?.volcCredentialStatus !== "verified" || !!currentState.volcCredentialWarning)
  ) {
    next.textContent = "暂时跳过";
  } else {
    next.textContent = "下一步";
  }
}

function renderOnboardingCompletion(state: UiState) {
  const title = $("#ob-complete-title");
  const copy = $("#ob-complete-copy");
  const detail = $("#ob-complete-detail");
  if (modelStatus?.installed && state.recognitionMode !== "cloud") {
    if (title) title.textContent = "本地识别已就绪";
    if (copy) copy.textContent = "现在可以离线听写。";
    if (detail) {
      const automatic = state.recognitionMode === "auto" && state.hasVolcApiKey;
      detail.textContent = !automatic ? "听写音频与文字保存在本机。"
        : state.autoPreference === "cloud" ? "优先将音频发送至豆包，断网或识别失败时转为本地。"
        : "优先使用本地识别，电脑繁忙时会将本轮音频发送至豆包。";
    }
  } else if (state.volcCredentialStatus === "verified" && !state.volcCredentialWarning) {
    if (title) title.textContent = "准备就绪";
    if (copy) copy.innerHTML = "现在按下 <kbd class=\"shortcut\">⌥ + Space</kbd> 开始语音输入；说完再按一次结束，文字会自动插入。";
    if (detail) detail.textContent = "麦克风、实时识别和自动插入均已配置。";
  } else {
    if (title) title.textContent = "本地录音已就绪";
    if (copy) copy.textContent = "你现在可以使用快捷键开始本地录音，录音会永久保存在本机。";
    if (detail) detail.textContent = state.hasVolcApiKey
      ? "API Key 已配置但尚未验证可用；验证通过后即可生成并自动插入识别文字。"
      : "可在设置中连接豆包或下载离线模型。";
  }
}

function goObStep(n: number) {
  obStep = Math.max(0, Math.min(OB_STEP_COUNT - 1, n));
  document.querySelectorAll<HTMLElement>(".ob-pane").forEach((pane) => {
    pane.classList.toggle("active", pane.dataset.pane === String(obStep));
  });
  document.querySelectorAll<HTMLElement>(".ob-dot").forEach((dot) => {
    const idx = Number(dot.dataset.dot);
    dot.classList.toggle("active", idx === obStep);
    dot.classList.toggle("done", idx < obStep);
  });
  const label = $("#ob-step-label");
  if (label) label.textContent = `${obStep + 1} / ${OB_STEP_COUNT}`;
  const back = $("#ob-back") as HTMLButtonElement | null;
  if (back) back.disabled = obStep === 0;
  updateOnboardingNextLabel();
  if (obStep === 2) void refreshAccessibilityStatus();
  if (obStep === 5 && currentState) renderOnboardingCompletion(currentState);
}

/** Lazily populate the microphone dropdown in the regular settings view.
 *  Onboarding deliberately waits for the explicit "测试麦克风" action. */
async function refreshMicDevices() {
  if (micDeviceRefreshInFlight) return;
  micDeviceRefreshInFlight = true;
  try {
    const state = await invoke<UiState>("list_input_devices");
    applyState(state);
  } catch (error) {
    console.error("list input devices failed", error);
  } finally {
    micDeviceRefreshInFlight = false;
  }
}

async function refreshAccessibilityStatus() {
  try {
    const granted = await invoke<boolean>("check_accessibility_permission");
    renderAccessibilityStatus(granted);
  } catch (error) {
    console.error("check permissions failed", error);
  }
}

function renderAccessibilityStatus(granted: boolean) {
  onboardingAccessibilityGranted = granted;
  updateOnboardingNextLabel();
  const status = $("#ob-access-status");
  if (!status) return;
  if (granted) {
    status.className = "ob-status ok";
    status.textContent = "✓ 辅助功能已授权，识别结果可自动插入。";
  } else {
    status.className = "ob-status warn";
    status.textContent =
      "尚未授权：辅助功能是必需权限。请在系统设置中打开 JackVoice 的开关，然后点「我已开启，重新检测」。";
  }
}

function bindOnboarding() {
  if (obBound) return;
  obBound = true;

  $("#ob-next")?.addEventListener("click", async () => {
    if (obStep === 1) {
      if (!onboardingMicVerified) {
        setOnboardingMicHint("请先点击「测试麦克风」，确认 JackVoice 能够正常录音后再继续。", "warn");
        return;
      }
      if (currentState?.micTesting) await stopMicTest();
    }
    if (obStep === 2 && !onboardingAccessibilityGranted) {
      const status = $("#ob-access-status");
      if (status) {
        status.className = "ob-status warn";
        status.textContent =
          "请先开启辅助功能权限，并点击「我已开启，重新检测」；此权限是使用 JackVoice 的必要条件。";
      }
      return;
    }
    if (obStep === 3) {
      const confirmed = ($("#ob-privacy-confirm") as HTMLInputElement | null)?.checked ?? false;
      const error = $("#ob-privacy-error");
      error?.classList.toggle("hidden", confirmed);
      if (!confirmed) return;
    }
    if (obStep < OB_STEP_COUNT - 1) {
      goObStep(obStep + 1);
      return;
    }
    if (currentState?.micTesting) await stopMicTest();
    try {
      const privacyConfirmed =
        ($("#ob-privacy-confirm") as HTMLInputElement | null)?.checked ?? false;
      const state = await invoke<UiState>("complete_onboarding", { privacyConfirmed });
      $("#ob-complete-error")?.classList.add("hidden");
      applyState(state);
    } catch (error) {
      console.error("complete onboarding failed", error);
      const message = error instanceof Error ? error.message : String(error);
      const errorElement = $("#ob-complete-error");
      if (errorElement) {
        errorElement.textContent = message;
        errorElement.classList.remove("hidden");
      }
    }
  });

  $("#ob-back")?.addEventListener("click", () => goObStep(obStep - 1));

  $("#ob-mic-test-btn")?.addEventListener("click", () => void startMicTest());
  $("#ob-mic-recheck-btn")?.addEventListener("click", () => void startMicTest());
  $("#ob-mic-settings-btn")?.addEventListener("click", async () => {
    try {
      await invoke("open_permission_settings", { permission: "microphone" });
      setOnboardingMicHint(
        "已打开系统设置。请在「隐私与安全性 → 麦克风」中开启 JackVoice，然后回来点击「我已开启，重新检测」。",
        "warn",
      );
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      setOnboardingMicHint(`无法打开麦克风设置：${message}`, "warn");
    }
  });
  $("#ob-mic-stop-btn")?.addEventListener("click", () => void stopMicTest());
  $("#ob-mic-select")?.addEventListener("change", () => {
    const deviceId = ($("#ob-mic-select") as HTMLSelectElement | null)?.value ?? "";
    void invoke<UiState>("set_input_device", { deviceId })
      .then(applyState)
      .catch(console.error);
  });

  $("#ob-access-btn")?.addEventListener("click", async () => {
    try {
      const granted = await invoke<boolean>("request_accessibility_permission");
      renderAccessibilityStatus(granted);
      const status = $("#ob-access-status");
      if (status && !granted) {
        status.className = "ob-status warn";
        status.textContent =
          "已打开系统设置。请找到 JackVoice 并打开开关，然后回来点「我已开启，重新检测」。";
      }
    } catch (error) {
      console.error("request accessibility failed", error);
      const status = $("#ob-access-status");
      if (status) {
        status.className = "ob-status warn";
        status.textContent = `无法打开辅助功能设置：${error instanceof Error ? error.message : String(error)}`;
      }
    }
  });

  $("#ob-access-check")?.addEventListener("click", () => void refreshAccessibilityStatus());

  $("#ob-privacy-confirm")?.addEventListener("change", () => {
    $("#ob-privacy-error")?.classList.add("hidden");
  });

  $("#ob-save-volc-key")?.addEventListener("click", async () => {
    const input = $("#ob-volc-api-key") as HTMLInputElement | null;
    const value = (input?.value ?? "").trim();
    if (!value) {
      setVolcConnectionStatus("#ob-key-test-status", "请先粘贴豆包语音 API Key。", "warn");
      return;
    }
    const button = $("#ob-save-volc-key") as HTMLButtonElement | null;
    const originalLabel = button?.textContent || "验证并保存";
    if (button) {
      button.disabled = true;
      button.textContent = "验证中…";
    }
    setVolcConnectionStatus(
      "#ob-key-test-status",
      "正在验证服务并安全保存 API Key…",
      "testing",
    );
    try {
      const state = await invoke<UiState>("save_volc_settings", {
        apiKey: value,
        resourceId: currentState?.volcResourceId || "volc.seedasr.sauc.duration",
        boostingTableId: currentState?.volcBoostingTableId || "",
      });
      onboardingCredentialEditorOpen = false;
      applyState(state);
      if (input) input.value = "";
      setVolcConnectionStatus("#ob-key-test-status", "✓ 验证通过并已安全保存。", "ok");
    } catch (error) {
      console.error("save onboarding volc key failed", error);
      await refreshState().catch((stateError) =>
        console.error("refresh onboarding credential status failed", stateError),
      );
      const desc = $("#ob-key-desc");
      if (desc) {
        desc.textContent = error instanceof Error ? error.message : String(error);
        desc.classList.add("warn");
      }
      setVolcConnectionStatus(
        "#ob-key-test-status",
        error instanceof Error ? error.message : String(error),
        "warn",
      );
    } finally {
      if (button) {
        button.disabled = false;
        button.textContent = originalLabel;
      }
    }
  });

  $("#ob-test-volc-key")?.addEventListener("click", () => {
    void testVolcConnection({
      inputSelector: "#ob-volc-api-key",
      statusSelector: "#ob-key-test-status",
      buttonSelector: "#ob-test-volc-key",
    });
  });

  $("#ob-edit-volc-key")?.addEventListener("click", () => {
    onboardingCredentialEditorOpen = true;
    clearVolcConnectionStatus("#ob-key-test-status");
    if (currentState) applyState(currentState);
    window.setTimeout(() => ($("#ob-volc-api-key") as HTMLInputElement | null)?.focus(), 0);
  });
  $("#ob-cancel-volc-key")?.addEventListener("click", () => {
    onboardingCredentialEditorOpen = false;
    clearVolcConnectionStatus("#ob-key-test-status");
    const input = $("#ob-volc-api-key") as HTMLInputElement | null;
    if (input) input.value = "";
    if (currentState) applyState(currentState);
  });
}

/* ---------------- 绑定 ---------------- */

function bindNav() {
  document.querySelectorAll<HTMLElement>(".nav-item[data-view]").forEach((item) => {
    item.addEventListener("click", () => {
      document.querySelectorAll(".nav-item[data-view]").forEach((n) => n.classList.remove("active"));
      item.classList.add("active");
      const view = item.getAttribute("data-view");
      // 按 data-view 直接对到 view-<name>，以后加视图不必再改这里。
      document.querySelectorAll<HTMLElement>(".view").forEach((section) => {
        section.classList.toggle("active", section.id === `view-${view}`);
      });
    });
  });
}

function bindSettingsModal() {
  void checkModelStatus();
  $("#offline-model-action")?.addEventListener("click", () => void modelAction());
  for (const button of document.querySelectorAll<HTMLButtonElement>("[data-asr-mode], [data-auto-preference]")) {
    button.addEventListener("click", async () => {
      if (!currentState || savingRecognition) return;
      const { asrMode, autoPreference } = button.dataset;
      if (asrMode === currentState.recognitionMode) return;
      if (autoPreference && (currentState.recognitionMode !== "auto" || autoPreference === currentState.autoPreference)) return;
      savingRecognition = true;
      renderRecognitionMode();
      try {
        applyState(await invoke<UiState>("set_recognition_mode", { mode: asrMode ?? "auto", autoPreference }));
      } catch (error) {
        showToast(String(error), "error");
      } finally {
        savingRecognition = false;
        renderRecognitionMode();
      }
    });
  }
  $("#open-settings")?.addEventListener("click", openSettings);
  $("#close-settings")?.addEventListener("click", closeSettings);
  $("#settings-modal")?.addEventListener("click", (e) => {
    if (e.target === e.currentTarget) closeSettings();
  });
  window.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && !recordingShortcut) closeSettings();
  });

  document.querySelectorAll<HTMLElement>(".modal-nav-item[data-tab]").forEach((item) => {
    item.addEventListener("click", () => {
      document.querySelectorAll(".modal-nav-item").forEach((n) => n.classList.remove("active"));
      item.classList.add("active");
      const tab = item.getAttribute("data-tab");
      $("#tab-general")?.classList.toggle("active", tab === "general");
      $("#tab-about")?.classList.toggle("active", tab === "about");
    });
  });

  $("#shortcut-btn")?.addEventListener("click", () => {
    if (recordingShortcut) stopRecording();
    else startRecording("dictation");
  });

  $("#capture-shortcut-btn")?.addEventListener("click", () => {
    if (recordingShortcut) stopRecording();
    else startRecording("capture");
  });
  window.addEventListener("keydown", onRecordKeydown, true);

  $("#autostart-toggle")?.addEventListener("change", (e) => {
    const enabled = (e.target as HTMLInputElement).checked;
    void setLaunchAtLogin(enabled);
  });

  $("#output-mute-toggle")?.addEventListener("change", (e) => {
    const enabled = (e.target as HTMLInputElement).checked;
    void setMuteSystemAudioDuringDictation(enabled);
  });

  $("#history-text-size")?.addEventListener("change", (e) => {
    void setHistoryTextSize((e.target as HTMLSelectElement).value);
  });
  $("#reset-overlay-position")?.addEventListener("click", () => {
    void resetOverlayPosition();
  });
  $("#mic-select")?.addEventListener("change", () => void onMicChanged());
  $("#mic-test-btn")?.addEventListener("click", () => void startMicTest());
  $("#mic-test-stop-btn")?.addEventListener("click", () => void stopMicTest());

  $("#gain-db")?.addEventListener("input", () => void onGainChanged());

  $("#semantic-punctuation")?.addEventListener("change", () => {
    void saveRecognitionOptions();
  });
  $("#semantic-smoothing")?.addEventListener("change", () => {
    void saveRecognitionOptions();
  });
  $("#silence-ms")?.addEventListener("change", () => {
    void saveRecognitionOptions();
  });

  $("#edit-volc-btn")?.addEventListener("click", () => setVolcCredentialEditor(true));
  $("#cancel-volc-btn")?.addEventListener("click", () => setVolcCredentialEditor(false));
  $("#remove-volc-btn")?.addEventListener("click", () => void removeVolcApiKey());
  $("#save-volc-btn")?.addEventListener("click", () => void saveVolcSettings());
  $("#test-volc-btn")?.addEventListener("click", () => {
    void testVolcConnection({
      inputSelector: "#volc-api-key",
      resourceSelector: "#volc-resource-id",
      statusSelector: "#volc-connection-status",
      buttonSelector: "#test-volc-btn",
    });
  });
}

function bindExternalLinks() {
  document.querySelectorAll<HTMLAnchorElement>("a[data-external-link]").forEach((link) => {
    link.addEventListener("click", (event) => {
      event.preventDefault();
      void openExternalLink(link.href);
    });
  });
}

function bindHome() {
  $("#toggle-btn")?.addEventListener("click", () => {
    void toggleDictation();
  });
  $("#dictation-notice-settings")?.addEventListener("click", openSettings);
  $("#history-search")?.addEventListener("input", (event) => {
    historyQuery = (event.target as HTMLInputElement).value;
    renderHistory(historyRecords);
  });

  const detail = $("#history-detail") as HTMLDialogElement | null;
  detail?.addEventListener("close", () => {
    stopHistoryPlayback();
    selectedHistoryId = null;
    document.querySelectorAll<HTMLElement>("[data-history-row]").forEach((row) => {
      row.classList.remove("active");
    });
  });
  detail?.addEventListener("click", (event) => {
    const rect = detail.getBoundingClientRect();
    if (event.clientX < rect.left || event.clientX > rect.right || event.clientY < rect.top || event.clientY > rect.bottom) {
      detail.close();
    }
  });
}

function relativeSyncTime(raw?: string | null): string {
  if (!raw) return "";
  const time = Date.parse(raw);
  if (!Number.isFinite(time)) return "";
  const diff = Math.max(0, Date.now() - time);
  if (diff < 60_000) return "刚刚";
  if (diff < 3_600_000) return `${Math.floor(diff / 60_000)} 分钟前`;
  if (diff < 86_400_000) return `${Math.floor(diff / 3_600_000)} 小时前`;
  return `${Math.floor(diff / 86_400_000)} 天前`;
}

function tosStatusText(status: TosSyncStatus): string {
  const counts = `${status.hotwordCount} 热词 / ${status.replacementCount} 替换词`;
  if (!status.hasCredentials) return "未配置";
  if (status.lastError) return `同步失败 · ${status.lastError.slice(0, 36)}`;
  const localChanged = !!status.localChangedAt &&
    (!status.lastSyncedAt || Date.parse(status.localChangedAt) > Date.parse(status.lastSyncedAt));
  if (localChanged) return `有未同步改动 · ${counts}`;
  if (!status.lastSyncedAt) return `等待首次同步 · ${counts}`;
  const base = `已同步 · ${relativeSyncTime(status.lastSyncedAt)} · ${counts}`;
  return status.lastConflicts > 0 ? `${base} · 合并 ${status.lastConflicts} 条冲突` : base;
}

async function refreshTosSyncStatus() {
  const statusEl = $("#tos-sync-status");
  const keyInput = $("#tos-access-key") as HTMLInputElement | null;
  const secretInput = $("#tos-secret-key") as HTMLInputElement | null;
  try {
    const status = await invoke<TosSyncStatus>("get_tos_sync_status");
    if (statusEl) statusEl.textContent = tosStatusText(status);
    if (keyInput) {
      keyInput.placeholder = status.hasCredentials
        ? "已配置；重新填写可替换"
        : "AKLT...";
    }
    if (secretInput) {
      secretInput.placeholder = status.hasCredentials
        ? "已配置；重新填写可替换"
        : "只在保存时写入本机";
    }
  } catch (error) {
    console.error("load tos sync status failed", error);
    if (statusEl) statusEl.textContent = "读取失败";
  }
}

async function syncGlossaryQuietly(manual = false) {
  if (glossarySyncInFlight) {
    glossarySyncQueued = true;
    return;
  }
  glossarySyncInFlight = true;
  try {
    const status = await invoke<TosSyncStatus>("get_tos_sync_status");
    if (!status.hasCredentials) {
      if (manual) showToast("先填写 TOS AccessKey 和 SecretKey。", "error");
      return;
    }
    const report = await invoke<TosSyncReport>("sync_glossary");
    if (report.pulled || report.pushed) {
      await Promise.all([refreshHotwords(), refreshReplacements()]);
    }
    await refreshTosSyncStatus();
    if (manual) {
      const extra = report.conflicts > 0 ? `，合并了 ${report.conflicts} 条冲突` : "";
      showToast(
        `已同步 ${report.hotwordCount} 条热词、${report.replacementCount} 条替换词${extra}。`,
        "success",
      );
    }
  } catch (error) {
    if (manual) {
      showToast(`同步失败：${error instanceof Error ? error.message : String(error)}`, "error");
    } else {
      console.warn("auto glossary sync failed", error);
    }
    await refreshTosSyncStatus().catch(() => undefined);
  } finally {
    glossarySyncInFlight = false;
    if (glossarySyncQueued) {
      glossarySyncQueued = false;
      void syncGlossaryQuietly(false);
    }
  }
}

function scheduleGlossarySync(delayMs = 800) {
  if (glossarySyncTimer !== undefined) window.clearTimeout(glossarySyncTimer);
  glossarySyncTimer = window.setTimeout(() => {
    glossarySyncTimer = undefined;
    void syncGlossaryQuietly(false);
  }, delayMs);
}

/**
 * 拉一次手机记的待办。
 *
 * 静默失败：这条链路失败最常见的原因是「没配 TOS」或「手机还没记过」，
 * 那两种情况都不该弹提示打扰用户。真要手动确认，待办面板上有状态和按钮。
 *
 * @param manual 用户点了「立即同步」——这时失败要说话。
 */
async function syncMemosQuietly(manual = false) {
  if (memosSyncInFlight) {
    memosSyncQueued = true;
    return;
  }
  memosSyncInFlight = true;
  try {
    const status = await invoke<MemoSyncStatus>("get_memos_sync_status");
    if (!status.hasCredentials) {
      if (manual) showToast("先在「词典 → 云同步」里填 TOS AccessKey 和 SecretKey。", "error");
      return;
    }
    const report = await invoke<MemoSyncReport>("sync_memos");
    if (report.pulled > 0 || report.pushed > 0) {
      // 后端已经广播了 MEMOS_CHANGED_EVENT，待办面板和主窗口会自己刷新；
      // 这里只在手动同步时给一句回执。
      if (manual) {
        showToast(`已同步：从手机拉回 ${report.pulled} 条，推上去 ${report.pushed} 条。`, "success");
      }
    } else if (manual) {
      showToast("已是最新，没有变化。", "success");
    }
  } catch (error) {
    if (manual) {
      showToast(`待办同步失败：${error instanceof Error ? error.message : String(error)}`, "error");
    } else {
      console.warn("auto memos sync failed", error);
    }
  } finally {
    memosSyncInFlight = false;
    if (memosSyncQueued) {
      memosSyncQueued = false;
      void syncMemosQuietly(false);
    }
  }
}

function scheduleMemosSync(delayMs = 800) {
  if (memosSyncTimer !== undefined) window.clearTimeout(memosSyncTimer);
  memosSyncTimer = window.setTimeout(() => {
    memosSyncTimer = undefined;
    void syncMemosQuietly(false);
  }, delayMs);
}

async function saveTosCredentials() {
  const keyInput = $("#tos-access-key") as HTMLInputElement | null;
  const secretInput = $("#tos-secret-key") as HTMLInputElement | null;
  const accessKeyId = keyInput?.value.trim() ?? "";
  const secretAccessKey = secretInput?.value.trim() ?? "";
  if (!accessKeyId || !secretAccessKey) {
    showToast("AccessKey ID 和 SecretKey 都要填写。", "error");
    return;
  }
  try {
    await invoke("save_tos_credentials", { accessKeyId, secretAccessKey });
    if (keyInput) keyInput.value = "";
    if (secretInput) secretInput.value = "";
    await refreshTosSyncStatus();
    showToast("TOS 凭据已保存。", "success");
    scheduleGlossarySync(300);
  } catch (error) {
    showToast(`保存失败：${error instanceof Error ? error.message : String(error)}`, "error");
  }
}

async function pullFromTos() {
  if (!window.confirm("会用 TOS 里的 glossary.json 覆盖本机热词和替换词，继续？")) return;
  try {
    const result = await invoke<TosSyncSummary>("pull_glossary_from_tos");
    await Promise.all([refreshHotwords(), refreshReplacements(), refreshTosSyncStatus()]);
    showToast(
      `已拉取 ${result.hotwordCount} 条热词、${result.replacementCount} 条替换词。`,
      "success",
    );
  } catch (error) {
    showToast(`拉取失败：${error instanceof Error ? error.message : String(error)}`, "error");
  }
}

async function pushToTos() {
  if (!window.confirm("会用本机词库覆盖 TOS 里的 glossary.json，继续？")) return;
  try {
    const result = await invoke<TosSyncSummary>("push_glossary_to_tos");
    await refreshTosSyncStatus();
    showToast(
      `已推送 ${result.hotwordCount} 条热词、${result.replacementCount} 条替换词。`,
      "success",
    );
  } catch (error) {
    showToast(`推送失败：${error instanceof Error ? error.message : String(error)}`, "error");
  }
}

function bindDict() {
  $("#hotwords-input")?.addEventListener("input", syncEditorButtons);
  $("#hotwords-save")?.addEventListener("click", () => void saveHotwordsFromEditor());
  $("#hotwords-sync-volc")?.addEventListener("click", () => void syncVolcHotwordTable());
  $("#replacement-from")?.addEventListener("input", syncReplacementEditorButtons);
  $("#replacement-to")?.addEventListener("input", syncReplacementEditorButtons);
  $("#replacement-cancel")?.addEventListener("click", resetReplacementEditor);
  $("#replacement-form")?.addEventListener("submit", (event) => {
    event.preventDefault();
    void saveReplacementFromEditor();
  });
  $("#replacements-search")?.addEventListener("input", (e) => {
    replacementFilter = (e.target as HTMLInputElement).value;
    renderReplacements();
  });
  $("#hotwords-clear")?.addEventListener("click", () => {
    const textarea = $("#hotwords-input") as HTMLTextAreaElement | null;
    if (textarea) textarea.value = "";
    syncEditorButtons();
  });
  $("#hotwords-search")?.addEventListener("input", (e) => {
    hotwordFilter = (e.target as HTMLInputElement).value;
    renderHotwords();
  });
  $("#hotwords-import")?.addEventListener("click", () => {
    ($("#hotwords-file") as HTMLInputElement | null)?.click();
  });
  $("#hotwords-file")?.addEventListener("change", async (e) => {
    const input = e.target as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) return;
    try {
      await importHotwordsFromFile(file);
    } catch (error) {
      console.error("import hotwords failed", error);
      window.alert(`导入失败：${error instanceof Error ? error.message : String(error)}`);
    } finally {
      input.value = "";
    }
  });
  $("#tos-save")?.addEventListener("click", () => void saveTosCredentials());
  $("#tos-sync-now")?.addEventListener("click", () => void syncGlossaryQuietly(true));
  $("#tos-pull")?.addEventListener("click", () => void pullFromTos());
  $("#tos-push")?.addEventListener("click", () => void pushToTos());
}

window.addEventListener("DOMContentLoaded", async () => {
  const version = import.meta.env.VITE_JACKVOICE_VERSION || "8.17.15";
  const buildId = import.meta.env.VITE_JACKVOICE_BUILD_ID || "development";
  const buildVersion = $("#app-build-version");
  if (buildVersion) buildVersion.textContent = `v${version} · build ${buildId}`;
  const settingsVersion = $("#settings-app-version");
  if (settingsVersion) settingsVersion.textContent = `v${version}`;

  await listen<ShortcutCaptureEvent>("jackvoice://shortcut-captured", (event) =>
    onNativeShortcutCaptured(event.payload),
  );
  ensureSegments();
  await listen<UiState>("jackvoice://state", (event) => applyState(event.payload));
  await listen<string>("jackvoice://dock-error", (event) => showToast(event.payload, "error"));
  bindNav();
  bindHome();
  bindDict();
  bindSettingsModal();
  bindOnboarding();
  bindExternalLinks();
  await initTodos();

  await refreshState();
  await Promise.all([
    refreshHistory(),
    refreshHotwords(),
    refreshReplacements(),
    refreshTosSyncStatus(),
  ]);
  void syncGlossaryQuietly(false);
  // 待办：启动、回到前台、每 60 秒各拉一次。手机上记的条目就是靠这条链路出现的。
  void syncMemosQuietly(false);
  window.addEventListener("focus", () => {
    scheduleGlossarySync(0);
    scheduleMemosSync(0);
  });
  document.addEventListener("visibilitychange", () => {
    if (!document.hidden) {
      scheduleGlossarySync(0);
      scheduleMemosSync(0);
    }
  });
  window.setInterval(() => {
    if (!document.hidden) {
      scheduleGlossarySync(0);
      scheduleMemosSync(0);
    }
  }, 60_000);

  await listen<number>("jackvoice://level", (event) => {
    if (currentState?.micTesting) {
      renderLevel(event.payload || 0);
      renderLevel(event.payload || 0, $("#ob-level-segments"));
    }
  });
  await listen("jackvoice://history", () => void refreshHistory());
  window.addEventListener("online", () => void refreshHistory());
});
