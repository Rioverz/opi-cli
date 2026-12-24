When `opi probe vtref` has no value, it now says why: the probe kind does not report it, a session holds the probe, or the read failed. It used to say the probe does not report it in every case.
`opi probe list` no longer shows the VTREF column, which never had a value. The JSON results are unchanged.
