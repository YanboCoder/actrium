/**
 * RN (iOS/Android) stub for keel's Worker-based native-guest hosts.
 *
 * Metro's iOS transform cannot parse `import.meta` (used there to locate the
 * worker entry script) and DOM Workers do not exist on React Native. The v1
 * guest pipeline (StandaloneGuestApp) evaluates guest bundles directly and
 * never touches these symbols, so failing loudly on first use is enough.
 */
const unsupported = (name) => () => {
  throw new Error(`${name} is not supported on this platform.`);
};

export const NativeGuestComputePool = unsupported('NativeGuestComputePool');
export const createNativeGuestWorkerEngine = unsupported('createNativeGuestWorkerEngine');
export const NativeGuestWorkerView = unsupported('NativeGuestWorkerView');
