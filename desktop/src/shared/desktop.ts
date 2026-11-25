import type { Method, ProtocolEvent, RequestArgs, Result, Status } from './protocol.js';

export interface Preferences {
  theme: 'system' | 'light' | 'dark';
  notifications: boolean;
  globalShortcut: boolean;
  sidebarCollapsed: boolean;
}

export interface BackendState {
  phase: 'starting' | 'ready' | 'fatal' | 'exited';
  generation: number;
  pid: number | null;
  configPath: string;
  status: Status | null;
  error: string | null;
}

export interface LogTail {
  path: string;
  lines: string[];
}

export type RevealItem =
  | { kind: 'config' | 'data' }
  | { kind: 'memory'; path?: string }
  | { kind: 'session'; id: string };

export type DesktopUpdate =
  | { type: 'backend'; state: BackendState }
  | { type: 'event'; generation: number; sequence: number; event: ProtocolEvent }
  | { type: 'navigate'; key: string };

export interface DesktopApi {
  snapshot(): Promise<{ backend: BackendState; preferences: Preferences; navigation: string | null }>;
  subscribe(listener: (update: DesktopUpdate) => void): () => void;
  request<M extends Method>(method: M, ...args: RequestArgs<M>): Promise<Result<M>>;
  restart(): Promise<void>;
  logs(): Promise<LogTail>;
  telegramPids(): Promise<number[]>;
  preferences(patch: Partial<Preferences>): Promise<Preferences>;
  memoryList(query: string): Promise<{ path: string; bytes: number }[]>;
  memoryRead(path: string): Promise<string>;
  reveal(item: RevealItem): Promise<void>;
  openConfig(): Promise<void>;
  openExternal(url: string): Promise<void>;
  copy(text: string): Promise<void>;
}

export function externalUrl(input: string): string | null {
  try {
    const url = new URL(input);
    return ['http:', 'https:', 'mailto:'].includes(url.protocol) ? url.href : null;
  } catch {
    return null;
  }
}
