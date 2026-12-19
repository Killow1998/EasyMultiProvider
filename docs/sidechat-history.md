# Switching services in Codex and Side chat

Codex owns the conversation. For generation, EMP uses the working window in
the request, including any visible history inherited by a Side chat. It does
not read the thread or parent rollout to expand an encrypted checkpoint.
An ephemeral thread can switch services without a local database record.

- Native destinations retain their opaque Codex checkpoints. On a stateful
  external Responses WebSocket, an incremental compaction request can use
  the previous response on the same connection after the usual identity
  and window checks. EMP returns a portable checkpoint, not the summary
  text as a chat reply or a synthetic ID for another continuation.
- EMP can read its own portable summaries. For other destinations it omits
  unreadable native checkpoints and private reasoning. Facts present only
  in a native checkpoint are unavailable to the new service. With no visible
  input, EMP reports `opaque_replacement_unavailable`.
- Explicit messages and paired tool calls and results keep their order, even
  across a checkpoint. A lone tool record becomes historical data, not a new
  invocation or a fabricated result. Tool images remain image parts.

## Destination budget and reuse

For compatible full Responses requests, EMP first checks the last completed
response in memory against the thread, window, model, instructions, tools and
input prefix. On a cold start it can instead use Codex's own per-response
`token_usage_record`. It reads the current thread backwards from the end
of its local rollout, up to the most recent checkpoint or session start
(with a 64 MiB read limit). It never follows a parent or sends archived
content to the destination. The checkpoint and the items covered by the
record must match the request prefix; a later tool result is new input,
even when Codex emits `token_count` after that result.

The estimate adds the new items to the reported total, not to a cumulative
session counter. An archive cannot prove an identical top-level tool list or
exact tokenization at the destination. A known live scope mismatch, different
model, rollback, missing file or unmatched prefix falls back to estimating
the current request. Native requests and incremental continuations don't
need this lookup. No extra model or token-count request is made.

If the projected request fits, it needs no summary. Otherwise EMP summarizes
older visible items in this window through the chosen service. A final
assistant answer before new user input separates completed work from the
active turn. A tool exchange spanning the cut moves the boundary back to its
call. If the active turn alone exceeds the budget, EMP reports the limit
instead of clipping it.

EMP keeps batch summaries in order and checks the whole request, including
instructions, tools and recent turns, against both the common and projected
protocol budgets. Only summaries that do not fit together need another
model call to merge them. While preparing or compacting external context,
EMP sends Codex WebSocket keepalives every 30 seconds, not extra model requests.

EMP encrypts summaries in `state/history-checkpoints.enc` using the local
vault. Final checkpoints store the prefix digest and number of covered
history units. On a handled interruption, finished batches can also be
saved by exact request digest. Successful compaction retires those batches.
Both share an 8 MiB limit on summary text. An unreadable cache is a miss.
EMP never writes these summaries into Codex rollouts.

Reuse requires the same thread, service, endpoint, deployment, configured
credentials, model, protocol, token budgets and an exact match for the
summarized prefix. Forks use their own thread IDs, not the parent ID.
A follow-up retains recent turns. When they exceed the budget, compaction
starts from the previous checkpoint plus the uncovered history.

Codex can pin a request's initial reasoning effort and send subsequent changes
as ordered `configuration_update` input items. For Native routes EMP preserves
these items. For external routes it applies the last supplied effort to the
request before window preparation, context estimation and protocol conversion.
The destination's existing effort and summary policies still apply.

## Official source references

Reviewed at `rust-v0.153.4`; the fork metadata fields also exist in `rust-v0.152.1`:

- [Side chat lifecycle and boundary](https://github.com/openai/codex/blob/rust-v0.153.4/codex-rs/tui/src/app/side.rs)
- [Side fork request](https://github.com/openai/codex/blob/rust-v0.153.4/codex-rs/tui/src/app_server_session.rs)
- [Responses fork metadata](https://github.com/openai/codex/blob/rust-v0.153.4/codex-rs/core/src/responses_metadata.rs)
- [Ephemeral app-server contract](https://github.com/openai/codex/blob/rust-v0.153.4/codex-rs/app-server/README.md#lifecycle-overview)

Codex 0.171.0 restores replacement history before replaying its suffix and
pairs client tool calls over the resulting timeline.
[Rollout reconstruction](https://github.com/openai/codex/blob/rust-v0.171.0/codex-rs/core/src/session/rollout_reconstruction.rs)
and [tool normalization](https://github.com/openai/codex/blob/rust-v0.171.0/codex-rs/core/src/context_manager/normalize.rs).

Codex pins and updates effort in [session reasoning settings](https://github.com/openai/codex/blob/rust-v0.171.0/codex-rs/core/src/session/reasoning_effort.rs).
The [request builder](https://github.com/openai/codex/blob/rust-v0.171.0/codex-rs/core/src/client.rs#L1199-L1215)
filters control items for unsupported models and deduplicates adjacent updates for supported ones.

[Codex 0.179 context accounting](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/core/src/context_manager/history.rs#L1393-L1414)
uses the last reported total plus an estimate for unreported items.
