# Using a shared local EMP Core

An application can use the same EMP Core and configuration as the user's EMP WebUI and CLI. It does not need its own EMP process or subscription login.

If EMP is already running, use that instance. If it is not installed, ask the user before offering the official installer. Let EMP handle its own updates. Closing or uninstalling one client should not stop or remove a Core other apps may still be using.

## Find and authorize the Core

Use a user-configured loopback URL (default: `http://127.0.0.1:4200`). If the user runs EMP with a different `--config` or `--port`, use that instance's URL and authorize the application there. Do not start another Core at an arbitrary port when the configured listener does not identify itself as EMP.

```sh
curl --fail --silent --show-error http://127.0.0.1:4200/api/instance
```

`GET /api/instance` does not require a token. The following response uses an illustrative product version:

```json
{
  "product": "EMP",
  "version": "1.2.3",
  "skill": "/skill/SKILL.md",
  "management": {
    "version": 1,
    "base_path": "/api/management/v1",
    "capabilities": ["services.read", "models.read", "external_services.write"],
    "authorization": "webui"
  }
}
```

The optional `skill` path points to the [management guide](cli.md#read-the-management-skill) on this same loopback origin. Read it without a token.

Check `product` and `management.version`, and use only advertised permissions. Product version is informational. `/healthz` still reports the existing health response; it is not the management protocol. If discovery is absent, prompt the user to open or update EMP. If the user wants an application to start the shared Core, the local command is `EMP serve --shared`, with any user-selected `--config` and `--port`. The user can add `--open-browser` for initial authorization. Shared startup does not newly enable Codex integration and does not provide the browser bootstrap link to the application.

In EMP WebUI, open **Settings → General → App authorizations**, select **Authorize an app**, then name the app and choose the permissions it needs. Copy the displayed token to the application. EMP shows it only at creation; later it lists only the name, ID and permissions. Store it in the app's OS credential store and send it as `Authorization: Bearer <management token>`. Do not put it in a URL, log it, forward it to the model provider, or try to read the WebUI session. Bearer requests and browser-session authentication must not be combined.

A grant survives EMP restart and browser session rotation. To rotate one app, create a replacement, update that app, and revoke the old grant in the same page. Revocation stops acceptance of new requests using that token; requests already admitted can finish. Other grants, WebUI access and device Gateway Keys are independent.

For inference, use one [named Gateway device key](gateway.md#devices-and-usage) per app, even for two apps on the same computer. Send that key to the inference endpoint (for example, `POST /v1/responses`) and pass the selected EMP model ID as `model`. Use EMP WebUI's Gateway controls to see the device's usage or revoke its key. A management token does not authorize model calls, and the Gateway Key does not authorize this API. To add, renew or restore a subscription login, use EMP's existing WebUI. Applications never receive subscription credentials, administrative sessions, Gateway Keys, stored provider Keys, or private file paths from this interface.

## Management v1

The routes below are relative to `management.base_path`. Use the local Core URL, JSON bodies with `Content-Type: application/json`, and the bearer header on each request. Native clients can omit `Origin`; cross-origin browser requests are not supported.

| Method and path | Required permission | Result |
| --- | --- | --- |
| `GET /services` | `services.read` | `{instance, revision, services}` |
| `GET /models` | `models.read` | `{models}` |
| `POST /external-services` | `external_services.write` | Add one service. Returns `{instance, revision, service}` |
| `PATCH /external-services/{id}` | `external_services.write` | Edit one service. Returns `{instance, revision, service}` |

Each service has `id`, `kind` (`external_api`, `subscription`, or `native`), `status`, and `editable`. External services additionally have `name`, `enabled`, `protocol` and `auth_mode`. `status` is one of `configured`, `disabled`, `key_required`, `sign_in_required`, `managed_in_emp` or `unavailable`; `configured` does not promise that the upstream will accept a call. Provider addresses are omitted from the listing, since a URL path can itself contain private data.

Each model has `id`, `kind`, `service_id` (or `null`) and `available`. Configured external models also have `upstream_id`, `display_name`, `enabled` and `visibility`, including models disabled or hidden from the catalog. Availability reflects EMP's current model catalog and configuration rather than a live upstream test or a guarantee that a given Gateway device can use the model. For example, a hidden but enabled model is not listed as available here.

### Add or edit an external service

First read `/services` with a `services.read` grant and retain its `instance` and `revision`. Send both back in the write. The write permission does not imply read permissions; when an app edits services it normally requests `services.read` as well, and `models.read` if it needs to load existing models.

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
| `401 management_token_invalid` | Ask the user to authorize the app or use the replacement token. |
| `403 management_scope_required` | Ask the user to issue a grant with the missing permission. |
| `403 management_origin_rejected` | Check that the app is using the instance's direct loopback URL. |
| `403 external_service_not_editable` | Open the service in EMP. |
| `409 config_revision_conflict` | Read the current state and reapply the intended change; do not resend the old snapshot blindly. A restart also requires reading a fresh revision. |
| `409 external_service_exists` | Read the existing service. Use its ID with `PATCH` only if it is the service the user meant to edit. |
| `400 replacement_key_required` | Ask for the provider key to use with the changed connection. |

The grant-management routes used by EMP WebUI are not part of this third-party API. Managing grants, exporting credentials, saving the entire Core configuration, integration changes and stopping EMP remain local administrative operations.
