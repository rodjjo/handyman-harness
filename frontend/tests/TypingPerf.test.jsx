import { describe, it, expect, afterEach, vi } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/react';
import ConversationPanel from '../src/ConversationPanel.jsx';

/**
 * Typing must not do the conversation's work.
 *
 * The composer's draft lives above the conversation view (so a tab or session switch cannot lose
 * it), which means every keystroke re-renders `ConversationPanel`. That is fine — the panel is a
 * header, a status bar and the composer — but it used to re-render *the whole transcript* with it:
 * `MessageList` recomputed its projections and re-rendered every row, and every row re-parsed its
 * Markdown. On a long conversation that is thousands of markdown parses per character typed, which
 * is what "typing is slow" was.
 *
 * The count is asserted rather than the clock: render counts are deterministic, so this cannot
 * flake on a busy machine, while a timing threshold would.
 */

// The Markdown renderer is the expensive part of a row, so it is the counter.
const counts = vi.hoisted(() => ({ markdown: 0 }));
vi.mock('../src/Markdown.jsx', () => ({
  default: ({ children }) => {
    counts.markdown += 1;
    return <span>{children}</span>;
  },
}));

const ROWS = 120;

/** A conversation long enough that re-rendering it per keystroke is measurable. */
function sessionWithRows() {
  const rows = [];
  for (let i = 0; i < ROWS; i += 1) {
    rows.push({ id: `u${i}`, type: 'user', text: `question ${i} — **bold** and \`code\`` });
    rows.push({ id: `c${i}`, type: 'content', text: `answer ${i}\n\n- one\n- two\n\n\`\`\`js\nconst x = ${i};\n\`\`\`` });
  }
  return {
    id: 's1',
    name: 'Chat',
    model: 'gpt-4',
    workspaceId: 'wp1',
    status: 'online',
    sending: false,
    questionsEnabled: true,
    pendingQuestion: null,
    contextLength: 0,
    pressureTokens: 0,
    rows,
    composing: [],
  };
}

function makeClient(session) {
  return {
    subscribe() { return () => {}; },
    getSession: () => session,
    getContextLength: () => null,
    getProviders: () => [{ id: 'local', label: 'Local', models: [{ id: 'gpt-4' }] }],
    getModelVision: () => null,
    getWorkspaces: () => [],
    connect() {}, disconnect() {}, sendMessage: vi.fn(), stopSession: vi.fn(),
    setQuestionsEnabled() {}, answerQuestion() {}, cancelQuestion() {},
    refreshSession: () => Promise.resolve(null),
  };
}

describe('typing in the composer', () => {
  afterEach(() => cleanup());

  it('does not re-render the transcript, however much is typed', () => {
    const session = sessionWithRows();
    render(<ConversationPanel client={makeClient(session)} sessionId="s1" />);

    // The transcript rendered once to appear at all.
    const afterMount = counts.markdown;
    expect(afterMount).toBeGreaterThan(0);

    const input = screen.getByLabelText('Message input');
    const started = performance.now();
    for (let i = 1; i <= 20; i += 1) {
      fireEvent.change(input, { target: { value: 'x'.repeat(i) } });
    }
    const elapsed = performance.now() - started;
    // Informational, and printed *before* the assertions so a regression still reports its cost:
    // a timing threshold here would flake on a busy machine, so only the counts are asserted.
    console.info(`20 keystrokes over ${ROWS * 2} rows: ${elapsed.toFixed(1)}ms, ${counts.markdown - afterMount} markdown re-parses`);

    // The invariant: 20 keystrokes over a 240-row conversation add no markdown work at all. Before
    // the fix this grew by 20 × (rows carrying markdown) — 4 800 parses for this conversation.
    expect(counts.markdown - afterMount).toBe(0);
    expect(input.value).toBe('x'.repeat(20));
  });
});
