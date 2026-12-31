import java.nio.file.*;
import java.util.*;
public class CallGraphBuilder {
    public static void main(String[] args) throws Exception {
        // `--list-globs` (that single flag, no directory) declares the frontend's
        // full claim for the scan driver: one code stream, `*.java`, no residual,
        // no trigger paths, its own package version, `*` spanning `/`.
        if (args.length == 1 && args[0].equals("--list-globs")) {
            Package pkg = CallGraphBuilder.class.getPackage();
            String impl = pkg == null ? null : pkg.getImplementationVersion();
            String version = impl == null ? "" : impl;
            if (version.isEmpty()) {
                try (java.io.InputStream in = CallGraphBuilder.class.getResourceAsStream("/apg-java-version.txt")) {
                    if (in != null) {
                        version = new String(in.readAllBytes(), java.nio.charset.StandardCharsets.UTF_8).trim();
                    }
                }
            }
            if (version.isEmpty()) version = "0.0.0-dev";
            System.out.println(
                    "{\"streams\":[{\"language\":\"java\",\"globs\":[\"*.java\"],\"residual\":false,"
                            + "\"triggers\":[],\"version\":\"" + JsonlWriter.jstr(version)
                            + "\",\"direct-child\":false}]}");
            return;
        }
        Path dir = Paths.get(args[0]);
        // `--id-prefix <p>` (default "n") keeps opaque ids unique across
        // frontends when a scan merges multiple languages; the core's
        // `--cache-dir <dir>` hand-off is consumed but the Java frontend no
        // longer persists a cache. The trailing bare args are the caller's
        // ignore paths — never a target list or a module root: the frontend
        // self-walks the whole base tree.
        String idPrefix = "n";
        List<String> excludePaths = new ArrayList<>();
        for (int i = 1; i < args.length; i++) {
            if (args[i].equals("--id-prefix") && i + 1 < args.length) {
                idPrefix = args[i + 1];
                i++;
            } else if (args[i].equals("--cache-dir") && i + 1 < args.length) {
                i++;
            } else {
                excludePaths.add(args[i]);
            }
        }
        String prefix = idPrefix;

        List<Path> files = SourceDiscovery.collect(dir, excludePaths);
        // An empty source set is a clean no-op: no records, exit 0, rather
        // than letting javac fail the scan with "no source files".
        if (files.isEmpty()) {
            return;
        }

        // The self-walk's file set is the whole emission scope.
        ScanRunner.runFullScan(files, prefix);
    }
}
