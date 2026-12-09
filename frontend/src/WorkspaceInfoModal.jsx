// A read-only view of one workspace's metadata, opened from its "•••" menu.
//
// The **path** is the important part — it is the directory every session in this
// workspace resolves its tools against — but the id, visibility, creation date and
// session count are useful when several workspaces point at similar places.

export default function WorkspaceInfoModal({ workspace, sessionCount = 0, onClose }) {
  const rows = [
    ['Name', workspace.name || '—'],
    ['Path', workspace.path || '—'],
    ['Visibility', workspace.visibility || 'listing'],
    ['Sessions', String(sessionCount)],
    ['Created', workspace.created || '—'],
    ['Id', workspace.id],
  ];

  return (
    <div className="modal-overlay" role="dialog" aria-modal="true" aria-label="Workspace info">
      <div className="modal">
        <header className="modal__header">
          <h2 className="modal__title">Workspace info</h2>
          <button type="button" className="modal__close" onClick={onClose} aria-label="Close">×</button>
        </header>

        <div className="modal__body">
          <dl className="workspace-info">
            {rows.map(([label, value]) => (
              <div className="workspace-info__row" key={label}>
                <dt className="workspace-info__label">{label}</dt>
                {/* The path and id are long: selectable, and scrollable rather than
                    wrapping the modal out of shape. */}
                <dd className="workspace-info__value" title={value}>{value}</dd>
              </div>
            ))}
          </dl>
        </div>

        <footer className="modal__footer">
          <button type="button" className="modal__create" onClick={onClose}>Close</button>
        </footer>
      </div>
    </div>
  );
}
