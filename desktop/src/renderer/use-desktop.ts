import { useCallback, useEffect, useReducer, useRef, useState } from 'react';
import type { BackendState, Preferences } from '../shared/desktop.js';
import type { Answer } from '../shared/protocol.js';
import { api } from './api';
import { channelReducer } from './channels';
import { conversationReducer, initialConversation } from './conversation';
import { errorText } from './format';

export function useDesktop() {
  const [backend, setBackend] = useState<BackendState | null>(null);
  const [prefs, setPrefs] = useState<Preferences | null>(null);
  const [startupError, setStartupError] = useState('');
  const [loginItemAvailable, setLoginItemAvailable] = useState(false);
  const [channels, dispatchChannels] = useReducer(channelReducer, null);
  const [channelError, setChannelError] = useState('');
  const [chat, dispatch] = useReducer(conversationReducer, initialConversation);
  const [historyLoaded, setHistoryLoaded] = useState(false);
  const [historyError, setHistoryError] = useState('');
  const [target, setTarget] = useState<{ key: string } | null>(null);
  const [answering, setAnswering] = useState<string[]>([]);
  const activeAnswers = useRef(new Set<string>());
  const current = useRef<BackendState | null>(null);
  const sequence = useRef(0);
  const paging = useRef(false);

  useEffect(() => {
    let alive = true;
    const lifecycle = (next: BackendState) => {
      if (next.generation !== current.current?.generation) {
        dispatch({ type: 'reset' });
        setHistoryLoaded(false);
        setHistoryError('');
        activeAnswers.current.clear();
        setAnswering([]);
        paging.current = false;
        setChannelError('');
      }
      current.current = next;
      if (next.phase === 'exited' || next.phase === 'fatal' || next.phase === 'stopping') dispatch({ type: 'disconnect' });
      dispatchChannels({ type: 'snapshot', snapshot: next.channels });
      setBackend(next);
    };
    const unsubscribe = api.subscribe((update) => {
      if (update.type === 'backend') lifecycle(update.state);
      else if (update.type === 'navigate') setTarget({ key: update.key });
      else if (update.generation === current.current?.generation) {
        sequence.current = update.sequence;
        if (update.event.event === 'channel') {
          const { event: _, ...channel } = update.event;
          dispatchChannels({ type: 'event', channel });
        } else dispatch({ type: 'event', event: update.event, sequence: update.sequence, at: Date.now() });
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
  }, []);

  const isReady = backend?.phase === 'ready';
  const generation = backend?.generation;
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
  const loadHistory = useCallback(async () => {
    try {
      const page = await api.request('history', { limit: 50 });
      if (current.current?.generation === generation) {
        dispatch({ type: 'history', ...page });
        setHistoryError('');
      }
    } catch (error) {
      if (current.current?.generation === generation) setHistoryError(errorText(error));
    } finally {
      if (current.current?.generation === generation) setHistoryLoaded(true);
    }
  }, [generation]);

  useEffect(() => {
    if (!isReady) return;
    let alive = true;
    const since = sequence.current;
    void refreshChannels();
    void loadHistory();
    void api.request('prompts').then(({ prompts }) => {
      if (alive) dispatch({ type: 'prompts', prompts, at: Date.now() });
    }).catch((error) => { if (alive) setHistoryError(errorText(error)); });
    void api.request('state').then((activity) => {
      if (alive) dispatch({ type: 'state', activity, since });
    }).catch((error) => { if (alive) setHistoryError(errorText(error)); });
    return () => { alive = false; };
  }, [isReady, generation, loadHistory, refreshChannels]);

  const loadOlder = useCallback(async () => {
    if (!chat.more || !chat.history.length || paging.current) return false;
    paging.current = true;
    try {
      const page = await api.request('history', { before: chat.history[0].id, limit: 50 });
      if (current.current?.generation !== generation) return false;
      dispatch({ type: 'history', ...page });
      setHistoryError('');
      return page.items.length > 0;
    } catch (error) {
      if (current.current?.generation === generation) setHistoryError(errorText(error));
      return false;
    } finally {
      if (current.current?.generation === generation) paging.current = false;
    }
  }, [chat.history, chat.more, generation]);

  const send = useCallback(async (text: string) => {
    if (!text.trim() || current.current?.phase !== 'ready') return false;
    const session = current.current.generation;
    const id = 'm-' + crypto.randomUUID();
    dispatch({ type: 'enqueue', id, text, at: Date.now() });
    try {
      await api.request('send', { message_id: id, text });
      return true;
    } catch (error) {
      if (current.current?.generation === session) dispatch({ type: 'rejected', id, error: errorText(error) });
      return false;
    }
  }, []);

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
    chat, historyError, historyLoaded, loadHistory, loadOlder,
    send, answer, answering, target, clearTarget: () => setTarget(null), startupError,
  };
}
