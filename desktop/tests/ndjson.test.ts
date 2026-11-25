import { describe, expect, it, vi } from 'vitest';
import { Lines, Rpc } from '../src/main/ndjson';

describe('NDJSON', () => {
  it('frames split JSON, multibyte UTF-8, CRLF and a final line', () => {
    const result: string[] = [];
    const lines = new Lines((line) => result.push(line));
    const bytes = Buffer.from('{"text":"你好🌿"}\r\n{"id":1}\n{"id":2}');
    for (const byte of bytes) lines.push(Buffer.from([byte]));
    lines.finish();
    expect(result).toEqual(['{"text":"你好🌿"}', '{"id":1}', '{"id":2}']);
  });

  it('correlates out-of-order replies independently of unsolicited events', async () => {
    const sent: string[] = [];
    const event = vi.fn();
    const rpc = new Rpc((line) => sent.push(line), event);
    const slow = rpc.request('sleep');
    const fast = rpc.request('history', { before: 8 });
    expect(sent.map((line) => JSON.parse(line))).toEqual([
      { id: 1, method: 'sleep' }, { id: 2, method: 'history', params: { before: 8 } },
    ]);
    rpc.receive('{"event":"activity","sleeping":true}');
    rpc.receive('{"id":2,"result":{"items":[]}}');
    await expect(fast).resolves.toEqual({ items: [] });
    expect(event).toHaveBeenCalledWith({ event: 'activity', sleeping: true });
    rpc.receive('{"id":1,"result":{"summary":"完成"}}');
    await expect(slow).resolves.toEqual({ summary: '完成' });
  });

  it('rejects a request error and pending requests on disconnect', async () => {
    const rpc = new Rpc(() => {}, () => {});
    expect(rpc.receive('not JSON')).toBe(false);
    const failed = rpc.request('answer');
    const pending = rpc.request('sleep');
    rpc.receive('{"id":1,"error":"请求已结束"}');
    rpc.disconnect('后端已断开');
    await expect(failed).rejects.toThrow('请求已结束');
    await expect(pending).rejects.toThrow('后端已断开');
  });

  it('clears a failed write and never reuses its request ID', async () => {
    const rpc = new Rpc((line, complete) => {
      if (JSON.parse(line).id === 1) complete(new Error('pipe closed'));
    }, () => {});
    await expect(rpc.request('stop')).rejects.toThrow('pipe closed');
    const second = rpc.request('stop');
    rpc.receive('{"id":1,"result":{}}');
    rpc.receive('{"id":2,"result":{"stopped":false}}');
    await expect(second).resolves.toEqual({ stopped: false });
  });
});
