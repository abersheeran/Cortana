import { expect, it } from 'vitest';
import { ownerId, startMockTelegram, token } from '../e2e/mock-telegram.mjs';

it('injects updates into a loopback poll and simulates Telegram errors', async () => {
  const bot = await startMockTelegram();
  const request = (method: string, body: object = {}) => fetch(`${bot.baseUrl}/bot${token}/${method}`, {
    method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body),
  });
  try {
    const me = await request('getMe');
    expect(await me.json()).toMatchObject({ ok: true, result: { is_bot: true } });
    bot.fail('getMe', 401);
    expect((await request('getMe')).status).toBe(401);
    const pending = request('getUpdates', { offset: 0 });
    await expect.poll(bot.pendingPolls, { interval: 10 }).toBe(1);
    bot.injectMessage('测试消息');
    const { result } = await (await pending).json();
    expect(result).toEqual([expect.objectContaining({ message: expect.objectContaining({
      from: expect.objectContaining({ id: ownerId }), text: '测试消息',
    }) })]);
    const next = request('getUpdates', { offset: result[0].update_id + 1 });
    await expect.poll(bot.pendingPolls, { interval: 10 }).toBe(1);
    bot.fail('getUpdates', 409);
    const conflict = await next;
    expect(conflict.status).toBe(409);
    expect(await conflict.json()).toMatchObject({ error_code: 409, description: expect.stringContaining('other getUpdates') });
    expect(bot.invalid).toEqual([]);
  } finally {
    await bot.close();
  }
});
