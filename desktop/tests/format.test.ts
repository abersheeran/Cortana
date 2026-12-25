import { execFileSync } from 'node:child_process';
import { mkdtempSync, realpathSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { claudeResumeCommand, codeAgentResumeCommand, formatDuration, formatJsonDisplay, formatTokens, highlightPattern, localClockTime, localTime, mcpPromptCommand, noteLink, originLabel, repeatInterval, shellQuote, tapeLabel } from '../src/renderer/format';

const sample = `owner's "q" ‘左’ ‚右‛ $env:PATH %TEMP% \` [1]; & 中文`;

describe('desktop formatting', () => {
  it('quotes MCP values as documented, including whitespace, quotes, backslash and empty strings', () => {
    expect(mcpPromptCommand('notes', 'standup', [
      ['team', '核心 组'], ['details', '一行 "引用"\\目录\n第二行'], ['empty', ''],
    ])).toBe(String.raw`/mcp prompt notes standup team="核心 组" details="一行 \"引用\"\\目录\n第二行" empty=""`);
    expect(mcpPromptCommand('notes', 'standup', [])).toBe('/mcp prompt notes standup');
  });

  it('labels each known tape without exposing a Telegram ID', () => {
    expect(['desktop', 'owner', 'cli', 'telegram:sample', 'cortana:task:12', 'cortana:dream', 'other'].map(tapeLabel))
      .toEqual(['桌面', '主对话', '终端', 'Telegram 会话', '任务 #12', '记忆整理', 'other']);
    expect(originLabel('telegram:sample')).toBe('Telegram');
  });

  it('treats punctuation as literal when highlighting record search terms', () => {
    expect('A[1] and A1 and C++'.match(highlightPattern('a[1] c++')!)).toEqual(['A[1]', 'C++']);
    expect(highlightPattern('   ')).toBeNull();
  });

  it('uses the fixed owner offset and honors day boundaries', () => {
    const date = Date.parse('2026-11-25T18:00:00Z');
    expect(localTime(date, '+08:00')).toEqual({ day: '2026年11月26日', time: '02:00' });
    expect(localTime(date, '-03:30')).toEqual({ day: '2026年11月25日', time: '14:30' });
    expect(localClockTime(date + 3500, '+08:00')).toBe('02:00:03');
  });

  it('formats progress durations, usage and readable JSON', () => {
    expect([undefined, 0, 420, 1800, 12_400, 72_600].map(formatDuration)).toEqual(['', '0ms', '420ms', '1.8s', '12.4s', '1m 12s']);
    expect(formatTokens({ input_tokens: 1240, output_tokens: 185 })).toBe('输入 1,240 · 输出 185');
    expect(formatJsonDisplay('{"query":"备份"}')).toBe('{\n  "query": "备份"\n}');
    expect(formatJsonDisplay('{"query":…')).toBe('{"query":…');
  });

  it('shows daily, whole-hour, and minute repeat intervals', () => {
    expect([1440, 60, 180, 2880, 90, 15].map(repeatInterval))
      .toEqual(['每天', '每 1 小时', '每 3 小时', '每 48 小时', '每 90 分钟', '每 15 分钟']);
  });

  it('resolves note links and rejects traversal or hidden paths', () => {
    expect(noteLink('主题/笔记.md', '../MEMORY.md#常用')).toEqual({ path: 'MEMORY.md', fragment: '常用' });
    expect(noteLink('主题/笔记.md', '#标题')).toEqual({ path: '主题/笔记.md', fragment: '标题' });
    expect(noteLink('MEMORY.md', '%2e%2e/config.toml')).toBeNull();
    expect(noteLink('MEMORY.md', '主题/.hidden.md')).toBeNull();
    expect(noteLink('MEMORY.md', 'file:///tmp/file.md')).toBeNull();
  });

  it('safely quotes the copied Claude resume command parameters', () => {
    expect(shellQuote("/tmp/owner's project")).toBe(process.platform === 'win32'
      ? "'/tmp/owner''s project'" : String.raw`'/tmp/owner'\''s project'`);
    expect(shellQuote(sample, false)).toBe(`'owner'\\''s "q" ‘左’ ‚右‛ $env:PATH %TEMP% \` [1]; & 中文'`);
    expect(shellQuote(sample, true)).toBe(`'owner''s "q" ‘‘左’’ ‚‚右‛‛ $env:PATH %TEMP% \` [1]; & 中文'`);
    expect(shellQuote('', false)).toBe("''");
    expect(shellQuote('', true)).toBe("''");
  });

  it('resumes Claude only after changing directories in the selected shell', () => {
    expect(claudeResumeCommand("/tmp/owner's [1]", "a'b’", false))
      .toBe("cd '/tmp/owner'\\''s [1]' && claude --resume 'a'\\''b’'");
    expect(codeAgentResumeCommand('future', '/repo', 'a')).toBe('');
    expect(codeAgentResumeCommand('claude_code', '/repo', 'a', false)).toBe(claudeResumeCommand('/repo', 'a', false));
    expect(codeAgentResumeCommand('codex', "/tmp/owner's", "a'b", false))
      .toBe("cd '/tmp/owner'\\''s' && codex resume 'a'\\''b'");
    expect(codeAgentResumeCommand('codex', "C:\\owner's [1]", "a'b’", true))
      .toBe("Set-Location -LiteralPath 'C:\\owner''s [1]'; if ($?) { codex resume 'a''b’’' }");
    const command = claudeResumeCommand("C:\\owner's [1]", "a'b’", true);
    expect(command).toBe("Set-Location -LiteralPath 'C:\\owner''s [1]'; if ($?) { claude --resume 'a''b’’' }");
    expect(command).not.toContain('&&');
  });
});

if (process.platform === 'win32') {
  const exe = join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'WindowsPowerShell', 'v1.0', 'powershell.exe');
  const powershell = (script: string) => execFileSync(exe, [
    '-NoLogo', '-NoProfile', '-NonInteractive', '-EncodedCommand',
    Buffer.from('[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false\n' + script, 'utf16le').toString('base64'),
  ], { encoding: 'utf8', windowsHide: true });

  it('round-trips literal text through Windows PowerShell 5.1', () => {
    expect(powershell(`[Console]::Write(${shellQuote(sample, true)})`)).toBe(sample);
  });

  it('parses and runs the resume command only in the requested directory on Windows PowerShell 5.1', () => {
    const dir = realpathSync.native(mkdtempSync(join(tmpdir(), "owner's [1] 中文 ")));
    try {
      const command = claudeResumeCommand(dir, sample, true);
      const output = powershell(`
        $tokens = $errors = $null
        [void][System.Management.Automation.Language.Parser]::ParseInput(${shellQuote(command, true)}, [ref]$tokens, [ref]$errors)
        if ($errors.Count -ne 0) { throw $errors[0].Message }
        function claude { $script:received = @($args) }
        ${command}
        @{ cwd = (Get-Location).ProviderPath; received = $script:received } | ConvertTo-Json -Compress
      `);
      expect(JSON.parse(output)).toEqual({ cwd: dir, received: ['--resume', sample] });
      const missing = claudeResumeCommand(join(dir, 'missing'), sample, true);
      expect(powershell(`
        $ErrorActionPreference = 'SilentlyContinue'
        $script:called = $false
        function claude { $script:called = $true }
        ${missing}
        [Console]::Write($script:called)
      `)).toBe('False');
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
}
