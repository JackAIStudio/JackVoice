export type InputSignal = "quiet" | "sound" | "silent" | "disconnected" | "noData";

/** 提示描述已观测到的输入状态，不把无声直接当成硬件静音。 */
export function inputSignalNotice(phase: string, signal?: InputSignal): string | null {
  if (phase !== "recording") return null;
  if (signal === "silent") return "录音中 · 未检测到声音";
  if (signal === "disconnected") return "麦克风已断开";
  if (signal === "noData") return "未收到麦克风音频";
  return null;
}

type InputStatus = {
  phase: string;
  recognitionPhase: string;
  autoReason?: string;
  inputSignal?: InputSignal;
  openingInputDeviceName?: string;
  selectedInputDeviceName?: string;
  activeInputDeviceName?: string;
  usingInputDeviceFallback?: boolean;
  sessionPinned?: boolean;
};

const localReasons: Record<string, string> = {
  offline: "离线 · 本地听写",
  noKey: "未连接豆包 · 本地听写",
  recentCloudFailure: "云端暂不可用 · 本地听写",
  connectTimeout: "连接超时 · 已转本地",
  connectFailed: "连接失败 · 已转本地",
  streamStalled: "响应超时 · 已转本地",
  streamBacklog: "发送延迟 · 已转本地",
  cloudInterrupted: "云端中断 · 已转本地",
};

export function resultLabel(status?: string): string {
  if (status === "interrupted") return "上一条 · 未确认插入";
  if (status === "preview") return "仅保留预览 · 未插入";
  if (status === "manual") return "输入位置已变 · 未插入";
  return "未确认插入";
}

/** 在现有状态行显示本轮的输入，首选项不能代替实际收到音频的设备。 */
export function inputStatusLabel(state: InputStatus, countdown?: string | null): string | null {
  const opening = state.openingInputDeviceName?.trim();
  const preferred = state.selectedInputDeviceName?.trim();
  if (state.phase === "starting") {
    // 备用尝试与首选并行。还没有音频时不能把最后尝试的设备说成实际来源。
    if (preferred && opening && opening !== preferred) return `首选 · ${preferred}`;
    const target = opening || preferred;
    return target ? `正在连接 · ${target}` : "正在启动麦克风";
  }
  if (state.phase === "error" && opening) return `听写未完成 · ${preferred || opening}`;
  if (state.phase !== "recording" && state.phase !== "connecting") return null;

  const warning = inputSignalNotice(state.phase, state.inputSignal);
  if (state.inputSignal === "disconnected") {
    return opening ? `重新连接 · ${opening}` : "麦克风已断开";
  }
  const channel = state.recognitionPhase === "local" ? "本地"
    : state.recognitionPhase === "streaming" ? "云端" : "";
  const reason = state.recognitionPhase === "local" && state.autoReason
    ? localReasons[state.autoReason] : null;
  const status = warning ?? countdown ?? reason ?? (
    state.sessionPinned ? channel + "听写到待办"
      : state.phase === "connecting" || state.recognitionPhase === "connecting" ? "录音中 · 连接中"
      : channel ? channel + "听写" : "本地录音中"
  );
  const device = state.activeInputDeviceName?.trim();
  if (!device) return status;
  return `${status} · ${state.usingInputDeviceFallback ? "备用 " : ""}${device}`;
}
