import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { createRoot } from 'react-dom/client';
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

const root = document.getElementById('root')!;
root.className = 'app-shell';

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
  idle: '在线', busy: '正在思考…', prompt: '等你确认', sleeping: '正在整理记忆…',
  starting: '正在启动…', working: '正在执行任务…', stopping: '正在停止…', offline: '已断开',
};

function App() {
  const desktop = useDesktop();
  const { backend, prefs, chat, send, stop, target, channels, channelError, refreshChannels, loginItemAvailable } = desktop;
  const [view, setView] = useState<View>('chat');
  const [headerActions, setHeaderActions] = useState<HTMLDivElement | null>(null);
  const [toast, setToast] = useState<{ text: string; error: boolean } | null>(null);
  const toastTimer = useRef(0);
  const [restarting, setRestarting] = useState(false);
  const [stopping, setStopping] = useState(false);
  const [sleep, setSleep] = useState({ pending: false, summary: null as string | null, error: '' });
  const pending = Object.values(chat.prompts).filter((prompt) => prompt.open).length;
  const channelAlerts = channels?.channels.filter(channelNeedsAttention).length ?? 0;
  const retryAt = backend?.retryAt ?? null;
  const now = useClock(retryAt !== null);
  const phase = backend?.phase ?? 'starting';
  const ready = backend?.phase === 'ready';
  const timezone = backend?.status?.timezone ?? '+00:00';
  const { busy, sleeping, queued, tasks_running: runningTasks } = chat.activity;
  const canStop = ready && (busy || queued > 0 || chat.items.some((item) => item.type === 'owner' && item.state === 'queued'));
  const presence = phase === 'starting' || phase === 'stopping' ? phase : !ready ? 'offline'
    : pending ? 'prompt' : sleeping ? 'sleeping' : busy ? 'busy' : runningTasks ? 'working' : 'idle';
  const collapsed = prefs?.sidebarCollapsed ?? false;

  const notify: Notify = useCallback((text, error = false) => {
    window.clearTimeout(toastTimer.current);
    setToast({ text, error });
    toastTimer.current = window.setTimeout(() => setToast(null), error ? 5000 : 2800);
  }, []);

  const requestStop = useCallback(async () => {
    if (!ready || stopping) return;
    setStopping(true);
    try {
      await stop();
    } catch (error) {
      notify(errorText(error), true);
    } finally {
      setStopping(false);
    }
  }, [ready, stopping, stop, notify]);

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
    if (sleep.pending || sleeping) return;
    setSleep({ pending: true, summary: null, error: '' });
    try {
      const result = await api.request('sleep');
      setSleep({ pending: false, summary: result.summary, error: '' });
    } catch (error) {
      setSleep({ pending: false, summary: null, error: errorText(error) });
    }
  };

  useLayoutEffect(() => {
    document.documentElement.dataset.theme = prefs?.theme ?? 'system';
    root.classList.toggle('sidebar-collapsed', collapsed);
  }, [prefs?.theme, collapsed]);
  useEffect(() => () => window.clearTimeout(toastTimer.current), []);
  useEffect(() => { if (target) setView('chat'); }, [target]);
  useEffect(() => {
    const key = (event: KeyboardEvent) => {
      if (!event.metaKey || event.shiftKey || event.altKey || event.ctrlKey || event.isComposing ||
        event.keyCode === 229 || event.repeat || document.querySelector('dialog[open]')) return;
      const index = /^[1-8]$/.test(event.key) ? Number(event.key) - 1 : -1;
      if (index >= 0) {
        event.preventDefault();
        setView(views[index].key);
      } else if (event.key === '.' && canStop) {
        event.preventDefault();
        void requestStop();
      }
    };
    window.addEventListener('keydown', key);
    return () => window.removeEventListener('keydown', key);
  }, [canStop, requestStop]);

  const command = (text: string) => {
    setView('chat');
    void send(text);
  };
  const openConfig = () => void api.openConfig().catch((error) => notify(errorText(error), true));

  const nav = (key: View, count = 0, description?: string) => {
    const index = views.findIndex((entry) => entry.key === key);
    const { label, icon } = views[index];
    return <button className={'nav-item' + (key === 'settings' ? ' settings-nav' : '')}
      aria-current={view === key ? 'page' : undefined} aria-label={label}
      aria-description={count ? description : undefined} aria-keyshortcuts={'Meta+' + (index + 1)}
      title={label + ' · ⌘' + (index + 1)} onClick={() => setView(key)}>
      <Icon name={icon} /><span className="nav-label">{label}</span>
      {count > 0 && <span className={'nav-badge ' + (key === 'chat' ? 'warning' : 'danger')} aria-hidden="true">{count}</span>}
    </button>;
  };

  return <>
    <aside className="sidebar" aria-label="Cortana">
      <header className="identity" title={'Cortana · ' + presenceLabels[presence]}>
        <PresenceMark state={presence} />
        <strong>Cortana</strong>
        <span className="presence-status" role="status" data-presence={presence}>{presenceLabels[presence]}</span>
      </header>
      <nav className="navigation" aria-label="主导航">
        {nav('chat', pending, pending + ' 项待确认')}
        <p className="nav-group-label">工作</p>
        {nav('tasks')}
        {nav('claude')}
        <p className="nav-group-label">知识</p>
        {nav('memory')}
        {nav('records')}
        <p className="nav-group-label">连接</p>
        {nav('mcp')}
        {nav('channels', channelAlerts, channelAlerts + ' 个通道异常')}
        {nav('settings')}
      </nav>
      <button className="button quiet sidebar-toggle" aria-label={collapsed ? '展开侧边栏' : '收起侧边栏'}
        title={collapsed ? '展开侧边栏' : '收起侧边栏'} disabled={!prefs} aria-pressed={collapsed}
        onClick={() => void desktop.updatePrefs({ sidebarCollapsed: !collapsed }).catch((error) => notify(errorText(error), true))}>
        <Icon name="sidebar" /><span className="nav-label">收起侧边栏</span>
      </button>
    </aside>
    <main className="workspace">
      <header className="window-header">
        <h1>{views.find(({ key }) => key === view)?.label}</h1>
        {ready && <span className="header-status" role="status">
          {pending > 0 ? <Badge tone="warning">{pending > 1 ? `${pending} 项待确认` : '等你确认'}</Badge>
            : sleeping || sleep.pending ? <Badge tone="accent">整理记忆中</Badge>
              : chat.activity.turns.length > 1 || queued > 0 ? <Badge tone="accent">
                {chat.activity.turns.length} 条回复中{queued > 0 ? ` · ${queued} 条排队` : ''}
              </Badge>
                : runningTasks > 0 && <Badge tone="accent">{runningTasks} 项任务运行中</Badge>}
        </span>}
        <div className="header-actions" ref={setHeaderActions}>
          {view === 'chat' && canStop && <button className="button stop-button" disabled={stopping} aria-label="停止"
            aria-keyshortcuts="Meta+." title="停止回复 · ⌘." onClick={() => void requestStop()}>
            <Icon name="stop" />{stopping ? '正在停止…' : '停止'}<kbd>⌘.</kbd>
          </button>}
        </div>
      </header>
      {phase === 'stopping' ? <section className="connection-screen" role="status">
        <PresenceMark state="busy" />
        <h2>{backend?.stoppingChannels ? '正在停止通道…' : '正在停止后端…'}</h2>
      </section> : view === 'settings' && backend && prefs ? <SettingsScreen backend={backend} prefs={prefs}
        save={desktop.updatePrefs} restart={() => void restart()} restarting={restarting} notify={notify}
        loginItemAvailable={loginItemAvailable} now={now} actions={headerActions} />
        : !ready ? <section className="connection-screen">
          <PresenceMark state={presence} />
          <h2>{desktop.startupError || phase === 'fatal' ? 'Cortana 启动失败' : phase === 'exited' ? '后端已断开' : '正在连接 Cortana'}</h2>
          <ErrorLine>{desktop.startupError || backend?.error}</ErrorLine>
          {retryAt !== null && <p className="meta" role="status">{secondsUntil(retryAt, now)} 秒后重试</p>}
          {(phase === 'fatal' || phase === 'exited') && <>
            {backend?.configPath && <p className="path meta">{backend.configPath}</p>}
            <div className="actions">
              <button className="button" onClick={openConfig}>打开配置文件</button>
              <button className="button primary" disabled={restarting} onClick={() => void restart()}>
                <Icon name="refresh" />{restarting ? '正在重连…' : phase === 'fatal' ? '重试' : '重新连接'}
              </button>
            </div>
          </>}
        </section> : view === 'chat' ? <ChatScreen {...desktop} timezone={timezone} stop={() => void requestStop()} />
          : view === 'tasks' ? <TasksScreen timezone={timezone} notify={notify} actions={headerActions} />
            : view === 'claude' ? <ClaudeScreen notify={notify} actions={headerActions} />
              : view === 'memory' ? <MemoryScreen sleeping={sleeping} sleep={{ ...sleep, run: () => void runSleep() }}
                notify={notify} actions={headerActions} />
                : view === 'records' ? <RecordsScreen timezone={timezone} actions={headerActions} />
                  : view === 'mcp' ? <McpScreen command={command} notify={notify} actions={headerActions} />
                    : <ChannelsScreen channels={channels} error={channelError} proxyConfigured={backend.proxyConfigured}
                      timezone={timezone} refresh={refreshChannels} actions={headerActions} />}
      {toast && <p className={'toast' + (toast.error ? ' error' : '')} role={toast.error ? 'alert' : 'status'}>{toast.text}</p>}
    </main>
  </>;
}

createRoot(root).render(<App />);
