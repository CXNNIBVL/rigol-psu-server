<script lang="ts">
  import { onMount, untrack } from 'svelte';
  import uPlot from 'uplot';
  import 'uplot/dist/uPlot.min.css';
  import { ApiFailure, getHistory } from '../api';
  import {
    channelKey,
    emptySeries,
    merge,
    QUANTITIES,
    type LiveRecorder,
    type Quantity,
    type Series,
  } from '../history';
  import type { DeviceView } from '../types';

  let { devices, recorder }: { devices: DeviceView[]; recorder: LiveRecorder } = $props();

  // dark steps of the reference categorical palette, in fixed order; checked
  // against the dark surface. The colour belongs to the channel (its place on
  // the bench), never to its place in the selection.
  const COLORS = ['#338ced', '#e76624', '#00a888', '#d28e05', '#e24d8b', '#0aac23', '#9887ef', '#eb6263'];
  const AXIS = '#9c9c9c';
  const GRID = 'rgba(255,255,255,0.07)';

  const RANGES = [
    { label: '5 min', secs: 300 },
    { label: '30 min', secs: 1800 },
    { label: '2 h', secs: 7200 },
    { label: '24 h', secs: 86400 },
  ];
  const UNITS: Record<Quantity, { title: string; unit: string; digits: number }> = {
    volt: { title: 'Voltage', unit: 'V', digits: 4 },
    curr: { title: 'Current', unit: 'A', digits: 4 },
    power: { title: 'Power', unit: 'W', digits: 4 },
  };
  const STORE = 'rigol-psu.plot';

  // 24 h clock in local time; uPlot's default is a 12 h one whatever the locale
  const two = (n: number) => String(n).padStart(2, '0');
  const clock = (d: Date, secs: boolean) =>
    `${two(d.getHours())}:${two(d.getMinutes())}${secs ? ':' + two(d.getSeconds()) : ''}`;
  // the date under the first tick and wherever the day changes
  function ticks(splits: number[], incr: number): string[] {
    return splits.map((v, i) => {
      const d = new Date(v * 1000);
      const prev = i > 0 ? new Date(splits[i - 1]! * 1000) : null;
      const label = clock(d, incr < 60);
      return !prev || prev.getDate() !== d.getDate()
        ? `${label}\n${d.getDate()}.${d.getMonth() + 1}.`
        : label;
    });
  }

  const channels = $derived(
    devices.flatMap((d) =>
      d.channels.map((c) => ({
        key: channelKey(d.slot, c.id),
        slot: d.slot,
        id: c.id,
        label: `${d.label} ${c.id}`,
        logging: c.logging,
      })),
    ),
  );
  const indexOf = (key: string) => channels.findIndex((c) => c.key === key);
  const colorOf = (key: string) => COLORS[indexOf(key) % COLORS.length];
  // past eight channels the hues repeat, dashed, so no two lines look the same
  const dashOf = (key: string) => (indexOf(key) >= COLORS.length ? [6, 4] : undefined);

  const saved = load();
  let selected = $state<string[]>(saved.selected);
  let range = $state<number>(saved.range);
  // a dragged selection; while set the plot holds still instead of following now
  let zoom = $state<[number, number] | null>(null);
  let error = $state<string | null>(null);

  const shown = $derived(channels.filter((c) => selected.includes(c.key)));
  const liveOnly = $derived(shown.filter((c) => !c.logging));
  // strings, so the effects below only re-run when these really change and not
  // on every snapshot that rebuilds `devices`
  const shownKeys = $derived(shown.map((c) => c.key).join(','));
  const loggedKeys = $derived(
    shown
      .filter((c) => c.logging)
      .map((c) => c.key)
      .join(','),
  );

  function load(): { selected: string[]; range: number } {
    try {
      const v = JSON.parse(localStorage.getItem(STORE) ?? '{}');
      return {
        selected: Array.isArray(v.selected) ? v.selected : [],
        range: RANGES.some((r) => r.secs === v.range) ? v.range : 1800,
      };
    } catch {
      return { selected: [], range: 1800 };
    }
  }

  $effect(() => {
    localStorage.setItem(STORE, JSON.stringify({ selected, range }));
  });

  function toggle(key: string) {
    selected = selected.includes(key) ? selected.filter((k) => k !== key) : [...selected, key];
  }

  // -- data -----------------------------------------------------------------

  // what the CSV log held when it was fetched, per channel; the live samples
  // carry on from there
  const logged = new Map<string, Series>();

  async function fetchLogs(since: number) {
    error = null;
    await Promise.all(
      shown
        .filter((c) => c.logging)
        .map(async (c) => {
          try {
            logged.set(c.key, await getHistory(c.slot, c.id, since, 3000));
          } catch (e) {
            logged.set(c.key, emptySeries());
            error = e instanceof ApiFailure ? e.detail.message : String(e);
          }
        }),
    );
    draw();
  }

  $effect(() => {
    // once per window and set of logged channels; the live samples carry on
    // from what was fetched
    const secs = range;
    void loggedKeys;
    untrack(() => void fetchLogs(Math.floor(Date.now() / 1000) - secs));
  });

  function window_(): [number, number] {
    if (zoom) return zoom;
    const now = Date.now() / 1000;
    return [now - range, now];
  }

  function seriesOf(key: string, since: number): Series {
    return merge(logged.get(key) ?? emptySeries(), recorder.get(key), since);
  }

  // -- charts ---------------------------------------------------------------

  let host = $state<HTMLDivElement | null>(null);
  const charts: Partial<Record<Quantity, uPlot>> = {};
  const holders: Partial<Record<Quantity, HTMLDivElement>> = {};

  function build() {
    for (const q of QUANTITIES) {
      charts[q]?.destroy();
      delete charts[q];
      const el = holders[q];
      if (!el || shown.length === 0) continue;
      const { unit, digits } = UNITS[q];
      const fmt = (v: number | null | undefined) =>
        v == null ? '–' : `${v.toFixed(digits)} ${unit}`;
      charts[q] = new uPlot(
        {
          width: el.clientWidth || 800,
          height: 190,
          cursor: {
            // one crosshair across all three charts
            sync: { key: 'rigol-plot' },
            drag: { x: true, y: false, setScale: false },
          },
          legend: { live: true },
          scales: { x: { time: true, range: () => window_() } },
          axes: [
            {
              stroke: AXIS,
              grid: { stroke: GRID, width: 1 },
              ticks: { stroke: GRID, width: 1 },
              values: (_u, splits, _axis, _space, incr) => ticks(splits, incr),
            },
            {
              stroke: AXIS,
              grid: { stroke: GRID, width: 1 },
              ticks: { stroke: GRID, width: 1 },
              // wide enough for the longest label, "16.0018 V" needs more
              // than a fixed width when zoomed in
              size: (_u, values) =>
                values?.length ? Math.max(...values.map((v) => v.length)) * 7.5 + 18 : 70,
              // as many decimals as the tick step needs, zoomed in on a
              // flat rail fixed ones would print the same label twice
              values: (_u, vals, _axis, _space, incr) => {
                const d = Math.min(6, Math.max(0, -Math.floor(Math.log10(incr) + 1e-9)));
                return vals.map((v) => `${v.toFixed(d)} ${unit}`);
              },
            },
          ],
          series: [
            { value: (_u, v) => (v == null ? '–' : clock(new Date(v * 1000), true)) },
            ...shown.map((c) => ({
              label: c.label,
              stroke: colorOf(c.key),
              dash: dashOf(c.key),
              width: 2,
              points: { show: false },
              value: (_u: uPlot, v: number | null) => fmt(v),
            })),
          ],
          hooks: {
            setSelect: [
              (u) => {
                if (u.select.width < 5) return;
                zoom = [u.posToVal(u.select.left, 'x'), u.posToVal(u.select.left + u.select.width, 'x')];
                u.setSelect({ left: 0, top: 0, width: 0, height: 0 }, false);
                draw();
              },
            ],
          },
        },
        [[]],
        el,
      );
    }
    draw();
  }

  function draw() {
    if (shown.length === 0) return;
    const [since] = window_();
    const per = shown.map((c) => seriesOf(c.key, since));
    for (const q of QUANTITIES) {
      const chart = charts[q];
      if (!chart) continue;
      const tables = per.map((s) => [s.t, s[q]] as uPlot.AlignedData);
      // explicit nulls stay gaps; the fill between channels sampled at
      // different times is undefined, which uPlot draws across
      const data = uPlot.join(tables, tables.map(() => [1]));
      chart.setData(data);
    }
  }

  function backToLive() {
    zoom = null;
    draw();
  }

  $effect(() => {
    // rebuild when the plotted channels change; the tick only feeds data
    void shownKeys;
    if (host) untrack(build);
  });

  onMount(() => {
    const tick = setInterval(() => {
      if (!zoom) draw();
    }, 1000);
    const resize = new ResizeObserver(() => {
      for (const q of QUANTITIES) {
        const el = holders[q];
        if (el && charts[q]) charts[q]!.setSize({ width: el.clientWidth, height: 190 });
      }
    });
    if (host) resize.observe(host);
    return () => {
      clearInterval(tick);
      resize.disconnect();
      for (const q of QUANTITIES) charts[q]?.destroy();
    };
  });
</script>

<section class="space-y-4" data-testid="plot-panel">
  <div>
    <h2 class="h3">Plot</h2>
    <p class="text-sm opacity-70">
      Pick channels to plot. Channels with "Log" on reach back through the CSV log;
      the others only show what this page has seen since it was opened.
    </p>
  </div>

  <div class="flex flex-wrap items-center gap-2" role="group" aria-label="Channels to plot">
    {#each channels as c (c.key)}
      <button
        type="button"
        class="btn btn-sm {selected.includes(c.key)
          ? 'preset-tonal-primary'
          : 'preset-outlined-surface-500 opacity-60 hover:opacity-100'}"
        aria-pressed={selected.includes(c.key)}
        onclick={() => toggle(c.key)}
        data-testid="plot-toggle-{c.slot}-{c.id}"
      >
        <!-- the line key, the same colour and dash as the plotted line -->
        <svg width="18" height="6" aria-hidden="true">
          <line
            x1="0"
            y1="3"
            x2="18"
            y2="3"
            stroke={colorOf(c.key)}
            stroke-width="2"
            stroke-dasharray={dashOf(c.key)?.join(' ')}
          />
        </svg>
        {c.label}
        {#if c.logging}<span class="text-xs opacity-60" title="Has a CSV log">●</span>{/if}
      </button>
    {/each}
  </div>

  <div class="flex flex-wrap items-center gap-2" role="group" aria-label="Time range">
    {#each RANGES as r (r.secs)}
      <button
        type="button"
        class="btn btn-sm {range === r.secs && !zoom ? 'preset-filled-primary-500' : 'preset-tonal'}"
        aria-pressed={range === r.secs && !zoom}
        onclick={() => {
          range = r.secs;
          backToLive();
        }}
      >
        {r.label}
      </button>
    {/each}
    {#if zoom}
      <button type="button" class="btn btn-sm preset-filled-primary-500" onclick={backToLive}>
        Back to live
      </button>
      <span class="text-xs opacity-60">Zoomed in, holding still.</span>
    {:else}
      <span class="text-xs opacity-60">Drag across a plot to zoom in.</span>
    {/if}
  </div>

  {#if liveOnly.length > 0}
    <p class="text-xs opacity-60" data-testid="plot-live-only">
      Only since this page was opened: {liveOnly.map((c) => c.label).join(', ')}. Switch
      "Log" on in the channel row to keep a history.
    </p>
  {/if}

  {#if error}
    <p class="preset-tonal-error p-3 rounded text-sm" role="alert">{error}</p>
  {/if}

  {#if shown.length === 0}
    <p class="opacity-60" data-testid="plot-empty">No channel picked.</p>
  {/if}

  <div bind:this={host} class="space-y-4" class:hidden={shown.length === 0}>
    {#each QUANTITIES as q (q)}
      <div class="card preset-outlined-surface-200-800 p-3">
        <h3 class="text-sm font-semibold opacity-80 mb-1">{UNITS[q].title}</h3>
        <div bind:this={holders[q]} data-testid="plot-{q}"></div>
      </div>
    {/each}
  </div>
</section>

<style>
  /* uPlot's legend in the app's text inks, not its light default */
  :global(.u-legend) {
    color: #cfcfcf;
    font-size: 0.75rem;
  }
  /* a line key like on the toggles, not a filled box */
  :global(.u-legend .u-marker) {
    height: 0 !important;
    width: 1rem !important;
    border-width: 2px 0 0 0 !important;
    background: none !important;
    vertical-align: middle;
  }
  :global(.u-legend .u-series:first-child .u-marker) {
    display: none;
  }
  :global(.u-select) {
    background: rgba(255, 255, 255, 0.08);
  }
</style>
