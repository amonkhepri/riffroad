import { afterEach, describe, expect, it, vi } from 'vitest';
import { Perf } from '../src/perf';

interface ProbeChannel {
  port1: { onmessage: ((message: { data: number }) => void) | null; close: ReturnType<typeof vi.fn> };
  port2: { postMessage: ReturnType<typeof vi.fn>; close: ReturnType<typeof vi.fn> };
}

function fixture() {
  const channels: ProbeChannel[] = [];
  class Channel implements ProbeChannel {
    port1: ProbeChannel['port1'] = { onmessage: null, close: vi.fn() };
    port2 = { postMessage: vi.fn(), close: vi.fn() };
    constructor() { channels.push(this); }
  }
  vi.stubGlobal('MessageChannel', Channel);
  vi.stubGlobal('localStorage', { getItem: () => null, setItem: vi.fn() });
  vi.stubGlobal('location', { search: '' });
  const window = new EventTarget();
  const panel = { hidden: true, replaceChildren: vi.fn() };
  const doc = { createElement: () => panel, body: { append: vi.fn() }, defaultView: window };
  vi.stubGlobal('document', doc);
  return { perf: new Perf(doc as unknown as Document), channels, window };
}

afterEach(() => vi.unstubAllGlobals());

describe('frame profiler message channels', () => {
  it('creates no channels for hidden frames or input', () => {
    const { perf, channels, window } = fixture();
    for (let frame = 0; frame < 500; frame++) perf.worked({ engine: 1 });
    window.dispatchEvent(new Event('pointerdown'));
    expect(channels).toHaveLength(0);
  });

  it('reuses one channel, bounds pending frame probes, and closes on hide', () => {
    const { perf, channels } = fixture();
    perf.toggle();
    for (let frame = 0; frame < 500; frame++) perf.worked({ engine: 1 });
    expect(channels).toHaveLength(1);
    const [{ port1, port2 }] = channels;
    expect(port2.postMessage).toHaveBeenCalledTimes(1);
    port1.onmessage?.({ data: port2.postMessage.mock.calls[0][0] as number });
    perf.worked({ engine: 2 });
    expect(port2.postMessage).toHaveBeenCalledTimes(2);
    perf.toggle();
    expect(port1.onmessage).toBeNull();
    expect(port1.close).toHaveBeenCalledOnce();
    expect(port2.close).toHaveBeenCalledOnce();
    perf.worked({ engine: 3 });
    expect(channels).toHaveLength(1);
  });

  it('closes both ports when the page is left', () => {
    const { perf, channels, window } = fixture();
    perf.toggle();
    perf.worked({ engine: 1 });
    window.dispatchEvent(new Event('pagehide'));
    expect(channels[0].port1.close).toHaveBeenCalledOnce();
    expect(channels[0].port2.close).toHaveBeenCalledOnce();
  });
});
