#!/usr/bin/env node
import { spawn } from 'node:child_process';
import { appendFileSync, readFileSync, writeFileSync } from 'node:fs';
import { isAbsolute, join } from 'node:path';
import { createInterface } from 'node:readline';

const [flag, config, command] = process.argv.slice(2);
const data = process.env.CORTANA_FAKE_DATA;
if (flag !== '--config' || !['desktop', 'desktop-config'].includes(command) || !config || !isAbsolute(config) || !data || !isAbsolute(data)) {
  process.stderr.write('Fake backend requires an isolated config and data directory.\n');
  process.exit(2);
}
const write = (value) => process.stdout.write(JSON.stringify(value) + '\n');
const event = (event, fields) => write({ event, ...fields });
if (command === 'desktop-config') {
  const request = JSON.parse(readFileSync(0, 'utf8'));
  if (request.action === 'read') write({ ok: true, snapshot: {
    revision: 'sha256:fixture-1', issue: null, default_prompt: 'You are Cortana.',
    settings: { model: { name: 'cortana-test-model', api_key: null }, shell: {}, claude_code: {}, codex: { approval: 'ask' }, code_agent: { default: 'codex' }, mcp: {} },
  } });
  else write({ ok: false, code: 'invalid', error: '测试后端仅支持读取。' });
} else if (readFileSync(config, 'utf8').includes('invalid fixture')) {
  event('fatal', { error: '配置文件无法解析：测试配置无效。' });
  process.stderr.write('配置文件无法解析：测试配置无效。\n');
  process.exitCode = 2;
} else {
  await run();
}

async function run() {
  const now = Date.now();
  const hour = 60 * 60_000;
  const ago = (minutes) => now - minutes * 60_000;
  const status = {
    protocol: Number(process.env.CORTANA_FAKE_PROTOCOL ?? 4), version: '0.1.0-test', config_path: config, data_dir: data,
    timezone: '+08:00', model: 'cortana-test-model', tape: 'desktop',
    features: { reply_to: true, claude_code: true, codex: true,
      code_agent: { configured_default: 'codex', default: 'codex', agents: [
        { id: 'claude_code', label: 'Claude Code', enabled: true, approval: 'auto' },
        { id: 'codex', label: 'Codex', enabled: true, approval: 'ask' },
      ] }, files: 'auto', shell: 'auto', mcp: true, sleep_idle_minutes: 30 },
  };
  const desktop = {
    name: 'desktop', label: '桌面', configured: true, enabled: true, state: 'running', detail: '桌面对话可用。',
    since: now, holder: null, identity: null, retry_at: null, pending_reload: false, settings: {}, fields: [], recent: [],
  };
  const fields = [
    { key: 'token', kind: 'secret', label: 'Bot token', required: true },
    { key: 'allowed_users', kind: 'integer_list', label: '允许的用户 ID' },
    { key: 'api_base', kind: 'url', label: 'API 地址', advanced: true },
  ];
  let version = 1;
  let configError = null;
  let telegram = {
    name: 'telegram', label: 'Telegram', configured: true, enabled: true, state: 'running',
    detail: 'Telegram 正在轮询。', since: ago(6), holder: null, identity: '@cortana_fixture_bot', retry_at: null,
    pending_reload: false, settings: { token_set: true, allowed_users: [100000001], api_base: 'http://127.0.0.1:9999' },
    fields, recent: [{ at: ago(2), level: 'info', text: '测试连接已建立。' }],
  };
  const revision = () => 'sha256:fixture-' + version;
  const channels = () => ({ revision: revision(), config_error: configError, channels: [desktop, telegram] });
  const summaries = () => channels().channels.map(({ name, label, configured, enabled, state }) =>
    ({ name, label, configured, enabled, state }));
  function channelState(state, { host, detail = null, configured = true, enabled = state !== 'disabled',
    pending_reload = false, config_error, diskChange = false } = {}) {
    if (diskChange) version++;
    if (config_error !== undefined) configError = config_error;
    const holder = state === 'external'
      ? { host: host ?? 'cli', pid: 12345, started_at: host === 'legacy' ? null : ago(6) }
      : state === 'running' ? { host: 'desktop', pid: process.pid, started_at: ago(6) } : null;
    telegram = {
      ...telegram, state, configured, enabled, detail, holder, pending_reload,
      since: Date.now(), retry_at: state === 'retrying' ? Date.now() + 30_000 : null,
      identity: state === 'running' ? '@cortana_fixture_bot' : null,
      settings: { ...telegram.settings, token_set: configured },
      recent: detail ? [...telegram.recent.slice(-5), { at: Date.now(), level: 'warn', text: detail }] : telegram.recent,
    };
    event('channel', telegram);
  }
  const channelError = (code, message) => Object.assign(new Error(message), { code });
  const audit = (method, params) => appendFileSync(join(data, 'fake-channel-requests.jsonl'),
    JSON.stringify({ method, ...params }) + '\n');
  const resumed = () => channelState(telegram.enabled ? 'running' : 'disabled', {
    configured: telegram.configured, enabled: telegram.enabled, config_error: null,
  });
  const tasks = [
    { id: 4, origin: 'desktop', prompt: '整理今天的工作记录，保留需要跟进的事项。', start: 'now', every_minutes: null, created: ago(10), next: now, running: true, cancellable: true },
    { id: 7, origin: 'telegram:sample', prompt: '每天检查备份状态。发现异常时告诉我。', start: 'at', every_minutes: 1440, created: ago(180), next: now + hour, running: false, cancellable: false },
    { id: 9, origin: 'cli', prompt: '稍后提醒我查看本周的阅读笔记。', start: 'delay', every_minutes: null, created: ago(2), next: now + 2 * hour, running: false, cancellable: false },
  ].map((task) => ({ pending_delivery: false, ...task }));
  if (process.env.CORTANA_FAKE_TASK_SUBSTEPS === '1') {
    const startedAt = ago(1);
    tasks[0].active_run = {
      run_id: 'fixture-task-run', started_at: startedAt, waiting_approval: false, pending_approvals: 0,
      steps: [{ step: 1, started_at: startedAt, status: 'running', tools: [{
        call_id: 'claude-1', name: 'claude_code', status: 'running', started_at: startedAt, context_tokens: 5000,
        activities: [
          { id: 'note-1', kind: 'note', name: 'Claude Code', summary: '已定位入口文件', status: 'done', started_at: startedAt },
          { id: 'edit-1', kind: 'tool', name: 'Edit', summary: 'src/server.py', status: 'running', started_at: startedAt },
        ],
      }] }],
    };
  } else if (process.env.CORTANA_FAKE_TASK_SUBSTEPS === 'crowded') {
    const startedRef = now - (6 * 60 + 50) * 1000;
    const startedLong = ago(18);
    const startedStep2 = ago(3);
    tasks.splice(0, tasks.length,
      {
        id: 400, origin: 'desktop',
        prompt: '重构合成工作区窄栏监控卡片的信息层级，核对恢复执行、记忆检索与长路径文件名展示。',
        start: 'now', every_minutes: null, created: startedRef, next: now, running: true, cancellable: true,
        pending_delivery: false,
        active_run: {
          run_id: 'fixture-ref-400', started_at: startedRef, resumed: true, waiting_approval: false, pending_approvals: 0,
          steps: [
            { step: 1, started_at: startedRef + 2000, finished_at: startedRef + 9000, duration_ms: 7000, status: 'done', tools: [
              {
                call_id: 'mem-400', name: 'memory_search', summary: '窄栏任务卡设计约束', status: 'done',
                output: '/memories/ui/task-card.md\n  1. 保持单总计时并完整显示文件名。',
                started_at: startedRef + 3000, finished_at: startedRef + 8000, duration_ms: 5000,
              },
            ] },
            { step: 4, started_at: ago(4), status: 'running', tools: [{
              call_id: 'claude-400', name: 'claude_code', summary: '/workspace/synthetic/cortana-ui/packages/desktop',
              status: 'running', started_at: ago(4), context_tokens: 24_600,
              activities: [
                { id: 'ref-read-1', kind: 'tool', name: 'Read', summary: '/workspace/synthetic/cortana-ui/packages/desktop/src/renderer/screens/progress.tsx', status: 'done', started_at: ago(3), duration_ms: 420 },
                { id: 'ref-edit-2', kind: 'tool', name: 'Edit', summary: '/workspace/synthetic/cortana-ui/packages/desktop/src/renderer/components/deep/nested/activity_task_monitor_card.tsx', status: 'running', started_at: ago(1) },
              ],
            }] },
          ],
        },
      },
      {
        id: 401, origin: 'desktop',
        prompt: '排查合成沙盒项目的端到端状态同步与桌面监控面板在窄宽度下的徽章、计时与长路径截断表现，并输出复核摘要。',
        start: 'now', every_minutes: null, created: startedLong, next: now, running: true, cancellable: true,
        pending_delivery: false, delivering: true,
        active_run: {
          run_id: 'fixture-crowded-401', started_at: startedLong, waiting_approval: false, pending_approvals: 2,
          steps: [
            { step: 13, started_at: ago(12), finished_at: ago(8), duration_ms: 240_000, status: 'done', tools: [
              { call_id: 'read-401', name: 'file_read', summary: '/workspace/synthetic/packages/desktop-monitor/src/state/sync_coordinator.ts', status: 'done', started_at: ago(12), finished_at: ago(8), duration_ms: 1800 },
            ] },
            { step: 14, started_at: ago(8), status: 'running', tools: [{
              call_id: 'claude-401', name: 'claude_code', summary: '核对窄栏任务卡布局与路径折叠', status: 'running', started_at: ago(8), context_tokens: 18_400,
              activities: [
                { id: 'act-1', kind: 'note', name: 'Claude Code', summary: '已复核头部行与徽章行拆行表现', status: 'done', started_at: ago(7) },
                { id: 'act-2', kind: 'tool', name: 'Edit', summary: '/workspace/synthetic/packages/desktop-monitor/src/components/deep/nested/task_runner_inspector.tsx', status: 'running', started_at: ago(5) },
                { id: 'act-3', kind: 'tool', name: 'Bash', summary: 'npm test -- tests/tasks.test.ts', status: 'waiting_approval', started_at: ago(2) },
              ],
            }] },
          ],
        },
      },
      {
        id: 402, origin: 'desktop',
        prompt: '核对每周阅读索引归档完整性（无工具摘要场景）。',
        start: 'now', every_minutes: null, created: startedStep2, next: now, running: true, cancellable: true,
        pending_delivery: false,
        active_run: {
          run_id: 'fixture-summaryless-402', started_at: startedStep2, waiting_approval: false, pending_approvals: 0,
          steps: [
            { step: 1, started_at: startedStep2, finished_at: ago(2), duration_ms: 42_000, status: 'done', tools: [
              { call_id: 'list-402', name: 'task_list', status: 'done', started_at: startedStep2, finished_at: ago(2), duration_ms: 180 },
            ] },
            { step: 2, started_at: ago(2), status: 'running', tools: [] },
          ],
        },
      },
      {
        id: 403, origin: 'cli',
        prompt: '同步离线备份校验清单。',
        start: 'now', every_minutes: null, created: ago(1), next: now, running: true, cancellable: false,
        pending_delivery: false,
      },
    );
  }
  const sessions = [
    { id: 'session-sample-01', title: '整理读书笔记索引', cwd: join(data, '示例项目'), last_used: ago(12), turns: 4,
      context_tokens: 28400, last_request: '把最近的读书笔记按主题归档。', last_reply: '已整理索引，补齐了书名和章节链接。', running: true },
    { id: 'session-sample-02', title: '修复导出文件命名', cwd: join(data, '示例工具'), last_used: ago(160), turns: 2,
      context_tokens: 8400, last_request: '检查重复文件名的处理。', last_reply: '已验证重复导出会保留两个版本。', running: false },
  ];
  const server = {
    name: 'notes', description: '本机笔记与索引', transport: 'stdio', state: 'idle', logged_in: null,
    protocol: null, tools: 6, tools_total: 8, dropped: 2, prompts: 1, has_resources: true,
    always_loaded: 1, cached_at: ago(40), changed: false, expired: false, last_error: null,
    denied: false, retry_in_ms: null, idle_ms: null,
  };
  const servers = [server, {
    ...server, name: 'calendar', description: '工作日历', transport: 'http', logged_in: false,
    tools: 4, tools_total: 4, dropped: 0, always_loaded: 0, has_resources: false, prompts: 0,
  }];
  let approvals = ['notes__add_note', 'notes@notes://weekly/{week}'];
  let sites = ['calendar/example.invalid'];
  const catalog = [{
    server: 'notes', name: 'standup', title: '工作小结', description: '根据团队和补充信息起草一段简短的同步。',
    arguments: [{ name: 'team', description: '团队名称', required: true },
      { name: 'details', description: '需要纳入小结的事项', required: false }],
  }];

  const history = Array.from({ length: 54 }, (_, index) => ({
    id: index + 1, at: ago(1560 - index), role: index % 2 ? 'cortana' : 'owner',
    text: index === 0 ? '最早的测试消息' : '归档对话样例 ' + (index + 1),
  }));
  history[52].text = '把昨天的会议记录留一份备份。';
  history[53].text = '已备份，原文件也保留了。';
  history.push(
    { id: 55, at: ago(35), role: 'owner', text: '帮我回顾一下今天的记录。' },
    { id: 56, at: ago(34), role: 'cortana', text: '今天的笔记已经归档。还有两件事可以留到明天：核对备份和更新阅读清单。',
      tools: [{ name: 'memory_search', is_error: false }, { name: 'backup_status', is_error: true }],
      trace: {
        status: 'ok', started_at: ago(34) - 1400, finished_at: ago(34), duration_ms: 1400,
        usage: { input_tokens: 1240, output_tokens: 185 },
        steps: [
          { step: 1, status: 'done', started_at: ago(34) - 1400, finished_at: ago(34) - 600,
            duration_ms: 800, llm_duration_ms: 380, reasoning: '先读归档记录，再核对完成情况。', note: '先从已有的笔记找起。', tools: [
              { call_id: 'archive-1', name: 'memory_search', summary: '归档', status: 'done', arguments: '{"query":"归档"}',
                output: '找到今天的归档笔记。', started_at: ago(34) - 1020, finished_at: ago(34) - 600, duration_ms: 420 },
              { call_id: 'backup-1', name: 'backup_status', status: 'error', is_error: true, arguments: '{"date":"today"}',
                output: '备份服务暂时不可用。', duration_ms: 120 },
            ] },
          { step: 2, status: 'done', started_at: ago(34) - 480, finished_at: ago(34), duration_ms: 480,
            llm_duration_ms: 480, compacted: true, tools: [] },
        ],
      } },
    { id: 57, at: ago(17), role: 'cortana', source: 'task', text: '已完成本周备份检查。所有文件都已同步。' },
    { id: 58, at: ago(4), role: 'owner', text: '好，明天上午提醒我看阅读清单。' },
    { id: 59, at: ago(3), role: 'cortana', text: '已记下。我会在明天上午提醒你。' },
  );
  // Alternate offline datasets exercise startup, pagination and long, mixed-width content.
  const scene = process.env.CORTANA_FAKE_SCENE;
  if (scene === 'empty' || scene === 'small') {
    history.length = tasks.length = sessions.length = 0;
    if (scene === 'small') {
      history.push({ id: 1, at: ago(2), role: 'owner', text: '到家了。' },
        { id: 2, at: ago(1), role: 'cortana', text: '好，早点休息。' });
    }
  } else if (scene === 'large') {
    const summaries = ['整理了周会笔记。', '备份核对完成。', '本周阅读清单已整理，共 6 篇。', '更新了项目清单。', '报告已生成。'];
    history.length = 0;
    const recent = {
      254: '下周有几场评审？', 255: '两场，分别在周一和周四。',
      256: '帮我把这周读过的文章整理成一份清单。',
      258: '哪一篇值得重读？', 259: '周二那篇《城市与河流》。你在第三节做了好几处批注。',
    };
    for (let id = 1; id < 260; id++) {
      history.push({ id, at: ago(262 - id), role: id % 2 ? 'cortana' : 'owner',
        ...(id % 6 === 5 ? { source: 'task', task: id, text: summaries[id % 5] } : { text: recent[id] ?? '阅读笔记 ' + id }) });
    }
    history.push({ id: 260, at: ago(2), role: 'owner', text: '这周有哪些需要我跟进的事？' },
      { id: 261, at: ago(1), role: 'cortana',
        text: '还有 **两件事** 需要你确认。\n\n| 事项 | 时间 | 进度 |\n| --- | --- | --- |\n| 产品评审 | 周一上午 | 等待反馈 |\n| 整理月报 | 周三下午 | 初稿完成 |\n\n我把资料分别整理好了。' });
    const requests = [
      '整理客户反馈，标记需要产品团队跟进的条目。', '提醒我查看下周的行程。', '汇总最近一次发布的检查结果。',
      '整理周一评审要用的材料。', '核对本月差旅发票。', '检查本周备份是否完整。',
      '整理相册中的重复照片。', '对比两份设计稿中的文字改动。', '把客户访谈归类，合并相似的建议。',
    ];
    for (let i = 0; i < 120; i++) {
      const prompt = requests[i % requests.length];
      tasks.push({ ...tasks[1], id: 100 + i, next: now + (i + 1) * hour,
        prompt: i === 1 ? '对比版本 ' + 'LongIdentifier'.repeat(32) : prompt,
        ...(i === 0 ? { pending_delivery: true } : {}),
        ...(i === 1 ? { retry: { attempts: 2, max_attempts: 5, next_retry: now + hour, error: '连接超时' } } : {}),
        ...(i >= 2 && i < 9 ? { start: 'now', running: true, every_minutes: null, origin: 'desktop' } : {}),
      });
    }
    for (let i = 0; i < 60; i++) {
      sessions.push({ ...sessions[1], id: 'other-' + i, title: '审查 ' + i + ' ' + '项目'.repeat(32),
        cwd: '/tmp/' + 'component-'.repeat(28) + i });
    }
    for (let i = 0; i < 18; i++) servers.push({ ...server, name: 'long_server_'.repeat(5) + i });
  }
  const transcript = Array.from({ length: 58 }, (_, index) => ({
    id: index + 1, at: ago(80 - index), kind: 'message', role: 'user', name: null,
    text: '历史记录 ' + (index + 1), is_error: false,
  }));
  transcript.push(
    { id: 59, at: ago(20), kind: 'anchor', role: null, name: 'context', text: '{}', is_error: false },
    { id: 60, at: ago(12), kind: 'message', role: 'user', name: null, text: '我想核对本周的备份状态。', is_error: false },
    {
      id: 61, at: ago(11), kind: 'message', role: 'assistant', name: 'memory_search',
      text: '备份 **已完成**，全部文件均已同步。', is_error: false, duration_ms: 340,
      calls: [
        {
          call_id: 'call-mem-1', name: 'memory_search', summary: '备份 校验 归档',
          arguments: '{"query":"备份 校验 归档"}',
          output: '/memories/主题/备份.md\n  1. 每日核对异地快照与本地索引一致性。',
          status: 'done', is_error: false,
        },
        {
          call_id: 'call-chk-1', name: 'backup_verify', summary: 'weekly-archive',
          arguments: '{"scope":"weekly-archive","verify_checksum":true}',
          output: [
            '[01/12] weekly-archive/notes-2026-w51.md · ok',
            '[02/12] weekly-archive/tasks-2026-w51.json · ok',
            '[03/12] weekly-archive/reading-index.md · ok',
            '[04/12] weekly-archive/calendar-snapshot.ics · ok',
            '[05/12] weekly-archive/attachments-manifest.json · ok',
            '[06/12] weekly-archive/channel-ledger.db · ok',
            '[07/12] weekly-archive/memory-links.md · ok',
            '[08/12] weekly-archive/config-redacted.toml · ok',
            '[09/12] weekly-archive/session-summary.md · ok',
            '[10/12] weekly-archive/audit-events.jsonl · ok',
            '[11/12] weekly-archive/archive-bundle.tar.zst · ok',
            '[12/12] weekly-archive/2026-w51-anchor.sig · sha256:9f84c2 · synced',
          ].join('\n'),
          status: 'done', is_error: false,
        },
      ],
    },
    { id: 63, at: ago(9), kind: 'anchor', role: null, name: 'compact', text: '同步摘要', is_error: false },
    { id: 62, at: ago(10), kind: 'event', role: null, name: 'run', text: '{"status":"ok","steps":2}', is_error: false },
  );
  const names = ['desktop', 'cli', 'telegram:sample', 'cortana:task:4', 'cortana:dream'];
  if (scene === 'large') names.push(...Array.from({ length: 90 }, (_, i) => 'cortana:task:' + (i + 100)));
  const transcripts = new Map(names.map((name, index) => [
    name, name === 'desktop' ? transcript.sort((a, b) => a.id - b.id).map((entry) => ({ ...entry, id: entry.id * 3 }))
      : Array.from({ length: 3 }, (_, row) => ({
        id: row * 30 + index * 3 + 1, at: ago(12 + index - row), kind: 'message', role: 'user',
        name: null, is_error: false, text: '离线示例记录 ' + (row + 1),
      })),
  ]));
  const entries = (tape) => transcripts.get(tape) ?? [];
  const tapes = () => names.map((name) => {
    const records = entries(name);
    return { name, entries: records.length, first_at: records[0].at, last_at: records.at(-1).at };
  }).sort((a, b) => b.last_at - a.last_at);
  let nextEntry = Math.max(transcript.at(-1).id * 3, history.at(-1)?.id ?? 0);
  const prompts = new Map();
  const timers = new Set();
  const queue = [];
  const active = new Map();
  let sleeping = false;
  let nextPrompt = 0;
  let closing = false;
  let deferredSleep = null;

  function later(callback, delay) {
    const timer = setTimeout(() => {
      timers.delete(timer);
      if (!closing) callback();
    }, delay);
    timers.add(timer);
    return timer;
  }

  function activity() {
    const turns = [...active.values()].map(({ id }) => id).sort();
    return { busy: !!turns.length, queued: queue.length, sleeping, tasks_running: tasks.filter((task) => task.running).length, turns };
  }

  function announce() {
    event('activity', activity());
  }

  function currentActiveOwnerId() {
    for (let i = history.length - 1; i >= 0; i--) {
      const item = history[i];
      if (item.role === 'owner') return item.id;
      if (item.source === 'task') return null;
    }
    return null;
  }

  function save(role, text, source, turn) {
    const at = Date.now();
    const id = ++nextEntry;
    const activeOwner = role === 'cortana' && source !== 'task' ? currentActiveOwnerId() : null;
    if (role === 'owner' && turn) {
      turn.ownerHistoryId = id;
      turn.ownerPreview = text.slice(0, 200);
    }
    const in_reply_to = role === 'cortana' && source !== 'task' && turn?.ownerHistoryId && activeOwner !== turn.ownerHistoryId
      ? { id: turn.ownerHistoryId, role: 'owner', text: turn.ownerPreview }
      : undefined;
    history.push({ id, at, role, text, ...(source ? { source } : {}),
      ...(in_reply_to ? { in_reply_to } : {}),
      ...(role === 'owner' && turn?.reply_to ? { reply_to: turn.reply_to } : {}) });
    if (turn && source !== 'reply') event('message_saved', { message_id: turn.id, role, history_id: id });
    entries('desktop').push({ id, at, kind: 'message', role: role === 'owner' ? 'user' : 'assistant',
      name: null, text, is_error: false });
    return at;
  }

  function finish(turn, text = null, error = null, cancelled = false, reschedule = true) {
    if (active.get(turn.context) !== turn) return;
    for (const [id, record] of prompts) {
      if (record.turn === turn) {
        prompts.delete(id);
        event('prompt_closed', { prompt_id: id, html: null });
      }
    }
    finishStep(turn, cancelled ? 'interrupted' : error ? 'error' : 'done', error ? { error } : {});
    if (text) save('cortana', text, undefined, turn);
    event('turn_finished', { turn: turn.id, text, error, cancelled });
    active.delete(turn.context);
    announce();
    if (reschedule) pump();
  }

  function startStep(turn, step, compacted = false) {
    const at = Date.now();
    turn.step = { number: step, at };
    event('step_started', { turn: turn.id, step, at, ...(compacted ? { compacted: true } : {}) });
  }

  function finishStep(turn, status, metrics) {
    if (!turn.step) return;
    const at = Date.now();
    event('step_finished', { turn: turn.id, step: turn.step.number, at, duration_ms: at - turn.step.at, status, ...metrics });
    turn.step = null;
  }

  function streamDetailedProgress(turn) {
    startStep(turn, 1);
    const target = { turn: turn.id, step: 1 };
    event('reasoning', { ...target, delta: '核对工作区中的入口、配置和现有测试。\n'.repeat(22) + '先检查   服务端入口。\r\n  ' });
    later(() => {
      if (active.get(turn.context) !== turn) return;
      const at = Date.now();
      const metrics = { llm_duration_ms: 380, usage: { input_tokens: 1000, output_tokens: 100 } };
      const call = { ...target, call_id: 'read-1', name: 'file_read' };
      event('text', { ...target, delta: '先核对相关文件。' });
      event('step_updated', { ...target, ...metrics });
      event('tool_started', { ...call, at, summary: 'src/checks', arguments: '{"path":"src/checks"}' });
      later(() => {
        if (active.get(turn.context) !== turn) return;
        const finishedAt = Date.now();
        event('tool_finished', { ...call, at: finishedAt, duration_ms: finishedAt - at, is_error: false,
          output: JSON.stringify({ files: Array.from({ length: 30 }, (_, i) => `src/check-${i}.py`) }) });
        finishStep(turn, 'done', metrics);
        startStep(turn, 2, true);
        event('reasoning', { turn: turn.id, step: 2, delta: '整理核对结果。' });
        later(() => finish(turn, '服务端核对完成。'), 350);
      }, 3500);
    }, 1800);
  }

  function startSleep(done) {
    sleeping = true;
    announce();
    later(() => {
      sleeping = false;
      announce();
      done('已整理记忆：核对了 3 条记录，更新了 1 份笔记。');
      pump();
    }, 520);
  }

  function newPrompt(turn, multi = false) {
    const prompt_id = 'p-' + ++nextPrompt;
    const details = turn.text.includes('长内容') ? '\n项目归档说明。'.repeat(24) : '';
    const info = {
      event: 'prompt',
      prompt_id,
      html: multi ? '<b>选择归档范围</b>\n可以先勾选，再提交。'
        : '<b>归档前需要确认</b>\n是否允许将今天的记录归档？' + details,
      buttons: multi ? [[{ label: '工作记录', data: 'toggle' }, { label: '提交', data: 'submit' }]]
        : [[{ label: '允许', data: 'allow' }, { label: '拒绝', data: 'deny' }]],
      hint: '回复文字，告诉 Cortana 怎么做',
      source: turn.text.includes('任务') ? { task: 4 } : { turn: turn.id },
    };
    prompts.set(prompt_id, { info, turn, multi, checked: false });
    event('prompt', info);
  }

  function interject(turn) {
    let index;
    while ((index = queue.findIndex(({ context }) => context === turn.context)) !== -1 && !queue[index].command) {
      const [message] = queue.splice(index, 1);
      save('owner', message.text, undefined, message);
      turn.ownerHistoryId = message.ownerHistoryId;
      turn.ownerPreview = message.ownerPreview;
      event('interjected', { turn: turn.id, message_id: message.id });
    }
    announce();
  }

  function pump() {
    if (sleeping || closing) return;
    if (!active.size && deferredSleep) {
      const done = deferredSleep;
      deferredSleep = null;
      startSleep(done);
      return;
    }
    while (!sleeping) {
      const index = queue.findIndex(({ context }) => !active.has(context));
      if (index < 0) return;
      const [turn] = queue.splice(index, 1);
      startTurn(turn);
    }
  }

  function startTurn(turn) {
    active.set(turn.context, turn);
    save('owner', turn.text, undefined, turn);
    event('turn_started', { turn: turn.id });
    announce();
    if (turn.text === '模拟连接中断') {
      later(() => process.exit(1), 100);
      return;
    }
    if (turn.text === '模拟回复失败') {
      later(() => finish(turn, null, '测试回复失败。'), 160);
      return;
    }
    if (turn.text.includes('需要确认') || turn.text.includes('请选择选项')) {
      later(() => { if (active.get(turn.context) === turn) newPrompt(turn, turn.text.includes('请选择选项')); }, 130);
      return;
    }
    if (turn.text === '/dream') {
      startSleep((result) => finish(turn, result));
      return;
    }
    if (turn.text.startsWith('/mcp')) {
      later(() => finish(turn, '已收到 MCP 命令。'), 140);
      return;
    }
    if (turn.text === '查看实时处理过程') {
      streamDetailedProgress(turn);
      return;
    }
    if (turn.text === '查看多列报表') {
      finish(turn, [
        '| 项目 | 日期 | 负责人 | 计划 | 状态 | 完成量 | 备注 | 进度 | 下一步 |',
        '| --- | --- | --- | --- | --- | --- | --- | --- | --- |',
        '| 整理周报 | 下周一 | 我 | 周报 | 待审批 | 3 份 | 需要补充 | 80% | 核对后发布 |',
      ].join('\n'));
      return;
    }
    if (turn.text === '查看输出文件') {
      const note = join(data, '调研报告.md');
      const page = join(data, 'report(1).html');
      const reply = `报告 \`${note}\`，正文见 ${note}中。\n\n[打开交互页面](${page}) 或 ${page}。`;
      event('text', { turn: turn.id, delta: reply });
      finish(turn, reply);
      return;
    }
    startStep(turn, 1);
    event('reasoning', { turn: turn.id, step: 1, delta: '先核对已有笔记，再给出简短的结论。' });
    if (turn.text === '请等一下') {
      event('text', { turn: turn.id, step: 1, delta: '正在处理，可以停止。' });
      return;
    }
    if (turn.text.startsWith('并行 ')) {
      event('text', { turn: turn.id, step: 1, delta: `正在处理：${turn.text.slice(3)}` });
      later(() => {
        if (active.get(turn.context) === turn) event('text', { turn: turn.id, step: 1, delta: '，可以停止。' });
      }, 80);
      return;
    }
    if (turn.text.startsWith('交错 ')) {
      const slow = turn.text.startsWith('交错 慢速');
      const topic = turn.text.replace(/^交错 (?:慢速|快速)\s*/, '') || turn.text.slice(3);
      event('text', { turn: turn.id, step: 1, delta: `正在整理${topic}…` });
      later(() => finish(turn, `已完成「${topic}」的核对结论。`), slow ? 360 : 90);
      return;
    }
    event('text', { turn: turn.id, step: 1, delta: '我会先核对已有记录。' });
    const toolAt = Date.now();
    const metrics = { llm_duration_ms: Math.max(120, toolAt - turn.step.at), usage: { input_tokens: 800, output_tokens: 100 } };
    event('step_updated', { turn: turn.id, step: 1, ...metrics });
    event('tool_started', { turn: turn.id, step: 1, at: toolAt, call_id: 'memory-1', name: 'memory_search', summary: '备份', arguments: '{"query":"备份"}' });
    event('tool_started', { turn: turn.id, step: 1, at: toolAt, call_id: 'backup-1', name: 'backup_status', arguments: '{"date":"today"}' });
    later(() => {
      if (active.get(turn.context) !== turn) return;
      const resultAt = Date.now();
      const timing = { step: 1, at: resultAt, duration_ms: resultAt - toolAt };
      event('tool_finished', { turn: turn.id, ...timing, call_id: 'memory-1', name: 'memory_search', is_error: false, output: '找到一份备份笔记' });
      event('tool_finished', { turn: turn.id, ...timing, call_id: 'backup-1', name: 'backup_status', is_error: true,
        output: ('远端备份服务暂时不可用。\n' + 'backup-detail-'.repeat(600)).slice(0, 7999) + '…', output_truncated: true });
      const text = '我找到了相关记录。';
      const at = save('cortana', text, 'reply', turn);
      event('message', { kind: 'reply', turn: turn.id, text, at, history_id: nextEntry });
      finishStep(turn, 'done', metrics);
      interject(turn);
      startStep(turn, 2, true);
      event('reasoning', { turn: turn.id, step: 2, delta: '根据备份笔记总结。' });
      event('text', { turn: turn.id, step: 2, delta: '已查到备份' });
      later(() => {
        if (active.get(turn.context) !== turn) return;
        const end = '状态：**一切正常**。\n\n下次可以用下面的关键词继续查找。\n\n```text\n备份状态\n```';
        event('text', { turn: turn.id, step: 2, delta: end });
        finishStep(turn, 'done', { llm_duration_ms: Math.max(95, Date.now() - turn.step.at), usage: { input_tokens: 440, output_tokens: 85 } });
        finish(turn, '已查到备份' + end);
        const taskText = '[Task #4] 今天的工作记录已归档，明天需要跟进两项。';
        const taskAt = save('cortana', taskText, 'task');
        event('message', { kind: 'task', task: 4, text: taskText, at: taskAt, history_id: nextEntry });
        event('message', { kind: 'notice', text: '笔记服务器的目录缓存已刷新。', at: Date.now() });
      }, 650);
    }, 440);
  }

  function validateParams(params, allowed) {
    if (!params || Array.isArray(params) || typeof params !== 'object' ||
        Object.keys(params).some((name) => !allowed.includes(name))) throw new Error('Invalid params');
  }

  const handlers = {
    send(params) {
      validateParams(params, ['message_id', 'text', 'reply_to']);
      if (typeof params?.text !== 'string' || !params.text.trim() || typeof params.message_id !== 'string') throw new Error('消息不能为空。');
      if (params.text.startsWith('fake channels ')) {
        const { state, ...options } = JSON.parse(params.text.slice('fake channels '.length));
        channelState(state, options);
        return {};
      }
      const { message_id: id, text } = params;
      const command = /^\s*\/(?:start|dream|mcp|skill)(?:\s|$)/.test(text);
      const context = text.startsWith('并行 ') || text.startsWith('交错 ') ? id : 'desktop';
      const target = history.find((item) => item.id === params.reply_to);
      if (params.reply_to != null && !target) throw new Error('原消息不可用。');
      const reply_to = target && { id: target.id, role: target.role, text: target.text.slice(0, 200) };
      queue.push({ id, text, context, command, reply_to });
      announce();
      pump();
      return {};
    },
    stop(params = {}) {
      validateParams(params, ['turn']);
      const matches = (job) => params.turn === undefined || params.turn === job.id;
      const cancelled = queue.filter(matches);
      for (const job of cancelled) queue.splice(queue.indexOf(job), 1);
      const running = [...active.values()].filter(matches);
      for (const job of cancelled) {
        event('turn_finished', { turn: job.id, text: null, error: null, cancelled: true });
      }
      for (const job of running) finish(job, null, null, true, false);
      announce();
      pump();
      return { stopped: [...cancelled, ...running].map(({ id }) => id).sort() };
    },
    history(params = {}) {
      validateParams(params, ['before', 'limit']);
      const { before, limit = 50 } = params;
      const eligible = history.filter((item) => before == null || item.id < before);
      return { items: eligible.slice(-limit), more: eligible.length > limit };
    },
    answer({ prompt_id, button, text } = {}) {
      const record = prompts.get(prompt_id);
      if (!record || (typeof button === 'string') === (typeof text === 'string')) throw new Error('请求已结束或答复格式无效。');
      if (record.multi && button === 'toggle') {
        record.checked = !record.checked;
        record.info = { ...record.info, buttons: [[{ label: record.checked ? '✓ 工作记录' : '工作记录', data: 'toggle' }, { label: '提交', data: 'submit' }]] };
        event('prompt_updated', { prompt_id, html: record.info.html, buttons: record.info.buttons });
      } else if (!record.multi || record.checked || typeof text === 'string') {
        prompts.delete(prompt_id);
        event('prompt_closed', { prompt_id, html: button === 'allow' ? '<b>已允许归档</b>' : '<b>已收到答复</b>' });
        later(() => finish(record.turn, button === 'allow' ? '已按你的选择完成归档。' : '已收到你的选择。'), 120);
      }
      return {};
    },
    prompts: () => ({ prompts: [...prompts.values()].map((record) => record.info) }),
    state: activity,
    status: () => ({ ...status, channels: summaries() }),
    channels,
    async channel_update({ name, revision: requested, enabled, settings = {}, verify } = {}) {
      const { token, ...visible } = settings;
      audit('channel_update', { name, revision: requested, enabled, ...(Object.keys(settings).length
        ? { settings: { ...visible, ...(token ? { token: '<provided>' } : {}) } } : {}), verify });
      if (name !== 'telegram') throw channelError('invalid', '通道不可编辑。');
      if (requested !== revision()) throw channelError('revision_conflict', '配置文件已更改。');
      if (token && verify !== false) {
        await new Promise((resolve) => later(resolve, 250));
        if (token.endsWith('TEST-rejected')) {
          process.stderr.write(`拒绝的占位凭据：${token}\n`);
          throw channelError('token_rejected', `Telegram 拒绝凭据 ${token}`);
        }
        if (token.endsWith('TEST-unreachable')) throw channelError('verify_unreachable', '测试验证不可达。');
      }
      if (!telegram.configured && !token) throw channelError('invalid', '请提供 token。');
      telegram = {
        ...telegram, configured: telegram.configured || !!token,
        enabled: enabled ?? (telegram.configured ? telegram.enabled : !!token),
        settings: { ...telegram.settings, ...visible, token_set: telegram.settings.token_set || !!token },
      };
      version++;
      resumed();
      return { revision: revision(), channel: telegram };
    },
    channel_restart({ name } = {}) {
      audit('channel_restart', { name });
      if (name !== 'telegram') throw channelError('invalid', '通道不可重启。');
      resumed();
      return { revision: revision(), channel: telegram };
    },
    sleep: () => new Promise((resolve, reject) => {
      if (sleeping || deferredSleep) return reject(new Error('正在整理记忆。'));
      const complete = (summary) => resolve({ summary });
      if (active.size) deferredSleep = complete;
      else startSleep(complete);
    }),
    tasks: () => ({ tasks: tasks.slice() }),
    task_cancel({ id } = {}) {
      const index = tasks.findIndex((task) => task.id === id);
      if (index < 0) return { cancelled: false };
      if (!tasks[index].cancellable) throw new Error('请在创建任务的会话中取消。');
      tasks.splice(index, 1);
      announce();
      return { cancelled: true };
    },
    claude_sessions: () => ({ enabled: true, sessions: sessions.slice(0, 1) }),
    code_sessions: () => ({
      enabled: true, default_agent: 'codex',
      agents: status.features.code_agent.agents.map(({ id, label, enabled }) => ({ id, label, enabled })),
      sessions: sessions.map((session, i) => ({ ...session, agent: i ? 'codex' : 'claude_code', agent_label: i ? 'Codex' : 'Claude Code' })),
    }),
    mcp_status: (params = {}) => {
      validateParams(params, []);
      return { enabled: true, configured: servers.length, enabled_servers: servers.length, servers,
        mounted: ['notes__backup_status', 'notes__find_note'], approvals, sites };
    },
    mcp_revoke(params) {
      const removed = [...approvals, ...sites].filter((key) => params.all === true || params.key === key);
      approvals = approvals.filter((key) => !removed.includes(key));
      sites = sites.filter((key) => !removed.includes(key));
      return { removed };
    },
    mcp_prompts: ({ server } = {}) => ({ prompts: catalog.filter((prompt) => !server || prompt.server === server) }),
    tapes: () => ({ tapes: tapes() }),
    transcript_search({ query, tape, limit = 50 } = {}) {
      const words = query.toLowerCase().split(/\s+/).filter(Boolean);
      const cleanMarkdown = (raw) => String(raw ?? '')
        .split(/\r?\n/)
        .map((line) => line.trim())
        .filter((line) => line && !line.startsWith('```') && !line.startsWith('~~~') && !/^[|\-:\s]+$/.test(line))
        .map((line) => line.replace(/^>+\s*/, '').replace(/^#{1,6}\s+/, '').replace(/^[-*+]\s+/, ''))
        .map((line) => line.startsWith('|') || line.endsWith('|')
          ? line.replace(/^\||\|$/g, '').split('|').map((c) => c.trim()).filter(Boolean).join(' · ')
          : line)
        .join(' ')
        .replace(/!?\[([^\]\n]+)\]\([^)]+\)/g, '$1')
        .replace(/\*\*|__|~~|`/g, '')
        .replace(/\s+/g, ' ')
        .trim();
      const cleanJsonValue = (val) => {
        if (val == null) return '';
        if (typeof val !== 'object') return String(val).replace(/\s+/g, ' ').trim();
        if (Array.isArray(val)) return val.map(cleanJsonValue).filter(Boolean).join(', ');
        return Object.entries(val)
          .map(([k, v]) => { const s = cleanJsonValue(v); return s ? `${k}: ${s}` : ''; })
          .filter(Boolean)
          .join(' · ');
      };
      const cleanToolText = (raw) => {
        const trimmed = String(raw ?? '').trim();
        if (!trimmed) return '';
        if (trimmed.startsWith('{') || trimmed.startsWith('[')) {
          try {
            const formatted = cleanJsonValue(JSON.parse(trimmed));
            if (formatted) return formatted;
          } catch {}
        }
        return trimmed.split(/\r?\n/).map((l) => l.replace(/\s+/g, ' ').trim()).filter(Boolean).join(' · ');
      };
      const focusedExcerpt = (text, maxChars = 300) => {
        const clean = String(text ?? '').replace(/\s+/g, ' ').trim();
        if (clean.length <= maxChars) return clean;
        const lower = clean.toLowerCase();
        const positions = words.map((w) => lower.indexOf(w)).filter((idx) => idx >= 0);
        const earliest = positions.length ? Math.min(...positions) : 0;
        const start = Math.max(0, earliest - 48);
        const body = (start > 0 ? '…' : '') + clean.slice(start);
        return body.length > maxChars ? body.slice(0, maxChars - 1) + '…' : body;
      };
      const buildSegments = (entry) => {
        if (entry.kind === 'anchor') {
          const display = entry.name === 'compact' ? cleanToolText(entry.text) : '';
          return display ? [{ role: null, name: entry.name, section: 'anchor', haystack: `${entry.name}\n${display}`, display }] : [];
        }
        if (entry.kind === 'event') {
          const display = cleanToolText(entry.text) || entry.name || '';
          return display ? [{ role: null, name: entry.name, section: 'event', haystack: `${entry.name ?? ''}\n${entry.text}\n${display}`, display }] : [];
        }
        if (entry.role === 'user') {
          const display = cleanMarkdown(entry.text);
          return display ? [{ role: 'user', name: null, section: 'user', haystack: `${entry.text}\n${display}`, display }] : [];
        }
        if (entry.role === 'tool') {
          const display = cleanToolText(entry.text) || entry.name || '';
          return [{ role: 'tool', name: entry.name, section: 'tool_result', call_id: entry.call_id, is_error: entry.is_error,
            haystack: `${entry.name ?? ''}\n${entry.text}\n${display}`, display }];
        }
        const segs = [];
        if (entry.text?.trim()) {
          const display = cleanMarkdown(entry.text);
          if (display) segs.push({ role: 'assistant', name: null, section: 'reply', haystack: `${entry.text}\n${display}`, display });
        }
        for (const call of entry.calls ?? []) {
          const argsDisplay = cleanToolText(call.arguments) || call.summary || call.name;
          segs.push({
            role: 'assistant', name: call.name, section: 'tool_call', call_id: call.call_id, is_error: false,
            haystack: [call.name, call.summary, call.arguments, argsDisplay].filter(Boolean).join('\n'),
            display: argsDisplay,
          });
          if (call.output) {
            const outDisplay = cleanToolText(call.output);
            segs.push({
              role: 'tool', name: call.name, section: 'tool_result', call_id: call.call_id, is_error: !!call.is_error,
              haystack: [call.name, call.output, outDisplay].filter(Boolean).join('\n'),
              display: outDisplay,
            });
          }
        }
        return segs;
      };
      const hits = (tape ? [tape] : names).flatMap((tapeName) => entries(tapeName).flatMap((entry) => {
        const segs = buildSegments(entry);
        const direct = segs
          .filter((seg) => words.every((w) => seg.haystack.toLowerCase().includes(w)))
          .map((seg) => ({
            tape: tapeName, id: entry.id, at: entry.at, role: seg.role, name: seg.name,
            section: seg.section, ...(seg.call_id ? { call_id: seg.call_id } : {}),
            ...(seg.is_error ? { is_error: true } : {}),
            text: focusedExcerpt(seg.display),
          }));
        if (direct.length || words.length <= 1 || segs.length <= 1) return direct;
        const combined = segs.map((s) => s.haystack.toLowerCase()).join('\n');
        if (!words.every((w) => combined.includes(w))) return [];
        const contrib = segs.filter((s) => words.some((w) => s.haystack.toLowerCase().includes(w)));
        const primary = contrib[0];
        return [{
          tape: tapeName, id: entry.id, at: entry.at, role: primary.role, name: primary.name,
          section: primary.section, ...(primary.call_id ? { call_id: primary.call_id } : {}),
          text: contrib.slice(0, 2).map((s) => focusedExcerpt(s.display, 72)).join(' · '),
        }];
      }));
      return { hits: hits.sort((a, b) => b.at - a.at || b.id - a.id).slice(0, limit) };
    },
    transcript_read({ tape, from, before, around, limit = 50 } = {}) {
      const all = entries(tape);
      if (before != null) {
        const older = all.filter((entry) => entry.id < before);
        return { entries: older.slice(-limit), more_before: older.length > limit, more_after: older.length < all.length };
      }
      if (from != null) {
        const newer = all.filter((entry) => entry.id >= from);
        return { entries: newer.slice(0, limit), more_before: newer.length < all.length, more_after: newer.length > limit };
      }
      if (around != null) {
        const pivot = all.findIndex((entry) => entry.id >= around);
        if (pivot < 0) return { entries: all.slice(-limit), more_before: all.length > limit, more_after: false };
        const half = Math.floor(limit / 2);
        let start = Math.max(0, pivot - half);
        if (start + limit > all.length) start = Math.max(0, all.length - limit);
        const slice = all.slice(start, start + limit);
        return { entries: slice, more_before: start > 0, more_after: start + slice.length < all.length };
      }
      return { entries: all.slice(-limit), more_before: all.length > limit, more_after: false };
    },
  };

  writeFileSync(join(data, 'fake-backend.pid'), String(process.pid));
  if (process.env.CORTANA_FAKE_WORKER === '1') {
    // Deliberately leaves a worker in the backend's process group for the shutdown test.
    const worker = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { stdio: 'ignore', windowsHide: true });
    if (worker.pid) writeFileSync(join(data, 'fake-worker.pid'), String(worker.pid));
    worker.unref();
  }
  process.stderr.write('Fake Cortana backend ready.\n');
  event('ready', { ...status, channels: process.env.CORTANA_FAKE_READY_CHANNELS === 'array'
    ? summaries()
    : channels() });
  announce();
  const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
  input.on('line', async (line) => {
    let request;
    try { request = JSON.parse(line); } catch { return; }
    if (!Number.isSafeInteger(request?.id) || request.id < 1) return;
    const { id, method, params } = request;
    try {
      if (!Object.hasOwn(handlers, method)) throw new Error('Unknown method: ' + method);
      const result = await handlers[method](params);
      write({ id, result });
    } catch (error) {
      write({ id, error: String(error.message), ...(error.code ? { code: error.code } : {}) });
    }
  });
  process.stdin.on('end', close);
  input.on('close', close);
  process.on('SIGTERM', close);
  process.on('SIGINT', close);

  function close() {
    if (closing) return;
    closing = true;
    for (const timer of timers) clearTimeout(timer);
    input.close();
    process.stdin.destroy();
  }
}
