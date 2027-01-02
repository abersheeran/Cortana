import { randomUUID } from 'node:crypto';
import { isIP } from 'node:net';
import { networkInterfaces } from 'node:os';
import { lookup } from 'node:dns/promises';
import type { CallToolResult } from '@modelcontextprotocol/sdk/types.js';

export const networkKey = 'cortana.local/network';
type Answer = 'allow' | 'deny' | 'cancel';
type Decision = {
  page: string;
  method: string;
  group: string;
  destination: string;
  preview?: [string, string];
  done: (allow: boolean) => void;
};
type Continuation = { tab: string; respond: (answer: Answer) => Promise<CallToolResult> };
export type Continuations = Map<string, Continuation>;

const local = (host: string) => ['127.0.0.1', 'localhost', '[::1]'].includes(host);
function publicAddress(ip: string): boolean {
  if (isIP(ip) === 6) return /^[23][\da-f]{3}:/i.test(ip) && !/^(?:2002:|2001:(?:0*:|db8:))/i.test(ip);
  const [a, b] = ip.split('.').map(Number);
  return (
    isIP(ip) === 4 &&
    !!a &&
    b !== undefined &&
    a < 224 &&
    ![10, 127].includes(a) &&
    !(a === 100 && b >= 64 && b < 128) &&
    !(a === 169 && b === 254) &&
    !(a === 172 && b >= 16 && b <= 31) &&
    !(a === 192 && (b === 168 || b === 0)) &&
    !(a === 198 && (b === 18 || b === 19))
  );
}

// A Windows TUN resolver can return synthetic addresses for both ends of
// a page's HTTPS traffic. Never turn that range into an IP allowlist.
const fake = (ip: string) => isIP(ip) === 4 && /^198\.1[89]\./.test(ip) && !/^198\.18\.0\.[0-3]$/.test(ip);
const domain = (url: URL) =>
  url.protocol === 'https:' &&
  !url.port &&
  !url.username &&
  !url.password &&
  !isIP(url.hostname) &&
  /^(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}$/i.test(url.hostname) &&
  !/\.(?:internal|local|localhost|lan|home|intranet|test|invalid|example|onion|arpa)$/i.test(url.hostname);

function mappedTunnel() {
  return (
    process.platform === 'win32' &&
    Object.entries(networkInterfaces()).some(
      ([name, addresses]) =>
        /tun|clash|mihomo|sing-box|meta/i.test(name) &&
        addresses?.some(a => !a.internal && a.family === 'IPv4' && /^198\.18\.0\.[0-3]\/30$/.test(a.cidr ?? ''))
    )
  );
}

export function tunnelPair(source: URL, target: URL, from: string[], to: string[], active: boolean) {
  return (
    active &&
    domain(source) &&
    domain(target) &&
    source.hostname !== target.hostname &&
    from.length > 0 &&
    to.length > 0 &&
    from.every(fake) &&
    to.every(fake) &&
    to.every(ip => !from.includes(ip))
  );
}

// Only establishes eligibility for the per-document owner prompt. Chromium
// still resolves the original name, validates TLS and enforces CORS and CSP.
export async function externalAllowed(page: string, target: URL): Promise<boolean> {
  const source = new URL(page);
  if (local(source.hostname) && local(target.hostname)) return true;
  if (
    target.protocol !== 'https:' ||
    isIP(target.hostname) ||
    target.username ||
    target.password ||
    local(target.hostname) ||
    target.origin.length > 256 ||
    !target.hostname.includes('.') ||
    /(?:^|\.)(?:internal|local|localhost|lan|home|intranet|arpa)\.?$/i.test(target.hostname)
  )
    return false;
  try {
    const to = (await lookup(target.hostname, { all: true })).map(x => x.address);
    if (!to.length) return false;
    if (to.every(publicAddress)) return true;
    if (!to.every(fake) || !domain(source) || !domain(target) || !mappedTunnel()) return false;
    const from = (await lookup(source.hostname, { all: true })).map(x => x.address);
    return tunnelPair(source, target, from, to, true);
  } catch {
    return false;
  }
}

export function safeDestination(url: URL) {
  // Omit query, fragment, opaque identifiers and all headers and body data.
  const path = url.pathname
    .split('/')
    .slice(1, 7)
    .map(segment => (/^[a-z][a-z_-]{0,17}$|^v[0-9]{1,2}$/i.test(segment) ? segment : '_'));
  return url.origin + '/' + path.join('/');
}

// One action, one tab and one live CDP session. Only the gateway receives
// the opaque ticket, via MCP metadata, never via a tool's arguments or DOM.
export class NetworkGate {
  private queue: Decision[] = [];
  private active?: { token: string; batch: Decision[] };
  private output = Promise.withResolvers<CallToolResult>();
  private timer?: NodeJS.Timeout;
  private count = 0;
  private closed = false;
  private started = Date.now();
  private elapsed = 0;
  private paused = 0;
  private scheduled = false;

  constructor(
    private tab: string,
    private tickets: Continuations,
    private stop: () => void,
    private budget: number,
    private typedReads = false,
    readonly liveActions = false
  ) {
    this.resumeTimer();
  }

  private resumeTimer() {
    clearTimeout(this.timer);
    this.started = Date.now();
    this.timer = setTimeout(this.stop, Math.max(1, this.budget - this.elapsed));
  }

  get waiting() {
    return !!this.active || !!this.queue.length;
  }
  get time() {
    return this.elapsed + (this.paused ? 0 : Date.now() - this.started);
  }

  start(action: Promise<CallToolResult>) {
    const initial = this.output.promise;
    void action.then(
      result => {
        this.close();
        this.output.resolve(result);
      },
      () => {
        this.close();
        this.output.resolve({ isError: true, content: [{ type: 'text', text: 'Hidden action failed.' }] });
      }
    );
    return initial;
  }

  close() {
    this.closed = true;
    clearTimeout(this.timer);
    if (this.active) {
      this.tickets.delete(this.active.token);
      for (const item of this.active.batch) item.done(false);
      this.active = undefined;
    }
    for (const item of this.queue.splice(0)) item.done(false);
  }

  ask(
    page: string,
    method: string,
    destination: string,
    group = method,
    preview?: [string, string]
  ): Promise<boolean> {
    if (this.closed || this.queue.length >= 32 || this.count >= 16) return Promise.resolve(false);
    return new Promise(done => {
      this.queue.push({ page, method, group, destination, preview, done });
      this.schedule();
    });
  }

  private schedule() {
    if (this.closed || this.active || this.scheduled || !this.queue.length) return;
    this.scheduled = true;
    setTimeout(() => {
      this.scheduled = false;
      if (this.closed || this.active || !this.queue.length) return;
      if (++this.count > 16) {
        for (const entry of this.queue.splice(0)) entry.done(false);
        return;
      }
      const first = this.queue.shift()!;
      const { page, method } = first;
      const batch = [first];
      if (method === 'READ') {
        let length = first.destination.length;
        // Keep independent kinds of dependencies on separate cards. Rejecting
        // a third-party script should not also reject map images.
        while (
          this.queue[0]?.method === method &&
          this.queue[0].group === first.group &&
          this.queue[0].page === page &&
          batch.length < 8 &&
          (length += this.queue[0].destination.length) <= 1100
        )
          batch.push(this.queue.shift()!);
      }
      const token = randomUUID(),
        tab = this.tab;
      this.active = { token, batch };
      this.paused = Date.now();
      this.elapsed += this.paused - this.started;
      clearTimeout(this.timer);
      this.timer = setTimeout(() => {
        this.close();
        this.stop();
      }, 105000);
      this.tickets.set(token, {
        tab,
        respond: answer => {
          this.tickets.delete(token);
          this.active = undefined;
          this.output = Promise.withResolvers<CallToolResult>();
          this.paused = 0;
          this.resumeTimer();
          for (const item of batch) item.done(answer === 'allow');
          if (answer === 'cancel') {
            this.close();
            this.stop();
          } else this.schedule();
          return this.output.promise;
        },
      });
      this.output.resolve({
        content: [],
        _meta: {
          [networkKey]: {
            token,
            tab,
            page,
            method,
            // Chromium reports the resource type. A script can never confer
            // authority on an API, stylesheet or image from the same host.
            ...(this.typedReads && method === 'READ' ? { resourceType: first.group } : {}),
            destinations: first.preview ? [page, ...first.preview] : batch.map(item => item.destination),
          },
        },
      });
    }, 28);
  }
}
