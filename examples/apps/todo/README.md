# todo

A to-do list in a JSON file.

```text
todo [-f FILE] [COMMAND]
```

| Command | Result |
| --- | --- |
| `list` | Show the items (the default) |
| `add TEXT` | Add an item |
| `done N` | Mark item N as done |
| `rm N` | Remove item N |
| `clear` | Remove the items that are done |

The list is in `todo.json` in the current directory, or in the file you give with `-f`.

## Try it

Run from `examples/apps/todo`:

```sh
trout build --bin -o /tmp/todo
cd /tmp
./todo add "buy fish"
./todo add "cook it"
./todo done 1
./todo clear
```

## What to look at

- `store::parse` walks the file with `json::array_cursor`, so the time to load a list grows in proportion to its length.
- `store::save` uses `fs::write_atomic`. A crash leaves either the old list or the new one, and the file keeps its permissions. If the path is a symbolic link, the save fails with a message instead of replacing the link.
- `Vec::remove` and `Vec::retain` keep the remaining items in order.
- Control characters are refused when an item is added and when a file is loaded, so text from a file can't move the cursor or clear the screen. The tests write such text with `\u{1b}` and `\x7f`.
- `saving_and_loading` is an `@sim_test`: it uses an in-memory file system.
