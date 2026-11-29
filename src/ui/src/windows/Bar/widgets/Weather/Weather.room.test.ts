import { describe, expect, it } from 'vitest';

import { suffixFits, type BarRoom } from './Weather.room';

const room = (changes: Partial<BarRoom> = {}): BarRoom => ({
  zone: 'end',
  slack: { start: 400, center: 0, end: 100 },
  centerOffset: 0,
  squeezed: false,
  ...changes,
});

describe('suffixFits', () => {
  it('shows a hidden suffix only when its zone has the room left', () => {
    expect(suffixFits(false, 60, room())).toBe(true);
    expect(suffixFits(false, 99, room())).toBe(true);
    expect(suffixFits(false, 99.5, room())).toBe(false);
    expect(suffixFits(false, 100, room())).toBe(false);
    expect(suffixFits(false, 60, room({ slack: { start: 400, center: 0, end: 0 } }))).toBe(false);
    expect(suffixFits(false, 60, room({ zone: 'start' }))).toBe(true);
    expect(suffixFits(false, 60, room({ zone: 'center' }))).toBe(true);
    expect(
      suffixFits(false, 60, room({ zone: 'center', slack: { start: 20, center: 0, end: 400 } })),
    ).toBe(false);
  });

  it('never hides a suffix it has just shown', () => {
    for (const slack of [60, 60.5, 61, 61.25, 62, 120]) {
      const end = room({ slack: { start: 400, center: 0, end: slack } });

      if (suffixFits(false, 60, end)) {
        expect(
          suffixFits(true, 60, room({ slack: { start: 400, center: 0, end: slack - 60 } })),
        ).toBe(true);
      }
    }

    for (const side of [29.75, 30, 30.5, 31, 31.25, 32, 90]) {
      const center = room({ zone: 'center', slack: { start: side, center: 0, end: side } });
      const after = side - 30;

      if (suffixFits(false, 60, center)) {
        expect(
          suffixFits(
            true,
            60,
            room({ zone: 'center', slack: { start: after, center: 0, end: after } }),
          ),
        ).toBe(true);
      }
    }
  });

  it('hides a shown suffix once the center zone is squeezed or pushed away from it', () => {
    expect(suffixFits(true, 60, room({ slack: { start: 400, center: 0, end: 0 } }))).toBe(true);
    expect(suffixFits(true, 60, room({ squeezed: true }))).toBe(false);
    expect(suffixFits(true, 60, room({ centerOffset: -8 }))).toBe(false);
    expect(suffixFits(true, 60, room({ centerOffset: 8 }))).toBe(true);
    expect(suffixFits(true, 60, room({ zone: 'start', centerOffset: 8 }))).toBe(false);
    expect(suffixFits(true, 60, room({ zone: 'start', centerOffset: -8 }))).toBe(true);
    expect(
      suffixFits(true, 60, room({ zone: 'center', slack: { start: 0, center: 0, end: 9 } })),
    ).toBe(false);
  });
});
