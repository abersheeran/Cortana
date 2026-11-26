const resetAfter = 5 * 60_000;
const maxDelay = 60_000;

export class RestartBackoff {
  #nextDelay: number;
  #readyAt: number | null = null;
  #timer: ReturnType<typeof setTimeout> | undefined;

  constructor(private readonly firstDelay = 1000) {
    this.#nextDelay = firstDelay;
  }

  ready() {
    this.#readyAt = Date.now();
  }

  disconnected() {
    if (this.#readyAt !== null && Date.now() - this.#readyAt >= resetAfter) this.#nextDelay = this.firstDelay;
    this.#readyAt = null;
  }

  schedule(restart: () => void) {
    this.cancel();
    const delay = this.#nextDelay;
    this.#nextDelay = Math.min(delay * 2, maxDelay);
    this.#timer = setTimeout(() => {
      this.#timer = undefined;
      restart();
    }, delay);
    return Date.now() + delay;
  }

  cancel() {
    clearTimeout(this.#timer);
    this.#timer = undefined;
  }
}
