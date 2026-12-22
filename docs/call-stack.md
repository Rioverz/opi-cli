# Call stack with opi-cli

`opi stack` prints the call stack of a halted core, one line a frame, frame 0 first. It reads; it never halts,
runs, steps or resets the core, since other clients may share the session.

```
$ opi debug halt
$ opi stack --elf app.elf
debug info loaded from app.elf (94448 bytes)
#0 chain_leaf @ 0x08000140 src/fixture.c:41:5
#1 chain_3 @ 0x08000120 (inline) src/fixture.c:52
#2 main @ 0x08000100
```

Each line is the frame number, the function, its pc, `(inline)` for a function inlined into the next frame, then
the file, line and column when the debug info has them.

- **`--elf FILE`** loads the debug info of the ELF you flashed, then walks. The load needs control: opi-cli takes it
  if no one holds it and gives it back before the walk. If another client holds control, `opi stack --elf` exits 6
  and loads nothing.
- **Without `--elf`** the walk uses the debug info loaded earlier on the session and needs no control. The session
  keeps one ELF's debug info until it is detached or its worker restarts.
- **`--max-frames N`** walks at most N frames, 1 to 256; by default opi-hub walks 64. When the walk stops at the
  limit, the last line says more frames may follow.
- **`--json`** prints `session_id`, `frames` and `truncated`, plus `loaded` with the ELF's length after `--elf`.

Two refusals carry a next step. Both exit 5; in JSON, `error.data.code` tells them apart.

- `core_not_halted`: the core is running, asleep or locked up. Halt it first: `opi debug halt`.
  The debug info that `--elf` loaded stays on the session, so the next `opi stack` needs no `--elf`.
- `no_debug_info`: the session has no debug info. Pass `--elf` with the ELF you flashed.

Function names, file paths and the text that ends a walk come from the debug engine as it gives them. A name or path
over 1 KiB is cut and ends with ` [cut]`. opi-hub does not compare the ELF with the flash: an ELF of another build
gives a wrong stack, not an error.
