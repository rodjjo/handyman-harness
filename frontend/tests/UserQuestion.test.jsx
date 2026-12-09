import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent, cleanup, act } from '@testing-library/react';
import Chat from '../src/Chat.jsx';
import QuestionComposer from '../src/QuestionComposer.jsx';
import { HarnessClient } from '../src/client.js';
import {
  allResolved,
  answerFor,
  answersFor,
  emptyDraft,
  isPlanReview,
  isRecommended,
  refusalLabel,
} from '../src/questions.js';

/**
 * The `ask_user_question` front end.
 *
 * - The pure answer rules (single-select vs multi-select vs open-ended, skip,
 *   recommendation suffix) are asserted directly.
 * - The REST surface and the live-event folding are asserted against a real
 *   `HarnessClient`.
 * - The composer takeover (the card replacing the message input) and its
 *   interactions are rendered through the real `Chat` / `QuestionComposer`.
 */

const noopWebSocket = () => ({
  onopen: null, onclose: null, onerror: null, onmessage: null,
  send() {}, close() {}, addEventListener() {}, removeEventListener() {},
});

const CHOICE = {
  id: 'deploy_env',
  header: 'Deployment',
  question: 'Select the target environment:',
  options: [
    { label: 'Staging (Recommended)', description: 'Test before production' },
    { label: 'Production', description: 'Immediate live rollout' },
  ],
};

const OPEN = { id: 'domain-name', question: 'Enter the custom domain.' };

const PLAN = {
  id: 'plan-approval',
  question: 'Do you approve the plan?',
  detail: '# The plan\n\n1. do the thing',
  options: [{ label: 'Approve Plan (Recommended)' }, { label: 'Revise Plan' }],
  intent: { kind: 'plan-review', approve: 'Approve Plan (Recommended)' },
};

const pending = (questions) => ({ question_id: 'question-7', questions });

// --- the pure answer rules ---------------------------------------------------

describe('user-question answer rules', () => {
  it('detects the recommended label suffix', () => {
    expect(isRecommended('Staging (Recommended)')).toBe(true);
    expect(isRecommended('Staging (Recommended) ')).toBe(true);
    expect(isRecommended('Recommended staging')).toBe(false);
    expect(isRecommended(undefined)).toBe(false);
  });

  it('a single-select chip is mutually exclusive with a custom answer', () => {
    const chosen = answerFor(CHOICE, { selected: ['Production'], custom: '' });
    expect(chosen).toEqual({ id: 'deploy_env', selected: ['Production'] });

    // Typing custom text drops the chips (the custom field deselects them).
    const custom = answerFor(CHOICE, { selected: ['Production'], custom: '  staging-eu  ' });
    expect(custom).toEqual({ id: 'deploy_env', selected: [], custom: 'staging-eu' });
  });

  it('a multi-select answer keeps the chips and supplements them with the note', () => {
    const question = { ...CHOICE, multi_select: true };
    expect(answerFor(question, { selected: ['Staging (Recommended)', 'Production'], custom: 'port 9100' })).toEqual({
      id: 'deploy_env',
      selected: ['Staging (Recommended)', 'Production'],
      custom: 'port 9100',
    });
  });

  it('a skipped or empty question submits an empty selection (never a stray custom)', () => {
    expect(answerFor(CHOICE, { selected: ['Production'], custom: 'ignored', skipped: true })).toEqual({
      id: 'deploy_env',
      selected: [],
    });
    expect(answerFor(OPEN, emptyDraft())).toEqual({ id: 'domain-name', selected: [] });
  });

  it('only gates Submit once every question is answered or skipped', () => {
    const questions = [CHOICE, OPEN];
    expect(allResolved(questions, { deploy_env: { selected: ['Production'] }, 'domain-name': emptyDraft() })).toBe(false);
    expect(
      allResolved(questions, {
        deploy_env: { selected: ['Production'] },
        'domain-name': { ...emptyDraft(), custom: 'api.example.com' },
      }),
    ).toBe(true);
    expect(
      allResolved(questions, { deploy_env: { ...emptyDraft(), skipped: true }, 'domain-name': emptyDraft() }),
    ).toBe(false);
  });

  it('builds the whole batch in question order', () => {
    const answers = answersFor([CHOICE, OPEN], {
      deploy_env: { selected: ['Production'] },
      'domain-name': { custom: 'api.example.com' },
    });
    expect(answers).toEqual([
      { id: 'deploy_env', selected: ['Production'] },
      { id: 'domain-name', selected: [], custom: 'api.example.com' },
    ]);
  });

  it('recognizes a plan review and its refusal option', () => {
    expect(isPlanReview(PLAN)).toBe(true);
    expect(isPlanReview(CHOICE)).toBe(false);
    expect(refusalLabel(PLAN)).toBe('Revise Plan');
    expect(refusalLabel({ options: [{ label: 'Only' }], intent: { approve: 'Only' } })).toBe(null);
  });
});

// --- the REST surface --------------------------------------------------------

describe('HarnessClient user-question REST methods', () => {
  it('answerQuestion POSTs the answers to the session endpoint', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => ({ status: 'ok' }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    const answers = [{ id: 'deploy_env', selected: ['Production'] }];
    await client.answerQuestion('s1', answers);
    expect(calls[0].url).toBe('/api/sessions/s1/user-question/answer');
    expect(calls[0].opts.method).toBe('POST');
    expect(JSON.parse(calls[0].opts.body)).toEqual({ answers });
  });

  it('cancelQuestion and setQuestionsEnabled hit their endpoints', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => ({ status: 'ok', questions_enabled: false }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._sessions.set('s1', { id: 's1', questionsEnabled: true });

    await client.cancelQuestion('s1');
    expect(calls[0].url).toBe('/api/sessions/s1/user-question/cancel');
    expect(calls[0].opts.method).toBe('POST');

    await client.setQuestionsEnabled('s1', false);
    expect(calls[1].url).toBe('/api/sessions/s1/user-question/enabled');
    expect(JSON.parse(calls[1].opts.body)).toEqual({ enabled: false });
    // The response is authoritative and updates the session state the UI reads.
    expect(client.getSession('s1').questionsEnabled).toBe(false);
  });
});

// --- the live event stream ---------------------------------------------------

describe('HarnessClient (user-question events)', () => {
  class FakeWS {
    onopen = null;
    onclose = null;
    onerror = null;
    onmessage = () => {};
    constructor() { FakeWS.instances.push(this); }
    send() {}
    receive(data) { this.onmessage({ data }); }
    close() {}
  }
  FakeWS.instances = [];

  afterEach(() => {
    cleanup();
    FakeWS.instances = [];
  });

  function connected() {
    const client = new HarnessClient({ WebSocketImpl: () => new FakeWS() });
    client._sessions.set('s1', { id: 's1', workspaceId: 'wp1', name: 'New', rows: [], status: 'idle', sending: false });
    client._sessionsByWorkspace.set('wp1', [client.getSession('s1')]);
    client.connect(client.getSession('s1'));
    return { client, ws: FakeWS.instances[0] };
  }

  it('a pending question survives a reload through the init snapshot', () => {
    const { client, ws } = connected();
    act(() =>
      ws.receive(
        JSON.stringify({
          type: 'init',
          session: {
            rows: [],
            name: 'New',
            model: null,
            visibility: 'listing',
            questions_enabled: false,
            pending_question: pending([CHOICE]),
          },
        }),
      ),
    );
    expect(client.getSession('s1').pendingQuestion.questions[0].id).toBe('deploy_env');
    expect(client.getSession('s1').questionsEnabled).toBe(false);
  });

  it('folds UserQuestion / UserQuestionResolved / UserQuestionsEnabled', () => {
    const { client, ws } = connected();
    const s = () => client.getSession('s1');

    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'UserQuestion', question_id: 'q1', questions: [CHOICE] } })));
    expect(s().pendingQuestion).toEqual({ question_id: 'q1', questions: [CHOICE] });
    // A question is not a conversation row: it takes over the composer instead.
    expect(s().rows).toEqual([]);

    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'UserQuestionsEnabled', enabled: false } })));
    expect(s().questionsEnabled).toBe(false);

    act(() => ws.receive(JSON.stringify({ type: 'event', event: { type: 'UserQuestionResolved', question_id: 'q1' } })));
    expect(s().pendingQuestion).toBe(null);
  });
});

// --- the composer takeover ---------------------------------------------------

describe('Chat — the question card replaces the message input', () => {
  afterEach(() => cleanup());

  function renderChat(props = {}) {
    return render(
      <Chat
        items={[]}
        sending={false}
        onSubmit={() => {}}
        onAbort={() => {}}
        questionsEnabled
        onToggleQuestions={() => {}}
        {...props}
      />,
    );
  }

  it('shows the message input and the questions toggle when nothing is pending', () => {
    renderChat();
    expect(screen.getByLabelText('Message input')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Questions on' })).toBeTruthy();
    // The toggle is a pressed-state control: pressed means "questions refused".
    expect(screen.getByRole('button', { name: 'Questions on' }).getAttribute('aria-pressed')).toBe('false');
  });

  it('reflects and flips the questions toggle', () => {
    const onToggleQuestions = vi.fn();
    renderChat({ questionsEnabled: false, onToggleQuestions });
    const toggle = screen.getByRole('button', { name: 'Questions off' });
    expect(toggle.getAttribute('aria-pressed')).toBe('true');
    fireEvent.click(toggle);
    expect(onToggleQuestions).toHaveBeenCalledTimes(1);
  });

  it('replaces the input with the question card while a question is pending', () => {
    renderChat({ pendingQuestion: pending([CHOICE]) });
    expect(screen.queryByLabelText('Message input')).toBeNull();
    expect(screen.getByRole('group', { name: 'Agent question' })).toBeTruthy();
    expect(screen.getByText('Select the target environment:')).toBeTruthy();
    expect(screen.getByText('Deployment')).toBeTruthy();
    expect(screen.getByRole('radio', { name: /Staging \(Recommended\)/ })).toBeTruthy();
  });
});

describe('QuestionComposer', () => {
  afterEach(() => cleanup());

  it('submits the selected option and gates Submit on an answer', () => {
    const onSubmit = vi.fn();
    render(<QuestionComposer questions={[CHOICE]} onSubmit={onSubmit} onCancel={() => {}} />);
    const submit = screen.getByRole('button', { name: 'Submit Answers' });
    expect(submit.disabled).toBe(true);

    fireEvent.click(screen.getByRole('radio', { name: /Production/ }));
    expect(submit.disabled).toBe(false);
    fireEvent.click(submit);
    // The recommended option is not chosen just because it is first.
    expect(onSubmit).toHaveBeenCalledWith([{ id: 'deploy_env', selected: ['Production'] }]);
  });

  it('typing a custom answer deselects the chip (single-select)', () => {
    const onSubmit = vi.fn();
    render(<QuestionComposer questions={[CHOICE]} onSubmit={onSubmit} onCancel={() => {}} />);
    fireEvent.click(screen.getByRole('radio', { name: /Production/ }));
    fireEvent.change(screen.getByLabelText('Other answer'), { target: { value: 'staging-eu' } });
    expect(screen.getByRole('radio', { name: /Production/ }).getAttribute('aria-checked')).toBe('false');
    fireEvent.click(screen.getByRole('button', { name: 'Submit Answers' }));
    expect(onSubmit).toHaveBeenCalledWith([{ id: 'deploy_env', selected: [], custom: 'staging-eu' }]);
  });

  it('an open-ended question renders just the text field and submits it', () => {
    const onSubmit = vi.fn();
    render(<QuestionComposer questions={[OPEN]} onSubmit={onSubmit} onCancel={() => {}} />);
    expect(screen.queryByRole('radio')).toBeNull();
    const field = screen.getByLabelText('Your answer');
    fireEvent.change(field, { target: { value: 'api.example.com' } });
    // Enter submits a single-question prompt.
    fireEvent.keyDown(field, { key: 'Enter' });
    expect(onSubmit).toHaveBeenCalledWith([{ id: 'domain-name', selected: [], custom: 'api.example.com' }]);
  });

  it('Shift+Enter does not submit', () => {
    const onSubmit = vi.fn();
    render(<QuestionComposer questions={[OPEN]} onSubmit={onSubmit} onCancel={() => {}} />);
    const field = screen.getByLabelText('Your answer');
    fireEvent.change(field, { target: { value: 'line one' } });
    fireEvent.keyDown(field, { key: 'Enter', shiftKey: true });
    expect(onSubmit).not.toHaveBeenCalled();
  });

  it('a multi-select question keeps the chips and a supplementary note', () => {
    const onSubmit = vi.fn();
    const question = { ...CHOICE, multi_select: true };
    render(<QuestionComposer questions={[question]} onSubmit={onSubmit} onCancel={() => {}} />);
    fireEvent.click(screen.getByRole('checkbox', { name: /Staging \(Recommended\)/ }));
    fireEvent.click(screen.getByRole('checkbox', { name: /Production/ }));
    fireEvent.change(screen.getByLabelText('Other answer'), { target: { value: 'bind 9100' } });
    fireEvent.click(screen.getByRole('button', { name: 'Submit Answers' }));
    expect(onSubmit).toHaveBeenCalledWith([
      { id: 'deploy_env', selected: ['Staging (Recommended)', 'Production'], custom: 'bind 9100' },
    ]);
  });

  it('Skip clears the question and lets the batch be submitted', () => {
    const onSubmit = vi.fn();
    render(<QuestionComposer questions={[CHOICE]} onSubmit={onSubmit} onCancel={() => {}} />);
    fireEvent.click(screen.getByRole('button', { name: 'Skip' }));
    const submit = screen.getByRole('button', { name: 'Submit Answers' });
    expect(submit.disabled).toBe(false);
    fireEvent.click(submit);
    expect(onSubmit).toHaveBeenCalledWith([{ id: 'deploy_env', selected: [] }]);
  });

  it('selects the option that was clicked when the recommended one is in the middle (a 3-option question)', () => {
    // The report this covers: a question whose options are three per question with the recommended
    // choice **in the middle**, where clicking the **first** option must select the first — never the
    // recommended one, by position or by suffix.
    const first = { id: 'q1', header: 'Group A', question: 'Pick one from group A', options: [
      { label: 'A one' },
      { label: 'A two (Recommended)' },
      { label: 'A three' },
    ] };
    const second = { id: 'q2', header: 'Group B', question: 'Pick one from group B', options: [
      { label: 'B one' },
      { label: 'B two (Recommended)' },
      { label: 'B three' },
    ] };
    const onSubmit = vi.fn();
    render(<QuestionComposer questions={[first, second]} onSubmit={onSubmit} onCancel={() => {}} />);

    const option = (label) => screen.getByRole('radio', { name: new RegExp(`^${label}$`) });
    // Before anything is clicked, no option is checked and the recommended one is only marked.
    expect(option('A one').getAttribute('aria-checked')).toBe('false');
    expect(option('A two \\(Recommended\\)').getAttribute('aria-checked')).toBe('false');
    expect(option('A two \\(Recommended\\)').className).toContain('question-composer__option--recommended');
    expect(option('A one').className).not.toContain('--recommended');

    fireEvent.click(option('A one'));
    expect(option('A one').getAttribute('aria-checked')).toBe('true');
    expect(option('A two \\(Recommended\\)').getAttribute('aria-checked')).toBe('false');
    expect(option('A three').getAttribute('aria-checked')).toBe('false');

    fireEvent.click(screen.getByRole('button', { name: 'Next' }));
    fireEvent.click(option('B one'));
    expect(option('B one').getAttribute('aria-checked')).toBe('true');
    expect(option('B two \\(Recommended\\)').getAttribute('aria-checked')).toBe('false');

    fireEvent.click(screen.getByRole('button', { name: 'Submit Answers' }));
    expect(onSubmit).toHaveBeenCalledWith([
      { id: 'q1', selected: ['A one'] },
      { id: 'q2', selected: ['B one'] },
    ]);
  });

  it('selects the first of six options when the recommended one is in the middle (one question, two groups)', () => {
    // The same question written as **one** list of six — the model's "two groups of three" — with the
    // recommended choice in the middle of the list: the first option is still the first option.
    const question = { id: 'six', header: 'Two groups', question: 'Pick one:', options: [
      { label: 'A one' },
      { label: 'A two' },
      { label: 'A three' },
      { label: 'B one (Recommended)' },
      { label: 'B two' },
      { label: 'B three' },
    ] };
    const onSubmit = vi.fn();
    render(<QuestionComposer questions={[question]} onSubmit={onSubmit} onCancel={() => {}} />);
    const radios = screen.getAllByRole('radio');
    expect(radios.map((radio) => radio.textContent)).toEqual([
      'A one', 'A two', 'A three', 'B one (Recommended)', 'B two', 'B three',
    ]);
    fireEvent.click(radios[0]);
    expect(radios[0].getAttribute('aria-checked')).toBe('true');
    expect(radios[3].getAttribute('aria-checked')).toBe('false');
    fireEvent.click(screen.getByRole('button', { name: 'Submit Answers' }));
    expect(onSubmit).toHaveBeenCalledWith([{ id: 'six', selected: ['A one'] }]);
  });

  it('pages through a batch and keeps the drafts', () => {
    const onSubmit = vi.fn();
    render(<QuestionComposer questions={[CHOICE, OPEN]} onSubmit={onSubmit} onCancel={() => {}} />);
    expect(screen.getByText('Question 1 of 2')).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Submit Answers' }).disabled).toBe(true);

    fireEvent.click(screen.getByRole('radio', { name: /Production/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Next' }));
    expect(screen.getByText('Question 2 of 2')).toBeTruthy();
    fireEvent.change(screen.getByLabelText('Your answer'), { target: { value: 'api.example.com' } });
    expect(screen.getByRole('button', { name: 'Submit Answers' }).disabled).toBe(false);

    // Going back keeps what was chosen on page 1.
    fireEvent.click(screen.getByRole('button', { name: 'Previous' }));
    expect(screen.getByRole('radio', { name: /Production/ }).getAttribute('aria-checked')).toBe('true');

    fireEvent.click(screen.getByRole('button', { name: 'Submit Answers' }));
    expect(onSubmit).toHaveBeenCalledWith([
      { id: 'deploy_env', selected: ['Production'] },
      { id: 'domain-name', selected: [], custom: 'api.example.com' },
    ]);
  });

  it('a plan review renders the detail and its three decisions', () => {
    const onSubmit = vi.fn();
    const onCancel = vi.fn();
    render(<QuestionComposer questions={[PLAN]} onSubmit={onSubmit} onCancel={onCancel} />);
    expect(screen.getByText('do the thing')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Approve' }));
    expect(onSubmit).toHaveBeenCalledWith([{ id: 'plan-approval', selected: ['Approve Plan (Recommended)'] }]);
  });

  it('a plan review can refuse with the alternative option or start chatting', () => {
    const onSubmit = vi.fn();
    const onCancel = vi.fn();
    render(<QuestionComposer questions={[PLAN]} onSubmit={onSubmit} onCancel={onCancel} />);
    fireEvent.click(screen.getByRole('button', { name: 'Refuse' }));
    expect(onSubmit).toHaveBeenCalledWith([{ id: 'plan-approval', selected: ['Revise Plan'] }]);

    fireEvent.click(screen.getByRole('button', { name: 'Chat about it' }));
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it('cancelling a normal question hands the turn back to free-form chat', () => {
    const onCancel = vi.fn();
    render(<QuestionComposer questions={[CHOICE]} onSubmit={() => {}} onCancel={onCancel} />);
    fireEvent.click(screen.getByRole('button', { name: 'Chat about it' }));
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it('the card carries Stop generation, because the open question parks the loop', () => {
    // The normal Stop button lives in the message form, which the card replaces — so
    // without this the turn (and any goal round behind it) could not be aborted.
    const onAbort = vi.fn();
    render(<QuestionComposer questions={[PLAN]} onSubmit={() => {}} onCancel={() => {}} onAbort={onAbort} />);
    fireEvent.click(screen.getByRole('button', { name: 'Stop generation' }));
    expect(onAbort).toHaveBeenCalledTimes(1);
  });
});

describe('Chat — aborting from a pending question', () => {
  afterEach(() => cleanup());

  it('wires the card\'s Stop generation to the panel abort', () => {
    const onAbort = vi.fn();
    render(
      <Chat
        items={[]}
        sending
        onSubmit={() => {}}
        onAbort={onAbort}
        pendingQuestion={pending([CHOICE])}
        onAnswerQuestion={() => {}}
        onCancelQuestion={() => {}}
        questionsEnabled
        onToggleQuestions={() => {}}
      />,
    );
    // The message form (and its Stop) is gone; the card's button is the way out.
    expect(screen.queryByLabelText('Stop response')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Stop generation' }));
    expect(onAbort).toHaveBeenCalledTimes(1);
  });
});
