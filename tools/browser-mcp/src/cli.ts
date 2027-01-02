#!/usr/bin/env node
import { parseArgs } from 'node:util';
import { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { StdioServerTransport } from '@modelcontextprotocol/sdk/server/stdio.js';
import { BrowserSession } from './browser.js';
import { registerTools } from './tools.js';
import { registerShared } from './shared.js';

const usage = `Usage: cortana-browser-mcp (--shared-background | --extension | --headless) [options]
  --shared-background         Hidden pages or explicitly authorized inactive Chrome tabs (Windows)
  --browser <name>             Extension browser (msedge)
  --profile <name>             Browser profile (Default)
  --executable-path <path>     Browser executable
  --tab-group-title <title>    Extension tab group (Cortana)
  --tab-group-color <color>
  --[no-]background            Default on in extension mode
  --[no-]resume-session        Default on in extension mode
  --close-tabs-on-disconnect   Default off
  --output-dir <dir>           Directory for named screenshots and snapshots
  --timeout-action <ms>        Default 15000
  --timeout-navigation <ms>    Default 30000
  --headless                   Run isolated headless Chromium for testing
  --isolated-profile           Permit Edge only with --headless and a fresh temporary profile
  --help`;

function timeout(value: string): number {
  if (!/^\d+$/.test(value) || !Number.isSafeInteger(Number(value)))
    throw new Error('Timeout must be a non-negative integer in milliseconds.');
  return Number(value);
}

export function parseOptions(args: string[], env: NodeJS.ProcessEnv) {
  const flag = { type: 'boolean' } as const;
  const text = { type: 'string' } as const;
  const { values } = parseArgs({
    args, allowNegative: true,
    options: {
      help: flag, 'shared-background': flag, 'isolated-profile': flag, headless: flag, extension: flag, browser: text, profile: text,
      'executable-path': text, 'tab-group-title': text, 'tab-group-color': text,
      background: flag, 'resume-session': flag, 'close-tabs-on-disconnect': flag,
      'output-dir': text, 'timeout-action': text, 'timeout-navigation': text,
    },
  });
  const headless = values.headless ?? false;
  const extension = !headless && (values.extension ?? /^(1|true|yes)$/i.test(env.PLAYWRIGHT_MCP_EXTENSION ?? ''));
  const shared = values['shared-background'] === true;
  if (args.includes('--shared-background') && !shared)
    throw new Error('Conflicting shared background options.');
  if (shared && (headless || extension || values.background === false || values['resume-session'] ||
      values['executable-path'] || values.profile || values.browser))
    throw new Error('Shared background mode cannot use the Playwright extension, launch options or session restore.');
  const isolatedProfile = values['isolated-profile'] ?? false;
  if (isolatedProfile && !headless) throw new Error('--isolated-profile requires --headless.');
  return {
    shared, isolatedProfile, help: values.help ?? false, headless, extension,
    browser: values.browser ?? env.PLAYWRIGHT_MCP_BROWSER ?? 'msedge',
    profile: values.profile ?? env.PLAYWRIGHT_MCP_PROFILE ?? 'Default',
    executablePath: values['executable-path'] ?? env.PLAYWRIGHT_MCP_EXECUTABLE_PATH,
    tabGroupTitle: values['tab-group-title'] ?? 'Cortana',
    tabGroupColor: values['tab-group-color'],
    background: values.background ?? extension,
    resumeSession: values['resume-session'] ?? extension,
    closeTabsOnDisconnect: values['close-tabs-on-disconnect'] ?? false,
    outputDir: values['output-dir'] ?? process.cwd(),
    actionTimeout: timeout(values['timeout-action'] ?? '15000'),
    navigationTimeout: timeout(values['timeout-navigation'] ?? '30000'),
  };
}

export type Options = ReturnType<typeof parseOptions>;

export function redact(text: string, secret?: string): string {
  if (!secret) return text;
  const encoded = encodeURIComponent(secret);
  const form = encoded.replaceAll('%20', '+').replace(/[!'()~]/g,
    ch => '%' + ch.charCodeAt(0).toString(16).toUpperCase());
  for (const value of new Set([secret, encoded, form]))
    text = text.replaceAll(value, '[redacted]');
  return text;
}

async function main(secret?: string) {
  const options = parseOptions(process.argv.slice(2), process.env);
  if (options.help) {
    process.stdout.write(usage + '\n');
    return;
  }
  const address = process.env.CORTANA_SHARED_CDP_WS;
  delete process.env.CORTANA_SHARED_CDP_WS;
  const profile = process.env.CORTANA_SHARED_PROFILE_DIR;
  delete process.env.CORTANA_SHARED_PROFILE_DIR;
  const server = new McpServer({ name: 'cortana-browser-mcp', version: '0.1.0' });
  let browser: Pick<BrowserSession, 'close' | 'forceKillSync'>;
  if (options.shared) {
    browser = registerShared(server, address, options.navigationTimeout, profile, options.executablePath);
  } else {
    if (!options.extension && !options.headless) throw new Error('Specify --shared-background, --extension or --headless.');
    const { chromium } = await import('playwright-core');
    const session = new BrowserSession(options, chromium, options.extension ? secret : undefined);
    registerTools(server, session, options.outputDir, text => redact(text, secret));
    browser = session;
  }

  let shutdownPromise: Promise<void> | undefined;
  const shutdown = () => {
    if (shutdownPromise) return;
    const hardStop = setTimeout(() => {
      browser.forceKillSync();
      process.exit(process.exitCode ?? 0);
    }, 2500);
    hardStop.unref();
    shutdownPromise = Promise.allSettled([server.close(), browser.close()]).then(results => {
      clearTimeout(hardStop);
      if (results.some(result => result.status === 'rejected')) process.exitCode = 1;
      process.exit(process.exitCode ?? 0);
    });
  };
  // Keep signal listeners installed throughout teardown so a follow-up SIGTERM/SIGINT
  // cannot kill Node before the headless browser process group is reaped.
  process.on('SIGINT', shutdown);
  process.on('SIGTERM', shutdown);
  process.once('exit', () => browser.forceKillSync());
  process.stdin.once('end', shutdown);
  process.stdin.once('close', shutdown);
  server.server.onclose = shutdown;
  await server.connect(new StdioServerTransport());
}

if (import.meta.main) {
  const secret = process.env.PLAYWRIGHT_MCP_EXTENSION_TOKEN;
  // Keep credentials out of child environments and Playwright debug output.
  delete process.env.PLAYWRIGHT_MCP_EXTENSION_TOKEN;
  delete process.env.DEBUG;
  delete process.env.PWDEBUG;
  await main(secret).catch(error => {
    process.stderr.write(redact(error.message, secret) + '\n');
    process.exitCode = 1;
  });
}
