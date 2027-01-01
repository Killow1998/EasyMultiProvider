# Using a shared local EMP Core

An application can use the same EMP Core and configuration as the user's EMP WebUI and CLI. It does not need its own EMP process or subscription login.

If EMP is already running, use that instance. If it is not installed, ask the user before offering the official installer. Let EMP handle its own updates. Closing or uninstalling one client should not stop or remove a Core other apps may still be using.

## Connect without opening a browser

Use the running Core. If the user wants to start it headlessly, run `EMP serve --shared` with the chosen `--config` and `--port`. This reuses an existing instance for the same configuration and does not newly enable Codex integration. A client that only wants to query EMP should not start a second instance.

### Trusted local GUI or TUI

Run the user's trusted EMP executable as the same OS user. Start `EMP session --json` as a child process with a **private stdout pipe**, not an interactive terminal or log. Pass the same configuration and port overrides as the shared Core. EMP verifies the instance before returning:

| Field | Use |
| --- | --- |
| `origin` | The verified loopback origin, e.g. `http://127.0.0.1:4200`. |
| `session` | Use as the `X-EMP-Session` header on this origin only. Keep it in memory. |
| `expires_in` | Remaining lifetime in seconds. Request a fresh session on expiry. |

This is the local operator's authority. No Key, browser sign-in, Gateway module or private file parser is needed. Keep the session in the trusted client process, not in model prompts, plugins or an embedded website. A browser sign-in can invalidate the previous session. Obtain a fresh one on an authentication failure; verify the outcome before repeating a write.

### Clients that take an API key

In **Settings → General → EMP Keys**, create a Key and copy it to the client's credential store. The note is optional and is not used for authentication. The secret is shown only at creation.

| Permission | Model API | Management API |
| --- | --- | --- |
| Model calls only (default) | Yes | No |
| Management and model calls | Yes | Yes |

Only grant management access to trusted clients. In addition to changing settings, a client can export saved logins and provider API keys when migration is allowed. It can request the export confirmation itself. Revoking the EMP Key does not invalidate credentials already exported.

Use `Authorization: Bearer <EMP Key>` instead of `X-EMP-Session`. For an inference-only SDK, use a model-only Key and set the base URL to the Core origin plus `/v1`. Do not forward an EMP Key to a model provider. [Device Gateway](gateway.md#devices-and-usage) remains optional for separate device usage tracking. Neither its keys nor the Codex local key gain management access.

### Using the connection

Send requests directly to the chosen loopback origin, without a proxy or redirects. Do not combine credentials. Native clients can omit `Origin`; cross-origin browser requests are not supported.

1. Read `GET /api/instance` without credentials to check `product: "EMP"`. The optional `skill` path points to the bundled guide. Discovery is not proof of ownership. Check `management.authorization` for `emp_key` before using a unified Key; older releases reported `webui`.
2. Use the [management API](../skills/emp-management/references/operations.md) to implement settings in your own interface. For basic service edits, the smaller [v1 API](#management-v1) avoids replacing a full configuration. Read `management.version`, `base_path` and `capabilities` to discover this subset.
3. Use `GET /v1/models` for the inference catalog. Pass a returned model ID as `model` to `POST /v1/responses` with your `input`. The same local session or management Key works on both paths.

Only the local operator session can manage Keys or ask EMP to open the browser. List metadata with `GET /api/keys`. If one store cannot be read, the response names it in `unavailable_store` (`keys` or `legacy`). The list is then partial: you can still revoke entries in the readable store. If both stores are unavailable, the request returns 503.

To create a Key, send `POST /api/keys` with `{}` for model access or `{"name":"My client","permission":"management_and_model"}` for both. Store the one-time `api_key` value privately. Use the returned `key.id`, not its name, in `DELETE /api/keys` with `{"id":"…"}`. Revocation stops new requests without revoking other clients' credentials.

Existing management tokens retain only their original v1 permissions. They appear in the Key list for revocation, but cannot call models. To migrate, configure and verify a new Key before revoking the old token.

## Management v1

These routes are relative to `management.base_path` (`/api/management/v1`). Use JSON with `Content-Type: application/json` for writes. The scope column applies only to old management tokens.

| Method and path | Legacy scope | Result |
| --- | --- | --- |
| `GET /services` | `services.read` | `{instance, revision, services}` |
| `GET /models` | `models.read` | `{models}` |
| `POST /external-services` | `external_services.write` | Add one service. Returns `{instance, revision, service}` |
| `PATCH /external-services/{id}` | `external_services.write` | Edit one service. Returns `{instance, revision, service}` |

Each service has `id`, `kind` (`external_api`, `subscription`, or `native`), `status`, and `editable`. External services additionally have `name`, `enabled`, `protocol` and `auth_mode`. `status` is one of `configured`, `disabled`, `key_required`, `sign_in_required`, `managed_in_emp` or `unavailable`; `configured` does not promise that the upstream will accept a call. Provider addresses are omitted from the listing, since a URL path can itself contain private data.

Each model has `id`, `kind`, `service_id` (or `null`) and `available`. Configured external models also have `upstream_id`, `display_name`, `enabled` and `visibility`, including models disabled or hidden from the catalog. Availability reflects EMP's current model catalog and configuration rather than a live upstream test or a guarantee that a given Gateway device can use the model. For example, a hidden but enabled model is not listed as available here.

### Add or edit an external service

Read `/services` first and retain its `instance` and `revision`. Send both back in the write. Refresh the pair before the next edit.

Example `POST /external-services` body (`instance`, `revision`, URL and key are illustrative):

```json
{
  "instance": "f0b2b470177e453babbfd209fd2c7454",
  "revision": 4,
  "id": "example",
  "name": "Example API",
  "base_url": "https://api.example.invalid/v1",
  "protocol": "responses",
  "auth_mode": "api_key",
  "api_key": "provider-key-entered-by-user",
  "models": [{"id": "example/sample", "upstream_id": "sample", "display_name": "Sample"}]
}
```

On creation, `id`, `base_url` and `api_key` are required. The default protocol is `chat_completions`, with `responses`, `anthropic_messages` and `auto` also accepted. The default `auth_mode` is `api_key` (Bearer); `anthropic_api_key` sends the Anthropic key header. Set `enabled: false` to disable the service. Other auth modes, local-backend services, CPA and Decision configurations are managed in EMP itself.

For `PATCH /external-services/example`, put the ID only in the path. Supply only the changed fields with the revision pair. Omitting `api_key` leaves the saved key in place. Changing the endpoint or authentication mode requires supplying a key in the same request; EMP never forwards a stored key to the new URL. Keys go to EMP's existing encrypted credential store and are not returned in responses.

Omit `models` to leave a service's model configuration untouched. When present, the array is the complete desired model set for that service; `[]` removes its configured models without touching other services. New IDs must begin with the provider ID and a slash and must not take over another route. Each new model needs `upstream_id`, and accepts `display_name`, `enabled`, and `visibility` (`list` or `hide`). For a retained ID, omitted model fields are kept. To safely change one model, fetch the current model list first, filter to this service, and submit all models to keep with the same write. For automatic model discovery and advanced capability controls, use EMP WebUI.

### Handle write conflicts and authorization errors

Errors use `{ "error": { "message": "…", "code": "…" } }`. Handle by status and code, not message text:

| Status or code | Action |
| --- | --- |
| `401 management_token_invalid` | Check the instance and whether the Key was revoked. |
| `403 management_scope_required` | The supplied credential does not permit this operation. Do not switch identities automatically. |
| `403 management_origin_rejected` | Check that the app is using the instance's direct loopback URL. |
| `403 external_service_not_editable` | Open the service in EMP. |
| `409 config_revision_conflict` | Read the current state and reapply the intended change; do not resend the old snapshot blindly. A restart also requires reading a fresh revision. |
| `409 external_service_exists` | Read the existing service. Use its ID with `PATCH` only if it is the service the user meant to edit. |
| `400 replacement_key_required` | Ask for the provider key to use with the changed connection. |
