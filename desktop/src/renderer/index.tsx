import { isWindows, commandKey, shortcut, ariaShortcut } from './platform';
import { useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState, type CSSProperties } from 'react';
import { createRoot } from 'react-dom/client';
import { activityRailBounds, resolveRailWidths, sidebarBounds } from '../shared/desktop.js';
import { api } from './api';
import { channelNeedsAttention } from './channels';
import type { SettingsTarget } from './configuration';
import { Badge, ErrorLine, Icon, LocalFileContext, PresenceMark, useClock, useMinWidth, useViewportWidth, type Notify } from './components';
import { promptKey } from './conversation';
import { FileViewer, useFileViewer } from './file-viewer';
import { GlassFilters } from './glass';
import { FeatureMenu, Sidebar, presenceLabels, views, type Presence, type View } from './navigation';
import { errorText, secondsUntil } from './format';
import { ChannelsScreen } from './screens/channels';
import { ChatScreen } from './screens/chat';
import { McpScreen } from './screens/mcp';
import { MemoryScreen } from './screens/memory';
import { RecordsScreen } from './screens/records';
import { SettingsScreen, type LeaveSettings } from './screens/configuration-editor';
import { ClaudeScreen, TasksScreen } from './screens/work';
import { runningTaskCount } from './tasks';
import { useDesktop } from './use-desktop';
import './styles.css';
import './material.css';
import './screens/configuration.css';
import './screens/permissions.css';

const root = document.getElementById('root')!;
root.className = 'app-shell';
document.documentElement.classList.toggle('windows', isWindows);

function App() {
  const desktop = useDesktop();
  const { backend, prefs, chat, send, stop, target, channels, channelError, refreshChannels, loginItemAvailable } = desktop;
  const [view, setView] = useState<View>('chat');
  const [settingsEntry, setSettingsEntry] = useState<SettingsTarget>({ page: 'general' });
  const [savedGeneration, setSavedGeneration] = useState<number>();
  const settingsGuard = useRef<LeaveSettings | null>(null);
  const [menuOpen, setMenuOpen] = useState(false);
  const [taskFocus, setTaskFocus] = useState<number>();
  const [localCollapsed, setLocalCollapsed] = useState<boolean | null>(null);
  const [localSidebarWidth, setLocalSidebarWidth] = useState<number | null>(null);
  const [localActivityWidth, setLocalActivityWidth] = useState<number | null>(null);
  const [activityDocked, setActivityDocked] = useState(false);
  const wide = useMinWidth(1080);
  const viewportWidth = useViewportWidth();
  const recordSearch = useRef<HTMLInputElement>(null);
  const menuId = useId();
  const menuTrigger = useRef<HTMLButtonElement>(null);
  const [headerActions, setHeaderActions] = useState<HTMLDivElement | null>(null);
  const [toast, setToast] = useState<{ text: string; error: boolean } | null>(null);
  const toastTimer = useRef(0);
  const [restarting, setRestarting] = useState(false);
  const [stopping, setStopping] = useState(false);
  const [sleep, setSleep] = useState({ pending: false, summary: null as string | null, error: '' });
  const { pending, approvals } = useMemo(() => {
    const open = Object.values(chat.prompts).filter((prompt) => prompt.open);
    const approvals = new Map<number, string>();
    for (const { source, prompt_id } of open) {
      if (source && 'task' in source && !approvals.has(source.task)) approvals.set(source.task, prompt_id);
    }
    return { pending: open.length, approvals };
  }, [chat.prompts]);
  const channelAlerts = channels?.channels.filter(channelNeedsAttention).length ?? 0;
  const retryAt = backend?.retryAt ?? null;
  const now = useClock(retryAt !== null);
  const phase = backend?.phase ?? 'starting';
  const ready = backend?.phase === 'ready';
  const timezone = backend?.status?.timezone ?? '+00:00';
  const peekaboo = isWindows ? undefined : backend?.status?.features.peekaboo?.server;
  const { busy, sleeping, queued, tasks_running } = chat.activity;
  const runningTasks = runningTaskCount(desktop.tasksState, tasks_running);
  const canStop = ready && (busy || queued > 0 || chat.items.some((item) =>
    (item.type === 'owner' && item.state === 'queued') || (item.type === 'turn' && item.state === 'running')));
  const presence: Presence = phase === 'starting' || phase === 'stopping' ? phase : !ready ? 'offline'
    : pending ? 'prompt' : sleeping || sleep.pending ? 'sleeping' : busy ? 'busy' : runningTasks ? 'working' : 'idle';
  const showSettings = phase !== 'stopping' && view === 'settings' && !!backend && !!prefs;
  const connecting = phase !== 'stopping' && !showSettings && (!ready || view === 'settings');
  const viewer = useFileViewer();
  const { close: closeViewer } = viewer;
  const viewerOpen = !!viewer.state;
  const canDock = viewer.wide && ready && view === 'chat';
  const fileViewerDocked = viewerOpen && canDock && !viewer.state?.expanded;

  const collapsed = localCollapsed ?? prefs?.sidebarCollapsed ?? false;
  const sidebarAvailable = wide && !fileViewerDocked && ready;
  const sidebar = sidebarAvailable && !collapsed;
  const preferredSidebarWidth = localSidebarWidth ?? prefs?.sidebarWidth ?? sidebarBounds.defaultWidth;
  const preferredActivityWidth = localActivityWidth ?? prefs?.activityRailWidth ?? activityRailBounds.defaultWidth;
  const railLayout = resolveRailWidths(
    viewportWidth,
    sidebar,
    view === 'chat' && activityDocked,
    preferredSidebarWidth,
    preferredActivityWidth,
  );

  const notify: Notify = useCallback((text, error = false) => {
    window.clearTimeout(toastTimer.current);
    setToast({ text, error });
    toastTimer.current = window.setTimeout(() => setToast(null), error ? 5000 : 2800);
  }, []);

  const toggleSidebar = useCallback(() => {
    const next = !collapsed;
    setLocalCollapsed(next);
    void desktop.updatePrefs({ sidebarCollapsed: next })
      .catch((error) => notify(errorText(error), true))
      .finally(() => setLocalCollapsed(null));
  }, [collapsed, desktop, notify]);

  const commitSidebarWidth = useCallback((width: number) => {
    setLocalSidebarWidth(width);
    void desktop.updatePrefs({ sidebarWidth: width })
      .catch((error) => notify(errorText(error), true))
      .finally(() => setLocalSidebarWidth(null));
  }, [desktop, notify]);

  const commitActivityWidth = useCallback((width: number) => {
    setLocalActivityWidth(width);
    void desktop.updatePrefs({ activityRailWidth: width })
      .catch((error) => notify(errorText(error), true))
      .finally(() => setLocalActivityWidth(null));
  }, [desktop, notify]);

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
  const navigate = useCallback((next: View, task?: number, entry?: SettingsTarget) => {
    setMenuOpen(false);
    const proceed = () => {
      closeViewer();
      setTaskFocus(task);
      if (next === 'settings' || next === 'channels') setSettingsEntry(entry ?? { page: 'general' });
      setView(next);
    };
    if (next !== 'settings' && settingsGuard.current) settingsGuard.current(proceed);
    else proceed();
  }, [closeViewer]);
  const firstSetup = useRef(false);
  const missingConfig = isWindows && phase === 'fatal' && backend?.error?.includes('was not found. Create it');
  useEffect(() => {
    if (!missingConfig || firstSetup.current) return;
    firstSetup.current = true;
    navigate('settings', undefined, { page: 'model' });
  }, [missingConfig, navigate]);
  const searchRecords = useCallback(() => {
    navigate('records');
    recordSearch.current?.focus();
    recordSearch.current?.select();
  }, [navigate]);
  useEffect(() => { if (target) navigate('chat'); }, [target, navigate]);
  useEffect(() => {
    const key = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.isComposing ||
        event.keyCode === 229 || event.repeat || document.querySelector('dialog[open]')) return;
      if (event.key === 'Escape') {
        if (menuOpen) {
          event.preventDefault();
          closeMenu(true);
        } else if (viewerOpen && (!fileViewerDocked || !document.querySelector('.chat-surface.has-overlay'))) {
          event.preventDefault();
          closeViewer();
        } else if (view !== 'chat' && !document.activeElement?.closest('input, textarea, select, [contenteditable]')) {
          event.preventDefault();
          navigate('chat');
        }
        return;
      }
      if (!commandKey(event) || event.shiftKey || event.altKey) return;
      const index = /^[1-8]$/.test(event.key) ? Number(event.key) - 1 : -1;
      if (event.key.toLowerCase() === 'f' && ready && !viewerOpen && (view === 'chat' || view === 'records')) {
        event.preventDefault();
        searchRecords();
      } else if (event.key === '\\' && sidebarAvailable && !viewerOpen) {
        event.preventDefault();
        closeMenu();
        toggleSidebar();
      } else if (event.key.toLowerCase() === 'k') {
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
  }, [canStop, closeMenu, closeViewer, fileViewerDocked, menuOpen, navigate, requestStop, view, viewerOpen, ready, searchRecords, sidebarAvailable, toggleSidebar]);

  const composeTask = (text: string) => {
    const { draft } = desktop;
    if (draft.text || draft.replyTo || draft.files.drafts.length || draft.files.importing || draft.sending) {
      notify('已保留未发送的消息，可在对话中继续编辑。');
    } else {
      draft.setText(text);
      desktop.readingPosition.current = null;
    }
    navigate('chat');
  };
  const command = (text: string) => {
    desktop.readingPosition.current = null;
    navigate('chat');
    void send(text);
  };
  const openConfig = () => void api.openConfig().catch((error) => notify(errorText(error), true));

  const links = { view, pending, runningTasks, channelAlerts, navigate };
  const controls = <>
    <button type="button" className="button quiet icon-button menu-trigger" ref={menuTrigger}
      aria-label="功能菜单" aria-haspopup="true" aria-expanded={menuOpen} aria-controls={menuOpen ? menuId : undefined}
      aria-keyshortcuts={ariaShortcut('K')} aria-description={channelAlerts ? `${channelAlerts} 个通道异常` : undefined}
      title={'功能菜单 · ' + shortcut('K')} onClick={() => setMenuOpen(!menuOpen)}>
      <Icon name="menu" />{channelAlerts > 0 && <span className="menu-alert" aria-hidden="true" />}
    </button>
    {sidebarAvailable && <button type="button" className="button quiet icon-button sidebar-toggle" aria-expanded={sidebar}
      title={(sidebar ? '收起侧栏 · ' : '展开侧栏 · ') + shortcut('\\')} aria-label={sidebar ? '收起侧栏' : '展开侧栏'}
      aria-keyshortcuts={ariaShortcut('Backslash')} onClick={toggleSidebar}><Icon name="panelLeft" /></button>}
  </>;
  const menuGroup = <div className="toolbar-group">{controls}</div>;
  const menuButton = sidebar ? null : menuGroup;
  const workspaceStyle = sidebar
    ? { '--sidebar-custom-width': `${railLayout.sidebarWidth}px` } as CSSProperties
    : undefined;

  return <main className={'workspace' + (fileViewerDocked ? ' has-docked-viewer' : viewerOpen ? ' has-viewer' : '') + (sidebar ? ' has-sidebar' : '')}
    style={workspaceStyle}
    onScrollCapture={(event) => {
      const node = event.target;
      if (node instanceof HTMLElement && node.matches('.pane-scroll, .chat-scroll, .activity-body, .file-viewer')) {
        node.toggleAttribute('data-scrolled', node.scrollTop > 0);
      }
    }}>
    {sidebar && <Sidebar {...links} controls={menuGroup} chat={chat} timezone={timezone} features={backend?.status?.features}
      width={railLayout.sidebarWidth} maxWidth={railLayout.maxSidebarWidth}
      onDragWidth={setLocalSidebarWidth} onCommitWidth={commitSidebarWidth}
      onJump={(key) => desktop.setTarget({ key })} />}
    {phase === 'stopping' ? null : connecting ? <header className="chat-topbar">{menuButton}</header> : view !== 'chat' && <header className="view-header">
      <div className="toolbar-group">
        {!sidebar && controls}
        <button type="button" className="button quiet back-button" aria-label="返回对话" title={'返回对话 · ' + shortcut('1')} aria-keyshortcuts={ariaShortcut('1')}
          aria-description={pending ? `${pending} 项待确认` : undefined} onClick={() => navigate('chat')}>
          <Icon name="back" />{pending > 0 && <Badge tone="warning">{pending}</Badge>}
        </button>
      </div>
      <h1>{views.find(({ key }) => key === view)?.label}</h1>
      <div className="header-actions" ref={setHeaderActions} />
    </header>}
    {showSettings ? <SettingsScreen backend={backend} prefs={prefs}
      guard={settingsGuard} entry={settingsEntry} needsRestart={savedGeneration === backend.generation}
      saved={() => setSavedGeneration(backend.generation)} openChannels={(field) => navigate('channels', undefined, { page: 'channels', field })}
      save={desktop.updatePrefs} restart={() => void restart()} restarting={restarting} notify={notify}
      loginItemAvailable={loginItemAvailable} now={now} actions={headerActions} />
      : phase === 'stopping' ? <section className="connection-screen" role="status">
        <PresenceMark state="busy" />
        <h2>{backend?.stoppingChannels ? '正在停止通道…' : '正在停止后端…'}</h2>
      </section> : connecting ? <section className="connection-screen">
          <PresenceMark state={presence} />
          <h2>{missingConfig ? '配置主模型' : desktop.startupError || phase === 'fatal' ? 'Cortana 启动失败' : phase === 'exited' ? '后端已断开' : '正在连接 Cortana'}</h2>
          {missingConfig ? <p className="meta">填写主模型名称、接口地址和密钥，保存后重启后端即可开始对话。</p>
            : <ErrorLine>{desktop.startupError || backend?.error}</ErrorLine>}
          {retryAt !== null && <p className="meta" role="status">{secondsUntil(retryAt, now)} 秒后重试</p>}
          {(phase === 'fatal' || phase === 'exited') && <>
            {backend?.configPath && <p className="path meta">{backend.configPath}</p>}
            <div className="actions">
              <button className="button" onClick={() => navigate('settings', undefined, { page: 'model' })}>编辑设置</button>
              <button className="button quiet" onClick={openConfig}>打开配置文件</button>
              <button className="button primary" disabled={restarting} onClick={() => void restart()}>
                <Icon name="refresh" />{restarting ? '正在重连…' : phase === 'fatal' ? '重试' : '重新连接'}
              </button>
            </div>
          </>}
        </section> : view === 'chat' ? <ChatScreen {...desktop} timezone={timezone} menuButton={menuButton} peekaboo={peekaboo}
          presence={presence} presenceLabel={presenceLabels[presence]} onSearch={searchRecords}
          onLocalFile={viewer.open} fileViewerDocked={fileViewerDocked}
          sidebarOpen={sidebar} preferredSidebarWidth={preferredSidebarWidth} preferredActivityWidth={preferredActivityWidth}
          onDragActivityWidth={setLocalActivityWidth} onCommitActivityWidth={commitActivityWidth}
          onDockedChange={setActivityDocked}
          featureMenuOpen={menuOpen} sleepPending={sleep.pending} canStop={canStop} stopping={stopping}
          onStopAll={() => void requestStop()} onStopTurn={(turn) => void stop({ turn }).catch((error) => notify(errorText(error), true))}
          onTasks={(id) => navigate('tasks', id)} onMemory={() => navigate('memory')} />
          : view === 'tasks' ? <LocalFileContext value={viewer.open}><TasksScreen timezone={timezone} notify={notify} actions={headerActions}
            tasksState={desktop.tasksState} tasksError={desktop.tasksError} tasksLoading={desktop.tasksLoading}
            taskFocus={taskFocus} approvals={approvals} onReview={(id) => desktop.setTarget({ key: promptKey(id) })}
            onCompose={composeTask}
            refreshTasks={desktop.refreshTasks} ready={ready} /></LocalFileContext>
            : view === 'claude' ? <ClaudeScreen notify={notify} actions={headerActions} configure={() => navigate('settings', undefined, { page: 'claude_code' })} />
              : view === 'memory' ? <MemoryScreen sleeping={sleeping} sleep={{ ...sleep, run: () => void runSleep() }}
                notify={notify} actions={headerActions} />
                : view === 'records' ? <RecordsScreen searchRef={recordSearch} timezone={timezone} actions={headerActions} onLocalFile={viewer.open} />
                  : view === 'mcp' ? <McpScreen command={command} notify={notify} actions={headerActions}
                    permissions={peekaboo ? { server: peekaboo, open: () => navigate('settings', undefined, { page: 'permissions' }) } : undefined}
                    configure={(server) => navigate('settings', undefined, { page: 'mcp', server })} />
                    : <ChannelsScreen channels={channels} error={channelError} proxyConfigured={!!backend?.proxyConfigured}
                      timezone={timezone} refresh={refreshChannels} actions={headerActions} focusField={settingsEntry.field} />}
    {viewerOpen && <FileViewer viewer={viewer} canDock={canDock} notify={notify} />}
    {menuOpen && <FeatureMenu {...links} id={menuId} presence={presence} trigger={menuTrigger} onClose={closeMenu}
      chat={chat} timezone={timezone} showRecentResults={!sidebar} onJump={(key) => desktop.setTarget({ key })} />}
    {toast && <p className={'toast' + (toast.error ? ' error' : '')} role={toast.error ? 'alert' : 'status'}>{toast.text}</p>}
  </main>;
}

createRoot(root).render(<><GlassFilters /><App /></>);
