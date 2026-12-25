import { codeAgents } from './configuration';
import { isWindows } from './platform';
import type { TokenUsage } from '../shared/protocol.js';

export function tapeLabel(name: string): string {
  if (name === 'desktop') return '桌面';
  if (name === 'lark') return '飞书';
  if (name === 'owner') return '主对话';
  if (name === 'cli') return '终端';
  if (name.startsWith('telegram:')) return 'Telegram 会话';
  if (name === 'cortana:dream') return '记忆整理';
  const task = /^cortana:task:(\d+)$/.exec(name);
  return task ? `任务 #${task[1]}` : name;
}

export function originLabel(origin: string): string {
  if (origin === 'telegram' || origin.startsWith('telegram:')) return 'Telegram';
  if (origin === 'terminal') return '终端';
  return tapeLabel(origin);
}

const day = new Intl.DateTimeFormat('zh-CN', { timeZone: 'UTC', year: 'numeric', month: 'long', day: 'numeric' });
const time = new Intl.DateTimeFormat('zh-CN', { timeZone: 'UTC', hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
const clock = new Intl.DateTimeFormat('zh-CN', { timeZone: 'UTC', hour: '2-digit', minute: '2-digit', second: '2-digit', hourCycle: 'h23' });
const tokenCount = new Intl.NumberFormat('zh-CN');

function offsetDate(at: number, offset: string) {
  const match = /^([+-])(\d\d):(\d\d)$/.exec(offset);
  const minutes = match ? (Number(match[2]) * 60 + Number(match[3])) * (match[1] === '-' ? -1 : 1) : 0;
  return new Date(at + minutes * 60_000);
}

export function localTime(at: number, offset: string) {
  const date = offsetDate(at, offset);
  return { day: day.format(date), time: time.format(date) };
}

export function localClockTime(at: number, offset: string): string {
  return clock.format(offsetDate(at, offset));
}

export function formatDuration(ms: number | undefined): string {
  if (ms === undefined || !Number.isFinite(ms) || ms < 0) return '';
  if (ms < 1000) return `${Math.round(ms)}ms`;
  if (ms < 60_000) return `${Number((ms / 1000).toFixed(1))}s`;
  const seconds = Math.floor(ms / 1000);
  return `${Math.floor(seconds / 60)}m ${seconds % 60}s`;
}

export function formatTokens(usage: TokenUsage): string {
  return `输入 ${tokenCount.format(usage.input_tokens)} · 输出 ${tokenCount.format(usage.output_tokens)}`;
}

export function formatJsonDisplay(raw: string): string {
  try {
    return JSON.stringify(JSON.parse(raw), null, 2);
  } catch {
    return raw;
  }
}

export function dateTime(at: number | null, offset: string) {
  if (at == null) return '—';
  const value = localTime(at, offset);
  return value.day + ' ' + value.time;
}

export function relativeTime(at: number, now = Date.now()) {
  const minutes = Math.round((at - now) / 60_000);
  if (Math.abs(minutes) < 1) return '刚刚';
  const range = Math.abs(minutes);
  const formatter = new Intl.RelativeTimeFormat('zh-CN', { numeric: 'always' });
  if (range < 60) return formatter.format(minutes, 'minute');
  if (range < 1440) return formatter.format(Math.round(minutes / 60), 'hour');
  return formatter.format(Math.round(minutes / 1440), 'day');
}

export function repeatInterval(minutes: number) {
  if (minutes === 1440) return '每天';
  return minutes % 60 === 0 ? `每 ${minutes / 60} 小时` : `每 ${minutes} 分钟`;
}

export function mcpPromptCommand(server: string, name: string, args: ReadonlyArray<readonly [string, string]>) {
  const assignments = args.map(([key, value]) => {
    const escaped = value.replaceAll('\\', '\\\\').replaceAll('"', '\\"').replace(/\r\n?|\n/g, '\\n');
    return `${key}="${escaped}"`;
  });
  return ['/mcp prompt', server, name, ...assignments].join(' ');
}

/** Quote one literal argument for Windows PowerShell or a Unix shell. */
export function shellQuote(value: string, windows = isWindows): string {
  if (windows) return "'" + value.replace(/['\u2018\u2019\u201a\u201b]/g, '$&$&') + "'";
  return "'" + value.replaceAll("'", "'\\''") + "'";
}

// Enter the session's original directory before invoking its owning CLI.
export function codeAgentResumeCommand(agent: string, cwd: string, id: string, windows = isWindows): string {
  const command = codeAgents.find((item) => item.id === agent)?.resume;
  if (!command) return '';
  if (windows) return `Set-Location -LiteralPath ${shellQuote(cwd, true)}; if ($?) { ${command} ${shellQuote(id, true)} }`;
  return `cd ${shellQuote(cwd, false)} && ${command} ${shellQuote(id, false)}`;
}

export function claudeResumeCommand(cwd: string, id: string, windows = isWindows): string {
  return codeAgentResumeCommand('claude_code', cwd, id, windows);
}

export function errorText(error: unknown): string {
  return (error instanceof Error ? error.message : String(error))
    .replace(/^Error invoking remote method '[^']+': (?:Error: )?/, '');
}

export interface NoteLocation {
  path: string;
  fragment?: string;
}

export function noteLink(current: string, href: string): NoteLocation | null {
  if (!href || /^[\w+.-]+:|^[\/\\]/.test(href)) return null;
  const [address, hash] = href.split(/#(.*)/s, 2);
  try {
    const path = decodeURIComponent(address.split('?')[0]);
    const fragment = hash ? decodeURIComponent(hash) : undefined;
    if (!path) return { path: current, fragment };
    if (path.startsWith('/') || /[\\\0]/.test(path)) return null;
    const parts = current.split('/').slice(0, -1);
    for (const part of path.split('/')) {
      if (part === '..') {
        if (!parts.length) return null;
        parts.pop();
      } else if (part && part !== '.') {
        if (part.startsWith('.')) return null;
        parts.push(part);
      }
    }
    return parts.length ? { path: parts.join('/'), fragment } : null;
  } catch {
    return null;
  }
}

export function secondsUntil(at: number, now: number) {
  return Math.max(0, Math.ceil((at - now) / 1000));
}

export function highlightPattern(query: string) {
  const words = [...new Set(query.trim().split(/\s+/).filter(Boolean))].sort((a, b) => b.length - a.length);
  if (!words.length) return null;
  const escaped = words.map((word) => word.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'));
  return new RegExp('(' + escaped.join('|') + ')', 'giu');
}

/** Display a local file size in binary units. */
export function fileSize(bytes: number) {
  if (bytes < 1024) return `${bytes} B`;
  const unit = bytes < 1024 ** 2 ? 'KiB' : bytes < 1024 ** 3 ? 'MiB' : 'GiB';
  const scale = unit === 'KiB' ? 1024 : unit === 'MiB' ? 1024 ** 2 : 1024 ** 3;
  return `${(bytes / scale).toLocaleString('zh-CN', { maximumFractionDigits: 1 })} ${unit}`;
}

function middleTruncatePath(rawPath: string, maxChars: number): string {
  const chars = Array.from(rawPath);
  if (chars.length <= maxChars || !(/[\/\\]/.test(rawPath)) || /^https?:\/\//i.test(rawPath)) return rawPath;
  const sep = rawPath.includes('\\') && !rawPath.includes('/') ? '\\' : '/';
  const parts = rawPath.split(/[\/\\]/);
  const file = parts.at(-1) || parts.at(-2) || '';
  if (!file) return rawPath;
  const fileChars = Array.from(file);
  const absolute = parts[0] === '';
  // Keep normal filenames intact so narrow cards never chop identifiers or extensions.
  if (fileChars.length > 48 && fileChars.length + 2 >= maxChars) {
    return '…' + sep + fileChars.slice(-Math.max(12, maxChars - 2)).join('');
  }
  const parent = parts.length >= 3 ? parts.at(-2) : '';
  const root = absolute ? sep + (parts[1] ?? '') : parts[0];
  const withParent = parent ? `${root}${sep}…${sep}${parent}${sep}${file}` : `${root}${sep}…${sep}${file}`;
  if (Array.from(withParent).length <= maxChars) return withParent;
  const withRoot = `${root}${sep}…${sep}${file}`;
  if (Array.from(withRoot).length <= maxChars) return withRoot;
  return (absolute ? `${sep}…${sep}` : `…${sep}`) + file;
}

/** Preserve trailing filenames on long path-like tool targets while leaving non-paths untouched. */
export function compactPath(value: string, maxChars = 44): string {
  if (Array.from(value).length <= maxChars) return value;
  if (!/\s/.test(value)) return middleTruncatePath(value, maxChars);
  const trailingPath = /^(.*\S)\s+((?:~\/|\/|[A-Za-z]:[\/\\]|\S+[\/\\])\S+)$/.exec(value);
  if (!trailingPath) return value;
  const prefix = trailingPath[1] + ' ';
  const budget = Math.max(18, maxChars - Array.from(prefix).length);
  return prefix + middleTruncatePath(trailingPath[2], budget);
}
