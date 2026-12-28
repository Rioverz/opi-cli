# opi commands

Generated from `src/commands.rs`; do not edit by hand.

- `opi doctor`
- `opi hub start`
- `opi hub status`
- `opi hub stop`
- `opi hub trust`
- `opi hub identity rotate`
- `opi probe list`
- `opi probe vtref`
- `opi session attach`
- `opi session list`
- `opi session status`
- `opi session detach`
- `opi session watch`
- `opi session capabilities`
- `opi target list`
- `opi target search`
- `opi target resolve`
- `opi debug halt`
- `opi debug run`
- `opi debug step`
- `opi debug reset`
- `opi debug reset-halt`
- `opi debug stop-reason`
- `opi debug wait-halted`
- `opi reg list`
- `opi reg read`
- `opi reg write`
- `opi mem read`
- `opi mem write`
- `opi stack`
- `opi bp set`
- `opi bp clear`
- `opi wp set`
- `opi wp clear`
- `opi flash program`
- `opi flash verify`
- `opi flash erase`
- `opi control force`
- `opi rtt`
- `opi semihosting`
- `opi gdb`
- `opi log show`
- `opi sym find`
- `opi diagnostics create`
- `opi update`
- `opi commands`
- `opi completions`

## Advanced options

Hidden from `opi --help`; every command takes them.

- `--hub <URL>`: opi-hub's URL, overrides OPI_HUB_URL, for example wss://127.0.0.1:8391; with OPI_HUB_KEY_FILE, the key file of that hub; never starts a hub; a blank value is refused

## Feed lines

`opi session watch` (text mode) and `opi log show` print one line per event:
`<op> <time> <who> <text>`.

- `<op>`: `#<operation id>`, or `--` for a refusal and a line with no command.
- `<time>`: opi-hub's clock, `HH:MM:SS.mmm` in UTC (`--:--:--.---` when the hub sent none).
- `<who>`: the client that sent the command (its name, else `conn-<id>`, or `gdb`),
  `hub` for answers, progress and state, `key` for a change of control.
- `-- <time> hub state <run_state>[ (<stop_reason>)][ (<detached_reason>)]`: the session's run state,
  why it stopped and why it detached, each when the hub sent one.
- `-- <time> hub stopping: <cause>; closes <n> session(s)`: the hub is stopping and closes those sessions;
  `<time>` is this computer's clock when the notice arrived (the notice carries none).
- `-- <time> watch subscribed again: <n> event(s) lost (<from>-<to>)`: after an overflow the watch
  subscribed again; `<n>` counts the hub's events since the last one received, for any session,
  and the new snapshot follows. `<time>` is this computer's clock.
- Without `--session`, `opi session watch` starts each line with the session id's last 8 hex digits.
- A GDB memory read the hub ran as consecutive blocks prints as one issued and one result line,
  `read <size> @<address> (<n> reads)`; `--json` prints every event.

```
#12 16:00:01.000 cli flash_program 56 KiB @0x08000000 (raw)
#12 16:00:01.020 hub program 28 KiB / 56 KiB
#12 16:00:07.360 hub ok 6.36 s, 57344 bytes written
-- 16:00:09.002 cli debug_halt refused no_controller: held by gdb (gdb) since 16:00:08
-- 16:00:10.500 key gdb -> cli (force: "bench reset")
```

## Session files

opi-hub saves each session's events as `<start>-<session>.jsonl` in `sessions/` under its `log_dir`
(`opi hub status` names it), rolled into numbered segments `.jsonl.1`, `.jsonl.2` and on.
`opi log show <file>` prints one file; run it on each segment, `.jsonl.1` first, then the
`.jsonl` file last. A line it cannot read prints as `?? <line>`.

A saved file also has lines `opi session watch` never prints:

- `-- log segment: first event <n>, values <on|off>, target <target|none>, probe <probe|none>`
  starts each segment; `values on` means the hub saved the bytes each read returned.
  A header whose `format` is newer than this opi-cli reads still prints, with a warning on stderr.
- `-- <time> hub log gap: <n> events lost (<from>-<to>)`: events the hub could not save.
- `-- <time> hub read <size> @<address> x<n>, same value (<from>-<to>, last <time>)`: `<n>` reads
  of the same memory that returned the same value, saved as one line.
- A memory read prints its issued and result lines, the result with the bytes when the file
  has them.
