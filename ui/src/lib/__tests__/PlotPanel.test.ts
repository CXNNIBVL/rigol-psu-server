import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { render, screen } from '@testing-library/svelte';
import userEvent from '@testing-library/user-event';
import { LiveRecorder } from '../history';
import { channel, device } from './fixtures';

// jsdom has no canvas; what is drawn is uPlot's business, here it is only
// which channels get asked for
vi.mock('uplot', () => {
  class FakePlot {
    static join = (tables: unknown[]) => tables[0] ?? [[]];
    select = { left: 0, width: 0 };
    setData() {}
    setSize() {}
    setSelect() {}
    destroy() {}
  }
  return { default: FakePlot };
});

const { default: PlotPanel } = await import('../components/PlotPanel.svelte');

function bench() {
  return [
    device({
      channels: [channel({ id: 'CH1', logging: true }), channel({ id: 'CH2', logging: false })],
    }),
  ];
}

describe('PlotPanel', () => {
  let urls: string[];

  beforeEach(() => {
    localStorage.clear();
    urls = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) => {
        urls.push(url);
        return {
          ok: true,
          status: 200,
          json: async () => ({ t: [], volt: [], curr: [], power: [], rows_per_point: 1 }),
        } as Response;
      }),
    );
  });
  afterEach(() => vi.unstubAllGlobals());

  it('plots nothing until a channel is picked', () => {
    render(PlotPanel, { devices: bench(), recorder: new LiveRecorder() });
    expect(screen.getByTestId('plot-empty')).toBeInTheDocument();
    expect(urls).toEqual([]);
  });

  it('reads the CSV log of a logging channel, and only that one', async () => {
    render(PlotPanel, { devices: bench(), recorder: new LiveRecorder() });
    await userEvent.click(screen.getByTestId('plot-toggle-psu1-CH1'));
    await userEvent.click(screen.getByTestId('plot-toggle-psu1-CH2'));

    expect(screen.queryByTestId('plot-empty')).not.toBeInTheDocument();
    expect(urls.length).toBeGreaterThan(0);
    expect(urls.every((u) => u.startsWith('/api/devices/psu1/channels/CH1/history?'))).toBe(true);
  });

  it('says which picked channels only have what this page has seen', async () => {
    render(PlotPanel, { devices: bench(), recorder: new LiveRecorder() });
    await userEvent.click(screen.getByTestId('plot-toggle-psu1-CH2'));
    expect(screen.getByTestId('plot-live-only')).toHaveTextContent('Bench Left CH2');
  });

  it('remembers the picked channels', async () => {
    const { unmount } = render(PlotPanel, { devices: bench(), recorder: new LiveRecorder() });
    await userEvent.click(screen.getByTestId('plot-toggle-psu1-CH2'));
    unmount();

    render(PlotPanel, { devices: bench(), recorder: new LiveRecorder() });
    expect(screen.getByTestId('plot-toggle-psu1-CH2')).toHaveAttribute('aria-pressed', 'true');
  });
});
