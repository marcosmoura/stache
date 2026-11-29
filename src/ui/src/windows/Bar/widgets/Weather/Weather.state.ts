import type { IconSvgElement } from '@hugeicons/react';

import { conditionIcon, DEFAULT_CONDITION, type WeatherCondition } from './Weather.icons';
import type { CurrentConditions } from './Weather.providers';
import type { WeatherResult, WeatherState } from './Weather.query';

/** `suffix` is the ` (Condition)` text shown after `label` while the Bar has room. */
export type WeatherLook = { icon: IconSvgElement; label: string; suffix: string | null };

/** `N°C`, the feels-like temperature rounded up; a missing value shows `0°C`. */
export function temperatureLabel(conditions: CurrentConditions): string {
  return `${Math.ceil(conditions.feelslike ?? 0)}°C`;
}

/** Condition to the word shown after the temperature. */
export const conditionLabels: Record<WeatherCondition, string> = {
  snow: 'Snowy',
  snowShowersDay: 'Snow showers',
  snowShowersNight: 'Snow showers',
  thunder: 'Stormy',
  thunderShowersDay: 'Stormy',
  thunderShowersNight: 'Stormy',
  rain: 'Rainy',
  rainDay: 'Showers',
  rainNight: 'Showers',
  fog: 'Foggy',
  windy: 'Windy',
  cloudy: 'Cloudy',
  partlyCloudyDay: 'Partly cloudy',
  partlyCloudyNight: 'Partly cloudy',
  clearDay: 'Sunny',
  clearNight: 'Clear',
};

/** The label of a condition; an unknown value uses the clear-day label. */
export function conditionLabel(condition: string): string {
  return Object.hasOwn(conditionLabels, condition)
    ? conditionLabels[condition as WeatherCondition]
    : conditionLabels[DEFAULT_CONDITION];
}

/**
 * What the item shows: the condition icon, `N°C` and ` (Condition)` once known, `Loading...`
 * while configured without conditions, nothing while unconfigured or unknown.
 */
export function weatherLook(
  result: WeatherResult | undefined,
  state: WeatherState | undefined,
): WeatherLook | null {
  if (result?.kind === 'ready') {
    return {
      icon: conditionIcon(result.conditions.condition),
      label: temperatureLabel(result.conditions),
      suffix: ` (${conditionLabel(result.conditions.condition)})`,
    };
  }

  if (result?.kind === 'unconfigured' || !state?.configured) {
    return null;
  }

  return { icon: conditionIcon(DEFAULT_CONDITION), label: 'Loading...', suffix: null };
}
