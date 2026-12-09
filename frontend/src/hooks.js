// React hooks that bind components to the pub/sub client store.
//
// The client is the source of truth; these hooks let a component re-render
// whenever the client notifies. Reading the getters (getWorkspaces, getSession,
// …) inside render then always returns the latest state.

import { useReducer, useEffect } from 'react';
import { client as defaultClient } from './client.js';

// Subscribe to every client change; returns the (injectable) client.
export function useStore(client = defaultClient) {
  const [, tick] = useReducer((n) => n + 1, 0);
  useEffect(() => client.subscribe(tick), [client]);
  return client;
}

// Subscribe and return one session's state (rows/status/sending/model).
export function useSession(client = defaultClient, sessionId) {
  useStore(client);
  return client.getSession(sessionId);
}
