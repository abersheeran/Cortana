import { once } from 'node:events';
import { createServer } from 'node:http';

export const token = '123456:TEST-placeholder';
export const ownerId = 100000001;
export const botUsername = 'cortana_fixture_bot';

const owner = { id: ownerId, is_bot: false, first_name: 'Fixture Owner' };
const bot = { id: 123456, is_bot: true, first_name: 'Cortana Fixture', username: botUsername };
const chat = { id: ownerId, type: 'private' };
const methods = new Set(['getMe', 'getUpdates', 'sendMessage', 'editMessageText',
  'editMessageReplyMarkup', 'answerCallbackQuery', 'sendChatAction', 'setMessageReaction']);

function json(response, status, body) {
  response.writeHead(status, { 'content-type': 'application/json' });
  response.end(JSON.stringify(body));
}

function ok(response, result) {
  json(response, 200, { ok: true, result });
}

function apiError(response, status) {
  const description = status === 409 ? 'Conflict: terminated by other getUpdates request' : 'Unauthorized';
  json(response, status, { ok: false, error_code: status, description });
}

export async function startMockTelegram() {
  /** @type {{ method: string, body: any, messageId?: number }[]} */
  const calls = [];
  const invalid = [];
  const updates = [];
  const waiters = new Set();
  const errors = new Map();
  let updateId = 0;
  let messageId = 0;

  async function handle(request, response) {
    const method = request.url?.startsWith(`/bot${token}/`) ? request.url.slice(`/bot${token}/`.length) : '';
    if (request.method !== 'POST' || !methods.has(method)) throw new Error('Invalid Bot API request');
    request.setEncoding('utf8');
    let raw = '';
    for await (const part of request) raw += part;
    const body = JSON.parse(raw);
    const call = { method, body, ...(method === 'sendMessage' ? { messageId: ++messageId } : {}) };
    calls.push(call);
    const error = errors.get(method);
    if (error) return apiError(response, error);
    switch (method) {
      case 'getMe': return ok(response, bot);
      case 'getUpdates': {
        const offset = Number(body.offset ?? 0);
        while (updates.length && updates[0].update_id < offset) updates.shift();
        const flush = () => {
          if (response.writableEnded || response.destroyed) return;
          const error = errors.get(method);
          const ready = updates.filter((update) => update.update_id >= offset);
          if (error) apiError(response, error);
          else if (ready.length) ok(response, ready);
        };
        const timer = setTimeout(() => {
          if (!response.writableEnded && !response.destroyed) ok(response, []);
        }, 350);
        waiters.add(flush);
        response.once('close', () => { clearTimeout(timer); waiters.delete(flush); });
        flush();
        return;
      }
      case 'sendMessage': return ok(response, {
        message_id: call.messageId, date: Math.floor(Date.now() / 1000), chat, from: bot, text: body.text,
      });
      default: return ok(response, true);
    }
  }

  const server = createServer((request, response) => {
    void handle(request, response).catch(() => {
      invalid.push('Invalid Bot API request');
      if (!response.headersSent) json(response, 400, { ok: false });
      else response.end();
    });
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const address = server.address();
  if (!address || typeof address === 'string') throw new Error('Mock Telegram has no loopback port');

  function inject(update) {
    updates.push({ update_id: ++updateId, ...update });
    for (const flush of waiters) flush();
  }

  return {
    baseUrl: `http://127.0.0.1:${address.port}`,
    calls,
    invalid,
    pendingPolls: () => waiters.size,
    count: (method) => calls.filter((call) => call.method === method).length,
    fail(method, status) {
      if (status !== null && status !== 401 && status !== 409) throw new Error('Invalid Bot API fixture status');
      if (status === null) errors.delete(method);
      else errors.set(method, status);
      if (method === 'getUpdates') for (const flush of waiters) flush();
    },
    injectMessage(text) {
      inject({ message: { message_id: ++messageId, date: Math.floor(Date.now() / 1000), chat, from: owner, text } });
    },
    injectCallback(messageId, data) {
      inject({ callback_query: {
        id: `fixture-callback-${updateId + 1}`, from: owner, data,
        message: { message_id: messageId, date: Math.floor(Date.now() / 1000), chat, from: bot },
      } });
    },
    async close() {
      const closed = once(server, 'close');
      server.close();
      server.closeAllConnections();
      await closed;
    },
  };
}
