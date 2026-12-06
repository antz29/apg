import com.sun.source.tree.CompilationUnitTree;
import javax.tools.*;
import java.nio.file.*;
import java.util.*;

class ScanRunner {
    /** The full-context scan: parse everything, attribute everything, emit everything. */
    static void runFullScan(List<Path> files, String prefix) throws Exception {
        // Module descriptors stay in the walked set (their `file` record is a
        // graph fact) but are attributed nowhere; every batch/total below is
        // over the attributable sources only.
        List<Path> sources = new ArrayList<>();
        List<Path> descriptors = new ArrayList<>();
        SourceDiscovery.partitionDescriptors(files, sources, descriptors);
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        var fm = compiler.getStandardFileManager(null, null, null);

        // Parse everything first (declarations are collected/emitted from the
        // parse tree; edges are resolved against attributed symbols).
        var task = JavacSupport.newTask(compiler, fm, sources);
        int total = sources.size();
        var units = new ArrayList<CompilationUnitTree>();
        int i = 0;
        for (CompilationUnitTree unit : task.parse()) {
            units.add(unit);
            i++;
            Progress.progress("Parsing", i, total, SourceDiscovery.fileBase(unit));
        }
        Progress.endProgress();

        // Attribute for exact call/type resolution. javac can crash on a few
        // files (e.g. switch-expression AssertionError on JDK 17); isolate and
        // drop those files, then re-attribute the rest so the graph keeps
        // exact edges everywhere else.
        List<Path> crashing = new ArrayList<>();
        if (!JavacSupport.tryAnalyze(task, total)) {
            System.err.println("WARNING: attribution crashed; isolating offending files...");
            crashing = JavacSupport.findCrashingFiles(compiler, fm, sources);
            System.err.println();
            System.err.println("WARNING: excluding " + crashing.size() + " files from attribution: " + crashing);
            sources.removeAll(crashing);
            System.err.println("[" + Progress.elapsed() + "] re-parsing and re-attributing " + sources.size() + " remaining files...");
            task = JavacSupport.newTask(compiler, fm, sources);
            units.clear();
            for (var unit : task.parse()) units.add(unit);
            JavacSupport.tryAnalyze(task, total);
        }

        System.err.println("[" + Progress.elapsed() + "] pass 1: assigning ids to declared classes and methods...");
        var c = new Collector(prefix);
        c.useTask(task);
        // Pass 1: assign opaque ids to every declared class and method.
        c.collectAll(units);
        System.err.println("[" + Progress.elapsed() + "] pass 2: emitting nodes and edges...");
        // Pass 2: emit node + edge records, resolving endpoints by id.
        c.emitAll(units, total);
        // The walked module descriptors: a `file` record each, byte-identical to
        // a compilation unit's, emitted from the walked set exactly once (they
        // are in no attributed batch, so no unit ever emits them).
        for (Path d : descriptors) c.emitWalkedFile(d);
        c.writer.flush();
    }
}
