//! The session wire protocol's JSONL codec: one request or response object per line.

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
