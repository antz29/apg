use std::path::Path;

/// The C++ source/header extensions the C++ frontend recognizes — the dotless
/// mirror of `cpplib.is_cpp_ext` (`src/cpplib/main.cpp`). This is the root
/// crate's single source of truth for C++ membership: [`language_of`]
/// classifies by it. Keeping one list means a changed
/// `.hxx`/`.tpp`/`.ipp`/`.c++` lands in the `cpp` target set instead of falling
/// through to `misc`, which would leave it in the impact set but in no
/// per-language list — re-emitted by neither the frontend nor the cache,
/// silently dropping its facts.
pub const CPP_EXTENSIONS: &[&str] = &[
    "cpp", "cc", "cxx", "c++", "h", "hpp", "hh", "hxx", "tpp", "ipp",
];

/// The language a checkout-relative path belongs to — the per-language
/// granularity key for the fact store.
///
/// The returned token is the **scan language id** (`go`, `java`, `rust`, `ts`,
/// `csharp`, `py`, `cpp`, `sql`, `ps`, `terraform`, `bicep`, `agent`, `md`, and
/// the bundled structural scanner's
/// `sh`, `yaml`, `json`, `toml`, `xml`, `sln`, `dockerfile`, `makefile`, `ini`,
/// `misc`) so it can be compared directly against a frontend stream's language
/// id — the incremental target set groups changed paths by exactly this token.
/// `.py`/`.pyi` therefore return `"py"`, NOT
/// `"python"` (the scan-side vocabulary is `py`: `frontend_cmd`,
/// `id_prefix_for` and the `lang_switch` record all use it).
/// The same token is the per-file/per-module label in the fact store and module
/// scaffolding (`ReuseFile.lang`, `FileFragment`), where it is only ever
/// compared against other `language_of`-derived labels, so the token rename is
/// internally consistent.
///
/// The structural mappings mirror the bundled scanner's `stream_for_path`
/// taxonomy exactly (its filename-keyed formats included), so each structural
/// stream gets its own changed-file target set — a changed-tree scan spawns
/// only the changed languages' structural streams, a first or forced scan the
/// present-file languages, and a warm-complete hit none, as
/// `should_spawn_language` decides. The
/// residual — an unknown extension, a dotfile,
/// a fixture or a binary — is the `misc` stream, matching the scanner's
/// residual, so every tracked file is graphed.
///
/// Terraform's claimed files (its simple and compound suffixes: `.tf`,
/// `.tfvars`, `.tf.json`, `.tfvars.json`, `.tofu`, `.tofu.json`, `.tftest.hcl`,
/// `.tofutest.hcl`, `.terraform.lock.hcl`) route to `terraform` and `.bicep` /
/// `.bicepparam` to `bicep`, in any letter case. Anything under a `.terraform`
/// directory — downloaded child modules, provider plugins and state — stays
/// `misc`, and a plain `.hcl` stays `misc` while a non-Terraform `.json` stays
/// `json`.
pub fn language_of(rel: &str) -> &'static str {
    // A tracked `.opencode/agents/` definition is the agent frontend's claim,
    // not the structural `md` stream's: route it to `agent` ahead of the `.md`
    // mapping so a changed definition lands in the agent stream's target set
    // and is re-emitted, instead of being reused as an unchanged md file. The
    // claimed definitions are the directory's direct regular children, so the
    // route is that prefix plus exactly one path component.
    if rel
        .strip_prefix(".opencode/agents/")
        .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
    {
        return "agent";
    }
    let path = Path::new(rel);
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    // Filename-keyed structural formats first: Dockerfile/Makefile and the
    // extension-less config dotfiles carry no (or an ambiguous) extension.
    // Mirrors `structfrontend`'s `stream_for_path`.
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    // A `.terraform` directory holds downloaded child modules, provider plugins
    // and state, never authored configuration, so every path under one stays in
    // the residual `misc` stream (in any letter case) and reaches no language
    // stream.
    if rel
        .split('/')
        .any(|seg| seg.eq_ignore_ascii_case(".terraform"))
    {
        return "misc";
    }
    // Terraform and Bicep are claim-only streams with compound suffixes
    // (`.tf.json`, `.tfvars.json`, `.terraform.lock.hcl`, …), so match the whole
    // lowercased file name ahead of the extension map: otherwise `.tf.json`
    // would fall through to `json` and `.terraform.lock.hcl` to `misc`.
    if [
        ".tf",
        ".tfvars",
        ".tf.json",
        ".tfvars.json",
        ".tofu",
        ".tofu.json",
        ".tftest.hcl",
        ".tofutest.hcl",
        ".terraform.lock.hcl",
    ]
    .iter()
    .any(|suffix| name.ends_with(suffix))
    {
        return "terraform";
    }
    if [".bicep", ".bicepparam"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
    {
        return "bicep";
    }
    if name == "cargo.lock" {
        return "toml";
    }
    if name == "package-lock.json" {
        return "json";
    }
    if name == "dockerfile" || name.starts_with("dockerfile.") || name.ends_with(".dockerfile") {
        return "dockerfile";
    }
    if name == "makefile" || name == "gnumakefile" || name.ends_with(".mk") {
        return "makefile";
    }
    if name == ".editorconfig"
        || name == ".gitconfig"
        || name == ".env"
        || name.starts_with(".env.")
    {
        return "ini";
    }
    match ext {
        "go" => "go",
        "java" => "java",
        "rs" => "rust",
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => "ts",
        // C# extensions match in any letter case (`.CSHTML`, `.Razor`), like the
        // `csharpfrontend`'s `SourceDiscovery.DiscoverFiles`.
        _ if ["cs", "csx", "cshtml", "razor"]
            .iter()
            .any(|c| ext.eq_ignore_ascii_case(c)) =>
        {
            "csharp"
        }
        "py" | "pyi" => "py",
        _ if CPP_EXTENSIONS.contains(&ext) => "cpp",
        // COBOL extensions match in any letter case (`.CBL`, `.Cpy`), like the
        // `cobolfrontend` scanner's `is_cobol_source`.
        _ if ["cob", "cbl", "cobol", "cpy"]
            .iter()
            .any(|c| ext.eq_ignore_ascii_case(c)) =>
        {
            "cobol"
        }
        "md" | "markdown" => "md",
        "sh" | "bash" | "zsh" | "ksh" => "sh",
        "yaml" | "yml" => "yaml",
        "json" => "json",
        "toml" => "toml",
        "xml" => "xml",
        // SQL in any letter case (`.SQL`); ahead of the MSBuild arm so `.sqlproj` stays `xml`.
        _ if ext.eq_ignore_ascii_case("sql") => "sql",
        // PowerShell scripts/modules/manifests in any letter case (`.PS1`).
        _ if ["ps1", "psm1", "psd1"]
            .iter()
            .any(|c| ext.eq_ignore_ascii_case(c)) =>
        {
            "ps"
        }
        // MSBuild project/property/target files, .NET config and resources are
        // XML, in any letter case (`App.CSPROJ`), like `structfrontend`'s
        // lowercasing `stream_for_path`.
        _ if [
            "csproj", "vbproj", "vcxproj", "sqlproj", "props", "targets", "config", "resx",
        ]
        .iter()
        .any(|c| ext.eq_ignore_ascii_case(c)) =>
        {
            "xml"
        }
        // Any letter case (`Legacy.SLN`), like `stream_for_path`'s lowercasing.
        _ if ext.eq_ignore_ascii_case("sln") => "sln",
        "ini" | "cfg" | "conf" | "properties" | "env" => "ini",
        _ => "misc",
    }
}

/// The frontend a build manifest claims — the additive language a changed or
/// present manifest selects beside its own [`language_of`] stream.
///
/// `go.mod`/`go.work` claim `go`, `Cargo.toml` claims `rust`, `package.json`
/// claims `ts`, and `.sln`/`.csproj` claim `csharp` while `.sqlproj` claims
/// `sql` (project extensions in any letter case). An ordinary path claims no
/// language (`None`). The manifest's own [`language_of`] stream (`toml`,
/// `json`, `sln`, `xml`, `misc`) stays selected too, so callers add this to it
/// rather than replacing it.
pub fn manifest_language(rel: &str) -> Option<&'static str> {
    let path = Path::new(rel);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match name.as_str() {
        "go.mod" | "go.work" => return Some("go"),
        "cargo.toml" => return Some("rust"),
        "package.json" => return Some("ts"),
        _ => {}
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "sln" | "csproj" => Some("csharp"),
        "sqlproj" => Some("sql"),
        _ => None,
    }
}
