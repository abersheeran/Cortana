// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import { renderMarkdown, sanitizePrompt } from '../src/renderer/sanitize';

describe('Telegram prompt sanitization', () => {
  it('preserves the documented tags, line breaks, links and spoilers', () => {
    const html = '<b>b</b>\n<strong>s</strong><i>i</i><em>e</em><u>u</u><ins>i</ins><s>s</s><strike>s</strike><del>d</del><pre><code>1</code></pre><a href="https://example.invalid/">链接</a><blockquote>引用</blockquote><tg-spoiler>内容</tg-spoiler><span class="tg-spoiler">内容</span>';
    expect(sanitizePrompt(html)).toBe(html);
  });

  it('removes unlisted tags, attributes, styles and unsafe links', () => {
    const html = '<b id="x" data-x="1" aria-label="x" onclick="go()">确认</b><span class="x">内容</span>' +
      '<a href="javascript:go()">恶意</a><a href="file:///outside">文件</a><a href="/local">相对</a>' +
      '<img src="/image" onerror="go()"><script>go()</script><div>保留文字</div>';
    expect(sanitizePrompt(html)).toBe('<b>确认</b>内容<a>恶意</a><a>文件</a><a>相对</a>保留文字');
    expect(sanitizePrompt('<a href="mailto:owner@example.invalid" target="_blank">联系</a>'))
      .toBe('<a href="mailto:owner@example.invalid">联系</a>');
  });

  it('keeps note links in the memory viewer and adds a copy control to code', () => {
    const text = '[笔记](./foo.md) [不安全](javascript:go())\n\n```sh\necho x\n```';
    const note = renderMarkdown(text, true);
    expect(note).toContain('href="./foo.md"');
    expect(note).toContain('data-copy-code');
    expect(note).toContain('<span class="code-language">sh</span>');
    expect(note).not.toContain('href="javascript:');
    expect(renderMarkdown(text, false)).not.toContain('href="./foo.md"');
  });

  it('highlights only rendered text, leaving link targets and copy labels intact', () => {
    const note = renderMarkdown('[needle](./needle.md) and **Needle**', true, 'needle');
    expect(note).toContain('href="./needle.md"><mark>needle</mark>');
    expect(note).toContain('<strong><mark>Needle</mark></strong>');
  });
});
