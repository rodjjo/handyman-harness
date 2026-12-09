// The question composer: the card that **replaces** the message input while the
// agent's turn is suspended on `ask_user_question`.
//
// It is presentation + local draft state only. The pending question arrives on the
// session (`pendingQuestion`), the answers go back through the client's
// `answerQuestion`, and the cancellation through `cancelQuestion`. Drafts are kept
// per question id, so paging back and forth never loses what the user typed; a new
// pending question remounts the component (its `key` is the question id), which is
// what discards the previous drafts.
//
// Because the open question parks the session's whole loop (no further tool calls,
// no goal rounds, no model requests until it resolves), the card also carries the
// two ways *out* of the wait that the normal composer's Stop button cannot provide
// while it is off screen: "Chat about it" (cancel the question, keep the turn) and
// "Stop generation" (abort the turn).

import { useMemo, useState } from 'react';
import Markdown from './Markdown.jsx';
import {
  allResolved,
  answerFor,
  answersFor,
  emptyDraft,
  initialDrafts,
  isPlanReview,
  isRecommended,
  isResolved,
  refusalLabel,
} from './questions.js';

export default function QuestionComposer({ questions = [], onSubmit, onCancel, onAbort }) {
  const [drafts, setDrafts] = useState(() => initialDrafts(questions));
  const [page, setPage] = useState(0);

  const total = questions.length;
  const index = Math.min(page, Math.max(0, total - 1));
  const current = questions[index];

  const update = (id, patch) => setDrafts((prev) => ({ ...prev, [id]: { ...emptyDraft(), ...prev[id], ...patch } }));
  const ready = useMemo(() => allResolved(questions, drafts), [questions, drafts]);

  if (!current) return null;

  const draft = drafts[current.id] ?? emptyDraft();
  const submit = () => onSubmit?.(answersFor(questions, drafts));
  const decide = (question, label) => {
    const next = { ...drafts, [question.id]: { selected: [label], custom: '', skipped: false } };
    setDrafts(next);
    onSubmit?.(answersFor(questions, next));
  };
  const toggleOption = (label) => {
    if (current.multi_select) {
      const selected = draft.selected.includes(label)
        ? draft.selected.filter((value) => value !== label)
        : [...draft.selected, label];
      update(current.id, { selected, skipped: false });
    } else {
      // Single-select: choosing a chip replaces the previous one — and a chip is
      // mutually exclusive with a custom answer (spec §3.2).
      update(current.id, { selected: [label], custom: '', skipped: false });
    }
  };

  const onCustomChange = (value) => {
    // Typing custom text in a single-select question deselects the chips.
    update(current.id, { custom: value, selected: current.multi_select ? draft.selected : [], skipped: false });
  };

  const skip = () => update(current.id, { ...emptyDraft(), skipped: true });

  const onKeyDown = (event) => {
    if (event.key !== 'Enter' || event.shiftKey) return; // Shift+Enter = newline
    if (total !== 1 || !ready) return; // multi-question batches submit from the pager
    event.preventDefault();
    submit();
  };

  const planReview = isPlanReview(current);
  const refuse = refusalLabel(current);
  const othersResolved = questions.every((question) => question.id === current.id || isResolved(question, drafts[question.id]));

  return (
    <div className="question-composer" role="group" aria-label="Agent question">
      <div className="question-composer__head">
        {current.header ? <span className="question-composer__badge">{current.header}</span> : <span />}
        {total > 1 && (
          <span className="question-composer__pager" aria-live="polite">
            Question {index + 1} of {total}
          </span>
        )}
      </div>

      <p className="question-composer__question">{current.question}</p>

      {current.detail && (
        <div className="question-composer__detail">
          <Markdown>{current.detail}</Markdown>
        </div>
      )}

      {planReview ? (
        <div className="question-composer__decisions">
          <button
            type="button"
            className="question-composer__primary"
            disabled={!othersResolved}
            onClick={() => decide(current, current.intent.approve)}
          >
            Approve
          </button>
          {refuse && (
            <button type="button" className="question-composer__secondary" disabled={!othersResolved} onClick={() => decide(current, refuse)}>
              Refuse
            </button>
          )}
          <button type="button" className="question-composer__ghost" onClick={onCancel}>
            Chat about it
          </button>
        </div>
      ) : (
        <>
          {current.options?.length > 0 && (
            <ul className="question-composer__options" role={current.multi_select ? 'group' : 'radiogroup'} aria-label={current.header || current.question}>
              {current.options.map((option) => {
                const checked = draft.selected.includes(option.label);
                return (
                  <li key={option.label}>
                    <button
                      type="button"
                      role={current.multi_select ? 'checkbox' : 'radio'}
                      aria-checked={checked}
                      className={`question-composer__option${checked ? ' question-composer__option--selected' : ''}${
                        isRecommended(option.label) ? ' question-composer__option--recommended' : ''
                      }`}
                      onClick={() => toggleOption(option.label)}
                    >
                      <span className="question-composer__option-label">{option.label}</span>
                      {option.description && <span className="question-composer__option-note">{option.description}</span>}
                    </button>
                  </li>
                );
              })}
            </ul>
          )}

          <textarea
            className="question-composer__custom"
            aria-label={current.options?.length > 0 ? 'Other answer' : 'Your answer'}
            placeholder={current.options?.length > 0 ? 'Other — type your own answer…' : 'Type your answer…'}
            rows={2}
            value={draft.custom}
            onChange={(event) => onCustomChange(event.target.value)}
            onKeyDown={onKeyDown}
          />
        </>
      )}

      <div className="question-composer__actions">
        <button type="button" className="question-composer__ghost" onClick={skip}>
          Skip
        </button>
        {total > 1 && (
          <button type="button" className="question-composer__ghost" disabled={index === 0} onClick={() => setPage(index - 1)}>
            Previous
          </button>
        )}
        {/* "Chat about it" hands the conversation back to free-form instructions:
            the tool call is cancelled (ASK_CANCELLED) and the composer returns. The
            plan-review card already carries it in its decision row. */}
        {!planReview && (
          <button type="button" className="question-composer__ghost" onClick={onCancel}>
            Chat about it
          </button>
        )}
        <span className="question-composer__spacer" />
        {/* Stop generation: the open question parks the session's whole loop, so the
            card must carry the abort the composer's Stop button normally would — a
            goal round waiting on the user is otherwise unreachable. It aborts the
            turn (the harness resolves the question with ASK_ABORTED first, because a
            waiting turn never reaches the abort-channel poll). */}
        <button type="button" className="question-composer__stop" onClick={onAbort} title="Stop the agent's turn">
          Stop generation
        </button>
        {total > 1 && index < total - 1 && (
          <button type="button" className="question-composer__secondary" onClick={() => setPage(index + 1)}>
            Next
          </button>
        )}
        <button type="button" className="question-composer__primary" disabled={!ready} onClick={submit}>
          Submit Answers
        </button>
      </div>
    </div>
  );
}

// Re-exported for the composer's tests (the pure rules live in `questions.js`).
export { answerFor };
