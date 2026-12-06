import { describe, expect, it } from 'vitest';
import { formatDuration, formatJsonDisplay, formatTokens, highlightPattern, localClockTime, localTime, mcpPromptCommand, noteLink, originLabel, repeatInterval, shellQuote, tapeLabel } from '../src/renderer/format';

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
    expect(shellQuote("/tmp/owner's project")).toBe(String.raw`'/tmp/owner'\''s project'`);
  });
});
