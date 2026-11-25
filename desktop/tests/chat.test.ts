// @vitest-environment jsdom

import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { expect, it, vi } from 'vitest';
import { conversationReducer, initialConversation, type Conversation } from '../src/renderer/conversation';
import { ChatScreen } from '../src/renderer/screens/chat';

const prompt = {
  prompt_id: 'p-1', html: '<b>Shell 命令请求</b>',
  buttons: [[{ label: '允许', data: 'allow' }]], hint: '输入文字答复',
};
const open = conversationReducer(initialConversation, { type: 'prompts', prompts: [prompt], at: 1700000000000 });

function render(chat: Conversation) {
  const html = renderToStaticMarkup(createElement(ChatScreen, {
    chat, timezone: '+00:00', historyLoaded: true, historyError: '', loadOlder: vi.fn(), loadHistory: vi.fn(),
    send: vi.fn(), answer: vi.fn(), answering: [], target: null, clearTarget: vi.fn(),
  }));
  return new DOMParser().parseFromString(html, 'text/html');
}

it('renders a restored prompt with one answer form in the tray and a marker in the conversation', () => {
  const document = render(open);
  expect(document.querySelector('.inline-prompt')?.textContent).toBe('等待确认 · 见下方');
  expect(document.querySelectorAll('.prompt-card')).toHaveLength(1);
  expect(document.querySelectorAll('.prompt-answer')).toHaveLength(1);
  const tray = document.querySelector('.prompt-tray');
  expect(tray?.querySelector('.prompt-html')?.textContent).toBe('Shell 命令请求');
  expect(tray?.querySelector('.prompt-options button')?.textContent).toBe('允许');
  expect(tray?.querySelector('.prompt-answer input')?.getAttribute('aria-label')).toBe(prompt.hint);
});

it.each([
  { html: '<b>已允许</b>', status: '已处理', body: '已允许' },
  { html: null, status: '请求已结束', body: 'Shell 命令请求' },
])('shows the closed prompt inline with status $status', ({ html, status, body }) => {
  const chat = conversationReducer(open, {
    type: 'event', event: { event: 'prompt_closed', prompt_id: prompt.prompt_id, html }, sequence: 1, at: 1700000000001,
  });
  const document = render(chat);
  expect(document.querySelector('.prompt-tray')).toBeNull();
  expect(document.querySelector('.inline-prompt .prompt-caption')?.textContent).toBe(status);
  expect(document.querySelector('.inline-prompt .prompt-html')?.textContent).toBe(body);
  expect(document.querySelector('.prompt-answer')).toBeNull();
});
