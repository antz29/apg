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
{"streams":[{"language":"go","globs":["*.go"],"residual":false,"triggers":["go.mod","go.work"],"version":"1.2.3","direct-child":false}]}
```

Each `streams` entry declares one stream:

- **`language`** — required. The stream's scan language id; a stream object
  without it is ignored, and it is the id `--stream <id>` selects.
- **`globs`** — array of repo-relative path globs the stream claims. Absent
  means empty. Matching is case-insensitive: `*` matches any run of characters
  including `/`, and `?` matches one character. With `direct-child: true`, `*`
  matches a single path segment and never `/`.
- **`residual`** — boolean, default `false`. A residual stream (`globs: ["*"]`)
  claims only paths no explicit stream matches.
- **`triggers`** — array of repo-relative paths whose change re-targets the
  stream. Absent means empty; matched with the same dialect and `direct-child`
  flag.
- **`version`** — the scanner's own package version, default `""`. It is
  recorded with the stream's facts and compared for re-targeting and staleness.
- **`direct-child`** — optional boolean, default `false`. When true, `*` matches
  a single path segment and never `/`; `?` still matches one character.

The core spawns each installed frontend once per distinct artifact with
`--list-globs` and parses the `{"streams":[...]}` output; a frontend whose
artifact is absent or whose spawn or JSON parse fails is skipped, not failed.
Claims are validated before scanning: a duplicate `language` id declared by two
streams refuses the scan naming the clash, and two non-residual streams whose
globs can match the same path (case-insensitively, `direct-child` honoured) are
reported as `[scan] claim conflict:` lines rather than silently double-claimed.
A repo-relative path resolves to its owner at precedence **code > agent >
explicit structural > residual**; within one class the earliest declared stream
in `--list-globs` order wins, and a residual stream claims only paths no
explicit stream matches. A path owned only by the residual stream is warned as
graphed `misc`; a path no stream claims is warned as unclaimed.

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
  core treats a non-zero exit (or a spawn failure, or an unparseable output
  line) as that scanner stream's failure: it skips the failed stream, keeps its
  facts and stored record from the last successful scan (a stream with
  unparseable output writes nothing), rebuilds the graph from the remaining
  streams, and exits non-zero after reporting each failed frontend. A failed
  stream reports stale — a `[scan] WARNING: language '<id>' is stale` line with
  the last successful scan's recorded versions, sha and timestamp, and its
  differing-file count, or `no successful scan recorded` when it has no record
  — because it keeps its previous record even where the snapshot still matches
  it.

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
