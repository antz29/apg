using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Reflection;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.CSharp.Syntax;

namespace Apg.CsharpFrontend;

public static class Program
{
    public static int Main(string[] args)
    {
        // `--list-globs` reports this frontend's claimed streams as one JSON
        // object and exits without scanning.
        if (args.Length == 1 && args[0] == "--list-globs")
        {
            string version = typeof(Program).Assembly
                .GetCustomAttribute<AssemblyInformationalVersionAttribute>()?.InformationalVersion ?? "";
            // The SDK appends "+<source revision>" build metadata; report the package version only.
            int plus = version.IndexOf('+');
            if (plus >= 0) version = version.Substring(0, plus);
            Console.WriteLine(
                "{\"streams\":[{\"language\":\"csharp\",\"globs\":[\"*.cs\",\"*.csx\",\"*.cshtml\",\"*.razor\"],\"residual\":false,"
                + "\"triggers\":[\"*.sln\",\"*.csproj\"],\"version\":"
                + System.Text.Json.JsonSerializer.Serialize(version)
                + ",\"direct-child\":false}]}");
            return 0;
        }

        const string usage = "Usage: csharpfrontend <project_dir> [--id-prefix <p>] [--cache-dir <dir>] [--cache-key <key>] [exclude_globs...]";
        if (args.Length == 0 || args[0] == "-h" || args[0] == "--help")
        {
            Console.Error.WriteLine(usage);
            return 1;
        }

        string rootDir = PhysicalPath(args[0]);
        var excludePatterns = new List<string>();
        // `--id-prefix <p>` (default "n") keeps opaque ids unique across
        // frontends when a scan merges multiple languages (each frontend
        // starts its counter at `n1`).
        string idPrefix = "n";
        // `--cache-dir`/`--cache-key` locate the shared per-language artifact
        // directory. There is no target list and no module restriction: the
        // frontend self-walks the ignore-scoped base tree.
        string? cacheDir = null;
        string? cacheKey = null;

        int i = 1;
        while (i < args.Length)
        {
            if (args[i] == "--id-prefix")
            {
                i++;
                if (i < args.Length)
                {
                    idPrefix = args[i];
                }
            }
            else if (args[i] == "--cache-dir")
            {
                i++;
                if (i < args.Length)
                {
                    cacheDir = args[i];
                }
            }
            else if (args[i] == "--cache-key")
            {
                i++;
                if (i < args.Length)
                {
                    cacheKey = args[i];
                }
            }
            else if (args[i].StartsWith("--", StringComparison.Ordinal))
            {
                // A misspelled flag must fail loudly, never become an exclude pattern.
                Console.Error.WriteLine(usage);
                Console.Error.WriteLine($"unknown option {args[i]}");
                return 1;
            }
            else
            {
                excludePatterns.Add(args[i]);
            }
            i++;
        }

        // The pinned per-language artifact location is
        // `<cache-dir>/csharp/<cache-key>/` — the directory the shared
        // content-addressed fact store keys its C# units under. Create it up
        // front so the location exists and is shared across scans/worktrees.
        EnsureArtifactDir(cacheDir, cacheKey);

        try
        {
            var scanner = new Scanner(rootDir, excludePatterns, idPrefix);
            scanner.Run();
            return 0;
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"csharpfrontend error: {ex}");
            return 1;
        }
    }

    /// Resolves a path to its physical (symlink-free) form by resolving the link
    /// chain of each existing component against its prefix — a final-component
    /// `ResolveLinkTarget` alone would miss an ancestor link (macOS `/tmp` and
    /// `/var` are themselves links). A component that cannot be read or resolved
    /// keeps its lexical spelling, so a non-existent tail still yields a usable
    /// path.
    private static string PhysicalPath(string path)
    {
        var full = Path.GetFullPath(path);
        var root = Path.GetPathRoot(full);
        if (string.IsNullOrEmpty(root)) return full;
        var current = root!;
        foreach (var part in full.Substring(root.Length)
                     .Split(new[] { Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar },
                            StringSplitOptions.RemoveEmptyEntries))
        {
            current = Path.Combine(current, part);
            try
            {
                var info = new DirectoryInfo(current);
                if (info.LinkTarget != null)
                {
                    var target = info.ResolveLinkTarget(returnFinalTarget: true);
                    if (target != null) current = Path.GetFullPath(target.FullName);
                }
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or PlatformNotSupportedException)
            {
                // Unreadable/unresolvable component: keep the lexical spelling.
            }
        }
        return current;
    }

    /// Creates the pinned per-language artifact directory
    /// (`<cache-dir>/csharp/<cache-key>/`) when the hand-off supplies a store
    /// root. Roslyn resolves against a single in-process compilation, so the
    /// directory carries no compiler artifact of its own; the shared fact store
    /// keys the per-file units there.
    private static void EnsureArtifactDir(string? cacheDir, string? cacheKey)
    {
        if (string.IsNullOrEmpty(cacheDir)) return;
        try
        {
            var dir = Path.Combine(cacheDir, "csharp");
            if (!string.IsNullOrEmpty(cacheKey)) dir = Path.Combine(dir, cacheKey);
            Directory.CreateDirectory(dir);
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"Warning: could not create C# artifact dir under {cacheDir}: {ex.Message}");
        }
    }
}

/// <summary>
/// Scan orchestration and shared emission state. The pass emitters
/// (<see cref="DeclarationEmitter"/> / <see cref="EdgeEmitter"/>) take this
/// Scanner as a collaborator and use the internal accessors below for id
/// allocation, the symbol/decl maps, module registration, and unresolved
/// marking.
/// </summary>
public class Scanner
{
    private readonly string _rootDir;
    private readonly List<string> _excludePatterns;
    private readonly string _idPrefix;

    private int _nodeCounter = 0;
    private readonly object _lock = new();

    private readonly Dictionary<ISymbol, string> _symbolToId = new(SymbolEqualityComparer.Default);
    private readonly Dictionary<string, string> _declFqnToId = new();
    private readonly HashSet<string> _emittedModules = new();
    private readonly HashSet<string> _emittedUnresolved = new();

    public Scanner(string rootDir, List<string> excludePatterns, string idPrefix)
    {
        _rootDir = rootDir;
        _excludePatterns = excludePatterns;
        _idPrefix = idPrefix;
    }

    internal string NextId()
    {
        lock (_lock)
        {
            _nodeCounter++;
            return $"{_idPrefix}{_nodeCounter}";
        }
    }

    public void Run()
    {
        var discovery = new SourceDiscovery(new List<string>(), _excludePatterns);
        var files = discovery.DiscoverFiles(_rootDir).ToList();
        if (files.Count == 0)
        {
            Console.Error.WriteLine("No .cs, .csx, .cshtml or .razor files found to scan.");
            CollisionQualifier.Compute([]); // every scan replaces an earlier in-process scan's map
            return;
        }

        Console.Error.WriteLine($"Scanning {files.Count} C# source files...");

        // Project discovery: a dedicated .sln/.csproj walk under the root with
        // the same skip/scope predicate as source discovery; projects are
        // de-duplicated by full path (walk- and .sln-reached alike). An
        // unreadable .sln/.csproj warns and is skipped, never failing the scan.
        var projectPaths = new SortedSet<string>(StringComparer.Ordinal);
        var solutions = new List<string>();
        var dirs = new Stack<string>();
        dirs.Push(_rootDir);
        while (dirs.Count > 0)
        {
            var dir = dirs.Pop();
            try
            {
                foreach (var f in Directory.GetFiles(dir))
                {
                    if (discovery.IsExcluded(f, false)) continue;
                    if (f.EndsWith(".csproj", StringComparison.OrdinalIgnoreCase)) projectPaths.Add(Path.GetFullPath(f));
                    else if (f.EndsWith(".sln", StringComparison.OrdinalIgnoreCase)) solutions.Add(f);
                }
                foreach (var d in Directory.GetDirectories(dir))
                {
                    if (!discovery.IsExcluded(d, true)) dirs.Push(d);
                }
            }
            catch
            {
                // Unreadable directory: skipped, as in source discovery.
            }
        }
        // A .sln-listed project gets the walk's scope: under the root, with no
        // skipped directory between the root and it.
        var scanRoot = Path.TrimEndingDirectorySeparator(Path.GetFullPath(_rootDir));
        bool InWalkScope(string p)
        {
            var full = Path.GetFullPath(p);
            if (!full.StartsWith(scanRoot + Path.DirectorySeparatorChar, StringComparison.Ordinal) || discovery.IsExcluded(full, false)) return false;
            for (var d = Path.GetDirectoryName(full)!; d.Length > scanRoot.Length; d = Path.GetDirectoryName(d)!)
            {
                if (discovery.IsExcluded(d, true)) return false;
            }
            return true;
        }
        foreach (var sln in solutions)
        {
            try
            {
                foreach (var p in SolutionReader.Read(sln))
                {
                    if (InWalkScope(p)) projectPaths.Add(p);
                }
            }
            catch (Exception ex)
            {
                Console.Error.WriteLine($"Warning: could not read solution {sln}: {ex.Message}");
            }
        }
        var projects = new Dictionary<string, CsharpProject>(StringComparer.Ordinal);
        foreach (var path in projectPaths)
        {
            try
            {
                projects[path] = ProjectFileReader.Read(path);
            }
            catch (Exception ex)
            {
                Console.Error.WriteLine($"Warning: could not read project {path}: {ex.Message}");
            }
        }
        // The one owning project per project source file; projectless .cs and .csx have no entry.
        var owners = SourceOwnership.AssignOwners(projects.Values);

        // Loaded projects a project references (as written, relative to its
        // directory); a missing or unloaded reference is dropped.
        IEnumerable<CsharpProject> References(CsharpProject p) => p.ProjectReferences
            .Select(r => Path.GetFullPath(Path.Combine(Path.GetDirectoryName(p.Path)!, r.Replace('\\', Path.DirectorySeparatorChar))))
            .Distinct()
            .Where(projects.ContainsKey)
            .Select(r => projects[r]);

        // Project-reference (topological) order; a reference cycle is cut at
        // its back edge, so that reference is simply not a compilation reference.
        var order = new List<CsharpProject>();
        var visited = new HashSet<string>(StringComparer.Ordinal);
        void Visit(CsharpProject p)
        {
            if (!visited.Add(p.Path)) return;
            foreach (var r in References(p)) Visit(r);
            order.Add(p);
        }
        foreach (var p in projects.Values.OrderBy(p => p.Path, StringComparer.Ordinal)) Visit(p);

        // Each project compilation uses its resolved framework, package and
        // assembly references, with the carried runtime as fallback; the
        // projectless compilation and each per-script .csx compilation keep
        // the carried-runtime references. One compilation per
        // project over its discovered SourcePaths plus the Razor files it owns
        // (AssignOwners), one projectless compilation over every other .cs
        // and every unowned .cshtml/.razor file, and one per .csx script over
        // exactly that script's tree, so a script binds only its own
        // declarations (scripts sharing one compilation would merge into one
        // Script class). Each compilation covers its FULL set: the target set
        // filters emission, not resolution. A file compiled by several
        // projects emits from its owner's compilation only; every Razor file is
        // the Razor input of exactly one compilation.
        static bool IsRazor(string f) =>
            f.EndsWith(".cshtml", StringComparison.OrdinalIgnoreCase) || f.EndsWith(".razor", StringComparison.OrdinalIgnoreCase);
        var nonScripts = files.Where(f => !f.EndsWith(".csx", StringComparison.OrdinalIgnoreCase)).ToList();
        var owned = new HashSet<string>(StringComparer.Ordinal);
        var byPath = new Dictionary<string, (SyntaxTree Tree, SemanticModel Model, CompilationUnitSyntax Root)>(StringComparer.Ordinal);
        var compiled = new Dictionary<string, CSharpCompilation>(StringComparer.Ordinal);
        foreach (var p in order)
        {
            var sources = new HashSet<string>(p.SourcePaths, StringComparer.Ordinal);
            var mine = nonScripts.Where(f => IsRazor(f) ? owners.TryGetValue(f, out var ro) && ro == p : sources.Contains(f)).ToList();
            owned.UnionWith(mine);
            var version = p.LanguageVersion is { } lv && LanguageVersionFacts.TryParse(lv, out var parsed) ? parsed : LanguageVersion.Latest;
            var options = CSharpParseOptions.Default.WithLanguageVersion(version).WithPreprocessorSymbols(p.PreprocessorSymbols);
            var trees = CompilationLoader.ParseTrees(mine, out var held, options);
            // Referenced projects come first (topological order), so their entries are already Razor-carrying.
            var compilation = WithRazor(CompilationLoader.CreateProjectCompilation(p, scanRoot, trees,
                References(p).Where(r => compiled.ContainsKey(r.Path)).Select(r => compiled[r.Path]).ToList()),
                p, Path.GetDirectoryName(p.Path)!, held, trees);
            compiled[p.Path] = compilation;
            foreach (var u in CompilationLoader.BuildModels(compilation, trees))
            {
                if (owners.TryGetValue(u.Tree.FilePath, out var o) && o == p) byPath[u.Tree.FilePath] = u;
            }
        }
        var loose = nonScripts.Where(f => !owned.Contains(f)).ToList();
        var looseTrees = CompilationLoader.ParseTrees(loose, out var looseHeld);
        var looseCompilation = WithRazor(CompilationLoader.CreateCompilation(looseTrees), null, scanRoot, looseHeld, looseTrees);
        foreach (var u in CompilationLoader.BuildModels(looseCompilation, looseTrees)) byPath.TryAdd(u.Tree.FilePath, u);
        var scripts = files.Where(f => f.EndsWith(".csx", StringComparison.OrdinalIgnoreCase)).ToList();
        foreach (var t in CompilationLoader.ParseTrees(scripts, out _))
        {
            var one = new List<SyntaxTree> { t };
            foreach (var u in CompilationLoader.BuildModels(CompilationLoader.CreateCompilation(one), one)) byPath.TryAdd(u.Tree.FilePath, u);
        }

        // One semantic model per file, from its emitting compilation, joined
        // back in discovery order.
        var unitModels = files.Where(byPath.ContainsKey).Select(f => byPath[f]).ToList();

        // Collision qualification over every emitted unit, before any naming.
        CollisionQualifier.Compute(unitModels.Select(u => (u.Model, u.Root, owners.GetValueOrDefault(u.Tree.FilePath))));

        // Pass 1: Collect declarations & emit nodes.
        var declarations = new DeclarationEmitter(this);
        declarations.EmitProjectModules(solutions, projects.Values);
        foreach (var (tree, model, root) in unitModels)
        {
            declarations.EmitFileAndDeclarations(tree, model, root, emit: true,
                owner: owners.GetValueOrDefault(tree.FilePath));
        }

        // Pass 2: Semantic walk for edges (calls & uses).
        var edges = new EdgeEmitter(this);
        foreach (var (tree, model, root) in unitModels)
        {
            edges.EmitEdges(tree, model, root);
        }
    }

    /// The Razor stage for one project (or the projectless) compilation:
    /// the declaration-only trees join it, then each Razor input's full-pass
    /// tree (the tag-helper hand-off seeing the declaration-carrying
    /// compilation) replaces the declaration-only tree of the same FilePath,
    /// is added when there is none, and any unpaired declaration-only tree is
    /// removed — one generated tree per compiled Razor input. The generated
    /// trees are appended to <paramref name="trees"/>. A Razor error never
    /// fails the scan: an erroring file keeps whatever tree it produced, and
    /// a file the engine cannot read at all warns and is skipped.
    private static CSharpCompilation WithRazor(CSharpCompilation compilation, CsharpProject? project, string rootDirectory,
                                               List<string> razorFiles, List<SyntaxTree> trees)
    {
        if (razorFiles.Count == 0) return compilation;
        var engine = RazorCompiler.CreateProjectEngine(rootDirectory);
        var declarations = RazorCompiler.CompileDeclarations(engine, project, rootDirectory, razorFiles);
        compilation = compilation.AddSyntaxTrees(declarations);
        var full = new List<SyntaxTree>();
        foreach (var file in razorFiles)
        {
            try
            {
                var (tree, errors) = RazorCompiler.Compile(engine, project, rootDirectory, [file], compilation).Single();
                if (errors.Count > 0) Console.Error.WriteLine($"Warning: Razor errors in {file}: {string.Join("; ", errors)}");
                full.Add(tree);
            }
            catch (Exception ex)
            {
                Console.Error.WriteLine($"Warning: could not compile Razor file {file}: {ex.Message}");
            }
        }
        var unpaired = declarations.ToDictionary(t => t.FilePath, StringComparer.Ordinal);
        foreach (var tree in full)
        {
            compilation = unpaired.Remove(tree.FilePath, out var declaration)
                ? compilation.ReplaceSyntaxTree(declaration, tree)
                : compilation.AddSyntaxTrees(tree);
        }
        trees.AddRange(full);
        return compilation.RemoveSyntaxTrees(unpaired.Values);
    }

    /// Resolves an edge endpoint to the emitted symbol's opaque id. A shared
    /// file's declaration seen from any compiling project maps by its
    /// declaration site to the one emitted instance — the owning project's — so
    /// every project's references land on one identity. Returns false for a
    /// foreign symbol (external/stdlib), which becomes an unresolved edge.
    internal bool TryResolveEndpoint(ISymbol symbol, out string endpoint)
    {
        // A constructed generic member maps to its definition.
        symbol = symbol.OriginalDefinition;
        for (int attempt = 0; attempt < 2; attempt++)
        {
            if (_symbolToId.TryGetValue(symbol, out var id))
            {
                endpoint = id;
                return true;
            }
            if (attempt == 1 || symbol.DeclaringSyntaxReferences.IsEmpty) break;

            // A symbol seen through another compilation (a project reference,
            // retargeted or not, or another project's copy of a shared file)
            // is a different instance: map it back by its declaration site —
            // text offsets, so independent of the compilation that parsed it.
            int known = _symbolToId.Count;
            if (_declSitesCount != known)
            {
                _declSites.Clear();
                foreach (var s in _symbolToId.Keys)
                {
                    foreach (var r in s.DeclaringSyntaxReferences)
                        _declSites.TryAdd((r.SyntaxTree.FilePath, r.Span.Start, s.Kind, s.MetadataName), s);
                }
                _declSitesCount = known;
            }
            ISymbol? owner = null;
            foreach (var r in symbol.DeclaringSyntaxReferences)
            {
                if (_declSites.TryGetValue((r.SyntaxTree.FilePath, r.Span.Start, symbol.Kind, symbol.MetadataName), out owner)) break;
            }
            if (owner == null) break;
            symbol = owner;
        }
        endpoint = "";
        return false;
    }

    // Declaration-site index (path, start, kind, metadata name) -> the emitted
    // symbol, rebuilt lazily when the emitted set has grown.
    private readonly Dictionary<(string, int, SymbolKind, string), ISymbol> _declSites = new();
    private int _declSitesCount = -1;

    // Shared emission state the pass emitters read/write (the emitters hold
    // this Scanner as a collaborator; the maps stay here so id allocation and
    // the emitted sets remain single-sourced).
    internal Dictionary<ISymbol, string> SymbolToId => _symbolToId;
    internal Dictionary<string, string> DeclFqnToId => _declFqnToId;
    internal HashSet<string> EmittedModules => _emittedModules;
    internal HashSet<string> EmittedUnresolved => _emittedUnresolved;
}
