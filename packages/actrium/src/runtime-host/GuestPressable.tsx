import React, { useState } from 'react';
import { Platform, PlatformColor, Pressable, View } from 'react-native';

export const GuestPressable = React.forwardRef<
  React.ElementRef<typeof Pressable>,
  React.ComponentPropsWithoutRef<typeof Pressable>
>((props, ref) => {
  const [focused, setFocused] = useState(false);
  if (Platform.OS !== 'windows') return <Pressable {...props} ref={ref} />;

  const { children, onFocus, onBlur, ...pressableProps } = props;
  const windowsProps = { enableFocusRing: false };
  const withFocusIndicator = (content: React.ReactNode) => (
    <>
      {content}
      {focused && !props.disabled && (
        <View accessible={false} pointerEvents="none" style={{
          position: 'absolute', left: 2, top: '25%', bottom: '25%', width: 4, borderRadius: 2,
          backgroundColor: PlatformColor('FocusVisualPrimary'),
          borderColor: PlatformColor('FocusVisualSecondary'), borderWidth: 1,
        }} />
      )}
    </>
  );

  return (
    <Pressable
      {...pressableProps}
      {...windowsProps}
      ref={ref}
      onFocus={(event) => {
        if (event.currentTarget === event.target) setFocused(true);
        onFocus?.(event);
      }}
      onBlur={(event) => {
        if (event.currentTarget === event.target) setFocused(false);
        onBlur?.(event);
      }}
    >
      {typeof children === 'function' ? (state) => withFocusIndicator(children(state)) : withFocusIndicator(children)}
    </Pressable>
  );
});

GuestPressable.displayName = 'GuestPressable';
