# Scanner interface

An APG scanner (a language frontend) turns one source tree into a line-oriented
JSON fact stream. Scanners are interchangeable: the core (the ingestor) depends
on a scanner only through the interface on this page — its invocation and the
`APG_CONFIG` option channel, its stdout stream, its stderr diagnostics and its
exit status — and on no frontend-specific option vocabulary, source layout or
implementation detail. A frontend can therefore be built, released and hosted in
its own repository.

For the user-facing side — how `apg scan` runs the installed frontends — see
[README.md](README.md).

## Invocation

The core invokes a scanner as:

```
<scanner> <scan-root> [--id-prefix <prefix>] [--cache-dir <absolute dir>] [--stream <id>] [<exclude>...]
```

- **`<scan-root>`** — required. One positional directory. The scanner walks it
  itself; the core does not enumerate files for it.
- **`--id-prefix <prefix>`** — required to accept. Prefixes every opaque id the
  scanner emits; the default when the flag is absent is `n`.
- **`--cache-dir <absolute dir>`** — names the per-worktree native-artifact
  directory. A scanner with no native artifact accepts and ignores it.
- **`--stream <id>`** — select one declared stream of a multi-stream artifact
  (the streams it declared through `--list-globs`). Never passed to a
  single-stream scanner.
- **`<exclude>...`** — a trailing tail of zero or more repo-relative paths the
  scanner excludes from its walk.

**No frontend-specific option flag exists.** The core passes only these generic
arguments.

Invoked alone with `--list-globs`, a scanner prints one JSON object and exits 0
without scanning:

```json
{"streams":[{"language":"go","globs":["**/*.go"],"residual":false}]}
```

## Options channel

A scanner's own options are its `frontends.<id>` object in `apg/config.json`,
where `<id>` is the stream's language id. The core passes that object's JSON
text to the child process in the `APG_CONFIG` environment variable — `{}` when
the object is absent — and interprets none of it. The scanner alone reads and
interprets it; the core names no frontend property.

The core sets no other variable on the child and passes no stdin, so the scanner
runs with the ambient environment. Any further variable a scanner reads is an
optional, implementation-specific override, and that frontend documents it.

```json
{
  "frontends": {
    "cobol": { "dialect": "ibm", "copy-path": ["copybooks"] },
    "rust":  { "build-scripts": false }
  }
}
```

With this config, `cobolfrontend` receives
`{"dialect":"ibm","copy-path":["copybooks"]}` in `APG_CONFIG` and
`rustfrontend` receives `{"build-scripts":false}`.

## Output stream

stdout carries the scanner's result and nothing else: exactly one JSON object
per line in the unified schema, in two record classes.

- **Node records** — `module`, `file`, `struct`, `function`, `agent`,
  `unresolved`.
- **Edge records** — `contains`, `calls`, `uses`, `unresolved_call`,
  `unresolved_use`.

The scanner emits module identities and foreign symbol names **verbatim**;
canonical language-rooted FQN rendering, `code_type` classification and graph
assembly belong to the ingestor. The scanner emits neither the `scan_meta` nor
the `lang_switch` control record — the core injects both into the merged
stream.

```jsonl
{"type":"module","fqn":"github.com/example/flow"}
{"type":"file","path":"/abs/flow/store.go","parent":"github.com/example/flow","start_line":1,"end_line":142}
{"type":"struct","id":"n12","parent":"...Store","name":"Error","path":"/abs/flow/error.go","start_line":12,"end_line":45}
{"type":"function","id":"n13","parent":"...Store","name":"ComputeHash","params":["[]byte","int"],"path":"/abs/flow/store.go","start_line":34,"end_line":99}
{"type":"function","id":"n14","parent":"...Store","name":"write","params":["[]byte"]}
{"type":"unresolved","fqn":"fmt.Errorf","category":"stdlib"}
{"type":"contains","from":"n12","to":"n13"}
{"type":"calls","from":"n13","to":"n14"}
{"type":"uses","from":"n13","to":"n12"}
{"type":"unresolved_call","from":"n13","to":"fmt.Errorf"}
{"type":"unresolved_use","from":"n13","to":"protoimpl.Pointer"}
```

## Diagnostics and exit status

- Diagnostics, progress and compiler output go to **stderr** alone, which the
  core captures to `apg-frontend.log`. stderr never carries structural output.
- On success the scanner flushes its stream and exits **0**.
- Finding no source of its language is a clean empty stream and exit **0** —
  not a failure.
- Any failure that would leave the stream incomplete exits **non-zero**. The
  core treats a non-zero exit as that scanner's failure and fails the scan after
  the remaining scanners run.

## Required versus optional

| Part | Status |
|---|---|
| Positional scan root, walked by the scanner itself | **required** |
| `--id-prefix <prefix>` (default `n`) | **required** |
| `--list-globs` declaration, exit 0 without scanning | **required** |
| Trailing repo-relative exclude tail | **required** |
| stdout: one JSON object per line in the unified schema | **required** |
| stderr-only diagnostics, never structural output | **required** |
| Exit 0 on success (including an empty stream), non-zero on an incomplete one | **required** |
| Reading its `frontends.<id>` options from `APG_CONFIG` (`{}` when absent) | **required** |
| `--cache-dir <absolute dir>` | **required to accept**; using it is optional — a scanner may ignore it when it has no native artifact |
| `--stream <id>` | **conditional** — multi-stream artifacts only |
| Any further environment variable | **optional** — an implementation-specific override |
