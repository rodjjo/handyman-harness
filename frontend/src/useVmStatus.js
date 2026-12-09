// The workspace's machines as the manager sees them: read once, polled while the dialog is open, and
// kept truthful by the reply of every state-changing request.
//
// It is a hook of its own because it is the one thing in the manager that owns the server's answer
// (`GET /api/vms?session_id=…`), the request lifecycle around a mutation (busy, the refusal sentence)
// and the update that folds a mutation's own machine back into the list. The JSX around it only
// decides what to show.

import { useEffect, useState } from 'react';

/// The manager's refresh interval.
const POLL_MS = 2000;

export function useVmStatus(client, sessionId) {
  const [status, setStatus] = useState(() => client?.getVms?.(sessionId) ?? null);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);

  // Refresh the workspace's machines while the modal is open, and stop when it closes.
  useEffect(() => {
    let live = true;
    const refresh = async () => {
      const next = await (client?.loadVms?.(sessionId)?.catch?.(() => null) ?? Promise.resolve(null));
      if (live && next) setStatus(next);
    };
    refresh();
    const timer = setInterval(refresh, POLL_MS);
    return () => {
      live = false;
      clearInterval(timer);
    };
  }, [client, sessionId]);

  /// Run one state-changing request and show the backend's own sentence when it refuses.
  const run = async (promise, fallback = 'the request failed') => {
    setError('');
    setBusy(true);
    const result = await (promise?.catch?.(() => null) ?? Promise.resolve(null));
    setBusy(false);
    if (result && result.status === 'error') {
      setError(result.error || fallback);
      return null;
    }
    if (result?.vm) {
      const next = result.vm;
      setStatus((previous) => (previous
        ? { ...previous, vms: (previous.vms ?? []).some((vm) => vm.id === next.id)
            ? previous.vms.map((vm) => (vm.id === next.id ? next : vm))
            : [...(previous.vms ?? []), next] }
        : previous));
    }
    return result;
  };

  const vms = Array.isArray(status?.vms) ? status.vms : [];

  return { status, vms, error, setError, busy, run };
}
