#!/usr/bin/env node
import { spawn } from 'node:child_process';
import { appendFileSync, readFileSync, writeFileSync } from 'node:fs';
import { isAbsolute, join } from 'node:path';
import { createInterface } from 'node:readline';

const [flag, config, command] = process.argv.slice(2);
const data = process.env.CORTANA_FAKE_DATA;
if (flag !== '--config' || command !== 'desktop' || !config || !isAbsolute(config) || !data || !isAbsolute(data)) {
  process.stderr.write('Fake backend requires an isolated config and data directory.\n');
  process.exit(2);
}
const write = (value) => process.stdout.write(JSON.stringify(value) + '\n');
const event = (event, fields) => write({ event, ...fields });
if (readFileSync(config, 'utf8').includes('invalid fixture')) {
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
    protocol: Number(process.env.CORTANA_FAKE_PROTOCOL ?? 3), version: '0.1.0-test', config_path: config, data_dir: data,
    timezone: '+08:00', model: 'cortana-test-model', tape: 'desktop',
    features: { claude_code: true, shell: 'auto', mcp: true, sleep_idle_minutes: 30 },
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
  ].map((task) => ({
    thread: task.id === 4 ? 'desktop' : null, topic: task.id === 4 ? 1 : null,
    topic_title: task.id === 4 ? '日常记录' : null, pending_delivery: false, ...task,
  }));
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
    id: index + 1, at: ago(1560 - index), role: index % 2 ? 'cortana' : 'owner', topic: 1,
    text: index === 0 ? '最早的测试消息' : '归档对话样例 ' + (index + 1),
  }));
  history.push(
    { id: 55, at: ago(35), role: 'owner', topic: 1, text: '帮我回顾一下今天的记录。' },
    { id: 56, at: ago(34), role: 'cortana', topic: 1, text: '今天的笔记已经归档。还有两件事可以留到明天：核对备份和更新阅读清单。',
      tools: [{ name: 'memory_search', is_error: false }] },
    { id: 57, at: ago(17), role: 'cortana', topic: 2, source: 'task', text: '已完成本周备份检查。所有文件都已同步。' },
    { id: 58, at: ago(4), role: 'owner', topic: 1, text: '好，明天上午提醒我看阅读清单。' },
    { id: 59, at: ago(3), role: 'cortana', topic: 1, text: '已记下。我会在明天上午提醒你。' },
  );
  const transcript = Array.from({ length: 58 }, (_, index) => ({
    id: index + 1, at: ago(80 - index), kind: 'message', role: 'user', name: null,
    text: '历史记录 ' + (index + 1), is_error: false,
  }));
  transcript.push(
    { id: 59, at: ago(20), kind: 'anchor', role: null, name: 'topic', text: '{}', is_error: false },
    { id: 60, at: ago(12), kind: 'message', role: 'user', name: null, text: '我想核对本周的备份状态。', is_error: false },
    { id: 61, at: ago(11), kind: 'message', role: 'assistant', name: null, text: '备份 **已完成**，全部文件均已同步。', is_error: false },
    { id: 62, at: ago(10), kind: 'event', role: null, name: 'run', text: '{"status":"ok","steps":2}', is_error: false },
  );
  const names = ['desktop', 'cli', 'telegram:sample', 'cortana:task:4', 'cortana:dream'];
  const tapes = names.map((name, index) => ({
    name, entries: name === 'desktop' ? transcript.length : 3, first_at: ago(90), last_at: ago(10 + index),
  }));
  const entries = (tape) => tape === 'desktop' ? transcript : transcript.slice(-3).map((entry, index) => ({ ...entry, id: index + 1 }));
  const prompts = new Map();
  const timers = new Set();
  const queue = [];
  const active = new Map();
  const routed = new Map();
  const topics = new Map([
    [1, { id: 1, title: '日常记录', last_at: ago(3), dormant: false }],
    [2, { id: 2, title: '备份检查', last_at: ago(17), dormant: false }],
  ]);
  let nextTopic = 2;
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
    const turns = [...active.values()].map(({ id, topic }) => ({ turn: id, topic })).sort((a, b) => a.topic - b.topic);
    return { busy: !!turns.length, queued: queue.length, sleeping, tasks_running: tasks.filter((task) => task.running).length, turns };
  }

  function announce() {
    event('activity', activity());
  }

  function statusOf(id) {
    const { title, dormant, last_at } = topics.get(id);
    const turn = active.get(id)?.id ?? null;
    const queued = queue.filter((job) => job.topic === id).length;
    return { id, title, last_at, turn, queued, state: turn ? 'running' : queued ? 'queued' : dormant ? 'dormant' : 'idle' };
  }

  function save(role, text, topic, source) {
    const at = Date.now();
    history.push({ id: history.at(-1).id + 1, at, role, text, topic, ...(source ? { source } : {}) });
    return at;
  }

  function finish(turn, text = null, error = null, cancelled = false, reschedule = true) {
    if (active.get(turn.topic) !== turn) return;
    for (const [id, record] of prompts) {
      if (record.turn === turn) {
        prompts.delete(id);
        event('prompt_closed', { prompt_id: id, html: null });
      }
    }
    if (text) save('cortana', text, turn.topic);
    event('turn_finished', { turn: turn.id, topic: turn.topic, text, error, cancelled });
    active.delete(turn.topic);
    const topic = topics.get(turn.topic);
    topic.last_at = Date.now();
    event('topic', statusOf(turn.topic));
    if (text && topic.title === '新话题') later(() => {
      if (topic.title !== '新话题') return;
      topic.title = Array.from(turn.text.trim()).slice(0, 12).join('');
      event('topic', statusOf(turn.topic));
    }, 120);
    announce();
    if (reschedule) pump();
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
      topic: turn.topic, topic_title: topics.get(turn.topic).title,
      source: turn.text.includes('任务') ? { task: 4 } : { turn: turn.id },
    };
    prompts.set(prompt_id, { info, turn, multi, checked: false });
    event('prompt', info);
  }

  function interject(turn) {
    let index;
    while ((index = queue.findIndex(({ topic }) => topic === turn.topic)) !== -1 &&
      !/^\s*(?:\/|https?:\/\/\S*[?&](?:code|error)=)/.test(queue[index].text)) {
      const [message] = queue.splice(index, 1);
      save('owner', message.text, turn.topic);
      turn.interjections.add(message.id);
      event('interjected', { turn: turn.id, message_id: message.id, topic: turn.topic });
    }
    event('topic', statusOf(turn.topic));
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
    while (active.size < 3) {
      const index = queue.findIndex(({ topic }) => !active.has(topic));
      if (index < 0 || sleeping) return;
      const [turn] = queue.splice(index, 1);
      startTurn(turn);
    }
  }

  function startTurn(turn) {
    active.set(turn.topic, turn);
    save('owner', turn.text, turn.topic);
    event('turn_started', { turn: turn.id, topic: turn.topic });
    event('topic', statusOf(turn.topic));
    announce();
    if (turn.text === '模拟连接中断') {
      later(() => process.exit(9), 100);
      return;
    }
    if (turn.text === '模拟回复失败') {
      later(() => finish(turn, null, '测试回复失败。'), 160);
      return;
    }
    if (turn.text.includes('需要确认') || turn.text.includes('请选择选项')) {
      later(() => { if (active.get(turn.topic) === turn) newPrompt(turn, turn.text.includes('请选择选项')); }, 130);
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
    event('reasoning', { turn: turn.id, delta: '先核对已有笔记，再给出简短的结论。' });
    if (turn.text === '请等一下') {
      event('text', { turn: turn.id, delta: '正在处理，可以停止。' });
      return;
    }
    if (turn.text.startsWith('并行 ')) {
      event('text', { turn: turn.id, delta: `正在处理：${turn.text.slice(3)}（${topics.get(turn.topic).title}）` });
      later(() => {
        if (active.get(turn.topic) === turn) event('text', { turn: turn.id, delta: '，可以停止。' });
      }, 80);
      return;
    }
    event('tool_started', { turn: turn.id, call_id: 'memory-1', name: 'memory_search', arguments: '{"query":"备份"}' });
    later(() => {
      if (active.get(turn.topic) !== turn) return;
      event('tool_finished', { turn: turn.id, call_id: 'memory-1', name: 'memory_search', is_error: false, output: '找到一份备份笔记' });
      interject(turn);
      const text = '我找到了相关记录。';
      const at = save('cortana', text, turn.topic, 'reply');
      event('message', { kind: 'reply', turn: turn.id, text, topic: turn.topic, at });
      event('text', { turn: turn.id, delta: '已查到备份' });
      later(() => {
        if (active.get(turn.topic) !== turn) return;
        const end = '状态：**一切正常**。\n\n下次可以用下面的关键词继续查找。\n\n```text\n备份状态\n```';
        event('text', { turn: turn.id, delta: end });
        finish(turn, '已查到备份' + end);
        const taskText = '今天的工作记录已归档，明天需要跟进两项。';
        const taskAt = save('cortana', taskText, 1, 'task');
        event('message', { kind: 'task', task: 4, text: taskText, topic: 1, at: taskAt });
        event('message', { kind: 'notice', topic: turn.topic, text: '笔记服务器的目录缓存已刷新。', at: Date.now() });
      }, 650);
    }, 440);
  }

  function newestTopic() {
    return [...topics.values()].filter((topic) => !topic.dormant).sort((a, b) => b.last_at - a.last_at)[0].id;
  }

  function resolveTopic(target) {
    if (target === 'new') {
      const id = ++nextTopic;
      topics.set(id, { id, title: '新话题', last_at: Date.now(), dormant: false });
      return id;
    }
    if (target === 'auto' || target === undefined) return newestTopic();
    if (!topics.has(target)) throw new Error(`Unknown topic ${target}`);
    return target;
  }

  function enqueue(id, text, topic, how) {
    const turn = { id, text, topic, interjections: new Set() };
    const info = topics.get(topic);
    info.last_at = Date.now();
    info.dormant = false;
    if (how !== 'command') routed.set(id, turn);
    event('routed', { message_id: id, topic, title: info.title, how });
    queue.push(turn);
    event('topic', statusOf(topic));
    announce();
    pump();
  }

  const handlers = {
    send(params) {
      if (typeof params?.text !== 'string' || !params.text.trim() || typeof params.message_id !== 'string') throw new Error('消息不能为空。');
      if (params.text.startsWith('fake channels ')) {
        const { state, ...options } = JSON.parse(params.text.slice('fake channels '.length));
        channelState(state, options);
        return {};
      }
      const command = params.text.trimStart().startsWith('/');
      const target = command && params.topic === 'new' ? 'auto' : params.topic;
      const topic = resolveTopic(target);
      enqueue(params.message_id, params.text, topic, command ? 'command' : target === 'auto' || target === undefined ? 'auto' : 'explicit');
      return {};
    },
    stop({ turn, topic } = {}) {
      if (turn !== undefined && topic !== undefined) throw new Error('Invalid params: supply turn or topic');
      const matches = (job) => (turn === undefined || turn === job.id) && (topic === undefined || topic === job.topic);
      const cancelled = queue.filter(matches);
      for (const job of cancelled) queue.splice(queue.indexOf(job), 1);
      const running = [...active.values()].filter(matches);
      for (const job of cancelled) {
        event('turn_finished', { turn: job.id, topic: job.topic, text: null, error: null, cancelled: true });
        event('topic', statusOf(job.topic));
      }
      for (const job of running) finish(job, null, null, true, false);
      announce();
      pump();
      return { stopped: [...cancelled, ...running].map(({ id }) => id).sort() };
    },
    topics({ include_dormant = false } = {}) {
      return { topics: [...topics.keys()].map(statusOf).filter(({ state }) => include_dormant || state !== 'dormant')
        .sort((a, b) => b.last_at - a.last_at || a.id - b.id) };
    },
    retopic({ message_id, topic: target } = {}) {
      const original = routed.get(message_id);
      if (!original) throw new Error('Unknown routed message');
      if (target === undefined || target === 'auto') throw new Error('Invalid params: supply a topic ID or new');
      const topic = resolveTopic(target);
      if (topic !== original.topic) {
        const queued = queue.indexOf(original);
        if (queued >= 0) queue.splice(queued, 1);
        const running = active.get(original.topic);
        if (running === original || running?.interjections.has(message_id)) finish(running, null, null, true, false);
        event('topic', statusOf(original.topic));
        enqueue(message_id, original.text, topic, 'moved');
      }
      return { topic, title: topics.get(topic).title };
    },
    history({ before, limit = 50, topic } = {}) {
      if (topic !== undefined && !topics.has(topic)) throw new Error(`Unknown topic ${topic}`);
      const eligible = history.filter((item) => (before == null || item.id < before) && (topic == null || item.topic === topic));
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
    claude_sessions: () => ({ enabled: true, sessions }),
    mcp_status: ({ topic } = {}) => {
      if (topic !== undefined && !topics.has(topic)) throw new Error(`Unknown topic ${topic}`);
      return { enabled: true, configured: servers.length, enabled_servers: servers.length, servers,
        mounted: [(topic ?? newestTopic()) === 2 ? 'notes__backup_status' : 'notes__find_note'], approvals, sites };
    },
    mcp_revoke(params) {
      const removed = [...approvals, ...sites].filter((key) => params.all === true || params.key === key);
      approvals = approvals.filter((key) => !removed.includes(key));
      sites = sites.filter((key) => !removed.includes(key));
      return { removed };
    },
    mcp_prompts: ({ server } = {}) => ({ prompts: catalog.filter((prompt) => !server || prompt.server === server) }),
    tapes: () => ({ tapes }),
    transcript_search({ query, tape, limit = 50 } = {}) {
      const words = query.toLowerCase().split(/\s+/).filter(Boolean);
      const hits = (tape ? [tape] : names).flatMap((name) => entries(name)
        .filter((entry) => words.every((word) => entry.text.toLowerCase().includes(word)))
        .map(({ id, at, role, name: tool, text }) => ({ tape: name, id, at, role, name: tool, text: text.slice(0, 300) })));
      return { hits: hits.sort((a, b) => b.at - a.at).slice(0, limit) };
    },
    transcript_read({ tape, from, limit = 50 } = {}) {
      const all = entries(tape);
      const tail = from == null ? all : all.filter((entry) => entry.id >= from);
      return {
        entries: from == null ? tail.slice(-limit) : tail.slice(0, limit),
        more_before: from == null ? tail.length > limit : all.some((entry) => entry.id < from),
        more_after: from != null && tail.length > limit,
      };
    },
  };

  writeFileSync(join(data, 'fake-backend.pid'), String(process.pid));
  if (process.env.CORTANA_FAKE_WORKER === '1') {
    // Deliberately leaves a worker in the backend's process group for the shutdown test.
    const worker = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { stdio: 'ignore' });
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
