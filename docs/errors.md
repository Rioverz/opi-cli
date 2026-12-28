# JSON output and error names

What `--json` prints, how an opi-hub error becomes an exit code, and every failure name opi-cli can report itself. Read
this when you parse opi-cli output in a script. The exit codes themselves are in [exit-codes.md](exit-codes.md).

## Contents

- [The JSON document](#the-json-document)
- [Error fields](#error-fields)
- [Error names](#error-names)

## The JSON document

`--json` prints one document on stdout. Every diagnostic and question goes to stderr. A usage error prints nothing on
stdout and exits 2.

```json
{"schema": "opi-cli/1", "ok": true, "result": {}}
```

```json
{"schema": "opi-cli/1", "ok": false,
 "error": {"code": null, "name": "", "message": "", "data": null, "reason": null, "action": null,
           "target_state_uncertain": null, "origin": null, "detail": null}}
```

`result` is built from the hub's reply as this opi-cli build reads it. A member that a newer hub minor adds is not shown
until you use an opi-cli built for that hub (the archive's matching one). Some commands wrap, rename or add to the hub
result, and some print a CLI-only shape; `tests/golden/results.json` pins each command's shape. `opi doctor` is the
exception: its result keeps every member of the hub's doctor reply, next to its own members.

`opi session watch`, `opi rtt`, `opi flash` and `opi log show` print JSON Lines instead, ending in a final document.
The formats of the first three are in [Hub and sessions](hub-and-sessions.md) and [RTT and flash](rtt-and-flash.md).

## Error fields

- `data` is the hub's error data as sent.
- `reason` (the hub's `data.code`), `action`, `target_state_uncertain`, `origin` and `detail` are copied from it. They
  are `null` when absent or unreadable there, and for a failure the client finds itself. One exception: when
  `opi doctor` finds no usable probe it exits 4 with `action` `fix_setup`, the name `no_probe` or the hub's finding
  kind (`permission`, `busy_device`, `driver`), and its whole result document as `data`.
- For a failure the client finds itself, `target_state_uncertain` is `true` when the failure exits 9, or exits 7
  because the client's deadline passed during a changing command. Its data says the target's state is uncertain.
- An `action` word this opi-cli does not know reads `stop`, as the hub's error rules say. The word itself stays in
  `data`.

In text, a hub error's line is followed by its reason and action, and by a warning when the target may have changed.

Some hub errors get a next step added to their message, in text and in `--json`:

- `target_lost`, `probe_disconnected`: `opi session status` shows what became of the session.
- `probe_releasing`: the last session's worker is still stopping; try again in a few seconds. It exits 11.

## Error names

A hub error carries the contract's code and its name in snake case (`transport_loss`). A code this build does not
know is named `unknown`.

A hub error exits:

- 9 when the target's state is uncertain, or when it lacks `action` or the uncertainty flag
- 11 (`retry_safe`) when its action is `retry` or `retry_later` and the target's state is certain
- otherwise by its code

A failure the client finds itself has `"code": null` and one of these names:
  - `hub_not_running`: no override names a hub and no hub is running (exit 3).
  - `hub_unreachable`: the hub named or recorded does not answer, or the connect failed (exit 3).
  - `hub_program_not_found`: no hub is running and no `opi-hub` can be found to start (exit 3).
  - `hub_start_failed`, `hub_exited`, `hub_still_starting`: the started hub did not start, exited before it
    answered, or did not answer within the start timeout (exit 3).
  - `hub_still_running`: a stopped hub's record is still there after the hub's own stop bound plus 1 s, or an
    ended hub still runs 1 s after the kill, and the message names the wait; or the kill could not be sent, and the
    message names the pid (exit 3).
  - `no_user_directory`: the hub's directory rule has no directory (exit 3).
  - `not_the_hub`: `--force` found a process that is not the recorded hub (exit 3).
  - `hub_access`: the hub key could not be read or is not safe to use, the hub refused it, or the program at the
    hub address could not prove it holds that key; nothing was sent (exit 3). `not_the_hub` covers the process
    `--force` would end. `opi hub identity rotate` gives it too when it cannot read or write the hub's key files.
  - `hub_running`: `opi hub identity rotate` while a hub holds the state folder; stop it first (exit 5).
  - `confirmation_needed`, `not_confirmed`: a yes was needed and not given (exit 2).
  - `output_exists`, `unwritable_file`: the report file exists, or cannot be written (exit 2).
    For `opi rtt` and `opi semihosting`, `unwritable_file` is also a stdout that cannot be written, such as a full
    disk behind a redirect.
  - `usage`: flags that do not go together, a setting the command needs and was not given (`--base-address` for a
    raw image, `--format` when the extension names no format, `--hub` or `OPI_HUB_URL` with `OPI_HUB_KEY_FILE`, and
    `OPI_HUB_KEY_FILE` for `opi hub trust`), or a blank `--hub` (exit 2).
  - `probe_needed`, `unknown_probe`: several probes, no `--probe` and none remembered or picked from the list, or a
    `--probe` no listed probe matches, such as `--probe remembered` with no remembered probe listed (exit 2).
  - `ambiguous_probe`: a `--probe` serial that several listed probes share, or a kind or serial prefix that
    several listed probes match; they are listed by selector (exit 2).
  - `no_probe`: the hub lists no probe (exit 4).
  - `no_target`: `opi flash` on a session whose target the hub has not identified (exit 5).
  - `session_controlled`: `opi gdb` on a session another client controls; `data` holds the session's status
    (exit 6).
  - `no_gdb_door`: `opi gdb` on a session the hub opened no GDB port for; the hub's log says why (exit 5).
  - `session_needed`: no `--session` and no `OPI_SESSION`, and none usable or several (exit 2).
  - `unknown_session`: `opi session watch` or `opi gdb` on a session that is not open (exit 2). Any other command gets
    the hub's own refusal (exit 5).
  - `target_state_uncertain`: the detach closed the session, but the target's state is uncertain (exit 9).
  - `outcome_unknown`: the connection failed during a call that changes a session (exit 9); for a flash, also a
    reply that never came, or a signal after its request when the flash's end is not known, or a failed end with
    no hub error code or one this build does not know, or an unreadable end. `target_state_uncertain` is true,
    except after a signal, where it is as the hub's error data says: a failed end whose data says false keeps it
    false.
  - `flash_outcome_unknown`: the hub answered a flash with an outcome word this build does not know; the flash is
    not taken as good, and `data` is the hub's flash result with `"target_state_uncertain": true` added by the
    client (exit 9).
  - `bad_result`: the hub's result does not read (exit 3).
  - `transport`: the connection failed during a call (exit 3).
  - `connection_closed`: the connection to the hub was lost during a call (it closed, or the hub answered nothing
    for 60 s), a watch could not subscribe again, or `opi rtt` or `opi semihosting` read calls waited 60 s with no
    answer (exit 3). `opi debug wait-halted` exits 3 with it when the hub stops or the connection closes during
    the wait; the message names the cause.
  - `hub_stopped`: the hub stopped during a call; the message names the cause (exit 3).
  - `timeout`: the hub did not answer a call in time (exit 7); a flash exits 9 `outcome_unknown` instead, but a
    piece of a flash's upload that times out exits 7, before anything is flashed. For a
    command that changes the target or a session, the call may have run: `target_state_uncertain` is true.
    `opi debug wait-halted` exits 7 with it when the core did not halt within `--timeout-ms`; the target was not
    changed.
  - `not_halted`: `opi debug wait-halted` saw the core stop another way: locked up, detached, or a run state this
    build does not know (exit 5); `data` holds `run_state` and `stop_reason`.
  - `timeout` (exit 7), `session_closed` (exit 9, also after a normal stop of opi-hub), `hub_stopped` (exit 3, when
    opi-hub stopped before it could close the session): `opi rtt --until` ended before the text was seen; `data` is
    the `opi rtt` document.
  - `firmware_failed`: the firmware ended its run with an error through semihosting `SYS_EXIT` (exit 12); `data` is
    the `opi semihosting` document, with `exit` as the hub sent it.
  - `interrupted`, `session_closed`, `stdout_closed`: `opi semihosting` ended before the firmware exited, by Ctrl-C or
    SIGTERM (exit 10), because the session closed (another client's detach, a lost probe, or a normal stop of
    opi-hub) or because stdout closed (exit 9 for both); `data` is the `opi semihosting` document. If opi-hub stopped
    before it could close the session, the name is `hub_stopped` (exit 3).
  - `interrupted`: Ctrl-C or SIGTERM ended `opi flash` before a flash started; nothing was flashed (exit 10).
  - `verify_failed`: a flash verify, or an `opi mem write --verify` read-back, found bytes that differ (exit 8).
  - `unreadable_file`, `not_elf`, `no_symbol_table`: a file `opi log show`, `opi sym find`, `opi rtt --elf`,
    `opi flash program` or `opi flash verify` cannot read, an ELF file that is not one, or an ELF with no symbol table
    (exit 2).
  - `no_symbol`: the ELF has no symbol of the name asked for, no symbol holds the address asked for, or
    `opi rtt --elf` finds no `_SEGGER_RTT` in a section (exit 2).
  - `release_unreachable`: `opi update` could not read the newest release or one of its files: no network, no `curl`
    or `wget`, or an answer that names no release (exit 3).
  - `release_mismatch`: the release's install script has no line in `sha256.sum`, or does not match its SHA-256, so it
    was not run (exit 3).
  - `update_refused`: this `opi` is not in the folder the install script installs to; nothing was changed (exit 5).
  - `update_failed`: the install script could not be started, or it ended with an error, for example because a running
    opi-hub did not stop; its output says why (exit 5).
  - `internal`: a fault in opi-cli itself (exit 1).
  - `protocol_mismatch`: a running hub uses a Hub API that this build does not (exit 3), so no command was sent. The
    message names both API versions and the next step: for a hub found by its discovery record, check
    that opi and the opi-hub it starts (the one next to opi, else the first on PATH) are from the same release,
    update the older one if not, and try again; if this error stays, end the running hub with `opi hub stop --force`.
    For a hub named by URL, connect to an opi-hub of this release. The versions match by the caret rule
    (from 1.0 the majors match, below 1.0 the major and the minor).

## See also

- [Exit codes](exit-codes.md)
- [Hub and sessions](hub-and-sessions.md)
- [README](../README.md)
