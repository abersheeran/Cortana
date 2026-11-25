import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process';
import { clearTimeout, setTimeout } from 'node:timers';
import type { BackendState, DesktopUpdate } from '../shared/desktop.js';
import { eventNames, methods, type ProtocolEvent } from '../shared/protocol.js';
import { Lines, Rpc } from './ndjson.js';
import { redactDiagnostic, type DiagnosticLog } from './system.js';

interface Child {
  process: ChildProcessWithoutNullStreams;
  closed: Promise<void>;
}

export class Backend {
  #child: Child | null = null;
  #stopping: Promise<void> | null = null;
  #sequence = 0;
  #rpc = new Rpc((line, complete) => {
    const process = this.#child?.process;
    if (process) process.stdin.write(line, complete);
    else complete(new Error('后端已断开'));
  }, (value) => this.#event(value));
  state: BackendState;

  constructor(
    configPath: string,
    private readonly log: DiagnosticLog,
    private readonly publish: (update: DesktopUpdate) => void,
  ) {
    this.state = { phase: 'starting', generation: 0, pid: null, configPath, status: null, error: null };
  }

  start(bin: string, config: string | undefined, cwd: string, env: NodeJS.ProcessEnv) {
    if (this.#child) return;
    const generation = this.state.generation + 1;
    this.#set({ phase: 'starting', generation, pid: null, status: null, error: null });
    const args = config ? ['--config', config, 'desktop'] : ['desktop'];
    const process = spawn(bin, args, { cwd, env, stdio: 'pipe', detached: true });
    let resolveClosed!: () => void;
    const closed = new Promise<void>((resolve) => { resolveClosed = resolve; });
    const child = { process, closed };
    this.#child = child;
    const stdout = new Lines((line) => {
      if (line && !this.#rpc.receive(line)) this.log.add('后端发送了一条无效的 NDJSON 记录');
    });
    const stderr = new Lines((line) => this.log.add(line));
    process.stdout.on('data', (chunk: Buffer) => stdout.push(chunk));
    process.stderr.on('data', (chunk: Buffer) => stderr.push(chunk));
    // A closed pipe is handled by the write callback or the process close below.
    process.stdin.on('error', () => {});
    process.once('error', (error: NodeJS.ErrnoException) => {
      const message = `无法启动 Cortana 后端（${error.code ?? '启动失败'}）：${bin}`;
      this.log.add(message);
      this.#set({ phase: 'fatal', error: redactDiagnostic(message) });
    });
    let drainTimer: NodeJS.Timeout | undefined;
    process.once('exit', () => {
      // The leader may exit before a descendant closes an inherited stdio pipe.
      signalGroup(child, 'SIGKILL');
      drainTimer = setTimeout(() => {
        process.stdout.destroy();
        process.stderr.destroy();
      }, 500);
      drainTimer.unref();
    });
    process.once('close', (code, signal) => {
      clearTimeout(drainTimer);
      stdout.finish();
      stderr.finish();
      this.#rpc.disconnect('后端已断开');
      this.#child = null;
      if (this.state.phase === 'fatal') this.#set({ pid: null });
      else this.#set({
        phase: 'exited',
        pid: null,
        error: signal ? `后端收到 ${signal} 后退出` : `后端已退出（退出码 ${code ?? '未知'}）`,
      });
      resolveClosed();
    });
    this.#set({ pid: process.pid ?? null });
  }

  request(method: unknown, params?: unknown): Promise<unknown> {
    if (typeof method !== 'string' || !Object.hasOwn(methods, method)) {
      return Promise.reject(new Error('不支持的后端方法'));
    }
    if (this.state.phase !== 'ready' || !this.#child) return Promise.reject(new Error('后端尚未连接'));
    return this.#rpc.request(method, params);
  }

  stop(): Promise<void> {
    if (this.#stopping) return this.#stopping;
    const child = this.#child;
    if (!child) return Promise.resolve();
    this.#stopping = this.#stop(child).finally(() => { this.#stopping = null; });
    return this.#stopping;
  }

  async #stop(child: Child) {
    child.process.stdin.end();
    if (await closedWithin(child, 5000)) return;
    signalGroup(child, 'SIGTERM');
    if (await closedWithin(child, 3000)) return;
    signalGroup(child, 'SIGKILL');
    await child.closed;
  }

  #set(patch: Partial<BackendState>) {
    this.state = { ...this.state, ...patch };
    this.publish({ type: 'backend', state: this.state });
  }

  #event(value: Record<string, unknown>) {
    if (typeof value.event !== 'string' || !eventNames.has(value.event)) return;
    if (value.event === 'ready' && value.protocol !== 1) {
      this.#set({ phase: 'fatal', error: '后端协议版本不兼容，需要版本 1。' });
      void this.stop();
      return;
    }
    let event = value as ProtocolEvent;
    if (event.event === 'ready') {
      const { event: _, ...status } = event;
      this.#set({ phase: 'ready', status, configPath: status.config_path, error: null });
    } else if (event.event === 'fatal') {
      event = { ...event, error: redactDiagnostic(event.error) };
      this.#set({ phase: 'fatal', error: event.error });
    }
    this.publish({ type: 'event', generation: this.state.generation, sequence: ++this.#sequence, event });
  }
}

function signalGroup(child: Child, signal: NodeJS.Signals) {
  const pid = child.process.pid;
  if (!pid) return;
  try {
    // Only the process group created by start() belongs to this app.
    process.kill(-pid, signal);
  } catch {
    if (child.process.exitCode === null && child.process.signalCode === null) child.process.kill(signal);
  }
}

async function closedWithin(child: Child, ms: number) {
  let timer: NodeJS.Timeout | undefined;
  try {
    return await Promise.race([
      child.closed.then(() => true),
      new Promise<boolean>((resolve) => { timer = setTimeout(() => resolve(false), ms); }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}
