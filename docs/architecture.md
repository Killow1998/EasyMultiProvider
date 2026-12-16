# Architecture assessment and refactoring direction

For the current crate map and the latest ownership changes, see
[Current architecture and lifecycle ablation](#current-architecture-and-lifecycle-ablation-2026-10-11).

Daily build/check scope, candidate E2E and cache retention follow the
[Rust development SOP](development-sop.md).

For the current whole-backend ownership contract, before/after diagrams and
acceptance checklist, see [Backend workflows](backend-workflows.md). The
assessment below records the earlier passes; availability gates, cooldowns and
recovery probes are outside the passive-observation refactor.

Assessment date: 2026-10-04. The findings describe the 0.12.9 source plus the
local profiling changes. The first ownership pass is implemented locally.
The continuation below deepens external request execution and error presentation.
This review traced application workflows and inspected all nine crate manifests;
it is not a line-by-line security audit or new cross-platform acceptance run.

## Core 与官方模组

| 部分 | 职责 |
| --- | --- |
| Core | Codex 接入、认证、模型目录、协议转发和用量、本机管理页面、离线指南与模组生命周期 |
| 官方模组 | 各自的版本、子进程和面板资产。Core 按可用状态挂接工具栏和设置入口 |

Core 的模组包管理负责注册表、发行版本与文件校验，运行管理负责启动、切换和回收进程。API 2 更新在旧进程可用时准备新包，再切换运行实例。已进入上游的请求使用其现有执行路径。

官方模组通过版本化宿主协议运行，可以独立构建并按兼容版本加载。Core 管理官方入口、权限和 WebUI 插槽。模组面板使用相同的弹窗、语言和样式。Aero 通过独立的环回连接处理推理，stdio 负责启动和配置。Core 为每次 Aero 接力分配临时凭据以保留调用人归属。[官方模组](official-modules.md)

Core 读取配置和安装记录，绑定公共和私有监听器，再从本地制品激活模组，随后开放公共请求并写就绪回执。每个已启用的 ID 依次尝试 `modules.json` 中 `by_host_api["3"]` 的当前制品、上一制品及 API 2 候选。Core 校验摘要、握手身份和声明，回收失败候选后才尝试下一项。Core 更新要求指定制品就绪时，指定制品失败会中止启动。两套制品引用随安装记录保留。

每个 ID 在进程内固定使用首次成功激活的协议，停用和再启用沿用同一协议。API 3 私有状态位于配置目录的 `state/modules/api3/<id>/`，API 2 业务数据继续使用各自原有路径。声明校验使用公共端口和本地密钥长度，子进程初始化取得私有回调端口。停用先撤销派发，再终止并回收子进程。再启用分配新代次和凭据，退出通知按 ID 与代次撤销派发。

API 3 区分控制管道和私有环回 HTTP。控制管道断开、主动停止和组长自行退出都走同一失效入口。Core 先向该代整个进程组发出终止信号，再通知端点失效并取消在途转发，随后回收组长。Unix 在观察到退出后保留组长的 PID 直到回收，以免整组终止信号发往已复用的进程组。转发驱动先发布取消原因，再释放私有连接。因此等待私有响应头期间，若该代失效（替换时停止旧一代、主动停止、控制断开或组长退出后终止整组）触发取消，Core 稳定返回 503。若模组一方先关闭私有连接，例如单进程模组崩溃，私有 EOF 可能早于失效被观察到，此时 502 和 503 都符合约定：两者都是 Core 映射的网关错误，且不会提交部分响应。Core 不为区分这两种情况增加存活确认往返。Core 校验并注册声明式路由，重建私有请求的凭据和标识，并在提交公网响应头之前校验私有响应的定界。

Linux 和 macOS 从进入私有转发起监听对端关闭写方向，覆盖上传背压、等待响应头和响应流。Windows 从读完请求正文起监听，覆盖等待响应头和响应流。无正文的请求在进入转发时就开始监听。Windows 上传时，连接重置或提前结束正文由读取操作发现。如果上传因背压暂停读取，断开由上传总期限兜底。这个期限从进入转发算起，为 120 秒加声明长度每 MiB 1 秒。锁定版 Tokio/Mio 在 Windows 会对未读数据重新唤醒，所以监听延至正文读完。正文读完后，若可读事件对应流水线请求等额外数据，转发驱动停止监听，保留其他取消条件。上传后等待响应头的期限为 300 秒，响应正文连续 300 秒未交付新数据时取消转发。未进入私有转发的请求在客户端半关闭后仍可收到完整响应。

Core 的私有回调监听器与公共监听器共用 HTTP 连接派发和排空流程。排空开始时公共监听器停止接入，业务归零时私有监听器停止接入。已接入的连接可以写完响应，排空截止时才强制关闭传输。Core 在模组请求和响应两个方向剥离保留的 `x-emp-*` 和 `x-aero-*` 头，再为发往模组的请求写入所需的 Core 标识。

私有回调借用父请求的连接槽和更新许可。Core 解析出最终后端后，在后端校验前拒绝 Aero 递归和 Claude CLI 回调。Claude CLI 返回 `403 callback_backend_unsupported`。

父请求取消、模组代次失效或排空达到截止点时，`CallbackCancel` 在上游交换的每个异步等待点及每次副作用前生效，覆盖首发、重试和换号重试。等候账号刷新锁没有独立的截止时间，替换账号变化时会重新取锁。已经进入的刷新流程完成或失败返回后再处理取消，流程内的凭据写入保持原子性。子调用随后丢弃结果，在下一次上游副作用前停止，按客户端断开记账并释放借来的租约。

模组发送完整请求后可以关闭写方向，继续读取缓冲响应或响应流。父请求仍有效时，模组提前断开回调连接，推理按普通 HTTP 语义继续到上游结束或下游写入失败。

使用教程的中英文文案、GIF、安装与升级说明和 README 在编译期嵌入 Core，随 Core 一起发布。`services/guide_assets.rs` 通过 `/guide/` 和 `/assets/tutorial-` 提供离线资源，保留同源检查、资源白名单、Markdown 原始 HTML 过滤和链接处理。

指南没有独立更新通道。旧版本留在用户状态目录中的 `hot-adapter/guide` 缓存不再读取，也不会自动删除。

[教程浏览器验收](../scripts/shadow_frontend/e2e_tutorials.py)覆盖内置 GIF、教程选择、失败重试、团队教程可见性和减少动态效果。

## 0.13.0 accepted UI and response ownership (2026-10-12)

Formal and Shadow pages now share migration, model management, service presentation,
subscription settings, connection forms and update controllers. Shadow supplies
isolation and demonstration adapters only; accepted UI assets have one source.
The page composes stable feature interfaces rather than replacing their functions
at runtime. Subscription preference projection is pure; each modal controller
owns cancellation and rejects replies for a closed or replaced window.

Removing the retired homepage model list exposed a real dependency: the motion
owner attempted to observe a missing element and stopped page initialization.
Motion now observes only existing targets. The retired checkbox-manager test was
replaced with current manager cancellation/stale-reply acceptance. Meaningful
protocol, history, credential and rollback tests remain. The smaller entry files
are a navigation improvement; no repository-wide independence or CPU/RAM gain
is claimed.

Formal migration previews keep decrypted packages server-side, at most four for
30 minutes, bound to the authenticated management session. The browser receives
an opaque token and scrubbed metadata. The pure Rust selection owner excludes
unselected services, models and credentials. Import uses existing account locks
and transactions; observation retains separate commit/catalog publication stages.
While Import commits, the browser locks selection, naming, options and Back/Escape.
Submission does not share the preview's cancellation signal: cancelling a preview
cannot discard the result of a committed import. Successful submission reloads the
configuration and closes only the same import view.
File and LAN input share the preview cache's binary decode/validation boundary;
LAN delivery passes the encrypted bytes directly, without a Base64/JSON roundtrip.
The cache moves each decoded payload into storage after deriving the scrubbed
response. The HTTP adapter authenticates the management session once and passes
that identity through each operation.
The Shadow bridge keeps its own read-only cache and never forwards a write.
Its fetch adapter adds the scrubbed browser draft for preview/demo requests;
formal requests use the backend configuration and carry no browser snapshot.

The HTTP response owner now contains decoded reads, size/deadline enforcement and
bounded cleanup. Requests negotiate gzip, Brotli, Zstandard and deflate; reqwest
streams decoding and removes encoded length/encoding headers. Caller-provided
`Accept-Encoding` is retained. General API request compression and downstream
response compression are not added. Native HTTP retains Zstd for text-only
requests. Requests containing inline images use uncompressed JSON for Responses,
SSE and remote compaction because the upstream rejects some compressed image
requests. Image bytes, opaque state and tool history stay unchanged; this does
not add a retry. WebSocket compression and batching remain independent.
Codec tests require the first SSE event before upstream EOF, validate
limits/corruption and compare synthetic encoded bytes; this is not a WAN savings
estimate.

## Decision

Redesign application ownership incrementally. Retain the existing protocol,
history, transport and integration implementations behind their useful
interfaces. A replacement of the entire backend is not justified by this review.

The main problem is knowledge shared across callers: handlers know credential
hydration, route selection, history preparation, configuration locking and
notification mechanics. Moving these functions into more files would leave
that problem intact. A successful refactor makes a caller know fewer rules.

The design reference is [Codebase Design](https://github.com/mattpocock/skills/tree/main/skills/engineering/codebase-design).
Use small interfaces that hide substantial behavior; test through those
interfaces. Evaluate an abstraction by what deleting it would force its callers
to implement. File length is a navigation signal, not a measure of module depth.

## Existing structure worth retaining

| Module | Existing responsibility | Decision |
| --- | --- | --- |
| `emp-domain` | Route identities, model value rules, capability views, usage bounds, session metadata and fixed product waits | Pure shared values; preserve unknown fields |
| `emp-protocol` | Responses, Chat and Anthropic projections and stream state | Retain protocol-specific state machines |
| `emp-context` | History preparation, tool pairing, context and compaction algorithms | Retain the `HistoryReader` interface and pure algorithms |
| `emp-transport` | HTTP pools, proxy/TLS policy, admission, framing and WebSocket pump | Retain; profile resource ownership before changing execution model |
| `emp-router` | Protocol selection, projection and upstream execution | Retain; consolidate application attempt orchestration above it |
| `emp-codex` | Codex catalogs, concrete history access, quota helpers and runtime discovery | `sessions::{read,repair,directory}` owns session access; repair uses read interfaces, while read has no repair dependency |
| `emp-codex::configuration` | Configuration leases, conflict detection and recovery | Retain transactional ownership |
| `emp-files` | Private files, atomic writes, file transactions, cross-process locks and Windows ACLs | Independent of other EMP crates; preserve file formats, permissions and lock semantics |
| `emp-config` | Configuration, accounts, catalog merge, official model registry and portable import/export | Depends on `emp-domain`, `emp-files` and `emp-storage`; retains existing module names |
| `emp-storage` | Vault, usage, quota history, diagnostic journal, signatures and local management credentials | Owns persisted credentials; uses `emp-files` for file operations |
| `emp-state` | Compatibility re-exports | Retains existing root, module, `filesystem` and `lock` API paths |
| `emp-updater` | Official release discovery, download, verification, extraction and recoverable installation | Depends on `emp-domain` and `emp-files`; preserve release formats, installation layouts and worker protocol |
| `emp-app` | Composition, HTTP/UI, request orchestration and mutable services | Primary refactoring target |

`emp-state::filesystem::VaultStore` retains master-key sources and vault encoding.
`emp-files` owns filesystem primitives and platform ACL implementation; its hidden
ACL exports support the two vault legacy-key tests in
`emp-storage/src/vault/windows_tests.rs`. The Windows private-state CI step
runs these alongside `emp-files::private_windows::tests`, skipping only the
directory-reparse test that requires symlink privileges.

`emp-app` and `xtask` call `emp-updater` directly. Its source and existing tests
live in [`emp-updater/src/`](../crates/emp-updater/src/); the Windows update-process
CI step selects `emp-updater`'s `process::tests`. Update behavior is described in
[`self-update.md`](self-update.md).

`emp-updater` and `emp-test-support` share `emp-domain::FixedWait` for product
waits that stay constant under test time scaling.

`emp-domain` has no EMP crate dependencies and performs no filesystem, environment,
network or database access. It owns the model value rules, the 512-byte usage model
name limit, and `SessionScope`/`SessionMetadata` with their pure ownership rules.
`emp-state` re-exports the model and session contracts at their existing paths;
ledger queries and temporary-table installation stay in `usage/ledger/`.
`emp_modules::workspace::MAX_USAGE_MODEL_BYTES` re-exports the domain constant,
so the SDK and state share the bound through their direct domain dependencies.
The daily LiteLLM snapshot has two readers within `emp-storage`.
[`pricing/catalog.rs`](../crates/emp-storage/src/usage/pricing/catalog.rs) extracts model
capabilities. [`pricing/rates.rs`](../crates/emp-storage/src/usage/pricing/rates.rs)
matches model prices and calculates costs. [`pricing.rs`](../crates/emp-storage/src/usage/pricing.rs)
persists the snapshot and tracks its revision for repricing.
Live discovery and catalog imports share the [modality parser](../crates/emp-domain/src/model_values.rs).
It distinguishes a missing or invalid list from an explicit text-only declaration.

No library crate depends on `emp-app`. The principal layering leaks are inside
the application, where most modules can access the complete `ServerState`.

Production SQL projections live in [`contracts/`](../contracts/README.md) and
are compiled into `emp-state`. State compatibility and normalization fixtures
live beside their consumers in
[`emp-config/tests/data/`](../crates/emp-config/tests/data/) and
[`emp-domain/tests/data/`](../crates/emp-domain/tests/data/); Rust integration
tests load them directly with `include_str!`, without a Python process.

Transport memory admission accepts the macOS VM statistics prefix through
`inactive_count`, the last field used by the probe. The required word count is
derived from that field's ABI offset; it is independent of newer, unused fields
in libc's structure. A failed API call or a truncated required prefix remains an
unavailable measurement. Expansion then returns `memory_unavailable` with HTTP
503 (WebSocket 1013), and unknown memory values remain JSON `null`. A measured
zero is `memory_limit` with an available-byte value of zero. Allocation failures
remain `memory_limit` even if the diagnostic probe is unavailable. The existing
headroom and reservation rules apply to every accepted measurement.

Native package checks exercise both statistics revisions and a 137,177,159-byte
HTTP request through EMP to a loopback fake upstream. This explicit large-body
smoke requires 1,664 MiB available and is excluded from ordinary test runs.

## Findings

### 1. Request preparation and external attempts have explicit owners

[`api/responses.rs`](../crates/emp-app/src/api/responses.rs),
[`api/websocket.rs`](../crates/emp-app/src/api/websocket.rs) and
[`api/compact.rs`](../crates/emp-app/src/api/compact.rs) now use
[`request_preparation.rs`](../crates/emp-app/src/services/request_preparation.rs)
for one request-local configuration, credential hydration, route selection and
summary policy. History/context preparation and transport presentation remain
at their existing boundaries.

Slash-qualified model IDs require an explicit model/account match so an unknown
account prefix cannot reach the single-provider fallback with the caller's
credentials.

Aggregation resolves inside this preparation boundary, using the same snapshot
and caller headers. It has no separate request dispatcher or preliminary group
lookup. Memory jobs may select an account first, then pass their snapshot into
the same preparation owner.

The same request preparation owner applies an external model's configured
`output_limit` to `max_output_tokens`, retaining a smaller caller limit. An unset
limit leaves the request unchanged, and Native requests bypass this adjustment.
History budgeting and all wire projections therefore observe one output cap.

[`external.rs`](../crates/emp-app/src/services/external.rs) now owns complete
Responses execution and stream opening. The two operations share a private
attempt implementation: candidate selection, retry bounds/delay, context-error
feedback and retry receipts no longer live in the HTTP adapter. Streaming adapters
own the request guard from upstream opening through downstream delivery. The route
count is acquired before the first `active` publication and held until the request
has settled and downstream delivery has completed or failed. Retries and protocol
fallback share that count.

Its interface returns the existing response/stream and typed failures. It does
not impose a new message schema on native or external data. Native forwarding,
external HTTP and Claude CLI execution remain concrete; Claude now returns its
completion directly, without a single-variant result wrapper. Initial request
preparation and the transport adapters still retain their actual responsibilities.

Preserve meaningful differences: compact does not currently apply auto-review
routing; WebSocket checks incremental-request scope before history replay;
protocol fallback must stop after output or tool side effects. Connection-local
WebSocket continuation stays in the WebSocket adapter. Share these operations
without replacing them with an oversized universal pipeline.

### 2. Configuration ownership leaks through raw locks

The original [`ConfigurationState`](../crates/emp-app/src/services/configuration.rs)
exposed its mutex from the provider forwarding module. The assessment found
direct configuration-lock access in 24 application source files, excluding
dedicated test files but including inline test code. This was a coupling signal,
not proof that 24 modules must change together.

Configuration publication is repeated in catalog edits, account operations,
quota status, protocol observations and context calibration. Callers must know
when to validate, persist, reload, release locks and notify other services.

The configuration module now owns a private mutex and durable commit/reload.
Readers receive snapshots or read-only guards; only services can acquire an
edit, and memory changes are published after commit succeeds. Settings commands
own validation and post-commit work; account import/removal/migration retain
credential locking and account-state settlement. HTTP handlers receive results
without orchestrating transactions. CLI listener overrides are an explicit,
non-persistent startup operation. Raw mutation is available only to test fixtures.

Preserve refresh-lock -> configuration-lock -> history-store-lock ordering,
transaction rollback and credential-rotation draining. A failed validation or
commit must not publish success. Keep flexible stored JSON and opaque upstream
fields; typed commands/results need not impose a closed schema on provider data.

Provider origin, Claude local-login mode or Vertex authentication-mode changes
invalidate the managed secret; credentials for a new origin must be explicitly
supplied in that request.
Switching to Claude CLI local login clears the carried provider URL, masked key
and managed key-file reference.

### 3. Management events borrow the quota module's synchronization

Originally [`ActivityService`](../crates/emp-app/src/services/activity.rs)
required callers to supply the quota revision mutex and condition variable;
usage and runtime updates also borrowed it. The assessment found those wake
references in 14 application source files under the same counting rules as above.

This is already an event-driven wait with a keepalive deadline, not a repeated
quota fetch. The ownership and interface are the problem.

[`ManagementEvents`](../crates/emp-app/src/services/management_events.rs) now owns
the quota, activity, usage and integration revisions, subscriber limit and
shutdown wake. Activity and usage receive it at construction; request callers
no longer supply quota locks. Subscriptions check and wait under the publisher's
lock to prevent lost wakeups. SSE event names and snapshot behavior are unchanged.

State-change notices may coalesce: the consumer reads current state. Commands
that change accounts, consume a reset, install an update or request a scan must
retain a result or an accepted/running/completed/failed receipt. Waking a worker
does not prove command completion. Do not replace these distinct semantics
with a universal fire-and-forget bus. Quota deadlines remain scheduled work.

### 4. Model-directory operations own source collection and publication

[`catalog`](../crates/emp-app/src/services/catalog.rs) now owns public catalog
assembly, model lookup, subscription options, validation and selection commits.
Its private `CatalogSources` reads native data once per operation and account
credentials once, reusing those credentials for identity matching and duplicate
detection. Missing account caches reuse that operation's native fallback.
HTTP adapters no longer assemble catalog sources or publish configuration.

[`catalog/accounts.rs`](../crates/emp-app/src/services/catalog/accounts.rs) owns
background refresh scheduling and identity-checked persistence. This is not a
long-lived response cache: external Codex catalog changes remain visible.
Further caching requires a complete invalidation rule for configuration,
credentials and external files. Measure before introducing that mechanism.

### 5. Workflow outcomes and wire rendering have explicit owners

[`RequestOutcome`](../crates/emp-app/src/services/request_outcome.rs) owns a
request's terminal result. It updates auto-review eligibility through
`ReviewState`, then submits content-free usage/[diagnostic evidence](../crates/emp-app/src/services/observation/diagnostics.rs). The
observation reporter no longer decides routing cooldowns or owns their locks.
Network evidence lives below the HTTP support-report adapter.

[`request_facts`](../crates/emp-app/src/services/request_facts.rs) owns the pure
request classification shared by accounting, memory routing and passive receipts.
Accounting no longer imports parsing from either observation or routing policy.
It classifies memory jobs once per outcome and moves the fact map into the event
without cloning it. Request preparation validates the body object at entry;
external presentation settings receive that object directly and take ownership
of its reasoning fields instead of copying them.

[`RequestObservation`](../crates/emp-app/src/services/observation/request.rs)
separately owns a client request's passive receipt, from entry through the last
downstream write. It receives only diagnostic storage, safe route facts, named
phases and write results; it has no routing, retry, account or usage controls.
HTTP Responses and Compact borrow the entry owner's receipt. Each WebSocket
turn owns a new receipt and an observed sender, linked to the connection receipt.
The same server-generated request ID links preparation, executor attempts,
existing model outcomes and downstream delivery. Early rejection also has a
receipt, even when no model outcome exists.

This separation matters when an upstream terminal event is received but writing
it to the client fails. `RequestOutcome` preserves the upstream result and its
single accounting entry; `RequestObservation` records the failed write. It does
not reinterpret success, update eligibility, replay output or switch sources.
The [journal contract](diagnostic-journal-spec.md#request-receipt-contract)
defines what each observation proves and the remaining unknowns.

Probe classification belongs to `emp-domain::MODEL_TEST_OPERATIONS`;
request admission, receipt creation, accounting and reports share it. Journal
writing/redaction and bounded replay have separate owners within `emp-storage::diagnostics`.
Replay separates probes before applying the ordinary-request retention limit.

Native complete/compact forwarding now returns the existing structured result
(status, raw body, content type and preserved headers). The native API renderer
formats HTTP bytes. History/context and external-compaction failures likewise
cross the service boundary as typed errors; their API adapter renders HTTP and
stream failure events. Original status codes, retry decisions and wire fields
remain part of the endpoint contract. Allocator page release is shared utility
policy, not a dependency on HTTP request parsing.

Application router and Claude failures are rendered by the API modules.
Claude execution retains public error classification for its accounting, while
HTTP and WebSocket presentation use that classification through the same small
interface. Subscription catalog refresh also returns a typed failure; its HTTP
adapter owns the status and JSON response. Generated SSE delivery belongs to
the streaming adapter. These execution modules no longer import API or HTTP
response helpers; the private Claude loopback relay still implements its own
HTTP transport as required.

Complete Responses JSON is converted by a pull-based iterator in `emp-router`.
Native and external JSON fallback, generated HTTP SSE, and Claude WebSocket
delivery request one event at a time. Each consumer writes before requesting
another event, so a blocked or closed downstream does not build the remaining
event sequence. Structural validation is separate from event generation; a
non-streaming Claude reply no longer generates and discards an SSE sequence.
The iterator validates the source once and yields events without imposing a
cumulative output-byte limit. Delivered bytes no longer occupy this iterator's
memory. A failed downstream write drops it, so the remaining events are never
constructed. No producer task or channel is needed for this synchronous path.
The complete source JSON, current event and encoded frame still require memory;
this does not impose a process-wide byte budget across admitted requests.

This follows the consumption model in Codex's `codex-api/src/sse/responses.rs`
(reference checkout `5b0b253035`, updated 2026-10-07): await bounded-channel sends and stop when the
receiver closes. EMP's writer supplies that backpressure directly. Ordinary
JSON body and retained protocol-state limits remain separate from event delivery.
Native SSE limits the event being parsed, rather than cumulative delivered bytes;
the ordinary JSON fallback still has its body limit. Declared SSE does not retain
a second copy of the received body. Native and external Responses stop at the
first terminal event, release upstream work and ignore trailing data, rather than
waiting for EOF or draining the socket. Unknown fields, `partial_answer`,
`end_turn` and interrupted-response metadata remain in the wire response.

### 6. Cancellation follows transport ownership

Native Responses WebSocket turns in
[`websocket/native_socket.rs`](../crates/emp-app/src/api/websocket/native_socket.rs)
await upstream frames, downstream input and server drain in the same async turn.
The transport retains partial frames across reads, and the turn enforces an
upstream idle deadline.

Codex's `response.interrupt` is forwarded through the active upstream connection;
that upstream owns response-ID validation and acknowledgement. An incomplete
response with reason `interrupted` remains a valid incremental continuation base,
as in Codex's current Responses client, without being counted as successful
context calibration. A pipelined next request is held in one slot and re-enters
normal route/scope validation after the current terminal. The reader continues
to handle control frames and downstream closure while that slot is occupied.
If another data frame arrives (a create, or any other non-interrupt text, which
is answered as an invalid request only in turn order), the reader holds that
frame and pauses until the slot opens. Frames behind it, including Close, wait
in wire order. Once an incremental request receives an upstream
event, a broken connection is reported as an incomplete stream, not as a missing
previous response that instructs Codex to replay the request.

HTTP fallback, external HTTP streams and the Claude TUI adapter also accept
Codex's steering control (`response.interrupt`, `discard_partial_items`). During
these turns, a temporary readiness worker owns the existing frame decoder;
the output writer retains its connection, and complete frame writes are
serialized with control replies, pongs and temporary read-mode changes on cloned
TCP handles. The worker waits for socket events,
retains at most one next request, then returns the decoder, including buffered
or partial frames. It is joined before the next turn begins.

A matching active response ID cancels the owned upstream operation through the
existing cancellation signal. Further output is discarded, and EMP sends
`response.incomplete` with reason `interrupted`, the same response ID and
`end_turn: false`. Claude publishes its projected response ID before its buffered
inference so steering can cancel the CLI process tree and relay. Incorrect
targets are rejected; late interrupts for the preceding terminal are ignored.
External HTTP and CLI adapters have no resumable upstream WebSocket state.
Their downstream `response.completed` uses an empty response ID, which tells
Codex to send full input on its next request without first trying an unavailable
checkpoint. The active `response.created` ID, accounting ID and late-interrupt
identity remain intact; the projection borrows the event and does not cache or
copy conversation history. Interrupted responses retain their active ID.
An older client or an interrupted continuation can still send a prior ID;
`previous_response_not_found` then requests full history rather than losing input.
A `generate: false` warmup also returns an empty response ID.
Native WebSocket continuations keep the actual upstream ID and incremental state.
Native HTTP fallback retains its existing recovery behavior. EMP does not invent
usage for cancelled inference.

Native WebSocket forwarding delegates connection identity and scope checks to
`native_socket/connection.rs` and error projection to `native_socket/errors.rs`.
Large native full-history requests use the pure planner in
[`native_socket/prefill/plan.rs`](../crates/emp-app/src/api/websocket/native_socket/prefill/plan.rs);
`prefill.rs` owns only the generation-free exchange and its failure handling.
The plan borrows the original history and allocates one outgoing batch at a time.
It partitions whole input items under an 8 MiB decoded JSON message budget,
keeping client tool calls/results together and repeating the original request
instructions and controls. Prefixes use `generate:false`; each must finish with
an upstream response ID, empty output and no reported output tokens before the
next chunk references it. Only the last chunk uses the caller's generation flag
and reaches downstream projection/accounting. Later turns retain the resulting
upstream connection and prior ID. No history is cached on disk or removed to
achieve smaller messages. The budget is EMP policy, not a published upstream
limit; warmup round trips increase initial setup latency.

This avoids the old oversized-message loop: a pre-event 1009 led to full HTTP
fallback, whose successful response did not create reusable WebSocket state;
the next incremental turn required another complete history. Incremental
requests are never partitioned or stripped of their prior ID. An individually
oversized item, unpaired tool history or unknown tool protocol retains the
existing fallback behavior, so such histories can still require full recovery.
Prefill rejection, unexpected generation and transport failure terminate the
attempt without automatic replay. Downstream disconnect releases the same
upstream owner. Scope/route/credential mismatches still reject continuation;
locally rejecting an incompatible request no longer erases an otherwise valid
base. Explicit `previous_response_id:null` remains a full request.

OpenAI CPA Responses connections use [per-turn recovery](../crates/emp-app/src/services/native_connections/cpa.rs).
If a full WebSocket upload finishes but the connection closes before any event,
EMP reports the interruption. Only a new full request from the client for that
turn gets one HTTP attempt. A positive upstream retry delay applies to the
same thread, window, turn, provider, endpoint, deployment, credential and model.
While it lasts, retries receive the remaining delay without a new upload.
No pool member is selected or disabled by EMP. The in-memory entries store
digests and retry advice, not messages or credentials. Missing thread or turn
identity disables this optimization rather than widening its scope.

Some native backends reject supplied input IDs with the explicit
`unsupported_parameter` / persisted-item lookup error. Before any response
creation or generation event, the native WebSocket owner can resend once after
removing IDs only from complete inline messages and tool declarations. It
retains message content/phase, tool call/output IDs, opaque items, references and
`previous_response_id`. The adaptation is remembered on that upstream socket
and resets with its route/credential owner. Generic errors and failures after
response creation are never replayed by this policy. The rejected send and
recovery share one operation/usage receipt, with both dispatches counted.

The [continuation receipt contract](diagnostic-journal-spec.md#native-continuation-receipts)
separates local rejection, actual upstream rejection, connection reuse and byte
layers. Production acceptance must compare the same account/client workload;
synthetic traffic reduction alone does not certify an installed binary.

Control frames are logged separately from model requests. Active interruption
uses `client_cancelled` and the call state `interrupted`; a disconnected client
retains its separate cancellation classification. This follows Codex's
2026-09-26 steering change (`12de0e395d`, PR #48508), without a new version gate
or setting.

Real Codex app-server tests drive `turn/start` and `turn/steer` through isolated
EMP servers and synthetic upstreams. Codex's own `instant_interrupt` feature and
the model's `use_responses_lite` capability determine whether it sends an
interrupt or drains the current response before applying steering. EMP does not
change those client settings. The tests also distinguish a Codex RPC rejection
for a wrong turn ID, which never reaches EMP, from EMP's request validation.

Typed errors generated by the router, history and Claude adapters carry an
`origin` and a readable source prefix: EMP validation/adaptation, upstream
service, connection, or Claude Code CLI.
CLI errors identify the observed CLI boundary; a CLI failure alone does not prove
whether its service rejected the request. Native upstream events remain intact.
The delivery receipt records `response_error` with request/connection IDs, phase,
error code, origin and local write result, without copying the error message or
request body. Upstream receipts take provenance from the receiving boundary,
ignoring any upstream `origin` claim. Unclassified errors stay `unknown`.
`emp-router::upstream_rejection` owns HTTP rejection decoding, redaction and
bounded explanations for both Native and external routes. Error classification
and protocol-specific response shapes remain with their adapters; decoding does
not depend on model discovery or the router root's imported protocol types.
Call records retain origin and the separate downstream delivery facts in the
existing usage database. A local write result is not a client acknowledgement.

[`DisconnectMonitor`](../crates/emp-app/src/server/disconnect.rs) starts its
worker lazily and waits on interruptible socket readiness. Drop wakes and joins
the worker without detaching it or shutting down the shared downstream socket.
Queued bytes and the previous read timeout are preserved. A bounded peek remains
as a backstop after readiness; ordinary idle waits no longer depend on that timeout.
Linux cancellation and teardown contracts pass locally. Native package checks
also run the disconnect contracts on Windows, Linux and both macOS architectures.
See [profiling evidence](performance-profiling.md) for the local measurements.
Changing all HTTP handling to an async framework is a separate decision, not a
prerequisite for the ownership fix.

Claude runs in a real PTY/ConPTY TUI. A per-turn actor owns the CLI, its temporary
directory, MCP bridge and upstream cancellation. Codex keeps persistent history
and executes tools; a pending tool call temporarily retains the actor until its
result arrives. A new user turn starts a new actor. Disconnect, expiry and drop
cancel upstream work and release the CLI and temporary files.

`tui/session/setup.rs` prepares the private launch environment; `tui/session.rs`
owns the running MCP and upstream loop. Tool results and context blocks cross
their internal boundary as typed values. Tool proposals are validated once into
borrowed fields before catalog/identity projection. Metrics retain deduplicated
usage receipts, model names and the latest visible answer, not copies of full
assistant messages or thinking/tool payloads.

An MCP prompt carries an opaque context slot. At the native CLI request boundary,
EMP replaces that slot with the prepared Codex text, tool results and original
media. This keeps the TUI's own input budget and image rewriting out of the
transfer. Native responses and the CLI transcript supply reported usage; the
adapter projects answers and tool calls back to Codex without executing them.

### 7. Frontend features own private state and explicit dependencies

`i18n.js` formats copy registered by the `copy-*.js` dictionaries. UI templates
and event handlers reference stable keys through `tr`/`t`, passing named values
for dynamic text instead of embedding Chinese/English sentences. Keep both
locales and their placeholder names together in the owning feature dictionary;
the copy contract checks missing keys, duplicate keys and placeholder parity.
Protocol identifiers and backend-localized data remain data, not translated
identities. Startup recovery loads only its formatter and recovery dictionary;
Shadow copy stays in its preview scripts and is absent from the shipped asset
routes. Static labels use the existing `data-i18n` attributes.

The UI still consumes the same HTTP/SSE endpoints. `management-client.js` owns
session storage, bootstrap exchange, request authentication and API errors.
`settings.js`, `call-reports.js` and `diagnostics.js` own their feature
operations; request selection, diagnostics timers and late-response guards are
private. The page supplies current-state/language getters and UI operations.
A changed language or new configuration therefore does not leave a stale copy
inside a feature.

`notifications.js` owns transient WebUI messages and their browser-local inbox.
Existing callers retain `notice(message, error)`; they do not manage timers or
storage. One animated progress bar controls dismissal (five seconds normally,
ten for errors), pausing on hover, keyboard focus, window blur and hidden tabs.
The top capsule is a manual native popover; the inbox uses an independent auto
popover, so Escape/Close leaves an underlying editor and its draft intact.
The last 50 plain-text messages, timestamps and read states are stored per
browser origin. Storage failure falls back to the current page's memory. Clearing
the inbox is explicit. Both notice paths share one owner; legacy toast styles
and presentation overrides are removed. Interaction references:
[Radix Toast](https://www.radix-ui.com/primitives/docs/components/toast) and the
[native Popover API](https://developer.mozilla.org/en-US/docs/Web/API/Popover_API/Using).

`report-query.js` owns cancellation and latest-result selection for usage and
call/performance queries. Its interface is `run`/`cancel` plus result/state
callbacks; callers do not coordinate request counters. Refresh failures retain
the displayed data. `period-controls.js` supplies the same presets, explicit
custom-date query and refresh behavior to all time-based views. `usage-report.js` now owns its payload, scan request, fallback timer and pricing
save lifecycle behind `open`/`refresh`/`stop`. It reads configuration and language
through getters and receives period controls explicitly. DOM actions stay inside
the report root instead of adding page-level usage handlers.
`account-details.js` owns account usage reads and alias interaction. It retains
compact lifetime aggregates per account in page memory for one minute. Closing
details or opening model settings detaches the view while an in-flight read
completes for that account; reopening
renders cached aggregates immediately. Usage events invalidate freshness and
refresh only the visible account, coalescing events during a read into a follow-up.
Expired data stays visible during refresh; failures preserve it with an error,
while authorization failures clear it. Account identity metadata changes, removal,
and the import/sign-in workflow discard affected cached data. Reconnecting the
management stream invalidates freshness. Cached report series are not retained.
`model-editor.js` owns the model draft, capability edits and metadata cancellation.
`model-settings.js` owns cached/discovered lists. The page composes these owners
and calls their cleanup when replacing or closing a modal. Provider detail reads
also cancel on closure. Late query results, save errors and draft cleanup cannot
alter a replacement window. Configuration persistence, formatting policy and
model inference remain existing shared operations; they are not duplicated.
The output-limit editor uses the existing configuration provenance owner; it
does not keep a second frontend source-of-truth for advertised versus manual
limits. `usage-data.js` supplies the common value formatter for service/model
tables, overview totals and session bills. Aggregation sums coverage counters
alongside usage: absent usage is `—`, reported zero is `0`, and partial totals
carry the existing coverage marker.
Performance navigation stays mounted during data refresh; overview metrics are
plain facts rather than six equivalent navigation buttons.

Raw stream observations own first/last content timing before projection. Outcomes
combine those timestamps with reported usage, preserving whole-call speed and a
separate generation rate. The ledger owns aggregates; frontend controllers only
format them. Missing stream timing never falls back to the old whole-call rate.
`request_outcome/performance.rs` owns operation timings and rate validation;
the outcome finalizer only coordinates accounting, publication and completion.
See [performance metric fields](diagnostic-journal-spec.md) for the wire contract.

Dialog navigation passes an explicit `back` callback to the shared modal shell.
The shell invokes navigation callbacks without forwarding the DOM click event.
The parent supplies a `reopen` callback for child transitions; service views carry
their service identity and view type. Service names open information, while the
row's gear opens model settings. Information and settings have separate entries
instead of tabs. Account information omits sign-in origin and puts reset/removal
beside the account identity; provider information retains a connection-settings
icon. Root dialogs hide Back, while X clears
navigation and closes the dialog. Replacing a view runs its existing feature
cleanup. Model editing uses this shell instead of separate shadow header buttons,
retaining its manager search on return. The call-outcome dialog remains an overlay:
its single Back control or Escape removes it without rebuilding the report.
Root dialog close controls remain separate. Headers stay outside the scrolling body.

```mermaid
flowchart LR
  Parent[Parent feature and selected state] -->|explicit reopen callback| Child[Child feature]
  Child -->|back callback| Shell[Shared modal header]
  Shell -->|Back| Parent
  Shell -->|X and cleanup| Closed[Closed]
  Report[Report and filters] --> Overlay[Call outcomes overlay]
  Overlay -->|Back removes overlay| Report
```

HTTP error serialization shares a status/body/retry-header function.
`api/failure_response/stream.rs` owns the common SSE/WebSocket error detail;
WebSocket does not allocate an SSE envelope to extract that detail. Native
pre-output conversion reuses the router's bounded Retry-After parser. Wire
contracts remain distinct and are exercised at the actual server interface.

Styles are embedded as a separate static asset in their original cascade order.
All assets ship in the EMP executable, with no new framework, development server
or frontend build pipeline. Existing page event handlers bind the features'
public operations. Shared dialogs, account presentation and migration controllers
keep rendering and state ownership in their respective modules.

Behavioral checks exercise login expiration versus upstream authentication
errors, expired bookmarks, rejected settings, current activity
snapshots, diagnostics close/cancel behavior and the shipped script order.
The real server test also fetches the page's referenced assets before login.

#### Frontend development and acceptance

`catalog-display.js` owns model-directory rendering, search, display-name editing
and readable source/model labels. It reads the current management snapshot through
`getState` and exposes operations to the page's existing event bindings. Rendering
does not initialize or mutate presentation settings. The module owns its context
preference save state; request failures retain the existing rollback and notice.
The fixed page controls and normalized catalog fields follow their API/DOM
contracts instead of repeating shape/existence checks at each render.

Gemini's native stream adapter and Chat projector form one `StreamProjection`
variant. Other protocols cannot carry a detached Gemini adapter; completion,
termination and tool-signature handling retain their existing owners.

`emp-config/src/config/service_names.rs` owns name-conflict checks and retained
account/provider names for both configuration saves and migration imports.
`route_aliases.rs` owns published route names and resolution.
Catalog publication uses that resolver once for every proposed readable name;
persisted route IDs and former names retain their existing precedence.
New names cannot contain `/`. Validation includes newly imported historical
names and changed subscription prefixes, preventing them from taking another
service's route. Unchanged legacy names remain readable. Partial updates do not
insert a null account list while preserving names. Model management disables
Refresh during its initial catalog read, then permits an explicit fresh read.
Catalog publication, ETags and runtime observation share the application-level
`client_catalog` projection. Both pending and verified runtime expectations use
its published IDs. Presentation keys accept the same `@` version separator as
model IDs. Vertex file uploads capture their original form and inputs; a completed
read applies only while that form remains current.

Local acceptance on **2026-11-12 UTC**, using the unreleased 0.13.29-based tree:

- Six route-alias and seven migration-import contracts cover retained names,
  identity conflicts and rollback. Four router Vertex contracts and three
  application contracts cover tools, separated reasoning, OAuth refresh and
  persisted signatures across restart. Storage failures use standard I/O errors;
  the router retains its sanitized public error messages.
- `e2e_external_aliases.py` uses the installed **Codex 0.167.0** with a synthetic
  upstream. Fifteen upstream requests cover canonical/readable HTTP, SSE and
  WebSocket routes, Unicode names, renamed-provider/subscription/aggregate
  conversations and Local Key catalog visibility, without duplicate dispatch.
- Browser checks cover directory search and context preference persistence,
  Vertex credential changes, 400-model management, aggregate/gateway actions in
  both languages, ten navigation cases and 64 delayed-dialog outcomes. Migration
  navigation covers import/export/tunnel state, timeout/retry, duplicate names,
  identity merging and delayed commit completion. Model and chart fixtures supply
  the required route metadata and bucket duration.
- Workspace library Clippy passes with warnings denied. Rust formatting,
  changed JavaScript/Python syntax and whitespace checks pass. These runs use
  isolated temporary state and synthetic upstreams; they do not certify live
  providers or Windows/macOS packages.

Follow-up rescan on **2026-11-12, 12:59 UTC**, using the same unreleased tree:

- All 169 state tests passed. The final focused run passed eight route-name,
  eight configuration-merge and seven migration-import contracts. A changed
  subscription prefix reproduced a collision before the fix and was rejected
  afterward. Earlier HTTP evidence also reproduced an existing route changing
  from 200 to 404 after a conflicting historical-name import.
- The expanded application-library run initially had 358 passing, nine failing
  and 20 ignored tests. All nine failing cases passed focused reruns: catalog
  tests now expect published display names, account fixtures use unique names,
  and the Local Key startup fixture supplies an external model. The SSE and
  retry cases passed unchanged in isolated reruns. The complete application
  library was not rerun after these corrections.
- The 12 frontend contracts passed after supplying their required display-name
  dependencies. Browser E2E passed model refresh during initial loading, Vertex
  forms and migration navigation. Codex 0.167.0 completed 15 synthetic-upstream
  requests for readable and historical routes; public config endpoints rejected
  slash names and conflicting historical imports. No live provider was called.
- Workspace library Clippy with warnings denied, Rust formatting and the
  isolated debug build passed. Production EMP was not restarted.

Review-fix verification on **2026-11-12 UTC**, using the same unreleased
0.13.29-based tree:

- Before the fixes, focused contracts reproduced Vertex connection overwrites,
  dropped provider aliases, rejected versioned presentation keys and missing
  runtime catalog recognition. A real browser reproduced a delayed file read
  overwriting the next form's credential draft.
- After the fixes, all 172 state tests, 15 authenticated management HTTP
  contracts and two startup/sideband contracts passed. Vertex migration covers
  API keys and service accounts across changed project, location or auth mode,
  and confirms identical connections still merge. The external import contract
  saves and reloads encrypted configuration before resolving every old name.
- Browser acceptance passed current-form file reads, navigation and closure
  during pending reads, and saving a versioned Claude display name. The shared
  Codex control-socket contract now recognizes a published service name that
  differs from its internal ID. Strict workspace library Clippy passed.
  All fixtures use synthetic credentials; no live Vertex request was made.
- The installed Codex 0.167.0 completed the 15-request readable/historical-route
  regression without duplicate dispatch. Migration browser acceptance passed
  import/export/tunnel navigation, delayed previews and commits, and identity
  merging in both languages and themes.

Additional Vertex review verification on **2026-11-12 UTC**, using the same
unreleased 0.13.29-based tree:

- Before the fixes, targeted contracts reproduced duplicate-name failure on ADC
  reimport, missing thought-only output counts and a missing reported Gemini
  version. Browser acceptance reproduced the built-in GLM form failing to save.
- After the fixes, nine migration contracts and six router Vertex contracts
  passed. The migration identity matrix includes keyless ADC as well as API keys
  and service accounts. Gemini covers missing usage, explicit zero, thought-only
  output, combined output, and model-version-only streaming frames.
- Two TLS-backed application contracts passed. Complete and streaming Gemini
  requests ending at `MAX_TOKENS` persist seven reported thought tokens as output
  and retain the reported model version in `/api/calls`. The signature/restart
  contract also passed. Two environment-dependent Vertex contracts remained
  ignored in this run; no live Google credentials were used.
- Browser acceptance passed GLM preset creation and the existing Vertex forms,
  credential navigation and versioned-name saves. Strict workspace library
  Clippy, formatting and the isolated debug build passed.

Release close-out on **2026-11-12 UTC**, using the **0.14.0** candidate:

- Gemini streaming now keeps its native adapter and Chat projector in one
  protocol variant. Removing the detached optional adapter preserves normal,
  terminal, error and signature behavior without an impossible-state assertion.
  Catalog rendering reads one management snapshot and trusts its normalized
  collection fields; startup still handles an unavailable snapshot.
- Local checks passed 77 router tests, 28 state contracts, 33 application
  contracts and 26 frontend checks. Nine browser/Codex E2E groups cover Vertex,
  model management, delayed dialogs, migration, Local Key login, gateway and
  aggregates, routing, review navigation and readable aliases.
- The two previously ignored Vertex contracts were run explicitly with isolated
  state: installed Codex **0.167.0** completed the real tool round trip, and ADC
  OAuth renewal retained Gemini/Claude routing. Upstreams and credentials were
  synthetic. Strict workspace/all-target Clippy and formatting passed.
- `dev/agy` remains unchanged. Its separate native-login follow-up is excluded
  from this candidate. Production EMP and active sessions are not replaced.

Publication on **2026-11-12 UTC**, from source
`3d3e8474b979f1a5937648d47727e4144f7b8f6c`:

- [Runtime CI](https://github.com/Killow1998/EasyMultiProvider/actions/runs/43283868682)
  passed: 1,045 Rust tests, zero failures and 22 ignored tests, plus frontend,
  formatting, strict Clippy and Windows exit checks.
- [Package CI](https://github.com/Killow1998/EasyMultiProvider/actions/runs/43284663534)
  passed on Linux x64, Windows x64, Intel Mac and Apple Silicon. All six public
  [v0.14.0 downloads](https://github.com/Killow1998/EasyMultiProvider/releases/tag/v0.14.0)
  matched their published sizes and SHA-256 digests. Linux checksum, installer
  syntax, executable version and bilingual release notes matched. Intermediate
  package artifacts were removed after publication.
- Shadow advanced its baseline to v0.14.0 and cleared the current review list,
  retaining archived actions. Six browser checks against the published Linux
  binary passed, including Chinese/mobile and English/desktop navigation.
  These isolated checks used synthetic state and did not replace production EMP.

Settings opens three category cards. General contains display preferences,
startup and gateway connection. External services contains cross-service
collaboration, web search and decision models. Native services contains background
compaction, Ultra effort and routing. Child dialogs return to their owning category.
Existing controllers keep persistence and validation ownership; display choices
remain browser-local, and Auto Review, image and memory routes share one child dialog.
Service-row actions use labelled, tooltip-equipped icons in the order sign-in,
refresh, trends and model settings; sign-in is Native-only. The shared right edge
aligns the same actions across services. Sign-in methods reuse the existing choice
cards, including device/browser login and Other/Native destinations.

The shared dialog shell keeps its title, navigation and footer
outside the scrolling `.modal-body`. Migration, tutorials and service details
only customize their dimensions; the native request-outcome dialog uses the same
body rule. The shared body reserves a scrollbar gutter and spacing in the dialog's
outer padding, so a scrolling thumb does not touch controls or table content.
Migration bounds both the service selector and the resulting-service preview.
Service rows retain their natural height instead of shrinking inside a fixed-height
Flex column. The tunnel places selection/reception above a full-width transfer
area, with the code on the left and sender approval on the right. The code and
cancel action remain available during confirmation. Polling updates status without
scrolling or moving focus. Reception enters the shared import preview; only its explicit
confirmation writes configuration. State changes use the existing short opacity
transition and respect reduced motion.
Help bubbles state the behavior, triggering conditions and required action
directly. Keep factual limits and measured-data boundaries explicit;
avoid speculative explanations and repeated guarantee disclaimers. Maintain
Simplified Chinese and English together in the copy dictionaries.

Keep Shadow navigation stable across review rounds:

- Use **This update** for the current review and **Demos** for established examples.
  Do not append a new top-level button for each feature or change.
- Keep `reviewRows` in `scripts/shadow_frontend/preview-review.js` cumulative
  relative to the last published release, named by `reviewBaseline` in the dialog.
  Development tasks do not reset the review list. After release, advance the
  baseline and remove released entries together. Link UI changes to their actual
  interfaces; summarize backend maintenance directly.
- Keep released features available through Demos or their normal product entry.
  A new preview scenario belongs in those menus, not another toolbar button.
- Update both Simplified Chinese and English, the preview README, and affected
  browser checks together. Verify current entries, retained demos and narrow layouts.
- Preview navigation and synthetic adapters stay under `scripts/shadow_frontend`;
  promoting a feature must not include review buttons or demo state in product assets.

Default Shadow uses real management reads and candidate accounting over isolated
SQLite snapshots (`real_preview.py`, `real_snapshot.py`). The existing statistics
Refresh action replaces the snapshot; an unsuccessful refresh retains the previous
one and reports the failure. Copies retain original names, missing fields and
parent relationships. No preview adapter may fill them in to make the bill appear
correct. Credentials and rollout bodies are excluded, and production receives
only allowed GET requests. Account-scoped usage uses the running backend only
to resolve the current opaque owner fingerprint, then calculates the report in
the candidate backend too. The authenticated usage API accepts either a local
account ID or an explicit owner filter, rejects ambiguous/oversized filters and
uses the same ledger selection in both cases. This avoids copying credentials or
guessing identity from cached labels. Browser drafts are private to each launch.
Statistics use the product usage API in both preview modes. The retired Python
aggregation endpoint is removed; the bridge does not maintain a second selection,
pricing or conversation-attribution implementation.

`local_backend.py` owns local HTTP requests and disposable EMP process startup,
environment isolation and cleanup. Real snapshots use it directly. The acceptance
fixture composes the same launcher with its synthetic upstream and sample config;
real snapshot refreshes do not import that factory or start its unused server.

Synthetic demos require explicit selection and a separate disposable origin;
they offer a return to real data. They cannot be the default review, silently
replace failed reads or serve as evidence of real-data accounting correctness.
Both pages share one navigation table (`preview-review.js`). Demo-only scenario
handlers (`preview-actions.js`) and lifecycle simulation (`preview.js`) stay off
the real-data page. Navigation
consumes a deep link once after the first successful configuration render, without
readiness polling or chained dispatcher replacements. Preserve the gallery write
guard and the help panel's internal-focus guard: removing either causes an observed
browser regression. Acceptance tests check these behaviors rather than requiring a
particular number of HTML child elements.

Frontend changes are reviewed in an interactive local **shadow frontend** before
integration into the running application. It serves the candidate UI on a separate
loopback origin and reads the running EMP's real management data. Preview edits
remain in that origin's private browser storage; they do not save production
configuration or execute account, inference, installer or lifecycle actions.
The bridge forwards only explicitly allowed read requests and reuses the existing
management session server-side, without exposing or rotating production credentials.
Frontend asset updates do not require rebuilding or restarting the installed EMP.
Backend changes require a rebuilt candidate for the isolated snapshot process.
Encrypted migration preview additionally uses the optional `emp-state`
`shadow_migration_codec` example. It calls the production read-only export builder
and import planner, so account identity conflicts follow the real migration rules.
The preview bridge handles these local operations without forwarding a production
write. Decoded credentials stay in a bounded, expiring process cache; the browser
receives scrubbed configuration and an opaque draft token. Only an explicit
selected export produces an encrypted file. See the shadow README for building
the helper and the cache/re-export limits.

Shared account and lifetime renderers are supplied at the existing component
composition boundary for both formal and preview pages.
Do not slice executable component bodies to create preview variants. Migration
markup and its CSS belong to the view; the dialog owns requests/cancellation;
`migration_selection.py` owns pure package projection; the local bridge owns
private credentials and codec execution. Repeated imports merge against the
current draft and resolve cached account/provider identities without credential files.
Provider ID conflicts merge only after verifying the base URL and nonempty API key
against trusted state; distinct or unverifiable connections receive new IDs.
The mapping is shared by model routes, aliases and credential ownership. Shadow
notices only explain the computed result and never perform identity matching.
Production import continues to resolve its own stored credentials.

The right import preview permits name edits only for incoming targets identified
by the planner's existing source/token provenance. Names are staged against target
service references after identity resolution; they do not change account matching,
routes or credential ownership. Selection refreshes retain name edits without
resetting the input's focus while typing. One Import action saves the selected
configuration and names together; closing discards edits. Export projection carries
those service names into the encrypted package. Demo imports never write a draft.

The shared service-local model manager reuses the existing model editor. It owns
its cache read, search, visibility actions and return navigation; the normal
configuration owner still saves drafts. Model tests remain blocked in the preview.

```mermaid
flowchart LR
    View[Migration view and scoped CSS] --> Dialog[Dialog request owner]
    Dialog --> Bridge[Shadow-local private cache]
    Bridge --> Selection[Pure package projection]
    Bridge --> Codec[Existing Rust codec and import planner]
    View --> Names[Inline name edits]
    Names --> Dialog
    Dialog -->|Import| Draft[Redacted browser draft]
```

Retain the existing backend contracts and metric definitions. Check observable
behavior in English and Simplified Chinese, light/dark appearance and representative
window sizes and display scaling. Include real-data navigation, loading and refresh,
empty/error states, sparse charts, keyboard interaction, and modal close/cancellation.
Use one hover language across clickable controls: preserve their fills and text,
show a dotted wave around the outline, and use a small lift or icon enlargement.
Verify actual pointer hover and keyboard focus in both light and dark appearances,
including primary/secondary/danger buttons, selected controls and service icons.
For SVG/canvas interaction changes, check both Firefox and Chromium, including
Windows Edge. Confirm that the canvas contains painted dots and that normal motion
advances frames; checking only whether the overlay is visible is insufficient.
Measure SVG contours while their SVG is connected to the rendered document, and
remove temporary measurement nodes after use.
Disabled controls stay inactive; reduced-motion preferences retain a static cue.
Place paired quota rings using equal grid tracks on either side of the quota,
including container breakpoints; do not compensate with width-specific offsets.
Context settings distinguish the configured maximum, cloud default/catalog limit
and Codex's usable window. Read the effective percentage from model metadata,
using 95% only as the existing fallback; usable context is not the separate
compaction threshold. Unverified input modalities remain unknown rather than
being converted into an unsupported-image claim.

`web/context-help.js` derives the saved-config explanation shared by subscription
and external-model editors: configured window, effective usable window and normal
compaction trigger are separate quantities. Preserve explicit Codex overrides;
custom subscription windows use the default 90% trigger, while external catalog
entries publish 80%. Runtime/profile/CLI overrides may supersede this projection.
Async compaction has a separate full-window trigger (65% unless configured), not
a promised retention ratio. Its switch is explicitly Beta and defaults off for
clean settings; retain a user's existing value until they choose an override.
Saving requires Codex to reload its configuration; the help recommends restarting
Codex or the desktop/IDE backend, without restarting EMP or interrupting a session.

Ultra's concrete effort is a separate family-scoped `ultra_reasoning_efforts`
preference. An absent entry follows official metadata, including later refreshes.
The catalog builder changes only `multi_agent_reasoning_effort` on Native and
imported subscription entries that advertise both Ultra and the selected concrete
effort; unsupported saved values fall back to upstream metadata. Ordinary efforts,
collaboration instructions and route aliases remain independent. The native-service
settings dialog identifies models by their upstream names, offers the supported-effort
intersection for each visible family and asks users to restart Codex Runtime after
saving. Display aliases remain in the model catalog. Selection/export/import retain
only relevant family preferences, while older clients cannot erase an omitted map.
No external Auto Review selection is added by this setting.

Default labels name the resolved values: Ultra uses unmodified catalog metadata;
memory routing uses the original Codex preferences, including those retained in an
active EMP ownership journal. Unset memory stages display the upstream defaults:
`gpt-5.6-luna` for extraction and `gpt-5.6-terra` for consolidation, verified against
Codex [0.163.0](https://github.com/openai/codex/blob/rust-v0.163.0/codex-rs/model-provider/src/provider.rs)
and [0.164.0](https://github.com/openai/codex/blob/rust-v0.164.0/codex-rs/model-provider/src/provider.rs).
These are display fallbacks; selecting the default restores the original settings
and does not pin either model in `config.toml`. Recheck these two constants when
updating Codex compatibility. Extraction and consolidation overrides are independent.

External-only onboarding uses `emp_codex::configuration::local_auth` under the existing
integration operation lock. When `auth.json` is absent, a private ownership
journal stages an `emp-local-` API credential and publishes it without overwriting
an existing file. Restore removes only an unchanged, owned credential. Caller
authentication accepts the local key, while native forwarding rejects it and
never sends it upstream. Existing subscription/API authentication is retained.
Native subscription consumers share one validated credential-header reader.
The presence of
`auth.json` alone does not make Native eligible; local/API keys and invalid files
must not prevent Auto Review from selecting an imported subscription.

`emp-codex::quota::DeviceLogin` reuses the verified executable, isolated home,
bounded pipes and child-tree cleanup of the quota helper. Official app-server
device-code RPC returns only the verification URL, code and status to the browser.
`services/native_login.rs` owns separate pending operations for Native replacement
and subscription import. Native replacement installs credentials only if the
original authentication is unchanged, then requests a Codex Runtime restart.
Other subscription sign-in uses the existing account/vault transaction and preserves
Native authentication. Cancellation cannot affect the other destination. The
Add Service chooser offers device-code sign-in and one auth.json form for both
file selection and pasted JSON. Before requesting a device code, the user chooses
Other or Native. Other adds an imported subscription without changing the current
Codex authentication; Native explicitly replaces the current subscription or
local/API key and requires a runtime restart. The destination is locked while the
device-code job is pending; cancel it before changing destination. The auth.json
form always imports as Other. Both import paths refresh the shared catalog.
EMP does not stop an active runtime.

Native-to-local-key conversion uses the same account matching as subscription
import. Keeping an existing Other account retains its name and model settings;
removing Native does not remove Other accounts. `services/accounts/import.rs`
resolves each import into validated credentials, an account ID and metadata,
then owns the refresh lock and configuration/file transaction. Storage does not
repeat credential validation. Native sign-in changes share the runtime restart
notification without changing integration or quota-update ordering.

LAN migration is a transport for the existing encrypted `.emp` package and
session-bound import preview. Its entry reuses the Add Service choice cards for
Import, Export and Tunnel. Import opens a package before using the same service
and model selection view as Export; the data source and final commit differ.
The retired homepage import/export functions, hidden file input, pending-file
state and unused copy are removed. The migration controller owns file selection,
preview and submission for both transports; there is no second frontend import path.
Back returns to the immediate parent and retains the form nodes, including file
selection, passwords and tunnel code. Closing the root drops those drafts.
Each working view takes its height from its content, bounded by the viewport.
Service selectors and preview lists scroll within bounded regions. The dialog body
handles remaining overflow in small windows; the title and import/export footer stay visible.
Views with inline actions do not reserve an empty footer or status row.
Reveals use 250 ms fades and respect reduced motion. Transfer polling does not
collapse the service chooser. The tunnel
page owns separate send and receive states; returning from the import preview
retains the received package token rather than consuming the code again.
`if-addrs` enumerates usable private IPv4 interfaces without shell commands.
Selection prefers an active LAN interface over a VPN/TUN route, then uses the
operating system route preference. The UI has no address or adapter controls.
The selector returns one address directly rather than building and deduplicating
a sorted list that callers immediately discard. Removing LAN priority in the
ablation selected the TUN route and failed the existing behavior regression, so
the priority rule remains.
Its 49-character code carries a version, private
IPv4 endpoint and 232-bit random secret. The receiver sends a nonce and HMAC
proof rather than the secret; the sender requires explicit approval before
transmitting the encrypted package. The server fixes code lifetime at five minutes;
clients cannot change it. Each code is
consumed once. Transfer size, connection reads and delivery time are bounded;
cancellation closes the listener and drops the package. The receiver still uses
the existing service selection, conflict resolution and explicit import commit.
No discovery server, cloud relay or automatic firewall change is introduced.

Onboarding acceptance exercises installed Codex against a synthetic Responses
upstream, authentication cancellation/replacement and two isolated EMP instances.
Shadow keeps real source data read-only; its onboarding/LAN entries use the same
product UI and backend with explicitly synthetic device login and loopback peers.

`emp_codex::configuration::preferences::CodexPreferences` owns only async-compaction and
the two memory model keys through separate compare-and-restore journals. Writes
share the integration operation lock; restore and exit retain unrelated TOML,
comments, thresholds and memory permissions. A prepared write records its prior
value so interrupted updates remain recoverable. Typed apply/rollback entries own
both groups; callers do not assemble journal writes. Apply stops on the first
error, while rollback attempts both groups even if one journal is unavailable.
The configuration owner rolls back rejected writes and failed commits without
persisting the rejected configuration. Extraction and consolidation have independent
GPT selectors. `memory_extraction_model` owns `memories.extract_model`; the existing
`memory_model` field owns `memories.consolidation_model`. When loading a legacy
configuration without the extraction field, normalization preserves its former
two-stage behavior by copying `memory_model` once. An explicit empty value restores
only that stage's original Codex setting, including an absent key, without changing
the other stage. Partial resets compose from the journal's original values, never
from the last EMP override. The two default labels resolve each original model
separately. Selecting a model sets that stage's client-side context budget after
restarting Codex; it never enables memories.
`memory_extraction_effort` and `memory_consolidation_effort` are EMP-only
preferences. Empty values retain Codex's effort; 0.167 uses Low for extraction and
Medium for consolidation. The selectors use the model's advertised concrete
efforts. Changes apply to subsequent memory requests without changing main-turn
effort or adding unsupported Codex configuration keys.
`services/memory_routing.rs` serves HTTP and WebSocket at the same preparation
boundary. Account selection and final route preparation share one configuration
snapshot, including when the memory override is disabled; concurrent settings
edits cannot substitute a second configuration midway through that decision.
Per-chat extraction follows its latest durable main-call subscription;
external chats, global consolidation and unconfirmed sources use Native. Known
unavailable or exhausted accounts pause visibly without switching subscriptions.
Request kind selects the corresponding preference in both HTTP and WebSocket;
pause status carries the stage so its explanation appears under the correct selector.
The same boundary applies effort to the root reasoning settings and the latest
inline configuration update, preserving other fields and earlier updates. Memory
outcome receipts read this routed effort rather than stale client turn metadata.
Memory work has distinct call labels; global consolidation is not charged to the
single conversation that happened to launch it.

macOS uses the transparent monochrome brand asset as a native template image;
AppKit supplies its menu-bar coloring. The browser preview illustrates that asset
on light/dark backgrounds, independently of native macOS menu acceptance.
Confirm that preview edits leave production settings and the active runtime intact.
Do not run unrelated suites or paid inference to verify presentation changes.

Preserve the accepted Codex 5h unlimited presentation in both bar and ring modes:
when a completed quota query does not report a 5h limit, display `233%`, the fixed
text `1m111s`, and the multicolor flow effect. Keep these values unchanged when
switching between remaining and used views. They are presentation constants, not
measured quota or a real reset timestamp; do not write them into quota records,
trend history or accounting. Pending queries, failed queries and missing account
data must retain their own states, rather than being treated as unlimited. Include
this behavior in frontend acceptance for both modes, languages and themes.

Keep one intended preview process, remove task-created browser/test scratch after
verification, and record the preview location and results in the existing development
record. After each shadow frontend change is completed and accepted by Xian,
summarize the accepted changes and explicitly ask whether to migrate them into the
official frontend, unless Xian has already authorized that migration for the current
scope. Acceptance alone does not authorize integration, publishing or replacing the
running application. Once migration is authorized, use the shared presentation
modules, verify the official embedded assets and actual page, and explicitly report
whether the result is preview-only or included in the official frontend/release.

### 8. Service lifecycle owns its worker handles

`lifecycle.rs` holds background thread handles directly in a `Vec<JoinHandle<()>>`.
Only the server owner registers and joins them; workers receive shared application
state, never the handle list. One private spawn operation registers every successful
spawn. The previous shared mutex, four registration branches and unwrap/poison
failure paths are removed.

`lifecycle/startup.rs` assembles state and starts workers in the existing order.
The single-use session-construction wrapper and its copied options object are
removed. `lifecycle/connections.rs` owns accepting and admitting HTTP connections;
`services/quota/sampler.rs` owns quota deadlines and waits. Shutdown still closes
admission, restores integration, wakes and joins workers, then drains credential
operations and saves rotations. Quota sampling keeps its existing schedule and
condition-variable lock; this refactor introduces no event framework or new policy.
The duplicate health test is folded into the idle-listener shutdown contract with
both unauthenticated status/body assertions retained.

## Target ownership

This is a logical arrangement inside the existing executable, not a proposal
for separate services or one new crate per box.

```mermaid
flowchart TD
    Codex[Codex runtime] --> Wire[HTTP / SSE / WebSocket adapters]
    UI[Web UI feature modules] --> Admin[Management HTTP / SSE adapters]
    Wire --> Turns[Turn preparation and execution]
    Turns --> Models[Model directory]
    Turns --> History[History and context]
    Turns --> Routing[Native / external HTTP / Claude CLI execution]
    Routing --> Protocol[Protocol projection and transport]
    Admin --> Accounts[Account and credential operations]
    Admin --> Config[Configuration operations]
    Accounts --> Config
    Models --> Config
    Turns --> Outcomes[Usage and diagnostic outcomes]
    Admin --> Lifecycle[Integration and update lifecycle]
    Accounts --> Feed[Management-change feed]
    Models --> Feed
    Outcomes --> Feed
    Lifecycle --> Feed
    Feed --> Admin
```

The feed arrow back to management represents event delivery, not a source-level
dependency on the HTTP adapter. Composition injects the required references.
Command results still return directly or through operation receipts.

## Execution order and acceptance

1. **Turn resolution/preparation:** bring the repeated operation behind one
   interface; retain transport-specific error presentation and WebSocket state.
   Verify native/external HTTP and WebSocket routing, auto-review, unknown
   fields, history/tool pairing and compact's distinct routing policy using
   the existing endpoint fixtures.
2. **Cancellation:** validate interruptible teardown before further ownership
   changes, using the same isolated benchmark and cancellation contracts.
3. **Management-change feed:** remove cross-service access to quota locks.
   Verify wake-before-wait races, coalescing, shutdown and command receipts
   through existing management events and worker contracts.
4. **Configuration/account ownership:** privatize mutation and transaction
   mechanics. Verify concurrent import/refresh/migration, rejected edits,
   persistence failure and shutdown rotation. These failure cases remain
   valuable even when they require deterministic internal synchronization.
5. **Model-directory ownership:** unify source loading and publication, then
   measure whether a cached snapshot is worthwhile. Verify credential changes,
   external catalog changes, last-good retention, route selection and ETags.
6. **Transport-neutral outcomes:** relocate native/history/compaction response rendering and decouple
   telemetry from routing policy, retaining statuses, headers and terminal events.
7. **Frontend isolation:** extract one feature at a time with its actual data
   dependencies. Verify the affected interactions and unchanged wire contracts.

After these changes, reassess whether update/usage/diagnostics warrant separate
crates. Their current placement alone does not justify a new dependency layer.

Prefer existing observable contracts over additional helper tests. Remove a
test only when its asserted behavior is redundant or replaced at the owning
interface; retain security, concurrency, history and platform regression tests.
Dependency injection does not require a trait for every function. The existing
`HistoryReader`, HTTP client, integration manager and cancellable-await helper
earn their interfaces by concentrating real repeated work.

A private implementation change should normally need its module's tests and
the affected consumer contract. A public contract or lifecycle change still
needs its consumers checked. Modular design reduces that scope; it cannot
make cross-module behavior require no integration verification.

## Status of this local pass

The seven bounded ownership steps above are implemented and verified locally.
They do not mean every application module has been redesigned. Remaining page
features and the Responses adapter's compaction/Claude orchestration can be
evaluated in later work. They do not justify a new framework or splitting all
existing crates.

Acceptance: Linux workspace and focused endpoint/CLI/browser-behavior checks
passed; see [measured results and limitations](performance-profiling.md).
Two older tests needed their setup/expectation aligned with existing automatic
activation and explicit restoration behavior. Production startup/restore rules
were kept intact. No release or cross-platform execution is implied by this
local completion.

## Continuation: external execution (2026-10-04)

Status: implemented and verified locally. Existing uncommitted work is preserved.

Apply Codebase Design's deletion test and test through the same interface used
by callers. Preserve the existing working tree and the Codex-only runtime scope.
No new product features, plugin framework, crates or production deployment.

1. **Own external attempts.** Complete HTTP requests currently own protocol
   candidates, retries, delay, activity and completion accounting in their HTTP
   adapter. SSE and WebSocket openings repeat that policy in provider helpers.
   Give external execution two concrete operations: complete a response or open
   a stream. Keep the shared attempt loop private. Its interface returns the
   existing response/stream or a typed error; callers do not select retries.
2. **Separate error presentation.** Router and Claude execution return domain
   errors. HTTP/SSE/WebSocket adapters render them. Retain distinct pre-output
   HTTP errors and post-output terminal events, Retry-After, public redaction
   and the existing status/code/message contracts. Do not force different wire
   contracts into one lossy universal error structure.
3. **Remove obsolete surfaces.** Replace the two stream-opening wrappers and
   their duplicated caller branches with one optional cancellation input.
   Keep complete-response accounting separate from the lifetime of an opened
   stream. Relocate existing presentation tests to their owning module; add an
   endpoint regression only if existing contracts miss an affected behavior.
4. **Verify and record.** Run the affected external HTTP/SSE/WebSocket, retry,
   cancellation, history/compaction and Claude error contracts. Run formatting
   and strict application Clippy after the focused tests. Record outcomes here
   and in the existing local progress log. No CI, release or live-account tests.

Interface choice: a public generic turn pipeline would make every caller learn
operation variants, observer hooks and transport details. Concrete complete/open
operations hide those facts; a private attempt implementation can still share
policy. Native forwarding, Claude process execution and WebSocket continuation
remain concrete because their lifecycles and retry rules differ.

Dependency/test seam: use the existing HTTP client against loopback upstreams
and actual EMP endpoints. No new provider trait or test-only public interface
is needed. Acceptance concerns returned status/events, upstream request count
and path, cancellation, one usage receipt, and protocol observation persistence.

Results: 45 focused Linux contracts passed, followed by four installed-Claude
CLI contracts using temporary homes and synthetic loopback CPA responses. Two
local-login contracts remained ignored because they require their separate
host-egress setup. Strict application Clippy, formatting and diff checks passed.
No full workspace rerun, new performance claim or cross-platform result is
implied. The existing router wire renderers were preserved verbatim; one Claude
presentation test moved with its owner, and two catalog tests now assert the
typed refresh result. No extra helper tests or plugin abstractions were added.

## Continuation: implementation ablation (2026-10-08)

Status: implemented and verified locally, preserving the existing pending work.
This pass changes internal ownership only; it adds no product features and does
not deploy, publish a release or run CI.

| Owner | Responsibility hidden from callers | Removed duplication |
| --- | --- | --- |
| Claude process command policy | Isolated environment, platform setup and inference/auth/control arguments | Inference and control commands share one environment constructor |
| Claude process lifecycle | Bounded pipes, cancellation, timeout and child-tree cleanup | Removed the default-timeout forwarding function and quota-only forwarding function; quota requests belong to the quota query |
| Claude response projection | CLI result parsing, tool restoration and response usage | Request construction no longer contains response implementation or its tests |
| Claude relay transcript | Exact prepared-history comparison, permitted CLI metadata and tool carrier validation | Relay orchestration uses one validation result instead of knowing both validation steps |
| Router request policy | Model/route agreement, stream mode, supported dialect and reasoning-effort projection | Complete and stream execution share the same validation, retaining their different errors |
| Frontend call reports | Activity selection, call query, rendering and stale-response protection | Removed the request-details forwarding asset and its page aliases |

The Claude entry files went from 876/831/879 lines to 301/158/133 lines for
process/projection/relay respectively. Their private production children range
from 299 to 369 lines; existing tests moved to their owners without changing
the security assertions. The router entry went from 665 to 482 lines. File
movement is not counted as code deletion: the measured Rust/JS/HTML/CSS source
set decreased by 16 lines overall, excluding CommonJS test and documentation
changes. The useful reduction is fewer independent implementations and fewer
rules known by callers, rather than a large apparent deletion from moving code.

One forwarding-only frontend test was removed; account selection and merged
model-selection assertions now execute through the existing call-query test,
which also exercises event coalescing, filter changes and close-before-response.
Security, tool-pairing, environment-isolation and cancellation tests remain.
No public test seam, trait, crate or generic execution framework was introduced.

Acceptance: 55 Claude tests, 12 router library tests, seven external HTTP/stream
contracts and ten browser behavior contracts passed locally. Twelve existing
Claude integration tests requiring a separately configured installed CLI remain
ignored; they were not executed or removed. Two catalog tests needed permission
to bind their temporary loopback fixture ports after the sandbox denied binding;
both passed on rerun. Formatting, strict Clippy for the affected application and
router targets, and diff checks passed. No full workspace, live-account,
cross-platform or performance result is implied by this pass.

## Claude instruction priority and context ownership (2026-10-08)

Status: implemented locally without deploying, publishing or running CI.

The adapter now combines its tool-proposal bridge prompt with the Responses
`instructions` and top-level `system`/`developer` messages in the replacement
Claude system prompt. Those instructions are removed from the user carrier,
so they are not duplicated. User-provided AGENTS content and nested role fields
inside tool results stay at their original conversation position. Claude's
default system prompt is replaced; its tools, skills, MCP and project instructions
remain disabled. Codex executes the returned tool proposals.

The remaining ordered conversation and tool definitions use one user message.
Structured history has a metadata text block followed by one complete text record
per history item; only messages and tool outputs containing supported media are
expanded into associated part records and native attachment blocks. Appending
history therefore preserves the existing content-block prefix for prompt-cache
reuse without repeating item metadata for every text part. Unstructured string
input retains the serialized text carrier. This does not implement native Claude
assistant/tool-result messages for every Codex history item. Input validation
bounds the combined system prompt and carrier, and context assessment and
calibration use the same prepared projection. The relay still validates the
complete ordered content and preserves the CLI's cache breakpoints.

EMP owns the configured history budget and compaction. Every inference command
disables Claude Code's independent compaction and passes the requested output
limit, falling back to the model/provider output setting. It does not overwrite
Claude Code's physical model capacity with the user history budget: doing so
made an existing short-window conversation fail before any upstream request.
The unchanged short-window end-to-end contract passes with this separation.

The selected model retains its `[1m]` tag when invoking Claude Code. The private
CPA relay removes that tag from the API model ID and preserves the CLI's
extended-context protocol headers. This selects a supported capacity mode;
changing an EMP budget does not grant additional model/account capacity.

Acceptance: 58 focused Claude tests, six installed-CLI end-to-end contracts
against isolated fake CPA servers, and the router's Anthropic passthrough
contract passed. These cover actual system-prompt delivery, tool history,
images/documents, extended-context headers and bounded history compaction.
The six remaining opt-in contracts were not run. No real subscription, cloud
1M-token workload, full workspace or cross-platform result is implied.
Formatting, strict Clippy for the affected application/router targets and diff
checks also passed.

### Request-owned Claude tools (2026-10-16)

Claude CLI inference uses a fixed structured-output schema. The complete client
tool definitions travel with the ordered conversation through stdin, so adding
tools does not enlarge the command line. Context assessment uses the same schema
and prepared input. There is no separate request-sized tool-schema limit.

Returned proposals are checked against the current request's tool names,
namespaces, kinds and `tool_choice`, including tools loaded through Tool Search.
An omitted scope or a qualified spelling is restored only when one allowed
identity matches. Ambiguous, unknown, wrong-scope and wrong-kind proposals fail
before delivery. Codex retains tool execution; Claude's host tools stay disabled.

The private `projection/tools.rs` owns identity collection, allowed choices and
unambiguous resolution. Response assembly borrows the validated proposal instead
of cloning its JSON tree. Removing the choice filter makes the existing discovered-
tool contract fail; this guard and its behavioral coverage are retained.

Image routing likewise keeps selection, account affinity and transport separate.
Automatic selection evaluates each eligible account's capacity once and retains
the first highest known balance, preserving Native/import order on ties. It builds
only the selected route. HTTP contracts cover unknown balances, equal balances,
unusable accounts and existing-image affinity through the normal request boundary.

This is a client-owned proposal loop, using EMP's replacement system prompt and
serialized history, rather than the native Claude Code agent loop. Protocol
round-trip tests establish transport and identity preservation, not equal model
task performance. A future semantic mapping must preserve arguments, results,
history and command-session behavior, and be evaluated on completed tasks before
changing the default. Renaming tools alone does not establish that equivalence.

For the external OpenAI Responses endpoint, `additional_tools` remains at its
input position and tool-search results append their loaded schemas there.
Only the documented HTTPS `api.openai.com/v1` or `/v1/responses` endpoint opts
into this path. The top-level tools and instructions retain their prefix;
other Responses endpoints, Chat and Anthropic retain schema flattening.
Completion, streaming and context assessment share this selection. Name
collision checks and allowed-tool restrictions apply to in-place schemas too.
One indexed schema check covers both catalog locations. Identical top-level
repeats collapse in their original order, while in-place loading boundaries
remain intact. Projection moves the request-owned input through conversion,
avoiding another complete copy of conversation history.
This preserves the documented cache structure, without claiming a measured
cache hit rate or token saving.

## Service detail ownership (2026-10-08)

Service badges now own information and editing navigation. Codex account dialogs
switch between account information and existing model settings; provider dialogs
switch between service information and existing connection settings. The list
keeps refresh, trend and provider model actions without a separate Edit button.
No account/provider identity or configuration-save contract changed.

`service-usage.js` renders lifetime summaries for both account and provider
dialogs. It combines the selected owner's existing usage groups by upstream
model ID, summing reported tokens and priced costs across dates and tiers.
Unknown usage remains unknown, and known zero-cost records remain zero.
The detailed Usage page and ledger retain their category/tier/time breakdowns.
Provider dialogs filter the owner before aggregation; stale dialog replies
remain discarded. This removes the duplicate rendering policy without changing
stored records or pricing.

The self-contained service preview was refreshed. Twelve frontend behavior
contracts passed, including badge navigation, owner isolation, model grouping,
partial usage and zero costs. The application build, formatting, strict Clippy
and diff checks passed locally. No CI, release or production restart occurred.
First-use onboarding is documented as a proposal, not implemented behavior.

### Installed CLI short-request verification (2026-10-09)

Claude Code 2.1.293 completed a real Haiku 5.5 low-effort request through an
isolated EMP using the configured CPA endpoint and authentication. With a 1024
output-token ceiling, the direct request finished in approximately 9.94 seconds:
1156 input tokens (1154 cached), 376 output tokens, and one correctly projected
Codex tool proposal. System instruction precedence was verified against a
conflicting user instruction. Production configuration and services were untouched.

The earlier 256-token ceiling exhausted the budget in thinking before any
structured proposal was produced. Upstream SSE included message_stop and the
stop reason max_tokens. Replaying that response locally reproduced the wait,
without another model call. That verification identified the missing output-budget
error path; the local fix is described below.

### Claude output-budget termination (2026-10-09)

The CPA relay recognizes Anthropic JSON/SSE stop reasons `max_tokens` and
`max_output_tokens` before delivering the response to Claude Code. Local-login
and media calls expose partial CLI events; their stdout reader recognizes the
same terminal reasons. Both paths cancel the owned CLI process and return
`claude_cli_output_budget_exhausted` through the existing response/error channel.
The configured output limit remains unchanged, and EMP does not retry inference.
The failure journal records the `output_budget` stage without response content.

Two focused parser/process contracts passed. An installed CLI contract against
an isolated fake CPA passed JSON and SSE responses, including streamed downstream
delivery, and asserted one upstream request with the original 256-token limit.
Two normal installed-CLI contracts also passed for tools, text and media.
These checks do not constitute a new real-provider or real-subscription test.

### Usage service hierarchy (2026-10-09)

The Usage window groups query results by Codex subscription, Claude Code/CPA
and API, then combines matching model IDs within each type. Expanding a model
shows the original service/account and tier rows. Removed or unknown providers
remain under Other records rather than being assigned a guessed type.
The shared service-usage renderer also retains owner-filtered lifetime summaries.
The ledger, time/source filters, pricing and chart queries are unchanged.
Thirteen frontend behavior contracts passed, including aggregation, service
classification, unknown fields, escaping and preservation of the query rows.

## Current architecture and lifecycle ablation (2026-10-11)

Codex remains the agent runtime: it owns tools, permissions and session execution.
EMP owns service credentials, model selection, necessary protocol adaptation,
transport, history preparation and observations. The runtime path is:

```mermaid
flowchart TD
    Codex[Codex runtime] --> API[emp-app: Responses HTTP / WebSocket]
    API --> Prepare[Request preparation and immutable route]
    Prepare --> Native[Native subscription forwarding]
    Prepare --> External[External HTTP execution]
    Prepare --> Claude[Controlled Claude CLI adapter]
    External --> Router[emp-router: upstream request and stream]
    Router --> Protocol[emp-protocol: necessary protocol projection]
    Router --> Transport[emp-transport: HTTP / SSE / WebSocket]
    Native --> Transport
    Claude --> Relay[Private relay and bounded process lifecycle]
    Transport --> Upstream[Selected upstream service]
    Relay --> Upstream
    Prepare --> History[emp-context and emp-codex: history / context]
```

The nine crates retain their existing boundaries; this pass adds no crate,
plugin bus, universal internal message schema or new product capability.

| Crate | Responsibility |
| --- | --- |
| `emp-app` | Listener/UI, application composition, request workflows and mutable service owners |
| `emp-domain` | Route identity, model/provider capability values, usage bounds and session metadata |
| `emp-router` | Upstream request/stream execution and protocol selection |
| `emp-protocol` | Responses, Chat and Anthropic projections and tool/stream state machines |
| `emp-transport` | Connections, proxy/TLS, HTTP framing, SSE and WebSocket transport |
| `emp-context` | History pairing, context budgeting and compaction algorithms |
| `emp-codex` | Concrete Codex runtime/catalog/history/quota integration; configuration leases, conflict detection and restoration in `configuration` |
| `emp-state` | Persisted configuration, credentials and accounting |
| `emp-storage::diagnostics` | Diagnostics storage |

Crate dependencies are acyclic, and none of the libraries depends on
`emp-app`. `xtask` is build/release tooling, not a runtime crate. The complete
source dependency graph is defined by the Cargo manifests.

The latest change removes frontend lifecycle knowledge from the page entry:

```mermaid
flowchart LR
    Compose[index.html: compose owners] --> Events[management-events.js]
    Compose --> Trend[quota-history.js]
    Compose --> Reports[statistics.js and call-reports.js]
    Compose --> Services[service-list.js and account-details.js]
    Feed[Backend management SSE] --> Events
    Events --> Dispatch[Page routes notifications to owners]
    Dispatch --> Reports
    Dispatch --> Services
    Dispatch --> Trend
    Trend --> Query[report-query.js: cancellation and newest-result delivery]
    Reports --> Query
```

`management-events.js` owns the connection, reader, connected state and reconnect
wait. `quota-history.js` owns trend reads, timer, chart state, zoom and delegated
interactions. Closing or superseding a window cancels its read; obsolete results
cannot write into another window. The shared report-query owner replaces the
trend's independent request-generation implementation. Page composition routes
usage notifications explicitly, without replacing feature methods at runtime.

`statistics.js` owns the common period/service/model filters and the Session bills
tab. `session-bills.js` owns its paged search and open model/task-breakdown requests,
using the same `report-query.js` cancellation owner. Closing, filtering or changing
views cancels obsolete reads; returning to Overview fetches the current filters.
Detail toggles verify both their view owner and that their row still belongs to
the current list. Native events queued before a refresh cannot claim or cancel
the replacement row's request.
The `emp-state` ledger's session index links existing accounting events without
copying token or price data. `SessionScope` resolves recorded parent relationships;
`SessionDirectory` enriches them with read-only Codex names, thread origins and spawn
edges. `services/usage/queries.rs` owns their composition for list, child-name
search and expanded detail; HTTP adapters validate parameters and render results
without assembling parent relationships or reading Codex metadata themselves.
These views share this ownership map, so
Auto Review, Sidechat and nested agents belong to one main-conversation bill.
Ambiguous ownership stays unassigned. Bills and chart detail share their reconciled
selection and aggregate projection. See [usage accounting](usage-accounting.md#session-bills)
for attribution, old-history indexing and missing-price semantics.

`request_facts.rs` normalizes explicit external session IDs and bounded client labels
at the accounting entry. Non-Codex conversation receipts mark these sessions directly;
they do not require local Codex index entries. The call ledger retains `client_kind`
alongside authenticated caller identity. The device usage view groups by the
authenticated device key and follows the device connection list.
Missing session IDs remain unassigned in bills; call details display available
client/device names without inferring sessions from addresses or request IDs.

Codex subscription quota sampling remains scheduled backend work at 44-second deadlines. Its
existing sampler now owns target selection and worker aggregation. Up to four
scoped workers borrow their inputs and each writes only its own counter; joining
aggregates those counters. This removes the shared counting mutex, reference
count copies and per-worker cloned batches. Account refresh/credential locks,
deduplication, shutdown checks and durable storage remain at their existing
boundaries. A joined worker's earlier counts remain available even if it panics.
The frontend's five-minute trend reload reads stored history; the disconnected
SSE fallback reads current account snapshots. Neither is a model request.
CPA observation polling shares this backend worker and retains its own 300-second
cache; the visible page checks that cache every 60 seconds. Manual refresh bypasses
the cache. Successful observations append the pool and each enabled, fresh account's
5h/7d windows to the existing quota store, under a credential-scoped CPA owner.
Unknown values are omitted and zero stays zero. The existing 15-day retention,
point limits and chart apply to both pool and individual series. History reads
never query the observer, and recording continues with the Web UI closed.

Each Codex quota/reset helper uses a disposable credential home with plugins
disabled and a fixed relative `model_catalog_json = "quota-models.json"` pointing
to its private, bundled catalog. The config does not serialize a host path into
TOML, including paths with non-UTF-8 bytes or DEL characters.
The nonempty catalog contains one hidden placeholder; quota helpers never run
inference or publish this catalog to the user's model picker. This keeps
app-server startup from downloading a remote model catalog on every quota read,
without sharing credential directories or changing the user's Codex settings.
Native quota reads and resets use a disposable `chatgptAuthTokens` snapshot with
an empty refresh credential. The canonical native login belongs to Codex.
Other accounts may rotate credentials only when `credential_source="emp_login"`,
recorded by EMP's official login flow for adding an Other account. These accounts
retain refresh retries and their save callback, including saves before later
errors or cancellation, pending-rotation draining and shutdown flushes.
Every other source is shared: auth.json imports, retained Native logins, Team
subscriptions, migration imports, unknown sources and existing records without
the field. Shared quota reads, background samples and resets use the same
access-token snapshot as Native, with `allow_refresh=false` and no persist
callback. Neither authentication errors nor workspace-discovery retry hints
authorize a refresh. A confirmed quota authentication failure marks the account
invalid. The WebUI directs users to re-import auth.json from its original host,
sync a Team subscription, or sign in again for an EMP-managed Other. Inference and
image 401s also skip shared-account refreshes and return authentication failure.
RPC `refreshToken=false` alone does not prevent Codex's auth manager from
proactively rotating stale credentials; the snapshot removes that capability.
Each credential re-import records its current source, so importing auth.json
over an EMP login makes it shared. Saving a rotation preserves its source;
ordinary settings edits preserve the server-owned field. Migration export omits
the field and migration import discards it, including when replacing an account.
Other accounts matching the current Native identity retain their existing
Native snapshot path regardless of source.
`login.existing_other` remains unchanged: selecting an Other as Native copies
its full credentials into local `~/.codex/auth.json`. Local Codex may subsequently
rotate that shared refresh token and invalidate the original host's copy. This is
intended: choosing an Other as Native explicitly hands the login to local Codex.
`quota_catalog_download` exercises actual installed engines against a synthetic
TLS backend: native/shared reads and resets never call OAuth or change source
credential bytes, managed Other rotation is saved,
and startup does not request `/models`. Removing the local catalog configuration
must expose a `/models` request.

Regression cases are in `other_auth_contract`, native login/HTTP/image contracts,
state normalization/settings/migration tests and `quota_catalog_download`.

Execution facts now belong to the request's `RequestOutcome`: each dispatch
increments its own attempt count and records its protocol/model; scheduled
retries append bounded, content-free facts. HTTP and Claude execution create the
outcome before entering the executor. Stream opening and relay use the same
request guard. A native WebSocket 1009 fallback
also transfers its outcome into HTTP opening, preserving both attempts in one
completed receipt. The 128-row activity buffer is only a UI projection;
persistence never snapshots it to reconstruct execution history.

Codex `response.create` with explicit `generate=false` is connection prewarm,
not inference. Native transport preserves its upstream events and resumable
response ID, but its outcome records `model_prewarm_started/finished` diagnostics
without call/usage rows, performance samples, or inference calibration. Actual
inference with zero output tokens still records its reported input and outcome;
output length is never used to identify prewarm.

Subscription defaults, maximum context and effective input percentage come from
the authenticated model catalog, with bounded background refresh. EMP does not
keep per-model numeric constants for these values. Explicit user preferences
remain overrides bounded by the latest catalog maximum. API specifications and
announcements are not a replacement for the selected subscription's metadata.
The shared subscription editor stages per-model synchronization in its own
pending model-ID set. One configuration save copies the latest context override
and visibility for those IDs to peer Codex accounts and the Native root preferences,
preserving other model settings and providers. Empty input removes the override
so each subscription uses the catalog default; closing discards pending copies.
Rendering the editor does not seed context maxima or write configuration.
Subscription authentication uses Codex's online models manager: EMP publishes
`/models` and an ETag, and Codex owns TTL and response-triggered refresh. The
managed integration does not write `model_catalog_json` for subscription auth.
API-only/unrecognized-auth paths retain a file fallback for compatible older
engines; a file catalog uses Codex's static manager and needs runtime reload.
An isolated Codex 0.162.1 subscription-auth fixture loaded an added EMP model
inside the same process after a response ETag changed. This verifies catalog
refresh, not replacement of an already-open picker or a provider's physical
context capacity.

EMP does not migrate saved checkpoints in the background.

Explicit Native restoration, normal WebUI Quit and `EMP restore` still attempt
to convert eligible idle EMP checkpoints before restoring configuration. They
share the existing bounded, append-only migration and transaction backups;
native opaque reasoning and tool call/result pairs remain intact. Closed failed
turns preserve their error
records and remain eligible; closed-lineage replay excludes unfinished turns
and rollback/interruption. A nonblocking Codex coordination lock protects
the conversion and configuration restore. Active writers, their ancestors and
dependent descendants remain unchanged. The report distinguishes confirmed EMP
checkpoints awaiting conversion (`threads_deferred`) from histories not yet
classified (`threads_skipped`), retaining reason counts for each. A busy writer
or missing file alone is not evidence of a checkpoint needing conversion.
A failed history conversion does not prevent removal of EMP's routing override.
The native WebUI offers **Continue history conversion** for confirmed pending
checkpoints and **Check history** for unverified/skipped history, retaining the
normal **Enable EMP** button. Older combined deferred counts are read as
unclassified, rather than presented as confirmed pending conversions.
The outcome survives restart in a home-scoped private report. HTTP,
tray and offline Restore use the same operation. History conversion makes no
model request. Explicit restoration scans closed history; the first
conversion of a large home may take time. WebUI and tray copy identify the
operation while it runs; repeated menu actions remain disabled.
OS termination keeps its short configuration-only exit
path, rather than delaying the operating system for a history scan.

Inside `emp-codex`, `history_repair.rs` coordinates the operation and retains
its public entry points. `inventory.rs` owns read-only database discovery and
path validation. `paths.rs` shares one lazily discovered directory inventory
across writer guards, selection and replay, including failed/missing lookups.
It lasts for one repair invocation; later invocations discover returned files anew.
Resolved paths are still checked for unsafe paths, symlinks and ambiguity.
`coordination.rs` owns writer exclusion and active-fork protection;
`selection.rs` finds affected checkpoints; `planning.rs` stages selected
rewrites. Replay, checkpoint conversion, spool storage and transaction recovery
retain separate owners. These modules import their concrete dependencies
directly rather than relying on imports forwarded through the controller.

Idle WebSockets poll
for the admission-drain state and close with 1001; active executors finish or
the restore times out and reopens admission. Successful Restore Native also
reopens admission and keeps EMP's service and management page available for
Enable EMP. Quit restores configuration and closes admission permanently before
ending the process. Request-local checkpoint decoding continues while EMP is
enabled. `EMP migrate-history --thread-id ID` remains available for explicit
selection: only that database row and bounded lineage are read and only that
rollout changes. Once EMP is disabled it cannot intercept native requests, so
deferred legacy history still needs conversion before direct native resume.

```mermaid
flowchart LR
  Executor[HTTP / Claude executor] --> Receipt[RequestOutcome]
  Receipt --> Relay[SSE / WebSocket relay]
  Relay --> Finish[One terminal finalization]
  Finish --> Ledger[Durable call ledger]
  Receipt -. bounded projection .-> Activity[Activity / Web UI]
```

The quota facade exports the same public functions, while `quota/rpc.rs` owns
RPC classification/projection and separate test files own process fixtures.
`native/auth.rs` owns credential selection; native complete and compact reuse one
buffered execution/result path. `request_outcome/execution.rs` owns attempt/retry
facts independently of presentation. The external retry executor no longer has
parallel optional-outcome branches or late accounting reconstruction. Internal
history summaries use a distinct operation receipt rather than replacing their
parent response receipt. No crate, provider protocol or plugin abstraction was
added. Moving fixtures and parsers is not described as deleting their logic.

Measured against the start of this pass, `index.html` falls from 1,922 to 1,641
lines, and `services/quota.rs` from 680 to 584. The existing sampler is 141 lines;
new event/trend owners are 93/228 lines. Total Rust/JS/CommonJS/HTML/CSS line count
in `crates/` increases by 51, including lifecycle coverage. Moving code into an
owner is not counted as deletion. The benefits are private state, one report
request lifecycle and less shared mutable work, rather than a claimed global
line-count reduction or unmeasured latency improvement.

Removed tests are the historical Python-default numeric comparison and the
redundant version assertion in Unix CLI journeys; the cross-platform version
contract remains. Trend assertions now use rendered output and the feature's
public lifecycle instead of reading private page globals. Admission races,
credential rotation, cancellation, protocol boundaries and user journeys retain
behavioral coverage.

Changes behind an unchanged owner interface use that owner's focused tests plus
the small cross-layer acceptance suite. Changes to wire protocols, authentication,
shared state or cancellation still require the relevant integration tests.
`emp-app` composition and `ServerState` remain shared boundaries, and the page
entry still contains other model/settings workflows; complete project-wide
independence is not established by this pass.


### Usage account labels and historical identity (2026-10-12)

The account owner remains the existing fingerprint of the selected upstream
account ID. `native/auth.rs` captures display metadata when selecting the actual
outbound headers, before HTTP or WebSocket dispatch. The ledger's additive
`usage_account_labels` table retains category, fingerprint, local service ID,
display name and masked mailbox; it stores no credential or full mailbox.
Unchanged values do not cause an UPSERT update. API labeling prefers current
configuration, retains saved labels after removal, and can resolve a fingerprint
across native/subscription categories. Missing labels display an unlinked account
instead of a hash. Email and display-name equality are not identity evidence. Local service IDs are
stable internal references for model routes, settings and history; they are not
proof that two imported services represent the same upstream connection.

`contracts/usage-owners.sql` is a shared read-only projection used by ledger totals,
chart series and the shadow bridge. Existing accounting deduplication stays intact.
A historical owner is attributed only when its nonempty turn and route match one
unique realtime account fingerprint. Ambiguous or missing matches retain an
explicit unlinked-history label. Historical event rows and total tokens are never
rewritten by display resolution. Old route-only records without account evidence
cannot be assigned retroactively to whichever account currently has that alias.

Focused accounting and authenticated HTTP tests cover attribution, ambiguity,
unchanged totals, label persistence and cross-category lookup. The native HTTP
fixture also verifies metadata comes from selected credentials rather than caller
headers. Shadow browser acceptance covers navigation, duplicate-name removal,
retired-entry removal and language-specific release notes. Deployment of the new
backend metadata capture is separate from reloading the read-only shadow server.


### Identity-first import and localized error delivery (2026-10-12; updated 2026-11-12)

Migration compares authenticated subscription identities independently of local ID
collisions. API/OpenRouter/CPA records match by execution method, authentication
mode, exact base URL and a verified nonempty API key. Vertex connections also
match project and location. Keyless ADC connections match this configuration and
use the destination host's ADC credentials. Existing and earlier incoming
connections can be reused. Different or unverifiable connections remain separate.
Replacing an existing provider retains its published names and aliases. References, model
routes, private keys and display settings follow the existing mapping. Names never
prove identity. A local Claude login has no comparable migration credential in this
path, so an unverified login is not automatically merged by mailbox or label.

Name-only browser account import resolves an existing verified account or allocates
an unused internal reference, then uses the original serialized refresh/configuration
transaction. It rechecks identity inside that transaction before replacing the
chosen entry; an intervening identity change rejects the import. Existing explicit-ID
API callers retain their previous targeting contract. Frontend service IDs are
hidden, without deleting references from stored configuration or older history.

`error_presentation.rs` owns only delivery summaries. A request snapshots the EMP
language preference and selected source; HTTP/SSE/WebSocket retain error codes,
unknown fields and retry advice while placing a short localized summary before the
existing detail. Upstream provenance is taken from the delivery boundary rather
than a remote `origin` claim. Ordinary successful frames use the original write
path and are not re-parsed or copied for localization. Language changes persist a
single preference without model discovery or engine reload; preview changes stay
in its draft.

Checkpoint/encrypted-history failures can include a command targeting the validated
thread UUID. An error itself never starts repair. Explicit Restore Native and
normal Quit convert idle, coordinated legacy history; the WebUI retains a way
to finish deferred conversions after those conversations close. Targeted CLI
migration remains available, with its executable quoted for the platform shell.
EMP cannot change native Codex errors after it has been disabled. Candidate
Windows/macOS application acceptance and release remain separate from isolated
Linux tests.

## Query and catalog boundary cleanup — 2026-11-14 UTC

`usage/ledger.rs` owns storage, reconciliation and repricing. Its private
`ledger/query.rs` module owns period/owner/lifetime summaries under the same
public `UsageLedger` API. A query applies the validated category, time and owner
once when selecting rows; subsequent aggregates use that scoped temporary
table without rebinding the same filters. Cancellation, progress, unknown
prices and the original recorded names remain part of the query contract.

`merged_catalog/external.rs` owns external-model projection into Codex metadata;
the parent composes native, subscription and external entries, then applies
presentation and ordering. Client-version filtering stays separate. Shared
context/presentation rules remain in the parent rather than copied into adapters.

Usage, statistics and session bills render recorded upstream names directly.
They no longer accept the catalog's identity-only name callback. The live picker
and the selected-model explanation retain catalog display names. This boundary
prevents current configuration changes from reinterpreting historical IDs.

The cleanup adds no feature or dependency. Existing owner isolation, pricing,
public HTTP/browser journeys and real Codex mocked-upstream checks validate
observable behavior; public HTTP/Rust interfaces and persistent formats are unchanged.

Acceptance receipts for this stage are retained in the parent workspace at
`emp_docs/evidence/emp-cleanup-20261114/summary.json`. They distinguish the
81 Rust checks, four browser suites and the real-engine audio/auth build
boundaries. All inference upstreams are local fixtures.
