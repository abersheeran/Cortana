// Test-only Node preload. Observe real Playwright context-close events in the
// isolated MCP process. No extra MCP tool, browser connection or user profile.
import { appendFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { TabManager } from '../tools/browser-mcp/dist/tabManager.js';

const stage = process.env.PROBE_STAGE;
if (!stage || resolve('..') !== stage || !stage.includes('/.subagent-real-')) throw Error('Missing test stage');
const create = TabManager.prototype.create;
TabManager.prototype.create = async function (...args) {
  const tab = await create.apply(this, args);
  const context = tab.page.context();
  const log = event => appendFileSync(join(stage, 'contexts.jsonl'), JSON.stringify({
    event, tabId:tab.tabId, contextId:tab.contextId ?? 'default',
    version:context.browser()?.version(),
    tokenScrubbed: !process.env.PLAYWRIGHT_MCP_EXTENSION_TOKEN && !process.env.PLAYWRIGHT_MCP_EXTENSION,
  }) + '\n', { mode:0o600 });
  log('open');
  context.once('close', () => log('close'));
  return tab;
};
