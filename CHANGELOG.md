# Changelog

All notable changes to opi-cli are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) 1.1.0, and the project uses [semantic versioning](https://semver.org/).

Entries are written as fragments in `changelog/` and merged here at each release.

## [Unreleased]

## [0.11.0] - 2027-01-02

### Added

- opi-cli now has a release build for Windows 11 on x86_64.
- A skill for coding agents in `skill/opi`: the commands an agent needs, how to read their results, and two recipes, one for a crash and one for adding a log line.
- A probe whose last session is still stopping (`probe_releasing`, exit 11) now says to try again in a few seconds.
- `opi debug wait-halted --timeout-ms <MS>` waits until the core halts, without changing the target, and prints the run state and stop reason as `opi debug stop-reason` does.
- `opi flash program`, `opi flash verify` and `opi flash erase` print `identity warning: core_mismatch` before they start when the attach found that the chip's core is not the named target's. The command still runs.
- `opi flash program` takes `--preverify`, `--chip-erase`, `--skip-section`, `--disable-double-buffering` and `--halt`.
- `opi flash erase` can erase an address range (`--start`, `--end`) or every flash region (`--all`).
- `opi flash verify` compares the target's flash with an image and does not write the flash. On some chips it resets the core, leaves it halted or overwrites target RAM; a warning then says so. It exits 0 when they match and 8 when they do not.
- `opi gdb --session <id>` prints the GDB line of that session's probe.
- `opi rtt --raw` writes the channel's bytes to stdout as they are, so a binary stream such as defmt can be piped to a decoder.
- `opi rtt --channel` can be given several times to read several RTT channels in one run; each line then starts with its channel. `opi rtt --list` prints the target's RTT channels and exits.
- `opi rtt --until <text>` stops after the line that holds the text, and `--timeout <seconds>` stops after that time. If the time is up, the session closes or opi-hub stops before the text was seen, the exit code is not 0, so a CI job can wait for a test result over RTT.
- `OPI_SESSION` names the session for commands given no `--session`, and `opi session attach` prints the value to set. `opi session watch` does not read it.
- `opi update` finds a newer OPI release and installs it after a yes. `--check` only tells, `--yes` does not ask. opi never looks for updates by itself.
- `opi wp set --len <n>` sets how many bytes a watchpoint covers: 1, 2, 4 or a larger power of two the chip allows. Without it, 4 as before.
- After a stop on a watchpoint, `opi debug halt`, `step`, `stop-reason` and `wait-halted` print the address of the watchpoint that matched, when the chip says which one. With `--json` it is `watchpoint_address`.

### Changed

- `opi session attach` prints the wire protocol in use, and `opi doctor` prints an attach command for every free probe.
- When `opi target resolve` cannot identify the chip, it points at `opi target search <part>`.
- `opi session attach` and `opi gdb` no longer suggest `opi target search` when the chip's identity is not what failed: a missing setup, a bad request, a probe to try again later, or a cancel.
- One Ctrl-C while `opi flash` connects, picks a session, waits at a question, sends the image or takes control now exits 10 with the error `interrupted`, not 0. Nothing is flashed, as before.
- opi-cli now needs an opi-hub whose API version is 0.4. A 0.4 hub refuses an opi-cli built for API 0.3, and this opi-cli does not work with a 0.3 hub.
- `opi hub identity rotate` that cannot read or write the hub's key files now fails with `hub_access`, exit 3. It was `internal`, exit 1, so a script that checks exit 1 for this failure now sees exit 3.
- `opi probe list` now shows the session that holds each probe (`SESSION`: a session id, `attaching` or `-`) in place of `STATE`, and a line for a probe this user has no access to. In JSON a probe has `session_id`, `attaching` and `access` in place of `connection_state`, `target_voltage_mv` and `board_revision`. `opi doctor` now says when the session that holds a probe is closing. Its `--json` probes have `session_id` and `access` in place of `session` and `state`. Neither command shows any more that another program holds a probe: such a probe looks free, and an attach to it fails with `busy_device`. So `opi doctor` now exits 0 when such a probe is there and no other probe is free or in use in this hub; it exited 4 when 0.10.0 saw the probe held, which it could only for a CMSIS-DAP v2 probe on Linux or Windows. The probe in a session's JSON, such as from `opi session status`, no longer has `connection_state`.
- Building from source now needs Rust 1.96.0.

### Fixed

- A connect to opi-hub is tried again, up to twice, when the system picks a local port that is still in use.
- `opi doctor` now sends you to the hub's output log only for `hub_exited` and `hub_still_starting`, and asks you to check a hub URL only for `hub_unreachable`. For any other failed connect it points to the error below it.
- An error message from opi-hub that spans lines no longer shows ".;" where a sentence ends: the next line follows after a space.
- `opi flash program --json` gives the lowest address of the image in `affected_address`, not the `--base-address` of the command. An ELF or HEX image does not use `--base-address`; a finished flash now warns when it is given.
- `opi flash program` now names an image file it cannot read `unreadable_file` (still exit 2), as `opi rtt --elf` does; it was `usage`.
- When opi-cli cannot read one member of the hub's error data, it now still shows the reason, action and other details it can read, and picks the exit code from them. Before, it showed none of them and always exited 9.
- When a running opi-hub uses another Hub API than this opi, commands now say so, name both versions and give the next step. For a hub found through its discovery file, they used to say that no opi-hub answers, or that it did not start. `opi hub stop --force` now says that such an opi-hub speaks another Hub API when it asks to end it. When the recorded pid is another program and that hub does not answer, it says which file to delete if the hub no longer runs.
- When `opi probe vtref` has no value, it now says that a session holds the probe, or only that the voltage was not measured. It used to say that the probe does not report it, in every case. `opi probe list` no longer shows the VTREF column, which never had a value.
- `opi rtt --from oldest` no longer says that the target's RTT was attached again before it prints text that opi-hub had kept. The note now says `RTT reading started again` and comes only where opi-hub started to read again.
- When stdout cannot be written, for example because the disk behind a redirect is full, `opi rtt` and `opi semihosting` now end with an error and exit 2. They used to end as if the reader had left, `opi rtt` with exit 0, and `opi semihosting` with exit 9 when the firmware had not exited yet. A run that failed for another reason keeps its own exit code and prints the error too.
- `opi session capabilities` says `not reported` when opi-hub could not read the hardware breakpoint count of the chip.
- When a running hub does not answer, `opi` commands that do not start a hub now show why and say to run the command again before `opi hub stop --force`.

## [0.10.0] - 2026-12-24

### Added

- `--transport` takes `cjtag` and `cjtag_short` for a target that needs compact JTAG. Not yet tested on a cJTAG target.
- `opi mem read --json` now also gives the bytes as `hex`: lowercase hex digits, two per byte, in memory order, the same form `opi mem write` takes, so a script can pass a read straight back to a write. `data` stays base64 and unchanged, so a script that reads it keeps working.
- `opi flash program --restore-unwritten` keeps the bytes of each erased flash sector that the image does not write. A program erases every sector it touches, whole. Halt the core first if the firmware writes flash. A target that erases only the whole chip refuses the option before any erase.
- `opi semihosting` prints the firmware's semihosting console text, and `opi session attach --semihosting` turns the console on; only a firmware success exit gives exit 0, a firmware error exit gives exit 12 `firmware_failed`, and an end before the firmware exits gives 10, 9 or 3.
- `opi stack` prints the call stack of a halted core; `--elf` first loads the debug info of the ELF you flashed.

### Changed

- `opi doctor` replaces `opi hub doctor`, which still works but is no longer listed. It now prints the setup status, the hub's version, each probe and its state, the fix and a retry line, the hub log and the next command; `--json` gives the same as a document. It now exits 4 when no probe can be used (`no_probe`, `permission`, `busy_device` or `driver`, with action `fix_setup`); it used to exit 0 whatever it found. A probe held by a session in this hub counts as usable.
- The help and docs now say more: `opi debug halt` leaves peripheral timers running unless the chip's debug freeze bits are set, `opi debug reset` does not wait for the firmware to start up, `opi mem read --json` gives data as base64, `opi mem write --verify` checks once, and flash progress counts whole sectors.
- opi-cli now needs an opi-hub whose API version is 0.3. A 0.3 hub refuses an opi-cli built for API 0.2, and this opi-cli does not work with a 0.2 hub.
- When a started opi-hub exits before it answers, the error now shows the last lines it wrote (up to three, each cut to 200 characters), so the cause, such as a catalog that did not load, is visible without opening the log.
- `opi rtt` now prints each line as soon as opi-hub has read it from the target. Lines used to come up to 1 s late, in batches.
- `opi session capabilities` now prints one `transport in use:` line (SWD, JTAG, SWD and JTAG, or neither SWD nor JTAG) in place of the `swd:` and `jtag:` lines, which read as what the probe supports. A script that greps the text for `swd: yes` must change. `--json` is unchanged.
- When opi-hub cannot identify the chip, `opi session attach`, `opi gdb` and `opi doctor` now point at `opi target search <part>` to find the name for `--target`.

### Fixed

- `opi flash program` now sends the image to opi-hub in pieces, and opi-cli sets no size limit on it. An image over about 12 MiB, what one request can carry, used to fail.
- `opi hub status`, `opi hub stop` and the other commands now find a hub started from a shell without `XDG_RUNTIME_DIR`, such as a cron job or a system service, instead of reporting that no hub is running.
- A hub message that ends in a full stop no longer shows up as "failed.; if ..." in opi-cli's errors, and the erase prompt no longer shows ".; no terminal to ask on".
