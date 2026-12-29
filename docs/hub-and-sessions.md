# Hub and sessions

What `opi hub stop` does and how `--force` differs, how sessions are picked, and what `attach`, `detach` and `watch`
do when something goes wrong. Read this before you script opi-cli, or when a stop or a detach does not end the way
you expect.

## Contents

- [Stop the hub](#stop-the-hub)
- [Force a stop](#force-a-stop)
- [Attach](#attach)
- [Pick a session](#pick-a-session)
- [Detach](#detach)
- [Watch](#watch)
- [When a call that changes a session fails](#when-a-call-that-changes-a-session-fails)
- [Test with a private hub](#test-with-a-private-hub)

## Stop the hub

```console
opi hub stop
```

`opi hub stop` stops opi-hub through `hub.stop`. If sessions are open it lists them and their controllers and asks
y/N, because stopping closes them. `--yes` skips the question. With no terminal and no `--yes` it exits 2 and stops
nothing.

With `--json` the result has `endpoint` (the hub's address) and `sessions_closed` (how many sessions the stop closed).

## Force a stop

`opi hub stop --force` has two cases, depending on whether the hub answers. A hub that speaks another Hub API is
ended like one that does not answer, after the same question.

### A hub that answers

opi-cli stops it through `hub.stop` with `force`, which also cuts a flash that has already started. The target state is
then uncertain. It asks y/N as a plain stop does, and waits as long.

The hub forces only for the hub operator or for the control holder of every started flash. opi-cli proves the operator
with the token the hub writes to `operator.token` in its run folder. When that file is missing or unreadable, opi-cli
says so and sends `force` alone. Its own connection holds no lease, so the hub then refuses whenever a flash has
started, naming the sessions it does not hold.

A forced stop prints each flash it cuts (session, target, probe, last progress), unless the flash ends first. The hub
records each cut, and the next hub reports that probe and target as flash-uncertain until a verified program.

With `--json`, the result has:

- `endpoint`, `sessions_closed`
- `forced`, always true. A plain stop has no `forced` member.
- `cutting`, the flashes it cuts, as the hub sends them

### A hub that does not answer

opi-cli checks that the recorded process is that opi-hub: its image name, and a start time that matches the record. Then
it:

1. asks y/N. `--yes` skips the question, and with no terminal the exit is 2. The hub's sessions end. A flash it runs is
   cut, and the next hub reports that probe and target as flash-uncertain.
2. checks the process again after the answer
3. ends the process
4. removes its stale lock, discovery and operator token files

It refuses a process that is not the recorded hub, before or after the question (`not_the_hub`, exit 3).
For a hub that does not answer, the refusal adds: if the opi-hub of that record no longer runs, delete the discovery
file. For a hub that speaks another Hub API, the refusal says to end that hub by hand.
It also refuses when that hub answered but its pid is not visible, for example in a container.

With `--json`, the result has `endpoint`, `pid` (the recorded process), `killed` (false if the process had already
ended, also while the question was up) and `removed` (the stale file paths removed).

## Attach

```console
opi session attach --target STM32F072RB
```

`attach` uses the only probe the hub lists. `--probe <selector|serial|kind|serial-prefix>` picks one:

- an exact selector wins, then an exact serial
- a kind or a serial prefix, in any case, works only when exactly one probe matches

How opi-cli picks among several probes is in [Configuration](configuration.md#remembered-probe).

`--transport` names the wire protocol: `swd`, `jtag`, `cjtag` (compact JTAG, long activation) or `cjtag_short`.
Without it the hub decides. The debug engine supports cJTAG on a J-Link (both forms) and on an XDS110 (`cjtag` only);
a CMSIS-DAP or ST-LINK probe cannot, and the attach says so. The attach shows the wire protocol in use
(`transport: <wire>`; with `--json`, `status.target.transport`). cJTAG is not yet tested on a cJTAG target.
`--speed <kHz>` asks for a probe clock. The hub refuses 0 and a clock it cannot set, and the output shows the clock the
session holds (`probe clock: <kHz> kHz`).

The session stays open, with no controller, when opi-cli exits.

## Pick a session

A command that takes `--session <id>` acts on that session, else on the one `OPI_SESSION` names. A blank `OPI_SESSION`
counts as unset. A session it names that is no longer open is an error; opi-cli never falls back to another one.

`opi session attach` prints the new id as `to make it the default in this terminal, set OPI_SESSION=<id>`. It sets
nothing. To set it in your shell:

| Shell | Command |
|---|---|
| bash | `export OPI_SESSION=<id>` |
| PowerShell | `$env:OPI_SESSION = "<id>"` |
| cmd | `set OPI_SESSION=<id>` |

`opi gdb` reads `OPI_SESSION` only when `--probe` is not given. `opi session watch` never reads it.

With neither set, `session status`, `session capabilities` and `detach` act on the only session the hub lists,
detached or not. So do `opi debug stop-reason` and `opi control force`.

Every other command that picks a session counts only sessions that are not detached. With none or several to choose
from, they exit 2 and name every session.

## Detach

```console
opi session detach
```

`detach` takes control if no one holds it, and never takes it by force. If another client holds control, the exit is 6
and names that client. A detach whose `target_state_uncertain` is true exits 9, with the hub's result as the error's
`data`.

## Watch

```console
opi --json session watch
```

`opi session watch` prints the snapshot, then one line per event, then the final document (`{"ended", "events"}`).
With `--json` the output is JSON Lines. An event kind this build does not know is printed as the hub sent it. With
`--session` it shows that session only; without it, every session, also when `OPI_SESSION` is set. The line format is
in [Feed lines](commands.md#feed-lines).

### How it ends

| What happens | Exit |
|---|---|
| The watched session closes | 0 |
| Ctrl-C (or Ctrl-Break on Windows) or SIGTERM | 0 |
| The reader closes stdout (on Linux, with stdout a pipe, at once, even when nothing is printed) | 0 |
| The hub stops. The final document is `{"ended": "hub_stopped", "events", "cause"}` and `opi: note: opi-hub stopped: <cause>` goes to stderr | 0 |
| The connection is lost with no stop (it closed, or the hub answered nothing for 60 s), or subscribing again fails. The message names the cause | 3 |

A second Ctrl-C or SIGTERM while it ends exits 0 at once.

### After an overflow

After an overflow, the hub's or the client's own when stdout is not read, opi-cli prints the overflow line, subscribes
again, prints a loss line and the new snapshot, and keeps watching.

The loss line is `opi-cli.resubscribed` with `lost`, `first_lost_event_seq` and `last_lost_event_seq` under `--json`.
In text it is `watch subscribed again: <n> event(s) lost`. The count is of events the hub recorded for any session
(`event_seq` is the hub's), so under `--session` the lost events may belong to other sessions.

## When a call that changes a session fails

`attach` and `detach` exit 9 (`outcome_unknown`) when the connection fails under them, because the change may have
happened. `opi session list` shows what is open.

A deadline that passes exits 7, and the effect is unknown there too. A flash exits 9 instead (see
[RTT and flash](rtt-and-flash.md)). Both print the warning that the target may have changed, and the JSON error has
`target_state_uncertain` true.

After opi-hub loses the link to a probe, or has to replace its worker for another reason, it attaches to the target
again by itself. If that works, the session goes on, but its breakpoints and watchpoints are gone: set them again. If
that attach could not clear the watchpoints, they stay: clear each with `opi wp clear` before you set it again. If the
attach fails, the session is detached: attach again with `opi session attach`.

## Test with a private hub

A script or a CI job can run its own hub, apart from any hub on the machine. Point `OPI_HUB_DATA_DIR` at a new
folder, start a hub, use it, stop it and remove the folder:

```sh
unset OPI_HUB_URL OPI_HUB_KEY_FILE
export OPI_HUB_DATA_DIR=$(mktemp -d)
trap 'opi hub stop --yes; rm -rf "$OPI_HUB_DATA_DIR"' EXIT
opi hub start --json
opi session list --json
```

- With the variable set, opi-cli finds this hub and `opi hub stop` stops it. You pass no other option. A set
  `OPI_HUB_URL` or `--hub` names another hub, and then the stop would go to that one, so the recipe unsets it first.
- Never assume a port. The hub takes a free one itself, and another hub on the machine may hold the usual one. Read
  the address from `endpoint` in the `opi hub start --json` result, from `opi hub status`, or from `endpoint.json`
  in the folder.
- `opi hub stop` leaves the folder. It holds the hub's `access.key`, so remove the folder.
- The folder also holds `opi-cli.json`, so the new hub knows no remembered probe. With several probes, a script
  names one with `--probe` (see [Configuration](configuration.md#remembered-probe)).
- A probe that is in a session on another hub is not free. The new hub cannot open it, and an attach fails, for
  example with `busy_device`. Use a private hub only for a probe no other hub has in a session.

## See also

- [Configuration](configuration.md)
- [Exit codes](exit-codes.md) and [error names](errors.md)
- [README](../README.md)
