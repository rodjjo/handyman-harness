// The container surface the workspace settings dialog shows: the harness's image catalogue (the
// Images tab's table), the deployment's Docker admin port (how an operator pulls into the store), and
// this workspace's own container socket (the `DOCKER_HOST` its commands use).
//
// All three are asked for when the **dialog** opens, not when a tab is picked: the tabs unmount as the
// operator switches, and the answers belong to the workspace rather than to whichever tab happens to be
// showing. The client caches each answer, so the last one shows first and re-opening is instant.

import { useEffect, useState } from 'react';

export function useWorkspaceContainerInfo(client, workspaceId) {
  const [catalogue, setCatalogue] = useState(() => client?.getContainerImages?.() ?? []);
  const [catalogueError, setCatalogueError] = useState('');
  // The table needs the store's catalogue, which only the API knows: ask for it when the dialog opens
  // (the cached list, if there is one, is what shows first, so the table is never empty while it loads).
  useEffect(() => {
    if (!client?.loadContainerImages) return;
    let live = true;
    client
      .loadContainerImages()
      .then((images) => {
        if (live) setCatalogue(images);
      })
      .catch((err) => {
        if (live) setCatalogueError(String(err));
      });
    return () => {
      live = false;
    };
  }, [client]);

  // The deployment's **admin port** (`specs/feature-sandboxed-containers.md` §6.1): the operator's own
  // `docker` client, with the CA to trust and the client pair to present. The harness serves it only
  // when the deployment asked for one (`--docker-port`), so `{ enabled: false }` is what a deployment
  // without it answers — and the dialog then says the surface is off rather than printing a line that
  // could not connect.
  const [admin, setAdmin] = useState(() => client?.getContainerAdmin?.() ?? null);
  useEffect(() => {
    if (!client?.loadContainerAdmin) return;
    let live = true;
    client
      .loadContainerAdmin()
      .then((endpoint) => {
        if (live) setAdmin(endpoint);
      })
      .catch(() => {
        // A deployment that cannot answer is, as far as this dialog goes, one with no admin port: the
        // block below simply does not appear.
        if (live) setAdmin({ enabled: false });
      });
    return () => {
      live = false;
    };
  }, [client]);

  // Where this workspace's own Docker socket is, and the `DOCKER_HOST` a command inside its sandbox
  // reaches it by. Asked for when the dialog opens, because it names the workspace's record rather than
  // anything the operator has changed here yet.
  const [socket, setSocket] = useState(null);
  useEffect(() => {
    if (!client?.loadWorkspaceContainerSocket || !workspaceId) return;
    let live = true;
    client
      .loadWorkspaceContainerSocket(workspaceId)
      .then((info) => {
        if (live) setSocket(info);
      })
      .catch(() => {
        if (live) setSocket(null);
      });
    return () => {
      live = false;
    };
  }, [client, workspaceId]);

  return { catalogue, catalogueError, admin, socket };
}
