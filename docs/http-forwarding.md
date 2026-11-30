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

TLS verification stays enabled. Ordinary requests reject redirects; callers
that explicitly need redirects use the bounded same-origin path. Transport-level
retries are disabled. Route-level recovery decides whether a request can be
sent again, so a failed POST is not silently replayed by the HTTP client.

Streaming responses are read incrementally. Response reads enforce decoded-body
limits and first-event/idle deadlines. After a validated terminal event, cleanup
may drain at most 64 KiB within 100 ms. Unread, cancelled or unfinished responses
lose their connection; cleanup does not extend generation timeouts.

The upstream WebSocket owns its response ID and conversation scope. If an
incremental request cannot reuse that continuation, EMP asks Codex to resend
full history. An ordinary incremental disconnect leaves that recovery free to
open a new WebSocket. A failed handshake, a peer size rejection, or a failure
sending or streaming a full request can defer WebSocket on that route for
30 seconds. HTTP/SSE fallback returns an empty completion ID over the downstream
WebSocket so Codex can send the next turn without trying to resume that HTTP
response.

## Verification

- `crates/emp-transport/tests/http_client.rs`: real loopback TCP/TLS tests for
  pooling, credential separation, redirects, absence of automatic POST replay,
  early streaming, cancellation, deadlines and response limits.
- `crates/emp-transport/src/http_client/tests.rs`: proxy changes and the bounded
  client cache.
- `crates/emp-app/src/tests/native_api_contract/continuation/transport.rs`:
  HTTP fallback, WebSocket recovery after cooldown and continuation isolation.

The 2026-09-14 Python implementation measured warm connection medians of 819 ms
without pooling and 193 ms with pooling (five samples each). Those historical
measurements describe connection overhead, not current Rust performance or model
TTFT. Current transport acceptance uses the Rust contracts listed above.
The 2026-09-18 Python diagnosis reproduced a 1009 close with roughly 48 MB of
history and passed 103 related tests; that result belongs to the old transport.
