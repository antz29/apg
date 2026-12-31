package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"runtime/debug"
	"sort"

	"golang.org/x/tools/go/packages"
)

// scannerVersion is the stream version reported by --list-globs; build.rs
// overrides it with -ldflags -X main.scannerVersion=<crate version>.
var scannerVersion = "0.0.0-dev"

func main() {
	if len(os.Args) == 2 && os.Args[1] == "--list-globs" {
		version := scannerVersion
		if info, ok := debug.ReadBuildInfo(); ok && info.Main.Version != "" && info.Main.Version != "(devel)" {
			version = info.Main.Version
		}
		_ = json.NewEncoder(os.Stdout).Encode(map[string]any{
			"streams": []map[string]any{{
				"language":     "go",
				"globs":        []string{"*.go"},
				"residual":     false,
				"triggers":     []string{"go.mod", "go.work"},
				"version":      version,
				"direct-child": false,
			}},
		})
		return
	}
	if len(os.Args) < 2 {
		fmt.Fprintf(os.Stderr, "Usage: gofrontend <dir> [--cache-dir <dir>] [exclude...]\n")
		os.Exit(1)
	}
	root, _ := filepath.Abs(os.Args[1])

	// The frontend self-walks the base tree: the trailing bare arguments are the
	// core's ignore paths (and any exclude), and --cache-dir names the per-scan
	// toolchain cache. There is no target list and no --module restriction.
	var excludes []string
	var cacheDir string
	args := os.Args[2:]
	for i := 0; i < len(args); i++ {
		switch {
		case args[i] == "--id-prefix" && i+1 < len(args):
			idPrefix = args[i+1]
			i++
		case args[i] == "--cache-dir" && i+1 < len(args):
			cacheDir = args[i+1]
			i++
		default:
			excludes = append(excludes, args[i])
		}
	}

	// The native Go build/export cache for this scan lives under the cache dir:
	// <cache-dir>/go (the pinned per-language artifact location). Set it BEFORE
	// any `go` subprocess — module discovery and go/packages both inherit the
	// environment — so unchanged packages' compiled export data is reused across
	// scans instead of being re-type-checked from scratch, and the user's default
	// GOCACHE is untouched.
	if cacheDir != "" {
		if gc, err := applyGoBuildCache(cacheDir); err != nil {
			fmt.Fprintf(os.Stderr, "Warning: could not create GOCACHE %s: %v\n", gc, err)
		}
	}

	// Self-walk: discover every project module under root, then load and
	// type-check each module's packages so every reference resolves exactly.
	mods := discoverModules(root)
	if len(mods) == 0 {
		fmt.Fprintf(os.Stderr, "No Go modules found under %s; nothing to scan\n", root)
		return
	}
	modSet := map[string]bool{}
	for _, m := range mods {
		modSet[m.Path] = true
	}

	// Load each project module separately. Dir is the module's own directory,
	// so a module nested below the workspace root (e.g. src/golib without a
	// root go.work) resolves its own go.mod, while a root go.work/module is
	// found by walking up.
	var pkgs []*packages.Package
	for _, m := range mods {
		cfg := &packages.Config{
			Mode:  packages.NeedName | packages.NeedFiles | packages.NeedSyntax | packages.NeedTypes | packages.NeedTypesInfo | packages.NeedModule,
			Dir:   m.Dir,
			Tests: true,
		}
		loaded, err := packages.Load(cfg, m.Path+"/...")
		if err != nil {
			fmt.Fprintf(os.Stderr, "Error loading %s: %v\n", m.Path, err)
			continue
		}
		pkgs = append(pkgs, loaded...)
	}
	if packages.PrintErrors(pkgs) > 0 {
		fmt.Fprintf(os.Stderr, "Warning: some packages had errors\n")
	}

	out := bufio.NewWriter(os.Stdout)
	defer out.Flush()
	enc = json.NewEncoder(out)

	// Emit each module path as a module node.
	emittedPkg := map[string]bool{}
	for _, m := range mods {
		enc.Encode(moduleMsg{Type: "module", Fqn: m.Path})
		emittedPkg[m.Path] = true
	}

	var projectPkgs []*packages.Package
	for _, p := range pkgs {
		if p.TypesInfo == nil {
			continue
		}
		if isProjectPkg(p, root) && !isExcludedPkg(p, excludes) {
			projectPkgs = append(projectPkgs, p)
		}
	}
	sort.Slice(projectPkgs, func(i, j int) bool {
		return projectPkgs[i].PkgPath < projectPkgs[j].PkgPath
	})

	// Module records are GLOBAL scaffolding, emitted for every loaded package:
	// they carry no location and so are not part of any per-file fact unit (the
	// shared store records units per file), and a full scan's module set +
	// Module->Module hierarchy must be present verbatim for the incremental graph
	// to equal a full scan.
	for _, p := range projectPkgs {
		mod := moduleForPkg(p.PkgPath, mods)
		if mod == "" {
			continue
		}
		emitPkgHierarchy(p.PkgPath, mod, enc, emittedPkg)
	}

	emitFacts(projectPkgs, mods, modSet, excludes)
}
