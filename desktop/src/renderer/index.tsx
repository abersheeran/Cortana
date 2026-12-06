import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState, type KeyboardEvent as ReactKeyboardEvent, type RefObject } from 'react';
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
import { runningTaskCount } from './tasks';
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
type Presence = keyof typeof presenceLabels;

function FeatureMenu({ id, view, presence, pending, runningTasks, channelAlerts, trigger, onClose, navigate }: {
  id: string; view: View; presence: Presence; pending: number; runningTasks: number; channelAlerts: number;
  trigger: RefObject<HTMLButtonElement | null>; onClose: () => void; navigate: (view: View) => void;
}) {
  const menu = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const active = menu.current?.querySelector<HTMLButtonElement>('.menu-item[aria-current="page"]');
    (active ?? menu.current?.querySelector<HTMLButtonElement>('.menu-item'))?.focus();
  }, []);
  useEffect(() => {
    const outside = (event: PointerEvent) => {
      const target = event.target;
      if (target instanceof Node && !menu.current?.contains(target) && !trigger.current?.contains(target)) onClose();
    };
    document.addEventListener('pointerdown', outside);
    return () => document.removeEventListener('pointerdown', outside);
  }, [trigger, onClose]);

  const moveFocus = (event: ReactKeyboardEvent<HTMLElement>) => {
    if (!['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)) return;
    const buttons = Array.from(event.currentTarget.querySelectorAll<HTMLButtonElement>('.menu-item'));
    const current = buttons.indexOf(document.activeElement as HTMLButtonElement);
    const last = buttons.length - 1;
    const next = event.key === 'Home' ? 0 : event.key === 'End' ? last
      : event.key === 'ArrowDown' ? (current + 1) % buttons.length : current <= 0 ? last : current - 1;
    event.preventDefault();
    buttons[next]?.focus();
  };

  const item = (key: View, count = 0, tone?: 'warning' | 'accent' | 'danger', description?: string) => {
    const index = views.findIndex((entry) => entry.key === key);
    const { label, icon } = views[index];
    return <button type="button" className="menu-item" aria-current={view === key ? 'page' : undefined}
      aria-label={label} aria-description={count ? description : undefined}
      aria-keyshortcuts={`Meta+${index + 1}${key === 'settings' ? ' Meta+,' : ''}`}
      onClick={() => {
        if (view === key) trigger.current?.focus();
        navigate(key);
      }}>
      <Icon name={icon} /><span>{label}</span>
      {count > 0 && <span className={`nav-badge ${tone}`} aria-hidden="true">{count}</span>}
      <kbd>{key === 'settings' ? '⌘, / ⌘8' : '⌘' + (index + 1)}</kbd>
    </button>;
  };

  return <div className="feature-menu" id={id} ref={menu}>
    <header className="menu-identity">
      <PresenceMark small state={presence} /><strong>Cortana</strong>
      <span className="presence-status" role="status" data-presence={presence}>{presenceLabels[presence]}</span>
    </header>
    <nav className="menu-nav" aria-label="功能导航" onKeyDown={moveFocus}>
      {item('chat', pending, 'warning', `${pending} 项待确认`)}
      <p className="nav-group-label">工作</p>
      {item('tasks', runningTasks, 'accent', `${runningTasks} 项任务运行中`)}
      {item('claude')}
      <p className="nav-group-label">知识</p>
      {item('memory')}
      {item('records')}
      <p className="nav-group-label">连接</p>
      {item('mcp')}
      {item('channels', channelAlerts, 'danger', `${channelAlerts} 个通道异常`)}
      <hr />
      {item('settings')}
    </nav>
  </div>;
}

function App() {
  const desktop = useDesktop();
  const { backend, prefs, chat, send, stop, target, channels, channelError, refreshChannels, loginItemAvailable } = desktop;
  const [view, setView] = useState<View>('chat');
  const [menuOpen, setMenuOpen] = useState(false);
  const menuId = useId();
  const menuTrigger = useRef<HTMLButtonElement>(null);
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
  const { busy, sleeping, queued, tasks_running } = chat.activity;
  const runningTasks = runningTaskCount(desktop.tasksState, tasks_running);
  const canStop = ready && (busy || queued > 0 || chat.items.some((item) =>
    (item.type === 'owner' && item.state === 'queued') || (item.type === 'turn' && item.state === 'running')));
  const presence: Presence = phase === 'starting' || phase === 'stopping' ? phase : !ready ? 'offline'
    : pending ? 'prompt' : sleeping || sleep.pending ? 'sleeping' : busy ? 'busy' : runningTasks ? 'working' : 'idle';
  const showSettings = phase !== 'stopping' && view === 'settings' && !!backend && !!prefs;
  const connecting = phase !== 'stopping' && !showSettings && (!ready || view === 'settings');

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
  }, [prefs?.theme]);
  useEffect(() => () => window.clearTimeout(toastTimer.current), []);

  const closeMenu = useCallback((restoreFocus = false) => {
    setMenuOpen(false);
    if (restoreFocus) menuTrigger.current?.focus();
  }, []);
  const navigate = useCallback((next: View) => {
    setMenuOpen(false);
    setView(next);
  }, []);
  useEffect(() => { if (target) navigate('chat'); }, [target, navigate]);
  useEffect(() => {
    const key = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.isComposing ||
        event.keyCode === 229 || event.repeat || document.querySelector('dialog[open]')) return;
      if (event.key === 'Escape') {
        if (menuOpen) {
          event.preventDefault();
          closeMenu(true);
        } else if (view !== 'chat' && !document.activeElement?.closest('input, textarea, select, [contenteditable]')) {
          event.preventDefault();
          navigate('chat');
        }
        return;
      }
      if (!event.metaKey || event.shiftKey || event.altKey || event.ctrlKey) return;
      const index = /^[1-8]$/.test(event.key) ? Number(event.key) - 1 : -1;
      if (event.key.toLowerCase() === 'k') {
        event.preventDefault();
        if (menuOpen) closeMenu(true);
        else setMenuOpen(true);
      } else if (index >= 0 || event.key === ',') {
        event.preventDefault();
        navigate(index >= 0 ? views[index].key : 'settings');
      } else if (event.key === '.' && canStop) {
        event.preventDefault();
        void requestStop();
      }
    };
    window.addEventListener('keydown', key);
    return () => window.removeEventListener('keydown', key);
  }, [canStop, closeMenu, menuOpen, navigate, requestStop, view]);

  const command = (text: string) => {
    navigate('chat');
    void send(text);
  };
  const openConfig = () => void api.openConfig().catch((error) => notify(errorText(error), true));

  const menuButton = <button type="button" className="button quiet icon-button menu-trigger" ref={menuTrigger}
    aria-label="功能菜单" aria-haspopup="true" aria-expanded={menuOpen} aria-controls={menuOpen ? menuId : undefined}
    aria-keyshortcuts="Meta+K" aria-description={channelAlerts ? `${channelAlerts} 个通道异常` : undefined}
    title="功能菜单 · ⌘K" onClick={() => setMenuOpen(!menuOpen)}>
    <Icon name="menu" />{channelAlerts > 0 && <span className="menu-alert" aria-hidden="true" />}
  </button>;

  return <main className="workspace">
    {phase === 'stopping' ? null : connecting ? <header className="chat-topbar">{menuButton}</header> : view !== 'chat' && <header className="view-header">
      {menuButton}
      <button type="button" className="button quiet back-button" aria-label="返回对话" aria-keyshortcuts="Meta+1"
        aria-description={pending ? `${pending} 项待确认` : undefined} onClick={() => navigate('chat')}>
        <Icon name="back" />对话{pending > 0 && <Badge tone="warning">{pending}</Badge>}
      </button>
      <h1>{views.find(({ key }) => key === view)?.label}</h1>
      <div className="header-actions" ref={setHeaderActions} />
    </header>}
    {showSettings ? <SettingsScreen backend={backend} prefs={prefs}
      save={desktop.updatePrefs} restart={() => void restart()} restarting={restarting} notify={notify}
      loginItemAvailable={loginItemAvailable} now={now} actions={headerActions} />
      : phase === 'stopping' ? <section className="connection-screen" role="status">
        <PresenceMark state="busy" />
        <h2>{backend?.stoppingChannels ? '正在停止通道…' : '正在停止后端…'}</h2>
      </section> : connecting ? <section className="connection-screen">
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
        </section> : view === 'chat' ? <ChatScreen {...desktop} timezone={timezone} menuButton={menuButton}
          featureMenuOpen={menuOpen} sleepPending={sleep.pending} canStop={canStop} stopping={stopping}
          onStopAll={() => void requestStop()} onStopTurn={(turn) => void stop({ turn }).catch((error) => notify(errorText(error), true))}
          onTasks={() => navigate('tasks')} onMemory={() => navigate('memory')} />
          : view === 'tasks' ? <TasksScreen timezone={timezone} notify={notify} actions={headerActions}
            tasksState={desktop.tasksState} tasksError={desktop.tasksError} tasksLoading={desktop.tasksLoading}
            refreshTasks={desktop.refreshTasks} ready={ready} />
            : view === 'claude' ? <ClaudeScreen notify={notify} actions={headerActions} />
              : view === 'memory' ? <MemoryScreen sleeping={sleeping} sleep={{ ...sleep, run: () => void runSleep() }}
                notify={notify} actions={headerActions} />
                : view === 'records' ? <RecordsScreen timezone={timezone} actions={headerActions} />
                  : view === 'mcp' ? <McpScreen command={command} notify={notify} actions={headerActions} />
                    : <ChannelsScreen channels={channels} error={channelError} proxyConfigured={!!backend?.proxyConfigured}
                      timezone={timezone} refresh={refreshChannels} actions={headerActions} />}
    {menuOpen && <FeatureMenu id={menuId} view={view} presence={presence} pending={pending} runningTasks={runningTasks}
      channelAlerts={channelAlerts} trigger={menuTrigger} onClose={closeMenu} navigate={navigate} />}
    {toast && <p className={'toast' + (toast.error ? ' error' : '')} role={toast.error ? 'alert' : 'status'}>{toast.text}</p>}
  </main>;
}

createRoot(root).render(<App />);
