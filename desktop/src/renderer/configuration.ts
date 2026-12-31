import { isWindows } from './platform';
import type { ConfigEdit, ConfigTable, ConfigValue } from '../shared/desktop.js';
import type { Channels, CodeAgentId, Status } from '../shared/protocol.js';
import type { IconName } from './components';

export const codeAgents = [
  { id: 'claude_code', label: 'Claude Code', command: 'claude', resume: 'claude --resume',
    approvalHelp: '自动时，Cortana 审批权限和计划，并将需要你决定的问题转交给你。' },
  { id: 'codex', label: 'Codex', command: 'codex', resume: 'codex resume',
    approvalHelp: '权限仅对单次请求生效。自动时，Cortana 按本机路径与命令规则审核，并将需要你决定的问题转交给你。' },
  { id: 'dsh', label: 'DeepSeek Harness', command: 'dsh', resume: '',
    approvalHelp: 'Harness 以只读模式启动。每次授权只对当前操作生效。自动时由 Cortana 审核，需要你决定的操作会显示确认卡片。' },
] as const satisfies readonly { id: CodeAgentId; label: string; command: string; resume: string; approvalHelp: string }[];
type AgentSpec = typeof codeAgents[number];

export function agentSelection(data: ConfigTable) {
  const configured = valueAt(data, ['code_agent', 'default']);
  const preferred = codeAgents.find((item) => item.id === configured) ?? codeAgents[0];
  const effective = isTable(data[preferred.id]) ? preferred : codeAgents.find((item) => isTable(data[item.id]));
  const detail = !effective ? '尚未启用编码代理。启用后才能创建编程会话。'
    : preferred !== effective ? preferred.label + ' 未启用，自动回退到 ' + effective.label + '。'
    : '当前默认使用 ' + effective.label + '。';
  return { effective, detail };
}

export function codeAgentSummary(features: Status['features']) {
  const active = features.code_agent;
  const enabled = active ? active.agents.filter((a) => a.enabled) : codeAgents.filter((a) => features[a.id]);
  const selected = active ? active.default : enabled[0]?.id;
  return enabled.toSorted((a, b) => Number(b.id === selected) - Number(a.id === selected))
    .map((a) => a.label + (a.id === selected ? '（默认）' : '')).join('、') || '未启用';
}

export const categories = [
  { key: 'general', title: '通用', icon: 'desktop', keywords: '外观 主题 桌面通知 快捷键 登录 退出 状态 日志 配置文件 全局 Bypass bypass 免审批 自动批准 授权' },
  { key: 'permissions', title: '系统权限', icon: 'shield', keywords: 'Mac macOS Peekaboo 辅助功能 无障碍 设备控制与数据访问 录屏 屏幕录制 录屏与系统录音 授权 隐私与安全 Accessibility Screen Recording' },
  { key: 'assistant', title: '对话与记忆', icon: 'chat', keywords: '角色 指令 人设 时区 步数 时长 数据目录' },
  { key: 'model', title: '主模型', icon: 'model', keywords: 'OpenAI API 访问密钥 附加参数 推理' },
  { key: 'topic', title: '上下文与压缩', icon: 'layers', keywords: '上下文 摘要 预算 压缩 token' },
  { key: 'files', title: '文件读写', icon: 'folder', keywords: '权限 审批 允许 询问 图片' },
  { key: 'shell', title: 'Shell', icon: 'terminal', keywords: '命令 终端 权限 执行 环境变量 自动审批' },
  { key: 'code_agent', title: 'Code Agent', icon: 'code', keywords: '编程 编码 代理 默认 Claude Code Codex DeepSeek Harness DSH LayerFS layerfs 工作区 快照 分叉 CoW 隔离 挂载 命令 启动参数 审批' },
  { key: 'mcp', title: 'MCP 服务器', icon: 'mcp', keywords: '工具 接入 授权 OAuth 连接 服务器' },
  { key: 'channels', title: 'Telegram 与飞书', icon: 'channels', keywords: '通道 机器人 token 白名单 lark 轮询 代答 附件' },
] as const satisfies readonly { key: string; title: string; icon: IconName; keywords: string }[];

export type Category = typeof categories[number]['key'];
export type SettingsPage = Exclude<Category, 'channels'>;
export type SettingsTarget = { page: Category; agent?: string; server?: string; field?: string };
export type Field = {
  key: string; label: string;
  kind: 'text' | 'prompt' | 'number' | 'switch' | 'select' | 'secret' | 'list' | 'pairs' | 'extra';
  help?: string; hint?: string; min?: number; enabled?: boolean; options?: [string, string][];
};
export type Group = { title: string; detail?: string; path: string[]; fields: Field[] };

const text = (key: string, label: string, hint?: string, help?: string): Field => ({ key, label, kind: 'text', help, hint });
const number = (key: string, label: string, hint: string, min = 0, help?: string): Field => ({ key, label, kind: 'number', min, hint, help });
const toggle = (key: string, label: string, enabled: boolean, help?: string): Field => ({ key, label, kind: 'switch', enabled, help });
const select = (key: string, label: string, options: [string, string][], help?: string): Field => ({ key, label, kind: 'select', options, help });
const list = (key: string, label: string, hint: string, help?: string): Field => ({ key, label, kind: 'list', hint, help });
const key: Field = { key: 'api_key', label: 'API 密钥', kind: 'secret' };
const extra: Field = { key: 'extra', label: '附加参数', kind: 'extra', help: '按原样加入模型请求，可设置 temperature、max_tokens 等。' };
const env: Field = { key: 'env', label: '环境变量', kind: 'pairs', help: '支持 ${VAR} 和 ${VAR:-默认值}。保存后仅显示名称。' };
const args = list('args', '命令行参数', '输入单个参数', '每行一个参数，按列表顺序传入。');
const approval = select('approval', '审批方式', [['', '自动判断'], ['ask', '每次询问'], ['allow', '直接允许']]);
const judge = [
  select('provider', '服务商', [['', '自动选择'], ['openai', 'OpenAI 兼容'], ['typesafe', 'TypeSafe']]),
  text('model', '模型名称', '沿用主模型'),
  text('base_url', '接口地址', '沿用主模型'),
  { ...key, help: 'OpenAI 兼容服务在地址相同时可沿用主模型密钥。' },
];

export const groups: Record<Exclude<SettingsPage, 'general' | 'permissions'>, Group[]> = {
  assistant: [
    { title: '角色设定', path: [], fields: [
      { key: 'system_prompt', label: '系统提示词', kind: 'prompt', help: '决定 Cortana 理解请求和回应你的方式。' },
    ] },
    { title: '对话与记忆', path: [], fields: [
      text('timezone', '时区', '+00:00', '固定 UTC 偏移，例如 +08:00。'),
      number('max_steps', '每次回复或任务的步数上限', '不限', 0, '填 0 表示不限，也可设为 2 或更大。'),
      number('sleep.idle_minutes', '自动整理记忆前的空闲时间（分钟）', '30', 0, '填 0 关闭自动整理。'),
    ] },
    { title: '存储位置', path: [], fields: [
      text('data_dir', '数据目录', '与配置文件同一目录', '相对路径从配置文件所在目录算起。更改后不会搬移原有数据。'),
    ] },
  ],
  model: [
    { title: '模型服务', path: ['model'], detail: '使用支持 OpenAI Chat Completions 的服务。', fields: [
      text('name', '主模型名称', '服务商提供的模型 ID'),
      text('base_url', '接口地址', 'https://api.openai.com/v1'),
      key,
      toggle('echo_reasoning', '回传推理内容', false, '服务商要求在后续请求中附上推理内容时开启。'),
    ] },
    { title: '请求参数', path: ['model'], fields: [extra] },
  ],
  topic: [
    { title: '上下文', path: ['topic'], detail: '上下文路由始终复用主模型，移除推理参数并关闭推理回传，结合最近多轮对话和时间线判断新消息应延续哪段对话。', fields: [
      number('context_tokens', '上下文预算（Token）', '64000', 1, '达到预算时自动压缩较早的内容。'),
    ] },
    { title: '上下文压缩', path: ['topic', 'compact'], detail: '默认复用主模型，移除推理参数。', fields: [
      text('model', '压缩模型名称', '沿用主模型'), text('base_url', '压缩接口地址', '沿用主模型'),
      { ...key, label: '压缩 API 密钥' }, number('timeout_secs', '压缩超时（秒）', '60', 1), extra,
    ] },
  ],
  files: [
    { title: '本机文件', path: ['files'], fields: [
      toggle('enabled', '启用文件读写', true),
      { ...approval, help: '自动判断时，普通本地读写直接允许。敏感凭据仍需确认。' },
      number('max_images', '每次最多附加的图片数', '3'),
    ] },
    { title: '路径规则', path: ['files'], detail: '使用绝对路径或 ~/ 开头的路径。以 /** 结尾可匹配目录及其子目录。', fields: [
      list('allow', '允许的路径', '~/Documents/**'), list('ask', '总是询问的路径', '~/Documents/private.txt'),
    ] },
  ],
  shell: isWindows ? [
    { title: '命令执行', path: ['shell'], detail: '以你的 Windows 账户运行命令。默认逐条确认，规则只匹配完整命令。', fields: [
      select('powershell', 'PowerShell 版本', [['', '自动（优先使用 7）'], ['7', 'PowerShell 7'], ['5.1', 'Windows PowerShell 5.1']],
        '自动模式下找不到 PowerShell 7 时使用 5.1。指定版本后不会自动切换。'),
      select('approval', '审批方式', [['', '默认（每次询问）'], ['ask', '每次询问'], ['allow', '直接允许']]),
      list('allow', '允许的命令', 'git status'), list('ask', '总是询问的命令', 'git push'),
    ] },
    { title: '执行环境', path: ['shell'], fields: [env] },
  ] : [
    { title: '命令审批', path: ['shell'], detail: 'Shell 可使用你的本机账户运行命令。规则支持完整命令或以空格和 * 结尾的前缀。', fields: [
      approval, list('allow', '允许的命令', 'cargo *'), list('ask', '总是询问的命令', 'git push *'),
    ] },
    { title: '自动审批模型', path: ['shell'], detail: '用于自动判断命令能否执行，默认复用主模型。', fields: judge },
    { title: '执行环境', path: ['shell'], fields: [env] },
  ],
  code_agent: [
    { title: '默认 Code Agent', path: ['code_agent'], fields: [
      select('default', '默认 Code Agent', [['', '自动（默认 Claude Code）'], ...codeAgents.map((a): [string, string] => [a.id, a.label])],
        '用于未点名代理的新编程会话。已有会话继续使用原代理。'),
    ] },
  ],
  mcp: [
    { title: '默认限制', path: ['mcp'], fields: [
      number('call_timeout_seconds', '单次调用超时（秒）', '300', 1),
      number('idle_minutes', '空闲后断开（分钟）', '10', 0, '填 0 保持连接。'),
      number('max_result_chars', '工具结果字符上限', '20000', 1),
      number('max_images', '工具结果图片上限', '3', 0, '填 0 关闭图片保存和附加。'),
      number('max_mounted', '每个上下文最多挂载工具数', '16', 1),
    ] },
  ],
};

export function agentGroups(item: AgentSpec): Group[] {
  return [{
    title: '本机 ' + item.label, path: [item.id], detail: item.id === 'dsh'
      ? '使用本机 DeepSeek Harness 的 ACP 接口处理后台任务。自动附加 --profile acp，模型和登录由 Harness 管理。'
      : '使用本机已登录的 ' + item.label + ' 处理后台编程任务。',
    fields: [
      text('command', '启动命令', item.command, '留空时使用 PATH 中的 ' + item.command + '。'), args,
      select('approval', '审批方式', [['', '自动（由 Cortana 审批）'], ['ask', '每次询问我']], item.approvalHelp),
    ],
  }];
}

export const layerfsPathFields: Group = {
  title: 'LayerFS 命令与目录',
  path: ['code_agent', 'layerfs'],
  fields: [
    text('command', 'LayerFS 命令', 'layerfs', '留空时使用 PATH 中的 layerfs。'),
    text('root', '数据仓库目录', '<data_dir>/layerfs/store', '留空时保存在数据目录下的 layerfs/store，受 Cortana 文件保护。'),
    text('mount_root', '工作区挂载目录', isWindows ? '当前平台不支持本机挂载' : '~/Library/Caches/Cortana/layerfs-mounts',
      '必须位于数据目录之外，避免与 Cortana 受保护数据重叠。'),
  ],
};

export function serverGroups(name: string, server: ConfigTable): Group[] {
  const path = ['mcp', 'servers', name];
  const http = server.type === 'http' || server.type === 'streamable-http';
  return [
    { title: '连接', path, fields: [
      toggle('enabled', '启用服务器', true), text('description', '用途说明', '告诉 Cortana 何时使用它'),
      select('type', '连接方式', [['stdio', '本机进程 · stdio'], ['http', '远程服务 · HTTP']]),
      ...(!http ? [
        text('command', '启动命令', '可执行文件路径或命令名'), args, text('cwd', '工作目录', '沿用当前目录'), env,
      ] : [
        text('url', '服务器地址', 'https://example.org/mcp'),
        select('auth', '身份验证', [['', '无需登录或使用请求头'], ['oauth', 'OAuth']]),
        ...(server.auth === 'oauth' ? [
          text('client_id', '客户端 ID', '动态注册'), text('redirect_uri', '授权回调地址', '使用本机回调'),
        ] : []),
        { key: 'headers', label: '请求头', kind: 'pairs' as const, help: '支持环境变量引用。OAuth 会自行设置 Authorization。' },
      ]),
    ] },
    { title: '工具与资源', path, fields: [
      list('include', '仅包含的工具', '工具名称或匹配规则'), list('exclude', '排除的工具', '工具名称或匹配规则'),
      number('max_tools', '工具数量上限', '100', 1), list('always_load', '常驻工具', '工具名称'),
      toggle('mount', '允许按上下文挂载', false), toggle('resources', '可读取资源', true), toggle('prompts', '可使用提示词', true),
    ] },
    { title: '权限', path, fields: [
      select('approval', '默认审批方式', [['', '询问'], ['allow', '允许']]),
      toggle('trust_read_only', '信任只读工具', true, '仅限未标记为可访问开放网络的只读工具。'),
      toggle('sites', '按网站授权', false, '适用于浏览器工具。'),
      list('allow', '允许的工具', '工具名称或匹配规则'), list('ask', '总是询问的工具', '工具名称或匹配规则'),
    ] },
    { title: '连接限制', path, fields: [
      number('startup_timeout_seconds', '启动超时（秒）', '30', 1),
      number('call_timeout_seconds', '单次调用超时（秒）', '沿用默认限制', 1),
      number('idle_minutes', '空闲后断开（分钟）', '沿用默认限制', 0, '填 0 保持连接。'),
    ] },
  ];
}

export const isTable = (value: ConfigValue | undefined): value is ConfigTable =>
  typeof value === 'object' && !!value && !Array.isArray(value);

export function valueAt(data: ConfigTable, path: string[]): ConfigValue | undefined {
  let value: ConfigValue = data;
  for (const key of path) {
    if (!isTable(value) || !Object.hasOwn(value, key)) return undefined;
    value = value[key];
  }
  return value;
}

export function tableAt(data: ConfigTable, path: string[]): ConfigTable {
  const value = valueAt(data, path);
  return isTable(value) ? value : {};
}

export function withField(data: ConfigTable, [key, ...rest]: string[], value: ConfigValue | undefined): ConfigTable {
  const next = { ...data };
  if (rest.length) {
    const child = withField(tableAt(data, [key]), rest, value);
    return { ...data, [key]: child };
  }
  if (value === undefined) delete next[key];
  else return { ...data, [key]: value };
  return next;
}

export function fieldPath(group: Group, field: Field, original: ConfigTable) {
  const legacy = field.key === 'model' && group.path.length === 1 && group.path[0] === 'shell'
    && valueAt(original, [...group.path, 'judge_model']) !== undefined;
  return [...group.path, ...(legacy ? ['judge_model'] : field.key.split('.'))];
}

/** An empty table enables these tools. Removing the table disables them. */
export const isOptionalSection = (name: string) => ['shell', 'mcp'].includes(name) || codeAgents.some((a) => a.id === name);

/** Compare literal fields, never fill missing values from effective defaults.
 * Per-key patches let the Rust editor keep secret values out of the renderer. */
export function settingsChanges(original: ConfigTable, draft: ConfigTable, prefix: string[] = []): ConfigEdit[] {
  const changes: ConfigEdit[] = [];
  for (const name of new Set([...Object.keys(original), ...Object.keys(draft)])) {
    const before = valueAt(original, [name]);
    const after = valueAt(draft, [name]);
    if (before === after) continue;
    const path = [...prefix, name];
    if (isTable(after) && (isTable(before) || before === undefined) && !(prefix[0] !== 'mcp' && prefix.at(-1) === 'extra')) {
      if (!before && !prefix.length && isOptionalSection(name)) {
        changes.push({ path, value: {} });
      }
      changes.push(...settingsChanges(before ?? {}, after, path));
    } else if (JSON.stringify(before) !== JSON.stringify(after)) {
      changes.push({ path, value: after ?? null });
    }
  }
  return changes;
}

export function nameIssue(name: string, servers: ConfigTable) {
  if (!/^[a-zA-Z0-9_-]{1,32}$/.test(name) || name.includes('__') || name.endsWith('_')) {
    return '名称需为 1 至 32 个英文字母、数字、连字符或下划线，不能包含连续下划线或以下划线结尾。';
  }
  if (Object.hasOwn(servers, name)) return '已有同名服务器。';
}

export function fieldIssue(field: Field, value: ConfigValue | undefined): string | undefined {
  if (field.key === 'name' && (typeof value !== 'string' || !value.trim())) return '请填写主模型名称。';
  if (value === undefined || value === null) return;
  if (field.key === 'default' && !codeAgents.some((a) => a.id === value)) return '请选择有效的 Code Agent。';
  if (field.key === 'command' && typeof value === 'string' && !value.trim()) {
    return codeAgents.some((a) => a.command === field.hint) || field.hint === 'layerfs'
      ? '请填写启动命令，或清空以使用默认命令。'
      : '请填写启动命令。';
  }
  if ((field.key === 'root' || field.key === 'mount_root') && typeof value === 'string' && !value.trim()) {
    return '请填写目录路径，或清空以使用默认路径。';
  }
  if (field.kind === 'list' && field.key !== 'args' && Array.isArray(value) && value.some((s) => typeof s !== 'string' || !s.trim())) {
    return '请填写或移除空白项。';
  }
  if (field.kind === 'number') {
    if (typeof value !== 'number' || !Number.isSafeInteger(value) || value < (field.min ?? 0)) {
      return '请填写不小于 ' + (field.min ?? 0) + ' 的整数。';
    }
    if (field.key === 'max_steps' && value === 1) return '请填写 0 或至少 2 步。';
  }
  if (field.key === 'timezone' && !/^[+-](?:0\d|1[0-3]):[0-5]\d$|^[+-]14:00$/.test(String(value))) {
    return '请填写 -14:00 到 +14:00 之间的 UTC 偏移。';
  }
  if (field.key === 'base_url' && typeof value === 'string') {
    try {
      const url = new URL(value);
      if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password || url.search || url.hash) throw new Error();
    } catch { return '请填写 HTTP 或 HTTPS 地址，不要包含账号、密码、查询参数或片段。'; }
  }
  if (field.key === 'extra' && isTable(value) && ['model', 'messages', 'tools', 'stream'].some((k) => Object.hasOwn(value, k))) {
    return 'model、messages、tools 和 stream 由 Cortana 管理。';
  }
}

export function firstIssue(draft: ConfigTable, original: ConfigTable) {
  const check = (page: SettingsPage, items: Group[], server?: string, agent?: string) => {
    for (const group of items) {
      for (const field of group.fields) {
        const path = fieldPath(group, field, original);
        const value = valueAt(draft, path);
        const issue = fieldIssue(field, value);
        if (issue) return { page, server, agent, path, issue: field.label + ' · ' + issue };
      }
    }
  };
  for (const [page, entries] of Object.entries(groups)) {
    const issue = check(page as SettingsPage, entries);
    if (issue) return issue;
  }
  for (const item of codeAgents) {
    if (!isTable(draft[item.id])) continue;
    const issue = check('code_agent', agentGroups(item), undefined, item.id);
    if (issue) return issue;
  }
  if (isTable(valueAt(draft, ['code_agent', 'layerfs']))) {
    const issue = check('code_agent', [layerfsPathFields]);
    if (issue) return issue;
  }
  for (const [server, data] of Object.entries(tableAt(draft, ['mcp', 'servers']))) {
    if (!isTable(data) || data.enabled === false) continue;
    const path = ['mcp', 'servers', server];
    const http = data.type === 'http' || data.type === 'streamable-http';
    const field = http ? 'url' : 'command';
    const target = data[field];
    if (target !== null && (typeof target !== 'string' || !target.trim())) {
      return { page: 'mcp' as const, server, path: [...path, field], issue: http ? '请填写服务器地址。' : '请填写启动命令。' };
    }
    const issue = check('mcp', serverGroups(server, data), server);
    if (issue) return issue;
  }
}

export function matchingSettings(query: string, data: ConfigTable, channels?: Channels | null) {
  const needle = query.toLowerCase().trim();
  const hits: (SettingsTarget & { title: string; section?: string })[] = [];
  if (!needle) return hits;
  const matches = (text: string) => text.toLowerCase().includes(needle);
  // Agent targets remain searchable before their optional sections exist.
  for (const item of codeAgents) {
    const target = { page: 'code_agent', agent: item.id } as const;
    if (matches(item.label) || matches(item.id)) hits.push({ ...target, title: item.label });
    for (const group of agentGroups(item)) {
      for (const field of group.fields) {
        const path = fieldPath(group, field, data).join('.');
        if (matches(path) || matches(field.label) || matches(item.label + ' ' + field.label)) {
          hits.push({ ...target, title: field.label, field: path, section: item.label });
        }
      }
    }
  }
  for (const channel of channels?.channels ?? []) {
    for (const field of channel.fields) {
      const key = channel.name + '.' + field.key;
      if (matches(key) || matches(field.label)) {
        hits.push({ page: 'channels', title: field.label, section: channel.label, field: key });
      }
    }
  }
  if (matches('layerfs code_agent.layerfs code_agent.layerfs.enabled 工作区 隔离 分叉 快照 回退 cow')) {
    hits.push({ page: 'code_agent', title: 'LayerFS 工作区', field: 'code_agent.layerfs.enabled', section: 'Code Agent' });
  }
  for (const field of layerfsPathFields.fields) {
    const path = [...layerfsPathFields.path, field.key].join('.');
    if (matches([field.label, field.key, path, 'layerfs ' + field.label].join(' '))) {
      hits.push({ page: 'code_agent', title: field.label, field: path, section: 'LayerFS' });
    }
  }
  if (matches('bypass 全局 bypass 自动批准 免审批 全局授权')) {
    hits.push({ page: 'general', title: '全局 Bypass', field: 'bypass', section: '通用' });
  }
  for (const item of categories) {
    const { key: page, title, keywords } = item;
    if (isWindows && page === 'permissions') continue;
    if (page !== 'channels' || channels) {
      if (matches([page, title, keywords].join(' '))) hits.push({ page, title });
    }
    if (page === 'general' || page === 'permissions' || page === 'channels') continue;
    for (const group of groups[page]) {
      for (const field of group.fields) {
        const path = fieldPath(group, field, data).join('.');
        if (matches([group.title, field.label, field.key, path, field.help ?? ''].join(' '))) {
          hits.push({ page, title: field.label, field: path });
        }
      }
    }
  }
  for (const [name, server] of Object.entries(tableAt(data, ['mcp', 'servers']))) {
    if (!isTable(server)) continue;
    if (matches([name, server.description].join(' '))) hits.push({ page: 'mcp', title: name, server: name });
    for (const group of serverGroups(name, server)) {
      for (const field of group.fields) {
        if (matches(field.label + ' ' + field.key)) {
          hits.push({ page: 'mcp', title: field.label, field: [...group.path, field.key].join('.'), server: name, section: name });
        }
      }
    }
  }
  if (['默认', 'default', '默认 code agent'].includes(needle)) {
    hits.sort((a, b) => Number(b.field === 'code_agent.default') - Number(a.field === 'code_agent.default'));
  }
  return hits;
}
