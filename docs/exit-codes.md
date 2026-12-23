# opi exit codes

Generated from `src/exit_codes.rs` (`TABLE`); do not edit by hand.

| Code | Name | Meaning |
|---|---|---|
| 0 | `ok` | the command did what it was asked |
| 1 | `internal` | an internal error, or an error code this build does not know |
| 2 | `usage` | bad flags or parameters, or a confirmation needed but not given |
| 3 | `hub` | no opi-hub, the connection closed, the hub stopped during a call, or the hub speaks another version |
| 4 | `probe` | the probe was lost or not found, or the target's identity is unknown |
| 5 | `state` | the target or session is not in a state that allows the command, or a running opi-hub refuses it |
| 6 | `control` | another client holds control, or opi-hub refused the permission |
| 7 | `timeout` | the operation or the client's deadline ran out; past the client's deadline a changing command may have run and is flagged uncertain |
| 8 | `verify_failed` | a flash verify or a memory read-back failed |
| 9 | `uncertain` | the outcome or the target's state is not known |
| 10 | `cancelled` | the operation was cancelled |
| 11 | `retry_safe` | opi-hub says this exact call can be sent again; JSON action tells now from after a wait |
| 12 | `firmware_failed` | the firmware reported a failure through semihosting `SYS_EXIT` |
