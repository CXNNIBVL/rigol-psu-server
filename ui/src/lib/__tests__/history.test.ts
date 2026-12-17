import { describe, expect, it } from 'vitest';
import { LiveRecorder, merge, withGaps, type Series } from '../history';
import { channel, device } from './fixtures';

const series = (t: number[], v: (number | null)[]): Series => ({
  t,
  volt: v,
  curr: v,
  power: v,
});

describe('history', () => {
  it('records every channel of every frame, a missing reading as null', () => {
    const rec = new LiveRecorder();
    const state = (volt: number | null) => ({
      generation: 1,
      devices: [
        device({
          channels: [
            channel({
              measurement: volt === null ? null : { volt, curr: 0.1, power: volt * 0.1 },
            }),
          ],
        }),
      ],
    });
    rec.push(state(3.3), 100);
    rec.push(state(null), 100.5);

    const s = rec.get('psu1/CH1');
    expect(s.t).toEqual([100, 100.5]);
    expect(s.volt).toEqual([3.3, null]);
    expect(rec.get('psu9/CH1').t).toEqual([]);
  });

  it('forgets what is older than it keeps', () => {
    const rec = new LiveRecorder(10);
    const state = { generation: 1, devices: [device()] };
    for (let t = 0; t < 2000; t++) rec.push(state, t);
    const s = rec.get('psu1/CH1');
    expect(s.t[0]).toBeGreaterThanOrEqual(2000 - 10 - 512);
    expect(s.t.at(-1)).toBe(1999);
  });

  it('takes the log up to where the live samples start', () => {
    const log = series([10, 11, 12, 13], [1, 2, 3, 4]);
    const live = series([12.2, 12.7], [30, 31]);
    const out = merge(log, live, 11);
    expect(out.t).toEqual([11, 12, 12.2, 12.7]);
    expect(out.volt).toEqual([2, 3, 30, 31]);
  });

  it('works with only one of the two', () => {
    expect(merge(series([], []), series([1, 2], [5, 6]), 0).volt).toEqual([5, 6]);
    expect(merge(series([1, 2], [5, 6]), series([], []), 0).volt).toEqual([5, 6]);
  });

  it('breaks the line over a hole instead of bridging it', () => {
    const out = withGaps(series([0, 1, 2, 3, 60, 61], [1, 1, 1, 1, 2, 2]));
    expect(out.volt).toEqual([1, 1, 1, 1, null, 2, 2]);
    expect(out.t[4]).toBeGreaterThan(3);
    expect(out.t[4]).toBeLessThan(60);
  });

  it('leaves an evenly sampled series alone, however sparse', () => {
    const t = [0, 100, 200, 300];
    expect(withGaps(series(t, [1, 2, 3, 4])).t).toEqual(t);
  });
});
