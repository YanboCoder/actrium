import React from 'react';
import { Image } from 'react-native';
import { fileImageSource, isAllowedImageSource, pickGuestImageProps, selectedFileImageURI } from './image-asset';

type ImageProps = React.ComponentProps<typeof Image>;
type ImageMode = 'image' | 'thumbnail';

export function guestImage(resolveFileImage: (fileId: string, variant: ImageMode) => Promise<string | null>) {
  return function GuestImage(props: ImageProps) {
    const source = fileImageSource(props.source);
    const fileId = source?.fileId;
    const variant = source?.variant;
    const key = source && `${source.fileId}:${source.variant}`;
    const [loaded, setLoaded] = React.useState<{ key: string; uri: string }>();
    const onError = React.useRef(props.onError);
    onError.current = props.onError;

    React.useEffect(() => {
      if (!fileId || !variant) return;
      let current = true;
      void resolveFileImage(fileId, variant).then((base64) => {
        if (!current) return;
        if (!base64) throw new Error('The selected file cannot be displayed as an image.');
        setLoaded({ key: `${fileId}:${variant}`, uri: selectedFileImageURI(base64) });
      }).catch((error: unknown) => {
        if (!current) return;
        const event = { nativeEvent: { error: error instanceof Error ? error.message : String(error) } };
        onError.current?.(event as Parameters<NonNullable<ImageProps['onError']>>[0]);
      });
      return () => { current = false; };
    }, [fileId, variant]);

    const safeProps = pickGuestImageProps(props as Record<string, unknown>) as ImageProps;
    if (key) return loaded?.key === key ? <Image {...safeProps} source={{ uri: loaded.uri }} /> : null;
    return isAllowedImageSource(props.source) ? <Image {...safeProps} /> : null;
  };
}
