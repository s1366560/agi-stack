Fix `format_duration(seconds)` in `duration.py`. It accepts a nonnegative
integer number of seconds and returns elapsed time as `HH:MM:SS`. Hours
must keep growing beyond 24 and may exceed two digits. Every field must
have at least two digits. Keep the function name and use only Python's
standard library.
