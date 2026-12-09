// The **Containers** tab of the right-hand notebook (`specs/feature-sandboxed-containers.md` §8.3).
//
// It reads as the sibling of the **Virtual machines** tab, because it is one: inner sub-tabs, a toolbar
// of icon buttons above the body, and a **scrollable list** in the body where a click selects a row. The
// actions belong to the selection and live in the toolbar — *"the containers are on a scrollable list,
// outside the list at the top button to stop and remove the selected container of the workspace"* — so the
// list stays a list of names however many there are, and the buttons never scroll away with it.
//
// Two lists, one subject each:
//
// * **Containers** — the *session's workspace*'s containers, live. A container is created by the agent's
//   `container_create` tool or by a `docker run` inside the sandbox (both reach the same manager); this
//   tab is the read-and-manage half: what is running, what it printed, stop it, remove it.
// * **Images** — the harness's shared store. An image arrives by a pull, from here or from the admin
//   port or from an image-administrator session's `image_pull`, and it is *runnable* only once a
//   workspace is allowed it (the workspace settings dialog's Images tab).
//
// Everything here goes through the harness's own API **scoped to the session**, so the backend judges it
// as that workspace: the same policy its Docker socket and its agent's tools are held to. A workspace
// whose `containers` switch is off is answered with the switch's own sentence rather than an empty list
// that looks like "nothing running", and pulling or removing an image is refused in a sentence naming
// the **image-administrator** switch unless the operator turned it on. That is deliberate: the operator's
// deployment-wide door, with no switch in front of it, is the admin port (§6.1).
//
// The list is polled while the tab is on screen, exactly as the machines' tab is: a container the agent
// started has to appear here without a reload, and one that exited has to stop looking like it runs. A
// selection that is gone — the container exited and was swept, or another session removed it — is
// dropped rather than left pointing at nothing.

import { useCallback, useEffect, useRef, useState } from 'react';
import './ContainersPanel.css';
import { useConfirmation } from './ConfirmDialog.jsx';
import { formatBytes } from './vm.js';
import { useStore } from './hooks.js';

/// How often the container list re-reads the backend while this tab is on screen. Two seconds, the
/// same figure the machines' tab uses and for the same reason.
const POLL_MS = 2000;

const SUB_TABS = [
  { id: 'containers', label: 'Containers' },
  { id: 'images', label: 'Images' },
];

/// The icons, as path data for one 16×16 box — the same shape `VmPanel.jsx` draws, so the two tabs'
/// toolbars are the same toolbar.
const ICONS = {
  refresh: 'M13 8a5 5 0 1 1-1.6-3.7M13 3v3.2h-3.2',
  logs: 'M3 4h10M3 7h10M3 10h6',
  stop: 'M4.5 4.5h7v7h-7z',
  remove: 'M4 5.2h8M6.4 5.2V3.6h3.2v1.6M5.2 5.2l.6 7.2h4.4l.6-7.2',
  pull: 'M8 12.5V3.5M4.8 6.7 8 3.5l3.2 3.2',
};

function Icon({ name }) {
  return (
    <svg viewBox="0 0 16 16" width="15" height="15" aria-hidden="true" focusable="false">
      <path d={ICONS[name]} fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

/// One toolbar button: an icon, and its **hint** as both the tooltip and the accessible name — there is
/// no caption to read, so the name is what a screen reader and a test have to go on.
function Action({ icon, label, onClick, disabled = false, danger = false }) {
  return (
    <button
      type="button"
      className={`containers__action${danger ? ' containers__action--danger' : ''}`}
      aria-label={label}
      title={label}
      onClick={onClick}
      disabled={disabled}
    >
      <Icon name={icon} />
    </button>
  );
}

/// The age a row shows: the same "3m ago" shape the jobs panel uses, from an RFC 3339 stamp.
function age(stamp) {
  if (!stamp) return '';
  const at = Date.parse(stamp);
  if (Number.isNaN(at)) return '';
  const seconds = Math.max(0, Math.floor((Date.now() - at) / 1000));
  if (seconds < 60) return `${seconds}s ago`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h ago`;
  return `${Math.floor(hours / 24)}d ago`;
}

export default function ContainersPanel({ client: clientProp, sessionId = '' }) {
  const client = useStore(clientProp);
  const { confirm, dialog: confirmation } = useConfirmation();
  const [sub, setSub] = useState('containers');
  const [selectedId, setSelectedId] = useState('');
  const [selectedImage, setSelectedImage] = useState('');
  const [busy, setBusy] = useState('');
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  // The log of one container, when its row's Logs button was pressed: `{id, text, error}`.
  const [log, setLog] = useState(null);
  const [reference, setReference] = useState('');
  // The BuildKit builder's answer, when the operator asked for it (`{endpoint, docker_build_command,
  // buildx_create_command}`).
  const [buildkit, setBuildkit] = useState(null);
  const liveRef = useRef(true);

  const containers = client?.getContainers?.() ?? [];
  const listing = client?.getContainersError?.() ?? '';
  const images = client?.getContainerImages?.() ?? [];
  // What **this workspace** may do, from the same answer the listing came in: the store's verbs (pull,
  // remove) belong to the image-administrator switch, and the images it may *run* are the ones its allow
  // list resolves to. A control the workspace has no grant for is not shown at all — the operator's ask —
  // and an image it may not run is shown, dimmed, because it is still in the store.
  const workspace = client?.getContainerWorkspace?.() ?? { enabled: false, imageAdmin: false, allowed: new Set() };
  // The workspace the session belongs to, for the workspace-scoped BuildKit endpoint.
  const workspaceId = client?.getSession?.(sessionId)?.workspaceId ?? '';
  const selected = containers.find((container) => container.id === selectedId) ?? null;
  const chosenImage = images.find((image) => image.id === selectedImage) ?? null;

  const refresh = useCallback(() => {
    client?.loadContainers?.(sessionId)?.catch?.((err) => setError(String(err)));
  }, [client, sessionId]);

  // Load on mount, on a session change, and then on a timer while the tab is on screen.
  useEffect(() => {
    if (!client?.loadContainers || !sessionId) return undefined;
    liveRef.current = true;
    const tick = () => {
      if (liveRef.current) refresh();
    };
    tick();
    const timer = setInterval(tick, POLL_MS);
    return () => {
      liveRef.current = false;
      clearInterval(timer);
    };
  }, [client, refresh, sessionId]);

  // The store's catalogue is the same data the settings dialog's Images tab shows, and it changes when a
  // pull or a removal lands: read it once here, and again after either.
  useEffect(() => {
    client?.loadContainerImages?.()?.catch?.(() => {});
  }, [client]);

  // A selection that is no longer in the list is dropped, so the toolbar cannot act on something that is
  // not there (the manager would answer *not found*, which is a worse sentence than no button).
  useEffect(() => {
    if (selectedId && !containers.some((container) => container.id === selectedId)) {
      setSelectedId('');
      setLog(null);
    }
  }, [containers, selectedId]);
  useEffect(() => {
    if (selectedImage && !images.some((image) => image.id === selectedImage)) setSelectedImage('');
  }, [images, selectedImage]);

  if (!sessionId) {
    return (
      <div className="containers">
        <p className="containers__empty">Select a session to see its workspace&rsquo;s containers.</p>
      </div>
    );
  }

  /// One action, with the button that asked for it marked busy and the backend's sentence shown.
  const act = async (key, run) => {
    setBusy(key);
    setError('');
    setNotice('');
    try {
      const answer = await run();
      if (answer && answer.status === 'error') {
        setError(answer.error || 'the harness refused that');
      } else if (answer && answer.note) {
        setNotice(answer.note);
      }
      return answer;
    } catch (err) {
      setError(String(err));
      return null;
    } finally {
      setBusy('');
      refresh();
      client?.loadContainerImages?.()?.catch?.(() => {});
    }
  };

  const showLogs = async () => {
    if (!selected) return;
    if (log && log.id === selected.id) {
      setLog(null);
      return;
    }
    setBusy('logs');
    try {
      const answer = await client.loadContainerLogs(sessionId, selected.id, {});
      setLog({ id: selected.id, text: answer.logs, error: answer.error });
    } catch (err) {
      setLog({ id: selected.id, text: '', error: String(err) });
    } finally {
      setBusy('');
    }
  };

  const stop = async () => {
    if (!selected) return;
    const ok = await confirm({
      title: `Stop ${selected.name}?`,
      message: 'The container is asked to stop (SIGTERM) and killed if it does not within the grace period. Nothing it wrote is lost — its log stays readable.',
      confirmLabel: 'Stop',
      danger: true,
    });
    if (!ok) return;
    await act('stop', () => client.stopContainer(sessionId, selected.id));
  };

  const remove = async () => {
    if (!selected) return;
    const ok = await confirm({
      title: `Remove ${selected.name}?`,
      message: selected.volumes?.length
        ? `The container goes. Its volumes (${selected.volumes.join(', ')}) are kept — a volume is data the operator may mean to keep.`
        : 'The container goes, with its overlay and its log. The image it ran stays in the store.',
      confirmLabel: 'Remove',
      danger: true,
    });
    if (!ok) return;
    const gone = await act('remove', () => client.removeContainer(sessionId, selected.id));
    if (gone && gone.status === 'ok') setSelectedId('');
  };

  const removeImage = async () => {
    // Removing is the image administrator's verb; without the switch there is no button to reach here from.
    if (!chosenImage || !workspace.imageAdmin) return;
    const ok = await confirm({
      title: `Remove ${chosenImage.name || chosenImage.id}?`,
      message: 'The image goes from the harness’s shared store, and so do the layers no other image names. A workspace allowed it keeps the rule and is refused until it comes back.',
      confirmLabel: 'Remove',
      danger: true,
    });
    if (!ok) return;
    const gone = await act(`image:${chosenImage.id}`, () => client.removeContainerImage(sessionId, chosenImage.id));
    if (gone && gone.status === 'ok') setSelectedImage('');
  };

  // The **real BuildKit builder** for this workspace (`specs/buildkit-support.md`): a rootless daemon
  // the operator starts here and drives with the printed `docker buildx create --driver remote` line.
  // Starting it is a Build act, so the button is shown only to an image administrator and the backend
  // judges it again.
  const startBuildKit = async () => {
    if (!workspaceId) return;
    setBusy('buildkit');
    setError('');
    setNotice('');
    try {
      const answer = await client.startWorkspaceBuildKit(workspaceId);
      if (answer && answer.status === 'error') setError(answer.error || 'the harness refused that');
      else {
        setBuildkit(answer);
        setNotice('BuildKit is up. Paste the command below to create the builder.');
      }
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy('');
    }
  };

  const stopBuildKit = async () => {
    if (!workspaceId) return;
    setBusy('buildkit');
    setError('');
    setNotice('');
    try {
      const answer = await client.stopWorkspaceBuildKit(workspaceId);
      if (answer && answer.status === 'error') setError(answer.error || 'the harness refused that');
      else {
        setBuildkit(null);
        setNotice('The BuildKit daemon stopped; its cache is kept for the next start.');
      }
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy('');
    }
  };

  const pruneBuildKit = async () => {
    if (!workspaceId) return;
    setBusy('buildkit-prune');
    setError('');
    setNotice('');
    try {
      const answer = await client.pruneWorkspaceBuildKit(workspaceId);
      if (answer && answer.status === 'error') setError(answer.error || 'the harness refused that');
      else setNotice(answer.output ? `BuildKit cache pruned: ${answer.output}` : 'BuildKit cache pruned.');
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy('');
    }
  };

  const running = containers.filter((container) => container.state === 'running').length;

  // The toolbar: what the selected row may do. Stop and Remove are the operator's ask; Logs is the read
  // action that belongs to the same selection, so it lives here too rather than on every row.
  const toolbar =
    sub === 'containers' ? (
      <>
        <Action icon="logs" label={log && selected && log.id === selected.id ? 'Hide the log' : 'Show the log'} onClick={showLogs} disabled={!selected || busy === 'logs'} />
        <Action icon="stop" label="Stop the selected container" onClick={stop} disabled={!selected || selected.state !== 'running' || busy === 'stop'} />
        <Action icon="remove" label="Remove the selected container" danger onClick={remove} disabled={!selected || busy === 'remove'} />
        <Action icon="refresh" label="Refresh the list" onClick={refresh} disabled={busy === 'refresh'} />
      </>
    ) : (
      <>
        {/* Removing is the image administrator's verb: without the switch there is no button to press,
            which is the operator's ask — not a button that exists and then refuses. */}
        {workspace.imageAdmin ? (
          <Action icon="remove" label="Remove the selected image" danger onClick={removeImage} disabled={!chosenImage || busy.startsWith('image:')} />
        ) : null}
        <Action icon="refresh" label="Refresh the list" onClick={refresh} disabled={busy === 'refresh'} />
      </>
    );

  const summary =
    sub === 'containers'
      ? `${running} of ${containers.length} container${containers.length === 1 ? '' : 's'} running`
      : `${images.length} image${images.length === 1 ? '' : 's'} in the store`;

  return (
    <div className="containers">
      <div className="containers__tabs" role="tablist" aria-label="Container sections">
        {SUB_TABS.map((entry) => {
          const count = entry.id === 'containers' ? containers.length : images.length;
          return (
            <button
              key={entry.id}
              type="button"
              role="tab"
              aria-selected={sub === entry.id}
              className={`containers__tab${sub === entry.id ? ' containers__tab--active' : ''}`}
              onClick={() => setSub(entry.id)}
            >
              {count ? `${entry.label} (${count})` : entry.label}
            </button>
          );
        })}
      </div>

      {/* The toolbar sits **outside** the scrolling body: Stop and Remove are reachable however long the
          list is, and they act on the selected row. */}
      <div className="containers__toolbar" role="toolbar" aria-label={`${SUB_TABS.find((entry) => entry.id === sub)?.label} actions`}>
        {toolbar}
        <span className="containers__summary">{summary}</span>
      </div>

      {error ? (
        <p className="containers__error" role="alert">
          {error}
        </p>
      ) : null}
      {notice ? <p className="containers__notice">{notice}</p> : null}

      {sub === 'images' && workspace.imageAdmin ? (
        <form
          className="containers__pull"
          onSubmit={(event) => {
            event.preventDefault();
            const wanted = reference.trim();
            if (!wanted) return;
            act('pull', async () => {
              const answer = await client.pullContainerImage(sessionId, wanted);
              if (answer && answer.status === 'ok') setReference('');
              return answer;
            });
          }}
        >
          <input
            type="text"
            className="containers__pull-input"
            placeholder="alpine:3.20"
            aria-label="Image to pull"
            value={reference}
            onChange={(event) => setReference(event.target.value)}
          />
          <button type="submit" className="containers__pull-button" disabled={busy === 'pull' || !reference.trim()}>
            <Icon name="pull" /> Pull
          </button>
        </form>
      ) : null}

      {sub === 'images' && !workspace.imageAdmin ? (
        <p className="containers__hint">
          This workspace may <strong>run the images it is allowed</strong> and nothing else: pulling and
          removing images belongs to the <strong>image-administrator</strong> switch, in its settings. Ask
          the operator to pull it, or to make this workspace an administrator.
        </p>
      ) : null}

      {sub === 'images' && workspace.imageAdmin ? (
        <div className="containers__buildkit">
          <span className="containers__buildkit-title">BuildKit builder</span>
          <div className="containers__buildkit-actions">
            <button type="button" className="containers__pull-button" onClick={startBuildKit} disabled={busy === 'buildkit'}>
              {busy === 'buildkit' ? 'Working…' : 'Start the builder'}
            </button>
            <button
              type="button"
              className="containers__pull-button"
              onClick={stopBuildKit}
              disabled={busy === 'buildkit'}
            >
              Stop
            </button>
            <button
              type="button"
              className="containers__pull-button"
              onClick={pruneBuildKit}
              disabled={busy === 'buildkit-prune'}
            >
              {busy === 'buildkit-prune' ? 'Pruning…' : 'Prune cache'}
            </button>
          </div>
          {buildkit?.docker_build_command ? (
            <code className="containers__buildkit-command">{buildkit.docker_build_command}</code>
          ) : buildkit?.buildx_create_command ? (
            <code className="containers__buildkit-command">{buildkit.buildx_create_command}</code>
          ) : (
            <span className="containers__hint">
              The workspace&rsquo;s own rootless <code>buildkitd</code>: start it and build with a plain{' '}
              <code>docker build -f &lt;Dockerfile&gt; .</code> — the harness advertises{' '}
              <code>Builder-Version: 2</code> and proxies the client&rsquo;s BuildKit connection to it. Its{' '}
              <code>FROM</code> images come from the harness&rsquo;s store, and its network is private.
            </span>
          )}
        </div>
      ) : null}

      <div className="containers__body">
        {sub === 'containers' ? (
          listing ? (
            <p className="containers__empty">{listing}</p>
          ) : containers.length === 0 ? (
            <p className="containers__empty">
              No containers. The agent starts them with the <code>container_create</code> tool, and a
              command inside this workspace with <code>docker run</code> — both reach the same manager, and
              both are gone when the harness restarts.
            </p>
          ) : (
            <ul className="containers__list" aria-label="Containers">
              {containers.map((container) => (
                <li key={container.id}>
                  <button
                    type="button"
                    className={`containers__row${container.id === selectedId ? ' containers__row--active' : ''}`}
                    aria-current={container.id === selectedId}
                    onClick={() => setSelectedId(container.id)}
                  >
                    {/* Two lines, because the panel is narrow and a container carries more than a name:
                        the state dot leads (the shape the session list uses), then the name, then how
                        long ago it was created; the command and its address are the dimmed second line. */}
                    <span className="containers__line">
                      <span
                        className={`containers__chip containers__chip--${container.state}`}
                        title={container.status || container.state}
                        aria-label={`state: ${container.state}`}
                      />
                      <span className="containers__name">{container.name}</span>
                      <span className="containers__age">{age(container.created)}</span>
                    </span>
                    <span className="containers__meta">
                      {(container.command || []).join(' ')}
                      {container.address ? ` · ${container.address}` : ''}
                    </span>
                  </button>
                  {log && log.id === container.id ? (
                    log.error ? (
                      <p className="containers__error" role="alert">
                        {log.error}
                      </p>
                    ) : (
                      <pre className="containers__log">{log.text || '(nothing written)'}</pre>
                    )
                  ) : null}
                </li>
              ))}
            </ul>
          )
        ) : images.length === 0 ? (
          <p className="containers__empty">The harness stores no images yet.</p>
        ) : (
          <ul className="containers__list" aria-label="Images">
            {images.map((image) => {
              // The workspace's own allow list decides which of these it may **run**; the ones it may not
              // are still shown — the store is the deployment's — but dimmed, struck through and not
              // selectable, with the reason on the row.
              const runnable = workspace.allowed.has(image.id);
              return (
                <li key={image.id}>
                  <button
                    type="button"
                    className={`containers__row${image.id === selectedImage ? ' containers__row--active' : ''}${
                      runnable ? '' : ' containers__row--not-allowed'
                    }`}
                    aria-current={image.id === selectedImage}
                    aria-disabled={runnable ? undefined : 'true'}
                    title={runnable ? undefined : 'this image is not allowed in this workspace'}
                    onClick={() => {
                      if (runnable) setSelectedImage(image.id);
                    }}
                  >
                    {/* The same two lines as a container's row: what it is, then how big and which
                        platform, with the digest to identify it by. */}
                    <span className="containers__line">
                      <span className="containers__name">{image.name || image.id}</span>
                      <span className="containers__age">
                        {runnable ? formatBytes(image.size) : `not allowed · ${formatBytes(image.size)}`}
                      </span>
                    </span>
                    <span className="containers__meta">
                      {(image.id || '').replace(/^sha256:/, '').slice(0, 12)}
                      {image.platform ? ` · ${image.platform}` : ''}
                    </span>
                  </button>
                </li>
              );
            })}
          </ul>
        )}
      </div>

      {confirmation}
    </div>
  );
}
