# Contributing to opi-cli

Thanks for helping with opi-cli. This page covers how to build and test a change, what a pull request should look like, and how to write the commit message.

## Build and test

`docs/development.md` is the source of the command list. If the two differ, that page wins.

Install Rust and, on Linux, `libudev-dev` and `pkg-config` first. The README's [Build from source and test](README.md#build-from-source-and-test) section has the details.

Run these checks from the repository root:

```console
cargo build --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings
cargo clippy --locked --lib --features test-support -- -D warnings
cargo deny check
```

The tests need an opi-hub and its scripted worker, built from the commit that `Cargo.toml` pins. They need no probe and no board. In an opi-hub checkout at that commit:

```console
cargo build --locked -p opi-hub -p opi-scripted-worker
```

Then, from `opi-cli`:

```console
OPI_HUB_BIN=<opi-hub>/target/debug/opi-hub[.exe] \
OPI_SCRIPTED_WORKER=<opi-hub>/target/debug/opi-scripted-worker[.exe] \
cargo test --locked
```

## Pull requests

- Make one change per pull request.
- Run `cargo fmt` and `cargo clippy` before you push.
- If users can see the change, add a changelog fragment under `changelog/`. `changelog/README.md` describes the form.

## Commit messages

- Write the subject in the imperative, in 72 characters or fewer, with no type prefix.
- Leave a blank line, then a body that says why the change is needed.
- Add no trailers.
- We squash pull requests, and the squash subject is the PR title, so write the title like a commit subject.

## AI-assisted contributions

AI-assisted changes are welcome. The author reviews and tests the change first and answers for it, as for any other change. Keep to one change per pull request.

## Licence

A pull request is a contribution intentionally submitted for inclusion in this project, so it is licensed under the Apache License 2.0, as Section 5 of that license says.
