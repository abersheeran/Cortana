import { execFile } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { appendFileSync, mkdirSync, renameSync, statSync } from 'node:fs';
import { basename, dirname } from 'node:path';
import { promisify } from 'node:util';
import type { LogTail } from '../shared/desktop.js';

const exec = promisify(execFile);

export async function backendEnvironment(readLoginShell: boolean): Promise<NodeJS.ProcessEnv> {
  const env: NodeJS.ProcessEnv = { ...process.env };
  if (readLoginShell) {
    const marker = `cortana-${randomBytes(16).toString('hex')}`;
    const command = `/usr/bin/printf '\\000%s\\000' '${marker}'; /usr/bin/env -0; /usr/bin/printf '\\000%s\\000' '${marker}'`;
    try {
      const { stdout } = await exec(env.SHELL || '/bin/zsh', ['-ilc', command], {
        timeout: 5000, killSignal: 'SIGKILL', maxBuffer: 4 * 1024 * 1024,
      });
      const delimiter = `\0${marker}\0`;
      const [, captured, end] = stdout.split(delimiter);
      if (captured !== undefined && end !== undefined) {
        for (const entry of captured.split('\0')) {
          const split = entry.indexOf('=');
          if (split > 0) env[entry.slice(0, split)] = entry.slice(split + 1);
        }
      }
    } catch {
      // The process environment is sufficient when the login shell is unavailable.
    }
  }
  for (const key of Object.keys(env)) {
    if (/^(?:ELECTRON_|CHROME_|CORTANA_DESKTOP_)/.test(key) || key === 'NODE_OPTIONS') delete env[key];
  }
  return env;
}

export function redactDiagnostic(text: string): string {
  return text
    .replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, '')
    .replace(/\b(Bearer|Basic)\s+[^\s"']+/gi, '$1 [已隐藏]')
    .replace(/\b(\d{5,}:)[A-Za-z0-9_-]{20,}\b/g, '[已隐藏]')
    .replace(/\b(telegram:)-?\d+/gi, '$1[已隐藏]')
    .replace(/\b(sk-[A-Za-z0-9_-]{8,})\b/g, '[已隐藏]')
    .replace(/((?:api[_-]?key|(?:access[_-]?|refresh[_-]?|bot[_-]?)token|client[_-]?secret|password|user[_-]?id|chat[_-]?id|[?&]code)["']?\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\s,;&]+)/gi, '$1[已隐藏]');
}

export class DiagnosticLog {
  #lines: string[] = [];
  #bytes = 0;

  constructor(readonly path: string) {
    try { this.#bytes = statSync(path).size; } catch { /* first launch */ }
  }

  add(message: string) {
    if (!message.trim()) return;
    const line = redactDiagnostic(message).slice(0, 4000);
    this.#lines.push(line);
    if (this.#lines.length > 150) this.#lines.shift();
    try {
      mkdirSync(dirname(this.path), { recursive: true, mode: 0o700 });
      if (this.#bytes >= 512 * 1024) {
        renameSync(this.path, this.path + '.1');
        this.#bytes = 0;
      }
      const output = `${new Date().toISOString()} ${line}\n`;
      appendFileSync(this.path, output, { mode: 0o600 });
      this.#bytes += Buffer.byteLength(output);
    } catch {
      // Settings can still show the in-memory tail.
    }
  }

  tail(): LogTail {
    return { path: this.path, lines: this.#lines.slice() };
  }
}

export async function telegramPids(): Promise<number[]> {
  const columns = (field: 'comm' | 'args') =>
    exec('/bin/ps', ['-axww', '-o', 'pid=', '-o', field + '='], { timeout: 2000, maxBuffer: 8 * 1024 * 1024 });
  const rows = (text: string) => text.split('\n').flatMap((line) => {
    const match = /^\s*(\d+)\s+(\S.*)$/.exec(line);
    return match ? [[Number(match[1]), match[2]] as const] : [];
  });
  const [{ stdout: commands }, { stdout: argumentsList }] = await Promise.all([columns('comm'), columns('args')]);
  const args = new Map(rows(argumentsList));
  return rows(commands).flatMap(([pid, binary]) => {
    if (basename(binary) !== 'cortana') return [];
    const argv = args.get(pid);
    if (!argv) return [];
    // ps joins argv with spaces. The Telegram subcommand takes no arguments.
    const prefix = [binary, 'cortana', './cortana'].find((name) => argv.startsWith(name + ' '));
    const rest = prefix ? argv.slice(prefix.length).trim() : argv.match(/^.*?\/cortana\s+(.*)$/)?.[1];
    return rest === 'telegram' || /^--config\s+.+\s+telegram$/.test(rest ?? '') ? [pid] : [];
  });
}
