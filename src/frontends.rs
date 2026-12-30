//! Scanner frontend discovery, command lines, and spawning.
//!
//! A cohesive single-responsibility module: the command lines, the spawn argv,
//! and the emitted graph.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::classify;
use crate::logging::{Log, tail_of};

/// Directory holding the built scanner frontends. Resolution order:
/// 1. `APG_FRONTEND_DIR` env override.
/// 2. Relative to the running executable: `<exe_dir>/frontends` (dev,
///    `target/<profile>/frontends`) or `<exe_dir>/../libexec/frontends`
///    (brew Cellar layout).
/// 3. `None` — fall back to the compile-time baked paths.
pub fn frontend_dir() -> Option<PathBuf> {
    if let Ok(d) = std::env::var("APG_FRONTEND_DIR") {
        let p = PathBuf::from(d);
        if p.is_dir() {
            return Some(p);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [
        dir.join("frontends"),
        dir.join("..").join("libexec").join("frontends"),
    ]
    .into_iter()
    .find(|c| c.is_dir())
}

/// The bundled structural scanner's stream ids, in canonical order: Markdown
/// plus the per-format structural streams and the residual `misc`. ONE
/// `structfrontend` binary serves all of them; the driver injects one
/// `lang_switch` per id and spawns one tool-less stream per id (the
/// per-stream `--stream <id>` selector). They are NOT extension-detectable —
/// `misc` has no extension and `md` alone is not the bundle — so the driver
/// enumerates them whenever `structfrontend` is installed.
pub const STRUCTURAL_LANGUAGES: &[&str] = &[
    "md",
    "sh",
    "yaml",
    "json",
    "toml",
    "xml",
    "dockerfile",
    "makefile",
    "ini",
    "sln",
    "misc",
];

pub fn available_languages() -> Vec<String> {
    if let Some(dir) = frontend_dir() {
        let mut langs = Vec::new();
        if dir.join("cppfrontend").exists() {
            langs.push("cpp".into());
        }
        if dir.join("gofrontend").exists() {
            langs.push("go".into());
        }
        if dir.join("rustfrontend").exists() {
            langs.push("rust".into());
        }
        if dir.join("csharpfrontend").exists() || dir.join("csharpfrontend.exe").exists() {
            langs.push("csharp".into());
        }
        if dir.join("structfrontend").exists() {
            // The bundled structural scanner: one binary serving the `md` stream
            // plus every per-format structural stream and the residual `misc`,
            // listed in canonical order.
            langs.extend(STRUCTURAL_LANGUAGES.iter().map(|s| s.to_string()));
        }
        if dir.join("pyfrontend").exists() {
            langs.push("py".into());
        }
        if dir.join("cobolfrontend").exists() {
            langs.push("cobol".into());
        }
        if dir.join("sqlfrontend").exists() || dir.join("sqlfrontend.exe").exists() {
            langs.push("sql".into());
        }
        if dir.join("psfrontend").exists() {
            langs.push("ps".into());
        }
        if dir.join("terraformfrontend").exists() {
            langs.push("terraform".into());
        }
        if dir.join("bicepfrontend").exists() {
            langs.push("bicep".into());
        }
        if dir.join("java-classes").is_dir() {
            langs.push("java".into());
        }
        if dir.join("tsfrontend").is_dir() {
            // One unified JS/TS frontend artifact, one scan id (`ts`): it claims
            // `.ts/.tsx/.mts/.cts/.js/.jsx/.mjs/.cjs`, so a JS-only repo scans
            // under `ts` with no separate JS frontend install and no second
            // `js` stream to double-root declarations.
            langs.push("ts".into());
        }
        if dir.join("agentfrontend").exists() {
            // The agent-definition frontend claims the hidden `.opencode/agents/`
            // directory, which the extension detectors never descend into, so
            // its id is enumerated whenever its artifact is staged.
            langs.push("agent".into());
        }
        if !langs.is_empty() {
            return langs;
        }
    }
    option_env!("APG_LANGUAGES")
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// Full command for the scanner frontend of `language`. When a runtime
/// frontend dir is present its artifacts win; otherwise the compile-time baked
/// paths (dev `cargo run`). `None` if no frontend for that language exists.
pub fn frontend_cmd(language: &str) -> Option<String> {
    if let Some(dir) = frontend_dir() {
        match language {
            "cpp" if dir.join("cppfrontend").exists() => {
                return Some(dir.join("cppfrontend").display().to_string());
            }
            "go" if dir.join("gofrontend").exists() => {
                return Some(dir.join("gofrontend").display().to_string());
            }
            "rust" if dir.join("rustfrontend").exists() => {
                return Some(dir.join("rustfrontend").display().to_string());
            }
            "md" | "sh" | "yaml" | "json" | "toml" | "xml" | "dockerfile" | "makefile" | "ini"
            | "sln" | "misc"
                if dir.join("structfrontend").exists() =>
            {
                // ONE binary serves every structural stream id. `frontend_cmd`
                // returns ONLY the command line: the per-stream `--stream <id>`
                // selector is appended at spawn time by `spawn_frontend`, the
                // single owner of that flag.
                return Some(dir.join("structfrontend").display().to_string());
            }
            "py" if dir.join("pyfrontend").exists() => {
                return Some(dir.join("pyfrontend").display().to_string());
            }
            "cobol" if dir.join("cobolfrontend").exists() => {
                return Some(dir.join("cobolfrontend").display().to_string());
            }
            "csharp"
                if dir.join("csharpfrontend").exists()
                    || dir.join("csharpfrontend.exe").exists() =>
            {
                let bin = if dir.join("csharpfrontend").exists() {
                    dir.join("csharpfrontend")
                } else {
                    dir.join("csharpfrontend.exe")
                };
                return Some(bin.display().to_string());
            }
            "sql" if dir.join("sqlfrontend").exists() || dir.join("sqlfrontend.exe").exists() => {
                let bin = if dir.join("sqlfrontend").exists() {
                    dir.join("sqlfrontend")
                } else {
                    dir.join("sqlfrontend.exe")
                };
                return Some(bin.display().to_string());
            }
            "ps" if dir.join("psfrontend").exists() => {
                return Some(dir.join("psfrontend").display().to_string());
            }
            "terraform" if dir.join("terraformfrontend").exists() => {
                return Some(dir.join("terraformfrontend").display().to_string());
            }
            "bicep" if dir.join("bicepfrontend").exists() => {
                return Some(dir.join("bicepfrontend").display().to_string());
            }
            "java" if dir.join("java-classes").is_dir() => {
                let classes = dir.join("java-classes");
                return Some(format!(
                    "java -Xmx5g -cp {} CallGraphBuilder",
                    classes.display()
                ));
            }
            "ts" | "js" if dir.join("tsfrontend").is_dir() => {
                return Some(format!(
                    "node {}",
                    dir.join("tsfrontend").join("scanner.mjs").display()
                ));
            }
            "agent" if dir.join("agentfrontend").exists() => {
                return Some(dir.join("agentfrontend").display().to_string());
            }
            _ => {}
        }
    }
    let baked = match language {
        "cpp" => option_env!("APG_FRONTEND_CPP"),
        "go" => option_env!("APG_FRONTEND_GO"),
        "rust" => option_env!("APG_FRONTEND_RUST"),
        // The bundled structural scanner serves every structural stream id from
        // one baked artifact (`build.rs` stages `structfrontend`).
        "md" | "sh" | "yaml" | "json" | "toml" | "xml" | "dockerfile" | "makefile" | "ini"
        | "sln" | "misc" => option_env!("APG_FRONTEND_STRUCT"),
        "py" => option_env!("APG_FRONTEND_PY"),
        "cobol" => option_env!("APG_FRONTEND_COBOL"),
        "csharp" => option_env!("APG_FRONTEND_CSHARP"),
        "sql" => option_env!("APG_FRONTEND_SQL"),
        "ps" => option_env!("APG_FRONTEND_PS"),
        "terraform" => option_env!("APG_FRONTEND_TERRAFORM"),
        "bicep" => option_env!("APG_FRONTEND_BICEP"),
        "java" => option_env!("APG_FRONTEND_JAVA"),
        // One built artifact, two ids: `js`-only repos run the same unified
        // JS/TS frontend under the `js` id.
        "ts" | "js" => option_env!("APG_FRONTEND_TS"),
        // The agent-definition frontend is its own artifact (`build.rs` stages
        // `agentfrontend`).
        "agent" => option_env!("APG_FRONTEND_AGENT"),
        _ => None,
    };
    baked.map(|s| match language {
        // The baked ts/js artifact is a non-executable `.mjs` script; the
        // runtime arm above yields `node <path>`, so the baked arm does too.
        "ts" | "js" => format!("node {s}"),
        _ => s.to_string(),
    })
}

/// One claim stream a frontend declares through `--list-globs`: its scan
/// language id, whether it is the structural residual `*` stream, and its
/// simple lower-case globs over the repo-relative path, plus the trigger paths
/// whose change re-targets the stream, the scanner's package version, and the
/// optional direct-child glob flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredStream {
    /// The stream's scan language id (a code language, `agent`, or a structural
    /// format id such as `md`/`misc`).
    pub language: String,
    /// True only for the structural residual `misc` stream (`globs: ["*"]`).
    pub residual: bool,
    /// The declared globs, in the frontend's declared order.
    pub globs: Vec<String>,
    /// Trigger paths (repo-relative) whose change re-targets this stream.
    pub triggers: Vec<String>,
    /// The scanner's own package version.
    pub version: String,
    /// True when `*` matches a single path segment and never `/`.
    pub direct_child: bool,
}

/// The claim a base-set file's highest-precedence matching owner holds: a code
/// frontend, then the agent frontend, then an explicit structural format, then
/// the structural residual `*`, resolved through [`claiming_stream`]. The core
/// stays silent for the first three and warns for the last two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimOwner {
    /// A non-residual, non-`agent` stream (a code language) claims the path.
    Code,
    /// The agent-definition frontend's stream claims the path.
    Agent,
    /// An explicit structural format stream (`residual: false`) claims the path.
    Structural,
    /// Only the structural residual `*` stream matches.
    Residual,
    /// No installed stream's globs match.
    Unclaimed,
}

impl ClaimOwner {
    /// The claim class of `stream`'s declared claim: a residual stream claims
    /// only unmatched paths, the agent frontend is its own class, an explicit
    /// structural format its own, and every other stream is code.
    pub fn of_stream(stream: &DeclaredStream) -> ClaimOwner {
        if stream.residual {
            ClaimOwner::Residual
        } else if stream.language == "agent" {
            ClaimOwner::Agent
        } else if classify::is_structural_language(&stream.language) {
            ClaimOwner::Structural
        } else {
            ClaimOwner::Code
        }
    }

    /// True when the owner claims the path explicitly (a code frontend, the
    /// agent frontend, or an explicit structural format), so no warning is due;
    /// false for the wildcard-only and unclaimed leftovers the core warns about.
    pub fn is_silent(self) -> bool {
        matches!(
            self,
            ClaimOwner::Code | ClaimOwner::Agent | ClaimOwner::Structural
        )
    }
}

/// Parse one declared stream object from a frontend's `--list-globs` JSON:
/// `language` (required), `globs`, `residual`, `triggers`, `version` and
/// `direct-child`, with absent fields defaulting to empty/false. Pure — no I/O.
pub fn parse_declared_stream(stream: &serde_json::Value) -> Option<DeclaredStream> {
    let language = stream.get("language").and_then(|v| v.as_str())?;
    let residual = stream
        .get("residual")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let globs = stream
        .get("globs")
        .and_then(|v| v.as_array())
        .map(|globs| {
            globs
                .iter()
                .filter_map(|glob| glob.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let triggers = stream
        .get("triggers")
        .and_then(|v| v.as_array())
        .map(|triggers| {
            triggers
                .iter()
                .filter_map(|trigger| trigger.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let version = stream
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let direct_child = stream
        .get("direct-child")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Some(DeclaredStream {
        language: language.to_string(),
        residual,
        globs,
        triggers,
        version,
        direct_child,
    })
}

/// Enumerate every installed frontend's declared claim by spawning it once with
/// `--list-globs` and parsing the `{"streams":[...]}` JSON it prints. One
/// command is spawned per distinct artifact (the structural scanner's eleven
/// stream ids and the unified ts/js ids share one command), so an installed
/// frontend and its declaration are enumerated together. A frontend whose
/// artifact is absent — or whose spawn or JSON parse fails — is skipped, never
/// failed: the classification is a warning aid, not a scan gate.
pub fn declared_streams() -> Vec<DeclaredStream> {
    let mut streams = Vec::new();
    let mut spawned: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for language in available_languages() {
        let Some(cmd) = frontend_cmd(&language) else {
            continue;
        };
        if !spawned.insert(cmd.clone()) {
            continue;
        }
        // `frontend_cmd` returns a full command line (e.g. "node <scanner.mjs>"
        // or the java wrapper); split it into argv exactly as the scan spawns it.
        let mut parts = cmd.split_whitespace();
        let Some(program) = parts.next() else {
            continue;
        };
        let Ok(output) = Command::new(program)
            .args(parts)
            .arg("--list-globs")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let Ok(json) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
            continue;
        };
        let Some(declared) = json.get("streams").and_then(|v| v.as_array()) else {
            continue;
        };
        for stream in declared {
            if let Some(parsed) = parse_declared_stream(stream) {
                streams.push(parsed);
            }
        }
    }
    streams
}

/// Validate the claims enumerated from every installed frontend's `--list-globs`
/// declarations. A duplicate `language` id declared by two streams is refused
/// with `Err`, naming the duplicated id and both declarations. Overlapping
/// explicit claims — two non-residual streams whose globs can match the same
/// path (case-insensitively, honouring each stream's `direct-child` flag) — are
/// never a silent double claim: each conflicting pair is returned as a visible
/// report line in `Ok`. Residual claims are excluded from overlap reporting
/// because the residual claims only unmatched paths. Pure — no I/O.
pub fn validate_claims(streams: &[DeclaredStream]) -> Result<Vec<String>, String> {
    let mut seen: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for (index, stream) in streams.iter().enumerate() {
        if let Some(previous) = seen.insert(stream.language.as_str(), index) {
            let first = &streams[previous];
            return Err(format!(
                "duplicate language id `{}` declared by two scanners (declaration #{} globs {:?} version {:?}, declaration #{} globs {:?} version {:?})",
                stream.language,
                previous + 1,
                first.globs,
                first.version,
                index + 1,
                stream.globs,
                stream.version,
            ));
        }
    }

    // Whether two claim globs can both match some path, by a product-NFA
    // reachability over positions in the two globs (literals, `?` any char,
    // `*` any run; `direct-child` bars `/` from a `*` run).
    fn globs_overlap(a: &str, direct_a: bool, b: &str, direct_b: bool) -> bool {
        let a: Vec<char> = a.to_ascii_lowercase().chars().collect();
        let b: Vec<char> = b.to_ascii_lowercase().chars().collect();
        let mut alphabet: Vec<char> = Vec::new();
        for c in a.iter().chain(b.iter()) {
            if *c != '*' && *c != '?' && !alphabet.contains(c) {
                alphabet.push(*c);
            }
        }
        // One representative "any other character" so `?` and `*` can pair up
        // on a character neither glob names.
        let mut other = char::from_u32(1).expect("U+0001 is a char");
        while alphabet.contains(&other) {
            let next = other as u32 + 1;
            other = char::from_u32(next).unwrap_or('\u{10fffe}');
        }
        alphabet.push(other);

        let advance = |pattern: &[char], i: usize, c: char, direct: bool| -> Vec<usize> {
            if i >= pattern.len() {
                return Vec::new();
            }
            match pattern[i] {
                '*' if !(direct && c == '/') => vec![i],
                '?' => vec![i + 1],
                pc if pc == c => vec![i + 1],
                _ => Vec::new(),
            }
        };

        let mut visited = std::collections::BTreeSet::new();
        let mut stack = vec![(0usize, 0usize)];
        while let Some((i, j)) = stack.pop() {
            if !visited.insert((i, j)) {
                continue;
            }
            if i == a.len() && j == b.len() {
                return true;
            }
            if i < a.len() && a[i] == '*' {
                stack.push((i + 1, j));
            }
            if j < b.len() && b[j] == '*' {
                stack.push((i, j + 1));
            }
            for &c in &alphabet {
                let next_a = advance(&a, i, c, direct_a);
                if next_a.is_empty() {
                    continue;
                }
                let next_b = advance(&b, j, c, direct_b);
                for &ni in &next_a {
                    for &nj in &next_b {
                        stack.push((ni, nj));
                    }
                }
            }
        }
        false
    }

    let mut reports = Vec::new();
    for (index, stream) in streams.iter().enumerate() {
        if stream.residual {
            continue;
        }
        for other in streams.iter().skip(index + 1).filter(|s| !s.residual) {
            let conflict = stream.globs.iter().find_map(|glob| {
                other
                    .globs
                    .iter()
                    .find(|other_glob| {
                        globs_overlap(glob, stream.direct_child, other_glob, other.direct_child)
                    })
                    .map(|other_glob| (glob, other_glob))
            });
            if let Some((glob, other_glob)) = conflict {
                reports.push(format!(
                    "overlapping explicit claims: `{}` (glob `{glob}`) and `{}` (glob `{other_glob}`) both match a path",
                    stream.language, other.language
                ));
            }
        }
    }
    Ok(reports)
}

/// Classify the claim `streams` hold over a repo-relative base-set path at the
/// code > agent > explicit-structural > residual precedence by resolving the
/// winning stream through [`claiming_stream`], so the residual claims only
/// unmatched paths and each stream's `direct_child` flag is honoured.
pub fn claim_owner(path: &str, streams: &[DeclaredStream]) -> ClaimOwner {
    match claiming_stream(path, streams) {
        None => ClaimOwner::Unclaimed,
        Some(stream) => ClaimOwner::of_stream(stream),
    }
}

/// A claim set with its globs lowercased once: resolving many paths against
/// the same claims does not re-lowercase every glob per path.
pub(crate) struct ClaimIndex<'a> {
    streams: &'a [DeclaredStream],
    globs: Vec<Vec<String>>,
    classes: Vec<u8>,
}

impl<'a> ClaimIndex<'a> {
    pub(crate) fn new(streams: &'a [DeclaredStream]) -> Self {
        ClaimIndex {
            streams,
            globs: streams
                .iter()
                .map(|stream| {
                    stream
                        .globs
                        .iter()
                        .map(|glob| glob.to_ascii_lowercase())
                        .collect()
                })
                .collect(),
            classes: streams
                .iter()
                .map(|stream| {
                    if stream.language == "agent" {
                        1
                    } else if classify::is_structural_language(&stream.language) {
                        2
                    } else {
                        0
                    }
                })
                .collect(),
        }
    }

    fn matches(&self, index: usize, path_lower: &str) -> bool {
        let stream = &self.streams[index];
        self.globs[index]
            .iter()
            .any(|glob| classify::matches_claim_glob(glob, path_lower, stream.direct_child))
    }

    pub(crate) fn claiming_stream(&self, path: &str) -> Option<&'a DeclaredStream> {
        let path_lower = path.to_ascii_lowercase();
        self.claiming_stream_lower(&path_lower)
    }

    pub(crate) fn claiming_stream_lower(&self, path_lower: &str) -> Option<&'a DeclaredStream> {
        self.streams
            .iter()
            .enumerate()
            .filter(|(index, stream)| !stream.residual && self.matches(*index, path_lower))
            .min_by_key(|(index, _)| self.classes[*index])
            .map(|(_, stream)| stream)
            .or_else(|| {
                self.streams
                    .iter()
                    .enumerate()
                    .find(|(index, stream)| stream.residual && self.matches(*index, path_lower))
                    .map(|(_, stream)| stream)
            })
    }
}

/// Resolve a repo-relative path to its owning declared stream at the
/// code > agent > explicit-structural > residual precedence: the residual
/// stream claims only paths no explicit stream matches, and each stream's
/// claim globs match case-insensitively honouring its `direct_child` flag
/// ([`classify::matches_claim_glob`]). Within one precedence class the
/// earliest matching stream in `streams` order wins. Pure — no I/O.
pub fn claiming_stream<'a>(
    path: &str,
    streams: &'a [DeclaredStream],
) -> Option<&'a DeclaredStream> {
    ClaimIndex::new(streams).claiming_stream(path)
}

/// Short, language-specific opaque-id prefix (`--id-prefix`) so ids stay
/// globally unique when a scan merges multiple frontend streams (each starts
/// its counter at `n1`). Single-language scans pass no prefix; the frontends
/// default to `n`.
pub fn id_prefix_for(language: &str) -> &'static str {
    match language {
        "go" => "g",
        "java" => "j",
        "cpp" => "c",
        "rust" => "r",
        "ts" => "t",
        "js" => "js",
        "csharp" => "cs",
        "md" => "md",
        // The bundled structural scanner's per-format streams each get a
        // distinct short prefix (one spawn per stream, each restarting its
        // opaque-id counter at `n1`), so merged structural streams cannot
        // collide opaque ids.
        "sh" => "sh",
        "yaml" => "ya",
        "json" => "jn",
        "toml" => "tm",
        "xml" => "xm",
        "dockerfile" => "df",
        "makefile" => "mk",
        "ini" => "ini",
        "sln" => "sl",
        "misc" => "mi",
        "py" => "py",
        "cobol" => "cb",
        "sql" => "sq",
        "ps" => "ps",
        // The agent-definition frontend's stream keeps its own prefix, distinct
        // from `x` (the unknown-id fallback) so a merged agent stream cannot
        // collide opaque ids.
        "agent" => "ag",
        // Terraform and Bicep each get a distinct prefix, distinct from every
        // other language's and from `x` (the unknown-id fallback), so a merged
        // `--language terraform,bicep` scan cannot collide opaque ids.
        "terraform" => "tf",
        "bicep" => "bp",
        _ => "x",
    }
}

/// The installed-scanner-artifact bucket a **claim stream id** belongs to.
///
/// A claim stream id is the `language` a scanner declares through `--list-globs`
/// (the [`DeclaredStream`]'s language). The unified JS/TS scanner artifact
/// serves two stream ids (`ts` and `js`, `frontend_cmd` maps both to the same
/// `tsfrontend`), so a `js` claim buckets to `"ts"`, the artifact's canonical
/// id. Every other claim stream id names its own stream and is its own bucket:
/// the bundled structural scanner's per-format ids (`md`, `sh`, …, `misc`) are
/// distinct claims selected per spawn by `--stream <id>`, so they do not
/// collapse to their shared artifact.
///
/// This is the bucket the per-language spawn verdict
/// ([`should_spawn_language`]) compares: compare buckets, never raw stream ids,
/// so a `js` stream and a `ts` target name the same installed scanner.
pub fn language_bucket(claim_stream: &str) -> &str {
    match claim_stream {
        "js" => "ts",
        other => other,
    }
}

/// The per-stream frontend spawn verdict.
///
/// A claim stream spawns exactly when its installed-artifact bucket
/// ([`language_bucket`]) is in the per-stream target set the scan driver
/// selected. A stream outside the target set is unchanged and skipped. Pure —
/// no filesystem, git or database access.
pub fn should_spawn_language(
    claim_stream: &str,
    target_languages: &std::collections::BTreeSet<String>,
) -> bool {
    let bucket = language_bucket(claim_stream);
    target_languages
        .iter()
        .any(|target| language_bucket(target) == bucket)
}

/// The ceiling on how many frontends one pooled batch spawns concurrently:
/// frontend spawns are CPU- and I/O-heavy, so the pool is bounded rather than
/// sized to a many-language repo's full install set.
pub const FRONTEND_POOL_MAX: usize = 4;

/// The machine-derived pool bound: `available_parallelism` clamped into
/// `1..=FRONTEND_POOL_MAX`, falling back to `1` when the platform reports no
/// parallelism. Never zero, so a batch always makes progress.
fn derived_frontend_pool_bound() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, FRONTEND_POOL_MAX)
}

/// The frontend pool's concurrency bound from the raw `APG_FRONTEND_POOL`
/// override value — passed in, never read here, so the unit tier can drive it
/// without touching the process environment. Three arms:
///
/// * absent (`None`) — [`derived_frontend_pool_bound`];
/// * non-numeric, empty or non-positive (`0`, `-3`, `abc`) — that same derived
///   bound, never a panic and never a zero bound;
/// * a positive number — clamped into `1..=FRONTEND_POOL_MAX`.
pub fn frontend_pool_bound(override_value: Option<&str>) -> usize {
    match override_value.map(str::trim).map(str::parse::<u64>) {
        Some(Ok(n)) if n > 0 => n.min(FRONTEND_POOL_MAX as u64) as usize,
        _ => derived_frontend_pool_bound(),
    }
}

/// [`frontend_pool_bound`] from the process environment:
/// `APG_FRONTEND_POOL` when set, the derived bound otherwise. The policy's
/// only environment read.
pub fn frontend_pool_bound_from_env() -> usize {
    frontend_pool_bound(std::env::var("APG_FRONTEND_POOL").ok().as_deref())
}

/// The ordered frontend batches for a pool of `bound` concurrent spawns: every
/// language appears exactly once, in `languages` source order, and no batch
/// holds more than `bound` (a `bound` of `0` is treated as `1`, so no batch is
/// empty). Pure — no I/O, no spawn.
pub fn frontend_batches(languages: &[String], bound: usize) -> Vec<Vec<String>> {
    languages.chunks(bound.max(1)).map(|b| b.to_vec()).collect()
}

/// Ordered, one-slot-per-language frontend spool set.
///
/// The slots are created once from the run's `languages` order, so
/// materialisation ([`OrderedSpools::streams`]) yields at most one stream per
/// language **in `languages` order** regardless of the order the pooled batch
/// workers completed in. [`OrderedSpools::set`] writes a language's slot **in
/// place**: a re-set replaces the language's slot rather than appending a
/// second copy, so a language can never contribute two streams.
#[derive(Debug)]
pub struct OrderedSpools {
    slots: Vec<(String, Option<PathBuf>)>,
}

impl OrderedSpools {
    /// A set with one empty slot per language, in `languages` order.
    pub fn new(languages: &[String]) -> Self {
        Self {
            slots: languages.iter().map(|l| (l.clone(), None)).collect(),
        }
    }

    /// Record `language`'s outcome **in place**: a spool replaces any earlier
    /// one, and `None` records a reported failure. A language not in the run's
    /// `languages` is ignored.
    pub fn set(&mut self, language: &str, spool: Option<PathBuf>) {
        if let Some((_, slot)) = self.slots.iter_mut().find(|(l, _)| l == language) {
            *slot = spool;
        }
    }

    /// The present (successful) spools, in `languages` order — exactly one
    /// stream per language that produced one.
    pub fn streams(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.slots
            .iter()
            .filter_map(|(l, s)| s.as_deref().map(|p| (l.as_str(), p)))
    }

    /// The present spools as an owned `Vec` in `languages` order — exactly one
    /// stream per language that produced one.
    pub fn streams_owned(&self) -> Vec<(String, PathBuf)> {
        self.streams()
            .map(|(l, p)| (l.to_string(), p.to_path_buf()))
            .collect()
    }
}

/// The **cache hand-off** every language frontend consumes.
///
/// * `--cache-dir <abs dir>`: the per-worktree toolchain cache root,
///   `<checkout>/apg/.trans/cache`. No cache key is passed: each frontend
///   appends its own language directory under it (`<cache-dir>/<language>/`).
///
/// The frontend persists its native incremental artifact under
/// `<cache-dir>/<language>/`. Only the languages the per-language spawn verdict
/// ([`should_spawn_language`]) selects receive this hand-off.
#[derive(Debug, Clone, Default)]
pub struct FrontendHandoff {
    /// The per-worktree toolchain cache root (`<checkout>/apg/.trans/cache`).
    pub cache_dir: Option<PathBuf>,
}

impl FrontendHandoff {
    /// Appends the hand-off flags to a frontend `Command`: only `--cache-dir`
    /// when set.
    pub fn append(&self, child: &mut Command) {
        if let Some(dir) = &self.cache_dir {
            child.arg("--cache-dir").arg(dir);
        }
    }
}

/// The scan-time tools a selected language's frontend requires on `PATH` when
/// `apg scan` runs it (SPEC: `solution.component.scan-time-preflight`). A pure
/// mapping — no I/O. The self-contained frontends (`cpp`, `csharp`, `py`,
/// `agent`, `sql`, `ps`, `terraform`, `bicep`) and the bundled structural scanner's every stream id (`md`, `sh`,
/// `yaml`, `json`, `toml`, `xml`, `dockerfile`, `makefile`, `ini`, `sln`, `misc`)
/// require nothing — the structural, agent, sql and ps arms are explicit so the
/// exemption is intentional, not the unknown-id catch-all — and neither does an
/// unknown language id (never a false refusal). `ts`/`js` share the one unified
/// frontend and its `node` runtime.
pub fn scan_time_tools(language: &str) -> &'static [&'static str] {
    match language {
        "go" => &["go"],
        "java" => &["java"],
        "rust" => &["cargo", "rustc"],
        "ts" | "js" => &["node"],
        // The bundled structural scanner is self-contained: it never shells out
        // and needs nothing on `PATH`, so every structural stream id is
        // tool-less.
        "md" | "sh" | "yaml" | "json" | "toml" | "xml" | "dockerfile" | "makefile" | "ini"
        | "sln" | "misc" => &[],
        // The agent-definition frontend is self-contained too: it reads
        // `.opencode/agents/` itself and never shells out.
        "agent" => &[],
        // The self-contained single-file sqlfrontend needs no tool on `PATH`.
        "sql" => &[],
        // The self-contained psfrontend needs no tool on `PATH` either.
        "ps" => &[],
        // The self-contained terraformfrontend needs no tool on `PATH`.
        "terraform" => &[],
        // The self-contained bicepfrontend needs no tool on `PATH` either.
        "bicep" => &[],
        _ => &[],
    }
}

/// The named, actionable error for a scan-time tool the selected language's
/// frontend needs but `PATH` does not provide: the language, the missing tool,
/// and how to install it. A pure builder — no panic, no I/O (SPEC:
/// `global.constraint.scan-time-tool-failure-actionable`).
pub fn scan_time_tool_error(language: &str, tool: &str) -> String {
    let hint = match language {
        "go" => "install Go with `brew install go`",
        "java" => "install a JDK >= 21 (e.g. `brew install openjdk@21`)",
        "rust" => "install the Rust toolchain with `brew install rust`",
        "ts" | "js" => "install Node.js with `brew install node`",
        _ => "install the required toolchain",
    };
    format!(
        "scan-time toolchain preflight failed for the `{language}` frontend: \
         required tool `{tool}` was not found on PATH — {hint}, then re-run `apg scan`"
    )
}

/// Probes `PATH` for every tool `language`'s frontend needs and returns
/// [`scan_time_tool_error`] for the first miss. This is the I/O unit (a real
/// `PATH` probe); a tool-less language probes nothing and succeeds — the
/// self-contained `cpp`/`csharp`/`py`/`agent`/`sql`/`ps`/`terraform`/`bicep`
/// frontends and every structural stream id of the bundled scanner (`md`,
/// `sh`, `yaml`, `json`, `toml`, `xml`, `dockerfile`, `makefile`, `ini`,
/// `misc`) are all tool-less.
pub fn scan_time_preflight(language: &str) -> anyhow::Result<()> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    for &tool in scan_time_tools(language) {
        let found = std::env::split_paths(&path)
            .any(|dir| dir.join(tool).is_file() || dir.join(format!("{tool}.exe")).is_file());
        if !found {
            anyhow::bail!("{}", scan_time_tool_error(language, tool));
        }
    }
    Ok(())
}

/// Spawns one language's frontend for a scan phase, draining stdout to a spool
/// and stderr to a log spool. Returns `Ok(Some(spool))` on success and
/// `Ok(None)` when the frontend process itself failed (reported + skipped,
/// never fatal). An `Err` is reserved for a pre-spawn failure — a missing
/// scan-time tool — which fails the whole scan with a named, actionable error
/// rather than silently skipping the language and writing an empty graph.
#[allow(clippy::too_many_arguments)]
pub fn spawn_frontend(
    lang: &str,
    project_dir: &Path,
    ignore_paths: &[String],
    multi: bool,
    handoff: &FrontendHandoff,
    tmp: &Path,
    phase: u32,
    frontends: Option<&BTreeMap<String, serde_json::Value>>,
    log: &mut Log,
) -> anyhow::Result<Option<PathBuf>> {
    spawn_frontend_args(
        lang,
        project_dir,
        ignore_paths,
        multi,
        handoff,
        tmp,
        phase,
        frontends,
        log,
    )
}

/// The run-log sink a frontend spawn writes its progress into: `Log` mirrors to
/// stderr and `apg-frontend.log`, while a pooled batch worker holds its own
/// [`CapturedLog`] so the shared `&mut Log` never has to cross a thread.
trait SpawnLog {
    fn write_line(&mut self, msg: &str);
    fn write_spool_file(&mut self, path: &Path);
}

impl SpawnLog for Log {
    fn write_line(&mut self, msg: &str) {
        Log::ln(self, msg);
    }

    fn write_spool_file(&mut self, path: &Path) {
        Log::append_file(self, path);
    }
}

/// One spawn's buffered log actions, replayed into the run log at the join so a
/// pooled pass's output stays in `languages` order rather than completion order.
#[derive(Debug, Default)]
struct CapturedLog {
    ops: Vec<LogOp>,
}

#[derive(Debug)]
enum LogOp {
    Line(String),
    File(PathBuf),
}

impl SpawnLog for CapturedLog {
    fn write_line(&mut self, msg: &str) {
        self.ops.push(LogOp::Line(msg.to_string()));
    }

    fn write_spool_file(&mut self, path: &Path) {
        self.ops.push(LogOp::File(path.to_path_buf()));
    }
}

impl CapturedLog {
    /// Replays the buffered line and file-append actions into the real run log
    /// in capture order.
    fn replay(self, log: &mut Log) {
        for op in self.ops {
            match op {
                LogOp::Line(msg) => log.write_line(&msg),
                LogOp::File(path) => log.write_spool_file(&path),
            }
        }
    }
}

/// One language's pooled frontend outcome: its spool path (`None` when the
/// frontend process failed and was reported + skipped, never fatal) and that
/// spawn's measured wall time.
#[derive(Debug, Default)]
pub struct FrontendRun {
    /// The language's spool, or `None` on a reported, skipped failure.
    pub spool: Option<PathBuf>,
    /// The measured spawn+run interval (zero when nothing was spawned).
    pub elapsed: Duration,
}

/// [`spawn_frontend_args`]'s body, generic over the log sink so a pooled worker
/// can buffer its own output without a shared `&mut Log`.
#[allow(clippy::too_many_arguments)]
fn spawn_frontend_impl<L: SpawnLog>(
    lang: &str,
    project_dir: &Path,
    ignore_paths: &[String],
    multi: bool,
    handoff: &FrontendHandoff,
    tmp: &Path,
    phase: u32,
    frontends: Option<&BTreeMap<String, serde_json::Value>>,
    log: &mut L,
) -> anyhow::Result<Option<PathBuf>> {
    // Runtime scan-time toolchain preflight (SPEC:
    // `solution.component.scan-time-preflight`): a selected language whose
    // required tool is absent fails the whole scan here, before any spawn, with
    // the named actionable error — never the cryptic panic this replaces, never
    // a silent skip, never an empty graph. The tool-less frontends
    // (`cpp`, `csharp`, `py`, `agent`, `sql`, `ps`) and every structural stream id of the
    // bundled scanner (`md`, `sh`, …) probe nothing and are unaffected.
    scan_time_preflight(lang)?;
    let cmd = frontend_cmd(lang)
        .ok_or_else(|| anyhow::anyhow!("frontend for language '{lang}' is not installed"))?;
    let spool = tmp.join(format!("{lang}.p{phase}.jsonl"));
    let spool_file = std::fs::File::create(&spool).unwrap();
    let stderr_spool = tmp.join(format!("{lang}.p{phase}.stderr"));
    let stderr_file = std::fs::File::create(&stderr_spool).unwrap();
    // `cmd` is a full command line (e.g. "node /path/scanner.mjs" or the java
    // wrapper); split it into argv so every frontend spawns the same way.
    let mut parts = cmd.split_whitespace();
    let prog = parts.next().expect("empty frontend command");
    let mut child = Command::new(prog);
    child.args(parts).arg(project_dir.display().to_string());
    if multi {
        child.arg("--id-prefix").arg(id_prefix_for(lang));
    }
    // The per-stream selector for the bundled structural scanner: ONE binary
    // serves every structural stream id, so the spawn must name the stream it
    // emits. `spawn_frontend` is the SINGLE OWNER of `--stream` (frontend_cmd
    // returns only the command line); it is appended unconditionally for a
    // structural id — even a single-language scan must not re-emit the whole
    // structural graph under one `lang_switch`.
    if classify::is_structural_language(lang) {
        child.arg("--stream").arg(lang);
    }
    // Forward this frontend's own opaque `frontends.<id>` option map as JSON:
    // the child parses it, the core names no property. Always present (`{}` when
    // the map or key is absent) so a frontend can rely on the variable.
    let options = frontends
        .and_then(|m| m.get(lang))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    child.env(
        "APG_CONFIG",
        serde_json::to_string(&options).unwrap_or_else(|_| "{}".into()),
    );
    // The cache-dir hand-off: appended whenever set (never a target list).
    handoff.append(&mut child);
    child
        .args(ignore_paths)
        .stdin(Stdio::null())
        .stdout(Stdio::from(spool_file.try_clone().unwrap()))
        .stderr(Stdio::from(stderr_file.try_clone().unwrap()));
    log.write_line(&format!("[scan] running {lang} frontend..."));
    let mut frontend_output = child
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to run the {lang} frontend (`{cmd}`): {e}"))?;
    let ok = frontend_output
        .wait()
        .map_err(|e| anyhow::anyhow!("couldn't wait for the {lang} frontend: {e}"))?
        .success();
    log.write_spool_file(&stderr_spool);
    if !ok {
        log.write_line(&format!(
            "[scan] {lang} frontend failed; skipping this language"
        ));
        for line in tail_of(&stderr_spool, 10) {
            log.write_line(&format!("  [{lang}] {line}"));
        }
        return Ok(None);
    }
    log.write_line(&format!("[scan] {lang} frontend exited"));
    Ok(Some(spool))
}

/// [`spawn_frontend`] plus the `ignore_paths` exclude tail.
///
/// `ignore_paths` are the concrete repo-relative paths the config `ignore`
/// matcher expanded; each is appended to the trailing exclude tail (every
/// frontend parses bare trailing excludes), so an ignored file or directory is
/// never emitted by its stream.
#[allow(clippy::too_many_arguments)]
pub fn spawn_frontend_args(
    lang: &str,
    project_dir: &Path,
    ignore_paths: &[String],
    multi: bool,
    handoff: &FrontendHandoff,
    tmp: &Path,
    phase: u32,
    frontends: Option<&BTreeMap<String, serde_json::Value>>,
    log: &mut Log,
) -> anyhow::Result<Option<PathBuf>> {
    spawn_frontend_impl(
        lang,
        project_dir,
        ignore_paths,
        multi,
        handoff,
        tmp,
        phase,
        frontends,
        log,
    )
}

/// [`spawn_frontend_args`] buffering its log into a [`CapturedLog`] instead of
/// the shared run log — the pooled batch workers' private sink.
#[allow(clippy::too_many_arguments)]
fn spawn_frontend_captured(
    lang: &str,
    project_dir: &Path,
    ignore_paths: &[String],
    multi: bool,
    handoff: &FrontendHandoff,
    tmp: &Path,
    phase: u32,
    frontends: Option<&BTreeMap<String, serde_json::Value>>,
    log: &mut CapturedLog,
) -> anyhow::Result<Option<PathBuf>> {
    spawn_frontend_impl(
        lang,
        project_dir,
        ignore_paths,
        multi,
        handoff,
        tmp,
        phase,
        frontends,
        log,
    )
}

/// A pooled batch worker's joined outcome: its language, the buffered log sink,
/// the measured spawn+run interval, and the spawn result.
type SpawnOutcome = (
    String,
    CapturedLog,
    Duration,
    anyhow::Result<Option<PathBuf>>,
);

/// Run every language in `languages` through the frontend pool: batches from
/// [`frontend_batches`] are spawned **concurrently on scoped threads**, each
/// worker buffering its own log sink and timing its own spawn+run, and each
/// batch is joined before the next so concurrency is bounded by `bound`.
///
/// The buffered sinks are replayed into `log` at each join **in `languages`
/// order** (never completion order), and the returned per-language outcomes
/// (spool / failure plus each spawn's elapsed time) are likewise in canonical
/// `languages` order. Every language handed in runs — there is no per-language
/// or per-file selection here; the caller selects the target stream set through
/// [`should_spawn_language`] over [`language_bucket`]'s per-stream claim buckets.
#[allow(clippy::too_many_arguments)]
pub fn run_frontend_batches(
    languages: &[String],
    bound: usize,
    project_dir: &Path,
    ignore_paths: &[String],
    multi: bool,
    handoff: &FrontendHandoff,
    tmp: &Path,
    phase: u32,
    frontends: Option<&BTreeMap<String, serde_json::Value>>,
    log: &mut Log,
) -> anyhow::Result<Vec<(String, FrontendRun)>> {
    let mut runs: Vec<(String, FrontendRun)> = Vec::with_capacity(languages.len());
    for batch in frontend_batches(languages, bound) {
        let outcomes: Vec<SpawnOutcome> = std::thread::scope(|scope| {
            let handles: Vec<_> = batch
                .iter()
                .map(|lang| {
                    scope.spawn(move || {
                        let mut captured = CapturedLog::default();
                        let started = Instant::now();
                        let outcome = spawn_frontend_captured(
                            lang,
                            project_dir,
                            ignore_paths,
                            multi,
                            handoff,
                            tmp,
                            phase,
                            frontends,
                            &mut captured,
                        );
                        (lang.clone(), captured, started.elapsed(), outcome)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("frontend worker thread panicked"))
                .collect()
        });
        // The batch and its workers are already in `languages` order, so
        // replaying here — and pushing outcomes here — keeps every pooled pass
        // in canonical order regardless of which worker finished first.
        let mut first_err: Option<anyhow::Error> = None;
        for (lang, captured, elapsed, outcome) in outcomes {
            captured.replay(log);
            match outcome {
                Ok(spool) => runs.push((lang, FrontendRun { spool, elapsed })),
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }
    }
    Ok(runs)
}

pub mod staging;

#[cfg(test)]
mod tests;
