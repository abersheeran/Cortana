import type { Channel, Channels, Method, ProtocolEvent, PublicAttachment, RequestArgs, Result, RpcReply, Status } from './protocol.js';

export interface Preferences {
  theme: 'system' | 'light' | 'dark';
  notifications: boolean;
  globalShortcut: boolean;
  sidebarCollapsed: boolean;
  openAtLogin: boolean;
  confirmQuit: boolean;
}

export interface BackendState {
  phase: 'starting' | 'ready' | 'fatal' | 'exited' | 'stopping';
  generation: number;
  pid: number | null;
  configPath: string;
  status: Status | null;
  error: string | null;
  channels: Channels | null;
  proxyConfigured: boolean;
  retryAt: number | null;
  stoppingChannels: boolean;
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

export interface InspectedAttachment extends PublicAttachment {
  path: string;
  size: number;
  thumbnail: string | null;
}

export interface InspectedFiles {
  files: InspectedAttachment[];
  errors: string[];
}

export interface DesktopApi {
  snapshot(): Promise<{
    backend: BackendState; preferences: Preferences; navigation: string | null; loginItemAvailable: boolean;
  }>;
  subscribe(listener: (update: DesktopUpdate) => void): () => void;
  request<M extends Method>(method: M, ...args: RequestArgs<M>): Promise<Result<M>>;
  restart(): Promise<void>;
  logs(): Promise<LogTail>;
  preferences(patch: Partial<Preferences>): Promise<Preferences>;
  memoryList(query: string): Promise<{ path: string; bytes: number }[]>;
  memoryRead(path: string): Promise<string>;
  pathForFile(file: File): string;
  pickFiles(): Promise<InspectedFiles>;
  inspectFiles(paths: string[]): Promise<InspectedFiles>;
  attachmentPreview(path: string): Promise<string | null>;
  revealAttachment(path: string): Promise<void>;
  reveal(item: RevealItem): Promise<void>;
  openConfig(): Promise<void>;
  openExternal(url: string): Promise<void>;
  copy(text: string): Promise<void>;
}

export interface DesktopBridge extends Omit<DesktopApi, 'request'> {
  request<M extends Method>(method: M, ...args: RequestArgs<M>): Promise<RpcReply<Result<M>>>;
}

export function isActiveChannel(channel: Channel): boolean {
  return channel.state === 'running' || channel.state === 'retrying' || channel.state === 'starting';
}

export function shouldConfirmQuit(channels: readonly Channel[], confirmQuit: boolean, skipConfirmation: boolean): boolean {
  return confirmQuit && !skipConfirmation && channels.some(isActiveChannel);
}

export function externalUrl(input: string): string | null {
  try {
    const url = new URL(input);
    return ['http:', 'https:', 'mailto:'].includes(url.protocol) ? url.href : null;
  } catch {
    return null;
  }
}
