#!/usr/bin/env node
// @ts-nocheck
// apg unified JS/TS scanner frontend.
//
// Exact-fidelity tier (like the Go/Java/Rust frontends): parses and type-checks
// the project with the official TypeScript compiler API (`ts.createProgram` +
// `checker`), so Calls/Uses edges land on the real declared symbol. Anything
// that is not a project symbol becomes an `unresolved_call` / `unresolved_use`
// edge with a category (stdlib for the bundled `lib.d.ts`, external for
// `node_modules`, unknown otherwise), never a fabricated FQN.
//
// Unified JS/TS: `.ts/.tsx/.mts/.cts` plus the JavaScript extensions
// `.js/.jsx/.mjs/.cjs` are accepted via `allowJs`, with the compiler's native
// CJS/ESM/package resolution. Dynamic/untyped JavaScript constructs still yield
// UnresolvedTarget only — never a fabricated FQN.
//
// Module model: an npm package is a module. A package.json with `workspaces`
// makes each workspace package its own module (the root is skipped unless it
// carries its own sources); a single package is one module named by its
// package.json `name`. A source file outside every discovered package takes a
// fallback identity derived from the repository-relative base (the git top
// level, else the scan root) — never the checkout/scan-root directory basename
// (`requirements.constraint.no-checkout-named-module`). Every source file under
// a package belongs to that package's module. FQNs are module-prefixed and
// file-path-prefixed (each ES module file is its own namespace), so two files
// in the same package can both declare `class Button` without colliding:
//
//   package `@co/ui`, file `src/components/Button.tsx`, class `Button`:
//       module        @co/ui
//       struct FQN    @co/ui.src.components.Button.Button
//       method FQN    @co/ui.src.components.Button.Button.onClick
//
// start/end are UTF-16 code-unit offsets (TypeScript's native positions), the
// same convention the Java frontend uses (javac's UTF-16 char positions);
// start_line/end_line are 1-based inclusive line numbers.
//
// Usage: node scanner.mjs <dir> [--cache-dir <dir>] [exclude...]
//   The scanner self-walks the whole base tree for npm packages and sources;
//   node_modules is always skipped (dependency code, like Go's module cache);
//   remaining args are substring path excludes (the core's ignore list).
//
// `--cache-dir <dir>` is the per-worktree toolchain cache root
// (`<checkout>/apg/.trans/cache`). The TypeScript compiler's native incremental
// build-info is persisted at <cache-dir>/ts/tsconfig.tsbuildinfo, so a re-scan
// of the same worktree reuses it — the compiler version, options and file
// signatures decide reuse.
//
// The scanner is a thin orchestrator: the cohesive concerns live in plain-ESM
// sidecar modules (the `identity.mjs` precedent — a `.mjs` split keeps
// `tsc`/`@ts-nocheck` and the ts frontend formula intact) imported with explicit
// `./name.mjs` specifiers:
//   state.mjs        shared mutable scanner state (containers only)
//   emit.mjs         unified-schema JSONL node/edge emission
//   discovery.mjs    package/source discovery
//   program.mjs      the TypeScript program/workspace host
//   declarations.mjs declaration extraction
//   resolve.mjs      symbol/type resolution
//   walk.mjs         the AST walk and edge emission

import fs from "node:fs";
import path from "node:path";
import ts from "typescript";
import {
  ctx,
  config,
  structs,
  funcs,
  structOrder,
  funcOrder,
  idByFqn,
  ctorIdByParent,
  declIdByKey,
  idToFqn,
  emittedID,
} from "./state.mjs";
import { emitNode, emitEdge, newNodeID } from "./emit.mjs";
import { discoverPackages, collectSources } from "./discovery.mjs";
import { workspaceHost } from "./program.mjs";
import { collectFile } from "./declarations.mjs";
import { walkNode } from "./walk.mjs";

const args = process.argv.slice(2);
// `--list-globs` declares this frontend's source-extension claim as one JSON
// object on stdout, before any directory/scan requirement.
if (args.length === 1 && args[0] === "--list-globs") {
  // The manifest is staged beside the scanner; a missing/unreadable one or a
  // non-string/empty version falls back to the non-placeholder default.
  let version = "0.0.0-dev";
  try {
    const manifest = JSON.parse(
      fs.readFileSync(path.join(import.meta.dirname, "package.json"), "utf8"),
    );
    if (typeof manifest.version === "string" && manifest.version.length > 0)
      version = manifest.version;
  } catch {
    // default fallback
  }
  process.stdout.write(
    JSON.stringify({
      streams: [
        {
          language: "ts",
          globs: ["*.ts", "*.tsx", "*.mts", "*.cts", "*.js", "*.jsx", "*.mjs", "*.cjs"],
          residual: false,
          triggers: ["package.json"],
          version,
          "direct-child": false,
        },
      ],
    }) + "\n",
  );
  process.exit(0);
}
if (args.length < 1) {
  console.error("Usage: tsfrontend <dir> [--cache-dir <dir>] [exclude...]");
  process.exit(1);
}
const rootArg = args[0];
let excludes = [];
let idPrefix = "n";
let cacheDir = "";
for (let i = 1; i < args.length; i++) {
  if (args[i] === "--id-prefix" && i + 1 < args.length) {
    idPrefix = args[++i];
  } else if (args[i] === "--cache-dir" && i + 1 < args.length) {
    cacheDir = args[++i];
  } else {
    excludes.push(args[i]);
  }
}
// The scan root is compared against the walk's package dirs, so it is spelled
// physically: a symlinked root then selects the same subtree as its real path.
// `realpathSync` needs the path to exist; the lexical resolve is the fallback.
const physical = (p) => {
  try {
    return fs.realpathSync(p);
  } catch {
    return path.resolve(p);
  }
};

const root = physical(rootArg);
config.root = root;
config.idPrefix = idPrefix;
config.excludes = excludes;

// ── main: packages → sources → program ───────────────────────────────
ctx.packages = discoverPackages();
for (const pkg of ctx.packages) {
  for (const f of collectSources(pkg.dir, ctx.packages.map((p) => p.dir))) {
    ctx.allFiles.push({ file: f, pkg });
  }
}
// A base with no TypeScript/JavaScript sources (e.g. an ignore-scoped whole-base
// scan) emits nothing and exits 0 — both the `ts` and `js` streams are this one
// binary. Zero packages implies zero sources, so this covers both.
if (ctx.allFiles.length === 0) process.exit(0);

const programCompilerOptions = {
  target: ts.ScriptTarget.ESNext,
  module: ts.ModuleKind.ESNext,
  moduleResolution: ts.ModuleResolutionKind.Bundler,
  allowJs: true,
  jsx: ts.JsxEmit.Preserve,
  strict: false,
  skipLibCheck: true,
  noEmit: true,
};

// Build the program over the FULL source set (the full resolution context).
// With a per-worktree cache dir the compiler's native incremental engine is
// used and its build-info is persisted at `<cache-dir>/ts/tsconfig.tsbuildinfo`
// so a re-scan reuses it; only the build-info file is written (the JS output is
// suppressed, nothing is emitted into the scanned tree). A corrupt or
// unreadable build-info is treated as absent, so the scan proceeds full-context.
let program;
if (cacheDir) {
  const tsCacheDir = path.join(cacheDir, "ts");
  fs.mkdirSync(tsCacheDir, { recursive: true });
  const tsBuildInfoPath = path.join(tsCacheDir, "tsconfig.tsbuildinfo");
  const incrementalOptions = {
    ...programCompilerOptions,
    noEmit: false,
    incremental: true,
    tsBuildInfoFile: tsBuildInfoPath,
  };
  let oldProgram;
  try {
    oldProgram = ts.readBuilderProgram(incrementalOptions, {
      useCaseSensitiveFileNames: () => ts.sys.useCaseSensitiveFileNames,
      getCurrentDirectory: () => ts.sys.getCurrentDirectory(),
      readFile: (f) => ts.sys.readFile(f),
    });
  } catch {
    oldProgram = undefined;
  }
  const builder = ts.createEmitAndSemanticDiagnosticsBuilderProgram(
    ctx.allFiles.map((f) => f.file),
    incrementalOptions,
    workspaceHost(incrementalOptions),
    oldProgram,
  );
  builder.emit(undefined, (fileName, data) => {
    if (fileName === tsBuildInfoPath) {
      try {
        const tmp = fileName + ".tmp";
        fs.writeFileSync(tmp, data);
        fs.renameSync(tmp, fileName);
      } catch {
        // A cache write failure is never fatal: the scan continues full-context.
      }
    }
  });
  program = builder.getProgram();
} else {
  program = ts.createProgram(ctx.allFiles.map((f) => f.file), programCompilerOptions, workspaceHost(programCompilerOptions));
}
ctx.checker = program.getTypeChecker();
for (const f of ctx.allFiles) {
  const sf = program.getSourceFile(f.file);
  if (sf) ctx.sourceFiles.set(f.file, sf);
}

// ── declaration collection ───────────────────────────────────────────
// Collect declarations over the FULL file set (the full resolution context).
// The accumulators live in state.mjs; ids are assigned after sorting by
// (path, start) for determinism.
for (const { file, pkg } of ctx.allFiles) {
  const sf = ctx.sourceFiles.get(file);
  if (!sf) continue;
  collectFile(sf, pkg.dir, pkg.name);
}

// Assign opaque ids in sorted (path, start) order (deterministic across runs).
const allDecls = [
  ...structOrder.map((fqn) => structs.get(fqn)),
  ...funcOrder.map((key) => funcs.get(key)),
].sort((a, b) => (a.path !== b.path ? (a.path < b.path ? -1 : 1) : a.start - b.start));

// Overload grouping for the canonical function FQN (SPEC §4): a (parent, name)
// declared more than once renders `parent.name(params)` for every member, a
// singleton renders `parent.name`. This is what the ingestor renders, so a
// cross-target edge carries the exact FQN the splice expects.
const funcGroupCount = new Map();
for (const key of funcOrder) {
  const d = funcs.get(key);
  const g = d.parent + "\0" + d.name;
  funcGroupCount.set(g, (funcGroupCount.get(g) || 0) + 1);
}

for (const d of allDecls) {
  d.id = newNodeID();
  declIdByKey.set(d.path + "@" + d.start, d.id);
  if (structs.get(d.parent + "." + d.name) === d) idByFqn.set(d.parent + "." + d.name, d.id);
  if (d.name === "constructor" && idByFqn.has(d.parent)) ctorIdByParent.set(d.parent, d.id);
}

// Map every id to its canonical FQN and mark it emitted (the self-walk emits
// every discovered file's declarations).
for (const fqn of structOrder) {
  const d = structs.get(fqn);
  idToFqn.set(d.id, fqn);
  emittedID.add(d.id);
}
for (const key of funcOrder) {
  const d = funcs.get(key);
  const fqn = funcGroupCount.get(d.parent + "\0" + d.name) > 1
    ? d.parent + "." + d.name + "(" + d.params.join(",") + ")"
    : d.parent + "." + d.name;
  idToFqn.set(d.id, fqn);
  emittedID.add(d.id);
}

// Every discovered file's per-file facts are emitted.
const emitFileList = ctx.allFiles;

// Emit module records (scaffolding — no location, never filtered) and the
// emitted files' file records.
for (const pkg of ctx.packages) emitNode("module", { fqn: pkg.name });
for (const { file, pkg } of emitFileList) {
  const sf = ctx.sourceFiles.get(file);
  if (!sf) continue;
  emitNode("file", {
    path: file,
    parent: pkg.name,
    start_line: 1,
    end_line: sf.getLineStarts().length,
  });
}

// Emit node records (only the emitted declarations).
for (const fqn of structOrder) {
  const d = structs.get(fqn);
  if (!emittedID.has(d.id)) continue;
  emitNode("struct", {
    id: d.id,
    parent: d.parent,
    name: d.name,
    path: d.path,
    start: d.start,
    end: d.end,
    start_line: d.sl,
    end_line: d.el,
  });
}
for (const key of funcOrder) {
  const d = funcs.get(key);
  if (!emittedID.has(d.id)) continue;
  emitNode("function", {
    id: d.id,
    parent: d.parent,
    name: d.name,
    params: d.params,
    file: d.file,
    path: d.path,
    start: d.start,
    end: d.end,
    start_line: d.sl,
    end_line: d.el,
  });
}

// Structural containment: methods hang under their class/interface (SPEC §7).
for (const key of funcOrder) {
  const d = funcs.get(key);
  if (!emittedID.has(d.id)) continue;
  const parentId = idByFqn.get(d.parent);
  if (parentId) emitEdge("contains", parentId, d.id);
}

// ── pass 2: per-file edge walk ───────────────────────────────────────
// Edge walk over every discovered file. Progress on stderr (captured to
// apg-frontend.log).
const total = emitFileList.length;
let done = 0;
for (const { file } of emitFileList) {
  const sf = ctx.sourceFiles.get(file);
  if (!sf) continue;
  walkNode(sf, sf, null);
  done++;
  if (done % 50 === 0 || done === total) {
    process.stderr.write(`\rScanning: ${Math.floor((done * 100) / total)}% (${done}/${total})`);
  }
}
process.stderr.write("\n");
