# uuids

Prints UUIDs, one per line.

```text
uuids [-k v4|v7] [-u] [COUNT]
```

- `-k`, `--kind`: `v4` (random, the default) or `v7` (ordered by time)
- `-u`, `--upper`: use capital letters
- `COUNT`: from 1 to 10,000 (default 1)

## Try it

Run from `examples/apps/uuids`:

```sh
trout run
trout run -- -k v7 3
trout verify --strict
trout test
```

## What to look at

- `print_ids` formats each identifier in a pool that lasts for one loop iteration, then copies it to an output buffer in a longer-lived pool. The compiler accepts this because `write_line` doesn't keep its argument.
- `parse_args` passes the option lists to `cli::parse_known` as literals. They are gone when the function returns, but the parsed words come from the longer-lived `argv`.
- `clamp_count` has a contract that uses the named constant `MAX_COUNT`.
