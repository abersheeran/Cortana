import { useEffect, useId, useState } from 'react';
import { isActiveChannel } from '../../shared/desktop.js';
import { RpcError, type Channel, type ChannelField, type Channels, type SettingValue } from '../../shared/protocol.js';
import { api } from '../api';
import { addListEntry, channelDraft, settingsPatch, type FieldDraft } from '../channels';
import { Badge, Confirm, ErrorLine, Fields, HeaderActions, Icon, useClock } from '../components';
import { errorText, localTime, secondsUntil } from '../format';

type Refresh = () => Promise<Channels | null>;
type Operation = 'toggle' | 'restart' | 'verify' | 'save';

function processLabel(channel: Channel) {
  if (channel.holder?.host === 'cli') return '命令行';
  if (channel.holder?.host === 'legacy') return '旧版进程';
  return '外部进程';
}

function statusLabel(channel: Channel, now: number) {
  switch (channel.state) {
    case 'running': {
      const username = channel.identity?.username;
      if (!username) return '运行中';
      return `运行中 · ${channel.name === 'telegram' ? '@' + username.replace(/^@/, '') : username}`;
    }
    case 'starting': return '正在连接';
    case 'retrying': return channel.retry_at === null ? '网络重试中'
      : `网络重试中 · ${secondsUntil(channel.retry_at, now)} 秒后`;
    case 'external': {
      const label = channel.holder?.host === 'cli' ? '由命令行运行' : processLabel(channel);
      return channel.holder ? `${label} · PID ${channel.holder.pid}` : label;
    }
    case 'conflict': return '冲突';
    case 'failed': return '启动失败';
    case 'disabled': return '已停用';
    case 'stopping': return '正在停止';
    default: return '未知状态';
  }
}

function duration(since: number, now: number) {
  const seconds = Math.max(0, Math.floor((now - since) / 1000));
  if (seconds < 60) return `${seconds} 秒`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes} 分钟`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} 小时 ${minutes % 60} 分钟`;
  return `${Math.floor(hours / 24)} 天 ${hours % 24} 小时`;
}

function runningWhere(channel: Channel, now: number) {
  const external = channel.state === 'external';
  if (!external && !isActiveChannel(channel) && channel.state !== 'stopping') return '未运行';
  const where = external
    ? `${processLabel(channel)}${channel.holder ? ` PID ${channel.holder.pid}` : ''}`
    : '桌面应用';
  const since = channel.holder?.started_at ?? channel.since;
  return since === null ? where : `${where} · 已运行 ${duration(since, now)}`;
}

export function ChannelForm({ channel, operation, canSaveWithoutVerification, onCancel, onEdit, onSave }: {
  channel: Channel; operation: Operation | null; canSaveWithoutVerification: boolean;
  onCancel: () => void; onEdit: () => void; onSave: (settings: Record<string, SettingValue>, verify: boolean) => void;
}) {
  const [draft, setDraft] = useState(() => channelDraft(channel));
  const [error, setError] = useState('');
  const change = (key: string, value: FieldDraft) => {
    setDraft((draft) => ({ ...draft, [key]: value }));
    setError('');
    onEdit();
  };
  const submit = (verify: boolean) => {
    try {
      const settings = settingsPatch(channel, draft);
      if (!Object.keys(settings).length) {
        setError('没有需要保存的更改。');
        return;
      }
      setError('');
      onSave(settings, verify);
    } catch (error) {
      setError(errorText(error));
    }
  };
  const advanced = (field: ChannelField) => field.advanced || field.kind === 'url';
  const fieldEditor = (field: ChannelField) => <FieldEditor key={field.key} field={field} draft={draft[field.key]}
    secretSet={channel.settings[field.key + '_set'] === true} change={(value) => change(field.key, value)} />;
  const advancedFields = channel.fields.filter(advanced);

  return <form className="channel-form" aria-label={`${channel.label} 设置`} autoComplete="off" noValidate
    onSubmit={(event) => { event.preventDefault(); submit(true); }}>
    <fieldset disabled={!!operation}>
      {channel.fields.filter((field) => !advanced(field)).map(fieldEditor)}
      {!!advancedFields.length && <details className="channel-advanced">
        <summary>高级</summary>
        {advancedFields.map(fieldEditor)}
      </details>}
      <div className="actions">
        <button className="button primary" type="submit">
          {operation === 'verify' ? (channel.name === 'lark' ? '正在验证飞书登录…' : '正在验证 token…') : operation === 'save' ? '正在保存…' : '保存并应用'}
        </button>
        {canSaveWithoutVerification && <button className="button" type="button" onClick={() => submit(false)}>仍然保存</button>}
        <button className="button quiet" type="button" onClick={onCancel}>取消</button>
      </div>
    </fieldset>
    <ErrorLine>{error}</ErrorLine>
  </form>;
}

function FieldEditor({ field, draft, secretSet, change }: {
  field: ChannelField; draft: FieldDraft; secretSet: boolean; change: (draft: FieldDraft) => void;
}) {
  const id = useId();
  const [revealed, setRevealed] = useState(false);
  const [error, setError] = useState('');
  const { kind, label } = field;
  const help = field.key === 'allowed_users' && kind === 'integer_list'
    ? '私聊 bot 时，未授权会收到它回复的你的用户 ID。' : field.help;
  const describedBy = help ? id + '-help' : undefined;
  const update = (value: SettingValue) => change({ value });
  const text = typeof draft.value === 'string' ? draft.value : '';
  const add = () => {
    try {
      change(addListEntry(field, draft));
      setError('');
    } catch (error) {
      setError(errorText(error));
    }
  };
  let input;
  switch (kind) {
    case 'bool':
      return <label className="setting-row channel-field">
        <span>{label}{help && <small id={describedBy}>{help}</small>}</span>
        <input type="checkbox" role="switch" checked={draft.value === true} onChange={(event) => update(event.target.checked)} />
      </label>;
    case 'secret':
      input = <div className="channel-input-row">
        <input id={id} aria-describedby={describedBy} type={revealed && text ? 'text' : 'password'}
          autoComplete="new-password" spellCheck={false} value={text}
          placeholder={secretSet ? '已设置 · 留空则不修改' : undefined} onChange={(event) => {
            if (!event.target.value) setRevealed(false);
            update(event.target.value);
          }} />
        <button type="button" className="button" disabled={!text} onClick={() => setRevealed(!revealed)}>
          {revealed ? '隐藏' : '显示'}
        </button>
      </div>;
      break;
    case 'integer':
      input = <input id={id} aria-describedby={describedBy} type="number" step={1}
        value={draft.entry ?? (typeof draft.value === 'number' ? draft.value : '')}
        onChange={(event) => change({ value: draft.value, entry: event.target.value })} />;
      break;
    case 'integer_list':
    case 'string_list': {
      const values = draft.value as (number | string)[];
      input = <>
        <div className="channel-input-row">
          <input id={id} aria-describedby={describedBy} aria-invalid={!!error} type="text"
            inputMode={kind === 'integer_list' ? 'numeric' : undefined} value={draft.entry ?? ''}
            onChange={(event) => { setError(''); change({ ...draft, entry: event.target.value }); }}
            onKeyDown={(event) => {
              if (event.key === 'Enter' && !event.nativeEvent.isComposing && event.keyCode !== 229) { event.preventDefault(); add(); }
            }} />
          <button type="button" className="button" onClick={add} disabled={!draft.entry?.trim()}>添加</button>
        </div>
        {!!values.length && <ul className="channel-tags">{values.map((value, index) =>
          <li className="chip" key={index}>{value}
            <button type="button" aria-label={`移除 ${value}`} onClick={() => change({
              ...draft, value: values.filter((_, position) => position !== index) as number[] | string[],
            })}>×</button>
          </li>)}</ul>}
        <ErrorLine>{error}</ErrorLine>
      </>;
      break;
    }
    case 'text':
    case 'url':
      input = <input id={id} aria-describedby={describedBy} type={kind} spellCheck={false}
        placeholder={kind === 'url' ? '留空使用默认地址' : undefined} value={text}
        onChange={(event) => update(event.target.value)} />;
      break;
    default:
      return <div className="channel-field"><span>{label}</span><p className="meta">暂不支持的字段类型。</p></div>;
  }
  return <div className="channel-field">
    <label htmlFor={id}>{label}</label>
    {input}
    {help && <p className="meta" id={describedBy}>{help}</p>}
  </div>;
}

function ChannelCard({ channel, revision, now, timezone, proxyConfigured, refresh }: {
  channel: Channel; revision: string | null; now: number; timezone: string; proxyConfigured: boolean; refresh: Refresh;
}) {
  const heading = useId();
  const diagnostics = useId();
  const [showDiagnostics, setShowDiagnostics] = useState(false);
  const [confirmDisable, setConfirmDisable] = useState(false);
  const [editing, setEditing] = useState<{ channel: Channel; revision: string } | null>(null);
  const [operation, setOperation] = useState<Operation | null>(null);
  const [issue, setIssue] = useState<{ text: string; code?: string } | null>(null);
  const [saved, setSaved] = useState('');
  const telegram = channel.name === 'telegram';
  const lark = channel.name === 'lark';
  const { state } = channel;
  const tone = state === 'running' ? 'accent' : state === 'conflict' || state === 'failed' ? 'danger'
    : state === 'retrying' || state === 'external' ? 'warning' : '';
  const lastError = channel.recent.findLast(({ level }) => /^(error|warn|warning)$/i.test(level))?.text ?? channel.detail;
  const failure = state === 'failed' ? channel.detail ?? lastError ?? '' : '';
  const cause = `${failure} ${state === 'failed' ? lastError ?? '' : ''}`;
  const webhook = telegram && /webhook/i.test(cause);
  const rejected = telegram && !webhook &&
    (/\b401\b|unauthori[sz]ed|token|令牌/i.test(cause) || issue?.code === 'token_rejected');
  const openForm = () => {
    if (!revision) return;
    setIssue(null);
    setSaved('');
    setEditing({ channel, revision });
  };
  const run = async (operation: Operation, work: () => Promise<void>) => {
    setOperation(operation);
    setIssue(null);
    setSaved('');
    try {
      await work();
    } catch (error) {
      const code = error instanceof RpcError ? error.code : undefined;
      if (code === 'revision_conflict') {
        const snapshot = await refresh();
        const refreshedRevision = snapshot?.revision;
        if (refreshedRevision) {
          const fresh = snapshot.channels.find(({ name }) => name === channel.name);
          setEditing((previous) => previous && fresh ? { channel: fresh, revision: refreshedRevision } : null);
        }
        setIssue({ code, text: refreshedRevision ? '配置文件已在别处修改，已刷新，请重试' : '配置文件已在别处修改，刷新失败，请重试' });
      } else {
        setIssue({ code, text: code === 'token_rejected' ? 'Telegram 拒绝了这个 token'
          : code === 'verify_unreachable' && telegram ? '无法连接 Telegram 验证' : errorText(error) });
      }
    } finally {
      setOperation(null);
    }
  };
  const setEnabled = (enabled: boolean) => {
    setConfirmDisable(false);
    if (!revision) return;
    void run('toggle', async () => {
      await api.request('channel_update', { name: channel.name, revision, enabled });
    });
  };
  const save = (settings: Record<string, SettingValue>, verify: boolean) => {
    if (!editing) return;
    void run(verify ? 'verify' : 'save', async () => {
      const result = await api.request('channel_update', { name: channel.name, revision: editing.revision, settings, verify });
      setEditing(null);
      setSaved(result.channel.enabled ? '已保存 · 正在重新连接' : '已保存');
    });
  };
  const restart = () => void run('restart', async () => {
    await api.request('channel_restart', { name: channel.name });
    await refresh();
  });
  const users = channel.settings.allowed_users;
  const interval = channel.settings.poll_interval_secs;
  const blocked = !!operation || !revision;

  return <article className="surface channel-card" aria-labelledby={heading}>
    <header className="row-heading card-header">
      <span className="item-icon"><Icon name="channels" /></span>
      <h2 className="grow" id={heading}>{channel.label}</h2>
      <Badge tone={tone}>{statusLabel(channel, now)}</Badge>
      <label className="setting-row channel-switch">
        <span>启用</span>
        <input type="checkbox" role="switch" checked={channel.enabled} aria-label={`启用 ${channel.label}`}
          disabled={blocked || !channel.configured} onChange={(event) => {
            if (event.target.checked) setEnabled(true);
            else setConfirmDisable(true);
          }} />
      </label>
    </header>
    {channel.pending_reload && <div className="channel-banner">
      <span>配置文件中的 {channel.label} 设置已更改</span>
      <button className="button" disabled={!!operation} onClick={restart}>应用</button>
    </div>}
    <Fields rows={[
      ['运行于', runningWhere(channel, now)],
      ...(telegram ? [['允许的用户', `${Array.isArray(users) ? users.length : 0} 人`],
        ['代理', proxyConfigured ? '已使用' : '未设置']] as const : []),
      ...(lark ? [['自动代答', channel.settings.auto_reply === true ? '开启' : '关闭'],
        ['轮询间隔', typeof interval === 'number' ? `${interval} 秒` : '—']] as const : []),
    ]} />
    {telegram && state === 'external' && <p className="channel-note">
      桌面应用不会同时连接，以免消息被两边分走。停止那个进程后，这里会自动接管。可以在运行它的终端按 <kbd>Ctrl-C</kbd>。
    </p>}
    {lark && state === 'external' && <p className="channel-note">
      飞书当前由另一个进程轮询。退出该进程后，桌面应用会自动接管。
    </p>}
    {telegram && state === 'conflict'  && <p className="channel-note">Telegram 报告另一个程序正在使用这个 bot token，已停止连接。</p>}
    {state === 'failed' && <p className="channel-note">
      {webhook ? '这个 bot 仍配置了 webhook。移除 webhook 后，Cortana 才能接收消息。'
        : rejected ? 'Telegram 拒绝了这个 token' : failure || '通道启动失败。'}
    </p>}
    {state === 'retrying' && lastError && <p className="channel-note">{lastError}</p>}
    {!telegram && !lark && state !== 'failed' && state !== 'retrying' && channel.detail && <p className="channel-note">{channel.detail}</p>}
    <div className="actions channel-actions">
      {!editing && !!channel.fields.length && <button className={`button ${channel.configured && !rejected ? '' : 'primary'}`}
        disabled={blocked} onClick={openForm}>
        {rejected ? '更新 token' : channel.configured ? '编辑设置' : `设置 ${channel.label}`}
      </button>}
      {(state === 'conflict' || state === 'retrying' || (state === 'failed' && !webhook && !rejected)) &&
        <button className="button" disabled={!!operation} onClick={restart}>
          {operation === 'restart' ? '正在重试…' : state === 'retrying' ? '立即重试' : '重试'}
        </button>}
      <button className="button quiet" aria-controls={diagnostics} aria-expanded={showDiagnostics}
        onClick={() => setShowDiagnostics(!showDiagnostics)}>{showDiagnostics ? '收起诊断' : '查看诊断'}</button>
    </div>
    {showDiagnostics && <section className="channel-diagnostics" id={diagnostics} aria-label="诊断记录">
      {channel.recent.length ? <ul>{channel.recent.map(({ at, level, text }, index) => {
        const time = localTime(at, timezone);
        return <li key={index}><span className="meta">{time.day} {time.time} · {level}</span><p>{text}</p></li>;
      })}</ul> : <p className="meta">暂无诊断记录</p>}
    </section>}
    {issue && (issue.code === 'revision_conflict'
      ? <p className="channel-banner" role="alert">{issue.text}</p> : <ErrorLine>{issue.text}</ErrorLine>)}
    {saved && <p className="channel-saved" role="status">{saved}</p>}
    {editing && <ChannelForm key={editing.revision} channel={editing.channel} operation={operation}
      canSaveWithoutVerification={issue?.code === 'verify_unreachable'} onSave={save}
      onCancel={() => { setEditing(null); setIssue(null); }}
      onEdit={() => { if (issue?.code !== 'revision_conflict') setIssue(null); }} />}
    {confirmDisable && <Confirm title={`停用 ${channel.label}`} action="停用" cancelLabel="取消"
      onCancel={() => setConfirmDisable(false)} onConfirm={() => setEnabled(false)}>
      {telegram ? '停用会暂停 Telegram 消息处理。重新启用后，进行中的任务会接着做。'
        : `停用后 ${channel.label} 消息将停止处理。`}
    </Confirm>}
  </article>;
}

export function ChannelsScreen({ channels, error, proxyConfigured, timezone, refresh, actions }: {
  channels: Channels | null; error: string; proxyConfigured: boolean; timezone: string; refresh: Refresh; actions: HTMLElement | null;
}) {
  useEffect(() => {
    void refresh();
    const reload = () => void refresh();
    const timer = window.setInterval(reload, 5000);
    window.addEventListener('focus', reload);
    return () => {
      window.clearInterval(timer);
      window.removeEventListener('focus', reload);
    };
  }, [refresh]);
  const now = useClock(!!channels?.channels.some((channel) => channel.name !== 'desktop' &&
    (isActiveChannel(channel) || channel.state === 'external')));
  return <section className="pane-scroll channels-pane" aria-label="通道管理">
    <HeaderActions target={actions}>
      <button className="button" onClick={() => void refresh()}><Icon name="refresh" />刷新</button>
    </HeaderActions>
    <ErrorLine>{channels?.config_error}</ErrorLine>
    {error && <div className="actions"><ErrorLine>{error}</ErrorLine>
      <button className="button" onClick={() => void refresh()}>重新加载通道</button>
    </div>}
    <article className="surface channel-card" aria-labelledby="desktop-channel-title">
      <div className="row-heading">
        <span className="item-icon"><Icon name="desktop" /></span>
        <h2 className="grow" id="desktop-channel-title">桌面</h2>
        <Badge tone="accent">始终开启</Badge>
      </div>
      <p className="channel-note">桌面对话由这个窗口接收。</p>
    </article>
    {!channels && !error && <p className="meta" role="status">正在加载通道…</p>}
    {channels?.channels.filter(({ name }) => name !== 'desktop').map((channel) =>
      <ChannelCard key={channel.name} channel={channel} revision={channels.revision} now={now}
        timezone={timezone} proxyConfigured={proxyConfigured} refresh={refresh} />)}
  </section>;
}
