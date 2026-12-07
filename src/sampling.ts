/** A hidden or replaced view must never publish an older, in-flight reading. */
export class DisplaySampler<T> {
  private active = false;
  private stopped = false;
  private reading = false;
  private generation = 0;
  private timer: ReturnType<typeof setTimeout> | undefined;

  constructor(
    private read: () => Promise<T>,
    private receive: (value: T) => void,
    private failed: (error: unknown) => void,
    private reset: () => void,
    private schedule = (callback: () => void) => setTimeout(callback, 2000),
    private cancel = (timer: ReturnType<typeof setTimeout> | undefined) => clearTimeout(timer),
  ) {}

  setActive(active: boolean) {
    if (this.stopped || active === this.active) return;
    this.active = active;
    this.generation++;
    this.cancel(this.timer);
    this.reset();
    if (active) void this.poll();
  }

  dispose() {
    this.stopped = true;
    this.generation++;
    this.cancel(this.timer);
  }

  private async poll() {
    if (this.reading) return;
    this.reading = true;
    const generation = this.generation;
    const current = () => !this.stopped && this.active && generation === this.generation;
    try {
      const result = await this.read();
      if (current()) this.receive(result);
    } catch (error) {
      if (current()) this.failed(error);
    } finally {
      this.reading = false;
      if (current()) this.timer = this.schedule(() => void this.poll());
      // A reopen during a read needs a fresh sample as soon as that read settles.
      else if (!this.stopped && this.active) void this.poll();
    }
  }
}
