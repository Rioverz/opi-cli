# Report a bug

Found something in opi-cli that does not work? Make a report file, read it, and attach it to a GitHub issue.

## Make the report file

```
opi diagnostics create --output opi-report.json
```

opi-cli shows the whole file, then asks `Save it? [y/N]`. Read it first; only `y` saves it.
The file must not exist yet. Nothing is sent anywhere: the command never contacts an opi-hub, a probe or the network.

`--yes` saves without asking. Use it only when you know what the file holds, for example after you have read a
report from the same machine. With `--json`, `--yes` is required.

## What it holds

- The versions of opi-cli, opi-hub and `opi-mcp`, and your OS.
- The session that failed last, in the 24 hours before you made the file: its probe kind and target.
- Crash records from the same 24 hours, and the newest one.
- The error codes of failed operations in those sessions.
- A list of what was not collected, with a count each. [`report-words.md`](report-words.md) says what each
  word means.

## What it never holds

The session and error-code parts never hold serial numbers, probe selectors, error detail text or lines from
session files.

Crash records are kept as written. Their messages can hold anything the program printed: paths, target values,
or a serial number. Read them before you answer `y`.

## A fault before any session

Some faults stop opi-cli before a session starts: no probe found, a permission fault, or an opi-hub that will not
start. They leave no session record, so the report file cannot show them. For these, also paste the output of:

```
opi doctor --json
<the failing command> --json
```

`opi doctor` starts a hub if none is running.

Before you post, remove probe serial numbers and probe selectors from both outputs.

## Logs

Do not attach `hub.log` or session files unless a maintainer asks for them.

They are in opi-hub's log folder. While a hub runs, `opi hub status` prints it as `log dir`. By default it is
the `logs` folder under:

- Windows: `%LOCALAPPDATA%\OPI\Hub`
- Linux: `$XDG_STATE_HOME/opi-hub`, or `~/.local/state/opi-hub`

If you start the hub with `--data-dir` or `OPI_HUB_DATA_DIR`, it is under that folder instead. Session files are
in its `sessions` folder.

## Where to send it

Open a GitHub issue on this repository with the **Bug report** template, and attach the file.
