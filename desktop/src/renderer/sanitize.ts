import DOMPurify from 'dompurify';
import { marked } from 'marked';
import { externalUrl } from '../shared/desktop.js';

const telegramTags = [
  'b', 'strong', 'i', 'em', 'u', 'ins', 's', 'strike', 'del', 'code', 'pre',
  'a', 'blockquote', 'tg-spoiler', 'span',
];

function clean(html: string, tags: string[], attributes: string[]) {
  return DOMPurify.sanitize(html, {
    ALLOWED_TAGS: tags, ALLOWED_ATTR: attributes,
    ALLOW_ARIA_ATTR: false, ALLOW_DATA_ATTR: false, RETURN_DOM_FRAGMENT: true,
  });
}

function serialize(fragment: DocumentFragment) {
  const wrapper = document.createElement('div');
  wrapper.append(fragment);
  return wrapper.innerHTML;
}

export function sanitizePrompt(html: string) {
  const fragment = clean(html, telegramTags, ['href', 'class']);
  for (const element of fragment.querySelectorAll('*')) {
    if (element.tagName === 'SPAN' && element.className !== 'tg-spoiler') {
      element.replaceWith(...element.childNodes);
      continue;
    }
    if (element.tagName !== 'SPAN') element.removeAttribute('class');
    if (element.hasAttribute('href')) {
      const href = element.tagName === 'A' ? externalUrl(element.getAttribute('href') ?? '') : null;
      if (href) element.setAttribute('href', href);
      else element.removeAttribute('href');
    }
  }
  return serialize(fragment);
}

export function renderMarkdown(text: string, relativeLinks: boolean) {
  const fragment = clean(marked.parse(text, { async: false, breaks: true }), [
    'p', 'br', 'a', 'b', 'strong', 'em', 'i', 'del', 's', 'ul', 'ol', 'li', 'code', 'pre',
    'blockquote', 'hr', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'table', 'thead', 'tbody', 'tr', 'th', 'td',
  ], ['href', 'title', 'start']);
  for (const link of fragment.querySelectorAll('a[href]')) {
    const href = link.getAttribute('href') ?? '';
    const target = externalUrl(href);
    if (target) link.setAttribute('href', target);
    else if (!relativeLinks || !href || /^[\w+.-]+:|^\/\/|^\\/.test(href)) link.removeAttribute('href');
  }
  const slugs = new Map<string, number>();
  for (const heading of fragment.querySelectorAll<HTMLElement>('h1,h2,h3,h4,h5,h6')) {
    const slug = (heading.textContent ?? '').toLowerCase().trim().replace(/\s+/g, '-').replace(/[^\p{L}\p{N}_-]/gu, '');
    const count = slugs.get(slug) ?? 0;
    slugs.set(slug, count + 1);
    heading.dataset.heading = count ? slug + '-' + count : slug;
  }
  for (const code of fragment.querySelectorAll('pre > code')) {
    const pre = code.parentElement!;
    const shell = document.createElement('div');
    shell.className = 'code-block';
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'code-copy';
    button.dataset.copyCode = '';
    button.textContent = '复制代码';
    pre.replaceWith(shell);
    shell.append(button, pre);
  }
  return serialize(fragment);
}
