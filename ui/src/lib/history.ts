/**
 * Time series for the plot tab.
 *
 * Two sources: the server's CSV log for channels that log (reaches back before
 * the page was opened), and the live snapshots this page has received (any
 * channel, but only since it was opened). A plotted channel is the log up to
 * where the live samples start, then the live samples.
 *
 * `null` is a gap, never zero: a supply that does not answer, or a stretch
 * with no data at all, breaks the line instead of drawing it down to 0.
 */

import type { ChannelId, SystemState } from './types';

export type Quantity = 'volt' | 'curr' | 'power';
export const QUANTITIES: Quantity[] = ['volt', 'curr', 'power'];

/** Column wise, as uPlot wants it. `t` in unix seconds. */
export interface Series {
  t: number[];
  volt: (number | null)[];
  curr: (number | null)[];
  power: (number | null)[];
}

/** What `GET .../history` returns. */
export interface History extends Series {
  rows_per_point: number;
}

export const channelKey = (slot: string, id: ChannelId) => `${slot}/${id}`;

export function emptySeries(): Series {
  return { t: [], volt: [], curr: [], power: [] };
}

/**
 * The live samples of every channel, one per received snapshot.
 *
 * Plain arrays rather than reactive state: two frames a second for every
 * channel would otherwise re-run every effect that looks at it. The plot reads
 * it on its own timer.
 */
export class LiveRecorder {
  readonly #series = new Map<string, Series>();

  constructor(private readonly keepSecs: number = 24 * 3600) {}

  push(state: SystemState, now: number): void {
    for (const device of state.devices) {
      for (const channel of device.channels) {
        const key = channelKey(device.slot, channel.id);
        let s = this.#series.get(key);
        if (!s) {
          s = emptySeries();
          this.#series.set(key, s);
        }
        const m = channel.measurement;
        s.t.push(now);
        s.volt.push(m?.volt ?? null);
        s.curr.push(m?.curr ?? null);
        s.power.push(m?.power ?? null);
        trimBefore(s, now - this.keepSecs);
      }
    }
  }

  get(key: string): Series {
    return this.#series.get(key) ?? emptySeries();
  }
}

/** Drop everything before `since`, in place. */
function trimBefore(s: Series, since: number): void {
  let n = 0;
  while (n < s.t.length && s.t[n]! < since) n++;
  if (n === 0) return;
  // trim in batches, splicing on every frame would be quadratic
  if (n < 512 && n < s.t.length / 4) return;
  s.t.splice(0, n);
  s.volt.splice(0, n);
  s.curr.splice(0, n);
  s.power.splice(0, n);
}

/** The part of `s` from `since` on, as a copy. */
export function from(s: Series, since: number): Series {
  let i = 0;
  while (i < s.t.length && s.t[i]! < since) i++;
  return {
    t: s.t.slice(i),
    volt: s.volt.slice(i),
    curr: s.curr.slice(i),
    power: s.power.slice(i),
  };
}

/**
 * The log up to where the live samples start, then the live samples, from
 * `since` on. Either may be empty.
 */
export function merge(log: Series, live: Series, since: number): Series {
  const liveFrom = live.t[0] ?? Infinity;
  const out = emptySeries();
  for (const s of [log, live]) {
    for (let i = 0; i < s.t.length; i++) {
      const t = s.t[i]!;
      if (t < since) continue;
      if (s === log && t >= liveFrom) break;
      out.t.push(t);
      for (const q of QUANTITIES) out[q].push(s[q][i] ?? null);
    }
  }
  return withGaps(out);
}

/**
 * Break the line where there is no data for a while (page closed, socket
 * down, logging off): a null between two points much further apart than the
 * series usually is. Without it the line would bridge the hole as if the
 * value had been flat.
 */
export function withGaps(s: Series): Series {
  if (s.t.length < 3) return s;
  const steps = s.t.slice(1).map((t, i) => t - s.t[i]!).sort((a, b) => a - b);
  const typical = steps[Math.floor(steps.length / 2)]!;
  const limit = Math.max(5, 3 * typical);

  const out = emptySeries();
  for (let i = 0; i < s.t.length; i++) {
    const t = s.t[i]!;
    if (i > 0 && t - s.t[i - 1]! > limit) {
      out.t.push((t + s.t[i - 1]!) / 2);
      for (const q of QUANTITIES) out[q].push(null);
    }
    out.t.push(t);
    for (const q of QUANTITIES) out[q].push(s[q][i] ?? null);
  }
  return out;
}
