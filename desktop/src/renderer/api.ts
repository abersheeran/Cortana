import type { DesktopApi, DesktopBridge } from '../shared/desktop.js';
import { unwrapReply } from '../shared/protocol.js';

declare global {
  interface Window { cortana: DesktopBridge }
}

export const api: DesktopApi = {
  ...window.cortana,
  request: async (method, ...args) => unwrapReply(await window.cortana.request(method, ...args)),
};
