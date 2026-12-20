# opi report words

Generated from `src/diagnostics.rs` (`Missing`); do not edit by hand.

| Word | Meaning |
|---|---|
| `hub_log` | opi-hub log files are never copied; the count is how many are in the log folder |
| `session_text` | session file text is never copied; the count is how many session files were read |
| `usb_driver` | USB driver state is not read |
| `attach_fault` | a fault before any session leaves no session record |
| `older_crash_records` | crash records left out: older than 24 hours, or over the size cap |
| `older_error_codes` | error codes left out over the size cap |
| `session` | no failed session in the last 24 hours, or its probe and target are unknown |
| `opi_mcp_version` | no opi-mcp crash record, so its version is unknown |
| `opi_hub_version` | the opi-hub program was not found or did not answer --version |
| `os` | the OS name or version is unknown |
| `crash_records` | crash record files or their folder could not be read, or the log folder is unknown |
| `error_codes` | session files or their folder could not be read, or the log folder is unknown |
| `newer_session_format` | session files read for this report (every segment of a session written in the last 24 hours) in a newer format than this opi-cli reads, so their error codes may be misread; the count is how many |
