import { useCallback, useState, type FormEvent } from 'react';
import type { McpPrompt, McpServer, TopicStatus } from '../../shared/protocol.js';
import { api } from '../api';
import { Badge, Confirm, Empty, ErrorLine, Fields, Icon, useResource, type Notify } from '../components';
import { errorText, mcpPromptCommand, relativeTime, topicLabel } from '../format';

const serverStates: Record<string, string> = {
  idle: '空闲', ready: '已连接', connected: '已连接', connecting: '连接中',
  starting: '启动中', failed: '连接失败', backoff: '等待重试', disabled: '已停用', unknown: '待发现',
};

function Server({ server, command }: { server: McpServer; command: (text: string) => void }) {
  const oauth = server.logged_in === null ? '未启用' : server.logged_in ? '已登录' : '待登录';
  const interval = (ms: number) => Math.ceil(ms / 1000) + ' 秒';
  return <article className="surface server-card">
    <div className="row-heading">
      <span className="item-icon"><Icon name="mcp" /></span>
      <div className="grow"><h2>{server.name}</h2>{server.description && <p className="meta">{server.description}</p>}</div>
      <Badge tone={server.last_error || server.denied ? 'danger' : 'accent'}>{serverStates[server.state] ?? server.state}</Badge>
    </div>
    <Fields rows={[
      ['传输', server.transport], ['工具', `${server.tools} / ${server.tools_total}`],
      ['常驻工具', server.always_loaded], ['提示词', server.prompts],
      ['资源', server.has_resources ? '可用' : '无'], ['OAuth', oauth],
      ['目录缓存', server.cached_at == null ? '未缓存' : relativeTime(server.cached_at)],
    ]} />
    <div className="tags server-tags">
      {server.protocol && <Badge>协议 {server.protocol}</Badge>}
      {server.dropped > 0 && <Badge>省略 {server.dropped} 个工具</Badge>}
      {(server.expired || server.changed) && <Badge tone="warning">目录待刷新</Badge>}
      {server.retry_in_ms != null && <Badge>约 {interval(server.retry_in_ms)}后可重试</Badge>}
      {server.idle_ms != null && <Badge>已空闲 {interval(server.idle_ms)}</Badge>}
      {server.denied && <Badge tone="danger">凭据被拒绝</Badge>}
    </div>
    <ErrorLine>{server.last_error}</ErrorLine>
    {server.logged_in !== null && <button className="button" onClick={() => command('/mcp login ' + server.name)}>
      {server.logged_in ? '重新登录' : '登录'}<Icon name="arrow" /></button>}
  </article>;
}

function PromptForm({ prompt, command }: { prompt: McpPrompt; command: (text: string) => void }) {
  const [values, setValues] = useState<Record<string, string>>({});
  function submit(event: FormEvent) {
    event.preventDefault();
    const args = prompt.arguments.flatMap(({ name }) => Object.hasOwn(values, name) ? [[name, values[name]] as const] : []);
    command(mcpPromptCommand(prompt.server, prompt.name, args));
  }
  return <details className="mcp-prompt">
    <summary><strong>{prompt.title || prompt.name}</strong><span className="meta">{prompt.server} / {prompt.name}</span></summary>
    {prompt.description && <p className="meta">{prompt.description}</p>}
    <form onSubmit={submit}>
      {prompt.arguments.map((arg) => <label className="argument" key={arg.name}>
        <span>{arg.name}{arg.required && <span className="required"> *</span>}</span>
        {arg.description && <small>{arg.description}</small>}
        <textarea rows={1} value={Object.hasOwn(values, arg.name) ? values[arg.name] : ''}
          onChange={(event) => setValues({ ...values, [arg.name]: event.target.value })} />
      </label>)}
      <button className="button primary" type="submit">在对话中运行 <Icon name="arrow" /></button>
    </form>
  </details>;
}

export function McpScreen({ command, notify, topics, activeTopic }: {
  command: (text: string) => void; notify: Notify; topics: TopicStatus[]; activeTopic: number | null;
}) {
  const [selection, setSelection] = useState<number | null | undefined>(undefined);
  const topic = selection === undefined ? activeTopic : topics.some(({ id }) => id === selection) ? selection : null;
  const loadStatus = useCallback(() => topic == null ? api.request('mcp_status') : api.request('mcp_status', { topic }), [topic]);
  const status = useResource(loadStatus);
  const [prompts, setPrompts] = useState<McpPrompt[] | null>(null);
  const [discovery, setDiscovery] = useState({ active: false, error: '' });
  const [server, setServer] = useState('');
  const [confirmation, setConfirmation] = useState<{ key?: string } | null>(null);
  const [revoking, setRevoking] = useState(false);
  const mcp = status.data?.enabled ? status.data : null;

  async function discover() {
    setDiscovery({ active: true, error: '' });
    try {
      const response = await api.request('mcp_prompts', server ? { server } : {});
      setPrompts(response.prompts);
      setDiscovery({ active: false, error: '' });
    } catch (error) {
      setDiscovery({ active: false, error: errorText(error) });
    }
  }

  async function revoke(pending: { key?: string }) {
    setConfirmation(null);
    setRevoking(true);
    try {
      const { removed } = await api.request('mcp_revoke', pending.key === undefined ? { all: true } : { key: pending.key });
      notify(removed.length ? `已撤销 ${removed.length} 项授权` : '没有可撤销的授权');
      await status.refresh();
    } catch (error) {
      notify(errorText(error), true);
    } finally {
      setRevoking(false);
    }
  }

  return <div className="pane-scroll"><div className="pane">
    <div className="list-toolbar"><span>{mcp ? `${mcp.enabled_servers} 台已启用 / ${mcp.configured} 台已配置` : 'MCP 服务器'}</span>
      <div className="actions">
        {topics.length > 1 && <select className="topic-select" aria-label="MCP 话题" value={topic ?? ''}
          onChange={(event) => setSelection(event.target.value ? Number(event.target.value) : null)}>
          <option value="">最近话题</option>
          {topic !== null && !topics.some(({ id }) => id === topic) && <option value={topic}>当前话题</option>}
          {topics.map(({ id, title }) => <option key={id} value={id}>{topicLabel(id, title)}</option>)}
        </select>}
        <button className="button" disabled={status.loading} onClick={() => void status.refresh()}><Icon name="refresh" /> 刷新</button>
      </div>
    </div>
    <ErrorLine>{status.error}</ErrorLine>
    {status.loading && !status.data && <Empty>载入 MCP 状态…</Empty>}
    {status.data && !status.data.enabled && <Empty>MCP 尚未启用。在配置文件中添加 [mcp] 后重启后端即可使用。</Empty>}
    {mcp && <>
      {mcp.servers.length ? <div className="server-grid">{mcp.servers.map((server) =>
        <Server key={server.name} server={server} command={command} />)}</div> : <Empty>没有已启用的 MCP 服务器。</Empty>}
      <section className="surface settings-group">
        <h2>当前话题挂载的工具</h2>
        {mcp.mounted.length ? <div className="tags">{mcp.mounted.map((name) => <code className="chip" key={name}>{name}</code>)}</div>
          : <p className="meta">当前没有挂载的工具。</p>}
      </section>
      <section className="surface settings-group">
        <div className="row-heading"><h2 className="grow">已保存的授权</h2>
          <button className="button quiet danger-text" disabled={revoking || (!mcp.approvals.length && !mcp.sites.length)}
            onClick={() => setConfirmation({})}>撤销全部</button></div>
        {([
          ['工具与资源', mcp.approvals], ['网站', mcp.sites],
        ] as const).map(([title, keys]) => <div className="approval-group" key={title}>
          <h3>{title}</h3>
          {!keys.length && <p className="meta">无</p>}
          {keys.map((key) => <div className="approval-row" key={key}>
            <code>{key}</code><button className="button quiet" disabled={revoking} onClick={() => setConfirmation({ key })}>撤销</button>
          </div>)}
        </div>)}
      </section>
      <section className="surface settings-group">
        <div className="row-heading wrap"><h2 className="grow">服务器提示词</h2>
          <div className="actions">
            <select aria-label="提示词服务器" value={server} disabled={discovery.active} onChange={(event) => {
              setServer(event.target.value);
              setPrompts(null);
            }}>
              <option value="">所有服务器</option>
              {mcp.servers.map(({ name }) => <option key={name}>{name}</option>)}
            </select>
            <button className="button" disabled={discovery.active || !mcp.servers.length}
              onClick={() => void discover()}>{discovery.active ? '正在发现…' : '发现提示词'}</button>
          </div>
        </div>
        <ErrorLine>{discovery.error}</ErrorLine>
        {prompts && !prompts.length && <p className="meta">没有可用的提示词。</p>}
        {prompts?.map((prompt) => <PromptForm key={prompt.server + ':' + prompt.name} prompt={prompt} command={command} />)}
      </section>
    </>}
    {confirmation && <Confirm title={confirmation.key ? '撤销这项授权？' : '撤销全部保存的授权？'}
      action={confirmation.key ? '撤销授权' : '撤销全部'} onCancel={() => setConfirmation(null)} onConfirm={() => void revoke(confirmation)}>
      {confirmation.key || '这会移除保存的工具、资源和网站授权。'}
    </Confirm>}
  </div></div>;
}
