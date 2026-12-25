import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";

// CI 仍支持 Node 20。直接编译无外部依赖的状态文案模块，复用前端实现。
const source = readFileSync(new URL("../src/input-signal.ts", import.meta.url), "utf8");
const { outputText } = ts.transpileModule(source, {
  compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2020 },
});
const { inputStatusLabel, resultLabel } = await import(`data:text/javascript,${encodeURIComponent(outputText)}`);

const live = {
  phase: "recording",
  recognitionPhase: "streaming",
  activeInputDeviceName: "DJI MIC MINI",
  selectedInputDeviceName: "MacBook Pro麦克风",
};

test("启动与录音分别显示正在连接和实际收到数据的设备", () => {
  assert.equal(inputStatusLabel({ ...live, phase: "starting", selectedInputDeviceName: "" }), "正在启动麦克风");
  assert.equal(inputStatusLabel({ ...live, phase: "starting", selectedInputDeviceName: "", openingInputDeviceName: "USB" }), "正在连接 · USB");
  assert.equal(inputStatusLabel(live), "云端听写 · DJI MIC MINI");
  assert.equal(inputStatusLabel({ ...live, usingInputDeviceFallback: true }), "云端听写 · 备用 DJI MIC MINI");
  assert.equal(inputStatusLabel({ ...live, phase: "error", selectedInputDeviceName: "", openingInputDeviceName: "USB" }), "听写未完成 · USB");
});

test("待办、本地录音、等待识别、无声和倒计时均保留输入来源", () => {
  assert.match(inputStatusLabel({ ...live, sessionPinned: true }), /待办.*DJI MIC MINI/);
  assert.match(inputStatusLabel({ ...live, recognitionPhase: "unavailable" }), /本地录音.*DJI MIC MINI/);
  assert.match(inputStatusLabel({ ...live, recognitionPhase: "connecting" }), /连接中.*DJI MIC MINI/);
  assert.match(inputStatusLabel({ ...live, inputSignal: "silent" }), /未检测到声音.*DJI MIC MINI/);
  assert.match(inputStatusLabel(live, "无语音 · 10 秒后结束"), /10 秒后结束.*DJI MIC MINI/);
});

test("掉线与收尾不显示上一台设备仍在录音", () => {
  assert.equal(inputStatusLabel({ ...live, inputSignal: "disconnected" }), "麦克风已断开");
  assert.equal(inputStatusLabel({ ...live, inputSignal: "disconnected", openingInputDeviceName: "MacBook" }), "重新连接 · MacBook");
  for (const phase of ["idle", "finalizing", "error"]) {
    assert.equal(inputStatusLabel({ ...live, phase }), null);
  }
});

test("并行尝试备用设备时保留 DJI 首选，收到首帧才显示实际来源", () => {
  const pending = { ...live, phase: "starting", selectedInputDeviceName: "DJI MIC MINI", activeInputDeviceName: "" };
  assert.equal(inputStatusLabel(pending), "正在连接 · DJI MIC MINI");
  const retry = { ...pending, openingInputDeviceName: "MacBook Pro麦克风" };
  assert.equal(inputStatusLabel(retry), "首选 · DJI MIC MINI");
  assert.equal(inputStatusLabel({ ...retry, phase: "error" }), "听写未完成 · DJI MIC MINI");
  const connected = { ...retry, phase: "recording", openingInputDeviceName: "" };
  assert.equal(inputStatusLabel({ ...connected, activeInputDeviceName: "DJI MIC MINI" }), "云端听写 · DJI MIC MINI");
  assert.equal(inputStatusLabel({ ...connected, activeInputDeviceName: "MacBook Pro麦克风", usingInputDeviceFallback: true }), "云端听写 · 备用 MacBook Pro麦克风");
});

test("本地、云端和接管时显示当前实际通道，不重复显示本地", () => {
  const local = { ...live, recognitionPhase: "local" };
  assert.equal(inputStatusLabel(local), "本地听写 · DJI MIC MINI");
  assert.equal(inputStatusLabel({ ...local, sessionPinned: true }), "本地听写到待办 · DJI MIC MINI");
  assert.equal(inputStatusLabel({ ...live, sessionPinned: true }), "云端听写到待办 · DJI MIC MINI");
  assert.equal(inputStatusLabel({ ...local, inputSignal: "silent" }), "录音中 · 未检测到声音 · DJI MIC MINI");
  assert.equal(inputStatusLabel(local, "无语音 · 8 秒后结束"), "无语音 · 8 秒后结束 · DJI MIC MINI");
});

test("胶囊区分离线直走本地、云端中断接管和普通本地优先", () => {
  const taken = { ...live, recognitionPhase: "local" };
  assert.match(inputStatusLabel({ ...taken, autoReason: "offline" }), /^离线 · 本地听写/);
  assert.match(inputStatusLabel({ ...taken, autoReason: "streamStalled" }), /响应超时 · 已转本地/);
  assert.match(inputStatusLabel({ ...taken, autoReason: "connectTimeout" }), /连接超时 · 已转本地/);
  assert.match(inputStatusLabel({ ...taken, autoReason: "cloudInterrupted" }), /云端中断 · 已转本地/);
  assert.match(inputStatusLabel({ ...taken, autoReason: "localPreferred" }), /^本地听写/);
  assert.match(inputStatusLabel({ ...live, autoReason: "cloudPreferred" }), /^云端听写/);
});

test("上一条未确认插入和不完整的预览不会被标为成功", () => {
  assert.match(resultLabel("interrupted"), /上一条.*未确认插入/);
  assert.match(resultLabel("preview"), /预览.*未插入/);
  assert.equal(resultLabel("unconfirmed"), "未确认插入");
  assert.equal(resultLabel(undefined), "未确认插入");
});
