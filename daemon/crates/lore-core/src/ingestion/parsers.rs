//! Versioned transcript parsers behind one normalized-record interface.
//!
//! Every parser consumes complete text records and emits [`SourceRecord`]
//! evidence. Parsers never read files, never see unapproved paths and never
//! promote transcript text into memories; they only normalize.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::store::SourceRecord;

/// Parser version stored with each source: the oldest that read any of its
/// current generation. Bump a client's version when its normalized output
/// changes. New evidence uses the new parser; records already captured stay as
/// they are, because history is never rewritten without an approved run.
pub fn parser_version(client: &str) -> &'static str {
    match client {
        // 2: non-text records keep the parent chain intact and tool results
        // are no longer read as user turns.
        "claude" => "2",
        // 2: `USER_EXPLICIT` prompts are user turns; tool output is dropped.
        "antigravity" => "2",
        _ => "1",
    }
}

/// One parser-state snapshot persisted with a checkpoint.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ParserState {
    pub seq: i64,
    pub turn_index: i64,
    #[serde(default)]
    pub last_user_key: Option<String>,
    #[serde(default)]
    pub branch_leaf: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    /// Where a capture quantum stopped inside a session, to resume from.
    #[serde(default)]
    pub turn_cursor: Option<TurnCursor>,
    #[serde(default)]
    pub nodes: BTreeMap<String, NodeState>,
    /// Recent records without evidence, mapped to their nearest ancestor that
    /// has some. They sit between turns in the parent chain.
    #[serde(default)]
    pub links: VecDeque<(String, Option<String>)>,
    #[serde(default)]
    pub steps: BTreeMap<i64, StepState>,
}

/// A session a capture quantum stopped inside: the session, the last turn read,
/// and the update stamp the pass ordered the session by. The stamp is kept so a
/// session updated mid-pass still advances the pass cursor from where it was read.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnCursor {
    pub session_id: String,
    pub after: i64,
    pub stamp: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeState {
    pub parent: Option<String>,
    pub order: i64,
    pub key: String,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepState {
    pub turn_index: i64,
    pub key: String,
}

/// One parsed record plus any retrospective completeness corrections.
#[derive(Debug, Clone, Default)]
pub struct LineParse {
    pub native_identity: Option<String>,
    pub records: Vec<SourceRecord>,
    /// Evidence keys whose completeness changed without a revision change.
    pub corrections: Vec<(String, String)>,
    /// Set when the record cannot be normalized; counts as a skipped record.
    pub skip: Option<&'static str>,
}

/// Bounded in-process parser for one source generation.
pub struct LineParser {
    client: String,
    pub state: ParserState,
    /// Fallback session identity for clients without a header identity.
    path_identity: String,
}

impl LineParser {
    pub fn new(client: &str, path_identity: &str, state: ParserState) -> Self {
        Self {
            client: client.to_string(),
            state,
            path_identity: path_identity.to_string(),
        }
    }

    pub fn native_identity(&self) -> String {
        self.path_identity.clone()
    }

    /// Session identity discovered from a header record, if the client has one.
    pub fn session_identity(&self) -> &str {
        self.path_identity.as_str()
    }

    pub fn set_session_identity(&mut self, identity: &str) {
        self.path_identity = identity.to_string();
    }

    /// Version of the parser that produced the current state.
    pub fn version(&self) -> &'static str {
        parser_version(&self.client)
    }

    /// Parse one complete text record. The caller owns malformed-line
    /// accounting; a `skip` outcome means the record was well-formed JSON but
    /// carries no capturable evidence.
    pub fn parse(&mut self, line: &str) -> LineParse {
        match self.client.as_str() {
            "pi" => self.parse_pi(line),
            "codex" => self.parse_codex(line),
            "claude" => self.parse_claude(line),
            "antigravity" => self.parse_antigravity(line),
            _ => LineParse {
                skip: Some("unsupported_client"),
                ..LineParse::default()
            },
        }
    }

    fn next_seq(&mut self) -> i64 {
        self.state.seq += 1;
        self.state.seq
    }

    fn evidence(&self, local: &str) -> String {
        format!("{}:{}:{}", self.client, self.path_identity, local)
    }

    fn parse_pi(&mut self, line: &str) -> LineParse {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            return LineParse {
                skip: Some("malformed_record"),
                ..LineParse::default()
            };
        };
        let seq = self.next_seq();
        let mut out = LineParse::default();
        match value.get("type").and_then(|value| value.as_str()) {
            Some("session") => {
                if let Some(id) = value.get("id").and_then(|value| value.as_str()) {
                    out.native_identity = Some(id.to_string());
                    self.set_session_identity(id);
                }
                out.records.push(SourceRecord {
                    evidence_key: self.evidence(&format!("session:{seq}")),
                    kind: "session".into(),
                    role: None,
                    turn_index: None,
                    parent_key: None,
                    branch: None,
                    text: value
                        .get("cwd")
                        .and_then(|value| value.as_str())
                        .unwrap_or("")
                        .to_string(),
                    completeness: "complete".into(),
                    revision: 1,
                });
            }
            Some("compaction") => {
                let summary = value
                    .get("summary")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                if !summary.trim().is_empty() {
                    out.records.push(SourceRecord {
                        evidence_key: self.evidence(&format!("compaction:{seq}")),
                        kind: "summary".into(),
                        role: Some("assistant".into()),
                        turn_index: Some(self.state.turn_index),
                        parent_key: self.state.last_user_key.clone(),
                        branch: None,
                        text: summary.to_string(),
                        completeness: "summary".into(),
                        revision: 1,
                    });
                }
            }
            Some("message") => {
                let message = value.get("message").cloned().unwrap_or_default();
                let role = message
                    .get("role")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let content = block_text(message.get("content"));
                match role {
                    "user" => {
                        if !content.trim().is_empty() {
                            self.state.turn_index += 1;
                            let key = self.evidence(&format!("user:{seq}"));
                            self.state.last_user_key = Some(key.clone());
                            out.records.push(SourceRecord {
                                evidence_key: key,
                                kind: "user_turn".into(),
                                role: Some("user".into()),
                                turn_index: Some(self.state.turn_index),
                                parent_key: None,
                                branch: None,
                                text: content,
                                completeness: "complete".into(),
                                revision: 1,
                            });
                        }
                    }
                    "assistant" => {
                        if !content.trim().is_empty() {
                            out.records.push(SourceRecord {
                                evidence_key: self.evidence(&format!("assistant:{seq}")),
                                kind: "assistant_turn".into(),
                                role: Some("assistant".into()),
                                turn_index: Some(self.state.turn_index),
                                parent_key: self.state.last_user_key.clone(),
                                branch: None,
                                text: content,
                                completeness: "complete".into(),
                                revision: 1,
                            });
                        }
                        for (index, tool) in
                            tool_calls(message.get("content")).into_iter().enumerate()
                        {
                            out.records.push(SourceRecord {
                                evidence_key: self.evidence(&format!("tool:{seq}:{index}")),
                                kind: "tool".into(),
                                role: Some("tool".into()),
                                turn_index: Some(self.state.turn_index),
                                parent_key: self.state.last_user_key.clone(),
                                branch: None,
                                text: tool,
                                completeness: "complete".into(),
                                revision: 1,
                            });
                        }
                    }
                    _ => {}
                }
            }
            _ => out.skip = Some("ignored_record"),
        }
        out
    }

    fn parse_codex(&mut self, line: &str) -> LineParse {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            return LineParse {
                skip: Some("malformed_record"),
                ..LineParse::default()
            };
        };
        let seq = self.next_seq();
        let mut out = LineParse::default();
        match value.get("type").and_then(|value| value.as_str()) {
            Some("session_meta") => {
                if let Some(id) = value
                    .pointer("/payload/id")
                    .and_then(|value| value.as_str())
                {
                    out.native_identity = Some(id.to_string());
                    self.set_session_identity(id);
                }
                out.records.push(SourceRecord {
                    evidence_key: self.evidence(&format!("session:{seq}")),
                    kind: "session".into(),
                    role: None,
                    turn_index: None,
                    parent_key: None,
                    branch: None,
                    text: value
                        .pointer("/payload/cwd")
                        .and_then(|value| value.as_str())
                        .unwrap_or("")
                        .to_string(),
                    completeness: "complete".into(),
                    revision: 1,
                });
            }
            Some("response_item") => {
                let payload = value.get("payload").cloned().unwrap_or_default();
                if payload.get("type").and_then(|value| value.as_str()) != Some("message") {
                    out.skip = Some("ignored_record");
                    return out;
                }
                if payload.get("channel").and_then(|value| value.as_str()) == Some("analysis") {
                    out.skip = Some("ignored_record");
                    return out;
                }
                let role = payload
                    .get("role")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let content = block_text(payload.get("content"));
                if content.trim().is_empty() {
                    out.skip = Some("ignored_record");
                    return out;
                }
                match role {
                    "user" => {
                        self.state.turn_index += 1;
                        let key = self.evidence(&format!("user:{seq}"));
                        self.state.last_user_key = Some(key.clone());
                        out.records.push(SourceRecord {
                            evidence_key: key,
                            kind: "user_turn".into(),
                            role: Some("user".into()),
                            turn_index: Some(self.state.turn_index),
                            parent_key: None,
                            branch: None,
                            text: content,
                            completeness: "complete".into(),
                            revision: 1,
                        });
                    }
                    "assistant" => out.records.push(SourceRecord {
                        evidence_key: self.evidence(&format!("assistant:{seq}")),
                        kind: "assistant_turn".into(),
                        role: Some("assistant".into()),
                        turn_index: Some(self.state.turn_index),
                        parent_key: self.state.last_user_key.clone(),
                        branch: None,
                        text: content,
                        completeness: "complete".into(),
                        revision: 1,
                    }),
                    _ => out.skip = Some("ignored_record"),
                }
            }
            _ => out.skip = Some("ignored_record"),
        }
        out
    }

    fn parse_claude(&mut self, line: &str) -> LineParse {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            return LineParse {
                skip: Some("malformed_record"),
                ..LineParse::default()
            };
        };
        let Some(uuid) = value.get("uuid").and_then(|value| value.as_str()) else {
            return LineParse {
                skip: Some("ignored_record"),
                ..LineParse::default()
            };
        };
        let flagged = |name: &str| value.get(name).and_then(|value| value.as_bool()) == Some(true);
        let kind = value
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        // Subagent prompts and compaction summaries are written by the host, not
        // the user, but they still carry the parent chain.
        if flagged("isMeta")
            || flagged("isSidechain")
            || flagged("isCompactSummary")
            || !matches!(kind, "user" | "assistant")
        {
            self.link_claude_record(&value, uuid);
            return LineParse {
                skip: Some("ignored_record"),
                ..LineParse::default()
            };
        }
        if let Some(session) = value.get("sessionId").and_then(|value| value.as_str()) {
            self.set_session_identity(session);
            let mut out = LineParse {
                native_identity: Some(session.to_string()),
                ..LineParse::default()
            };
            let parsed = self.parse_claude_node(&value, uuid, kind);
            out.records = parsed.records;
            out.corrections = parsed.corrections;
            out.skip = parsed.skip;
            return out;
        }
        self.parse_claude_node(&value, uuid, kind)
    }

    fn parse_claude_node(
        &mut self,
        value: &serde_json::Value,
        uuid: &str,
        kind: &str,
    ) -> LineParse {
        let seq = self.next_seq();
        let mut out = LineParse::default();
        let message = value.get("message").cloned().unwrap_or_default();
        let text = block_text(message.get("content"));
        if text.trim().is_empty() {
            self.link_claude_record(value, uuid);
            out.skip = Some("ignored_record");
            return out;
        }
        let parent = self.claude_parent(value);
        // Nodes are never removed and keep their first order, so the next
        // order follows from the count.
        let order = self
            .state
            .nodes
            .get(uuid)
            .map(|node| node.order)
            .unwrap_or(self.state.nodes.len() as i64 + 1);
        let key = self.evidence(&format!("{kind}:{uuid}:{seq}"));
        let prior = self.state.nodes.get(uuid).cloned();
        if let Some(prior) = &prior
            && prior.key != key
        {
            out.corrections
                .push((prior.key.clone(), "abandoned".into()));
        }
        self.state.nodes.insert(
            uuid.to_string(),
            NodeState {
                parent: parent.clone(),
                order,
                key: key.clone(),
                active: true,
            },
        );
        // Appending to the active leaf leaves every other node as it was.
        let extends_leaf = prior.is_none() && parent.is_some() && parent == self.state.branch_leaf;
        self.state.branch_leaf = Some(uuid.to_string());
        if !extends_leaf {
            self.rebuild_claude_branch(&mut out);
        }
        out.records.push(SourceRecord {
            evidence_key: key.clone(),
            kind: if kind == "user" {
                "user_turn".into()
            } else {
                "assistant_turn".into()
            },
            role: Some(kind.to_string()),
            turn_index: Some(seq),
            parent_key: parent.map(|parent| format!("claude:{}:{}", self.path_identity, parent)),
            branch: Some(self.path_identity.clone()),
            text,
            completeness: "complete".into(),
            revision: 1,
        });
        out
    }

    /// The nearest ancestor of a record that carries evidence. A parent that was
    /// never seen is returned as is. A compaction boundary has no parent of its
    /// own but names the turn it continues from.
    fn claude_parent(&self, value: &serde_json::Value) -> Option<String> {
        let parent = ["parentUuid", "logicalParentUuid"]
            .into_iter()
            .find_map(|name| value.get(name).and_then(|value| value.as_str()))?;
        if self.state.nodes.contains_key(parent) {
            return Some(parent.to_string());
        }
        // The parent is almost always the record just before this one.
        match self
            .state
            .links
            .iter()
            .rev()
            .find(|(uuid, _)| uuid == parent)
        {
            Some((_, ancestor)) => ancestor.clone(),
            None => Some(parent.to_string()),
        }
    }

    /// Remember where a record without evidence sits in the parent chain.
    fn link_claude_record(&mut self, value: &serde_json::Value, uuid: &str) {
        const MAX_LINKS: usize = 2_048;
        let ancestor = self.claude_parent(value);
        self.state.links.push_back((uuid.to_string(), ancestor));
        if self.state.links.len() > MAX_LINKS {
            self.state.links.pop_front();
        }
    }

    /// Mark nodes off the active parent chain as abandoned and nodes that
    /// returned to it as complete. When the chain cannot be followed to its
    /// root, because a parent was never seen or `MAX_BRANCH_NODES` was reached,
    /// nodes older than that point keep their state rather than being guessed.
    fn rebuild_claude_branch(&mut self, out: &mut LineParse) {
        const MAX_BRANCH_NODES: usize = 4_096;
        let mut active = std::collections::HashSet::new();
        let mut cursor = self.state.branch_leaf.clone();
        let mut oldest_known = i64::MAX;
        let mut reached_root = true;
        while let Some(uuid) = cursor {
            let Some(node) = self.state.nodes.get(&uuid) else {
                reached_root = false;
                break;
            };
            if active.len() >= MAX_BRANCH_NODES {
                reached_root = false;
                break;
            }
            oldest_known = oldest_known.min(node.order);
            cursor = node.parent.clone();
            if !active.insert(uuid) {
                break;
            }
        }
        for (uuid, node) in self.state.nodes.iter_mut() {
            let should_be_active = active.contains(uuid);
            if should_be_active == node.active
                || (!should_be_active && !reached_root && node.order < oldest_known)
            {
                continue;
            }
            node.active = should_be_active;
            let completeness = if should_be_active {
                "complete"
            } else {
                "abandoned"
            };
            out.corrections
                .push((node.key.clone(), completeness.into()));
        }
    }

    fn parse_antigravity(&mut self, line: &str) -> LineParse {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            return LineParse {
                skip: Some("malformed_record"),
                ..LineParse::default()
            };
        };
        let Some(step_index) = value.get("step_index").and_then(|value| value.as_i64()) else {
            return LineParse {
                skip: Some("ignored_record"),
                ..LineParse::default()
            };
        };
        let source = value
            .get("source")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let kind = value
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let done = value
            .get("status")
            .and_then(|value| value.as_str())
            .is_none_or(|status| status == "DONE");
        // Only the user's own prompt and the model's reply are turns; every
        // other step is tool output, and an unfinished step is revised later.
        let role = match (source, kind) {
            _ if !done => None,
            ("USER" | "HUMAN" | "USER_EXPLICIT", "USER_INPUT") => Some("user"),
            ("MODEL", "PLANNER_RESPONSE") => Some("assistant"),
            _ => None,
        };
        let mut text = block_text(value.get("content"));
        if role == Some("user")
            && let Some((_, request)) = text.split_once("<USER_REQUEST>")
            && let Some((request, _)) = request.split_once("</USER_REQUEST>")
        {
            // The prompt is wrapped, followed by settings and expansions.
            text = request.trim().to_string();
        }
        let Some(role) = role.filter(|_| !text.trim().is_empty()) else {
            return LineParse {
                skip: Some("ignored_record"),
                ..LineParse::default()
            };
        };
        let seq = self.next_seq();
        let mut out = LineParse::default();
        if role == "user" {
            self.state.turn_index += 1;
            let key = self.evidence(&format!("user:{step_index}"));
            self.state.last_user_key = Some(key.clone());
            self.state.steps.insert(
                step_index,
                StepState {
                    turn_index: self.state.turn_index,
                    key: key.clone(),
                },
            );
            out.records.push(SourceRecord {
                evidence_key: key,
                kind: "user_turn".into(),
                role: Some("user".into()),
                turn_index: Some(self.state.turn_index),
                parent_key: None,
                branch: None,
                text,
                completeness: "complete".into(),
                revision: 1,
            });
        } else {
            let turn_index = self
                .state
                .steps
                .range(..step_index)
                .next_back()
                .map(|(_, step)| step.turn_index)
                .unwrap_or(self.state.turn_index);
            if let Some(prior) = self.state.steps.get(&step_index)
                && prior.turn_index == turn_index
            {
                // A revision of the same step replaces the prior evidence.
                out.corrections
                    .push((prior.key.clone(), "abandoned".into()));
            }
            let key = self.evidence(&format!("assistant:{step_index}:{seq}"));
            self.state.steps.insert(
                step_index,
                StepState {
                    turn_index,
                    key: key.clone(),
                },
            );
            out.records.push(SourceRecord {
                evidence_key: key,
                kind: "assistant_turn".into(),
                role: Some("assistant".into()),
                turn_index: Some(turn_index),
                parent_key: self.state.last_user_key.clone(),
                branch: None,
                text,
                completeness: "complete".into(),
                revision: 1,
            });
        }
        out
    }
}

fn block_text(content: Option<&serde_json::Value>) -> String {
    match content {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Array(blocks)) => {
            let mut parts = Vec::new();
            for block in blocks {
                // Tool output travels in a user message but is not user text.
                if block.get("type").and_then(|value| value.as_str()) == Some("tool_result") {
                    continue;
                }
                if let Some(text) = block.get("text").and_then(|value| value.as_str())
                    && block.get("type").and_then(|value| value.as_str()) != Some("toolCall")
                {
                    parts.push(text.to_string());
                } else if let Some(text) = block.get("content").and_then(|value| value.as_str()) {
                    parts.push(text.to_string());
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

fn tool_calls(content: Option<&serde_json::Value>) -> Vec<String> {
    let Some(serde_json::Value::Array(blocks)) = content else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter(|block| block.get("type").and_then(|value| value.as_str()) == Some("toolCall"))
        .filter_map(|block| {
            let name = block.get("name").and_then(|value| value.as_str())?;
            if !matches!(name, "write" | "edit" | "read") {
                return None;
            }
            let arguments = block.get("arguments")?;
            let path = arguments
                .get("path")
                .or_else(|| arguments.get("filePath"))
                .and_then(|value| value.as_str())?;
            if path.trim().is_empty() {
                return None;
            }
            Some(format!("{name}: {path}"))
        })
        .collect()
}

/// Whether the first complete record identifies this client's format.
pub fn matches_client(client: &str, line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    match client {
        "pi" => value.get("type").and_then(|value| value.as_str()) == Some("session"),
        "codex" => value.get("type").and_then(|value| value.as_str()) == Some("session_meta"),
        "claude" => {
            value
                .get("sessionId")
                .and_then(|value| value.as_str())
                .is_some()
                && matches!(
                    value.get("type").and_then(|value| value.as_str()),
                    Some("user") | Some("assistant")
                )
                // A subagent transcript names its parent session but is not it.
                && value.get("isSidechain").and_then(|value| value.as_bool()) != Some(true)
        }
        "antigravity" => value
            .get("step_index")
            .and_then(|value| value.as_i64())
            .is_some(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pai_and_codex_headers_carry_identity() {
        let mut pi = LineParser::new("pi", "path", ParserState::default());
        let header = pi.parse(r#"{"type":"session","id":"pi-1","cwd":"/work"}"#);
        assert_eq!(header.native_identity.as_deref(), Some("pi-1"));
        let mut codex = LineParser::new("codex", "path", ParserState::default());
        let header = codex.parse(r#"{"type":"session_meta","payload":{"id":"cx-1"}}"#);
        assert_eq!(header.native_identity.as_deref(), Some("cx-1"));
    }

    #[test]
    fn client_matching_is_format_based() {
        assert!(matches_client("pi", r#"{"type":"session","id":"x"}"#));
        assert!(!matches_client(
            "pi",
            r#"{"type":"session_meta","payload":{}}"#
        ));
        assert!(matches_client(
            "codex",
            r#"{"type":"session_meta","payload":{}}"#
        ));
        assert!(matches_client(
            "claude",
            r#"{"type":"user","sessionId":"s"}"#
        ));
        assert!(matches_client("antigravity", r#"{"step_index":1}"#));
    }

    #[test]
    fn claude_branch_marks_off_chain_nodes_abandoned() {
        let mut parser = LineParser::new("claude", "s1", ParserState::default());
        parser.parse(r#"{"type":"user","uuid":"a","sessionId":"s1","message":{"content":"root"}}"#);
        parser.parse(
            r#"{"type":"assistant","uuid":"b","parentUuid":"a","message":{"content":"main"}}"#,
        );
        // A sibling branch replaces the active leaf; the main chain stays active.
        let sibling = parser.parse(
            r#"{"type":"assistant","uuid":"c","parentUuid":"a","message":{"content":"side"}}"#,
        );
        let _ = sibling;
        let back = parser.parse(
            r#"{"type":"assistant","uuid":"d","parentUuid":"b","message":{"content":"back on chain"}}"#,
        );
        assert!(
            back.corrections
                .iter()
                .any(|(_, completeness)| completeness == "abandoned")
        );
        assert!(
            parser.state.nodes["b"].active,
            "the main chain stays active"
        );
        assert!(
            !parser.state.nodes["c"].active,
            "the side branch is abandoned"
        );
        assert!(
            parser.state.nodes["d"].active,
            "the returning node is active"
        );
    }

    #[test]
    fn antigravity_maps_steps_to_turns() {
        let mut parser = LineParser::new("antigravity", "export", ParserState::default());
        parser.parse(r#"{"step_index":1,"type":"USER_INPUT","source":"USER","content":"hello"}"#);
        let reply = parser
            .parse(r#"{"step_index":2,"type":"PLANNER_RESPONSE","source":"MODEL","content":"hi"}"#);
        assert_eq!(reply.records[0].turn_index, Some(1));
        assert_eq!(reply.records[0].kind, "assistant_turn");
    }

    fn claude(lines: &[&str]) -> (LineParser, std::collections::HashMap<String, String>) {
        let mut parser = LineParser::new("claude", "s1", ParserState::default());
        let mut state = std::collections::HashMap::new();
        for line in lines {
            let parsed = parser.parse(line);
            for record in parsed.records {
                state.insert(record.evidence_key, (record.text, record.completeness));
            }
            for (key, completeness) in parsed.corrections {
                if let Some(entry) = state.get_mut(&key) {
                    entry.1 = completeness;
                }
            }
        }
        (parser, state.into_values().collect())
    }

    #[test]
    fn claude_tool_use_keeps_earlier_turns_and_drops_tool_output() {
        let (_, turns) = claude(&[
            r#"{"type":"user","uuid":"a","parentUuid":null,"message":{"content":"first ask"}}"#,
            r#"{"type":"attachment","uuid":"x","parentUuid":"a"}"#,
            r#"{"type":"assistant","uuid":"b","parentUuid":"x","message":{"content":[{"type":"tool_use","id":"t","name":"Bash","input":{}}]}}"#,
            r#"{"type":"user","uuid":"c","parentUuid":"b","message":{"content":[{"type":"tool_result","content":"Always use the output"}]}}"#,
            r#"{"type":"assistant","uuid":"d","parentUuid":"c","message":{"content":[{"type":"text","text":"reply"}]}}"#,
            r#"{"type":"system","subtype":"compact_boundary","uuid":"e","parentUuid":null,"logicalParentUuid":"d"}"#,
            r#"{"type":"user","isCompactSummary":true,"uuid":"f","parentUuid":"e","message":{"content":"summary"}}"#,
            r#"{"type":"user","isSidechain":true,"uuid":"s","parentUuid":null,"message":{"content":"subagent prompt"}}"#,
            r#"{"type":"user","uuid":"g","parentUuid":"f","message":{"content":"second ask"}}"#,
        ]);
        let mut found: Vec<(&str, &str)> = turns
            .iter()
            .map(|(text, completeness)| (text.as_str(), completeness.as_str()))
            .collect();
        found.sort_unstable();
        assert_eq!(
            found,
            [
                ("first ask", "complete"),
                ("reply", "complete"),
                ("second ask", "complete"),
            ]
        );
    }

    #[test]
    fn claude_returning_to_a_branch_restores_its_evidence() {
        let (_, turns) = claude(&[
            r#"{"type":"user","uuid":"a","message":{"content":"root"}}"#,
            r#"{"type":"assistant","uuid":"b","parentUuid":"a","message":{"content":"main"}}"#,
            r#"{"type":"assistant","uuid":"c","parentUuid":"a","message":{"content":"side"}}"#,
            r#"{"type":"user","uuid":"d","parentUuid":"b","message":{"content":"back"}}"#,
        ]);
        assert_eq!(turns["main"], "complete");
        assert_eq!(turns["side"], "abandoned");
    }

    #[test]
    fn claude_unknown_parent_does_not_abandon_older_turns() {
        let (_, turns) = claude(&[
            r#"{"type":"user","uuid":"a","message":{"content":"old"}}"#,
            r#"{"type":"user","uuid":"b","parentUuid":"never-seen","message":{"content":"new"}}"#,
        ]);
        assert_eq!(turns["old"], "complete");
    }

    #[test]
    fn claude_long_sessions_keep_their_oldest_turns() {
        let lines: Vec<String> = (0..4_200)
            .map(|index| {
                let parent = match index {
                    0 => "null".to_string(),
                    // The last record forks, which forces a full rebuild.
                    4_199 => "\"u4197\"".to_string(),
                    _ => format!("\"u{}\"", index - 1),
                };
                format!(
                    r#"{{"type":"user","uuid":"u{index}","parentUuid":{parent},"message":{{"content":"turn {index}"}}}}"#
                )
            })
            .collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let (_, turns) = claude(&lines);
        assert_eq!(turns["turn 0"], "complete");
        assert_eq!(turns["turn 4198"], "abandoned");
    }

    #[test]
    fn antigravity_reads_the_explicit_prompt_and_ignores_tool_steps() {
        let mut parser = LineParser::new("antigravity", "export", ParserState::default());
        let prompt = parser.parse(r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>Remember SQLite</USER_REQUEST><ADDITIONAL_METADATA>x</ADDITIONAL_METADATA>"}"#);
        assert_eq!(prompt.records[0].kind, "user_turn");
        assert_eq!(prompt.records[0].text, "Remember SQLite");
        for ignored in [
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"RUNNING","content":"partial"}"#,
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","content":"tool output"}"#,
        ] {
            assert!(parser.parse(ignored).records.is_empty());
        }
    }
}
