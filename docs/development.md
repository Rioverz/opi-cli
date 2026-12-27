# Development

Where the code lives, how to build and check it, and how the golden files keep the contract honest. Read this before
you change `opi-cli`.

## Contents

- [Where things live](#where-things-live)
- [Build and check](#build-and-check)
- [What the tests run](#what-the-tests-run)
- [Golden files and the contract baseline](#golden-files-and-the-contract-baseline)
- [Try `opi update` without the public site](#try-opi-update-without-the-public-site)
- [Release build](#release-build)
- [Licences](#licences)

## Where things live

| File | Holds |
|---|---|
| `src/commands.rs` | The whole command tree. The only file that names a command. |
| `src/exit_codes.rs` | The 0-11 table, and the exhaustive map from each contract error code. |
| `src/output.rs` | The JSON document, the text output, and every failure's name and message. |
| `src/life.rs` | Finding, starting and force-ending opi-hub. |
| `src/confirm.rs` | The y/N question. |
| `src/hub.rs`, `src/probe.rs`, `src/session.rs` | One file per noun. |
| `src/update.rs` | `opi update`: the newest release, the check of its install script and the run of it. |
| `src/main.rs` | The only place that reads the environment. |
| `src/diagnostics.rs` | The offline report file of `opi diagnostics create`. `src/diagnostics/sessions.rs` reads its session files. |

## Build and check

`opi-client`, `opi-protocol`, `opi-symbols`, `opi-crash`, `opi-spawn` and the test hub are pinned by git to one opi-hub
commit (`Cargo.toml`).

```console
cargo build --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings
cargo clippy --locked --lib --features test-support -- -D warnings
cargo deny check
```

The tests need `opi-hub` and its scripted worker, built from the same opi-hub commit. In an opi-hub checkout at that
commit:

```console
cargo build --locked -p opi-hub -p opi-scripted-worker
```

Then, from `opi-cli`:

```console
OPI_HUB_BIN=<opi-hub>/target/debug/opi-hub[.exe] \
OPI_SCRIPTED_WORKER=<opi-hub>/target/debug/opi-scripted-worker[.exe] \
cargo test --locked
```

`.github/workflows/ci.yml` runs these on every pull request and by hand. Keep the two lists the same.

`cargo deny check` reads the advisory database from github.com, so a new advisory can turn an untouched pull request
red. The answer is a `deny.toml` change in its own change, not a skipped check.

## What the tests run

- A hub in the test process (`tests/real_hub.rs`), and real `opi-hub` processes that opi-cli starts and stops
  (`tests/hub_life.rs`). There the scripted worker stands in as the hub's probe worker, so no test touches a probe.
- The `fake_hub` example stands in for a hub that is slow, fails or hangs. The `two_probe_worker` example lists two
  probes (`tests/session.rs`). A stub server stands in for a hub error on `session.list` and for an event kind no
  build knows.
- Each test works in its own directory under `OPI_CLI_TEST_DIR` (default: the system's temporary directory) and ends
  the processes whose program is in it. A `tests/hub_life.rs` install also ends the processes of earlier runs that
  were killed, and removes their directories.

## Golden files and the contract baseline

Generated from the code:

- `tests/golden/help.txt`: the `opi --help` tree
- `tests/fixtures/*.json`: the JSON documents
- `docs/exit-codes.md`, `docs/commands.md` and `docs/report-words.md`

The contract baseline is `tests/baseline.rs`:

- `tests/golden/results.json` records what each command path prints with `--json`, as a shape: member names and JSON
  types, and for JSON Lines each line kind, not values. An array's elements are merged into one shape, and a member
  some elements lack is marked optional. A changed word of a closed set (`run_state`, `ended`) keeps its shape, so only
  the fixtures above catch it, on the paths they pin. Not recorded: a forced or killed `hub stop`, and a `hub start`
  that starts a hub (the recorded cases name a running hub).
- `tests/golden/errors.json` records each own failure's name, exit, `reason`, `action` and `target_state_uncertain`,
  from a run that makes it, or why no run here does and the test that pins it.
- `tests/golden/environment.json`, kept by hand, lists the environment and file names opi-cli reads, each with the test
  that proves its meaning or a reason why there is none.

A test fails when:

- a command path has no `results.json` entry, or an entry names no path
- the own-failure list in [errors.md](errors.md) and `errors.json` differ
- the enum of own names in code and `errors.json` differ
- an `environment.json` or `errors.json` entry names a test that does not exist

A change to these three files is a contract change and is reviewed as one.

After a deliberate change, `OPI_BLESS=1 cargo test --no-fail-fast` rewrites them (not `tests/golden/environment.json`).
Run it twice when a name is added. The diff shows in review.

## Try `opi update` without the public site

`OPI_UPDATE_URL` replaces `https://github.com/Rioverz/opi/releases` as the place `opi update` reads. It is for tests and
development only, not a promise to users. A server there answers:

- `/latest/download/install.sh` with the install script of the newest release
- `/download/v<version>/` with the files of that release: `sha256.sum`, the install scripts, the installers and the
  archives

The script installs into `~/.opi/bin` and refuses an `opi` from another folder, so use a temporary `HOME` with a copy of
`opi` in its `.opi/bin`.

## Release build

Line tables are split out of the shipped binary for offline crash resolve. On Linux (GNU binutils):

```console
cargo build --release --locked
objcopy --only-keep-debug target/release/opi target/release/opi.debug
objcopy --strip-debug --add-gnu-debuglink=target/release/opi.debug target/release/opi
```

On Windows, cargo places `opi.pdb` beside `opi.exe` in `target/release`.

## Licences

`deny.toml` lists the allowed licences (Apache-2.0, MIT, Unicode-3.0), and `cargo deny check` fails on any crate outside
that list. Six crates have an exception: `serialport` (MPL-2.0), `managed` (0BSD), `ring`, `untrusted` and
`rustls-webpki` (ISC) and `subtle` (BSD-3-Clause). The same allow list is kept in opi-hub and opi-mcp, so change every
copy together. `licenses/INDEX.md` is generated from `Cargo.lock`; do not edit it by hand. The licence texts for `ring`,
`untrusted`, `rustls-webpki` and `subtle` are in `licenses/`.

## See also

- [README](../README.md)
