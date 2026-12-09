// The background jobs the agent is running right now (`bash(run_in_background: true)`),
// shown as a band in the composer next to the task list.
//
// It is a live view of the session's registry, but deliberately **only of the work in
// flight**: a job is listed while it runs (or while it is stopping) and disappears the
// moment it settles. A finished job is no longer something to watch, and its result
// reaches the conversation through the agent's own completion notice — so the band stays
// quiet instead of accumulating a history of everything that ever ran. (Nothing is lost:
// the model still reads a settled job's output with `job_output`, and `job_list` still
// reports it for the agent; the browser just stops showing it.)
//
// Each row leads with the **command** — that is what the user is deciding about when
// they stop a job, so a generic label is not enough. The command sits on one ellipsised
// line (with the description, when the model gave one, dimmed beside it) and opens into a
// fold with the whole thing, wrapped and scrollable, because a real command is often long
// or multi-line. Stopping a job asks through the app's confirmation modal, which shows
// the same command, so the user always sees exactly what they are killing. The output
// fold shows the registry's recent tail, so the model's own incremental reads are
// untouched: watching a job never steals the bytes the agent is waiting to read.

import { useConfirmation } from './ConfirmDialog.jsx';
import { useSession } from './hooks.js';

// The backend serializes a status as `{ state: 'running' | 'stopping' | 'completed' |
// 'killed' | 'failed', exit_code?, reason? }` (`harness_jobs::JobStatus`).
export function statusLabel(status) {
  const state = status?.state ?? 'unknown';
  if (state === 'completed') {
    return typeof status.exit_code === 'number' ? `completed, exit ${status.exit_code}` : 'completed';
  }
  if (state === 'failed') return `failed${status.reason ? `: ${status.reason}` : ''}`;
  return state;
}

// Whether a job is still occupying a process tree (the only ones worth showing).
export function isActive(status) {
  const state = status?.state;
  return state === 'running' || state === 'stopping';
}

// The jobs the band shows: the session's jobs that are still running or stopping.
export function visibleJobs(jobs) {
  return (Array.isArray(jobs) ? jobs : []).filter((job) => isActive(job?.status));
}

// Whether a command needs its own fold: a single short line is already fully readable in
// the row, anything longer (or multi-line) opens into the scrollable block.
export function needsCommandFold(command) {
  const text = typeof command === 'string' ? command : '';
  return text.includes('\n') || text.length > 60;
}

export default function JobsPanel({ client, sessionId }) {
  const session = useSession(client, sessionId);
  const jobs = visibleJobs(session?.jobs);
  // The app's one confirmation modal.
  const { confirm, dialog: confirmDialog } = useConfirmation();

  // Nothing running: the band is not rendered at all (not an empty one).
  if (jobs.length === 0) return null;

  // Stopping a job kills a process tree, so it asks first — and the prompt carries the
  // command, so the user confirms against what is actually running.
  const stop = async (job) => {
    const confirmed = await confirm({
      title: `Stop ${job.id}?`,
      message: 'The command and everything it started will be terminated.',
      detail: job.command,
      confirmLabel: 'Stop job',
      danger: true,
    });
    if (confirmed) client?.killJob?.(sessionId, job.id);
  };

  return (
    <details className="jobspanel" open>
      {confirmDialog}
      <summary className="msg__summary jobspanel__summary">
        <span className="msg__caret" aria-hidden="true" />
        <span className="jobspanel__title">Background jobs</span>
        <span className="jobspanel__count">
          {jobs.length} running
        </span>
      </summary>
      <ul className="jobspanel__list">
        {jobs.map((job) => (
          <li key={job.id} className={`jobspanel__item jobspanel__item--${job.status?.state ?? 'unknown'}`}>
            <div className="jobspanel__row">
              <span className="jobspanel__id">{job.id}</span>
              <span className="jobspanel__command" title={job.command}>{job.command}</span>
              <span className={`jobspanel__status jobspanel__status--${job.status?.state ?? 'unknown'}`}>
                {statusLabel(job.status)}
              </span>
              <button
                type="button"
                className="jobspanel__stop"
                onClick={() => stop(job)}
                aria-label={`Stop ${job.id}`}
              >
                Stop
              </button>
            </div>
            {job.label ? <div className="jobspanel__label">{job.label}</div> : null}
            {needsCommandFold(job.command) ? (
              <details className="jobspanel__command-fold">
                <summary className="jobspanel__command-summary">Full command</summary>
                <pre className="jobspanel__command-full">{job.command}</pre>
              </details>
            ) : null}
            {job.output ? (
              <details className="jobspanel__output-fold">
                <summary className="jobspanel__output-summary">Output</summary>
                <pre className="jobspanel__output">{job.output}</pre>
              </details>
            ) : null}
          </li>
        ))}
      </ul>
    </details>
  );
}
