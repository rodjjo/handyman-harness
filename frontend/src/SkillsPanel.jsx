// The **Skills tab**: the deployment's governance of the skill library.
//
// A skill is a *procedure package* — a markdown document the agent can pull in when its
// description looks relevant (see `harness-skills`). This panel is the operator's half of
// that bargain, and it is deliberately the only place the governance happens:
//
//   * every skill on disk is listed with its **enable/disable** toggle. Enabled is what
//     puts the skill's `name` + `description` into the agent's catalog; disabled means the
//     agent has never heard of it.
//   * the **pending queue** holds what the agent proposed with `skill_suggest`. Those
//     proposals are *not* skills: they are staged, invisible to the catalog, and refused
//     by the loader until the operator approves them here.
//   * editing is a modal over the same fields a skill document carries, and a malformed
//     document is listed with its warning (and cannot be enabled) rather than swallowed.
//
// The library is **global** — one enablement, and every session in the deployment sees the
// same skills — so this tab is tied neither to a workspace nor to the selected session.
//
// All state is the client's: every mutation answers with the whole library, so the panel
// renders the backend's truth after each action and can never drift from it.

import { useState } from 'react';
import { useConfirmation } from './ConfirmDialog.jsx';
import SkillModal from './SkillModal.jsx';
import { useStore } from './hooks.js';

export default function SkillsPanel({ client: clientProp }) {
  const client = useStore(clientProp);
  const library = client?.getSkills?.() ?? { skills: [], pending: [], enabled: 0 };
  const skills = Array.isArray(library.skills) ? library.skills : [];
  const pending = Array.isArray(library.pending) ? library.pending : [];

  // `{ mode: 'new' | 'edit' | 'review', initial, previousName }` while the modal is open.
  const [editor, setEditor] = useState(null);
  const [error, setError] = useState('');
  const { confirm, dialog: confirmDialog } = useConfirmation();

  // Every mutation answers with the new library; a failure answers with the sentence to
  // show. Folding both through one helper keeps the error line honest.
  const apply = async (result) => {
    const res = await result;
    setError(res && res.status === 'error' ? res.error || 'The skill library could not be changed.' : '');
    return res;
  };

  const toggle = (entry) => apply(client.setSkillEnabled(entry.name, !entry.enabled));

  const remove = async (entry) => {
    const ok = await confirm({
      title: `Delete '${entry.name}'?`,
      message: 'The document is removed from the shared library, and it is forgotten by every session.',
      confirmLabel: 'Delete',
      danger: true,
    });
    if (!ok) return;
    await apply(client.deleteSkill(entry.name));
  };

  const save = (payload) => apply(
    client.saveSkill({
      previousName: editor?.mode === 'edit' ? editor.previousName : null,
      ...payload,
    }),
  );

  const approve = (payload) => apply(
    client.approveSkill(editor.initial.name, {
      description: payload.description,
      whenToUse: payload.whenToUse,
      instructions: payload.instructions,
    }),
  );

  const reject = async (proposal) => {
    const ok = await confirm({
      title: `Dismiss '${proposal.name}'?`,
      message: 'The staged proposal is discarded. Nothing is added to the skill library.',
      confirmLabel: 'Dismiss',
      danger: true,
    });
    if (!ok) return;
    await apply(client.rejectSkill(proposal.name));
  };

  return (
    <section className="skills" aria-label="Skill library">
      {confirmDialog}

      <div className="skills__toolbar">
        <h3 className="skills__title">Skill library</h3>
        <span className="skills__count" title="Skills enabled for every session">
          Active: {library.enabled ?? skills.filter((entry) => entry.enabled).length}
        </span>
        <button
          type="button"
          className="skills__new"
          onClick={() => setEditor({ mode: 'new', initial: {}, previousName: null })}
        >
          + New skill
        </button>
      </div>

      {error ? <p className="skills__error" role="alert">{error}</p> : null}

      {skills.length === 0 ? (
        <p className="skills__empty">
          There are no skills yet. Create one with <strong>+ New skill</strong>, or let the agent
          propose one during a session — a skill is available to every session once enabled.
        </p>
      ) : (
        <table className="skills__table">
          <thead>
            <tr>
              <th scope="col">Status</th>
              <th scope="col">Name</th>
              <th scope="col">Description</th>
              <th scope="col">Actions</th>
            </tr>
          </thead>
          <tbody>
            {skills.map((entry) => (
              <tr key={entry.name} className={entry.warning ? 'skills__row--warn' : undefined}>
                <td>
                  {/* A malformed document cannot be enabled: the toggle is inert and the
                      warning below says what to fix. */}
                  <label className={`skills__toggle${entry.warning ? ' skills__toggle--disabled' : ''}`}>
                    <input
                      type="checkbox"
                      checked={Boolean(entry.enabled)}
                      disabled={Boolean(entry.warning)}
                      aria-label={`Enable ${entry.name}`}
                      onChange={() => toggle(entry)}
                    />
                    <span className="skills__state">{entry.enabled ? 'ON' : 'OFF'}</span>
                  </label>
                </td>
                <td className="skills__cell-name">
                  <code className="skills__name">{entry.name}</code>
                  {entry.origin === 'agent' ? <span className="skills__badge" title="Proposed by the agent">agent</span> : null}
                </td>
                <td className="skills__cell-desc">
                  {entry.warning ? (
                    <span className="skills__warning" role="alert">⚠ {entry.warning}</span>
                  ) : (
                    <span className="skills__description">
                      {entry.description}
                      {entry.whenToUse ? (
                        <span className="skills__when"><em>When:</em> {entry.whenToUse}</span>
                      ) : null}
                    </span>
                  )}
                </td>
                <td className="skills__cell-actions">
                  <button
                    type="button"
                    className="skills__action"
                    disabled={Boolean(entry.warning)}
                    title={entry.warning ? 'Fix the document first' : `Edit ${entry.name}`}
                    onClick={() => setEditor({
                      mode: 'edit',
                      previousName: entry.name,
                      // The inventory's `body` is the editor's `instructions`: the field
                      // names are the document's on one side and the form's on the other.
                      initial: {
                        name: entry.name,
                        description: entry.description,
                        whenToUse: entry.whenToUse ?? '',
                        instructions: entry.body ?? '',
                      },
                    })}
                  >
                    Edit
                  </button>
                  <button type="button" className="skills__action skills__action--danger" onClick={() => remove(entry)}>
                    Delete
                  </button>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}

      <div className="skills__section">
        <h3 className="skills__subtitle">Pending agent suggestions</h3>
        {pending.length === 0 ? (
          <p className="skills__empty">Nothing is waiting for review.</p>
        ) : (
          <ul className="skills__pending">
            {pending.map((proposal) => (
              <li key={proposal.name} className="skills__card">
                <div className="skills__card-head">
                  <span className="skills__card-mark" aria-hidden="true">!</span>
                  <code className="skills__name">{proposal.name}</code>
                </div>
                <p className="skills__card-summary">{proposal.description}</p>
                {proposal.rationale ? <p className="skills__card-rationale">{proposal.rationale}</p> : null}
                <p className="skills__card-meta">
                  {proposal.generated ? `Generated ${proposal.generated}` : 'Just generated'} by Agent
                </p>
                <div className="skills__card-actions">
                  <button
                    type="button"
                    className="skills__action skills__action--primary"
                    onClick={() => setEditor({
                      mode: 'review',
                      previousName: null,
                      initial: {
                        name: proposal.name,
                        description: proposal.description,
                        whenToUse: proposal.whenToUse ?? '',
                        instructions: proposal.instructions ?? '',
                        rationale: proposal.rationale ?? '',
                        generated: proposal.generated ?? '',
                      },
                    })}
                  >
                    Review &amp; Approve
                  </button>
                  <button type="button" className="skills__action" onClick={() => reject(proposal)}>
                    Reject / Dismiss
                  </button>
                </div>
              </li>
            ))}
          </ul>
        )}
      </div>

      {editor ? (
        <SkillModal
          mode={editor.mode}
          initial={editor.initial}
          onClose={() => setEditor(null)}
          onSubmit={editor.mode === 'review' ? approve : save}
        />
      ) : null}
    </section>
  );
}
