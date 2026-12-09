// Pure helpers for the user-question protocol (`ask_user_question`).
//
// The composer is presentation; everything that can be computed from the pending
// questions and the user's drafts lives here, so the component stays thin and the
// rules are unit-testable without rendering. The shapes match the backend's
// `harness-user-question` crate: a question is
// `{ id, question, header?, options?, multi_select?, detail?, intent? }` and an
// answer is `{ id, selected, custom? }`.

// The label suffix the model is told to append to a recommended option
// (`harness_user_question::RECOMMENDED_SUFFIX` on the backend).
export const RECOMMENDED_SUFFIX = ' (Recommended)';

// Whether an option label is the recommended choice, by that suffix.
export function isRecommended(label) {
  return typeof label === 'string' && label.trimEnd().endsWith(RECOMMENDED_SUFFIX);
}

// A fresh draft for one question: nothing selected, no custom text, not skipped.
export function emptyDraft() {
  return { selected: [], custom: '', skipped: false };
}

// Drafts for a whole batch, keyed by question id (the answer correlation id).
export function initialDrafts(questions) {
  const drafts = {};
  for (const question of questions ?? []) drafts[question.id] = emptyDraft();
  return drafts;
}

// The answer one question submits.
//
// Single-select: a typed custom answer is mutually exclusive with a chosen option
// (typing deselects the chips). Multi-select: custom text supplements the chips.
// A skipped question clears both. (Spec §3.2.)
export function answerFor(question, draft = {}) {
  const custom = (draft.custom ?? '').trim();
  const selected = [...(draft.selected ?? [])];
  if (draft.skipped) return { id: question.id, selected: [] };
  const answer = { id: question.id, selected: question.multi_select ? selected : (custom ? [] : selected) };
  if (custom) answer.custom = custom;
  return answer;
}

// Whether one question is answered or explicitly skipped — the Submit gate, so a
// blank question is never submitted by accident.
export function isResolved(question, draft) {
  if (!draft) return false;
  if (draft.skipped) return true;
  if ((draft.selected ?? []).length > 0) return true;
  return (draft.custom ?? '').trim().length > 0;
}

// Whether every question of the batch is answered or skipped.
export function allResolved(questions, drafts = {}) {
  return (questions ?? []).every((question) => isResolved(question, drafts[question.id]));
}

// The whole batch, in question order, ready for the answer endpoint.
export function answersFor(questions, drafts = {}) {
  return (questions ?? []).map((question) => answerFor(question, drafts[question.id]));
}

// The option a plan review's "Refuse" action submits: the first option that is not
// the intent's approve label (`null` when the question offers no alternative).
export function refusalLabel(question) {
  const approve = question?.intent?.approve;
  return (question?.options ?? []).find((option) => option.label !== approve)?.label ?? null;
}

// Whether a question is the plan-review card (spec §3.4).
export function isPlanReview(question) {
  return question?.intent?.kind === 'plan-review';
}
