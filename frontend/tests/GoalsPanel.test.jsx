import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent, cleanup, within, waitFor, act } from '@testing-library/react';
import GoalPanel from '../src/GoalPanel.jsx';
import ConversationPanel from '../src/ConversationPanel.jsx';
import { HarnessClient } from '../src/client.js';

/**
 * Goal REST surface + goal panel.
 *
 * - The goal REST methods (`loadGoals` / `createGoal` / `transitionGoal` /
 *   `deleteGoal`) are asserted against a real `HarnessClient` with a `fetchImpl`
 *   mock, so the exact request shapes (URL, method, body) and the in-memory
 *   goal reconciliation are covered.
 * - The live `GoalChange` reconciliation lives in `_onMessage` (metadata: it
 *   updates the goal list, never a conversation row), so it is tested by feeding
 *   the handler real `event` envelopes.
 * - The `GoalPanel` is present-only (state lives in the client); interactions are
 *   driven through a lightweight fake client.
 */

const noopWebSocket = () => ({
  onopen: null, onclose: null, onerror: null, onmessage: null,
  send() {}, close() {}, addEventListener() {}, removeEventListener() {},
});

function seededSession(id = 's1') {
  return { id, workspaceId: 'wp1', name: 's', visibility: 'listing', created: '', rows: [], goals: [] };
}

// A goal shaped like a backend `GoalView` / `GoalSnapshot`.
function goal(partial = {}) {
  return {
    goal_id: 'g1',
    revision: 1,
    objective: 'Ship it',
    phase: 'active',
    // The server always says who created a goal; the default here is the operator's own.
    origin: 'user',
    blocker: null,
    max_goal_rounds: 5,
    rounds_started: 0,
    updated: 1,
    created: 1,
    activated: false,
    ...partial,
  };
}

// --- HarnessClient goal REST methods ----------------------------------------

describe('HarnessClient goal REST methods', () => {
  it('loadGoals fetches /api/goals and stores them on the session', async () => {
    const goals = [goal({ goal_id: 'g1', objective: 'Ship it' })];
    const client = new HarnessClient({
      fetchImpl: async (url) => ({ ok: true, json: async () => goals }),
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    const list = await client.loadGoals('s1');
    expect(list).toEqual(goals);
    expect(client.getSession('s1').goals.map((g) => g.goal_id)).toEqual(['g1']);
  });

  it('createGoal posts the right body and upserts the returned snapshot', async () => {
    const calls = [];
    const returned = goal({ objective: 'New goal', max_goal_rounds: 3 });
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => returned };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    const res = await client.createGoal('s1', 'New goal', 3);
    expect(res.goal_id).toBe('g1');
    expect(res.objective).toBe('New goal');
    const call = calls[0];
    expect(call.url.endsWith('/api/goals')).toBe(true);
    expect(call.opts.method).toBe('POST');
    expect(JSON.parse(call.opts.body)).toEqual({ session_id: 's1', objective: 'New goal', max_goal_rounds: 3 });
    expect(client.getSession('s1').goals.map((g) => g.objective)).toContain('New goal');
  });

  it('transitionGoal posts the action and upserts the new phase + revision', async () => {
    const calls = [];
    const returned = goal({ revision: 2, phase: 'paused' });
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => returned };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    const res = await client.transitionGoal('s1', 'g1', 'pause');
    expect(res.phase).toBe('paused');
    const call = calls[0];
    expect(call.url).toContain('/api/goals/g1/transition');
    expect(call.opts.method).toBe('POST');
    expect(JSON.parse(call.opts.body)).toEqual({ session_id: 's1', action: 'pause' });
    const stored = client.getSession('s1').goals.find((g) => g.goal_id === 'g1');
    expect(stored.phase).toBe('paused');
    expect(stored.revision).toBe(2);
  });

  it('updates a goal in place when a transition bumps its revision (no duplicate)', async () => {
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => goal({ goal_id: 'g1', revision: 2, phase: 'paused' }) }),
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    client._upsertGoal('s1', goal({ goal_id: 'g1', revision: 1, phase: 'active' }));
    expect(client.getSession('s1').goals).toHaveLength(1);

    await client.transitionGoal('s1', 'g1', 'pause');

    const goals = client.getSession('s1').goals;
    // Regression: matching on goal_id *and* revision appended a second entry.
    expect(goals).toHaveLength(1);
    expect(goals[0].phase).toBe('paused');
    expect(goals[0].revision).toBe(2);
  });

  it('ignores a stale revision so a late event cannot undo a newer state', () => {
    const client = new HarnessClient({ fetchImpl: async () => ({ ok: true, json: async () => ({}) }), WebSocketImpl: noopWebSocket });
    client._putSession(seededSession('s1'));
    client._upsertGoal('s1', goal({ goal_id: 'g1', revision: 3, phase: 'paused' }));
    // A late revision-2 event must not clobber the revision-3 state.
    client._upsertGoal('s1', goal({ goal_id: 'g1', revision: 2, phase: 'active' }));
    const goals = client.getSession('s1').goals;
    expect(goals).toHaveLength(1);
    expect(goals[0].revision).toBe(3);
    expect(goals[0].phase).toBe('paused');
  });

  it('deleteGoal sends DELETE and reconciles the returned goal list', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => ({ status: 'deleted', goal_id: 'g1', goals: [] }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    await client.deleteGoal('s1', 'g1');
    const call = calls[0];
    expect(call.url.endsWith('/api/goals/g1')).toBe(true);
    expect(call.opts.method).toBe('DELETE');
    expect(JSON.parse(call.opts.body)).toEqual({ session_id: 's1' });
    expect(client.getSession('s1').goals).toEqual([]);
  });

  it('bulkGoals posts the action and reconciles the returned list', async () => {
    const calls = [];
    const remaining = [goal({ goal_id: 'g2', objective: 'kept', phase: 'paused' })];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => ({ status: 'ok', action: 'clear', changed: 1, goals: remaining }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    client._upsertGoal('s1', goal({ goal_id: 'g1', phase: 'active' }));
    const res = await client.bulkGoals('s1', 'clear');
    expect(res.action).toBe('clear');
    const call = calls[0];
    expect(call.url.endsWith('/api/goals/bulk')).toBe(true);
    expect(call.opts.method).toBe('POST');
    expect(JSON.parse(call.opts.body)).toEqual({ session_id: 's1', action: 'clear' });
    expect(client.getSession('s1').goals.map((g) => g.goal_id)).toEqual(['g2']);
  });

  it('bulkGoals falls back to a load when the response carries no goal list', async () => {
    const urls = [];
    const client = new HarnessClient({
      fetchImpl: async (url) => {
        urls.push(url);
        if (url.includes('/api/goals/bulk')) return { ok: true, json: async () => ({ status: 'ok', action: 'resume' }) };
        return { ok: true, json: async () => [goal({ goal_id: 'g9' })] };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    await client.bulkGoals('s1', 'resume');
    expect(urls.some((u) => u.includes('/api/goals?'))).toBe(true);
    expect(client.getSession('s1').goals.map((g) => g.goal_id)).toEqual(['g9']);
  });

  it('carries the composer\'s route on the goal requests that can start work', async () => {
    // **The empty-session bug.** The harness keeps no default model, and a session nothing has been
    // sent to has no route on the server at all: the pick lives in the browser until a request
    // carries it. A resume (and the create it may follow) must therefore carry it exactly as a send
    // does, or the goal goes Active with nothing to drive it.
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, body: JSON.parse(opts.body) });
        if (url.includes('/bulk')) return { ok: true, json: async () => ({ status: 'ok', action: 'resume', goals: [] }) };
        return { ok: true, json: async () => goal({ phase: 'active' }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    const route = { provider: 'fake', model: 'fake-model' };

    await client.createGoal('s1', 'tidy', 3, route);
    await client.transitionGoal('s1', 'g1', 'resume', { route });
    await client.bulkGoals('s1', 'resume', route);

    expect(calls.map((c) => c.body)).toEqual([
      { session_id: 's1', objective: 'tidy', max_goal_rounds: 3, provider: 'fake', model: 'fake-model' },
      { session_id: 's1', action: 'resume', provider: 'fake', model: 'fake-model' },
      { session_id: 's1', action: 'resume', provider: 'fake', model: 'fake-model' },
    ]);
  });

  it('leaves half a route off, and returns a refusal instead of swallowing it', async () => {
    // Half a route is no route: the server refuses with a sentence, and the client must hand that
    // sentence to the panel rather than turn a `409` into "nothing happened".
    const calls = [];
    const refusal = { status: 'error', code: 'no_model_route', detail: 'pick one in the composer' };
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, body: JSON.parse(opts.body) });
        return { ok: false, status: 409, json: async () => refusal };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));

    const result = await client.transitionGoal('s1', 'g1', 'resume', { route: { provider: 'fake', model: '' } });
    expect(result).toEqual(refusal);
    expect(calls[0].body).toEqual({ session_id: 's1', action: 'resume' });

    const bulk = await client.bulkGoals('s1', 'resume', { provider: 'fake' });
    expect(bulk).toEqual(refusal);
    expect(calls[1].body).toEqual({ session_id: 's1', action: 'resume' });
    // A refused bulk is not "a response without a goal list": it must not trigger a re-load.
    expect(calls.filter((c) => c.url.includes('/api/goals?'))).toHaveLength(0);
  });

  it('removes a goal when a transition completes it', async () => {
    // Completing is a *finish*: the goal disappears from the list rather than being
    // stored as a Complete entry (completed goals are transient guidance).
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => goal({ revision: 2, phase: 'complete' }) }),
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    client._upsertGoal('s1', goal({ goal_id: 'g1', revision: 1, phase: 'active' }));
    await client.transitionGoal('s1', 'g1', 'complete');
    expect(client.getSession('s1').goals).toEqual([]);
  });

  it('removes a goal when a live GoalChange reports it complete', () => {
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => ({}) }),
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    client._upsertGoal('s1', goal({ goal_id: 'g1', revision: 1, phase: 'active' }));
    client._upsertGoal('s1', goal({ goal_id: 'g2', revision: 1, phase: 'active' }));
    client._onMessage(
      client.getSession('s1'),
      JSON.stringify({ type: 'event', event: { type: 'GoalChange', change: goal({ goal_id: 'g1', revision: 2, phase: 'complete' }) } }),
    );
    expect(client.getSession('s1').goals.map((g) => g.goal_id)).toEqual(['g2']);
  });

  it('reconciles a live GoalChange into the session goal list (no row)', async () => {
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => ({}) }),
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    client._onMessage(
      client.getSession('s1'),
      JSON.stringify({ type: 'event', event: { type: 'GoalChange', change: goal({ revision: 2, phase: 'paused' }) } }),
    );
    const stored = client.getSession('s1').goals.find((g) => g.goal_id === 'g1');
    expect(stored.phase).toBe('paused');
    expect(stored.revision).toBe(2);
    expect(client.getSession('s1').rows).toEqual([]);
  });

  it('folds a live AttributedGoalMessage into the injected user turn', async () => {
    // Regression: the event used to be skipped on the assumption that the row was
    // already in the snapshot. That holds for a *reconnecting* page, but a client
    // that is connected while the goal runs never receives a new snapshot — so the
    // injected goal turn (and the tool call that follows it) only appeared after a
    // reload. Live events are folded; the snapshot seeds history.
    const session = seededSession('s1');
    session.rows = [];
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => ({}) }),
      WebSocketImpl: noopWebSocket,
    });
    client._sessions.set('s1', session);
    client._onMessage(
      session,
      JSON.stringify({ type: 'event', event: { type: 'AttributedGoalMessage', msg: { goal_id: 'g1', text: 'continuation' } } }),
    );
    const rows = client.getSession('s1').rows;
    expect(rows.map((r) => r.type)).toEqual(['user']);
    expect(rows[0].text).toBe('continuation');
    expect(rows[0].goal_id).toBe('g1');
  });
});

// --- the live path, through the real client and the real panel chain ---------

describe('an agent-created goal arriving live', () => {
  afterEach(() => cleanup());

  it('reaches the active-goal bar without a reload', async () => {
    // The server creates goals on its own (the model's `create_goal`, a goal round): the browser
    // only has the REST list it fetched when the session was selected, so the live `GoalChange` is
    // the only way the strip can learn about it.
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => [] }),
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    render(<ConversationPanel client={client} sessionId="s1" />);

    await act(async () => {
      client._onMessage(
        client.getSession('s1'),
        JSON.stringify({
          type: 'event',
          event: { type: 'GoalChange', change: goal({ goal_id: 'g9', objective: 'Created on the server', phase: 'active', origin: 'agent' }) },
        }),
      );
    });

    expect(client.getSession('s1').goals.map((g) => g.goal_id)).toEqual(['g9']);
    expect(screen.getByLabelText('Active goal')).toHaveTextContent('Created on the server');
    // …and the bar says the goal is the **agent's**, which is the fact that decides what happens when
    // the operator activates one of their own: the agent's goals yield. Without it the two kinds of
    // goal are identical on screen, which is what made a goal disappearing impossible to place
    // (reported as "the new one gets paused, the existing one that was active gets removed", with no
    // way to see that the removed one was the agent's).
    expect(screen.getByLabelText('Active goal')).toHaveTextContent('agent');
  });

  it("marks the agent goals in the manager and leaves the user ones unmarked", async () => {
    const client = new HarnessClient({
      fetchImpl: async (url) => ({
        ok: true,
        json: async () => (url.includes('/api/goals')
          ? [
              goal({ goal_id: 'mine', objective: 'mine to run', phase: 'paused' }),
              goal({ goal_id: 'theirs', objective: "the agent's own", phase: 'active', origin: 'agent' }),
            ]
          : []),
      }),
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    render(<ConversationPanel client={client} sessionId="s1" />);

    await act(async () => {
      await client.loadGoals('s1');
    });
    fireEvent.click(screen.getByLabelText('Manage goals'));

    const rows = [...document.querySelectorAll('.goals__item')];
    expect(rows).toHaveLength(2);
    const marked = rows.filter((row) => row.querySelector('.goals__origin'));
    expect(marked).toHaveLength(1);
    expect(marked[0].textContent).toContain("the agent's own");
    // The client keeps who created each goal, which is what the mark is drawn from.
    expect(client.getSession('s1').goals.map((g) => [g.goal_id, g.origin])).toEqual([
      ['mine', 'user'],
      ['theirs', 'agent'],
    ]);
  });

  it('sends the route the composer is showing with the goal the panel resumes', async () => {
    // **The empty-session report, through the real component chain.** The goals panel reads the route
    // from the conversation panel's own state — the (`provider`, `model`) the Model menu is showing —
    // and a session nothing has been sent to has no route on the server: without this wiring the
    // resume activates a goal nothing can drive.
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        if (url.includes('/api/goals')) {
          return { ok: true, json: async () => goal({ goal_id: 'g7', objective: 'tidy the workspace', phase: 'paused' }) };
        }
        return { ok: true, json: async () => [] };
      },
      WebSocketImpl: noopWebSocket,
    });
    // The deployment's provider tree, as `loadProviders` would have stored it.
    client._providers = [{ id: 'fake', name: 'Fake', models: [{ id: 'fake-model', context_length: 8192 }] }];
    client._putSession(seededSession('s1'));
    render(<ConversationPanel client={client} sessionId="s1" />);

    // The operator picks the model in the composer's Model menu.
    fireEvent.change(screen.getByLabelText('Model'), { target: { value: `fake\u0000fake-model` } });
    // Then adds a goal from the panel (which starts Paused) and resumes it from the bar.
    fireEvent.click(screen.getByLabelText('Manage goals'));
    fireEvent.change(screen.getByLabelText('New goal objective'), { target: { value: 'tidy the workspace' } });
    fireEvent.click(screen.getByRole('button', { name: 'Add goal' }));
    fireEvent.keyDown(window, { key: 'Escape' });

    await waitFor(() => expect(screen.getByLabelText('Resume goal')).toBeInTheDocument());
    fireEvent.click(screen.getByLabelText('Resume goal'));

    await waitFor(() => expect(calls.some((c) => c.url.includes('/api/goals/g7/transition'))).toBe(true));
    // Both actions that can start work carry the route the composer is showing.
    const create = calls.find((c) => c.url.endsWith('/api/goals'));
    expect(JSON.parse(create.opts.body)).toEqual({
      session_id: 's1', objective: 'tidy the workspace', provider: 'fake', model: 'fake-model',
    });
    const resume = calls.find((c) => c.url.includes('/api/goals/g7/transition'));
    expect(JSON.parse(resume.opts.body)).toEqual({
      session_id: 's1', action: 'resume', provider: 'fake', model: 'fake-model',
    });
  });

  it('offers Stop for a resumed goal, so an autonomous round can be interrupted', async () => {
    // Regression: the server opens a goal's turn with `TurnStart` and then the attributed goal
    // message — there is no `UserMessage` for this socket to catch. The composer used to read that
    // as idle and offer a disabled Send, so an operator watching a resumed goal had no way to stop
    // it (the REST stop itself pauses the session's active goals; the control was simply absent).
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => [] };
      },
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    render(<ConversationPanel client={client} sessionId="s1" />);

    // The operator resumes the goal while the session is open: the turn begins live.
    await act(async () => {
      client._onMessage(client.getSession('s1'), JSON.stringify({
        type: 'event', event: { type: 'TurnStart', turn: 0 },
      }));
      client._onMessage(client.getSession('s1'), JSON.stringify({
        type: 'event',
        event: { type: 'AttributedGoalMessage', msg: { goal_id: 'g1', revision: 1, round: 1, text: 'Continue the goal', turn: 0, step: 0 } },
      }));
    });

    expect(client.getSession('s1').sending).toBe(true);
    // Stop — not a disabled Send — is what the operator can press, and it reaches the server.
    fireEvent.click(screen.getByLabelText('Stop response'));
    await waitFor(() => expect(calls.some((call) => call.url.includes('/api/stop'))).toBe(true));
  });

  it('adopts the goals a snapshot carries, so a socket that fell behind catches up', async () => {
    // A tool-heavy turn emits thousands of deltas; the live channel keeps only the newest ones, so
    // a goal announced while this socket was behind can be missed entirely. The re-sync frame the
    // server sends (the same `init` envelope as the handshake) is what brings it back — no reload.
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: true, json: async () => [] }),
      WebSocketImpl: noopWebSocket,
    });
    client._putSession(seededSession('s1'));
    render(<ConversationPanel client={client} sessionId="s1" />);
    expect(screen.getByLabelText('Active goal')).toHaveTextContent('No active goal');

    await act(async () => {
      client._onMessage(
        client.getSession('s1'),
        JSON.stringify({
          type: 'init',
          session: {
            id: 's1',
            rows: [],
            sending: false,
            goals: [goal({ goal_id: 'g9', objective: 'Created while behind', phase: 'active', origin: 'agent' })],
          },
        }),
      );
    });

    expect(client.getSession('s1').goals.map((g) => g.goal_id)).toEqual(['g9']);
    expect(screen.getByLabelText('Active goal')).toHaveTextContent('Created while behind');
  });
});

// --- GoalPanel (active-goal bar + management modal) -------------------------

describe('GoalPanel', () => {
  // The route the composer is showing: the operator has picked a model, which is the state every
  // goal action assumes (the harness keeps no default model, and a resume with no route is refused).
  const PICKED = { provider: 'fake', model: 'fake-model' };

  function makeClient(goals) {
    return {
      getSession: () => ({ goals }),
      createGoal: vi.fn(async () => goal({ objective: 'Added', phase: 'active' })),
      transitionGoal: vi.fn(async (_sid, gid, action) => goal({ revision: 2, phase: action === 'pause' ? 'paused' : 'active' })),
      deleteGoal: vi.fn(async () => ({ status: 'deleted', goal_id: 'g1', goals: [] })),
      bulkGoals: vi.fn(async (_sid, action) => ({ status: 'ok', action, changed: goals.length, goals: [] })),
    };
  }

  // Render the panel and open its goals modal (the management UI lives there).
  function openPanel(goals, route = PICKED) {
    const client = makeClient(goals);
    render(<GoalPanel client={client} sessionId="s1" route={route} />);
    fireEvent.click(screen.getByLabelText('Manage goals'));
    return client;
  }

  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
  });

  it('shows the active goal in the bar, without opening the modal', () => {
    render(<GoalPanel client={makeClient([goal({ objective: 'Ship the release', phase: 'active' })])} sessionId="s1" />);
    expect(screen.getByLabelText('Active goal')).toHaveTextContent('Ship the release');
    expect(screen.getByLabelText('Manage goals')).toHaveTextContent('Goals (1)');
    // The management UI is a modal, not a standing panel: closed until asked for.
    expect(screen.queryByRole('dialog')).toBeNull();
  });

  it('shows a non-active goal in the bar so it stays reachable', () => {
    // A goal the user adds starts Paused: the bar must still name it (with its phase)
    // rather than claiming there is nothing, so it is one click from being resumed.
    render(<GoalPanel client={makeClient([goal({ objective: 'Review me', phase: 'paused' })])} sessionId="s1" />);
    const bar = screen.getByLabelText('Active goal');
    expect(bar).toHaveTextContent('Paused');
    expect(bar).toHaveTextContent('Review me');
  });

  it('starts a paused goal straight from the bar (no modal, no refresh)', async () => {
    // Adding a goal leaves it Paused, so nothing runs until it is resumed: the bar
    // offers that resume directly instead of hiding it behind the modal.
    const client = makeClient([goal({ goal_id: 'g7', objective: 'Start me', phase: 'paused' })]);
    render(<GoalPanel client={client} sessionId="s1" route={PICKED} />);
    fireEvent.click(screen.getByLabelText('Resume goal'));
    // **The route goes with it.** A session nothing has been sent to has no model on the server,
    // so a resume that did not carry the composer's pick activated a goal nothing could drive.
    await waitFor(() => expect(client.transitionGoal).toHaveBeenCalledWith('s1', 'g7', 'resume', { route: PICKED }));
  });

  it('shows the server\'s own refusal when a goal cannot be resumed', async () => {
    // The one refusal a resume can get outright: no provider and model to run on. The goal stays
    // Paused, and the sentence the server sent is what tells the operator what to pick — a bar that
    // silently did nothing is the bug this covers.
    const client = makeClient([goal({ goal_id: 'g7', objective: 'Start me', phase: 'paused' })]);
    const refusal = {
      status: 'error',
      code: 'no_model_route',
      detail: "this session has no provider and model to run a turn on: pick one in the composer's Model menu, then resume the goal",
    };
    client.transitionGoal = vi.fn(async () => refusal);
    render(<GoalPanel client={client} sessionId="s1" route={{ provider: '', model: '' }} />);
    fireEvent.click(screen.getByLabelText('Resume goal'));
    expect(await screen.findByRole('status')).toHaveTextContent('pick one in the composer');
  });

  it('explains what is missing before a route-less resume is attempted', () => {
    // No model picked: the button still works (the server is the one that decides), but it says what
    // it is missing first, so the click is informed rather than silent.
    const client = makeClient([goal({ objective: 'Start me', phase: 'paused' })]);
    render(<GoalPanel client={client} sessionId="s1" route={{ provider: '', model: '' }} />);
    expect(screen.getByLabelText('Resume goal').title).toContain('Pick a provider and a model');
    expect(client.transitionGoal).not.toHaveBeenCalled();
  });

  it('offers no resume action once the goal is running', () => {
    render(<GoalPanel client={makeClient([goal({ objective: 'Running', phase: 'active' })])} sessionId="s1" />);
    expect(screen.queryByLabelText('Resume goal')).toBeNull();
  });

  it('says there is no goal at all when the session has none', () => {
    render(<GoalPanel client={makeClient([])} sessionId="s1" />);
    expect(screen.getByLabelText('Active goal')).toHaveTextContent('No active goal');
  });

  it('opens the modal from the manage button and lists every goal', () => {
    openPanel([
      goal({ goal_id: 'g1', objective: 'Ship the release', phase: 'active' }),
      goal({ goal_id: 'g2', objective: 'Fix the flaky test', phase: 'paused' }),
    ]);
    const dialog = screen.getByRole('dialog');
    expect(within(dialog).getByText('Ship the release')).toBeInTheDocument();
    expect(within(dialog).getByText('Fix the flaky test')).toBeInTheDocument();
    expect(within(dialog).getByText('Active')).toBeInTheDocument();
    expect(within(dialog).getByText('Paused')).toBeInTheDocument();
  });

  it('closes the modal on the close button and on Escape', () => {
    openPanel([goal()]);
    expect(screen.getByRole('dialog')).toBeInTheDocument();
    fireEvent.click(screen.getByLabelText('Close goals'));
    expect(screen.queryByRole('dialog')).toBeNull();

    fireEvent.click(screen.getByLabelText('Manage goals'));
    expect(screen.getByRole('dialog')).toBeInTheDocument();
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.queryByRole('dialog')).toBeNull();
  });

  it('renders an empty state when there are no goals', () => {
    openPanel([]);
    const dialog = screen.getByRole('dialog');
    expect(within(dialog).getByText('No goals set for this session.')).toBeInTheDocument();
    expect(within(dialog).getByText('Add goal')).toBeInTheDocument();
  });

  it('disables Add while the objective is empty', () => {
    openPanel([]);
    expect(screen.getByText('Add goal')).toBeDisabled();
  });

  it('creates a goal from the input, forwarding the session id, objective and route', async () => {
    const client = openPanel([]);
    fireEvent.change(screen.getByLabelText('New goal objective'), { target: { value: '   Write the docs   ' } });
    fireEvent.click(screen.getByText('Add goal'));
    await waitFor(() => expect(client.createGoal).toHaveBeenCalledWith('s1', 'Write the docs', undefined, PICKED));
  });

  it('edits a goal\'s objective from the modal, sending the revision it read', async () => {
    // A user-added goal starts Paused, so the edit has to work there — that is the goal the
    // operator most often wants to reword, and resuming it first would start the agent on the text
    // they are about to replace.
    const client = openPanel([goal({ goal_id: 'g1', objective: 'first wording', phase: 'paused', revision: 4 })]);
    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));

    const editor = screen.getByRole('dialog', { name: 'Edit goal' });
    const textarea = within(editor).getByLabelText('Objective');
    expect(textarea.value).toBe('first wording');
    fireEvent.change(textarea, { target: { value: '  second wording  ' } });
    fireEvent.click(within(editor).getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(client.transitionGoal).toHaveBeenCalledWith(
      's1', 'g1', 'edit', { objective: 'second wording', revision: 4, route: PICKED },
    ));
    // Saved: the editor closes (the goals modal stays where it was).
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Edit goal' })).toBeNull());
    expect(screen.getByRole('dialog', { name: 'Goals' })).toBeInTheDocument();
  });

  it('cancels the goal editor without sending anything (button and Escape)', async () => {
    const client = openPanel([goal({ goal_id: 'g1', objective: 'keep me', phase: 'active' })]);
    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    fireEvent.click(within(screen.getByRole('dialog', { name: 'Edit goal' })).getByRole('button', { name: 'Cancel' }));
    expect(screen.queryByRole('dialog', { name: 'Edit goal' })).toBeNull();
    expect(client.transitionGoal).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    fireEvent.keyDown(window, { key: 'Escape' });
    // Escape belongs to the editor: the goals modal behind it stays open.
    expect(screen.queryByRole('dialog', { name: 'Edit goal' })).toBeNull();
    expect(screen.getByRole('dialog', { name: 'Goals' })).toBeInTheDocument();
    expect(client.transitionGoal).not.toHaveBeenCalled();
  });

  it('cannot save an empty objective, and shows the server\'s refusal in the editor', async () => {
    const client = openPanel([goal({ goal_id: 'g1', objective: 'a goal', phase: 'paused' })]);
    client.transitionGoal = vi.fn(async () => ({ code: 'conflict', error: 'the goal changed since you opened it' }));
    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    const editor = screen.getByRole('dialog', { name: 'Edit goal' });

    const save = within(editor).getByRole('button', { name: 'Save' });
    fireEvent.change(within(editor).getByLabelText('Objective'), { target: { value: '   ' } });
    expect(save).toBeDisabled();

    fireEvent.change(within(editor).getByLabelText('Objective'), { target: { value: 'a better goal' } });
    fireEvent.click(save);
    // The refusal is named in the dialog, which stays open with the wording still in it.
    expect(await within(editor).findByRole('alert')).toHaveTextContent('the goal changed since you opened it');
    expect(within(editor).getByLabelText('Objective').value).toBe('a better goal');
  });

  it('offers Edit for every goal the modal lists, whatever its phase', () => {
    openPanel([
      goal({ goal_id: 'g1', objective: 'running', phase: 'active' }),
      goal({ goal_id: 'g2', objective: 'waiting', phase: 'paused' }),
      goal({ goal_id: 'g3', objective: 'stuck', phase: 'blocked' }),
    ]);
    expect(screen.getAllByRole('button', { name: 'Edit' })).toHaveLength(3);
  });

  it('pauses an active goal and deletes it', async () => {
    const client = openPanel([goal()]);
    fireEvent.click(screen.getByText('Pause'));
    expect(client.transitionGoal).toHaveBeenCalledWith('s1', 'g1', 'pause', { route: PICKED });
    fireEvent.click(screen.getByText('Delete'));
    expect(client.deleteGoal).toHaveBeenCalledWith('s1', 'g1');
  });

  it('resumes every goal only after a confirmation, carrying the route', async () => {
    const client = openPanel([
      goal({ goal_id: 'g1', phase: 'paused' }),
      goal({ goal_id: 'g2', objective: 'Blocked one', phase: 'blocked', blocker: ['x', 'y'] }),
    ]);
    fireEvent.click(screen.getByLabelText('Resume all goals'));

    // The app's own modal asks (never the browser's `confirm()`).
    const dialog = await screen.findByRole('dialog', { name: 'Resume all goals' });
    expect(dialog.textContent).toContain('Resume all 2 goals');
    expect(client.bulkGoals).not.toHaveBeenCalled();

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Resume all' }));
    });
    // "Resume all" is the same promise as one resume, so the route travels with it too.
    await waitFor(() => expect(client.bulkGoals).toHaveBeenCalledWith('s1', 'resume', PICKED));
    expect(screen.queryByRole('dialog', { name: 'Resume all goals' })).toBeNull();
  });

  it('pauses every goal only after a confirmation', async () => {
    const client = openPanel([goal({ phase: 'active' })]);
    fireEvent.click(screen.getByLabelText('Pause all goals'));
    const dialog = await screen.findByRole('dialog', { name: 'Pause all goals' });
    expect(dialog.textContent).toContain('Pause all 1 goal');
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Pause all' }));
    });
    await waitFor(() => expect(client.bulkGoals).toHaveBeenCalledWith('s1', 'pause', PICKED));
  });

  it('does nothing when a bulk confirmation is declined', async () => {
    const client = openPanel([goal({ phase: 'active' })]);
    fireEvent.click(screen.getByLabelText('Remove all goals'));
    const dialog = await screen.findByRole('dialog', { name: 'Remove all goals' });
    expect(dialog.textContent).toContain('Remove all 1 goal');

    // Cancelling (or Escape) runs nothing.
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    });
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Remove all goals' })).toBeNull());
    expect(client.bulkGoals).not.toHaveBeenCalled();

    // …and Escape cancels too.
    fireEvent.click(screen.getByLabelText('Remove all goals'));
    await screen.findByRole('dialog', { name: 'Remove all goals' });
    await act(async () => {
      fireEvent.keyDown(window, { key: 'Escape' });
    });
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Remove all goals' })).toBeNull());
    expect(client.bulkGoals).not.toHaveBeenCalled();
  });

  it('scopes the bulk buttons to the goals they can change', () => {
    openPanel([goal({ phase: 'active' })]);
    expect(screen.getByLabelText('Resume all goals')).toBeDisabled();
    expect(screen.getByLabelText('Pause all goals')).toBeEnabled();
    expect(screen.getByLabelText('Remove all goals')).toBeEnabled();
  });

  it('hides the bulk row when the session has no goals', () => {
    openPanel([]);
    expect(screen.queryByLabelText('Resume all goals')).toBeNull();
    expect(screen.queryByLabelText('Pause all goals')).toBeNull();
    expect(screen.queryByLabelText('Remove all goals')).toBeNull();
  });

  it('shows the blocker message only for a blocked goal', () => {
    openPanel([goal({ phase: 'blocked', blocker: ['needs-decision', 'Which database?'], max_goal_rounds: 0 })]);
    expect(screen.getByText('Which database?')).toBeInTheDocument();
    // A blocked goal offers no resume/pause — only Delete.
    expect(screen.queryByText('Pause')).toBeNull();
  });

  it('shows the round budget only when a goal has a cap', () => {
    openPanel([
      goal({ max_goal_rounds: 5, rounds_started: 2 }),
      goal({ goal_id: 'g2', objective: 'Uncapped', max_goal_rounds: 0, rounds_started: 9 }),
    ]);
    expect(screen.getByText(/Round budget: 2 \/ 5/)).toBeInTheDocument();
    expect(screen.queryByText(/Round budget: 9/)).toBeNull();
  });
});
