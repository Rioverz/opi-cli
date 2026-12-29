# opi-cli

opi-cli is the command line for OPI, for debugging embedded chips through a USB debug probe. It flashes firmware, reads
and writes memory and registers, controls the core, and streams RTT log text from a running target.

[![version](https://img.shields.io/github/v/release/Rioverz/opi?label=version)](https://github.com/Rioverz/opi/releases)
[![licence](https://img.shields.io/badge/licence-Apache--2.0-blue)](LICENSE)

This page describes main. For an installed release, see that release's tag and [CHANGELOG.md](CHANGELOG.md).

opi-cli is a client of opi-hub, the OPI background service that owns the probes. The commands that reach a probe are
calls to the hub, and the hub starts on demand the first time a command needs it. You type opi-cli as `opi`.
For the whole system see the [OPI overview](https://github.com/Rioverz/opi).
The [glossary](https://github.com/Rioverz/opi-hub/blob/main/docs/glossary.md) defines the words these docs use.

## What it does

- Lists probes and attaches a debug session to a target. The session stays open after opi-cli exits
  ([sessions](https://github.com/Rioverz/opi-cli/blob/main/docs/hub-and-sessions.md)).
- Programs flash from ELF, Intel HEX or raw images, checks it against one without writing, and erases it ([flash](https://github.com/Rioverz/opi-cli/blob/main/docs/rtt-and-flash.md)).
- Streams RTT text from a session and sends stdin to the target.
- Halts, runs, steps and resets the core; reads and writes registers and memory; sets breakpoints and watchpoints.
- Prints the one line that connects GDB to a probe's session.
- Prints every result as one JSON document with `--json`, with stable exit codes for scripts
  ([JSON and errors](https://github.com/Rioverz/opi-cli/blob/main/docs/errors.md)).
- Writes a report file you can read before you attach it to a bug report.

## Install

OPI supports Linux on x86_64 (aarch64 is planned) and, from 0.11.0 on, Windows 11 on x86_64. On Linux, the release
installer puts `opi`, `opi-hub`, its probe worker and `opi-mcp` in `~/.opi/bin`:

```console
curl -fsSL https://rioverz.com/opi/install.sh | sh
```

The [OPI README](https://github.com/Rioverz/opi#install) and its
[install page](https://github.com/Rioverz/opi/blob/main/install/README.md) have the install lines, also for a fixed
version, and from 0.11.0 on those for Windows 11. The install page also says how the download is checked and how to
update and uninstall. To build from source instead, see
[Build from source](#build-from-source-and-test). opi-cli looks for `opi-hub` next to itself, then on `PATH`.

Check the install:

```console
opi --version
```

Update to the newest release:

```console
opi update
```

It shows the new version and a link to its release notes and asks before it installs. `--check` only tells, `--yes`
does not ask. The release's own install script does the work: it checks every download before it changes anything, and
first stops a running opi-hub, closing its open sessions, and then ends every running opi-mcp of this install. A flash
not yet writing is cancelled; one that is writing, or does not answer in time, stops the update, with nothing installed.
The update stops the hub that `opi` finds for this account, whichever folder it was started from. A hub it does not
find, for example one with another data folder, is not asked, and with `OPI_INSTALL_SKIP_HUB_STOP=1` none is. An opi-mcp
can then be ended while its flash runs; a flash that is writing still finishes.
An agent that used opi-mcp starts it again.
An `opi` outside the folder the install script uses is refused and left as it is.

opi looks for updates only when you run this command. It then sends plain requests to GitHub: one for the newest
`install.sh`, and before an install one for that release's `sha256.sum`, on Windows also one for its `install.ps1`. They
hold nothing about you or your version; GitHub sees your address. The requests use `curl` or `wget` with the proxy set
in the environment, not one set in `.curlrc` or `.wgetrc`. On Linux the install script's downloads use
your curl or wget settings.

On Linux, a probe needs a udev rule before a normal user can open it. opi-hub ships `60-opi.rules` (in
`packaging/linux`). It covers ST-LINK probes and the Raspberry Pi Debug Probe only; other probes need a rule of your
own. When a probe cannot be opened, `opi doctor` prints the rule and the commands that install it. On Windows (from
0.11.0 on), see [USB probe driver](https://github.com/Rioverz/opi/blob/main/install/README.md#usb-probe-driver).

## Quick start

Attach to a board, flash an image, read its RTT text, then close the session. The hub starts by itself on the first
command that needs it.

With more than one probe attached, opi-cli asks which to use at a terminal, or exits 2 and lists them in a script;
`--probe` picks one.

```console
opi doctor
opi probe list
opi session attach --target STM32F072RB
opi flash program app.elf
opi rtt --elf app.elf
opi session detach
```

`--elf` lets `opi rtt` find the RTT control block from the image instead of scanning RAM. Ctrl-C ends the reader.
With more than one session open, commands that act on a session, such as `flash` and `rtt`, need `--session <id>` or
`OPI_SESSION`; `opi session list` shows the ids. `opi gdb` takes `--session` or `--probe`.

`opi rtt` needs RTT in your firmware. Flashing and debugging work without it. For Rust firmware, the probe-rs
project's [rtt-target](https://github.com/probe-rs/rtt-target) adds it. For C firmware, SEGGER's
[RTT sources](https://github.com/SEGGERMicro/RTT) do.

Connecting GDB takes one command:

```console
$ opi gdb
target extended-remote 127.0.0.1:3333
```

Paste that line into a GDB for your target's architecture. Each probe keeps its own GDB port, starting at 3333. If
another of your programs holds that port, the hub picks a free one and `opi gdb` prints it. OpenOCD also uses 3333 by
default. More in [GDB with opi-cli](https://github.com/Rioverz/opi-cli/blob/main/docs/gdb.md).

### Coding agents

[`skill/opi`](https://github.com/Rioverz/opi-cli/tree/main/skill/opi) teaches a coding agent to use `opi`: the commands, how to read their results, and
two recipes, for a crash and for a log line. Copy the folder to where your agent reads skills, for example
`~/.claude/skills/opi`. For an installed release, take it from that release's tag.

## Commands

`opi commands` lists every command with its one-line help; [`docs/commands.md`](https://github.com/Rioverz/opi-cli/blob/main/docs/commands.md) is generated from the same command tree.
Add `--help` to any command for its options.

| Command | What it does |
|---|---|
| `opi hub` | `start`, `status`, `stop`, `trust`, `identity rotate` |
| `opi doctor` | check the hub and probes and print the next step |
| `opi probe` | `list`, `vtref` |
| `opi session` | `attach`, `list`, `status`, `detach`, `watch`, `capabilities` |
| `opi target` | `list`, `search`, `resolve` |
| `opi debug` | `halt`, `run`, `step`, `reset`, `reset-halt`, `stop-reason`, `wait-halted` |
| `opi reg`, `opi mem` | read and write registers and memory |
| `opi bp`, `opi wp` | set and clear breakpoints and watchpoints |
| `opi flash` | `program`, `verify`, `erase` |
| `opi control` | who controls a session; `force` takes control from its holder and releases it at once |
| `opi rtt` | print RTT text |
| `opi gdb` | print the GDB connect line |
| `opi log`, `opi sym` | read saved session files and ELF symbols; no hub contact |
| `opi diagnostics`, `opi completions` | report file; shell completion scripts; no hub contact |

## Configuration

| Setting | What it does | Default |
|---|---|---|
| `OPI_HUB_URL` | Use this hub and never start one (the hidden `--hub <url>` flag does the same) | the hub in the discovery file |
| `OPI_HUB_PORT` | The port the hub listens on. Read at hub start, so a running hub keeps its port until stopped | first free port from 8391 to 8399 |
| `OPI_HUB_KEY_FILE` | A copy of the hub's `access.key`, for a hub at a given URL | the key in the hub's run folder |
| `OPI_HUB_DATA_DIR` | The hub's data folder | per-user folder of the platform |
| `--session <id>` or `OPI_SESSION` | The session a command acts on | the only open session; most commands count only sessions that are not detached |
| `--client-id <name>` or `OPI_CLIENT_ID` | The name this client shows the hub | your user name, then `opi-cli` |
| `--json` | One JSON document on stdout | text |

Every connection is TLS, and opi-cli checks the hub's key before it sends anything. Details, the order of lookup and
the files opi-cli reads are in [Configuration](https://github.com/Rioverz/opi-cli/blob/main/docs/configuration.md).

## Supported hardware

opi-cli reaches the chips and probes the hub does, plus chips described by a user target file. OPI's built-in chip list
is the one its debug engine ships.

| | Status |
|---|---|
| Probes with a shipped Linux udev rule | ST-LINK V2, V2-1 and V3; Raspberry Pi Debug Probe |
| Wire protocols | SWD and JTAG; cJTAG not yet tested on a cJTAG target |
| Tested on | Arm Cortex-M0, M0+, M4, M7 and M33 boards ([list](https://github.com/Rioverz/opi#supported-hardware)); OPI should work with any Arm Cortex-M chip that [probe-rs supports](https://probe.rs/targets/) as of version 0.32, the one OPI ships |

The [Chips and probes](https://github.com/Rioverz/opi-hub#chips-and-probes) section of the opi-hub README has the limits
and the JTAG notes.
`STM32F072RB` in the examples is only an example target name.

SEGGER is a trademark of SEGGER Microcontroller GmbH. Raspberry Pi is a trademark of Raspberry Pi Ltd. OPI is
not affiliated with, endorsed by or sponsored by any of them. The names appear only to say which hardware works with
OPI.

## Known limits

- Without `--transport`, opi-hub decides the wire protocol. A JTAG-only chip may need `--transport jtag`. JTAG reaches
  one target on the chain. It is tested on Arm Cortex-M4 (STM32F446, at 1 MHz) and Cortex-M7
  (STM32H743, at 1, 4 and 12 MHz) with our in-house CMSIS-DAP probe. No commercial probe has been tested on JTAG yet.
- With no `--target`, the hub tries to identify the chip at attach. When it finds no single chip the attach fails;
  name the chip with `--target`.
- A chip from a user target file attaches as `identity_unverified`, and an erase needs a token that says so.
- When the chip's core is not the kind the named target has, the attach prints `identity warning: core_mismatch` and
  `opi flash` prints it again, but nothing is refused. A wrong chip with the same kind of core gives no warning.
- A target whose RTT up channel is in block mode stalls while nothing reads it. Keep a reader running.
- The JSON `result` shows the members this build knows. A member that a newer hub adds appears once you use the
  matching opi-cli build.
- Releases are for Linux and, from 0.11.0 on, Windows 11, both on x86_64. There is no macOS build in a release.

## More

- [Commands](https://github.com/Rioverz/opi-cli/blob/main/docs/commands.md): every command and the feed line format.
- [Configuration](https://github.com/Rioverz/opi-cli/blob/main/docs/configuration.md): the hub address, its key, auto-start, files and variables.
- [Hub and sessions](https://github.com/Rioverz/opi-cli/blob/main/docs/hub-and-sessions.md): `hub stop` and `--force`, attach, detach, watch.
- [RTT and flash](https://github.com/Rioverz/opi-cli/blob/main/docs/rtt-and-flash.md): `opi rtt`, `opi flash`, `opi mem write --verify`.
- [GDB with opi-cli](https://github.com/Rioverz/opi-cli/blob/main/docs/gdb.md)
- [Call stack](https://github.com/Rioverz/opi-cli/blob/main/docs/call-stack.md): `opi stack`, `--elf` and its two refusals.
- [Semihosting](https://github.com/Rioverz/opi-cli/blob/main/docs/semihosting.md): `opi semihosting`, `--semihosting` on attach, the exit code and the gaps.
- [JSON output, error names and exit codes](https://github.com/Rioverz/opi-cli/blob/main/docs/errors.md)
- [Report a bug](https://github.com/Rioverz/opi-cli/blob/main/docs/report-a-bug.md): the report file and what it leaves out.

## Build from source and test

You need Rust 1.96.0 (pinned in `rust-toolchain.toml`), Git and a C compiler.

```console
cargo build --release --locked
```

The binary is `target/release/opi`. Build `opi-hub` and `opi-probe-rs-worker` from the opi-hub commit pinned in
`Cargo.toml`, and put them beside it. The full list of checks and how the tests find the hub is in
[Development](https://github.com/Rioverz/opi-cli/blob/main/docs/development.md).

## Report a bug

Run `opi diagnostics create --output opi-report.json`, read the file, and attach it to your issue. Nothing is sent
anywhere. See [Report a bug](https://github.com/Rioverz/opi-cli/blob/main/docs/report-a-bug.md).

## Licence

Apache-2.0; see [`LICENSE`](LICENSE). [`licenses/INDEX.md`](licenses/INDEX.md) lists every dependency licence; the texts sit beside it.
