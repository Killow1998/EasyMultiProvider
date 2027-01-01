<p align="center">
  <img src="assets/branding/easy-multi-provider-icon.svg" alt="EMP" width="88">
</p>

<h1 align="center">EasyMultiProvider</h1>

<p align="center"><strong>Switch ChatGPT accounts and API models in the Codex model picker.</strong></p>

<p align="center">
  <a href="https://github.com/Killow1998/EasyMultiProvider/releases/latest"><strong>Download EMP</strong></a> ·
  <a href="#quick-start">Quick start</a> · <a href="#optional-modules">Modules</a> ·
  <a href="docs/user-guide.md">User guide</a> · <a href="README.zh-CN.md">简体中文</a>
</p>

EMP runs on your computer alongside **Codex CLI, the desktop app or your IDE extension**.
Keep your current sign-in, add a second subscription or an API service, and choose
where to send the next turn. Codex still manages the conversation, tools and permissions.

![EMP showing two subscriptions, their remaining quota, three API services and the models visible in Codex](docs/assets/overview/emp.png)

*Sample data. Services and quotas are on the left. The right side shows which models appear in Codex.*

## Quick Start

1. **[Install EMP](#installation)** on the computer running Codex. Open EMP to launch its local WebUI.
2. **Choose a source.** No module is required. Pick one of these paths:
   - **Current account:** open **Manage models** on the Native row to choose which models to show.
   - **Another subscription:** choose **Add service → auth.json**, select a file you are authorized to use,
     name the account `Work` and click **Import subscription**.
   - **External API:** choose **Add service → DeepSeek**, save your API key, then click
     **Manage models → Update model list → Show model**.
3. **Choose a model in Codex.** Save at least one visible model. If EMP shows **Enable EMP**, click it first.
   If it shows **Restore Native**, you're connected. Open `/model` or the app's model menu.
   After your first request, check **Statistics → Calls** in EMP to verify which service answered.

For example, `gpt-6.3-astra` uses your current account and `Work/gpt-6.3-astra` uses the
second subscription. The prefix selects an account in EMP. Both send `gpt-6.3-astra`
to the provider.

No ChatGPT subscription? Use an [EMP local key](docs/user-guide.md#sign-in) to connect
Codex to EMP. You still need access to the external service you choose.

## What EMP does

- **Manage accounts.** Check remaining quota and reset times. Choose visible models,
  display names and context windows per subscription. Leave a window blank to follow the model default.
- **Connect providers.** Use OpenAI Responses, Chat Completions or Anthropic Messages.
  See the setup guides for [OpenAI CPA](docs/user-guide.md#openai-cpa),
  [Vertex AI](docs/user-guide.md#vertex-ai) and [Claude Code](docs/user-guide.md#claude-code).
- **Continue a conversation.** When switching services, EMP uses the current context
  from Codex, not the entire session archive. The new service can receive visible
  messages and tool results. It cannot read facts stored only in encrypted Codex checkpoints.
  [How summaries are reused](docs/sidechat-history.md)
- **Check usage and performance.** **Statistics → Session bills** groups model and
  subagent usage by conversation. **Calls** shows cache usage, retries and timings.
  USD estimates use API prices; they are not subscription charges. [How costs are calculated](docs/usage-accounting.md)
- **Move settings.** Use **Service migration** to transfer selected accounts, services
  and model settings in a password-protected `.emp` file or over a LAN. Usage history stays local.

## Optional modules

Open **Modules** beside **Settings**. Install only what you need. You can enable,
disable and update modules without restarting EMP. A red dot marks an available update. Select **Check updates** to read the release notes.

| Module | When to use it |
| --- | --- |
| [Device Gateway](docs/gateway.md#devices-and-usage) | Connect other devices or agents with separate keys and track usage by device. |
| [Aggregate Routing](docs/gateway.md#aggregate-routing) | Combine sources for one model and assign new sessions by priority, quota or round robin. |
| [Decision API](docs/gateway.md#decision-api) | Let compatible applications call a decision model you select. |
| [Team Workspace](docs/official-modules.md#团队空间) | Sync approved subscriptions, manage member permissions and review team usage. |
| [Lead & Execute · Aero](docs/official-modules.md#aero-上令下效) | Pair a planning model with an execution model as one Codex option. |

Only the team operator deploys `empt-server`. Members install Team Workspace
and join with the team address and a seven-digit code. Approved credentials
are synced to member devices. [Workspace setup and access rules](docs/official-modules.md)

## Installation

Use an existing Codex installation. EMP does not bundle Codex.
[Supported versions and verification](docs/codex-compatibility.md) · [All release files](https://github.com/Killow1998/EasyMultiProvider/releases/latest)

| System | Download | Start |
| --- | --- | --- |
| Windows x64 | [EMP.exe](https://github.com/Killow1998/EasyMultiProvider/releases/latest/download/EMP.exe) | Double-click the executable. |
| macOS Apple Silicon | [ARM64 DMG](https://github.com/Killow1998/EasyMultiProvider/releases/latest/download/EMP-macos-arm64.dmg) | Drag EMP into Applications. |
| macOS Intel | [x64 DMG](https://github.com/Killow1998/EasyMultiProvider/releases/latest/download/EMP-macos-x86_64.dmg) | Drag EMP into Applications. |
| Linux x64 | [x64 archive](https://github.com/Killow1998/EasyMultiProvider/releases/latest/download/EMP-linux-x86_64.tar.gz) | Run the user installer below. |
| Linux ARM64 | [ARM64 archive](https://github.com/Killow1998/EasyMultiProvider/releases/latest/download/EMP-linux-arm64.tar.gz) | Replace the filename with `EMP-linux-arm64.tar.gz`. |

**First launch on macOS:** EMP does not yet have a Developer ID signature or
Apple notarization. If macOS only says it cannot verify the developer, confirm
that the DMG came from this project's Releases and matches its published SHA-256.
Then follow [Apple's instructions](https://support.apple.com/en-us/102445) for
System Settings → Privacy & Security → Open Anyway. If macOS says the app is
**damaged**, do not force it open. Use a corrected build instead.

Linux targets Ubuntu 22.04 or
compatible distributions with glibc 2.35 or newer. From your download directory:

```bash
tar -xzf EMP-linux-x86_64.tar.gz
cd EMP
./install-user.sh
```

Open **EMP** from the application menu. Linux also has one-step installers for
[x64](https://github.com/Killow1998/EasyMultiProvider/releases/latest/download/EMP-linux-x86_64-install.sh) and
[ARM64](https://github.com/Killow1998/EasyMultiProvider/releases/latest/download/EMP-linux-arm64-install.sh).

### Command line and settings recovery

Run `EMP status` or `EMP models list --json` without opening a browser. Trusted local apps can use one session for settings and model calls. An EMP Key is optional. [CLI commands](docs/cli.md) · [Connect another app](docs/shared-management-api.md)

Ask your agent to run `EMP help skill` to read the bundled [management skill](skills/emp-management/SKILL.md) offline. While EMP is running, the same guide is available at `http://127.0.0.1:4200/skill/SKILL.md` on the configured port. No export or plugin is needed.

[Run EMP from a terminal](docs/user-guide.md#command-line) · [Find your settings](docs/user-guide.md#settings-and-updates) · [Recover unreadable settings](docs/user-guide.md#settings-recovery)

## Tutorials

Open **Tutorials** in the WebUI for offline demos. [Watch the step-by-step GIF tutorials](docs/tutorials.md).
The recordings use sample data and an earlier interface. Button labels may differ.

<details>
<summary>Watch: add an API service and choose models</summary>

![Adding an API service in EMP](docs/assets/tutorials/01-add-service.gif)

</details>

## Troubleshooting

**I saved a model. Why isn't it in Codex?**

Check that the model is visible and EMP is enabled. Reopen the picker.
If EMP asks for a Codex restart, finish active work first. [Catalog and runtime checks](docs/user-guide.md#model-picker)

**My imported subscription expired.**

Import a fresh `auth.json` from the original device. For a team subscription, sync
in Team Workspace first. If the shared copy also expired, ask the owner to upload it again.

**The client reported a connection error.**

Check **Statistics → Calls** for the selected source and upstream error. If no call
appears, check the local port (default `4200`) and proxy exceptions for `localhost`
and `127.0.0.1`. [Network and diagnostics](docs/user-guide.md#troubleshooting)

**How do I switch back?**

Closing the browser leaves EMP running. Reopen the WebUI from the tray or macOS
menu bar. **Restore Native** restores Codex settings and keeps EMP open.
Leave the desktop app running to resume it silently at your next login.
**Quit EMP** restores settings, exits, and cancels login startup. [Resuming older conversations](docs/user-guide.md#restore-native-and-resume-a-conversation)

## Docs

- [User guide](docs/user-guide.md) · [Migration](docs/user-guide.md#migration) · [Updates](docs/self-update.md) · [Changelog](CHANGELOG.md)
- [Architecture](docs/architecture.md) · [Development workflow](docs/development-sop.md) · [Packaging](docs/packaging.md) · [Document archive](docs/archive.md)
- [Forwarding](docs/http-forwarding.md) · [Request limits](docs/request-limits.md) · [Subagents](docs/external-collaboration.md) · [Diagnostic logs](docs/diagnostic-journal-spec.md)

**Reporting a problem?** Turn on **Settings → General → Participate in problem feedback**
to keep local summaries of future problems. Use the feedback icon to review a report
before sending it privately, exporting a ZIP or drafting a [public issue](https://github.com/Killow1998/EasyMultiProvider/issues).
[What gets shared](docs/user-guide.md#feedback)

[Online README](https://github.com/Killow1998/EasyMultiProvider) · [MIT License](LICENSE)
