// 远程声音的输出：Worker 解码 Opus（audio-decoder.ts）→ AudioWorklet 抖动缓冲（audio-worklet.ts）→ 扬声器。
//
// * 所有会话共用一个 AudioContext，每个正在播放的会话一个 AudioWorkletNode；
// * 解码后的 PCM 由 Worker 经 MessageChannel 直接交给音频线程，主线程不经手；
// * 音频线程定期报告"正在播放的是被控端哪一刻的声音"，这里换算成本地时间后交给音画同步（在 Worker 里）。
import type { ControlMessage, WorkletMessage } from "./audio-worklet";
import workletUrl from "./audio-worklet?worker&url";
import { CHANNELS, OPUS, SAMPLE_RATE } from "./audio-decoder";
import type { JitterStats } from "./jitter";

let shared: { ctx: AudioContext; ready: Promise<void> } | null = null;

function audioContext() {
  if (shared) return shared;
  let ctx: AudioContext;
  try {
    ctx = new AudioContext({ latencyHint: "interactive", sampleRate: SAMPLE_RATE });
  } catch {
    ctx = new AudioContext({ latencyHint: "interactive" });
  }
  const ready = loadWorklet(ctx);
  // 自动播放策略：没有用户操作时 AudioContext 可能处于 suspended，在第一次点击/按键时恢复
  const resume = () => {
    if (ctx.state === "suspended") void ctx.resume().catch(() => {});
  };
  for (const type of ["pointerdown", "mousedown", "touchend", "keydown"]) {
    window.addEventListener(type, resume, { capture: true });
  }
  resume();
  shared = { ctx, ready };
  return shared;
}

/** 加载音频线程的模块；同步抛出的错（没有 audioWorklet）也变成能等到的失败 */
function loadWorklet(ctx: AudioContext): Promise<void> {
  try {
    return ctx.audioWorklet.addModule(workletUrl);
  } catch (e) {
    return Promise.reject(e);
  }
}

let support: Promise<boolean> | null = null;

/** 本机能否解码 Opus（WebView2 自带软件解码器，正常都支持） */
export function opusSupported(): Promise<boolean> {
  support ??= (async () => {
    if (typeof AudioDecoder === "undefined") return false;
    try {
      return (await AudioDecoder.isConfigSupported(OPUS)).supported === true;
    } catch {
      return false;
    }
  })();
  return support;
}

export class AudioOutput {
  /** 最近一次统计（约每秒更新） */
  stats: JitterStats | null = null;
  onUnsupported: (() => void) | null = null;
  /** 音频线程建不起来（模块加载失败、建不了节点、端口交不过去）：远程声音放不出来 */
  onFailed: (() => void) | null = null;
  /** 被控端 `hostUs`（微秒）采集的声音在本地 `localMs`（performance.now() 时基）被听到 */
  onClock: ((hostUs: number, localMs: number, appliedMs: number) => void) | null = null;
  /** 音频线程没建起来（见 `onFailed`） */
  failed = false;

  private enabled = false;
  private gen = 0;
  private node: AudioWorkletNode | null = null;
  private ctx: AudioContext | null = null;
  /** 把解码那边（Worker）接到音频线程的端口上；null = 停止播放 */
  private readonly attach: (port: MessagePort | null) => void;

  constructor(attach: (port: MessagePort | null) => void) {
    this.attach = attach;
  }

  /** 浏览器让不让出声：没开声音时是 "off"；"suspended" = 还没有用户操作，点一下画面就出声 */
  get state(): AudioContextState | "off" {
    return this.enabled && this.ctx ? this.ctx.state : "off";
  }

  enable() {
    if (this.enabled) return;
    this.enabled = true;
    this.failed = false;
    const gen = ++this.gen;
    void (async () => {
      if (!(await opusSupported())) {
        if (gen === this.gen) this.onUnsupported?.();
        return;
      }
      const { ctx, ready } = audioContext();
      try {
        await ready;
        if (gen !== this.gen) return;
        const node = new AudioWorkletNode(ctx, "airhand-audio", {
          numberOfInputs: 0,
          numberOfOutputs: 1,
          outputChannelCount: [CHANNELS],
          processorOptions: { inputRate: SAMPLE_RATE },
        });
        node.port.onmessage = (e: MessageEvent<WorkletMessage>) => this.onWorklet(e.data);
        node.connect(ctx.destination);
        this.node = node;
        this.ctx = ctx;
        const pipe = new MessageChannel();
        this.post({ type: "port", port: pipe.port2 }, [pipe.port2]);
        this.attach(pipe.port1);
        // 等模块的这段时间里用户可能已经点过画面了：建好之后再试一次
        if (ctx.state === "suspended") void ctx.resume().catch(() => {});
      } catch (e) {
        console.warn("can't start the audio worklet", e);
        if (gen !== this.gen) return;
        // 建到一半失败的（节点建好了、端口没交出去）：把建好的收掉
        this.node?.disconnect();
        this.node = null;
        this.failed = true;
        this.onFailed?.();
      }
    })();
  }

  disable() {
    if (!this.enabled) return;
    this.enabled = false;
    this.failed = false;
    this.gen++;
    if (this.node) {
      this.attach(null);
      this.post({ type: "close" });
      this.node.disconnect();
      this.node = null;
    }
    this.stats = null;
  }

  private onWorklet(m: WorkletMessage) {
    if (m.type === "stats") {
      this.stats = m;
    } else if (m.type === "clock" && this.ctx && this.onClock) {
      // 音频上下文时间 → 本地时间：getOutputTimestamp 给出"此刻扬声器正在播放的位置"，已含输出延迟
      const ts = this.ctx.getOutputTimestamp();
      if (!ts.performanceTime || ts.contextTime === undefined) return;
      this.onClock(m.hostUs, ts.performanceTime + (m.ctxTime - ts.contextTime) * 1000, m.appliedMs);
    }
  }

  private post(m: ControlMessage, transfer: Transferable[] = []) {
    this.node?.port.postMessage(m, transfer);
  }
}
