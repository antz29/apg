#pragma once

#include <tree_sitter/api.h>
#include <filesystem>
#include <string>
#include <unordered_map>
#include <unordered_set>

// ── Global scanner state: opaque-id registry ─────────────────────────
//
// This header is the single home for the scanner's mutable globals. The
// `fs` alias is the one filesystem alias for the whole translation unit
// (source_discovery.h and scan.h use it too), and `parser` is the tree-sitter
// handle that `reset_scan_state` clears and `scan.h` drives.

namespace fs = std::filesystem;

static TSParser *parser = nullptr;

// ── Global id state (SPEC §3) ────────────────────────────────────────
//
// nextId is the monotonic opaque-id counter. idPrefix (`--id-prefix`, default
// "n") keeps ids unique across frontends when a scan merges multiple
// languages, so `n1` from C++ and `n1` from another frontend never collide.
// structID/funcID map canonical keys to ids: structs by FQN, functions by
// `parent.name(params)` (so overloads stay distinct). funcIDByFqn maps the
// plain FQN to the first id for that name, used to resolve heuristic call
// targets.
static int nextId = 0;
static std::string idPrefix = "n";
static std::string newNodeID() {
    return idPrefix + std::to_string(++nextId);
}
static std::unordered_map<std::string, std::string> structID;
static std::unordered_map<std::string, std::string> funcID;
static std::unordered_map<std::string, std::string> funcIDByFqn;

// unresolvedSeen deduplicates unresolved node records by fqn.
static std::unordered_set<std::string> unresolvedSeen;

// The endpoint to use for an edge: with the target-set hand-off retired, every
// endpoint is the emitting node's opaque id.
static std::string edge_endpoint(const std::string & /*fqn*/, const std::string &id) {
    return id;
}

// ── Unified-schema emission ──────────────────────────────────────────

// Resolves a project FQN (function or struct) to its opaque id, or "" if the
// symbol was never declared. structs take priority (a class fqn cannot also be
// a function fqn).
static std::string node_id(const std::string &fqn) {
    auto it = structID.find(fqn);
    if (it != structID.end()) return it->second;
    auto jt = funcIDByFqn.find(fqn);
    if (jt != funcIDByFqn.end()) return jt->second;
    return "";
}

// Clears the scanner's global state so scan_root can be driven more than once
// in-process (the --self-test harness). `idPrefix` is a caller setting and is
// left untouched.
static void reset_scan_state() {
    nextId = 0;
    structID.clear();
    funcID.clear();
    funcIDByFqn.clear();
    unresolvedSeen.clear();
    parser = nullptr;
}
