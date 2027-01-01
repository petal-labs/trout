# snake

The classic game in a terminal. Steer with the arrow keys or `w`, `a`, `s` and `d`. Press `q` to quit.

## Try it

Run from `examples/apps/snake`:

```sh
trout run
trout test
```

If input or output isn't a terminal, the game plays by itself and prints the final board:

```sh
trout run < /dev/null | cat
```

Playing needs a Unix terminal with `stty`. Native terminal support is tracked in [#316](https://github.com/petal-labs/trout/issues/316).

## What to look at

- `game.tr` has the rules and no input or output, so the tests can play whole games. `main.tr` has the terminal.
- `stty` changes the settings of its standard input, and `process::output()` gives a child none by default. `main.tr` passes `process::Inherit`.
- `trout.toml` grants this package the `Process` effect, which it needs to start `stty`.
- Escape sequences are written with `\u{1b}`.

If the game is killed while you play, the terminal keeps its settings. Run `stty sane` to restore it.
