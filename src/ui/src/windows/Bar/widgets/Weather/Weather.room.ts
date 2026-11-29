import { useLayoutEffect, useRef, useState, type RefObject } from 'react';

import type { WidgetZone } from '../types';

/** Sub-pixel differences are rounding, not a lack of room. */
const TOLERANCE = 0.5;

/**
 * Room a hidden suffix must leave over once shown. It keeps the show test
 * strictly tighter than the hide test, so showing never trips hiding.
 */
const MARGIN = 1;

/** How the Bar's zones sit right now, read from its layout. */
export type BarRoom = {
  /** The zone holding the item. */
  zone: WidgetZone;
  /** Each zone's width left over after its items. */
  slack: Record<WidgetZone, number>;
  /** The center zone's midpoint minus the Bar's; negative when pushed toward the start. */
  centerOffset: number;
  /** A center label is narrower than its own limit because the zones ran out of room. */
  squeezed: boolean;
};

/**
 * Whether a suffix (`width` px wide) has room. Hidden, it appears only when it
 * fits, with `MARGIN` to spare, in what its zone has left (the center zone
 * needs it split over both sides), so showing it never moves another zone or
 * squeezes an item. Shown, it goes away once the center zone is squeezed or
 * pushed away from the suffix's zone, for example by a long media label.
 */
export function suffixFits(shown: boolean, width: number, room: BarRoom): boolean {
  const { zone, slack, centerOffset, squeezed } = room;

  if (!shown) {
    return zone === 'center'
      ? Math.min(slack.start, slack.end) - width / 2 >= MARGIN
      : slack[zone] - width >= MARGIN;
  }

  if (squeezed) {
    return false;
  }

  switch (zone) {
    case 'start':
      return centerOffset <= 1;
    case 'end':
      return centerOffset >= -1;
    case 'center':
      return Math.min(slack.start, slack.end) > TOLERANCE;
  }
}

/** The zone's width minus its present items and the gaps between them. */
function slackOf(zone: HTMLElement): number {
  const items = [...zone.querySelectorAll<HTMLElement>(':scope > [data-item]')];
  const gap = Number.parseFloat(getComputedStyle(zone).columnGap) || 0;
  const used = items.reduce((sum, item) => sum + item.getBoundingClientRect().width, 0);

  return zone.getBoundingClientRect().width - used - gap * Math.max(items.length - 1, 0);
}

/** A center scrolling label overflows while narrower than its own maximum width. */
function isSqueezed(center: HTMLElement): boolean {
  return [...center.querySelectorAll<HTMLElement>('[data-state]')].some((label) => {
    if (label.dataset.state === 'static') {
      return false;
    }

    const limit = Number.parseFloat(getComputedStyle(label).maxWidth);
    const width = label.getBoundingClientRect().width;

    return Number.isNaN(limit) || width + TOLERANCE < limit;
  });
}

function readRoom(bar: HTMLElement, zone: HTMLElement): BarRoom | null {
  const zones = {} as Record<WidgetZone, HTMLElement>;

  for (const name of ['start', 'center', 'end'] as const) {
    const element = bar.querySelector<HTMLElement>(`:scope > [data-zone="${name}"]`);

    if (!element) {
      return null;
    }

    zones[name] = element;
  }

  const barBox = bar.getBoundingClientRect();
  const centerBox = zones.center.getBoundingClientRect();

  return {
    zone: zone.dataset.zone as WidgetZone,
    slack: { start: slackOf(zones.start), center: 0, end: slackOf(zones.end) },
    centerOffset: centerBox.left + centerBox.width / 2 - (barBox.left + barBox.width / 2),
    squeezed: isSqueezed(zones.center),
  };
}

/** The text properties a measuring span copies from the element. */
const TEXT_PROPERTIES = [
  'font-family',
  'font-size',
  'font-style',
  'font-weight',
  'font-stretch',
  'font-variant-numeric',
  'font-feature-settings',
  'letter-spacing',
] as const;

/**
 * The rendered width of `text` in the element's text style, from a hidden span
 * outside the Bar (so measuring never wakes the Bar's mutation observer).
 * Canvas text metrics are not used: they resolve fonts differently from the
 * page and ignore `font-variant-numeric`.
 */
export function textWidth(element: HTMLElement, text: string): number {
  const style = getComputedStyle(element);
  const span = document.createElement('span');

  for (const property of TEXT_PROPERTIES) {
    span.style.setProperty(property, style.getPropertyValue(property));
  }

  Object.assign(span.style, {
    position: 'absolute',
    visibility: 'hidden',
    whiteSpace: 'pre',
    pointerEvents: 'none',
  });
  span.setAttribute('aria-hidden', 'true');
  span.textContent = text;
  document.body.append(span);

  const { width } = span.getBoundingClientRect();

  span.remove();

  return width;
}

/**
 * Whether the Bar has room for `suffix` after the text in `label`. It
 * re-measures when the Bar, a zone or an item resizes or when items come and
 * go. Outside a Bar (nothing to measure) there is always room.
 */
export function useSuffixRoom(label: RefObject<HTMLElement | null>, suffix: string | null) {
  const [shown, setShown] = useState(true);
  const current = useRef(shown);

  useLayoutEffect(() => {
    const element = label.current;
    const bar = element?.closest<HTMLElement>('[data-surface="bar"]');

    if (!element || !bar || suffix === null) {
      return;
    }

    const measure = () => {
      // Resolved each time: a zone move keeps this widget and moves its node.
      const zone = element.closest<HTMLElement>('[data-zone]');
      const room = zone ? readRoom(bar, zone) : null;
      const next = room ? suffixFits(current.current, textWidth(element, suffix), room) : true;

      if (next !== current.current) {
        current.current = next;
        setShown(next);
      }
    };

    const resizes = new ResizeObserver(measure);
    const observe = () => {
      resizes.disconnect();
      resizes.observe(bar);

      for (const target of bar.querySelectorAll(
        ':scope > [data-zone], :scope > [data-zone] > [data-item], [data-zone="center"] [data-state]',
      )) {
        resizes.observe(target);
      }
    };
    const mutations = new MutationObserver(() => {
      observe();
      measure();
    });

    mutations.observe(bar, { childList: true, subtree: true });
    observe();
    measure();

    return () => {
      mutations.disconnect();
      resizes.disconnect();
    };
  }, [label, suffix]);

  return suffix !== null && shown;
}
