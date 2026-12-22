//! The session wire protocol's JSONL codec: one request or response object per line.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use crate::graph::{Graph, Location, Node, NodeKind};
use crate::layers::NodeProperties;

/// A session request: one JSON object per line on the client-to-session stream,
/// carrying the operation, its arguments, the caller's context and the durable
/// flag.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Request {
    /// The operation the session dispatches.
    pub operation: String,
    /// The operation's arguments.
    #[serde(default)]
    pub args: serde_json::Value,
    /// The caller's project context.
    #[serde(default)]
    pub caller: serde_json::Value,
    /// Whether the operation requests the durable barrier; false by default.
    #[serde(default)]
    pub durable: bool,
}

/// Encodes a [`Request`] as one JSONL line: the serialized object followed by
/// a newline.
pub fn encode_request(request: &Request) -> anyhow::Result<String> {
    let mut line = serde_json::to_string(request)?;
    line.push('\n');
    Ok(line)
}

/// Decodes one JSONL request line into a [`Request`]. The durable flag is
/// decoded on every operation, read or write, and defaults to false when the
/// line omits it.
pub fn decode_request(line: &str) -> anyhow::Result<Request> {
    Ok(serde_json::from_str(line)?)
}

/// A session response: one JSON object per line on the session-to-client
/// stream, carrying the operation's status and its result or error, with a
/// query's rows streamed across one or more response lines.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Response {
    /// The response status.
    pub status: String,
    /// The operation's result payload, absent when the response streams rows or
    /// reports an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// The error message, present when the operation failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Query rows streamed on this response line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<serde_json::Value>,
    /// The query result's column names in Cypher RETURN order, carried on the
    /// terminal `ok` response line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
}

/// Encodes a [`Response`] as one JSONL line: the serialized object followed by
/// a newline.
pub fn encode_response(response: &Response) -> anyhow::Result<String> {
    let mut line = serde_json::to_string(response)?;
    line.push('\n');
    Ok(line)
}

/// Decodes one JSONL response line into a [`Response`].
pub fn decode_response(line: &str) -> anyhow::Result<Response> {
    Ok(serde_json::from_str(line)?)
}

/// The wire form of a rebuilding scan's target-only splice delta, so the delta
/// graph crosses the session socket losslessly without adding `Deserialize` to
/// `src/graph.rs` (its `Node`/`Location`/`NodeKind` stay Serialize-only).
///
/// [`Self::nodes`] holds each FQN's serialized [`graph::Node`] JSON object (the
/// skipped `params` and the skipped `edge_properties` are not carried; the
/// `Uses` rel properties `apply` reads travel in [`Self::uses_properties`]).
/// `into_graph` rebuilds the delta [`Graph`] from these fields.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SpliceDeltaWire {
    /// The delta graph's nodes: FQN → the serialized `graph::Node` JSON object.
    #[serde(default)]
    pub nodes: HashMap<String, serde_json::Value>,
    /// The delta's `Contains` edge set.
    #[serde(default)]
    pub contains: HashSet<(String, String)>,
    /// The delta's `Calls` edge set.
    #[serde(default)]
    pub calls: HashSet<(String, String)>,
    /// The delta's `Uses` edge set.
    #[serde(default)]
    pub uses: HashSet<(String, String)>,
    /// The delta's `UnresolvedCall` edges: `(from, to, target_type)`.
    #[serde(default)]
    pub unresolved_calls: HashSet<(String, String, String)>,
    /// The delta's `UnresolvedUse` edge set.
    #[serde(default)]
    pub unresolved_uses: HashSet<(String, String)>,
    /// `Uses` rel properties as `(from, to, properties)` triples — the skipped
    /// `Graph.edge_properties` entries keyed `("uses", from, to)` that
    /// `splice::apply` reads.
    #[serde(default)]
    pub uses_properties: Vec<(String, String, NodeProperties)>,
    /// The full re-emission target set (the delete scope).
    #[serde(default)]
    pub targets: BTreeSet<String>,
    /// The removed FQNs (the subtraction half of the full-universe seam).
    #[serde(default)]
    pub removed_fqns: BTreeSet<String>,
    /// The new `Scan` row's git sha.
    #[serde(default)]
    pub git_sha: Option<String>,
    /// The new `Scan` row's git-clean flag.
    #[serde(default)]
    pub git_clean: Option<bool>,
    /// The new `Scan` row's content-identity key.
    #[serde(default)]
    pub content_key: Option<String>,
    /// The new `Scan` row's scan timestamp.
    #[serde(default)]
    pub scanned_at: String,
    /// The delta graph's newly-real Function/Struct FQNs.
    #[serde(default)]
    pub newly_real: BTreeSet<String>,
    /// The seed's recorded content key the delta was checked against.
    #[serde(default)]
    pub expected_content_key: Option<String>,
    /// The delta graph's assembled authored-identity digest.
    #[serde(default)]
    pub assembled_authored: String,
}

impl SpliceDeltaWire {
    /// Rebuilds the delta [`Graph`] from the wire: nodes back into
    /// [`graph::Node`]s with their [`NodeKind`] (the skipped `params` stay
    /// empty), the five scanned code edge sets, and `edge_properties` keyed
    /// `("uses", from, to)`.
    pub fn into_graph(&self) -> Graph {
        let mut graph = Graph::default();
        for (fqn, value) in &self.nodes {
            let node: WireNode = serde_json::from_value(value.clone())
                .expect("splice delta wire node is a serialized graph::Node");
            graph.nodes.insert(fqn.clone(), node.into_node());
        }
        graph.contains = self.contains.clone();
        graph.calls = self.calls.clone();
        graph.uses = self.uses.clone();
        graph.unresolved_calls = self.unresolved_calls.clone();
        graph.unresolved_uses = self.unresolved_uses.clone();
        for (from, to, properties) in &self.uses_properties {
            graph
                .edge_properties
                .insert(("uses", from.clone(), to.clone()), properties.clone());
        }
        graph
    }
}

/// The `Deserialize` twin of [`graph::Location`] (which is Serialize-only).
#[derive(serde::Deserialize)]
struct WireNodeLocation {
    path: PathBuf,
    start: u32,
    end: u32,
    start_line: u32,
    end_line: u32,
}

/// The `Deserialize` twin of [`graph::NodeKind`] (which is Serialize-only):
/// the same lowercased variant spelling.
#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum WireNodeKind {
    Module,
    Struct,
    Function,
    File,
    UnresolvedTarget,
    Language,
    Requirement,
    Note,
    Feedback,
    PlanPhase,
    Task,
    Stakeholder,
    User,
    Group,
    Entity,
    Value,
    Service,
    System,
    Container,
    Component,
    Person,
    Actor,
    Role,
    Constraint,
    Agent,
    Scan,
}

impl WireNodeKind {
    fn into_node_kind(self) -> NodeKind {
        match self {
            WireNodeKind::Module => NodeKind::Module,
            WireNodeKind::Struct => NodeKind::Struct,
            WireNodeKind::Function => NodeKind::Function,
            WireNodeKind::File => NodeKind::File,
            WireNodeKind::UnresolvedTarget => NodeKind::UnresolvedTarget,
            WireNodeKind::Language => NodeKind::Language,
            WireNodeKind::Requirement => NodeKind::Requirement,
            WireNodeKind::Note => NodeKind::Note,
            WireNodeKind::Feedback => NodeKind::Feedback,
            WireNodeKind::PlanPhase => NodeKind::PlanPhase,
            WireNodeKind::Task => NodeKind::Task,
            WireNodeKind::Stakeholder => NodeKind::Stakeholder,
            WireNodeKind::User => NodeKind::User,
            WireNodeKind::Group => NodeKind::Group,
            WireNodeKind::Entity => NodeKind::Entity,
            WireNodeKind::Value => NodeKind::Value,
            WireNodeKind::Service => NodeKind::Service,
            WireNodeKind::System => NodeKind::System,
            WireNodeKind::Container => NodeKind::Container,
            WireNodeKind::Component => NodeKind::Component,
            WireNodeKind::Person => NodeKind::Person,
            WireNodeKind::Actor => NodeKind::Actor,
            WireNodeKind::Role => NodeKind::Role,
            WireNodeKind::Constraint => NodeKind::Constraint,
            WireNodeKind::Agent => NodeKind::Agent,
            WireNodeKind::Scan => NodeKind::Scan,
        }
    }
}

/// The `Deserialize` twin of [`graph::Node`] (which is Serialize-only) over the
/// fields its serialization carries.
#[derive(serde::Deserialize)]
struct WireNode {
    kind: WireNodeKind,
    #[serde(default)]
    location: Option<WireNodeLocation>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    code_type: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    attribute: Option<String>,
    #[serde(default)]
    feature: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    number: Option<u32>,
    #[serde(default)]
    sub_kind: Option<String>,
    #[serde(default)]
    deliverable: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    completion: Option<bool>,
    #[serde(default)]
    disposition: Option<String>,
    #[serde(default)]
    git_sha: Option<String>,
    #[serde(default)]
    git_clean: Option<bool>,
    #[serde(default)]
    content_key: Option<String>,
    #[serde(default)]
    scanned_at: Option<String>,
    #[serde(default)]
    properties: NodeProperties,
}

impl WireNode {
    fn into_node(self) -> Node {
        Node {
            kind: self.kind.into_node_kind(),
            location: self.location.map(|l| Location {
                path: l.path,
                start: l.start,
                end: l.end,
                start_line: l.start_line,
                end_line: l.end_line,
            }),
            params: Vec::new(),
            category: self.category,
            code_type: self.code_type,
            title: self.title,
            id: self.id,
            name: self.name,
            root: self.root,
            attribute: self.attribute,
            feature: self.feature,
            body: self.body,
            number: self.number,
            sub_kind: self.sub_kind,
            deliverable: self.deliverable,
            status: self.status,
            completion: self.completion,
            disposition: self.disposition,
            git_sha: self.git_sha,
            git_clean: self.git_clean,
            content_key: self.content_key,
            scanned_at: self.scanned_at,
            properties: self.properties,
        }
    }
}
