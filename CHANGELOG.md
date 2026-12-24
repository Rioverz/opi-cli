# Changelog

All notable changes to opi-cli are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) 1.1.0, and the project uses [semantic versioning](https://semver.org/).

Entries are written as fragments in `changelog/` and merged here at each release.

## [Unreleased]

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
