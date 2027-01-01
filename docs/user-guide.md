# EMP user guide

[Quick start and downloads](../README.md) · [中文版](user-guide.zh-CN.md) · [Tutorials](tutorials.md)

[Sign-in](#sign-in) · [Providers](#providers) · [Model picker](#model-picker) · [Tools](#tools) ·
[Statistics](#statistics) · [Migration](#migration) · [Desktop](#desktop) · [Feedback](#feedback) · [Troubleshooting](#troubleshooting) · [Command line](#command-line)

## Sign-in

**Native** means the sign-in Codex is using on this device. To add a second
subscription without changing Native, choose **Add service → auth.json**.
Select or paste an authorized `auth.json`, give it a unique name, then click **Import subscription**.
An imported sign-in is a snapshot. If it expires, import a fresh copy from the
original device. Keep this file private.

### Change the Native sign-in

You can use external models without a Codex subscription or OpenAI API key.
With file-based credentials, EMP creates an **EMP local key** if Codex is
signed out. It preserves existing sign-ins. If Codex uses a system keychain,
a missing login file does not trigger automatic key creation. Click the account icon beside Native and open **Change sign-in method**
to sign in to a subscription with an official device code or browser, enter your
own OpenAI API key, use an existing Other subscription, or switch to an EMP local
key. Restart Codex Runtime after switching. Removing the local key restores the
native connection while EMP keeps running.

To switch an existing Native subscription to a local key, open **Change sign-in
method → EMP local key**. Keep the subscription as an Other account or
remove the current Native sign-in, then restart Codex Runtime.
Free Native and EMP local-key mode use one EMP image tool with the configured
subscription route. Paid Native keeps its native image tools. Restart Codex
Runtime to load the tool; existing chats and sign-in stay in place.
[Sign-in and image routing](gateway.md#codex-image-tools-with-an-emp-local-key).

The **EMP local key** connects Codex to EMP. It is not a management credential.
Other trusted local clients can use your existing session. For a client that
requires an API key, open **Settings → General → EMP Keys**. The default
is model access only. Copy the Key at creation; it won't be shown again.
Only give trusted clients management access. They can change settings and,
if migration is allowed, export login credentials and API keys. Revoking
the EMP Key does not invalidate credentials already exported.

Use [Device Gateway](gateway.md) for separate device usage and revocation.
Changing Native does not change the gateway key.

## Providers

Choose **Add service**, select a preset or **Custom API**, then save the service.
Use its settings to update the model list. A model in a catalog does not prove
your account can run it. Testing a model sends a request and may incur charges.

### DeepSeek

For `deepseek-v4-pro` and `deepseek-flash` on `https://api.deepseek.com`,
**Auto** uses the [official Responses API](https://api-docs.deepseek.com/guides/responses_api/)
with the base URL or `/v1`. If the URL ends in `/chat/completions` or `/responses`,
**Auto** uses that protocol. You can explicitly select **Chat Completions** or
**Responses**; existing Chat Completions configurations stay on Chat Completions.
Third-party services keep their configured endpoint and protocol.

For continued tool calls and follow-up questions, new turns keep encrypted
reasoning state in the conversation and send it back only to its original
DeepSeek route. EMP cannot recover reasoning omitted from older conversations.
If Chat Completions rejects an older conversation for missing reasoning,
start a new conversation with the context you still need.

### Inception

For Mercury 3, choose **Inception / Mercury**, enter your Inception API key, then
open **Manage models → Update model list** and select `mercury-3`.

### OpenAI CPA

For a self-hosted Codex account pool, choose **Add service → API → OpenAI CPA**.
Enter the CPA Base URL and service key, select **Responses** or **Chat Completions**,
and update the model list. A compatible quota observer adds 5h/7d quota and trends
for the pool and its accounts. [CPA observer contract](usage-accounting.md#cpa-operator-integration)

If the pool omits model options, EMP matches the upstream ID against local
subscription catalogs, then the catalog bundled with the installed Codex.
This works with an EMP Local Key even without a ChatGPT subscription.
Update the model list to pick up changes from the pool. In **Edit model**,
set a context window within the supported range or clear it to follow Codex.
If Codex doesn’t show a Fast button, you can turn on **Use Fast by default**
for a model that supports priority. Starting with the next regular request,
EMP asks for priority only if Codex has not specified a tier. No restart is
needed. Turn it off to follow Codex. Priority may increase usage, and the pool
decides whether it can serve that tier.

With Responses, EMP tries WebSocket on the first real Codex WebSocket request.
If the pool accepts the previous response ID, later turns and tool results send
only the new input. If the pool declines the upgrade, EMP uses HTTP. If it
rejects the previous ID, Codex can resend the full working context over WebSocket.
There is no extra test conversation.

### Vertex AI

Choose **Add service → Vertex AI** and select an authentication method. EMP uses a Google Cloud API key for Gemini; leave the project ID empty to use Vertex AI Express, or use a key bound to a service account with a project. Google Cloud Application Default Credentials (ADC) or a service-account JSON file support both Gemini and Claude and require a project ID and location. Enable Vertex AI and grant the project access to the models you use.

API key mode uses EMP's reference catalog of Google models; test a selection to check access in your project and location. ADC and service-account mode retrieve the catalog from Google. ADC uses the system account running EMP; restart EMP after changing its local ADC. EMP encrypts imported service-account JSON in its credential store.

### Claude Code

For Claude, open **Add service** and choose **Local subscription** or **CPA**
in the **Claude Code** section. Both routes require the installed Claude Code CLI.

- **Local subscription** reuses the Claude Code subscription sign-in for
  the current OS user. Before each request, EMP checks for a Claude.ai subscription
  sign-in; CLI API-key and Console auth do not qualify for this mode. If needed,
  sign in through Claude Code. Open **Manage models**, click **Update model list**,
  select models and save to add them to Codex's model picker. **Add model manually**
  remains available for additional aliases or full IDs.
- **CPA** uses a Claude-Code-compatible CPA Base URL and API key. For direct
  Anthropic API access, add the separate **Anthropic API** Provider.
  Services exposing the CPA observer's `/v1/quota` show 5h/7d remaining quota
  and the nearest reset. Hover over the quota to inspect individual accounts.
  If the pool reports both expired authorization and a rate limit, the details
  show both. Stale readings have no reset countdown and do not count toward the pool total.
  The trend button shows either the entire pool or one account, with separate
  5h/7d curves. EMP records observations approximately every five minutes and
  retains 15 days; recording continues while the Web UI is closed.
  CPA connection settings link the [quota API integration contract](usage-accounting.md#cpa-operator-integration).
  Services without that endpoint hide quota refresh, trends and meters.

Codex executes the tools. The Claude Code route buffers the reply until
generation finishes. Images and inline documents require support from both
the selected model and the upstream.

## Model picker

Use **Manage models** on a subscription to set visibility and per-model
context. A blank window uses the model default. Use distinct service names
without `/`. When a service is renamed, old conversations can keep using its
former name.

Confirmed copies of the same ChatGPT account share one service, including Native
and imported credentials. Conflicting model visibility and context settings are
resolved in the import preview before committing the import. An `auth.json`
import without model settings inherits the existing account's settings.
Removing a merged imported service removes its
confirmed imported aliases together; the local Native sign-in is preserved.

EMP updates its catalog when services change. Native subscription integration uses
Codex's online catalog: response version notifications refresh a running engine
without restarting it on supported clients.
An already-open picker must query the updated list; an immediate idle-picker
update is not guaranteed. API-only integration retains the static-file fallback,
and an engine already started with that static catalog needs a restart to change
catalog sources. `model/list` has no supported `forceReload` parameter.

**Refresh model list** retrieves the subscription catalog with that account's credentials. Configured values cannot exceed the upstream-advertised maximum. Codex's default 95% effective percentage is preserved, so an advertised 872,000-token window becomes 828,400 usable tokens.

External provider models use the same 95% rule, so a 256,000-token window shows as 243K in the Codex model picker. The catalog display and EMP request checks use the same effective window.

For Claude Code models, edit the context window to set Codex's history budget.
EMP checks and compacts that history; Claude Code's own compaction is disabled.
The configured budget can be smaller than the model's capacity. For models that
require the extended-context option, keep `[1m]` in the upstream model name;
models with native 1M context do not need it. Increasing the budget does not
increase the capacity offered by the model or account.

Use the global eye control in the right-side **Model display** to show or hide
context labels there and in the Codex model picker for Native, Subscription and
External provider models. Manage each service’s models from its own settings. The
control changes catalog labels, not context windows or request limits.

### Codex runtime

Maintenance targets the latest five stable Codex minor series: the latest stable
series and the previous four. Patch releases share a series; prereleases do not
move the window. See the [maintenance target and dated acceptance results](codex-compatibility.md).

EMP supports Codex CLI, desktop App and IDE extension installations without a
universal minimum engine version. Each operation depends on the interfaces that
the installed engine actually provides. If an engine lacks quota reads, quota
reset or catalog inspection, EMP reports that operation as unavailable; it does
not reject all requests solely because of the version number. Authentication,
protocol and conversation-history checks still apply.

Diagnostics show the App or extension version separately from its Codex engine
version. An available engine means EMP could run it and read its version, not
that every feature has been verified. Model catalog refresh uses the observed
engine version; if it cannot be determined, EMP keeps the cached catalog and
reports that refresh is unavailable.

EMP edits the shared Codex `config.toml` for clients using the same Codex home.

To query account quota, EMP selects a trusted, executable Codex engine with an
observed version from these locations (a configured binary wins):

- the Codex App runtime,
- the active `.codex` managed runtime,
- OpenAI's VS Code / Cursor extension runtime,
- a standalone `codex` on `PATH`,
- on Unix, nvm installations under `NVM_DIR`, `$XDG_CONFIG_HOME/nvm`,
  `~/.config/nvm`, or `~/.nvm`,
- and, on Linux, `$CODEX_HOME/plugins/.plugin-appserver/codex`.

Discovery covers Windows x64, Linux x64 and ARM64, macOS Intel and macOS Apple Silicon.
EMP recognizes the known installation layouts of the CLI, IDE extension and
desktop app on each platform.

Known nvm locations also work when a desktop launcher has a minimal `PATH`.
An npm-installed Codex uses its installation's trusted Node interpreter, so
manual `codex` or `node` symlinks are unnecessary.

EMP does not stop or restart your running Codex backend. Quota checks use a
separate CLI helper; they do not launch the desktop GUI. Applying or restoring
changes the saved settings. When Codex next reaches EMP (its model list or a turn), EMP
reads `model/list` from Codex's local control socket and pushes the catalog
observation to the Web UI. This read-only check does not reload the backend or
verify its request routing. If the control interface is unavailable, EMP reports
that settings are saved and the catalog is unverified; this does not mean the
App has stopped. If a restart is needed, use the backend's usual
launcher when your active work permits it. There is no background polling.

## Tools

Use **Settings → Cross-service subagents** to allow or disable external models as
subagents. Codex controls the tasks and approvals. If you enable Codex search
for external models, the search runs through an available Codex subscription.
[Subagent compatibility](external-collaboration.md)

The header **Settings** button groups automatic activation, Codex web search for
external models, and routing. Auto Review uses the dedicated review model on the conversation’s subscription
or OpenAI CPA Responses service. If that service cannot review, switch to
manual approval in Codex. EMP does not send the review to another account or
the chat model. Codex decides whether to prompt you or request automatic
review. A team server outage blocks requests that need a team budget check,
not reviews on an independent subscription or CPA service.

The `auto_review_fallback` setting has no effect on routing.
`background_compaction` controls whether Codex
can start summarizing a long conversation in the background. Turning it
off may leave more work for the next turn; it does not select an account.

Open **Settings → Native services → Image and memory routing**.
Image generation and editing can follow the
conversation (the default), use a specific subscription, or automatically select
an available account. Automatic image selection considers shared and image limits;
server-side image references stay with their original account. Saved choices are retained.

## Statistics

Click an activity dot to view recent request targets, returned models, timings,
actual dispatch counts, retries and error sources, including image generation/edit
records and any token usage reported upstream.

- Historical and live token usage by time, account, and Provider.
- API-equivalent cost estimates with daily price updates.
- **Statistics → Annual recap** is available January 1–10 in the browser’s local time.
  It opens to the previous calendar year; you can also choose an earlier year.
  View this EMP instance’s recorded usage with the arrow keys or autoplay, or skip to
  Detailed overview. Statistics filters do not affect the recap. Use **Save ticket**
  to export a PNG without account or model names.
  If usage is incomplete, select **?** next to the metric in Detailed overview for details.
  The recap does not read conversation content.
- **Statistics > Session bills**: search by session name or ID, sort by recent
  activity, tokens or estimated USD, and expand model usage and cache reads/writes.
  Auto Review, Sidechat and subagent usage belongs to the main conversation, with
  model and task breakdowns for the selected period. Unknown prices, missing usage
  and known zero rates stay distinct.
- Subscription quota snapshots and local trends.
- Usage grouped by service type and model, with account and service breakdowns.
- Call details with the session name, selected model, model sent upstream and
  upstream-reported model, tokens, cache reads/writes, duration, TTFT and TPS.
- Performance summaries and time charts for a selected period, with per-model
  averages and sample counts. TTFT measures time to the first text or tool
  arguments. TPS measures visible output over the first-to-last content interval,
  subtracting reported reasoning tokens. Call details retain end-to-end TPS,
  including waiting and retries. Buffered responses have no estimated generation TPS.
- Interrupted, failed and delivered outcomes, dispatch counts and retries.
- Pricing references: price a model with no public price as another model (for example as `gpt-5.5`). Records without a known price are marked separately; amounts sum only usage that can be priced.

Performance history survives EMP restarts. Missing upstream cache data is shown as unavailable rather than estimated.

See [usage accounting](usage-accounting.md) and its [verification contracts](usage-accounting.md#verification).

DeepSeek and Moonshot/Kimi show account balances beside the model count,
in the same position as subscription Credits. Their information pages include
the official billing link. If a refresh fails, a warning appears next to the
last known balance. Hover over the balance or open the information page to see
when it was last checked successfully and why the refresh failed. Balances
are separate from EMP's API-equivalent usage estimates.

## Migration

EMP can export and import password-protected `.emp` migration files.

**Service migration** offers **Import**, **Export** and **Tunnel** from one chooser.
Import and export share the service selection view; Back keeps your entries.
For two computers on the same LAN, choose **Tunnel**. Select
services on the sender and create a 49-character code, valid for a fixed five
minutes. Paste it on the receiver, approve that receiver on the sender, then preview
and import. EMP selects the local network automatically. Sending and receiving
share one page. Credentials are encrypted in transit and each code works once.

Choose the `.emp` file, enter its export password, then click **Open migration
package**. Review the services before clicking **Import**. The preview and demo
have a Back button that retains the chosen file and password; closing discards
the dialog.

An export can include:

- Native Codex settings and credentials,
- additional subscription accounts,
- external Providers and API keys,
- imported models,
- model-family display settings.

Native credentials imported on another machine become an additional subscription instead of replacing the destination machine's current login.

EMP v0.9.0 through v0.9.9 use the same encrypted migration format, and a current EMP can import files exported by those versions. Use the same or a newer EMP version when moving settings forward so newer fields are not lost.

Team members need administrator access for migration. For ongoing team
sharing, use [Team Workspace](official-modules.md) instead of sending a file
on each update. Usage history stays out of the migration package.

## Desktop

### Tray and startup

Desktop launch opens an authenticated local WebUI and keeps an EMP icon in the
system tray (the menu bar on macOS). Left-click or right-click it for the same
three actions: **Open WebUI**, **Restore Native / Enable EMP**, and **Quit EMP**.
Opening EMP again from the desktop with the same configuration opens the running
service's WebUI instead of starting a second service.
Closing the browser leaves EMP running. Restore Native keeps the tray available;
Quit EMP waits for active requests, restores native settings, and exits.
Open WebUI pages then close when the browser allows it; other pages show
**EMP has exited** and stop sending requests.
The menu follows the language selected in WebUI. Linux desktops need a
StatusNotifier-compatible tray or panel.

If you launch EMP from its desktop icon and leave it running when you sign out,
shut down, or restart, it returns to the tray at your next login without opening
a browser. **Quit EMP** cancels this. A rejected quit, closing the browser, or
choosing **Restore Native** does not. Automatic Codex activation is a separate
setting: it controls what EMP does once running. The OS schedules login items,
so Remote Control may start first. Headless servers and commands with custom
configuration files or ports do not register a login item.

Open **Settings → General → EMP icon** to choose the sunglasses icon, a service
icon in color or monochrome, or a square SVG up to 1 MB. The selection is saved
on this device and updates the browser tab, tray, desktop shortcuts and
macOS application/Dock icon.

On Windows and macOS, normal startup connects Codex through `localhost` so local proxy
exceptions apply. EMP automatically upgrades its previous numeric loopback
setting on the same port and preserves the original settings for restoration.
If only built-in models appear and Codex reports a 502 fetching `/v1/models`,
check that the proxy bypasses both `localhost` and `127.0.0.1`. A Native
login fetches the live list, while EMP Local Key uses a local catalog file.
No special launch command is needed. An already-open Codex client may need a
normal restart after its current work finishes to load changed settings.

### Storage

Open **Settings → Storage** to see how much space EMP uses on this device.
The colored bar shows the share of each category. Expand the breakdown for
individual sizes. Cleaning old logs keeps the current run’s logs. EMP retires
temporary backups after a successful history repair and keeps any backups
whose repair could not be verified.

- **Compact usage ledger**: Copy the command, quit EMP and run it in a terminal.
  This reclaims unused space without deleting usage or pending Team reports.
- **Uninstall EMP**: Run the preview command first. It does not delete files.
  Check the configuration path and any pending Team usage before following
  the terminal instructions. You can let Team finish reporting first. Removing
  EMP leaves original Codex settings, sign-ins and conversations, generated
  images, exported backups and cloud records in place.

### Settings and updates

Desktop launch stores configuration in the normal per-user location:

- **Windows**: `%LOCALAPPDATA%\EasyMultiProvider\config.json`
- **macOS**: `~/Library/Application Support/EasyMultiProvider/config.json`
- **Linux**: `$XDG_CONFIG_HOME/easy-multi-provider/config.json` or `~/.config/easy-multi-provider/config.json`

The Linux user installer places the binary at `$XDG_DATA_HOME/easy-multi-provider/EMP` (default `~/.local/share/easy-multi-provider/EMP`) and the launcher at `~/.local/bin/EMP`.

The Linux user installer and Web UI updates do not require sudo or an administrator password. Configuration and account data stay in the user configuration directory and are not replaced by binary updates. Existing system `.deb` installations remain managed by their package manager.

A red dot on **Check updates** marks an available release. If an older Windows
version exits during an update without reopening, download `EMP.exe` from
[Releases](https://github.com/Killow1998/EasyMultiProvider/releases/latest),
replace the closed executable and open it. Your accounts and settings stay in the user configuration directory.

Select **Install update** in the release notes to return to the module list.
The module row fills as the download progresses, with the byte count and
percentage in place of the description. Once installation finishes, the row
shows the new version and the description returns.

After an interruption, even a forced quit or a reboot, reopen EMP and select
the same Core or module update or installation again. When the source supports
resuming, the Core update window shows how many bytes EMP reused. For a
separate module download, the module row continues from the saved progress.
The last unsaved part downloads again. [How updates work](self-update.md)

### Restore Native and resume a conversation

While EMP is active, it converts EMP-owned checkpoints in each request when
switching to a native model. It does not migrate saved histories in the
background. **Restore Native**, normal Web UI quit, and `EMP restore` still make
a best-effort attempt to convert eligible idle histories before restoring
configuration, preserving original history and native ciphertext. Active
conversations are left untouched.
**Restore Native** keeps EMP and its management page running; **Enable EMP**
can apply integration again in the same process. **Quit EMP** restores native
settings and then ends the service.
The Web UI waits for active requests before restoring or quitting. Idle
WebSocket connections close normally. Closing the terminal or receiving an OS
exit notification restores EMP-owned settings without converting history, then
waits for background work; an active turn can be interrupted. Windows logoff and
shutdown are handled inside EMP before termination, while canceling shutdown
leaves EMP running.
Force-killing a process or losing power gives it no opportunity to run cleanup.

For a specific old conversation that still contains EMP compaction data after
EMP is disabled, close that conversation and run:

```sh
EMP migrate-history --thread-id CONVERSATION_UUID
```

This command automatically backs up changed history and migrates only the
selected conversation without interactive prompts. It preserves the parent and
other conversations. It rejects migration while the selected conversation is
being written. Reopen Codex to load native settings,
then resume the same conversation. `CODEX_HOME` selects the Codex home as usual.
The tool converts EMP-owned checkpoints. Use the original Native Codex route
to resume a turn that still needs encrypted agent messages.

## Feedback

Feedback is off by default. Opt in when prompted or open **Settings → General → Participate in problem feedback**.
EMP keeps local summaries of new problems for up to 30 days. It does not import older logs or send reports when you opt in.
Open **Recent problems → Diagnostics** to review routine network failures and recovered
continuations. Neither lights up the feedback indicator. Interrupted partial replies
and unresolved continuations stay in **Recent problems**. If a subscription login
expires, check the account page. Automatic quota checks pause until you update
the credentials, but you can still refresh manually.

1. Select **Report** next to an error or open **Recent problems** from the feedback icon.
   Use **Report the current page** even if there was no error.
2. Check the category and choose whether to include recent page actions. A note, contact email and one screenshot are optional.
   Hide sensitive details before attaching an image.
3. Select **Preview report** to check the recipient and contents, then choose how to share it.

| Option | What happens |
|---|---|
| Send privately to maintainers | EMP encrypts the report on your device. A report ID confirms delivery. The encrypted copy expires after seven days. Each installation can send three reports daily, resetting at midnight Beijing time (UTC+8). |
| Export redacted ZIP | Saves a local copy without using a submission. The ZIP is not encrypted and can include your note, email or screenshot. Review it before sharing. |
| Preview public issue | Makes a draft without notes, email, report IDs or attachments. Copy and review the draft before posting it on GitHub yourself. |

Automatic diagnostics exclude conversation content, credentials and raw logs. If delivery is uncertain, use **Check receipt**
instead of resubmitting. If the report was not sent, you can choose **Send automatically when online** for that report
only. You can cancel it or let it expire after seven days. Turning feedback off clears local problem summaries and recent
feedback actions and cancels unsent reports. It cannot recall delivered reports or delete files you exported.

## Troubleshooting

### Proxies

EMP automatically detects proxy settings from its launch environment or operating system.
Explicit proxy environment variables take priority; otherwise EMP reads the system proxy.
Windows users can launch EMP normally without special commands. Clients should bypass their
proxy for EMP's `localhost` address; EMP can still use a proxy for upstream services such as
`chatgpt.com`. Setting only `NO_PROXY` does not disable EMP's system proxy.
If using TUN mode, confirm that the proxy software started its TUN interface successfully
with the permissions it requires. System proxy exceptions and TUN routing rules are separate.
For failed HTTP calls, diagnostics distinguish unavailable proxies, DNS failures, TLS
failures and connection timeouts, with guidance for the corresponding settings.
For a WebSocket 502, check whether the connection failed while opening the proxy
tunnel or negotiating TLS, or the service returned 502 during the upgrade.

### Where to look

- **A model is missing from Codex.** Check EMP model settings and integration status. Select and save the model, enable EMP, then reopen the model picker. If EMP asks you to reopen Codex, finish its current work first.
- **The client errors, but EMP has no matching call.** Check the client base URL, port and local proxy rules. Confirm the client points to this EMP instance and allows direct local connections. Missing records alone do not identify the cause.
- **A call is rate limited or interrupted.** Open **Statistics → Calls**. Read the upstream retry advice and actual attempts. After output or tool activity, check the task result before deciding to retry.
- **You want to stop using EMP routing.** Open the tray menu or WebUI. Restore Native keeps EMP available; Quit EMP restores settings and ends the service.

If no [problem summary](#feedback) is available, check **Statistics → System diagnostics** for your current environment.
Review any details you share and keep credentials, API keys and full configuration files private.

### Settings recovery

If saved settings or their encryption key cannot be opened, EMP shows a recovery
page with **Clear old settings and set up again** and **Quit EMP**.
Clearing requires confirmation and creates new settings and a new master key;
accounts and API keys must be imported again. **Keep a backup** is optional and
unchecked by default. Selecting it retains the old settings and key together;
otherwise the old local EMP data is removed after the reset succeeds. Native
Codex sign-in, conversations and custom external data directories are preserved.
An interrupted reset uses the same confirmed action; EMP handles the saved
transaction files automatically. Developer-supplied external key overrides are
reported as launch errors and do not enter this local-settings recovery flow.

### Local security and diagnostics

EMP binds the management UI to the local machine by default.

- Subscription credentials and Provider API keys are encrypted locally.
- Saved credentials are not returned to the browser after being stored.
- Local configuration, encrypted state, and generated catalogs are excluded from Git.
- EMP creates a private local encryption key automatically on first start.
- No manual key-generation environment variable is required.

Each start also prints a `Diagnostic log: ...` path. The diagnostic journal stores bounded structured runtime metadata for troubleshooting.

It does **not** record prompts, responses, tool payloads, HTTP bodies, headers, cookies, or credentials.

Managed logs are kept under `state/logs/`; the oldest data is removed automatically when the journal exceeds 10 MiB in total.

See [diagnostic journal specification](diagnostic-journal-spec.md).

Compaction data is separate from logs. EMP encrypts summaries in
`state/history-checkpoints.enc` for reuse within the same conversation and
service identity. [What is cached](sidechat-history.md#destination-budget-and-reuse)

## Command line

If EMP is running, use `EMP status`, `EMP providers list`, `EMP models list`, `EMP accounts list`, `EMP quota`, `EMP usage` or `EMP modules list`. Add `--json` for scripts. [CLI reference](cli.md)

To share EMP with other apps, run `EMP serve --shared`. This starts or reuses the matching local service without opening a browser or enabling a new Codex integration. Add `--open-browser` if you want the WebUI. Signing in renews the browser session without changing EMP Keys or Gateway Keys. [Connecting an app](shared-management-api.md)

Packaged builds can also run explicitly as a service.

Windows:

~~~powershell
.\EMP.exe --version
.\EMP.exe serve --config config.json
~~~

Linux archive, from its extracted directory:

~~~bash
./EMP --version
./EMP serve --config config.json
~~~

EMP listens on `http://127.0.0.1:4200` by default. Use `--port` only when that port is already occupied.

Keep the service running while using EMP. The plain `serve` commands above
print a private, one-time sign-in link. Shared mode does not.

### Install from source

Install Git and a Rust toolchain ([`rustup`](https://rustup.rs/)), then:

~~~bash
git clone https://github.com/Killow1998/EasyMultiProvider.git
cd EasyMultiProvider
cargo build --locked --release -p emp-app --bin EMP
./target/release/EMP serve --config config.json
~~~

For tests, use the [development workflow](development-sop.md) and
[packaging instructions](packaging.md).
