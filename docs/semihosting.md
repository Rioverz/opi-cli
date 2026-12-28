# Semihosting with opi-cli

`opi semihosting` prints what the firmware writes to its semihosting console (`printf` through ARM semihosting) as it
arrives, and ends when the firmware calls `SYS_EXIT`. A CI job can run a semihosting test firmware and read its
verdict from the exit code.

```
$ opi session attach --semihosting
$ opi flash program app.elf
$ opi semihosting && echo passed
test 1 ok
test 2 ok
firmware exited: success
passed
```

The flash resets the core and starts the run, so read next. A run sent before the exit is read erases it.

Semihosting builds are for debug sessions only: without a debugger, such a firmware stops at its first
semihosting call.

## Attach with the console on
`opi session attach --semihosting` opens a session whose firmware's console calls opi-hub answers while the core
runs. A probe's session keeps the option it was first attached with. `opi session attach --semihosting` on a probe
that already has a session is refused, as any attach there; detach that session first (this ends the session for
every client), attach again with `--semihosting`, then `opi debug reset` so the firmware opens its console again.

## What `opi semihosting` prints
- The firmware's stdout text goes to stdout and its stderr text to stderr. opi-hub replaces bytes that are not UTF-8
  with U+FFFD, and `bytes` counts the text after that.
- `--from oldest` (the default) starts with the text opi-hub kept from before the command started; `--from latest`
  starts with what comes next; `--from OFFSET` starts at a byte offset. `--session ID` picks the session. With
  `--from oldest`, text opi-hub dropped before the command started is not counted in `lost`.
- A note on stderr when opi-hub's buffer was full and bytes were lost, and when the firmware made calls OPI does
  not serve (the count so far).
- At the exit, the end line on stderr: `firmware exited: success`, or `firmware exited: error` followed by the
  reason, status and subcode the firmware gave (each only when given).
- A C library that never opens `:semihosting-features` (some older ones) cannot pass the status of `exit()`, so
  every exit ends with `firmware exited: success`; with such a library, report a failure in the text as well.
- `--json` streams all of the firmware's text to stderr, so stdout holds only one document, printed at the end:
  `session_id`, `exit` as opi-hub sent it, `lost`, `unsupported`, `bytes` (`stdout`, `stderr`) and `next`, the
  offset after the last text shown. An end without an exit has `ended` instead of `exit`, and `cause` when it is
  `hub_stopped`; it comes as the error's `data`.

## Exit codes
- 0: the firmware exited with success. Only this gives 0.
- 12 `firmware_failed`: the firmware exited with an error. In JSON, `error.data` is the document above.
- An end before the firmware exits is never 0; except when stdout cannot be written, the line before the error says
  `semihosting ended:` and why: 10 `interrupted` (Ctrl-C or SIGTERM), 9 `session_closed` (another client's detach, a
  lost probe, or a normal stop of opi-hub; the command cannot tell which), 9 `stdout_closed` (for example `| head`),
  3 `hub_stopped` (opi-hub stopped before it could close the session).
- Once the exit came, the command reads on with no wait until the text runs out. A Ctrl-C there keeps 0 or 12
  once the last text is out, and a second Ctrl-C or SIGTERM exits 10 at once. A pipe whose reader
  leaves, as with `| head`, then keeps 0 or 12.
- 2: the session was attached without `--semihosting` (the message says to attach with it), or a bad flag. Also
  `unwritable_file`: stdout cannot be written, for example because the disk behind a redirect is full. The firmware may
  have exited with success. A run that failed for another reason keeps its own exit and prints this error too.
- 3: the connection to opi-hub was lost.

A halt for any other reason (a breakpoint, `opi debug halt`, a HardFault loop or a lockup) does not end the
command; run the core again and the text goes on. In CI, give it a time limit, for example `timeout 60 opi
semihosting` (GNU `timeout` exits 124 when the time runs out).

## Runs in one session
The exit `opi semihosting` sees is the current run's: a reset, a run after the exit, or a flash through OPI clears
it, and so does a reset the debug probe reports (a reset button or a watchdog); the command then waits for the next
run's exit. A reset OPI does not see (the board's reset button, when the probe does not report it) leaves the old
exit, so reset and run through OPI between runs.
opi-hub keeps earlier runs' text, which the default `--from oldest` prints again. To see only the next run, take
`next` from the last run's `--json` document, start the next run (flash the image if it changed, since a flash starts
the run, or else `opi debug reset-halt`, then `opi debug run`), then run `opi semihosting --from NEXT`. It starts at
that byte, so it shows all of the next run's text, whenever the run started. `--from latest` starts at the newest byte
when opi-hub gets the first read, and the command prints nothing to say it is ready, so a run sent right after it
can lose its first lines. When `next` is null (no text was shown) or there is no document, run `opi debug
reset-halt`, start `opi semihosting --from latest`, wait a second, then `opi debug run`; the wait makes the race
unlikely, not impossible. The next run's text follows the last one's with no mark between them.

## What is not served
The debug engine's own runner has the same limits; each call that is not answered is counted in the note.
- librdimon's own start-up code (`--specs=rdimon.specs`) asks for the heap and the command line, which are not
  answered, so its stack or heap can be wrong. Use the board's own start-up code.
- `isatty()` on the console reports no terminal, and the console's file length is not answered; lines still appear
  as each `printf` returns. If the firmware opened its console before the attach, its `SYS_WRITE` text is not served
  until it opens the console again, usually after a reset.
- No command line, no `errno`, no `clock()`, `SYS_ELAPSED`, `SYS_TICKFREQ`, `SYS_ISERROR` or `SYS_SYSTEM`.
- No console input and no host files.
- Not served: Armv8-A, GDB File-I/O, the user calls 0x100 to 0x107 and the ESP calls.
- Debug engine limits: a step at a semihosting call and then a run can print that call's text twice; a step onto a
  call and then a run can lose that call (it is counted); after an exit, the board's reset button makes the core
  halt at the next call, and the next run serves it; a halt sent just as the core reaches a call can hide that call;
  a core that restarts on its own (the reset button, a watchdog or a firmware reset) and halts at the same call
  within one status poll can show the old exit status.
- Each console call waits for opi-hub's next status poll, up to about 100 ms, so a firmware that prints more than
  about 10 times a second runs slower.
