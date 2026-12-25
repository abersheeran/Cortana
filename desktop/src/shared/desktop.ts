import type { Channel, Channels, Method, ProtocolEvent, PublicAttachment, RequestArgs, Result, RpcReply, Status } from './protocol.js';

export const sidebarBounds = { defaultWidth: 220, min: 184, max: 320 } as const;
export const activityRailBounds = { defaultWidth: 304, min: 268, max: 460 } as const;
export const minConversationWidth = 420;

export function resolveRailWidths(
  viewportWidth: number,
  sidebarOpen: boolean,
  activityOpen: boolean,
  preferredSidebar: number = sidebarBounds.defaultWidth,
  preferredActivity: number = activityRailBounds.defaultWidth,
): { sidebarWidth: number; activityRailWidth: number; maxSidebarWidth: number; maxActivityRailWidth: number } {
  const clamp = (value: number, min: number, max: number) => Math.min(max, Math.max(min, Math.round(value)));
  const prefLeft = clamp(preferredSidebar, sidebarBounds.min, sidebarBounds.max);
  const prefRight = clamp(preferredActivity, activityRailBounds.min, activityRailBounds.max);
  if (!Number.isFinite(viewportWidth) || viewportWidth <= 0 || (!sidebarOpen && !activityOpen)) {
    return {
      sidebarWidth: prefLeft,
      activityRailWidth: prefRight,
      maxSidebarWidth: sidebarBounds.max,
      maxActivityRailWidth: activityRailBounds.max,
    };
  }
  if (sidebarOpen && !activityOpen) {
    const maxSidebarWidth = Math.max(sidebarBounds.min, Math.min(sidebarBounds.max, viewportWidth - minConversationWidth));
    return {
      sidebarWidth: Math.min(prefLeft, maxSidebarWidth),
      activityRailWidth: prefRight,
      maxSidebarWidth,
      maxActivityRailWidth: activityRailBounds.max,
    };
  }
  if (!sidebarOpen && activityOpen) {
    const maxActivityRailWidth = Math.max(activityRailBounds.min, Math.min(activityRailBounds.max, viewportWidth - minConversationWidth));
    return {
      sidebarWidth: prefLeft,
      activityRailWidth: Math.min(prefRight, maxActivityRailWidth),
      maxSidebarWidth: sidebarBounds.max,
      maxActivityRailWidth,
    };
  }
  const budget = Math.max(sidebarBounds.min + activityRailBounds.min, viewportWidth - minConversationWidth);
  let left = prefLeft;
  let right = prefRight;
  if (left + right > budget) {
    let excess = left + right - budget;
    const leftSlack = Math.max(0, left - sidebarBounds.min);
    const rightSlack = Math.max(0, right - activityRailBounds.min);
    const totalSlack = leftSlack + rightSlack;
    if (totalSlack > 0) {
      const trimLeft = Math.min(leftSlack, Math.round(excess * (leftSlack / totalSlack)));
      left -= trimLeft;
      excess -= trimLeft;
      right = Math.max(activityRailBounds.min, right - excess);
      if (left + right > budget) left = Math.max(sidebarBounds.min, budget - right);
    }
  }
  const maxSidebarWidth = Math.max(sidebarBounds.min, Math.min(sidebarBounds.max, budget - right));
  const maxActivityRailWidth = Math.max(activityRailBounds.min, Math.min(activityRailBounds.max, budget - left));
  return { sidebarWidth: left, activityRailWidth: right, maxSidebarWidth, maxActivityRailWidth };
}

export interface Preferences {
  theme: 'system' | 'light' | 'dark';
  sidebarCollapsed: boolean;
  sidebarWidth: number;
  activityRailWidth: number;
  notifications: boolean;
  globalShortcut: boolean;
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

export type MacPermission = 'accessibility' | 'screen-recording';
export type PermissionAction =
  | { action: 'request'; permission: MacPermission }
  | { action: 'settings'; permission: MacPermission; showDrag?: boolean }
  | { action: 'reveal'; target: 'app' | 'peekaboo' };

/** Only the selected runtime's grants count. A failed check is never a denial or a grant. */
export interface MacPermissions {
  macOS: number;
  app: { name: string; path: string; icon?: string };
  executable?: string;
  source: 'app' | 'local' | 'daemon' | 'bridge' | 'unavailable';
  bridge?: string;
  grants: Record<MacPermission, boolean | null>;
  /** Diagnostic only. A shared daemon can have a different responsible application. */
  appGrants?: Record<MacPermission, boolean | null>;
}

/** A null in a snapshot indicates a stored secret. It is never the credential itself. */
export type ConfigValue = string | number | boolean | null | ConfigValue[] | ConfigTable;
export interface ConfigTable { [key: string]: ConfigValue }
export interface ConfigSnapshot {
  revision: string;
  settings: ConfigTable;
  default_prompt: string;
  issue: string | null;
}
/** A null in a write request removes the field. Untouched fields are omitted. */
export type ConfigEdit = { path: string[]; value: ConfigValue } | { rename_server: string; to: string };
export type ConfigRequest = { action: 'read' } | { action: 'save'; revision: string; edits: ConfigEdit[] };
export type ConfigReply = { ok: true; snapshot: ConfigSnapshot } | { ok: false; code: string; error: string };

export type RevealItem =
  | { kind: 'config' | 'data' }
  | { kind: 'memory'; path?: string }
  | { kind: 'session'; id: string; agent?: string };

export type DesktopUpdate =
  | { type: 'preview-escape' }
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

/** A file authorized by the main process. Only session URLs may be embedded. */
export type FilePreview = {
  path: string;
  displayPath: string;
  name: string;
  size: number;
} & (
  | { kind: 'markdown'; text: string; assetBaseUrl: string; token: string }
  | { kind: 'html'; source: string | null; previewUrl: string; token: string }
  | { kind: 'image'; previewUrl: string; token: string }
  | { kind: 'text'; text: string }
  | { kind: 'unsupported'; reason: 'directory' | 'too-large' | 'binary' }
);

export interface DesktopApi {
  snapshot(): Promise<{
    backend: BackendState; preferences: Preferences; navigation: string | null; loginItemAvailable: boolean;
  }>;
  subscribe(listener: (update: DesktopUpdate) => void): () => void;
  request<M extends Method>(method: M, ...args: RequestArgs<M>): Promise<Result<M>>;
  restart(): Promise<void>;
  configuration(request: ConfigRequest): Promise<ConfigReply>;
  pickDirectory(): Promise<string | null>;
  logs(): Promise<LogTail>;
  preferences(patch: Partial<Preferences>): Promise<Preferences>;
  macPermissions(): Promise<MacPermissions>;
  /** Start a native file drag of this application's bundle. */
  dragPermissionApp(): Promise<void>;
  permissionAction(action: PermissionAction): Promise<void>;
  memoryList(query: string): Promise<{ path: string; bytes: number }[]>;
  memoryRead(path: string): Promise<string>;
  pathForFile(file: File): string;
  pickFiles(): Promise<InspectedFiles>;
  inspectFiles(paths: string[]): Promise<InspectedFiles>;
  attachmentPreview(path: string): Promise<string | null>;
  revealAttachment(path: string): Promise<void>;
  /** Read an output or follow a link from an already opened Markdown file. */
  previewFile(target: string, basePath?: string): Promise<FilePreview>;
  /** Revoke access to a preview and its assets. */
  closeFilePreview(token: string): Promise<void>;
  /** Open an authorized output in its default application. */
  openLocalFile(path: string): Promise<void>;
  /** Show an authorized output in Finder. */
  revealLocalFile(path: string): Promise<void>;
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
