import { randomUUID } from 'node:crypto';
import type { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { z } from 'zod';
import { endpoint, HiddenTarget, webUrl } from './hiddenTarget.js';
import { Dedicated } from './dedicated.js';
import { NetworkGate, networkKey, type Continuations } from './network.js';
import { fenced, line } from './format.js';

import { inspect, type Action, type View } from './dom.js';
import { ChromeBridge, ChromeFailure, groupTitle } from './daily.js';

type Entry = { page: HiddenTarget; busy: boolean; rev: number; title: string };
type Request =
  | Action
  | {
      op: 'close' | 'new' | 'navigate';
      url?: string;
      chrome?: boolean;
      groupTitle?: string;
      groupKey?: string;
      existing?: boolean;
    };
const unavailable = 'SharedBackgroundUnavailable: stopped without foreground fallback.';

export function registerShared(
  server: McpServer,
  address: string | undefined,
  timeout: number,
  profile?: string,
  executable?: string
) {
  if (profile && address) throw new Error(unavailable);
  const dedicated = profile ? new Dedicated(profile, executable) : undefined;
  const pinned = dedicated ? undefined : endpoint(address);
  const tabs = new Map<string, Entry>();
  const chrome = new ChromeBridge();
  const tabId = z.string().min(1);
  const ref = z.string().regex(/^e[0-9]+$/);
  const reply = (text: string, isError = false) => ({ content: [{ type: 'text' as const, text }], isError });
  // Do not expose a pending creation to another call. Its new-page receipt
  // must reach the gateway before a list can introduce the ID as unowned.
  const list = () =>
    '### Open tabs\n' +
    ([...tabs]
      .filter(([, entry]) => entry.rev > 0)
      .map(
        ([id, entry]) =>
          '- ' + id + ': [' + entry.title.replace(/[\\[\]]/g, '\\$&') + '](' + entry.page.reportedUrl + ')'
      )
      .join('\n') || 'No open tabs.');
  let stopping = false;
  let revision = 0;

  const tickets: Continuations = new Map();
  const startReview = z.strictObject({
    start: z.literal(true),
    typedReads: z.literal(true).optional(),
    standingTab: z.literal(true).optional(),
    liveActions: z.literal(true).optional(),
    groupKey: z
      .string()
      .regex(/^[a-f0-9]{16}$/)
      .optional(),
    groupLabel: z.string().max(320).optional(),
  });

  function run(id: string, req: Request, signal: AbortSignal, meta?: unknown) {
    if (meta === undefined) return perform(id, req, signal);
    const review = startReview.safeParse(meta);
    if (!review.success) return Promise.resolve(reply(unavailable, true));
    if (req.op === 'new' && req.chrome) {
      if (req.existing && (!review.data.typedReads || !review.data.standingTab))
        return Promise.resolve(
          reply('ExistingTabUnavailable: update the Cortana backend before sharing this tab.', true)
        );
      // The gateway alone supplies the run key. Legacy clients without
      // one get a fresh group rather than sharing another task's tabs.
      req.groupKey = review.data.groupKey;
      req.groupTitle = groupTitle(req.groupTitle ?? review.data.groupLabel);
    }
    const gate = new NetworkGate(
      id,
      tickets,
      () => tabs.get(id)?.page.stop(),
      timeout || 30000,
      review.data.typedReads,
      review.data.liveActions
    );
    return gate.start(perform(id, req, signal, gate));
  }

  async function perform(id: string, req: Request, signal: AbortSignal, gate?: NetworkGate) {
    if (stopping || signal.aborted) return reply(unavailable, true);
    if (req.op === 'new') {
      if (tabs.has(id)) return reply(unavailable, true);
      if (req.chrome && (!gate || !dedicated))
        return reply('DailyChromeUnavailable: a managed profile and Cortana approvals are required.', true);
      if (req.existing && (!req.chrome || !req.groupKey || !req.url)) return reply(unavailable, true);
      const page = new HiddenTarget(
        () => {
          tabs.delete(id);
          const unused = () => ![...tabs.values()].some(tab => !tab.page.daily);
          if (unused()) dedicated?.idleWhen(unused);
        },
        req.chrome
          ? {
              bridge: chrome,
              tab: id,
              group: {
                groupKey: req.groupKey ?? id,
                groupTitle: req.groupTitle,
                origin: req.existing ? new URL(req.url!).origin : undefined,
              },
            }
          : undefined
      );
      tabs.set(id, { page, title: '', rev: 0, busy: false });
    }
    const entry = tabs.get(id);
    if (!entry || entry.busy) return reply('TabBusy: unknown or occupied hidden tab.', true);
    const { page } = entry;
    if (page.live && req.op === 'navigate')
      return reply(
        'LiveNavigationDisabled: direct access stays on the current document. Use a reviewed in-page control.',
        true
      );
    entry.busy = true;
    const stop = () => page.stop();
    signal.addEventListener('abort', stop, { once: true });
    page.gate = gate;
    const timer = gate ? undefined : setTimeout(stop, timeout || 30000);
    try {
      if (req.op === 'close') {
        await page.close();
        return reply(list());
      }
      if (req.op === 'new') {
        if (page.daily) await page.connectDaily();
        else {
          const url = pinned ?? (await dedicated!.acquire());
          if (stopping || signal.aborted || tabs.get(id) !== entry) throw new Error(unavailable);
          await page.connect(url, dedicated?.ownsHeadless() ?? false);
        }
      }
      if ((req.op === 'navigate' || req.op === 'new') && !req.existing && req.url !== undefined)
        await page.navigate(webUrl(req.url));
      const read = async (action: Action): Promise<View> => {
        const prefix = 'e' + ++revision + '000';
        if (page.daily) return page.readDaily(action, prefix);
        const args = [action, page.url, prefix, page.dynamic].map(v => JSON.stringify(v));
        return page.read('(' + inspect.toString() + ')(' + args.join(',') + ')');
      };
      let pressStopped = false;
      if (req.op === 'type' || req.op === 'click') {
        if (page.live) {
          if (!gate?.liveActions)
            return reply('LiveApprovalUnavailable: a matching Cortana backend is required.', true);
          const effect = await page.performLive(req, 'e' + ++revision + '000');
          if (!effect.applied)
            return reply(
              'LiveActionDenied: this action was not approved. Nothing was dispatched. Do not retry it.',
              true
            );
          pressStopped = effect.pressStopped;
        } else {
          const effect = await read(req); // Mutations must never be retried.
          pressStopped = !!effect.pressStopped;
          if (effect.follow) await page.navigate(effect.follow);
        }
      }
      await page.settle(req.op === 'navigate' || req.op === 'new');
      const snapshot: Action = req.op === 'snapshot' ? req : { op: 'snapshot' };
      const time = () => gate?.time ?? Date.now();
      const until = time() + (snapshot.waitForText ? 8000 : 4000);
      let view = await read(snapshot);
      while (gate?.waiting || (view.waiting && time() < until)) {
        await new Promise(resolve => setTimeout(resolve, 90));
        view = await read(snapshot);
      }
      if (view.waiting) throw new Error(unavailable);
      if (tabs.get(id) !== entry || signal.aborted) throw new Error(unavailable);
      entry.title = line(view.title);
      return reply(
        [
          '### Page',
          '- Tab ID: ' + id,
          '- Page URL: ' + line(page.reportedUrl),
          '- Page Title: ' + entry.title,
          '- Rendering: ' +
            (page.daily?.group.origin
              ? 'daily Chrome, owner-selected existing tab. Close releases control and leaves the tab open. ' +
                (page.existingReadOnly
                  ? 'Read-only. Snapshot only.'
                  : page.live
                    ? 'Direct mode. Existing live connection. Each click or fill requires separate approval. Use current refs, never navigate or repeat an uncertain action.'
                    : 'Protected actions, same origin only. Writes require approval.')
              : page.daily
                ? 'daily Chrome, inactive Cortana group, writes require approval'
                : page.dynamic
                  ? gate
                    ? 'headless JS (external origins reviewed, writes once per approval)'
                    : 'headless JS (same-origin reads only)'
                  : 'static only (use the dedicated headless profile for JavaScript)'),
          ...(page.blockedRequests ? ['- Restricted resource requests: ' + page.blockedRequests] : []),
          ...(pressStopped
            ? [
                '- Press handled, canceled or target changed. No further click dispatched. Verify the snapshot. Do not retry automatically.',
              ]
            : []),
          '',
          '### Snapshot r' + ++entry.rev,
          fenced(view.rows.join('\n'), 'yaml'),
          '',
          list(),
        ].join('\n')
      );
    } catch (error) {
      const liveAction = page.live && (req.op === 'click' || req.op === 'type');
      if (
        page.live &&
        error instanceof ChromeFailure &&
        /^(STALE_TARGET|USER_ACTIVE|UNSAFE_ACTION):/.test(error.message)
      )
        return reply('LiveActionStopped: ' + error.message + ' Do not retry automatically.', true);
      stop();
      if (page.daily?.group.origin)
        return reply(
          'ExistingTabUnavailable: ' +
            (error instanceof ChromeFailure
              ? error.message
              : 'The extension disconnected or could not verify the selected page. Check its connection and version.') +
            (liveAction ? ' The action outcome may be unknown. Check before retrying.' : '') +
            ' The original tab was not closed. Never fall back to another tab.',
          true
        );
      if (entry.rev > 0)
        return reply(
          [
            '### Events',
            '- Tab ' + id + ' was closed: ' + line(page.url),
            '- Chrome may have detached the debugger.',
            '',
            unavailable,
          ].join('\n'),
          true
        );
      return reply(
        page.daily
          ? 'DailyChromeUnavailable: enable the extension for a normal window. No other browser was used.'
          : unavailable,
        true
      );
    } finally {
      clearTimeout(timer);
      signal.removeEventListener('abort', stop);
      page.gate = undefined;
      entry.busy = false;
    }
  }

  const annotations = { openWorldHint: true };
  server.registerTool(
    'browser_tabs',
    {
      description:
        'Default profile="dedicated" creates hidden tabs. Use profile="chrome" only for explicit daily Chrome requests. To use the existing tab the owner selected in the extension, use action="new", profile="chrome", existing=true, url=site origin. This issues a task handle without creating a tab. Close only releases that handle. Otherwise name a new group with groupTitle. Never switch tabs or profiles on failure.',
      inputSchema: z.strictObject({
        action: z.enum(['new', 'list', 'close']),
        tabId: tabId.optional(),
        background: z.literal(true).optional(),
        url: z.string().min(1).optional(),
        profile: z.enum(['dedicated', 'chrome']).optional(),
        existing: z
          .literal(true)
          .optional()
          .describe(
            'Use only the tab previously shared in the extension. Supply the exact origin as url, no path, groupTitle or tabId. Each task needs a fresh handle, not another grant.'
          ),
        groupTitle: z
          .string()
          .min(1)
          .max(160)
          .optional()
          .describe(
            'First Chrome tab only. Short task name in the user’s language, up to 32 characters. Defaults to the delegated task label. Never include secrets, private details or URLs.'
          ),
        hiddenOnly: z.literal(true).optional(),
      }),
      annotations,
    },
    async (args, extra) => {
      if (args.existing) {
        if (
          args.action !== 'new' ||
          args.profile !== 'chrome' ||
          args.tabId !== undefined ||
          args.groupTitle !== undefined ||
          !args.url ||
          !URL.canParse(args.url)
        )
          return reply(unavailable, true);
        const site = new URL(args.url);
        if (!['https:', 'http:'].includes(site.protocol) || site.href !== site.origin + '/')
          return reply('Existing tabs require only the exact HTTP(S) origin of the site.', true);
      }
      if ((args.profile && args.action !== 'new') || (args.profile === 'chrome' && args.hiddenOnly))
        return reply(unavailable, true);
      if (
        args.groupTitle !== undefined &&
        (args.action !== 'new' || args.profile !== 'chrome' || !groupTitle(args.groupTitle))
      )
        return reply('Use a short non-sensitive groupTitle only for a new daily Chrome tab.', true);
      const meta = extra._meta?.[networkKey];
      if (args.action === 'list' && meta !== undefined && !startReview.safeParse(meta).success) {
        const decision = z
          .strictObject({ tab: tabId, token: z.string().uuid(), answer: z.enum(['allow', 'deny', 'cancel']) })
          .safeParse(meta);
        if (!decision.success || extra.signal.aborted || args.tabId || args.url || stopping)
          return reply(unavailable, true);
        const { tab, token, answer } = decision.data;
        const ticket = tickets.get(token);
        const entry = tabs.get(tab);
        if (!ticket || ticket.tab !== tab || !entry?.busy) return reply(unavailable, true);
        const stop = () => entry.page.stop();
        extra.signal.addEventListener('abort', stop, { once: true });
        try {
          return await ticket.respond(answer);
        } finally {
          extra.signal.removeEventListener('abort', stop);
        }
      }
      if (args.action === 'new' && !args.tabId)
        return run(
          't' + randomUUID().replaceAll('-', ''),
          {
            op: 'new',
            url: args.url,
            chrome: args.profile === 'chrome',
            groupTitle: args.groupTitle,
            existing: args.existing,
          },
          extra.signal,
          meta
        );
      if (args.action === 'close' && args.tabId && !args.url) return run(args.tabId, { op: 'close' }, extra.signal);
      if (args.action === 'list' && !args.tabId && !args.url) return reply(list());
      return reply(unavailable, true);
    }
  );
  server.registerTool(
    'browser_navigate',
    {
      description:
        'Navigate an owned HTTP(S) tab. Close the dedicated login window for headless JavaScript. Daily Chrome requires an authorized window. External reads need page-specific approval. Fetch/XHR writes each need approval. Only main document GET redirects within the same origin (up to five).',
      inputSchema: z.strictObject({ tabId, url: z.string().min(1) }),
      annotations,
    },
    (args, extra) => run(args.tabId, { op: 'navigate', url: args.url }, extra.signal, extra._meta?.[networkKey])
  );
  server.registerTool(
    'browser_snapshot',
    {
      description:
        'Read the current top-level DOM and fresh refs, including live chat controls. Use textOffset or refOffset for the next page. waitForText waits up to 8 s.',
      inputSchema: z.strictObject({
        tabId,
        waitForText: z.string().min(1).max(300).optional(),
        textOffset: z.number().int().min(0).max(10000000).optional(),
        refOffset: z.number().int().min(0).max(1000000).optional(),
      }),
      annotations: { ...annotations, readOnlyHint: true },
    },
    (args, extra) =>
      run(
        args.tabId,
        { op: 'snapshot', waitForText: args.waitForText, textOffset: args.textOffset, refOffset: args.refOffset },
        extra.signal,
        extra._meta?.[networkKey]
      )
  );
  server.registerTool(
    'browser_click',
    {
      description:
        'Use a fresh ref for a link, toggle, chat item or button. In direct mode confirm each action, including Send, and verify the result. Never retry an uncertain send.',
      inputSchema: z.strictObject({ tabId, ref }),
      annotations,
    },
    (args, extra) => run(args.tabId, { op: 'click', ref: args.ref }, extra.signal, extra._meta?.[networkKey])
  );
  server.registerTool(
    'browser_type',
    {
      description:
        'Fill a native text field or rich-text editor with plain text using a current ref. No focus, keystrokes or submission. In direct mode this requires approval and may sync a draft.',
      inputSchema: z.strictObject({ tabId, ref, text: z.string() }),
      annotations,
    },
    (args, extra) =>
      run(args.tabId, { op: 'type', ref: args.ref, text: args.text }, extra.signal, extra._meta?.[networkKey])
  );

  return {
    close: async () => {
      stopping = true;
      await Promise.allSettled([...tabs.values()].map(entry => entry.page.close()));
      chrome.shutdown();
      await dedicated?.close();
    },
    forceKillSync: () => {
      for (const { page } of tabs.values()) page.stop();
      chrome.shutdown();
      dedicated?.stopOwned();
    },
  };
}
