import { useCallback, useEffect, useReducer, useRef, useState } from 'react';
import type { BackendState, Preferences } from '../shared/desktop.js';
import { isTaskEvent, type Answer, type StopTarget } from '../shared/protocol.js';
import { encodeAttachment, type DraftAttachment } from './attachments';
import { api } from './api';
import { channelReducer } from './channels';
import { conversationReducer, initialConversation } from './conversation';
import { errorText } from './format';
import { initialTasksState, tasksReducer } from './tasks';

export function useDesktop() {
  const [backend, setBackend] = useState<BackendState | null>(null);
  const [prefs, setPrefs] = useState<Preferences | null>(null);
  const [startupError, setStartupError] = useState('');
  const [loginItemAvailable, setLoginItemAvailable] = useState(false);
  const [channels, dispatchChannels] = useReducer(channelReducer, null);
  const [channelError, setChannelError] = useState('');
  const [tasksState, dispatchTasks] = useReducer(tasksReducer, initialTasksState);
  const [tasksError, setTasksError] = useState('');
  const [tasksLoading, setTasksLoading] = useState(false);
  const [chat, dispatch] = useReducer(conversationReducer, initialConversation);
  const [historyError, setHistoryError] = useState('');
  const [restoreError, setRestoreError] = useState('');
  const [target, setTarget] = useState<{ key: string } | null>(null);
  const [answering, setAnswering] = useState<string[]>([]);
  const activeAnswers = useRef(new Set<string>());
  const current = useRef<BackendState | null>(null);
  const sequence = useRef(0);
  const paging = useRef<number | null>(null);
  const historyReady = useRef(false);
  const tasksLoaded = useRef(false);

  const refreshTasks = useCallback(async () => {
    const session = current.current?.generation;
    const connected = () => current.current?.generation === session && current.current?.phase === 'ready';
    if (!connected()) return null;
    setTasksLoading(true);
    try {
      const result = await api.request('tasks');
      if (connected()) {
        tasksLoaded.current = true;
        dispatchTasks({ type: 'snapshot', seq: result.seq, tasks: result.tasks });
        setTasksError('');
        return result;
      }
    } catch (error) {
      if (connected()) setTasksError(errorText(error));
    } finally {
      if (current.current?.generation === session) setTasksLoading(false);
    }
    return null;
  }, []);

  useEffect(() => {
    let alive = true;
    const lifecycle = (next: BackendState) => {
      if (next.generation !== current.current?.generation) {
        dispatch({ type: 'reset' });
        dispatchTasks({ type: 'reset' });
        setHistoryError('');
        setRestoreError('');
        setTasksError('');
        setTasksLoading(false);
        activeAnswers.current.clear();
        setAnswering([]);
        paging.current = null;
        historyReady.current = false;
        tasksLoaded.current = false;
        setChannelError('');
      }
      current.current = next;
      if (next.phase === 'exited' || next.phase === 'fatal' || next.phase === 'stopping') {
        dispatch({ type: 'disconnect', at: Date.now() });
        dispatchTasks({ type: 'disconnect' });
      }
      dispatchChannels({ type: 'snapshot', snapshot: next.channels });
      setBackend(next);
    };
    const unsubscribe = api.subscribe((update) => {
      if (update.type === 'backend') lifecycle(update.state);
      else if (update.type === 'navigate') {
        setTarget({ key: update.key });
      }
      else if (update.generation === current.current?.generation) {
        sequence.current = update.sequence;
        if (update.event.event === 'channel') {
          const { event: _, ...channel } = update.event;
          dispatchChannels({ type: 'event', channel });
        } else if (isTaskEvent(update.event)) {
          dispatchTasks({ type: 'event', event: update.event });
          if (update.event.event === 'task_finished' && tasksLoaded.current) void refreshTasks();
        } else {
          dispatch({ type: 'event', event: update.event, sequence: update.sequence, at: Date.now() });
        }
      }
    });
    void api.snapshot().then((value) => {
      if (!alive) return;
      setPrefs(value.preferences);
      setLoginItemAvailable(value.loginItemAvailable);
      if (!current.current) lifecycle(value.backend);
      if (value.navigation) setTarget({ key: value.navigation });
    }).catch((error) => {
      if (alive) setStartupError(errorText(error));
    });
    return () => { alive = false; unsubscribe(); };
  }, [refreshTasks]);

  const isReady = backend?.phase === 'ready';
  const generation = backend?.generation;
  const history = chat.history;
  const refreshChannels = useCallback(async () => {
    const session = current.current?.generation;
    const connected = () => current.current?.generation === session && current.current?.phase === 'ready';
    if (!connected()) return null;
    try {
      const result = await api.request('channels');
      if (connected()) {
        setChannelError('');
        return result;
      }
    } catch (error) {
      if (connected()) setChannelError(errorText(error));
    }
    return null;
  }, []);
  const loadPage = useCallback(async (before?: number) => {
    const session = current.current?.generation;
    if (session === undefined || current.current?.phase !== 'ready' || paging.current !== null) return false;
    const connected = () => current.current?.generation === session && current.current.phase === 'ready';
    paging.current = session;
    try {
      const page = await api.request('history', { before, limit: 50 });
      if (!connected()) return false;
      historyReady.current = true;
      dispatch({ type: 'history', ...page });
      setHistoryError('');
      return page.items.length > 0;
    } catch (error) {
      if (connected()) setHistoryError(errorText(error));
      return false;
    } finally {
      if (paging.current === session) paging.current = null;
    }
  }, []);

  useEffect(() => {
    if (!isReady) return;
    let alive = true;
    const connected = () => alive && current.current?.phase === 'ready' && current.current.generation === generation;
    const since = sequence.current;
    void refreshChannels();
    void loadPage();
    void api.request('prompts').then(({ prompts }) => {
      if (connected()) dispatch({ type: 'prompts', prompts, at: Date.now() });
    }).catch((error) => { if (connected()) setRestoreError(errorText(error)); });
    void api.request('state').then((activity) => {
      if (connected()) dispatch({ type: 'state', activity, since, at: Date.now() });
    }).catch((error) => { if (connected()) setRestoreError(errorText(error)); });
    return () => { alive = false; };
  }, [isReady, generation, loadPage, refreshChannels]);

  const loadHistory = () => loadPage();
  const loadOlder = () => history?.more && history.items.length
    ? loadPage(history.items[0].id) : Promise.resolve(false);

  const send = useCallback(async (text: string, drafts: DraftAttachment[] = []) => {
    if ((!text.trim() && !drafts.length) || current.current?.phase !== 'ready' || !historyReady.current) return false;
    const session = current.current.generation;
    const id = 'm-' + crypto.randomUUID();
    dispatch({ type: 'enqueue', id, text, at: Date.now(), attachments: drafts.map(({ info }) => info) });
    try {
      const attachments = [];
      for (const draft of drafts) attachments.push(await encodeAttachment(draft));
      if (current.current?.generation !== session) return false;
      const result = await api.request('send', {
        message_id: id, text, ...(attachments.length ? { attachments } : {}),
      });
      if (result.attachments?.length && current.current?.generation === session) {
        dispatch({ type: 'attachments_saved', id, attachments: result.attachments });
      }
      return true;
    } catch (error) {
      if (current.current?.generation === session) dispatch({ type: 'rejected', id, error: errorText(error) });
      return false;
    }
  }, []);

  const stop = useCallback((target?: StopTarget) => target ? api.request('stop', target) : api.request('stop'), []);
  const clearTarget = useCallback(() => setTarget(null), []);

  const answer = useCallback(async (id: string, value: Answer) => {
    if (activeAnswers.current.has(id)) return;
    const session = current.current?.generation;
    activeAnswers.current.add(id);
    setAnswering([...activeAnswers.current]);
    try {
      await api.request('answer', { prompt_id: id, ...value });
    } finally {
      if (current.current?.generation === session) {
        activeAnswers.current.delete(id);
        setAnswering([...activeAnswers.current]);
      }
    }
  }, []);

  const updatePrefs = useCallback(async (patch: Partial<Preferences>) => {
    setPrefs(await api.preferences(patch));
  }, []);

  return {
    backend, prefs, updatePrefs, loginItemAvailable, channels, channelError, refreshChannels,
    tasksState, tasksError, tasksLoading, refreshTasks,
    chat, history, historyError, restoreError, loadHistory, loadOlder,
    send, stop, answer, answering, target, clearTarget, startupError,
  };
}
