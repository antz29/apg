import java.io.ByteArrayOutputStream;
import java.io.PrintStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.*;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * Gate tests for the Java frontend.
 *
 * The module-identity helpers are pure (no temp dir, no javac, no filesystem);
 * the package/default-package rendering and the declaration-surface recovery
 * drive the real scanner against scratch fixtures.
 *
 * Run (from src/javalib after CallGraphBuilder.java is compiled):
 *   java CallGraphBuilderTest
 */
public class CallGraphBuilderTest {
    static int failures = 0;

    public static void main(String[] args) throws Exception {
        // The pure module-identity helpers — no temp dir, no javac,
        // no filesystem: run before any real-I/O case.
        testModuleIdentityHelpers();
        testListGlobsReportsVersion();
        Path base = Files.createTempDirectory("apg-java-test");
        try {
            Path proj = base.resolve("proj");
            writeFixture(proj);
            testSurfaceFromSourceRecoversDroppedDeclarations(proj);
            testDefaultPackageModuleIdentity(base);
            testSelfWalkCoversWholeBase(base);
        } finally {
            deleteRec(base);
        }
        if (failures == 0) {
            System.out.println("ALL TESTS PASSED");
        } else {
            System.out.println(failures + " TEST(S) FAILED");
            System.exit(1);
        }
    }

    // ------------------------------------------------------------------
    // Fixture: pkg.a (unchanged) is referenced from pkg.b (target).
    // ------------------------------------------------------------------
    static void writeFixture(Path root) throws Exception {        Files.createDirectories(root.resolve("pkg/a"));
        Files.createDirectories(root.resolve("pkg/b"));
        Files.createDirectories(root.resolve("pkg/c"));
        Files.writeString(root.resolve("pkg/a/A.java"), """
            package pkg.a;
            public class A {
                public A() {}
                public int leaf() { return 1; }
                public int over(int x) { return x; }
                public int over() { return 0; }
            }
            """, StandardCharsets.UTF_8);
        // C has an IMPLICIT constructor: the full scan emits an unresolved_call
        // to pkg.a.C.<init> (the default ctor is never declared), and the
        // targeted scan must reproduce that exactly.
        Files.writeString(root.resolve("pkg/a/C.java"), """
            package pkg.a;
            public class C {
                public int c() { return 2; }
            }
            """, StandardCharsets.UTF_8);
        // B is the target: it calls into the unchanged pkg.a,
        // cross-package, with explicit + implicit constructors and overloads.
        Files.writeString(root.resolve("pkg/b/B.java"), """
            package pkg.b;
            import pkg.a.A;
            import pkg.a.C;
            public class B {
                public int foo() {
                    A a = new A();
                    C c = new C();
                    return a.leaf() + c.c();
                }
                public int ov(A a) {
                    return a.over(1) + a.over();
                }
            }
            """, StandardCharsets.UTF_8);
        // CC is unchanged and CALLS the target: its edges must come from the
        // reused cache, never from the target scan.
        Files.writeString(root.resolve("pkg/c/CC.java"), """
            package pkg.c;
            import pkg.b.B;
            public class CC {
                public int bar() { return new B().foo(); }
            }
            """, StandardCharsets.UTF_8);
    }

    // ------------------------------------------------------------------
    // Fixture: three independent packages. The self-walk must claim every one
    // with no target list and no module restriction.
    // ------------------------------------------------------------------
    static void writeMultiPackageFixture(Path root) throws Exception {
        Files.createDirectories(root.resolve("pkg/one"));
        Files.createDirectories(root.resolve("pkg/two"));
        Files.createDirectories(root.resolve("pkg/three"));
        Files.writeString(root.resolve("pkg/one/One.java"), """
            package pkg.one;
            public class One {
                public int one() { return 1; }
            }
            """, StandardCharsets.UTF_8);
        // A nested class proves whole-base declaration coverage, not just
        // top-level types.
        Files.writeString(root.resolve("pkg/two/Two.java"), """
            package pkg.two;
            public class Two {
                static class Inner { int inner() { return 2; } }
                public int two() { return 3; }
            }
            """, StandardCharsets.UTF_8);
        Files.writeString(root.resolve("pkg/three/Three.java"), """
            package pkg.three;
            public class Three {
                public int three() { return 4; }
            }
            """, StandardCharsets.UTF_8);
    }

    static Path bFile(Path proj) {
        return proj.resolve("pkg/b/B.java").toAbsolutePath().normalize();
    }

    // ------------------------------------------------------------------
    // Tests
    // ------------------------------------------------------------------

    /**
     * A source javac drops from bytecode generation still
     * contributes its declaration surface — recovered from a parse-only pass,
     * so the file is never silently absent from the surface/class context.
     */
    static void testSurfaceFromSourceRecoversDroppedDeclarations(Path proj) {
        ClassSurfaceCache.FileRec rec = DeclarationSurface.surfaceFromSource(bFile(proj));
        check("surfaceFromSource recovers the dropped source's struct declarations",
            rec != null && rec.structs.contains("pkg.b.B"),
            "rec structs: " + (rec == null ? "null" : rec.structs));
        check("surfaceFromSource recovers the dropped source's class flats",
            rec != null && rec.flats.contains("pkg.b.B"),
            "rec flats: " + (rec == null ? "null" : rec.flats));
        check("surfaceFromSource records the dropped source's content hash",
            rec != null && !rec.hash.isEmpty(), "rec hash: " + (rec == null ? "null" : rec.hash));
    }

    // ------------------------------------------------------------------
    // Default-package module identity
    // ------------------------------------------------------------------

    /**
     * The extracted String helpers are pure and side-effect free (no temp dir,
     * no javac, no filesystem): the empty (default) package yields a non-empty
     * module identity; the File parent and a top-level class parent are that
     * same identity; the class fqn has no leading dot; and packaged inputs
     * (`pkg.b` / `B`) render unchanged.
     */
    static void testModuleIdentityHelpers() {
        String def = SymbolNaming.moduleIdentityFor("");
        check("default package yields a non-empty module identity",
            def != null && !def.isEmpty(), "identity: " + def);
        check("a packaged module identity passes through unchanged",
            "pkg.b".equals(SymbolNaming.moduleIdentityFor("pkg.b")),
            "got: " + SymbolNaming.moduleIdentityFor("pkg.b"));
        check("the File parent of the default package is the module identity",
            def.equals(SymbolNaming.fileParentFor("")),
            "got: " + SymbolNaming.fileParentFor(""));
        check("the File parent of a packaged input is unchanged",
            "pkg.b".equals(SymbolNaming.fileParentFor("pkg.b")),
            "got: " + SymbolNaming.fileParentFor("pkg.b"));
        check("a default-package top-level class parent is the module identity",
            def.equals(SymbolNaming.classParentFor("", "")),
            "got: " + SymbolNaming.classParentFor("", ""));
        check("a default-package top-level class fqn has no leading dot",
            SymbolNaming.classFqnFor("", "B").equals("B")
                && !SymbolNaming.classFqnFor("", "B").startsWith("."),
            "got: " + SymbolNaming.classFqnFor("", "B"));
        check("a default-package nested class keeps the enclosing class as parent",
            "Outer".equals(SymbolNaming.classParentFor("", "Outer")),
            "got: " + SymbolNaming.classParentFor("", "Outer"));
        check("packaged top-level class parent and fqn are unchanged",
            "pkg.b".equals(SymbolNaming.classParentFor("pkg.b", ""))
                && "pkg.b.B".equals(SymbolNaming.classFqnFor("pkg.b", "B")),
            "parent: " + SymbolNaming.classParentFor("pkg.b", "")
                + " fqn: " + SymbolNaming.classFqnFor("pkg.b", "B"));
        check("packaged nested class parent is unchanged",
            "pkg.a.Outer".equals(SymbolNaming.classParentFor("pkg.a", "Outer")),
            "got: " + SymbolNaming.classParentFor("pkg.a", "Outer"));
    }

    /**
     * `--list-globs` reports the frontend's own version: a plain javac
     * classes-dir compile carries no `apg-java-version.txt` resource and no
     * jar manifest `Implementation-Version`, so the stream reports the
     * non-placeholder default `0.0.0-dev`.
     */
    static void testListGlobsReportsVersion() throws Exception {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        PrintStream oldOut = System.out;
        System.setOut(new PrintStream(out, true, StandardCharsets.UTF_8));
        try {
            CallGraphBuilder.main(new String[]{"--list-globs"});
        } finally {
            System.setOut(oldOut);
        }
        String raw = out.toString(StandardCharsets.UTF_8);
        String version = str(raw, "version");
        check("--list-globs reports the non-placeholder default version 0.0.0-dev",
            "0.0.0-dev".equals(version), "records were:\n" + raw);
    }

    /**
     * E2e (CallGraphBuilderTest harness): a scratch DEFAULT-PACKAGE
     * fixture (no `package` declaration) run through the real scanner. The
     * package-less File must hang under a non-empty default-package module and
     * the top-level class must render with a module parent — never a
     * leading-dot fqn.
     *
     * The `java` Language root itself is materialised by the Rust ingestor,
     * one Language node per language that emits at least one `module` record
     * (`src/ingest.rs`: `for language in &languages`). This harness drives
     * CallGraphBuilder.main directly (no ingestor), so it pins the frontend
     * fact that makes the root exist: the non-empty default-package module
     * record. The realised `java` Language node + Module->File->Struct subtree
     * is asserted by the candidate-binary e2e in `src/main.rs`.
     */
    static void testDefaultPackageModuleIdentity(Path base) throws Exception {
        Path proj = base.resolve("proj-default-pkg");
        Files.createDirectories(proj);
        Files.writeString(proj.resolve("Widget.java"), """
            public class Widget {
                public int size() { return 1; }
            }
            """, StandardCharsets.UTF_8);
        Files.writeString(proj.resolve("Gadget.java"), """
            class Gadget {
                static class Inner { int v() { return 2; } }
            }
            """, StandardCharsets.UTF_8);
        Path widget = proj.resolve("Widget.java").toAbsolutePath().normalize();
        Path gadget = proj.resolve("Gadget.java").toAbsolutePath().normalize();

        String def = SymbolNaming.moduleIdentityFor("");
        String raw = run(proj).out;
        Set<String> recs = normalize(raw);

        check("default-package scan emits the non-empty default-package module record",
            recs.contains("module|" + def), "records were:\n" + raw);
        check("the package-less Files hang under the default-package module",
            recs.contains("file|" + widget + "|" + def + "|1|3")
                && recs.contains("file|" + gadget + "|" + def + "|1|3"),
            "records were:\n" + raw);
        check("no File record renders an empty module parent",
            !raw.contains("\"type\":\"file\",\"path\":\"" + widget + "\",\"parent\":\"\"")
                && !raw.contains("\"type\":\"file\",\"path\":\"" + gadget + "\",\"parent\":\"\""),
            "records were:\n" + raw);
        check("the top-level class parent is the default-package module",
            structFqn(recs, widget, def + ".Widget") != null, "records were:\n" + raw);
        check("no class record renders a leading-dot fqn",
            noLeadingDotStruct(raw, widget) && noLeadingDotStruct(raw, gadget),
            "records were:\n" + raw);
        check("a nested class keeps its enclosing class as parent",
            structFqn(recs, gadget, "Gadget.Inner") != null, "records were:\n" + raw);
    }

    /**
     * E2e (CallGraphBuilderTest harness): the self-walk claims the whole base.
     * A multi-package fixture scanned with NO `--targets` and NO `--module`
     * must emit facts for EVERY source package and declaration across the
     * whole tree — the frontend walks the tree itself, so no package is left
     * unscanned.
     */
    static void testSelfWalkCoversWholeBase(Path base) throws Exception {
        Path proj = base.resolve("proj-self-walk");
        writeMultiPackageFixture(proj);
        Path one = proj.resolve("pkg/one/One.java").toAbsolutePath().normalize();
        Path two = proj.resolve("pkg/two/Two.java").toAbsolutePath().normalize();
        Path three = proj.resolve("pkg/three/Three.java").toAbsolutePath().normalize();

        // No extra args: no --targets, no --module.
        String raw = run(proj).out;
        Set<String> recs = normalize(raw);

        List<String> missing = new ArrayList<>();
        for (String pkg : List.of("pkg.one", "pkg.two", "pkg.three")) {
            if (!recs.contains("module|" + SymbolNaming.moduleIdentityFor(pkg))) {
                missing.add("module " + pkg);
            }
        }
        if (!hasFile(recs, one, "pkg.one")) missing.add("file " + one);
        if (!hasFile(recs, two, "pkg.two")) missing.add("file " + two);
        if (!hasFile(recs, three, "pkg.three")) missing.add("file " + three);
        if (structFqn(recs, one, "pkg.one.One") == null) missing.add("struct pkg.one.One");
        if (structFqn(recs, two, "pkg.two.Two") == null) missing.add("struct pkg.two.Two");
        if (structFqn(recs, two, "pkg.two.Two.Inner") == null) missing.add("struct pkg.two.Two.Inner");
        if (structFqn(recs, three, "pkg.three.Three") == null) missing.add("struct pkg.three.Three");
        if (!hasFunction(recs, one, "pkg.one.One.one")) missing.add("function pkg.one.One.one");
        if (!hasFunction(recs, two, "pkg.two.Two.two")) missing.add("function pkg.two.Two.two");
        if (!hasFunction(recs, two, "pkg.two.Two.Inner.inner")) missing.add("function pkg.two.Two.Inner.inner");
        if (!hasFunction(recs, three, "pkg.three.Three.three")) missing.add("function pkg.three.Three.three");

        check("self-walk emits facts for every source package and declaration across the whole base",
            missing.isEmpty(), "missing: " + missing + "\nrecords were:\n" + raw);
    }

    // ------------------------------------------------------------------
    // Scanner invocation
    // ------------------------------------------------------------------

    static final class Result {
        final String out;
        final String err;
        Result(String out, String err) { this.out = out; this.err = err; }
    }

    static Result run(Path proj, String... extra) throws Exception {
        List<String> args = new ArrayList<>();
        args.add(proj.toString());
        args.addAll(Arrays.asList(extra));
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        ByteArrayOutputStream err = new ByteArrayOutputStream();
        PrintStream oldOut = System.out, oldErr = System.err;
        System.setOut(new PrintStream(out, true, StandardCharsets.UTF_8));
        System.setErr(new PrintStream(err, true, StandardCharsets.UTF_8));
        try {
            CallGraphBuilder.main(args.toArray(new String[0]));
        } finally {
            System.setOut(oldOut);
            System.setErr(oldErr);
        }
        return new Result(out.toString(StandardCharsets.UTF_8), err.toString(StandardCharsets.UTF_8));
    }

    // ------------------------------------------------------------------
    // Record normalization
    // ------------------------------------------------------------------

    static String str(String line, String key) {
        Matcher m = Pattern.compile("\"" + key + "\":\"((?:[^\"\\\\]|\\\\.)*)\"").matcher(line);
        if (!m.find()) return null;
        String s = m.group(1);
        return s.replace("\\\"", "\"").replace("\\\\", "\\").replace("\\n", "\n");
    }

    static String num(String line, String key) {
        Matcher m = Pattern.compile("\"" + key + "\":(-?\\d+)").matcher(line);
        return m.find() ? m.group(1) : "";
    }

    static List<String> params(String line) {
        Matcher m = Pattern.compile("\"params\":\\[(.*?)\\]").matcher(line);
        if (!m.find()) return List.of();
        String body = m.group(1).trim();
        if (body.isEmpty()) return List.of();
        List<String> out = new ArrayList<>();
        for (String p : body.split(",")) {
            String q = p.trim();
            if (q.startsWith("\"") && q.endsWith("\"") && q.length() >= 2) q = q.substring(1, q.length() - 1);
            out.add(q);
        }
        return out;
    }

    /** Turns a scanner JSONL stream into a set of id-free canonical records. */
    static Set<String> normalize(String raw) {
        Map<String, String> id2fqn = new HashMap<>();
        List<String[]> funcs = new ArrayList<>(); // parent,name,id,params-joined
        List<String[]> structs = new ArrayList<>(); // parent,name,id,path,start,end,sl,el
        List<String> files = new ArrayList<>();
        List<String> modules = new ArrayList<>();
        List<String[]> edges = new ArrayList<>(); // type,from,to
        List<String[]> unres = new ArrayList<>(); // fqn,category

        for (String line : raw.split("\n")) {
            if (line.isEmpty()) continue;
            String type = str(line, "type");
            if (type == null) continue;
            switch (type) {
                case "module" -> modules.add("module|" + str(line, "fqn"));
                case "file" -> files.add("file|" + str(line, "path") + "|" + str(line, "parent")
                        + "|" + num(line, "start_line") + "|" + num(line, "end_line"));
                case "struct" -> {
                    String id = str(line, "id");
                    String fqn = str(line, "parent") + "." + str(line, "name");
                    id2fqn.put(id, fqn);
                    structs.add(new String[]{fqn, str(line, "path"), num(line, "start"),
                            num(line, "end"), num(line, "start_line"), num(line, "end_line")});
                }
                case "function" -> funcs.add(new String[]{str(line, "parent"), str(line, "name"),
                        str(line, "id"), String.join(",", params(line)), str(line, "file"),
                        num(line, "start"), num(line, "end"), num(line, "start_line"),
                        num(line, "end_line")});
                case "contains", "calls", "uses", "unresolved_call", "unresolved_use" ->
                        edges.add(new String[]{type, str(line, "from"), str(line, "to")});
                case "unresolved" -> unres.add(new String[]{str(line, "fqn"), str(line, "category")});
                default -> { }
            }
        }
        // Function FQNs follow the ingestor's rendering: singleton -> parent.name,
        // an overloaded (parent,name) group -> parent.name(params).
        Map<String, List<String[]>> groups = new LinkedHashMap<>();
        for (String[] f : funcs) groups.computeIfAbsent(f[0] + "\u0000" + f[1], k -> new ArrayList<>()).add(f);
        Set<String> out = new TreeSet<>();
        out.addAll(modules);
        out.addAll(files);
        for (String[] s : structs) {
            out.add("struct|" + s[0] + "|" + s[1] + "|" + s[2] + "|" + s[3] + "|" + s[4] + "|" + s[5]);
        }
        for (List<String[]> g : groups.values()) {
            for (String[] f : g) {
                String fqn = g.size() == 1 ? f[0] + "." + f[1] : f[0] + "." + f[1] + "(" + f[3] + ")";
                id2fqn.put(f[2], fqn);
                out.add("function|" + fqn + "|" + f[4] + "|" + f[5] + "|" + f[6] + "|" + f[7] + "|" + f[8]
                        + "|" + f[3]);
            }
        }
        for (String[] e : edges) {
            String from = id2fqn.getOrDefault(e[1], e[1]);
            String to = id2fqn.getOrDefault(e[2], e[2]);
            out.add(e[0] + "|" + from + "|" + to);
        }
        for (String[] u : unres) out.add("unresolved|" + u[0] + "|" + u[1]);
        return out;
    }

    // ------------------------------------------------------------------
    // Helpers
    // ------------------------------------------------------------------

    static void check(String name, boolean ok, String detail) {
        if (ok) {
            System.out.println("PASS: " + name);
        } else {
            failures++;
            System.out.println("FAIL: " + name);
            System.out.println(detail);
        }
    }

    /**
     * The normalized `struct` record fqn for `path` when it renders exactly
     * `fqn` (`parent.name`), else null — the raw-scanner identity a
     * leading-dot regression would break.
     */
    static String structFqn(Set<String> recs, Path path, String fqn) {
        for (String s : recs) {
            String[] p = s.split("\\|", -1);
            if (p[0].equals("struct") && p[2].equals(path.toString()) && p[1].equals(fqn)) return p[1];
        }
        return null;
    }

    /** True when a `file` record for `path` under `parent` is present. */
    static boolean hasFile(Set<String> recs, Path path, String parent) {
        String prefix = "file|" + path + "|" + parent + "|";
        for (String s : recs) if (s.startsWith(prefix)) return true;
        return false;
    }

    /** True when a `function` record for `fqn` in `path` is present. */
    static boolean hasFunction(Set<String> recs, Path path, String fqn) {
        String prefix = "function|" + fqn + "|" + path + "|";
        for (String s : recs) if (s.startsWith(prefix)) return true;
        return false;
    }

    /** True when no `struct` record for `path` renders a leading-dot fqn. */
    static boolean noLeadingDotStruct(String raw, Path path) {
        String key = "\"type\":\"struct\"";
        for (int i = raw.indexOf(key); i >= 0; i = raw.indexOf(key, i + 1)) {
            int end = raw.indexOf('\n', i);
            String line = raw.substring(i, end < 0 ? raw.length() : end);
            if (!line.contains("\"path\":\"" + path + "\"")) continue;
            String parent = str(line, "parent");
            String name = str(line, "name");
            if (parent == null || name == null || (parent + "." + name).startsWith(".")) return false;
        }
        return true;
    }

    static void deleteRec(Path p) throws Exception {
        if (!Files.exists(p)) return;
        try (var walk = Files.walk(p)) {
            walk.sorted(Comparator.reverseOrder()).forEach(x -> {
                try { Files.deleteIfExists(x); } catch (Exception e) { /* ignore */ }
            });
        }
    }
}
