// The two connection lines the container surfaces add to the workspace settings dialog
// (`specs/feature-sandboxed-containers.md` §6.1): the deployment's own Docker admin port, which is how
// an operator pulls an image into the harness's store, and this workspace's socket, which is what a
// command inside its sandbox talks to. They are one module because they answer the same question —
// where the containers are reached from — and both go quiet the same way when their surface is off.

export function WorkspaceContainerSocket({ socket }) {
  return (
    <div className="workspace-settings__connect">
      <p className="workspace-settings__hint">
        A command in this workspace reaches its own containers through{' '}
        <code>{socket.docker_host || `unix://${socket.socket_inside}`}</code> — already set
        for it, so <code>docker ps</code> works with no arguments. The socket itself is{' '}
        <code>{socket.socket}</code>.
      </p>
    </div>
  );
}

export function ContainerAdminConnection({ admin }) {
  return admin?.enabled ? (
    <div className="workspace-settings__connect">
      <p className="workspace-settings__hint">
        Pulling an image is the operator's own door: the harness serves the Docker admin API
        on <code>tcp://{admin.host}:{admin.port}</code>, mutual TLS with a client
        certificate. Point a context at it once:
      </p>
      <pre className="workspace-settings__command">{admin.context_command}</pre>
      <p className="workspace-settings__hint">
        It trusts <code>{admin.ca}</code> and presents <code>{admin.cert}</code>. Then{' '}
        <code>docker --context harness pull alpine:3.20</code> stores the image here, and it
        appears in the table above.
      </p>
    </div>
  ) : (
    <p className="workspace-settings__hint">
      This deployment serves <strong>no container admin port</strong>, so no <code>docker</code>{' '}
      client can pull into the store. Start the harness with <code>--docker-port</code> to
      open it, or let an image-administrator workspace pull.
    </p>
  );
}
