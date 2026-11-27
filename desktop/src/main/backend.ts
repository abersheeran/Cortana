import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process';
import { isActiveChannel, type BackendState, type DesktopUpdate } from '../shared/desktop.js';
import {
  methods, readChannels, readEvent, readRestartedChannel, readSavedChannel, readStatus, withChannel, type Params,
} from '../shared/protocol.js';
import { Lines, Rpc } from './ndjson.js';
import { RestartBackoff } from './restart-backoff.js';
import { redactDiagnostic, type DiagnosticLog } from './system.js';

interface Child {
  process: ChildProcessWithoutNullStreams;
  closed: Promise<void>;
}

export class Backend {
  #child: Child | null = null;
  #stopping: Promise<void> | null = null;
  #allowRetry = false;
  #retry: RestartBackoff;
  #secrets = new Set<string>();
  #sequence = 0;
  #rpc = new Rpc((line, complete) => {
    const process = this.#child?.process;
    if (process) process.stdin.write(line, complete);
    else complete(new Error('后端已断开'));
  }, (value) => this.#event(value), (method, value) => this.#result(method, value), (text) => this.#redact(text));
  state: BackendState;

  constructor(
    configPath: string,
    private readonly log: DiagnosticLog,
    private readonly publish: (update: DesktopUpdate) => void,
    retryDelay?: number,
  ) {
    this.#retry = new RestartBackoff(retryDelay);
    this.state = {
      phase: 'starting', generation: 0, pid: null, configPath, status: null, error: null,
      channels: null, proxyConfigured: false, retryAt: null, stoppingChannels: false,
    };
  }

  start(bin: string, config: string | undefined, cwd: string, env: NodeJS.ProcessEnv) {
    if (this.#child) return;
    this.#retry.cancel();
    this.#allowRetry = true;
    const restart = () => this.start(bin, config, cwd, env);
    const generation = this.state.generation + 1;
    this.#set({
      phase: 'starting', generation, pid: null, status: null, error: null, channels: null, retryAt: null,
      proxyConfigured: ['HTTPS_PROXY', 'https_proxy', 'ALL_PROXY', 'all_proxy'].some((key) => !!env[key]),
      stoppingChannels: false,
    });
    const args = config ? ['--config', config, 'desktop'] : ['desktop'];
    let process: ChildProcessWithoutNullStreams;
    const startupFailed = (error: NodeJS.ErrnoException) => {
      const message = this.#redact(`无法启动 Cortana 后端（${error.code ?? '启动失败'}）：${bin}`);
      this.log.add(message);
      if (this.state.phase !== 'stopping') this.#set({ phase: 'fatal', error: message });
    };
    try {
      process = spawn(bin, args, { cwd, env, stdio: 'pipe', detached: true });
    } catch (error) {
      startupFailed(error as NodeJS.ErrnoException);
      this.#finish(restart);
      return;
    }
    let resolveClosed!: () => void;
    const closed = new Promise<void>((resolve) => { resolveClosed = resolve; });
    const child = { process, closed };
    this.#child = child;
    const stdout = new Lines((line) => {
      if (line && !this.#rpc.receive(line)) this.log.add('后端发送了一条无效的 NDJSON 记录');
    }, () => this.#fatal('后端发送的记录超过桌面连接的大小上限。'));
    const stderr = new Lines((line) => this.log.add(this.#redact(line)),
      () => this.log.add('后端发送了一条超长的日志记录'), 128 * 1024);
    process.stdout.on('data', (chunk: Buffer) => stdout.push(chunk));
    process.stderr.on('data', (chunk: Buffer) => stderr.push(chunk));
    // A closed pipe is handled by the write callback or the process close below.
    process.stdin.on('error', () => {});
    process.once('error', startupFailed);
    let drainTimer: NodeJS.Timeout | undefined;
    process.once('exit', () => {
      this.#retry.disconnected();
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
      this.#secrets.clear();
      this.#rpc.disconnect('后端已断开');
      this.#child = null;
      this.#finish(restart, signal ? `后端收到 ${signal} 后退出` : `后端已退出（退出码 ${code ?? '未知'}）`);
      resolveClosed();
    });
    this.#set({ pid: process.pid ?? null });
  }

  request(method: unknown, params?: unknown): Promise<unknown> {
    if (typeof method !== 'string' || !Object.hasOwn(methods, method)) {
      return Promise.reject(new Error('不支持的后端方法'));
    }
    if (this.state.phase !== 'ready' || !this.#child) return Promise.reject(new Error('后端尚未连接'));
    if (method === 'channel_update') {
      // Stderr and the RPC reply arrive on separate pipes, possibly in either order.
      for (const secret of this.#requestSecrets(params as Params<'channel_update'> | undefined)) this.#secrets.add(secret);
    }
    return this.#rpc.request(method, params);
  }

  stop(): Promise<void> {
    this.#allowRetry = false;
    this.#retry.cancel();
    if (this.state.retryAt !== null) this.#set({ retryAt: null });
    const child = this.#child;
    if (!child) return Promise.resolve();
    if (this.state.phase !== 'stopping') {
      const stoppingChannels = this.state.channels?.channels.some(isActiveChannel) ?? false;
      this.#set({ phase: 'stopping', stoppingChannels });
    }
    return this.#stopChild(child);
  }

  #stopChild(child: Child) {
    if (this.#stopping) return this.#stopping;
    this.#stopping = this.#stop(child).finally(() => { this.#stopping = null; });
    return this.#stopping;
  }

  async #stop(child: Child) {
    child.process.stdin.end();
    if (await closedWithin(child, 12_000)) return;
    signalGroup(child, 'SIGTERM');
    if (await closedWithin(child, 3000)) return;
    signalGroup(child, 'SIGKILL');
    await child.closed;
  }

  #finish(restart: () => void, error?: string) {
    this.#retry.disconnected();
    const retryAt = this.#allowRetry ? this.#retry.schedule(restart) : null;
    const fatal = this.state.phase === 'fatal';
    this.#set({
      phase: fatal ? 'fatal' : 'exited', pid: null, channels: null, retryAt, stoppingChannels: false,
      error: fatal ? this.state.error : error ?? null,
    });
  }

  #set(patch: Partial<BackendState>) {
    this.state = { ...this.state, ...patch };
    this.publish({ type: 'backend', state: this.state });
  }

  #event(value: Record<string, unknown>) {
    if (this.state.phase === 'stopping' && (value.event === 'ready' || value.event === 'fatal')) return;
    if (value.event === 'ready' && this.state.phase !== 'starting') return;
    let event;
    try {
      event = readEvent(value, (text) => this.#redact(text));
    } catch (error) {
      this.#fatal((error as Error).message);
      return;
    }
    if (!event) return;
    if (event.event === 'ready') {
      const { event: _, channels, ...status } = event;
      this.#retry.ready();
      this.#set({ phase: 'ready', status, channels, configPath: status.config_path || this.state.configPath, error: null });
    } else if (event.event === 'fatal') {
      this.#fatal(event.error);
    } else if (event.event === 'channel') {
      const { event: _, ...channel } = event;
      this.state = { ...this.state, channels: withChannel(this.state.channels, channel) };
    }
    this.publish({ type: 'event', generation: this.state.generation, sequence: ++this.#sequence, event });
  }

  #fatal(error: string) {
    this.#set({ phase: 'fatal', error });
    if (this.#child) void this.#stopChild(this.#child);
  }

  #result(method: string, value: unknown) {
    // Publish snapshots in stdio order, alongside live channel events.
    const redact = (text: string) => this.#redact(text);
    switch (method) {
      case 'status': {
        const status = readStatus(value);
        const { channels } = readChannels((value as { channels: unknown }).channels, redact);
        return {
          ...status, channels: channels.map(({ name, label, configured, enabled, state }) =>
            ({ name, label, configured, enabled, state })),
        };
      }
      case 'channels': {
        const channels = readChannels(value, redact);
        this.#set({ channels });
        return channels;
      }
      case 'channel_update':
      case 'channel_restart': {
        const saved = method === 'channel_update' ? readSavedChannel(value, redact) : readRestartedChannel(value, redact);
        if (saved) this.#set({
          channels: { ...withChannel(this.state.channels, saved.channel), revision: saved.revision, config_error: null },
        });
        return saved;
      }
      default: return value;
    }
  }

  #requestSecrets(params?: Params<'channel_update'>) {
    if (!params?.settings) return [];
    const fields = this.state.channels?.channels.find((channel) => channel.name === params.name)?.fields ?? [];
    const keys = fields.filter((field) => field.kind === 'secret').map((field) => field.key);
    if (params.name === 'telegram') keys.push('token');
    return [...new Set(keys)].map((key) => params.settings?.[key]).filter((value): value is string =>
      typeof value === 'string' && !!value);
  }

  #redact(text: string) {
    for (const secret of this.#secrets) text = text.replaceAll(secret, '[已隐藏]');
    return redactDiagnostic(text);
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
