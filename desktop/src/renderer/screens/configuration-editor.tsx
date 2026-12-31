import { isWindows, localOffset, commandKey, shortcut } from '../platform';
import {
  useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ComponentProps, type RefObject,
} from 'react';
import type { ConfigEdit, ConfigSnapshot, ConfigTable, ConfigValue } from '../../shared/desktop.js';
import type { Channels, LayerfsStatus } from '../../shared/protocol.js';
import { api } from '../api';
import { Badge, Confirm, ErrorLine, HeaderActions, Icon, type Notify } from '../components';
import {
  agentGroups, agentSelection, categories, codeAgents, firstIssue, groups, isOptionalSection, isTable, layerfsPathFields, matchingSettings, nameIssue, serverGroups,
  settingsChanges, tableAt, valueAt, withField, type SettingsPage, type SettingsTarget,
} from '../configuration';
import { GeneralSettings } from './settings';
import { PermissionGuide } from './permissions';
import { EditDialog, FieldGroups } from './setting-fields';

const serverPath = ['mcp', 'servers'];
type Confirmation = { title: string; message: string; action: string; proceed: () => void };
export type LeaveSettings = (leave: () => void) => void;

function ServerNameDialog({ initial, servers, close, save }: {
  initial?: string; servers: ConfigTable; close: () => void; save: (name: string, type: string) => void;
}) {
  const [name, setName] = useState(initial ?? '');
  const [type, setType] = useState('stdio');
  const [error, setError] = useState('');
  const apply = () => {
    const id = name.trim();
    if (initial === id) return close();
    const error = nameIssue(id, servers);
    if (error) return setError(error);
    save(id, type);
  };
  return <EditDialog title={initial ? '重命名服务器' : '添加 MCP 服务器'} onCancel={close} onApply={apply}
    action={initial ? '重命名' : '下一步'}>
    <label>服务器名称<input autoFocus value={name} spellCheck={false} placeholder="例如 notes"
      onChange={(e) => { setName(e.target.value); setError(''); }} /></label>
    {!initial && <label>连接方式<select value={type} onChange={(e) => setType(e.target.value)}>
      <option value="stdio">本机进程 · stdio</option><option value="http">远程服务 · HTTP</option>
    </select></label>}
    <p className="meta">{initial ? '工具名称会随服务器名改变。原有授权和登录信息不会迁移。' : '用英文字母、数字、连字符或下划线命名。'}</p>
    <ErrorLine>{error}</ErrorLine>
  </EditDialog>;
}

function ServerList({ servers, open, add }: { servers: ConfigTable; open: (name: string) => void; add: () => void }) {
  const [query, setQuery] = useState('');
  const names = Object.keys(servers);
  const visible = names.filter((name) => name.toLowerCase().includes(query.trim().toLowerCase()));
  return <section className="surface config-group">
    <header className="row-heading"><h3 className="grow">服务器{names.length ? ' · ' + names.length : ''}</h3>
      <button className="button" onClick={add}><Icon name="plus" />添加服务器</button>
    </header>
    {names.length > 5 && <label className="search-input">
      <Icon name="search" /><input type="search" aria-label="筛选服务器" placeholder="筛选服务器"
        value={query} onChange={(e) => setQuery(e.target.value)} />
    </label>}
    {visible.length ? visible.map((name) => {
      const item = tableAt(servers, [name]);
      const http = item.type === 'http' || item.type === 'streamable-http';
      return <button className="config-server" key={name} onClick={() => open(name)} aria-label={'配置服务器 ' + name}>
        <span className="item-icon"><Icon name={http ? 'mcp' : 'terminal'} /></span>
        <span className="grow"><strong>{name}</strong><span className="meta">{http ? 'HTTP' : 'stdio'}
          {typeof item.description === 'string' && ' · ' + item.description}</span></span>
        {item.enabled === false && <Badge>已停用</Badge>}<Icon name="down" />
      </button>;
    }) : <p className="meta">{names.length ? '没有匹配的服务器。' : '连接本机进程或远程 HTTP 服务。'}</p>}
  </section>;
}

function CodeAgentList({ draft, original, open }: {
  draft: ConfigTable; original: ConfigTable; open: (id: string) => void;
}) {
  const { effective } = agentSelection(draft);
  return <section className="surface config-group" aria-label="编码代理">
    <header><h3>编码代理</h3></header>
    {codeAgents.map((item) => {
      const enabled = isTable(draft[item.id]);
      const settings = tableAt(enabled ? draft : original, [item.id]);
      const command = typeof settings.command === 'string' && settings.command || item.command;
      const approval = settings.approval === 'ask' ? '每次询问我' : '自动审批';
      return <button className="config-server" key={item.id} onClick={() => open(item.id)} aria-label={'配置 ' + item.label}>
        <span className="item-icon"><Icon name="code" /></span>
        <span className="grow"><strong>{item.label}</strong><span className="meta">{command} · {approval}</span></span>
        {effective === item && <Badge tone="accent">默认</Badge>}
        <Badge>{enabled ? '已启用' : isTable(original[item.id]) ? '待停用' : '未启用'}</Badge>
        <Icon name="down" />
      </button>;
    })}
  </section>;
}

function LayerfsSection({ section, status, requestedField, restartPending }: {
  section: { data: ConfigTable; original: ConfigTable; change: (path: string[], value: ConfigValue | undefined) => void; defaultPrompt: string };
  status?: LayerfsStatus; requestedField?: string; restartPending: boolean;
}) {
  const draftLayerfs = tableAt(section.data, ['code_agent', 'layerfs']);
  const origLayerfs = tableAt(section.original, ['code_agent', 'layerfs']);
  const enabled = draftLayerfs.enabled === true;
  const saved = origLayerfs.enabled === true;
  const active = status?.enabled === true;
  const enabledDirty = enabled !== saved;
  const pathsDirty = layerfsPathFields.fields.some(({ key }) => draftLayerfs[key] !== origLayerfs[key]);
  const enabledPendingRestart = status !== undefined && saved !== active;
  const depMissing = status !== undefined && !status.available;
  const depAttention = depMissing && (enabled || saved || active);
  const cardState = depAttention ? 'warning' : enabled || saved || active ? 'active' : undefined;
  const onTone = depMissing ? 'warning' : 'accent';
  const changeTone = depAttention ? 'warning' : 'accent';
  let badge: { text: string; tone: '' | 'accent' | 'warning' | 'danger' };
  if (enabledDirty) {
    badge = { text: enabled ? '待保存开启' : '待保存关闭', tone: enabled ? onTone : '' };
  } else if (pathsDirty) {
    badge = { text: '待保存更改', tone: changeTone };
  } else if (enabledPendingRestart) {
    badge = { text: saved ? '已保存开启 · 重启后端后生效' : '已保存关闭 · 重启后端后生效', tone: saved ? onTone : '' };
  } else if (restartPending) {
    badge = { text: '已保存更改 · 重启后端后生效', tone: changeTone };
  } else if (active) {
    badge = { text: '当前后端已开启', tone: onTone };
  } else {
    badge = { text: '已关闭（默认）', tone: '' };
  }

  const hasCustomPaths = layerfsPathFields.fields.some(({ key }) => typeof draftLayerfs[key] === 'string' && draftLayerfs[key] !== '');
  const targetedPath = layerfsPathFields.fields.some(({ key }) => requestedField === 'code_agent.layerfs.' + key);
  const [pathsOpen, setPathsOpen] = useState(hasCustomPaths || targetedPath || (enabled && depMissing));
  useLayoutEffect(() => {
    if (targetedPath || (enabled && depMissing)) setPathsOpen(true);
  }, [targetedPath, requestedField, enabled, depMissing]);
  const toggleEnabled = (checked: boolean) => {
    const origRaw = valueAt(section.original, ['code_agent', 'layerfs', 'enabled']);
    section.change(['code_agent', 'layerfs', 'enabled'], origRaw === undefined && !checked ? undefined : checked);
  };

  return <section className="surface config-group layerfs-settings" aria-label="LayerFS" data-state={cardState}>
    <header className="row-heading card-header">
      <span className="item-icon"><Icon name="layers" /></span>
      <div className="grow"><h3>LayerFS</h3><p className="meta">可选工作区后端 · 修改保存并重启后端后生效</p></div>
      <Badge tone={badge.tone}>{badge.text}</Badge>
    </header>
    <label className="setting-row" data-field="code_agent.layerfs.enabled">
      <span>启用 LayerFS 工作区<small>默认关闭，关闭并重启后端后完全恢复原流程。开启后由 Cortana 统一管理工作区创建、基线复用、并行 CoW 分叉、阶段快照回退、冲突检查与安全交付，Claude Code 与 Codex 均可在受管目录中工作。</small></span>
      <input type="checkbox" role="switch" aria-label="启用 LayerFS 工作区" checked={enabled}
        onChange={(event) => toggleEnabled(event.target.checked)} />
    </label>
    {status && <div className="layerfs-status" role="status">
      <Badge tone={status.available ? 'accent' : !status.platform_supported ? 'danger' : depAttention ? 'warning' : ''}>
        {status.available ? '依赖可用' + (status.version ? ' · v' + status.version : '') : !status.platform_supported ? '平台不支持' : '缺少依赖'}
      </Badge>
      <span className="meta">
        {status.available
          ? '本机 LayerFS 可执行文件已就绪，可用于并行隔离工作区与基线复用。'
          : status.reason || '未找到 layerfs 可执行文件，开启后将拒绝执行而不会静默退回原目录。'}
      </span>
    </div>}
    {isWindows && <p className="layerfs-boundaries">
      <strong>Windows 实验支持</strong>需要 Client for NFS 和原生 LayerFS。每个工作区占用一份本地 NTFS 副本，提交时需等待 NFS 关闭。从快照恢复请新建分支，清理工作区会保留存储中的分支。
    </p>}
    <p className="layerfs-boundaries">
      <strong>安全边界</strong>导入时按 .gitignore 过滤文件并排除凭据与敏感文件。依赖缺失或挂载失败时拒绝执行。启用后，原有的普通目录会话需关闭 LayerFS 才能继续。
    </p>
    <details className="layerfs-paths" open={pathsOpen} onToggle={(event) => setPathsOpen(event.currentTarget.open)}>
      <summary className="row-heading">
        <span className="grow">命令与目录设置（可选）</span>
        <Icon name="down" />
      </summary>
      <FieldGroups {...section} groups={[{ ...layerfsPathFields, title: '' }]} />
    </details>
  </section>;
}

function SettingsNav({ page, data, navigate, channels, modified }: {
  page: SettingsPage; data: ConfigTable; navigate: (destination: SettingsTarget) => void;
  channels: Channels | null; modified: Set<string>;
}) {
  const [query, setQuery] = useState('');
  const hits = useMemo(() => matchingSettings(query, data, channels), [query, data, channels]);
  const choose = (destination: SettingsTarget) => {
    setQuery('');
    navigate(destination);
  };
  const available = categories.filter(({ key }) => (!isWindows || key !== 'permissions') && (channels || key !== 'channels'));
  return <nav className="config-nav" aria-label="设置分类">
    <div className="config-nav-tools">
      <label className="search-input"><Icon name="search" />
        <input type="search" value={query} aria-label="搜索设置" placeholder="搜索设置" onChange={(e) => setQuery(e.target.value)}
          onKeyDown={(e) => {
            if (e.nativeEvent.isComposing || e.keyCode === 229) return;
            if (e.key === 'Escape' && query) { e.preventDefault(); setQuery(''); }
            if (e.key === 'Enter' && hits[0]) { e.preventDefault(); choose(hits[0]); }
          }} />
      </label>
      <select aria-label="设置分类" value={page} onChange={(e) => choose({ page: e.target.value as SettingsTarget['page'] })}>
        {available.map(({ key, title }) => <option value={key} key={key}>{title}</option>)}
      </select>
    </div>
    {query.trim() ? <div className="config-nav-results" aria-label="匹配的设置">
      {!hits.length && <p className="meta">没有匹配的设置</p>}
      {hits.map((hit, i) => <button key={i}
        onClick={() => choose(hit)}><strong>{hit.title}</strong>
        {hit.field && <small>{hit.section ?? categories.find((item) => item.key === hit.page)?.title} · {hit.field.split('.').at(-1)}</small>}
      </button>)}
    </div> : <div className="config-nav-list">
      {available.map(({ key, title, icon }) => <button key={key} onClick={() => choose({ page: key })}
        aria-current={key === page ? 'page' : undefined} aria-label={title}>
        <Icon name={icon} /><span>{title}</span>
        {key === 'channels' ? <Icon name="arrow" /> : modified.has(key) && <i aria-label="未保存" />}
      </button>)}
    </div>}
  </nav>;
}

interface EditorProps extends Omit<ComponentProps<typeof GeneralSettings>, 'editDirectory' | 'bypass'> {
  actions: HTMLElement | null;
  entry: SettingsTarget;
  restart: () => void;
  restarting: boolean;
  needsRestart: boolean;
  saved: () => void;
  notify: Notify;
  openChannels: (field?: string) => void;
  guard: RefObject<LeaveSettings | null>;
}

export function SettingsScreen({ actions, entry, restart, restarting, needsRestart, saved, openChannels, guard, ...general }: EditorProps) {
  const { backend, notify } = general;
  const [page, setPage] = useState<SettingsPage>(entry.page === 'channels' ? 'general' : entry.page);
  const [server, setServer] = useState(entry.server);
  const [agent, setAgent] = useState(entry.agent);
  const [requestedField, setRequestedField] = useState(entry.field);
  const [naming, setNaming] = useState(false);
  const [snapshot, setSnapshot] = useState<ConfigSnapshot>();
  const [original, setOriginal] = useState<ConfigTable>({});
  const [draft, setDraft] = useState<ConfigTable>({});
  const [renames, setRenames] = useState<ConfigEdit[]>([]);
  const [confirm, setConfirm] = useState<Confirmation>();
  const [issue, setIssue] = useState('');
  const [conflict, setConflict] = useState(false);
  const [saving, setSaving] = useState(false);
  const [loading, setLoading] = useState(true);
  const [layerfsSavedRestart, setLayerfsSavedRestart] = useState(false);
  useEffect(() => { setLayerfsSavedRestart(false); }, [backend.generation]);
  const body = useRef<HTMLDivElement>(null);
  const focusFrame = useRef(0);
  useEffect(() => () => cancelAnimationFrame(focusFrame.current), []);
  const edits = useMemo(() => [...renames, ...settingsChanges(original, draft)], [renames, original, draft]);
  const dirty = !!edits.length;
  const modified = new Set(edits.map((edit) => {
    if ('rename_server' in edit) return 'mcp';
    if (edit.path[0] === 'bypass') return 'general';
    if (codeAgents.some((item) => edit.path[0] === item.id)) return 'code_agent';
    return ['system_prompt', 'timezone', 'max_steps', 'sleep', 'data_dir'].includes(edit.path[0]) ? 'assistant' : edit.path[0];
  }));
  const agentSpec = page === 'code_agent' ? codeAgents.find((item) => item.id === agent) : undefined;
  const sectionKey = agentSpec?.id ?? page;
  const title = agentSpec?.label ?? categories.find((item) => item.key === page)!.title;
  const optional = isOptionalSection(sectionKey);
  const absent = optional && !isTable(draft[sectionKey]);
  const selection = agentSelection(draft);
  const removeMessage = agentSpec
    ? '保存时将删除配置文件中的 [' + agentSpec.id + ']，重启后端后停用 ' + title + '。' +
      (selection.effective === agentSpec ? '默认选择会保留。' + agentSelection(withField(draft, [agentSpec.id], undefined)).detail : '')
    : '保存更改并重启后端后将停用 ' + title + '，并从配置文件中删除本组全部设置' + (page === 'mcp' ? '（包括所有服务器）' : '') + '。';
  const servers = tableAt(draft, serverPath);
  const reset = useCallback((base: ConfigSnapshot) => {
    setSnapshot(base);
    setDraft(base.settings);
    setOriginal(base.settings);
    setRenames([]);
    setConflict(false);
    setIssue('');
    setServer((name) => name && valueAt(base.settings, [...serverPath, name]) !== undefined ? name : undefined);
  }, []);
  const load = useCallback(async () => {
    setLoading(true);
    try {
      const result = await api.configuration({ action: 'read' });
      if (!result.ok) return setIssue(result.error);
      reset(result.snapshot);
      if (result.snapshot.revision === 'missing') setPage('model');
    } catch {
      setIssue('无法读取设置。请检查本地后端。');
    } finally {
      setLoading(false);
    }
  }, [reset]);
  useEffect(() => { void load(); }, [load]);

  useLayoutEffect(() => {
    if (!dirty) return;
    guard.current = (leave) => {
      if (saving) return notify('正在保存，请稍候。');
      setConfirm({ title: '放弃未保存的设置？', message: '离开后，本次修改将丢失。', action: '放弃并离开', proceed: leave });
    };
    return () => { guard.current = null; };
  }, [dirty, saving, guard, notify]);

  const navigate = (target: SettingsTarget) => {
    cancelAnimationFrame(focusFrame.current);
    if (target.page === 'channels') return openChannels(target.field);
    const { page, server, field } = target;
    setPage(page);
    setServer(server);
    setAgent(target.agent);
    setRequestedField(field);
    if (body.current) body.current.scrollTop = 0;
    if (field) focusFrame.current = requestAnimationFrame(() => {
      const row = body.current?.querySelector<HTMLElement>('[data-field="' + CSS.escape(field) + '"]');
      row?.scrollIntoView({ block: 'center' });
      row?.querySelector<HTMLElement>('input, textarea, select, .config-add')?.focus({ preventScroll: true });
      // A new search for the same field must reopen manually collapsed paths.
      if (field.startsWith('code_agent.layerfs.')) setRequestedField(undefined);
    });
  };

  const change = (path: string[], value: ConfigValue | undefined) => {
    cancelAnimationFrame(focusFrame.current);
    if (!conflict) setIssue('');
    const last = path.at(-1);
    if (server && path.length === 4 && (last === 'type' || last === 'auth' && !value)) {
      const row = tableAt(servers, [server]);
      const toClear = last === 'auth' ? ['client_id', 'redirect_uri'] : value === 'http' ?
        ['command', 'args', 'cwd', 'env'] : ['url', 'headers', 'auth', 'client_id', 'redirect_uri'];
      if (toClear.some((key) => Object.hasOwn(row, key))) {
        setConfirm({
          title: last === 'auth' ? '停用 OAuth？' : '切换连接方式？',
          message: last === 'auth' ? '将移除客户端 ID 和回调地址。' :
            value === 'http' ? '将移除本机命令、参数、目录和环境变量。' : '将移除 HTTP 地址、请求头和身份验证设置。',
          action: '继续', proceed: () => {
            const next = { ...row };
            for (const key of toClear) delete next[key];
            setDraft(withField(withField(draft, [...serverPath, server], next), path, value));
          },
        });
        return;
      }
    }
    setDraft((old) => withField(old, path, value));
  };

  const setupOffset = isWindows && snapshot?.revision === 'missing' && !draft.timezone ? localOffset() : null;
  const write = async () => {
    if (!snapshot || !dirty || saving || conflict) return;
    setSaving(true);
    try {
      const result = await api.configuration({
        action: 'save', revision: snapshot.revision,
        edits: setupOffset ? [...edits, { path: ['timezone'], value: setupOffset }] : edits,
      });
      if (result.ok) {
        if (edits.some((edit) => 'path' in edit && edit.path[0] === 'code_agent' && edit.path[1] === 'layerfs')) {
          setLayerfsSavedRestart(true);
        }
        reset(result.snapshot);
        saved();
      } else {
        setConflict(result.code === 'revision_conflict');
        setIssue(result.error);
      }
    } catch {
      setIssue('设置没有保存，修改内容已保留。');
    } finally {
      setSaving(false);
    }
  };
  const save = () => {
    const invalid = firstIssue(draft, original);
    if (invalid) {
      setIssue(invalid.issue);
      navigate({ ...invalid, field: invalid.path.join('.') });
      return;
    }
    const directory = draft.data_dir !== original.data_dir;
    const endpoint = edits.some((edit) => 'path' in edit && ['base_url', 'url'].includes(edit.path.at(-1)!) &&
      ['api_key', 'headers', 'auth'].some((key) => {
        const path = [...edit.path.slice(0, -1), key];
        return valueAt(original, path) !== undefined && valueAt(draft, path) !== undefined;
      }));
    if (directory || endpoint) {
      setConfirm({ title: '确认保存设置？', action: '保存更改', proceed: () => void write(),
        message: (directory ? '重启后将使用新的数据目录，原有数据不会自动搬移。' : '') +
          (endpoint ? '该连接已有身份验证设置，请确认新地址可信。' : '') });
    } else void write();
  };
  useEffect(() => {
    const shortcut = (e: KeyboardEvent) => {
      if (commandKey(e) && e.key.toLowerCase() === 's' && !e.isComposing && !e.repeat && !document.querySelector('dialog[open]')) {
        e.preventDefault();
        if (dirty && !saving && !conflict) save();
      }
    };
    window.addEventListener('keydown', shortcut);
    return () => window.removeEventListener('keydown', shortcut);
  });

  const setName = (name: string, type: string) => {
    if (server) {
      const rename = (data: ConfigTable) => withField(withField(data, [...serverPath, server], undefined),
        [...serverPath, name], valueAt(data, [...serverPath, server]));
      if (valueAt(original, [...serverPath, server]) !== undefined) {
        setOriginal(rename(original));
        setRenames([...renames, { rename_server: server, to: name }]);
      }
      setDraft(rename(draft));
    } else change([...serverPath, name], { type });
    setNaming(false);
    navigate({ page: 'mcp', server: name, field: 'mcp.servers.' + name + (type === 'http' ? '.url' : '.command') });
  };
  const activeBypass = backend.status?.features.bypass === true;
  const bypassControl = {
    enabled: draft.bypass === true,
    saved: original.bypass === true,
    active: activeBypass,
    loading: loading || !snapshot,
    saving,
    dirty: (draft.bypass === true) !== (original.bypass === true),
    onChange: (checked: boolean) => change(['bypass'], original.bypass === undefined && !checked ? undefined : checked),
  };
  const section = { data: draft, original, change, defaultPrompt: snapshot?.default_prompt ?? '' };
  return <section className="settings-pane" aria-label="应用设置">
    <HeaderActions target={actions}>
      {dirty ? <div className="config-save-bar" role="group" aria-label="未保存的设置">
        <button className="button quiet" disabled={saving} onClick={() => setConfirm({
          title: '放弃所有修改？', message: '将恢复到这次编辑前的设置。', action: '放弃修改', proceed: () => reset(snapshot!),
        })}>放弃修改</button>
        <button className="button primary" disabled={saving || conflict} onClick={save} title={'保存所有更改 · ' + shortcut('S')}>
          <Icon name="check" />{saving ? '保存中…' : '保存更改'}
        </button>
      </div> : <button className={'button' + (needsRestart ? ' primary' : '')} disabled={restarting || backend.phase === 'stopping'} onClick={restart}>
        <Icon name="refresh" />{restarting ? '正在重启…' : '重启后端'}
      </button>}
    </HeaderActions>
    <SettingsNav page={page} data={draft} channels={backend.phase === 'ready' ? backend.channels : null} navigate={navigate} modified={modified} />
    <div className="config-detail">
      {(issue || needsRestart && !dirty || snapshot?.issue || snapshot?.revision === 'missing') && <div className="config-notice" data-error={!!issue}>
        <Icon name={issue || snapshot?.issue ? 'attention' : needsRestart ? 'check' : 'settings'} />
        <span className="grow" role={issue ? 'alert' : 'status'}>{issue ||
          (needsRestart ? '已保存，重启后端后生效。' : snapshot?.issue || '首次使用，填写主模型后即可创建配置。' + (setupOffset ? '时区将使用本机当前偏移 ' + setupOffset + '。' : ''))}</span>
        {(conflict || !snapshot && issue) && <button className="button" onClick={() => dirty ? setConfirm({
          title: '重新载入设置？', message: '将读取外部修改并放弃当前草稿。', action: '重新载入', proceed: () => void load(),
        }) : void load()}>重新载入</button>}
      </div>}
      <div className="config-body" ref={body} key={sectionKey + ':' + (server ?? '')}>
        {page === 'general' ? <GeneralSettings {...general} bypass={bypassControl} editDirectory={() => navigate({ page: 'assistant', field: 'data_dir' })} />
          : page === 'permissions' ? <div className="surface config-group"><PermissionGuide key={backend.generation} bypassActive={activeBypass} /></div>
          : loading ? <p className="meta" role="status">正在读取设置…</p>
          : snapshot && <fieldset className="config-sections" disabled={saving}>
            {activeBypass && ['files', 'shell', 'code_agent', 'mcp'].includes(page) && <div className="config-notice bypass-notice" role="status">
              <Icon name="shield" />
              <span className="grow">当前后端已开启全局 Bypass：可由 Cortana 决定的授权将自动批准，以下原策略已保留，关闭全局 Bypass 并重启后端后恢复。</span>
            </div>}
            {optional && <div className="row-heading config-tool-title">
              {server ? <>
                <button className="button quiet" onClick={() => navigate({ page: 'mcp' })}><Icon name="back" />服务器</button>
                <h2 className="grow" title={server}>{server}</h2>
                <button className="button quiet" onClick={() => setNaming(true)}>重命名</button>
                <button className="button quiet danger" onClick={() => setConfirm({
                  title: '移除这台服务器？', message: '保存时将一并移除该服务器的请求头、环境变量和规则。', action: '移除',
                  proceed: () => { change([...serverPath, server], undefined); navigate({ page: 'mcp' }); },
                })}>移除</button>
              </> : <>
                {agentSpec && <button className="button quiet" onClick={() => navigate({ page: 'code_agent' })}><Icon name="back" />Code Agent</button>}
                <h2 className="grow">{title}</h2>
                {!absent && <button className="button quiet danger" onClick={() => setConfirm({
                  title: '停用并移除 ' + title + '？',
                  message: removeMessage,
                  action: '停用并移除', proceed: () => change([sectionKey], undefined),
                })}>停用并移除配置</button>}
              </>}
            </div>}
            {absent ? <section className="surface config-disabled">
              <span className="item-icon"><Icon name={categories.find((item) => item.key === page)!.icon} /></span>
              {isTable(original[sectionKey]) ? <>
                <h3>待停用 {title}</h3>
                <p>点击「保存更改」并重启后端后将停用 {title}，并从配置文件中删除本组已保存的设置。</p>
                <button className="button primary" onClick={() => change([sectionKey], original[sectionKey])}>恢复配置</button>
              </> : <>
                <h3>{title} 尚未启用</h3>
                <p>{page === 'mcp' ? '接入本机或远程工具，按服务器管理权限。' :
                  page === 'shell' ? '允许 Cortana 在本机运行命令，可设置审批规则。' :
                  '使用本机已登录的 ' + title + ' 处理后台编程任务。'}</p>
                <button className="button primary" onClick={() => {
                  change([sectionKey], {});
                  if (agentSpec && requestedField) navigate({ page: 'code_agent', agent: agentSpec.id, field: requestedField });
                }}>
                  启用 {page === 'mcp' ? 'MCP' : title}
                </button>
              </>}
            </section> : <>
              {page === 'mcp' && !server && <ServerList servers={servers} add={() => setNaming(true)}
                open={(name) => navigate({ page, server: name })} />}
              <FieldGroups {...section} groups={agentSpec ? agentGroups(agentSpec)
                : server ? serverGroups(server, tableAt(servers, [server]))
                : page === 'code_agent' ? [{ ...groups.code_agent[0], detail: selection.detail }] : groups[page]} />
              {page === 'code_agent' && !agentSpec && <>
                <CodeAgentList draft={draft} original={original} open={(id) => navigate({ page, agent: id })} />
                <LayerfsSection section={section} status={backend.status?.features.code_agent?.layerfs}
                  requestedField={requestedField} restartPending={needsRestart && layerfsSavedRestart} />
              </>}
            </>}
          </fieldset>}
      </div>
    </div>
    {naming && <ServerNameDialog initial={server} servers={servers} close={() => setNaming(false)} save={setName} />}
    {confirm && <Confirm title={confirm.title} action={confirm.action} cancelLabel="取消" onCancel={() => setConfirm(undefined)}
      onConfirm={() => { setConfirm(undefined); confirm.proceed(); }}>{confirm.message}</Confirm>}
  </section>;
}
