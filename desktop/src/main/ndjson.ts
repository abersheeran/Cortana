import { StringDecoder } from 'node:string_decoder';
import { maxRequestBytes, RpcError } from '../shared/protocol.js';
import { redactDiagnostic } from './system.js';

export class Lines {
  #decoder = new StringDecoder('utf8');
  #parts: string[] = [];
  #size = 0;
  #discard = false;

  constructor(
    private readonly onLine: (line: string) => void,
    private readonly onOverflow = () => {},
    private readonly limit = maxRequestBytes,
  ) {}

  push(chunk: Buffer<ArrayBufferLike>) {
    this.#consume(this.#decoder.write(chunk));
  }

  finish() {
    this.#consume(this.#decoder.end());
    if (this.#size || this.#discard) this.#flush();
  }

  #consume(text: string) {
    let start = 0;
    for (let newline = text.indexOf('\n'); newline >= 0; newline = text.indexOf('\n', start)) {
      this.#append(text.slice(start, newline));
      this.#flush();
      start = newline + 1;
    }
    this.#append(text.slice(start));
  }

  #append(part: string) {
    if (!part || this.#discard) return;
    this.#size += Buffer.byteLength(part);
    if (this.#size > this.limit) {
      this.#parts = [];
      this.#discard = true;
      this.onOverflow();
    } else {
      this.#parts.push(part);
    }
  }

  #flush() {
    if (!this.#discard) this.onLine(this.#parts.join('').replace(/\r$/, ''));
    this.#parts = [];
    this.#size = 0;
    this.#discard = false;
  }
}

type WriteLine = (line: string, onError: (error: Error | null | undefined) => void) => void;

export class Rpc {
  #nextId = 1;
  #pending = new Map<number, {
    method: string; resolve: (value: unknown) => void; reject: (error: Error) => void;
  }>();

  constructor(
    private readonly write: WriteLine,
    private readonly onEvent: (value: Record<string, unknown>) => void,
    private readonly readResult: (method: string, value: unknown) => unknown = (_method, value) => value,
    private readonly redact = redactDiagnostic,
  ) {}

  request(method: string, params?: unknown): Promise<unknown> {
    const id = this.#nextId++;
    return new Promise((resolve, reject) => {
      const failed = (error: Error | null | undefined) => {
        if (error && this.#pending.delete(id)) reject(error);
      };
      this.#pending.set(id, { method, resolve, reject });
      try {
        const line = JSON.stringify({ id, method, params }) + '\n';
        if (Buffer.byteLength(line) > maxRequestBytes) throw new RpcError('消息超过桌面连接的大小上限。');
        this.write(line, failed);
      } catch (error) {
        failed(error as Error);
      }
    });
  }

  receive(line: string): boolean {
    let data: unknown;
    try {
      data = JSON.parse(line);
    } catch {
      return false;
    }
    if (!data || typeof data !== 'object' || Array.isArray(data)) return false;
    const value = data as Record<string, unknown>;
    if (typeof value.event === 'string') {
      this.onEvent(value);
      return true;
    }
    if (typeof value.id !== 'number' || !Number.isSafeInteger(value.id) || value.id < 1) return false;
    const pending = this.#pending.get(value.id);
    if (!pending) return true;
    this.#pending.delete(value.id);
    if (typeof value.error === 'string') {
      const code = typeof value.code === 'string' && /^[a-z][a-z0-9_]{0,63}$/.test(value.code) ? value.code : undefined;
      pending.reject(new RpcError(this.redact(value.error), code));
    } else if (Object.hasOwn(value, 'result')) {
      try {
        pending.resolve(this.readResult(pending.method, value.result));
      } catch (error) {
        pending.reject(error as Error);
      }
    } else pending.reject(new RpcError('后端返回了无效的响应'));
    return true;
  }

  disconnect(reason: string) {
    const error = new Error(reason);
    for (const pending of this.#pending.values()) pending.reject(error);
    this.#pending.clear();
  }
}
