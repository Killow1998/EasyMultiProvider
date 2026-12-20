# HTTP forwarding

EMP uses the Rust transport in `crates/emp-transport/src/http_client.rs`.
Reqwest clients are reused by proxy and redirect policy. The cache retains at
most four client configurations; each destination keeps up to 32 idle
connections for 60 seconds. These are idle-connection limits, not generation
concurrency limits. Authorization remains a per-request header.

Proxy selection is performed by `http_policy` and `system_proxy`. Loopback
requests bypass proxies. Native WebSocket preparation and its handshake use the
same selected proxy snapshot. Later requests can observe refreshed system
settings without changing an in-flight request.

Concurrent system-proxy reads share one lookup. Cold-cache callers wait within
the system-proxy read timeout; warm-cache callers keep the last valid snapshot.
OpenRouter discovery checks `/key` before its unauthenticated model catalog.

TLS verification stays enabled. Ordinary requests reject redirects; callers
that explicitly need redirects use the bounded same-origin path. Transport-level
retries are disabled. Route-level recovery decides whether a request can be
sent again, so a failed POST is not silently replayed by the HTTP client.

Streaming responses are read incrementally. Response reads enforce decoded-body
limits and first-event/idle deadlines. After a validated terminal event, cleanup
may drain at most 64 KiB within 100 ms. Unread, cancelled or unfinished responses
lose their connection; cleanup does not extend generation timeouts.

Request JSON preallocation uses the unescaped size as a lower bound to avoid
repeated buffer growth for large histories.
Native SSE framing scans only new bytes and compacts once per chunk. Its ordinary
JSON fallback buffer excludes delivered SSE frames and comment heartbeats.
External streams stop parsing at a terminal event, including when a network
chunk contains a malformed tail. Context-error classification bounds rendered
evidence while still searching nested keys in oversized composites.

## WebSocket framing

Downstream socket handles share a lock across each complete frame, including
ping/close replies from a temporary reader. Nonblocking reads restore blocking
writes to preserve whole-frame writes on Windows. Frame extraction copies the
smaller of the payload and remaining buffer to avoid retaining large buffers.
RFC 7692 section 7.2.3.4 permits a final deflate block with only the synthetic
empty-block tail, optionally preceded by `0x00`; other trailing bytes are rejected
and the decoder resets before the next message.

The upstream WebSocket owns its response ID and conversation scope. If an
incremental request cannot reuse that continuation, EMP asks Codex to resend
full history. An ordinary incremental disconnect leaves that recovery free to
open a new WebSocket. A transient write or stream failure does not change
the transport of the next turn or another conversation. Codex owns reconnect
attempts. A failed upgrade can use HTTP before dispatch. A native peer's 1009
before any response to a full request allows HTTP recovery; the downstream
session remembers the rejected size for that route, not a route-wide timeout.
An explicit CPA rejection of the continuation parameter temporarily disables
that parameter, not WebSocket. Losing one ID does not disable continuation.
EMP does not replay a generation with an uncertain outcome. HTTP/SSE
fallback returns an empty completion ID over the downstream WebSocket so Codex
can continue without trying to resume that HTTP response. Between turns, EMP
answers upstream Ping frames on the same connection and delivers queued
notifications in order with the next turn. Private prefill requests keep tool
pairs intact and never count as generated replies. The native receipt records
text payload bytes (not TCP/TLS framing) and total JSON encoding and upload
time in `upload_ms`. `history_compaction` separately records map and merge
call counts, elapsed milliseconds, cache hits and the failed call stage.
Those durations include upstream work; they are not upload timers.

## Protocol negotiation and terminal results

External protocol fallback requires `auto` selection, an available alternate
adapter and a pre-output protocol rejection (404/405/415/501). An explicit
`model_not_found` never triggers it. Authentication, permission, WAF, rate-limit,
context, network, timeout and generic 5xx failures do not establish a different
protocol. Same-protocol retry decisions remain separate from negotiation.
Successful protocol observations are scoped to endpoint, deployment and model.

Only a buffered Native HTTP request on a route with `auth_mode = "account"`
and retries enabled tries a credential refresh, and only when its first attempt
returns 401; whether a refresh actually runs also depends on the account's
credential source (shared accounts, for example, are not refreshed). Implicit
Native routes use `auth_mode = "forward"` and never refresh, and a 401 on a
later attempt is returned without a refresh. If the refresh fails, the client
receives an EMP authentication error built from that first-attempt 401
rejection, not the refresh error.

Generation is never replayed after visible output or tool activity. Recovery of
an existing task and requesting full input from Codex are distinct from replay.
An upstream incomplete response or missing terminal event must not become
`response.completed`. Output limits, content filtering and `stream_incomplete`
retain their bounded reasons; a normal tool-call boundary is not truncation.
Diagnostics retain lifecycle facts and error classes, without response content.

Native WebSocket control forwards interrupt fields unchanged for the active
upstream to validate and acknowledge, and retains one next request for normal
route/scope checks after the current turn. Buffered upstream traffic yields
to downstream controls; a queued next request retains its disconnect sender,
and steering frames racing a terminal event remain control messages.

Native restoration drains idle sockets while active turns remain with their
executor; a restore timeout reopens admission without interrupting them.
Incremental turns inherit their socket's tool catalog, so a policy change
requires full-history recovery on a fresh connection; only explicit protocol
rejection suppresses reconnects for the downstream connection's lifetime.

Only successful generated turns calibrate native context. A 1009 size
rejection before any upstream event permits HTTP/zstd replay of full input;
incremental requests still require previous-response recovery.

Native prefill keeps whole input items and client tool call/output pairs
together, retains completed server-owned search/image items and injected app
page context without inventing client pairs, and declines unknown tool
protocols. A peer generating during prefill ends that attempt without replay,
repeated tool execution or success attribution; only the final generated turn
reaches the client and inference accounting.

On stateful external Responses WebSockets, a valid previous response ID
continues on its original connection. A full replacement window, including
the first request after portable compaction, starts on a fresh upstream socket.
This prevents a gateway that translates WebSocket turns into HTTP requests
from appending the replacement to the previous transcript and replaying
the compaction prompt. The Codex-facing socket stays open. Native connection
reuse is unchanged.

Stateless adapters send completions without a resumable ID so Codex sends full
input, retaining the original ID for accounting and late interrupts. Claude
stream completion includes each public message once when the CLI repeats its
last message in the final proposal.

HTTP status takes precedence over a status field in a decision response body.
HTTP error responses carry `Retry-After` in the actual header and its legacy
body field; other upstream headers stay private, and streamed/WebSocket retry
advice retains its client-visible location.

Custom-tool projection changes required output fields, so complete Responses
replies and streamed terminal bodies are validated after projection. Native
Anthropic forwarding strips the CLI-only `[1m]` model suffix while retaining
configured gateway model mappings.

## Verification

- `crates/emp-transport/tests/http_client.rs`: real loopback TCP/TLS tests for
  pooling, credential separation, redirects, absence of automatic POST replay,
  early streaming, cancellation, deadlines and response limits.
- `crates/emp-transport/src/http_client/tests.rs`: proxy changes and the bounded
  client cache.
- `crates/emp-app/src/tests/native_api_contract/continuation/transport.rs`:
  HTTP fallback, WebSocket recovery on client retry and continuation isolation.

The 2026-09-14 Python implementation measured warm connection medians of 819 ms
without pooling and 193 ms with pooling (five samples each). Those historical
measurements describe connection overhead, not current Rust performance or model
TTFT. Current transport acceptance uses the Rust contracts listed above.
The 2026-09-18 Python diagnosis reproduced a 1009 close with roughly 48 MB of
history and passed 103 related tests; that result belongs to the old transport.
