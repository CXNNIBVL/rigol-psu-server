import { afterEach, describe, expect, it, vi } from 'vitest';
import { render, screen } from '@testing-library/svelte';
import userEvent from '@testing-library/user-event';
import LogSettingsPanel from '../components/LogSettingsPanel.svelte';
import { channel, device } from './fixtures';

const SETTINGS = {
  dir: '/var/lib/rigol-psu/log',
  interval_secs: 1,
  min_interval_secs: 0.5,
  max_interval_secs: 3600,
};

const FILE = {
  name: 'psu1_CH1_2026-12-17.csv',
  slot: 'psu1',
  channel: 'CH1',
  day: '2026-12-17',
  suffix: null,
  size_bytes: 5_200_000,
  compressed: false,
  rows: 86_400,
  first: 1797465600,
  last: 1797465600 + 3 * 3600 + 12 * 60,
};

function serve(put: (body: { interval_secs: number }) => Response, files: unknown[] = []) {
  const sent: unknown[] = [];
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string, init?: RequestInit) => {
      if (url.endsWith('/log/new-file')) {
        sent.push([url, JSON.parse(String(init?.body))]);
        return { ok: true, status: 200, json: async () => ({ file: 'x.csv' }) } as Response;
      }
      if (init?.method === 'PUT') {
        const body = JSON.parse(String(init.body));
        sent.push(body);
        return put(body);
      }
      if (url === '/api/log/files') {
        return { ok: true, status: 200, json: async () => files } as Response;
      }
      return { ok: true, status: 200, json: async () => SETTINGS } as Response;
    }),
  );
  return sent;
}

const ok = (body: unknown) => ({ ok: true, status: 200, json: async () => body }) as Response;

describe('LogSettingsPanel', () => {
  afterEach(() => vi.unstubAllGlobals());

  it('shows the interval, the read only directory and which channels log', async () => {
    serve(() => ok(SETTINGS));
    render(LogSettingsPanel, {
      devices: [
        device({ channels: [channel({ logging: true }), channel({ id: 'CH2' })] }),
      ],
    });

    expect(await screen.findByLabelText('Log interval')).toHaveValue(1);
    expect(screen.getByTestId('log-dir')).toHaveTextContent('/var/lib/rigol-psu/log');
    expect(screen.getByTestId('log-channels')).toHaveTextContent('Bench Left CH1');
    expect(screen.getByTestId('log-channels')).not.toHaveTextContent('CH2');
  });

  it('says so when no channel logs', async () => {
    serve(() => ok(SETTINGS));
    render(LogSettingsPanel, { devices: [device()] });
    expect(await screen.findByTestId('log-channels')).toHaveTextContent('No channel');
  });

  it('saves a changed interval', async () => {
    const sent = serve((body) => ok({ ...SETTINGS, ...body }));
    render(LogSettingsPanel, { devices: [device()] });

    const input = await screen.findByLabelText('Log interval');
    expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled();
    await userEvent.clear(input);
    await userEvent.type(input, '5');
    await userEvent.click(screen.getByRole('button', { name: 'Save' }));

    expect(sent).toEqual([{ interval_secs: 5 }]);
    expect(await screen.findByRole('status')).toHaveTextContent('Saved');
    expect(input).toHaveValue(5);
  });

  it('shows why the server refused an interval', async () => {
    serve(
      () =>
        ({
          ok: false,
          status: 400,
          json: async () => ({ code: 'VALIDATION_FAILED', message: 'out of range' }),
        }) as Response,
    );
    render(LogSettingsPanel, { devices: [device()] });

    const input = await screen.findByLabelText('Log interval');
    await userEvent.clear(input);
    await userEvent.type(input, '0.1');
    await userEvent.click(screen.getByRole('button', { name: 'Save' }));

    expect(await screen.findByRole('alert')).toHaveTextContent('out of range');
  });

  it('lists the files with what is in them and a download link', async () => {
    serve(() => ok(SETTINGS), [FILE]);
    render(LogSettingsPanel, { devices: [device()] });

    const row = await screen.findByTestId('log-file-psu1_CH1_2026-12-17.csv');
    expect(row).toHaveTextContent('Bench Left CH1');
    expect(row).toHaveTextContent('2026-12-17');
    expect(row).toHaveTextContent('(3 h 12 min)');
    expect(row).toHaveTextContent('86,400');
    expect(row).toHaveTextContent('5.2 MB');
    expect(row).not.toHaveTextContent('gz');
    const link = screen.getByRole('link', { name: 'Download psu1_CH1_2026-12-17.csv' });
    expect(link).toHaveAttribute('href', '/api/log/files/psu1_CH1_2026-12-17.csv');
  });

  it('says so when there are no files yet', async () => {
    serve(() => ok(SETTINGS), []);
    render(LogSettingsPanel, { devices: [device()] });
    expect(await screen.findByTestId('log-files-empty')).toBeInTheDocument();
  });

  it('starts a new file for a logging channel, with the name made file safe', async () => {
    const sent = serve(() => ok(SETTINGS));
    render(LogSettingsPanel, { devices: [device({ channels: [channel({ logging: true })] })] });

    const input = await screen.findByLabelText('Name for the new Bench Left CH1 file');
    await userEvent.type(input, 'ttc test #2');
    expect(screen.getByText('ttc-test-2')).toBeInTheDocument();
    await userEvent.click(screen.getByRole('button', { name: 'New file' }));

    expect(sent).toContainEqual([
      '/api/devices/psu1/channels/CH1/log/new-file',
      { label: 'ttc-test-2' },
    ]);
  });

  it('shows which file a channel writes to and what a started file is', async () => {
    serve(() => ok(SETTINGS), [
      { ...FILE, name: 'psu1_CH1_2026-12-17_143005_run.csv', suffix: '143005_run' },
    ]);
    render(LogSettingsPanel, {
      devices: [device({ channels: [channel({ logging: true, log_suffix: '143005_run' })] })],
    });

    expect(await screen.findByTestId('log-channel-psu1-CH1')).toHaveTextContent(
      'psu1_CH1_<day>_143005_run.csv',
    );
    expect(await screen.findByTestId('log-file-psu1_CH1_2026-12-17_143005_run.csv')).toHaveTextContent(
      new RegExp(`started ${new Date(Date.UTC(2026, 11, 17, 14, 30, 5)).toLocaleTimeString('en-GB', { hour12: false })} · run`),
    );
  });

  it('marks a packed file, the download stays a plain csv', async () => {
    serve(() => ok(SETTINGS), [{ ...FILE, compressed: true, size_bytes: 54_000 }]);
    render(LogSettingsPanel, { devices: [device()] });
    const row = await screen.findByTestId('log-file-psu1_CH1_2026-12-17.csv');
    expect(row).toHaveTextContent('54 kB gz');
    expect(screen.getByRole('link', { name: /Download/ })).toHaveAttribute(
      'href',
      '/api/log/files/psu1_CH1_2026-12-17.csv',
    );
  });
});
