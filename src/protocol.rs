//! The MCP messages the wrapper reads and writes. It supports the revisions with
//! an `initialize` handshake and 2026-07-28, where every request states its
//! version in `_meta`.

use crate::manifest::Manifest;
use serde::de::IgnoredAny;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::BTreeMap;

pub const STATELESS_VERSION: &str = "2026-07-28";
const HANDSHAKE_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

pub const PARSE_ERROR: i32 = -32700;
pub const INVALID_REQUEST: i32 = -32600;
pub const METHOD_NOT_FOUND: i32 = -32601;
pub const INVALID_PARAMS: i32 = -32602;
const UNSUPPORTED_VERSION: i32 = -32022;

#[derive(Deserialize)]
pub struct Message<'a> {
    #[serde(borrow)]
    pub id: Option<&'a RawValue>,
    pub method: Option<String>,
    #[serde(borrow)]
    pub params: Option<&'a RawValue>,
}

#[derive(Deserialize, Default)]
struct WithMeta {
    #[serde(rename = "_meta")]
    meta: Option<Meta>,
}

#[derive(Deserialize)]
struct Meta {
    #[serde(rename = "io.modelcontextprotocol/protocolVersion")]
    version: Option<String>,
    #[serde(rename = "io.modelcontextprotocol/clientCapabilities")]
    capabilities: Option<IgnoredAny>,
}

#[derive(Deserialize)]
pub struct CallParams<'a> {
    pub name: String,
    #[serde(borrow)]
    pub arguments: Option<&'a RawValue>,
}

#[derive(Deserialize)]
pub struct CancelParams<'a> {
    #[serde(borrow, rename = "requestId")]
    pub request_id: &'a RawValue,
}

#[derive(Deserialize)]
struct ListenParams {
    notifications: Option<Notifications>,
}

#[derive(Deserialize)]
struct Notifications {
    #[serde(default, rename = "toolsListChanged")]
    tools: bool,
}

#[derive(Deserialize)]
struct InitializeParams {
    #[serde(rename = "protocolVersion")]
    version: String,
}

/// Which kind of revision a request uses, or the error to answer it with.
pub fn is_stateless(id: &str, params: Option<&RawValue>) -> Result<bool, String> {
    let WithMeta { meta } = match params {
        None => WithMeta::default(),
        Some(p) => serde_json::from_str(p.get()).map_err(|e| error(id, INVALID_PARAMS, &format!("Invalid params: {e}")))?,
    };
    let Some(Meta { version: Some(version), capabilities }) = meta else { return Ok(false) };
    if version != STATELESS_VERSION {
        return Err(format!(
            r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{UNSUPPORTED_VERSION},"message":"Unsupported protocol version","data":{{"supported":["{STATELESS_VERSION}"],"requested":{}}}}}}}"#,
            quote(&version)
        ));
    }
    if capabilities.is_none() {
        return Err(error(id, INVALID_PARAMS, "_meta is missing io.modelcontextprotocol/clientCapabilities"));
    }
    Ok(true)
}

fn capabilities(watching: bool) -> &'static str {
    if watching { r#"{"tools":{"listChanged":true}}"# } else { r#"{"tools":{}}"# }
}

pub fn initialize(m: &Manifest, watching: bool, params: Option<&RawValue>) -> Result<String, String> {
    let requested: InitializeParams =
        serde_json::from_str(params.map_or("null", |p| p.get())).map_err(|e| format!("Invalid params: {e}"))?;
    let version = HANDSHAKE_VERSIONS.into_iter().find(|v| *v == requested.version).unwrap_or(HANDSHAKE_VERSIONS[0]);
    Ok(format!(
        r#"{{"protocolVersion":"{version}","capabilities":{},"serverInfo":{}{}}}"#,
        capabilities(watching),
        m.server_info,
        instructions(m)
    ))
}

pub fn discover(m: &Manifest, watching: bool) -> String {
    format!(
        r#"{{"supportedVersions":["{STATELESS_VERSION}"],"capabilities":{},"ttlMs":0,"cacheScope":"private"{}}}"#,
        capabilities(watching),
        instructions(m)
    )
}

pub fn list_tools(m: &Manifest, stateless: bool) -> String {
    let mut out = String::from(if stateless { r#"{"ttlMs":0,"cacheScope":"private","tools":["# } else { r#"{"tools":["# });
    for (i, t) in m.tools.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&t.definition);
    }
    out.push_str("]}");
    out
}

fn instructions(m: &Manifest) -> String {
    m.instructions.as_ref().map_or(String::new(), |i| format!(r#","instructions":{}"#, quote(i)))
}

/// Whether a `subscriptions/listen` request asks to hear about tool changes.
pub fn wants_tool_changes(params: Option<&RawValue>) -> bool {
    let params = params.and_then(|p| serde_json::from_str::<ListenParams>(p.get()).ok());
    params.and_then(|p| p.notifications).is_some_and(|n| n.tools)
}

/// The first message of a subscription, which says what it will report.
pub fn acknowledge_subscription(id: &str, tools: bool) -> String {
    let agreed = if tools { r#"{"toolsListChanged":true}"# } else { "{}" };
    format!(
        r#"{{"jsonrpc":"2.0","method":"notifications/subscriptions/acknowledged","params":{{"_meta":{{"io.modelcontextprotocol/subscriptionId":{id}}},"notifications":{agreed}}}}}"#
    )
}

/// Tells the client to fetch the tools again: a subscriber, or a client that
/// used the handshake.
pub fn tools_changed(subscription: Option<&str>) -> String {
    let params = subscription.map_or(String::new(), |id| {
        format!(r#","params":{{"_meta":{{"io.modelcontextprotocol/subscriptionId":{id}}}}}"#)
    });
    format!(r#"{{"jsonrpc":"2.0","method":"notifications/tools/list_changed"{params}}}"#)
}

/// Wraps a result object. 2026-07-28 also requires `resultType` and asks for the
/// server's name in `_meta`.
pub fn reply(m: &Manifest, id: &str, stateless: bool, result: &str) -> String {
    let result = result.trim();
    if !stateless {
        return format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#);
    }
    let info = format!(r#""io.modelcontextprotocol/serverInfo":{}"#, m.server_info);
    let mut fields: BTreeMap<String, &RawValue> = BTreeMap::new();
    if has_own_meta(result) {
        fields = serde_json::from_str(result).unwrap_or_default();
    }
    let meta = match fields.remove("_meta").map(|v| v.get().trim()) {
        Some(own) if own.starts_with('{') && own[1..own.len() - 1].trim() != "" => format!("{{{info},{}", &own[1..]),
        _ => format!("{{{info}}}"),
    };
    let head = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"_meta":{meta},"resultType":"complete""#);
    if fields.is_empty() {
        return format!("{head},{}}}", &result[1..]);
    }
    fields.remove("resultType");
    let rest: String = fields.iter().map(|(k, v)| format!(",{}:{}", quote(k), v.get())).collect();
    format!("{head}{rest}}}}}")
}

fn has_own_meta(result: &str) -> bool {
    #[derive(Deserialize)]
    struct Own {
        #[serde(rename = "_meta")]
        meta: Option<IgnoredAny>,
        #[serde(rename = "resultType")]
        result_type: Option<IgnoredAny>,
    }
    serde_json::from_str::<Own>(result).is_ok_and(|o| o.meta.is_some() || o.result_type.is_some())
}

pub fn error(id: &str, code: i32, message: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{code},"message":{}}}}}"#, quote(message))
}

/// A failed tool call. It's a result, so the agent gets to read the text.
pub fn tool_error(text: &str) -> String {
    format!(r#"{{"content":[{{"type":"text","text":{}}}],"isError":true}}"#, quote(text))
}

/// Whether a line a server printed is a tool result. Anything else is stray
/// output, such as a library's log message.
pub fn is_tool_result(line: &str) -> bool {
    #[derive(Deserialize)]
    struct ToolResult {
        #[serde(rename = "content")]
        _content: Vec<IgnoredAny>,
    }
    serde_json::from_str::<ToolResult>(line).is_ok()
}

pub fn quote(s: &str) -> String {
    serde_json::Value::from(s).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn manifest() -> Manifest {
        Manifest {
            server_info: r#"{"name":"x"}"#.into(),
            instructions: None,
            tools: vec![],
            max_processes: 1,
            watch: vec![],
        }
    }

    #[test]
    fn a_stateless_reply_keeps_the_results_own_fields() {
        let info = json!({ "name": "x" });
        for (own, meta) in [
            (json!({ "content": [] }), json!({ "io.modelcontextprotocol/serverInfo": info })),
            (json!({ "content": [], "_meta": {} }), json!({ "io.modelcontextprotocol/serverInfo": info })),
            (json!({ "content": [], "_meta": { "a": 1 } }), json!({ "io.modelcontextprotocol/serverInfo": info, "a": 1 })),
        ] {
            let v: Value = serde_json::from_str(&reply(&manifest(), "1", true, &own.to_string())).unwrap();
            assert_eq!(v["result"], json!({ "content": [], "resultType": "complete", "_meta": meta }));
        }
    }
}
