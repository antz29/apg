package main

import (
	"bytes"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"testing"

	"golang.org/x/tools/go/packages"
)

func TestGoBuildCacheDir(t *testing.T) {
	for _, cacheDir := range []string{"/facts", "/checkout/apg/.trans/cache"} {
		want := filepath.Join(cacheDir, "go")
		if got := goBuildCacheDir(cacheDir); got != want {
			t.Fatalf("goBuildCacheDir(%q) = %q want %q", cacheDir, got, want)
		}
	}
}

func TestApplyGoBuildCache(t *testing.T) {
	t.Setenv("GOCACHE", "original")
	prevRoots := goBuildCacheRoots
	t.Cleanup(func() { goBuildCacheRoots = prevRoots })
	dir := t.TempDir()
	got, err := applyGoBuildCache(dir)
	if err != nil {
		t.Fatalf("applyGoBuildCache: %v", err)
	}
	want := filepath.Join(dir, "go")
	if got != want {
		t.Fatalf("applyGoBuildCache dir = %q want %q", got, want)
	}
	if fi, err := os.Stat(want); err != nil || !fi.IsDir() {
		t.Fatalf("the GOCACHE dir must exist: %v", err)
	}
	if env := os.Getenv("GOCACHE"); env != want {
		t.Fatalf("GOCACHE = %q want %q", env, want)
	}
	// The per-scan GOCACHE is recorded for the emission filter, so the
	// generated `_testmain` Go writes into it — and the `init`/`main` it
	// synthesizes — never surface as scanned project source.
	if len(goBuildCacheRoots) == 0 {
		t.Fatal("applyGoBuildCache must record the cache root for the emission filter")
	}
	scratch := filepath.Join(want, "53", "0123456789abcdef-d")
	if !isToolchainScratch(scratch) {
		t.Errorf("a file under the recorded GOCACHE (%s) must be toolchain scratch", scratch)
	}
	if isToolchainScratch(filepath.Join(dir, "a.go")) {
		t.Error("project source outside the GOCACHE must not be toolchain scratch")
	}
}

// TestIsGeneratedScratchPath covers the pure emission filter: it rejects the
// per-scan GOCACHE, the generated `_testmain` scratch file, and the synthesized
// `init`/`main` declared in it — while keeping ordinary project source.
func TestIsGeneratedScratchPath(t *testing.T) {
	cacheDir := goBuildCacheDir("/facts")

	// Go writes the generated test main into the GOCACHE under a content-hash
	// name (no `.go` suffix), so cache membership — not the basename — is the
	// discriminator there.
	generated := filepath.Join(cacheDir, "53", "0123456789abcdef-d")
	for _, p := range []string{
		generated,
		filepath.Join(cacheDir, "_testmain.go"),
		filepath.Join("/tmp", "go-build123", "b001", "_testmain.go"),
	} {
		if !isGeneratedScratchPath(p, cacheDir) {
			t.Errorf("isGeneratedScratchPath(%q) = false, want true (toolchain scratch)", p)
		}
	}

	// The generated test main declares the `init` that registers the tests and
	// the `main` that runs them; both hang off the scratch file, so the same
	// predicate rejects every declaration in it.
	for _, name := range []string{"init", "main"} {
		d := fileDecl{kind: "function", name: name, file: generated}
		if !isGeneratedScratchPath(d.file, cacheDir) {
			t.Errorf("the generated test main's synthesized %s (%q) must be filtered out", name, d.file)
		}
	}

	// Ordinary project source — including real test files — is kept.
	for _, p := range []string{"/repo/a/a.go", "/repo/a/a_test.go"} {
		if isGeneratedScratchPath(p, cacheDir) {
			t.Errorf("isGeneratedScratchPath(%q) = true, want false (project source)", p)
		}
	}

	// A sibling directory that merely shares a string prefix with the cache
	// directory is not inside the cache.
	sibling := filepath.Join("/facts", "go-2", "53", "x-d")
	if isGeneratedScratchPath(sibling, cacheDir) {
		t.Errorf("isGeneratedScratchPath(%q) = true, want false (cache sibling)", sibling)
	}

	// With no cache dir configured, only the `_testmain.go` basename is
	// rejected (the `$WORK` spelling); ordinary source is untouched.
	if isGeneratedScratchPath("/repo/a/a.go", "") {
		t.Error("an ordinary path with no cache dir must not be filtered")
	}
	if !isGeneratedScratchPath("/repo/a/_testmain.go", "") {
		t.Error("a generated _testmain.go must be filtered even with no cache dir")
	}
}

// TestToolchainScratchFromRecordedCache covers the wiring: once
// applyGoBuildCache has recorded the per-scan GOCACHE (`goBuildCacheDir` dir),
// a generated `_testmain` under it never reaches the emission stream, while
// project source does.
func TestToolchainScratchFromRecordedCache(t *testing.T) {
	prev := goBuildCacheRoots
	goBuildCacheRoots = nil
	t.Cleanup(func() { goBuildCacheRoots = prev })

	cacheDir := goBuildCacheDir("/facts")
	recordGoBuildCacheRoot(cacheDir)

	scratch := filepath.Join(cacheDir, "53", "0123456789abcdef-d")
	if !isToolchainScratch(scratch) {
		t.Errorf("a path under the recorded GOCACHE (%s) must be scratch", scratch)
	}
	if !isEmissionExcluded(scratch, nil) {
		t.Errorf("the GOCACHE scratch path (%s) must be excluded from emission", scratch)
	}
	if isToolchainScratch("/repo/a/a.go") {
		t.Error("ordinary project source must not be scratch")
	}
	if isEmissionExcluded("/repo/a/a.go", nil) {
		t.Error("ordinary project source must not be excluded from emission")
	}
}

// writeScratchModule writes a small Go module under t.TempDir (a /tmp scratch
// fixture) and returns its symlink-resolved root.
func writeScratchModule(t *testing.T, files map[string]string) string {
	t.Helper()
	root := t.TempDir()
	if resolved, err := filepath.EvalSymlinks(root); err == nil {
		root = resolved
	}
	for rel, body := range files {
		path := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	return root
}

// scratchFixture is a two-package module: package a declares the struct A and
// the leaf function; package b (the caller) uses/calls them across the package
// boundary.
var scratchFixture = map[string]string{
	"go.mod": "module scratch\n\ngo 1.21\n",
	"a/a.go": "package a\n\ntype A struct{ X int }\n\nfunc Leaf() int { return 1 }\n",
	"b/b.go": "package b\n\nimport \"scratch/a\"\n\nfunc Foo() int {\n\t_ = a.A{X: 1}\n\treturn a.Leaf()\n}\n",
}

// loadProjectPkgs loads every package of each discovered module under `root`
// the way main does — each module's own `Dir` and `<module>/...` pattern, then
// the same project/exclusion filter — sorted by import path.
func loadProjectPkgs(t *testing.T, root string, mods []moduleInfo) []*packages.Package {
	t.Helper()
	var loaded []*packages.Package
	for _, m := range mods {
		cfg := &packages.Config{
			Mode: packages.NeedName | packages.NeedFiles | packages.NeedSyntax |
				packages.NeedTypes | packages.NeedTypesInfo | packages.NeedModule,
			Dir:   m.Dir,
			Tests: true,
		}
		pkgs, err := packages.Load(cfg, m.Path+"/...")
		if err != nil {
			t.Fatalf("packages.Load(%s): %v", m.Path, err)
		}
		loaded = append(loaded, pkgs...)
	}
	var projectPkgs []*packages.Package
	for _, p := range loaded {
		if p.TypesInfo == nil {
			continue
		}
		if isProjectPkg(p, root) && !isExcludedPkg(p, nil) {
			projectPkgs = append(projectPkgs, p)
		}
	}
	if len(projectPkgs) == 0 {
		t.Fatalf("no project packages loaded under %s", root)
	}
	sort.Slice(projectPkgs, func(i, j int) bool {
		return projectPkgs[i].PkgPath < projectPkgs[j].PkgPath
	})
	return projectPkgs
}

// emitToBuffer resets the scanner's process-global id state, runs emitFacts over
// the discovered modules with no target filter, and returns the raw JSONL
// stream.
func emitToBuffer(t *testing.T, projectPkgs []*packages.Package, mods []moduleInfo) string {
	t.Helper()
	prevEnc := enc
	prevPrefix, prevNext := idPrefix, nextNodeID
	var buf bytes.Buffer
	enc = json.NewEncoder(&buf)
	idPrefix = "n"
	nextNodeID = 0
	t.Cleanup(func() {
		enc = prevEnc
		idPrefix = prevPrefix
		nextNodeID = prevNext
	})
	modSet := map[string]bool{}
	for _, m := range mods {
		modSet[m.Path] = true
	}
	emitFacts(projectPkgs, mods, modSet, nil)
	return buf.String()
}

// declarationParents returns the set of `parent` values on the struct/function
// node records in a JSONL stream — one entry per emitting package (and per
// method's owning struct FQN), so it proves which packages the walk covered.
func declarationParents(t *testing.T, stream string) map[string]bool {
	t.Helper()
	parents := map[string]bool{}
	for _, line := range strings.Split(stream, "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		var r struct {
			Type   string `json:"type"`
			Parent string `json:"parent"`
		}
		if err := json.Unmarshal([]byte(line), &r); err != nil {
			t.Fatalf("bad JSONL line %q: %v", line, err)
		}
		if r.Type == "struct" || r.Type == "function" {
			parents[r.Parent] = true
		}
	}
	return parents
}

// TestListGlobsReportsVersion pins the --list-globs reported version: the
// default scannerVersion is non-empty and not the (devel) placeholder (the test
// binary's build-info main-module version), and a set scannerVersion is
// reported verbatim as the go stream's version.
func TestListGlobsReportsVersion(t *testing.T) {
	listVersion := func() string {
		t.Helper()
		r, w, err := os.Pipe()
		if err != nil {
			t.Fatalf("os.Pipe: %v", err)
		}
		prevArgs, prevStdout := os.Args, os.Stdout
		os.Args = []string{"gofrontend", "--list-globs"}
		os.Stdout = w
		main()
		os.Stdout, os.Args = prevStdout, prevArgs
		if err := w.Close(); err != nil {
			t.Fatalf("close captured stdout: %v", err)
		}
		out, err := io.ReadAll(r)
		r.Close()
		if err != nil {
			t.Fatalf("read captured stdout: %v", err)
		}
		var claim struct {
			Streams []struct {
				Language string `json:"language"`
				Version  string `json:"version"`
			} `json:"streams"`
		}
		if err := json.Unmarshal(out, &claim); err != nil {
			t.Fatalf("--list-globs stdout %q: %v", out, err)
		}
		for _, s := range claim.Streams {
			if s.Language == "go" {
				return s.Version
			}
		}
		t.Fatalf("--list-globs reported no go stream: %s", out)
		return ""
	}

	got := listVersion()
	if got == "" || got == "(devel)" || got != scannerVersion {
		t.Fatalf("default --list-globs version = %q, want scannerVersion %q non-empty and not (devel)", got, scannerVersion)
	}
	if scannerVersion == "" || scannerVersion == "(devel)" {
		t.Fatalf("default scannerVersion = %q, want non-empty and not (devel)", scannerVersion)
	}

	prevVersion := scannerVersion
	t.Cleanup(func() { scannerVersion = prevVersion })
	scannerVersion = "9.9.9-test"
	if got := listVersion(); got != "9.9.9-test" {
		t.Fatalf("--list-globs version = %q, want scannerVersion verbatim %q", got, "9.9.9-test")
	}
}

// TestEmitFactsSelfWalkEmitsEveryPackage guards the whole-base self-walk: from
// the base directory alone (no target list and no --module flag) discoverModules
// finds the project module, every package under it is loaded, and emitFacts
// emits a declaration for every package — the caller (b) and the callee (a).
func TestEmitFactsSelfWalkEmitsEveryPackage(t *testing.T) {
	root := writeScratchModule(t, scratchFixture)

	// The walk discovers the module from the base alone; its path is never
	// passed in as a --module value.
	mods := discoverModules(root)
	if len(mods) != 1 || mods[0].Path != "scratch" {
		t.Fatalf("discoverModules(%s) = %+v, want the single module scratch", root, mods)
	}

	projectPkgs := loadProjectPkgs(t, root, mods)
	out := emitToBuffer(t, projectPkgs, mods)

	// Every loaded project package must have emitted a declaration: no target
	// filter narrows the emission to a subset.
	parents := declarationParents(t, out)
	for _, p := range projectPkgs {
		if !parents[p.PkgPath] {
			t.Errorf("self-walk stream emitted no declaration for package %s; declaration parents = %v", p.PkgPath, parents)
		}
	}
}
