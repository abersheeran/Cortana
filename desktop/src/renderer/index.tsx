import { useCallback, useEffect, useRef, useState } from 'react';
import { createRoot } from 'react-dom/client';
import type { StopTarget } from '../shared/protocol.js';
import { api } from './api';
import { channelNeedsAttention } from './channels';
import { Badge, ErrorLine, Icon, PresenceMark, useClock, type IconName, type Notify } from './components';
import { errorText, secondsUntil } from './format';
import { ChannelsScreen } from './screens/channels';
import { ChatScreen } from './screens/chat';
import { McpScreen } from './screens/mcp';
import { MemoryScreen } from './screens/memory';
import { RecordsScreen } from './screens/records';
import { SettingsScreen } from './screens/settings';
import { ClaudeScreen, TasksScreen } from './screens/work';
import { useDesktop } from './use-desktop';
import './styles.css';

const views = [
  { key: 'chat', label: '对话', icon: 'chat' },
  { key: 'tasks', label: '任务', icon: 'tasks' },
  { key: 'claude', label: 'Claude Code', icon: 'code' },
  { key: 'memory', label: '记忆', icon: 'memory' },
  { key: 'records', label: '记录', icon: 'records' },
  { key: 'mcp', label: 'MCP', icon: 'mcp' },
  { key: 'channels', label: '通道', icon: 'channels' },
  { key: 'settings', label: '设置', icon: 'settings' },
] as const satisfies readonly { key: string; label: string; icon: IconName }[];

type View = typeof views[number]['key'];
const presenceLabels = {
  idle: '在线 · 空闲', busy: '思考中', prompt: '等你确认', sleeping: '睡眠中', offline: '未连接',
};

function App() {
  const desktop = useDesktop();
  const { backend, prefs, chat, send, stop, target, topics, activeTopic,
    channels, channelError, refreshChannels, loginItemAvailable } = desktop;
  const [view, setView] = useState<View>('chat');
  const [toast, setToast] = useState<{ text: string; error: boolean } | null>(null);
  const toastTimer = useRef(0);
  const [restarting, setRestarting] = useState(false);
  const [stopping, setStopping] = useState(false);
  const [sleep, setSleep] = useState({ pending: false, summary: null as string | null, error: '' });
  const pending = Object.values(chat.prompts).filter((prompt) => prompt.open).length;
  const channelAlerts = channels?.channels.filter(channelNeedsAttention).length ?? 0;
  const retryAt = backend?.retryAt ?? null;
  const now = useClock(retryAt !== null);
  const ready = backend?.phase === 'ready';
  const timezone = backend?.status?.timezone ?? '+00:00';
  const busy = chat.activity.busy;
  const canStop = busy || chat.activity.queued > 0;
  const selectedStatus = activeTopic === null ? undefined : chat.topics.get(activeTopic);
  const stopTopic = selectedStatus?.state === 'queued' || chat.activity.turns.some(({ topic }) => topic === activeTopic)
    ? activeTopic : null;
  const presence = !ready ? 'offline' : pending ? 'prompt' : chat.activity.sleeping ? 'sleeping'
    : busy || chat.activity.tasks_running ? 'busy' : 'idle';

  const notify: Notify = useCallback((text, error = false) => {
    window.clearTimeout(toastTimer.current);
    setToast({ text, error });
    toastTimer.current = window.setTimeout(() => setToast(null), error ? 5000 : 2800);
  }, []);

  const requestStop = useCallback(async (target?: StopTarget) => {
    if (!ready) return;
    try {
      await stop(target);
    } catch (error) {
      notify(errorText(error), true);
    }
  }, [ready, stop, notify]);
  const stopFromHeader = useCallback(() => {
    if (!canStop || stopping) return;
    setStopping(true);
    void requestStop(stopTopic === null ? undefined : { topic: stopTopic }).finally(() => setStopping(false));
  }, [canStop, stopping, stopTopic, requestStop]);

  const restart = async () => {
    if (restarting) return;
    setRestarting(true);
    try {
      await api.restart();
    } catch (error) {
      notify(errorText(error), true);
    } finally {
      setRestarting(false);
    }
  };

  const runSleep = async () => {
    if (sleep.pending || chat.activity.sleeping) return;
    setSleep({ pending: true, summary: null, error: '' });
    try {
      const result = await api.request('sleep');
      setSleep({ pending: false, summary: result.summary, error: '' });
    } catch (error) {
      setSleep({ pending: false, summary: null, error: errorText(error) });
    }
  };

  useEffect(() => {
    document.documentElement.dataset.theme = prefs?.theme || 'system';
  }, [prefs?.theme]);
  useEffect(() => {
    if (target) setView('chat');
  }, [target]);
  useEffect(() => {
    const key = (event: KeyboardEvent) => {
      if (!event.metaKey || event.shiftKey || event.altKey || event.ctrlKey || event.isComposing || event.repeat) return;
      if (document.querySelector('dialog[open]')) return;
      const index = /^[1-8]$/.test(event.key) ? Number(event.key) - 1 : -1;
      if (index >= 0) {
        event.preventDefault();
        setView(views[index].key);
      } else if (event.key === '.') {
        event.preventDefault();
        stopFromHeader();
      }
    };
    window.addEventListener('keydown', key);
    return () => window.removeEventListener('keydown', key);
  }, [stopFromHeader]);

  const route = (next: View) => { setView(next); };
  const command = (text: string) => {
    route('chat');
    void send(text, activeTopic ?? 'auto');
  };
  const openConfig = () => void api.openConfig().catch((error) => notify(errorText(error), true));
  const collapsed = prefs?.sidebarCollapsed ?? false;
  const phase = backend?.phase ?? 'starting';

  return <div className={`app-shell ${collapsed ? 'sidebar-collapsed' : ''}`}>
    <aside className="sidebar">
      <div className="sidebar-titlebar" />
      <div className="identity">
        <PresenceMark state={presence} />
        <div className="identity-copy"><strong>Cortana</strong>
          <div className="presence-status" role="status" data-presence={presence}><span />{presenceLabels[presence]}</div>
        </div>
      </div>
      <nav className="navigation" aria-label="主导航">
        {views.map(({ key, icon, label }, index) => {
          const count = key === 'chat' ? pending : key === 'tasks' ? chat.activity.tasks_running : key === 'channels' ? channelAlerts : 0;
          return <button className={`nav-item ${key === 'settings' ? 'settings-nav' : ''}`} key={key}
            aria-current={view === key ? 'page' : undefined} aria-label={label} title={`${label} · ⌘${index + 1}`}
            onClick={() => route(key)}>
            <Icon name={icon} /><span className="nav-label">{label}</span>{count > 0 && <span className="nav-badge">{count}</span>}
          </button>;
        })}
      </nav>
      <div className="sidebar-footer">
        <button className="button quiet icon-button" aria-label={collapsed ? '展开侧边栏' : '收起侧边栏'}
          title={collapsed ? '展开侧边栏' : '收起侧边栏'} disabled={!prefs}
          onClick={() => void desktop.updatePrefs({ sidebarCollapsed: !collapsed }).catch((error) => notify(errorText(error), true))}>
          <Icon name="sidebar" /></button>
      </div>
    </aside>
    <main className="workspace">
      <header className="window-header">
        <h1>{views.find(({ key }) => key === view)?.label}</h1>
        {view === 'chat' && ready && <div className="header-actions">
          {chat.activity.queued > 0 && <Badge>{chat.activity.queued} 条排队中</Badge>}
          {canStop && <button className="button stop-button" disabled={stopping} aria-label="停止"
            title={stopTopic === null ? '停止全部话题 · ⌘.' : '停止当前话题 · ⌘.'}
            onClick={stopFromHeader}><Icon name="stop" /> {stopping ? '正在停止…' : '停止'}</button>}
        </div>}
      </header>
      {phase === 'stopping'
        ? <div className="connection-screen" role="status">
          <PresenceMark state="busy" />
          <h2>{backend?.stoppingChannels ? '正在停止通道…' : '正在停止后端…'}</h2>
        </div>
        : view === 'settings' && backend && prefs
        ? <SettingsScreen backend={backend} prefs={prefs} save={desktop.updatePrefs} restart={() => void restart()}
          restarting={restarting} notify={notify} loginItemAvailable={loginItemAvailable} now={now} />
        : !ready
          ? <div className="connection-screen">
            <PresenceMark state={phase === 'starting' ? 'busy' : 'offline'} />
            <h2>{desktop.startupError || phase === 'fatal' ? 'Cortana 启动失败' : phase === 'exited' ? '后端已断开' : '正在连接 Cortana'}</h2>
            <ErrorLine>{desktop.startupError || backend?.error}</ErrorLine>
            {retryAt !== null && <p className="meta" role="status">{secondsUntil(retryAt, now)} 秒后重试</p>}
            {(phase === 'fatal' || phase === 'exited') && <>
              {backend?.configPath && <p className="path meta">{backend.configPath}</p>}
              <div className="actions">
                <button className="button" onClick={openConfig}>打开配置文件</button>
                <button className="button primary" disabled={restarting} onClick={() => void restart()}>
                  <Icon name="refresh" /> {restarting ? '正在重连…' : phase === 'fatal' ? '重试' : '重新连接'}
                </button>
              </div>
            </>}
          </div>
          : view === 'chat'
            ? <ChatScreen {...desktop} timezone={timezone} stop={requestStop} />
            : view === 'tasks'
              ? <TasksScreen timezone={timezone} notify={notify} />
              : view === 'claude'
                ? <ClaudeScreen notify={notify} />
                : view === 'memory'
                  ? <MemoryScreen sleeping={chat.activity.sleeping} sleep={{ ...sleep, run: () => void runSleep() }} notify={notify} />
                  : view === 'records'
                    ? <RecordsScreen timezone={timezone} />
                    : view === 'mcp'
                      ? <McpScreen command={command} notify={notify} topics={topics} activeTopic={activeTopic} />
                      : <ChannelsScreen channels={channels} error={channelError} proxyConfigured={backend.proxyConfigured}
                        timezone={timezone} refresh={refreshChannels} />}
      {toast && <div className={`toast ${toast.error ? 'error' : ''}`} role={toast.error ? 'alert' : 'status'}>{toast.text}</div>}
    </main>
  </div>;
}

createRoot(document.getElementById('root')!).render(<App />);
