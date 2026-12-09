// The agent's task list, shown above the active-goal strip in the composer.
//
// It is **read-only**: the list belongs to the agent's `todo_write` tool (a whole-list
// snapshot on the session log), so the user watches progress but cannot edit it. The
// panel appears only while a list exists — the backend retires it when a new turn starts
// after the previous one finished cleanly, and keeps it when that turn was interrupted
// (a stop, or a restart resumed with "continue") — and it is folded/unfolded with a
// `<details>` summary, like the thinking and tool rows. Because the composer is pinned to
// the bottom of the conversation, a growing list grows *upward*.

import { useSession } from './hooks.js';

const STATUS_GLYPH = { pending: '○', in_progress: '◐', completed: '●' };
const STATUS_LABEL = { pending: 'Pending', in_progress: 'In progress', completed: 'Completed' };

export default function TodoPanel({ client, sessionId }) {
  const session = useSession(client, sessionId);
  const todos = Array.isArray(session?.todos) ? session.todos : [];
  if (todos.length === 0) return null;

  const counts = todos.reduce((acc, todo) => {
    acc[todo.status] = (acc[todo.status] || 0) + 1;
    return acc;
  }, {});
  const completed = counts.completed || 0;
  const active = counts.in_progress || 0;

  return (
    <details className="todopanel" open>
      <summary className="msg__summary todopanel__summary">
        <span className="msg__caret" aria-hidden="true" />
        <span className="todopanel__title">Tasks</span>
        <span className="todopanel__progress" title={`${completed} of ${todos.length} completed`}>
          {completed}/{todos.length}
        </span>
        {active > 0 && <span className="todopanel__active">{active} in progress</span>}
      </summary>
      <ul className="todopanel__list">
        {todos.map((todo) => (
          <li key={todo.content} className={`todopanel__item todopanel__item--${todo.status}`}>
            <span className="todopanel__glyph" aria-hidden="true">{STATUS_GLYPH[todo.status] || '○'}</span>
            <span className="todopanel__content">{todo.content}</span>
            <span className="todopanel__status">{STATUS_LABEL[todo.status] || todo.status}</span>
          </li>
        ))}
      </ul>
    </details>
  );
}
