import { useRef, type CSSProperties } from 'react';

import { describe, expect, it } from 'vitest';
import { render } from 'vitest-browser-react';

import { textWidth, useSuffixRoom } from './Weather.room';

/*
 * The hook against a hand-built Bar: the Bar's grid and text rules (including
 * `tabular-nums`), an empty start zone, a fixed-width center item and the
 * label alone in the end zone.
 */

const SUFFIX = ' (Partly cloudy)';
const GAP = 16;
const CENTER = 300;
const TEXT: CSSProperties = {
  fontFamily: "'Maple Mono NF', 'SF Mono', monospace",
  fontSize: 13,
  fontWeight: 500,
  fontVariantNumeric: 'tabular-nums',
  whiteSpace: 'nowrap',
};

function Label({ renders }: { renders: boolean[] }) {
  const label = useRef<HTMLSpanElement>(null);
  const roomy = useSuffixRoom(label, SUFFIX);

  renders.push(roomy);

  return (
    <span ref={label} data-label="">
      18°C{roomy && SUFFIX}
    </span>
  );
}

function FakeBar({ width, renders }: { width: number; renders: boolean[] }) {
  return (
    <div
      data-surface="bar"
      style={{
        ...TEXT,
        display: 'grid',
        gridTemplateColumns: 'minmax(max-content, 1fr) minmax(0, auto) minmax(max-content, 1fr)',
        columnGap: GAP,
        width,
      }}
    >
      <div data-zone="start" style={{ display: 'flex', minWidth: 0 }} />
      <div data-zone="center" style={{ display: 'flex', justifyContent: 'center', minWidth: 0 }}>
        <div data-item="center" style={{ width: CENTER, flexShrink: 0 }} />
      </div>
      <div data-zone="end" style={{ display: 'flex', justifyContent: 'flex-end', minWidth: 0 }}>
        <div data-item="weather" style={{ display: 'flex' }}>
          <Label renders={renders} />
        </div>
      </div>
    </div>
  );
}

const frames = (count: number) =>
  new Promise<void>((done) => {
    const step = (left: number) =>
      left === 0 ? done() : requestAnimationFrame(() => step(left - 1));

    step(count);
  });

/** The width `text` takes inline in the Bar's text rules. */
function domWidth(text: string): number {
  const span = document.createElement('span');

  Object.assign(span.style, { ...TEXT, fontSize: '13px' });
  span.textContent = text;
  document.body.append(span);

  const { width } = span.getBoundingClientRect();

  span.remove();

  return width;
}

describe('useSuffixRoom', () => {
  it('measures the width the suffix adds in the Bar text rules', () => {
    const probe = document.createElement('span');

    Object.assign(probe.style, { ...TEXT, fontSize: '13px' });
    document.body.append(probe);

    const added = domWidth(`18°C${SUFFIX}`) - domWidth('18°C');

    expect(Math.abs(textWidth(probe, SUFFIX) - added)).toBeLessThan(0.5);
    probe.remove();
  });

  it.each([
    ['shows the suffix with room', 2000, true],
    ['shows the suffix with a few pixels to spare', 3, true],
    ['hides the suffix a few pixels short of room', -3, false],
  ])('%s, without flicker', async (_, extra, shown) => {
    const label = domWidth('18°C');
    const suffix = domWidth(`18°C${SUFFIX}`) - label;
    // `extra`: the end zone's slack (with the suffix hidden) beyond the suffix width.
    const width = 2 * (label + suffix + extra) + CENTER + 2 * GAP;
    const renders: boolean[] = [];
    const screen = await render(<FakeBar width={width} renders={renders} />);

    await expect
      .element(screen.getByText(shown ? `18°C${SUFFIX}` : '18°C', { exact: true }))
      .toBeVisible();
    await frames(10);

    const settled = renders.length;

    await frames(10);
    expect(renders.length).toBe(settled);
    expect(renders.at(-1)).toBe(shown);
  });
});
