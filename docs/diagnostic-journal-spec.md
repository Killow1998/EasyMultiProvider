# EMP Diagnostic Journal Specification

Status: normative for implementation

## Current Rust coverage

This specification describes the target; not every event below is implemented.
The current backend writes completed route observations, browser phase reports,
process start/proxy/listener events, startup reconciliation, shutdown start/result,
quota refresh/reset outcomes and catalog refresh outcomes. Catalog outcomes cover
both manual and background refresh, including cancellation and stale-source
rejection. Account/source identities in these records are run-local pseudonyms;
error fields retain fixed classes and status codes. Upstream HTTP rejections also
record `upstream_request_rejected` with the request ID, selected provider/model,
status, normalized failure reason and readable upstream message, including the
reported upstream code and parameter. Native HTTP errors also retain the
reported upstream code in the receipt's `error_code` field.
The shared `emp-router::upstream_rejection` decoder extracts `error` / `message` / `detail`, including
structured code and parameter fields. It reuses credential redaction, folds
whitespace and caps the extracted explanation at 512 characters before route
context is added. Arbitrary JSON debug fields and HTML error pages are omitted.
These receipts do not change retries or usage accounting.
Partial catalog refreshes record the count of known model descriptors retained
for the same account/backend. Claude CLI failures record their fixed error code,
HTTP status and duration, including failures before upstream forwarding.
Their request ID now links them to the enclosing request receipt.
Update failures also have separate durable phase/error receipts.

The authenticated diagnostics snapshot exposes the latest 64 catalog/metadata
checks and model-test receipts in `probes`. The existing journal supplies them in
the same bounded read as route observations, including after restart. Probe
classification runs before the conversation buffer and replay limits, so tests
cannot consume the 512 ordinary-request slots. The journal writer owns redaction
and rotation; its private `journal/replay.rs` reader owns bounded parsing and
receipt selection. Returned fields are restricted to operation, result/delivery,
fixed stage, duration, model identifier, correlation identifier and timestamp. Prompt contents and
credentials are never added. A completed test request describes transport/model
completion, not an assertion that the tested capability is supported.

Text, image and audio tests retain the normal Responses execution path. Only the
authenticated local management session can assign `X-EMP-Probe`; the observation
owner replaces caller-supplied internal markers. Their actual usage and estimated
cost stay in the existing ledger, while test calls do not become user sessions or
conversation-performance samples. A direct request-ID lookup still retrieves
their call receipt. Catalog/metadata reads do not create model usage events.
`MODEL_TEST_OPERATIONS` is the shared classification for authentication, request
receipts, usage accounting and call reports; those consumers do not keep separate
lists of model-test operation names.

Every admitted HTTP handler now has paired start/completion records, including
malformed requests, authentication rejection, socket setup/write failures and
panic unwinding. Static route names are retained; query strings, arbitrary
paths and account/model/call identifiers in paths are omitted or masked.
Buffered responses record their actual status. Stream handlers that write
directly to the socket leave the outer HTTP status unknown; model observations
retain their own terminal outcome. A handler returning is not proof of a
completed model response, and a socket write is not proof of remote execution.

External HTTP/SSE/WebSocket-open retries and protocol fallback record the
request ID, attempt, delay and fixed failure class. Native reconnect,
account-refresh and reasoning fallback record the decision, including a failed
refresh that does not retry. Retries do not add extra usage-ledger entries.
Durable call facts retain normalized `retry_after_seconds` advice and the
`delay_ms` planned for each retry. A scheduled retry can be cancelled before
dispatch; actual retry counts come from `attempts`, not the length of `retries`.
Missing values remain unknown. Recorded `output_emitted` and `tool_activity`
support checking the task before retrying; they are not client acknowledgements.
Connection admission and worker-spawn rejection, sideband command admission /
write confirmation / failure, history scan queue / start / completion, and
price-refresh start / result are also recorded. Scan records use a local command
generation and numeric counts; they omit rollout paths and conversation data.
Sideband receipts pair an opaque connection ID with the local command ID;
the final outstanding receipt is checked after the socket worker exits.

The journal buffers startup records before acquiring the service lock, so
configuration, service ownership, vault, transport and listener startup failures
have fixed classes. Worker startup failure closes request admission and
signals background workers to stop before waiting for the failure receipt.
The shutdown flow joins workers already created.
Failures before configuration-path resolution and unrecoverable process
termination cannot be covered by an initialized journal. Individual low-level
framing steps are not journal events. Listener readiness is recorded when the
listener workers start; startup reconciliation follows in the executable's
startup path, so it can appear after readiness.
Journal setup/write failure reports its I/O kind once on stderr, without a path
or arbitrary exception message. Logging failure never stops forwarding; journal
writes remain disabled for that run after failure, rather than silently claiming
that later operations were persisted.

## Request receipt contract

Responses HTTP/SSE, Compact and individual Responses WebSocket turns share a
passive request owner. It writes to the existing bounded journal; there is no
additional database, background checker or routing feedback loop for request observation.

| Event | Evidence |
| --- | --- |
| `request_started` | EMP entered a model HTTP handler or received a WebSocket text turn. The request ID is generated by EMP; a WebSocket turn also has its parent HTTP connection ID. |
| `request_phase_started` | EMP entered a named phase, with elapsed milliseconds. Phases are caller access, body parsing, route resolution, input validation, history preparation, destination preparation, and execution/relay. |
| `request_route_selected` | The selected provider/model, protocol, dialect and endpoint fingerprint, plus the client's requested effort. This is selection evidence, not proof of provider execution. |
| `model_attempt_started` | Entry into an existing router dispatch, CLI execution, or internal summary dispatch. Existing retries produce more attempts; the observer never requests them. A CLI entry is not a count of the CLI's upstream HTTP calls. |
| Existing retry and `route_observation` events | The existing execution decision and model/accounting result. Internal summaries can share a request ID; do not equate attempt counts with billable model calls. |
| `request_terminal_observed` | Aero parent requests only: the upstream terminal event was read, recorded when read. It is request evidence, not a route sample, so route replay ignores it. |
| `request_finished` | The final local receipt, including last phase, phase durations, transport, selected route, known buffered response status, and downstream write evidence. |

The HTTP entry ID is reused by the routed operation and its outbound request
header. Incoming case variants of `X-EMP-Request-ID` are replaced, preventing
two competing identifiers. Each WebSocket turn receives a fresh ID, including
turns rejected before routing. No additional upstream header is introduced.

`requested_effort` describes the input only: fixed known values are retained;
omission, JSON null, unknown text and invalid types remain distinct. It is not
an assertion about the effective model setting. No prompt, response content,
tool payload, arbitrary effort string, credential or raw error is collected.

Delivery has four states: `terminal_written`, `partial`, `write_failed`, and
`not_observed`. A terminal error can be written successfully. A successful
local socket write does not prove that the client received or processed it.
`downstream_terminal` records the kind of stream terminal written, including
pre-generated history errors, compaction and Claude responses. Buffered HTTP
leaves that stream kind unknown while recording its complete local write.
An empty cancellation response records `no_response` in the HTTP receipt and
does not count a write or change the model receipt's requested transport.
The outer HTTP status remains unknown for SSE and
WebSocket writes, as before. `requested_transport` keeps the input's delivery
preference when an early stream failure instead returns buffered HTTP; the
receipt's `transport` and `response_status` then describe that HTTP response.
Phase durations include work and writes performed
in the phase; `execute_and_relay` is not a provider-only latency measurement.

Upstream completion and downstream delivery are intentionally independent. A
failed terminal write does not erase upstream token usage, create a second
accounting record, change eligibility, or cause a retry. A partial receipt does
not guess whether missing evidence was caused by cancellation, process death,
or an upstream failure; correlate the known model/cancellation records.

Receipts finish on normal return, early return and panic unwinding. Abrupt
process termination may leave only a start/phase record; journal rotation or
write failure can also leave gaps. These gaps are not proof that execution did
not happen. Resource cleanup continues to belong to existing lifecycle owners;
a receipt does not certify that a child process or socket has been reclaimed.

Acceptance uses loopback servers and temporary configuration. Contract tests
cover complete/compact correlation, replaced caller IDs, early WebSocket
rejection followed by a successful turn, successful and interrupted SSE,
existing retry counts, an upstream terminal followed by a failing downstream
write, privacy and forwarding with an unavailable journal. Existing native,
Claude, cancellation and stream contracts verify that transport behavior is
preserved. No live-provider or desktop acceptance is implied by these fixtures.

## Native continuation receipts

Native prefill treats the App's `agent.codex_apps_open_page` and selected-page
part outputs without `call_id` as injected context, not unpaired client tools.
They stay unchanged in the ordered input batches. Other unknown/unpaired tool
outputs still decline batching. This avoids silently sending a whole large
history when those App context records are present.

Each WebSocket turn that reaches history preparation adds one
`native_continuation` object to `request_finished`. Join by `(run_id, request_id)`;
do not add start, outcome and final receipts as separate transmitted requests.
No raw prior response, credential, account identity, URL or input content enters
this object. The reason is a bounded enum: `unsupported_dialect`, `scope_mismatch`,
`route_mismatch`, `identity_mismatch`, `prior_response_mismatch`,
`upstream_disconnected`, `upstream_recovery_required`,
`incremental_fallback_unavailable`, `prefill_rejected`, or
`prefill_invalid_response`. `upstream_recovery_required` requires an actual
upstream `previous_response_not_found` event. A local pre-event disconnect is
classified separately.

The receipt records prior presence, local prior/connection availability and
scope/route/identity comparisons; unavailable comparisons are null. Connection
attempts/openings, observed handshake status, actual reuse, peer close code,
HTTP fallback and generation-free prefill counts come from their event points.
A matching route rejected before dispatch is not a reused connection. Legacy
route observations with no reuse measurement now retain null instead of false.

When a new upstream WebSocket connection is attempted, `upstream_handshake`
records elapsed milliseconds for setup, direct or proxy TCP, proxy TLS, proxy
CONNECT, target TLS and HTTP Upgrade. A null timing means that stage did not
run. On failure, `failed_stage` and `failure_kind` identify where and how it
failed. `failure_http_status` records an HTTP rejection of the upgrade only,
not a proxy tunnel refusal or a locally generated 502.

`downstream_decoded_bytes` is the received text message's UTF-8 length.
`upstream_decoded_bytes_sent/received` and `upstream_encoded_bytes_sent/received`
measure complete WebSocket text payloads before/after permessage-deflate.
`byte_scope=websocket_text_payload` excludes control frames, framing,
handshakes, HTTP fallback, TLS, proxies and IP overhead. Compression reflects the
negotiated connection; the client compresses each sent text message when enabled.
Partial writes/frame errors and unobserved transport paths stay null.
Prefill bytes are a subset of the sent total, not an extra amount to add.
These metrics are not FakeAI counters or billable VPS bytes.

When available, `request_bytes_by_kind` breaks the decoded upload down into
`images`, `encrypted_content`, `tool_definitions`, `tool_inputs`, `tool_outputs`,
`messages` and `other`. These byte counts are not additional traffic.
`upstream_close_phase` distinguishes `before_upload`, `during_upload`,
`awaiting_response_event` and `after_response_event`. Control messages are
counted separately by type; `peer_close_has_reason` reports only whether a
reason was present, not the reason text. A close phase does not establish
why a peer closed the connection.

When Codex reports a composer prediction or side chat, `call_purpose` is
`composer_predictions` or `sidechat` and `call_purpose_source` is
`codex_turn_metadata`. Unclassified calls retain `unknown` and `not_provided`.

At request start, the existing 512-record in-memory ring can link a native full
request to the latest prior rejection within 60 seconds, only when run-local
thread, session and turn references, provider and model all match. Its final
route observation carries `continuation_recovery_from`, an EMP request ID;
neither prior response IDs nor raw client identities are recorded. Missing
anchors, evicted evidence or other intervening outcomes produce no link. The
diagnostic snapshot's `continuation_recovery` reports deduplicated request count,
measured count and `request_json_bytes` with scope `normalized_request_json`.
That byte count uses the existing normalized request serializer, not exact
received or encoded bytes. These are bounded metadata correlations, not proof
that the two request bodies contain identical history; they cannot establish
lifetime totals across process restarts or rotated-away logs.

## History failure diagnosis

Local history preparation and destination-compaction rejections in Responses
HTTP/SSE, Compact and Responses WebSocket emit `history_reconstruction_failed`
before the downstream error write. It records the EMP request ID, optional
connection ID, actual request phase, elapsed milliseconds, category and a fixed
reason code. `request_finished.history_failure` retains the same phase, category
and reason even when the client write fails. The failure receipt is evidence of
a local rejection, not proof that an error reached the client or that no earlier
internal summary call occurred.

| Category | Examples / failed responsibility |
| --- | --- |
| `anchor` | Missing task/turn identity, conflicting metadata, unmatched turn. |
| `storage` | Missing database/task/file, unreadable or changed source, unsafe source location. |
| `replay` | Invalid record JSON/compression, missing or regressing ordinal, incompatible history mode. |
| `lineage` | Fork parent cycle, ambiguous parent source, truncated inherited prefix. |
| `checkpoint` | Missing/ambiguous checkpoint match, missing boundary/summary, invalid replacement, corrupt portable checkpoint. |
| `projection` | Invalid projected request or tool record without a call ID. |
| `destination_compaction` | Invalid budget/protocol, summary call/output failure, non-converging reduction, result still over budget. |
| `unknown` | Unrecognized reason, recorded only as `history_reason_unknown`. |

`emp-context` owns this vocabulary. API error details add `category` and keep the
specific `reason`; the client-visible `message` includes both and category-specific
guidance so clients that display only text still expose the cause. Existing HTTP
409 and streaming `response.failed` / `invalid_prompt` contracts are preserved.
Only allowlisted codes enter messages and receipts; arbitrary error text is not
made safe merely by stripping punctuation. No record, summary, checkpoint value,
tool payload, source path or request metadata is logged by this observer.

Previously shared codes are refined without changing the rejection conditions:

- `portable_checkpoint_invalid`: invalid Base64 becomes
  `portable_checkpoint_encoding_invalid`, invalid UTF-8 becomes
  `portable_checkpoint_utf8_invalid`, and blank text becomes
  `portable_checkpoint_empty`. Missing tool IDs become `tool_call_identity_missing`.
- `history_compaction_failed`: invalid budget, invalid projected input, missing or
  invalid destination protocol, an oversized reduce unit, non-converging reduction,
  missing summary result and a final result over budget now have separate codes.
- `summary_call_failed`: local request-ID creation and missing usable output become
  `summary_request_id_failed` and `summary_output_missing`. Actual router/CLI failures
  keep their existing error contracts and model observations.

Normal `previous_response_not_found` full-request fallback is not a history failure
and cannot inherit a prior WebSocket turn's receipt. Classification is passive: it
does not change history selection, retry, eligibility, context limits or accounting.
Native/external router failures and explicit upstream compaction errors continue to
use their existing transport error contracts; this receipt covers local
`HistoryError` / `DestinationPrepareError::History` rejections.

Synthetic acceptance covers the four API paths, identical wire/log reasons, zero
model attempts for preparation rejection, per-turn isolation, failed downstream
writes, unknown-reason privacy and disabled-journal behavior. These are local
fixtures, not live-provider or desktop acceptance.

## Management operation receipts

Account import/delete, migration import/export, settings/context preferences, provider discovery/metadata,
local/subscription catalog refresh, explicit quota read/reset, integration
commands and quit preparation now produce `operation_started`,
`operation_stage_started`, `operation_stage_finished` and `operation_finished`.
They share an operation ID and, for HTTP callers, the connection owner's trusted
request ID. Direct service calls have a null HTTP parent. No incoming correlation
header is trusted. Existing HTTP receipts independently record response status
and local write failure.

Fields use fixed operation/stage/fact names, run-local pseudonymous subjects,
numeric generations and tri-state `checks`: true means the stated comparison
matched, false means it did not, null means unobserved. Absent checks were not
reached. `outcome=completed` means the existing command contract returned
success, not that all effects are verified. Runtime comparison uses only the
existing observation actually performed by that command; a previous live snapshot
is not promoted into a fresh check. The client effect remains unknown.
For example, a preference can be saved before catalog publication fails; an
explicit quota reset can return a valid `no_credit` outcome; a successful reset
can be followed by a failed read without causing a second reset. These facts
must not be flattened into a single success flag.

The observer owns no business state and cannot retry, select, gate or probe.
It returns each stage's result unchanged, emits a final record on normal/early
return or panic unwinding, and tolerates an unavailable journal. Stage durations
include the existing operation's waits. Abrupt termination and log loss can
leave partial evidence. No body, credential, config snapshot, path or arbitrary
error is accepted by the receipt API.

Existing background catalog receipts now include source generation; generated
catalog publication has a separate `catalog_publication` success/failure event.
A request to the coalescing catalog worker does not identify a one-to-one job or
prove that worker completion occurred. Configuration receipts retain the usage
scan command ID for correlation with existing worker records. Full ownership
and scope are in [Backend workflows](backend-workflows.md).

## Objective

EMP persists a bounded, structured diagnostic journal so a later bug report can
be reconstructed from local evidence instead of relying on the user's memory or
conversation transcript. Python's standard library is sufficient; this feature
must not add a glog or other logging dependency.

The journal is diagnostic metadata, not conversation history. It must never
store prompts, assistant content, tool arguments/results, images, uploaded
files, HTTP bodies, headers, cookies, credentials, or complete upstream error
bodies.

## Storage and lifecycle

- A `serve` invocation creates one logical run with a random run ID.
- Default location: `<config directory>/state/logs/`.
- The service owns `state/`, including `logs/`, under `state/service.lock`.
  The journal writer derives its directory from the resolved lock path and
  drains buffered startup events in enqueue order after acquiring the lock.
  Flushes and observation reads before attachment leave the buffer intact.
  If startup fails without the lock, the summaries go to stderr with the same
  field redaction, leaving `logs/` untouched.
- The lock covers the final write attempt and file close. On exit the service
  closes exit callbacks, waits for the journal confirmation, then releases the
  lock. Write failures are counted in the existing stderr loss summary. Consult
  that summary if `shutdown_complete` is missing, since the exit flow can finish
  even when that record could not be written.
- Recovery holds the same lock while moving state during reset. Whole-directory
  CLI migration remains a separate path.
- Files use UTF-8 JSON Lines and a stable `emp-<UTC>-<pid>-<run>-pNNN.jsonl`
  naming scheme. Multiple parts still belong to one startup run.
- Directory permissions are private where the operating system supports POSIX
  modes: `0700` directory and `0600` files.
- Reject or disable journal writes through symlinked directories/files. Journal
  setup failure must be visible on stderr but must not stop EMP from serving.
- Each part is bounded to 2 MiB. The whole managed log directory is bounded to
  10 MiB. After every rotation and whenever the total exceeds the budget,
  delete the oldest matching regular log parts until the budget is restored.
- Never delete non-matching files, symlinks, directories, or the active part.
- A single bounded record may cause only a small temporary overshoot. Keep the
  newest evidence when pruning.
- Flush every accepted record; close cleanly during normal, SIGTERM, and Ctrl-C
  shutdown. Do not call `fsync` per record.

## Record contract

Every line is one JSON object containing:

- UTC timestamp;
- monotonically increasing sequence within the run;
- run ID;
- level (`debug`, `info`, `warning`, `error`);
- stable event name;
- bounded structured fields.

Records are capped at 16 KiB. Strings and collections are bounded before
serialization. The writer is thread-safe and produces valid individual JSONL
records under the server's bounded concurrency.

## Mandatory events

Lifecycle:

- `process_start`: EMP/Python version, platform family, PID, configured host and
  port, and counts of accounts/providers/models. Do not record username,
  hostname, environment contents, or an absolute config path.
- `proxy_selected`: only `environment`, `system`, or `direct`; never proxy URL.
- `startup_reconcile`: action/state/relation/conflict codes and duration.
- `service_listening`: local host and effective port; never bootstrap/session
  tokens.
- `shutdown_start` and `shutdown_complete`: reason and restore result.
- `startup_failure` / `internal_error`: operation stage, exception class, and a
  bounded stack-frame list without locals or source-line text. Do not persist an
  arbitrary exception message.

HTTP management surface:

- one random correlation ID joins a request-start record with its terminal
  method, query-free path, status, request byte count, and duration record;
- dynamic account path segments are replaced by the constant `{account}`;
- no request/response body and no client headers;
- unexpected handler errors include only stage/path/exception class.

Routing and reliability:

- `history_phase` joins preparation, visible-history reading/projection, destination
  compaction, each map/reduce summary call, and summary extraction by `request_id`.
  Include stage/result, duration, item counts, context budget and compaction metrics;
  distinguish an upstream call failure from a missing usable summary. The optional
  `turn_ref` is pseudonymous. No summary text or opaque checkpoint is logged.
- `request_failure` retains the normalized error class/reason and bounded exception
  chain even when a route observation was already emitted or a lazy stream fails.
  Causes include numeric HTTP/OS/TLS verification codes, fixed SSL reason codes, and
  sent/received WebSocket close codes plus `peer_initiated_close` when the library
  establishes their order. Do not record arbitrary close reasons. Include
  at most six basename/line/function frames per cause, without exception messages,
  locals, source lines, full paths, or credentials.
- persist the already-normalized `ObservationRing` record for each route;
- assign each observation a random content-free ID so disk/in-memory copies can
  be joined without collapsing distinct calls that share a timestamp;
- provider/model safe IDs, endpoint fingerprint, deployment identity;
- selected/resolved protocol, dialect, transport and fallback/retry decision;
- HTTP status/error class, duration and request/response byte counts;
- content-free performance facts: TTFT, upstream first-token time, generation
  duration, output-token count, TPS, local preparation time, and requested
  standard/Fast mode when available;
- stream terminal observation, close code, output/tool activity and recovery;
- context estimate/limit/reserve/confidence/source and allow/warn/block result;
- never persist the original request, SSE events, WebSocket frames, response
  text, image URLs/base64, or tool payloads.
- record content-free downstream/upstream WebSocket phases so an in-flight hang
  can be located before a terminal route observation exists: local upgrade,
  client message, upstream handshake, send, first event, terminal, and close.
- accept only fixed browser integration phase/failure classes from the
  authenticated local UI; never accept an exception message, stack, URL, DOM
  content, or arbitrary browser field.

Performance schema 5 records `first_content_ms` from EMP dispatch to the first
nonempty text, refusal or tool-argument delta. Reports use this as TTFT; empty
items and reasoning do not count. `generation_ms` spans the first-to-last such
delta, and `generation_tokens_per_second` divides output tokens minus reported
reasoning tokens by that interval. Missing reasoning usage is treated as zero.
Only successful streams with an interval of at least 100 ms and no retry contribute
a generation rate; buffered output and short coalesced bursts remain unknown.
Each raw event is observed once. The read projection also excludes historical
sub-100-ms generation rates from details, averages and trends without rewriting
the stored receipts. This is an observation-quality rule, not a maximum TPS cap.
Terminal-event waiting is excluded. `tokens_per_second` retains the whole-call
rate, including reasoning, preparation and retry waits, for call details and old
consumers. Report summaries, model groups and time buckets expose the generation
rate under their existing `tokens_per_second` aggregate key; raw records retain
both fields. Old whole-call rates never fill a missing generation sample.

Timings are collected before protocol projection without retaining output
content. Chunk batching means this is an observed delivery estimate, not a GPU
measurement or proof that EMP caused a slowdown. The first-visible-token and
generation-interval distinction follows the [Codex Radar methodology](https://codexradar.com/en/).

Call details additionally expose `turn_tool_ms`, resolved read-only from local
Codex `item_completed` records with explicit start/end timestamps and matching
thread/turn identities. This is a whole-turn value, repeated on that turn's call
details, not part of each model request's duration. Concurrent tool intervals are
unioned rather than summed; missing or invalid timestamps remain unavailable.
The reader uses the existing thread index and containment checks, caches only
numeric intervals, and bounds each read to the last 8 MiB, 16 sessions and 128
turns per file. A turn without its start inside that window is unavailable.
Remote-client histories, compressed files and unsupported client records are not
estimated from gaps between requests. No tool arguments or output reach reports.

Low-frequency management operations should record only outcome metadata:

- model discovery: provider safe ID, discovered/selected/added/hidden counts,
  duration and result class;
- catalog refresh: visible model count and result;
- integration enable/restore/reload: resulting state/relation/conflict codes;
- account import/delete/quota refresh: an irreversible hash of account ID,
  operation result and duration; never email, account ID, auth JSON or quota
  token;
- migration import/export: success/failure and item counts only; never password
  or bundle content.

## Safety boundary

All callers pass structured fields through one journal API. The API must drop
explicitly forbidden keys (`authorization`, `cookie`, `headers`, `body`,
`request`, `response`, `prompt`, `content`, `input`, `output`, `api_key`,
`token`, `bootstrap`, `session`, `password`, and credential/auth payloads) and
redact credential-shaped fragments in string values. Token-count field names
such as `estimated_tokens` are allowed because they contain numeric metrics,
not credentials.

The journal must be best-effort and fail closed: formatting, pruning, file, or
callback errors never affect routing. At most one concise stderr warning is
emitted for a disabled journal.

## Integration shape

- Implement the bounded writer in a dedicated module, not inside the HTTP
  handler.
- `serve()` owns journal creation and shutdown.
- `AppState` accepts an optional journal and defaults to a no-op journal in
  tests/embedded use, so constructing `AppState` never creates files.
- `ObservationRing` accepts an optional sink callback and emits only its final
  normalized record to the journal, outside its lock.
- HTTP access and lifecycle events use the same journal instance.
- Startup prints `Diagnostic log: <path>` after successful journal creation.
  It must not print or log the bootstrap/session secret.
- The authenticated diagnostics endpoint revalidates recent route records from
  managed log parts, aggregates at most 512 across runs, and returns only safe
  health/model summaries plus the latest 64 normalized request facts. It never
  returns raw JSONL records or conversation content.
- Speed summaries use at most the latest 20 successful samples per model and
  speed mode within seven days, plus the preceding 20-sample comparison window.
  The retained route history remains cross-run and bounded independently.

## Current-checkout implementation map

The server integration for this checkout is intentionally narrow:

- `serve()` resolves the effective EMP config file first, creates the journal
  from that file's parent directory, and owns the journal until the final
  shutdown record has been flushed. Journal creation happens early enough to
  capture master-key, config-load, listener-bind, and startup-reconcile
  failures. The exception is re-raised after a safe `startup_failure` record;
  logging must never change existing startup failure semantics.
- `AppState(..., journal=None)` stores a `NullJournal` by default. When a real
  journal is supplied and no custom diagnostics ring is supplied, AppState
  creates `ObservationRing(sink=...)`. Existing direct AppState construction
  therefore remains filesystem-free.
- `ObservationRing.record()` builds one normalized record, appends it while
  holding its ring lock, then invokes its optional sink after releasing the
  lock. Sink exceptions are swallowed. The sink emits `route_observation`
  using only the normalized record, never the source event or request body.
- The HTTP handler records one `http_request` in `finish()` (or an equivalent
  exactly-once boundary) using `command`, query-free parsed path, selected
  response status, declared request byte count, and elapsed milliseconds.
  `send_response()` may remember status, but must preserve BaseHTTPRequestHandler
  behavior. Streaming and WebSocket upgrade requests are included without
  recording frames or chunks.
- Unexpected GET/POST/DELETE/WebSocket handler exceptions additionally use
  `exception_event()` with a constant stage and query-free path. The response
  behavior remains unchanged; arbitrary exception text is not passed to the
  journal.
- Request-size rejections emit `request_rejected` with a fixed transport and
  reason (`wire_body_too_large`, `decoded_body_too_large`, or
  `websocket_message_too_large`), `limit_bytes`, and the bounded declared HTTP
  `request_bytes`. A WebSocket upgrade has no HTTP body, so that count is zero;
  it is not the frame size. No request text, attachments, or headers are logged.
- Automatic growth emits `request_capacity` with a process-local sequence,
  timestamp, fixed transport/kind/reason, and previous/new byte allowances.
  Reasons are empty on expansion, `memory_limit`, or `hard_limit`. The same
  content-free records remain in local diagnostics and console output; normal
  Web UI status does not expose capacity policy.
- Management-operation records are emitted at the operation boundary after a
  result is known. Account IDs use `journal.pseudonym(account_id)`. Provider and
  model identifiers may use the existing bounded safe-ID normalizer. Migration
  records contain numeric item counts only.
- Lifecycle ordering is `process_start`, `proxy_selected`,
  `startup_reconcile`, `service_listening`, then `shutdown_start` and
  `shutdown_complete`. A startup exception emits `startup_failure`; the
  following `shutdown_start` and `shutdown_complete` records describe the
  cleanup attempt and do not imply that the service reached listening state.
  The journal is closed after server close and integration restoration have
  been attempted.

The integration must not add a general-purpose Python root logger, intercept
third-party logs, redirect stdout/stderr, or change request retry, WebSocket,
compaction, authentication, catalog, or integration behavior.

## Acceptance tests

History lookup emits `history_lookup` with per-run pseudonyms for the task,
turn, and Codex home, plus source, result/reason, fallback and anchor status.
No raw task IDs, paths or history content are recorded. Background updates emit
`update_state` with state, version and a fixed result class, including rollback
on the recovered process. Download URLs and release payloads are not logged.

1. One serve run creates a uniquely named JSONL run file under `state/logs`.
2. Every line is valid JSON with required run/timestamp/sequence/event fields.
3. Concurrent writes remain valid and ordered by unique sequence.
4. Segment rotation plus aggregate 10 MiB policy removes oldest matching files,
   preserves newest/active data, and leaves unrelated files/symlinks untouched.
5. POSIX permission tests assert `0700`/`0600` where applicable.
6. Forbidden fields and representative Bearer/API-key/cookie/bootstrap values
   never appear in persisted bytes.
7. Oversized fields/records are bounded without breaking JSONL.
8. ObservationRing persists its normalized safe record and discards unsafe
   source keys.
9. HTTP logging strips query strings and records status/duration without bodies.
10. Lifecycle tests cover clean shutdown and a startup failure without exposing
    secrets.
11. Journal setup/write/prune failure does not prevent service behavior.
12. Existing route, multimodal, reliability, integration and Web tests remain
    unchanged in behavior.

## Non-goals

- No conversation/thread/history database.
- No remote telemetry or automatic upload.
- No request/response replay.
- No log viewer, search UI, compression, encryption, or configurable retention
  in this slice. The journal is already private and content-free; encryption can
  be reconsidered only if future records need sensitive content (they should
  not).


### Request source correlation

`model_request_received` records the EMP-owned request ID, requested model,
transport, and whether the native model was hidden when received. A hidden model
remains callable by ID. Valid UUID `thread-id` / `session-id` headers and thread
metadata are retained for local task lookup; known `originator` values identify
the client kind. These are client claims, not authenticated caller identities.
Missing IDs remain absent and unknown clients are labelled `unknown`.

Route observations and transport failures carry the same request ID. WebSocket
messages receive separate IDs even when they reuse one connection. EMP forwards
the opaque ID to the upstream gateway for cross-service correlation. Prompts, responses, arbitrary
headers, credentials, and task titles are not included. Old records cannot be
retroactively attributed.
