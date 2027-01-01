# EMP gateway API

For a local app, [connect directly to Core](shared-management-api.md) using a local session or an EMP Key. You do not need this module.

For device access and usage tracking, install and enable **Device Gateway** from **Modules**, then open its settings to
copy the API base URL and EMP Gateway Key. API clients send
`Authorization: Bearer <EMP_GATEWAY_KEY>`.
For another computer, use the address exposed by your port forward.

The gateway key belongs to the EMP instance and remains valid when Native
sign-in changes. EMP forwards requests with the selected service's saved
credentials, not the caller's gateway key. This key grants model API access;
WebUI management still uses its own session.

Client catalogs use readable account/service names. New and renamed names must
be unique and cannot contain `/`; upstream model IDs can still contain `/`.
Renaming retains previously published names for existing conversations. Imports
cannot claim another service's retained names. Existing configurations remain
readable, including names saved before this rule.

### Devices and usage

Create a named device key in the Device Gateway settings and copy it into the
client's Bearer credential. EMP encrypts the secret so device management can show
and copy it later. Older digest-only keys can be explicitly regenerated while
retaining device usage attribution. The existing shared key remains available.
Named keys authenticate model APIs and
cannot manage EMP. Revocation rejects subsequent HTTP calls and the next
generation on an existing WebSocket; it does not replay an in-flight request.

**Device usage** shows one row for each configured device key, in the same order
as **Device connections**. It totals that key's requests across clients and
models, with zero calls for unused devices. **Calls** retains individual requests,
including shared-key traffic and historical records for revoked keys. Use a
separate key for each device behind a tunnel. Tokens use reported counters and
keep unknown values distinct from reported zero.
USD is an API-price estimate for calls with known pricing, not subscription
quota. Decision calls have their own operation and do not enter conversation
bills or generation TPS. A Decision disconnect cancels its upstream request.

### Agent clients and sessions

Calls display the named device key or the client's supplied name instead of
an unlinked-session label. `X-EMP-Client` supplies a client label, such as
`Python nightly`, `Pi` or `OMP`. Otherwise EMP uses `originator`, then the first
product in `User-Agent`. Client labels describe software; the authenticated key
still determines device ownership. Device usage combines clients using the same
named key. Calls shows both names when available.

To group an external agent's requests into a session bill, send a stable,
unique session ID in `session-id`, `x-session-id`, `session_id`, or JSON
`metadata.session_id`, in that priority order. Pi's session-affinity headers are
accepted when enabled. Reuse the ID during one conversation and create another
for the next conversation. Session IDs accept up to 256 bytes and client labels
up to 128 bytes; empty or invalid labels are ignored. Codex thread metadata keeps
precedence. Existing `thread-id` and `metadata.thread_id` are also accepted for
external sessions. Auxiliary Decision or model-test calls keep their existing billing
rules.

For example, a Python `requests` script can add these headers alongside its
existing Bearer credential:

```python
from uuid import uuid4

session_id = str(uuid4())  # Create once per conversation; reuse across its calls.
headers = {
    "X-EMP-Client": "Python nightly",
    "session-id": session_id,
}
```

Calls without a session ID retain their client/device label and contribute to
total usage and the matching named device's usage. Session details state that no session ID was
provided. EMP does not infer a conversation from an IP address, cache key or
request ID. Older records retain only the source information originally recorded.

### Aggregate routing

Open **Aggregate routing** in the service toolbar. Choose a model, its
sources, a display prefix and a policy. The model list includes those with at least
two enabled sources, using their display names and source counts. EMP generates
the internal `auto/…` identifier and preserves it when the prefix changes. The
default display prefix is `auto`, displayed as `auto · Model`. An empty prefix
shows just the original model name. Each aggregate follows its source model in
the model list. The original model name stays unchanged and
subsequent model renames are reflected in the aggregate display too.
Codex receives a readable route name. EMP retains former names when the prefix
or model display name changes, so existing conversations can continue. If the
prefix is empty, contains `/`, or conflicts with an existing route, EMP keeps
the internal identifier for that route.
Different models can share a prefix. Multiple aggregate routes for the same model
must use distinct prefixes; rejected saves preserve the form and configuration.
Each route can use a different policy:

| Policy | New conversation allocation |
|---|---|
| Priority | First available source in the configured order |
| Quota balance | Source with the most remaining headroom within the same subscription plan |
| Round robin | Next available source in the rotation |

Existing conversations stay on their actual account, including after a Native
account moves to Other. Reordering affects new conversations. Known exhausted,
disabled and cooling-down sources are skipped; a failed upstream request is
not replayed against another account. A later request can select another source.
The alias exposes common capabilities and the smallest context window of its
sources. Manual model entries remain available. Gateway keys and aggregate
preferences belong to the gateway instance, independently of service migration.

Codex sign-in is separate. EMP creates an **EMP local key** in `auth.json` only
when Codex has neither a subscription nor an OpenAI API key. An existing real
sign-in is preserved. **Change sign-in method** offers subscription sign-in
(device code or browser), your own OpenAI API key, an imported Other
subscription, or an EMP local key. The icon sits immediately before Refresh in
the Native service's action group. Applying an Other subscription keeps its
imported record. Switching a subscription to an EMP local key offers keeping it
as Other or removing its Native sign-in. Restart Codex Runtime after switching.

### Vertex AI catalogs and migration

Vertex API keys support encrypted service migration. Model Garden's listing API
requires OAuth, so API-key connections use a published reference catalog rather
than a project-access check. A project connection includes Gemini 4 Hydrogen;
Express retains its documented subset. Test the selected model to check access
in that project and location. ADC and service-account connections instead read
the paginated Google and Anthropic cloud catalogs, including new model IDs not
yet recorded in EMP's reference metadata.

ADC migration copies the project, location and authentication mode, not a Google
login. The receiving computer needs its own ADC credentials. A supplied service
account JSON, like an API key, migrates as encrypted credentials.

Hydrogen supports `low`, `medium`, `high` and `xhigh`; EMP sends its `xhigh` as
`XHIGH`. Other Gemini models retain their supported mapping. Its documented
1,048,576-token window is shared by input and output; foreground output is
limited to 65,536 tokens. EMP does not implement Hydrogen's long-decode
continuation protocol. See Google's
[model specification](https://docs.cloud.google.com/gemini-enterprise-agent-platform/models/gemini/4-hydrogen)
and [Model Garden list API](https://docs.cloud.google.com/vertex-ai/docs/reference/rest/v1beta1/publishers.models/list).

### Codex image tools with an EMP local key

EMP enables one `emp_images.imagegen` MCP tool when Native is Free or uses an
EMP local key. The same tool generates images and edits local PNG, JPEG, WebP
or GIF files. Paid Native subscriptions keep Codex's native image tools.

In **Settings → Native services → Image and memory routing**, choose a subscription with image quota.
Save and restart Codex Runtime to load the tool. Calls follow Codex's current
MCP permission settings and use the selected subscription's quota. The first
call can require authorization in Codex.

Free Native stays signed in. EMP keeps `openai`, the original conversation IDs,
and the existing permission/sandbox settings; no fork is needed. The helper is
the existing EMP executable over stdio, so no additional runtime is installed.
It reads reference files on the client, forwards the current Codex turn metadata
to the image route, and saves images under the client's EMP `state/generated_images`
directory. Tool results contain only a file path, not image Base64 in text.

EMP owns only its `mcp_servers.emp_images` entry. Switching to paid Native or
restoring native integration reinstates the original entry and keeps other
MCP servers unchanged.

Cancellation closes the helper's HTTP request and the gateway's upstream image
connection. The helper remains responsive to MCP messages while generating.
Closing its stdin also cancels active image requests.

### Image 2.6 API

Use `POST /v1/images/generations` or `POST /v1/images/edits` with the gateway key
and `X-EMP-Provider: <service-id>` to select a configured API-key service.
The gateway uses that service's stored key; a Codex turn is not required.
Without this header, existing Codex image calls retain their per-turn
subscription routing. An unknown or disabled service is rejected.

Example JSON for `generations`:

```json
{
  "model": "gpt-image-2.6-sunburst",
  "prompt": "A simple landscape icon",
  "output_format": "svg",
  "complexity": "low"
}
```

`gpt-image-2.6-sunburst` and `gpt-image-2.6-flare` support the Image 2.6 options.
The API forwards the original JSON and upstream response. SVG is generation-only.
GIF supports generation and editing, with `frame_count` (2–16) and
`frame_duration_ms` (20–2000). SVG/GIF do not support streaming, partial images
or output compression. The selected service must provide the requested model.
[OpenAI image generation guide](https://developers.openai.com/api/docs/guides/image-generation).

The existing MCP `imagegen` tool accepts these model names, `output_format`,
`complexity`, `frame_count` and `frame_duration_ms`. PNG remains its default;
SVG, GIF, JPEG and WebP results use matching file extensions. Selecting a model
does not change the configured subscription account or create API billing credentials.

GIF defaults are left to the image service. The helper forwards optional frame
controls unchanged and saves the returned animation without converting its frames.
Generated files stay on disk; MCP returns one path instead of embedding image bytes.
API-service image requests load that service's encrypted saved key through the
same credential reader as other external requests; callers never supply its key.

### Recorded audio

For Codex 0.168 and later, external Responses and Chat models publish audio input
when their saved model metadata declares it. The older client catalog omits audio;
Claude CLI and Anthropic routes do not advertise it.

Codex recordings use `input_audio.audio_url`. EMP keeps this representation for
external Responses and converts inline base64 data to Chat's `input_audio`
data/format pair, including audio returned by tools. Vertex Gemini receives
`inlineData` with the corresponding audio MIME type. Follow-up turns and resumed
history retain the recording. The provider must support the recording's format.

Responses file references (`input_audio.file_id`) remain unchanged and require
the selected upstream to own the file. Chat requires inline recording data; EMP
does not download private files from another provider or replace audio with text.

### Responses client compatibility

Codex clients identify themselves through `originator` or `User-Agent` containing
`codex` and retain Codex extension events. Other Responses clients receive no
`codex.*`, `response.metadata` or JSON `keepalive` events. HTTP uses SSE comments
for these frames; WebSocket omits them. Upstream usage processing runs before
this output filtering.

## Decision API

Add an external API service with its own API key, then open
**Settings → External services → Decision API**. Choose the default
service, then choose a decision model from that service's catalog. EMP matches
the API type for the official OpenAI, OpenRouter and TypeSafe hosts; compatible
relays can select the corresponding API type. **Refresh list** reloads the catalog.
The dialog keeps loaded lists during service and language changes. Read failures
and empty catalogs are shown directly; an existing saved model is retained.
**Other model (enter manually)** remains available for custom endpoints.
Preferences belong to each service. Clearing the default keeps those preferences
and lets clients select a service on each call.

Use **Add service** beside the service selector, or its empty-state action,
to configure OpenAI, OpenRouter or a compatible custom API and return here. **Gateway connection** opens device-key
management and returns without saving or losing the Decision draft. When clients
choose their own service, the dialog shows both endpoint addresses and hides the
unused default-model controls.

OpenRouter decision catalogs require `GET /v1/models?output_modalities=decisions`:
the default text catalog does not list these models. TypeSafe supplies available
names through `GET /v1/models` under `models[].name`. EMP reads the configured
service with its saved key; the WebUI never needs a second key entry.
[OpenRouter model filtering](https://openrouter.ai/docs/api/api-reference/models/get-models),
[TypeSafe model catalog](https://docs.typesafe.ai/api/list-models).

| API type | EMP endpoint | Upstream endpoint | Native request format |
|---|---|---|---|
| OpenAI Decisions | `POST /v1/decisions` | `/v1/decisions` | `input`, question array |
| OpenRouter Decisions | `POST /v1/decisions` | `/api/alpha/decisions` | `state`, question map |
| TypeSafe / SystemOne | `POST /v1/systemone` | `/v1/systemone` | `state`, question map |

Sources: [OpenAI Decisions](https://developers.openai.com/api/docs/guides/decisions),
[OpenRouter Decisions](https://openrouter.ai/docs/api/api-reference/alphadecisions/submit-a-decisions-request),
[TypeSafe SystemOne](https://docs.typesafe.ai/api/system-one).

OpenAI Decisions uses an OpenAI API service key, independently of a ChatGPT
subscription. Its documented model is `gpt-6-luna`, offered when the account's
catalog contains it. OpenRouter lists qualified decision IDs such as
`~typesafe/jev-latest`, including non-Jev decision models. TypeSafe lists
`jev-latest` and available explicit versions. Text models are excluded from this
list; decision preferences do not add models to the Codex conversation picker.
These settings do not enable the experimental Auto effort feature.
[TypeSafe models](https://docs.typesafe.ai/models)

`typesafe/jev-router` is a text-output routing model, separate from Jev's decision
endpoints. It remains eligible for the conversation picker when imported as a
conversation model and is excluded from the decision-model choices.

Clients authenticate with the EMP Gateway Key. They can omit `model` to use the
saved default, or supply a model ID for that request. `X-EMP-Provider` overrides
the default service; its value is the service ID from the EMP configuration.
When there is no default, the header is required.

```sh
curl "$EMP_API_BASE/decisions" \
  -H "Authorization: Bearer $EMP_GATEWAY_KEY" \
  -H 'Content-Type: application/json' \
  --data-binary @decision.json
```

For OpenAI Decisions, `decision.json` can contain:

```json
{
  "input": "A public example message",
  "questions": [
    {"name": "urgent", "type": "predicate", "instructions": "Is the message urgent?"}
  ]
}
```

For Jev, use the selected API's native format instead:

```json
{
  "state": {"message": "A public example message"},
  "questions": {
    "urgent": {"type": "noul", "instructions": "Is the message urgent?"}
  }
}
```

EMP preserves request fields, adds a missing model from settings, and returns
the upstream response body, status and `Retry-After`. It sends one upstream
request without automatically retrying. OpenAI question arrays and Jev question
maps are distinct contracts; EMP does not translate between them.

For TypeSafe SDK JSON calls, choose **SystemOne**. Set the SDK base URL to the
EMP origin, such as `http://127.0.0.1:4200`, because the SDK appends
`/v1/systemone`. The same protocol choice works for OpenRouter's SystemOne
compatibility endpoint when the saved service base URL is
`https://openrouter.ai/api/v1`. EMP forwards the documented
`TypeSafe-Danger-Zone-Long-Context` and `TypeSafe-Danger-Zone-Images` headers.
This gateway handles JSON requests; multipart uploads use a different wire format.
[OpenRouter TypeSafe SDK](https://openrouter.ai/docs/guides/community/typesafe-sdk)

Saved preferences use the existing configuration structure:

```json
{
  "decision_provider": "typesafe",
  "providers": [{
    "id": "typesafe",
    "base_url": "https://api.typesafe.ai/v1",
    "auth_mode": "api_key",
    "decision_api": {"protocol": "systemone", "model": "jev-latest"}
  }]
}
```

Existing clients with `X-EMP-Provider` and an explicit model still work without
settings. Official OpenAI and TypeSafe hosts infer their native protocol;
other unconfigured services retain OpenRouter Decisions routing. Select an API
type explicitly for relay URLs.
