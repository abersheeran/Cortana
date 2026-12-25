// @vitest-environment jsdom

import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { renderToStaticMarkup } from 'react-dom/server';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { readStatus } from '../src/shared/protocol';
import { initialConversation } from '../src/renderer/conversation';
import { Sidebar } from '../src/renderer/navigation';
import { SettingsScreen } from '../src/renderer/screens/configuration-editor';
import { ClaudeScreen } from '../src/renderer/screens/work';

const bridge = vi.hoisted(() => ({
  request: vi.fn(), copy: vi.fn(), reveal: vi.fn(), configuration: vi.fn(),
}));
vi.mock('../src/renderer/api', () => ({ api: bridge }));

const agents = [
  { id: 'claude_code', label: 'Claude Code', enabled: true, approval: 'auto' },
  { id: 'codex', label: 'Codex', enabled: true, approval: 'ask' },
];
const code_agent = { agents, configured_default: 'codex', default: 'codex' };
const status = readStatus({ protocol: 4, features: { code_agent } });
let root: Root;
let panel: HTMLElement;
let actions: HTMLElement;

beforeEach(() => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  panel = document.createElement('div');
  actions = document.createElement('header');
  document.body.append(actions, panel);
  root = createRoot(panel);
});

afterEach(() => {
  act(() => root.unmount());
  actions.remove();
  panel.remove();
  vi.unstubAllGlobals();
  vi.clearAllMocks();
});

function button(label: string, element: HTMLElement = panel) {
  const found = [...element.querySelectorAll('button')].find((b) =>
    (b.getAttribute('aria-label') ?? b.textContent.trim()) === label);
  if (!found) throw new Error('Missing button ' + label);
  return found;
}

it.each([
  [{ codex: true }, true], [{ claude_code: true }, true], [{ code_agent }, true], [{}, false],
])('shows the sidebar entry when supported by %j', (features, enabled) => {
  const markup = renderToStaticMarkup(createElement(Sidebar, {
    view: 'chat', pending: 0, runningTasks: 0, channelAlerts: 0, navigate: vi.fn(),
    chat: initialConversation, controls: null, timezone: '+00:00', onJump: vi.fn(),
    features: readStatus({ protocol: 4, features }).features,
  }));
  expect(markup.includes('aria-label="Code Agent"')).toBe(enabled);
});

it('filters a shared ID, resumes and reveals the selected agent, and links settings', async () => {
  const sessions = agents.map((agent) => ({
    id: 'same', agent: agent.id, agent_label: agent.label, cwd: '/repo/' + agent.id, title: 'Test',
    turns: 1, last_used: 100, last_request: null, last_reply: null, context_tokens: null, running: false,
  }));
  bridge.request.mockResolvedValue({ enabled: true, agents, sessions, default_agent: 'codex' });
  bridge.reveal.mockResolvedValue(undefined);
  const configure = vi.fn();
  await act(async () => root.render(createElement(ClaudeScreen, { notify: vi.fn(), actions, configure })));
  expect(bridge.request).toHaveBeenCalledWith('code_sessions');
  expect(panel.querySelectorAll('.session-card')).toHaveLength(2);
  act(() => button('Codex').click());
  expect(panel.querySelectorAll('.session-card')).toHaveLength(1);
  expect(panel.querySelector('.session-card')?.textContent).toContain('Codex');
  await act(async () => button('复制继续命令').click());
  expect(bridge.copy).toHaveBeenCalledWith(expect.stringContaining('codex resume'));
  act(() => panel.querySelector<HTMLButtonElement>('.session-card .actions button:last-child')!.click());
  expect(bridge.reveal).toHaveBeenCalledWith({ kind: 'session', id: 'same', agent: 'codex' });
  act(() => button('全部').click());
  const search = panel.querySelector('input')!;
  act(() => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(search, 'CLAUDE_CODE');
    search.dispatchEvent(new Event('input', { bubbles: true }));
  });
  expect(panel.querySelectorAll('.session-card')).toHaveLength(1);
  await act(async () => button('复制继续命令').click());
  expect(bridge.copy).toHaveBeenLastCalledWith(expect.stringContaining('claude --resume'));
  act(() => button('配置 Code Agent', actions).click());
  expect(configure).toHaveBeenCalledOnce();
});

it('keeps the preferred agent during a pending removal and restores redacted settings without an edit', async () => {
  // jsdom does not implement the native modal lifecycle.
  HTMLDialogElement.prototype.showModal ??= function () { this.open = true; };
  const settings = { model: { name: 'offline' }, code_agent: { default: 'codex' },
    claude_code: { args: [], approval: 'auto' }, codex: { args: null, approval: 'ask' } };
  bridge.configuration.mockResolvedValue({ ok: true, snapshot: { settings, revision: 'v1', default_prompt: '' } });
  bridge.request.mockResolvedValue(status);
  await act(async () => root.render(createElement(SettingsScreen, {
    backend: { phase: 'ready', status, configPath: '', generation: 1, pid: null, error: null,
      channels: null, proxyConfigured: false, retryAt: null, stoppingChannels: false },
    prefs: { theme: 'system', sidebarCollapsed: false, sidebarWidth: 220, activityRailWidth: 300,
      notifications: false, globalShortcut: false, openAtLogin: false, confirmQuit: false },
    guard: { current: null }, entry: { page: 'general' }, saved: vi.fn(), restart: vi.fn(), restarting: false,
    needsRestart: false, actions, notify: vi.fn(), save: vi.fn(), openChannels: vi.fn(), now: 0, loginItemAvailable: false,
  })));
  expect(panel.querySelector('.backend-details')?.textContent).toContain('Codex（默认）、Claude Code');
  const overview = () => button('Code Agent', panel.querySelector<HTMLElement>('.config-nav')!).click();
  act(overview);
  expect(button('配置 Codex').textContent).toContain('默认');
  act(() => button('配置 Codex').click());
  expect(panel.textContent).toContain('已隐藏整组内容');
  act(() => button('停用并移除配置').click());
  expect(panel.querySelector('dialog')?.textContent).toContain('自动回退到 Claude Code');
  act(() => button('停用并移除').click());
  expect(panel.textContent).toContain('待停用 Codex');
  act(overview);
  expect(button('配置 Claude Code').textContent).toContain('默认');
  expect(button('配置 Codex').textContent).toContain('待停用');
  expect(panel.querySelector<HTMLSelectElement>('[data-field="code_agent.default"] select')?.value).toBe('codex');
  expect(panel.querySelector('[aria-label="Code Agent"] [aria-label="未保存"]')).toBeTruthy();
  act(() => button('配置 Codex').click());
  act(() => button('恢复配置').click());
  expect(actions.textContent).not.toContain('保存更改');
  expect(panel.textContent).toContain('已隐藏整组内容');
});
