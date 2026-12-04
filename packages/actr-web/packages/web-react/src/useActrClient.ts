/**
 * useActrClient Hook
 */

import { useState, useEffect, useCallback } from 'react';
import { Actr, ActrConfig, ConnectionState } from '@actrium/actr-web';

export interface UseActrClientResult {
  /** Actr client instance */
  client: Actr | null;

  /** Connection state */
  connectionState: ConnectionState;

  /** Loading state */
  loading: boolean;

  /** Error state */
  error: Error | null;

  /** Reconnect function */
  reconnect: () => Promise<void>;
}

/**
 * Hook to create and manage an Actr client
 *
 * @param config - Actr client configuration
 * @returns Actr client state and controls
 *
 * @example
 * ```tsx
 * function App() {
 *   const { client, loading, error } = useActrClient({
 *     signalingUrl: 'wss://signal.example.com',
 *     realm: 'demo',
 *   });
 *
 *   if (loading) return <div>Connecting...</div>;
 *   if (error) return <div>Error: {error.message}</div>;
 *
 *   return <div>Connected!</div>;
 * }
 * ```
 */
export function useActrClient(config: ActrConfig): UseActrClientResult {
  const [client, setClient] = useState<Actr | null>(null);
  const [connectionState, setConnectionState] = useState<ConnectionState>(
    'disconnected' as ConnectionState
  );
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<Error | null>(null);

  // Initialize client
  useEffect(() => {
    let mounted = true;
    let currentClient: Actr | null = null;

    async function initClient() {
      try {
        setLoading(true);
        setError(null);

        const newClient = await Actr.create(config);

        if (mounted) {
          currentClient = newClient;
          setClient(newClient);
          setConnectionState(newClient.getConnectionState());

          // Listen to state changes
          newClient.on('stateChange', ((state: ConnectionState) => {
            if (mounted) {
              setConnectionState(state);
            }
          }) as (...args: unknown[]) => void);
        }
      } catch (err) {
        if (mounted) {
          setError(err as Error);
        }
      } finally {
        if (mounted) {
          setLoading(false);
        }
      }
    }

    initClient();

    // Cleanup
    return () => {
      mounted = false;
      if (currentClient) {
        currentClient.close().catch(console.error);
      }
    };
  }, [config.signalingUrl, config.realm]); // Only recreate if these change

  // Reconnect function
  const reconnect = useCallback(async () => {
    if (client) {
      await client.close();
    }

    setLoading(true);
    setError(null);

    try {
      const newClient = await Actr.create(config);
      setClient(newClient);
      setConnectionState(newClient.getConnectionState());
    } catch (err) {
      setError(err as Error);
    } finally {
      setLoading(false);
    }
  }, [client, config]);

  return {
    client,
    connectionState,
    loading,
    error,
    reconnect,
  };
}
