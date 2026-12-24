# RTT and flash

How `opi rtt` reads a target's log text, how `opi flash` reports progress and what it does on Ctrl-C, and how
`opi mem write --verify` checks a write. Read this when you script these commands or when one ends in an exit code
you did not expect.

## Contents

- [opi rtt](#opi-rtt)
- [Sending input](#sending-input)
- [opi flash](#opi-flash)
- [Ctrl-C during a flash](#ctrl-c-during-a-flash)
- [opi mem write --verify](#opi-mem-write---verify)

## opi rtt

```console
opi rtt --elf app.elf
```

`opi rtt` prints a session's RTT text as the target writes it. Stdout gets the target's bytes only. Notes (bytes lost,
the target's RTT attached again, opi-hub waiting for the control block) and the end line go to stderr.

### Where it reads

| Option | Meaning |
|---|---|
| `--channel <n>` | The up channel to read. Default 0. |
| `--from latest` | Start with what comes next. The default. |
| `--from oldest` | Start with what the hub kept. It can hold text from before a flash or reset. The note that the target's RTT attached again marks where the new run starts. |
| `--from <offset>` | Start at that byte. |
| `--elf <file>` | Read the image's `_SEGGER_RTT` symbol and send the exact control block address. |
| `--control-block <address>` | Give the address (decimal or 0x hex) and send the exact control block. |

With `--elf` or `--control-block` the hub reads one block instead of scanning all RAM. Give one on a chip with a large
RAM or over a slow probe, where the scan can run past its deadline. The two options cannot be given together.

`--elf` refuses, before any hub contact, a file it cannot read, one that is not ELF, one with no symbol table, and one
with no `_SEGGER_RTT` symbol in a section (exit 2). With several symbols it takes the first in a section, in
symbol-table order, as the hub's debug engine does.

### How it ends

| What happens | Exit |
|---|---|
| Ctrl-C (Ctrl-Break on Windows) or SIGTERM, from its start on. With `--input`, control is released first. The end is `"ended": "interrupted"`, and the stderr line starts `rtt ended: interrupted`. Stopping it with the `timeout` command ends this way too: opi exits 0, `timeout` itself returns 124 | 0 |
| The reader closes stdout (`stdout_closed`; on Linux, at once for a pipe) | 0 |
| The session closes, or is detached by a probe loss (`"ended": "session_closed"`) | 0 |
| The hub stops (`"ended": "hub_stopped"` with a `cause` member, and `opi: note: opi-hub stopped: <cause>` on stderr) | 0 |
| The connection is lost (it closed, or the hub answered nothing for 60 s), or read calls wait 60 s in all with no answer (`connection_closed`) | 3 |

A read the hub does not answer in time is sent again from the same byte, with a note on stderr. The 60 s of waiting
is counted at the read that times out, so it can end up to one read bound later. A paused stdout does not count.

While stdout is not read, the run keeps its hub connection and the bytes wait at the hub. Past what the hub keeps they
count as `lost`.

### JSON output

With `--json`, each complete line is a JSON Line `{"channel", "offset", "text"}`. Offsets assume UTF-8 text. Lost
bytes and a new epoch are lines of their own. The final document is `{"ended", "next", "lost"}`, plus `cause` at a hub
stop. `next` is null when the run ends before any read answered, and the end line then has no `next`.

## Sending input

`--input` also sends stdin, as bytes, to the down channel (`--down-channel`, default `--channel`). It takes control of
the session for the run (exit 6 if another client holds it) and releases it when stdin ends. Reading goes on.

A failed write stops the input, not the run. These cases stop it:

- a down channel that takes no byte for 10 s (`timeout`)
- a write the hub refuses (its error's name)
- a write whose connection is lost (`outcome_unknown`)

The run then prints `opi: note: input stopped: <message> (<name>); still reading`. Under `--json` it prints the JSON
Line `{"method": "opi-cli.input_stopped", "params": {"name", "message"}}`. Control is released unless the connection was
lost, and reading goes on.

A target whose up channel is in block mode stalls while nobody reads it, so keep a reader on such a channel while the
target runs.

## opi flash

```console
opi flash program app.elf
```

`opi flash program` takes an `.elf`, `.hex` or `.bin` file. `--format elf|hex|raw` overrides the format taken from the
extension, and a raw image needs `--base-address`. `opi flash erase` erases.

A program erases every flash sector the image touches, whole, so bytes in those sectors that the image does not
write are lost. `--restore-unwritten` reads them first and writes them back. Halt the core first if the firmware writes
flash. The bytes are held only in the hub's memory, so a program that fails after its erase starts loses them. A
sector whose old bytes cannot be read fails the program. On a target whose flash erases only the whole chip, the hub
refuses the option before anything is erased.

`opi flash` prints its flash line and each event as it arrives, then the hub's result. Events go to stderr, or to
stdout as JSON Lines with `--json`. On stderr each progress event reads
`flash.progress <session>: <stage> <done> / <total>`, such as `program 28 KiB / 56 KiB`. Each stage (erase,
program, verify) counts whole flash sectors, so its total can exceed the image. The result's `bytes_written`
(`bytes written` in text) counts the image's bytes.

- If the hub or opi-cli drops progress events, the flash prints one note, `progress events were lost`, on stderr (also
  with `--json`) and goes on to its result.
- While stdout is not read, the flash runs on to its result. Its lines appear once reading resumes, and it keeps
  control of the session until those lines are written.
- Each hub warning about image bytes written outside boot flash prints on stderr as `opi: warning: <line>`, also with
  `--json`. The result or the error data holds them as `warnings`.
- A program or erase that the hub refuses because the session's target failed a user target file's check prints the
  check and asks once (Flash anyway?). `--yes` accepts it.

## Ctrl-C during a flash

Ctrl-C (Ctrl-Break on Windows) or SIGTERM acts in two stages.

### Before the request is sent

While connecting, picking the session, at a question or taking control, it ends the run with nothing flashed. The exit
is 0, and the output is `{"ended": "interrupted"}` under `--json` or `flash interrupted: nothing was flashed` in text.

### After the request is sent

opi-cli closes the flash connection, which cancels a flash that has not begun writing. It sends no release; the close
releases control. It then reports how the flash ended, as read on a second connection that it subscribed before the
request.

| How the flash ended | Result |
|---|---|
| Cancelled before writing began | exit 10 (`operation_cancelled`), `target_state_uncertain` false |
| Verified, programmed or erased | exit 0 with the result, and a stderr note that the flash completed after Ctrl-C. A warning about bytes outside boot flash is then not received. |
| `verify_failed` | exit 8 |
| An outcome word this build does not know | `flash_outcome_unknown` |
| A failed end with a hub error code this build knows | exits as the same failure would without Ctrl-C (its code, name and exit); the message starts "the flash failed after the interrupt" |
| A cancel whose data leaves the target uncertain, a failed end with no code or one this build does not know, or an end with no outcome | exit 9 (`outcome_unknown`), with the hub's error data in `data` when it sent some |

When opi-cli cannot know the end, it exits 9 (`outcome_unknown`) and flags the target uncertain. That covers no second
connection, its events lost, the hub stopping, or no end within the client's flash bound (restarted on progress).

A second signal at any step exits 9 at once, with its error lines on stderr. A flash whose reply never comes within
the client's bound, or whose connection is lost or hub stops under it, exits 9 and is flagged too.

## opi mem write --verify

`opi mem write --verify` reads the span back with the same width while it still holds control. It exits 8 at the first
byte that differs, naming its address and both values. A read-back that fails after the write exits as `opi mem read`
would and notes the write's operation. The check covers that moment only. A later change by the core or DMA
is not seen.

## See also

- [Hub and sessions](hub-and-sessions.md)
- [JSON output and error names](errors.md) and [exit codes](exit-codes.md)
- [GDB with opi-cli](gdb.md)
- [README](../README.md)
