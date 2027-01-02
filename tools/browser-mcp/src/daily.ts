// Opt-in attachment to a locally installed Chrome extension. This is a
// per-user native messaging pipe. There is no HTTP listener or profile scan.
import { randomUUID } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { createConnection, type Socket } from 'node:net';
import { join } from 'node:path';

type Data = Record<string, any>;
const unavailable = () =>
  new Error('DailyChromeUnavailable: enable the Cortana extension in a normal Chrome window.');
// Never forward arbitrary extension errors or URLs from the owner’s page.
const reasons = {
  NO_GRANT: 'No tab is shared for that exact origin. Select the intended tab in the extension.',
  BUSY: 'Another task still holds the selected tab.',
  PAGE_CHANGED: 'The selected document, route, or tab ownership changed.',
  ATTACH_FAILED: 'Chrome would not attach the debugger. Check for DevTools or another debugger.',
  CHILD_FRAMES:
    'Protected reload stopped because the page has embedded frames. Use the direct no-reload option in the popup.',
  BEFORE_UNLOAD:
    'Protected reload stopped because the page has a leave-page handler. Use the direct no-reload option in the popup.',
  UNVERIFIED: 'Chrome could not verify a safe reload. Use the direct no-reload option in the popup.',
  USER_ACTIVE: 'The page still has a recent user gesture. Wait until it has cleared.',
  UNSAFE_ACTION: 'The page could not be guarded against focus changes. No action was attempted.',
  STALE_TARGET:
    'The element, conversation or draft changed. Check the current page before requesting another action.',
  LEGACY_CLIENT: 'Update the browser MCP and Cortana backend for direct interaction.',
} as const;
export class ChromeFailure extends Error {
  constructor(code: keyof typeof reasons) {
    super(code + ': ' + reasons[code]);
  }
}
type Listener = (event: Data) => void;
type Call = { tab: string; resolve: (r: Data) => void; reject: (e: Error) => void; timer: NodeJS.Timeout };

export type ChromeGroup = { groupKey: string; groupTitle?: string; origin?: string };

// This label is visible outside Cortana. Keep it short, single-line and
// free of URL, email and common credential forms. Do not use raw prompts.
export function groupTitle(value?: string): string | undefined {
  const clean = value
    ?.normalize('NFC')
    .replace(/\s+/gu, ' ')
    .replace(/[\p{Cc}\p{Cf}]/gu, '')
    .trim();
  if (
    !clean ||
    /(?:\w+:\/\/|www\.|[^\s@]+@[^\s@]+\.[^\s@]+|(?:token|password|api[_-]?key|密钥|密码|验证码)\s*[:=：]|(?:gh[pousr]_|github_pat_|sk-)[a-z0-9_-]{8,})/i.test(
      clean
    )
  )
    return undefined;
  return Array.from(clean).slice(0, 32).join('').trim();
}

export class ChromeBridge {
  private socket?: Socket;
  private opening?: Promise<Socket>;
  private events = new Map<string, Listener>();
  private calls = new Map<string, Call>();

  private connect() {
    return (this.opening ??= this.open().catch(e => {
      this.opening = undefined;
      throw e;
    }));
  }

  private async open(): Promise<Socket> {
    if (process.platform !== 'win32') throw unavailable();
    // The host publishes only a short-lived random pipe name, under its
    // own user-only installation directory. Never accept an input path.
    const pipe = (await readFile(join(import.meta.dirname, '../../chrome-bridge/session.pipe'), 'utf8')).trim();
    if (!/^cortana-daily-[0-9a-f]{32}$/.test(pipe)) throw unavailable();
    const socket = createConnection('\\\\.\\pipe\\' + pipe);
    this.socket = socket;
    let buf: Buffer = Buffer.alloc(0);
    socket.on('data', chunk => {
      try {
        buf = Buffer.concat([buf, Buffer.from(chunk)]);
        while (buf.length >= 4) {
          const len = buf.readUInt32LE();
          if (!len || len > 900000) throw unavailable();
          if (buf.length < 4 + len) break;
          const msg = JSON.parse(buf.subarray(4, 4 + len).toString('utf8'));
          buf = buf.subarray(4 + len);
          if (msg.event) this.events.get(msg.tab)?.(msg.event);
          else {
            const call = this.calls.get(msg.id);
            if (!call || call.tab !== msg.tab) continue;
            clearTimeout(call.timer);
            this.calls.delete(msg.id);
            if (msg.ok) call.resolve(msg.result ?? {});
            else
              call.reject(
                typeof msg.code === 'string' && Object.hasOwn(reasons, msg.code)
                  ? new ChromeFailure(msg.code as keyof typeof reasons)
                  : unavailable()
              );
          }
        }
      } catch {
        socket.destroy();
      }
    });
    socket.on('error', () => socket.destroy());
    socket.on('close', () => {
      if (this.socket !== socket) return;
      this.socket = undefined;
      this.opening = undefined;
      for (const call of this.calls.values()) {
        clearTimeout(call.timer);
        call.reject(unavailable());
      }
      this.calls.clear();
      const owners = [...this.events.values()];
      this.events.clear();
      for (const emit of owners) emit({ method: 'Inspector.detached' });
    });
    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => socket.destroy(), 3200);
      socket.once('connect', () => {
        clearTimeout(timer);
        resolve();
      });
      socket.once('close', () => {
        clearTimeout(timer);
        reject(unavailable());
      });
    });
    return socket;
  }

  async attach(tab: string, group: ChromeGroup, listener: Listener) {
    const socket = await this.connect();
    if (socket !== this.socket || socket.destroyed || this.events.has(tab)) throw unavailable();
    this.events.set(tab, listener);
    try {
      // A separate verb makes older extensions fail closed. They must never
      // create a replacement tab in response to an existing-page request.
      return await this.call(tab, group.origin ? 'reserveSelected' : 'create', group);
    } catch (e) {
      this.release(tab);
      throw e;
    }
  }

  call(tab: string, op: string, args: Data = {}): Promise<Data> {
    const socket = this.socket;
    if (!socket || socket.destroyed || !this.events.has(tab)) return Promise.reject(unavailable());
    return new Promise((resolve, reject) => {
      const id = randomUUID();
      const data = Buffer.from(JSON.stringify({ id, tab, op, args }));
      if (data.length > 500000) return reject(unavailable());
      const prefix = Buffer.alloc(4);
      prefix.writeUInt32LE(data.length);
      const timer = setTimeout(
        () => {
          this.calls.delete(id);
          reject(unavailable());
        },
        op === 'Page.navigate' ? 30000 : 9000
      );
      this.calls.set(id, { tab, resolve, reject, timer });
      socket.write(Buffer.concat([prefix, data]));
    });
  }

  release(tab: string, notify = true) {
    if (!this.events.has(tab)) return;
    if (notify) void this.call(tab, 'dispose').catch(() => {});
    this.events.delete(tab);
    for (const [id, call] of this.calls) {
      if (call.tab !== tab) continue;
      clearTimeout(call.timer);
      this.calls.delete(id);
      call.reject(unavailable());
    }
  }

  shutdown() {
    this.socket?.destroy();
  }
}

export type Daily = { bridge: ChromeBridge; tab: string; group: ChromeGroup };
