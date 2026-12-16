# Switching services in Codex and Side chat

Codex owns the conversation. For generation, EMP uses the working window in
the request, including any visible history inherited by a Side chat. It does
not read the thread or parent rollout to expand an encrypted checkpoint.
An ephemeral thread can switch services without a local database record.

- A request continuing a previous response stays on the transport continuity
  path. Native destinations retain their opaque Codex checkpoints.
- EMP can read its own portable summaries. For other destinations it omits
  unreadable native checkpoints and private reasoning. Facts present only
  in a native checkpoint are unavailable to the new service. With no visible
  input, EMP reports `opaque_replacement_unavailable`.
- Explicit messages and paired tool calls and results keep their order, even
  across a checkpoint. A lone tool record becomes historical data, not a new
  invocation or a fabricated result. Tool images remain image parts.

## Destination budget and reuse

If the projected request fits, it needs no summary. Otherwise EMP summarizes
older visible items in this window through the chosen service. A final
assistant answer before new user input separates completed work from the
active turn. A tool exchange spanning the cut moves the boundary back to its
call. If the active turn alone exceeds the budget, EMP reports the limit
instead of clipping it.

EMP caches completed summaries of older visible history in
`state/history-checkpoints.enc` using the local vault. Each entry holds a
digest, the number of covered history units and the final summary. The cache
is bounded; intermediate batches remain in memory only. An unreadable cache
is a miss. EMP never writes these summaries into Codex rollouts.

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
