# RTT and flash

How `opi rtt` reads a target's log text, how `opi flash` reports progress and what it does on Ctrl-C, and how
`opi mem write --verify` checks a write. Read this when you script these commands or when one ends in an exit code
you did not expect.

## Contents

- [opi rtt](#opi-rtt)
- [Several channels](#several-channels)
- [List the channels](#list-the-channels)
- [Stop at a text or after a time](#stop-at-a-text-or-after-a-time)
- [Sending input](#sending-input)
- [opi flash](#opi-flash)
- [Ctrl-C during a flash](#ctrl-c-during-a-flash)
- [opi mem write --verify](#opi-mem-write---verify)

## opi rtt

```console
opi rtt --elf app.elf
```

`opi rtt` prints a session's RTT text as the target writes it. Stdout gets the target's bytes only. Notes (bytes lost,
RTT reading started again, opi-hub waiting for the control block) and the end line go to stderr.

### Where it reads

| Option | Meaning |
|---|---|
| `--channel <n>` | The up channel to read. Default 0. Give it again to read [several channels](#several-channels). |
| `--from latest` | Start with what comes next. The default. |
| `--from oldest` | Start with what the hub kept. It can hold text from before a flash or reset. The note that RTT reading started again marks where opi-hub started to read again, for example after a reset or after the last reader left. |
| `--from <offset>` | Start at that byte. |
| `--elf <file>` | Read the image's `_SEGGER_RTT` symbol and send the exact control block address. |
| `--control-block <address>` | Give the address (decimal or 0x hex) and send the exact control block. |
| `--raw` | Write the channel's bytes to stdout as they are, for a binary stream such as defmt: pipe them to your decoder. Notes still go to stderr, and so does the end line except when stdout cannot be written. With `--from latest` the bytes can start in the middle of a frame, and lost bytes or a restart show only on stderr. Reads one channel. Not with `--json`, `--until` or `--list`. On Windows, write `--raw` to a pipe or a file: the console itself takes only UTF-8 text. |

With `--elf` or `--control-block` the hub reads one block instead of scanning all RAM. Give one on a chip with a large
RAM or over a slow probe, where the scan can run past its deadline. The two options cannot be given together.

`--elf` refuses, before any hub contact, a file it cannot read, one that is not ELF, one with no symbol table, and one
with no `_SEGGER_RTT` symbol in a section (exit 2). With several symbols it takes the first in a section, in
symbol-table order, as the hub's debug engine does.

### How it ends

| What happens | Exit |
|---|---|
| Ctrl-C (or Ctrl-Break on Windows) or SIGTERM, from its start on. With `--input`, control is released first. The end is `"ended": "interrupted"`, and the stderr line starts `rtt ended: interrupted`. Stopping it with the `timeout` command ends this way too: opi exits 0, `timeout` itself returns 124 | 0 |
| `--until <text>` was seen and its line printed (`"ended": "text_found"`) | 0 |
| `--timeout <seconds>` passed (`"ended": "timeout"`) | 0, or 7 with `--until` when its text was not seen |
| The reader closes stdout (`stdout_closed`; on Linux, at once for a pipe) | 0 |
| Stdout cannot be written (`unwritable_file`), for example because the disk behind a redirect is full. The error is on stderr | 2, or the run's own exit when it failed for another reason |
| The session closes, is detached by a probe loss, or is closed by a normal stop of opi-hub (`"ended": "session_closed"`) | 0, or 9 with `--until` when its text was not seen |
| The hub stops before it closes the session (`"ended": "hub_stopped"` with a `cause` member, and `opi: note: opi-hub stopped: <cause>` on stderr) | 0, or 3 with `--until` when its text was not seen |
| The connection is lost (it closed, or the hub answered nothing for 60 s), or read calls wait 60 s in all with no answer (`connection_closed`) | 3 |

A read the hub does not answer in time is sent again from the same byte, with a note on stderr. The 60 s of waiting
is counted at the read that times out, so it can end up to one read bound later. A paused stdout does not count.

While stdout is not read, the run keeps its hub connection and the bytes wait at the hub. Past what the hub keeps they
count as `lost`.

### JSON output

With `--json`, each complete line is a JSON Line `{"channel", "offset", "text"}`. Offsets assume UTF-8 text. Lost
bytes and a new epoch are lines of their own. The final document is `{"ended", "next", "lost"}`, plus `cause` at a hub
stop. `next` is null when the run ends before any read answered, and the end line then has no `next`.

With `--until` the final document also has `"until": {"text", "found"}`, and with `--until` or `--timeout` it has
`"timed_out"`. When the run fails because the text was not seen, the document is the error's `data`.

## Several channels

```console
opi rtt --channel 0 --channel 1
```

One run can read several up channels. Each line then starts with its channel's number and name:

```text
[0 Terminal] boot ok
[1 Sensor] 21.5
```

A line is printed when it ends, so a prompt with no line end shows only when the run ends, bytes are lost or RTT
reading starts again. The JSON Lines keep their shape, as they already name the channel. In the final document
`next` is null, `lost` is the sum, and `"channels"` lists `{"channel", "next", "lost"}` for each channel. `--from` with a
byte offset uses that offset on every channel. `--until` stops at its text on any of the channels.

If the target does not have one of the channels, the run ends with the hub's refusal (`rtt_channel_missing`, exit 5)
before it prints any text.

## List the channels

```console
opi rtt --list
```

```text
Up channels:
  0: Terminal (buffer size 1024, mode skip)
Down channels:
  0: Terminal (buffer size 16)
```

`--list` prints the target's RTT channels and exits. The mode says what the firmware does when an up channel's buffer is
full: `skip` drops the whole write, `trim` writes what fits and `block` waits for the host to read. A hub that does not
report the down channels gives `not reported by this opi-hub`, or `"down_channels": null` with `--json`.

The hub finds the control block by subscribing to channel 0, or to the first `--channel`. If the target does not have
that channel, the list is refused with `rtt_channel_missing` (exit 5): give a `--channel` it has. `--list` does not work
with `--input`, `--from`, `--until` or `--timeout`. With no other reader, `--list` starts and ends a reading of its own:
text read meanwhile counts as older text for a later `--until`.

## Stop at a text or after a time

A CI job can wait for a text the firmware prints and use the exit code:

```console
opi session attach --target STM32F072RB
opi flash program app.elf
opi rtt --elf app.elf --from oldest --until "TESTS PASSED" --timeout 30
opi session detach
```

`--until <text>` stops the run after the line that holds the text (exit 0). The text is plain, 1 to 256 bytes, and is
found across reads, but not across lost bytes or a new attach of the target's RTT. If the firmware does not end that
line, the run stops at the first read that brings no more text.

A run that ends before the text was seen never exits 0, unless you stop it with Ctrl-C or the reader closes stdout. It
exits 7 when the time is up, 9 when the session closed (a lost probe closes it, and so does a normal stop of opi-hub),
and 3 when opi-hub stopped before it could close the session, or the connection was lost.

`--timeout <seconds>` stops the run after that time, whole or decimal, counted from when opi is connected to the hub.
With `--until` and the text not seen, the run exits 7 (`timeout`). Without `--until` it exits 0.

Only text the run reads is searched, so `--from` matters:

- `--from latest`, the default, does not see a line the firmware printed before the run started.
- `--from oldest` also searches what the hub kept since the target's RTT was last attached. The hub attaches
  again after a reset, and for a new reader after the last one left. Older text is printed but not searched, because it
  can be from an earlier run.

Neither option works with `--input`.

## Sending input

`--input` also sends stdin, as bytes, to the down channel (`--down-channel`, default `--channel`). With several
`--channel` it needs `--down-channel` (exit 2 without it). It takes control of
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
extension, and a raw image needs `--base-address`. `opi flash erase` erases the main flash.

`opi flash verify` takes the same file arguments, compares the target's flash with the image and writes nothing. A match
exits 0 with the outcome `verified`; a difference exits 8 (`verify_failed`). Bytes outside the image are not compared,
except on chips that flash with their own sequence (such as GD32H7): there other data in the same flash page also
gives `verify_failed`. For an image written with
`--skip-section`, give the verify the same option. On some chips the compare resets the core, leaves it halted or
overwrites target RAM. A warning then says so: run `opi debug reset` before you run the firmware. A verify that only
reads flash leaves the core as it was.

A program erases every flash sector the image touches, whole, so bytes in those sectors that the image does not
write are lost. `--restore-unwritten` reads them first and writes them back. Halt the core first if the firmware writes
flash. The bytes are held only in the hub's memory, so a program that fails after its erase starts loses them. A
sector whose old bytes cannot be read fails the program. On a target whose flash erases only the whole chip, the hub
refuses the option before anything is erased.

More options of a program:

- `--preverify` compares each sector with the image first and skips those that match. `bytes_written` still counts the
  whole image.
- `--chip-erase` erases the whole chip first, flash outside the image too. It lists the flash regions and asks. On a
  chip with no chip erase only the image's sectors are erased, and a warning says so.
- `--skip-section NAME` leaves an ELF section out, unless it shares a load segment with a section that is written.
  Repeat it for more; a warning says what became of each name.
- `--disable-double-buffering` can help when programming fails with timeouts.
- `--halt` leaves the core halted at the reset vector. Without it the image runs.

`opi flash erase --start 0x081E0000 --end 0x08200000` erases only the sectors that range touches, whole.
The bytes of those sectors outside the range are erased too. `opi flash erase --all` erases every flash
region, data flash and second banks too, and lists them before it asks. It names one-time programmable memory apart,
which an erase does not clear, and other memory that it can also clear. When the chip's own erase sequence does the
erase, it says instead that flash not listed may be cleared too. `--all` and `--chip-erase` can also erase chip
settings, such as boot or read protection. A chip erase reports no progress until it ends, and may take minutes.

`opi flash` prints its flash line and each event as it arrives, then the hub's result. Events go to stderr, or to
stdout as JSON Lines with `--json`. On stderr each progress event reads
`flash.progress <session>: <stage> <done> / <total>`, such as `program 28 KiB / 56 KiB`. Each stage (compare,
erase, program, verify) counts whole flash sectors, so its total can exceed the image. The result's `bytes_written`
(`bytes written` in text) counts the image's bytes.

- If the hub or opi-cli drops progress events, the flash prints one note, `progress events were lost`, on stderr (also
  with `--json`) and goes on to its result.
- While stdout is not read, the flash runs on to its result. Its lines appear once reading resumes, and it keeps
  control of the session until those lines are written.
- Each hub warning, such as one about image bytes written outside boot flash, prints on stderr as
  `opi: warning: <line>`, also with `--json`. The result or the error data holds them as `warnings`.
- A program, verify or erase that the hub refuses because the session's target failed a user target file's check prints
  the check and asks once (Flash anyway? or Verify anyway?). `--yes` accepts it.
- When the attach found that the chip's core is not the kind the named target has, `opi flash program`,
  `opi flash verify` and `opi flash erase` print `identity warning: core_mismatch` on stderr (also with `--json`)
  before they start, and then run as asked. Check `--target` against the board.

## Ctrl-C during a flash

Ctrl-C (or Ctrl-Break on Windows) or SIGTERM acts in two stages.

### Before the request is sent

While connecting, picking the session, at a question, sending the image or taking control, it ends the run with nothing
flashed. The exit is 10, and the error is `interrupted` with the message `flash interrupted: nothing was flashed`.

### After the request is sent

opi-cli closes the flash connection, which cancels a flash that has not begun writing. It sends no release; the close
releases control. It then reports how the flash ended, as read on a second connection that it subscribed before the
request.

| How the flash ended | Result |
|---|---|
| Cancelled before writing began | exit 10 (`operation_cancelled`), `target_state_uncertain` false |
| `verified`, `programmed` or `erased` | exit 0 with the result, and a stderr note that the flash or verify completed after Ctrl-C. A hub warning is then not received. |
| `verify_failed` | exit 8. An `opi flash verify` also prints the stderr note above. |
| An outcome word this build does not know | `flash_outcome_unknown` |
| A failed end with a hub error code this build knows | exits as the same failure would without Ctrl-C (its code, name and exit); the message starts "the flash failed after the interrupt", or "the verify failed ..." |
| A cancel whose data leaves the target uncertain, a failed end with no code or one this build does not know, or an end with no outcome | exit 9 (`outcome_unknown`), with the hub's error data in `data` when it sent some |

When opi-cli cannot know the end, it exits 9 (`outcome_unknown`) and flags the target uncertain. That covers no second
connection, its events lost, the hub stopping, or no end within the client's flash bound (restarted on progress). After
a verify the flash is unchanged, but the core may be reset or halted.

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
