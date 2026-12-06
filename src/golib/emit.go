package main

import (
	"encoding/json"
	"fmt"
	"go/ast"
	"os"
	"strings"

	"golang.org/x/tools/go/packages"
)

// emitFacts assigns opaque ids over the loaded package set and emits the
// per-file declaration/reference facts for every project file — the self-walk's
// own file set is the only emission scope (there is no target filter). The id
// maps and resolution context cover the full loaded package set, so a resolved
// reference from any emitted file to a declaration still resolves.
func emitFacts(projectPkgs []*packages.Package, mods []moduleInfo, modSet map[string]bool, excludes []string) {
	// With Tests:true, go/packages returns test-augmented packages whose
	// Syntax re-includes non-test files alongside *_test.go files. Count and
	// scan each source file exactly once by absolute path.
	seen := map[string]bool{}
	totalFiles := 0
	for _, p := range projectPkgs {
		for _, f := range p.GoFiles {
			if !seen[f] && !isEmissionExcluded(f, excludes) {
				seen[f] = true
				totalFiles++
			}
		}
	}

	scanDone := 0
	scanned := map[string]bool{}

	// Assign an opaque id to every declared struct and function over the full
	// loaded package set, and collect each file's declaration facts.
	type fileScan struct {
		file     *ast.File
		filePath string
		p        *packages.Package
		decls    []fileDecl
	}
	structID = map[string]string{}
	funcID = map[string]string{}
	emittedID = map[string]bool{}
	unresolvedSeen = map[string]bool{}

	var scans []fileScan
	for _, p := range projectPkgs {
		for fi, file := range p.Syntax {
			filePath := p.GoFiles[fi]
			if isEmissionExcluded(filePath, excludes) || scanned[filePath] {
				continue
			}
			scanned[filePath] = true
			decls := collectDecls(file, filePath, p)
			for _, d := range decls {
				emittedID[d.id] = true
			}
			scans = append(scans, fileScan{file: file, filePath: filePath, p: p, decls: decls})
		}
	}

	// Emit node records and edge records for every scanned file.
	for _, s := range scans {
		emitFile(s.file, s.filePath, s.p, s.decls, modSet)
		// Emit the file node: parent module comes from the package, and the
		// line count from the token.File (a file ending in a newline counts
		// the last line as the line of its final byte).
		f := s.p.Fset.File(s.file.Pos())
		enc.Encode(fileMsg{
			Type: "file", Path: s.filePath, Parent: moduleForPkg(s.p.PkgPath, mods),
			StartLine: 1, EndLine: offsetLine(f, f.Size()-1),
		})
		scanDone++
		fmt.Fprintf(os.Stderr, "\rScanning: %d%% (%d/%d)", scanDone*100/totalFiles, scanDone, totalFiles)
	}
	fmt.Fprintln(os.Stderr)
}

func emitPkgHierarchy(pkgFqn, modPath string, enc *json.Encoder, emitted map[string]bool) {
	if pkgFqn == modPath {
		return
	}
	rel := strings.TrimPrefix(pkgFqn, modPath+"/")
	if rel == pkgFqn {
		return
	}
	parts := strings.Split(rel, "/")
	cur := modPath
	for _, part := range parts {
		if part == "" {
			continue
		}
		child := cur + "/" + part
		if !emitted[child] {
			enc.Encode(moduleMsg{Type: "module", Fqn: child})
			emitted[child] = true
		}
		enc.Encode(edgeMsg{Type: "contains", From: cur, To: child})
		cur = child
	}
}
