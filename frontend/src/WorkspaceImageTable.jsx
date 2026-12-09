// The **Images** tab: the harness's stored images as a table, and which of them this workspace may
// run. Ticking a row is the whole gesture.
//
// The images this workspace may run, as the table shows them: the catalogue's rows, each checked or
// not. The **rule** is the image's digest (immutable — that is what "this image" means), and a rule
// the workspace carried that is *not* a digest (a tag or a repository wildcard, which a checkbox
// cannot express) is kept as a row of its own so that saving the table never silently drops what the
// operator wrote elsewhere.
//
// The selection is this view's own: which digests are ticked and the rules a checkbox cannot express
// are its state, and its handlers are what change them. The dialog keeps the last selection it is told
// about because it assembles the patch, and this tab unmounts when another shows — so the draft cannot
// live here alone.

import { useState } from 'react';
// Byte sizes in the image table, the same shape the files panel shows.
import { formatBytes } from './attachments.js';
import { ContainerAdminConnection } from './WorkspaceConnectionDetails.jsx';

export default function WorkspaceImageTable({ catalogue, catalogueError, admin, containers, busy, selection, onSelectionChange }) {
  const [allowedDigests, setAllowedDigests] = useState(() => selection.allowedDigests);
  const [otherRules, setOtherRules] = useState(() => selection.otherRules);

  /// The table changed: keep this view's copy in step and hand the dialog the one the patch is built from.
  const commit = (digests, other) => onSelectionChange?.({ allowedDigests: digests, otherRules: other });

  /// Ticking a row allows the image **by digest** (immutable, and what "this image" means); unticking
  /// removes it.
  const toggleImage = (id, checked) => {
    const next = new Set(allowedDigests);
    if (checked) next.add(id);
    else next.delete(id);
    setAllowedDigests(next);
    commit(next, otherRules);
  };

  /// Unchecking a rule the table cannot express removes it; the rest stay as they were.
  const dropRule = (index) => {
    const next = otherRules.filter((_, position) => position !== index);
    setOtherRules(next);
    commit(allowedDigests, next);
  };

  return (
    <section className="workspace-settings__images" aria-label="Images">
      <div className="workspace-settings__images-head">
        <span className="workspace-settings__images-title">Images this workspace may run</span>
        <span className="workspace-settings__images-count">
          {allowedDigests.size} of {catalogue.length} allowed
        </span>
      </div>
      {!containers ? (
        <p className="workspace-settings__hint">
          Containers are <strong>off</strong> for this workspace, so nothing here is used until
          the switch in the Settings tab is on. The list is kept either way.
        </p>
      ) : null}
      {catalogueError ? (
        <p className="workspace-settings__hint" role="alert">
          The image catalogue could not be read: {catalogueError}
        </p>
      ) : null}
      {catalogue.length === 0 && !catalogueError ? (
        <p className="workspace-settings__hint">
          The harness stores <strong>no images</strong> yet. Pull one — from the container admin
          port, or from a workspace that is an image administrator — and it appears here.
        </p>
      ) : null}
      <ContainerAdminConnection admin={admin} />
      {catalogue.length > 0 ? (
        <div className="workspace-settings__images-scroll" role="group" aria-label="Stored images">
          <table className="workspace-settings__images-table">
            <thead>
              <tr>
                <th scope="col" className="workspace-settings__images-check">
                  <span className="visually-hidden">Allowed</span>
                </th>
                <th scope="col">Image</th>
                <th scope="col">Digest</th>
                <th scope="col">Size</th>
                <th scope="col">Platform</th>
              </tr>
            </thead>
            <tbody>
              {catalogue.map((image) => {
                const allowed = allowedDigests.has(image.id);
                return (
                  <tr key={image.id} className={allowed ? 'is-allowed' : undefined}>
                    <td className="workspace-settings__images-check">
                      <input
                        type="checkbox"
                        checked={allowed}
                        disabled={busy}
                        aria-label={`Allow ${image.name || image.id}`}
                        onChange={(event) => toggleImage(image.id, event.target.checked)}
                      />
                    </td>
                    <td>
                      <span className="workspace-settings__images-name">{image.name || image.id}</span>
                      {Array.isArray(image.tags) && image.tags.length > 0 ? (
                        <span className="workspace-settings__images-tags">{image.tags.join(', ')}</span>
                      ) : null}
                    </td>
                    <td className="workspace-settings__images-digest" title={image.id}>
                      {(image.id || '').replace(/^sha256:/, '').slice(0, 12)}
                    </td>
                    <td className="workspace-settings__images-size">{formatBytes(image.size)}</td>
                    <td className="workspace-settings__images-platform">{image.platform || ''}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      ) : null}
      {otherRules.length > 0 ? (
        <div className="workspace-settings__images-other">
          <p className="workspace-settings__hint">
            This workspace also carries rules a checkbox cannot express (a tag or a repository
            wildcard, written through the API or by an earlier version). They stay as they are;
            remove one by unchecking it here.
          </p>
          {otherRules.map((image, index) => (
            <label key={`${image.rule}-${index}`} className="workspace-settings__toggle">
              <input
                type="checkbox"
                checked
                disabled={busy}
                onChange={() => dropRule(index)}
              />
              <span className="workspace-settings__images-rule">{image.rule}</span>
            </label>
          ))}
        </div>
      ) : null}
    </section>
  );
}
