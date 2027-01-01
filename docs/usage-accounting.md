# Usage and API-equivalent estimates

Open **Statistics** and choose the period or a custom start/end in the browser's
local time. Common service, source-type and model filters apply across Overview,
Services, Models, Session bills and Calls. Unknown or removed services retain
their recorded attribution. Historical records are not assigned to today's
account merely because a route prefix matches.

Gateway clients can also supply session IDs without a local Codex history file.
Calls display their client or device name, and explicit external session IDs
group their requests into session bills. Requests without a session ID remain
in total usage and device usage. See [agent client headers](gateway.md#agent-clients-and-sessions).

Click a service badge to open its information and settings. Its lifetime usage
summary combines rows with the same upstream model ID across dates, service
tiers and Native/Subscription categories belonging to that verified account.
Provider summaries include only that provider's records. Input, output and
priced costs are summed; missing usage remains missing and known zero-cost
usage remains zero. Use **Statistics** for date and category breakdowns.

## Personal OpenAI image credits

Add an OpenAI API service with your project Key, then select it under image
routing with the credit period, expiry and budget. EMP prioritizes that project
for Codex image generation and editing while its local estimate is within the
chosen threshold. Up to ten image requests can be in flight on one EMP. When
credits are unavailable before dispatch, Codex image tools can use an eligible
configured subscription. Check the actual balance and rate limits on the
OpenAI Platform. [Credit coverage](https://developers.openai.com/api/docs/guides/chatgpt-api-credits#what-the-credits-cover) ·
[Organization limits](https://platform.openai.com/settings/organization/limits)

## Official provider balances

The service summary's Credits position displays DeepSeek and Moonshot/Kimi balances.
DeepSeek returns its account balance in the reported CNY or USD currencies;
Moonshot uses CNY on its China endpoint and USD on its international endpoint.
Their information pages link to the official billing console. Other services
do not display a balance section or receive balance requests. EMP does not query
Key spending limits, request an organization Admin key or use private dashboard APIs.

Balance queries run separately from inference. Configuration reads use the
in-memory snapshot; opening the WebUI refreshes observations older than one
minute. The service refresh button explicitly refreshes its balance. Query
failures retain an error state rather than turning into a measured zero.
Changing a provider endpoint or credential selects a different cache entry.
Self-hosted endpoints do not receive speculative balance requests.

## CPA subscription quota

CPA services exposing the observer's `GET /v1/quota` use the existing service Key.
The observer scopes account visibility; EMP does not request a management Key.
Service rows show the 5h/7d remaining percentage and each window's nearest future
reset. Hover or focus the quota to see anonymous accounts, their 5h/7d quotas,
resets and stale/disabled/unknown states.

Each summary window averages known percentages from enabled, fresh accounts.
A known exhausted 7d window makes that account's contribution to the usable 5h
pool zero, while its individual 5h observation stays unchanged. Disabled, stale
and missing values do not enter the mean or the nearest reset.
These subscription percentages are separate from token usage and money balances.

Queries read the observer snapshot separately from inference and cache it for
five minutes. Visible pages check cache age once per minute; hidden pages stop
these checks. Service Refresh and Refresh quota force a snapshot read, including
after an unsupported endpoint becomes available. Reads do
not generate inference records. Endpoint or Key changes select a new cache entry.
An unsupported quota endpoint leaves the service's model connection unchanged.

### CPA operator integration

In EMP, choose **Add service → API → OpenAI CPA** for a Codex pool, or
**Add service → Claude Code → CPA** for a Claude pool. Enter the CPA Base URL and
its service key. For OpenAI CPA, choose the inference protocol the server exposes.
Responses is the default. The question mark beside Base URL links to this contract.
The service key authorizes both model calls and quota reads.

The CPA service or its observer must expose `GET /v1/quota` and return HTTP 200
with `Content-Type: application/json`. This is an observer contract independent of
the inference protocol. Publish only the anonymous account observations authorized
for the calling service key.

EMP strips one trailing `/v1` and appends `/v1/quota`, preserving any earlier path:

| CPA Base URL | Quota URL |
|---|---|
| `https://cpa.example.com` | `https://cpa.example.com/v1/quota` |
| `https://cpa.example.com/cpa/v1` | `https://cpa.example.com/cpa/v1/quota` |

```sh
curl -H "Authorization: Bearer $CPA_API_KEY" \
  -H "Accept: application/json" \
  https://cpa.example.com/cpa/v1/quota
```

Example Claude CPA snapshot. Use `"provider": "codex"` with the same account and
window fields for OpenAI CPA.

```json
{
  "scope": "shared_pool",
  "provider": "claude",
  "checked_at": "2026-11-07T12:00:00Z",
  "accounts": [
    {
      "id": "account-a",
      "enabled": true,
      "stale": false,
      "status": "ok",
      "as_of": "2026-11-07T12:00:00Z",
      "windows": {
        "five_hour": {"remaining_percent": 80, "resets_at": "2026-11-07T15:00:00Z"},
        "seven_day": {"remaining_percent": 40, "resets_at": "2026-11-12T12:00:00Z"}
      }
    },
    {
      "id": "account-b",
      "enabled": true,
      "stale": false,
      "status": "ok",
      "as_of": "2026-11-07T12:00:00Z",
      "windows": {
        "five_hour": {"remaining_percent": 40, "resets_at": "2026-11-07T14:00:00Z"},
        "seven_day": {"remaining_percent": 0, "resets_at": "2026-11-10T12:00:00Z"}
      }
    }
  ]
}
```

| Field | Contract |
|---|---|
| `scope`, `provider` | Required strings. Scope is `shared_pool`. Provider is `codex` for OpenAI CPA or `claude` for Claude CPA. |
| `accounts` | Required array; return only accounts visible to the calling service Key. |
| Account `id` | Required stable anonymous string; EMP uses it to join trend history. |
| `enabled`, `stale` | Required booleans. Disabled or stale accounts do not enter the summary. |
| `status` | Required string, such as `ok`, `error` or `disabled`; report freshness through `stale`. |
| `windows` | Required object. `five_hour` and `seven_day` are the displayed windows; use `{}` if unknown. |
| `remaining_percent` | Number from 0 to 100, or `null` if unknown. Zero is an observed exhausted window. |
| `resets_at` | RFC 3339 timestamp with a timezone, or `null` if unknown. |
| `checked_at`, `as_of` | Snapshot/account timestamps or `null`; both may be omitted. |
| Account `quota_auth_status` | Optional. Set to `reauthorize` if the account needs a new login. |
| Account `reason`, `retry_at` | Optional. For `upstream_http_429` or `quota_backoff`, EMP shows a rate limit and, if provided, the retry time (RFC 3339 or Unix seconds). This can appear alongside a login warning. |

The example displays 40% for 5h and 20% for 7d. EMP rounds the displayed
percentage upward and retains fractional precision in trend samples. The
selected pool or account shows both windows together.

Serve a cached observer snapshot rather than querying every account during each
EMP read. EMP reads at most 2 MiB and waits up to 45 seconds per pool. Its background
sampler refreshes every five minutes; manual refresh reads immediately. Trend
queries use EMP's local fifteen-day history, so the CPA needs no history API.
HTTP 404/405 means the quota endpoint is unavailable; model calls remain
available. OpenAI CPA displays this status in its service row. HTTP 401/403
means the service key lacks quota access. After enabling the endpoint, use
Refresh quota in EMP to load the meters and trend.

## Call outcomes and quota observations

Request handlers feed terminal facts into `RequestOutcome`; activity and storage
use `emp_state::usage::call_state`. `usage/ledger/calls.rs` stores facts and
delivery, while its `report` module owns filtered queries, pagination and aggregates.
Reports and shadow charts share `contracts/call-outcomes.sql`, which also
classifies older records from stored delivery evidence without rewriting usage.

| Outcome | Recorded meaning |
|---|---|
| `completed` | Upstream success. Delivery to Codex remains a separate fact. |
| `failed` | Explicit failure, status or failed/incomplete response or delivery. |
| `interrupted` | Explicit client interruption or steering. |
| `cancelled` | Client disconnection (`error_class=client_disconnect`) or EMP-initiated draining (`error_class=server_draining`). |
| `recovery_required` | History resend requested through `previous_response_not_found`. |
| `unknown` | No evidence establishing another outcome. |

Request success is completed / (completed + failed). Interruption, cancellation,
history resend and unknown outcomes stay separate. It measures requests, not
final conversation success. Native upstream wire errors remain unchanged and
retain upstream receipt attribution even if their payload claims another source.

`call-outcomes.js` owns percentages, failure groups and child dialogs;
`call-reports.js` owns report views and queries. Child dialogs preserve parent
filters and close independently with Escape. Legacy backends without classified
samples display a completion ratio.

Failed quota checks store phase, duration, status and categorized cause separately
from measurements. They never create quota values; only measured points enter
trends. Recorded failures explain gaps, while older gaps without diagnostics
remain unexplained.

## History resend records

**History resend** records an instruction to send full context, not a model failure.
When a matching follow-up completes, its request ID is retained on the original
record and Calls shows the completed recovery. This uses the existing scoped
diagnostic correlation; older unlinked records retain their observed status.
The resend record does not become another successful inference or duplicate usage.
Current Codex clients send full input directly after stateless external WebSocket
completions, avoiding the normal tool-loop rejection and replay.

## Reported model and output usage

Gemini `generateContent` responses retain the upstream `modelVersion` in call
records, separately from the selected route and requested upstream model. Output
usage includes reported answer and thought tokens. A thought-only `MAX_TOKENS`
response still contributes its reported output; explicit zero stays zero, while
missing answer and thought counts remain unknown. This applies to complete and
streaming responses.

## Reasoning effort and speed tier

Expand a record in **Statistics > Calls** to see the selected reasoning effort,
upstream-reported effort, requested tier and upstream-reported tier separately.
For example, an Ultra selection can report `xhigh`; a Fast request that reports
Standard belongs to the Standard performance group. Model groups retain both
effort values, so different reported efforts are not averaged together.

The current turn's effort takes precedence over the initial request setting.
Background memory receipts use the effort forwarded by EMP, including an override
that differs from the original Codex turn metadata.
Upstream effort is captured before protocol projection removes reasoning fields.
Tier confirmation does not require token usage. An absent tier report displays
**Tier unconfirmed**, including older records that lack confirmation provenance.
Old receipts are not rewritten or assigned a tier using today's settings.
API-equivalent pricing still uses its separate fallback policy described below.

## Session bills

Choose **Statistics > Session bills** to search session names or IDs and sort by
recent activity, tokens or estimated USD. The list is paginated; expanding a
conversation loads its model breakdown and task/branch breakdown for the same
period and filters. Identical upstream model IDs are summed across its services.
Titles come from the local Codex index or read-only threads database; a confirmed
main conversation without a title displays a shortened ID.

One bill belongs to one main conversation, including its linked Auto Review,
Sidechat and nested subagents. Expanding it retains each component's type, tokens
and estimate. Ownership comes from recorded request parents and Codex's read-only
thread metadata and spawn edges; ephemeral children do not need a saved rollout.
Cycles, conflicting parents and unavailable roots remain unassigned, rather than
becoming unnamed user conversations. The shared accounting selection reconciles
live and historical observations before aggregation. Cache
reads/writes and reasoning remain subsets of input/output, not extra tokens to
add to the total.
Global memory consolidation remains unassigned because it can read many chats;
the thread that launched it does not establish conversation ownership.

Token and USD displays use lowercase **k/m/b** for thousands, millions and
billions; hover to see the full recorded value. This affects presentation only.
The Statistics window shares time/service/model/session/outcome filters across
performance and accounting. `/api/usage?series=true` uses ten-minute buckets for
intervals up to one hour, hourly buckets up to one day, and daily buckets for
longer intervals, without a fixed 48-bucket cap. Usage and performance charts
share these ledger rows, totals and service/model colors. Receipt filters select
only accounting rows linked to matching calls; unmatched history is not guessed.
The official page defaults to bars; Settings switches to mirrored quota rings.
Official and shadow pages share presentation modules in `crates/emp-app/web/`;
shadow adds its read-only boundary, local drafts and demos.

Statistics stream actual row-processing progress through the selected call
records and their aggregates. Only a percentage and progress bar appear beside
Query/Refresh; changing filters or closing the window cancels the older stream.
Call reports reuse parsed facts and model aggregates within each query; record
pricing is looked up after pagination.
Progress accounts for four full row passes: materialization, summary, model groups
and time periods. Summary and failure groups cover the full filtered range,
independently of record pagination.

Amounts are API-equivalent estimates, not subscription charges or invoices.
No known price displays **—**; a known zero rate displays **US$0**. An asterisk
marks a known subtotal when prices or usage fields are missing. Missing output
or cache data is not replaced with a measured zero. The existing ledger may
store a zero placeholder for an unknown price; bills check its pricing issue as
well as the amount so that placeholder cannot be mistaken for a free model.

Session links form a small index beside the existing usage rows. Old call receipts
populate their verified links on startup. Existing rollout checkpoints receive
one read-only rescan to populate historical links, with indexing shown in the bill
view; event IDs, recorded totals and
frozen rates remain unchanged, and later scans are incremental again. Conversation
ownership is resolved from existing metadata at query time, without a new rollout
rescan. Inherited copies of one event count once if all owners resolve to the same
main conversation; disagreeing copies remain unassigned. Their known usage stays
in the overall total and is shown separately instead of being charged arbitrarily.

The authenticated `/api/usage?sessions=true` endpoint accepts the existing period,
service/source, model and session filters plus `q`, `sort=recent|tokens|cost`,
`offset` and `limit` (default 20, maximum 100). Model details use the existing
`series=true&conversation=true&session=MAIN_ID` projection, including `components`.
Omitting `conversation=true` retains the individual-thread projection. Both paths
share selection and aggregation; there is no second accounting or pricing engine.
An authenticated caller may select an already observed opaque `owner` directly,
instead of resolving the current `account`/`account_id` credential. These choices
are mutually exclusive; owner filters are bounded and cannot contain control
characters. Shadow uses this to calculate account-scoped snapshot reports without
copying credentials or guessing account identity from historical labels.

Quota trends mark observation gaps beyond the greater of 180 seconds or three
sampling intervals. A scheduled reset inside a gap uses the prior deadline;
an early reset uses the first changed observation, and views longer than two
days divide into local days to keep reset markers readable.
Bar and ring quota views share the same buckets and remaining/used preference;
changing that preference leaves stored samples intact.

## What is counted

EMP reads `sessions` and `archived_sessions` under the active `CODEX_HOME`,
including usage recorded before installation and after restoring native mode.
The first scan runs in the background; subsequent scans check for appended
records every minute. **Scan history** requests an immediate incremental pass.
The progress indicator shows completion and read failures. Files on another
computer and cloud-only conversations are not included.

Live HTTP, SSE and native WebSocket observations complement the local rollouts.
Records use completion time, with an inclusive start and exclusive end. The
bounded diagnostic logs are not treated as a complete accounting history.

Background memory extraction and consolidation count toward the selected
subscription's usage, alongside ordinary responses. On initialization, EMP
restores missing memory entries from saved call receipts, retaining the original
account, token counts and completion time. This reads existing records without
calling the model again. Saved response identities and the normal history/live
reconciliation prevent duplicate totals after a restart or history scan. Restored
entries use the available price catalog; unreported token counts remain unknown.
Calls without a response ID reuse their request identity so recording the call
receipt and reopening the ledger cannot add another copy.

Both memory-model help bubbles compare a fixed November 4–5, 2026 Pacific
24-hour sample against ordinary conversation/coding: input/output token ratios,
input-cache hit rates and API-equivalent USD ratios. Both memory stages use
GPT-6.1 Sol; ordinary calls mainly use Sol with a little GPT-6 Luna. Automatic
reviews and calls without token reports are excluded. USD uses Standard and
cache-read unit rates without a long-context surcharge. Subscription allowance
remains a server-side measurement. Users can select each stage's model and effort
independently; Codex 0.167 defaults to Low extraction and Medium consolidation.
Effort changes apply to subsequent memory requests. Unset model hints
follow the trusted runtime: Codex 0.167 uses GPT-6 Luna for extraction and
GPT-6.1 Terra for consolidation. Explicit original choices remain unchanged.

Repeated cumulative notifications are ignored. Event identities deduplicate
archive copies and inherited fork turns. A checkpoint includes the file identity,
byte offset, prefix and tail digests, model/turn metadata and numeric counters;
partial final lines are retried later. A replaced file is rescanned; already
indexed usage is retained if the source file disappears. A cumulative-only fork
baseline is not counted as new usage. Cumulative-only deltas are kept unpriced
because their individual requests and context tiers cannot be recovered.

History/live overlap is matched one-to-one using the Codex turn ID, requested
model, input, output and cached counts. The live observation wins, preserving
its recorded account attribution and rate. Two identical real requests still count twice.
A turn with unmatched history and live observations shows an overlap warning;
no timestamp-only guesses are made. Old clients without turn metadata cannot
be reliably reconciled with live observations; totals may contain overlap.

Historical `model_provider=openai` alone does not prove a Native account. Bare
GPT/Codex models on that provider are classified as Native. Other routes are
compared with the current route configuration; their category is an inference.
Historical owners remain `history:<route prefix>` rather than the currently
logged-in or imported account. Unmapped models remain Unknown source. Changed
or reused prefixes cannot establish the original account identity.

New live ChatGPT observations use an opaque fingerprint of the account ID in
the selected upstream authentication headers. Local account IDs, prefixes,
display names and token rotation do not change that identity. Native and Other
Subscription remain separate categories even when they use the same account.
If no account ID is available, the selected credential is fingerprinted and
shown as identity unconfirmed; credential rotation can split those groups.
Older live rows are retained without reassignment to the current login. External
usage remains grouped by provider source; an API key does not establish the
identity of an account behind a gateway or account pool.

Token counts come from upstream usage, not character estimates. Input includes
cached input and cache writes; output includes reasoning. These subsets are
displayed separately but not added twice. Responses, Chat Completions (including
DeepSeek cache fields) and Anthropic Messages normalize to this convention.
Gemini gateways must include thoughts in OpenAI `completion_tokens`, with the
thought count also reported as `reasoning_tokens`. The gateway's adapter and local
metering follow this convention; both sides need the corrected gateway version.
Reported usage on incomplete or failed responses still counts. Missing usage
is shown as missing, not a successful zero-token call. Pre-request handshake
failures followed by HTTP fallback are excluded. Repeated observations of the
same response ID within a route/account/model count once.

Steering is recorded as an interrupted call, separately from provider failure
and client disconnection. Control frames do not create extra model-call records.
Unreported usage on cancelled inference remains missing.

## Prices

EMP downloads the public
[LiteLLM price catalog](https://github.com/BerriAI/litellm/blob/main/model_prices_and_context_window.json)
at startup if there is no fresh cached copy, then every 24 hours while running.
Download failures keep the last valid catalog, show a warning, and retry after
an hour. No usage, account information or conversation content is uploaded.
The catalog is a maintained community source and can lag a provider's official
price changes; daily checks do not guarantee an invoice-exact result.

Models must match an exact upstream ID, optionally with a known vendor prefix.
Display names and approximate model-name matches are never used for prices.
Unknown models remain unpriced. The total shows the number of priced requests
and an asterisk when only a subtotal is available.

A reported upstream ID takes precedence over the selected route name. EMP only
removes an account/service prefix from legacy records with no upstream ID;
private upstream prefixes are not removed to guess a public price. Explicit
`pricing_aliases` still take precedence. Existing completed price quotes retain
their recorded rates; changing lookup rules does not rewrite paid historical
estimates at today's prices.

The estimate uses USD token rates, including reported cache reads/writes,
Anthropic cache-write lifetimes, known context-length tiers and service tiers.
An upstream-reported service tier takes precedence over the requested tier;
otherwise the requested tier is used, with standard rates when none is set.
Missing rates or cache breakdowns remain unpriced. Reasoning is already part
of output; a distinct reasoning rate, when supplied by the catalog, replaces
the output rate for that subset. Long-context rates apply to each request,
not to aggregated daily tokens.

Imported history uses prices available at scan time, not historical invoices.
A missing historical service tier is estimated at standard rates. Legacy
records whose total or reasoning fields contradict their input/output remain
unpriced; EMP does not silently repair gateway-reported token counts.

Each priced record freezes the applied rates, catalog revision and fetch time.
A later catalog update can fill previously missing prices but does not change
already priced history. Arithmetic uses Decimal and stores integer billionths
of a USD dollar; presentation rounds only after aggregation.

This is a token-cost comparison, not a subscription bill or reseller invoice.
It excludes tool calls, cache storage, taxes, regional surcharges and reseller
markups. It does not prove that EMP changes cache hit rates versus native use.

## Local storage

`crates/emp-storage/src/usage/ledger.rs` owns persisted usage and report projections.
`crates/emp-codex/src/usage_history.rs` reconciles live receipts with Codex history;
checkpoints skip unchanged files. Account identity and compatible turn metadata
determine whether historical and live records describe one call.
Each report projection reuses one disk-backed row window rather than retaining
an in-memory copy for each filter. Writes mark affected hours, including earlier
history whose attribution changes when a live receipt arrives. Queries refresh
those hours and any newly requested time range. A call report reads the page of
details in the same SQLite snapshot as its summary inputs. Aggregation then
uses temporary tables, so later receipts can be written while the report runs.

`state/usage.sqlite3` and `state/api_prices.json` live beside the EMP config.
The ledger survives restarts and does not expire with the diagnostic ring or
15-day quota trend. It stores numeric counts, route identifiers and rates;
no prompts, completions, credentials or conversation histories are stored.
An accounting write failure is logged and shown in the usage view without
failing the model request. To read usage, use a local management session or
an [EMP Key with management access](shared-management-api.md).

New call records omit some optional fields that would otherwise contain
only `null`, such as an unknown caller name or reasoning effort. Clients
should treat these fields as optional. An explicitly unknown image charge
or service tier keeps its original meaning. Older call records aren't
rewritten. The index for matching continuation retries stores only records
that reference a previous call. Existing indexes switch on the next ledger
compaction.

New ledgers store each event-to-session pair once using its composite key.
When you choose **Quit** in EMP, it checks the ledger after requests and
writes have finished. If it finds the old session layout, it rebuilds that
mapping in a transaction and uses SQLite VACUUM to reclaim unused space, even
if the ledger had no entirely free pages before the rebuild. If the rebuild
commits but VACUUM does not finish, the next successful Quit retries it.
Update handoffs, external termination and failed shutdowns don't start this
maintenance.

A ledger already using the new layout isn't routinely rebuilt. Automatic
compaction requires at least a normal SQLite WAL checkpoint's worth of free
pages (1,000 pages, roughly 4 MiB with 4 KiB pages). There also must be at
least one free page for every four pages in use, to avoid rebuilding a large
ledger for a relatively small saving. These are conditions for doing the
work, not estimates of the final savings.

**Settings → Storage** shows whether optimization is needed and how many
bytes the last successful optimization actually freed from the main ledger,
excluding transient journal files. Compaction requires temporary disk space.
For manual maintenance, quit that instance first, then run
`EMP compact-ledger` with the same `--config` if applicable. Neither path
expires usage, delivery receipts or pending Team reports.

Existing accounts, config and quota databases are not migrated. An older
nonempty usage database is backed up as `usage.pre-v011.sqlite3` before adding
the history index columns; SQLite commits schema and checkpoint changes
transactionally. The original `.codex` files are never modified. Usage is local
installation history and is not included in `.emp` configuration exports.

### Backing up usage

The ledger uses SQLite write-ahead logging (WAL). Recent committed usage can
still be in `usage.sqlite3-wal`, not yet in `usage.sqlite3`. Do not delete the
`-wal` or `-shm` files or copy just the main database while EMP is running.
EMP's data migration takes a consistent SQLite snapshot, including committed
usage that has not yet reached the main file.

For a manual offline backup, choose **Quit EMP** and wait for it to exit.
Copy `usage.sqlite3`, any remaining `usage.sqlite3-wal` alongside it, and
`api_prices.json` if present. After a forced shutdown, let EMP reopen the
ledger and quit normally before making the backup.

## Verification

Run `scripts/shadow_frontend/e2e_request_modes.py --emp /path/to/EMP --output
/path/to/result.json` against a candidate binary. It sends synthetic requests
through Native, imported subscriptions, external Responses and Chat Completions,
then opens the bilingual statistics UI. Coverage includes HTTP, SSE, Responses
WebSocket, requested/reported speed tiers, missing usage, current-turn effort,
Ultra versus reported `xhigh`, persisted call details, model totals and upstream
request counts. It uses disposable credentials and loopback endpoints, with no
real provider calls. Its requests declare client version 0.167.0; it does not
launch or require a Codex runtime.

Existing boundary contracts:

- `crates/emp-storage/tests/call_reports.rs`: durable details, outcome classification
  and filtering, history-recovery linkage without duplicate usage, scan progress
  and cancellation, tier/effort persistence and invalid historical TPS exclusion.
- `crates/emp-storage/tests/account_usage.rs`: ownership, periods/start times,
  one-time live/history reconciliation, chart totals/source filters and historical
  identity requiring a unique matching turn and route.
- `crates/emp-app/src/tests/gateway_contract.rs`: device/shared-key attribution
  and invalid report periods at the HTTP boundary.
- `scripts/shadow_frontend/e2e_native_local_key.py`: Native credential changes
  retain account data and late saves do not close newer dialogs.
- Quota-store and native endpoint contracts cover failed observations, receipts
  and unchanged wire behavior. [Shadow frontend acceptance](../scripts/shadow_frontend/README.md)
  covers dialog lifecycle and preview isolation.

Reported zero and missing usage remain distinct. Unpriced models do not become
known zero-cost calls; partial pricing remains visible. Missing historical
identities and prices cannot be reconstructed from token totals alone.
Release package/startup checks complement these contracts; real provider
acceptance requires explicit account authorization.

## References

- [Tokscale pricing and token normalization](https://github.com/junhoyeo/tokscale)
- [OpenAI reasoning token usage](https://developers.openai.com/api/docs/guides/reasoning)
- [OpenAI Astra pricing and long-context tiers](https://developers.openai.com/api/docs/models/gpt-6-astra)
- [Anthropic cache creation and read usage](https://platform.claude.com/docs/en/api/admin/usage_report)
- [Gemini prompt, candidate and thought token definitions](https://ai.google.dev/api/generate-content#UsageMetadata)

EMP parses Codex rollouts and its own forwarding observations directly. It
does not require the Tokscale CLI or its Rust/Node runtime.
