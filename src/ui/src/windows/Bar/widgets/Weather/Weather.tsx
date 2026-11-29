import { useRef } from 'react';

import { useQuery } from '@tanstack/react-query';

import { Icon } from '@/components/Icon';
import { barSnapshotOptions } from '@/queries/bar';
import { useBarAction } from '@/queries/barActions';
import { BarItem } from '@/windows/Bar/components/BarItem';

import { WIDGET_ICON_STROKE, widgetIcon } from '../../styles/widgetIcon.style';
import type { WidgetProps } from '../types';

import { selectWeatherKey, weatherOptions, weatherStateOptions } from './Weather.query';
import { useSuffixRoom } from './Weather.room';
import { weatherLook } from './Weather.state';

/**
 * Current weather: condition icon, feels-like temperature and, while the Bar
 * has room, the condition name; `Loading...` while configured without
 * conditions, hidden while unconfigured. Runs only while the Bar is available.
 * Click: `bar_action("weather")`.
 */
export function Weather(_props: WidgetProps<'weather'>) {
  const { data: inputs = null } = useQuery({ ...barSnapshotOptions(), select: selectWeatherKey });
  const { data: result } = useQuery(weatherOptions(inputs));
  const { data: state } = useQuery(weatherStateOptions(inputs?.configRevision ?? null));
  const run = useBarAction();
  const look = inputs ? weatherLook(result, state) : null;
  const label = useRef<HTMLSpanElement>(null);
  const roomy = useSuffixRoom(label, look?.suffix ?? null);

  if (!look) {
    return null;
  }

  return (
    <BarItem onClick={() => run('weather')}>
      <Icon
        icon={look.icon}
        strokeWidth={WIDGET_ICON_STROKE}
        style={[widgetIcon.root, widgetIcon.text]}
      />
      <span ref={label}>
        {look.label}
        {roomy && look.suffix}
      </span>
    </BarItem>
  );
}

export default Weather;
