import { mkdir, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import type { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import type { ShapeOutput } from '@modelcontextprotocol/sdk/server/zod-compat.js';
import type { CallToolResult, ImageContent } from '@modelcontextprotocol/sdk/types.js';
import { z } from 'zod';
import type { BrowserSession } from './browser.js';
import { fenced, line, modalState, openTabs, pageReport } from './format.js';
import { locator, reference, snapshot } from './snapshot.js';
import { DetachedError, type TabManager } from './tabManager.js';
import type { TabEntry } from './tabState.js';

const string = z.string().min(1);
const target = { target: string.optional(), ref: string.optional() };
const element = { ...target, element: z.string().optional() };
const point = { x: z.number().optional(), y: z.number().optional() };
const steps = z.int().positive().max(60).optional();
const filename = string.optional();
const levels = ['error', 'warning', 'info', 'debug'] as const;

type Details = {
  result?: string;
  image?: ImageContent;
  snapshot?: Awaited<ReturnType<typeof snapshot>>;
};
type Reply = { text: string, image?: ImageContent, error?: boolean };
type Action = (tab: TabEntry, signal: AbortSignal) => Promise<Details | void>;

function blocked(tab: TabEntry): Reply {
  return {
    text: `### Error\nTab ${tab.tabId} is blocked by a JavaScript dialog.\n\n${modalState(tab)}`,
    error: true,
  };
}

function failure(error: unknown): Reply {
  const message = line(error instanceof Error ? error.message : String(error));
  if (error instanceof DetachedError && error.inFlight) {
    return {
      text: `### Events\n- Tab ${error.tabId} was closed: ${line(error.url)}\n- Chrome may have detached the debugger.`,
      error: true,
    };
  }
  return { text: '### Error\n' + message, error: true };
}

// Match the scheme defaults Cortana applies before site authorization.
function navigationUrl(url: string) {
  if (/^([a-zA-Z][a-zA-Z0-9+.-]*:\/\/|about:|data:|blob:|javascript:)/.test(url)) return url;
  const local = /^(localhost|127\.0\.0\.1|0\.0\.0\.0|\[::1\])/.test(url);
  return (local ? 'http://' : 'https://') + url;
}

async function report(tabs: TabManager, tab: TabEntry, name: string, action: Action, readOnly = false): Promise<Reply> {
  const cached = ['console_messages', 'network_requests', 'network_request'].includes(name);
  if (tab.dialog && !cached && name !== 'handle_dialog') {
    if (name === 'snapshot') return { text: pageReport(tab, await tabs.list()) };
    return blocked(tab);
  }
  const details = await tab.untilDialog(async signal => {
    const data = await action(tab, signal) ?? {};
    signal.throwIfAborted();
    if (!tab.dialog && (!readOnly || name === 'wait_for')) data.snapshot = await snapshot(tab, signal);
    return data;
  });
  await tab.refreshTitle();
  const page = pageReport(tab, await tabs.list(), details?.snapshot);
  return {
    text: details?.result === undefined ? page : page + '\n\n### Result\n' + fenced(details.result),
    image: details?.image,
  };
}

export function registerTools(server: McpServer, browser: BrowserSession, outputDir: string,
                              redact: (text: string) => string) {
  async function call(handler: () => Promise<Reply>): Promise<CallToolResult> {
    const reply = await handler().catch(failure);
    const content: CallToolResult['content'] = [{ type: 'text', text: redact(reply.text) }];
    if (reply.image) content.push(reply.image);
    return { content, isError: reply.error };
  }

  async function save(name: string, data: string | Buffer) {
    if (/[\/\\\x00-\x1f:]/.test(name) || name === '.' || name === '..' || redact(name) !== name)
      throw new Error('Provide a filename without a directory.');
    const path = resolve(outputDir, name);
    await mkdir(outputDir, { recursive: true, mode: 0o700 });
    await writeFile(path, typeof data === 'string' ? redact(data) : data, { flag: 'wx', mode: 0o600 });
    return `Saved to ${path}`;
  }

  server.registerTool('browser_tabs', {
    description: 'List, create, close or explicitly focus a tab. Use a stable tabId for close and focus.',
    inputSchema: {
      ...(browser.supportsIsolatedContexts ? { isolatedContext: string.optional() } : {}),
      action: z.enum(['list', 'new', 'close', 'focus']),
      tabId: string.optional(), url: string.optional(), background: z.boolean().optional(),
    },
    annotations: { openWorldHint: true },
  }, args => call(async () => {
    const { action, tabId, url } = args;
    if ((action === 'close' || action === 'focus') && !tabId)
      throw new Error(`tabId is required for ${action}.`);
    const tabs = await browser.getTabs();
    if (action === 'list') return { text: openTabs(await tabs.list(true)) };
    if (action === 'new') {
      const created = await tabs.create(args.background ?? true, args.isolatedContext);
      return tabs.run(created.tabId, async tab => {
        try {
          return await report(tabs, tab, action, async ({ page }, signal) => {
            if (url) await page.goto(navigationUrl(url), { signal });
          });
        } catch (error) {
          if (tab.detached || tab.page.isClosed()) throw error;
          const message = line(error instanceof Error ? error.message : String(error));
          await tab.refreshTitle();
          return {
            text: `### Error\n${message}\n\n${pageReport(tab, await tabs.list())}`,
            error: true,
          };
        }
      });
    }
    return tabs.run(tabId!, async tab => {
      if (action === 'close') {
        await tabs.close(tab);
        return { text: openTabs(await tabs.list()) };
      }
      if (tab.dialog) return blocked(tab);
      await tab.page.bringToFront();
      return report(tabs, tab, action, async () => {});
    });
  }));

  function pageTool<S extends Record<string, z.ZodType>>(
    name: string, description: string, shape: S,
    action: (tab: TabEntry, args: ShapeOutput<S>, signal: AbortSignal) => Promise<Details | void>,
    readOnly = false,
  ) {
    const inputSchema: Record<string, z.ZodType> & { tabId: z.ZodString } = { ...shape, tabId: string };
    server.registerTool('browser_' + name, {
      description, inputSchema, annotations: { readOnlyHint: readOnly, openWorldHint: true },
    }, args => call(async () => {
      const tabs = await browser.getTabs();
      return tabs.run(args.tabId, tab =>
        report(tabs, tab, name, (entry, signal) => action(entry, args as ShapeOutput<S>, signal), readOnly));
    }));
  }

  pageTool('navigate', 'Navigate this tab to a URL.', { url: string }, async ({ page }, { url }, signal) => {
    await page.goto(navigationUrl(url), { signal });
  });
  pageTool('navigate_back', 'Go back in this tab.', {}, async ({ page }, _, signal) => {
    await page.goBack({ signal });
  });
  pageTool('snapshot', 'Get an AI accessibility snapshot of this tab or a referenced element.', {
    ...target, depth: z.int().nonnegative().optional(), filename,
  }, async (tab, args, signal) => {
    const snap = await snapshot(tab, signal, args);
    return { snapshot: snap, result: args.filename && await save(args.filename, snap.yaml) };
  }, true);
  pageTool('click', 'Click an element or viewport coordinates x, y.', {
    ...element, ...point, doubleClick: z.boolean().optional(), button: z.enum(['left', 'right', 'middle']).optional(),
    modifiers: z.array(z.enum(['Alt', 'Control', 'ControlOrMeta', 'Meta', 'Shift'])).optional(),
  }, async (tab, args, signal) => {
    if (!reference(args) && args.x !== undefined && args.y !== undefined) {
      if (args.modifiers?.length) throw new Error('Coordinate clicks do not support modifiers.');
      return tab.page.mouse.click(args.x, args.y, { button: args.button, clickCount: args.doubleClick ? 2 : 1 });
    }
    const control = locator(tab, args);
    const options = { button: args.button, modifiers: args.modifiers, signal };
    if (args.doubleClick) await control.dblclick(options);
    else await control.click(options);
  });
  pageTool('type', 'Fill a field, optionally typing sequentially or submitting with Enter.', {
    ...element, text: z.string(), submit: z.boolean().optional(), slowly: z.boolean().optional(),
  }, async (tab, args, signal) => {
    const field = locator(tab, args);
    if (args.slowly) await field.pressSequentially(args.text, { delay: 50, signal });
    else await field.fill(args.text, { signal });
    if (args.submit) await field.press('Enter', { signal });
  });
  pageTool('fill_form', 'Fill referenced fields. Use true or false for checkboxes and radio buttons.', {
    fields: z.array(z.object({
      ...target, name: z.string().optional(), value: z.string(),
      type: z.enum(['textbox', 'checkbox', 'radio', 'combobox', 'slider']).optional(),
    })).min(1),
  }, async (tab, { fields }, signal) => {
    const controls = fields.map(field => ({ ...field, control: locator(tab, field) }));
    for (const { control, value, type } of controls) {
      signal.throwIfAborted();
      if (type === 'checkbox' || type === 'radio') {
        if (!['true', 'false'].includes(value)) throw new Error('Expected true or false.');
        await control.setChecked(value === 'true', { signal });
      } else if (type === 'combobox') {
        await control.selectOption(value, { signal });
      } else {
        await control.fill(value, { signal });
      }
    }
  });
  pageTool('select_option', 'Select one or more options by label or value.', {
    ...element, values: z.array(z.string()),
  }, async (tab, args, signal) => {
    await locator(tab, args).selectOption(args.values, { signal });
  });
  pageTool('hover', 'Hover over an element or move to x, y.', { ...element, ...point, steps }, async (tab, args, signal) => {
    if (!reference(args) && args.x !== undefined && args.y !== undefined)
      return tab.page.mouse.move(args.x, args.y, { steps: args.steps ?? 5 });
    await locator(tab, args).hover({ signal });
  });
  pageTool('drag', 'Drag between two references or viewport points.', {
    startX: z.number().optional(), startY: z.number().optional(),
    endX: z.number().optional(), endY: z.number().optional(), steps,
    startTarget: string.optional(), startRef: string.optional(), startElement: z.string().optional(),
    endTarget: string.optional(), endRef: string.optional(), endElement: z.string().optional(),
  }, async (tab, args, signal) => {
    const { startX, startY, endX, endY } = args;
    if (!(args.startTarget || args.startRef || args.endTarget || args.endRef) &&
        startX !== undefined && startY !== undefined && endX !== undefined && endY !== undefined) {
      const mouse = tab.page.mouse;
      await mouse.move(startX, startY);
      await mouse.down();
      try { await mouse.move(endX, endY, { steps: args.steps ?? 12 }); }
      finally { await mouse.up(); }
      return;
    }
    const start = locator(tab, { target: args.startTarget, ref: args.startRef });
    const end = locator(tab, { target: args.endTarget, ref: args.endRef });
    await start.dragTo(end, { signal });
  });
  pageTool('press_key', 'Press a key or key combination.', { key: string }, async ({ page }, { key }) => {
    await page.keyboard.press(key);
  });
  pageTool('handle_dialog', 'Accept or dismiss the JavaScript dialog on this tab.', {
    accept: z.boolean(), promptText: z.string().optional(),
  }, async (tab, { accept, promptText }) => {
    const dialog = tab.dialog;
    if (!dialog) throw new Error('No dialog is open on this tab.');
    if (accept) await dialog.accept(promptText);
    else await dialog.dismiss();
    tab.modalStates = tab.modalStates.filter(m => m.type !== 'dialog' || m.dialog !== dialog);
  });
  pageTool('file_upload', 'Set files on an input or answer the pending file chooser. Omit paths to clear.', {
    ...target, paths: z.array(string).optional(),
  }, async (tab, args, signal) => {
    const paths = args.paths ?? [];
    const chooser = tab.modalStates.find(m => m.type === 'fileChooser');
    if (reference(args)) await locator(tab, args).setInputFiles(paths, { signal });
    else if (chooser) await chooser.chooser.setFiles(paths, { signal });
    else throw new Error('Provide target or ref, or open a file chooser first.');
    tab.modalStates = tab.modalStates.filter(m => m !== chooser);
  });
  pageTool('drop', 'Drop local files onto a referenced element or the page body.', {
    ...target, paths: z.array(string).min(1),
  }, async (tab, args, signal) => {
    const to = reference(args) ? locator(tab, args) : tab.page.locator('body');
    await to.drop({ files: args.paths }, { signal });
  });
  pageTool('evaluate', 'Evaluate () => value or element => value inside this tab.', {
    ...element, function: string,
  }, async (tab, args, signal) => {
    // Only evaluate in the page realm. Never compile browser code in Node.
    const result = reference(args)
      ? await locator(tab, args).evaluate((element, source) => {
          const fn = (0, eval)(`(${source}\n)`);
          return typeof fn === 'function' ? fn(element) : fn;
        }, args.function, { signal })
      : await tab.page.evaluate(source => {
          const fn = (0, eval)(`(${source}\n)`);
          return typeof fn === 'function' ? fn() : fn;
        }, args.function);
    return { result: JSON.stringify(result, null, 2) ?? 'undefined' };
  });
  pageTool('take_screenshot', 'Capture the viewport, full page or referenced element.', {
    ...target, type: z.enum(['png', 'jpeg']).optional(), fullPage: z.boolean().optional(), filename,
  }, async (tab, args, signal) => {
    const type = args.type ?? 'png';
    const data = reference(args)
      ? await locator(tab, args).screenshot({ type, signal })
      : await tab.page.screenshot({ type, fullPage: args.fullPage, signal });
    if (args.filename) return { result: await save(args.filename, data) };
    return {
      result: `Captured ${type} screenshot (${data.length} bytes).`,
      image: { type: 'image', mimeType: 'image/' + type, data: data.toString('base64') },
    };
  }, true);
  pageTool('console_messages', 'Read recent console messages and page errors.', {
    level: z.enum(levels).optional(), onlyErrors: z.boolean().optional(),
  }, async (tab, { level, onlyErrors }) => {
    const max = levels.indexOf(onlyErrors ? 'error' : level ?? 'info');
    const messages = tab.consoleMessages.filter(({ type }) => {
      const rank = type === 'error' ? 0 : type === 'warning' ? 1 : type === 'debug' ? 3 : 2;
      return rank <= max;
    }).map(m => `[${m.type}] ${m.text}`);
    messages.push(...tab.pageErrors.map(error => '[pageerror] ' + error));
    return { result: messages.join('\n') || 'No console messages.' };
  }, true);
  pageTool('network_requests', 'List recent requests with tab-local request IDs.', {
    includeStatic: z.boolean().optional(),
  }, async (tab, { includeStatic }) => {
    const rows = tab.requests.filter(r =>
      includeStatic || !['image', 'font', 'stylesheet', 'script', 'media'].includes(r.resourceType) || (r.status ?? 0) >= 400 || r.failureText,
    ).map(r => `${r.reqId} ${r.method} ${r.url} [${r.resourceType}] ${r.failureText ?? r.status ?? 'pending'} ${r.statusText ?? ''}`);
    return { result: rows.join('\n') || 'No requests.' };
  }, true);
  pageTool('network_request', 'Read a request by its request ID in this tab.', {
    requestId: string,
  }, async (tab, { requestId }) => {
    const record = tab.requests.find(r => r.reqId === requestId);
    if (!record) throw new Error('Unknown request ID for this tab.');
    return { result: JSON.stringify(record, null, 2) };
  }, true);
  pageTool('wait_for', 'Wait for seconds, visible text or text to disappear in this tab.', {
    time: z.number().nonnegative().optional(), text: string.optional(), textGone: string.optional(),
  }, async ({ page }, { time, text, textGone }, signal) => {
    if (time === undefined && !text && !textGone) throw new Error('Provide time, text or textGone.');
    if (time !== undefined) await delay(time * 1000, undefined, { signal });
    if (textGone) await page.getByText(textGone).first().waitFor({ state: 'hidden', signal });
    if (text) await page.getByText(text).first().waitFor({ state: 'visible', signal });
  }, true);
  pageTool('resize', 'Resize the viewport of this tab in CSS pixels.', {
    width: z.int().positive(), height: z.int().positive(),
  }, async ({ page }, { width, height }) => {
    await page.setViewportSize({ width, height });
  });
  pageTool('emulate_media', 'Adjust media preferences for this tab.', {
    colorScheme: z.enum(['light', 'dark', 'no-preference']).optional(),
    reducedMotion: z.enum(['reduce', 'no-preference']).optional(),
    forcedColors: z.enum(['active', 'none']).optional(),
  }, async ({ page }, { colorScheme, reducedMotion, forcedColors }) => {
    await page.emulateMedia({ colorScheme, reducedMotion, forcedColors });
  });
  pageTool('find', 'Search the current accessibility snapshot by role or text.', {
    query: string.optional(), role: string.optional(), text: string.optional(),
  }, async (tab, { role, query, text }, signal) => {
    const { yaml } = await snapshot(tab, signal);
    const rows = yaml.split('\n').filter(row => {
      const lower = row.toLowerCase();
      if (role && lower.trimStart().match(/^- ([\w-]+)/)?.[1] !== role.toLowerCase()) return false;
      return (!query || lower.includes(query.toLowerCase())) && (!text || lower.includes(text.toLowerCase()));
    });
    return { result: rows.join('\n') || 'No matches.' };
  }, true);
}
