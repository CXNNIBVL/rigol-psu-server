<script lang="ts">
  import {
    ApiFailure,
    getLogSettings,
    listLogFiles,
    logFileUrl,
    setLogInterval,
  } from '../api';
  import { clockTime, fileSize, span } from '../format';
  import type { DeviceView, LogFile, LogSettings } from '../types';

  let { devices }: { devices: DeviceView[] } = $props();

  let settings = $state<LogSettings | null>(null);
  let interval = $state<string | null>(null);
  let error = $state<string | null>(null);
  let saved = $state(false);
  let busy = $state(false);

  const shown = $derived(interval ?? (settings ? String(settings.interval_secs) : ''));
  const dirty = $derived(
    interval !== null && settings !== null && Number(interval) !== settings.interval_secs,
  );

  // Which channels log is switched in the channel rows; here it is only listed,
  // so the settings say what they apply to.
  const logging = $derived(
    devices.flatMap((d) =>
      d.channels.filter((c) => c.logging).map((c) => ({ device: d, channel: c })),
    ),
  );

  let files = $state<LogFile[] | null>(null);
  let filesBusy = $state(false);

  // the label the bench shows, the slot if the config no longer has it
  const labelOf = (f: LogFile) =>
    `${devices.find((d) => d.slot === f.slot)?.label ?? f.slot} ${f.channel}`;

  async function load() {
    try {
      settings = await getLogSettings();
      error = null;
    } catch (e) {
      error = e instanceof ApiFailure ? e.detail.message : String(e);
    }
    await loadFiles();
  }

  async function loadFiles() {
    filesBusy = true;
    try {
      files = await listLogFiles();
    } catch (e) {
      error = e instanceof ApiFailure ? e.detail.message : String(e);
    } finally {
      filesBusy = false;
    }
  }

  $effect(() => {
    void load();
  });

  async function save() {
    if (!dirty) return;
    error = null;
    saved = false;
    busy = true;
    try {
      settings = await setLogInterval(Number(shown));
      interval = null;
      saved = true;
    } catch (e) {
      error = e instanceof ApiFailure ? e.detail.message : String(e);
    } finally {
      busy = false;
    }
  }

  function onKey(event: KeyboardEvent) {
    if (event.key === 'Enter') {
      event.preventDefault();
      void save();
    } else if (event.key === 'Escape') {
      interval = null;
    }
  }
</script>

<section class="space-y-3" data-testid="log-settings">
  <div>
    <h2 class="h3">CSV logging</h2>
    <p class="text-sm opacity-70">
      Voltage, current and power of the channels switched to "Log" on the bench,
      one file per channel and UTC day on the server.
    </p>
  </div>

  {#if settings}
    <div class="card preset-outlined-surface-200-800 p-4 space-y-3 max-w-2xl">
      <label class="flex items-center gap-2 text-sm">
        <span class="w-24 opacity-70">Interval</span>
        <input
          class="input w-28 text-right"
          type="number"
          step="0.5"
          min={settings.min_interval_secs}
          max={settings.max_interval_secs}
          aria-label="Log interval"
          value={shown}
          oninput={(e) => {
            interval = e.currentTarget.value;
            saved = false;
          }}
          onkeydown={onKey}
          disabled={busy}
        />
        <span class="opacity-60">s</span>
        <button
          type="button"
          class="btn btn-sm preset-filled-primary-500"
          onclick={save}
          disabled={!dirty || busy}
        >
          Save
        </button>
        {#if saved}
          <span class="text-xs opacity-60" role="status">Saved, applies at once</span>
        {/if}
      </label>
      <p class="text-xs opacity-60">
        {settings.min_interval_secs} s to {settings.max_interval_secs} s. Faster than
        {settings.min_interval_secs} s would only repeat the same reading, the supplies
        are read that often.
      </p>

      <div class="flex gap-2 text-sm">
        <span class="w-24 shrink-0 opacity-70">Directory</span>
        <span>
          <code data-testid="log-dir">{settings.dir}</code>
          <span class="block text-xs opacity-60">
            Set in the server's config file, not here.
          </span>
        </span>
      </div>

      <div class="flex gap-2 text-sm">
        <span class="w-24 shrink-0 opacity-70">Logging</span>
        {#if logging.length === 0}
          <span class="opacity-60" data-testid="log-channels">
            No channel. Switch "Log" on in a channel row on the bench.
          </span>
        {:else}
          <ul data-testid="log-channels">
            {#each logging as { device, channel } (device.slot + channel.id)}
              <li>
                {device.label} {channel.id}
                <code class="text-xs opacity-60">{device.slot}_{channel.id}_&lt;day&gt;.csv</code>
              </li>
            {/each}
          </ul>
        {/if}
      </div>
    </div>
  {/if}

  {#if files}
    <div class="space-y-2">
      <div class="flex items-center gap-3">
        <h3 class="font-semibold">Files</h3>
        <button
          type="button"
          class="btn btn-sm preset-tonal"
          onclick={loadFiles}
          disabled={filesBusy}
        >
          Refresh
        </button>
      </div>
      {#if files.length === 0}
        <p class="text-sm opacity-60" data-testid="log-files-empty">
          No CSV files yet. They appear once a channel logs.
        </p>
      {:else}
        <p class="text-xs opacity-60">
          Columns in every file: time_utc, unix_s, volt, curr, power, output_on, status.
          Empty values are rows written while the supply was not answering.
        </p>
        <div class="card preset-outlined-surface-200-800 overflow-x-auto max-w-4xl">
          <table class="table text-sm" data-testid="log-files">
            <thead>
              <tr>
                <th>Channel</th>
                <th>Day (UTC)</th>
                <th>Data</th>
                <th class="text-right">Rows</th>
                <th class="text-right">Size</th>
                <th><span class="sr-only">Download</span></th>
              </tr>
            </thead>
            <tbody>
              {#each files as f (f.name)}
                <tr data-testid="log-file-{f.name}">
                  <td class="whitespace-nowrap">{labelOf(f)}</td>
                  <td class="whitespace-nowrap tabular-nums">{f.day}</td>
                  <td class="whitespace-nowrap tabular-nums">
                    {#if f.first !== null && f.last !== null}
                      {clockTime(f.first)}–{clockTime(f.last)}
                      <span class="opacity-60">({span(f.last - f.first)})</span>
                    {:else}
                      <span class="opacity-60">empty</span>
                    {/if}
                  </td>
                  <td class="text-right tabular-nums">{f.rows.toLocaleString()}</td>
                  <td class="text-right tabular-nums whitespace-nowrap">{fileSize(f.size_bytes)}</td>
                  <td class="text-right">
                    <a
                      class="btn btn-sm preset-filled-primary-500"
                      href={logFileUrl(f.name)}
                      download={f.name}
                      aria-label="Download {f.name}"
                    >
                      Download
                    </a>
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
        <p class="text-xs opacity-60">
          Data times in local time. The files are never deleted by the server.
        </p>
      {/if}
    </div>
  {/if}

  {#if error}
    <p class="preset-tonal-error p-3 rounded text-sm" role="alert" data-testid="log-error">
      {error}
    </p>
  {/if}
</section>
