import { describe, expect, it, vi } from 'vitest';
import { Lines, Rpc } from '../src/main/ndjson';
import { rpcFailure, RpcError, unwrapReply } from '../src/shared/protocol';

describe('NDJSON', () => {
  it('frames split JSON, multibyte UTF-8, CRLF and a final line', () => {
    const result: string[] = [];
    const lines = new Lines((line) => result.push(line));
    const bytes = Buffer.from('{"text":"你好🌿"}\r\n{"id":1}\n{"id":2}');
    for (const byte of bytes) lines.push(Buffer.from([byte]));
    lines.finish();
    expect(result).toEqual(['{"text":"你好🌿"}', '{"id":1}', '{"id":2}']);
  });

  it('discards oversized lines and resumes framing at the next newline', () => {
    const read = vi.fn();
    const overflow = vi.fn();
    const lines = new Lines(read, overflow, 6);
    lines.push(Buffer.from('你'));
    lines.push(Buffer.from('好!'));
    lines.push(Buffer.from('discard\nok\r\n'));
    lines.finish();
    expect(overflow).toHaveBeenCalledTimes(1);
    expect(read.mock.calls).toEqual([['ok']]);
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
    rpc.receive('{"event":"topic","id":2,"title":"第二个话题"}');
    rpc.receive('{"id":2,"result":{"items":[]}}');
    await expect(fast).resolves.toEqual({ items: [] });
    expect(event).toHaveBeenCalledWith({ event: 'activity', sleeping: true });
    expect(event).toHaveBeenCalledWith({ event: 'topic', id: 2, title: '第二个话题' });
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
    rpc.receive('{"id":2,"result":{"stopped":[]}}');
    await expect(second).resolves.toEqual({ stopped: [] });
  });

  it.each(['revision_conflict', 'token_rejected', 'verify_unreachable', 'invalid', undefined])(
    'preserves the optional error code %s through Rpc and a structured IPC reply', async (code) => {
      const rpc = new Rpc(() => {}, () => {});
      const failed = rpc.request('channel_update');
      rpc.receive(JSON.stringify({ id: 1, error: '无法保存配置', code }));
      await expect(failed).rejects.toBeInstanceOf(RpcError);
      const reply = structuredClone(await failed.catch(rpcFailure));
      expect(reply).toEqual({ ok: false, error: '无法保存配置', code });
      expect(() => unwrapReply(reply as ReturnType<typeof rpcFailure>)).toThrow(expect.objectContaining({ code }));
    },
  );
});
