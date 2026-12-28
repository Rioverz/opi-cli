# opi exit codes

Generated from `src/exit_codes.rs` (`TABLE`); do not edit by hand.

| Code | Name | Meaning |
|---|---|---|
| 0 | `ok` | the command did what it was asked |
| 1 | `internal` | an internal error, or an error code this build does not know |
| 2 | `usage` | bad flags or parameters, a confirmation needed but not given, or, for `opi rtt` and `opi semihosting`, stdout cannot be written |
| 3 | `hub` | no opi-hub, the connection closed, the hub stopped during a call, the hub speaks another version, or an OPI release could not be reached or did not match its checksum |
| 4 | `probe` | the probe was lost or not found, or the target's identity is unknown |
| 5 | `state` | the target or session is not in a state that allows the command, a running opi-hub refuses it, or an update was refused or failed |
| 6 | `control` | another client holds control, or opi-hub refused the permission |
| 7 | `timeout` | the operation or the client's deadline ran out; past the client's deadline a changing command may have run and is flagged uncertain |
| 8 | `verify_failed` | a flash verify or a memory read-back failed |
| 9 | `uncertain` | the outcome or the target's state is not known |
| 10 | `cancelled` | the operation was cancelled |
| 11 | `retry_safe` | opi-hub says this exact call can be sent again; JSON action tells now from after a wait |
| 12 | `firmware_failed` | the firmware reported a failure through semihosting `SYS_EXIT` |
