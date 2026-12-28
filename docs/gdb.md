# GDB with opi-cli

`opi gdb` prints the one line that connects GDB to a probe's session, then exits. It never starts or connects GDB.

```
$ opi gdb
target extended-remote 127.0.0.1:3333
```

Each probe keeps its own GDB port, starting at 3333. If another of your programs holds that port, the hub picks a free
one and `opi gdb` prints it.

Paste that line into a GDB for your target's architecture, or let the shell do it. Use the GDB that matches the
chip: `arm-none-eabi-gdb` for an Arm chip (below), the GDB of your RISC-V toolchain for a RISC-V one:

```
arm-none-eabi-gdb app.elf -ex "$(opi gdb)"
```

- **No session on the probe:** `opi gdb` opens one that no one holds, so GDB can enter it. opi-hub takes the
  target it detects on the probe.
- **A session already open on the probe:** `opi gdb` joins it and says `joined open session <id>` on stderr.
- **A named target:** `opi gdb` has no `--target`. To name one, open the session first with
  `opi session attach --target <name>`, then run `opi gdb`; it joins that session.
  When the hub cannot detect the chip, `opi gdb` exits 4 and says to name the target this way.
- **Several probes:** name one with `--probe <selector|serial|kind|serial-prefix>`, and opi-cli remembers it. At a
  terminal it uses the remembered probe or asks for one by number. In a script, use `--probe remembered`. See
  [Configuration](configuration.md#remembered-probe).
- **Several sessions:** name one with `--session <id>`, or set `OPI_SESSION`. `--probe` wins over `OPI_SESSION`, and
  `--session` with `--probe` is a usage error (exit 2). See [Pick a session](hub-and-sessions.md#pick-a-session).
- **Someone holds control:** `opi gdb` exits 6 naming them and how they hold it (`rpc` or `gdb`), and prints no
  line, since GDB would be refused. `opi gdb --force --reason <text>` asks first, then takes control from them,
  releases it at once and prints the line. `--yes` skips the question and takes control as unattended, which the hub
  allows only when started with `--allow-unattended-takeover`. The reason is shown to every client of the session.
- **A one-shot write in progress:** a write sent to a session no one holds holds the key for that one command.
  The session's status does not show it, so `opi gdb` prints the line; a GDB that enters during it is answered
  `busy: <command> by <name>, try again` by the hub's GDB port.
- **A fallback port:** when the probe cannot have its fixed port (no serial, a shared serial, a full
  range, or the port taken), `opi gdb` says `GDB door on <address>, not this probe's fixed port (fallback)` on
  stderr; stdout is still the one line.
- **Your name:** the next GDB to enter is shown to others by this client's name: `--client-id`, else `OPI_CLIENT_ID`,
  else your user name. `opi --client-id bench-gdb gdb` labels it `bench-gdb`.
- **A load outside boot flash:** a GDB `load` that writes image bytes outside the target's boot flash still answers
  `OK`, and GDB shows no warning. The hub log `hub.log` (in the hub's log directory) has one `load warning:` line per
  such region.
- **After `load`:** OPI resets and halts the target. If that reset halt fails after the image is written and verified,
  GDB still gets `OK` (as OpenOCD does) and the hub logs the failure in `hub.log`. Register access then usually fails
  because the core is not halted; if the reset never ran, the core is still halted where the flash left it. Either way
  run `monitor reset halt` or reconnect. A reset that fails before the write fails the `load` with `E05`: nothing is
  programmed, but sectors the load already erased stay erased.
- **Monitor commands:** the hub serves `monitor reset`, `monitor reset halt`, `monitor halt`,
  `monitor accept-user-file [check]` and `monitor load-warnings`. After `monitor halt` or `monitor reset halt` GDB is
  not told the chip moved, so the registers and frame it shows stay stale until `maintenance flush register-cache`.
- **Memory map:** the hub sends GDB the target's RAM and flash, and lists the other addresses as RAM, so GDB reads a peripheral address such as `0x5C001000` or the Cortex-M system area with its defaults.
- **`--json`:** the session's status, with the GDB port's address in `gdb_address`.
