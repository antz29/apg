#pragma once

#include <unistd.h>
#ifdef __APPLE__
#include <mach-o/dyld.h>
#endif
#include <cstdio>
#include <filesystem>
#include <fstream>
#include <string>
#include <vector>

// ── --self-test: the self-walk discovery fixture ─────────────────────
//
// src/cpplib has no test harness of its own (build.rs compiles main.cpp into
// the cppfrontend binary and nothing else), so this mode embeds a ≥2-file
// fixture and runs the real scan_root over it once — no target list, no module
// selection — asserting the self-walk contract: every source file in the base
// tree is discovered and emitted, and each source-holding directory is its own
// module whose ABSOLUTE-path identity agrees across the module record, the file
// parent and the declaration scope.
//
// The fixture pins the identity cases: a base-level source, a nested
// source-holding directory beside it, a dotted directory name (one identity, no
// phantom ancestor), and a source directory more than six levels down (the
// formerly depth-capped walk).
//
// Parity: every extension the frontend claims (cppfrontend --list-globs) is
// planted, so the whole-base walk must emit exactly one file record per
// matching C++ source — all of them, and none for a non-C++ file.
static bool json_has(const std::string &hay, const std::string &needle) {
    return hay.find(needle) != std::string::npos;
}

static size_t json_count(const std::string &hay, const std::string &needle) {
    size_t n = 0;
    for (size_t pos = hay.find(needle); pos != std::string::npos;
         pos = hay.find(needle, pos + needle.size()))
        n++;
    return n;
}

static int run_self_test() {
    int failures = 0;
    auto check = [&](bool ok, const std::string &what) {
        fprintf(stderr, "%s: %s\n", ok ? "ok  " : "FAIL", what.c_str());
        if (!ok) failures++;
    };

    // The build define carries the scanner's reported version, and the running
    // executable's --list-globs must echo it.
#ifdef APG_FRONTEND_VERSION
    const std::string build_version = APG_FRONTEND_VERSION;
    check(true, "APG_FRONTEND_VERSION is defined");
#else
    const std::string build_version;
    check(false, "APG_FRONTEND_VERSION is defined");
#endif
    check(!build_version.empty(), "APG_FRONTEND_VERSION is non-empty");
    check(build_version != "(devel)" && build_version != "0.0.0-dev",
        "APG_FRONTEND_VERSION is not a placeholder");

    std::vector<char> exe_buf(4096);
    std::string exe_path;
#ifdef __APPLE__
    uint32_t exe_size = static_cast<uint32_t>(exe_buf.size());
    if (_NSGetExecutablePath(exe_buf.data(), &exe_size) != 0) {
        exe_buf.resize(exe_size);
        if (_NSGetExecutablePath(exe_buf.data(), &exe_size) != 0)
            exe_buf.clear();
    }
    if (!exe_buf.empty()) exe_path = exe_buf.data();
#elif defined(__linux__)
    for (;;) {
        ssize_t n = readlink("/proc/self/exe", exe_buf.data(), exe_buf.size());
        if (n <= 0) break;
        if (static_cast<size_t>(n) < exe_buf.size()) {
            exe_path.assign(exe_buf.data(), static_cast<size_t>(n));
            break;
        }
        exe_buf.resize(exe_buf.size() * 2);
    }
#endif
    std::string quoted_exe;
    for (char c : exe_path) {
        if (c == '\'') quoted_exe += "'\\''";
        else quoted_exe += c;
    }
    std::string list_globs_out;
    if (FILE *pipe = popen(("'" + quoted_exe + "' --list-globs").c_str(), "r")) {
        char chunk[4096];
        size_t n = 0;
        while ((n = fread(chunk, 1, sizeof chunk, pipe)) > 0)
            list_globs_out.append(chunk, n);
        pclose(pipe);
    }
    check(!exe_path.empty() &&
            json_has(list_globs_out,
                "\"version\":\"" + json_esc(build_version) + "\""),
        "cppfrontend --list-globs reports the build version");

    fs::path dir = fs::temp_directory_path() /
        ("cppfrontend_selftest_" + std::to_string((long)getpid()));
    std::error_code ec;
    fs::remove_all(dir, ec);
    fs::create_directories(dir / "alpha", ec);
    fs::create_directories(dir / "nested", ec);
    fs::create_directories(dir / "foo.bar", ec);

    auto write_file = [](const fs::path &p, const std::string &body) {
        std::ofstream out(p, std::ios::binary);
        out << body;
    };

    // A header with a base class plus an overloaded free-function group.
    fs::path base = dir / "alpha" / "base.h";
    write_file(base,
        "#pragma once\n"
        "struct Base {\n"
        "    int seed;\n"
        "};\n"
        "inline int helper(int x) { return x; }\n"
        "inline int helper(double x) { return (int)x; }\n");

    // A source alongside it: derives from Base and calls the overloaded helper.
    fs::path mainf = dir / "alpha" / "main.cpp";
    write_file(mainf,
        "#include \"base.h\"\n"
        "struct Derived : public Base {\n"
        "    int add(int a) { return helper(a); }\n"
        "};\n");

    // A base-level source: the scan root itself is a module of just its direct
    // files.
    fs::path rooted = dir / "rooted.cpp";
    write_file(rooted, "struct Rooted { int x; };\n");

    // A nested source-holding directory beside the base-level source: it keeps
    // its own identity, and its real namespace chain still derives only beyond
    // that identity.
    fs::path nested = dir / "nested" / "nested.cpp";
    write_file(nested, "namespace inner { struct Nested { int x; }; }\n");

    // A directory whose name contains a dot: ONE identity, no phantom ancestor.
    fs::path dotted = dir / "foo.bar" / "dotted.cpp";
    write_file(dotted, "struct Dotted { int x; };\n");

    // One source per extension the frontend declares (see main.cpp's
    // --list-globs arm), beside a non-C++ file the walk must never claim.
    std::vector<std::string> ext_names = {
        ".cpp", ".cc", ".cxx", ".c++", ".h",
        ".hpp", ".hh", ".hxx", ".tpp", ".ipp",
    };
    fs::create_directories(dir / "exts", ec);
    std::vector<fs::path> ext_files;
    for (size_t i = 0; i < ext_names.size(); i++) {
        fs::path p = dir / "exts" / ("one" + ext_names[i]);
        write_file(p, "struct Ex" + std::to_string(i) + " { int x; };\n");
        ext_files.push_back(p);
    }
    fs::path not_source = dir / "exts" / "notes.txt";
    write_file(not_source, "not a C++ source\n");

    // Self-walk: one scan of the base tree with no target list.
    std::string full;
    captureOut = &full;
    scan_root(dir, {});
    captureOut = nullptr;

    std::string alpha_id = (dir / "alpha").string();
    std::string base_id = dir.string();
    std::string nested_id = (dir / "nested").string();
    std::string dotted_id = (dir / "foo.bar").string();

    // Every source file is discovered and emitted with no list: the base-level,
    // header, source, nested and dotted-source cases alike.
    check(json_has(full, "\"type\":\"file\",\"path\":\"" + rooted.string() + "\""),
        "the base-level source is emitted with no list");
    check(json_has(full, "\"type\":\"file\",\"path\":\"" + base.string() + "\""),
        "the header beside the base source is emitted with no list");
    check(json_has(full, "\"type\":\"file\",\"path\":\"" + mainf.string() + "\""),
        "the alpha source is emitted with no list");
    check(json_has(full, "\"type\":\"file\",\"path\":\"" + nested.string() + "\""),
        "the nested source is emitted with no list");
    check(json_has(full, "\"type\":\"file\",\"path\":\"" + dotted.string() + "\""),
        "the dotted-dir source is emitted with no list");

    // Whole-base parity: exactly one file record per planted matching source
    // (rooted, alpha's header + source, nested, dotted, and each declared
    // extension), every extension claimed, and the non-C++ file never claimed.
    size_t planted = 5 + ext_files.size();
    check(json_count(full, "\"type\":\"file\"") == planted,
        "the self-walk emits exactly one file record per matching C++ source");
    for (const auto &p : ext_files)
        check(json_has(full, "\"type\":\"file\",\"path\":\"" + p.string() + "\""),
            "the walk claims a source of every declared extension: " +
                p.filename().string());
    check(!json_has(full, "\"type\":\"file\",\"path\":\"" + not_source.string() + "\""),
        "a non-C++ file is never claimed");

    // Declarations and cross-file edges from those files, target-free.
    check(json_has(full, "\"name\":\"Base\""),
        "the header's struct is emitted");
    check(json_has(full, "\"name\":\"Derived\"") && json_has(full, "\"name\":\"add\""),
        "the source's derived class and method are emitted");
    check(json_has(full, "\"name\":\"helper\",\"params\":[\"int\"]"),
        "the header declares helper(int)");
    check(json_has(full, "\"name\":\"helper\",\"params\":[\"double\"]"),
        "the header declares helper(double)");
    check(json_has(full, "\"type\":\"calls\""),
        "the cross-file calls edge is emitted");
    check(json_has(full, "\"type\":\"uses\""),
        "the base-class uses edge is emitted");

    // The module identity is the directory's absolute path, in agreement across
    // the module record, the file parent and the declaration scope.
    check(json_has(full, "\"type\":\"module\",\"fqn\":\"" + base_id + "\""),
        "a base-level source makes the scan root its own module");
    check(json_has(full, "\"type\":\"file\",\"path\":\"" + rooted.string() +
            "\",\"parent\":\"" + base_id + "\""),
        "the base-level file is parented by the base module");
    check(json_has(full, "\"parent\":\"" + base_id + "\",\"name\":\"Rooted\""),
        "the base-level declaration is scoped to the base module");

    check(json_has(full, "\"type\":\"module\",\"fqn\":\"" + alpha_id + "\""),
        "the source-holding alpha dir is its own module");
    check(json_has(full, "\"type\":\"file\",\"path\":\"" + base.string() +
            "\",\"parent\":\"" + alpha_id + "\""),
        "the alpha header is parented by the alpha module");

    check(json_has(full, "\"type\":\"module\",\"fqn\":\"" + nested_id + "\""),
        "a nested source-holding dir is its own module beside the base one");
    check(json_has(full, "\"type\":\"file\",\"path\":\"" + nested.string() +
            "\",\"parent\":\"" + nested_id + "\""),
        "the nested file is parented by its own module, not the base");
    check(json_has(full, "\"type\":\"module\",\"fqn\":\"" + nested_id + ".inner\""),
        "a real namespace inside a module still derives a namespace module");
    check(json_has(full, "\"type\":\"contains\",\"from\":\"" + nested_id +
            "\",\"to\":\"" + nested_id + ".inner\""),
        "the namespace module is contained by its module identity");
    check(json_has(full, "\"parent\":\"" + nested_id + ".inner\",\"name\":\"Nested\""),
        "the namespaced declaration is scoped strictly beyond the module identity");

    check(json_has(full, "\"type\":\"module\",\"fqn\":\"" + dotted_id + "\""),
        "a dotted directory name is one module identity");
    check(json_has(full, "\"type\":\"file\",\"path\":\"" + dotted.string() +
            "\",\"parent\":\"" + dotted_id + "\""),
        "the dotted dir's file is parented by that one identity");
    check(json_has(full, "\"parent\":\"" + dotted_id + "\",\"name\":\"Dotted\""),
        "the dotted dir's declaration is scoped to that one identity");
    check(!json_has(full, "\"type\":\"module\",\"fqn\":\"" + (dir / "foo").string() + "\""),
        "no phantom module is fabricated at the dot in a directory name");

    // The formerly depth-capped deep walk: a separate fixture root whose only
    // sources sit more than six levels down must be discovered.
    fs::path deep_root = fs::temp_directory_path() /
        ("cppfrontend_selftest_deep_" + std::to_string((long)getpid()));
    fs::remove_all(deep_root, ec);
    fs::path deep_dir = deep_root / "a" / "b" / "c" / "d" / "e" / "f" / "g";
    fs::create_directories(deep_dir, ec);
    write_file(deep_dir / "deep.cpp", "struct Deep { int x; };\n");

    std::string deep;
    captureOut = &deep;
    scan_root(deep_root, {});
    captureOut = nullptr;
    check(json_has(deep, "\"type\":\"module\",\"fqn\":\"" + deep_dir.string() + "\""),
        "the unbounded walk finds a source dir more than six levels down");
    check(json_has(deep, "\"parent\":\"" + deep_dir.string() + "\",\"name\":\"Deep\""),
        "a deeply nested declaration is scoped to its own module identity");
    fs::remove_all(deep_root, ec);

    fs::remove_all(dir, ec);
    if (failures == 0) {
        printf("cppfrontend self-test PASS\n");
        return 0;
    }
    fprintf(stderr, "cppfrontend self-test FAILED (%d)\n", failures);
    return 1;
}
