using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Reflection;

namespace Apg.SqlFrontend
{
    public static class Program
    {
        // Writes only through Console.Out/Console.Error (read at call time), so tests can call Main in-process.
        public static int Main(string[] args)
        {
            const string usage = "Usage: sqlfrontend <project_dir> [--id-prefix <p>] [--cache-dir <dir>] [--cache-key <key>] [exclude_globs...]";
            // Stream declaration query: print and exit without scanning.
            if (args.Length == 1 && args[0] == "--list-globs")
            {
                string version = typeof(Program).Assembly
                    .GetCustomAttribute<AssemblyInformationalVersionAttribute>()?.InformationalVersion ?? "";
                // The SDK appends "+<source revision>" build metadata; report the package version only.
                int plus = version.IndexOf('+');
                if (plus >= 0) version = version.Substring(0, plus);
                Console.Out.WriteLine(
                    "{\"streams\":[{\"language\":\"sql\",\"globs\":[\"*.sql\"],\"residual\":false,"
                    + "\"triggers\":[\"*.sqlproj\"],\"version\":"
                    + System.Text.Json.JsonSerializer.Serialize(version)
                    + ",\"direct-child\":false}]}");
                return 0;
            }
            if (args.Length == 0 || args[0] == "-h" || args[0] == "--help")
            {
                Console.Error.WriteLine(usage);
                return 1;
            }

            string rootDir = Path.TrimEndingDirectorySeparator(Path.GetFullPath(args[0])).Replace('\\', '/');
            var excludePatterns = new List<string>();
            string idPrefix = "n";

            int i = 1;
            while (i < args.Length)
            {
                string a = args[i];
                if (a == "--id-prefix" || a == "--cache-dir" || a == "--cache-key")
                {
                    i++;
                    if (i < args.Length && a == "--id-prefix") idPrefix = args[i];
                    // --cache-dir / --cache-key: accepted for the spawn contract, unused (no per-language artifacts).
                }
                else if (a.StartsWith("--", StringComparison.Ordinal))
                {
                    // A misspelled flag must fail loudly, never become an exclude pattern.
                    Console.Error.WriteLine(usage);
                    Console.Error.WriteLine($"unknown option {a}");
                    return 1;
                }
                else
                {
                    excludePatterns.Add(a);
                }
                i++;
            }

            // No target list is handed in: self-walk the base tree for .sql sources and .sqlproj
            // membership, pruning the ignore paths the core appends as trailing bare excludes.
            List<string> targets = new List<string>();
            var pending = new Stack<string>();
            pending.Push(rootDir);
            while (pending.Count > 0)
            {
                string[] entries;
                try { entries = Directory.GetFileSystemEntries(pending.Pop()); }
                catch (Exception ex) when (ex is IOException || ex is UnauthorizedAccessException) { continue; }
                foreach (var entry in entries)
                {
                    string full = entry.Replace('\\', '/');
                    if (excludePatterns.Any(p => full.Contains(p, StringComparison.OrdinalIgnoreCase))) continue;
                    string name = Path.GetFileName(entry);
                    if (Directory.Exists(entry))
                    {
                        // Same directory prune as the C# frontend's SourceDiscovery.
                        if (!(name.StartsWith('.') || name == "bin" || name == "obj" || name == "node_modules"))
                            pending.Push(entry);
                        continue;
                    }
                    string ext = Path.GetExtension(entry);
                    if (ext.Equals(".sql", StringComparison.OrdinalIgnoreCase) || ext.Equals(".sqlproj", StringComparison.OrdinalIgnoreCase))
                        targets.Add(full);
                }
            }
            if (targets.Count == 0) return 0;

            try
            {
                SchemaEmitter.Run(rootDir, targets, Array.Empty<string>(), excludePatterns, idPrefix, Console.Out, Console.Error);
                return 0;
            }
            catch (Exception ex)
            {
                Console.Error.WriteLine($"sqlfrontend error: {ex}");
                return 1;
            }
        }
    }
}
