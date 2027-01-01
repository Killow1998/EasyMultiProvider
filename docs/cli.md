# EMP from the terminal

Use the same EMP executable you installed for the desktop. If EMP is already
running, start with `EMP status`. The browser can stay closed. In a directory
that isn't on your PATH, use `./EMP` or, in PowerShell, `.\EMP.exe`.

```sh
EMP status --json
EMP providers list
EMP models list --json
EMP accounts list
EMP quota
EMP usage --json
EMP modules list
```

| Command | Result | JSON key |
| --- | --- | --- |
| `status` | Running Core version, actual port, management API and guide (if available) | `version`, `port`, `management`, `skill` |
| `providers list` | Services and their configuration status, including subscriptions | `services` |
| `models list` | Models, service IDs and local availability | `models` |
| `accounts list` | Native and imported accounts, without sign-in material | `accounts` |
| `quota` | Cached quota windows and refresh errors, without calling providers | `quota` |
| `usage` | Last 24 hours, including unpriced requests | `start`, `end`, `currency`, `totals`, `write_error` |
| `modules list` | Installed versions, active state and pending restarts | `modules` |

These queries check that the listener matches the specified configuration.
They don't start a service, exchange a browser link, enable Codex or run a
model. A configured service isn't necessarily reachable. Missing quota means
unknown, not zero. The JSON cost estimate is in billionths of the indicated
currency (`totals.cost_nanos`); it isn't a subscription bill.

## Read the management skill

`EMP help` lists the commands. `EMP help skill` prints the full
[management guide](../skills/emp-management/SKILL.md) offline, without
starting EMP, opening a browser or reading any credentials.

To read the running Core's guide, use
`GET http://127.0.0.1:4200/skill/SKILL.md` with the actual port.
Follow the relative links for the operations guide and the OpenAPI contract.
These are bundled files, not a view of the machine's configuration. Reading
them needs no token and grants no permissions.

On startup, EMP keeps a local copy in `skills/emp-management/` beside
`config.json`. It refreshes only its own files there. It leaves an existing
unmanaged directory alone and doesn't install anything into an agent's home.
Run the optional Python helper from a trusted local copy, not from an HTTP
response. Routine CLI queries don't require Python.

## Choose a running instance

Queries use the usual configuration path (or `EASY_MULTI_PROVIDER_CONFIG`)
and its configured port, normally 4200. If you started EMP with overrides,
supply the same configuration and actual port. For example:

```sh
EMP models list --config ./config.json --port 4311 --json
```

A successful query exits with 0. With `--json`, runtime failures exit with 1
and return an `error` object with `code` and `message`. Invalid arguments exit
with 2. A failed connection doesn't tell you whether EMP is installed elsewhere.
Check the path and port before starting it again. `EMP --version` reports the
executable's version even when the service is stopped.

## Start a service

- Run `EMP` for the usual desktop experience.
- Run `EMP serve` in a terminal to keep the service in the foreground. The
  one-time sign-in URL it prints is private. The existing Codex startup
  preference applies.
- For a shared installation, run `EMP serve --shared`. Add `--open-browser`
  only if you want the WebUI. Neither command prints a sign-in URL or newly
  enables Codex integration. Existing integration leases follow normal recovery.
  Shared mode does not change saved preferences.

If the matching instance already owns the configuration, a second shared
launch verifies it and exits successfully. Otherwise the new service stays in
the foreground: let it keep running independently of any one client. An
unrelated listener or configuration isn't reused.

To sign in after starting without a browser, run
`EMP serve --shared --open-browser` with the same options. The
running Core opens the sign-in link itself, just like the tray action. This
explicit sign-in rotates the browser session, not EMP Keys or device keys.

## Connect a native client

A trusted local GUI or TUI can capture `EMP session --json` over a private
pipe with the same instance options. Its output includes a management
credential. Do not print or log it. Use the returned session for both
management and model calls. A client that accepts a Bearer credential can
instead use an EMP Key. [Connection examples and permissions](shared-management-api.md)

## Storage and uninstall

The desktop WebUI's **Settings → Storage** shows this EMP instance's local
file sizes, including the main usage ledger, SQLite sidecars, quota samples,
modules, logs, history-repair backups and generated images. Files at other
locations, native Codex sessions and cloud data are not included. The listed
sizes are file lengths, not a prediction of how many filesystem blocks will be
freed.

Storage cleanup only removes previous EMP runs' diagnostic logs, matching
legacy tutorial copies, or verified committed history-repair backups, depending
on the action selected. Unverified originals, current-run logs and generated
images are retained. The ledger is optimized when needed on a successful
**Quit** in EMP. **Settings → Storage** shows its status and the result
of the last optimization. To compact manually, quit this instance first:

```text
EMP compact-ledger --config PATH --json
```

To remove the instance's local data:

1. Open **Settings → Storage → Uninstall EMP** and copy its preview command,
   or run `EMP uninstall --config PATH` in a terminal using the same Codex home
   the instance uses. The preview does not delete files. `--json` returns the
   selected paths, identified file counts and pending Team usage count.
2. If Team usage is pending, keep EMP running with Team signed in while the
   existing reporting flow sends it. Preview again to check the pending count.
   If you choose to forgo the reports instead, note the exact current count.
3. Quit this EMP instance. Append `--apply` to the preview command to restore
   native Codex and remove owned local files and the login item for this
   installation. If you expressly choose to forgo pending records, include
   `--discard-team-reports COUNT` with the exact count from the preview. A
   changed count stops removal. Omitting `--apply` cancels without deletion.
4. For the Linux per-user installer, include `--remove-program` in the same
   apply command to remove its verified executable, icon, shell launcher and
   menu entry. For a user-managed binary or app bundle, follow the platform
   instructions printed by the command. Use the package manager for a
   package-managed installation.

The uninstall applies only to the matching configuration and Codex home
recorded by this EMP version. A running owner, an unverifiable Team ledger,
or conflicting Codex restoration stops removal. Codex originals and native
sessions, generated images, exported backups, external credential stores,
unknown local files and cloud records are not removed. Only verified
installation-owned files are deleted; unrelated files or links at the
configuration location are left in place.
