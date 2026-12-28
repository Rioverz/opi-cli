# Why does it crash?

For Arm Cortex-M firmware that hangs or resets. This recipe halts the core: ask the user first if the board drives something.

If the board hangs now, do not flash or reset it: attach, run `opi debug halt` and go to step 2, with the ELF of the image on the chip.

## 1. Reproduce

```console
opi flash program app.elf --halt
opi sym find app.elf HardFault_Handler --json
opi bp set <handler-address>
opi debug run
opi debug wait-halted --timeout-ms 5000 --json
```

Rust's cortex-m-rt names the handler `HardFault`. If the firmware enables the MemManage, BusFault or UsageFault handler, set a breakpoint there too. If `opi bp set` fails, exit 7 means nothing.

- Exit 0: compare `opi reg read pc` with the handler addresses. One of them: it crashed. Another: the firmware stopped itself, often in an assert; read the stack, then step 3.
- Exit 5, `run_state` `locked_up`: it crashed before the breakpoint. Run `opi debug halt`, then step 2.
- Exit 7: no fault in that time. Wait longer, or trigger it. If it hangs, halt and read the stack. If it resets, suspect a watchdog.

## 2. Evidence

Read at once: a watchdog reset clears the evidence.

```console
opi mem read 0xE000ED28 20 --width 32 --json
opi reg list --json
opi stack --elf app.elf --json
```

The low 9 bits of `xpsr` name the exception: 0 none, 3 HardFault, 4 MemManage, 5 BusFault, 6 UsageFault.

Cortex-M0, M0+ and M23 lack the fault registers: skip the memory read. `hex` holds CFSR, HFSR, DFSR, MMFAR and BFAR. Reverse the bytes of each: `"00820000"` is 0x00008200. MMFAR holds the bad address only if CFSR bit 7 is set, BFAR only if bit 15 is.

CFSR bits:

- 0, 1: forbidden by memory protection
- 4, 12, 20: stack overflow or bad `sp`
- 8: code read from a bad address
- 9, 10: bad data access, at the saved pc (9) or before it (10)
- 16: undefined instruction
- 17: often a bad function pointer (bit 0 clear)
- 19: coprocessor off, often the FPU
- 24, 25: unaligned access, divide by zero

CFSR 0, HFSR bit 1 set: the vector table is unreadable.

If the stack does not show your code, read the saved registers. At the breakpoint they are at `msp` if `lr` bit 2 is clear, else `psp`:

```console
opi mem read <msp-or-psp> 32 --json
opi sym find app.elf <saved-pc>
```

In order: r0-r3, r12, lr, pc, xpsr.

## 3. Cause

Name the source line from the stack and the fault from CFSR.

## 4. Fix

Keep a copy of the old ELF, then change the source, not the handler, and build.

## 5. Prove

Run the old ELF, then the new one: step 1 with `opi sym find` again, the same trigger and enough time for the old one to crash. Clear all breakpoints between the two runs. Before the run, add a breakpoint at a function in both ELFs that runs only after the crash point. At each stop:

```console
opi reg read pc
```

- Old ELF: must stop at a handler or an assert, or exit 5 `locked_up`. Otherwise tell the user: not proven.
- New ELF: fixed only if `pc` is that function. Any other stop or exit 5: not fixed, back to step 2. Exit 7: not proven.

If the crash does not come every time, run each ELF several times: the old one must crash often, the new one never. Say how many runs.

If a breakpoint cannot be set: not proven. Clear the breakpoints.
