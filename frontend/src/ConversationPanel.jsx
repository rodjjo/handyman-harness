// The conversation panel (middle column).
//
// It owns the *active* session: it connects to that session's WebSocket through
// the pub/sub client, renders the conversation, and drives sending/stopping.
// The Chat component is presentation-only and lives here; this panel is where
// the session-scoped state (rows, status, sending, model) is consumed.
//
// There is **one view**: the conversation. The tokens the model spends with nothing to read yet
// (the arguments of a call being written, the checkpoint a compaction pass is writing) are drawn
// inline at the bottom of it — see `ComposingPanel` — so there is no view to switch to and nothing
// to miss while the operator reads the transcript.
//
// The session's **desktop** is watched from the header, beside the connection state: a small button
// that starts this session's screen (or opens the viewer for the one that is up) and the modal it
// opens (`DesktopModal`). It used to be a pane of its own in the right-hand notebook, which cost a
// tab and a paragraph of explanation for one button; the session it belongs to is the one on
// screen here.
//
// In a **full-access** workspace that button is replaced by a non-interactive label, exactly
// `Danger - full access mode` (`specs/full-access-specs.md` §5.2): the workspace's commands are on the
// operator's own desktop, there is no session screen to watch, and the operator must not be offered a
// control for a screen that does not exist. The label is not a button in disguise — no handler, no
// modal, no status read for that session.

import { useEffect, useMemo, useState } from 'react';
import Chat from './Chat.jsx';
import DesktopModal from './DesktopModal.jsx';
import GoalPanel from './GoalPanel.jsx';
import TodoPanel from './TodoPanel.jsx';
import JobsPanel from './JobsPanel.jsx';
import ModelSelect from './ModelSelect.jsx';
import { conversationMessageCount } from './rows.js';
import { useSession } from './hooks.js';
import { DANGER_FULL_ACCESS_LABEL, FULL_ACCESS_HINT, fullAccessEnabled } from './fullAccess.js';

const STATUS_TEXT = {
  idle: 'Not connected',
  connecting: 'Connecting…',
  online: 'Connected',
  disconnected: 'Reconnecting…',
  error: 'Connection error',
};

// A shared formatter: thousands separators for token/row counts.
function formatN(n) {
  if (n == null || Number.isNaN(n)) return '0';
  return String(Math.round(n)).replace(/\B(?=(\d{3})+(?!\d))/g, ',');
}

// A rate reads better with one decimal while it is small (a slow local model at 6.4 tok/s),
// and as a whole number once it is fast enough that the decimal is noise.
function formatRate(tokensPerSecond) {
  const rate = Number(tokensPerSecond ?? 0);
  if (!Number.isFinite(rate) || rate <= 0) return '0';
  return rate < 10 ? rate.toFixed(1) : String(Math.round(rate));
}

/**
 * The status bar's tokens-per-second label, or `null` when nothing has been measured.
 *
 * `≈` marks a stream estimate (the characters priced at 4-per-token while the provider reports
 * nothing); the exact number comes from the provider's own output count when the request ends,
 * and it stays on screen — labelled — so an idle bar still answers "how fast was that?".
 */
export function streamRateLabel(rate, sending = false) {
  if (!rate || !(Number(rate.tokens_per_second) > 0)) return null;
  const measured = `${formatRate(rate.tokens_per_second)} tok/s`;
  if (sending) return rate.exact ? measured : `≈${measured}`;
  return `${measured} (last reply)`;
}

/** The tooltip behind that label: the tokens the reply actually contained. */
function streamRateTitle(rate, sending = false) {
  if (!rate) return '';
  const tokens = formatN(rate.tokens);
  return sending ? `${tokens} tokens so far in this reply` : `${tokens} tokens in the last reply`;
}

/** The composer state of a session nobody has typed in yet. */
const EMPTY_DRAFT = { text: '', attachments: [] };

/**
 * The queue of a session nothing has been queued in yet.
 *
 * A shared frozen array rather than a fresh `[]` per render: `Chat` compares the queue's length to
 * decide whether the composer's button sends or queues, and an ever-new array would defeat any
 * memoization while changing nothing.
 */
const EMPTY_QUEUE = Object.freeze([]);

export default function ConversationPanel({ client, sessionId }) {
  // Re-render (and read rows/status/sending) whenever the client notifies.
  const session = useSession(client, sessionId);
  // The session's **route**: which provider serves which model. Both halves are needed to run a
  // turn, so they travel together — the harness keeps no default model.
  const [route, setRoute] = useState({ provider: '', model: '' });
  // The session's screen, and whether its viewer is up. The status is per session, so it is read
  // when the selection changes and again when the button is used: a screen that was still starting — or
  // was down and came back — must not leave a disabled button behind.
  const [desktopOpen, setDesktopOpen] = useState(false);
  // Whether this session's workspace runs as the operator: read from the workspace record the sidebar
  // already holds, like the notebook's tab gates, so the header needs no request of its own.
  const fullAccess = fullAccessEnabled(client?.workspaceForSession?.(sessionId));
  const desktop = client?.getDesktop?.(sessionId) ?? null;
  const desktopKnown = Boolean(desktop);
  const desktopLoading = !desktopKnown && Boolean(sessionId);
  // "Can run here" is not "is running": opening a viewer for a screen that is down can only fail into
  // a black rectangle, so the button starts one instead and says so.
  const desktopRunning = Boolean(desktop?.running);
  const desktopUnavailable = desktopKnown && (!desktop.available || !sessionId);
  const desktopBlocked = desktopUnavailable
    ? desktop?.reason ?? 'This machine has no display backend available.'
    : desktop?.reason ?? 'The desktop is not running.';
  // What is typed in the composer, per session: `{ text, attachments }`.
  //
  // A session switch changes which conversation the view is showing, so this cannot live inside
  // `Chat`: an operator who flips to another session to check something must find the half-written
  // message still there when they come back. It is deliberately *not* persisted (a reload starts
  // clean): it is a draft, not part of the conversation.
  //
  // Declared here, with the other hooks, and *not* after the "no session selected" return below:
  // a hook that only runs once a session exists is a hook-order bug waiting for the first render.
  const [drafts, setDrafts] = useState({});
  // The message count walks every row, and this component re-renders on every keystroke (the draft
  // lives here), so it is memoized rather than recounted per character. Declared with the other
  // hooks, above the "no session selected" return: a hook that only runs once a session exists is
  // a hook-order bug waiting for the first render.
  const rows = session?.rows;
  // The rows this client holds plus the messages the snapshot left behind them: a long conversation
  // ships only its newest turns (see `client.loadOlder`), so counting the rows alone would report a
  // fraction of it. The second term is zero for a conversation that fits one window.
  const hiddenMessages = session?.messagesHidden ?? 0;
  const messageCount = useMemo(
    () => conversationMessageCount(rows) + hiddenMessages,
    [rows, hiddenMessages],
  );

  // Seed the route when the active session changes.
  useEffect(() => {
    const active = client.getSession(sessionId);
    setRoute({ provider: active?.provider ?? '', model: active?.model ?? '' });
  }, [sessionId, client]);

  // (Dis)connect the WebSocket for the active session only — never touching any
  // other session.
  useEffect(() => {
    const s = client.getSession(sessionId);
    if (!s) return;
    client.connect(s);
    return () => client.disconnect(sessionId);
  }, [sessionId, client]);

  // The status of the selected session's screen, and the watcher's teardown: both are hooks, so they
  // are declared before the "no session selected" return below.
  useEffect(() => {
    // A full-access workspace has no session screen: asking for its status would be a call about a
    // surface that cannot exist (`§5.2`).
    if (sessionId && !fullAccess) client?.loadDesktop?.(sessionId)?.catch?.(() => {});
  }, [client, sessionId, fullAccess]);

  useEffect(() => {
    // A screen that went away (the workspace's switch, a screen that stopped) must not leave a viewer
    // open on nothing.
    if (desktopOpen && desktopKnown && !desktop?.available) setDesktopOpen(false);
  }, [desktopOpen, desktopKnown, desktop]);

  useEffect(() => {
    // …and neither must another session's viewer: the header follows the selection, so a viewer left
    // open would be watching a screen the operator has navigated away from.
    setDesktopOpen(false);
  }, [sessionId]);

  const openDesktop = async () => {
    const started = await (client?.startDesktop?.(sessionId)?.catch?.(() => null) ?? Promise.resolve(null));
    const fresh = started?.running
      ? started
      : await (client?.loadDesktop?.(sessionId)?.catch?.(() => null) ?? Promise.resolve(null));
    const current = fresh ?? client?.getDesktop?.(sessionId);
    if (current?.running) setDesktopOpen(true);
  };

  if (!sessionId || !session) {
    // No active session: the panel is present but inert. It is explicitly flagged
    // disabled (and dimmed) so it is clear the conversation needs a selection —
    // nothing is auto-selected on a fresh page load.
    return (
      <section className="conversation-panel conversation-panel--disabled" aria-disabled="true">
        <div className="conversation-panel__empty">
          <h2 className="conversation-panel__empty-title">No session selected</h2>
          <p>Select or create a session to start a conversation.</p>
          <span className="conversation-panel__badge">Disabled</span>
        </div>
      </section>
    );
  }

  // Attachments ride with the message: the client encodes them into the request body, and the
  // backend bounds, stores and sends them (see `attachments.js`).
  //
  // **Every** send takes the queue's optimistic path, idle or busy: the operator's own words appear
  // at the end of the conversation the instant Send is pressed, and the server's `UserMessage`
  // settles the placeholder when the turn actually starts. Sending straight to `/api/chat` and
  // drawing nothing until that echo made the wait visible, and the echo is not free — the server
  // resolves the transcript and rewrites the whole session on the way (O(context) each) before it
  // broadcasts the message — so on a large context the operator watched an empty conversation for
  // seconds after pressing Send. Messages this page is still holding still go first, in the order
  // they were written; anything the server already holds is already ahead of this one in its
  // durable inbox, so the ordering stays a property of the send rather than of request timing.
  const submit = (text, attachments = []) =>
    client.sendWithPending(session.id, text, attachments, route.provider, route.model);

  const abort = () => client.stopSession(session.id);
  const sessionDraft = drafts[session.id] ?? EMPTY_DRAFT;
  const updateDraft = (patch) =>
    setDrafts((all) => ({ ...all, [session.id]: { ...(all[session.id] ?? EMPTY_DRAFT), ...patch } }));

  // The *context occupancy* (numerator) against the context window (denominator):
  // how many tokens the next request's prompt-side context holds — the configured
  // system prompt, the tool schemas, and the transcript (including the injected
  // workspace instructions). This is deliberately not the cumulative billed usage:
  // that number grows with every request (each one re-sends the whole prompt) and
  // would climb past the window on a long session, turning this row red while the
  // window is nearly empty. The backend prices it and sends it with the snapshot;
  // `ContextPressure` keeps it live as a step appends context or compaction shrinks
  // it, and `Usage` carries the window.
  //
  // The window itself comes from the snapshot (the backend resolves it: forced →
  // saved setting → provider-advertised → default), so it is authoritative —
  // including `--force-ctx-size`, which the per-model registry does not know about.
  // The client's per-model map is only a fallback for a backend that does not
  // resolve it. Rendered only when a window is known, so an older backend shows
  // just the message count. The row is flagged red at the 0.80 compaction threshold
  // so the user sees context pressure before compaction fires.
  //
  // The message count covers *messages* (what the human sent plus what the agent
  // replied) — not rows: one message sent and one reply received is "2 messages",
  // never "3" because the agent reasoned in between.

  const perModelCtx = client ? client.getContextLength(session.provider, session.model) : null;
  const contextLength = session.contextLength || perModelCtx || 0;
  const contextUsed = session.pressureTokens || 0;
  const percent = contextLength > 0 ? Math.round((contextUsed / contextLength) * 100) : 0;
  const over = contextLength > 0 && contextUsed / contextLength >= 0.80;

  // The workspace's directory, shown next to the session name in the header. The
  // client's session state carries the workspace *id* as `workspaceId`, and the
  // workspace list arrives asynchronously, so this is absent until it loads.
  const workspacePath = session.workspaceId
    ? (client?.getWorkspaces?.() ?? []).find((w) => w.id === session.workspaceId)?.path ?? ''
    : '';
  const headerTitle = workspacePath ? `${session.name}| ${workspacePath}` : session.name;

  // What the model is writing right now: the arguments of the calls it has not finished, and the
  // checkpoint a compaction pass is writing. Neither is a conversation row, so the conversation
  // shows them inline at its bottom while they stream (see `ComposingPanel`).
  const composing = session.composing ?? [];
  const compaction = session.compaction ?? null;
  // The provider request the harness is retrying right now, if any: a turn waiting on a provider that
  // is down is drawn as *retrying* rather than as frozen (`session.retry`, from the live event).
  const retry = session.retry ?? null;
  const rateLabel = streamRateLabel(session.streamRate, session.sending);

  return (
    <section className="conversation-panel">
      <header className="conversation-panel__header">
        <div className="conversation-panel__title" title={headerTitle}>
          <span className="conversation-panel__name">{session.name}</span>
          {workspacePath && (
            <span className="conversation-panel__path">{`| ${workspacePath}`}</span>
          )}
        </div>
        {/* The session's screen, one small button before the connection state: it is the *session's*
            desktop, and watching it is a thing to do while reading the conversation — not a tab of its
            own. Its state, and why it cannot be used, are the button's own tooltip. */}
        {fullAccess ? (
          // The label occupies the place the button had, before the connection state: the eye that
          // looked for the screen finds the mode instead. It is a `<span>` on purpose — nothing to
          // click, nothing to focus, and no `aria-label` pretending otherwise.
          <span
            className="conversation-panel__full-access"
            role="note"
            title={FULL_ACCESS_HINT}
          >
            {DANGER_FULL_ACCESS_LABEL}
          </span>
        ) : (
        <button
          type="button"
          className={`conversation-panel__desktop${desktopRunning ? ' conversation-panel__desktop--on' : ''}`}
          aria-label={
            desktopLoading ? 'Checking the screen…' : desktopRunning ? 'Show desktop' : 'Start the desktop'
          }
          title={
            desktopLoading
              ? "Checking this session's screen…"
              : desktopUnavailable
                ? desktopBlocked
                : desktopRunning
                  ? `Watch the ${desktop.display} screen of this session in the browser`
                  : 'Start this session’s screen and watch it in the browser'
          }
          disabled={desktopUnavailable || desktopLoading}
          onClick={openDesktop}
        >
          <svg viewBox="0 0 16 16" width="12" height="12" aria-hidden="true" focusable="false">
            <path
              d="M2 3.5h12v7H2zM6 13h4M8 10.5V13"
              fill="none"
              stroke="currentColor"
              strokeWidth="1.4"
              strokeLinecap="round"
              strokeLinejoin="round"
            />
          </svg>
          Desktop
        </button>
        )}
        <span className={`conversation-panel__status conversation-panel__status--${session.status}`} aria-live="polite">
          {STATUS_TEXT[session.status] || session.status}
        </span>
      </header>

      <div className="conversation-panel__body">
        <Chat
          items={session.rows}
          // Which conversation this is, so a switch opens at its newest turn instead of
          // inheriting the scroll position the operator left in the previous one.
          conversationId={session.id}
          sending={session.sending}
          onSubmit={submit}
          onAbort={abort}
          // The tokens the model is spending with nothing to read (a call being written, or a
          // silent provider): the composing view and the strip above the composer read the same
          // buffer.
          composing={composing}
          compaction={compaction}
          retry={retry}
          lastActivity={session.lastActivity}
          // The draft outlives this view: see the `drafts` state above.
          draft={sessionDraft.text}
          onDraftChange={(text) => updateDraft({ text })}
          // A turn needs a route: the harness keeps no default model, so Send stays disabled (and
          // the picker reads "Pick a model…") until the operator has chosen both halves.
          routeReady={Boolean(route.provider && route.model)}
          attachments={sessionDraft.attachments}
          onAttachmentsChange={(attachments) => updateDraft({ attachments })}
          // The hold-to-record control is deployment-wide (settings modal → Transcriber). The
          // recording goes through the harness proxy, never straight to whisper, and the returned
          // text is only put in the composer.
          transcriberEnabled={Boolean(client?.getTranscriberSettings?.()?.enabled)}
          onTranscribe={client?.transcribeAudio ? (blob) => client.transcribeAudio(blob) : undefined}
          // The operator's own declaration for this model, when there is one: an explicit `false`
          // disables the attach control instead of letting the upload be refused server-side.
          modelVision={client?.getModelVision?.(session.provider, session.model) ?? null}
          // Messages the operator wrote while the session was busy. They are held by the client
          // (per session, in memory) and drained one at a time once the conversation is idle; the
          // conversation renders them as rows of its own at the end (see `WaitingMessage`), where
          // the buttons to promote, edit or drop one live. Reading them here is also what re-renders
          // those rows: `useSession` notifies on every client change.
          // The reader's window into a long conversation: `hasMore` is what shows the "See more"
          // button at the top of the transcript, and `onLoadOlder` fetches the turn-aligned page
          // behind it (see `client.loadOlder`). The list anchors the scroll itself.
          hasMore={Boolean(session.rowsHasMore)}
          loadingOlder={Boolean(session.loadingOlder)}
          onLoadOlder={() => client.loadOlder(session.id)}
          queue={session.queue ?? EMPTY_QUEUE}
          // Whether a stop is holding that queue: the messages stay, and their rows say so, until
          // the operator's next instruction releases them. The hold itself is the server's, so it
          // survives a reload and applies to every browser watching the session.
          held={Boolean(session.queueHeld)}
          onQueue={(text, attachments) => client.enqueueMessage(session.id, text, attachments)}
          onEditQueued={(id, patch) => client.updateQueuedMessage(session.id, id, patch)}
          onDeleteQueued={(id) => client.removeQueuedMessage(session.id, id)}
          onSendQueuedNow={(id) => client.sendQueuedNow(session.id, id)}
          // Steer one that the server already holds: while a turn is running this hands it to that
          // turn (the model reads it at its next step) instead of leaving it for the next one.
          onSteerQueued={(id) => client.steerQueuedMessage(session.id, id)}
          // The agent's task list sits above the goal strip (both are header bands of
          // the composer box). It is read-only and folds away when not needed.
          composerTodos={
            <>
              <TodoPanel client={client} sessionId={session.id} />
              <JobsPanel client={client} sessionId={session.id} />
            </>
          }
          // The active-goal strip sits at the top of the composer box; its button
          // opens the goals modal (the vertical goals panel is gone). The route
          // travels with it: a goal is work, and the model the operator picked is
          // the only one there is (the harness keeps no default).
          composerTop={<GoalPanel client={client} sessionId={session.id} route={route} />}
          // The model combobox is part of the composer's footer toolbar (left),
          // next to the send/stop button (right), so the input area reads as one
          // component instead of a stack of separate rows.
          composerTools={
            <ModelSelect
              provider={route.provider}
              model={route.model}
              // The options are a tree: one group per declared provider, its models inside, from
              // `GET /api/providers` (each read cached server-side) merged with the saved settings.
              // `useSession` re-renders on every client notify, so the tree appears as soon as
              // `loadProviders` lands.
              providers={client ? client.getProviders() : []}
              onRouteChange={(provider, model) => setRoute({ provider, model })}
              disabled={session.status === 'disconnected'}
            />
          }
          // The `ask_user_question` handshake: while a question is pending the
          // composer is replaced by the question card; otherwise the toolbar carries
          // the toggle that refuses questions altogether.
          pendingQuestion={session.pendingQuestion}
          onAnswerQuestion={(answers) => client.answerQuestion(session.id, answers)}
          onCancelQuestion={() => client.cancelQuestion(session.id)}
          questionsEnabled={session.questionsEnabled}
          onToggleQuestions={() => client.setQuestionsEnabled(session.id, !session.questionsEnabled)}
        />
      </div>

      <footer className={`conversation-panel__statusbar${over ? ' conversation-panel__statusbar--over' : ''}`} aria-live="polite">
        {messageCount} message{messageCount === 1 ? '' : 's'}
        {session.sending ? ' · working…' : ''}
        {/* How fast the model is writing. Live while it streams (an estimate until the response
            ends, when the provider's own count makes it exact), and kept afterwards so the bar
            still answers "how fast was that?". */}
        {rateLabel && (
          <span className="conversation-panel__rate" title={streamRateTitle(session.streamRate, session.sending)}>
            <> · {rateLabel}</>
          </span>
        )}
        {contextLength > 0 && contextUsed > 0 && (
          <> · {formatN(contextUsed)} used · {formatN(contextLength)} context · {percent}%</>
        )}
      </footer>
      {desktopOpen && desktopRunning ? (
        <DesktopModal client={client} sessionId={sessionId} onClose={() => setDesktopOpen(false)} />
      ) : null}
    </section>
  );
}
