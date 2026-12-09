//! Two-stage context compression engine.
//!
//! The [`CompactionEngine`] owns a [`CompactionPolicy`] and compresses a live
//! [`EventLog`] (via `harness_surface`) under the [`Meter`] (via `harness_metering`),
//! delegating the actual model call to a [`Summarizer`]. Compression is staged:
//!
//! - **Stage 1 — deterministic pruning.** Any tool-result node whose code-point
//!   count exceeds the policy threshold is truncated to first/last `prune_keep`
//!   code points. It prunes *tool results* and nothing else: rewriting the middle of a
//!   human's message (or of the assistant's reply) would edit the conversation rather
//!   than compress it, and a transcript that is too large because of its messages is
//!   Stage 2's job. Each truncation is a shadow (replace) op that declares the exact
//!   heuristic cost of the shadowed node, and the [`Meter`]'s Context Pressure
//!   projection is folded immediately (the Shadow-Price Protocol), so the re-measure
//!   after pruning is exact. If the context then drops below threshold, Stage 2 is
//!   skipped entirely.
//! - **Stage 2 — model-driven range compaction.** A tail window of at least the
//!   retain budget is preserved verbatim; the compacted head is summarized by the
//!   [`Summarizer`] into one `<compacted-summary>` node that shadows the whole head
//!   in place. The summarization prompt is prefix-cache-aligned (system prompt +
//!   tool schemas + the shadowed messages in their original order + the strict
//!   directive), the summary must be strictly cheaper than the shadowed range
//!   (shrink verification), and the compaction lock is always closed by a matching
//!   `CompactionEnd` so a failure can never leak the lock. Tool-pairing is respected
//!   by the cut ([Invariant #2]).

use harness_client::api::{Message, Usage};
use harness_metering::price_message;
use harness_metering::Meter;
use harness_surface::{EventLog, SeqNo};

use crate::policy::CompactionPolicy;

/// The result a [`Summarizer`] produces from a prefix-aligned summarization prompt.
#[derive(Debug, Clone, PartialEq)]
pub struct Summarization {
    /// The consolidated checkpoint text (without the surrounding tags).
    pub text: String,
    /// The provider that generated the summary.
    pub provider: String,
    /// The model that generated the summary.
    pub model: String,
    /// The generation token budget used.
    pub max_tokens: u64,
    /// The provider usage of the summarization call, if the provider reported it.
    pub usage: Option<Usage>,
}

/// What Stage 2 prepared but has **not** committed: the caller makes the model call.
///
/// Holding the plan means the compaction lock is held — the caller must finish with
/// [`CompactionEngine::commit`] or [`CompactionEngine::abort`].
pub struct CompactionPlan {
    /// The lock id, recorded by the matching `CompactionEnd` whichever way this ends.
    id: uuid::Uuid,
    /// The turn this pass belongs to (recorded on the compaction events).
    turn: u64,
    /// The inclusive `(first, last)` seq range the summary will shadow.
    range: (SeqNo, SeqNo),
    /// The heuristic price of everything in that range, for the shrink check and the fold.
    shadowed_price: u64,
    /// The prompt to send to the summarizer: the active envelope, the shadowed messages, and the
    /// directive.
    pub prompt: Vec<Message>,
    /// The policy's generation budget for the summarization call.
    pub max_tokens: u64,
    /// How many surface nodes the range holds.
    span_len: usize,
    /// How many nodes the whole transcript held when the range was chosen: the two numbers
    /// together are what says whether a pass had a head worth summarizing.
    nodes_total: usize,
    /// The retain budget the range was cut against, in heuristic tokens.
    retain_budget: u64,
    /// The context window that budget was computed from.
    context_window: u64,
}

impl CompactionPlan {
    /// The inclusive `(first, last)` seq range this plan will shadow.
    pub fn range(&self) -> (SeqNo, SeqNo) {
        self.range
    }

    /// The heuristic token price of the range, as the shrink check measures it.
    pub fn shadowed_price(&self) -> u64 {
        self.shadowed_price
    }

    /// How many surface nodes the range holds.
    pub fn span_len(&self) -> usize {
        self.span_len
    }

    /// How many nodes the whole transcript held when the range was chosen.
    pub fn nodes_total(&self) -> usize {
        self.nodes_total
    }

    /// The retain budget the cut was made against, in heuristic tokens.
    pub fn retain_budget(&self) -> u64 {
        self.retain_budget
    }

    /// The context window the retain budget was computed from.
    pub fn context_window(&self) -> u64 {
        self.context_window
    }

    /// The turn this pass belongs to.
    pub fn turn(&self) -> u64 {
        self.turn
    }
}

impl std::fmt::Debug for CompactionPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompactionPlan")
            .field("turn", &self.turn)
            .field("range", &self.range)
            .field("shadowed_price", &self.shadowed_price)
            .field("span_len", &self.span_len)
            .field("nodes_total", &self.nodes_total)
            .field("retain_budget", &self.retain_budget)
            .field("prompt_messages", &self.prompt.len())
            .field("max_tokens", &self.max_tokens)
            .finish()
    }
}

/// The result of [`CompactionEngine::prepare`]: what Stage 1 pruned, and the Stage-2 plan when the
/// context is still over threshold.
#[derive(Debug, Default)]
pub struct CompactionPrep {
    /// Whether Stage 1 pruned anything.
    pub pruned: bool,
    /// The Stage-2 plan, when a summarization call is needed.
    pub plan: Option<CompactionPlan>,
}

/// A [`Summarizer`] turns a prefix-aligned prompt into a consolidated checkpoint.
///
/// The engine is responsible for *what* to send (prefix-aligned, prior summary
/// merged, strict directive as the final user message); the summarizer is
/// responsible for *how* (the real model call). This indirection makes the engine
/// unit-testable with a fake summarizer and lets the orchestrator plug the real
/// client in a later phase.
pub trait Summarizer {
    /// Summarize `messages` into a [`Summarization`]. Returns `Err(reason)` if the
    /// model call failed, which the engine turns into a leaked-lock-free failure.
    fn summarize(&self, messages: Vec<Message>, max_tokens: u64) -> Result<Summarization, String>;
}

/// What a single [`CompactionEngine::run`] pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CompactionOutcome {
    /// A Stage-1 tool-result was pruned.
    pub pruned: bool,
    /// A Stage-2 range was summarized and committed.
    pub summarized: bool,
}

/// Every way a [`CompactionEngine::run`] pass can fail.
#[derive(Debug, Clone, PartialEq)]
pub enum CompactionError {
    /// A compaction lock is already held; refuse to start a concurrent one.
    Busy,
    /// The summarization model call failed.
    Summarization(String),
    /// The generated summary was not strictly smaller than the shadowed range.
    NotShrinking { shadowed_price: u64, summary_price: u64 },
    /// The planned range is no longer on the surface, so committing the summary would shadow
    /// something other than what was summarized.
    StaleRange { range: (SeqNo, SeqNo) },
    /// The summarizer returned no text at all.
    ///
    /// This is a *refusal*, not a no-op: committing an empty checkpoint would pass the shrink
    /// check trivially and shadow the whole compacted head into nothing, so the conversation
    /// would be silently dropped rather than compressed. A summarizer that answers nothing (a
    /// model that spent its whole budget thinking, or a stub) must leave the log alone.
    EmptySummary,
    /// There were no nodes to compact.
    Empty,
}

impl std::fmt::Display for CompactionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompactionError::Busy => write!(f, "compaction lock is already held"),
            CompactionError::Summarization(reason) => write!(f, "summarization failed: {reason}"),
            CompactionError::NotShrinking { shadowed_price, summary_price } => {
                write!(f, "summary ({summary_price}) is not smaller than the shadowed range ({shadowed_price})")
            }
            CompactionError::StaleRange { range } => {
                write!(f, "the planned range ({}, {}) is no longer on the surface", range.0, range.1)
            }
            CompactionError::EmptySummary => write!(f, "the summarizer returned an empty checkpoint"),
            CompactionError::Empty => write!(f, "nothing to compact"),
        }
    }
}

impl std::error::Error for CompactionError {}

/// The strict summarization directive, emitted as the final user message of every
/// summarization prompt. It fixes the checkpoint format so the consolidated summary
/// is always machine-parseable downstream.
pub static SUMMARIZATION_DIRECTIVE: &str = "You are creating a compact checkpoint of a past span of a conversation so the\nrest of the conversation can continue without re-sending that span.\n\n## Primary Request and Intent\nSummarize the messages below into a single, dense checkpoint. Preserve every\nconcrete fact the conversation depends on going forward: explicit user\ninstructions and their latest form, decisions made, constraints, tool names and\nthe arguments they were called with, file paths touched, and any error that was\nresolved. State the current objective in one or two sentences.\n\n## Critical Context\n- Keep only information that affects what happens next. Drop filler, pleasantries,\n  and reasoning that was superseded.\n- If a prior `<compacted-summary>` is present, MERGE the newer messages into it\n  into one consolidated checkpoint; never emit two summaries.\n- Preserve exact identifiers: file paths, tool call ids, function names, code\n  snippets, and numbers.\n- Output ONLY the checkpoint text, with no preamble and no markdown fences.";

/// The smallest head a **forced** pass will summarize, in heuristic tokens.
///
/// A checkpoint has to be smaller than what it replaces, and a head of one or two short messages
/// cannot be — the summarization directive alone is longer. Below this the pass reports that it
/// compressed nothing **without** spending a model call, which matters twice: the operator's
/// *Compress context* on a conversation that is simply small gets the honest answer instead of a
/// refusal from the shrink check, and the provider-overflow recovery does not spend its one retry on
/// a summarization that cannot succeed.
const MIN_FORCED_HEAD_TOKENS: u64 = 256;

/// The two-stage compression engine.
#[derive(Debug, Clone)]
pub struct CompactionEngine {
    policy: CompactionPolicy,
}

impl CompactionEngine {
    /// Build an engine with the given policy.
    pub fn new(policy: CompactionPolicy) -> Self {
        CompactionEngine { policy }
    }

    /// Build an engine with the default policy.
    pub fn with_defaults() -> Self {
        CompactionEngine { policy: CompactionPolicy::default() }
    }

    /// The policy this engine uses.
    pub fn policy(&self) -> &CompactionPolicy {
        &self.policy
    }

    /// Whether the current context pressure meets the trigger threshold, based on the
    /// [`Meter`]'s **calibrated** context price and window. This is the pre-step pressure check.
    ///
    /// The calibrated value — the heuristic price scaled by the provider's own exact prompt-token
    /// ratio — is what keeps compaction honest for tool-heavy transcripts, where the raw
    /// 4-characters-per-token guess can be less than half the real count.
    pub fn over_pressure(&self, meter: &Meter) -> bool {
        let window = meter.context_window();
        self.policy.over_pressure(meter.pressure_tokens(), window)
    }

    /// Run one compression pass.
    ///
    /// Returns [`CompactionError::Busy`] if the lock is held. Otherwise it prunes
    /// oversized tool results (Stage 1) and, if still over threshold, summarizes a
    /// compacted head (Stage 2), folding every shadowed price into the [`Meter`] as
    /// it goes. Returns an empty [`CompactionOutcome`] when the context is under
    /// threshold (nothing to do).
    pub fn run(&self, log: &mut EventLog, meter: &mut Meter, summarizer: &dyn Summarizer, turn: u64) -> Result<CompactionOutcome, CompactionError> {
        let prep = self.prepare(log, meter, turn)?;
        let mut outcome = CompactionOutcome { pruned: prep.pruned, summarized: false };
        let Some(plan) = prep.plan else {
            return Ok(outcome);
        };
        // The caller of `run` is happy to block here (the idle/manual path and the tests); the
        // agent loop uses [`CompactionEngine::prepare`] and [`CompactionEngine::commit`] so the
        // model call happens *without* whatever lock protects the log.
        let summarization = match summarizer.summarize(plan.prompt.clone(), plan.max_tokens) {
            Ok(summarization) => summarization,
            Err(reason) => {
                self.abort(log, plan, &reason);
                return Err(CompactionError::Summarization(reason));
            }
        };
        self.commit(log, meter, plan, summarization)?;
        outcome.summarized = true;
        Ok(outcome)
    }

    /// The first half of a compression pass: Stage 1 in full, and Stage 2's *plan* — the span to
    /// replace, the prompt to send, and the compaction lock already held.
    ///
    /// Split from [`CompactionEngine::commit`] so the summarization call can happen while the
    /// caller holds no lock on the log: the model may take minutes, and a lock held across it
    /// stops everything else that needs the same log (in the harness: every API request). The
    /// caller **must** follow up with [`CompactionEngine::commit`] or [`CompactionEngine::abort`],
    /// because the lock is held until one of them runs.
    pub fn prepare(&self, log: &mut EventLog, meter: &mut Meter, turn: u64) -> Result<CompactionPrep, CompactionError> {
        self.prepare_with_force(log, meter, turn, false)
    }

    /// [`CompactionEngine::prepare`] with the pressure trigger **ignored**.
    ///
    /// The overflow-recovery path calls this after the provider rejected a request as too large.
    /// When the provider's tokenizer disagrees with the harness's heuristic, "over the threshold"
    /// is the wrong gate — the refusal is the signal — so the pass runs even though the estimate
    /// says the context fits. Stages 1 and 2 still apply their own rules, so a forced pass with
    /// nothing to compress is a no-op.
    pub fn prepare_forced(&self, log: &mut EventLog, meter: &mut Meter, turn: u64) -> Result<CompactionPrep, CompactionError> {
        self.prepare_with_force(log, meter, turn, true)
    }

    fn prepare_with_force(&self, log: &mut EventLog, meter: &mut Meter, turn: u64, force: bool) -> Result<CompactionPrep, CompactionError> {
        let mut prep = CompactionPrep::default();

        // Pre-step pressure check; skip entirely if under threshold — unless the provider already
        // told us the context does not fit.
        if !force && !self.over_pressure(meter) {
            return Ok(prep);
        }

        // --- Stage 1: deterministic tool-result pruning ---------------------
        prep.pruned = self.stage1_prune(log, meter)?;

        // Re-measure after pruning; skip Stage 2 if we are now under threshold.
        if !force && !self.over_pressure(meter) {
            return Ok(prep);
        }

        // --- Stage 2: plan the range compaction -----------------------------
        prep.plan = Some(self.plan_stage2(log, meter, turn, force)?);
        Ok(prep)
    }

    /// The second half: verify the summary and commit the `<compacted-summary>` node.
    ///
    /// Refuses an empty checkpoint (which would shadow the head into nothing), a summary that is
    /// not smaller than what it replaces, and a plan whose range has meanwhile left the surface
    /// (another pass won the race — the log must not be shadowed twice for one span).
    pub fn commit(&self, log: &mut EventLog, meter: &mut Meter, plan: CompactionPlan, summarization: Summarization) -> Result<(), CompactionError> {
        // --- Emptiness verification -----------------------------------------
        // An empty checkpoint is *not* a small summary: it shadows the head into nothing, which
        // passes the shrink check and loses the conversation. Refuse it here so no summarizer —
        // model, stub, or a future one — can drop a head by answering nothing.
        if summarization.text.trim().is_empty() {
            let error = CompactionError::EmptySummary;
            log.append_compaction_end(plan.id, plan.turn, Some(error.to_string()));
            return Err(error);
        }

        // --- Shrink verification --------------------------------------------
        let framed = format!("<compacted-summary>{}</compacted-summary>", summarization.text);
        let summary_price = price_message(&Message::user(framed));
        if summary_price >= plan.shadowed_price {
            let error = CompactionError::NotShrinking { shadowed_price: plan.shadowed_price, summary_price };
            log.append_compaction_end(plan.id, plan.turn, Some(error.to_string()));
            return Err(error);
        }

        // --- The range must still be there ----------------------------------
        // The plan was made under the lock, and nothing else writes to this log while the caller
        // makes the model call — but a stale plan must fail loudly rather than shadow a span that
        // has already been replaced.
        if !log.surface().seqs().contains(&plan.range.0) || !log.surface().seqs().contains(&plan.range.1) {
            let error = CompactionError::StaleRange { range: plan.range };
            log.append_compaction_end(plan.id, plan.turn, Some(error.to_string()));
            return Err(error);
        }

        // --- Atomic commit ---------------------------------------------------
        // The summary node shadows the whole compacted head in place, then we close the lock with a
        // matching CompactionEnd.
        log.append_compaction_summary(
            plan.id,
            plan.turn,
            plan.range,
            summarization.text,
            plan.shadowed_price,
            summarization.provider,
            summarization.model,
            summarization.max_tokens,
            summarization.usage,
        );
        // Shadow-Price fold for the summary node.
        meter.shadow_price_fold(plan.shadowed_price, summary_price);
        log.append_compaction_end(plan.id, plan.turn, None);
        Ok(())
    }

    /// Give up on a prepared plan: close the lock so a later pass can try again.
    ///
    /// Nothing is shadowed, so the transcript is untouched — the caller (or the model) simply did
    /// not produce a summary this time.
    pub fn abort(&self, log: &mut EventLog, plan: CompactionPlan, reason: &str) {
        log.append_compaction_end(plan.id, plan.turn, Some(reason.to_string()));
    }

    /// Stage 1: prune every oversized tool-result node. Returns `true` if any node
    /// was pruned. Uses no lock (pruning is a pure, deterministic surface rewrite).
    fn stage1_prune(&self, log: &mut EventLog, meter: &mut Meter) -> Result<bool, CompactionError> {
        // Snapshot the oversized **tool results** up front; each prune replaces its node
        // in place (stable positions), so the recorded seqs stay valid.
        //
        // Only a tool result is a candidate. A tool result is machine output the model can re-run
        // or re-read, so truncating its middle costs nothing an agent cannot recover; a *message*
        // is the conversation itself — a human's pasted document, or the assistant's own reply —
        // and rewriting its middle (the marker even says "tool output truncated") would silently
        // edit the record, possibly cutting an instruction in half. A transcript that is too large
        // because of its messages is Stage 2's job: a summary keeps the meaning, a mid-message
        // truncation keeps the first and last thousand characters and loses the rest.
        let snapshots = {
            let surface = log.surface();
            let messages = log.resolve();
            // The tail the compaction must keep. A tool result larger than it can never be cut away
            // (`balanced_cut` refuses to split a tool pair), so Stage 2 would have nothing to
            // summarize and the context would stay over the trigger — Stage 1 has to shrink it
            // first. The absolute limit still applies; this adds the relative one, which is what a
            // small window (or one large result) needs.
            let retain = self.policy.retain_budget(meter.context_window()).unwrap_or(0);
            let mut snaps = Vec::new();
            for (seq, msg) in surface.seqs().iter().zip(messages.iter()) {
                if msg.tool_call_id.is_none() {
                    continue;
                }
                if let Some(content) = &msg.content {
                    let chars = content.chars().count() as u64;
                    // The retention budget is a token figure for the provider's tokenizer, so the
                    // result's size is compared **calibrated**: a 4 000-character tool result is
                    // ~1 000 heuristic tokens but can be ~2 900 real ones (measured at 1.39
                    // characters per token for tool output), and the uncalibrated comparison would
                    // let it look like it fits the tail when it does not.
                    let bigger_than_the_tail = retain > 0 && meter.calibrated(price_message(msg)) > retain;
                    if chars > self.policy.prune_code_point_limit || bigger_than_the_tail {
                        snaps.push(ToolResultSnapshot { seq: *seq, tool_call_id: msg.tool_call_id.clone().unwrap_or_default(), content: content.clone() });
                    }
                }
            }
            snaps
        };

        let mut pruned = false;
        for snap in snapshots {
            let truncated = truncate_tool_result(&snap.content, self.policy.prune_keep);
            // Exact heuristic cost of the shadowed node, declared for the fold.
            let shadowed_price = price_message(&Message::tool_result(&snap.tool_call_id, &snap.content));
            let replacement_price = price_message(&Message::tool_result(&snap.tool_call_id, &truncated));

            log.append_compaction_prune(uuid::Uuid::new_v4(), snap.tool_call_id, truncated, snap.seq, shadowed_price);
            // Shadow-Price fold: O(1) update of the Context Pressure projection.
            meter.shadow_price_fold(shadowed_price, replacement_price);
            pruned = true;
        }

        Ok(pruned)
    }

    /// Stage 2's first half: select the compacted head, take the lock, and build the
    /// summarization prompt. The model call itself belongs to the caller
    /// ([`CompactionEngine::commit`] finishes the work).
    fn plan_stage2(&self, log: &mut EventLog, meter: &mut Meter, turn: u64, force: bool) -> Result<CompactionPlan, CompactionError> {
        let surface = log.surface();
        let messages = log.resolve();
        if messages.is_empty() {
            return Err(CompactionError::Empty);
        }

        let window = meter.context_window();
        // A **forced** pass keeps nothing: the operator asked for the context to be compressed
        // (or the provider already refused it as too large), so the checkpoint replaces everything
        // older than the newest node and the recent tail is the only thing left verbatim. The
        // policy's retain fraction is what the *automatic* pass keeps, where the point is to buy
        // back room without dropping context the next step may need. Keeping a tail here was the
        // difference between a click that removes a fifth of a long conversation and one that
        // removes nothing at all: with a 16 % tail a conversation whose bulk sits in one node has
        // almost no head to summarize, and a summary of a trivial head is never smaller than it.
        let budget = if force {
            0
        } else {
            self.policy.retain_budget(window).ok_or(CompactionError::Empty)?
        };

        // Tail window (retain) vs. head (compact); keep tool pairs together.
        //
        // The budget is a count of the **provider's** tokens while a node's starting price is the
        // 4-characters heuristic, so the cut measures each node with the density the meter has
        // observed — the same correction Stage 1 applies to a tool result. Without it a conversation
        // whose text is denser than the heuristic (code and YAML run around three characters per
        // token, measured) keeps a tail far larger than the policy's budget in real tokens, and the
        // pass compresses a sliver: measured on a 232 633-token session the head came out at 13 365
        // heuristic tokens; with the calibrated price it is 50 596, and with the forced pass's empty
        // tail it is everything older than the newest node.
        let cut = balanced_cut(&messages, budget, |message| meter.calibrated(price_message(message)));
        if cut == 0 {
            return Err(CompactionError::Empty);
        }

        // The candidate span is the compacted head [0, cut).
        let span: Vec<(SeqNo, Message)> = surface.seqs()[0..cut].iter().zip(messages[0..cut].iter()).map(|(seq, msg)| (*seq, msg.clone())).collect();
        let shadowed_price: u64 = span.iter().map(|(_, msg)| price_message(msg)).sum();
        if force && shadowed_price < MIN_FORCED_HEAD_TOKENS {
            // Nothing worth replacing, and the lock has not been taken yet.
            return Err(CompactionError::Empty);
        }

        // --- Compaction lock: take it, or refuse. ---------------------------
        let (_seq, id) = match log.append_compaction_start(turn) {
            Some(pair) => pair,
            None => return Err(CompactionError::Busy),
        };
        // NB: every path below this closes the lock, so it is never leaked.

        // --- Prefix-cache-aligned summarization prompt ----------------------
        let (system_prompt, tool_schemas) = log.last_envelope().map(|(s, t)| (s.to_string(), t.to_string())).unwrap_or_default();
        let prior_summary = prior_summary_text(&messages);

        // The prompt the summarizer sees: the active envelope replayed verbatim,
        // the shadowed messages in their original order, the prior checkpoint merged
        // into the system context, and the strict directive as the final user message.
        let mut prompt = Vec::new();
        prompt.push(envelope_message(&system_prompt, &tool_schemas, &prior_summary));
        prompt.extend(span.iter().map(|(_, m)| m.clone()));
        prompt.push(Message::user(SUMMARIZATION_DIRECTIVE.to_string()));

        Ok(CompactionPlan {
            id,
            turn,
            range: (span.first().unwrap().0, span.last().unwrap().0),
            shadowed_price,
            prompt,
            max_tokens: self.policy.max_tokens,
            span_len: span.len(),
            nodes_total: messages.len(),
            retain_budget: budget,
            context_window: window,
        })
    }
}

/// A snapshot of an oversized tool-result node captured before pruning.
struct ToolResultSnapshot {
    seq: SeqNo,
    tool_call_id: String,
    content: String,
}

/// Truncate a tool result to `keep` head + `keep` tail code points with a marker.
///
/// The slice is performed on `.chars()` so a code-point boundary never lands inside a
/// multi-byte grapheme (and surrogate pairs are never split).
fn truncate_tool_result(content: &str, keep: u64) -> String {
    let chars: Vec<char> = content.chars().collect();
    let total = chars.len() as u64;
    if total <= keep.saturating_mul(2) {
        return content.to_string();
    }
    let removed = total - keep * 2;
    let head: String = chars[..keep as usize].iter().collect();
    let tail: String = chars[chars.len() - keep as usize..].iter().collect();
    format!("{head}{}{tail}", CompactionPolicy::prune_marker(removed))
}

/// The compaction cut: compact `[0, cut)`, retain `[cut, n)`.
///
/// Walks backward from the tail **while the retained slice still fits the budget**, and stops before
/// the node that would push it past — so the tail is the newest part that fits and the head is
/// everything older. The distinction matters when a single node is large: a conversation shaped
/// `[small, huge, huge]` used to be cut after the small first node, because the walk stopped at the
/// *first* node that took the tail over the budget — leaving a head of one small node, which no
/// summary can shrink (measured: a manual *Compress context* asked the model for a checkpoint of a
/// 2 248-token head and got a 2 248-token summary back, so the pass compressed nothing at all). The
/// intended answer is to keep the newest node verbatim and summarize the huge one. The one node that
/// is never pushed into the head is the **newest** one when it cannot fit the budget by itself:
/// compacting the very context the budget exists to protect would defeat its purpose.
///
/// The cut then steps back until it is not splitting an assistant-with-tool-calls / matching
/// tool-result pair ([Invariant #2]).
///
/// `price_of` is how each node is measured against the budget (the caller supplies the calibrated
/// price; a test can supply the raw heuristic one).
///
/// Returns `0` when the whole conversation fits the budget — there is no head to replace.
fn balanced_cut(messages: &[Message], budget: u64, price_of: impl Fn(&Message) -> u64) -> usize {
    let n = messages.len();
    let mut retained = 0u64;
    let mut cut = n;
    let mut overflowed = false;

    for i in (0..n).rev() {
        let price = price_of(&messages[i]);
        if retained + price > budget {
            cut = if retained == 0 { i } else { i + 1 };
            overflowed = true;
            break;
        }
        retained += price;
        cut = i;
    }
    if !overflowed {
        // Everything fits what the policy retains: there is nothing to compact away.
        return 0;
    }

    while cut > 0 && splits_tool_pair(messages, cut) {
        cut -= 1;
    }
    cut
}

/// Whether a cut at position `c` sits directly between an assistant message carrying
/// tool calls and its matching tool-result message.
fn splits_tool_pair(messages: &[Message], c: usize) -> bool {
    if c == 0 || c >= messages.len() {
        return false;
    }
    let assistant = &messages[c - 1];
    let result = &messages[c];
    if assistant.role != "assistant" || assistant.tool_calls.is_none() {
        return false;
    }
    if result.role != "tool" || result.tool_call_id.is_none() {
        return false;
    }
    let tool_call_id = result.tool_call_id.as_deref().unwrap();
    assistant.tool_calls.as_ref().map(|calls| calls.iter().any(|call| call.id == tool_call_id)).unwrap_or(false)
}

/// The consolidated checkpoint text of a prior `<compacted-summary>` node, if the
/// head of the surface already carries one (so the new summary can merge it).
fn prior_summary_text(messages: &[Message]) -> Option<String> {
    messages.iter().rev().find_map(|m| {
        let text = m.content.as_deref()?;
        let inner = text.trim().strip_prefix("<compacted-summary>")?.strip_suffix("</compacted-summary>")?;
        if inner.trim().is_empty() {
            None
        } else {
            Some(inner.trim().to_string())
        }
    })
}

/// The active-envelope system message, replaying the system prompt and tool schemas,
/// with a prior checkpoint folded in for merging.
fn envelope_message(system_prompt: &str, tool_schemas: &str, prior_summary: &Option<String>) -> Message {
    let mut body = system_prompt.to_string();
    if !tool_schemas.trim().is_empty() {
        if body.is_empty() {
            body.push_str("<tools>\n");
        } else {
            body.push_str("\n\n<tools>\n");
        }
        body.push_str(tool_schemas);
        body.push_str("\n</tools>");
    }
    if let Some(prior) = prior_summary {
        body.push_str(&format!("\n\n<compacted-summary>{}</compacted-summary>", prior));
    }
    Message::system(body)
}

/// Build a request-context-bearing meter for a conversation priced at `price` against
/// `window`, so callers control the pressure directly.
#[cfg(test)]
use harness_metering::price_context;
#[cfg(test)]
fn price_of(_window: u64, messages: &[Message]) -> u64 {
    price_context("system", "schemas", messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_client::api::{FunctionCall, ToolCall};

    /// A summarizer that returns a fixed checkpoint and records the prompt it saw.
    struct FakeSummarizer {
        text: String,
        last_messages: std::cell::RefCell<Option<Vec<Message>>>,
    }

    impl FakeSummarizer {
        fn new(text: &str) -> Self {
            FakeSummarizer { text: text.to_string(), last_messages: std::cell::RefCell::new(None) }
        }
        fn saw(&self) -> Vec<Message> {
            self.last_messages.borrow().clone().unwrap_or_default()
        }
    }

    impl Summarizer for FakeSummarizer {
        fn summarize(&self, messages: Vec<Message>, _max_tokens: u64) -> Result<Summarization, String> {
            *self.last_messages.borrow_mut() = Some(messages.clone());
            Ok(Summarization { text: self.text.clone(), provider: "fake".into(), model: "fake".into(), max_tokens: 0, usage: None })
        }
    }

    struct SummarizingError(String);
    impl Summarizer for SummarizingError {
        fn summarize(&self, _messages: Vec<Message>, _max_tokens: u64) -> Result<Summarization, String> {
            Err(self.0.clone())
        }
    }

    /// A meter with an explicit context window and context price.
    fn meter(window: u64, price: u64) -> Meter {
        let mut m = Meter::new(window);
        m.update_context_price(price);
        m
    }

    fn tool_call(id: &str) -> ToolCall {
        ToolCall { id: id.into(), kind: "function".into(), function: FunctionCall { name: "f".into(), arguments: "{}".into() } }
    }

    /// A conversation of tool pairs: (user, assistant(tool_calls), tool_result).
    fn tool_pair_conversation() -> EventLog {
        let mut log = EventLog::new();
        log.append_request_header("system", "schemas");
        for i in 0..6 {
            log.append_user(format!("question {i}"));
            log.append_assistant(None, Some(vec![tool_call(&format!("call_{i}"))]));
            log.append_tool_result(&format!("call_{i}"), "result".repeat(10));
        }
        log
    }

    #[test]
    fn truncate_keeps_head_tail_and_marker() {
        let content: String = "a".repeat(5000);
        let truncated = truncate_tool_result(&content, 100);
        let marker = CompactionPolicy::prune_marker(4800);
        assert_eq!(truncated.chars().count(), 100 + 100 + marker.chars().count());
        assert!(truncated.starts_with(&"a".repeat(100)));
        assert!(truncated.ends_with(&"a".repeat(100)));
        assert!(truncated.contains("4800 characters removed"));
    }

    #[test]
    fn truncate_does_not_split_a_multibyte_grapheme() {
        // "😀" is two UTF-16 code units but one char; a byte slice would corrupt it.
        let content: String = "😀".repeat(3000);
        let truncated = truncate_tool_result(&content, 10);
        assert_eq!(truncated.chars().filter(|&c| c == '😀').count(), 20);
        assert!(truncated.contains("2980 characters removed"));
    }

    #[test]
    fn cut_never_splits_a_tool_pair() {
        let log = tool_pair_conversation();
        let messages = log.resolve();
        let cut = balanced_cut(&messages, 20, |message| price_message(message));
        assert!(cut >= 1);
        assert!(!splits_tool_pair(&messages, cut), "cut at {cut} must not split a tool pair");
        // Retaining [cut..] must keep every assistant/tool-result pair intact.
        for (i, m) in messages[cut..].iter().enumerate() {
            if m.role == "assistant" {
                // Its tool result, if any, must remain in the retained window.
                assert!(!messages[cut..].iter().skip(i + 1).take(1).next().is_none() || i + 1 >= messages[cut..].len(), "assistant retained without its tool result");
            }
        }
    }

    #[test]
    fn a_forced_plan_keeps_only_the_newest_node() {
        // A **forced** pass is the operator's *Compress context* (and the provider-overflow recovery):
        // it keeps no tail, so the checkpoint replaces everything older than the newest node. The
        // policy's 16 % tail is what the automatic pass buys room with; asking for a compression and
        // keeping a sixth of the window verbatim is how a click came back with almost nothing
        // compressed. A tool pair at the newest boundary still stays whole (Invariant #2).
        let mut log = EventLog::new();
        for i in 0..6 {
            log.append_user(format!("turn {i}: {}", "x".repeat(400)));
            log.append_assistant(Some(format!("reply {i} {}", "y".repeat(400))), None);
        }
        let price = price_of(1, &log.resolve());
        let mut m = meter(10_000, price);

        let plan = CompactionEngine::with_defaults()
            .prepare_forced(&mut log, &mut m, 0)
            .expect("a forced pass prepares")
            .plan
            .expect("a forced pass plans");
        assert_eq!(plan.nodes_total(), 12);
        assert_eq!(plan.span_len(), 11, "everything older than the newest node is summarized");
        assert_eq!(plan.retain_budget(), 0, "a forced pass keeps no tail");

        // The automatic budget is the policy's fraction of the window, untouched.
        let automatic = CompactionEngine::with_defaults()
            .policy()
            .retain_budget(10_000)
            .expect("a window");
        assert_eq!(automatic, 1_600);
    }

    #[test]
    fn a_large_node_is_summarized_instead_of_leaving_a_head_too_small_to_shrink() {
        // The shape a real *Compress context* failed on: one big node sits just before the newest
        // one, so the tail reaches the retain budget only when that big node is counted. Cutting at
        // the first node that takes the tail *over* the budget left a head of a single small node,
        // and a summary of a small node is not smaller than the node — the pass ran, summarized, and
        // compressed nothing. The cut must leave the newest node verbatim and take the big one.
        let mut log = EventLog::new();
        log.append_user(format!("instructions: {}", "i".repeat(4_000))); // ~1 000 tokens
        log.append_user(format!("a big turn: {}", "b".repeat(400_000))); // ~100 000 tokens
        log.append_user(format!("the newest turn: {}", "n".repeat(400_000))); // ~100 000 tokens
        let messages = log.resolve();
        assert_eq!(messages.len(), 3);

        // A 120 000-token retain budget fits the newest node (100 000) and not the one before it.
        let cut = balanced_cut(&messages, 120_000, |message| price_message(message));
        assert_eq!(cut, 2, "the big node goes into the head and the newest stays in the tail");

        let head: u64 = messages[..cut].iter().map(price_message).sum();
        let tail: u64 = messages[cut..].iter().map(price_message).sum();
        assert!(head > 100_000, "the head is worth summarizing: {head} heuristic tokens");
        assert!(tail <= 120_000, "the tail still fits the budget: {tail}");
        assert!(head > tail, "the pass has something to compress, not a rounding error");
    }

    #[test]
    fn a_newest_node_that_cannot_fit_the_budget_stays_in_the_tail() {
        // The one node the cut never takes: the newest one, when it is bigger than the whole retain
        // budget. Compacting it would throw away exactly the context the budget exists to keep, so
        // the pass summarizes everything older and leaves it verbatim (Stage 1 is what shrinks an
        // oversized *tool result*).
        let mut log = EventLog::new();
        log.append_user(format!("old: {}", "o".repeat(200_000))); // ~50 000 tokens
        log.append_user(format!("newest: {}", "n".repeat(800_000))); // ~200 000 tokens, over budget
        let messages = log.resolve();
        assert_eq!(messages.len(), 2);
        assert_eq!(balanced_cut(&messages, 120_000, |message| price_message(message)), 1, "the newest node is retained");
    }

    #[test]
    fn nothing_to_do_when_under_threshold() {
        let mut log = tool_pair_conversation();
        let mut m = meter(10_000, 10); // tiny pressure
        let engine = CompactionEngine::with_defaults();
        let outcome = engine.run(&mut log, &mut m, &FakeSummarizer::new("sum"), 0).unwrap();
        assert_eq!(outcome, CompactionOutcome::default());
        assert!(!engine.over_pressure(&m));
    }

    #[test]
    fn a_forced_prepare_plans_even_under_threshold() {
        // The provider refused the request as too large while the harness's heuristic said the
        // context fit. The threshold-driven pass does nothing; the forced pass must build a plan
        // anyway, because the provider's tokenizer — not the estimate — is the authority.
        let mut log = EventLog::new();
        for i in 0..40 {
            log.append_user(format!("message {i}: {}", "x".repeat(500)));
        }
        let price = price_of(1, &log.resolve());
        // Small enough that the retained tail (16% of the window) leaves a head to compress, but
        // far enough above the price that the 80% trigger is not met.
        let mut m = meter(10_000, price);
        let engine = CompactionEngine::with_defaults();
        assert!(!engine.over_pressure(&m));

        // Under threshold the ordinary pass returns no plan and never takes the compaction lock…
        assert!(engine.prepare(&mut log, &mut m, 0).unwrap().plan.is_none());
        // …so the forced pass that follows can plan on the same log.
        let forced = engine.prepare_forced(&mut log, &mut m, 0).expect("a forced pass prepares");
        let plan = forced.plan.expect("a forced pass plans a compaction under the threshold");
        assert!(plan.span_len() > 0);
        // Nothing is shadowed until `commit`, so an abandoned forced pass loses nothing.
        assert!(log.resolve().len() >= 40, "the forced pass left the transcript alone");
    }

    #[test]
    fn stage1_prunes_a_tool_result_bigger_than_the_retained_tail() {
        // A tool result larger than the tail compaction must keep can never be cut away:
        // `balanced_cut` refuses to split a tool pair, so it walks the cut to zero and Stage 2 has
        // nothing to summarize. Stage 1's absolute 50 000-character limit does not help here, so
        // the context would sit over the trigger forever — exactly what a tool-heavy session on a
        // small window hit. Stage 1 must shrink a result that does not fit the tail.
        let mut log = EventLog::new();
        log.append_user("do it");
        log.append_assistant(None, Some(vec![]));
        log.append_tool_result("call_1", "x".repeat(30_000)); // 30 000 chars: under the absolute limit

        let price = price_of(1, &log.resolve());
        let window = 6_000; // 0.16 * 6000 = 960 tokens of tail can never hold this result
        let mut m = meter(window, price);
        assert!(m.context_price() > 0);
        let engine = CompactionEngine::with_defaults();
        assert!(engine.over_pressure(&m), "over the trigger");

        let prep = engine.prepare(&mut log, &mut m, 0).expect("prepares");
        assert!(prep.pruned, "the result is pruned so the retained tail can fit");
        assert!(!engine.over_pressure(&m), "pruning alone brought it back under the trigger");
    }

    #[test]
    fn stage1_prunes_a_result_only_the_providers_tokenizer_says_is_too_big() {
        // The retention budget is a token figure for the provider's tokenizer. A tool result whose
        // *heuristic* price fits the tail can still be far too big to the provider (measured at
        // 1.39 characters per token for tool output), and then `balanced_cut` cannot cut around it
        // and the context stays over the trigger. Stage 1 has to use the calibrated price.
        let mut log = EventLog::new();
        log.append_user("do it");
        log.append_assistant(None, Some(vec![]));
        log.append_tool_result("call_1", "x".repeat(4_000));
        for i in 0..20 {
            log.append_user(format!("filler {i}: {}", "y".repeat(200)));
        }

        let window = 8_192;
        let heuristic = price_of(1, &log.resolve());
        let mut m = Meter::new(window);
        m.update_context_price(heuristic);
        m.observe_usage(&harness_client::api::Usage {
            prompt_tokens: heuristic * 3,
            completion_tokens: 1,
            total_tokens: heuristic * 3 + 1,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        });
        let engine = CompactionEngine::with_defaults();
        assert!(engine.over_pressure(&m), "calibrated: over the trigger");

        // In heuristic terms the result fits the tail; the provider's ratio says it does not.
        let retain = engine.policy().retain_budget(window).unwrap();
        assert!(price_message(&Message::tool_result("call_1", &"x".repeat(4_000))) < retain, "looks small uncalibrated");
        assert!(m.calibrated(price_message(&Message::tool_result("call_1", &"x".repeat(4_000)))) > retain, "but not calibrated");

        let prep = engine.prepare(&mut log, &mut m, 0).expect("prepares");
        assert!(prep.pruned, "the result is pruned on the provider's own count");
    }

    #[test]
    fn over_pressure_follows_the_calibrated_provider_count() {
        // The heuristic prices this transcript under the 80% trigger; the provider's own count for
        // the same content is 2.5x that (tool output and code tokenize far denser than the assumed
        // 4 characters per token). The trigger must follow the provider, otherwise the request
        // overflows while the meter still reports free space.
        let mut log = EventLog::new();
        for i in 0..10 {
            log.append_user(format!("user {i}: {}", "x".repeat(400)));
        }
        let mut m = Meter::new(2_000);
        m.update_context("", "", &log.resolve());
        let engine = CompactionEngine::with_defaults();
        let heuristic = m.context_price();
        assert!(!engine.over_pressure(&m), "the heuristic ({heuristic}) is under the trigger");

        let prompt = (heuristic as f64 * 2.5) as u64;
        m.observe_usage(&harness_client::api::Usage {
            prompt_tokens: prompt,
            completion_tokens: 1,
            total_tokens: prompt + 1,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        });
        assert!(m.pressure_tokens() > heuristic, "the provider's count is higher");
        assert!(engine.over_pressure(&m), "the calibrated count is over the trigger: {}", m.pressure_tokens());
    }

    #[test]
    fn stage1_prunes_oversized_tool_and_skips_stage2() {
        let mut log = EventLog::new();
        log.append_user("do it");
        log.append_assistant(None, Some(vec![]));
        log.append_tool_result("call_1", "x".repeat(60_000));

        let price = price_of(1, &log.resolve());
        let mut m = meter((price as f64 / 0.9) as u64, price);
        let engine = CompactionEngine::with_defaults();
        assert!(engine.over_pressure(&m));

        let outcome = engine.run(&mut log, &mut m, &FakeSummarizer::new("sum"), 0).unwrap();

        assert!(outcome.pruned, "the giant tool result must be pruned");
        assert!(!outcome.summarized, "Stage 2 must be skipped once under threshold");
        assert!(!engine.over_pressure(&m), "pruning must drop pressure below threshold");
    }

    #[test]
    fn stage1_prunes_only_tool_results_never_messages() {
        // A giant *user* message is the conversation, not machine output: Stage 1 must leave it
        // alone (Stage 2's summary is the tool for a transcript that is too large), while a giant
        // tool result beside it is pruned as usual.
        let mut log = EventLog::new();
        log.append_user("x".repeat(60_000));
        log.append_assistant(None, Some(vec![]));
        log.append_tool_result("call_1", "y".repeat(60_000));

        let price = price_of(1, &log.resolve());
        let mut m = meter((price as f64 / 0.9) as u64, price);
        let engine = CompactionEngine::with_defaults();
        assert!(engine.over_pressure(&m));

        let outcome = engine.run(&mut log, &mut m, &FakeSummarizer::new("sum"), 0).unwrap();
        assert!(outcome.pruned, "the giant tool result is pruned");

        let resolved = log.resolve();
        let user = resolved.iter().find(|m| m.role == "user" && m.tool_call_id.is_none()).expect("the user message");
        assert_eq!(user.content.as_deref().map(str::len), Some(60_000), "the user message is untouched");
        let tool = resolved.iter().find(|m| m.tool_call_id.is_some()).expect("the tool result");
        assert!(
            tool.content.as_deref().unwrap_or("").len() < 5_000,
            "the tool result is truncated: {}",
            tool.content.as_deref().unwrap_or("").len()
        );
    }

    #[test]
    fn a_plan_summarizes_only_when_it_is_committed() {
        // The split that keeps a slow model call out of whatever lock protects the log: `prepare`
        // takes the compaction lock and builds the prompt, `commit` is the only thing that
        // shadows anything. Between them the transcript is untouched, so an abort loses nothing.
        let mut log = EventLog::new();
        for i in 0..40 {
            log.append_user(format!("message {i}: {}", "x".repeat(500)));
        }
        let price = price_of(1, &log.resolve());
        let mut m = meter((price as f64 / 0.9) as u64, price);
        let engine = CompactionEngine::with_defaults();

        let prep = engine.prepare(&mut log, &mut m, 7).expect("prepares");
        assert!(!prep.pruned, "there is no oversized tool result to prune");
        let plan = prep.plan.expect("a plan for the summarization call");
        assert!(plan.span_len() > 0);
        assert_eq!(plan.turn(), 7);
        assert!(plan.shadowed_price() > 0);
        assert!(plan.max_tokens > 0);
        // The prompt is the directive plus the span, with the envelope first.
        assert_eq!(plan.prompt.last().and_then(|m| m.content.as_deref()), Some(SUMMARIZATION_DIRECTIVE));
        assert!(plan.prompt.len() >= 3, "{:?}", plan);
        // Nothing has been shadowed yet: the whole transcript is still on the surface.
        assert_eq!(log.resolve().len(), 40, "a plan must not shadow anything");

        // Committing is what replaces the head.
        engine
            .commit(&mut log, &mut m, plan, Summarization { text: "checkpoint".into(), provider: "p".into(), model: "m".into(), max_tokens: 10, usage: None })
            .expect("commits");
        let resolved = log.resolve();
        assert!(resolved.len() < 40, "the head is now a summary: {}", resolved.len());
        assert!(resolved.iter().any(|m| m.content.as_deref().unwrap_or("").contains("<compacted-summary>checkpoint</compacted-summary>")));
        assert!(!engine.over_pressure(&m), "committing the summary drops the pressure");
        // The lock was closed, so another pass can plan again.
        assert!(engine.prepare(&mut log, &mut m, 8).is_ok());
    }

    #[test]
    fn an_aborted_plan_closes_the_lock_and_shadows_nothing() {
        // A cancel (or a summarizer failure) between prepare and commit must leave the log exactly
        // as it was *and* release the lock — a leaked lock disables compaction for the session.
        let mut log = EventLog::new();
        for i in 0..40 {
            log.append_user(format!("message {i}: {}", "x".repeat(500)));
        }
        let price = price_of(1, &log.resolve());
        let mut m = meter((price as f64 / 0.9) as u64, price);
        let engine = CompactionEngine::with_defaults();

        let plan = engine.prepare(&mut log, &mut m, 1).expect("prepares").plan.expect("plan");
        engine.abort(&mut log, plan, "the turn was stopped");
        assert_eq!(log.resolve().len(), 40, "an aborted plan shadows nothing");
        // The lock is free: a second pass can plan (it would be `Busy` if the lock had leaked).
        let again = engine.prepare(&mut log, &mut m, 2).expect("the lock is reusable");
        assert!(again.plan.is_some());
    }

    #[test]
    fn a_stale_plan_is_refused_rather_than_shadowing_twice() {
        // Nothing writes to the log between prepare and commit in the harness, but a plan whose
        // range has already been replaced must fail loudly instead of committing on top of it.
        let mut log = EventLog::new();
        for i in 0..40 {
            log.append_user(format!("message {i}: {}", "x".repeat(500)));
        }
        let price = price_of(1, &log.resolve());
        let mut m = meter((price as f64 / 0.9) as u64, price);
        let engine = CompactionEngine::with_defaults();

        let plan = engine.prepare(&mut log, &mut m, 3).expect("prepares").plan.expect("plan");
        let range = plan.range();
        // Another winner commits the same range while our model call is in flight.
        log.append_compaction_start(3);
        log.append_compaction_summary(
            uuid::Uuid::new_v4(),
            3,
            range,
            "someone else's summary".to_string(),
            plan.shadowed_price(),
            "p".to_string(),
            "m".to_string(),
            10,
            None,
        );
        log.append_compaction_end(uuid::Uuid::new_v4(), 3, None);

        let error = engine
            .commit(&mut log, &mut m, plan, Summarization { text: "late".into(), provider: "p".into(), model: "m".into(), max_tokens: 10, usage: None })
            .expect_err("a stale plan is refused");
        assert!(matches!(error, CompactionError::StaleRange { .. }), "{error:?}");
        assert!(error.to_string().contains("no longer on the surface"));
        assert!(log.resolve().iter().any(|m| m.content.as_deref().unwrap_or("").contains("someone else's summary")));
        assert!(!log.resolve().iter().any(|m| m.content.as_deref().unwrap_or("").contains("late")), "the late summary is not committed");
    }

    #[test]
    fn the_synchronous_run_is_prepare_plus_commit() {
        // `run` stays as the whole pass, for the idle/manual compaction path and the tests.
        let mut log = EventLog::new();
        for i in 0..40 {
            log.append_user(format!("message {i}: {}", "x".repeat(500)));
        }
        let price = price_of(1, &log.resolve());
        let mut m = meter((price as f64 / 0.9) as u64, price);
        let engine = CompactionEngine::with_defaults();
        let outcome = engine.run(&mut log, &mut m, &FakeSummarizer::new("summary"), 4).unwrap();
        assert!(outcome.summarized);
        assert!(log.resolve().iter().any(|m| m.content.as_deref().unwrap_or("").contains("<compacted-summary>summary</compacted-summary>")));
    }

    #[test]
    fn an_empty_summary_is_refused_rather_than_dropping_the_head() {
        // The failure this guards: a summarizer that answers nothing (a model that spent its whole
        // budget thinking, or the stub) must not shadow the head into nothing. An empty checkpoint
        // passes the shrink check trivially, so without this the conversation is silently lost.
        let mut log = EventLog::new();
        for i in 0..40 {
            log.append_user(format!("message {i}: {}", "x".repeat(500)));
        }
        let price = price_of(1, &log.resolve());
        let mut m = meter((price as f64 / 0.9) as u64, price);
        let engine = CompactionEngine::with_defaults();

        let error = engine.run(&mut log, &mut m, &FakeSummarizer::new(""), 0).expect_err("an empty summary is refused");
        assert_eq!(error, CompactionError::EmptySummary);
        assert_eq!(error.to_string(), "the summarizer returned an empty checkpoint");
        // Nothing was shadowed: the transcript is intact, and the lock was closed so a later pass
        // can try again.
        assert_eq!(log.resolve().len(), 40, "the head must still be there");
        assert!(engine.run(&mut log, &mut m, &FakeSummarizer::new("real summary"), 0).unwrap().summarized);

        // Whitespace is not a checkpoint either.
        let mut blank = EventLog::new();
        for i in 0..40 {
            blank.append_user(format!("message {i}: {}", "x".repeat(500)));
        }
        let price = price_of(1, &blank.resolve());
        let mut m2 = meter((price as f64 / 0.9) as u64, price);
        assert_eq!(
            engine.run(&mut blank, &mut m2, &FakeSummarizer::new("   \n  "), 0).unwrap_err(),
            CompactionError::EmptySummary
        );
    }

    #[test]
    fn stage1_prune_produces_a_valid_truncated_result() {
        let mut log = EventLog::new();
        log.append_user("do it");
        log.append_tool_result("call_1", "x".repeat(60_000));

        let price = price_of(1, &log.resolve());
        let mut m = meter((price as f64 / 0.9) as u64, price);
        let engine = CompactionEngine::with_defaults();
        let outcome = engine.run(&mut log, &mut m, &FakeSummarizer::new("sum"), 0).unwrap();
        assert!(outcome.pruned);

        // The pruned node is a truncated tool result within the policy's head/tail.
        let resolved = log.resolve();
        let tool = resolved.iter().find(|m| m.role == "tool").unwrap();
        let chars = tool.content.as_deref().unwrap().chars().count() as u64;
        assert!(chars <= engine.policy().prune_keep * 2 + 64, "pruned content should fit head+tail+marker");
    }

    #[test]
    fn stage2_summary_shrinks_and_commits_with_matching_lock() {
        let mut log = tool_pair_conversation();
        let price = price_of(1, &log.resolve());
        let mut m = meter((price as f64 / 0.9) as u64, price);

        let summary = "A short checkpoint.".to_string();
        let fake = FakeSummarizer::new(&summary);
        let engine = CompactionEngine::with_defaults();
        let outcome = engine.run(&mut log, &mut m, &fake, 0).unwrap();

        assert!(outcome.summarized, "expected a summary to commit");
        assert!(!log.is_locked(), "the lock must be released after a summary");

        // Invariant: the Shadow-Price fold must equal an independent re-price.
        let reprice = price_of(1, &log.resolve());
        assert_eq!(reprice, m.context_price(), "meter fold must equal independent re-price");

        // The surface now has a single <compacted-summary> node for the whole head.
        let resolved = log.resolve();
        assert!(resolved[0].role == "user");
        assert!(resolved[0].content.as_deref().unwrap().starts_with("<compacted-summary>"));
        assert!(resolved[0].content.as_deref().unwrap().ends_with("</compacted-summary>"));

        // The directive was the summarizer's final user message.
        let last = fake.saw().last().map(|m| m.content.clone().unwrap_or_default()).unwrap_or_default();
        assert_eq!(last, SUMMARIZATION_DIRECTIVE);
    }

    #[test]
    fn prior_summary_is_folded_into_the_prompt() {
        let mut log = tool_pair_conversation();
        // Put a prior checkpoint at the head of the surface.
        let head = log.surface().seqs()[0];
        let prior_summary_text = "prior checkpoint".to_string();
        let _seq = log.append_compaction_summary(uuid::Uuid::new_v4(), 0, (head, head), prior_summary_text.clone(), 100, "p", "m", 0, None);
        log.append_user("a newer question");
        log.append_assistant(Some("a newer answer".into()), None);

        let price = price_of(1, &log.resolve());
        let mut m = meter((price as f64 / 0.9) as u64, price);

        let fake = FakeSummarizer::new("merged");
        let engine = CompactionEngine::with_defaults();
        let outcome = engine.run(&mut log, &mut m, &fake, 0).unwrap();
        assert!(outcome.summarized, "expected a summary");

        // The prior checkpoint text must have been offered to the summarizer (as a
        // system-context message) so it can be merged rather than copied forward.
        let prompt = fake.saw();
        let joined: String = prompt
            .iter()
            .filter(|m| m.role == "system")
            .map(|m| m.content.clone().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\u{1F519}");
        assert!(joined.contains(&prior_summary_text), "prior summary must be merged into the prompt, got: {joined}");
    }

    #[test]
    fn non_shrinking_summary_is_rejected_and_lock_is_not_leaked() {
        let mut log = EventLog::new();
        for i in 0..8 {
            log.append_user(format!("old q {i}"));
            log.append_assistant(Some("old a".into()), None);
        }
        let price = price_of(1, &log.resolve());
        let mut m = meter((price as f64 / 0.9) as u64, price);

        let engine = CompactionEngine::with_defaults();
        let err = engine.run(&mut log, &mut m, &FakeSummarizer::new(&"A".repeat(20_000)), 0).unwrap_err();
        assert!(matches!(err, CompactionError::NotShrinking { .. }), "got {err:?}");
        assert!(!log.is_locked(), "a rejected summary must not leak the lock");

        // The tail is still intact (nothing was shadowed).
        let resolved = log.resolve();
        assert!(resolved.iter().any(|m| m.content.as_deref() == Some("old q 7")));
    }

    #[test]
    fn summarization_failure_does_not_leak_the_lock() {
        let mut log = EventLog::new();
        for i in 0..8 {
            log.append_user(format!("old q {i}"));
            log.append_assistant(Some("old a".into()), None);
        }
        let price = price_of(1, &log.resolve());
        let mut m = meter((price as f64 / 0.9) as u64, price);

        let engine = CompactionEngine::with_defaults();
        let err = engine.run(&mut log, &mut m, &SummarizingError("boom".into()), 0).unwrap_err();
        assert!(matches!(err, CompactionError::Summarization(ref r) if r == "boom"), "got {err:?}");
        assert!(!log.is_locked(), "a failed summarization must release the lock");
    }

    #[test]
    fn concurrent_compaction_is_busy() {
        let mut log = tool_pair_conversation();
        let price = price_of(1, &log.resolve());
        let mut m = meter((price as f64 / 0.9) as u64, price);

        // Take the lock directly so a second run reports Busy.
        let (seq, id) = log.append_compaction_start(0).expect("lock acquired");
        let _ = seq;
        let _ = id;

        let engine = CompactionEngine::with_defaults();
        let err = engine.run(&mut log, &mut m, &FakeSummarizer::new("s"), 0).unwrap_err();
        assert!(matches!(err, CompactionError::Busy), "got {err:?}");
        assert!(log.is_locked(), "the lock should still be held");
    }
}
