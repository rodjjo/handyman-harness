import { useEffect, useState } from 'react';
import { useConfirmation } from './ConfirmDialog.jsx';
import GoalEditModal from './GoalEditModal.jsx';

// The autonomous goal surface for the active session.
//
// It has two parts:
//   * a compact **active-goal bar** shown just above the message input — it names
//     the active goal (or says there is none) and carries a button;
//   * a **modal** (opened by that button) that manages *all* the session's goals:
//     create, edit, pause/resume/complete, delete.
//
// The panel is intentionally present-only: all state lives in the client. The
// modal width is a window-sized overlay, so the conversation layout never moves.

const PHASE_LABEL = {
  active: 'Active',
  paused: 'Paused',
  blocked: 'Blocked',
  complete: 'Complete',
};

// The backend serializes GoalPhase with snake_case (active/paused/blocked/complete),
// which are exactly the keys PHASE_LABEL and ACTIONS expect.
const PHASE_KEY = {
  active: 'active',
  paused: 'paused',
  blocked: 'blocked',
  complete: 'complete',
};

// Map a goal's lifecycle phase to the actions the caller is allowed to take:
//   Active  -> Pause, Delete
//   Paused  -> Resume, Delete
//   Blocked -> Delete
//   Complete / unknown -> Delete
// **Edit** is offered for every goal the modal lists: the objective is what the agent works on, and
// a goal the operator paused is the one they most often want to reword (resuming it first would
// start the agent on the text they are about to replace).
const ACTIONS = {
  active: [{ verb: 'Pause', action: 'pause' }],
  paused: [{ verb: 'Resume', action: 'resume' }],
  blocked: [],
};

// The bulk goal actions, and the confirmation each one asks through the app's modal:
// resume/pause/remove change *every* goal of the session at once.
const BULK = {
  resume: { title: 'Resume all goals', confirmLabel: 'Resume all' },
  pause: { title: 'Pause all goals', confirmLabel: 'Pause all' },
  clear: { title: 'Remove all goals', confirmLabel: 'Remove all', danger: true },
};

export default function GoalPanel({ client, sessionId, route = null }) {
  const session = client.getSession(sessionId);
  const goals = Array.isArray(session?.goals) ? session.goals : [];
  const active = goals.find((goal) => goal.phase === 'active');
  // The bar names the active goal; when there is none it falls back to the first goal
  // so a Paused/Blocked one (a user-added goal starts Paused) is still visible and one
  // click from being resumed.
  const shown = active ?? goals[0] ?? null;
  const [open, setOpen] = useState(false);
  // The goal whose objective is being rewritten, if any (its editor opens over the modal).
  const [editing, setEditing] = useState(null);
  const [objective, setObjective] = useState('');
  // Why the last goal action did not happen, as the server worded it. A resume is a request to put
  // the agent to work, and the one thing that can refuse it outright is a session with no model to
  // run on — a sentence the operator has to see, or a goal that stays Paused looks like a button
  // that did nothing.
  const [notice, setNotice] = useState('');
  // The app's one confirmation modal (the bulk actions ask through it).
  const { confirm, dialog: confirmDialog } = useConfirmation();

  // Close the modal when the active session changes (its goals are different).
  useEffect(() => {
    setOpen(false);
    setNotice('');
  }, [sessionId]);

  // The composer's route, which every goal action carries (see `client/goal.js`): the harness keeps
  // no default model, and a session nothing has been sent to has no route on the server at all.
  const routeReady = Boolean(route?.provider && route?.model);
  // What a goal needs and does not have, when the operator asks for work with no model picked.
  const routeHint = 'Pick a provider and a model in the composer first: a goal has no default model to run on.';

  // Run one goal action, surfacing the server's own refusal sentence (nothing here is load-bearing
  // for the request: the server decides, and says why).
  const run = async (action) => {
    const result = await action();
    const refused = result && (result.status === 'error' || result.code);
    setNotice(refused ? result.detail ?? result.error ?? 'The action was refused.' : '');
    return result;
  };

  // Escape closes the modal — unless the goal editor is open over it, where Escape belongs to the
  // editor (both listen on the window, so the panel stands down for as long as one is up).
  useEffect(() => {
    if (!open || editing) return undefined;
    const onKey = (event) => {
      if (event.key === 'Escape') setOpen(false);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [open, editing]);

  const onCreate = async (event) => {
    event.preventDefault();
    const text = objective.trim();
    if (!text || !sessionId) return;
    await run(() => client.createGoal(sessionId, text, undefined, route));
    setObjective('');
  };

  const onTransition = (goal, action) => run(() => client.transitionGoal(sessionId, goal.goal_id, action, { route }));

  const onDelete = (goal) => client.deleteGoal(sessionId, goal.goal_id);

  /// Save one rewritten objective: the goal's own revision goes with it, so a change that landed
  /// while the editor was open is a conflict the server names rather than a silent overwrite. The
  /// editor closes on the new snapshot and stays open (with the reason on screen) on a refusal.
  const onEdit = async (goal, text) => {
    const result = await run(() => client.transitionGoal(sessionId, goal.goal_id, 'edit', {
      objective: text,
      revision: goal.revision,
      route,
    }));
    if (result && result.goal_id) setEditing(null);
    return result;
  };

  // Bulk actions (every live goal at once), each behind the confirmation modal. `resume`
  // activates the paused/blocked ones, `pause` stops the active ones, `clear` removes
  // them all. A no-op when the session has no goals.
  const onBulk = async (action) => {
    if (!sessionId || goals.length === 0) return undefined;
    const what = `${goals.length} goal${goals.length === 1 ? '' : 's'}`;
    const question =
      action === 'clear'
        ? `Remove all ${what}? This cannot be undone.`
        : action === 'pause'
          ? `Pause all ${what}? The agent stops working on them until you resume.`
          : `Resume all ${what}? The agent starts working on them.`;
    const confirmed = await confirm({ ...BULK[action], message: question });
    if (!confirmed) return undefined;
    return run(() => client.bulkGoals(sessionId, action, route));
  };

  const hasActive = goals.some((goal) => goal.phase === 'active');
  const hasResumable = goals.some((goal) => goal.phase !== 'active');

  const activeKey = shown ? PHASE_KEY[shown.phase] ?? 'active' : null;
  const activeLabel = shown ? PHASE_LABEL[shown.phase] ?? shown.phase : null;

  return (
    <>
      {/* The compact strip above the input: the goal at a glance, a one-click Resume
          when it is waiting (a user-added goal starts Paused and does nothing until it
          is resumed), and the button that opens the management modal. */}
      <div className="goalbar" aria-label="Active goal">
        {shown ? (
          <>
            <span className={`goals__phase goals__phase--${activeKey}`}>{activeLabel}</span>
            <span className="goalbar__objective" title={shown.objective}>
              {shown.objective}
            </span>
            {shown.origin === 'agent' && (
              <span className="goals__origin" title="The agent set this goal for itself; activating one of yours removes it">
                agent
              </span>
            )}
          </>
        ) : (
          <span className="goalbar__none">No active goal</span>
        )}
        {shown && shown.phase === 'paused' && (
          <button
            type="button"
            className="goalbar__action"
            onClick={() => onTransition(shown, 'resume')}
            aria-label="Resume goal"
            title={routeReady ? 'Start the agent working on this goal' : routeHint}
          >
            Resume
          </button>
        )}
        {notice && (
          <span className="goalbar__notice" role="status" title={notice}>
            {notice}
          </span>
        )}
        <button type="button" className="goalbar__manage" onClick={() => setOpen(true)} aria-label="Manage goals">
          {goals.length > 0 ? `Goals (${goals.length})` : 'Goals'}
        </button>
      </div>

      {open && (
        <div className="goals-modal" role="dialog" aria-modal="true" aria-label="Goals">
        {confirmDialog}
          {/* Click-away scrim (behind the panel). */}
          <div className="goals-modal__scrim" onClick={() => setOpen(false)} aria-hidden="true" />

          <div className="goals-modal__panel">
            <header className="goals__header goals-modal__header">
              <h2 className="goals__title">Goals</h2>
              <button type="button" className="goals-modal__close" onClick={() => setOpen(false)} aria-label="Close goals">
                ×
              </button>
            </header>

            <form className="goals__create" onSubmit={onCreate}>
              <input
                className="goals__input"
                type="text"
                value={objective}
                placeholder="Set a goal for this session…"
                aria-label="New goal objective"
                onChange={(event) => setObjective(event.target.value)}
              />
              <button className="goals__create-btn" type="submit" disabled={!objective.trim()}>
                Add goal
              </button>
            </form>

            {/* Why the last action did not happen, as the server worded it (a resume with no model
                to run on): kept in the modal as well as the bar, so the sentence stays where the
                button that produced it was pressed. */}
            {notice && (
              <p className="goals__notice" role="status">
                {notice}
              </p>
            )}

            {/* Bulk lifecycle for the whole session. Resume/Pause are scoped to the
                goals they can change; Remove applies to all and confirms first. */}
            {goals.length > 0 && (
              <div className="goals__bulk" role="group" aria-label="Bulk goal actions">
                <button
                  type="button"
                  className="goals__btn"
                  onClick={() => onBulk('resume')}
                  disabled={!hasResumable}
                  aria-label="Resume all goals"
                  title="Resume every paused or blocked goal"
                >
                  Resume all
                </button>
                <button
                  type="button"
                  className="goals__btn"
                  onClick={() => onBulk('pause')}
                  disabled={!hasActive}
                  aria-label="Pause all goals"
                  title="Pause every active goal"
                >
                  Pause all
                </button>
                <button
                  type="button"
                  className="goals__btn goals__btn--danger"
                  onClick={() => onBulk('clear')}
                  aria-label="Remove all goals"
                  title="Remove every goal of this session"
                >
                  Remove all
                </button>
              </div>
            )}

            {goals.length === 0 ? (
              <p className="goals__empty">No goals set for this session.</p>
            ) : (
              <ul className="goals__list">
                {goals.map((goal) => {
                  const phaseKey = PHASE_KEY[goal.phase] ?? 'active';
                  const phaseLabel = PHASE_LABEL[goal.phase] ?? goal.phase;
                  const actions = ACTIONS[phaseKey] ?? [];
                  return (
                    <li className="goals__item" key={goal.goal_id}>
                      <div className="goals__row">
                        <span className={`goals__phase goals__phase--${phaseKey}`}>{phaseLabel}</span>
                        <span className="goals__objective">{goal.objective}</span>
                        {/* Whose goal this is. The two are otherwise identical on screen, and the
                            difference decides what happens when the operator activates one of
                            theirs: the agent's goals yield (see the priority rule), so a goal that
                            disappears has to have been identifiable as the agent's. */}
                        {goal.origin === 'agent' && (
                          <span className="goals__origin" title="The agent set this goal for itself; activating one of yours removes it">
                            agent
                          </span>
                        )}
                      </div>

                      {phaseKey === 'blocked' && goal.blocker && (
                        <p className="goals__blocker">
                          {Array.isArray(goal.blocker) ? goal.blocker[1] ?? goal.blocker[0] : goal.blocker}
                        </p>
                      )}

                      {goal.max_goal_rounds > 0 && (
                        <p className="goals__meta">
                          Round budget: {goal.rounds_started} / {goal.max_goal_rounds}
                        </p>
                      )}

                      <div className="goals__actions">
                        <button className="goals__btn" onClick={() => setEditing(goal)}>
                          Edit
                        </button>
                        {actions.map(({ verb, action }) => (
                          <button
                            key={action}
                            className="goals__btn"
                            onClick={() => onTransition(goal, action)}
                            title={action === 'resume' && !routeReady ? routeHint : undefined}
                          >
                            {verb}
                          </button>
                        ))}
                        <button className="goals__btn goals__btn--danger" onClick={() => onDelete(goal)}>
                          Delete
                        </button>
                      </div>
                    </li>
                  );
                })}
              </ul>
            )}
          </div>

          {editing && (
            <GoalEditModal
              key={editing.goal_id}
              goal={editing}
              onSave={(text) => onEdit(editing, text)}
              onCancel={() => setEditing(null)}
            />
          )}
        </div>
      )}
    </>
  );
}
