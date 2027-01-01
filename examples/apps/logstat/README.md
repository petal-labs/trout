# logstat

Summarizes a web access log in [Common Log Format](https://en.wikipedia.org/wiki/Common_Log_Format).

```text
logstat [-n COUNT] [FILE]
```

- `FILE`: a log, or `-` for standard input (default `sample/access.log`)
- `-n`, `--top`: how many paths to list, from 1 to 50 (default 5)

## Try it

Run from `examples/apps/logstat`:

```sh
trout run
trout run -- -n 2 - < sample/access.log
trout verify --strict
trout test
```

The sample contains three bad lines: one that isn't a request, one that is too long, and one that isn't UTF-8 text. The report counts them as skipped.

## What to look at

- `scan` reads any stream that implements `io::Read`, one line at a time, so memory use doesn't depend on the size of the log. It is used for files, standard input and the test's in-memory text.
- `read_line` has a separate error for a long line, invalid text and a failing device. `scan` skips the first two and stops at the third.
- Each line lives in a pool that lasts for one iteration. `Stats::record` copies a path into the long-lived pool only when it sees the path for the first time.
- At most 256 different paths are counted. The rest are reported as `(other)`.
