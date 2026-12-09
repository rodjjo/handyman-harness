// The **Environment** tab: the workspace's own variables: the names and values every command in this
// workspace is given, added, edited and removed as a table. A value may name a variable of the
// **harness process** — `${VAR}` — which is how a deployment's proxy, registry or token reaches a
// workspace's commands without being written into a file, and `$${` is how a literal `${` is written
// (the rule is the backend's; this dialog only sends what is in the table).
//
// The rows are this view's own: adding, editing and removing them is its state and its handlers. The
// dialog keeps the last rows it is told about because it assembles the patch, and this tab unmounts
// when another shows — so the draft cannot live here alone. The validation the table can do itself
// (`envProblem`) and what it would send (`namedRows`) live here too, beside the rows they read.

import { useState } from 'react';

/// What the table would send: the rows that have a name, in order.
export const namedRows = (env) => env.filter((row) => row.name.trim() !== '').map((row) => ({ name: row.name.trim(), value: row.value }));

/// The checks the table can make before asking the backend: a name that is not an identifier, a name
/// the harness owns, and one set twice. The backend is still the authority (it answers with its own
/// sentence for anything that slips through), but a name that cannot work should say so here.
///
/// `active` is whether the Environment tab is the one showing: the table is only in front of the
/// operator then, so these sentences are only raised for a save made from it.
export const envProblem = (env, active) => {
  if (!active) return '';
  const rows = namedRows(env);
  const seen = new Set();
  for (const row of rows) {
    if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(row.name)) return `“${row.name}” is not a variable name: letters, digits and underscores, starting with a letter or an underscore.`;
    if (/^SYSTEM_/i.test(row.name) || ['DISPLAY', 'XAUTHORITY', 'XAUTHLOCALHOSTNAME', 'WAYLAND_DISPLAY', 'WAYLAND_SOCKET'].includes(row.name.toUpperCase())) {
      return `“${row.name}” is the harness's own: a workspace cannot set it.`;
    }
    if (seen.has(row.name)) return `“${row.name}” is set twice: a variable has one value.`;
    seen.add(row.name);
  }
  return '';
};

export default function WorkspaceEnvEditor({ env: initialEnv, onEnvChange, busy, maskValues, onMaskValuesChange }) {
  const [env, setEnv] = useState(() => initialEnv);

  /// The rows changed: keep this view's copy in step and hand the dialog the one the patch is built from.
  const commit = (next) => {
    setEnv(next);
    onEnvChange?.(next);
  };

  /// One row changed. Rows are the table's own order: adding appends, removing takes one away.
  const setRow = (index, field, value) => {
    commit(env.map((row, at) => (at === index ? { ...row, [field]: value } : row)));
  };
  const addRow = () => commit([...env, { name: '', value: '' }]);
  const removeRow = (index) => commit(env.filter((_, at) => at !== index));

  return (
    <section className="workspace-settings__env" aria-label="Environment">
      <div className="workspace-settings__env-head">
        <span className="workspace-settings__env-title">Variables</span>
        <div className="workspace-settings__env-actions">
          <label
            className="workspace-settings__toggle workspace-settings__env-mask"
            title="Show every value as dots, the way a secret is shown. The names stay readable."
          >
            <input
              type="checkbox"
              checked={maskValues}
              onChange={(event) => onMaskValuesChange?.(event.target.checked)}
              disabled={busy}
            />
            <span>Hide values</span>
          </label>
          <button type="button" className="workspace-settings__env-add" onClick={addRow} disabled={busy}>
            Add variable
          </button>
        </div>
      </div>
      {/* The syntax is the one thing an operator cannot guess from the fields, so it is said
          once here — and on the value field itself as its tooltip, where a person typing one
          will find it. */}
      <p className="workspace-settings__hint">
        Every command in this workspace runs with these. A value may name a variable of the
        harness's own environment with <code>{'${NAME}'}</code>, alone or inside a larger value
        (<code>http://{'${HOST}'}/test</code>); <code>{'$${'}</code> writes a literal{' '}
        <code>{'${'}</code>. A name the harness does not have expands to nothing.
      </p>
      {env.length === 0 ? (
        <p className="workspace-settings__env-empty">No variables yet: the commands inherit only what the harness sanitizes.</p>
      ) : (
        <ul className="workspace-settings__env-rows" aria-label="Workspace variables">
          {env.map((row, index) => (
            <li key={index} className="workspace-settings__env-row">
              <input
                className="workspace-settings__env-name"
                aria-label={`Variable name ${index + 1}`}
                placeholder="NAME"
                value={row.name}
                onChange={(event) => setRow(index, 'name', event.target.value)}
                disabled={busy}
              />
              <input
                className="workspace-settings__env-value"
                type={maskValues ? 'password' : 'text'}
                autoComplete="new-password"
                aria-label={`Variable value ${index + 1}`}
                placeholder="a value, or ${NAME} from the harness's environment"
                title="A value, or ${NAME} for a variable of the harness process — alone or inside a larger value. $${ writes a literal ${."
                value={row.value}
                onChange={(event) => setRow(index, 'value', event.target.value)}
                disabled={busy}
              />
              <button
                type="button"
                className="workspace-settings__env-remove"
                aria-label={`Remove variable ${index + 1}`}
                onClick={() => removeRow(index)}
                disabled={busy}
              >
                ×
              </button>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
