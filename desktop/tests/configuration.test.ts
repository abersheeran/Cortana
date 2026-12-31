// @vitest-environment jsdom

import { createElement } from 'react';
import { flushSync } from 'react-dom';
import { createRoot } from 'react-dom/client';
import { FieldGroups } from '../src/renderer/screens/setting-fields';
import { expect, it } from 'vitest';
import { agentGroups, agentSelection, categories, codeAgents, codeAgentSummary, fieldPath, firstIssue, groups, layerfsPathFields, matchingSettings, nameIssue, serverGroups,
  settingsChanges, tableAt, valueAt, withField } from '../src/renderer/configuration';
import type { ConfigTable } from '../src/shared/desktop';

it('keeps untouched secrets and nested parameters out of targeted edits', () => {
  const source = {
    model: { name: 'a', api_key: null, extra: { reasoning: { enabled: true } } },
    shell: { env: { 'A.B': null, KEEP: null }, judge_model: 'legacy' },
    topic: { judge_model: 'legacy' },
    mcp: { servers: { notes: { command: 'start', env: { SECRET: null } } } },
  };
  const section = groups.shell.find((item) => item.title === '自动审批模型')
    ?? { title: '自动审批模型', path: ['shell'], fields: [{ key: 'model', label: '模型名称', kind: 'text' as const }] };
  const path = fieldPath(section, section.fields.find((item) => item.key === 'model')!, source);
  expect(path).toEqual(['shell', 'judge_model']);
  const one = withField(source, path, 'next');
  const two = withField(one, ['shell', 'env', 'A.B'], undefined);
  const three = withField(two, ['model', 'extra', 'reasoning'], { enabled: false, extra: [1, 2] });
  expect(settingsChanges(source, three)).toEqual([
    { path: ['model', 'extra', 'reasoning'], value: { enabled: false, extra: [1, 2] } },
    { path: ['shell', 'env', 'A.B'], value: null },
    { path, value: 'next' },
  ]);
  expect(source.model.extra.reasoning.enabled).toBe(true);
  expect(settingsChanges(source, withField(source, ['model', 'api_key'], undefined)))
    .toEqual([{ path: ['model', 'api_key'], value: null }]);
  expect(settingsChanges(source, withField(source, ['mcp', 'servers', 'notes'], undefined)))
    .toEqual([{ path: ['mcp', 'servers', 'notes'], value: null }]);
});

it('marks protected keys, environment variables and headers without filling in a saved value', () => {
  const remote = { type: 'http', headers: { Authorization: null } };
  const data = { model: { api_key: null }, shell: { env: { TOKEN: null } }, mcp: { servers: { remote } } };
  const container = document.createElement('div');
  const root = createRoot(container);
  try {
    flushSync(() => root.render(createElement(FieldGroups, {
      data, original: data, defaultPrompt: '', change: () => {},
      groups: [...groups.model, ...groups.shell, ...serverGroups('remote', remote)],
    })));
    expect(container.querySelector<HTMLInputElement>('[data-field="model.api_key"] .icon + input[type="password"]')?.value).toBe('');
    for (const name of ['shell.env', 'mcp.servers.remote.headers']) {
      const pair = container.querySelector(`[data-field="${name}"] .protected-value`);
      expect(pair?.textContent).toBe('已设置');
      expect(pair?.querySelector('svg')).toBeTruthy();
    }
  } finally {
    root.unmount();
  }
});

it('keeps internal context routing terminology out of settings copy', () => {
  const internal = /话题|\btopic\b/i;
  for (const { title, keywords } of categories) expect([title, keywords].join(' ')).not.toMatch(internal);
  expect(categories.find(({ key }) => key === 'topic')).toMatchObject({
    title: '上下文与压缩', keywords: '上下文 摘要 预算 压缩 token',
  });
  const sections = [
    ...Object.values(groups).flat(), ...codeAgents.flatMap(agentGroups), layerfsPathFields,
    ...serverGroups('local', {}), ...serverGroups('remote', { type: 'http', auth: 'oauth' }),
  ];
  for (const { title, detail, fields } of sections) {
    expect([title, detail].join(' ')).not.toMatch(internal);
    for (const { label, help, hint } of fields) expect([label, help, hint].join(' ')).not.toMatch(internal);
  }
});

it('offers only the budget and compaction settings for topics, even with a legacy judge', () => {
  const source = { topic: { provider: 'typesafe', judge_model: 'jev-latest', api_key: null } };
  expect(groups.topic.some((group) => group.title === '话题判断')).toBe(false);
  expect(groups.topic[0].detail).toContain('始终复用主模型');
  expect(groups.topic.flatMap((group) => group.fields.map((field) => fieldPath(group, field, source).join('.'))))
    .toEqual(['topic.context_tokens', 'topic.compact.model', 'topic.compact.base_url',
      'topic.compact.api_key', 'topic.compact.timeout_secs', 'topic.compact.extra']);
  expect(matchingSettings('TypeSafe', source).some((hit) => hit.page === 'topic')).toBe(false);
});

it('can add explicitly empty tools and discard untouched implicit defaults', () => {
  expect(settingsChanges({}, { claude_code: {}, codex: {}, mcp: {}, shell: {} })).toEqual([
    { path: ['claude_code'], value: {} }, { path: ['codex'], value: {} },
    { path: ['mcp'], value: {} }, { path: ['shell'], value: {} },
  ]);
  expect(settingsChanges({}, { files: {}, topic: { compact: {} }, sleep: {} })).toEqual([]);
  const settings = withField({}, ['mcp', 'servers', 'constructor', 'headers', '__proto__'], 'untouched');
  expect(valueAt(settings, ['mcp', 'servers', 'constructor', 'headers', '__proto__'])).toBe('untouched');
  expect(valueAt({}, ['constructor'])).toBeUndefined();
  expect({}).not.toHaveProperty('untouched');
});

it('validates the configuration across pages, including unselected servers', () => {
  const valid = { model: { name: 'test' } };
  for (const [key, invalid] of [['timezone', '+14:01'], ['max_steps', 1], ['max_steps', '10x']] as const) {
    expect(firstIssue({ ...valid, [key]: invalid }, valid)?.page).toBe('assistant');
  }
  expect(firstIssue({ ...valid, max_steps: 0, timezone: '-14:00' }, valid)).toBeUndefined();
  expect(firstIssue({ ...valid, codex: {} }, valid)).toBeUndefined();
  expect(firstIssue({ ...valid, codex: { command: '  ' } }, valid)).toMatchObject({
    page: 'code_agent', agent: 'codex', path: ['codex', 'command'], issue: '启动命令 · 请填写启动命令，或清空以使用默认命令。',
  });
  expect(firstIssue({ ...valid, mcp: { servers: { local: { command: '' } } } }, valid)).toMatchObject({
    page: 'mcp', server: 'local', path: ['mcp', 'servers', 'local', 'command'], issue: '请填写启动命令。',
  });
  expect(firstIssue({ ...valid, mcp: { servers: { local: { command: '  ' } } } }, valid)).toMatchObject({
    page: 'mcp', server: 'local', path: ['mcp', 'servers', 'local', 'command'], issue: '请填写启动命令。',
  });
  expect(firstIssue({ model: { name: 'test', extra: { tools: [] } } }, valid)?.page).toBe('model');
  const draft = { ...valid, mcp: { servers: { notes: { type: 'http' } } } };
  expect(firstIssue(draft, valid)).toMatchObject({ page: 'mcp', server: 'notes', path: ['mcp', 'servers', 'notes', 'url'] });
  expect(firstIssue(withField(draft, ['mcp','servers','notes','enabled'], false), valid)).toBeUndefined();
  for (const name of ['invalid__name', 'x_', 'a'.repeat(33), 'a.b', 'a b', 'notes']) {
    expect(nameIssue(name, draft.mcp.servers)).toBeTruthy();
  }
  expect(nameIssue('ab_2-r', {})).toBeUndefined();
});

it('covers both transports and locates Chinese labels, literal keys, server names and topics', () => {
  const items = (server: ConfigTable) => serverGroups('test', server).flatMap((g) => g.fields.map((field) => field.key));
  const stdio = items({}), http = items({ type: 'streamable-http', auth: 'oauth' });
  expect(stdio).toContain('args');
  expect(stdio).not.toContain('url');
  expect(http).toContain('redirect_uri');
  expect(http).not.toContain('env');
  expect(new Set([...stdio, ...http])).toEqual(new Set([
    'enabled','type','command','args','env','cwd','url','headers','auth','client_id','redirect_uri',
    'description','include','exclude','max_tools','approval','trust_read_only','allow','ask','sites','resources',
    'prompts','mount','always_load','startup_timeout_seconds','call_timeout_seconds','idle_minutes',
  ]));
  const data = { mcp: { servers: { work: { type: 'http', auth: 'oauth' } } } };
  expect(tableAt(data, ['mcp', 'servers'])).toEqual(data.mcp.servers);
  expect(matchingSettings('压缩超时', data)[0].field).toBe('topic.compact.timeout_secs');
  expect(matchingSettings('echo_reasoning', data)[0].field).toBe('model.echo_reasoning');
  expect(matchingSettings('work', data)[0].server).toBe('work');
  expect(matchingSettings('redirect_uri', data)[0].server).toBe('work');
});

it('finds Codex and its fields before enabling it and edits only the selected path', () => {
  expect(matchingSettings('Codex', {})).toContainEqual({ page: 'code_agent', agent: 'codex', title: 'Codex' });
  for (const field of ['codex.command', 'codex.args', 'codex.approval']) {
    expect(matchingSettings(field, {})[0]).toMatchObject({ page: 'code_agent', agent: 'codex', field });
  }
  const original = {
    model: { name: 'offline', api_key: null },
    claude_code: { approval: 'ask' },
    codex: { command: '/opt/homebrew/bin/codex', args: null, approval: 'auto' },
  };
  for (const { path, value } of [
    { path: ['codex', 'command'], value: 'local-codex' },
    { path: ['codex', 'approval'], value: 'ask' },
    { path: ['model', 'name'], value: 'next' },
    { path: ['codex'], value: null },
  ]) {
    expect(settingsChanges(original, withField(original, path, value ?? undefined))).toEqual([{ path, value }]);
  }
});

it.each([{ args: null }, { args: [] }])('echoes Codex and restores explicit auto and args=$args without edits', ({ args }) => {
  const original = { codex: { command: '/opt/homebrew/bin/codex', args, approval: 'auto' }, claude_code: { approval: 'ask' } };
  let data: ConfigTable = original;
  const container = document.createElement('div');
  const root = createRoot(container);
  const render = () => flushSync(() => root.render(createElement(FieldGroups, {
    groups: agentGroups(codeAgents[1]), original, data, defaultPrompt: '',
    change: (path, value) => { data = withField(data, path, value); },
  })));
  try {
    render();
    expect(container.querySelector<HTMLInputElement>('[aria-label="启动命令"]')!.value).toBe(original.codex.command);
    const approval = container.querySelector<HTMLSelectElement>('select[aria-label="审批方式"]')!;
    expect(Array.from(approval.options, (option) => [option.value, option.text]))
      .toEqual([['', '自动（由 Cortana 审批）'], ['ask', '每次询问我']]);
    expect(approval.value).toBe('');
    for (const mode of ['ask', '']) {
      approval.value = mode;
      approval.dispatchEvent(new Event('change', { bubbles: true }));
      render();
      expect(approval.value).toBe(mode);
      expect(settingsChanges(original, data)).toEqual(mode ? [{ path: ['codex', 'approval'], value: 'ask' }] : []);
    }

    const list = container.querySelector<HTMLElement>('[data-field="codex.args"]')!;
    if (args === null) {
      expect(list.textContent).toContain('参数可能包含凭据，已隐藏整组内容。');
      expect(list.querySelector('textarea')).toBeNull();
    }
    const add = list.querySelector('button')!;
    expect(add.textContent).toBe(args === null ? '替换参数' : '添加命令行参数');
    add.click();
    render();
    expect(settingsChanges(original, data)).toEqual([{ path: ['codex', 'args'], value: [''] }]);
    const undo = args === null ? '撤销 · 命令行参数' : '移除命令行参数 1';
    list.querySelector<HTMLButtonElement>(`[aria-label="${undo}"]`)!.click();
    render();
    expect(data).toEqual(original);
    expect(settingsChanges(original, data)).toEqual([]);
    expect(container.querySelector('[data-changed]')).toBeNull();
  } finally {
    root.unmount();
  }
});

it('lets Windows owners select or reset PowerShell without changing approvals', () => {
  const original = { shell: { approval: 'ask', allow: ['git status'] } };
  let data: ConfigTable = original;
  const container = document.createElement('div');
  const root = createRoot(container);
  try {
    flushSync(() => root.render(createElement(FieldGroups, {
      groups: groups.shell, original, data, defaultPrompt: '',
      change: (path, value) => { data = withField(data, path, value); },
    })));
    const select = container.querySelector<HTMLSelectElement>('select[aria-label="PowerShell 版本"]');
    if (process.platform !== 'win32') {
      expect(select).toBeNull();
      return;
    }
    expect(Array.from(select!.options, option => option.value)).toEqual(['', '7', '5.1']);
    expect(select!.value).toBe('');
    for (const version of ['7', '5.1', '']) {
      const before = data;
      select!.value = version;
      select!.dispatchEvent(new Event('change', { bubbles: true }));
      expect(settingsChanges(before, data)).toEqual([{ path: ['shell', 'powershell'], value: version || null }]);
    }
    expect(data).toEqual(original);
  } finally {
    root.unmount();
  }
});

it('offers only automatic and manual Claude Code approval and preserves the enabled section', () => {
  expect(matchingSettings('审批', {})).toContainEqual({ page: 'code_agent', agent: 'claude_code', title: '审批方式', section: 'Claude Code', field: 'claude_code.approval' });
  const container = document.createElement('div');
  const root = createRoot(container);
  const original = { claude_code: {} };
  let data: ConfigTable = original;
  const render = () => flushSync(() => root.render(createElement(FieldGroups, {
    groups: agentGroups(codeAgents[0]), original, data, defaultPrompt: '',
    change: (path, value) => { data = withField(data, path, value); },
  })));
  try {
    render();
    const select = container.querySelector<HTMLSelectElement>('select[aria-label="审批方式"]')!;
    expect(Array.from(select.options, (option) => [option.value, option.text]))
      .toEqual([['', '自动（由 Cortana 审批）'], ['ask', '每次询问我']]);
    expect(select.value).toBe('');
    select.value = 'ask';
    select.dispatchEvent(new Event('change', { bubbles: true }));
    render();
    expect(select.value).toBe('ask');
    const path = ['claude_code', 'approval'];
    expect(settingsChanges(original, data)).toEqual([{ path, value: 'ask' }]);
    const manual = data;
    select.value = '';
    select.dispatchEvent(new Event('change', { bubbles: true }));
    expect(settingsChanges(manual, data)).toEqual([{ path, value: null }]);
    expect(data).toEqual(original);
  } finally {
    root.unmount();
  }
});

it('routes Code Agent searches to the preference and to disabled agents', () => {
  for (const term of ['Code Agent', '默认', 'code_agent.default']) {
    expect(matchingSettings(term, {})[0].page).toBe('code_agent');
  }
  expect(matchingSettings('默认', {})[0].field).toBe('code_agent.default');
  for (const agent of codeAgents) {
    for (const query of [agent.id, agent.label]) {
      expect(matchingSettings(query, {})[0]).toMatchObject({ page: 'code_agent', agent: agent.id, title: agent.label });
    }
    for (const key of ['command', 'args', 'approval']) {
      const field = agent.id + '.' + key;
      expect(matchingSettings(field, {})[0]).toMatchObject({ page: 'code_agent', agent: agent.id, field });
    }
  }
  expect(firstIssue({ model: { name: 'm' }, code_agent: { default: 'other' } }, {}))
    .toMatchObject({ page: 'code_agent', path: ['code_agent', 'default'] });
});

it('keeps the DeepSeek Harness agent independent of the main model provider', () => {
  const saved = { model: { name: 'test' }, claude_code: {} };
  const dsh = { command: 'dsh', approval: 'ask', args: ['--patch', 'acp.yml'] };
  const enabled = { ...saved, dsh, code_agent: { default: 'dsh' } };
  expect(firstIssue(enabled, saved)).toBeUndefined();
  expect(agentSelection(enabled).effective?.label).toBe('DeepSeek Harness');
  expect(agentSelection(withField(enabled, ['dsh'], undefined)).effective?.id).toBe('claude_code');
  expect(settingsChanges(enabled, withField(enabled, ['dsh', 'approval'], undefined)))
    .toEqual([{ path: ['dsh', 'approval'], value: null }]);
  expect(firstIssue({ ...enabled, dsh: { command: '  ' } }, saved)).toMatchObject({ agent: 'dsh' });
});

it('keeps the selected preference when the draft falls back and on restore', () => {
  const enabled = { claude_code: { args: [], approval: 'auto' }, codex: { args: null } };
  const preferred = { ...enabled, code_agent: { default: 'codex' } };
  expect(agentSelection({}).effective).toBeUndefined();
  expect(agentSelection(enabled).effective?.id).toBe('claude_code');
  expect(agentSelection(preferred).effective?.id).toBe('codex');
  const removed = withField(preferred, ['codex'], undefined);
  expect(agentSelection(removed).detail).toContain('Codex 未启用，自动回退到 Claude Code');
  expect(settingsChanges(preferred, removed)).toEqual([{ path: ['codex'], value: null }]);
  expect(settingsChanges(preferred, withField(removed, ['codex'], preferred.codex))).toEqual([]);
  for (const id of ['claude_code', 'codex', 'dsh']) {
    const path = ['code_agent', 'default'];
    const draft = withField(enabled, path, id);
    expect(settingsChanges(enabled, draft)).toEqual([{ path, value: id }]);
    expect(settingsChanges(draft, withField(draft, path, undefined))).toEqual([{ path, value: null }]);
  }
});

it('summarizes the active backend independently of the saved preference or legacy flags', () => {
  const flags = { bypass: false, claude_code: false, codex: false, files: null, shell: null, mcp: false, sleep_idle_minutes: 0 };
  expect(codeAgentSummary(flags)).toBe('未启用');
  expect(codeAgentSummary({ ...flags, codex: true })).toBe('Codex（默认）');
  const agents = codeAgents.map(({ id, label }) => ({ id, label, enabled: true, approval: null }));
  expect(codeAgentSummary({ ...flags, code_agent: { agents, configured_default: 'codex', default: 'codex' } }))
    .toBe('Codex（默认）、Claude Code、DeepSeek Harness');
  agents[1].enabled = false;
  agents[2].enabled = false;
  expect(codeAgentSummary({ ...flags, code_agent: { agents, configured_default: 'codex', default: 'claude_code' } }))
    .toBe('Claude Code（默认）');
});

it('finds global bypass in settings search and toggles it bidirectionally without altering module policies', () => {
  expect(matchingSettings('bypass', {})).toContainEqual({
    page: 'general', title: '全局 Bypass', field: 'bypass', section: '通用',
  });
  expect(matchingSettings('免审批', {})).toContainEqual({
    page: 'general', title: '全局 Bypass', field: 'bypass', section: '通用',
  });
  const legacy: ConfigTable = {
    model: { name: 'test' },
    files: { approval: 'ask', ask: ['~/secret.txt'] },
    shell: { approval: 'ask', ask: ['git push *'] },
    claude_code: { approval: 'ask' },
    codex: { approval: 'ask' },
    mcp: { servers: { notes: { command: 'node', approval: 'ask' } } },
  };
  const enabled = withField(legacy, ['bypass'], true);
  expect(settingsChanges(legacy, enabled)).toEqual([{ path: ['bypass'], value: true }]);
  expect(enabled.files).toEqual(legacy.files);
  expect(enabled.shell).toEqual(legacy.shell);
  expect(enabled.claude_code).toEqual(legacy.claude_code);
  expect(enabled.codex).toEqual(legacy.codex);
  expect(enabled.mcp).toEqual(legacy.mcp);

  const disabled = withField(enabled, ['bypass'], false);
  expect(settingsChanges(enabled, disabled)).toEqual([{ path: ['bypass'], value: false }]);
  expect(disabled.files).toEqual(legacy.files);
  expect(disabled.shell).toEqual(legacy.shell);
  expect(settingsChanges(legacy, withField(enabled, ['bypass'], undefined))).toEqual([]);
});

it('finds LayerFS under Code Agent, validates optional paths, and toggles cleanly without touching agents', () => {
  expect(matchingSettings('LayerFS', {})).toContainEqual({
    page: 'code_agent', title: 'LayerFS 工作区', field: 'code_agent.layerfs.enabled', section: 'Code Agent',
  });
  for (const field of ['code_agent.layerfs.command', 'code_agent.layerfs.root', 'code_agent.layerfs.mount_root']) {
    expect(matchingSettings(field, {})[0]).toMatchObject({ page: 'code_agent', field, section: 'LayerFS' });
  }
  const base: ConfigTable = {
    model: { name: 'test' },
    claude_code: { approval: 'ask' },
    codex: { approval: 'auto' },
  };
  const enabled = withField(base, ['code_agent', 'layerfs', 'enabled'], true);
  expect(settingsChanges(base, enabled)).toEqual([{ path: ['code_agent', 'layerfs', 'enabled'], value: true }]);
  expect(enabled.claude_code).toEqual(base.claude_code);
  expect(enabled.codex).toEqual(base.codex);
  expect(settingsChanges(base, withField(enabled, ['code_agent', 'layerfs', 'enabled'], undefined))).toEqual([]);

  const disabled = withField(enabled, ['code_agent', 'layerfs', 'enabled'], false);
  expect(settingsChanges(enabled, disabled)).toEqual([{ path: ['code_agent', 'layerfs', 'enabled'], value: false }]);

  expect(firstIssue({ ...base, code_agent: { layerfs: { enabled: true, command: '   ' } } }, base))
    .toMatchObject({ page: 'code_agent', path: ['code_agent', 'layerfs', 'command'] });
  expect(firstIssue({ ...base, code_agent: { layerfs: { enabled: true, mount_root: '   ' } } }, base))
    .toMatchObject({ page: 'code_agent', path: ['code_agent', 'layerfs', 'mount_root'] });
  expect(firstIssue({ ...base, code_agent: { layerfs: { enabled: true, command: '/tmp/layerfs', mount_root: '/tmp/mounts' } } }, base))
    .toBeUndefined();
});
