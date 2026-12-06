package main

import (
	"strings"

	"golang.org/x/tools/go/packages"
)

func isProjectPkg(p *packages.Package, root string) bool {
	for _, f := range p.GoFiles {
		if strings.HasPrefix(f, root) && !isToolchainScratch(f) {
			return true
		}
	}
	return false
}

func isExcludedPkg(p *packages.Package, excludes []string) bool {
	if len(excludes) == 0 {
		return false
	}
	allExcluded := true
	for _, f := range p.GoFiles {
		if !isExcluded(f, excludes) {
			allExcluded = false
			break
		}
	}
	return allExcluded
}

func isExcluded(path string, excludes []string) bool {
	for _, pat := range excludes {
		if strings.Contains(path, pat) {
			return true
		}
	}
	return false
}

// isEmissionExcluded reports whether a source path is kept out of the emission
// stream: a core ignore/exclude pattern, or a Go toolchain scratch file (the
// per-scan GOCACHE recorded by applyGoBuildCache and the generated `_testmain`
// in it, whose synthesized `init`/`main` must not surface either).
func isEmissionExcluded(path string, excludes []string) bool {
	return isExcluded(path, excludes) || isToolchainScratch(path)
}
