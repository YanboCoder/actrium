import React from 'react';
import { Image } from 'react-native';
import type { SvgProps } from 'keel/guest';
import { encodeBase64 } from '../../packages/actrium/src/runtime-host/base64';
import { normalizeGuestSvg } from '../../packages/actrium/src/runtime-host/guest-svg';

export function Svg(props: SvgProps) {
  const svg = normalizeGuestSvg(props);
  if (!svg) return null;
  const { color, width, height, viewBox, paths } = svg;
  const paint = (value?: string) => value?.toLowerCase() === 'currentcolor' ? color ?? 'black' : value;
  // Only the ASCII geometry and paint accepted by normalizeGuestSvg enter the document.
  const artwork = paths.map(path => {
    const attributes = {
      d: path.d, fill: paint(path.fill), stroke: paint(path.stroke), 'fill-rule': path.fillRule,
      'stroke-width': path.strokeWidth, 'stroke-linecap': path.strokeLinecap,
      'stroke-linejoin': path.strokeLinejoin, opacity: path.opacity,
    };
    const markup = Object.entries(attributes).filter(([, value]) => value !== undefined)
      .map(([key, value]) => `${key}="${value}"`).join(' ');
    return `<path ${markup}/>`;
  }).join('');
  const xml = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="${viewBox}">${artwork}</svg>`;
  const uri = 'actrium-svg:' + encodeBase64(Uint8Array.from(xml, c => c.charCodeAt(0)));
  return <Image source={{ uri, width, height }} style={[{ width, height }, svg.style]}
    testID={svg.testID} accessibilityLabel={svg.accessibilityLabel} resizeMode="contain" />;
}
