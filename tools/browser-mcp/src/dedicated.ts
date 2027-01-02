// Windows deployment only. Never discover or open a default browser profile.
// The interactive sign-in helper is a separate user-initiated program.
import { spawn, type ChildProcess } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { lstat, readFile, realpath, unlink, writeFile } from 'node:fs/promises';
import { isAbsolute, join, resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { endpoint } from './hiddenTarget.js';

const unavailable = () => new Error('Dedicated shared browser unavailable. Check the dedicated login session.');
const flags = [
  '--no-first-run',
  '--no-default-browser-check',
  '--disable-extensions',
  '--disable-background-mode',
  '--disable-background-networking',
  '--disable-component-update',
  '--disable-sync',
  '--disable-breakpad',
  '--disable-crash-reporter',
  '--disable-session-crashed-bubble',
  '--remote-debugging-address=127.0.0.1',
  '--remote-debugging-port=0',
  '--enable-automation',
];

export const profileMarker = 'cortana-hidden-v1';

// Both entry points require the same marked, non-redirected profile.
export async function dedicatedData(dir: string) {
  const data = join(dir, 'User Data');
  const marker = join(dir, 'dedicated.flag');
  if (
    process.platform !== 'win32' ||
    !isAbsolute(dir) ||
    (await realpath(dir)).toLowerCase() !== resolve(dir).toLowerCase() ||
    (await realpath(data)).toLowerCase() !== resolve(data).toLowerCase() ||
    !(await lstat(data)).isDirectory() ||
    !(await lstat(marker)).isFile() ||
    (await readFile(marker, 'utf8')).trim() !== profileMarker
  )
    throw unavailable();
  return data;
}

export function dedicatedArgs(data: string, id: string) {
  return [
    '--user-data-dir=' + data,
    '--cortana-session=' + id,
    ...flags,
    '--disable-session-restore',
    '--disable-restore-session-state',
    '--disable-features=SessionRestore,InfiniteSessionRestore,SessionRestoreInfobar',
    'about:blank',
  ];
}

async function command(
  url: URL,
  method: string
): Promise<{ arguments?: string[]; targetInfos?: { type: string; url: string }[] }> {
  const socket = new WebSocket(url);
  return new Promise((ok, fail) => {
    const timer = setTimeout(() => {
      socket.close();
      fail(unavailable());
    }, 1800);
    const stop = () => {
      clearTimeout(timer);
      fail(unavailable());
    };
    socket.onopen = () => socket.send(JSON.stringify({ id: 1, method }));
    socket.onclose = socket.onerror = stop;
    socket.onmessage = event => {
      try {
        const msg = JSON.parse(String(event.data));
        if (msg.id !== 1) return;
        clearTimeout(timer);
        if (msg.error) fail(unavailable());
        else ok(msg.result);
      } catch {
        stop();
      } finally {
        socket.close();
      }
    };
  });
}

type Lease = { id: string; pid: number; mode: 'login' | 'hidden' };

export class Dedicated {
  private child?: ChildProcess;
  private opened?: Promise<URL>;
  private closing?: Promise<void>;
  private idle?: NodeJS.Timeout;
  private readonly lock: string;
  private readonly data: string;
  private readonly exe: string;

  constructor(
    private readonly dir: string,
    exe?: string
  ) {
    if (process.platform !== 'win32' || !isAbsolute(dir) || !exe || !isAbsolute(exe)) throw unavailable();
    this.lock = join(dir, 'session.json');
    this.data = join(dir, 'User Data');
    this.exe = exe;
  }

  private async resolveLease(lease: Lease): Promise<URL> {
    const file = join(this.data, 'DevToolsActivePort');
    if ((await lstat(file)).isSymbolicLink()) throw unavailable();
    const [port, path] = (await readFile(file, 'utf8')).trim().split(/\r?\n/);
    const url = endpoint('ws://127.0.0.1:' + port + path);
    const args = (await command(url, 'Browser.getBrowserCommandLine')).arguments ?? [];
    if (
      !args.includes('--user-data-dir=' + this.data) ||
      !args.includes('--cortana-session=' + lease.id) ||
      (lease.mode === 'hidden' && !args.includes('--headless=new'))
    )
      throw unavailable();
    if (lease.mode === 'hidden') {
      const targets = (await command(url, 'Target.getTargets')).targetInfos?.filter(t => t.type === 'page');
      if (targets?.length !== 1 || targets[0]?.url !== 'about:blank') throw unavailable();
    }
    return url;
  }

  private async release(id: string) {
    const active = JSON.parse(await readFile(this.lock, 'utf8'));
    if (active.id === id) await unlink(this.lock);
  }

  private async start(): Promise<URL> {
    await dedicatedData(this.dir);
    const id = randomUUID();
    const lease: Lease = { id, pid: process.pid, mode: 'hidden' };
    try {
      await writeFile(this.lock, JSON.stringify(lease), { flag: 'wx' });
    } catch (e) {
      if ((e as NodeJS.ErrnoException).code !== 'EEXIST') throw unavailable();
      const user: Lease = JSON.parse(await readFile(this.lock, 'utf8'));
      if (user.mode !== 'login' || !Number.isSafeInteger(user.pid) || user.pid <= 1) throw unavailable();
      process.kill(user.pid, 0);
      return this.resolveLease(user);
    }
    try {
      const child = (this.child = spawn(this.exe, ['--headless=new', ...dedicatedArgs(this.data, id)], {
        windowsHide: true,
        stdio: 'ignore',
        env: Object.fromEntries(
          Object.entries(process.env).filter(([k]) =>
            /^(Path|TEMP|TMP|SystemRoot|WINDIR|LOCALAPPDATA|USERPROFILE|PROGRAMDATA|SystemDrive|APPDATA|ProgramFiles|COMSPEC)$/i.test(
              k
            )
          )
        ),
      }));
      let failed = false;
      child.once('error', () => {
        failed = true;
      });
      child.once('exit', () => {
        void this.release(id).catch(() => {});
      });
      for (let i = 0; i < 100 && child.exitCode === null && !failed; i++) {
        await delay(100);
        try {
          return await this.resolveLease(lease);
        } catch {
          /* Wait for this launch's receipt. */
        }
      }
      throw unavailable();
    } catch {
      this.child?.kill();
      if (!this.child?.pid) await this.release(id).catch(() => {});
      throw unavailable();
    }
  }

  // Only this service's own verified, windowless process can run page scripts.
  ownsHeadless() {
    return !!this.child?.pid && this.child.exitCode === null && !this.child.signalCode;
  }

  async acquire() {
    clearTimeout(this.idle);
    if (this.closing) await this.closing;
    clearTimeout(this.idle);
    this.opened ??= this.start();
    return this.opened;
  }

  idleWhen(unused: () => boolean) {
    clearTimeout(this.idle);
    this.idle = setTimeout(() => {
      if (unused()) void this.close();
    }, 1500);
    this.idle.unref();
  }

  async close() {
    clearTimeout(this.idle);
    if (this.closing) return this.closing;
    const opening = this.opened;
    this.opened = undefined;
    if (!opening) return;
    this.closing = (async () => {
      const url = await opening.catch(() => undefined);
      const child = this.child;
      this.child = undefined;
      // The sign-in browser belongs to the user. Only release its connection.
      if (!child || child.exitCode !== null || child.signalCode) return;
      if (url) await command(url, 'Browser.close').catch(() => {});
      for (let i = 0; i < 25 && child.exitCode === null && !child.signalCode; i++) await delay(50);
      if (child.exitCode === null && !child.signalCode) child.kill();
      await delay(50);
    })().finally(() => {
      this.closing = undefined;
    });
    return this.closing;
  }

  stopOwned() {
    this.child?.kill();
  }
}
