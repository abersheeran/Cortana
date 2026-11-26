import { useCallback, useEffect, useReducer, useRef, useState } from 'react';
import type { BackendState, Preferences } from '../shared/desktop.js';
import type { Answer, StopTarget, TopicTarget } from '../shared/protocol.js';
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
  const [activeTopic, setActiveTopic] = useState<number | null>(null);
  const [composerTarget, setComposerTarget] = useState<TopicTarget>('auto');
  const [historyErrors, setHistoryErrors] = useState(() => new Map<number | null, string>());
  const [restoreError, setRestoreError] = useState('');
  const [topicError, setTopicError] = useState('');
  const [topicsLoaded, setTopicsLoaded] = useState(false);
  const [target, setTarget] = useState<{ key: string } | null>(null);
  const [answering, setAnswering] = useState<string[]>([]);
  const activeAnswers = useRef(new Set<string>());
  const current = useRef<BackendState | null>(null);
  const sequence = useRef(0);
  const paging = useRef(new Set<number | null>());
  const historyBoundary = useRef<number | undefined>(undefined);
  const topicRequest = useRef(0);
  const requestedDormant = useRef(false);

  useEffect(() => {
    let alive = true;
    const lifecycle = (next: BackendState) => {
      if (next.generation !== current.current?.generation) {
        dispatch({ type: 'reset' });
        setActiveTopic(null);
        setComposerTarget('auto');
        setHistoryErrors(new Map());
        setRestoreError('');
        setTopicError('');
        setTopicsLoaded(false);
        activeAnswers.current.clear();
        setAnswering([]);
        paging.current.clear();
        historyBoundary.current = undefined;
        requestedDormant.current = false;
        setChannelError('');
      }
      current.current = next;
      if (next.phase === 'exited' || next.phase === 'fatal' || next.phase === 'stopping') dispatch({ type: 'disconnect' });
      dispatchChannels({ type: 'snapshot', snapshot: next.channels });
      setBackend(next);
    };
    const unsubscribe = api.subscribe((update) => {
      if (update.type === 'backend') lifecycle(update.state);
      else if (update.type === 'navigate') {
        setActiveTopic(null);
        setComposerTarget('auto');
        setTarget({ key: update.key });
      }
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
  const mixedLoaded = chat.history.has(null);
  const history = chat.history.get(activeTopic);
  const topics = [...chat.topics.values()].filter(({ state }) => state !== 'dormant')
    .sort((a, b) => b.last_at - a.last_at || a.id - b.id);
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
  const listTopics = useCallback(async (includeDormant: boolean) => {
    const session = current.current?.generation;
    const request = ++topicRequest.current;
    const since = sequence.current;
    const connected = () => current.current?.generation === session && current.current?.phase === 'ready';
    if (!connected()) return;
    try {
      const { topics } = await api.request('topics', { include_dormant: includeDormant });
      if (connected() && request === topicRequest.current) {
        dispatch({ type: 'topics', topics, since });
        setTopicsLoaded(true);
        setTopicError('');
      }
    } catch (error) {
      if (connected() && request === topicRequest.current) setTopicError(errorText(error));
    }
  }, []);
  const refreshTopics = useCallback(() => listTopics(false), [listTopics]);

  const loadPage = useCallback(async (topic: number | null, before = historyBoundary.current) => {
    const session = current.current?.generation;
    const connected = () => current.current?.generation === session && current.current?.phase === 'ready';
    if (!connected() || paging.current.has(topic)) return false;
    paging.current.add(topic);
    try {
      const page = await api.request('history', { topic: topic ?? undefined, before, limit: 50 });
      if (!connected()) return false;
      // Later topic pages share this cutoff. New entries arrive through live events,
      // and history does not carry the message IDs needed to deduplicate a move.
      if (topic === null && historyBoundary.current === undefined) {
        historyBoundary.current = (page.items.at(-1)?.id ?? 0) + 1;
      }
      dispatch({ type: 'history', topic, ...page });
      setHistoryErrors((previous) => new Map(previous).set(topic, ''));
      return page.items.length > 0;
    } catch (error) {
      if (connected()) setHistoryErrors((previous) => new Map(previous).set(topic, errorText(error)));
      return false;
    } finally {
      if (current.current?.generation === session) paging.current.delete(topic);
    }
  }, []);

  useEffect(() => {
    if (!isReady) return;
    let alive = true;
    const connected = () => alive && current.current?.phase === 'ready' && current.current.generation === generation;
    const since = sequence.current;
    void refreshChannels();
    void refreshTopics();
    void loadPage(null);
    void api.request('prompts').then(({ prompts }) => {
      if (connected()) dispatch({ type: 'prompts', prompts, at: Date.now() });
    }).catch((error) => { if (connected()) setRestoreError(errorText(error)); });
    void api.request('state').then((activity) => {
      if (connected()) dispatch({ type: 'state', activity, since, at: Date.now() });
    }).catch((error) => { if (connected()) setRestoreError(errorText(error)); });
    return () => { alive = false; };
  }, [isReady, generation, loadPage, refreshChannels, refreshTopics]);

  useEffect(() => {
    if (isReady && activeTopic !== null && mixedLoaded && !history) void loadPage(activeTopic);
  }, [isReady, activeTopic, mixedLoaded, history, loadPage]);

  useEffect(() => {
    if (isReady && topicsLoaded && !requestedDormant.current && history?.items.some(({ topic }) => !chat.topics.has(topic))) {
      requestedDormant.current = true;
      void listTopics(true);
    }
  }, [isReady, topicsLoaded, history, chat.topics, listTopics]);

  const loadHistory = () => loadPage(mixedLoaded ? activeTopic : null);
  const loadOlder = () => history?.more && history.items.length
    ? loadPage(activeTopic, history.items[0].id) : Promise.resolve(false);
  const selectTopic = (topic: number | null) => {
    setActiveTopic(topic);
    setComposerTarget(topic ?? 'auto');
  };

  const send = useCallback(async (text: string, targetOverride?: TopicTarget) => {
    if (!text.trim() || current.current?.phase !== 'ready' || historyBoundary.current === undefined) return false;
    const session = current.current.generation;
    const id = 'm-' + crypto.randomUUID();
    const topic = targetOverride ?? composerTarget;
    if (topic === 'new') setComposerTarget('auto');
    if (activeTopic !== null && topic !== activeTopic) setActiveTopic(null);
    dispatch({ type: 'enqueue', id, text, at: Date.now(), topic: typeof topic === 'number' ? topic : undefined });
    try {
      await api.request('send', { message_id: id, text, topic });
      return true;
    } catch (error) {
      if (current.current?.generation === session) dispatch({ type: 'rejected', id, error: errorText(error) });
      return false;
    }
  }, [activeTopic, composerTarget]);

  const stop = useCallback((target?: StopTarget) => api.request('stop', target), []);
  const retopic = useCallback((messageId: string, topic: number | 'new') =>
    api.request('retopic', { message_id: messageId, topic }), []);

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
    chat, history, historyError: historyErrors.get(mixedLoaded ? activeTopic : null) ?? '', restoreError,
    loadHistory, loadOlder, topics, topicError, activeTopic, selectTopic, composerTarget, setComposerTarget,
    send, stop, retopic, refreshTopics, answer, answering, target, clearTarget: () => setTarget(null), startupError,
  };
}
