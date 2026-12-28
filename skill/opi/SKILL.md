---
name: opi
description: Use the opi command to work with a microcontroller board through a debug probe. Read this before you flash firmware, read RTT or semihosting output, halt or step the core, set breakpoints or watchpoints, read registers or memory, find out why firmware crashes, or connect GDB.
---

# opi

`opi` is the command line of OPI. A background service, opi-hub, owns the debug probes, and `opi` starts it when a command needs it. A session joins one probe to one chip and stays open between commands, so each command below is a separate call.

Two recipes go with this file. Read one when you need it:

- [recipes/crash.md](recipes/crash.md): the firmware crashes, hangs in a fault handler or resets.
- [recipes/log.md](recipes/log.md): the firmware does the wrong thing, and a log line would show why.

If your client has OPI's MCP tools, use those or these commands, not both on one probe. To change over, detach with its tool, then attach with `opi`. A detach lets a halted core run, so read what you need before it.

## Rules

- Ask the user before you flash, reset or halt a board that drives something, such as a motor or a heater. Ask too before you let a halted core run again: `opi debug run` and `opi session detach` both start it. Breakpoints, watchpoints and steps halt the core, and attach and detach halt a running core for a moment. A halt stops the firmware, not its outputs: they can stay on with nothing controlling them.
- If the board is failing right now, read its state before you flash or reset it. Both destroy the evidence.
- Add `--json` when you read the result. The answer is one document: `{"schema": "opi-cli/1", "ok": true, "result": {}}`, or `"ok": false` with an `error`. `opi rtt`, `opi flash`, `opi session watch` and `opi log show` print JSON Lines instead; the last line is that document.
- Check the exit code. 0 means the command did what it was asked.
- `opi rtt`, `opi semihosting` and `opi session watch` keep running. Give `opi rtt` a `--timeout`, and the other two a time limit from your shell.
- Ask the user before you erase flash or stop opi-hub while sessions are open. These commands ask first, and with no terminal they exit 2 and do nothing. `--yes` is the user's answer, so add it only after they gave it.
- Do not take control of a session from another client. If the user wants that, they run `opi control force --reason "<why>"` in their own terminal: opi-hub normally refuses it with `--yes`.
- Close the session with `opi session detach` when you are done, unless the user wants it left open.

## Check the setup

```console
opi --version
opi doctor --json
```

`opi doctor` starts opi-hub if none answers. In the result, `status` is `ready` when a probe can be used, `probes` lists them, and `next` is the command to run next. If it is not ready, the exit code is not 0 and the message says what to fix. Some fixes, such as a udev rule, need the user.

## Attach

```console
opi session attach --target <chip> --json
opi session list --json
opi session detach
```

`--target` takes the chip's name. Without it opi-hub tries to identify the chip, but it cannot do that for every chip. Find the name by a part of it:

```console
opi target search <text> --json
```

With several probes, add `--probe <selector>`; `opi probe list --json` shows the selectors. With one session open, the other commands find it by themselves. With several, add `--session <id>` or set `OPI_SESSION`; the attach gives the id as `status.session_id`.

## Flash

```console
opi flash program app.elf --json
opi flash program app.elf --halt --json
```

The first starts the new image. The second leaves the core halted at the reset vector, so you can set breakpoints before any code runs. The write is read back and compared; `outcome` is `verified`.

A program erases each flash sector the image touches, whole. Add `--restore-unwritten` when other data in those sectors must stay.

## Run control

```console
opi debug halt --json
opi debug run --json
opi debug step --json
opi debug reset --json
opi debug reset-halt --json
opi debug stop-reason --json
opi debug wait-halted --timeout-ms 5000 --json
```

`stop-reason` returns `run_state` (`running`, `halted`, `locked_up`, or `unknown` when opi-hub has not read the core yet) and `stop_reason` (such as `breakpoint`, `watchpoint` or `user_halt`). It does not halt the core.

To wait for a breakpoint, use `wait-halted`, not a loop with sleeps. It exits 0 when the core is halted, 7 when the time ran out, and 5 when the core locked up or the session was detached. It does not change the target.

`breakpoint` does not say whose breakpoint it was. A `bkpt` instruction in the firmware, often in an assert, gives it too, and so does a semihosting call in a session attached without `--semihosting`. Compare `pc` with the address you set.

A watchdog can keep counting while the core is halted and reset the chip. Read registers and memory soon after a halt.

## Breakpoints and watchpoints

```console
opi sym find app.elf main --json
opi bp set <address>
opi bp clear <address>
opi wp set <address> --len 4 --access write
opi wp clear <address>
```

`opi sym find` reads the address of a function or variable from the ELF file. `opi bp set` takes that address, in decimal or as 0x hex. A watchpoint stops the core when it touches a variable: `--access` is `read`, `write` or `access` for both. `--len` is the variable's size in bytes, 4 without it. It must be 1, 2, 4 or a larger power of two, and the address a multiple of it. With too large a size the core also stops for the variables next to it.

## Registers, memory and the call stack

```console
opi reg read pc --json
opi reg list --json
opi mem read 0x20000000 16 --width 32 --json
opi stack --elf app.elf --json
opi sym find app.elf <address> --json
```

Halt the core before you read registers or the call stack. `opi reg list` shows `sp` as R13, `lr` as R14 and `pc` as R15; `opi reg read` takes either name. Use the ELF file of the image on the chip: opi-hub does not compare the two, and another build gives a wrong stack with no error. `opi sym find` with an address names the function that holds it.

`opi mem read` returns `hex`, the bytes in memory order, two digits each. Arm Cortex-M chips store words little-endian, so reverse the bytes of each word: `"hex": "78563412"` is the word 0x12345678. A C `float` is the same four bytes, read as IEEE 754: `"hex": "0000803f"` is 0x3f800000, which is 1.0. Decode `hex`, not `data`, which holds the same bytes as base64.

## Firmware output

RTT needs RTT code in the firmware.

```console
opi rtt --elf app.elf --from oldest --until "boot ok" --timeout 10 --json
opi rtt --elf app.elf --from oldest --timeout 10 --json
opi rtt --list --json
```

With `--until`, exit 0 means the text was seen and 7 means the time ran out first. Use `--from oldest` after a flash or a reset: the default, `latest`, misses text printed before the command started. `--elf` finds the buffer without a search of all RAM.

`--from oldest` first prints text kept from earlier reads, which can be from the previous build. Each `opi flash program`, `opi debug reset` or `opi debug reset-halt` starts a new epoch, and so does `opi rtt` when nobody else is reading. `--until` does not search text from older epochs, so exit 0 right after a flash is about the new build, and the match is in the last text line. While another reader is connected, `--until` also finds text of this epoch that was there before your command. Without `--until`, look for lines with an `epoch`, such as `{"channel": 0, "epoch": 3}`: only what comes after the last one is from the newest epoch. With no such line, all of it is.

Exit 5 with `reason` `rtt_not_found` means that opi-hub found no RTT buffer. The firmware stopped before it set up RTT, has no RTT, or is not the build in your ELF file. Or it was slow: with `--elf`, opi-hub waits about 4 s for the buffer, so run the command again.

For semihosting, detach an open session first, attach with it on, flash, then read until the firmware exits:

```console
opi session attach --semihosting
opi flash program app.elf
opi semihosting
```

Exit 0 means the firmware exited with success, 12 that it reported an error. Some older C libraries report every exit as a success, so read the text too.

## When a command fails

Read `error` in the JSON answer. With wrong flags there is no JSON: the message is on stderr. `message` says what happened, `reason` names the cause and `action` the next step. For these, do more than the name says:

| `action` | Do this |
|---|---|
| `retry_later` | wait a few seconds, then send it again |
| `check_target` | read the target's state before you change anything |
| `acquire_control` | another client controls the session: ask the user |
| `replug_probe` | ask the user to check the probe, its cable and the board's power |
| `fix_setup` | the PC or the probe needs a change: tell the user |
| `confirm` | the user must say yes first |
| `stop` | do nothing more: show the user the message |

If `target_state_uncertain` is true, the command may have changed the target. Read its state before the next change; after a flash, program it again.

`action` is null when `opi` itself found the fault. Go by `name`, `message` and the exit code then:

| Exit | Meaning |
|---|---|
| 1 | a fault in `opi`, or an error it does not know |
| 2 | wrong flags, or a yes is needed |
| 3 | no opi-hub, or the connection to it was lost |
| 4 | no probe, or the chip was not identified |
| 5 | the target or the session is in the wrong state |
| 6 | another client has control |
| 7 | the time ran out |
| 8 | the bytes read back differ |
| 9 | the outcome is not known |
| 10 | the command was cancelled |
| 11 | the same call can be sent again; `action` says when |

The full lists are in [errors.md](https://github.com/Rioverz/opi-cli/blob/main/docs/errors.md) and [exit-codes.md](https://github.com/Rioverz/opi-cli/blob/main/docs/exit-codes.md). Add `--help` to a command to see its options.

## GDB

```console
opi gdb
```

It prints the line that connects GDB, `target extended-remote <address>`, and exits. Use GDB when you need local variables, or to step by source line.
