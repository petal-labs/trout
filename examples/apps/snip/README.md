# snip

A URL shortener that keeps its links in memory. Without arguments it prints a short demonstration. With an address it serves HTTP.

```text
snip [-l ADDRESS]
```

| Request | Response |
| --- | --- |
| `POST /` with an address as the body | `201` and the path of the short link |
| `GET /CODE` | `302` to the address |
| `GET /CODE/stats` | How often the link was followed |

## Try it

Run from `examples/apps/snip`:

```sh
trout run
trout run -- --listen 127.0.0.1:8080
```

Then, in another terminal:

```sh
curl -d https://example.com/a/long/address http://127.0.0.1:8080/
curl -i http://127.0.0.1:8080/0000
curl http://127.0.0.1:8080/0000/stats
```

Stop the server with Ctrl-C. The links are gone when it stops.

## What to look at

- The server copies its handler for each connection, so a plain field would start fresh every time. `links::Table` keeps everything behind slices, which all copies share.
- The server handles one connection at a time with `serve_tcp`. `serve_tcp_concurrent` doesn't accept a handler that holds slices ([#367](https://github.com/petal-labs/trout/issues/367)).
- All memory is reserved at the start: 1,024 links of at most 512 bytes each.
- `is_web_url` accepts only `http` and `https` addresses in printable ASCII, so a body can't add headers to the redirect.

This is an example, not a public service: anyone who can reach it can add links, and one slow client holds up the others.
