# Configuration

How opi-cli finds opi-hub, proves it is talking to the right one, and starts one when none runs. Read this when
opi-cli cannot connect, or when you run more than one hub.

## Contents

- [Which hub](#which-hub)
- [The hub key](#the-hub-key)
- [Auto-start](#auto-start)
- [Client name](#client-name)
- [Remembered probe](#remembered-probe)
- [Variables and files](#variables-and-files)

## Which hub

opi-cli picks the hub in this order:

1. `--hub <url>`
2. `OPI_HUB_URL`
3. the hub named in the discovery file, `endpoint.json` in the hub's run directory

The run directory is `OPI_HUB_DATA_DIR` when set, else `%LOCALAPPDATA%\OPI\Hub` on Windows. On Linux it is
`$XDG_RUNTIME_DIR/opi-hub`, or `$XDG_STATE_HOME/opi-hub/run` (`~/.local/state/opi-hub/run`) when `XDG_RUNTIME_DIR`
is unset or empty. That is the hub's own rule, and opi-cli follows it. When `XDG_RUNTIME_DIR` is set and no hub answers
in its folder, opi-cli also looks in the second folder, where a hub started from a cron job or a system service records
itself.

A blank `--hub` is a usage error (exit 2). A blank `OPI_HUB_URL` counts as unset.

```console
opi --hub wss://127.0.0.1:8391 probe list
```

An override (`--hub` or `OPI_HUB_URL`) names one hub and never starts one. If it does not answer, the exit is 3.
`opi hub status` never starts a hub either.

## The hub key

Every connection is TLS (`wss://`), and the program at the address must first prove it holds the hub's key. opi-cli
reads the key from:

1. `OPI_HUB_KEY_FILE`, a copy of the hub's `access.key`. It needs `--hub` or `OPI_HUB_URL` too.
2. `access.key` in the hub's run directory.

`opi hub trust --fingerprint <fp>` saves the key that a named key file's hub must show. `opi doctor` prints the key it
checked. A key that cannot be read, is not safe to use, or that the hub refuses fails with `hub_access` (exit 3)
before anything is sent.

`opi hub identity rotate` changes the hub's key. It needs the hub stopped: while a hub holds the state folder it fails
with `hub_running` (exit 5). If it cannot read or write the hub's key files it fails with `hub_access` (exit 3).

## Auto-start

A command that needs the hub starts one when none answers. opi-cli runs `opi-hub` from the folder of the `opi`
executable, else from `PATH`, with no flags. The hub runs detached, so it outlives the command and Ctrl-C does not
reach it. Its output goes to `hub-output.log` in the hub's log directory. Two commands started together leave one hub.
A start stops at a running opi-hub that uses another Hub API: it starts no second hub and says `protocol_mismatch`.

`opi hub start --log-values` and `opi hub start --allow-unattended-takeover` start a hub with those options, but only
when that command is the one that starts it.

A hub that does not answer within 10 s (`HUB_START_TIMEOUT`) is left to finish starting, and the command exits 3 and
names the log.

Commands that start a hub when none runs: `opi hub start`, `opi doctor`, `opi probe`, `opi session attach`,
`opi target` and `opi gdb`.

Commands that never start a hub: `opi hub status`, `opi hub stop`, `opi session list`, `status`, `detach`, `watch` and
`capabilities`, and `opi flash`, `rtt`, `debug`, `reg`, `mem`, `bp`, `wp` and `control`. These need a session, so they
fail with `hub_not_running` when no hub answers. Every command that runs with an override also never starts one.

## Client name

`--client-id <name>` sets the name this client shows the hub. The default is `OPI_CLIENT_ID`, then your user name
(`USERNAME`, else `USER`), then `opi-cli`.

## Remembered probe

opi-cli remembers the serial of the probe you last picked, whether with `--probe` or from the numbered list, in
`opi-cli.json` in the hub state folder. Delete the file to forget it.

The state folder is `$XDG_STATE_HOME/opi-hub` or `~/.local/state/opi-hub` on Linux and `%LOCALAPPDATA%\OPI\Hub` on
Windows. `OPI_HUB_DATA_DIR` overrides both.

With several probes and no `--probe`:

- At a terminal, without `--json`, opi-cli uses the remembered probe while it is listed and says so. Otherwise it shows
  the probes numbered and asks for one.
- In a script, or with `--json`, it exits 2 and lists the probes. `--probe remembered` uses the remembered probe.

The same holds for `opi session attach`, `opi probe vtref`, `opi target resolve` and `opi gdb`.

## Variables and files

| Name | Meaning |
|---|---|
| `OPI_HUB_URL` | The hub's WebSocket URL when `--hub` is not given. Names one hub and never starts one. |
| `OPI_HUB_KEY_FILE` | A copy of a hub's `access.key`. With `--hub` or `OPI_HUB_URL`, the key that hub must prove. |
| `OPI_HUB_DATA_DIR` | The hub's data folder: its run files, its logs and `opi-cli.json`. |
| `OPI_CLIENT_ID` | The `--client-id` default, before the user name. |
| `OPI_SESSION` | The session of a command given no `--session`. Blank counts as unset. See [Pick a session](hub-and-sessions.md#pick-a-session). |
| `USERNAME`, `USER` | The user name for the `--client-id` default. `USERNAME` is read first. |
| `XDG_STATE_HOME` | On Linux, the account state folder, which holds the hub keys `opi hub trust` saved. |
| `LOCALAPPDATA` | On Windows, the same folder. |
| `PATH` | Where a start looks for `opi-hub`, and `opi update` for `wget`, and outside Windows for `curl` and `sh`. |
| `SystemRoot` | On Windows, the folder in which `opi update` finds `curl.exe` and Windows PowerShell. |
| `opi-cli.json` | The serial of the probe last picked, in the hub state folder. |

`HOME` and `XDG_RUNTIME_DIR` are read by the hub's folder rule, not by names opi-cli defines. `opi update` puts the
install script in the system's temporary folder: `TMPDIR`, on Windows `TMP` or `TEMP`. `tests/golden/environment.json`
lists each name with its test or a reason.

## See also

- [Hub and sessions](hub-and-sessions.md)
- [JSON output and error names](errors.md), for `hub_access`, `hub_unreachable` and the other connection failures
- [README](../README.md)
