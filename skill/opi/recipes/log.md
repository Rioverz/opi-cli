# Add a log line and flash again

For firmware that runs but does the wrong thing. The firmware must already have RTT; if it has none, ask the user before you add it. `app.elf` is your ELF file.

Each flash halts the core, restarts the firmware and destroys the state it is in. Ask the user first if the board drives something. If the fault is there now and hard to get back, read the variables first, as step 2 shows.

## 1. Reproduce

Run the firmware from the start and look at what it prints now:

```console
opi flash program app.elf --json
opi rtt --elf app.elf --from oldest --timeout 10 --json
```

Text from an earlier run can come first. If there are lines with an `epoch`, only what comes after the last one is from the newest run. If the same boot text comes more than once, the firmware may keep resetting. To check, run `opi rtt --elf app.elf --timeout 10 --json`, which leaves out older text: an `epoch` line there means that it reset while you read, so go on with [crash.md](crash.md). No such line in 10 s does not rule out a slower watchdog. Write down what you see and what you expected.

## 2. Evidence

Add one log line at the place you suspect. Print the values that decide what happens next, and start the line with a word that is nowhere else in the output, such as `DBG1`. Take a new word for each build: `DBG2`, `DBG3`. Build, flash, and wait for it:

```console
opi flash program app.elf --json
opi rtt --elf app.elf --from oldest --until "DBG1" --timeout 10 --json
```

- Exit 0: the line was printed. Read its values in the last text line.
- Exit 7: the code did not get there in that time. Move the line earlier.
- Exit 5 and `reason` `rtt_not_found`: the firmware took more than about 4 s to set up RTT, stopped before that, or the ELF file is not the image on the chip. Run the `opi rtt` line again first. If it stopped, go on with [crash.md](crash.md).

To look at a variable without a new build, read it from memory. A 32-bit variable:

```console
opi sym find app.elf <variable> --json
opi mem read <address> 4 --width 32 --json
```

`hex` is in memory order, so reverse the bytes: `"2a000000"` is 0x0000002a, which is 42.

## 3. Cause

Say which value is wrong and which line of code made it wrong. If the log line does not show that, move it closer and do step 2 again.

## 4. Fix

Change the code that made the value wrong. Keep the log line until the next step is done.

## 5. Prove

Build, flash, and wait for the text that only a working firmware prints:

```console
opi flash program app.elf --json
opi rtt --elf app.elf --from oldest --until "<text>" --timeout 10 --json
```

It is fixed when this exits 0 and the last text line holds the right values. Exit 7 means it is not, and so does exit 5 if it comes again on a second `opi rtt`. Then remove the log line, unless the user wants to keep it. If you removed it, build and run the same two commands once more, with a `<text>` that is still printed.
