use super::{ProviderInfo, SessionSnapshotLoad};
use crate::commands::multi_provider::finalize_loaded_messages;

#[path = "codex_prompt_state.rs"]
mod prompt_state;

#[path = "codex_session_source.rs"]
mod session_source;
pub(crate) use session_source::{load as load_session_source, CodexSessionSource};

#[path = "codex_indexed_sessions.rs"]
mod indexed_sessions;
pub(crate) use indexed_sessions::{indexed_session_ids, unique_indexed_project_source};

#[cfg(test)]
#[path = "codex_prompt_prototype.rs"]
mod prompt_prototype;

fn finalize_snapshot_messages(
    messages: Vec<crate::models::ClaudeMessage>,
) -> Vec<crate::models::ClaudeMessage> {
    prompt_state::capture_before_finalization(&messages);
    finalize_loaded_messages(messages)
}

#[path = "codex_subagent_activity.rs"]
mod subagent_activity;
use crate::models::{
    previous_titles_from_transitions, push_title_transition, ClaudeMessage, ClaudeProject,
    ClaudeSession, InferenceCost, InferenceMetadata, InferenceUsage, RecordRef, SubagentProvenance,
    TokenUsage,
};
use crate::utils::{
    build_provider_message, estimate_message_count_from_size, find_line_ranges,
    is_symlink_or_reparse, search_json_value_case_insensitive,
};
use base64::prelude::{Engine as _, BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use memchr::{memchr_iter, memmem};
use memmap2::Mmap;
use quick_xml::de::from_str as from_xml_str;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
pub(crate) use subagent_activity::load as load_subagent_activity;
use walkdir::WalkDir;

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(test)]
thread_local! {
    static LOGICAL_ROLLOUT_MATERIALIZATION_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static COMPRESSED_ROLLOUT_DECOMPRESSION_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

use crate::commands::session::NativeRenameResult;

const STATE_DB_FILENAME: &str = "state_5.sqlite";
const SESSION_INDEX_FILENAME: &str = "session_index.jsonl";
const EXTERNAL_AGENT_IMPORTS_FILENAME: &str = "external_agent_session_imports.json";
const SESSION_METADATA_CACHE_FILENAME: &str = ".claude-code-history-viewer-session-cache.json";
const SESSION_METADATA_CACHE_VERSION: u32 = 4;
const AUTHORED_USER_SUBTYPE: &str = "authored_user";
const INJECTED_CONTEXT_SUBTYPE: &str = "injected_context";
const HOOK_PROMPT_SUBTYPE: &str = "hook_prompt";
const STEER_SUBTYPE: &str = "steer";
const ASYNC_DELIVERY_SUBTYPE: &str = "async_delivery";
pub(super) const FINAL_AGENT_MESSAGE_SHA256: &str = "finalAgentMessageSha256";
const SNAPSHOT_CURSOR_VERSION: u32 = 30;
const MAX_SNAPSHOT_CURSOR_BYTES: usize = 64 * 1024;
const MAX_DETACHED_ACTIVE_LANES: usize = 64;
const MAX_QUESTION_REPLY_PROOFS: usize = 64;
const SUPPLEMENTAL_HISTORY_MAX_CAPTURED_DECODED_BYTES: usize = 512 * 1024 * 1024;
const SUPPLEMENTAL_HISTORY_MAX_REPLAYED_DECODED_BYTES: usize = 2 * 1024 * 1024 * 1024;
const SUPPLEMENTAL_HISTORY_MAX_GROUPS: usize = 64;
/// Snapshot date of the published Codex `ChatGPT` credit rate card used below.
const CODEX_CREDIT_RATE_CARD_VERSION: &str = "2026-07-31";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct CodexFinalResponseOwnership {
    #[serde(default)]
    allow_final_response: bool,
    #[serde(default)]
    carrier_allows_final_response: bool,
}

impl CodexFinalResponseOwnership {
    fn is_eligible(&self) -> bool {
        self.allow_final_response && self.carrier_allows_final_response
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CodexParserState {
    session_id: String,
    meta_seen: bool,
    #[serde(flatten)]
    final_response: CodexFinalResponseOwnership,
    #[serde(default)]
    forked_from_session_id: Option<String>,
    #[serde(default)]
    fork_replay_seen: bool,
    #[serde(default)]
    fork_transition_seen: bool,
    current_inference: InferenceMetadata,
    prev_input_tokens: u32,
    prev_output_tokens: u32,
    prev_cached_tokens: u32,
    prev_cache_write_tokens: u32,
    prev_reasoning_tokens: u32,
    #[serde(default)]
    pending_usage: CodexTokenUsage,
    msg_counter: u64,
}

impl CodexParserState {
    fn initial(path: &Path) -> Self {
        Self {
            session_id: session_id_from_rollout_filename(path).unwrap_or_default(),
            meta_seen: false,
            final_response: CodexFinalResponseOwnership::default(),
            forked_from_session_id: None,
            fork_replay_seen: false,
            fork_transition_seen: false,
            current_inference: InferenceMetadata::default(),
            prev_input_tokens: 0,
            prev_output_tokens: 0,
            prev_cached_tokens: 0,
            prev_cache_write_tokens: 0,
            prev_reasoning_tokens: 0,
            pending_usage: CodexTokenUsage::default(),
            msg_counter: 0,
        }
    }
}

#[derive(Debug)]
struct PendingForkRollback {
    message_index: usize,
    replacement_task_started: bool,
}

#[derive(Debug)]
struct PendingForkBranch {
    message_index: usize,
    turn_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CodexDetachedActiveLane {
    turn_id: String,
    authored_user_count: usize,
    overlap_ambiguous: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CodexParserCheckpoint {
    byte_offset: u64,
    replace_from: usize,
    #[serde(default)]
    source_line: usize,
    state: CodexParserState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    detached_active_lanes: Vec<CodexDetachedActiveLane>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CodexSnapshotCursor {
    version: u32,
    provider: String,
    canonical_path: String,
    accepted_len: u64,
    accepted_digest: String,
    accepted_source_line: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    question_reply_proofs: Vec<CodexQuestionReplyProof>,
    checkpoint: CodexParserCheckpoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lineage: Option<Vec<CodexSnapshotLineageSegment>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CodexQuestionReplyProof {
    source_line: usize,
    record_digest: String,
    projection_digest: Option<String>,
}

struct CodexReplayContext<'a> {
    question_reply_proofs: &'a [CodexQuestionReplyProof],
    accepted_len: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CodexSnapshotLineageSegment {
    canonical_path: String,
    accepted_len: u64,
    accepted_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encoded_proof: Option<CodexCompressedPrefixProof>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CodexCompressedPrefixProof {
    encoded_len: u64,
    bound_digest: String,
}

struct CodexEncodedIdentity {
    len: u64,
    digest: blake3::Hash,
}

impl CodexEncodedIdentity {
    fn bind_prefix(&self, accepted_len: u64, accepted_digest: &str) -> CodexCompressedPrefixProof {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"codex-compressed-lineage-prefix-v1\0");
        hasher.update(&self.len.to_le_bytes());
        hasher.update(self.digest.as_bytes());
        hasher.update(&accepted_len.to_le_bytes());
        hasher.update(accepted_digest.as_bytes());
        CodexCompressedPrefixProof {
            encoded_len: self.len,
            bound_digest: BASE64_URL_SAFE_NO_PAD.encode(hasher.finalize().as_bytes()),
        }
    }
}

struct CodexParseOutcome {
    messages: Vec<ClaudeMessage>,
    source_spans: Vec<(usize, usize)>,
    diagnostics: Vec<CodexAuthorshipDiagnostic>,
    checkpoint: CodexParserCheckpoint,
    completed_task_replay: Option<(CodexParserCheckpoint, Vec<CodexQuestionReplyProof>)>,
    accepted_len: usize,
    accepted_source_line: usize,
    question_reply_proofs: Vec<CodexQuestionReplyProof>,
}

#[derive(Debug, Clone)]
struct NativeTitle {
    title: String,
    is_renamed: bool,
    title_history: Vec<String>,
}

#[derive(Debug)]
struct SqliteTitle {
    title: String,
    preview: String,
    name: Option<String>,
    history_mode: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct CodexHistoryBase {
    thread_id: String,
    end_ordinal_exclusive: u64,
    end_byte_offset: u64,
}

#[derive(Clone, Debug)]
struct CodexRolloutHeader {
    session_id: String,
    cwd: Option<String>,
    forked_from_id: Option<String>,
    allow_final_response: bool,
    subagent_provenance: Option<SubagentProvenance>,
    history_mode: Option<String>,
    history_base: Option<CodexHistoryBase>,
    first_ordinal: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CodexSubagentRelation {
    pub(crate) actual_session_id: String,
    pub(crate) file_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) forked_from_id: Option<String>,
    pub(crate) subagent_provenance: SubagentProvenance,
}

#[derive(Clone, Debug)]
struct RolloutFileIdentity {
    thread_id: String,
    rollout_id: String,
    ordering_key: String,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CodexSessionHistory {
    #[serde(rename = "schemaVersion")]
    pub(crate) schema_version: u32,
    pub(crate) provider: &'static str,
    #[serde(rename = "sessionId")]
    pub(crate) session_id: String,
    pub(crate) primary: Vec<ClaudeMessage>,
    pub(crate) supplemental: Vec<CodexSupplementalHistoryGroup>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexSupplementalHistoryGroup {
    pub(crate) reason: &'static str,
    pub(crate) carrier: CodexSupplementalCarrier,
    pub(crate) accepted_prefix: CodexSourceBounds,
    pub(crate) tail: CodexSourceBounds,
    pub(crate) source_fingerprint: CodexSourceFingerprint,
    pub(crate) anchors: CodexSupplementalAnchors,
    pub(crate) messages: Vec<ClaudeMessage>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CodexSupplementalCarrier {
    pub(crate) scheme: &'static str,
    pub(crate) id: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexSourceBounds {
    pub(crate) byte_start: u64,
    pub(crate) byte_end_exclusive: u64,
    pub(crate) ordinal_start: u64,
    pub(crate) ordinal_end_exclusive: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexSourceFingerprint {
    pub(crate) algorithm: &'static str,
    pub(crate) encoding: &'static str,
    pub(crate) byte_domain: &'static str,
    pub(crate) byte_length: u64,
    pub(crate) value: String,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CodexSupplementalAnchors {
    pub(crate) before: RecordRef,
    pub(crate) after: RecordRef,
}

#[derive(Debug)]
struct CapturedCodexLineageCarrier {
    canonical_path: PathBuf,
    identity: RolloutFileIdentity,
    header: CodexRolloutHeader,
    history_base: Option<CodexHistoryBase>,
    bytes: Vec<u8>,
    accepted_len: usize,
    metadata: std::fs::Metadata,
}

struct CodexLineageCapture {
    carriers: Vec<CapturedCodexLineageCarrier>,
    remaining_decoded_bytes: usize,
}

struct PendingCodexSupplementalGroup {
    carrier: CodexSupplementalCarrier,
    accepted_prefix: CodexSourceBounds,
    tail: CodexSourceBounds,
    source_fingerprint: CodexSourceFingerprint,
    boundary_projection: Vec<ClaudeMessage>,
    messages: Vec<ClaudeMessage>,
}

#[derive(Debug)]
struct SqliteRolloutSelection {
    rollout_path: PathBuf,
    history_mode: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SessionIndexEntry {
    id: String,
    thread_name: String,
}

#[derive(Debug)]
struct IndexedName {
    latest: String,
    changed: bool,
    transitions: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ExternalAgentImportLedger {
    #[serde(default)]
    records: Vec<ExternalAgentImportRecord>,
}

#[derive(Debug, Deserialize)]
struct ExternalAgentImportRecord {
    source_path: String,
    imported_thread_id: String,
}

#[derive(Debug)]
struct PendingCodexUserMessage {
    message_index: usize,
    message_id: String,
    native_record_id: Option<String>,
    source_line: usize,
    response_text: Option<String>,
    single_text_carrier: bool,
    authored_turn_id: Option<String>,
    precedes_input_boundary: bool,
    terminal_evidence: TerminalContextEvidence,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexAuthorshipDiagnostic {
    pub(crate) kind: String,
    pub(crate) message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) provider_turn_id: Option<String>,
    pub(crate) source_line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) discriminator: Option<String>,
}

#[derive(Debug)]
pub(crate) struct CodexAuthorshipAuditProjection {
    pub(crate) session_id: String,
    pub(crate) messages: Vec<ClaudeMessage>,
    pub(crate) diagnostics: Vec<CodexAuthorshipDiagnostic>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalContextEvidence {
    AwaitingBoundary,
    AwaitingSameTurnActivity,
    SameTurnActivitySeen,
    Invalid,
}

impl TerminalContextEvidence {
    fn observe_boundary(&mut self) {
        *self = match self {
            Self::AwaitingBoundary | Self::AwaitingSameTurnActivity => {
                Self::AwaitingSameTurnActivity
            }
            Self::SameTurnActivitySeen | Self::Invalid => Self::Invalid,
        };
    }

    fn observe_same_turn_activity(&mut self) {
        *self = match self {
            Self::AwaitingSameTurnActivity | Self::SameTurnActivitySeen => {
                Self::SameTurnActivitySeen
            }
            Self::AwaitingBoundary | Self::Invalid => Self::Invalid,
        };
    }

    fn invalidate(&mut self) {
        *self = Self::Invalid;
    }
}

fn bounded_discriminator(value: Option<&str>) -> Option<String> {
    const MAX_DISCRIMINATOR_CHARS: usize = 128;
    value
        .filter(|value| !value.is_empty())
        .map(|value| value.chars().take(MAX_DISCRIMINATOR_CHARS).collect())
}

fn invalidate_pending_authorship(
    pending: &mut [PendingCodexUserMessage],
    diagnostics: &mut Vec<CodexAuthorshipDiagnostic>,
    kind: &str,
    source_line: usize,
    discriminator: Option<&str>,
) {
    for candidate in pending {
        if candidate.terminal_evidence == TerminalContextEvidence::Invalid {
            continue;
        }
        candidate.terminal_evidence.invalidate();
        diagnostics.push(CodexAuthorshipDiagnostic {
            kind: kind.to_string(),
            message_id: candidate.message_id.clone(),
            provider_turn_id: candidate.authored_turn_id.clone(),
            source_line,
            discriminator: bounded_discriminator(discriminator),
        });
    }
}

fn diagnose_unresolved_candidate(
    candidate: &PendingCodexUserMessage,
    diagnostics: &mut Vec<CodexAuthorshipDiagnostic>,
    kind: &str,
    source_line: usize,
) {
    if candidate.terminal_evidence != TerminalContextEvidence::Invalid {
        diagnostics.push(CodexAuthorshipDiagnostic {
            kind: kind.to_string(),
            message_id: candidate.message_id.clone(),
            provider_turn_id: candidate.authored_turn_id.clone(),
            source_line,
            discriminator: None,
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CodexAuthorshipLaneKey {
    Turn(String),
    Unscoped,
}

impl CodexAuthorshipLaneKey {
    fn turn_id(&self) -> Option<&str> {
        match self {
            Self::Turn(turn_id) => Some(turn_id),
            Self::Unscoped => None,
        }
    }
}

#[derive(Debug, Default)]
struct CodexAuthorshipLane {
    active: bool,
    authored_user_count: usize,
    pending_user_messages: Vec<PendingCodexUserMessage>,
}

#[derive(Debug, Default)]
struct CodexAuthorshipTracker {
    lanes: HashMap<CodexAuthorshipLaneKey, CodexAuthorshipLane>,
}

impl CodexAuthorshipTracker {
    fn from_detached_active_lanes(lanes: &[CodexDetachedActiveLane]) -> Self {
        Self {
            lanes: lanes
                .iter()
                .map(|lane| {
                    (
                        CodexAuthorshipLaneKey::Turn(lane.turn_id.clone()),
                        CodexAuthorshipLane {
                            active: true,
                            authored_user_count: lane.authored_user_count,
                            pending_user_messages: Vec::new(),
                        },
                    )
                })
                .collect(),
        }
    }

    fn detached_active_lanes(
        &self,
        active_turn_order: &[String],
        overlap_ambiguous_turns: &HashSet<String>,
    ) -> Option<Vec<CodexDetachedActiveLane>> {
        if active_turn_order.is_empty()
            || active_turn_order.len() > MAX_DETACHED_ACTIVE_LANES
            || self
                .lanes
                .values()
                .any(|lane| !lane.pending_user_messages.is_empty())
        {
            return None;
        }

        let active_lane_ids = self
            .lanes
            .iter()
            .filter_map(|(key, lane)| lane.active.then_some(key.turn_id()).flatten())
            .collect::<HashSet<_>>();
        if active_lane_ids.len() != active_turn_order.len()
            || active_turn_order
                .iter()
                .any(|turn_id| !active_lane_ids.contains(turn_id.as_str()))
        {
            return None;
        }

        active_turn_order
            .iter()
            .map(|turn_id| {
                let lane = self
                    .lanes
                    .get(&CodexAuthorshipLaneKey::Turn(turn_id.clone()))?;
                lane.active.then(|| CodexDetachedActiveLane {
                    turn_id: turn_id.clone(),
                    authored_user_count: lane.authored_user_count,
                    overlap_ambiguous: overlap_ambiguous_turns.contains(turn_id),
                })
            })
            .collect()
    }

    fn start_turn(
        &mut self,
        turn_id: &str,
        diagnostics: &mut Vec<CodexAuthorshipDiagnostic>,
        source_line: usize,
    ) {
        for (lane_key, lane) in &mut self.lanes {
            let preserve_active_explicit_lane =
                matches!(lane_key, CodexAuthorshipLaneKey::Turn(_)) && lane.active;
            if !preserve_active_explicit_lane {
                invalidate_pending_authorship(
                    &mut lane.pending_user_messages,
                    diagnostics,
                    "unresolved-before-task-start",
                    source_line,
                    Some(turn_id),
                );
                lane.pending_user_messages.clear();
            }
        }
        let key = CodexAuthorshipLaneKey::Turn(turn_id.to_string());
        if let Some(previous) = self.lanes.remove(&key) {
            for candidate in &previous.pending_user_messages {
                diagnose_unresolved_candidate(
                    candidate,
                    diagnostics,
                    "unresolved-before-task-restart",
                    source_line,
                );
            }
        }
        self.lanes.insert(
            key,
            CodexAuthorshipLane {
                active: true,
                ..CodexAuthorshipLane::default()
            },
        );
    }

    fn push_candidate(&mut self, candidate: PendingCodexUserMessage) {
        let key = candidate
            .authored_turn_id
            .as_deref()
            .map(|turn_id| CodexAuthorshipLaneKey::Turn(turn_id.to_string()))
            .or_else(|| {
                self.sole_active_turn_id()
                    .map(|turn_id| CodexAuthorshipLaneKey::Turn(turn_id.to_string()))
            })
            .unwrap_or(CodexAuthorshipLaneKey::Unscoped);
        self.lanes
            .entry(key)
            .or_default()
            .pending_user_messages
            .push(candidate);
    }

    fn most_recent_pending_key(&self) -> Option<CodexAuthorshipLaneKey> {
        self.lanes
            .iter()
            .filter_map(|(key, lane)| {
                lane.pending_user_messages
                    .last()
                    .map(|candidate| (key, candidate.source_line))
            })
            .max_by_key(|(_, source_line)| *source_line)
            .map(|(key, _)| key.clone())
    }

    fn has_active_turns(&self) -> bool {
        self.lanes.values().any(|lane| lane.active)
    }

    fn is_quiescent(&self) -> bool {
        !self.has_active_turns()
            && self
                .lanes
                .values()
                .all(|lane| lane.pending_user_messages.is_empty())
    }

    fn active_turn_ids(&self) -> impl Iterator<Item = &str> {
        self.lanes
            .iter()
            .filter_map(|(key, lane)| if lane.active { key.turn_id() } else { None })
    }

    fn sole_active_turn_id(&self) -> Option<&str> {
        let mut turn_ids = self.active_turn_ids();
        let turn_id = turn_ids.next()?;
        turn_ids.next().is_none().then_some(turn_id)
    }

    fn invalidate_all(
        &mut self,
        diagnostics: &mut Vec<CodexAuthorshipDiagnostic>,
        kind: &str,
        source_line: usize,
        discriminator: Option<&str>,
    ) {
        for lane in self.lanes.values_mut() {
            invalidate_pending_authorship(
                &mut lane.pending_user_messages,
                diagnostics,
                kind,
                source_line,
                discriminator,
            );
        }
    }
}

fn detached_active_lanes_are_valid(lanes: &[CodexDetachedActiveLane]) -> bool {
    if lanes.len() > MAX_DETACHED_ACTIVE_LANES {
        return false;
    }
    let mut seen = HashSet::with_capacity(lanes.len());
    lanes.iter().all(|lane| {
        !lane.turn_id.is_empty() && lane.turn_id.len() <= 256 && seen.insert(lane.turn_id.as_str())
    })
}

fn structural_provider_turn_id(value: &Value) -> Option<&str> {
    let payload = value.get("payload")?;
    non_empty_string(payload.get("turn_id")).or_else(|| {
        non_empty_string(
            payload
                .get("internal_chat_message_metadata_passthrough")
                .and_then(|metadata| metadata.get("turn_id")),
        )
    })
}

fn detached_lane_prefix_is_stable(
    messages: &[ClaudeMessage],
    inferred_provider_turn_messages: &HashSet<usize>,
    detached_active_lanes: &[CodexDetachedActiveLane],
) -> bool {
    let detached_turn_ids = detached_active_lanes
        .iter()
        .map(|lane| lane.turn_id.as_str())
        .collect::<HashSet<_>>();
    inferred_provider_turn_messages.iter().all(|message_index| {
        let Some(message) = messages.get(*message_index) else {
            return false;
        };
        message
            .data
            .as_ref()
            .and_then(|data| data.get("providerTurnId"))
            .and_then(Value::as_str)
            .map_or(true, |turn_id| !detached_turn_ids.contains(turn_id))
    })
}

fn codex_user_response_text(payload: &Value) -> Option<String> {
    let text = payload
        .get("content")?
        .as_array()?
        .iter()
        .filter_map(|item| {
            matches!(
                item.get("type").and_then(Value::as_str),
                Some("input_text" | "text")
            )
            .then(|| item.get("text").and_then(Value::as_str))
            .flatten()
        })
        .collect::<String>();
    (!text.is_empty()).then_some(text)
}

fn codex_authored_turn_id(payload: &Value) -> Option<String> {
    payload
        .get("internal_chat_message_metadata_passthrough")
        .and_then(|metadata| metadata.get("turn_id"))
        .and_then(Value::as_str)
        .filter(|turn_id| !turn_id.is_empty())
        .map(str::to_string)
}

fn non_empty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn sole_unambiguous_turn<'a>(active: &'a [String], ambiguous: &HashSet<String>) -> Option<&'a str> {
    let [turn] = active else { return None };
    (!ambiguous.contains(turn)).then_some(turn.as_str())
}

fn merge_codex_message_provenance(
    message: &mut ClaudeMessage,
    provider_turn_id: Option<&str>,
    client_message_id: Option<&str>,
) {
    let provider_turn_id = provider_turn_id.filter(|value| !value.is_empty());
    let client_message_id = client_message_id.filter(|value| !value.is_empty());
    if provider_turn_id.is_none() && client_message_id.is_none() {
        return;
    }

    let data = message
        .data
        .get_or_insert_with(|| Value::Object(serde_json::Map::new()));
    let Some(data) = data.as_object_mut() else {
        return;
    };
    if let Some(provider_turn_id) = provider_turn_id {
        data.entry("providerTurnId")
            .or_insert_with(|| Value::String(provider_turn_id.to_string()));
    }
    if let Some(client_message_id) = client_message_id {
        data.entry("clientMessageId")
            .or_insert_with(|| Value::String(client_message_id.to_string()));
    }
}

fn clear_inferred_codex_turn_provenance(message: &mut ClaudeMessage) {
    let Some(data) = message.data.as_mut().and_then(Value::as_object_mut) else {
        return;
    };
    data.remove("providerTurnId");
    data.remove("imageArtifacts");
    if data.is_empty() {
        message.data = None;
    }
}

struct CanonicalCodexUserMessage {
    id: Option<String>,
    client_id: Option<String>,
    turn_id: Option<String>,
    content: Option<Value>,
    response_text: Option<String>,
    single_text_carrier: bool,
}

fn codex_single_text_carrier(content: Option<&Value>) -> bool {
    match content {
        Some(Value::String(_)) => true,
        Some(Value::Array(blocks)) if blocks.len() == 1 => {
            matches!(
                blocks[0].get("type").and_then(Value::as_str),
                Some("input_text" | "text")
            ) && blocks[0].get("text").is_some_and(Value::is_string)
        }
        _ => false,
    }
}

struct CanonicalCodexUserProjectionContext<'a> {
    session_id: &'a str,
    line_timestamp: &'a str,
    counter: &'a mut u64,
    fallback_turn_id: Option<&'a str>,
    question_calls: &'a HashMap<String, Option<CodexQuestionCall>>,
    certified_reply: Option<&'a CodexQuestionReplyProof>,
}

struct CodexQuestionCall {
    source_line: usize,
    questions: Vec<String>,
}

/// Only a complete scalar or single text carrier can become question metadata.
/// The raw content remains authoritative and is never replaced by this projection.
fn codex_question_reply_body(content: Option<&Value>) -> Option<&str> {
    let content = content?;
    let text = match content {
        Value::String(text) => text.as_str(),
        Value::Array(blocks) if blocks.len() == 1 => {
            let block = &blocks[0];
            if block.get("type").and_then(Value::as_str) != Some("text") {
                return None;
            }
            block.get("text")?.as_str()?
        }
        _ => return None,
    };
    text.trim()
        .strip_prefix("<send_user_message_question_reply>")?
        .strip_suffix("</send_user_message_question_reply>")
}

fn record_codex_question_call(
    calls: &mut HashMap<String, Option<CodexQuestionCall>>,
    payload: &Value,
    source_line: usize,
) {
    if !matches!(
        payload.get("type").and_then(Value::as_str),
        Some("function_call" | "custom_tool_call")
    ) {
        return;
    }
    let Some(call_id) = non_empty_string(payload.get("call_id")) else {
        return;
    };
    if let Some(previous) = calls.get_mut(call_id) {
        // Even byte-identical duplicate calls leave the reference ambiguous.
        *previous = None;
        return;
    }
    let questions = (|| {
        if payload.get("type").and_then(Value::as_str) != Some("function_call")
            || payload.get("name").and_then(Value::as_str) != Some("request_user_input_async")
        {
            return None;
        }
        let arguments: Value = serde_json::from_str(payload.get("arguments")?.as_str()?).ok()?;
        let questions = arguments.get("questions")?.as_array()?;
        if questions.is_empty() {
            return None;
        }
        questions
            .iter()
            .map(|question| {
                let title = non_empty_string(question.get("title"))?;
                if let Some(options) = question.get("options") {
                    if !options.as_array()?.iter().all(Value::is_string) {
                        return None;
                    }
                }
                Some(title.to_string())
            })
            .collect::<Option<Vec<_>>>()
    })();
    calls.insert(
        call_id.to_string(),
        questions.map(|questions| CodexQuestionCall {
            source_line,
            questions,
        }),
    );
}

fn merge_codex_question_reply(
    message: &mut ClaudeMessage,
    calls: &HashMap<String, Option<CodexQuestionCall>>,
    source_line: usize,
    certified_reply: Option<&CodexQuestionReplyProof>,
) {
    if certified_reply.is_some_and(|proof| proof.projection_digest.is_none())
        || message
            .data
            .as_ref()
            .is_some_and(|data| data.get("promptArtifacts").is_some())
    {
        return;
    }
    let projection =
        codex_question_reply_projection(message.content.as_ref(), |call_id, index, question| {
            certified_reply.is_some()
                || calls
                    .get(call_id)
                    .and_then(Option::as_ref)
                    .is_some_and(|call| {
                        call.source_line < source_line
                            && call
                                .questions
                                .get(index)
                                .is_some_and(|title| title == question)
                    })
        })
        .filter(|projection| {
            certified_reply.map_or(true, |proof| {
                proof.projection_digest.as_ref()
                    == Some(&question_reply_projection_digest(projection))
            })
        });
    if let Some(projection) = projection {
        let data = message
            .data
            .get_or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(data) = data.as_object_mut() {
            data.insert("questionReply".to_string(), projection);
        }
    }
}

fn question_reply_projection_digest(projection: &Value) -> String {
    digest_bytes(projection.to_string().as_bytes())
}

fn codex_question_reply_projection(
    content: Option<&Value>,
    mut accepts: impl FnMut(&str, usize, &str) -> bool,
) -> Option<Value> {
    let body = codex_question_reply_body(content)?;
    let rows: Value = serde_json::from_str(body).ok()?;
    let rows = rows.as_array()?;
    if rows.is_empty() {
        return None;
    }
    let mut seen = HashSet::new();
    let mut replies = Vec::with_capacity(rows.len());
    for row in rows {
        let row = row.as_object()?;
        if row.len() != 3 {
            return None;
        }
        let identity: Value = serde_json::from_str(row.get("questionItemId")?.as_str()?).ok()?;
        let identity = identity.as_array()?;
        if identity.len() != 3 || identity[0].as_str()? != "request_user_input_async" {
            return None;
        }
        let call_id = identity[1].as_str()?;
        let index = usize::try_from(identity[2].as_u64()?).ok()?;
        let question = row.get("question")?.as_str()?;
        let answer = row.get("answer")?.as_str()?;
        if !seen.insert((call_id.to_string(), index)) || !accepts(call_id, index, question) {
            return None;
        }
        replies.push(serde_json::json!({"toolCallId":call_id,"questionIndex":index,"question":question,"answer":answer}));
    }
    Some(serde_json::json!({"toolName":"request_user_input_async","replies":replies}))
}

#[derive(Debug, Deserialize)]
#[serde(rename = "hook_prompt")]
struct CodexHookPromptXml {
    #[serde(rename = "@hook_run_id")]
    hook_run_id: String,
    #[serde(rename = "$text")]
    text: String,
}

fn codex_hook_prompt_fragments(payload: &Value) -> Option<Vec<CodexHookPromptXml>> {
    let content = payload.get("content")?.as_array()?;
    if content.is_empty() {
        return None;
    }
    content
        .iter()
        .map(|item| {
            if item.get("type").and_then(Value::as_str) != Some("input_text") {
                return None;
            }
            let text = item.get("text").and_then(Value::as_str)?.trim();
            let fragment = from_xml_str::<CodexHookPromptXml>(text).ok()?;
            (!fragment.hook_run_id.trim().is_empty()).then_some(fragment)
        })
        .collect()
}

fn legacy_user_event_content(event_payload: &Value) -> Option<Value> {
    let message = event_payload.get("message").and_then(Value::as_str)?;
    let mut content = vec![serde_json::json!({ "type": "text", "text": message })];

    for image in event_payload
        .get("images")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|image| !image.is_empty())
    {
        content.push(serde_json::json!({
            "type": "image",
            "source": { "type": "url", "url": image }
        }));
    }
    for path in event_payload
        .get("local_images")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|path| !path.is_empty())
    {
        content.push(serde_json::json!({
            "type": "image",
            "source": { "type": "path", "path": path }
        }));
    }

    Some(Value::Array(content))
}

fn canonical_codex_user_message(event_payload: &Value) -> Option<CanonicalCodexUserMessage> {
    match event_payload.get("type").and_then(Value::as_str)? {
        "user_message" => {
            let message = event_payload.get("message").and_then(Value::as_str)?;
            Some(CanonicalCodexUserMessage {
                id: None,
                client_id: non_empty_string(event_payload.get("client_id")).map(str::to_string),
                turn_id: None,
                content: legacy_user_event_content(event_payload),
                response_text: Some(message.to_string()),
                single_text_carrier: ["images", "local_images"].iter().all(|field| {
                    event_payload
                        .get(field)
                        .map_or(true, |images| images.as_array().is_some_and(Vec::is_empty))
                }),
            })
        }
        "item_completed" => {
            let item = event_payload.get("item")?;
            if item.get("type").and_then(Value::as_str) != Some("UserMessage") {
                return None;
            }
            Some(CanonicalCodexUserMessage {
                id: non_empty_string(item.get("id")).map(str::to_string),
                client_id: non_empty_string(item.get("client_id")).map(str::to_string),
                turn_id: non_empty_string(event_payload.get("turn_id")).map(str::to_string),
                content: convert_codex_content_array(item.get("content"), None),
                response_text: codex_user_response_text(item),
                single_text_carrier: codex_single_text_carrier(item.get("content")),
            })
        }
        _ => None,
    }
}

fn project_canonical_user_event(
    messages: &mut Vec<ClaudeMessage>,
    tracker: &mut CodexAuthorshipTracker,
    event_payload: &Value,
    context: &mut CanonicalCodexUserProjectionContext<'_>,
    diagnostics: &mut Vec<CodexAuthorshipDiagnostic>,
    source_line: usize,
) -> Option<usize> {
    let Some(canonical) = canonical_codex_user_message(event_payload) else {
        if event_payload.get("type").and_then(Value::as_str) != Some("user_message") {
            return None;
        }
        tracker.invalidate_all(
            diagnostics,
            "missing-user-message-text",
            source_line,
            Some("user_message"),
        );
        for lane in tracker.lanes.values_mut() {
            lane.pending_user_messages.clear();
        }
        return None;
    };

    let pending_lane_key = if let Some(turn_id) = canonical.turn_id.as_ref() {
        let key = CodexAuthorshipLaneKey::Turn(turn_id.clone());
        tracker
            .lanes
            .get(&key)
            .is_some_and(|lane| !lane.pending_user_messages.is_empty())
            .then_some(key)
    } else {
        tracker.most_recent_pending_key()
    };
    let matched_text = pending_lane_key
        .as_ref()
        .and_then(|lane_key| tracker.lanes.get(lane_key))
        .and_then(|lane| lane.pending_user_messages.last())
        .and_then(|candidate| candidate.response_text.as_deref());
    let exact_match = canonical
        .response_text
        .as_deref()
        .is_some_and(|canonical_text| matched_text == Some(canonical_text));
    if pending_lane_key.is_some() && !exact_match {
        tracker.invalidate_all(
            diagnostics,
            "pair-text-mismatch",
            source_line,
            Some("user_message"),
        );
        for lane in tracker.lanes.values_mut() {
            lane.pending_user_messages.clear();
        }
    }

    let lane_key = pending_lane_key
        .clone()
        .or_else(|| {
            canonical
                .turn_id
                .as_ref()
                .map(|turn_id| CodexAuthorshipLaneKey::Turn(turn_id.clone()))
        })
        .or_else(|| {
            context
                .fallback_turn_id
                .map(|turn_id| CodexAuthorshipLaneKey::Turn(turn_id.to_string()))
        })
        .or_else(|| {
            tracker
                .sole_active_turn_id()
                .map(|turn_id| CodexAuthorshipLaneKey::Turn(turn_id.to_string()))
        })
        .unwrap_or(CodexAuthorshipLaneKey::Unscoped);
    let confirmed_turn_id = canonical
        .turn_id
        .as_deref()
        .or_else(|| lane_key.turn_id())
        .map(str::to_string);
    let matched_index = exact_match
        .then(|| {
            tracker
                .lanes
                .get(&lane_key)
                .and_then(|lane| lane.pending_user_messages.last())
                .map(|candidate| candidate.message_index)
        })
        .flatten();
    let matched_native_record_id = matched_index.and_then(|_| {
        tracker
            .lanes
            .get(&lane_key)
            .and_then(|lane| lane.pending_user_messages.last())
            .and_then(|candidate| candidate.native_record_id.clone())
    });
    let native_record_id = canonical.id.clone().or(matched_native_record_id);
    let question_reply_carrier = canonical.single_text_carrier
        && (matched_index.is_none()
            || tracker
                .lanes
                .get(&lane_key)
                .and_then(|lane| lane.pending_user_messages.last())
                .is_some_and(|candidate| candidate.single_text_carrier));
    let reply_source_line = matched_index
        .and_then(|_| tracker.lanes.get(&lane_key)?.pending_user_messages.last())
        .map_or(source_line, |candidate| candidate.source_line);
    let lane = tracker.lanes.entry(lane_key).or_default();
    let subtype = if lane.authored_user_count > 0 && (lane.active || canonical.turn_id.is_some()) {
        STEER_SUBTYPE
    } else {
        AUTHORED_USER_SUBTYPE
    };

    if let Some(message_index) = matched_index {
        messages[message_index].subtype = Some(subtype.to_string());
        if let Some(id) = canonical.id.as_ref() {
            messages[message_index].uuid.clone_from(id);
        }
        messages[message_index].record_ref =
            native_record_id.map(|id| RecordRef::session("codex-response-item", id));
        merge_codex_message_provenance(
            &mut messages[message_index],
            confirmed_turn_id.as_deref(),
            canonical.client_id.as_deref(),
        );
        if question_reply_carrier {
            merge_codex_question_reply(
                &mut messages[message_index],
                context.question_calls,
                reply_source_line,
                context.certified_reply,
            );
        }
    } else {
        *context.counter += 1;
        let mut message = build_codex_message(
            canonical
                .id
                .clone()
                .unwrap_or_else(|| format!("codex-event-{}", context.counter)),
            context.session_id,
            context.line_timestamp.to_string(),
            "user",
            Some("user"),
            canonical.content,
            None,
        );
        // Standalone canonical events lack the model-input record that normally
        // carries the artifacts. Keep the raw text intact until pairing is over.
        if let Some(carrier) = codex_prompt_artifact_carrier(message.content.as_ref()) {
            let blocks = message.content.as_mut()?.as_array_mut()?;
            if carrier.request_body.is_empty() {
                blocks.remove(carrier.input_text_index);
                if blocks.is_empty() {
                    message.content = None;
                }
            } else {
                blocks[carrier.input_text_index]["text"] = Value::String(carrier.request_body);
            }
            message.data = Some(carrier.data);
        }
        message.subtype = Some(subtype.to_string());
        message.record_ref =
            native_record_id.map(|id| RecordRef::session("codex-response-item", id));
        merge_codex_message_provenance(
            &mut message,
            confirmed_turn_id.as_deref(),
            canonical.client_id.as_deref(),
        );
        if question_reply_carrier {
            merge_codex_question_reply(
                &mut message,
                context.question_calls,
                reply_source_line,
                context.certified_reply,
            );
        }
        messages.push(message);
    }
    lane.pending_user_messages.clear();
    lane.authored_user_count += 1;
    Some(matched_index.unwrap_or(messages.len() - 1))
}

fn codex_response_is_same_turn_agent_activity(payload: &Value, active_turn_id: &str) -> bool {
    if codex_authored_turn_id(payload).as_deref() != Some(active_turn_id) {
        return false;
    }

    match payload.get("type").and_then(Value::as_str) {
        Some("message") => payload.get("role").and_then(Value::as_str) == Some("assistant"),
        Some(
            "reasoning"
            | "local_shell_call"
            | "function_call"
            | "function_call_output"
            | "custom_tool_call"
            | "custom_tool_call_output"
            | "web_search_call",
        ) => true,
        _ => false,
    }
}

fn codex_response_is_interleaved_context_instruction(
    payload: &Value,
    active_turn_id: &str,
    pending: &[PendingCodexUserMessage],
) -> bool {
    payload.get("type").and_then(Value::as_str) == Some("message")
        && payload.get("role").and_then(Value::as_str) == Some("developer")
        && codex_authored_turn_id(payload).as_deref() == Some(active_turn_id)
        && !pending.is_empty()
        && pending.iter().all(|candidate| {
            candidate.authored_turn_id.as_deref() == Some(active_turn_id)
                && !candidate.precedes_input_boundary
                && candidate.terminal_evidence == TerminalContextEvidence::AwaitingBoundary
        })
}

fn codex_event_is_known_terminal_bookkeeping(payload: &Value, active_turn_id: &str) -> bool {
    match payload.get("type").and_then(Value::as_str) {
        Some("token_count" | "agent_message" | "agent_reasoning") => true,
        Some(
            "exec_command_begin"
            | "exec_command_end"
            | "mcp_tool_call_begin"
            | "mcp_tool_call_end"
            | "patch_apply_begin"
            | "patch_apply_end"
            | "web_search_begin"
            | "web_search_end",
        ) => payload.get("turn_id").and_then(Value::as_str) == Some(active_turn_id),
        _ => false,
    }
}

fn observe_pending_terminal_record(
    tracker: &mut CodexAuthorshipTracker,
    diagnostics: &mut Vec<CodexAuthorshipDiagnostic>,
    line_type: &str,
    event_type: &str,
    payload: Option<&Value>,
    source_line: usize,
) {
    let Some(latest_pending_key) = tracker.most_recent_pending_key() else {
        return;
    };

    match line_type {
        "world_state" => {
            let payload_is_object = payload.is_some_and(Value::is_object);
            let explicit_turn_id = payload
                .and_then(|payload| payload.get("turn_id"))
                .and_then(Value::as_str)
                .filter(|turn_id| !turn_id.is_empty());
            let lane_key = if let Some(turn_id) = explicit_turn_id {
                let key = CodexAuthorshipLaneKey::Turn(turn_id.to_string());
                if tracker.lanes.contains_key(&key) {
                    key
                } else {
                    let lane = tracker
                        .lanes
                        .get_mut(&latest_pending_key)
                        .expect("the latest pending lane must still exist");
                    invalidate_pending_authorship(
                        &mut lane.pending_user_messages,
                        diagnostics,
                        "invalid-input-boundary",
                        source_line,
                        Some(turn_id),
                    );
                    return;
                }
            } else {
                latest_pending_key
            };
            let has_active_turns = tracker.has_active_turns();
            let lane = tracker
                .lanes
                .get_mut(&lane_key)
                .expect("the selected world-state lane must still exist");
            let boundary_is_valid = payload_is_object
                && (!has_active_turns || lane.active || explicit_turn_id.is_none());
            for candidate in &mut lane.pending_user_messages {
                if boundary_is_valid {
                    candidate.precedes_input_boundary = true;
                    candidate.terminal_evidence.observe_boundary();
                } else {
                    invalidate_pending_authorship(
                        std::slice::from_mut(candidate),
                        diagnostics,
                        "invalid-input-boundary",
                        source_line,
                        None,
                    );
                }
            }
        }
        "turn_context" => {
            let explicit_turn_id = payload
                .and_then(|payload| payload.get("turn_id"))
                .and_then(Value::as_str)
                .filter(|turn_id| !turn_id.is_empty());
            let Some(turn_id) = explicit_turn_id else {
                tracker.invalidate_all(diagnostics, "invalid-input-boundary", source_line, None);
                return;
            };
            let key = CodexAuthorshipLaneKey::Turn(turn_id.to_string());
            let has_active_turns = tracker.has_active_turns();
            if let Some(lane) = tracker.lanes.get_mut(&key) {
                let boundary_is_valid =
                    payload.is_some_and(Value::is_object) && (!has_active_turns || lane.active);
                for candidate in &mut lane.pending_user_messages {
                    if boundary_is_valid {
                        candidate.precedes_input_boundary = true;
                        candidate.terminal_evidence.observe_boundary();
                    } else {
                        invalidate_pending_authorship(
                            std::slice::from_mut(candidate),
                            diagnostics,
                            "invalid-input-boundary",
                            source_line,
                            Some(turn_id),
                        );
                    }
                }
            } else {
                let lane = tracker
                    .lanes
                    .get_mut(&latest_pending_key)
                    .expect("the latest pending lane must still exist");
                invalidate_pending_authorship(
                    &mut lane.pending_user_messages,
                    diagnostics,
                    "invalid-input-boundary",
                    source_line,
                    Some(turn_id),
                );
            }
        }
        "response_item" => {
            let Some(payload) = payload else {
                tracker.invalidate_all(diagnostics, "malformed-response-item", source_line, None);
                return;
            };
            let is_user_message = payload.get("type").and_then(Value::as_str) == Some("message")
                && payload.get("role").and_then(Value::as_str) == Some("user");
            if is_user_message {
                return;
            }
            let Some(turn_id) = codex_authored_turn_id(payload) else {
                tracker.invalidate_all(
                    diagnostics,
                    "unknown-or-cross-turn-response-item",
                    source_line,
                    payload.get("type").and_then(Value::as_str),
                );
                return;
            };
            let key = CodexAuthorshipLaneKey::Turn(turn_id.clone());
            let Some(lane) = tracker.lanes.get_mut(&key) else {
                let latest = tracker
                    .lanes
                    .get_mut(&latest_pending_key)
                    .expect("the latest pending lane must still exist");
                invalidate_pending_authorship(
                    &mut latest.pending_user_messages,
                    diagnostics,
                    "unknown-or-cross-turn-response-item",
                    source_line,
                    payload.get("type").and_then(Value::as_str),
                );
                return;
            };
            if codex_response_is_interleaved_context_instruction(
                payload,
                &turn_id,
                &lane.pending_user_messages,
            ) {
                return;
            }
            let is_same_turn_activity =
                codex_response_is_same_turn_agent_activity(payload, &turn_id);
            for candidate in &mut lane.pending_user_messages {
                if is_same_turn_activity {
                    candidate.terminal_evidence.observe_same_turn_activity();
                } else {
                    let discriminator = payload.get("type").and_then(Value::as_str);
                    invalidate_pending_authorship(
                        std::slice::from_mut(candidate),
                        diagnostics,
                        "unknown-or-cross-turn-response-item",
                        source_line,
                        discriminator,
                    );
                }
            }
        }
        "event_msg" => {
            if matches!(event_type, "user_message" | "task_started") {
                return;
            }
            if matches!(event_type, "task_complete" | "turn_aborted") {
                let completion_turn_id = payload
                    .and_then(|payload| payload.get("turn_id"))
                    .and_then(Value::as_str);
                if completion_turn_id.is_some_and(|turn_id| {
                    tracker
                        .lanes
                        .get(&CodexAuthorshipLaneKey::Turn(turn_id.to_string()))
                        .is_some_and(|lane| lane.active)
                }) {
                    return;
                }
                let latest = tracker
                    .lanes
                    .get_mut(&latest_pending_key)
                    .expect("the latest pending lane must still exist");
                invalidate_pending_authorship(
                    &mut latest.pending_user_messages,
                    diagnostics,
                    "mismatched-task-completion",
                    source_line,
                    completion_turn_id,
                );
                return;
            }
            if matches!(
                event_type,
                "token_count"
                    | "agent_message"
                    | "agent_reasoning"
                    | "image_generation_start"
                    | "image_generation_end"
            ) {
                return;
            }
            let event_turn_id = payload
                .and_then(|payload| payload.get("turn_id"))
                .and_then(Value::as_str)
                .filter(|turn_id| !turn_id.is_empty());
            if let Some(turn_id) = event_turn_id {
                let key = CodexAuthorshipLaneKey::Turn(turn_id.to_string());
                if let Some(lane) = tracker.lanes.get_mut(&key) {
                    if payload.is_some_and(|payload| {
                        codex_event_is_known_terminal_bookkeeping(payload, turn_id)
                    }) {
                        return;
                    }
                    invalidate_pending_authorship(
                        &mut lane.pending_user_messages,
                        diagnostics,
                        "unknown-event-type",
                        source_line,
                        (!event_type.is_empty()).then_some(event_type),
                    );
                    return;
                }
            }
            tracker.invalidate_all(
                diagnostics,
                "unknown-event-type",
                source_line,
                (!event_type.is_empty()).then_some(event_type),
            );
        }
        _ => {
            let kind = if line_type.is_empty() {
                "missing-record-type"
            } else {
                "unknown-top-level-record"
            };
            let scoped_turn_id = payload
                .and_then(|payload| payload.get("turn_id"))
                .and_then(Value::as_str)
                .filter(|turn_id| !turn_id.is_empty());
            if let Some(turn_id) = scoped_turn_id {
                if let Some(lane) = tracker
                    .lanes
                    .get_mut(&CodexAuthorshipLaneKey::Turn(turn_id.to_string()))
                {
                    invalidate_pending_authorship(
                        &mut lane.pending_user_messages,
                        diagnostics,
                        kind,
                        source_line,
                        Some(line_type),
                    );
                    return;
                }
            }
            tracker.invalidate_all(
                diagnostics,
                kind,
                source_line,
                (!line_type.is_empty()).then_some(line_type),
            );
        }
    }
}

fn classify_pending_terminal_context(
    messages: &mut [ClaudeMessage],
    pending: &[PendingCodexUserMessage],
    authored_user_count: usize,
    active_turn_id: &str,
    terminal_payload: &Value,
    diagnostics: &mut Vec<CodexAuthorshipDiagnostic>,
    source_line: usize,
) {
    // A context refresh injected while a task is already running has no companion
    // user_message event. Resolve it only when the surrounding provider sequence is
    // complete and unambiguous; every incomplete or reordered shape remains raw-only.
    if authored_user_count == 0
        || terminal_payload.get("turn_id").and_then(Value::as_str) != Some(active_turn_id)
    {
        for candidate in pending {
            diagnose_unresolved_candidate(
                candidate,
                diagnostics,
                "terminal-context-missing-prior-authorship",
                source_line,
            );
        }
        return;
    }

    let [candidate] = pending else {
        for candidate in pending {
            diagnose_unresolved_candidate(
                candidate,
                diagnostics,
                "competing-pending-candidates",
                source_line,
            );
        }
        return;
    };
    if candidate.authored_turn_id.as_deref() == Some(active_turn_id)
        && candidate.precedes_input_boundary
        && candidate.terminal_evidence == TerminalContextEvidence::SameTurnActivitySeen
    {
        messages[candidate.message_index].subtype = Some(INJECTED_CONTEXT_SUBTYPE.to_string());
    } else {
        let kind = if candidate.authored_turn_id.as_deref() != Some(active_turn_id) {
            "cross-turn-terminal-context"
        } else if !candidate.precedes_input_boundary {
            "missing-input-boundary"
        } else {
            "incomplete-terminal-sequence"
        };
        diagnose_unresolved_candidate(candidate, diagnostics, kind, source_line);
    }
}

/// Detect Codex CLI installation
pub fn detect() -> Option<ProviderInfo> {
    let base_path = get_base_path()?;
    let sessions_path = Path::new(&base_path).join("sessions");
    let archived_sessions_path = Path::new(&base_path).join("archived_sessions");

    Some(ProviderInfo {
        id: "codex".to_string(),
        display_name: "Codex CLI".to_string(),
        base_path: base_path.clone(),
        is_available: (sessions_path.exists() && sessions_path.is_dir())
            || (archived_sessions_path.exists() && archived_sessions_path.is_dir()),
    })
}

/// Get the Codex base path
pub fn get_base_path() -> Option<String> {
    // Check $CODEX_HOME first
    if let Ok(codex_home) = crate::profile_paths::env::var("CODEX_HOME") {
        let path = PathBuf::from(&codex_home);
        if path.exists() {
            return Some(codex_home);
        }
    }

    // Default: ~/.codex
    let home = dirs::home_dir()?;
    let codex_path = home.join(".codex");
    if codex_path.exists() {
        Some(codex_path.to_string_lossy().to_string())
    } else {
        None
    }
}

fn get_sessions_dir() -> Result<PathBuf, String> {
    let base_path = get_base_path().ok_or_else(|| "Codex not found".to_string())?;
    Ok(Path::new(&base_path).join("sessions"))
}

fn get_archived_sessions_dir() -> Result<PathBuf, String> {
    let base_path = get_base_path().ok_or_else(|| "Codex not found".to_string())?;
    Ok(Path::new(&base_path).join("archived_sessions"))
}

/// Whether a discovered rollout belongs to Codex's archived-session root.
///
/// Keep this classification at the provider/storage boundary: callers should
/// not infer lifecycle state from a coincidental `archived_sessions` path
/// component. Both paths come from the same configured `CODEX_HOME`, so a
/// component-aware prefix check preserves the exact scan-root provenance.
pub(crate) fn is_archived_session_path(path: &Path) -> bool {
    get_archived_sessions_dir().is_ok_and(|archived_dir| path.starts_with(archived_dir))
}

/// Imported Codex thread ids and their source providers, read from Codex's own
/// external-agent import ledger. The ledger is authoritative for import state;
/// rollout fields such as `source:"vscode"` and `history_mode:"legacy"` are also
/// used by native sessions and therefore cannot classify an import.
///
/// Best-effort by design: an absent or malformed ledger simply yields no import
/// stamps, matching the other independently-changing metadata stores.
pub(crate) fn external_agent_imports() -> HashMap<String, Option<String>> {
    let Some(base_path) = get_base_path() else {
        return HashMap::new();
    };
    let Ok(bytes) = fs::read(Path::new(&base_path).join(EXTERNAL_AGENT_IMPORTS_FILENAME)) else {
        return HashMap::new();
    };
    let Ok(ledger) = serde_json::from_slice::<ExternalAgentImportLedger>(&bytes) else {
        return HashMap::new();
    };

    ledger
        .records
        .into_iter()
        .filter(|record| !record.imported_thread_id.trim().is_empty())
        .map(|record| {
            let provider = imported_provider_from_path(&record.source_path);
            (record.imported_thread_id, provider)
        })
        .collect()
}

/// The current ledger records the original file path rather than a provider id.
/// Recognize the storage roots the provider registry already supports, without
/// exposing the source path itself through the headless listing.
fn imported_provider_from_path(source_path: &str) -> Option<String> {
    let normalized = source_path.replace('\\', "/").to_ascii_lowercase();
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.contains(&".claude") {
        Some("claude".to_string())
    } else if parts.contains(&".copilot")
        || parts.iter().any(|part| part.contains("github.copilot"))
    {
        Some("copilot".to_string())
    } else if parts.contains(&"opencode") {
        Some("opencode".to_string())
    } else {
        None
    }
}

fn metadata_cache_path(base_path: &Path) -> PathBuf {
    base_path.join(SESSION_METADATA_CACHE_FILENAME)
}

fn metadata_cache_lock_path(base_path: &Path) -> PathBuf {
    base_path.join(format!("{SESSION_METADATA_CACHE_FILENAME}.lock"))
}

fn load_session_metadata_cache(base_path: &Path) -> CodexSessionMetadataCache {
    let Ok(content) = fs::read_to_string(metadata_cache_path(base_path)) else {
        return CodexSessionMetadataCache::default();
    };
    let Ok(cache) = serde_json::from_str::<CodexSessionMetadataCache>(&content) else {
        return CodexSessionMetadataCache::default();
    };
    if cache.version == SESSION_METADATA_CACHE_VERSION {
        cache
    } else {
        CodexSessionMetadataCache::default()
    }
}

fn save_session_metadata_cache(base_path: &Path, cache: &CodexSessionMetadataCache) {
    let Ok(lock_file) = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(metadata_cache_lock_path(base_path))
    else {
        return;
    };
    if FileExt::lock_exclusive(&lock_file).is_err() {
        return;
    }
    write_session_metadata_cache(base_path, cache);
}

fn write_session_metadata_cache(base_path: &Path, cache: &CodexSessionMetadataCache) {
    let Ok(content) = serde_json::to_vec(cache) else {
        return;
    };
    let path = metadata_cache_path(base_path);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temp = path.with_extension(format!("json.{nonce}.tmp"));
    if fs::write(&temp, content).is_err() {
        return;
    }
    #[cfg(target_os = "windows")]
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    if fs::rename(&temp, &path).is_err() {
        let _ = fs::remove_file(temp);
    }
}

fn merge_session_metadata_cache_entry(
    base_path: &Path,
    rollout_path: &Path,
    key: String,
    entry: CachedSessionInfo,
) {
    let Ok(lock_file) = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(metadata_cache_lock_path(base_path))
    else {
        return;
    };
    if FileExt::lock_exclusive(&lock_file).is_err()
        || session_info_fingerprint(rollout_path).as_ref() != Some(&entry.fingerprint)
        || !is_discoverable_rollout(rollout_path)
    {
        return;
    }
    let mut latest = load_session_metadata_cache(base_path);
    latest.version = SESSION_METADATA_CACHE_VERSION;
    latest.entries.insert(key, entry);
    write_session_metadata_cache(base_path, &latest);
}

fn session_info_fingerprint(path: &Path) -> Option<SessionInfoFingerprint> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(SessionInfoFingerprint {
        modified_secs: modified.as_secs(),
        modified_nanos: modified.subsec_nanos(),
        file_size: metadata.len(),
    })
}

fn session_metadata_cache_key(base_path: &Path, rollout_path: &Path) -> Option<String> {
    let relative = rollout_path
        .strip_prefix(base_path)
        .map(Path::to_path_buf)
        .ok()
        .or_else(|| {
            rollout_path
                .canonicalize()
                .ok()?
                .strip_prefix(base_path.canonicalize().ok()?)
                .ok()
                .map(Path::to_path_buf)
        })?;
    Some(relative.to_string_lossy().replace('\\', "/"))
}

fn probe_cached_session_info(
    base_path: &Path,
    rollout_path: &Path,
    old: &CodexSessionMetadataCache,
    next: &mut CodexSessionMetadataCache,
) -> Result<(SessionInfo, bool), String> {
    let key = session_metadata_cache_key(base_path, rollout_path);
    let before = session_info_fingerprint(rollout_path);
    if let (Some(key), Some(fingerprint)) = (key.as_ref(), before) {
        if let Some(hit) = old.entries.get(key) {
            if hit.fingerprint == fingerprint {
                next.entries.insert(key.clone(), hit.clone());
                let mut info = hit.info.clone();
                info.file_path = rollout_path.to_string_lossy().to_string();
                return Ok((info, false));
            }
        }
    }

    let prior = key.as_ref().and_then(|key| old.entries.get(key));
    let (info, append) = read_listing_cache_miss(rollout_path, before, prior)?;
    let after = session_info_fingerprint(rollout_path);
    let mut cache_updated = false;
    if let (Some(key), Some(before), Some(after)) = (key, before, after) {
        if before == after {
            next.entries.insert(
                key,
                CachedSessionInfo {
                    fingerprint: after,
                    info: info.clone(),
                    append,
                },
            );
            cache_updated = true;
        }
    }
    Ok((info, cache_updated))
}

// Small files are cheaper to scan directly. A checkpoint is meaningful only at
// a completed JSONL boundary in a stable, uncompressed physical carrier.
const MIN_LISTING_CHECKPOINT_BYTES: usize = 8 * 1024 * 1024;

fn read_listing_cache_miss(
    path: &Path,
    fingerprint: Option<SessionInfoFingerprint>,
    prior: Option<&CachedSessionInfo>,
) -> Result<(SessionInfo, Option<ListingAppendCheckpoint>), String> {
    let bytes = read_rollout_bytes(path)?;
    let created = if matches!(bytes, RolloutBytes::Mapped(_))
        && bytes.len() >= MIN_LISTING_CHECKPOINT_BYTES
        && bytes.ends_with(b"\n")
        && fingerprint.is_some_and(|stamp| stamp.file_size == bytes.len() as u64)
    {
        fs::metadata(path)
            .ok()
            .and_then(|m| m.created().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
    } else {
        None
    };
    let Some(created) = created else {
        return extract_session_info_from_bytes(path, &bytes).map(|info| (info, None));
    };

    let candidate = prior.and_then(|entry| {
        let checkpoint = entry.append.as_ref()?;
        let end = usize::try_from(entry.fingerprint.file_size).ok()?;
        (checkpoint.created == created
            && end < bytes.len()
            && bytes.get(end.checked_sub(1)?) == Some(&b'\n'))
        .then_some((entry, checkpoint, end))
    });
    let (prefix, appended) = bytes.split_at(candidate.map_or(0, |(_, _, end)| end));
    let mut hash = blake3::Hasher::new();
    update_rollout_hash(&mut hash, prefix);
    let seed = candidate.and_then(|(entry, checkpoint, _)| {
        (listing_checkpoint_seal(&hash, &entry.info, checkpoint.origins).as_deref()
            == Some(checkpoint.seal.as_str()))
        .then(|| (entry.info.clone(), checkpoint.origins))
    });
    let records = if seed.is_some() { appended } else { &bytes };
    let (info, origins) = scan_listing_records(path, records, seed)?;
    update_rollout_hash(&mut hash, appended);
    let checkpoint =
        listing_checkpoint_seal(&hash, &info, origins).map(|seal| ListingAppendCheckpoint {
            created,
            origins,
            seal,
        });
    Ok((info, checkpoint))
}

fn listing_checkpoint_seal(
    prefix: &blake3::Hasher,
    info: &SessionInfo,
    origins: ListingOrigins,
) -> Option<String> {
    let mut hash = prefix.clone();
    hash.update(b"\0codex-listing-append-v1\0");
    serde_json::to_writer(&mut hash, &(info, origins)).ok()?;
    Some(hash.finalize().to_hex().to_string())
}

// Codex generates these filenames itself, always lowercase — a
// case-insensitive comparison would accept files Codex never writes.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
pub(crate) fn is_rollout_jsonl(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.starts_with("rollout-")
                && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
        })
}

/// Discovery filter for session walkers: accepts every rollout
/// [`is_rollout_jsonl`] does, but skips a compressed `.jsonl.zst` whose plain
/// `.jsonl` twin exists — Codex materializes the plain file for appends, so
/// the plain one is the current version and listing both would duplicate the
/// session.
pub(crate) fn is_discoverable_rollout(path: &Path) -> bool {
    if !is_rollout_jsonl(path) {
        return false;
    }
    let is_compressed = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".jsonl.zst"));
    if is_compressed {
        // "rollout-….jsonl.zst" → "rollout-….jsonl"
        let plain = path.with_extension("");
        if plain.exists() {
            return false;
        }
    }
    true
}

/// Rollout file contents as a linear byte buffer: an mmap for plain `.jsonl`,
/// a decompressed buffer for `.jsonl.zst` (Codex compresses old rollouts).
enum RolloutBytes {
    Mapped(Mmap),
    Owned(Vec<u8>),
}

impl std::ops::Deref for RolloutBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            RolloutBytes::Mapped(mmap) => mmap,
            RolloutBytes::Owned(bytes) => bytes,
        }
    }
}

#[allow(unsafe_code)] // Required for mmap performance optimization
fn read_rollout_bytes(path: &Path) -> Result<RolloutBytes, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let is_compressed = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".jsonl.zst"));
    if is_compressed {
        #[cfg(test)]
        COMPRESSED_ROLLOUT_DECOMPRESSION_COUNT.with(|count| count.set(count.get() + 1));
        return zstd::decode_all(std::io::BufReader::new(file))
            .map(RolloutBytes::Owned)
            .map_err(|e| format!("Failed to decompress rollout: {e}"));
    }
    // SAFETY: File is read-only and we only read from the mapping
    let mmap = unsafe { Mmap::map(&file) }.map_err(|e| e.to_string())?;
    Ok(RolloutBytes::Mapped(mmap))
}

struct CodexEncodedReader<R> {
    inner: R,
    len: u64,
    hasher: blake3::Hasher,
}

impl<R: Read> Read for CodexEncodedReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.len = self
            .len
            .checked_add(read as u64)
            .ok_or_else(|| std::io::Error::other("Codex rollout exceeds encoded-byte limit"))?;
        self.hasher.update(&buffer[..read]);
        Ok(read)
    }
}

fn read_rollout_bytes_for_lineage(
    path: &Path,
) -> Result<(RolloutBytes, Option<CodexEncodedIdentity>), String> {
    if is_plain_rollout(path) {
        return read_rollout_bytes(path).map(|bytes| (bytes, None));
    }
    let file = File::open(path).map_err(|error| error.to_string())?;
    let before = file.metadata().map_err(|error| error.to_string())?;
    let mut reader = CodexEncodedReader {
        inner: std::io::BufReader::new(file),
        len: 0,
        hasher: blake3::Hasher::new(),
    };
    #[cfg(test)]
    COMPRESSED_ROLLOUT_DECOMPRESSION_COUNT.with(|count| count.set(count.get() + 1));
    // Hash the decoder's actual input: separately reopening the path could
    // certify different compressed bytes after a concurrent replacement.
    let decoded = zstd::decode_all(&mut reader)
        .map_err(|error| format!("Failed to decompress rollout: {error}"))?;
    let remaining = before.len().saturating_sub(reader.len);
    let drained = std::io::copy(&mut reader.by_ref().take(remaining), &mut std::io::sink()).is_ok();
    let identity = fs::metadata(path)
        .ok()
        .filter(|after| {
            drained && reader.len == before.len() && metadata_stayed_stable(&before, after)
        })
        .map(|_| CodexEncodedIdentity {
            len: reader.len,
            digest: reader.hasher.finalize(),
        });
    Ok((RolloutBytes::Owned(decoded), identity))
}

fn verify_lineage_prefix(
    path: &Path,
    segment: &mut CodexSnapshotLineageSegment,
) -> Result<bool, String> {
    if !is_plain_rollout(path) {
        if let Some(proof) = &segment.encoded_proof {
            let (encoded, _) = map_rollout_bytes(path)?;
            if proof.encoded_len == encoded.len() as u64 {
                let identity = CodexEncodedIdentity {
                    len: encoded.len() as u64,
                    digest: hash_rollout_bytes(&encoded),
                };
                if identity
                    .bind_prefix(segment.accepted_len, &segment.accepted_digest)
                    .bound_digest
                    == proof.bound_digest
                {
                    return Ok(true);
                }
            }
        }
    }
    let (bytes, identity) = read_rollout_bytes_for_lineage(path)?;
    let Ok(accepted_len) = usize::try_from(segment.accepted_len) else {
        return Ok(false);
    };
    if accepted_len > bytes.len()
        || BASE64_URL_SAFE_NO_PAD.encode(hash_rollout_bytes(&bytes[..accepted_len]).as_bytes())
            != segment.accepted_digest
    {
        return Ok(false);
    }
    segment.encoded_proof = identity
        .map(|identity| identity.bind_prefix(segment.accepted_len, &segment.accepted_digest));
    Ok(true)
}

#[allow(unsafe_code)] // Required for mmap performance optimization
fn read_rollout_bytes_bounded(
    path: &Path,
    max_decoded_bytes: usize,
) -> Result<RolloutBytes, String> {
    let file = File::open(path).map_err(|error| error.to_string())?;
    let is_compressed = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".jsonl.zst"));
    if is_compressed {
        let decoder = zstd::Decoder::new(std::io::BufReader::new(file))
            .map_err(|error| format!("Failed to decompress rollout: {error}"))?;
        let limit = u64::try_from(max_decoded_bytes)
            .ok()
            .and_then(|bytes| bytes.checked_add(1))
            .ok_or_else(|| "Codex supplemental decoded-byte limit is unsupported".to_string())?;
        let mut bytes = Vec::new();
        decoder
            .take(limit)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("Failed to decompress rollout: {error}"))?;
        if bytes.len() > max_decoded_bytes {
            return Err("Codex supplemental history exceeds the decoded-byte limit".to_string());
        }
        return Ok(RolloutBytes::Owned(bytes));
    }
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if metadata.len() > u64::try_from(max_decoded_bytes).unwrap_or(u64::MAX) {
        return Err("Codex supplemental history exceeds the decoded-byte limit".to_string());
    }
    // SAFETY: The file is opened read-only and the mapping is only read.
    let mmap = unsafe { Mmap::map(&file) }.map_err(|error| error.to_string())?;
    Ok(RolloutBytes::Mapped(mmap))
}

fn parse_rollout_header(bytes: &[u8]) -> Result<Option<CodexRolloutHeader>, String> {
    let mut header = None;
    for_each_jsonl_line(bytes, |line| {
        let mut buf = line.to_vec();
        let Ok(value) = simd_json::from_slice::<Value>(&mut buf) else {
            return true;
        };
        if value.get("type").and_then(Value::as_str) != Some("session_meta") {
            return true;
        }
        let Some(payload) = value.get("payload") else {
            header = Some(Err("Codex session_meta has no payload".to_string()));
            return false;
        };
        let history_base = match payload.get("history_base") {
            Some(Value::Null) | None => None,
            Some(value) => match serde_json::from_value::<CodexHistoryBase>(value.clone()) {
                Ok(base) => Some(base),
                Err(error) => {
                    header = Some(Err(format!("Invalid Codex history_base: {error}")));
                    return false;
                }
            },
        };
        header = Some(Ok(CodexRolloutHeader {
            allow_final_response: owns_final_response(payload),
            cwd: payload.get("cwd").and_then(Value::as_str).map(String::from),
            session_id: payload
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            forked_from_id: payload
                .get("forked_from_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(String::from),
            subagent_provenance: codex_subagent_provenance(
                value.get("timestamp"),
                payload.get("source"),
            ),
            history_mode: payload
                .get("history_mode")
                .and_then(Value::as_str)
                .map(String::from),
            history_base,
            first_ordinal: value.get("ordinal").and_then(Value::as_u64),
        }));
        false
    });
    header.transpose()
}

fn read_rollout_header(path: &Path) -> Result<Option<CodexRolloutHeader>, String> {
    parse_rollout_header(&read_rollout_bytes(path)?)
}

/// Return true when `session_path` is a Codex rollout JSONL inside the active
/// or archived session roots.
pub fn is_session_path(session_path: &str) -> bool {
    let path = Path::new(session_path);
    validate_session_path(path, session_path)
        .map(|canonical_path| is_rollout_jsonl(&canonical_path))
        .unwrap_or(false)
}

fn validate_session_path(session_path: &Path, raw_session_path: &str) -> Result<PathBuf, String> {
    let canonical_session = session_path
        .canonicalize()
        .map_err(|e| format!("Failed to resolve session path: {e}"))?;

    let mut canonical_session_dirs = Vec::new();
    for dir in [get_sessions_dir()?, get_archived_sessions_dir()?] {
        if !dir.exists() || !dir.is_dir() {
            continue;
        }
        canonical_session_dirs.push(
            dir.canonicalize()
                .map_err(|e| format!("Failed to resolve Codex session directory: {e}"))?,
        );
    }

    if canonical_session_dirs.is_empty() {
        return Err("No Codex session directories found".to_string());
    }

    let is_allowed = canonical_session_dirs
        .iter()
        .any(|allowed_dir| canonical_session.starts_with(allowed_dir));

    if !is_allowed {
        return Err(format!(
            "Session path is outside Codex session directories: {raw_session_path}"
        ));
    }

    Ok(canonical_session)
}

/// Session metadata extracted from rollout files. `pub(crate)` so providers
/// that share the Codex rollout format (e.g. Open Interpreter) can reuse the
/// extractors below.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct SessionInfo {
    pub(crate) session_id: String,
    #[serde(default)]
    rollout_id: Option<String>,
    #[serde(default)]
    history_mode: Option<String>,
    #[serde(default)]
    history_base: Option<CodexHistoryBase>,
    #[serde(default)]
    first_ordinal: Option<u64>,
    pub(crate) cwd: Option<String>,
    /// Provider-qualified source from the rollout's first `session_meta`.
    /// User-facing surfaces are `codex-cli` / `codex-vscode`; structured
    /// subagent provenance is normalized separately as `codex-subagent`.
    pub(crate) entrypoint: Option<String>,
    /// Authoritative parent id from the rollout's first `session_meta`.
    pub(crate) forked_from_id: Option<String>,
    /// Authenticated child-agent identity and fork boundary from the rollout's
    /// first `session_meta` only.
    pub(crate) subagent_provenance: Option<SubagentProvenance>,
    #[allow(dead_code)]
    pub(crate) model: Option<String>,
    pub(crate) message_count: usize,
    pub(crate) first_message_time: String,
    pub(crate) last_message_time: String,
    pub(crate) last_modified: String,
    #[serde(skip)]
    pub(crate) file_path: String,
    pub(crate) has_tool_use: bool,
    pub(crate) summary: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct SessionInfoFingerprint {
    modified_secs: u64,
    modified_nanos: u32,
    file_size: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CachedSessionInfo {
    fingerprint: SessionInfoFingerprint,
    info: SessionInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    append: Option<ListingAppendCheckpoint>,
}

// The displayed id, cwd and summary can come from fallbacks. An append can
// supply the first authoritative metadata or user event after a cached scan.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct ListingOrigins {
    seen_meta: bool,
    meta_has_cwd: bool,
    authored_summary: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ListingAppendCheckpoint {
    created: std::time::Duration,
    origins: ListingOrigins,
    seal: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct CodexSessionMetadataCache {
    version: u32,
    entries: HashMap<String, CachedSessionInfo>,
}

pub(crate) struct CodexSessionListing {
    pub(crate) session: ClaudeSession,
    pub(crate) project_path: String,
    pub(crate) is_archived: bool,
}

struct CodexProjectListingGroup {
    last_modified: String,
    sessions: Vec<CodexSessionListing>,
}

#[cfg(test)]
static SESSION_INFO_PARSE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Map Codex's rollout `source` to the shared provider entrypoint namespace.
/// User-facing clients use strings; spawned agents use a structured
/// `{ "subagent": { "thread_spawn": ... } }` source. Unknown structured
/// variants remain unset rather than inventing a classification.
fn codex_entrypoint(source: Option<&Value>) -> Option<String> {
    match source? {
        Value::String(source) => {
            let source = source.trim();
            if source.is_empty() {
                None
            } else {
                Some(match source {
                    "cli" => "codex-cli".to_string(),
                    "vscode" => "codex-vscode".to_string(),
                    other => format!("codex-{other}"),
                })
            }
        }
        Value::Object(source)
            if source
                .get("subagent")
                .and_then(Value::as_object)
                .and_then(|subagent| subagent.get("thread_spawn"))
                .is_some_and(Value::is_object) =>
        {
            Some("codex-subagent".to_string())
        }
        _ => None,
    }
}

fn codex_subagent_provenance(
    timestamp: Option<&Value>,
    source: Option<&Value>,
) -> Option<SubagentProvenance> {
    let spawned_at = timestamp?.as_str()?.trim();
    if spawned_at.is_empty() || DateTime::parse_from_rfc3339(spawned_at).is_err() {
        return None;
    }

    let thread_spawn = source?
        .as_object()?
        .get("subagent")?
        .as_object()?
        .get("thread_spawn")?
        .as_object()?;
    let parent_session_id = thread_spawn.get("parent_thread_id")?.as_str()?.trim();
    if parent_session_id.is_empty() {
        return None;
    }
    let agent_path = thread_spawn.get("agent_path")?.as_str()?.trim();
    if agent_path.is_empty() {
        return None;
    }
    let agent_nickname = thread_spawn
        .get("agent_nickname")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|nickname| !nickname.is_empty())
        .map(String::from);

    Some(SubagentProvenance {
        spawned_at: spawned_at.to_string(),
        parent_session_id: Some(parent_session_id.to_string()),
        agent_path: agent_path.to_string(),
        agent_nickname,
    })
}

/// Lightweight metadata used by project-level scans.
pub(crate) struct ProjectScanInfo {
    pub(crate) cwd: Option<String>,
    pub(crate) message_count: usize,
    pub(crate) last_modified: String,
}

/// Scan Codex projects from a specific base path.
pub fn scan_projects_from_path(base_path: &str) -> Result<Vec<ClaudeProject>, String> {
    crate::utils::require_absolute_path(base_path, "Codex base path")?;
    let base = Path::new(base_path);

    let sessions_dir = base.join("sessions");
    let archived_sessions_dir = base.join("archived_sessions");

    let session_dirs: Vec<(PathBuf, bool)> = [(sessions_dir, false), (archived_sessions_dir, true)]
        .into_iter()
        .filter(|(path, _)| {
            std::fs::symlink_metadata(path)
                .map(|m| m.file_type().is_dir())
                .unwrap_or(false)
        })
        .collect();

    if session_dirs.is_empty() {
        return Ok(vec![]);
    }

    let mut candidates = Vec::new();
    for (session_dir, is_archived) in session_dirs {
        for entry in WalkDir::new(session_dir)
            .min_depth(1)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file())
            .filter(|e| is_discoverable_rollout(e.path()))
        {
            if let Ok(info) = extract_session_info(entry.path()) {
                candidates.push((info, is_archived));
            }
        }
    }

    // Group selected logical sessions by cwd.
    let mut project_map: HashMap<String, Vec<ProjectScanInfo>> = HashMap::new();
    for (info, _) in select_current_session_infos(base, candidates) {
        let cwd = info.cwd.clone().unwrap_or_else(|| "unknown".to_string());
        project_map.entry(cwd).or_default().push(ProjectScanInfo {
            cwd: info.cwd,
            message_count: info.message_count,
            last_modified: info.last_modified,
        });
    }

    let mut projects: Vec<ClaudeProject> = project_map
        .into_iter()
        .map(|(cwd, sessions)| {
            let name = Path::new(&cwd)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| cwd.clone());

            let session_count = sessions.len();
            let message_count: usize = sessions.iter().map(|s| s.message_count).sum();
            let last_modified = sessions
                .iter()
                .map(|s| s.last_modified.as_str())
                .max()
                .unwrap_or("")
                .to_string();

            ClaudeProject {
                name,
                path: format!("codex://{cwd}"),
                actual_path: cwd,
                session_count,
                message_count,
                last_modified,
                git_info: None,
                provider: Some("codex".to_string()),
                storage_type: None,
                custom_directory_label: None,
            }
        })
        .collect();

    projects.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
    Ok(projects)
}

/// Scan Codex projects from the default location.
pub fn scan_projects() -> Result<Vec<ClaudeProject>, String> {
    let base = get_base_path().ok_or("Codex base path not found")?;
    scan_projects_from_path(&base)
}

fn session_from_info(
    info: SessionInfo,
    project_cwd: &str,
    title_index: &HashMap<String, NativeTitle>,
) -> ClaudeSession {
    let native_title = title_index.get(&info.session_id).cloned();
    ClaudeSession {
        session_id: info.file_path.clone(),
        actual_session_id: info.session_id,
        file_path: info.file_path,
        project_name: Path::new(project_cwd)
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default(),
        message_count: info.message_count,
        first_message_time: info.first_message_time,
        last_message_time: info.last_message_time,
        last_modified: info.last_modified,
        has_tool_use: info.has_tool_use,
        has_errors: false,
        summary: native_title
            .as_ref()
            .map(|native| native.title.clone())
            .or(info.summary),
        title_history: native_title
            .as_ref()
            .map(|native| native.title_history.clone())
            .unwrap_or_default(),
        is_renamed: native_title.is_some_and(|native| native.is_renamed),
        provider: Some("codex".to_string()),
        storage_type: None,
        entrypoint: info.entrypoint,
        forked_from_id: info.forked_from_id,
        subagent_provenance: info.subagent_provenance,
    }
}

/// Load every live Codex session in one rollout-tree pass. Rollout-derived
/// metadata is cached across processes; independently mutable native titles,
/// import state, and archive provenance remain live overlays outside the cache.
pub(crate) fn load_all_sessions() -> Result<Vec<CodexSessionListing>, String> {
    let base_path_string = get_base_path().ok_or("Codex base path not found")?;
    crate::utils::require_absolute_path(&base_path_string, "Codex base path")?;
    let base_path = PathBuf::from(base_path_string);
    let title_index = load_native_title_index(&base_path.to_string_lossy());
    let old_cache = load_session_metadata_cache(&base_path);
    let mut next_cache = CodexSessionMetadataCache {
        version: SESSION_METADATA_CACHE_VERSION,
        entries: old_cache
            .entries
            .iter()
            .filter(|(key, _)| {
                key.strip_prefix("prefix:")
                    .and_then(|key| key.splitn(3, ':').nth(2))
                    .is_some_and(|relative| {
                        let path = base_path.join(relative);
                        path.is_file() && is_discoverable_rollout(&path)
                    })
            })
            .map(|(key, entry)| (key.clone(), entry.clone()))
            .collect(),
    };
    let roots = [
        (base_path.join("sessions"), false),
        (base_path.join("archived_sessions"), true),
    ];
    let mut groups: HashMap<String, CodexProjectListingGroup> = HashMap::new();
    let mut candidates = Vec::new();

    for (root, is_archived) in roots {
        let is_directory = fs::symlink_metadata(&root)
            .map(|metadata| metadata.file_type().is_dir())
            .unwrap_or(false);
        if !is_directory {
            continue;
        }
        for entry in WalkDir::new(root)
            .min_depth(1)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
            .filter(|entry| is_discoverable_rollout(entry.path()))
        {
            let rollout_path = entry.path();
            let Ok((info, _)) =
                probe_cached_session_info(&base_path, rollout_path, &old_cache, &mut next_cache)
            else {
                continue;
            };
            candidates.push((info, is_archived));
        }
    }

    save_session_metadata_cache(&base_path, &next_cache);
    for (info, is_archived) in select_current_session_infos(&base_path, candidates) {
        let project_path = info.cwd.clone().unwrap_or_else(|| "unknown".to_string());
        let project_last_modified = file_modified_rfc3339(Path::new(&info.file_path));
        let session = session_from_info(info, &project_path, &title_index);
        let group =
            groups
                .entry(project_path.clone())
                .or_insert_with(|| CodexProjectListingGroup {
                    last_modified: project_last_modified.clone(),
                    sessions: Vec::new(),
                });
        if project_last_modified > group.last_modified {
            group.last_modified = project_last_modified;
        }
        group.sessions.push(CodexSessionListing {
            session,
            project_path,
            is_archived,
        });
    }
    let mut groups: Vec<CodexProjectListingGroup> = groups.into_values().collect();
    groups.sort_by(|left, right| right.last_modified.cmp(&left.last_modified));
    let mut sessions = Vec::new();
    for mut group in groups {
        group
            .sessions
            .sort_by(|left, right| right.session.last_modified.cmp(&left.session.last_modified));
        sessions.extend(group.sessions);
    }
    Ok(sessions)
}

fn exact_rollout_path_provenance(
    base_path: &Path,
    session_path: &str,
) -> Result<Option<bool>, String> {
    let rollout_path = Path::new(session_path);
    if !rollout_path.is_absolute() {
        return Err("Codex session path must be a non-empty absolute path".to_string());
    }
    let mut root_provenance = None;
    for (root, is_archived) in [
        (base_path.join("sessions"), false),
        (base_path.join("archived_sessions"), true),
    ] {
        let Ok(relative_path) = rollout_path.strip_prefix(&root) else {
            continue;
        };
        let components: Vec<_> = relative_path.components().collect();
        if components.is_empty()
            || components
                .iter()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(format!(
                "Session path is not an exact Codex rollout path: {session_path}"
            ));
        }
        let mut exact_path = root.clone();
        for component in &components {
            let Component::Normal(name) = component else {
                unreachable!("relative components were validated above");
            };
            exact_path.push(name);
        }
        if exact_path.as_os_str() != rollout_path.as_os_str() {
            return Err(format!(
                "Session path is not an exact Codex rollout path: {session_path}"
            ));
        }

        let root_metadata = match fs::symlink_metadata(&root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "Failed to inspect Codex session directory: {error}"
                ));
            }
        };
        if !root_metadata.file_type().is_dir() || is_symlink_or_reparse(&root_metadata) {
            return Err(format!(
                "Codex session directory is not a direct directory: {}",
                root.display()
            ));
        }

        let mut current = root.clone();
        for (index, component) in components.iter().enumerate() {
            let Component::Normal(name) = component else {
                unreachable!("relative components were validated above");
            };
            current.push(name);
            let metadata = match fs::symlink_metadata(&current) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    return Err(format!("Failed to inspect session path: {error}"));
                }
            };
            if is_symlink_or_reparse(&metadata) {
                return Err(format!(
                    "Session path contains a symbolic link or reparse point: {session_path}"
                ));
            }
            let is_final = index + 1 == components.len();
            if (is_final && !metadata.file_type().is_file())
                || (!is_final && !metadata.file_type().is_dir())
            {
                return Ok(None);
            }
        }

        let canonical_root = root
            .canonicalize()
            .map_err(|error| format!("Failed to resolve Codex session directory: {error}"))?;
        let canonical_rollout = rollout_path
            .canonicalize()
            .map_err(|error| format!("Failed to resolve session path: {error}"))?;
        if !canonical_rollout.starts_with(&canonical_root) {
            return Err(format!(
                "Session path is outside Codex session directories: {session_path}"
            ));
        }
        root_provenance = Some(is_archived);
        break;
    }
    let Some(is_archived) = root_provenance else {
        return Err(format!(
            "Session path is outside Codex session directories: {session_path}"
        ));
    };
    if !is_discoverable_rollout(rollout_path) {
        return Ok(None);
    }
    Ok(Some(is_archived))
}

/// Load one Codex listing row from an exact live rollout path without walking
/// any other rollout. Lexical and canonical confinement plus archive provenance
/// are validated against the active/archive roots, while the exact provider path
/// is retained for cache identity and serialized parity with `load_all_sessions`.
pub(crate) fn load_session_metadata_by_path(
    session_path: &str,
) -> Result<Option<CodexSessionListing>, String> {
    let base_path_string = get_base_path().ok_or("Codex base path not found")?;
    crate::utils::require_absolute_path(&base_path_string, "Codex base path")?;
    let base_path = PathBuf::from(&base_path_string);
    let Some(is_archived) = exact_rollout_path_provenance(&base_path, session_path)? else {
        return Ok(None);
    };
    let rollout_path = Path::new(session_path);
    let old_cache = load_session_metadata_cache(&base_path);
    let mut next_cache = old_cache.clone();
    next_cache.version = SESSION_METADATA_CACHE_VERSION;
    let (info, cache_updated) =
        probe_cached_session_info(&base_path, rollout_path, &old_cache, &mut next_cache)?;
    if cache_updated {
        if let Some(key) = session_metadata_cache_key(&base_path, rollout_path) {
            if let Some(entry) = next_cache.entries.remove(&key) {
                merge_session_metadata_cache_entry(&base_path, rollout_path, key, entry);
            }
        }
    }
    if info.history_mode.as_deref() == Some("paginated")
        && !is_current_paginated_rollout(&base_path, &info)
    {
        return Ok(None);
    }
    let info = logical_session_info(&base_path, info, &mut next_cache, &mut HashSet::new())?;
    let project_path = info.cwd.clone().unwrap_or_else(|| "unknown".to_string());
    let title_index = load_native_title_index(&base_path_string);
    let session = session_from_info(info, &project_path, &title_index);
    Ok(Some(CodexSessionListing {
        session,
        project_path,
        is_archived,
    }))
}

/// Resolve one canonical Codex thread id without parsing unrelated rollouts.
/// SQLite owns the selected carrier for paginated threads; otherwise rollout
/// filenames provide a bounded discovery index before the exact path loader
/// applies its confinement, cache, current-carrier, and live-overlay checks.
pub(crate) fn load_session_metadata_by_id(
    session_id: &str,
) -> Result<Option<CodexSessionListing>, String> {
    if !is_canonical_session_id(session_id) {
        return Ok(None);
    }
    let base_path_string = get_base_path().ok_or("Codex base path not found")?;
    crate::utils::require_absolute_path(&base_path_string, "Codex base path")?;
    let base_path = PathBuf::from(&base_path_string);

    if let Some((selection, selected_path)) = indexed_rollout_selection(&base_path, session_id) {
        if selected_path.is_file() {
            if let Ok(Some(listing)) =
                load_session_metadata_by_path(&selected_path.to_string_lossy())
            {
                return Ok((listing.session.actual_session_id == session_id).then_some(listing));
            }
        }
        if selection.history_mode.as_deref() == Some("paginated") {
            return Ok(None);
        }
    }

    let mut legacy = Vec::<PathBuf>::new();
    let mut paginated = Vec::<(String, String, PathBuf)>::new();
    for root in [
        base_path.join("sessions"),
        base_path.join("archived_sessions"),
    ] {
        if !root.is_dir() {
            continue;
        }
        for entry in WalkDir::new(root)
            .min_depth(1)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
            .filter(|entry| is_discoverable_rollout(entry.path()))
        {
            let Some(identity) = rollout_file_identity(entry.path()) else {
                continue;
            };
            if identity.thread_id != session_id {
                continue;
            }
            let rollout_path = entry.into_path();
            let header = read_rollout_header(&rollout_path).ok().flatten();
            if header.as_ref().is_some_and(|header| {
                !header.session_id.is_empty() && header.session_id != session_id
            }) {
                continue;
            }
            if header
                .as_ref()
                .and_then(|header| header.history_mode.as_deref())
                == Some("paginated")
            {
                paginated.push((identity.ordering_key, identity.rollout_id, rollout_path));
            } else {
                legacy.push(rollout_path);
            }
        }
    }
    let logical_match_count = legacy.len() + usize::from(!paginated.is_empty());
    if logical_match_count > 1 {
        return Err(format!(
            "'{session_id}' is ambiguous — {logical_match_count} codex sessions match; use a session path"
        ));
    }
    let rollout_path = if let Some(rollout_path) = legacy.pop() {
        rollout_path
    } else if let Some((_, _, rollout_path)) = paginated
        .into_iter()
        .max_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)))
    {
        rollout_path
    } else {
        return Ok(None);
    };
    let listing = load_session_metadata_by_path(&rollout_path.to_string_lossy())?;
    Ok(listing.filter(|listing| listing.session.actual_session_id == session_id))
}

/// Read only provider-authenticated rollout headers needed to discover the
/// current descendant graph for one Codex parent. This deliberately avoids the
/// provider-wide title, summary, count, and message metadata work performed by
/// `load_all_sessions`.
pub(crate) fn load_session_subagent_relations(
    parent_session_id: &str,
) -> Result<Vec<CodexSubagentRelation>, String> {
    if !is_canonical_session_id(parent_session_id) {
        return Err("Codex subagent parent must be a canonical session id".to_string());
    }
    let base_path_string = get_base_path().ok_or("Codex base path not found")?;
    crate::utils::require_absolute_path(&base_path_string, "Codex base path")?;
    let base_path = PathBuf::from(base_path_string);
    let selections = load_sqlite_rollout_selections(&base_path);
    let metadata_cache = load_session_metadata_cache(&base_path);

    #[derive(Clone)]
    struct Candidate {
        relation: Option<CodexSubagentRelation>,
        session_id: String,
        history_mode: Option<String>,
        ordering_key: String,
        rollout_id: String,
        rollout_path: PathBuf,
    }

    let mut candidates = Vec::new();
    for root in [
        base_path.join("sessions"),
        base_path.join("archived_sessions"),
    ] {
        if !root.is_dir() {
            continue;
        }
        for entry in WalkDir::new(root)
            .min_depth(1)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
            .filter(|entry| is_discoverable_rollout(entry.path()))
        {
            let rollout_path = entry.into_path();
            let cached_info = session_metadata_cache_key(&base_path, &rollout_path)
                .and_then(|key| metadata_cache.entries.get(&key))
                .filter(|cached| {
                    session_info_fingerprint(&rollout_path).as_ref() == Some(&cached.fingerprint)
                })
                .map(|cached| &cached.info);
            let (session_id, forked_from_id, subagent_provenance, history_mode) =
                if let Some(info) = cached_info {
                    (
                        info.session_id.clone(),
                        info.forked_from_id.clone(),
                        info.subagent_provenance.clone(),
                        info.history_mode.clone(),
                    )
                } else {
                    let Ok(Some(header)) = read_rollout_header(&rollout_path) else {
                        continue;
                    };
                    (
                        header.session_id,
                        header.forked_from_id,
                        header.subagent_provenance,
                        header.history_mode,
                    )
                };
            if session_id.is_empty() {
                continue;
            }
            let identity = rollout_file_identity(&rollout_path);
            let relation = subagent_provenance.map(|subagent_provenance| CodexSubagentRelation {
                actual_session_id: session_id.clone(),
                file_path: rollout_path.to_string_lossy().to_string(),
                forked_from_id: forked_from_id.clone(),
                subagent_provenance,
            });
            candidates.push(Candidate {
                relation,
                session_id,
                history_mode,
                ordering_key: identity
                    .as_ref()
                    .map(|identity| identity.ordering_key.clone())
                    .unwrap_or_default(),
                rollout_id: identity
                    .map(|identity| identity.rollout_id)
                    .unwrap_or_default(),
                rollout_path,
            });
        }
    }

    let mut current = Vec::new();
    let mut paginated = HashMap::<String, Vec<Candidate>>::new();
    for candidate in candidates {
        if candidate.history_mode.as_deref() == Some("paginated")
            && !candidate.rollout_id.is_empty()
        {
            paginated
                .entry(candidate.session_id.clone())
                .or_default()
                .push(candidate);
        } else {
            current.push(candidate);
        }
    }
    for (session_id, mut pages) in paginated {
        if let Some(selection) = selections.get(&session_id) {
            let selected_path = resolve_sqlite_rollout_path(&selection.rollout_path);
            if let Some(index) = pages
                .iter()
                .position(|candidate| rollout_paths_match(&candidate.rollout_path, &selected_path))
            {
                current.push(pages.swap_remove(index));
                continue;
            }
            if selection.history_mode.as_deref() == Some("paginated") {
                continue;
            }
        }
        if let Some(selected) = pages.into_iter().max_by(|left, right| {
            left.ordering_key
                .cmp(&right.ordering_key)
                .then_with(|| left.rollout_id.cmp(&right.rollout_id))
        }) {
            current.push(selected);
        }
    }

    let mut children = HashMap::<String, Vec<CodexSubagentRelation>>::new();
    for relation in current
        .into_iter()
        .filter_map(|candidate| candidate.relation)
    {
        let Some(parent) = relation
            .subagent_provenance
            .parent_session_id
            .as_ref()
            .filter(|parent| !parent.is_empty())
        else {
            continue;
        };
        children.entry(parent.clone()).or_default().push(relation);
    }
    for relations in children.values_mut() {
        relations.sort_by(|left, right| {
            left.actual_session_id
                .cmp(&right.actual_session_id)
                .then_with(|| left.file_path.cmp(&right.file_path))
        });
    }

    let mut descendants = Vec::new();
    let mut pending = vec![parent_session_id.to_string()];
    let mut next = 0usize;
    let mut visited = HashSet::new();
    while next < pending.len() {
        let parent = pending[next].clone();
        next += 1;
        for relation in children.get(&parent).into_iter().flatten() {
            if visited.insert(relation.actual_session_id.clone()) {
                pending.push(relation.actual_session_id.clone());
                descendants.push(relation.clone());
            }
        }
    }
    Ok(descendants)
}

/// Load sessions for a Codex project (filtered by cwd)
pub fn load_sessions(
    project_path: &str,
    _exclude_sidechain: bool,
) -> Result<Vec<ClaudeSession>, String> {
    // Extract cwd from virtual path "codex://{cwd}"
    let target_cwd = project_path
        .strip_prefix("codex://")
        .unwrap_or(project_path);
    let mut sessions: Vec<ClaudeSession> = load_all_sessions()?
        .into_iter()
        .filter(|listed| listed.project_path == target_cwd)
        .map(|listed| listed.session)
        .collect();
    sessions.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
    Ok(sessions)
}

/// Derive listing metadata from one already-confined immutable rollout without
/// consulting `CODEX_HOME`, the native title index, or any current live state.
pub(crate) fn load_offline_session_metadata(
    rollout_path: &Path,
) -> Result<(ClaudeSession, Option<String>), String> {
    let info = extract_session_info(rollout_path)?;
    let project_path = info.cwd.clone();
    let project_name = project_path
        .as_deref()
        .and_then(|cwd| Path::new(cwd).file_name())
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    Ok((
        ClaudeSession {
            session_id: info.file_path.clone(),
            actual_session_id: info.session_id,
            file_path: info.file_path,
            project_name,
            message_count: info.message_count,
            first_message_time: info.first_message_time,
            last_message_time: info.last_message_time,
            last_modified: info.last_modified,
            has_tool_use: info.has_tool_use,
            has_errors: false,
            summary: info.summary,
            title_history: Vec::new(),
            is_renamed: false,
            provider: Some("codex".to_string()),
            storage_type: None,
            entrypoint: info.entrypoint,
            forked_from_id: info.forked_from_id,
            subagent_provenance: info.subagent_provenance,
        },
        project_path,
    ))
}

/// Parse an immutable rollout after the headless offline boundary has confined
/// it to the selected backup payload.
pub(crate) fn load_offline_messages(rollout_path: &Path) -> Result<Vec<ClaudeMessage>, String> {
    if !is_discoverable_rollout(rollout_path) {
        return Err("Offline Codex session is not a supported rollout carrier".to_string());
    }
    parse_rollout_file(rollout_path)
}

fn find_rollout_path_by_id(base_path: &Path, rollout_id: &str) -> Result<PathBuf, String> {
    let mut matches = Vec::new();
    for root in [
        base_path.join("sessions"),
        base_path.join("archived_sessions"),
    ] {
        if !root.is_dir() {
            continue;
        }
        for entry in WalkDir::new(root)
            .min_depth(1)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
            .filter(|entry| is_discoverable_rollout(entry.path()))
        {
            if rollout_file_identity(entry.path())
                .is_some_and(|identity| identity.rollout_id == rollout_id)
            {
                matches.push(entry.into_path());
            }
        }
    }
    match matches.len() {
        0 => Err(format!(
            "Codex history_base rollout {rollout_id} was not found"
        )),
        1 => validate_session_path(&matches[0], &matches[0].to_string_lossy()),
        count => Err(format!(
            "Codex history_base rollout {rollout_id} is ambiguous across {count} carriers"
        )),
    }
}

fn validate_history_cutoff(
    rollout_id: &str,
    bytes: &[u8],
    base: &CodexHistoryBase,
) -> Result<usize, String> {
    if base.thread_id != rollout_id {
        return Err(format!(
            "Codex history_base expected rollout {}, found {rollout_id}",
            base.thread_id
        ));
    }
    let cutoff = usize::try_from(base.end_byte_offset)
        .map_err(|_| "Codex history_base byte cutoff does not fit this platform".to_string())?;
    if cutoff > bytes.len() {
        return Err(format!(
            "Codex history_base byte cutoff {cutoff} exceeds rollout {rollout_id} length {}",
            bytes.len()
        ));
    }
    if cutoff < bytes.len() && cutoff > 0 && bytes.get(cutoff - 1) != Some(&b'\n') {
        return Err(format!(
            "Codex history_base byte cutoff {cutoff} splits a rollout record"
        ));
    }
    if cutoff == 0 {
        if base.end_ordinal_exclusive != 0 {
            return Err(
                "Codex history_base has a nonzero ordinal at an empty byte cutoff".to_string(),
            );
        }
        return Ok(cutoff);
    }
    let ranges = find_line_ranges(&bytes[..cutoff]);
    let last_ordinal = ranges.iter().rev().find_map(|&(start, end)| {
        let mut line = bytes[start..end].to_vec();
        simd_json::from_slice::<Value>(&mut line)
            .ok()?
            .get("ordinal")?
            .as_u64()
    });
    if last_ordinal.and_then(|ordinal| ordinal.checked_add(1)) != Some(base.end_ordinal_exclusive) {
        return Err(format!(
            "Codex history_base ordinal {} does not match the bounded rollout prefix",
            base.end_ordinal_exclusive
        ));
    }
    Ok(cutoff)
}

fn append_rollout_lineage(
    base_path: &Path,
    rollout_path: &Path,
    bounded_by: Option<&CodexHistoryBase>,
    seen: &mut HashSet<String>,
    output: &mut Vec<u8>,
    segments: &mut Vec<CodexSnapshotLineageSegment>,
    mut captured: Option<&mut CodexLineageCapture>,
) -> Result<(), String> {
    const MAX_LINEAGE_DEPTH: usize = 128;
    let identity = rollout_file_identity(rollout_path).ok_or_else(|| {
        format!(
            "Codex paginated rollout has no canonical physical id: {}",
            rollout_path.display()
        )
    })?;
    if seen.len() >= MAX_LINEAGE_DEPTH {
        return Err("Codex history_base lineage exceeds the supported depth".to_string());
    }
    if !seen.insert(identity.rollout_id.clone()) {
        return Err(format!(
            "Codex history_base lineage contains a cycle at {}",
            identity.rollout_id
        ));
    }

    let metadata = captured
        .is_some()
        .then(|| fs::metadata(rollout_path).map_err(|error| error.to_string()))
        .transpose()?;
    let (bytes, encoded_identity) = if let Some(capture) = captured.as_deref_mut() {
        let bytes = read_rollout_bytes_bounded(rollout_path, capture.remaining_decoded_bytes)?;
        capture.remaining_decoded_bytes -= bytes.len();
        (bytes, None)
    } else {
        read_rollout_bytes_for_lineage(rollout_path)?
    };
    let header = parse_rollout_header(&bytes)?.ok_or_else(|| {
        format!(
            "Codex paginated rollout has no session_meta: {}",
            rollout_path.display()
        )
    })?;
    if !header.session_id.is_empty() && header.session_id != identity.thread_id {
        return Err(format!(
            "Codex rollout filename thread {} disagrees with session_meta {}",
            identity.thread_id, header.session_id
        ));
    }
    if header.history_mode.as_deref() != Some("paginated") {
        return Err("Codex history_base lineage contains a non-paginated rollout".to_string());
    }
    if let Some(history_base) = header.history_base.as_ref() {
        if header.first_ordinal != Some(history_base.end_ordinal_exclusive) {
            return Err(format!(
                "Codex continuation starts at {:?}, expected ordinal {}",
                header.first_ordinal, history_base.end_ordinal_exclusive
            ));
        }
        let ancestor = find_rollout_path_by_id(base_path, &history_base.thread_id)?;
        append_rollout_lineage(
            base_path,
            &ancestor,
            Some(history_base),
            seen,
            output,
            segments,
            captured.as_deref_mut(),
        )?;
    }
    let cutoff = match bounded_by {
        Some(base) => validate_history_cutoff(&identity.rollout_id, &bytes, base)?,
        None => bytes.len(),
    };
    output.extend_from_slice(&bytes[..cutoff]);
    let accepted_len =
        u64::try_from(cutoff).map_err(|_| "Codex rollout is too large to cursor".to_string())?;
    let accepted_digest = digest_bytes(&bytes[..cutoff]);
    let encoded_proof =
        encoded_identity.map(|identity| identity.bind_prefix(accepted_len, &accepted_digest));
    segments.push(CodexSnapshotLineageSegment {
        canonical_path: rollout_path.to_string_lossy().into_owned(),
        accepted_len,
        accepted_digest,
        encoded_proof,
    });
    if let (Some(captured), Some(metadata)) = (captured, metadata) {
        captured.carriers.push(CapturedCodexLineageCarrier {
            canonical_path: rollout_path.to_path_buf(),
            identity,
            header,
            history_base: bounded_by.cloned(),
            bytes: bytes.to_vec(),
            accepted_len: cutoff,
            metadata,
        });
    }
    Ok(())
}

fn logical_rollout_bytes(
    base_path: &Path,
    selected_path: &Path,
) -> Result<
    (
        Vec<u8>,
        CodexRolloutHeader,
        Vec<CodexSnapshotLineageSegment>,
    ),
    String,
> {
    #[cfg(test)]
    LOGICAL_ROLLOUT_MATERIALIZATION_COUNT.with(|count| count.set(count.get() + 1));
    let selected_bytes = read_rollout_bytes(selected_path)?;
    let selected_header = parse_rollout_header(&selected_bytes)?.ok_or_else(|| {
        format!(
            "Codex paginated rollout has no session_meta: {}",
            selected_path.display()
        )
    })?;
    let mut bytes = Vec::new();
    let mut segments = Vec::new();
    append_rollout_lineage(
        base_path,
        selected_path,
        None,
        &mut HashSet::new(),
        &mut bytes,
        &mut segments,
        None,
    )?;
    Ok((bytes, selected_header, segments))
}

fn captured_logical_rollout_bytes(
    base_path: &Path,
    selected_path: &Path,
) -> Result<
    (
        Vec<u8>,
        CodexRolloutHeader,
        Vec<CapturedCodexLineageCarrier>,
    ),
    String,
> {
    let mut bytes = Vec::new();
    let mut segments = Vec::new();
    let mut captured = CodexLineageCapture {
        carriers: Vec::new(),
        remaining_decoded_bytes: SUPPLEMENTAL_HISTORY_MAX_CAPTURED_DECODED_BYTES,
    };
    append_rollout_lineage(
        base_path,
        selected_path,
        None,
        &mut HashSet::new(),
        &mut bytes,
        &mut segments,
        Some(&mut captured),
    )?;
    let selected_header = captured
        .carriers
        .last()
        .map(|carrier| carrier.header.clone())
        .ok_or_else(|| "Codex paginated lineage is empty".to_string())?;
    Ok((bytes, selected_header, captured.carriers))
}

fn parse_logical_rollout_bytes(
    canonical_path: &Path,
    header: &CodexRolloutHeader,
    bytes: &[u8],
) -> Result<Vec<ClaudeMessage>, String> {
    parse_logical_rollout_outcome(canonical_path, header, bytes).map(|outcome| outcome.messages)
}

fn parse_logical_rollout_outcome(
    canonical_path: &Path,
    header: &CodexRolloutHeader,
    bytes: &[u8],
) -> Result<CodexParseOutcome, String> {
    let ranges = find_line_ranges(bytes);
    let mut state = CodexParserState::initial(canonical_path);
    state.meta_seen = true;
    state.final_response.allow_final_response = header.allow_final_response;
    state.session_id = if header.session_id.is_empty() {
        session_id_from_rollout_filename(canonical_path).unwrap_or_default()
    } else {
        header.session_id.clone()
    };
    state
        .forked_from_session_id
        .clone_from(&header.forked_from_id);
    let checkpoint = CodexParserCheckpoint {
        byte_offset: 0,
        replace_from: 0,
        source_line: 0,
        state: state.clone(),
        detached_active_lanes: Vec::new(),
    };
    parse_rollout_slice(bytes, &ranges, state, checkpoint, None, 0).map_err(|()| {
        "Codex paginated rollout unexpectedly referenced an earlier prefix".to_string()
    })
}

fn parse_live_rollout(canonical_path: &Path) -> Result<Vec<ClaudeMessage>, String> {
    let current_bytes = read_rollout_bytes(canonical_path)?;
    let Some(header) = parse_rollout_header(&current_bytes)? else {
        return parse_rollout_file(canonical_path);
    };
    if header.history_base.is_none() {
        return parse_rollout_file(canonical_path);
    }
    let base_path = PathBuf::from(get_base_path().ok_or("Codex base path not found")?);
    let (bytes, header, _) = logical_rollout_bytes(&base_path, canonical_path)?;
    parse_logical_rollout_bytes(canonical_path, &header, &bytes)
}

/// Load all messages from a Codex rollout file
pub fn load_messages(session_path: &str) -> Result<Vec<ClaudeMessage>, String> {
    let path = Path::new(session_path);
    if !path.exists() {
        return Err(format!("Session file not found: {session_path}"));
    }
    let canonical_path = validate_session_path(path, session_path)?;
    parse_live_rollout(&canonical_path)
}

/// Parse an already-validated Codex rollout JSONL file into messages. Pure of
/// base-path/scheme concerns so providers sharing the identical rollout format
/// (e.g. Open Interpreter) can validate against their own root, call this, and
/// re-tag the provider on the result.
#[allow(unsafe_code)] // Required for mmap performance optimization
pub(crate) fn parse_rollout_file(canonical_path: &Path) -> Result<Vec<ClaudeMessage>, String> {
    let mmap = read_rollout_bytes(canonical_path)?;
    parse_rollout_bytes(canonical_path, &mmap)
}

fn parse_rollout_bytes(canonical_path: &Path, bytes: &[u8]) -> Result<Vec<ClaudeMessage>, String> {
    let ranges = find_line_ranges(bytes);
    let state = CodexParserState::initial(canonical_path);
    let checkpoint = CodexParserCheckpoint {
        byte_offset: 0,
        replace_from: 0,
        source_line: 0,
        state: state.clone(),
        detached_active_lanes: Vec::new(),
    };
    parse_rollout_slice(bytes, &ranges, state, checkpoint, None, 0)
        .map(|outcome| outcome.messages)
        .map_err(|()| "Codex rollout unexpectedly referenced an earlier prefix".to_string())
}

fn message_vectors_match(left: &[ClaudeMessage], right: &[ClaudeMessage]) -> Result<bool, String> {
    let left = serde_json::to_vec(left)
        .map_err(|error| format!("Failed to compare normalized Codex messages: {error}"))?;
    let right = serde_json::to_vec(right)
        .map_err(|error| format!("Failed to compare normalized Codex messages: {error}"))?;
    Ok(left == right)
}

fn require_message_prefix(
    prefix: &[ClaudeMessage],
    complete: &[ClaudeMessage],
    boundary: &str,
) -> Result<(), String> {
    if prefix.len() > complete.len() || !message_vectors_match(prefix, &complete[..prefix.len()])? {
        return Err(format!(
            "Codex supplemental history changes normalized messages across the {boundary} boundary"
        ));
    }
    Ok(())
}

fn validate_supplemental_ordinal_range(
    bytes: &[u8],
    start_ordinal: u64,
    range_name: &str,
) -> Result<u64, String> {
    if bytes.is_empty() {
        return Ok(start_ordinal);
    }
    if !bytes.ends_with(b"\n") {
        return Err(format!(
            "Codex supplemental {range_name} ends with an incomplete final JSONL record"
        ));
    }
    let mut expected = start_ordinal;
    for chunk in bytes.split_inclusive(|byte| *byte == b'\n') {
        let line = chunk.strip_suffix(b"\n").unwrap_or(chunk);
        if line.is_empty() {
            return Err(format!(
                "Codex supplemental {range_name} contains an empty JSONL record"
            ));
        }
        let mut buffer = line.to_vec();
        let value: Value = simd_json::from_slice(&mut buffer)
            .map_err(|_| format!("Codex supplemental {range_name} contains malformed JSON"))?;
        let ordinal = value
            .get("ordinal")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                format!("Codex supplemental {range_name} record has no integer ordinal")
            })?;
        if ordinal != expected {
            return Err(format!(
                "Codex supplemental {range_name} ordinal {ordinal} does not match expected ordinal {expected}"
            ));
        }
        expected = expected
            .checked_add(1)
            .ok_or_else(|| format!("Codex supplemental {range_name} ordinal overflowed"))?;
    }
    Ok(expected)
}

fn validate_supplemental_authorship(messages: &[ClaudeMessage]) -> Result<(), String> {
    let authored = messages.iter().filter(|message| {
        message.message_type == "user"
            && matches!(
                message.subtype.as_deref(),
                Some(AUTHORED_USER_SUBTYPE | STEER_SUBTYPE)
            )
    });
    let mut count = 0usize;
    for message in authored {
        count += 1;
        if !message.record_ref.as_ref().is_some_and(|record_ref| {
            record_ref.version == 1
                && record_ref.scope == "session"
                && record_ref.scheme == "codex-response-item"
        }) {
            return Err(
                "Codex supplemental authored input has no certified codex-response-item recordRef"
                    .to_string(),
            );
        }
    }
    if count == 0 {
        return Err("Codex supplemental tail has no certified authored user turn".to_string());
    }
    Ok(())
}

fn validate_history_record_refs<'a>(
    message_sets: impl IntoIterator<Item = &'a [ClaudeMessage]>,
) -> Result<(), String> {
    let mut seen = HashSet::new();
    for messages in message_sets {
        for record_ref in messages
            .iter()
            .filter_map(|message| message.record_ref.as_ref())
        {
            if !seen.insert(record_ref.clone()) {
                return Err(
                    "Codex supplemental history contains a duplicate certified recordRef"
                        .to_string(),
                );
            }
        }
    }
    Ok(())
}

fn verify_captured_history_sources(
    base_path: &Path,
    carriers: &[CapturedCodexLineageCarrier],
) -> Result<(), String> {
    for carrier in carriers {
        if carrier.history_base.is_some() {
            let resolved = find_rollout_path_by_id(base_path, &carrier.identity.rollout_id)?;
            if !rollout_paths_match(&resolved, &carrier.canonical_path) {
                return Err(
                    "Codex supplemental carrier identity changed during capture".to_string()
                );
            }
        }
        let after = fs::metadata(&carrier.canonical_path).map_err(|error| error.to_string())?;
        if !metadata_stayed_stable(&carrier.metadata, &after) {
            return Err("Codex supplemental source changed during capture".to_string());
        }
        let verified = read_rollout_bytes_bounded(&carrier.canonical_path, carrier.bytes.len())?;
        if &*verified != carrier.bytes.as_slice() {
            return Err("Codex supplemental source fingerprint changed during capture".to_string());
        }
    }
    Ok(())
}

fn stable_non_paginated_history(canonical_path: &Path) -> Result<CodexSessionHistory, String> {
    let before = fs::metadata(canonical_path).map_err(|error| error.to_string())?;
    let bytes = read_rollout_bytes_bounded(
        canonical_path,
        SUPPLEMENTAL_HISTORY_MAX_CAPTURED_DECODED_BYTES,
    )?;
    let header = parse_rollout_header(&bytes)?;
    if header
        .as_ref()
        .is_some_and(|header| header.history_base.is_some())
    {
        return Err("Codex history source changed pagination mode during capture".to_string());
    }
    let session_id = header
        .map(|header| header.session_id)
        .filter(|id| !id.is_empty())
        .or_else(|| session_id_from_rollout_filename(canonical_path))
        .ok_or_else(|| "Codex history source has no stable logical session id".to_string())?;
    let primary = finalize_loaded_messages(parse_rollout_bytes(canonical_path, &bytes)?);
    let after = fs::metadata(canonical_path).map_err(|error| error.to_string())?;
    let verified = read_rollout_bytes_bounded(canonical_path, bytes.len())?;
    if !metadata_stayed_stable(&before, &after) || *verified != *bytes {
        return Err("Codex history source changed during capture".to_string());
    }
    Ok(CodexSessionHistory {
        schema_version: 1,
        provider: "codex",
        session_id,
        primary,
        supplemental: Vec::new(),
    })
}

/// Load the ordinary Codex projection plus independently certified superseded
/// tails from same-thread paginated carriers.
pub(crate) fn load_session_history(session_path: &str) -> Result<CodexSessionHistory, String> {
    let path = Path::new(session_path);
    if !path.exists() {
        return Err(format!("Session file not found: {session_path}"));
    }
    let canonical_path = validate_session_path(path, session_path)?;
    let selected_bytes = read_rollout_bytes_bounded(
        &canonical_path,
        SUPPLEMENTAL_HISTORY_MAX_CAPTURED_DECODED_BYTES,
    )?;
    let selected_header = parse_rollout_header(&selected_bytes)?;
    if !selected_header
        .as_ref()
        .is_some_and(|header| header.history_base.is_some())
    {
        return stable_non_paginated_history(&canonical_path);
    }

    let base_path = PathBuf::from(get_base_path().ok_or("Codex base path not found")?);
    let (logical_bytes, selected_header, carriers) =
        captured_logical_rollout_bytes(&base_path, &canonical_path)?;
    let session_id = (!selected_header.session_id.is_empty())
        .then(|| selected_header.session_id.clone())
        .or_else(|| session_id_from_rollout_filename(&canonical_path))
        .ok_or_else(|| "Codex paginated history has no stable logical session id".to_string())?;
    let captured_bytes = carriers
        .iter()
        .try_fold(0usize, |total, carrier| {
            total.checked_add(carrier.bytes.len())
        })
        .ok_or_else(|| "Codex supplemental history decoded-byte size overflowed".to_string())?;
    if captured_bytes > SUPPLEMENTAL_HISTORY_MAX_CAPTURED_DECODED_BYTES {
        return Err("Codex supplemental history exceeds the decoded-byte limit".to_string());
    }

    let primary_raw =
        parse_logical_rollout_bytes(&canonical_path, &selected_header, &logical_bytes)?;
    let primary = finalize_loaded_messages(primary_raw);
    let mut accepted_bytes = Vec::with_capacity(logical_bytes.len());
    let mut pending = Vec::<PendingCodexSupplementalGroup>::new();
    let mut replayed_decoded_bytes = logical_bytes.len();

    for carrier in &carriers {
        let prefix_before_carrier = accepted_bytes.len();
        accepted_bytes.extend_from_slice(&carrier.bytes[..carrier.accepted_len]);
        let Some(history_base) = carrier.history_base.as_ref() else {
            continue;
        };
        if carrier.accepted_len == carrier.bytes.len() || carrier.identity.thread_id != session_id {
            // A fork may retain a parent thread's accepted prefix, but its
            // abandoned parent tail is not superseded history of the child.
            continue;
        }
        if pending.len() >= SUPPLEMENTAL_HISTORY_MAX_GROUPS {
            return Err("Codex supplemental history exceeds the group limit".to_string());
        }

        let accepted_ordinal_start = carrier
            .header
            .first_ordinal
            .ok_or_else(|| "Codex supplemental carrier has no first ordinal".to_string())?;
        let accepted_ordinal_end = validate_supplemental_ordinal_range(
            &carrier.bytes[..carrier.accepted_len],
            accepted_ordinal_start,
            "accepted prefix",
        )?;
        if accepted_ordinal_end != history_base.end_ordinal_exclusive {
            return Err(format!(
                "Codex supplemental accepted prefix ends at ordinal {accepted_ordinal_end}, expected {}",
                history_base.end_ordinal_exclusive
            ));
        }
        let tail_end_ordinal = validate_supplemental_ordinal_range(
            &carrier.bytes[carrier.accepted_len..],
            history_base.end_ordinal_exclusive,
            "tail",
        )?;

        let complete_carrier_len = prefix_before_carrier
            .checked_add(carrier.bytes.len())
            .ok_or_else(|| "Codex supplemental replay size overflowed".to_string())?;
        replayed_decoded_bytes = replayed_decoded_bytes
            .checked_add(accepted_bytes.len())
            .and_then(|bytes| bytes.checked_add(complete_carrier_len))
            .ok_or_else(|| "Codex supplemental replay size overflowed".to_string())?;
        if replayed_decoded_bytes > SUPPLEMENTAL_HISTORY_MAX_REPLAYED_DECODED_BYTES {
            return Err("Codex supplemental history exceeds the replay-byte limit".to_string());
        }
        let accepted_outcome =
            parse_logical_rollout_outcome(&canonical_path, &selected_header, &accepted_bytes)?;
        if usize::try_from(accepted_outcome.checkpoint.byte_offset).ok()
            != Some(accepted_bytes.len())
            || !accepted_outcome.checkpoint.detached_active_lanes.is_empty()
        {
            return Err(
                "Codex supplemental accepted prefix is not a completed parser checkpoint"
                    .to_string(),
            );
        }
        let mut complete_carrier_bytes = Vec::with_capacity(complete_carrier_len);
        complete_carrier_bytes.extend_from_slice(&accepted_bytes[..prefix_before_carrier]);
        complete_carrier_bytes.extend_from_slice(&carrier.bytes);
        let complete_outcome = parse_logical_rollout_outcome(
            &canonical_path,
            &selected_header,
            &complete_carrier_bytes,
        )?;
        if usize::try_from(complete_outcome.checkpoint.byte_offset).ok()
            != Some(complete_carrier_bytes.len())
            || !complete_outcome.checkpoint.detached_active_lanes.is_empty()
        {
            return Err(
                "Codex supplemental tail does not end at a completed parser checkpoint".to_string(),
            );
        }
        require_message_prefix(
            &accepted_outcome.messages,
            &complete_outcome.messages,
            "raw history_base",
        )?;
        let raw_messages = complete_outcome.messages[accepted_outcome.messages.len()..].to_vec();
        let boundary_projection = finalize_loaded_messages(accepted_outcome.messages);
        let complete_projection = finalize_loaded_messages(complete_outcome.messages);
        require_message_prefix(
            &boundary_projection,
            &complete_projection,
            "finalized history_base",
        )?;
        let messages = finalize_loaded_messages(raw_messages);
        let projected_suffix = &complete_projection[boundary_projection.len()..];
        if !message_vectors_match(&messages, projected_suffix)? {
            return Err("Codex supplemental tail is not independently normalizable".to_string());
        }
        validate_supplemental_authorship(&messages)?;

        pending.push(PendingCodexSupplementalGroup {
            carrier: CodexSupplementalCarrier {
                scheme: "codex-rollout",
                id: carrier.identity.rollout_id.clone(),
            },
            accepted_prefix: CodexSourceBounds {
                byte_start: 0,
                byte_end_exclusive: u64::try_from(carrier.accepted_len)
                    .map_err(|_| "Codex supplemental byte offset is too large".to_string())?,
                ordinal_start: accepted_ordinal_start,
                ordinal_end_exclusive: history_base.end_ordinal_exclusive,
            },
            tail: CodexSourceBounds {
                byte_start: u64::try_from(carrier.accepted_len)
                    .map_err(|_| "Codex supplemental byte offset is too large".to_string())?,
                byte_end_exclusive: u64::try_from(carrier.bytes.len())
                    .map_err(|_| "Codex supplemental byte offset is too large".to_string())?,
                ordinal_start: history_base.end_ordinal_exclusive,
                ordinal_end_exclusive: tail_end_ordinal,
            },
            source_fingerprint: CodexSourceFingerprint {
                algorithm: "blake3",
                encoding: "base64url-no-pad",
                byte_domain: "decoded-jsonl",
                byte_length: u64::try_from(carrier.bytes.len())
                    .map_err(|_| "Codex supplemental source is too large".to_string())?,
                value: digest_bytes(&carrier.bytes),
            },
            boundary_projection,
            messages,
        });
    }

    let mut record_ref_sets = Vec::with_capacity(pending.len() + 1);
    record_ref_sets.push(primary.as_slice());
    record_ref_sets.extend(pending.iter().map(|group| group.messages.as_slice()));
    validate_history_record_refs(record_ref_sets)?;

    let mut supplemental = Vec::with_capacity(pending.len());
    for group in pending {
        require_message_prefix(&group.boundary_projection, &primary, "primary placement")?;
        let boundary = group.boundary_projection.len();
        let before = primary[..boundary]
            .iter()
            .rev()
            .find_map(|message| message.record_ref.clone())
            .ok_or_else(|| {
                "Codex supplemental history has no certified preceding primary anchor".to_string()
            })?;
        let after = primary[boundary..]
            .iter()
            .find_map(|message| message.record_ref.clone())
            .ok_or_else(|| {
                "Codex supplemental history has no certified following primary anchor".to_string()
            })?;
        supplemental.push(CodexSupplementalHistoryGroup {
            reason: "superseded-history-base-tail",
            carrier: group.carrier,
            accepted_prefix: group.accepted_prefix,
            tail: group.tail,
            source_fingerprint: group.source_fingerprint,
            anchors: CodexSupplementalAnchors { before, after },
            messages: group.messages,
        });
    }

    verify_captured_history_sources(&base_path, &carriers)?;
    Ok(CodexSessionHistory {
        schema_version: 1,
        provider: "codex",
        session_id,
        primary,
        supplemental,
    })
}

pub(crate) fn validate_authorship_audit_path(session_path: &Path) -> Result<PathBuf, String> {
    if !session_path.is_absolute() {
        return Err("Codex audit rollout path must be absolute".to_string());
    }
    let base_path = PathBuf::from(get_base_path().ok_or("Codex base path not found")?);
    for root in [
        base_path.join("sessions"),
        base_path.join("archived_sessions"),
    ] {
        let Ok(relative) = session_path.strip_prefix(&root) else {
            continue;
        };
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err("Codex audit rollout path is not an exact provider path".to_string());
        }
        let root_metadata = fs::symlink_metadata(&root)
            .map_err(|error| format!("Failed to inspect Codex session directory: {error}"))?;
        if !root_metadata.is_dir() || is_symlink_or_reparse(&root_metadata) {
            return Err("Codex audit session directory is not a direct directory".to_string());
        }
        let mut current = root.clone();
        let component_count = relative.components().count();
        for (index, component) in relative.components().enumerate() {
            let Component::Normal(name) = component else {
                unreachable!("relative path components were validated");
            };
            current.push(name);
            let metadata = fs::symlink_metadata(&current)
                .map_err(|error| format!("Failed to inspect Codex audit rollout: {error}"))?;
            if is_symlink_or_reparse(&metadata) {
                return Err(
                    "Codex audit rollout path contains a symbolic link or reparse point"
                        .to_string(),
                );
            }
            let is_final = index + 1 == component_count;
            if (is_final && !metadata.is_file()) || (!is_final && !metadata.is_dir()) {
                return Err("Codex audit rollout path is not a regular file".to_string());
            }
        }
        let canonical_root = root
            .canonicalize()
            .map_err(|error| format!("Failed to resolve Codex session directory: {error}"))?;
        let canonical_path = session_path
            .canonicalize()
            .map_err(|error| format!("Failed to resolve Codex audit rollout: {error}"))?;
        if !canonical_path.starts_with(canonical_root) {
            return Err(
                "Codex audit rollout path is outside provider session directories".to_string(),
            );
        }
        if !is_discoverable_rollout(&canonical_path) {
            return Err("Codex audit path is not a supported rollout carrier".to_string());
        }
        return Ok(canonical_path);
    }
    Err("Codex audit rollout path is outside provider session directories".to_string())
}

pub(crate) fn parse_authorship_audit(
    session_path: &Path,
) -> Result<CodexAuthorshipAuditProjection, String> {
    let canonical_path = validate_authorship_audit_path(session_path)?;
    let bytes = read_rollout_bytes(&canonical_path)?;
    let ranges = find_line_ranges(&bytes);
    let state = CodexParserState::initial(&canonical_path);
    let checkpoint = CodexParserCheckpoint {
        byte_offset: 0,
        replace_from: 0,
        source_line: 0,
        state: state.clone(),
        detached_active_lanes: Vec::new(),
    };
    let outcome = parse_rollout_slice(&bytes, &ranges, state, checkpoint, None, 0)
        .map_err(|()| "Codex audit parse unexpectedly crossed its prefix".to_string())?;
    let session_id = outcome
        .messages
        .first()
        .map(|message| message.session_id.clone())
        .filter(|session_id| !session_id.is_empty() && session_id != "unknown")
        .ok_or("Codex audit rollout did not expose a stable thread id")?;
    Ok(CodexAuthorshipAuditProjection {
        session_id,
        messages: finalize_loaded_messages(outcome.messages),
        diagnostics: outcome.diagnostics,
    })
}

fn parse_rollout_slice(
    bytes: &[u8],
    ranges: &[(usize, usize)],
    state: CodexParserState,
    checkpoint: CodexParserCheckpoint,
    replay: Option<CodexReplayContext<'_>>,
    source_line_base: usize,
) -> Result<CodexParseOutcome, ()> {
    parse_rollout_slice_capturing(
        bytes,
        ranges,
        state,
        checkpoint,
        replay,
        source_line_base,
        false,
    )
}

fn parse_rollout_slice_capturing(
    bytes: &[u8],
    ranges: &[(usize, usize)],
    mut state: CodexParserState,
    mut checkpoint: CodexParserCheckpoint,
    replay: Option<CodexReplayContext<'_>>,
    source_line_base: usize,
    capture_source_spans: bool,
) -> Result<CodexParseOutcome, ()> {
    let resumed = replay.is_some();
    let mut messages: Vec<ClaudeMessage> = Vec::new();
    let mut source_spans = Vec::<(usize, usize)>::new();
    let mut previous_source_line = source_line_base;
    let mut diagnostics = Vec::new();
    let slice_base_replace_from = checkpoint.replace_from;
    let mut previous_checkpoint = None;
    let mut accepted_len = usize::try_from(checkpoint.byte_offset).map_err(|_| ())?;
    let mut accepted_source_line = checkpoint.source_line;
    let mut question_reply_proofs = Vec::new();
    if !detached_active_lanes_are_valid(&checkpoint.detached_active_lanes) {
        return Err(());
    }
    let detached_turn_ids = checkpoint
        .detached_active_lanes
        .iter()
        .map(|lane| lane.turn_id.clone())
        .collect::<HashSet<_>>();
    let mut active_turn_id = checkpoint
        .detached_active_lanes
        .last()
        .map(|lane| lane.turn_id.clone());
    let mut active_turn_message_start = 0usize;
    let mut active_turn_message_starts = HashMap::<String, usize>::new();
    let mut active_turn_order = checkpoint
        .detached_active_lanes
        .iter()
        .map(|lane| lane.turn_id.clone())
        .collect::<Vec<_>>();
    let mut overlap_ambiguous_turns = checkpoint
        .detached_active_lanes
        .iter()
        .filter(|lane| lane.overlap_ambiguous)
        .map(|lane| lane.turn_id.clone())
        .collect::<HashSet<_>>();
    let mut inferred_provider_turn_messages = HashSet::<usize>::new();
    let mut authorship_tracker =
        CodexAuthorshipTracker::from_detached_active_lanes(&checkpoint.detached_active_lanes);
    let mut question_calls = HashMap::new();
    let mut tool_image_producers = CodexToolImageProducerTracker::default();
    let mut unpaired_async_delivery: Option<(usize, bool)> = None;
    let mut pending_compacted_notification = false;
    let mut pending_fork_rollback: Option<PendingForkRollback> = None;
    let mut pending_fork_branch: Option<PendingForkBranch> = None;

    for (range_index, &(start, end)) in ranges.iter().enumerate() {
        if capture_source_spans {
            source_spans.resize(messages.len(), (previous_source_line, previous_source_line));
        }
        if start < usize::try_from(checkpoint.byte_offset).map_err(|_| ())? {
            continue;
        }
        let line = &bytes[start..end];
        let mut buf = line.to_vec();
        let source_line = source_line_base
            .checked_add(range_index)
            .and_then(|line| line.checked_add(1))
            .ok_or(())?;
        previous_source_line = source_line;
        let val: Value = if let Ok(value) = simd_json::from_slice(&mut buf) {
            value
        } else {
            authorship_tracker.invalidate_all(
                &mut diagnostics,
                "malformed-json",
                source_line,
                None,
            );
            continue;
        };
        accepted_len = if bytes.get(end) == Some(&b'\n') {
            end + 1
        } else {
            end
        };
        accepted_source_line = source_line;
        let line_timestamp = val
            .get("timestamp")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let line_type = val.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let event_type = if line_type == "event_msg" {
            val.get("payload")
                .and_then(|payload| payload.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("")
        } else {
            ""
        };
        if resumed
            && structural_provider_turn_id(&val)
                .is_some_and(|turn_id| detached_turn_ids.contains(turn_id))
        {
            // A detached lane began before the replacement boundary. Any later
            // structural reference can mutate its retained messages or revive
            // ownership state that the compact cursor intentionally omitted.
            return Err(());
        }
        observe_pending_terminal_record(
            &mut authorship_tracker,
            &mut diagnostics,
            line_type,
            event_type,
            val.get("payload"),
            source_line,
        );

        // Current Codex rollouts persist one logical compaction twice: the
        // authoritative `compacted` record carries replacement history, then
        // `context_compacted` announces that same event after bookkeeping.
        // Retain a standalone notification, but suppress the companion while
        // the exact provider sequence remains intact.
        if pending_compacted_notification
            && !matches!(line_type, "world_state" | "turn_context" | "compacted")
            && !(line_type == "event_msg"
                && matches!(
                    event_type,
                    "thread_settings_applied" | "token_count" | "context_compacted"
                ))
        {
            pending_compacted_notification = false;
        }

        match line_type {
            // The first session_meta owns the rollout identity. Later metas are
            // replayed history, except that the first return to the child id
            // closes the raw `codex fork` transition. A positive rollback is
            // classified in place; without one, the existing first child task
            // gains a zero-exclusion boundary annotation.
            "session_meta" => {
                if let Some(payload) = val.get("payload") {
                    let meta_session_id = non_empty_string(payload.get("id"));
                    state.final_response.carrier_allows_final_response =
                        owns_final_response(payload);
                    if !state.meta_seen {
                        state.meta_seen = true;
                        state.final_response.allow_final_response =
                            state.final_response.carrier_allows_final_response;
                        state.session_id = meta_session_id.unwrap_or("unknown").to_string();
                        state.forked_from_session_id =
                            non_empty_string(payload.get("forked_from_id")).map(str::to_string);
                    } else if state.forked_from_session_id.is_some() && !state.fork_transition_seen
                    {
                        match meta_session_id {
                            Some(id) if id == state.session_id && state.fork_replay_seen => {
                                let rollback_candidate = pending_fork_rollback.take();
                                let has_rollback_candidate = rollback_candidate.is_some();
                                if let Some(candidate) = rollback_candidate {
                                    if candidate.replacement_task_started {
                                        if capture_source_spans {
                                            source_spans[candidate.message_index].1 = source_line;
                                        }
                                        let data = messages[candidate.message_index]
                                            .data
                                            .get_or_insert_with(|| {
                                                Value::Object(serde_json::Map::new())
                                            });
                                        if let Some(data) = data.as_object_mut() {
                                            data.insert(
                                                "rollbackOrigin".to_string(),
                                                Value::String("fork".to_string()),
                                            );
                                        }
                                    }
                                }
                                if !has_rollback_candidate {
                                    if let Some(candidate) = pending_fork_branch.take() {
                                        if capture_source_spans {
                                            source_spans[candidate.message_index].1 = source_line;
                                        }
                                        let data = messages[candidate.message_index]
                                            .data
                                            .get_or_insert_with(|| {
                                                Value::Object(serde_json::Map::new())
                                            });
                                        if let Some(data) = data.as_object_mut() {
                                            data.insert(
                                                "forkBoundary".to_string(),
                                                serde_json::json!({
                                                    "origin": "fork",
                                                    "parentSessionId": state.forked_from_session_id.as_deref(),
                                                    "excludedTurns": 0,
                                                    "firstBranchTurnId": candidate.turn_id,
                                                }),
                                            );
                                        }
                                    }
                                }
                                state.fork_transition_seen = true;
                            }
                            Some(id)
                                if !state.fork_replay_seen
                                    && state.forked_from_session_id.as_deref() == Some(id) =>
                            {
                                state.fork_replay_seen = true;
                                pending_fork_rollback = None;
                                pending_fork_branch = None;
                            }
                            Some(id) if state.fork_replay_seen && id != state.session_id => {
                                pending_fork_rollback = None;
                                pending_fork_branch = None;
                            }
                            _ => {}
                        }
                    }
                }
            }
            "turn_context" => {
                if let Some(payload) = val.get("payload") {
                    if let Some(m) = payload.get("model").and_then(|v| v.as_str()) {
                        state.current_inference.model = Some(m.to_string());
                    }
                    if let Some(effort) = payload.get("effort").and_then(Value::as_str) {
                        state.current_inference.reasoning_effort = Some(effort.to_string());
                    }
                    // `thread_settings_applied.reasoning_summary` is the applied
                    // setting. Older rollouts may expose only this fallback.
                    if state.current_inference.reasoning_summary.is_none() {
                        if let Some(summary) = payload.get("summary").and_then(Value::as_str) {
                            state.current_inference.reasoning_summary = Some(summary.to_string());
                        }
                    }
                }
            }
            "response_item" => {
                if let Some(payload) = val.get("payload") {
                    record_codex_question_call(&mut question_calls, payload, source_line);
                    let is_user_message = payload.get("type").and_then(Value::as_str)
                        == Some("message")
                        && payload.get("role").and_then(Value::as_str) == Some("user");
                    let hook_prompt_fragments = is_user_message
                        .then(|| codex_hook_prompt_fragments(payload))
                        .flatten();
                    if let Some(msg) = convert_codex_item(
                        payload,
                        &state.session_id,
                        state.current_inference.model.as_ref(),
                        &line_timestamp,
                        &mut state.msg_counter,
                    ) {
                        let mut msg = msg;
                        let explicit_provider_turn_id = codex_authored_turn_id(payload);
                        let exact_provider_turn_id =
                            explicit_provider_turn_id.as_deref().or_else(|| {
                                sole_unambiguous_turn(&active_turn_order, &overlap_ambiguous_turns)
                            });
                        let provider_turn_id_was_inferred =
                            explicit_provider_turn_id.is_none() && exact_provider_turn_id.is_some();
                        if let Some(provider_turn_id) = exact_provider_turn_id {
                            tool_image_producers.record_function_call(payload, provider_turn_id);
                        }
                        merge_codex_message_provenance(&mut msg, exact_provider_turn_id, None);
                        if msg.message_type == "assistant" {
                            msg.inference = (!state.current_inference.is_empty())
                                .then(|| state.current_inference.clone());
                        }
                        if try_merge_tool_result_into_previous_with_producers(
                            &mut messages,
                            &msg,
                            Some(&tool_image_producers),
                        ) {
                            if let Some((tool_use_id, _)) = capture_source_spans
                                .then(|| extract_tool_result_block(&msg))
                                .flatten()
                            {
                                if let Some(index) = messages.iter().rposition(|message| {
                                    matching_tool_use(message, &tool_use_id).is_some()
                                }) {
                                    source_spans[index].1 = source_line;
                                }
                            }
                            continue;
                        }
                        if resumed && extract_tool_result_block(&msg).is_some() {
                            // A fresh complete parse may merge this result into a
                            // tool call before the retained prefix. Never guess.
                            return Err(());
                        }
                        messages.push(msg);
                        if provider_turn_id_was_inferred {
                            inferred_provider_turn_messages.insert(messages.len() - 1);
                        }
                        if is_user_message {
                            let message_index = messages.len() - 1;
                            if let Some(fragments) = hook_prompt_fragments {
                                messages[message_index].subtype =
                                    Some(HOOK_PROMPT_SUBTYPE.to_string());
                                messages[message_index].content = Some(Value::Array(
                                    fragments
                                        .iter()
                                        .map(|fragment| {
                                            serde_json::json!({
                                                "type": "text",
                                                "text": fragment.text
                                            })
                                        })
                                        .collect(),
                                ));
                                let data = messages[message_index]
                                    .data
                                    .get_or_insert_with(|| Value::Object(serde_json::Map::new()));
                                if let Some(data) = data.as_object_mut() {
                                    data.insert(
                                        "hookPromptFragments".to_string(),
                                        Value::Array(
                                            fragments
                                                .into_iter()
                                                .map(|fragment| {
                                                    serde_json::json!({
                                                        "text": fragment.text,
                                                        "hookRunId": fragment.hook_run_id
                                                    })
                                                })
                                                .collect(),
                                        ),
                                    );
                                }
                            } else {
                                // Ordinary user-role response items are model-input records,
                                // not canonical visible history. A matching canonical user
                                // event may reuse the row to preserve richer content and
                                // artifacts.
                                messages[message_index].subtype =
                                    Some(INJECTED_CONTEXT_SUBTYPE.to_string());
                                authorship_tracker.push_candidate(PendingCodexUserMessage {
                                    message_index,
                                    message_id: messages[message_index].uuid.clone(),
                                    native_record_id: non_empty_string(payload.get("id"))
                                        .map(str::to_string),
                                    source_line,
                                    response_text: codex_user_response_text(payload),
                                    single_text_carrier: codex_single_text_carrier(
                                        payload.get("content"),
                                    ),
                                    authored_turn_id: explicit_provider_turn_id,
                                    precedes_input_boundary: false,
                                    terminal_evidence: TerminalContextEvidence::AwaitingBoundary,
                                });
                            }
                        }
                    }
                }
            }
            "event_msg" => {
                if let Some(payload) = val.get("payload") {
                    tool_image_producers.record_completed_mcp_item(payload);
                    if event_type == "context_compacted" && pending_compacted_notification {
                        pending_compacted_notification = false;
                        continue;
                    }

                    // Canonical user events define visible history. Reuse an exact raw
                    // response-item match when available, otherwise synthesize the visible
                    // message directly from the canonical event.
                    let is_completed_user_item = event_type == "item_completed"
                        && payload
                            .get("item")
                            .and_then(|item| item.get("type"))
                            .and_then(Value::as_str)
                            == Some("UserMessage");
                    if event_type == "user_message" || is_completed_user_item {
                        let is_question_reply =
                            canonical_codex_user_message(payload).is_some_and(|canonical| {
                                codex_question_reply_body(canonical.content.as_ref()).is_some()
                            });
                        // A completed-task checkpoint can precede this reply for many refreshes.
                        // Only a verdict from the already verified prefix may bypass call history.
                        let certified_reply = if resumed && is_question_reply {
                            let replay = replay.as_ref().ok_or(())?;
                            if accepted_len > replay.accepted_len {
                                return Err(());
                            }
                            Some(
                                replay
                                    .question_reply_proofs
                                    .iter()
                                    .find(|proof| {
                                        proof.source_line == source_line
                                            && proof.record_digest == digest_bytes(line)
                                    })
                                    .ok_or(())?,
                            )
                        } else {
                            None
                        };
                        let pending_indices = if capture_source_spans {
                            authorship_tracker
                                .lanes
                                .values()
                                .flat_map(|lane| {
                                    lane.pending_user_messages
                                        .iter()
                                        .map(|candidate| candidate.message_index)
                                })
                                .collect::<Vec<_>>()
                        } else {
                            Vec::new()
                        };
                        let projected_index = project_canonical_user_event(
                            &mut messages,
                            &mut authorship_tracker,
                            payload,
                            &mut CanonicalCodexUserProjectionContext {
                                session_id: &state.session_id,
                                line_timestamp: &line_timestamp,
                                counter: &mut state.msg_counter,
                                fallback_turn_id: active_turn_id.as_deref(),
                                question_calls: &question_calls,
                                certified_reply,
                            },
                            &mut diagnostics,
                            source_line,
                        );
                        if is_question_reply {
                            let projection_digest = projected_index
                                .and_then(|index| {
                                    messages[index].data.as_ref()?.get("questionReply")
                                })
                                .map(question_reply_projection_digest);
                            if certified_reply
                                .is_some_and(|proof| proof.projection_digest != projection_digest)
                            {
                                return Err(());
                            }
                            question_reply_proofs.push(CodexQuestionReplyProof {
                                source_line,
                                record_digest: digest_bytes(line),
                                projection_digest,
                            });
                            if question_reply_proofs.len() > MAX_QUESTION_REPLY_PROOFS {
                                question_reply_proofs.remove(0);
                            }
                        }
                        for index in pending_indices {
                            if messages[index].subtype.as_deref().is_some_and(|subtype| {
                                matches!(subtype, AUTHORED_USER_SUBTYPE | STEER_SUBTYPE)
                            }) {
                                source_spans[index].1 = source_line;
                            }
                        }
                        continue;
                    }
                    let agent_message = match event_type {
                        "agent_message" => Some(payload),
                        "item_completed" => payload
                            .get("item")
                            .filter(|item| item["type"] == "AgentMessage"),
                        _ => None,
                    };
                    if let Some(delivery) = agent_message {
                        if let Some(mut message) = convert_codex_async_delivery(
                            delivery,
                            &state,
                            line_timestamp,
                            source_line,
                        ) {
                            let explicit = structural_provider_turn_id(&val);
                            let owner = explicit.or_else(|| {
                                sole_unambiguous_turn(&active_turn_order, &overlap_ambiguous_turns)
                            });
                            merge_codex_message_provenance(&mut message, owner, None);
                            if messages.last().is_some_and(|previous| {
                                previous.data == message.data
                                    && repeats_async_question(delivery, &message, previous)
                            }) {
                                continue;
                            }

                            let completed_item = event_type == "item_completed";
                            // The two native encodings of one delivery retain its timestamp. Pair
                            // only opposite encodings once, so repeated identical sends survive.
                            if let Some((index, _)) =
                                unpaired_async_delivery.take().filter(|&(index, was_item)| {
                                    let previous = &messages[index];
                                    index + 1 == messages.len()
                                        && completed_item != was_item
                                        && !message.timestamp.is_empty()
                                        && previous.timestamp == message.timestamp
                                        && previous.content == message.content
                                        && previous.data == message.data
                                        && (owner.is_some() || active_turn_order.is_empty())
                                })
                            {
                                if explicit.is_some() {
                                    inferred_provider_turn_messages.remove(&index);
                                }
                                if capture_source_spans {
                                    source_spans[index].1 = source_line;
                                }
                                continue;
                            }
                            unpaired_async_delivery = Some((messages.len(), completed_item));
                            if explicit.is_none() && owner.is_some() {
                                inferred_provider_turn_messages.insert(messages.len());
                            }
                            messages.push(message);
                        }
                        continue;
                    }

                    if event_type == "thread_settings_applied" {
                        if let Some(settings) = payload.get("thread_settings") {
                            state.current_inference = codex_inference_settings(settings);
                        }
                    }

                    if event_type == "task_started" {
                        active_turn_id = payload
                            .get("turn_id")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        active_turn_message_start = messages.len();
                        if let Some(turn_id) = active_turn_id.as_deref() {
                            let overlapping_turns = active_turn_order
                                .iter()
                                .filter(|active_turn_id| active_turn_id.as_str() != turn_id)
                                .cloned()
                                .collect::<Vec<_>>();
                            if !overlapping_turns.is_empty() {
                                for message_index in inferred_provider_turn_messages.iter().copied()
                                {
                                    let Some(message) = messages.get_mut(message_index) else {
                                        continue;
                                    };
                                    let belongs_to_overlapping_turn = message
                                        .data
                                        .as_ref()
                                        .and_then(|data| data.get("providerTurnId"))
                                        .and_then(Value::as_str)
                                        .is_some_and(|provider_turn_id| {
                                            overlapping_turns
                                                .iter()
                                                .any(|turn_id| turn_id == provider_turn_id)
                                        });
                                    if belongs_to_overlapping_turn {
                                        clear_inferred_codex_turn_provenance(message);
                                    }
                                }
                                overlap_ambiguous_turns.insert(turn_id.to_string());
                                overlap_ambiguous_turns.extend(overlapping_turns);
                            }
                            authorship_tracker.start_turn(turn_id, &mut diagnostics, source_line);
                            active_turn_message_starts
                                .insert(turn_id.to_string(), active_turn_message_start);
                            active_turn_order.retain(|active_turn_id| active_turn_id != turn_id);
                            active_turn_order.push(turn_id.to_string());
                        }
                        state.current_inference.context_window = payload
                            .get("model_context_window")
                            .and_then(Value::as_u64)
                            .and_then(|value| u32::try_from(value).ok());
                        if let Some(mode) = payload
                            .get("collaboration_mode_kind")
                            .and_then(Value::as_str)
                        {
                            state.current_inference.interaction_mode = Some(mode.to_string());
                        }
                    }

                    if matches!(event_type, "item_completed" | "patch_apply_end") {
                        if let Some(turn_id) = non_empty_string(payload.get("turn_id")) {
                            if active_turn_order.iter().any(|active| active == turn_id) {
                                if let Some(message) = convert_codex_file_change_event(
                                    payload,
                                    &state.session_id,
                                    &line_timestamp,
                                    turn_id,
                                ) {
                                    messages.push(message);
                                }
                            }
                        }
                    } else if event_type == "image_generation_end" {
                        let explicit_provider_turn_id = non_empty_string(payload.get("turn_id"));
                        let exact_provider_turn_id = explicit_provider_turn_id.or_else(|| {
                            sole_unambiguous_turn(&active_turn_order, &overlap_ambiguous_turns)
                        });
                        if let Some(provider_turn_id) = exact_provider_turn_id {
                            if let Some(msg) = convert_codex_image_generation_event(
                                payload,
                                &state.session_id,
                                &line_timestamp,
                                &mut state.msg_counter,
                                provider_turn_id,
                            ) {
                                messages.push(msg);
                                if explicit_provider_turn_id.is_none() {
                                    inferred_provider_turn_messages.insert(messages.len() - 1);
                                }
                            }
                        }
                    } else if event_type == "token_count" {
                        let usage_totals = extract_token_totals(payload);
                        let (usage, cumulative) = match usage_totals {
                            Some(usage) => (usage, true),
                            None => match extract_last_token_usage(payload) {
                                Some(usage) => (usage, false),
                                None => continue,
                            },
                        };

                        let delta = if cumulative {
                            let delta_optional = |current: Option<u32>, previous: &mut u32| {
                                current.map(|value| {
                                    let delta = value.saturating_sub(*previous);
                                    *previous = value;
                                    delta
                                })
                            };
                            let delta = CodexTokenUsage {
                                input: usage.input.saturating_sub(state.prev_input_tokens),
                                output: usage.output.saturating_sub(state.prev_output_tokens),
                                cached: delta_optional(usage.cached, &mut state.prev_cached_tokens),
                                cache_write: delta_optional(
                                    usage.cache_write,
                                    &mut state.prev_cache_write_tokens,
                                ),
                                reasoning: delta_optional(
                                    usage.reasoning,
                                    &mut state.prev_reasoning_tokens,
                                ),
                            };
                            state.prev_input_tokens = usage.input;
                            state.prev_output_tokens = usage.output;
                            delta
                        } else {
                            usage
                        };

                        // A cumulative snapshot can repeat without any new model output,
                        // especially in the bookkeeping sequence around compaction. It
                        // does not describe a zero-token visible assistant response. Keep
                        // any input/cache delta pending until output advances, then attach
                        // the combined invocation usage to the actual assistant record.
                        state.pending_usage.accumulate(delta);
                        if delta.output == 0 {
                            continue;
                        }

                        // Apply to the last assistant message without usage.
                        if resumed && active_turn_id.is_none() {
                            return Err(());
                        }
                        let Some((relative_index, last_msg)) = messages
                            [active_turn_message_start..]
                            .iter_mut()
                            .enumerate()
                            .rev()
                            .find(|(_, message)| {
                                message.message_type == "assistant"
                                    && message.usage.is_none()
                                    && message.subtype.as_deref() != Some(ASYNC_DELIVERY_SUBTYPE)
                            })
                        else {
                            state.pending_usage = CodexTokenUsage::default();
                            continue;
                        };
                        if capture_source_spans {
                            source_spans[active_turn_message_start + relative_index].1 =
                                source_line;
                        }
                        let delta = std::mem::take(&mut state.pending_usage);

                        // Separate non-cached input from cached input for correct billing.
                        // OpenAI's input_tokens includes cached_input_tokens as a subset,
                        // but they are billed at different rates (cached gets 90% discount).
                        let non_cached_input =
                            delta.input.saturating_sub(delta.cached.unwrap_or(0));
                        last_msg.usage = Some(TokenUsage {
                            input_tokens: Some(non_cached_input),
                            output_tokens: Some(delta.output),
                            cache_creation_input_tokens: delta.cache_write,
                            cache_read_input_tokens: delta.cached,
                            service_tier: state.current_inference.service_tier.clone(),
                        });
                        let inference = last_msg
                            .inference
                            .get_or_insert_with(|| state.current_inference.clone());
                        inference.usage = Some(InferenceUsage {
                            input_tokens: Some(delta.input),
                            output_tokens: Some(delta.output),
                            cached_input_tokens: delta.cached,
                            cache_write_input_tokens: delta.cache_write,
                            reasoning_output_tokens: delta.reasoning,
                        });
                        let plan_type = payload
                            .get("rate_limits")
                            .and_then(|limits| limits.get("plan_type"))
                            .and_then(Value::as_str);
                        let cost = codex_credit_estimate(inference, delta, plan_type);
                        inference.cost = cost;
                    } else if let Some(mut msg) = convert_codex_event(
                        payload,
                        &state.session_id,
                        &line_timestamp,
                        &mut state.msg_counter,
                        state.final_response.is_eligible(),
                    ) {
                        merge_codex_message_provenance(
                            &mut msg,
                            non_empty_string(payload.get("turn_id")),
                            None,
                        );
                        if msg.message_type == "assistant" {
                            if msg.model.is_none() {
                                msg.model.clone_from(&state.current_inference.model);
                            }
                            msg.inference = (!state.current_inference.is_empty())
                                .then(|| state.current_inference.clone());
                        }
                        messages.push(msg);
                        if event_type == "task_started"
                            && state.forked_from_session_id.is_some()
                            && state.fork_replay_seen
                            && !state.fork_transition_seen
                        {
                            if let Some(turn_id) = non_empty_string(payload.get("turn_id")) {
                                pending_fork_branch = Some(PendingForkBranch {
                                    message_index: messages.len() - 1,
                                    turn_id: turn_id.to_string(),
                                });
                            }
                        }
                        if event_type == "thread_rolled_back"
                            && state.forked_from_session_id.is_some()
                            && state.fork_replay_seen
                            && !state.fork_transition_seen
                        {
                            pending_fork_rollback = Some(PendingForkRollback {
                                message_index: messages.len() - 1,
                                replacement_task_started: false,
                            });
                        }
                    }

                    let is_terminal = event_type == "turn_aborted"
                        || (event_type == "task_complete" && !is_capacity_retry(payload));
                    if event_type == "task_started"
                        && non_empty_string(payload.get("turn_id")).is_some()
                    {
                        if let Some(candidate) = pending_fork_rollback.as_mut() {
                            candidate.replacement_task_started = true;
                        }
                    } else if is_terminal {
                        pending_fork_rollback = None;
                        pending_fork_branch = None;
                    }

                    if is_terminal {
                        let mut closed_active_lane = false;
                        if let Some(completed_turn_id) = payload
                            .get("turn_id")
                            .and_then(Value::as_str)
                            .filter(|turn_id| !turn_id.is_empty())
                        {
                            let completion_allows_turnless_fallback =
                                !overlap_ambiguous_turns.contains(completed_turn_id);
                            let key = CodexAuthorshipLaneKey::Turn(completed_turn_id.to_string());
                            if let Some(lane) = authorship_tracker.lanes.remove(&key) {
                                closed_active_lane = lane.active;
                                if lane.active {
                                    if capture_source_spans {
                                        for candidate in &lane.pending_user_messages {
                                            source_spans[candidate.message_index].1 = source_line;
                                        }
                                    }
                                    classify_pending_terminal_context(
                                        &mut messages,
                                        &lane.pending_user_messages,
                                        lane.authored_user_count,
                                        completed_turn_id,
                                        payload,
                                        &mut diagnostics,
                                        source_line,
                                    );
                                }
                            }
                            let completed_message_start =
                                active_turn_message_starts.remove(completed_turn_id);
                            active_turn_order.retain(|turn_id| turn_id != completed_turn_id);
                            if event_type == "task_complete" {
                                if let Some(completed_message_start) = completed_message_start {
                                    if let Some((relative_index, last_msg)) = messages
                                        [completed_message_start..]
                                        .iter_mut()
                                        .enumerate()
                                        .rev()
                                        .find(|(_, message)| {
                                            message.message_type == "assistant"
                                                && message.subtype.as_deref()
                                                    != Some(ASYNC_DELIVERY_SUBTYPE)
                                                && message
                                                    .data
                                                    .as_ref()
                                                    .and_then(|data| data.get("providerTurnId"))
                                                    .and_then(Value::as_str)
                                                    .map_or(
                                                        completion_allows_turnless_fallback,
                                                        |turn_id| turn_id == completed_turn_id,
                                                    )
                                        })
                                    {
                                        if capture_source_spans {
                                            source_spans
                                                [completed_message_start + relative_index]
                                                .1 = source_line;
                                        }
                                        let inference = last_msg
                                            .inference
                                            .get_or_insert_with(|| state.current_inference.clone());
                                        inference.duration_ms =
                                            payload.get("duration_ms").and_then(Value::as_u64);
                                        inference.time_to_first_token_ms = payload
                                            .get("time_to_first_token_ms")
                                            .and_then(Value::as_u64);
                                    }
                                }
                            }
                            if active_turn_id.as_deref() == Some(completed_turn_id) {
                                active_turn_id = active_turn_order.last().cloned();
                                active_turn_message_start = active_turn_id
                                    .as_deref()
                                    .and_then(|turn_id| active_turn_message_starts.get(turn_id))
                                    .copied()
                                    .unwrap_or(messages.len());
                            }
                        }
                        let detached_active_lanes = if authorship_tracker.is_quiescent() {
                            Some(Vec::new())
                        } else if closed_active_lane {
                            authorship_tracker
                                .detached_active_lanes(&active_turn_order, &overlap_ambiguous_turns)
                                .filter(|lanes| {
                                    detached_lane_prefix_is_stable(
                                        &messages,
                                        &inferred_provider_turn_messages,
                                        lanes,
                                    )
                                })
                        } else {
                            None
                        };
                        if pending_fork_rollback.is_none() && pending_fork_branch.is_none() {
                            let Some(detached_active_lanes) = detached_active_lanes else {
                                continue;
                            };
                            let next_offset = ranges
                                .get(range_index + 1)
                                .map_or(bytes.len(), |&(next_start, _)| next_start);
                            let next = CodexParserCheckpoint {
                                byte_offset: u64::try_from(next_offset).map_err(|_| ())?,
                                replace_from: slice_base_replace_from + messages.len(),
                                source_line,
                                state: state.clone(),
                                detached_active_lanes,
                            };
                            if next.replace_from > checkpoint.replace_from {
                                previous_checkpoint = Some(checkpoint);
                            }
                            checkpoint = next;
                        }
                    }
                }
            }
            "compacted" => {
                if let Some(payload) = val.get("payload") {
                    let msg = convert_codex_compacted(
                        payload,
                        &state.session_id,
                        &line_timestamp,
                        &mut state.msg_counter,
                    );
                    messages.push(msg);
                    pending_compacted_notification = true;
                }
            }
            _ => {}
        }
    }

    if capture_source_spans {
        source_spans.resize(messages.len(), (previous_source_line, previous_source_line));
    }

    for lane in authorship_tracker.lanes.values() {
        for candidate in &lane.pending_user_messages {
            diagnose_unresolved_candidate(
                candidate,
                &mut diagnostics,
                "unresolved-at-eof",
                candidate.source_line,
            );
        }
    }

    // Live keeps the last conversation turn after a reopen but discards its private raw
    // records. A cursor at EOF cannot supply that overlap when the next prompt arrives.
    let count = slice_base_replace_from + messages.len();
    let completed_task_replay = previous_checkpoint
        .filter(|previous| {
            let replay_count = count.saturating_sub(previous.replace_from);
            checkpoint.replace_from == count
                && replay_count <= (count / 16).min(512)
                && (accepted_len as u64).saturating_sub(previous.byte_offset) <= 16 * 1024 * 1024
                && previous.detached_active_lanes.is_empty()
                && checkpoint.detached_active_lanes.is_empty()
        })
        .map(|previous| {
            let first =
                question_reply_proofs.partition_point(|p| p.source_line <= previous.source_line);
            (previous, question_reply_proofs[first..].to_vec())
        });
    question_reply_proofs.retain(|proof| proof.source_line > checkpoint.source_line);
    Ok(CodexParseOutcome {
        messages,
        source_spans,
        diagnostics,
        checkpoint,
        completed_task_replay,
        accepted_len,
        accepted_source_line,
        question_reply_proofs,
    })
}

fn digest_bytes(bytes: &[u8]) -> String {
    BASE64_URL_SAFE_NO_PAD.encode(blake3::hash(bytes).as_bytes())
}

const MIN_PARALLEL_ROLLOUT_HASH_BYTES: usize = 8 * 1024 * 1024;
const ROLLOUT_HASH_WINDOW_BYTES: usize = 32 * 1024 * 1024;

fn hash_rollout_bytes(bytes: &[u8]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    update_rollout_hash(&mut hasher, bytes);
    hasher.finalize()
}

fn update_rollout_hash(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    if bytes.len() < MIN_PARALLEL_ROLLOUT_HASH_BYTES {
        hasher.update(bytes);
        return;
    }
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    let Some(pool) = POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .min(8);
        if threads <= 1 {
            return None;
        }
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .ok()
    }) else {
        hasher.update(bytes);
        return;
    };
    // Bound parallel page faults to one ordered window instead of scattering
    // reads across a gigabyte-scale mapping on cold Windows storage.
    pool.install(|| {
        for window in bytes.chunks(ROLLOUT_HASH_WINDOW_BYTES) {
            hasher.update_rayon(window);
        }
    });
}

fn encode_snapshot_cursor(cursor: &CodexSnapshotCursor) -> Result<String, String> {
    let bytes = serde_json::to_vec(cursor)
        .map_err(|error| format!("Failed to encode Codex snapshot cursor: {error}"))?;
    let encoded = BASE64_URL_SAFE_NO_PAD.encode(bytes);
    if encoded.len() <= MAX_SNAPSHOT_CURSOR_BYTES {
        return Ok(encoded);
    }
    let mut compact = serde_json::to_value(cursor)
        .map_err(|error| format!("Failed to encode Codex snapshot cursor: {error}"))?;
    if let Some(lineage) = compact.get_mut("lineage").and_then(Value::as_array_mut) {
        for segment in lineage {
            if let Some(segment) = segment.as_object_mut() {
                segment.remove("encoded_proof");
            }
        }
    }
    serde_json::to_vec(&compact)
        .map(|bytes| BASE64_URL_SAFE_NO_PAD.encode(bytes))
        .map_err(|error| format!("Failed to encode Codex snapshot cursor: {error}"))
}

fn decode_snapshot_cursor(encoded: &str) -> Result<CodexSnapshotCursor, String> {
    if encoded.len() > MAX_SNAPSHOT_CURSOR_BYTES {
        return Err("Codex snapshot cursor is too large".to_string());
    }
    let bytes = BASE64_URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|error| format!("Invalid Codex snapshot cursor encoding: {error}"))?;
    let cursor: CodexSnapshotCursor = serde_json::from_slice(&bytes)
        .map_err(|error| format!("Invalid Codex snapshot cursor payload: {error}"))?;
    let valid_digest = |digest: &str| {
        BASE64_URL_SAFE_NO_PAD
            .decode(digest)
            .is_ok_and(|bytes| bytes.len() == 32 && BASE64_URL_SAFE_NO_PAD.encode(bytes) == digest)
    };
    let mut previous_line = cursor.checkpoint.source_line;
    if cursor.accepted_source_line < previous_line
        || cursor.question_reply_proofs.len() > MAX_QUESTION_REPLY_PROOFS
        || cursor.question_reply_proofs.iter().any(|proof| {
            let invalid = proof.source_line <= previous_line
                || proof.source_line > cursor.accepted_source_line
                || !valid_digest(&proof.record_digest)
                || proof
                    .projection_digest
                    .as_ref()
                    .is_some_and(|digest| !valid_digest(digest));
            previous_line = proof.source_line;
            invalid
        })
    {
        return Err("Invalid Codex snapshot reply proofs".to_string());
    }
    Ok(cursor)
}

/** Authoritative normalized replacement boundary carried by a provider cursor. */
pub(crate) fn snapshot_cursor_replace_from(encoded: &str) -> Result<usize, String> {
    Ok(decode_snapshot_cursor(encoded)?.checkpoint.replace_from)
}

/** Canonical carriers whose bounded contents are covered by a Codex cursor. */
pub(crate) fn snapshot_cursor_source_dependencies(
    encoded: &str,
) -> Result<Option<Vec<String>>, String> {
    Ok(decode_snapshot_cursor(encoded)?
        .lineage
        .map(|segments| {
            segments
                .into_iter()
                .map(|segment| segment.canonical_path)
                .collect()
        })
        .filter(|paths: &Vec<String>| !paths.is_empty()))
}

fn encode_refresh_cursor(
    cursor: CodexSnapshotCursor,
    replay: Option<(CodexParserCheckpoint, Vec<CodexQuestionReplyProof>)>,
    window_offset: u64,
    carrier_start: u64,
) -> Result<(String, usize), String> {
    let earlier = replay.and_then(|(mut checkpoint, proofs)| {
        let offset = window_offset.checked_add(checkpoint.byte_offset)?;
        if offset < carrier_start {
            return None;
        }
        checkpoint.byte_offset = offset;
        let candidate = CodexSnapshotCursor {
            checkpoint,
            question_reply_proofs: proofs,
            ..cursor.clone()
        };
        let encoded = encode_snapshot_cursor(&candidate).ok()?;
        // Leave room for paths and flags within the Windows process command-line limit.
        (encoded.len() <= 16 * 1024).then_some((encoded, candidate.checkpoint.replace_from))
    });
    match earlier {
        Some(pair) => Ok(pair),
        None => Ok((
            encode_snapshot_cursor(&cursor)?,
            cursor.checkpoint.replace_from,
        )),
    }
}

fn parse_snapshot_slice(
    bytes: &[u8],
    ranges: &[(usize, usize)],
    checkpoint: CodexParserCheckpoint,
    replay: Option<CodexReplayContext<'_>>,
) -> Result<CodexParseOutcome, ()> {
    let source_line = checkpoint.source_line;
    let base = checkpoint.replace_from;
    let mut outcome = parse_rollout_slice(
        bytes,
        ranges,
        checkpoint.state.clone(),
        checkpoint,
        replay,
        source_line,
    )?;
    if let Some((previous, proofs)) = &outcome.completed_task_replay {
        let offset = usize::try_from(previous.byte_offset).map_err(|_| ())?;
        let tail = &bytes[offset..outcome.accepted_len];
        let mut local = previous.clone();
        local.byte_offset = 0;
        // A late result can amend a call before the proposed boundary. Prove the
        // bounded replay on the actual bytes before offering it on future reads.
        let verified = parse_rollout_slice(
            tail,
            &find_line_ranges(tail),
            local.state.clone(),
            local,
            Some(CodexReplayContext {
                question_reply_proofs: proofs,
                accepted_len: tail.len(),
            }),
            previous.source_line,
        )
        .is_ok_and(|replayed| {
            message_vectors_match(
                &outcome.messages[previous.replace_from - base..],
                &replayed.messages,
            )
            .unwrap_or(false)
        });
        if !verified {
            outcome.completed_task_replay = None;
        }
    }
    Ok(outcome)
}

fn cursor_for(
    canonical_path: &Path,
    bytes: &[u8],
    checkpoint: CodexParserCheckpoint,
    accepted_source_line: usize,
    question_reply_proofs: Vec<CodexQuestionReplyProof>,
    replay: Option<(CodexParserCheckpoint, Vec<CodexQuestionReplyProof>)>,
) -> Result<String, String> {
    encode_refresh_cursor(
        CodexSnapshotCursor {
            version: SNAPSHOT_CURSOR_VERSION,
            provider: "codex".to_string(),
            canonical_path: canonical_path.to_string_lossy().into_owned(),
            accepted_len: u64::try_from(bytes.len())
                .map_err(|_| "Codex rollout is too large to cursor".to_string())?,
            accepted_digest: digest_bytes(bytes),
            accepted_source_line,
            question_reply_proofs,
            checkpoint,
            lineage: None,
        },
        replay,
        0,
        0,
    )
    .map(|(encoded, _)| encoded)
}

fn is_plain_rollout(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"))
}

#[allow(unsafe_code)] // Required for mmap performance optimization
fn map_rollout_bytes(path: &Path) -> Result<(Mmap, std::fs::Metadata), String> {
    let file = File::open(path).map_err(|error| error.to_string())?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    // SAFETY: The file is opened read-only and the mapping is only read.
    let mmap = unsafe { Mmap::map(&file) }.map_err(|error| error.to_string())?;
    Ok((mmap, metadata))
}

fn source_stayed_stable(
    before: &std::fs::Metadata,
    after: &std::fs::Metadata,
    mapped_len: usize,
) -> bool {
    before.len() == u64::try_from(mapped_len).unwrap_or(u64::MAX)
        && metadata_stayed_stable(before, after)
}

fn metadata_stayed_stable(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    let (Ok(before_modified), Ok(after_modified)) = (before.modified(), after.modified()) else {
        return false;
    };
    after.len() == before.len() && after_modified == before_modified
}

struct CodexReplayCapture {
    bytes: Vec<u8>,
    offset: usize,
    accepted_len: usize,
    mapped_len: usize,
    hasher: blake3::Hasher,
}

impl CodexReplayCapture {
    fn new(
        bytes: &[u8],
        offset: usize,
        accepted_len: usize,
        accepted_digest: &str,
    ) -> Result<Self, &'static str> {
        const MAX_REPLAY_WINDOW_BYTES: usize = 64 * 1024 * 1024;
        if accepted_len > bytes.len() {
            return Err("source-shrank");
        }
        if offset > accepted_len
            || (offset > 0 && offset < bytes.len() && bytes[offset - 1] != b'\n')
        {
            return Err("invalid-checkpoint");
        }
        let window_len = bytes.len() - offset;
        if window_len > MAX_REPLAY_WINDOW_BYTES {
            return Err("replay-window-too-large");
        }
        let mut window = Vec::new();
        window
            .try_reserve_exact(window_len)
            .map_err(|_| "replay-window-allocation-failed")?;
        window.extend_from_slice(&bytes[offset..]);
        // Hash the replayed old tail from the same owned bytes the parser sees;
        // a separate mmap hash could certify a different concurrent observation.
        let mut hasher = blake3::Hasher::new();
        update_rollout_hash(&mut hasher, &bytes[..offset]);
        update_rollout_hash(&mut hasher, &window[..accepted_len - offset]);
        if BASE64_URL_SAFE_NO_PAD.encode(hasher.clone().finalize().as_bytes()) != accepted_digest {
            return Err("prefix-mismatch");
        }
        Ok(Self {
            bytes: window,
            offset,
            accepted_len,
            mapped_len: bytes.len(),
            hasher,
        })
    }

    fn accepted_prefix(&self, relative_end: usize) -> Option<(usize, String)> {
        let end = self.offset.checked_add(relative_end)?;
        if end < self.accepted_len || relative_end > self.bytes.len() {
            return None;
        }
        let mut hasher = self.hasher.clone();
        update_rollout_hash(
            &mut hasher,
            &self.bytes[self.accepted_len - self.offset..relative_end],
        );
        Some((
            end,
            BASE64_URL_SAFE_NO_PAD.encode(hasher.finalize().as_bytes()),
        ))
    }

    fn parse(&self, cursor: &CodexSnapshotCursor) -> Result<CodexParseOutcome, ()> {
        let ranges = find_line_ranges(&self.bytes);
        let mut checkpoint = cursor.checkpoint.clone();
        checkpoint.byte_offset = 0;
        parse_snapshot_slice(
            &self.bytes,
            &ranges,
            checkpoint,
            Some(CodexReplayContext {
                question_reply_proofs: &cursor.question_reply_proofs,
                accepted_len: self.accepted_len - self.offset,
            }),
        )
    }

    fn confirm(
        &self,
        path: &Path,
        before: &std::fs::Metadata,
        relative_end: usize,
    ) -> Result<bool, String> {
        let Some((accepted_end, expected_digest)) = self.accepted_prefix(relative_end) else {
            return Ok(false);
        };
        let after = fs::metadata(path).map_err(|error| error.to_string())?;
        if source_stayed_stable(before, &after, self.mapped_len) {
            return Ok(true);
        }
        let mapped_len = u64::try_from(self.mapped_len).unwrap_or(u64::MAX);
        if before.len() > mapped_len || after.len() < mapped_len || after.len() <= before.len() {
            return Ok(false);
        }
        let (confirmed, confirmation_before) = map_rollout_bytes(path)?;
        if confirmation_before.len() < after.len()
            || accepted_end > confirmed.len()
            || BASE64_URL_SAFE_NO_PAD
                .encode(hash_rollout_bytes(&confirmed[..accepted_end]).as_bytes())
                != expected_digest
        {
            return Ok(false);
        }
        // EOF may keep advancing. Only the captured, fully hashed accepted
        // prefix is published; later bytes belong to the next refresh.
        let confirmation_after = fs::metadata(path).map_err(|error| error.to_string())?;
        Ok(confirmation_after.len() >= confirmation_before.len()
            && confirmation_after.len() >= u64::try_from(confirmed.len()).unwrap_or(u64::MAX)
            && (confirmation_after.len() > confirmation_before.len()
                || metadata_stayed_stable(&confirmation_before, &confirmation_after)))
    }
}

fn sources_stayed_stable(sources: &[(PathBuf, std::fs::Metadata)]) -> Result<bool, String> {
    for (path, before) in sources {
        let after = fs::metadata(path).map_err(|error| error.to_string())?;
        if !metadata_stayed_stable(before, &after) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn complete_paginated_snapshot(
    canonical_path: &Path,
    reason: String,
) -> Result<SessionSnapshotLoad, String> {
    let base_path = PathBuf::from(get_base_path().ok_or("Codex base path not found")?);
    let (bytes, header, mut lineage) = logical_rollout_bytes(&base_path, canonical_path)?;
    let current_prefix_len = lineage
        .iter()
        .take(lineage.len().saturating_sub(1))
        .try_fold(0usize, |total, segment| {
            usize::try_from(segment.accepted_len)
                .ok()
                .and_then(|length| total.checked_add(length))
        })
        .ok_or_else(|| "Codex paginated lineage is too large to cursor".to_string())?;
    let ranges = find_line_ranges(&bytes);
    let mut state = CodexParserState::initial(canonical_path);
    state.meta_seen = true;
    state.final_response.allow_final_response = header.allow_final_response;
    state.session_id = if header.session_id.is_empty() {
        session_id_from_rollout_filename(canonical_path).unwrap_or_default()
    } else {
        header.session_id
    };
    state.forked_from_session_id = header.forked_from_id;
    let checkpoint = CodexParserCheckpoint {
        byte_offset: 0,
        replace_from: 0,
        source_line: 0,
        state: state.clone(),
        detached_active_lanes: Vec::new(),
    };
    let outcome = parse_snapshot_slice(&bytes, &ranges, checkpoint, None).map_err(|()| {
        "Codex paginated rollout unexpectedly referenced an earlier prefix".to_string()
    })?;
    let original_len = outcome.messages.len();
    let messages = finalize_snapshot_messages(outcome.messages);
    let cursor = if messages.len() == original_len && is_plain_rollout(canonical_path) {
        let accepted_len = outcome
            .accepted_len
            .checked_sub(current_prefix_len)
            .ok_or_else(|| "Codex paginated checkpoint precedes its current carrier".to_string())?;
        let current_end = current_prefix_len
            .checked_add(accepted_len)
            .ok_or_else(|| "Codex paginated checkpoint exceeds its current carrier".to_string())?;
        let current_bytes = bytes
            .get(current_prefix_len..current_end)
            .ok_or_else(|| "Codex paginated checkpoint exceeds its current carrier".to_string())?;
        let current = lineage
            .last_mut()
            .ok_or_else(|| "Codex paginated lineage is empty".to_string())?;
        let accepted_digest =
            if current.accepted_len == u64::try_from(accepted_len).unwrap_or(u64::MAX) {
                current.accepted_digest.clone()
            } else {
                digest_bytes(current_bytes)
            };
        current.accepted_len = u64::try_from(accepted_len)
            .map_err(|_| "Codex rollout is too large to cursor".to_string())?;
        current.accepted_digest = accepted_digest;
        Some(
            encode_refresh_cursor(
                CodexSnapshotCursor {
                    version: SNAPSHOT_CURSOR_VERSION,
                    provider: "codex".to_string(),
                    canonical_path: canonical_path.to_string_lossy().into_owned(),
                    accepted_len: current.accepted_len,
                    accepted_digest: current.accepted_digest.clone(),
                    accepted_source_line: outcome.accepted_source_line,
                    question_reply_proofs: outcome.question_reply_proofs,
                    checkpoint: outcome.checkpoint,
                    lineage: Some(lineage),
                },
                outcome.completed_task_replay,
                0,
                current_prefix_len as u64,
            )?
            .0,
        )
    } else {
        None
    };

    Ok(SessionSnapshotLoad::Full {
        reason,
        messages,
        cursor_replace_from: cursor
            .as_deref()
            .map(snapshot_cursor_replace_from)
            .transpose()?,
        cursor,
    })
}

fn load_paginated_snapshot(
    canonical_path: &Path,
    encoded_cursor: Option<&str>,
) -> Result<SessionSnapshotLoad, String> {
    let Some(encoded_cursor) = encoded_cursor else {
        return complete_paginated_snapshot(canonical_path, "paginated-lineage".to_string());
    };
    let mut cursor = match decode_snapshot_cursor(encoded_cursor) {
        Ok(cursor) => cursor,
        Err(_) => {
            return complete_paginated_snapshot(canonical_path, "invalid-cursor".to_string());
        }
    };
    let Some(mut lineage) = cursor.lineage.take() else {
        return complete_paginated_snapshot(canonical_path, "incompatible-cursor".to_string());
    };
    if cursor.version != SNAPSHOT_CURSOR_VERSION
        || cursor.provider != "codex"
        || cursor.canonical_path != canonical_path.to_string_lossy()
        || !detached_active_lanes_are_valid(&cursor.checkpoint.detached_active_lanes)
        || lineage.len() < 2
        || lineage.last().map_or(true, |segment| {
            segment.canonical_path != canonical_path.to_string_lossy()
                || segment.accepted_len != cursor.accepted_len
                || segment.accepted_digest != cursor.accepted_digest
        })
    {
        return complete_paginated_snapshot(canonical_path, "incompatible-cursor".to_string());
    }

    let mut verified_ancestor_sources = Vec::with_capacity(lineage.len() - 1);
    let ancestor_count = lineage.len() - 1;
    for segment in lineage.iter_mut().take(ancestor_count) {
        let segment_path =
            validate_session_path(Path::new(&segment.canonical_path), &segment.canonical_path)?;
        let before = fs::metadata(&segment_path).map_err(|error| error.to_string())?;
        if !verify_lineage_prefix(&segment_path, segment)? {
            return complete_paginated_snapshot(
                canonical_path,
                "lineage-prefix-mismatch".to_string(),
            );
        }
        let after = fs::metadata(&segment_path).map_err(|error| error.to_string())?;
        if !metadata_stayed_stable(&before, &after) {
            return complete_paginated_snapshot(
                canonical_path,
                "source-changed-during-read".to_string(),
            );
        }
        verified_ancestor_sources.push((segment_path, after));
    }

    let (mmap, before) = map_rollout_bytes(canonical_path)?;
    let Ok(accepted_len) = usize::try_from(cursor.accepted_len) else {
        return complete_paginated_snapshot(canonical_path, "invalid-cursor".to_string());
    };
    if accepted_len > mmap.len() {
        return complete_paginated_snapshot(canonical_path, "source-shrank".to_string());
    }
    let accepted_total = lineage.iter().try_fold(0usize, |total, segment| {
        usize::try_from(segment.accepted_len)
            .ok()
            .and_then(|length| total.checked_add(length))
    });
    let Some(accepted_total) = accepted_total else {
        return complete_paginated_snapshot(canonical_path, "invalid-cursor".to_string());
    };
    let Ok(checkpoint_offset) = usize::try_from(cursor.checkpoint.byte_offset) else {
        return complete_paginated_snapshot(canonical_path, "invalid-checkpoint".to_string());
    };
    if checkpoint_offset > accepted_total {
        return complete_paginated_snapshot(canonical_path, "invalid-checkpoint".to_string());
    }
    if accepted_len == mmap.len() {
        let capture = match CodexReplayCapture::new(
            &mmap,
            accepted_len,
            accepted_len,
            &cursor.accepted_digest,
        ) {
            Ok(capture) => capture,
            Err(reason) => return complete_paginated_snapshot(canonical_path, reason.to_string()),
        };
        if !capture.confirm(canonical_path, &before, 0)?
            || !sources_stayed_stable(&verified_ancestor_sources)?
        {
            return complete_paginated_snapshot(
                canonical_path,
                "source-changed-during-read".to_string(),
            );
        }
        cursor.lineage = Some(lineage);
        return Ok(SessionSnapshotLoad::Unchanged {
            cursor: encode_snapshot_cursor(&cursor)?,
        });
    }

    let Some(current_prefix_len) = accepted_total.checked_sub(accepted_len) else {
        return complete_paginated_snapshot(canonical_path, "invalid-cursor".to_string());
    };
    let Some(checkpoint_current_offset) = checkpoint_offset.checked_sub(current_prefix_len) else {
        return complete_paginated_snapshot(
            canonical_path,
            "checkpoint-before-current-carrier".to_string(),
        );
    };
    if checkpoint_current_offset > accepted_len
        || (checkpoint_current_offset > 0
            && mmap
                .get(checkpoint_current_offset - 1)
                .is_some_and(|byte| *byte != b'\n'))
    {
        return complete_paginated_snapshot(canonical_path, "invalid-checkpoint".to_string());
    }

    let replace_from = cursor.checkpoint.replace_from;
    // Cursor offsets address the complete logical lineage. Rebase only while
    // parsing the current-carrier window, then restore the logical coordinate.
    let capture = match CodexReplayCapture::new(
        &mmap,
        checkpoint_current_offset,
        accepted_len,
        &cursor.accepted_digest,
    ) {
        Ok(capture) => capture,
        Err(reason) => return complete_paginated_snapshot(canonical_path, reason.to_string()),
    };
    let mut outcome = match capture.parse(&cursor) {
        Ok(outcome) => outcome,
        Err(()) => {
            return complete_paginated_snapshot(
                canonical_path,
                "unsafe-backward-reference".to_string(),
            );
        }
    };

    let Some((next_accepted_len, full_digest)) = capture.accepted_prefix(outcome.accepted_len)
    else {
        return complete_paginated_snapshot(canonical_path, "invalid-checkpoint".to_string());
    };
    if !capture.confirm(canonical_path, &before, outcome.accepted_len)?
        || !sources_stayed_stable(&verified_ancestor_sources)?
    {
        return complete_paginated_snapshot(
            canonical_path,
            "source-changed-during-read".to_string(),
        );
    }
    if next_accepted_len == accepted_len {
        cursor.lineage = Some(lineage);
        return Ok(SessionSnapshotLoad::Unchanged {
            cursor: encode_snapshot_cursor(&cursor)?,
        });
    }

    let checkpoint_window_base = current_prefix_len
        .checked_add(checkpoint_current_offset)
        .ok_or_else(|| "Codex paginated checkpoint exceeds its lineage".to_string())?;
    let relative_checkpoint = usize::try_from(outcome.checkpoint.byte_offset)
        .map_err(|_| "Codex paginated checkpoint does not fit this platform".to_string())?;
    let next_checkpoint_offset = checkpoint_window_base
        .checked_add(relative_checkpoint)
        .ok_or_else(|| "Codex paginated checkpoint exceeds its lineage".to_string())?;
    outcome.checkpoint.byte_offset = u64::try_from(next_checkpoint_offset)
        .map_err(|_| "Codex paginated checkpoint is too large to cursor".to_string())?;
    let original_len = outcome.messages.len();
    let messages = finalize_snapshot_messages(outcome.messages);
    if messages.len() != original_len {
        return complete_paginated_snapshot(
            canonical_path,
            "post-normalization-count-changed".to_string(),
        );
    }
    let mut next_lineage = lineage;
    let current = next_lineage
        .last_mut()
        .ok_or_else(|| "Codex paginated lineage is empty".to_string())?;
    current.accepted_len = u64::try_from(next_accepted_len)
        .map_err(|_| "Codex rollout is too large to cursor".to_string())?;
    current.accepted_digest.clone_from(&full_digest);
    let (next_cursor, cursor_replace_from) = encode_refresh_cursor(
        CodexSnapshotCursor {
            version: SNAPSHOT_CURSOR_VERSION,
            provider: "codex".to_string(),
            canonical_path: canonical_path.to_string_lossy().into_owned(),
            accepted_len: current.accepted_len,
            accepted_digest: full_digest,
            accepted_source_line: outcome.accepted_source_line,
            question_reply_proofs: outcome.question_reply_proofs,
            checkpoint: outcome.checkpoint,
            lineage: Some(next_lineage),
        },
        outcome.completed_task_replay,
        checkpoint_window_base as u64,
        current_prefix_len as u64,
    )?;

    Ok(SessionSnapshotLoad::Replace {
        replace_from,
        messages,
        cursor_replace_from,
        cursor: next_cursor,
    })
}

fn complete_snapshot_from_path(
    canonical_path: &Path,
    reason: impl Into<String>,
) -> Result<SessionSnapshotLoad, String> {
    let reason = reason.into();
    if read_rollout_header(canonical_path)?.is_some_and(|header| header.history_base.is_some()) {
        return complete_paginated_snapshot(canonical_path, reason);
    }
    if !is_plain_rollout(canonical_path) {
        return Ok(SessionSnapshotLoad::Full {
            reason,
            messages: finalize_snapshot_messages(parse_rollout_file(canonical_path)?),
            cursor: None,
            cursor_replace_from: None,
        });
    }

    let (mmap, before) = map_rollout_bytes(canonical_path)?;
    let ranges = find_line_ranges(&mmap);
    let state = CodexParserState::initial(canonical_path);
    let checkpoint = CodexParserCheckpoint {
        byte_offset: 0,
        replace_from: 0,
        source_line: 0,
        state: state.clone(),
        detached_active_lanes: Vec::new(),
    };
    let outcome = parse_snapshot_slice(&mmap, &ranges, checkpoint, None)
        .map_err(|()| "Codex complete parse unexpectedly crossed its prefix".to_string())?;
    let after = fs::metadata(canonical_path).map_err(|error| error.to_string())?;
    let original_len = outcome.messages.len();
    let messages = finalize_snapshot_messages(outcome.messages);
    let cursor =
        if messages.len() == original_len && source_stayed_stable(&before, &after, mmap.len()) {
            Some(cursor_for(
                canonical_path,
                &mmap[..outcome.accepted_len],
                outcome.checkpoint.clone(),
                outcome.accepted_source_line,
                outcome.question_reply_proofs,
                outcome.completed_task_replay,
            )?)
        } else {
            None
        };

    Ok(SessionSnapshotLoad::Full {
        reason,
        messages,
        cursor_replace_from: cursor
            .as_deref()
            .map(snapshot_cursor_replace_from)
            .transpose()?,
        cursor,
    })
}

fn cursor_checkpoint_is_valid(cursor: &CodexSnapshotCursor, bytes: &[u8]) -> bool {
    if !detached_active_lanes_are_valid(&cursor.checkpoint.detached_active_lanes) {
        return false;
    }
    let Ok(offset) = usize::try_from(cursor.checkpoint.byte_offset) else {
        return false;
    };
    let Ok(accepted_len) = usize::try_from(cursor.accepted_len) else {
        return false;
    };
    if offset > accepted_len || accepted_len > bytes.len() {
        return false;
    }
    offset == 0
        || offset == bytes.len()
        || bytes
            .get(offset.wrapping_sub(1))
            .is_some_and(|byte| *byte == b'\n')
}

/// Load a cursor-aware normalized Codex snapshot.
///
/// A valid cursor proves the complete previously accepted byte prefix before
/// the parser resumes from its provider-owned completed-turn checkpoint. Any
/// uncertainty returns the ordinary complete result instead.
pub(crate) fn load_session_snapshot(
    session_path: &str,
    encoded_cursor: Option<&str>,
) -> Result<SessionSnapshotLoad, String> {
    let path = Path::new(session_path);
    if !path.exists() {
        return Err(format!("Session file not found: {session_path}"));
    }
    let canonical_path = validate_session_path(path, session_path)?;
    if read_rollout_header(&canonical_path)?.is_some_and(|header| header.history_base.is_some()) {
        return load_paginated_snapshot(&canonical_path, encoded_cursor);
    }

    let Some(encoded_cursor) = encoded_cursor else {
        return complete_snapshot_from_path(&canonical_path, "initial");
    };
    if !is_plain_rollout(&canonical_path) {
        return complete_snapshot_from_path(&canonical_path, "unsupported-source");
    }

    let cursor = match decode_snapshot_cursor(encoded_cursor) {
        Ok(cursor) => cursor,
        Err(_) => return complete_snapshot_from_path(&canonical_path, "invalid-cursor"),
    };
    if cursor.version != SNAPSHOT_CURSOR_VERSION
        || cursor.provider != "codex"
        || cursor.canonical_path != canonical_path.to_string_lossy()
    {
        return complete_snapshot_from_path(&canonical_path, "incompatible-cursor");
    }

    let (mmap, before) = map_rollout_bytes(&canonical_path)?;
    let Ok(accepted_len) = usize::try_from(cursor.accepted_len) else {
        return complete_snapshot_from_path(&canonical_path, "invalid-cursor");
    };
    if accepted_len > mmap.len() {
        return complete_snapshot_from_path(&canonical_path, "source-shrank");
    }
    if !cursor_checkpoint_is_valid(&cursor, &mmap) {
        return complete_snapshot_from_path(&canonical_path, "invalid-checkpoint");
    }

    let checkpoint_offset = usize::try_from(cursor.checkpoint.byte_offset)
        .map_err(|_| "Codex checkpoint does not fit this platform".to_string())?;
    let capture_offset = if accepted_len == mmap.len() {
        accepted_len
    } else {
        checkpoint_offset
    };
    let capture =
        match CodexReplayCapture::new(&mmap, capture_offset, accepted_len, &cursor.accepted_digest)
        {
            Ok(capture) => capture,
            Err(reason) => return complete_snapshot_from_path(&canonical_path, reason),
        };

    if accepted_len == mmap.len() {
        if capture.confirm(&canonical_path, &before, 0)? {
            return Ok(SessionSnapshotLoad::Unchanged {
                cursor: encoded_cursor.to_string(),
            });
        }
        return complete_snapshot_from_path(&canonical_path, "source-changed-during-read");
    }

    let replace_from = cursor.checkpoint.replace_from;
    let mut outcome = match capture.parse(&cursor) {
        Ok(outcome) => outcome,
        Err(()) => {
            return complete_snapshot_from_path(&canonical_path, "unsafe-backward-reference");
        }
    };
    let Some((next_accepted_len, full_digest)) = capture.accepted_prefix(outcome.accepted_len)
    else {
        return complete_snapshot_from_path(&canonical_path, "invalid-checkpoint");
    };
    if !capture.confirm(&canonical_path, &before, outcome.accepted_len)? {
        return complete_snapshot_from_path(&canonical_path, "source-changed-during-read");
    }

    if next_accepted_len == accepted_len {
        return Ok(SessionSnapshotLoad::Unchanged {
            cursor: encoded_cursor.to_string(),
        });
    }

    outcome.checkpoint.byte_offset = cursor
        .checkpoint
        .byte_offset
        .checked_add(outcome.checkpoint.byte_offset)
        .ok_or_else(|| "Codex checkpoint exceeds its carrier".to_string())?;
    let original_len = outcome.messages.len();
    let messages = finalize_snapshot_messages(outcome.messages);
    if messages.len() != original_len {
        return complete_snapshot_from_path(&canonical_path, "post-normalization-count-changed");
    }
    let (next_cursor, cursor_replace_from) = encode_refresh_cursor(
        CodexSnapshotCursor {
            version: SNAPSHOT_CURSOR_VERSION,
            provider: "codex".to_string(),
            canonical_path: canonical_path.to_string_lossy().into_owned(),
            accepted_len: u64::try_from(next_accepted_len)
                .map_err(|_| "Codex rollout is too large to cursor".to_string())?,
            accepted_digest: full_digest,
            accepted_source_line: outcome.accepted_source_line,
            question_reply_proofs: outcome.question_reply_proofs,
            checkpoint: outcome.checkpoint,
            lineage: None,
        },
        outcome.completed_task_replay,
        cursor.checkpoint.byte_offset,
        0,
    )?;

    Ok(SessionSnapshotLoad::Replace {
        replace_from,
        messages,
        cursor_replace_from,
        cursor: next_cursor,
    })
}

/// Search Codex sessions for a query string
pub fn search(query: &str, limit: usize) -> Result<Vec<ClaudeMessage>, String> {
    let query_lower = query.to_lowercase();
    let mut results = Vec::new();
    for listing in load_all_sessions()? {
        if let Ok(messages) = load_messages(&listing.session.file_path) {
            for msg in messages {
                if results.len() >= limit {
                    return Ok(results);
                }
                if let Some(content) = &msg.content {
                    if search_json_value_case_insensitive(content, &query_lower) {
                        results.push(msg);
                    }
                }
            }
        }
    }

    Ok(results)
}

/// Rename a Codex CLI session by updating its native thread title in
/// `state_5.sqlite`. Codex stores the authoritative, resume-picker-visible
/// name in `threads.title`; the rollout JSONL remains the immutable transcript.
pub fn rename_session_title(
    session_path: &str,
    new_title: &str,
) -> Result<NativeRenameResult, String> {
    let base_path = get_base_path().ok_or_else(|| "Codex not found".to_string())?;
    rename_session_title_from_path(&base_path, session_path, new_title)
}

fn rename_session_title_from_path(
    base_path: &str,
    session_path: &str,
    new_title: &str,
) -> Result<NativeRenameResult, String> {
    let canonical_path = validate_session_path(Path::new(session_path), session_path)?;
    if !is_rollout_jsonl(&canonical_path) {
        return Err(format!("Invalid Codex rollout path: {session_path}"));
    }

    let info = extract_session_info(&canonical_path)?;
    if info.session_id.is_empty() {
        return Err("Codex rollout is missing session metadata id".to_string());
    }

    let conn = open_state_db_read_write(base_path)?;
    let (previous_title, first_user_message): (String, String) = conn
        .query_row(
            "SELECT title, first_user_message FROM threads WHERE id = ?1",
            rusqlite::params![&info.session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| {
            if matches!(e, rusqlite::Error::QueryReturnedNoRows) {
                format!(
                    "Codex thread not found in state database: {}",
                    info.session_id
                )
            } else {
                format!("Failed to read Codex thread metadata: {e}")
            }
        })?;

    let normalized_title = new_title.trim();
    if normalized_title.chars().any(|ch| ch == '\n' || ch == '\r') {
        return Err("Invalid title: Title cannot contain newline characters".to_string());
    }

    let reset_title = if first_user_message.trim().is_empty() {
        info.summary.clone().unwrap_or_default()
    } else {
        first_user_message
    };
    let next_title = if normalized_title.is_empty() {
        reset_title
    } else {
        normalized_title.to_string()
    };

    let affected_rows = conn
        .execute(
            "UPDATE threads SET title = ?1 WHERE id = ?2",
            rusqlite::params![&next_title, &info.session_id],
        )
        .map_err(|e| format!("Failed to rename Codex session: {e}"))?;

    if affected_rows == 0 {
        return Err(format!(
            "Codex thread not found in state database: {}",
            info.session_id
        ));
    }

    Ok(NativeRenameResult {
        success: true,
        previous_title,
        new_title: next_title,
        file_path: session_path.to_string(),
    })
}

/// Best-effort removal of a Codex session's `threads` row from `state_5.sqlite`
/// when the session is deleted, so a native-rename title (see
/// `rename_session_title`) does not linger as an orphaned row after the rollout
/// transcript is gone. Must be called BEFORE the rollout file is trashed — the
/// session id is read from the rollout itself.
///
/// Returns `Ok(())` when there is nothing to clean up (no state database, or no
/// matching row); only a genuine DB/IO failure is an `Err`.
pub fn delete_session_title(session_path: &str) -> Result<(), String> {
    let base_path = get_base_path().ok_or_else(|| "Codex not found".to_string())?;
    let canonical_path = validate_session_path(Path::new(session_path), session_path)?;
    if !is_rollout_jsonl(&canonical_path) {
        return Err(format!("Invalid Codex rollout path: {session_path}"));
    }

    // No state database means there is no native title to clean up.
    if !state_db_path(&base_path).is_file() {
        return Ok(());
    }

    let info = extract_session_info(&canonical_path)?;
    if info.session_id.is_empty() {
        return Ok(());
    }
    let conn = open_state_db_read_write(&base_path)?;
    conn.execute(
        "DELETE FROM threads WHERE id = ?1",
        rusqlite::params![&info.session_id],
    )
    .map_err(|e| format!("Failed to delete Codex thread row: {e}"))?;

    Ok(())
}

// ============================================================================
// Internal helpers
// ============================================================================

const JSON_TYPE_KEY: &[u8] = b"\"type\"";
fn skip_json_ws(bytes: &[u8], mut index: usize) -> usize {
    while bytes
        .get(index)
        .is_some_and(|b| matches!(b, b' ' | b'\n' | b'\r' | b'\t'))
    {
        index += 1;
    }
    index
}

fn has_json_string_field_value(line: &[u8], key: &[u8], value: &[u8]) -> bool {
    let mut search_offset = 0;
    while search_offset < line.len() {
        let Some(relative_pos) = memmem::find(&line[search_offset..], key) else {
            return false;
        };

        let mut index = search_offset + relative_pos + key.len();
        index = skip_json_ws(line, index);
        if line.get(index) != Some(&b':') {
            search_offset = index.min(line.len());
            continue;
        }

        index = skip_json_ws(line, index + 1);
        if line.get(index) != Some(&b'"') {
            search_offset = index.min(line.len());
            continue;
        }

        let value_start = index + 1;
        let value_end = value_start + value.len();
        if line.get(value_start..value_end) == Some(value) && line.get(value_end) == Some(&b'"') {
            return true;
        }

        search_offset = value_end.min(line.len());
    }

    false
}

fn for_each_jsonl_line(data: &[u8], mut visit: impl FnMut(&[u8]) -> bool) {
    let mut start = 0;
    for end in memchr_iter(b'\n', data) {
        let line_end = if end > start && data[end - 1] == b'\r' {
            end - 1
        } else {
            end
        };
        if !visit(&data[start..line_end]) {
            return;
        }
        start = end + 1;
    }

    if start < data.len() {
        let line = &data[start..];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        visit(line);
    }
}

fn parse_session_meta_cwd(line: &[u8]) -> Option<String> {
    if !has_json_string_field_value(line, JSON_TYPE_KEY, b"session_meta") {
        return None;
    }

    let mut buf = line.to_vec();
    let val: Value = simd_json::from_slice(&mut buf).ok()?;
    if val.get("type").and_then(|t| t.as_str()) != Some("session_meta") {
        return None;
    }

    val.get("payload")?
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// cwd from a `turn_context` line, the fallback identity source for
/// rollouts that carry no `session_meta` at all (issue #451 follow-up).
fn parse_turn_context_cwd(line: &[u8]) -> Option<String> {
    if !has_json_string_field_value(line, JSON_TYPE_KEY, b"turn_context") {
        return None;
    }

    let mut buf = line.to_vec();
    let val: Value = simd_json::from_slice(&mut buf).ok()?;
    if val.get("type").and_then(|t| t.as_str()) != Some("turn_context") {
        return None;
    }

    val.get("payload")?
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(String::from)
}

fn is_uuid_text(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

pub(crate) fn is_canonical_session_id(value: &str) -> bool {
    is_uuid_text(value) && !value.bytes().any(|byte| byte.is_ascii_uppercase())
}

/// Stable logical-thread and immutable-rollout identities encoded by Codex.
///
/// Ordinary names end in `<thread-id>`. Paginated replacements keep that id
/// before an underscore and append a distinct `<rollout-id>`. The timestamped
/// filename remains the deterministic filesystem fallback when SQLite is absent.
fn rollout_file_identity(path: &Path) -> Option<RolloutFileIdentity> {
    let name = path.file_name()?.to_str()?;
    let stem = name
        .strip_suffix(".jsonl.zst")
        .or_else(|| name.strip_suffix(".jsonl"))?;
    let rollout_id = stem.get(stem.len().checked_sub(36)?..)?;
    if !is_uuid_text(rollout_id) {
        return None;
    }
    let thread_id = stem
        .get(..stem.len() - 36)
        .and_then(|prefix| prefix.strip_suffix('_'))
        .and_then(|prefix| prefix.get(prefix.len().checked_sub(36)?..))
        .filter(|candidate| is_uuid_text(candidate))
        .unwrap_or(rollout_id);
    Some(RolloutFileIdentity {
        thread_id: thread_id.to_string(),
        rollout_id: rollout_id.to_string(),
        ordering_key: stem.to_string(),
    })
}

/// Logical session id derived from an ordinary or compound rollout filename.
pub(crate) fn session_id_from_rollout_filename(path: &Path) -> Option<String> {
    rollout_file_identity(path).map(|identity| identity.thread_id)
}

fn file_modified_rfc3339(path: &Path) -> String {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .map(|t| {
            let dt: DateTime<Utc> = t.into();
            dt.to_rfc3339()
        })
        .unwrap_or_else(|| Utc::now().to_rfc3339())
}

fn estimate_rollout_message_count(path: &Path) -> usize {
    fs::metadata(path)
        .map(|metadata| estimate_message_count_from_size(metadata.len()))
        .unwrap_or(0)
}

#[allow(unsafe_code)] // Required for mmap performance optimization
pub(crate) fn extract_session_cwd(rollout_path: &Path) -> Result<Option<String>, String> {
    let mmap = read_rollout_bytes(rollout_path)?;

    let mut cwd = None;
    let mut turn_context_cwd = None;
    for_each_jsonl_line(&mmap, |line| {
        if let Some(found) = parse_session_meta_cwd(line) {
            cwd = Some(found);
            return false;
        }
        // Fallback for rollouts without any session_meta: the LAST
        // turn_context's cwd is where the session actually runs (a fork
        // replays the source's turn contexts first) — issue #451 follow-up.
        if let Some(found) = parse_turn_context_cwd(line) {
            turn_context_cwd = Some(found);
        }
        true
    });

    Ok(cwd.or(turn_context_cwd))
}

pub(crate) fn extract_project_scan_info(rollout_path: &Path) -> Result<ProjectScanInfo, String> {
    Ok(ProjectScanInfo {
        cwd: extract_session_cwd(rollout_path)?,
        // Project list scans stay lightweight; session-level message counts
        // are still computed exactly when the project is opened.
        message_count: estimate_rollout_message_count(rollout_path),
        last_modified: file_modified_rfc3339(rollout_path),
    })
}

fn state_db_path(base_path: &str) -> PathBuf {
    Path::new(base_path).join(STATE_DB_FILENAME)
}

fn open_state_db(base_path: &str) -> Option<Connection> {
    let db_path = state_db_path(base_path);
    if !db_path.is_file() {
        return None;
    }

    Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()
}

fn open_state_db_read_write(base_path: &str) -> Result<Connection, String> {
    let db_path = state_db_path(base_path);
    if !db_path.is_file() {
        return Err(format!(
            "Codex state database not found: {}",
            db_path.display()
        ));
    }

    Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Failed to open Codex state database: {e}"))
}

fn load_sqlite_rollout_selections(base_path: &Path) -> HashMap<String, SqliteRolloutSelection> {
    let Some(conn) = open_state_db(&base_path.to_string_lossy()) else {
        return HashMap::new();
    };
    let with_history_mode = conn
        .prepare("SELECT id, rollout_path, history_mode FROM threads")
        .and_then(|mut statement| {
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2).ok(),
                    ))
                })?
                .collect::<Result<Vec<_>, _>>();
            rows
        });
    let rows = with_history_mode.or_else(|_| {
        let mut statement = conn.prepare("SELECT id, rollout_path FROM threads")?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, None))
            })?
            .collect::<Result<Vec<_>, _>>();
        rows
    });
    rows.unwrap_or_default()
        .into_iter()
        .filter(|(id, path, _)| !id.trim().is_empty() && !path.trim().is_empty())
        .map(|(id, path, history_mode)| {
            (
                id,
                SqliteRolloutSelection {
                    rollout_path: PathBuf::from(path),
                    history_mode,
                },
            )
        })
        .collect()
}

fn normalize_sqlite_rollout_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        // Codex persists Windows paths with the verbatim prefix. The exact-path
        // loader intentionally performs lexical root confinement before its
        // canonical check, so convert only this provider-owned representation
        // back to the equivalent ordinary drive/UNC form first.
        if raw
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\\?\UNC\"))
        {
            return PathBuf::from(format!(r"\\{}", &raw[8..]));
        }
        if let Some(ordinary) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(ordinary);
        }
    }
    path.to_path_buf()
}

fn resolve_sqlite_rollout_path(path: &Path) -> PathBuf {
    let path = normalize_sqlite_rollout_path(path);
    if !is_plain_rollout(&path) && is_rollout_jsonl(&path) {
        let plain = path.with_extension("");
        if fs::symlink_metadata(&plain).is_ok() {
            return plain;
        }
    }
    // Cold compression retains SQLite's plain path. Resolve only that exact
    // carrier's twin; a missing selected page must never revive an older page.
    if is_plain_rollout(&path)
        && fs::symlink_metadata(&path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        let compressed = path.with_extension("jsonl.zst");
        if compressed.is_file() {
            return compressed;
        }
    }
    path
}

fn indexed_rollout_selection(
    base_path: &Path,
    session_id: &str,
) -> Option<(SqliteRolloutSelection, PathBuf)> {
    let selection = load_sqlite_rollout_selections(base_path).remove(session_id)?;
    let path = resolve_sqlite_rollout_path(&selection.rollout_path);
    Some((selection, path))
}

fn rollout_paths_match(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn rollout_ordering_key(info: &SessionInfo) -> (String, String) {
    let identity = rollout_file_identity(Path::new(&info.file_path));
    (
        identity
            .as_ref()
            .map(|identity| identity.ordering_key.clone())
            .unwrap_or_else(|| info.last_modified.clone()),
        identity
            .map(|identity| identity.rollout_id)
            .unwrap_or_default(),
    )
}

fn select_current_session_infos(
    base_path: &Path,
    candidates: Vec<(SessionInfo, bool)>,
) -> Vec<(SessionInfo, bool)> {
    let selections = load_sqlite_rollout_selections(base_path);
    let mut legacy = Vec::new();
    let mut paginated = HashMap::<String, Vec<(SessionInfo, bool)>>::new();
    for candidate in candidates {
        if candidate.0.history_mode.as_deref() == Some("paginated")
            && candidate.0.rollout_id.is_some()
            && !candidate.0.session_id.is_empty()
        {
            paginated
                .entry(candidate.0.session_id.clone())
                .or_default()
                .push(candidate);
        } else {
            legacy.push(candidate);
        }
    }

    for (thread_id, mut pages) in paginated {
        if let Some(selection) = selections.get(&thread_id) {
            let selected_path = resolve_sqlite_rollout_path(&selection.rollout_path);
            if let Some(index) = pages.iter().position(|(info, _)| {
                rollout_paths_match(Path::new(&info.file_path), &selected_path)
            }) {
                legacy.push(pages.swap_remove(index));
                continue;
            }
            if selection.history_mode.as_deref() == Some("paginated") {
                continue;
            }
        }
        if let Some(selected) = pages
            .into_iter()
            .max_by_key(|(info, _)| rollout_ordering_key(info))
        {
            legacy.push(selected);
        }
    }
    let mut cache = load_session_metadata_cache(base_path);
    legacy
        .into_iter()
        .filter_map(|(info, archived)| {
            logical_session_info(base_path, info, &mut cache, &mut HashSet::new())
                .ok()
                .map(|info| (info, archived))
        })
        .collect()
}

fn bounded_session_info(
    base_path: &Path,
    path: &Path,
    bound: &CodexHistoryBase,
    cache: &mut CodexSessionMetadataCache,
) -> Result<SessionInfo, String> {
    let relative = session_metadata_cache_key(base_path, path)
        .ok_or("Codex metadata ancestor is outside its storage root")?;
    let key = format!(
        "prefix:{}:{}:{relative}",
        bound.end_byte_offset, bound.end_ordinal_exclusive
    );
    let before = session_info_fingerprint(path);
    if let Some(hit) = cache.entries.get(&key) {
        if Some(hit.fingerprint) == before {
            let mut info = hit.info.clone();
            info.file_path = path.to_string_lossy().into_owned();
            return Ok(info);
        }
    }
    let bytes = read_rollout_bytes(path)?;
    let header =
        parse_rollout_header(&bytes)?.ok_or("Codex metadata ancestor has no session_meta")?;
    let identity =
        rollout_file_identity(path).ok_or("Codex metadata ancestor has no physical id")?;
    let cutoff = validate_history_cutoff(&identity.rollout_id, &bytes, bound)?;
    let mut info = extract_session_info_from_bytes(path, &bytes[..cutoff])?;
    info.session_id = header.session_id;
    info.history_mode = header.history_mode;
    info.history_base = header.history_base;
    info.first_ordinal = header.first_ordinal;
    let after = session_info_fingerprint(path);
    if before.is_none() || before != after {
        return Err("Codex metadata ancestor changed while reading".to_string());
    }
    let entry = CachedSessionInfo {
        fingerprint: after.ok_or("Codex metadata ancestor has no fingerprint")?,
        info: info.clone(),
        append: None,
    };
    merge_session_metadata_cache_entry(base_path, path, key.clone(), entry.clone());
    cache.entries.insert(key, entry);
    Ok(info)
}

fn logical_session_info(
    base_path: &Path,
    mut info: SessionInfo,
    cache: &mut CodexSessionMetadataCache,
    seen: &mut HashSet<String>,
) -> Result<SessionInfo, String> {
    if info.history_mode.as_deref() != Some("paginated") {
        return Ok(info);
    }
    let Some(ancestor) = logical_session_ancestor(
        base_path,
        Path::new(&info.file_path),
        &info.session_id,
        info.first_ordinal,
        info.history_base.as_ref(),
        cache,
        seen,
    )?
    else {
        return Ok(info);
    };
    info.message_count = info
        .message_count
        .checked_add(ancestor.message_count)
        .ok_or("Codex metadata message count overflow")?;
    if !ancestor.first_message_time.is_empty() {
        info.first_message_time = ancestor.first_message_time;
    }
    if info.last_message_time.is_empty() {
        info.last_message_time = ancestor.last_message_time;
    }
    info.has_tool_use |= ancestor.has_tool_use;
    Ok(info)
}

fn logical_session_ancestor(
    base_path: &Path,
    path: &Path,
    session_id: &str,
    first_ordinal: Option<u64>,
    history_base: Option<&CodexHistoryBase>,
    cache: &mut CodexSessionMetadataCache,
    seen: &mut HashSet<String>,
) -> Result<Option<SessionInfo>, String> {
    let identity =
        rollout_file_identity(path).ok_or("Codex metadata carrier has no physical id")?;
    if identity.thread_id != session_id {
        return Err("Codex metadata carrier disagrees with session_meta".to_string());
    }
    if seen.len() >= 128 || !seen.insert(identity.rollout_id) {
        return Err(
            "Codex metadata lineage contains a cycle or exceeds its depth limit".to_string(),
        );
    }
    let Some(bound) = history_base else {
        return Ok(None);
    };
    if first_ordinal != Some(bound.end_ordinal_exclusive) {
        return Err("Codex metadata continuation starts at an inconsistent ordinal".to_string());
    }
    let ancestor_path =
        normalize_sqlite_rollout_path(&find_rollout_path_by_id(base_path, &bound.thread_id)?);
    let ancestor = bounded_session_info(base_path, &ancestor_path, bound, cache)?;
    if ancestor.history_mode.as_deref() != Some("paginated") {
        return Err("Codex metadata lineage contains a non-paginated rollout".to_string());
    }
    logical_session_info(base_path, ancestor, cache, seen).map(Some)
}

fn is_current_paginated_rollout(base_path: &Path, info: &SessionInfo) -> bool {
    let candidate_path = Path::new(&info.file_path);
    let selections = load_sqlite_rollout_selections(base_path);
    if let Some(selection) = selections.get(&info.session_id) {
        let selected_path = resolve_sqlite_rollout_path(&selection.rollout_path);
        if selected_path.is_file()
            && read_rollout_header(&selected_path)
                .ok()
                .flatten()
                .is_some_and(|header| header.session_id == info.session_id)
        {
            return rollout_paths_match(candidate_path, &selected_path);
        }
        if selection.history_mode.as_deref() == Some("paginated") {
            return false;
        }
    }

    let mut newest = None::<(String, String, PathBuf)>;
    for root in [
        base_path.join("sessions"),
        base_path.join("archived_sessions"),
    ] {
        if !root.is_dir() {
            continue;
        }
        for entry in WalkDir::new(root)
            .min_depth(1)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
            .filter(|entry| is_discoverable_rollout(entry.path()))
        {
            let Some(identity) = rollout_file_identity(entry.path()) else {
                continue;
            };
            if identity.thread_id != info.session_id {
                continue;
            }
            let current = (
                identity.ordering_key,
                identity.rollout_id,
                entry.into_path(),
            );
            if newest.as_ref().map_or(true, |previous| {
                current.0 > previous.0 || (current.0 == previous.0 && current.1 > previous.1)
            }) {
                newest = Some(current);
            }
        }
    }
    newest.is_some_and(|(_, _, selected)| rollout_paths_match(candidate_path, &selected))
}

fn load_native_title_index(base_path: &str) -> HashMap<String, NativeTitle> {
    let mut sqlite_titles = open_state_db(base_path)
        .and_then(|conn| load_sqlite_titles(&conn))
        .unwrap_or_default();
    let mut indexed_names = load_session_index_names(base_path);
    let mut titles = HashMap::with_capacity(sqlite_titles.len() + indexed_names.len());

    for (id, sqlite) in sqlite_titles.drain() {
        let stored_title = sqlite.title.trim();
        let preview = sqlite.preview.trim();
        let stored_name = sqlite
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let is_paginated = sqlite.history_mode.as_deref() == Some("paginated");
        let paginated_name = if is_paginated { stored_name } else { None };
        let indexed_name = indexed_names.remove(&id);
        // The Codex extension sends both its initial generated title and manual
        // edits through `thread/name/set`. A single index name identical to the
        // SQLite title is therefore generated-title metadata, not rename
        // provenance. A non-reset name is explicit only when it differs from the
        // SQLite baseline or the append-only name history has changed.
        let is_renamed = if let Some(name) = paginated_name {
            name != preview
                && (name != stored_title
                    || indexed_name.as_ref().is_some_and(|indexed| indexed.changed))
        } else {
            indexed_name.as_ref().is_some_and(|indexed| {
                let name = indexed.latest.trim();
                name != preview && (name != stored_title || indexed.changed)
            })
        };
        // Match Codex's LocalThreadStore precedence. Paginated threads display
        // their explicit SQLite `name`; `title` remains derived search metadata.
        // Legacy threads display a distinct SQLite title, then fall back to the
        // append-only compatibility index (latest entry wins).
        let resolved = if let Some(name) = paginated_name {
            name.to_string()
        } else if !stored_title.is_empty() && stored_title != preview {
            stored_title.to_string()
        } else if let Some(indexed) = indexed_name.as_ref() {
            indexed.latest.clone()
        } else if !preview.is_empty() {
            preview.to_string()
        } else if !stored_title.is_empty() {
            stored_title.to_string()
        } else {
            continue;
        };
        let mut transitions = Vec::new();
        push_title_transition(&mut transitions, Some(preview));
        if is_paginated {
            push_title_transition(&mut transitions, Some(stored_title));
            if let Some(indexed) = indexed_name.as_ref() {
                for title in &indexed.transitions {
                    push_title_transition(&mut transitions, Some(title));
                }
            }
        } else if !stored_title.is_empty() && stored_title != preview {
            if let Some(indexed) = indexed_name.as_ref() {
                for title in &indexed.transitions {
                    push_title_transition(&mut transitions, Some(title));
                }
            }
            push_title_transition(&mut transitions, Some(stored_title));
        } else {
            push_title_transition(&mut transitions, Some(stored_title));
            if let Some(indexed) = indexed_name.as_ref() {
                for title in &indexed.transitions {
                    push_title_transition(&mut transitions, Some(title));
                }
            }
        }
        let title_history = previous_titles_from_transitions(transitions, Some(&resolved));
        titles.insert(
            id,
            NativeTitle {
                title: resolved,
                is_renamed,
                title_history,
            },
        );
    }

    // A missing/unreadable SQLite row must not hide an explicitly indexed name.
    // Without a preview there is no reliable reset comparison, so a non-empty
    // index-only name is conservatively marked as renamed.
    for (id, indexed) in indexed_names {
        let title_history =
            previous_titles_from_transitions(indexed.transitions, Some(&indexed.latest));
        titles.insert(
            id,
            NativeTitle {
                title: indexed.latest,
                is_renamed: true,
                title_history,
            },
        );
    }

    titles
}

fn load_sqlite_titles(conn: &Connection) -> Option<HashMap<String, SqliteTitle>> {
    // `preview` is Codex's current user-facing original title. Fall back to the
    // older `first_user_message` column so pre-preview databases remain readable.
    query_sqlite_titles(conn, "preview").or_else(|| query_sqlite_titles(conn, "first_user_message"))
}

fn query_sqlite_titles(
    conn: &Connection,
    preview_column: &str,
) -> Option<HashMap<String, SqliteTitle>> {
    let mut columns = HashSet::new();
    let mut table_info = conn.prepare("PRAGMA table_info(threads)").ok()?;
    let rows = table_info
        .query_map([], |row| row.get::<_, String>(1))
        .ok()?;
    columns.extend(rows.filter_map(std::result::Result::ok));
    let name_column = if columns.contains("name") {
        "name"
    } else {
        "NULL"
    };
    let history_mode_column = if columns.contains("history_mode") {
        "history_mode"
    } else {
        "NULL"
    };
    let sql = format!(
        "SELECT id, title, {preview_column}, {name_column}, {history_mode_column} FROM threads"
    );
    let mut stmt = conn.prepare(&sql).ok()?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .ok()?;
    Some(
        rows.filter_map(std::result::Result::ok)
            .map(|(id, title, preview, name, history_mode)| {
                (
                    id,
                    SqliteTitle {
                        title,
                        preview,
                        name,
                        history_mode,
                    },
                )
            })
            .collect(),
    )
}

fn load_session_index_names(base_path: &str) -> HashMap<String, IndexedName> {
    let path = Path::new(base_path).join(SESSION_INDEX_FILENAME);
    let Ok(body) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    let mut names = HashMap::<String, IndexedName>::new();
    for line in body.lines() {
        let Ok(entry) = serde_json::from_str::<SessionIndexEntry>(line.trim()) else {
            continue;
        };
        let name = entry.thread_name.trim();
        if entry.id.trim().is_empty() || name.is_empty() {
            continue;
        }
        match names.get_mut(&entry.id) {
            Some(indexed) => {
                indexed.changed |= indexed.latest != name;
                indexed.latest = name.to_string();
                push_title_transition(&mut indexed.transitions, Some(name));
            }
            None => {
                names.insert(
                    entry.id,
                    IndexedName {
                        latest: name.to_string(),
                        changed: false,
                        transitions: vec![name.to_string()],
                    },
                );
            }
        }
    }
    names
}

#[allow(unsafe_code)] // Required for mmap performance optimization
pub(crate) fn extract_session_info(rollout_path: &Path) -> Result<SessionInfo, String> {
    let mmap = read_rollout_bytes(rollout_path)?;
    extract_session_info_from_bytes(rollout_path, &mmap)
}

fn extract_session_info_from_bytes(
    rollout_path: &Path,
    bytes: &[u8],
) -> Result<SessionInfo, String> {
    scan_listing_records(rollout_path, bytes, None).map(|(info, _)| info)
}

fn scan_listing_records(
    rollout_path: &Path,
    bytes: &[u8],
    seed: Option<(SessionInfo, ListingOrigins)>,
) -> Result<(SessionInfo, ListingOrigins), String> {
    #[cfg(test)]
    if seed.is_none() {
        SESSION_INFO_PARSE_COUNT.fetch_add(1, Ordering::SeqCst);
    }
    let (mut info, mut origins) = seed.unwrap_or_default();
    let ranges = find_line_ranges(bytes);

    for &(start, end) in &ranges {
        let line = &bytes[start..end];
        let mut buf = line.to_vec();
        let val: Value = match simd_json::from_slice(&mut buf) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let line_type = val.get("type").and_then(|t| t.as_str()).unwrap_or("");

        match line_type {
            // Only the FIRST session_meta identifies the file. `codex fork`
            // replays the source rollout verbatim into the new file, so a
            // forked rollout contains the source's session_meta as history
            // after its own — taking the last one misfiles the session under
            // the source cwd (issue #451).
            "session_meta" if !origins.seen_meta => {
                origins.seen_meta = true;
                info.first_ordinal = val.get("ordinal").and_then(Value::as_u64);
                if let Some(payload) = val.get("payload") {
                    info.session_id = payload
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if let Some(cwd) = payload.get("cwd").and_then(Value::as_str) {
                        info.cwd = Some(cwd.to_owned());
                        origins.meta_has_cwd = true;
                    }
                    info.entrypoint = codex_entrypoint(payload.get("source"));
                    info.subagent_provenance =
                        codex_subagent_provenance(val.get("timestamp"), payload.get("source"));
                    info.forked_from_id = payload
                        .get("forked_from_id")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .map(String::from);
                    info.history_mode = payload
                        .get("history_mode")
                        .and_then(Value::as_str)
                        .map(String::from);
                    info.history_base = match payload.get("history_base") {
                        Some(Value::Null) | None => None,
                        Some(value) => Some(
                            serde_json::from_value(value.clone())
                                .map_err(|error| format!("Invalid Codex history_base: {error}"))?,
                        ),
                    };
                }
            }
            "turn_context" => {
                if let Some(payload) = val.get("payload") {
                    if info.model.is_none() {
                        info.model = payload
                            .get("model")
                            .and_then(|v| v.as_str())
                            .map(String::from);
                    }
                    // Last turn_context wins — the fallback cwd for
                    // rollouts without any session_meta (issue #451).
                    if !origins.meta_has_cwd {
                        if let Some(cwd) = payload.get("cwd").and_then(Value::as_str) {
                            info.cwd = Some(cwd.to_owned());
                        }
                    }
                }
            }
            "event_msg" => {
                if !origins.authored_summary {
                    let payload = val.get("payload");
                    if payload
                        .and_then(|item| item.get("type"))
                        .and_then(Value::as_str)
                        == Some("user_message")
                    {
                        if let Some(text) = payload
                            .and_then(|item| item.get("message"))
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                        {
                            info.summary = Some(truncate_preview_text(text));
                            origins.authored_summary = true;
                        }
                    }
                }
            }
            "response_item" => {
                if let Some(payload) = val.get("payload") {
                    let item_type = payload.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    if item_type == "message" {
                        info.message_count += 1;

                        let ts = payload
                            .get("created_at")
                            .or_else(|| val.get("timestamp"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();

                        if info.first_message_time.is_empty() && !ts.is_empty() {
                            info.first_message_time.clone_from(&ts);
                        }
                        if !ts.is_empty() {
                            info.last_message_time.clone_from(&ts);
                        }

                        // Event-less legacy or incomplete rollouts cannot prove
                        // authorship. Keep their first user-role item as a fail-open
                        // fallback; a structurally authored event wins when present.
                        if info.summary.is_none() {
                            if let Some(role) = payload.get("role").and_then(|r| r.as_str()) {
                                if role == "user" {
                                    if let Some(text) = extract_text_from_content(payload) {
                                        info.summary = Some(text);
                                    }
                                }
                            }
                        }
                    } else if item_type == "local_shell_call"
                        || item_type == "function_call"
                        || item_type == "custom_tool_call"
                        || item_type == "web_search_call"
                    {
                        info.has_tool_use = true;
                        info.message_count += 1;
                    } else if item_type == "function_call_output"
                        || item_type == "custom_tool_call_output"
                    {
                        info.message_count += 1;
                    }
                }
            }
            _ => {}
        }
    }

    if info.session_id.is_empty() {
        info.session_id = session_id_from_rollout_filename(rollout_path).unwrap_or_default();
    }
    info.rollout_id = rollout_file_identity(rollout_path).map(|identity| identity.rollout_id);
    info.last_modified = if info.last_message_time.is_empty() {
        file_modified_rfc3339(rollout_path)
    } else {
        info.last_message_time.clone()
    };
    info.file_path = rollout_path.to_string_lossy().into_owned();
    Ok((info, origins))
}

fn truncate_preview_text(text: &str) -> String {
    match text.char_indices().nth(200) {
        Some((idx, _)) => format!("{}...", &text[..idx]),
        None => text.to_string(),
    }
}

fn extract_text_from_content(item: &Value) -> Option<String> {
    let content = item.get("content")?.as_array()?;
    for c in content {
        let ctype = c.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if ctype == "input_text" || ctype == "output_text" || ctype == "text" {
            if let Some(text) = c.get("text").and_then(|t| t.as_str()) {
                return Some(truncate_preview_text(text));
            }
        }
    }
    None
}

fn absolute_prompt_path_basename(raw_path: &str) -> Option<String> {
    let normalized = raw_path.replace('\\', "/");
    let absolute = normalized.starts_with('/')
        || normalized
            .as_bytes()
            .get(1)
            .is_some_and(|separator| *separator == b':')
            && normalized
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
            && normalized
                .as_bytes()
                .get(2)
                .is_some_and(|slash| *slash == b'/');
    if !absolute {
        return None;
    }
    normalized
        .rsplit('/')
        .find(|part| !part.is_empty())
        .map(str::to_string)
}

/// One entry from a Codex prompt-file wrapper.
/// Requiring an absolute path keeps ordinary user-authored Markdown from
/// becoming attachment metadata; ordinary files add a basename/heading check
/// after pasted-note entries have been classified.
fn prompt_wrapper_entry(line: &str) -> Option<(&str, &str)> {
    let (label, raw_path) = line.strip_prefix("## ")?.rsplit_once(": ")?;
    let label = label.trim();
    let raw_path = raw_path.trim();
    if label.is_empty() || absolute_prompt_path_basename(raw_path).is_none() {
        return None;
    }
    Some((label, raw_path))
}

/// Whether a Codex wrapper entry is the provider's externalized pasted-text
/// carrier. This classification remains intentionally narrower than an
/// ordinary attached file: both the owned attachment directory and generated
/// filename must be present.
fn pasted_prompt_note(label: &str, raw_path: &str, quoted_preview: bool) -> Option<Value> {
    let normalized = raw_path.replace('\\', "/");
    let mut parts = normalized.rsplit('/');
    let name = parts.next()?;
    if !is_uuid_text(parts.next()?) || !parts.next()?.eq_ignore_ascii_case("attachments") {
        return None;
    }
    let mut note = serde_json::json!({
        "kind": "note",
        "name": name,
        "sourcePathSha256": format!("{:x}", Sha256::digest(normalized.as_bytes()))
    });
    if quoted_preview {
        // The quoted heading contains the beginning of the pasted bytes, not a safe label.
        let preview = label.strip_prefix('"')?.strip_suffix('"')?;
        if preview.trim().is_empty() || name != "Pasted text.txt" {
            return None;
        }
    } else {
        let (stem, extension) = name.rsplit_once('.')?;
        if !stem.to_ascii_lowercase().starts_with("pasted-text")
            || !extension.eq_ignore_ascii_case("txt")
        {
            return None;
        }
        note["label"] = Value::String(label.to_string());
    }
    Some(note)
}

/// Provider-neutral metadata for Codex's generated prompt-file carrier. Codex
/// persists both ordinary attached files and externalized pasted text inside an
/// exact Markdown wrapper rather than structured attachment blocks. Once the
/// complete wrapper is verified, retain only the authored request body and
/// surface safe structural artifacts.
struct CodexPromptArtifactCarrier {
    data: Value,
    input_text_index: usize,
    request_body: String,
}

fn codex_prompt_artifact_carrier(content: Option<&Value>) -> Option<CodexPromptArtifactCarrier> {
    let content = content?.as_array()?;
    let (input_text_index, text) = content.iter().enumerate().find_map(|(index, item)| {
        matches!(
            item.get("type").and_then(Value::as_str),
            Some("input_text" | "text")
        )
        .then(|| item.get("text")?.as_str().map(|text| (index, text)))
        .flatten()
    })?;

    let trimmed = text.trim_start();
    let leading_bytes = text.len() - trimmed.len();
    let mut lines = trimmed.split_inclusive('\n');
    let first = lines.next()?;
    let (quoted_preview, request_heading) = match first.trim_end() {
        "# Files mentioned by the user:" => (false, "## My request for Codex:"),
        "# Files pasted by the user:" => (true, "## My request:"),
        _ => return None,
    };

    let mut entries = Vec::new();
    let mut saw_instruction = false;
    let mut request_body = None;
    let mut cursor = leading_bytes + first.len();
    for raw_line in lines {
        let next_cursor = cursor + raw_line.len();
        let line = raw_line.trim_end();
        if line.is_empty() {
            cursor = next_cursor;
            continue;
        }
        if line == "The attached pasted text file(s) contain the user's request. Read and act on that content." {
            if quoted_preview || saw_instruction || entries.is_empty() {
                return None;
            }
            saw_instruction = true;
            cursor = next_cursor;
            continue;
        }
        if line == request_heading {
            let body = &text[next_cursor..];
            request_body = Some(
                if quoted_preview {
                    body
                } else {
                    body.trim_start_matches(['\r', '\n'])
                }
                .to_string(),
            );
            break;
        }
        if saw_instruction {
            return None;
        }
        entries.push(prompt_wrapper_entry(line)?);
        cursor = next_cursor;
    }
    if entries.is_empty() {
        return None;
    }
    let request_body = request_body?;

    let artifacts = if quoted_preview || saw_instruction {
        entries
            .into_iter()
            .map(|(label, raw_path)| pasted_prompt_note(label, raw_path, quoted_preview))
            .collect::<Option<Vec<_>>>()?
    } else {
        entries
            .into_iter()
            .map(|(label, raw_path)| {
                let name = absolute_prompt_path_basename(raw_path)?;
                (label == name).then(|| {
                    serde_json::json!({
                        "kind": "file",
                        "name": name
                    })
                })
            })
            .collect::<Option<Vec<_>>>()?
    };
    Some(CodexPromptArtifactCarrier {
        data: serde_json::json!({ "promptArtifacts": artifacts }),
        input_text_index,
        request_body,
    })
}

fn convert_codex_item(
    item: &Value,
    session_id: &str,
    model: Option<&String>,
    line_timestamp: &str,
    counter: &mut u64,
) -> Option<ClaudeMessage> {
    let item_type = item.get("type").and_then(|t| t.as_str())?;
    *counter += 1;

    let uuid = item
        .get("id")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| format!("codex-{counter}"));

    let timestamp = item
        .get("created_at")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(line_timestamp)
        .to_string();

    match item_type {
        "message" => {
            let role = item.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            let artifact_carrier = if role == "user" {
                codex_prompt_artifact_carrier(item.get("content"))
            } else {
                None
            };
            let content =
                convert_codex_content_array(item.get("content"), artifact_carrier.as_ref());

            let mut message = build_codex_message(
                uuid,
                session_id,
                timestamp,
                if role == "user" { "user" } else { "assistant" },
                Some(role),
                content,
                if role == "assistant" {
                    model.cloned()
                } else {
                    None
                },
            );
            if let Some(carrier) = artifact_carrier {
                message.data = Some(carrier.data);
            }
            Some(message)
        }
        "local_shell_call" => {
            let command = item
                .get("action")
                .and_then(|a| a.get("command"))
                .cloned()
                .unwrap_or(Value::Null);

            let command_str = if let Some(arr) = command.as_array() {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                command.as_str().unwrap_or("").to_string()
            };

            let call_id = item
                .get("call_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            let content = serde_json::json!([{
                "type": "tool_use",
                "id": call_id,
                "name": "Bash",
                "input": { "command": command_str }
            }]);

            Some(build_codex_message(
                uuid,
                session_id,
                timestamp,
                "assistant",
                Some("assistant"),
                Some(content),
                model.cloned(),
            ))
        }
        "function_call" => {
            let raw_name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let name = map_codex_tool_name(raw_name);
            let call_id = item
                .get("call_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let arguments = item.get("arguments");
            let mut input = parse_tool_arguments(arguments);
            normalize_tool_input(name, &mut input);

            let content = serde_json::json!([{
                "type": "tool_use",
                "id": call_id,
                "name": name,
                "input": input
            }]);

            Some(build_codex_message(
                uuid,
                session_id,
                timestamp,
                "assistant",
                Some("assistant"),
                Some(content),
                model.cloned(),
            ))
        }
        "function_call_output" => {
            let output = item.get("output").cloned().unwrap_or(Value::Null);
            let output = normalize_tool_output(output);
            let call_id = item
                .get("call_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            let content = serde_json::json!([{
                "type": "tool_result",
                "tool_use_id": call_id,
                "content": output
            }]);

            Some(build_codex_message(
                uuid,
                session_id,
                timestamp,
                "user",
                Some("user"),
                Some(content),
                None,
            ))
        }
        "custom_tool_call" => {
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("custom_tool");
            let call_id = item
                .get("call_id")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| uuid.clone());
            let mut input = item.get("input").cloned().unwrap_or(Value::Null);
            normalize_custom_tool_input(name, &mut input);

            let content = serde_json::json!([{
                "type": "tool_use",
                "id": call_id,
                "name": name,
                "input": input
            }]);

            Some(build_codex_message(
                uuid,
                session_id,
                timestamp,
                "assistant",
                Some("assistant"),
                Some(content),
                model.cloned(),
            ))
        }
        "custom_tool_call_output" => {
            let output = item.get("output").cloned().unwrap_or(Value::Null);
            let output = normalize_tool_output(output);
            let call_id = item
                .get("call_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            let content = serde_json::json!([{
                "type": "tool_result",
                "tool_use_id": call_id,
                "content": output
            }]);

            Some(build_codex_message(
                uuid,
                session_id,
                timestamp,
                "user",
                Some("user"),
                Some(content),
                None,
            ))
        }
        "web_search_call" => {
            let search_id = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| uuid.clone());
            let action = item
                .get("action")
                .cloned()
                .unwrap_or_else(|| Value::Object(serde_json::Map::default()));
            let input = normalize_web_search_input(action);

            let content = serde_json::json!([{
                "type": "tool_use",
                "id": search_id,
                "name": "WebSearch",
                "input": input
            }]);

            Some(build_codex_message(
                uuid,
                session_id,
                timestamp,
                "assistant",
                Some("assistant"),
                Some(content),
                model.cloned(),
            ))
        }
        "reasoning" => {
            let thinking_text = item
                .get("summary")
                .and_then(|s| s.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.get("text").and_then(|t| t.as_str()))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();

            if thinking_text.is_empty() {
                return None;
            }

            let content = serde_json::json!([{
                "type": "thinking",
                "thinking": thinking_text
            }]);

            Some(build_codex_message(
                uuid,
                session_id,
                timestamp,
                "assistant",
                Some("assistant"),
                Some(content),
                model.cloned(),
            ))
        }
        _ => None,
    }
}

fn owns_final_response(metadata: &Value) -> bool {
    let source = metadata.get("source");
    metadata
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.trim().is_empty())
        && !source.is_some_and(|s| {
            s.get("subagent").is_some() || s.as_str().is_some_and(|name| name.trim() == "subagent")
        })
}

fn final_agent_message_sha256(message: &Value) -> Option<String> {
    // Match the consumer's ECMAScript trim after removing NULs, without allocating another copy
    // of the response. JavaScript includes BOM and excludes NEXT LINE from its whitespace set.
    let text = message.as_str()?.trim_matches(|c: char| {
        c == '\0' || c == '\u{feff}' || (c != '\u{0085}' && c.is_whitespace())
    });
    if text.is_empty() {
        return None;
    }
    let mut hash = Sha256::new();
    for part in text.split('\0') {
        hash.update(part.as_bytes());
    }
    Some(format!("sha256:{:x}", hash.finalize()))
}

fn is_capacity_retry(payload: &Value) -> bool {
    payload
        .pointer("/error/codex_error_info")
        .and_then(Value::as_str)
        == Some("server_overloaded")
}

fn native_file_change_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.len() > 32_768 || bytes.contains(&0) {
        return false;
    }
    (path.starts_with('/') && bytes.len() > 1)
        || path.strip_prefix("\\\\").is_some_and(|rest| {
            rest.split_once('\\')
                .is_some_and(|(server, share)| !server.is_empty() && !share.is_empty())
        })
        || matches!(bytes, [drive, b':', b'/' | b'\\', _, ..] if drive.is_ascii_alphabetic())
}

fn native_file_change_paths(changes: &Value) -> Option<Vec<Value>> {
    let changes = changes.as_object()?;
    if changes.is_empty() || changes.len() > 4096 {
        return None;
    }
    let mut projected = Vec::with_capacity(changes.len());
    for (path, change) in changes {
        if !native_file_change_path(path) {
            return None;
        }
        let kind = change.get("type")?.as_str()?;
        let mut entry = serde_json::json!({ "path": path, "kind": kind });
        match kind {
            "add" | "delete" if change["move_path"].is_null() => {}
            "update" => match change.get("move_path") {
                None | Some(Value::Null) => {}
                Some(Value::String(destination)) if native_file_change_path(destination) => {
                    entry["movePath"] = Value::String(destination.clone());
                }
                _ => return None,
            },
            _ => return None,
        }
        projected.push(entry);
    }
    Some(projected)
}

fn convert_codex_file_change_event(
    payload: &Value,
    session_id: &str,
    timestamp: &str,
    turn_id: &str,
) -> Option<ClaudeMessage> {
    let (record, id, succeeded) = match payload.get("type")?.as_str()? {
        "item_completed" => {
            let item = payload.get("item")?;
            if item.get("type")?.as_str()? != "FileChange" {
                return None;
            }
            (item, item.get("id"), true)
        }
        "patch_apply_end" => (
            payload,
            payload.get("call_id"),
            payload["success"].as_bool() == Some(true),
        ),
        _ => return None,
    };
    if turn_id.trim().is_empty() {
        return None;
    }
    let item_id = id?
        .as_str()
        .filter(|id| !id.trim().is_empty() && id.len() <= 256)?;
    let paths = if succeeded && record["status"].as_str() == Some("completed") {
        record.get("changes").and_then(native_file_change_paths)
    } else {
        None
    };
    // Keep metadata out of the conversational counter and the stable record-ID space.
    let mut message = build_codex_message(
        format!("codex-file-change-{turn_id}-{item_id}"),
        session_id,
        timestamp.to_string(),
        "progress",
        None,
        None,
        None,
    );
    let mut data = serde_json::json!({ "providerTurnId": turn_id, "itemId": item_id });
    if let Some(paths) = paths {
        data["type"] = Value::from("codex_file_change");
        data["changes"] = Value::Array(paths);
    } else {
        // A second terminal record can contradict an earlier success for this exact call.
        data["type"] = Value::from("codex_file_change_unconfirmed");
    }
    message.data = Some(data);
    Some(message)
}

fn repeats_async_question(
    delivery: &Value,
    message: &ClaudeMessage,
    previous: &ClaudeMessage,
) -> bool {
    let Some(questions) = delivery["questions"].as_array().filter(|q| !q.is_empty()) else {
        return false;
    };
    if !previous.tool_use.as_ref().is_some_and(|tool| {
        tool["name"] == "request_user_input_async"
            && tool["input"]["questions"].as_array() == Some(questions)
    }) {
        return false;
    }
    let prompts: Option<Vec<_>> = questions
        .iter()
        .map(|question| {
            let mut prompt = question["title"].as_str()?.to_owned();
            if let Some(options) = question.get("options") {
                for option in options.as_array()? {
                    prompt.push_str("\n- ");
                    prompt.push_str(option.as_str()?);
                }
            }
            Some(prompt)
        })
        .collect();
    prompts.is_some_and(|prompts| {
        message.content == Some(serde_json::json!([{"type":"text","text":prompts.join("\n\n")}]))
    })
}

fn convert_codex_async_delivery(
    payload: &Value,
    state: &CodexParserState,
    timestamp: String,
    source_line: usize,
) -> Option<ClaudeMessage> {
    if payload.get("delivery")?.as_str()? != "async" {
        return None;
    }
    let texts = match payload["type"].as_str()? {
        "agent_message" => vec![payload["message"].as_str()?],
        "AgentMessage" => payload["content"]
            .as_array()?
            .iter()
            .map(|block| match block["type"].as_str() {
                Some("Text") => block["text"].as_str(),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?,
        _ => return None,
    };
    if texts.iter().all(|text| text.trim().is_empty()) {
        return None;
    }
    let content = texts
        .into_iter()
        .map(|text| serde_json::json!({"type":"text","text":text}))
        .collect();
    // Source-line identity preserves the fallback IDs of subsequent response items.
    let mut message = build_codex_message(
        format!("codex-async-{source_line}"),
        &state.session_id,
        timestamp,
        "assistant",
        Some("assistant"),
        Some(Value::Array(content)),
        state.current_inference.model.clone(),
    );
    message.subtype = Some(ASYNC_DELIVERY_SUBTYPE.to_string());
    message.inference =
        (!state.current_inference.is_empty()).then(|| state.current_inference.clone());
    Some(message)
}

fn convert_codex_event(
    payload: &Value,
    session_id: &str,
    line_timestamp: &str,
    counter: &mut u64,
    allow_final_response: bool,
) -> Option<ClaudeMessage> {
    let event_type = payload.get("type").and_then(|t| t.as_str())?;

    match event_type {
        "task_started" => {
            *counter += 1;
            let mut msg = build_codex_message(
                format!("codex-event-{counter}"),
                session_id,
                line_timestamp.to_string(),
                "progress",
                None,
                None,
                None,
            );
            msg.data = Some(serde_json::json!({
                "type": "waiting_for_task",
                "status": "started",
                "taskId": payload.get("turn_id").and_then(Value::as_str).unwrap_or_default(),
                "message": "Task started"
            }));
            msg.tool_use_id = payload
                .get("turn_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(msg)
        }
        "task_complete" => {
            *counter += 1;
            let mut msg = build_codex_message(
                format!("codex-event-{counter}"),
                session_id,
                line_timestamp.to_string(),
                "progress",
                None,
                None,
                None,
            );
            let task_id = payload
                .get("turn_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let (status, label) = match payload.get("error").filter(|error| !error.is_null()) {
                None => ("completed", "Task completed"),
                Some(_) if is_capacity_retry(payload) => ("retrying", "Task retrying"),
                Some(_) => ("failed", "Task failed"),
            };
            let mut details = serde_json::json!({
                "type": "waiting_for_task", "status": status, "taskId": task_id, "message": label
            });
            if allow_final_response && status == "completed" && !task_id.trim().is_empty() {
                if let Some(digest) = payload
                    .get("last_agent_message")
                    .and_then(final_agent_message_sha256)
                {
                    details[FINAL_AGENT_MESSAGE_SHA256] = Value::String(digest);
                }
            }
            msg.data = Some(details);
            msg.tool_use_id = payload
                .get("turn_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(msg)
        }
        "context_compacted" => {
            *counter += 1;
            let mut msg = build_codex_message(
                format!("codex-event-{counter}"),
                session_id,
                line_timestamp.to_string(),
                "system",
                None,
                Some(serde_json::json!("Context compacted")),
                None,
            );
            msg.subtype = Some("microcompact_boundary".to_string());
            msg.level = Some("info".to_string());
            msg.microcompact_metadata = Some(serde_json::json!({
                "trigger": "context_compacted"
            }));
            Some(msg)
        }
        "thread_rolled_back" => {
            // Codex emits this durable branch boundary when it rolls back one or more
            // completed turns (including the send-then-edit flow). Keep the count as
            // structured data so downstream consumers can mark the superseded turns
            // without guessing from timestamps, text similarity, or task ids.
            let num_turns = payload
                .get("num_turns")
                .and_then(Value::as_u64)
                .filter(|count| *count > 0)?;
            *counter += 1;
            let mut msg = build_codex_message(
                format!("codex-rollback-{counter}"),
                session_id,
                line_timestamp.to_string(),
                "system",
                None,
                None,
                None,
            );
            msg.subtype = Some("thread_rolled_back".to_string());
            msg.level = Some("info".to_string());
            msg.data = Some(serde_json::json!({ "numTurns": num_turns }));
            Some(msg)
        }
        "agent_reasoning" => {
            let text = payload.get("text").and_then(Value::as_str)?.trim();
            if text.is_empty() {
                return None;
            }
            *counter += 1;
            let content = serde_json::json!([{
                "type": "thinking",
                "thinking": text
            }]);
            Some(build_codex_message(
                format!("codex-event-{counter}"),
                session_id,
                line_timestamp.to_string(),
                "assistant",
                Some("assistant"),
                Some(content),
                None,
            ))
        }
        "turn_aborted" => {
            *counter += 1;
            let reason = payload
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let turn_id = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
            let content = serde_json::json!([{
                "type": "text",
                "text": "[interrupted]"
            }]);
            let mut msg = build_codex_message(
                format!("codex-abort-{counter}"),
                session_id,
                line_timestamp.to_string(),
                "system",
                None,
                Some(content),
                None,
            );
            msg.subtype = Some("interruption".to_string());
            msg.level = Some("warning".to_string());
            msg.duration_ms = payload.get("duration_ms").and_then(Value::as_u64);
            let mut data = serde_json::Map::new();
            if !turn_id.is_empty() {
                data.insert(
                    "providerTurnId".to_string(),
                    Value::String(turn_id.to_string()),
                );
            }
            data.insert("reason".to_string(), Value::String(reason.to_string()));
            if let Some(started_at) = payload.get("started_at").and_then(Value::as_u64) {
                data.insert("startedAt".to_string(), Value::Number(started_at.into()));
            }
            if let Some(completed_at) = payload.get("completed_at").and_then(Value::as_u64) {
                data.insert(
                    "completedAt".to_string(),
                    Value::Number(completed_at.into()),
                );
            }
            if let Some(duration_ms) = msg.duration_ms {
                data.insert("durationMs".to_string(), Value::Number(duration_ms.into()));
            }
            msg.data = Some(Value::Object(data));
            Some(msg)
        }
        // Unsupported/duplicated Codex events are intentionally ignored.
        _ => None,
    }
}

fn convert_codex_image_generation_event(
    payload: &Value,
    session_id: &str,
    line_timestamp: &str,
    counter: &mut u64,
    provider_turn_id: &str,
) -> Option<ClaudeMessage> {
    if payload.get("status").and_then(Value::as_str) != Some("completed") {
        return None;
    }
    let call_id = non_empty_string(payload.get("call_id"))?;
    let encoded = non_empty_string(payload.get("result"))?;
    let bytes = BASE64_STANDARD.decode(encoded).ok()?;
    let media_type = detected_image_media_type(&bytes)?;
    let sha256 = format!("{:x}", Sha256::digest(&bytes));

    *counter += 1;
    let mut message = build_codex_message(
        format!("codex-image-generation-{counter}"),
        session_id,
        line_timestamp.to_string(),
        "progress",
        None,
        Some(serde_json::json!([{
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": media_type,
                "data": encoded
            }
        }])),
        None,
    );
    message.subtype = Some("provider_rendered_image".to_string());
    merge_codex_message_provenance(&mut message, Some(provider_turn_id), None);
    let source_message_uuid = message.uuid.clone();
    append_codex_image_artifacts(
        &mut message,
        vec![serde_json::json!({
            "version": 1,
            "artifactId": format!("codex:{call_id}:canvas:0:{sha256}"),
            "providerTurnId": provider_turn_id,
            "sourceMessageUuid": source_message_uuid,
            "toolCallId": call_id,
            "sourceContentIndex": 0,
            "sourceKind": "provider_rendered_image",
            "presentationKind": "canvas",
            "mediaType": media_type,
            "byteLength": bytes.len(),
            "sha256": sha256
        })],
    );
    Some(message)
}

fn convert_codex_compacted(
    payload: &Value,
    session_id: &str,
    line_timestamp: &str,
    counter: &mut u64,
) -> ClaudeMessage {
    *counter += 1;
    let replacement_history_count = payload
        .get("replacement_history")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    let mut msg = build_codex_message(
        format!("codex-compacted-{counter}"),
        session_id,
        line_timestamp.to_string(),
        "system",
        None,
        Some(serde_json::json!("Conversation compacted")),
        None,
    );
    msg.subtype = Some("compact_boundary".to_string());
    msg.level = Some("info".to_string());
    msg.compact_metadata = Some(serde_json::json!({
        "trigger": "compacted",
        "replacementHistoryCount": replacement_history_count
    }));
    msg
}

fn codex_inference_settings(settings: &Value) -> InferenceMetadata {
    let string = |name: &str| {
        settings
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let interaction_mode = settings
        .get("collaboration_mode")
        .and_then(|value| {
            value
                .as_str()
                .or_else(|| value.get("mode").and_then(Value::as_str))
        })
        .map(str::to_string);
    InferenceMetadata {
        model: string("model"),
        model_provider: string("model_provider_id"),
        reasoning_effort: string("reasoning_effort"),
        reasoning_summary: string("reasoning_summary"),
        service_tier: string("service_tier"),
        interaction_mode,
        personality: string("personality"),
        ..InferenceMetadata::default()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
struct CodexTokenUsage {
    input: u32,
    output: u32,
    cached: Option<u32>,
    cache_write: Option<u32>,
    reasoning: Option<u32>,
}

impl CodexTokenUsage {
    fn accumulate(&mut self, usage: Self) {
        let accumulate_optional = |current: &mut Option<u32>, incoming: Option<u32>| {
            if let Some(incoming) = incoming {
                *current = Some(current.unwrap_or(0).saturating_add(incoming));
            }
        };

        self.input = self.input.saturating_add(usage.input);
        self.output = self.output.saturating_add(usage.output);
        accumulate_optional(&mut self.cached, usage.cached);
        accumulate_optional(&mut self.cache_write, usage.cache_write);
        accumulate_optional(&mut self.reasoning, usage.reasoning);
    }
}

#[derive(Debug, Clone, Copy)]
struct CodexCreditRates {
    input: f64,
    cached_input: f64,
    output: f64,
    fast_multiplier: f64,
}

fn codex_credit_rates(model: &str) -> Option<CodexCreditRates> {
    let rates = match model {
        "gpt-5.6-sol" | "gpt-5.5" => (125.0, 12.5, 750.0, 2.5),
        "gpt-5.6-terra" => (50.0, 5.0, 300.0, 2.5),
        "gpt-5.6-luna" => (5.0, 0.5, 30.0, 2.5),
        "gpt-5.4" => (62.5, 6.25, 375.0, 2.0),
        "gpt-5.4-mini" => (18.75, 1.875, 113.0, 2.0),
        _ => return None,
    };
    Some(CodexCreditRates {
        input: rates.0,
        cached_input: rates.1,
        output: rates.2,
        fast_multiplier: rates.3,
    })
}

/// Estimate `ChatGPT` credits for one Codex inference only when the rollout
/// records every billing discriminator required by the published rate card.
/// API-key/custom providers and unknown models or tiers deliberately remain
/// unset instead of receiving a guessed value.
fn codex_credit_estimate(
    inference: &InferenceMetadata,
    usage: CodexTokenUsage,
    plan_type: Option<&str>,
) -> Option<InferenceCost> {
    plan_type.filter(|plan| !plan.trim().is_empty())?;
    if inference.model_provider.as_deref() != Some("openai") {
        return None;
    }
    let rates = codex_credit_rates(inference.model.as_deref()?)?;
    let multiplier = match inference.service_tier.as_deref()? {
        "default" | "standard" => 1.0,
        // Codex configuration's `fast` tier is recorded on requests as
        // `priority`; accept both representations at the normalization edge.
        "fast" | "priority" => rates.fast_multiplier,
        _ => return None,
    };

    // OpenAI input_tokens includes cached_input_tokens as a subset. Reasoning
    // tokens likewise remain a detail of output_tokens and must not be charged
    // a second time.
    let cached = usage.cached.unwrap_or(0).min(usage.input);
    let non_cached = usage.input.saturating_sub(cached);
    let value = (f64::from(non_cached) * rates.input
        + f64::from(cached) * rates.cached_input
        + f64::from(usage.output) * rates.output)
        * multiplier
        / 1_000_000.0;
    Some(InferenceCost {
        value,
        unit: "credits".to_string(),
        kind: "estimated".to_string(),
        rate_card_version: CODEX_CREDIT_RATE_CARD_VERSION.to_string(),
    })
}

fn codex_token_usage(value: &Value) -> Option<CodexTokenUsage> {
    let number = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_u64)
            .and_then(|number| u32::try_from(number).ok())
    };
    Some(CodexTokenUsage {
        input: u32::try_from(value.get("input_tokens")?.as_u64()?).ok()?,
        output: u32::try_from(value.get("output_tokens")?.as_u64()?).ok()?,
        cached: number("cached_input_tokens"),
        cache_write: number("cache_write_input_tokens"),
        reasoning: number("reasoning_output_tokens"),
    })
}

fn extract_token_totals(payload: &Value) -> Option<CodexTokenUsage> {
    // Recent Codex logs store usage in payload.info.total_token_usage.
    codex_token_usage(payload.get("info")?.get("total_token_usage")?)
}

fn extract_last_token_usage(payload: &Value) -> Option<CodexTokenUsage> {
    // Fallback for older/newer variants that only include last token usage.
    codex_token_usage(payload.get("info")?.get("last_token_usage")?)
}

fn map_codex_tool_name(name: &str) -> &str {
    match name {
        "exec_command" | "shell" | "write_stdin" => "Bash",
        _ => name,
    }
}

fn parse_tool_arguments(arguments: Option<&Value>) -> Value {
    match arguments {
        Some(Value::String(s)) => {
            serde_json::from_str(s).unwrap_or_else(|_| Value::Object(serde_json::Map::default()))
        }
        Some(v) if v.is_object() || v.is_array() => v.clone(),
        _ => Value::Object(serde_json::Map::default()),
    }
}

fn normalize_tool_input(tool_name: &str, input: &mut Value) {
    if tool_name != "Bash" {
        return;
    }

    let Some(obj) = input.as_object_mut() else {
        return;
    };

    // Codex exec_command uses "cmd"; UI Bash renderer expects "command".
    if !obj.contains_key("command") {
        if let Some(cmd) = obj.get("cmd").cloned() {
            match cmd {
                Value::String(_) => {
                    obj.insert("command".to_string(), cmd);
                }
                Value::Array(arr) => {
                    let joined = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ");
                    obj.insert("command".to_string(), Value::String(joined));
                }
                _ => {}
            }
        }
    }

    if let Some(Value::Array(arr)) = obj.get("command").cloned() {
        let joined = arr
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        obj.insert("command".to_string(), Value::String(joined));
    }
}

fn normalize_custom_tool_input(tool_name: &str, input: &mut Value) {
    if input.is_object() {
        return;
    }

    if tool_name == "apply_patch" {
        let patch = input.as_str().unwrap_or("").to_string();
        *input = serde_json::json!({ "patch": patch });
        return;
    }

    *input = serde_json::json!({ "input": input.clone() });
}

fn normalize_web_search_input(action: Value) -> Value {
    let Some(action_obj) = action.as_object() else {
        return Value::Object(serde_json::Map::default());
    };

    let mut input = serde_json::Map::default();
    if let Some(query) = action_obj.get("query").and_then(Value::as_str) {
        input.insert("query".to_string(), Value::String(query.to_string()));
    } else if let Some(url) = action_obj.get("url").and_then(Value::as_str) {
        input.insert("query".to_string(), Value::String(url.to_string()));
    } else if let Some(pattern) = action_obj.get("pattern").and_then(Value::as_str) {
        input.insert("query".to_string(), Value::String(pattern.to_string()));
    }
    if let Some(queries) = action_obj.get("queries").cloned() {
        input.insert("queries".to_string(), queries);
    }
    if let Some(action_type) = action_obj.get("type").and_then(Value::as_str) {
        input.insert(
            "action_type".to_string(),
            Value::String(action_type.to_string()),
        );
    }

    Value::Object(input)
}

fn normalize_tool_output(output: Value) -> Value {
    let Value::String(raw) = output else {
        return output;
    };

    // exec_command tool output can be a JSON string: {"output":"...", ...}
    if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
        if let Some(inner_output) = parsed.get("output") {
            return inner_output.clone();
        }
    }

    // Codex function wrapper output usually embeds "Output:\n{actual stdout}".
    if let Some((_, out)) = raw.split_once("\nOutput:\n") {
        return Value::String(out.to_string());
    }

    Value::String(raw)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CodexToolImageProducer {
    server: String,
    tool: String,
}

impl CodexToolImageProducer {
    fn value(&self) -> Value {
        serde_json::json!({
            "kind": "mcp",
            "server": self.server,
            "tool": self.tool
        })
    }
}

#[derive(Default)]
struct CodexToolImageProducerTracker {
    direct_calls: HashMap<String, Option<CodexToolImageProducer>>,
    completed_calls: HashMap<String, Option<CodexToolImageProducer>>,
    images: HashMap<String, Option<CodexToolImageProducer>>,
}

impl CodexToolImageProducerTracker {
    fn record_function_call(&mut self, payload: &Value, provider_turn_id: &str) {
        if payload.get("type").and_then(Value::as_str) != Some("function_call") {
            return;
        }
        let Some(namespace) = non_empty_string(payload.get("namespace")) else {
            return;
        };
        let Some(server) = namespace
            .strip_prefix("mcp__")
            .filter(|value| !value.is_empty())
        else {
            return;
        };
        let Some(tool) = non_empty_string(payload.get("name")) else {
            return;
        };
        let Some(call_id) = non_empty_string(payload.get("call_id")) else {
            return;
        };
        merge_codex_tool_image_producer(
            &mut self.direct_calls,
            codex_tool_image_call_key(provider_turn_id, call_id),
            CodexToolImageProducer {
                server: server.to_string(),
                tool: tool.to_string(),
            },
        );
    }

    fn record_completed_mcp_item(&mut self, payload: &Value) {
        if payload.get("type").and_then(Value::as_str) != Some("item_completed") {
            return;
        }
        let Some(provider_turn_id) = non_empty_string(payload.get("turn_id")) else {
            return;
        };
        let Some(item) = payload.get("item") else {
            return;
        };
        if item.get("type").and_then(Value::as_str) != Some("McpToolCall")
            || item.get("status").and_then(Value::as_str) != Some("completed")
        {
            return;
        }
        let Some(call_id) = non_empty_string(item.get("id")) else {
            return;
        };
        let Some(server) = non_empty_string(item.get("server")) else {
            return;
        };
        let Some(tool) = non_empty_string(item.get("tool")) else {
            return;
        };
        let producer = CodexToolImageProducer {
            server: server.to_string(),
            tool: tool.to_string(),
        };
        merge_codex_tool_image_producer(
            &mut self.completed_calls,
            codex_tool_image_call_key(provider_turn_id, call_id),
            producer.clone(),
        );
        let Some(content) = item
            .get("result")
            .and_then(|result| result.get("content"))
            .and_then(Value::as_array)
        else {
            return;
        };
        for block in content {
            let Some((media_type, bytes)) = decode_mcp_image_content(block) else {
                continue;
            };
            let sha256 = format!("{:x}", Sha256::digest(&bytes));
            merge_codex_tool_image_producer(
                &mut self.images,
                codex_tool_image_identity_key(provider_turn_id, media_type, bytes.len(), &sha256),
                producer.clone(),
            );
        }
    }

    fn producer_for(
        &self,
        provider_turn_id: &str,
        tool_call_id: &str,
        media_type: &str,
        byte_length: usize,
        sha256: &str,
    ) -> Option<&CodexToolImageProducer> {
        let call_key = codex_tool_image_call_key(provider_turn_id, tool_call_id);
        let exact = [
            self.direct_calls.get(&call_key),
            self.completed_calls.get(&call_key),
        ];
        if exact.iter().any(|entry| matches!(entry, Some(None))) {
            return None;
        }
        let mut exact_producer = None;
        for entry in exact.into_iter().flatten().flatten() {
            if exact_producer.is_some_and(|existing| existing != entry) {
                return None;
            }
            exact_producer = Some(entry);
        }
        if exact_producer.is_some() {
            return exact_producer;
        }
        self.images
            .get(&codex_tool_image_identity_key(
                provider_turn_id,
                media_type,
                byte_length,
                sha256,
            ))
            .and_then(Option::as_ref)
    }
}

fn merge_codex_tool_image_producer(
    target: &mut HashMap<String, Option<CodexToolImageProducer>>,
    key: String,
    producer: CodexToolImageProducer,
) {
    if let Some(existing) = target.get_mut(&key) {
        if existing
            .as_ref()
            .is_some_and(|existing| existing != &producer)
        {
            *existing = None;
        }
        return;
    }
    target.insert(key, Some(producer));
}

fn codex_tool_image_call_key(provider_turn_id: &str, call_id: &str) -> String {
    format!("{provider_turn_id}\0{call_id}")
}

fn codex_tool_image_identity_key(
    provider_turn_id: &str,
    media_type: &str,
    byte_length: usize,
    sha256: &str,
) -> String {
    format!("{provider_turn_id}\0{media_type}\0{byte_length}\0{sha256}")
}

fn decode_mcp_image_content(block: &Value) -> Option<(&str, Vec<u8>)> {
    if block.get("type").and_then(Value::as_str) != Some("image") {
        return None;
    }
    let declared_media_type = non_empty_string(block.get("mimeType"))
        .or_else(|| non_empty_string(block.get("media_type")))?
        .to_ascii_lowercase();
    let bytes = BASE64_STANDARD
        .decode(non_empty_string(block.get("data"))?)
        .ok()?;
    let media_type = detected_image_media_type(&bytes)?;
    let declared_matches = declared_media_type == media_type
        || (declared_media_type == "image/jpg" && media_type == "image/jpeg");
    declared_matches.then_some((media_type, bytes))
}

#[cfg(test)]
fn try_merge_tool_result_into_previous(
    messages: &mut [ClaudeMessage],
    msg: &ClaudeMessage,
) -> bool {
    try_merge_tool_result_into_previous_with_producers(messages, msg, None)
}

fn try_merge_tool_result_into_previous_with_producers(
    messages: &mut [ClaudeMessage],
    msg: &ClaudeMessage,
    producer_tracker: Option<&CodexToolImageProducerTracker>,
) -> bool {
    if msg.message_type != "user" {
        return false;
    }

    let Some((tool_use_id, mut tool_result_block)) = extract_tool_result_block(msg) else {
        return false;
    };

    for prev in messages.iter_mut().rev() {
        if prev.message_type != "assistant" {
            continue;
        }
        if let Some(tool_use) = matching_tool_use(prev, &tool_use_id).cloned() {
            let tool_name = tool_use
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if tool_name == "apply_patch" && failed_apply_patch_result(&tool_result_block) {
                if let Some(result) = tool_result_block.as_object_mut() {
                    result.insert("is_error".to_string(), Value::Bool(true));
                }
            }
            let image_artifacts = codex_tool_result_image_artifacts(
                prev,
                &tool_use_id,
                &tool_use,
                &tool_result_block,
                producer_tracker,
            );
            append_codex_image_artifacts(prev, image_artifacts);
            append_content_block(prev, tool_result_block);
            return true;
        }
    }

    false
}

fn extract_tool_result_block(msg: &ClaudeMessage) -> Option<(String, Value)> {
    let arr = msg.content.as_ref()?.as_array()?;
    let first = arr.first()?;
    if first.get("type").and_then(Value::as_str) != Some("tool_result") {
        return None;
    }
    let tool_use_id = first
        .get("tool_use_id")
        .and_then(Value::as_str)?
        .to_string();
    Some((tool_use_id, first.clone()))
}

fn matching_tool_use<'a>(msg: &'a ClaudeMessage, tool_use_id: &str) -> Option<&'a Value> {
    let arr = msg.content.as_ref().and_then(Value::as_array)?;
    arr.iter().find(|item| {
        item.get("type").and_then(Value::as_str) == Some("tool_use")
            && item.get("id").and_then(Value::as_str) == Some(tool_use_id)
    })
}

fn codex_tool_result_image_artifacts(
    message: &ClaudeMessage,
    tool_use_id: &str,
    tool_use: &Value,
    tool_result: &Value,
    producer_tracker: Option<&CodexToolImageProducerTracker>,
) -> Vec<Value> {
    let Some(provider_turn_id) = message
        .data
        .as_ref()
        .and_then(|data| data.get("providerTurnId"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        // Tool records in overlapping tasks can lack an authoritative owner.
        // Retain their original structural payload, but do not expose an image
        // artifact that a consumer could attribute to the wrong turn.
        return Vec::new();
    };
    let Some(content) = tool_result.get("content").and_then(Value::as_array) else {
        return Vec::new();
    };
    let image_blocks = content
        .iter()
        .enumerate()
        .filter_map(|(content_index, block)| {
            let block_type = block.get("type").and_then(Value::as_str)?;
            if !matches!(block_type, "input_image" | "image" | "local_image") {
                return None;
            }
            Some((content_index, block))
        })
        .collect::<Vec<_>>();
    let correlations = codex_view_image_locators(tool_use, image_blocks.len());

    image_blocks
        .into_iter()
        .enumerate()
        .filter_map(|(image_index, (content_index, block))| {
            let source = block
                .get("image_url")
                .or_else(|| block.get("url"))
                .and_then(Value::as_str)
                .or_else(|| {
                    block
                        .get("source")
                        .and_then(|source| source.get("url"))
                        .and_then(Value::as_str)
                })?;
            let (media_type, bytes) = decode_image_data_url(source)?;
            let sha256 = format!("{:x}", Sha256::digest(&bytes));
            let mut artifact = serde_json::json!({
                "version": 1,
                "artifactId": format!("codex:{tool_use_id}:{content_index}:{sha256}"),
                "providerTurnId": provider_turn_id,
                "sourceMessageUuid": message.uuid,
                "toolCallId": tool_use_id,
                "toolResultContentIndex": content_index,
                "sourceKind": "tool_result_image",
                "mediaType": media_type,
                "byteLength": bytes.len(),
                "sha256": sha256
            });
            if let Some(producer) = producer_tracker.and_then(|tracker| {
                tracker.producer_for(
                    provider_turn_id,
                    tool_use_id,
                    media_type,
                    bytes.len(),
                    &sha256,
                )
            }) {
                artifact
                    .as_object_mut()?
                    .insert("producer".to_string(), producer.value());
            }
            if let Some(locator) = correlations.get(image_index).and_then(Option::as_ref) {
                artifact.as_object_mut()?.insert(
                    "correlation".to_string(),
                    serde_json::json!({ "kind": "local_path", "value": locator }),
                );
            }
            Some(artifact)
        })
        .collect()
}

fn append_codex_image_artifacts(message: &mut ClaudeMessage, artifacts: Vec<Value>) {
    if artifacts.is_empty() {
        return;
    }
    let data = message
        .data
        .get_or_insert_with(|| Value::Object(serde_json::Map::new()));
    let Some(data) = data.as_object_mut() else {
        return;
    };
    let target = data
        .entry("imageArtifacts")
        .or_insert_with(|| Value::Array(Vec::new()));
    let Some(target) = target.as_array_mut() else {
        return;
    };
    for artifact in artifacts {
        let id = artifact.get("artifactId").and_then(Value::as_str);
        if id.is_some_and(|id| {
            target
                .iter()
                .any(|existing| existing.get("artifactId").and_then(Value::as_str) == Some(id))
        }) {
            continue;
        }
        target.push(artifact);
    }
}

fn decode_image_data_url(source: &str) -> Option<(&str, Vec<u8>)> {
    let (metadata, encoded) = source.strip_prefix("data:")?.split_once(',')?;
    let mut parts = metadata.split(';');
    let declared_media_type = parts.next()?.to_ascii_lowercase();
    if !declared_media_type.starts_with("image/") || !parts.any(|part| part == "base64") {
        return None;
    }
    let bytes = BASE64_STANDARD.decode(encoded).ok()?;
    let media_type = detected_image_media_type(&bytes)?;
    let declared_matches = declared_media_type == media_type
        || (declared_media_type == "image/jpg" && media_type == "image/jpeg");
    declared_matches.then_some((media_type, bytes))
}

fn detected_image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"BM") {
        Some("image/bmp")
    } else {
        None
    }
}

#[cfg(test)]
fn codex_view_image_locator(tool_use: &Value) -> Option<String> {
    codex_view_image_locators(tool_use, 1)
        .into_iter()
        .next()
        .flatten()
}

fn codex_view_image_locators(tool_use: &Value, image_count: usize) -> Vec<Option<String>> {
    let unmatched = || vec![None; image_count];
    if image_count == 0 {
        return Vec::new();
    }
    let Some(name) = tool_use.get("name").and_then(Value::as_str) else {
        return unmatched();
    };
    let Some(input) = tool_use.get("input") else {
        return unmatched();
    };
    if name == "view_image" {
        if image_count != 1 {
            return unmatched();
        }
        return vec![input
            .get("path")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)];
    }
    if name != "exec" {
        return unmatched();
    }
    let Some(source) = input.get("input").and_then(Value::as_str) else {
        return unmatched();
    };
    if let Some(locators) = codex_batched_view_image_locators(source) {
        return if locators.len() == image_count {
            locators.into_iter().map(Some).collect()
        } else {
            unmatched()
        };
    }
    if image_count != 1 {
        return unmatched();
    }
    vec![codex_single_exec_view_image_locator(source)]
}

fn codex_single_exec_view_image_locator(source: &str) -> Option<String> {
    const CALL: &str = "tools.view_image";
    let mut calls = source.match_indices(CALL);
    let (call_start, matched) = calls.next()?;
    if calls.next().is_some() {
        return None;
    }
    let call = &source[call_start + matched.len()..];
    let object_start = call.find('{')?;
    let object = &call[object_start + 1..];
    let (key_start, key_len) = object
        .find("\"path\"")
        .map(|index| (index, "\"path\"".len()))
        .or_else(|| object.find("path").map(|index| (index, "path".len())))?;
    let after_key = object[key_start + key_len..].trim_start();
    let after_colon = after_key.strip_prefix(':')?.trim_start();
    let literal_end = json_string_literal_end(after_colon)?;
    serde_json::from_str::<String>(&after_colon[..literal_end])
        .ok()
        .filter(|value| !value.is_empty())
}

fn codex_batched_view_image_locators(source: &str) -> Option<Vec<String>> {
    codex_destructured_view_image_locators(source)
        .or_else(|| codex_result_array_view_image_locators(source))
}

fn codex_literal_view_image_paths(calls: &str) -> Option<Vec<String>> {
    split_top_level_commas(calls)?
        .iter()
        .map(|call| {
            let call = call.trim();
            let invocation = call.strip_prefix("tools.view_image")?.trim_start();
            if !invocation.starts_with('(') || !invocation.ends_with(')') {
                return None;
            }
            codex_view_image_path_from_call(invocation)
        })
        .collect()
}

fn codex_destructured_view_image_locators(source: &str) -> Option<Vec<String>> {
    const PREFIX: &str = "const [";
    const PROMISE: &str = "] = await Promise.all([";
    let source = source.trim();
    let bindings = source.strip_prefix(PREFIX)?;
    let promise_index = bindings.find(PROMISE)?;
    let names = bindings[..promise_index]
        .split(',')
        .map(str::trim)
        .map(|name| is_javascript_identifier(name).then_some(name))
        .collect::<Option<Vec<_>>>()?;
    if names.len() < 2 {
        return None;
    }

    let array_and_tail = &bindings[promise_index + PROMISE.len()..];
    let array_end = matching_square_bracket(array_and_tail)?;
    let paths = codex_literal_view_image_paths(&array_and_tail[..array_end])?;
    if paths.len() != names.len() {
        return None;
    }

    let mut tail = array_and_tail[array_end + 1..].trim_start();
    tail = tail.strip_prefix(");")?.trim_start();
    let mut emitted = Vec::new();
    while !tail.is_empty() {
        let after_image = tail.strip_prefix("image")?.trim_start();
        let after_open = after_image.strip_prefix('(')?;
        let close = after_open.find(')')?;
        let expression = after_open[..close].trim();
        let name = expression.strip_suffix(".image_url")?.trim();
        if !is_javascript_identifier(name) {
            return None;
        }
        emitted.push(name);
        tail = after_open[close + 1..]
            .trim_start()
            .strip_prefix(';')?
            .trim_start();
    }
    if emitted.len() != names.len() {
        return None;
    }

    let mut locators = Vec::with_capacity(emitted.len());
    let mut seen = std::collections::HashSet::new();
    for emitted_name in emitted {
        if !seen.insert(emitted_name) {
            return None;
        }
        let binding_index = names.iter().position(|name| *name == emitted_name)?;
        locators.push(paths[binding_index].clone());
    }
    (seen.len() == names.len()).then_some(locators)
}

fn codex_result_array_view_image_locators(source: &str) -> Option<Vec<String>> {
    const PREFIX: &str = "const ";
    const PROMISE: &str = " = await Promise.all([";
    let source = source.trim();
    let binding_and_tail = source.strip_prefix(PREFIX)?;
    let promise_index = binding_and_tail.find(PROMISE)?;
    let binding = binding_and_tail[..promise_index].trim();
    if !is_javascript_identifier(binding) {
        return None;
    }

    let array_and_tail = &binding_and_tail[promise_index + PROMISE.len()..];
    let array_end = matching_square_bracket(array_and_tail)?;
    let paths = codex_literal_view_image_paths(&array_and_tail[..array_end])?;
    if paths.len() < 2 {
        return None;
    }

    let tail = array_and_tail[array_end + 1..]
        .trim_start()
        .strip_prefix(");")?
        .trim_start();
    let after_for = tail.strip_prefix("for")?.trim_start().strip_prefix('(')?;
    let header_end = after_for.find(')')?;
    let header = after_for[..header_end].trim();
    let body = after_for[header_end + 1..].trim_start();
    let loop_binding = header.strip_prefix("const ")?;
    let (item, collection) = loop_binding.split_once(" of ")?;
    let item = item.trim();
    if !is_javascript_identifier(item) || collection.trim() != binding {
        return None;
    }
    let expected_body = format!("image({item}.image_url);");
    (body == expected_body).then_some(paths)
}

fn codex_view_image_path_from_call(call: &str) -> Option<String> {
    let invocation = call.strip_prefix('(')?.strip_suffix(')')?.trim();
    let object = invocation.strip_prefix('{')?.strip_suffix('}')?;
    let mut path = None;
    for property in split_top_level_commas(object)? {
        let property = property.trim();
        let after_key = if let Some(value) = property.strip_prefix("\"path\"") {
            value
        } else if let Some(value) = property.strip_prefix("path") {
            value
        } else {
            continue;
        };
        let Some(after_colon) = after_key.trim_start().strip_prefix(':') else {
            continue;
        };
        let value = after_colon.trim_start();
        let literal_end = json_string_literal_end(value)?;
        if !value[literal_end..].trim().is_empty() {
            return None;
        }
        let value = serde_json::from_str::<String>(&value[..literal_end])
            .ok()
            .filter(|value| !value.is_empty())?;
        if path.replace(value).is_some() {
            return None;
        }
    }
    path
}

fn is_javascript_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first == '$' || first.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch == '$' || ch.is_ascii_alphanumeric())
}

fn matching_square_bracket(value: &str) -> Option<usize> {
    let mut depth = 1usize;
    let mut quoted = false;
    let mut escaped = false;
    for (index, ch) in value.char_indices() {
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
            continue;
        }
        match ch {
            '"' => quoted = true,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level_commas(value: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut round = 0usize;
    let mut curly = 0usize;
    let mut square = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for (index, ch) in value.char_indices() {
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
            continue;
        }
        match ch {
            '"' => quoted = true,
            '(' => round += 1,
            ')' => round = round.checked_sub(1)?,
            '{' => curly += 1,
            '}' => curly = curly.checked_sub(1)?,
            '[' => square += 1,
            ']' => square = square.checked_sub(1)?,
            ',' if round == 0 && curly == 0 && square == 0 => {
                parts.push(&value[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    if quoted || round != 0 || curly != 0 || square != 0 {
        return None;
    }
    parts.push(&value[start..]);
    parts
        .iter()
        .all(|part| !part.trim().is_empty())
        .then_some(parts)
}

fn json_string_literal_end(value: &str) -> Option<usize> {
    let bytes = value.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut escaped = false;
    for (index, byte) in bytes.iter().enumerate().skip(1) {
        if escaped {
            escaped = false;
        } else if *byte == b'\\' {
            escaped = true;
        } else if *byte == b'"' {
            return Some(index + 1);
        }
    }
    None
}

fn failed_apply_patch_result(block: &Value) -> bool {
    let Some(content) = block.get("content").and_then(Value::as_str) else {
        return false;
    };
    let content = content.trim_start();
    content.starts_with("apply_patch verification failed:") || content.starts_with("Invalid patch")
}

fn append_content_block(msg: &mut ClaudeMessage, block: Value) {
    match &mut msg.content {
        Some(Value::Array(arr)) => arr.push(block),
        _ => msg.content = Some(Value::Array(vec![block])),
    }
}

fn extract_first_tool_use(content: Option<&Value>) -> Option<Value> {
    let arr = content?.as_array()?;
    arr.iter()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("tool_use"))
        .cloned()
}

fn convert_codex_content_array(
    content: Option<&Value>,
    artifact_carrier: Option<&CodexPromptArtifactCarrier>,
) -> Option<Value> {
    let arr = content?.as_array()?;

    let items: Vec<Value> = arr
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let ctype = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
            match ctype {
                "input_text" | "output_text" | "text" => {
                    let replacement = artifact_carrier
                        .filter(|carrier| carrier.input_text_index == index)
                        .map(|carrier| carrier.request_body.as_str());
                    let text = replacement
                        .unwrap_or_else(|| item.get("text").and_then(|t| t.as_str()).unwrap_or(""));
                    if replacement.is_some() && text.is_empty() {
                        return None;
                    }
                    Some(serde_json::json!({
                        "type": "text",
                        "text": text
                    }))
                }
                "input_image" | "image" => {
                    let source = if let Some(image_url) = item
                        .get("image_url")
                        .or_else(|| item.get("url"))
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                    {
                        serde_json::json!({ "type": "url", "url": image_url })
                    } else {
                        let path = item
                            .get("path")
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())?;
                        serde_json::json!({ "type": "path", "path": path })
                    };
                    Some(serde_json::json!({
                        "type": "image",
                        "source": source
                    }))
                }
                "local_image" => {
                    let path = item
                        .get("path")
                        .and_then(Value::as_str)
                        .filter(|path| !path.is_empty())?;
                    Some(serde_json::json!({
                        "type": "image",
                        "source": { "type": "path", "path": path }
                    }))
                }
                "refusal" => {
                    let refusal = item
                        .get("refusal")
                        .and_then(|t| t.as_str())
                        .unwrap_or("Refused");
                    Some(serde_json::json!({
                        "type": "text",
                        "text": format!("[Refusal] {refusal}")
                    }))
                }
                _ => None,
            }
        })
        .collect();

    if items.is_empty() {
        None
    } else {
        Some(Value::Array(items))
    }
}

fn build_codex_message(
    uuid: String,
    session_id: &str,
    timestamp: String,
    message_type: &str,
    role: Option<&str>,
    content: Option<Value>,
    model: Option<String>,
) -> ClaudeMessage {
    let tool_use = if message_type == "assistant" {
        extract_first_tool_use(content.as_ref())
    } else {
        None
    };

    let mut msg = build_provider_message(
        "codex",
        uuid,
        session_id,
        timestamp,
        message_type,
        role,
        content,
        model,
    );
    msg.tool_use = tool_use;
    msg
}

pub(crate) fn load_prompt_candidates_with_state(
    session_path: &str,
    task_ids: &HashSet<String>,
) -> Result<Vec<ClaudeMessage>, String> {
    prompt_state::load_cached_candidates(Path::new(session_path), task_ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use serial_test::serial;
    use std::ffi::OsString;
    use std::fs;
    use std::io::Write;
    use std::sync::{atomic::Ordering, Arc, Barrier};
    use tempfile::TempDir;

    #[cfg(unix)]
    fn try_symlink_dir(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn try_symlink_dir(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_dir(target, link)
    }

    pub(super) struct EnvVarGuard {
        key: &'static str,
        original: Option<OsString>,
    }

    impl EnvVarGuard {
        pub(super) fn set(key: &'static str, value: &std::path::Path) -> Self {
            let original = crate::profile_paths::env::var_os(key);
            crate::profile_paths::env::set_var(key, value);
            Self { key, original }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            if let Some(value) = self.original.as_ref() {
                crate::profile_paths::env::set_var(self.key, value);
            } else {
                crate::profile_paths::env::remove_var(self.key);
            }
        }
    }

    fn message_data_str<'a>(message: &'a ClaudeMessage, key: &str) -> Option<&'a str> {
        message
            .data
            .as_ref()
            .and_then(|data| data.get(key))
            .and_then(Value::as_str)
    }

    fn message_fork_boundary(message: &ClaudeMessage) -> Option<&Value> {
        message
            .data
            .as_ref()
            .and_then(|data| data.get("forkBoundary"))
    }

    #[test]
    fn imported_provider_classifies_known_storage_roots() {
        assert_eq!(
            imported_provider_from_path(r"C:\Users\example\.claude\projects\x\session.jsonl"),
            Some("claude".to_string())
        );
        assert_eq!(
            imported_provider_from_path("/home/example/.copilot/session-state/session"),
            Some("copilot".to_string())
        );
        assert_eq!(
            imported_provider_from_path("/home/example/.local/share/opencode/storage/session"),
            Some("opencode".to_string())
        );
        assert_eq!(
            imported_provider_from_path("/home/example/other-provider/session.jsonl"),
            None
        );
    }

    fn write_codex_rollout(
        sessions_dir: &Path,
        filename: &str,
        session_id: &str,
        cwd: &str,
        first_prompt: &str,
    ) -> PathBuf {
        let rollout_path = sessions_dir.join(filename);
        let lines = [
            json!({
                "type": "session_meta",
                "payload": { "id": session_id, "cwd": cwd }
            }),
            json!({
                "timestamp": "2026-02-21T10:00:00Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "created_at": "2026-02-21T10:00:00Z",
                    "content": [{ "type": "input_text", "text": first_prompt }]
                }
            }),
        ];
        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n"))
            .expect("rollout fixture should be written");
        rollout_path
    }

    fn append_rollout_lines(path: &Path, lines: &[Value]) {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect("rollout should open for append");
        for line in lines {
            writeln!(file, "{line}").expect("rollout line should append");
        }
        file.sync_all().expect("appended rollout should flush");
    }

    #[test]
    #[serial]
    fn all_sessions_rejects_relative_codex_home() {
        let current_dir = std::env::current_dir().expect("current dir should resolve");
        let temp = tempfile::tempdir_in(current_dir).expect("relative temp dir should be created");
        let relative_home = Path::new(
            temp.path()
                .file_name()
                .expect("relative temp dir should have a name"),
        );
        let _guard = EnvVarGuard::set("CODEX_HOME", relative_home);

        let error = match load_all_sessions() {
            Ok(_) => panic!("relative Codex home should be rejected"),
            Err(error) => error,
        };
        assert_eq!(error, "Codex base path must be a non-empty absolute path");
    }

    #[test]
    #[serial]
    fn targeted_session_metadata_rejects_a_rollout_outside_codex_home() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        fs::create_dir_all(codex_home.join("sessions")).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let outside = write_codex_rollout(
            tmp.path(),
            "rollout-outside.jsonl",
            "outside",
            "C:/Outside",
            "outside prompt",
        );

        let error = match load_session_metadata_by_path(outside.to_str().unwrap()) {
            Ok(_) => panic!("outside rollout should be rejected"),
            Err(error) => error,
        };
        assert!(error.contains("outside Codex session directories"));
    }

    #[test]
    #[serial]
    fn targeted_session_metadata_rejects_parent_directory_aliases() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout = write_codex_rollout(
            &sessions_dir,
            "rollout-parent-alias.jsonl",
            "parent-alias",
            "C:/Repo",
            "parent alias prompt",
        );
        let aliased = sessions_dir
            .join("..")
            .join("sessions")
            .join(rollout.file_name().unwrap());

        let error = match load_session_metadata_by_path(aliased.to_str().unwrap()) {
            Ok(_) => panic!("parent-directory alias should be rejected"),
            Err(error) => error,
        };
        assert!(error.contains("not an exact Codex rollout path"));
    }

    #[test]
    #[serial]
    fn targeted_session_metadata_rejects_dot_and_redundant_separator_aliases() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        let nested_dir = sessions_dir.join("2026");
        fs::create_dir_all(&nested_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout = write_codex_rollout(
            &nested_dir,
            "rollout-lexical-alias.jsonl",
            "lexical-alias",
            "C:/Repo",
            "lexical alias prompt",
        );
        let dot_alias = sessions_dir
            .join("2026")
            .join(".")
            .join(rollout.file_name().unwrap());
        let redundant_separator_alias = format!(
            "{}{}{}2026{}{}",
            sessions_dir.display(),
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR,
            rollout.file_name().unwrap().to_string_lossy()
        );

        for alias in [
            dot_alias.to_string_lossy().to_string(),
            redundant_separator_alias,
        ] {
            let error = match load_session_metadata_by_path(&alias) {
                Ok(_) => panic!("lexical alias should be rejected: {alias}"),
                Err(error) => error,
            };
            assert!(error.contains("not an exact Codex rollout path"));
        }
    }

    #[test]
    #[serial]
    fn targeted_session_metadata_rejects_an_outside_symlink_alias() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout = write_codex_rollout(
            &sessions_dir,
            "rollout-outside-alias.jsonl",
            "outside-alias",
            "C:/Repo",
            "outside alias prompt",
        );
        let alias = tmp.path().join("sessions-alias");
        if try_symlink_dir(&sessions_dir, &alias).is_err() {
            return;
        }
        let aliased = alias.join(rollout.file_name().unwrap());

        let error = match load_session_metadata_by_path(aliased.to_str().unwrap()) {
            Ok(_) => panic!("outside symlink alias should be rejected"),
            Err(error) => error,
        };
        assert!(error.contains("outside Codex session directories"));
    }

    #[test]
    #[serial]
    fn targeted_session_metadata_rejects_an_intermediate_symlink() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        let real_dir = sessions_dir.join("real");
        fs::create_dir_all(&real_dir).expect("real sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout = write_codex_rollout(
            &real_dir,
            "rollout-intermediate-alias.jsonl",
            "intermediate-alias",
            "C:/Repo",
            "intermediate alias prompt",
        );
        let alias = sessions_dir.join("alias");
        if try_symlink_dir(&real_dir, &alias).is_err() {
            return;
        }
        let aliased = alias.join(rollout.file_name().unwrap());

        let error = match load_session_metadata_by_path(aliased.to_str().unwrap()) {
            Ok(_) => panic!("intermediate symlink should be rejected"),
            Err(error) => error,
        };
        assert!(error.contains("symbolic link or reparse point"));
    }

    fn write_large_listing_fixture(path: &Path) {
        let mut bytes = br#"{"type":"event_msg","payload":{}}"#.to_vec();
        bytes.resize(MIN_LISTING_CHECKPOINT_BYTES, b' ');
        bytes.push(b'\n');
        fs::write(path, bytes).unwrap();
    }

    fn check_listing_scan(
        path: &Path,
        prior: Option<&CachedSessionInfo>,
        expect_full: bool,
    ) -> CachedSessionInfo {
        let fingerprint = session_info_fingerprint(path).unwrap();
        let before = SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst);
        let (info, append) = read_listing_cache_miss(path, Some(fingerprint), prior).unwrap();
        assert_eq!(
            SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst) - before,
            usize::from(expect_full),
        );
        let full = extract_session_info(path).unwrap();
        assert_eq!(info.file_path, full.file_path);
        assert_eq!(
            serde_json::to_value(&info).unwrap(),
            serde_json::to_value(full).unwrap()
        );
        let entry = CachedSessionInfo {
            fingerprint,
            info,
            append,
        };
        serde_json::from_slice(&serde_json::to_vec(&entry).unwrap()).unwrap()
    }

    #[test]
    #[serial]
    fn listing_checkpoint_applies_late_metadata_and_authored_summary_across_appends() {
        let tmp = TempDir::new().unwrap();
        let path = tmp
            .path()
            .join("rollout-2026-12-08T12-00-00-11111111-1111-4111-8111-111111111111.jsonl");
        write_large_listing_fixture(&path);
        append_rollout_lines(
            &path,
            &[
                json!({"type":"turn_context","payload":{"cwd":"early"}}),
                json!({"type":"response_item","timestamp":"one","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"fallback"}]}}),
            ],
        );
        let first = check_listing_scan(&path, None, true);
        let supports_checkpoint = fs::metadata(&path).unwrap().created().is_ok();
        assert_eq!(first.append.is_some(), supports_checkpoint);
        assert_eq!(first.info.summary.as_deref(), Some("fallback"));
        assert_eq!(first.info.cwd.as_deref(), Some("early"));
        append_rollout_lines(
            &path,
            &[
                json!({"type":"turn_context","payload":{"cwd":"later","model":"first-model"}}),
                json!({"type":"response_item","timestamp":"ignored","payload":{"type":"message","created_at":null}}),
            ],
        );
        let next = check_listing_scan(&path, Some(&first), !supports_checkpoint);
        assert_eq!(next.info.cwd.as_deref(), Some("later"));
        assert_eq!(next.info.last_message_time, "one");
        append_rollout_lines(
            &path,
            &[
                json!({"type":"session_meta","ordinal":41,"payload":{"id":"owner","cwd":"owner-project","source":"vscode","forked_from_id":"parent"}}),
                json!({"type":"event_msg","payload":{"type":"user_message","message":"authored"}}),
                json!({"type":"response_item","timestamp":"ignored","payload":{"type":"message","created_at":"two"}}),
                json!({"type":"response_item","payload":{"type":"function_call"}}),
                json!({"type":"response_item","payload":{"type":"function_call_output"}}),
            ],
        );
        let authored = check_listing_scan(&path, Some(&next), !supports_checkpoint);
        append_rollout_lines(
            &path,
            &[
                json!({"type":"session_meta","payload":{"id":"replayed","history_base":false}}),
                json!({"type":"turn_context","payload":{"cwd":"ignored","model":"ignored"}}),
                json!({"type":"event_msg","payload":{"type":"user_message","message":"later prompt"}}),
            ],
        );
        let last = check_listing_scan(&path, Some(&authored), !supports_checkpoint);
        assert_eq!(last.info.session_id, "owner");
        assert_eq!(last.info.summary.as_deref(), Some("authored"));
        assert_eq!(last.info.cwd.as_deref(), Some("owner-project"));
        assert_eq!(last.info.model.as_deref(), Some("first-model"));
        assert_eq!(last.info.last_message_time, "two");
        assert_eq!(last.info.message_count, 5);
        assert!(last.info.has_tool_use);
    }

    #[test]
    #[serial]
    fn listing_checkpoint_reparses_unverified_state_rewrites_truncations_and_partial_lines() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("rollout-changes.jsonl");
        write_large_listing_fixture(&path);
        let first = check_listing_scan(&path, None, true);
        append_rollout_lines(
            &path,
            &[json!({"type":"event_msg","payload":{"type":"user_message","message":"real"}})],
        );
        let mut damaged = first.clone();
        damaged.info.message_count += 7;
        check_listing_scan(&path, Some(&damaged), true);
        let mut legacy: Value = serde_json::to_value(&first).unwrap();
        legacy.as_object_mut().unwrap().remove("append");
        let legacy: CachedSessionInfo = serde_json::from_value(legacy).unwrap();
        check_listing_scan(&path, Some(&legacy), true);
        let mut replaced = first.clone();
        if let Some(checkpoint) = replaced.append.as_mut() {
            checkpoint.created = std::time::Duration::ZERO;
        }
        check_listing_scan(&path, Some(&replaced), true);
        let mut rewritten = fs::read(&path).unwrap();
        rewritten[MIN_LISTING_CHECKPOINT_BYTES / 2] = b'\t';
        fs::write(&path, &rewritten).unwrap();
        let current = check_listing_scan(&path, Some(&first), true);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(br#"{"type":"response_item","payload":{"type":"mess"#)
            .unwrap();
        let partial = check_listing_scan(&path, Some(&current), true);
        assert!(partial.append.is_none());
        file.write_all(b"age\"}}\n").unwrap();
        drop(file);
        let completed = check_listing_scan(&path, Some(&partial), true);
        assert_eq!(completed.info.message_count, 1);
        fs::write(&path, b"{}\n").unwrap();
        assert!(check_listing_scan(&path, Some(&completed), true)
            .append
            .is_none());
        let compressed = path.with_extension("jsonl.zst");
        fs::write(
            &compressed,
            zstd::encode_all(rewritten.as_slice(), 1).unwrap(),
        )
        .unwrap();
        assert!(check_listing_scan(&compressed, Some(&first), true)
            .append
            .is_none());
    }

    #[test]
    #[serial]
    fn all_session_metadata_cache_reuses_stable_rollouts_and_refreshes_changes() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("08")
            .join("07");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let alpha = write_codex_rollout(
            &sessions_dir,
            "rollout-alpha.jsonl",
            "alpha",
            "C:/Repo",
            "alpha prompt",
        );
        let beta = write_codex_rollout(
            &sessions_dir,
            "rollout-beta.jsonl",
            "beta",
            "C:/Other",
            "beta prompt",
        );
        SESSION_INFO_PARSE_COUNT.store(0, Ordering::SeqCst);

        let cold = load_all_sessions().expect("cold listing should succeed");
        assert_eq!(cold.len(), 2);
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 2);
        assert!(metadata_cache_path(&codex_home).is_file());

        let warm = load_all_sessions().expect("warm listing should succeed");
        assert_eq!(warm.len(), 2);
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 2);

        append_rollout_lines(
            &alpha,
            &[json!({
                "timestamp": "2026-08-07T10:00:01Z",
                "type": "response_item",
                "payload": { "type": "function_call", "name": "shell", "arguments": "{}" }
            })],
        );
        let changed = load_all_sessions().expect("changed listing should succeed");
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 3);
        let alpha_row = changed
            .iter()
            .find(|row| row.session.actual_session_id == "alpha")
            .expect("changed alpha row should remain listed");
        assert_eq!(alpha_row.session.message_count, 2);
        assert!(alpha_row.session.has_tool_use);

        fs::remove_file(beta).expect("beta rollout should be removed");
        let after_delete = load_all_sessions().expect("listing after delete should succeed");
        assert_eq!(after_delete.len(), 1);
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 3);
        let cache: CodexSessionMetadataCache = serde_json::from_slice(
            &fs::read(metadata_cache_path(&codex_home)).expect("cache should be readable"),
        )
        .expect("cache should deserialize");
        assert_eq!(cache.entries.len(), 1);

        let archived_dir = codex_home.join("archived_sessions");
        fs::create_dir_all(&archived_dir).expect("archive dir should be created");
        let archived_alpha = archived_dir.join("rollout-alpha.jsonl");
        fs::rename(alpha, &archived_alpha).expect("alpha should move to archive root");
        assert!(load_session_metadata_by_path(
            sessions_dir.join("rollout-alpha.jsonl").to_str().unwrap()
        )
        .expect("old active path should be a clean miss")
        .is_none());
        let targeted_archive = load_session_metadata_by_path(archived_alpha.to_str().unwrap())
            .expect("archived target should load")
            .expect("archived target should remain listed");
        assert!(targeted_archive.is_archived);
        let after_archive = load_all_sessions().expect("archived listing should succeed");
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 4);
        assert_eq!(after_archive.len(), 1);
        assert!(after_archive[0].is_archived);
        assert_eq!(
            after_archive[0].session.file_path,
            archived_alpha.to_string_lossy()
        );
        let cache: CodexSessionMetadataCache = serde_json::from_slice(
            &fs::read(metadata_cache_path(&codex_home)).expect("cache should be readable"),
        )
        .expect("cache should deserialize");
        assert_eq!(cache.entries.len(), 1);
        assert!(cache
            .entries
            .keys()
            .all(|key| key.starts_with("archived_sessions/")));
    }

    #[test]
    #[serial]
    fn targeted_session_metadata_refreshes_only_its_rollout_and_preserves_the_cache() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let alpha = write_codex_rollout(
            &sessions_dir,
            "rollout-alpha.jsonl",
            "alpha",
            "C:/Repo",
            "alpha prompt",
        );
        write_codex_rollout(
            &sessions_dir,
            "rollout-beta.jsonl",
            "beta",
            "C:/Other",
            "beta prompt",
        );
        SESSION_INFO_PARSE_COUNT.store(0, Ordering::SeqCst);

        assert_eq!(load_all_sessions().unwrap().len(), 2);
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 2);
        append_rollout_lines(
            &alpha,
            &[json!({
                "timestamp": "2026-08-07T10:00:01Z",
                "type": "response_item",
                "payload": { "type": "function_call", "name": "shell", "arguments": "{}" }
            })],
        );

        let targeted = load_session_metadata_by_path(alpha.to_str().unwrap())
            .expect("targeted metadata should load")
            .expect("targeted session should remain listed");
        assert_eq!(targeted.session.actual_session_id, "alpha");
        assert_eq!(targeted.session.message_count, 2);
        assert!(targeted.session.has_tool_use);
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 3);

        let cache: CodexSessionMetadataCache = serde_json::from_slice(
            &fs::read(metadata_cache_path(&codex_home)).expect("cache should be readable"),
        )
        .expect("cache should deserialize");
        assert_eq!(cache.entries.len(), 2);

        assert_eq!(load_all_sessions().unwrap().len(), 2);
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 3);
    }

    #[test]
    #[serial]
    fn targeted_session_metadata_by_native_id_parses_only_the_selected_rollout() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("09")
            .join("28");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let target_id = "01a0bb2f-24a5-7712-8e2d-dbf43a5057d6";
        let other_id = "01a0903e-6b82-7df3-8892-5e67623a4b9c";
        write_codex_rollout(
            &sessions_dir,
            &format!("rollout-2026-09-28T10-00-00-{target_id}.jsonl"),
            target_id,
            "C:/Repo",
            "target prompt",
        );
        write_codex_rollout(
            &sessions_dir,
            &format!("rollout-2026-09-28T09-00-00-{other_id}.jsonl"),
            other_id,
            "C:/Other",
            "other prompt",
        );
        SESSION_INFO_PARSE_COUNT.store(0, Ordering::SeqCst);

        let targeted = load_session_metadata_by_id(target_id)
            .expect("targeted metadata should load")
            .expect("targeted session should remain listed");

        assert_eq!(targeted.session.actual_session_id, target_id);
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 1);
        assert!(load_session_metadata_by_id("not-a-canonical-id")
            .expect("noncanonical ids should be clean misses")
            .is_none());
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 1);
    }

    #[test]
    #[serial]
    fn targeted_session_metadata_preserves_legacy_duplicate_ambiguity() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let session_id = "01a0bb2f-24a5-7712-8e2d-dbf43a5057d6";
        for timestamp in ["10-00-00", "11-00-00"] {
            write_codex_rollout(
                &sessions_dir,
                &format!("rollout-2026-09-28T{timestamp}-{session_id}.jsonl"),
                session_id,
                "C:/Repo",
                "duplicate prompt",
            );
        }
        SESSION_INFO_PARSE_COUNT.store(0, Ordering::SeqCst);

        let error = match load_session_metadata_by_id(session_id) {
            Err(error) => error,
            Ok(_) => panic!("duplicate legacy rows should remain ambiguous"),
        };

        assert!(error.contains("ambiguous"));
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 0);
    }

    #[test]
    #[serial]
    fn targeted_subagent_relations_read_headers_without_parsing_unrelated_rollouts() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("09")
            .join("28");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let parent_id = "01a0bb2f-24a5-7712-8e2d-dbf43a5057d6";
        let child_id = "01a0bb2f-24a5-7712-8e2d-dbf43a5057d7";
        let grandchild_id = "01a0bb2f-24a5-7712-8e2d-dbf43a5057d8";
        let unrelated_id = "01a0903e-6b82-7df3-8892-5e67623a4b9c";
        let write = |id: &str, parent: Option<&str>, agent_path: &str| {
            let source = parent.map(|parent| {
                json!({
                    "subagent": {
                        "thread_spawn": {
                            "parent_thread_id": parent,
                            "agent_path": agent_path,
                            "agent_nickname": "worker"
                        }
                    }
                })
            });
            write_rollout_lines(
                &sessions_dir,
                &format!("rollout-2026-09-28T10-00-00-{id}.jsonl"),
                &[json!({
                    "timestamp": "2026-09-28T10:00:00Z",
                    "type": "session_meta",
                    "payload": { "id": id, "cwd": "C:/Repo", "source": source }
                })],
            )
        };
        write(parent_id, None, "/root");
        let child_path = write(child_id, Some(parent_id), "/root/child");
        write(grandchild_id, Some(child_id), "/root/child/grandchild");
        write(unrelated_id, None, "/unrelated");
        SESSION_INFO_PARSE_COUNT.store(0, Ordering::SeqCst);

        let relations =
            load_session_subagent_relations(parent_id).expect("targeted relations should load");

        assert_eq!(
            relations
                .iter()
                .map(|relation| relation.actual_session_id.as_str())
                .collect::<Vec<_>>(),
            vec![child_id, grandchild_id]
        );
        assert_eq!(relations[0].file_path, child_path.to_string_lossy());
        assert_eq!(
            relations[0]
                .subagent_provenance
                .parent_session_id
                .as_deref(),
            Some(parent_id)
        );
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 0);
    }

    #[test]
    #[serial]
    fn targeted_session_metadata_cache_merges_concurrent_entries() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let alpha = write_codex_rollout(
            &sessions_dir,
            "rollout-alpha.jsonl",
            "alpha",
            "C:/Repo",
            "alpha prompt",
        );
        let beta = write_codex_rollout(
            &sessions_dir,
            "rollout-beta.jsonl",
            "beta",
            "C:/Other",
            "beta prompt",
        );
        let barrier = Arc::new(Barrier::new(2));
        let threads = [alpha, beta].map(|rollout| {
            let base_path = codex_home.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let key = session_metadata_cache_key(&base_path, &rollout)
                    .expect("rollout should have a cache key");
                let entry = CachedSessionInfo {
                    fingerprint: session_info_fingerprint(&rollout)
                        .expect("rollout should have a fingerprint"),
                    info: extract_session_info(&rollout).expect("rollout should parse"),
                    append: None,
                };
                barrier.wait();
                merge_session_metadata_cache_entry(&base_path, &rollout, key, entry);
            })
        });
        for thread in threads {
            thread.join().expect("cache merge thread should finish");
        }

        let cache = load_session_metadata_cache(&codex_home);
        assert_eq!(cache.version, SESSION_METADATA_CACHE_VERSION);
        assert_eq!(cache.entries.len(), 2);
        assert!(cache.entries.contains_key("sessions/rollout-alpha.jsonl"));
        assert!(cache.entries.contains_key("sessions/rollout-beta.jsonl"));
    }

    #[test]
    #[serial]
    fn targeted_session_metadata_keeps_native_titles_live() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout = write_codex_rollout(
            &sessions_dir,
            "rollout-title.jsonl",
            "title-session",
            "C:/Repo",
            "Original prompt",
        );
        SESSION_INFO_PARSE_COUNT.store(0, Ordering::SeqCst);

        let cold = load_all_sessions().expect("cold listing should succeed");
        assert_eq!(cold[0].session.summary.as_deref(), Some("Original prompt"));
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 1);

        create_codex_state_db(
            &codex_home,
            &[("title-session", "Renamed title", "Original prompt")],
        );
        write_session_index(
            &codex_home,
            &[
                json!({"id":"title-session","thread_name":"Original prompt"}),
                json!({"id":"title-session","thread_name":"Renamed title"}),
            ],
        );
        let warm = load_session_metadata_by_path(rollout.to_str().unwrap())
            .expect("targeted metadata should load")
            .expect("targeted session should remain listed");
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(warm.session.summary.as_deref(), Some("Renamed title"));
        assert!(warm.session.is_renamed);
    }

    #[test]
    #[serial]
    fn all_session_listing_preserves_recorded_path_casing() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        write_codex_rollout(
            &sessions_dir,
            "rollout-upper.jsonl",
            "upper",
            "E:/Work/Repo",
            "upper prompt",
        );
        write_codex_rollout(
            &sessions_dir,
            "rollout-lower.jsonl",
            "lower",
            "e:/Work/Repo",
            "lower prompt",
        );

        let rows = load_all_sessions().expect("listing should succeed");
        let paths: std::collections::HashSet<&str> =
            rows.iter().map(|row| row.project_path.as_str()).collect();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains("E:/Work/Repo"));
        assert!(paths.contains("e:/Work/Repo"));
    }

    #[test]
    #[serial]
    fn all_session_listing_matches_legacy_project_loading() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let active_dir = codex_home.join("sessions");
        let archived_dir = codex_home.join("archived_sessions");
        fs::create_dir_all(&active_dir).expect("active dir should be created");
        fs::create_dir_all(&archived_dir).expect("archive dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        write_codex_rollout(
            &active_dir,
            "rollout-upper.jsonl",
            "upper",
            "E:/Work/Repo",
            "upper prompt",
        );
        write_codex_rollout(
            &active_dir,
            "rollout-lower.jsonl",
            "lower",
            "e:/Work/Repo",
            "lower prompt",
        );
        write_codex_rollout(
            &archived_dir,
            "rollout-archived.jsonl",
            "archived",
            "E:/Work/Other",
            "archived prompt",
        );
        create_codex_state_db(
            &codex_home,
            &[("upper", "Current upper title", "upper prompt")],
        );

        let mut legacy = std::collections::BTreeMap::new();
        for project in scan_projects().expect("legacy project scan should succeed") {
            for session in
                load_sessions(&project.path, false).expect("legacy project load should succeed")
            {
                let is_archived = is_archived_session_path(Path::new(&session.file_path));
                legacy.insert(
                    session.file_path.clone(),
                    json!({
                        "session": session,
                        "project_path": project.actual_path.clone(),
                        "is_archived": is_archived,
                    }),
                );
            }
        }

        let current = load_all_sessions().expect("one-pass listing should succeed");
        let current: std::collections::BTreeMap<String, Value> = current
            .into_iter()
            .map(|listed| {
                (
                    listed.session.file_path.clone(),
                    json!({
                        "session": listed.session,
                        "project_path": listed.project_path,
                        "is_archived": listed.is_archived,
                    }),
                )
            })
            .collect();
        assert_eq!(current, legacy);
    }

    #[test]
    #[serial]
    fn all_session_metadata_cache_recovers_from_corruption_and_stale_versions() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        write_codex_rollout(
            &sessions_dir,
            "rollout-cache-recovery.jsonl",
            "cache-recovery",
            "C:/Repo",
            "cache recovery",
        );
        SESSION_INFO_PARSE_COUNT.store(0, Ordering::SeqCst);

        load_all_sessions().expect("cold listing should seed cache");
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 1);
        fs::write(metadata_cache_path(&codex_home), b"{invalid")
            .expect("corrupt cache should be written");
        load_all_sessions().expect("corrupt cache should fall back to parsing");
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 2);

        let mut stale: CodexSessionMetadataCache = serde_json::from_slice(
            &fs::read(metadata_cache_path(&codex_home)).expect("repaired cache should be readable"),
        )
        .expect("repaired cache should deserialize");
        stale.version = SESSION_METADATA_CACHE_VERSION + 1;
        fs::write(
            metadata_cache_path(&codex_home),
            serde_json::to_vec(&stale).expect("stale cache should serialize"),
        )
        .expect("stale cache should be written");
        load_all_sessions().expect("stale cache should fall back to parsing");
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 3);
    }

    #[test]
    #[serial]
    fn all_session_metadata_cache_replaces_compressed_entry_with_plain_twin() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let lines = [
            session_meta_line_with("2026-08-07T10:00:00Z", "cached-zst", "C:/Repo"),
            user_message_line("2026-08-07T10:00:01Z", "compressed prompt"),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let zst_path = sessions_dir.join("rollout-cached.jsonl.zst");
        fs::write(
            &zst_path,
            zstd::encode_all(body.as_bytes(), 3).expect("fixture should compress"),
        )
        .expect("compressed rollout should be written");
        SESSION_INFO_PARSE_COUNT.store(0, Ordering::SeqCst);

        let compressed = load_all_sessions().expect("compressed listing should succeed");
        assert_eq!(compressed.len(), 1);
        assert!(compressed[0].session.file_path.ends_with(".jsonl.zst"));
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 1);

        let plain_path = zst_path.with_extension("");
        fs::write(&plain_path, format!("{body}\n")).expect("plain twin should be written");
        assert!(load_session_metadata_by_path(zst_path.to_str().unwrap())
            .expect("suppressed compressed twin should be a clean miss")
            .is_none());
        let targeted_plain = load_session_metadata_by_path(plain_path.to_str().unwrap())
            .expect("plain twin target should load")
            .expect("plain twin should remain listed");
        assert_eq!(targeted_plain.session.actual_session_id, "cached-zst");
        let plain = load_all_sessions().expect("plain-twin listing should succeed");
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].session.file_path, plain_path.to_string_lossy());
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 2);
        let cache: CodexSessionMetadataCache = serde_json::from_slice(
            &fs::read(metadata_cache_path(&codex_home)).expect("cache should be readable"),
        )
        .expect("cache should deserialize");
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.entries.keys().all(|key| Path::new(key)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"))));
    }

    fn snapshot_fixture_prefix(session_id: &str) -> Vec<Value> {
        vec![
            json!({
                "timestamp": "2026-07-29T10:00:00Z",
                "type": "session_meta",
                "payload": { "id": session_id, "cwd": "C:/repo", "source": "cli" }
            }),
            json!({
                "timestamp": "2026-07-29T10:00:01Z",
                "type": "turn_context",
                "payload": { "model": "gpt-test", "effort": "high" }
            }),
            json!({
                "timestamp": "2026-07-29T10:00:02Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "first prompt" }]
                }
            }),
            json!({
                "timestamp": "2026-07-29T10:00:03Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": "first prompt" }
            }),
            json!({
                "timestamp": "2026-07-29T10:00:04Z",
                "type": "event_msg",
                "payload": {
                    "type": "task_started",
                    "turn_id": "turn-1",
                    "model_context_window": 128000,
                    "collaboration_mode_kind": "default"
                }
            }),
            json!({
                "timestamp": "2026-07-29T10:00:05Z",
                "type": "response_item",
                "payload": {
                    "id": "assistant-1",
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "first answer" }]
                }
            }),
            json!({
                "timestamp": "2026-07-29T10:00:06Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": {
                            "input_tokens": 20,
                            "output_tokens": 5,
                            "cached_input_tokens": 3,
                            "reasoning_output_tokens": 2
                        }
                    }
                }
            }),
            json!({
                "timestamp": "2026-07-29T10:00:07Z",
                "type": "event_msg",
                "payload": {
                    "type": "task_complete",
                    "turn_id": "turn-1",
                    "duration_ms": 100,
                    "time_to_first_token_ms": 10
                }
            }),
        ]
    }

    fn async_question_call() -> Value {
        json!({"timestamp":"2026-07-29T10:00:05Z","type":"response_item","payload":{
            "type":"function_call","name":"request_user_input_async","call_id":"question-1",
            "arguments":json!({"questions":[{"title":"Which receiver?"},{"title":"Which format?","options":["JSON","Text"]}]}).to_string()
        }})
    }

    fn async_question_reply() -> String {
        format!(
            "<send_user_message_question_reply>\n{}\n</send_user_message_question_reply>",
            json!([
                {"questionItemId":"[\"request_user_input_async\",\"question-1\",0]","question":"Which receiver?","answer":"Use mine.\nKeep this exact."},
                {"questionItemId":"[\"request_user_input_async\",\"question-1\",1]","question":"Which format?","answer":"JSON"}
            ])
        )
    }

    #[test]
    #[serial]
    fn async_agent_delivery_survives_fresh_and_incremental_reads_in_source_order() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", tmp.path());
        let path = write_snapshot_fixture(&sessions, "async-delivery");
        let answer = "What do you recommend?";
        let recommendation = "  Use partial redraw.\n\nKeep this exact.  ";
        let update = "The automatic selector now handles silence.";
        let timestamp = "2026-12-10T09:00:02Z";
        append_rollout_lines(
            &path,
            &[
                json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}),
                json!({"type":"event_msg","payload":{"type":"user_message","message":answer}}),
                json!({"type":"response_item","payload":{"type":"function_call","name":"send_message_to_user_async","call_id":"send-1","arguments":json!({"message":recommendation}).to_string()}}),
            ],
        );
        let path_text = path.to_string_lossy();
        let SessionSnapshotLoad::Full {
            mut messages,
            cursor: Some(mut cursor),
            ..
        } = load_session_snapshot(&path_text, None).unwrap()
        else {
            panic!("expected a full seed with the send still pending")
        };
        let visible_text = |messages: &[ClaudeMessage]| -> Vec<String> {
            messages
                .iter()
                .filter_map(|message| {
                    message.content.as_ref()?[0]["text"]
                        .as_str()
                        .map(str::to_owned)
                })
                .collect()
        };
        let initial = visible_text(&messages);
        assert_eq!(initial.last().map(String::as_str), Some(answer));
        assert!(!initial.iter().any(|text| text == recommendation));

        let mut refresh = |messages: &mut Vec<ClaudeMessage>| {
            let SessionSnapshotLoad::Replace {
                replace_from,
                messages: suffix,
                cursor: next,
                ..
            } = load_session_snapshot(&path_text, Some(&cursor)).unwrap()
            else {
                panic!("expected an incremental active-turn refresh")
            };
            messages.truncate(replace_from);
            messages.extend(suffix);
            cursor = next;
            assert_snapshot_matches_fresh(messages, &path);
        };
        append_rollout_lines(
            &path,
            &[
                json!({"timestamp":timestamp,"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-2","item":{"type":"AgentMessage","id":"item-44","phase":"final_answer","delivery":"async","content":[{"type":"Text","text":recommendation}]}}}),
            ],
        );
        refresh(&mut messages);
        let mut expected = initial;
        expected.push(recommendation.into());
        assert_eq!(visible_text(&messages), expected);
        let delivered = messages.last().unwrap();
        assert_eq!(delivered.message_type, "assistant");
        assert_eq!(delivered.timestamp, timestamp);
        assert_eq!(delivered.model.as_deref(), Some("gpt-test"));
        assert_eq!(delivered.data.as_ref().unwrap()["providerTurnId"], "turn-2");

        append_rollout_lines(
            &path,
            &[
                json!({"timestamp":timestamp,"type":"event_msg","payload":{"type":"agent_message","delivery":"async","phase":"final_answer","message":recommendation}}),
            ],
        );
        refresh(&mut messages);
        assert_eq!(visible_text(&messages), expected);

        append_rollout_lines(
            &path,
            &[
                json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"send-1","output":"{\"accepted\":true}"}}),
                json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":34,"output_tokens":12}}}}),
                json!({"type":"event_msg","payload":{"type":"agent_message","phase":"commentary","message":update}}),
                json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":update}]}}),
            ],
        );
        refresh(&mut messages);
        expected.push(update.into());
        assert_eq!(visible_text(&messages), expected);
        let send = messages
            .iter()
            .find(|message| {
                message.content.as_ref().is_some_and(|blocks| {
                    blocks[0]["id"] == "send-1" && blocks[1]["tool_use_id"] == "send-1"
                })
            })
            .unwrap();
        assert_eq!(send.usage.as_ref().unwrap().output_tokens, Some(7));
    }

    #[test]
    fn async_agent_delivery_pairs_native_carriers_without_collapsing_distinct_items() {
        let tmp = TempDir::new().unwrap();
        let timestamp = "2026-12-10T05:30:00.703Z";
        let flat = json!({"timestamp":timestamp,"type":"event_msg","payload":{"type":"agent_message","delivery":"async","message":"Again"}});
        let completed = |id: &str, content: Value| json!({"timestamp":timestamp,"type":"event_msg","payload":{"type":"item_completed","turn_id":"one","item":{"type":"AgentMessage","id":id,"phase":"final_answer","delivery":"async","content":content}}});
        let text = json!([{"type":"Text","text":"Again"}]);
        let questions = json!([{"title":"Which receiver?"},{"title":"Which format?","options":["JSON","Text"]}]);
        let mut question = completed(
            "question",
            json!([{"type":"Text","text":"Which receiver?\n\nWhich format?\n- JSON\n- Text"}]),
        );
        question["payload"]["item"]["questions"] = questions;
        let mut extra_prose = question.clone();
        extra_prose["payload"]["item"]["content"][0]["text"] =
            json!("Choose a format after the receiver replies.");
        let mut ordinary = completed("ordinary", text.clone());
        ordinary["payload"]["item"]
            .as_object_mut()
            .unwrap()
            .remove("delivery");
        let mut different_time = completed("another-instant", text.clone());
        different_time["timestamp"] = json!("2026-12-10T05:30:00.704Z");
        let lines = [
            json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"one"}}),
            async_question_call(),
            question,
            ordinary,
            completed("invalid", json!([{"type":"Text","text":42}])),
            completed("not-text", json!([{"type":"Image","text":"unrelated"}])),
            completed("blank", json!([{"type":"Text","text":" \n"}])),
            flat.clone(),
            completed("first", text.clone()),
            completed("second", text),
            flat.clone(),
            flat,
            different_time,
            completed(
                "blocks",
                json!([{"type":"Text","text":"  first\n"},{"type":"Text","text":"second  "}]),
            ),
            async_question_call(),
            extra_prose,
        ];
        let path = write_rollout_lines(tmp.path(), "async-mixed.jsonl", &lines);
        let messages = parse_rollout_file(&path).unwrap();
        let deliveries: Vec<_> = messages
            .iter()
            .filter(|m| m.subtype.as_deref() == Some(ASYNC_DELIVERY_SUBTYPE))
            .collect();
        assert_eq!(deliveries.len(), 6);
        for m in &deliveries[..4] {
            assert_eq!(m.content.as_ref().unwrap()[0]["text"], "Again");
        }
        assert_eq!(
            deliveries[4].content,
            Some(json!([{"type":"text","text":"  first\n"},{"type":"text","text":"second  "}]))
        );
        assert_eq!(
            deliveries[5].content.as_ref().unwrap()[0]["text"],
            "Choose a format after the receiver replies."
        );
        assert!(messages.iter().any(|m| m
            .tool_use
            .as_ref()
            .is_some_and(|tool| tool["name"] == "request_user_input_async")));
    }

    #[test]
    fn async_agent_delivery_requires_native_text_and_keeps_distinct_deliveries() {
        let tmp = TempDir::new().unwrap();
        let lines = [
            json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"one"}}),
            json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"two"}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"send_message_to_user_async","call_id":"attempt","arguments":"{\"message\":\"not delivered\"}"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"attempt","output":"{\"accepted\":true}"}}),
            json!({"type":"event_msg","payload":{"type":"agent_message","phase":"final_answer","message":"ordinary echo"}}),
            json!({"type":"event_msg","payload":{"type":"agent_message","delivery":"other","message":"unknown delivery"}}),
            json!({"type":"event_msg","payload":{"type":"agent_message","delivery":"async","message":{"text":"malformed"}}}),
            json!({"type":"event_msg","payload":{"type":"agent_message","delivery":"async","message":"  \n"}}),
            json!({"type":"event_msg","payload":{"type":"agent_message","delivery":"async","message":"Again"}}),
            json!({"type":"event_msg","payload":{"type":"agent_message","delivery":"async","message":"Again","turn_id":"one"}}),
        ];
        let path = write_rollout_lines(tmp.path(), "async-deliveries.jsonl", &lines);
        let messages = parse_rollout_file(&path).unwrap();
        let text: Vec<_> = messages
            .iter()
            .filter(|message| {
                message
                    .content
                    .as_ref()
                    .is_some_and(|content| content[0]["text"].is_string())
            })
            .collect();
        assert_eq!(text.len(), 2);
        assert!(text
            .iter()
            .all(|m| m.content.as_ref().unwrap()[0]["text"] == "Again"));
        assert_ne!(text[0].uuid, text[1].uuid);
        assert!(text[0]
            .data
            .as_ref()
            .and_then(|d| d.get("providerTurnId"))
            .is_none());
        assert_eq!(text[1].data.as_ref().unwrap()["providerTurnId"], "one");
    }

    #[test]
    fn async_question_reply_preserves_authorship_and_raw_content() {
        let tmp = TempDir::new().unwrap();
        let reply = async_question_reply();
        let mut lines = snapshot_fixture_prefix("async-question");
        let task_started = lines.remove(4);
        lines.insert(2, task_started);
        lines.insert(5, async_question_call());
        lines.insert(6, user_message_line("2026-07-29T10:00:05Z", &reply));
        lines.insert(7, json!({"timestamp":"2026-07-29T10:00:06Z","type":"event_msg","payload":{"type":"user_message","message":reply}}));
        let path = write_rollout_lines(tmp.path(), "async-question.jsonl", &lines);
        let messages = parse_rollout_file(&path).unwrap();
        let answer = messages
            .iter()
            .find(|message| message.subtype.as_deref() == Some(STEER_SUBTYPE))
            .unwrap();
        assert_eq!(answer.timestamp, "2026-07-29T10:00:05Z");
        assert_eq!(answer.content.as_ref().unwrap()[0]["text"], reply);
        assert_eq!(
            answer.data.as_ref().unwrap()["questionReply"],
            json!({
                "toolName":"request_user_input_async","replies":[
                    {"toolCallId":"question-1","questionIndex":0,"question":"Which receiver?","answer":"Use mine.\nKeep this exact."},
                    {"toolCallId":"question-1","questionIndex":1,"question":"Which format?","answer":"JSON"}
                ]
            })
        );
    }

    #[test]
    fn async_question_reply_accepts_outer_whitespace_without_changing_content() {
        let tmp = TempDir::new().unwrap();
        let reply = async_question_reply();
        for (name, prefix, suffix) in [
            ("lf", "", "\n"),
            ("crlf", "", "\r\n"),
            ("surrounding", " \t\r\n", "\r\n\t "),
        ] {
            for paginated in [false, true] {
                let text = format!("{prefix}{reply}{suffix}");
                let mut lines = snapshot_fixture_prefix(name);
                let task_started = lines.remove(4);
                lines.insert(2, task_started);
                lines.insert(5, async_question_call());
                lines.insert(6, user_message_line("2026-07-29T10:00:05Z", &text));
                let event = if paginated {
                    json!({"timestamp":"2026-07-29T10:00:06Z","type":"event_msg","payload":{
                        "type":"item_completed","turn_id":"turn-1","item":{
                            "type":"UserMessage","id":"reply-item","client_id":"reply-client",
                            "content":[{"type":"text","text":text}]
                        }
                    }})
                } else {
                    json!({"timestamp":"2026-07-29T10:00:06Z","type":"event_msg","payload":{
                        "type":"user_message","message":text
                    }})
                };
                lines.insert(7, event);
                let path =
                    write_rollout_lines(tmp.path(), &format!("{name}-{paginated}.jsonl"), &lines);
                let messages = parse_rollout_file(&path).unwrap();
                let answer = messages
                    .iter()
                    .find(|message| message.subtype.as_deref() == Some(STEER_SUBTYPE))
                    .unwrap();
                assert_eq!(answer.timestamp, "2026-07-29T10:00:05Z");
                assert_eq!(answer.content.as_ref().unwrap()[0]["text"], text);
                assert_eq!(
                    answer.data.as_ref().unwrap()["questionReply"],
                    json!({
                        "toolName":"request_user_input_async","replies":[
                            {"toolCallId":"question-1","questionIndex":0,"question":"Which receiver?","answer":"Use mine.\nKeep this exact."},
                            {"toolCallId":"question-1","questionIndex":1,"question":"Which format?","answer":"JSON"}
                        ]
                    }),
                    "{name}, paginated={paginated}"
                );
            }
        }
    }

    #[test]
    fn async_question_reply_rejects_unproven_or_partial_carriers() {
        let tmp = TempDir::new().unwrap();
        let reply = async_question_reply();
        for (name, text, duplicate_call, mixed_content) in [
            (
                "unknown-call",
                reply.replace("question-1", "unknown"),
                false,
                false,
            ),
            (
                "wrong-title",
                reply.replace("Which receiver?", "Different question"),
                false,
                false,
            ),
            ("bad-index", reply.replace(",0]", ",9]"), false, false),
            (
                "wrong-tool",
                reply.replace("request_user_input_async", "request_user_input"),
                false,
                false,
            ),
            (
                "duplicate-reply",
                reply
                    .replace(",1]", ",0]")
                    .replace("Which format?", "Which receiver?"),
                false,
                false,
            ),
            (
                "quoted",
                format!("Here is the carrier: {reply}"),
                false,
                false,
            ),
            ("trailing", format!("{reply}\nMore text"), false, false),
            (
                "surrounded-quoted",
                format!("\nHere is the carrier: {reply}\n"),
                false,
                false,
            ),
            (
                "surrounded-trailing",
                format!("\n{reply}\nMore text\n"),
                false,
                false,
            ),
            (
                "malformed",
                reply.replace("\"answer\":\"JSON\"", "\"answer\":42"),
                false,
                false,
            ),
            ("duplicate-call", reply.clone(), true, false),
            ("mixed-content", reply.clone(), false, true),
            ("dropped-content", reply.clone(), false, true),
            ("missing-call", reply.clone(), false, false),
            ("wrong-call-name", reply.clone(), false, false),
            ("bad-call-input", reply.clone(), false, false),
        ] {
            let mut lines = snapshot_fixture_prefix(name);
            let mut call = async_question_call();
            if name == "wrong-call-name" {
                call["payload"]["name"] = json!("request_user_input");
            }
            if name == "bad-call-input" {
                call["payload"]["arguments"] =
                    json!("{\"questions\":[{\"title\":\"Which receiver?\",\"options\":42}]}");
            }
            if name != "missing-call" {
                lines.push(call);
            }
            if duplicate_call {
                lines.push(async_question_call());
            }
            let mut raw = user_message_line("2026-07-29T10:01:00Z", &text);
            if mixed_content {
                raw["payload"]["content"].as_array_mut().unwrap().push(
                    if name == "dropped-content" {
                        json!({"type":"unknown_content","payload":"do not discard"})
                    } else {
                        json!({"type":"input_image","image_url":"https://example.test/image.png"})
                    },
                );
            }
            lines.push(raw);
            lines.push(json!({"timestamp":"2026-07-29T10:01:01Z","type":"event_msg","payload":{"type":"user_message","message":text}}));
            let path = write_rollout_lines(tmp.path(), &format!("{name}.jsonl"), &lines);
            let messages = parse_rollout_file(&path).unwrap();
            assert!(
                messages.iter().all(|message| message
                    .data
                    .as_ref()
                    .and_then(|data| data.get("questionReply"))
                    .is_none()),
                "{name}"
            );
        }
    }

    #[test]
    #[serial]
    fn async_question_reply_snapshot_replays_prior_question_calls() {
        let tmp = TempDir::new().unwrap();
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let mut lines = snapshot_fixture_prefix("async-snapshot");
        lines.insert(5, async_question_call());
        let path = write_rollout_lines(
            &sessions_dir,
            "rollout-2026-07-29T10-00-00-async-snapshot.jsonl",
            &lines,
        );
        let path_text = path.to_string_lossy();
        let cursor = match load_session_snapshot(&path_text, None).unwrap() {
            SessionSnapshotLoad::Full {
                cursor: Some(cursor),
                ..
            } => cursor,
            _ => panic!("expected initial cursor"),
        };
        append_rollout_lines(
            &path,
            &[
                json!({"timestamp":"2026-07-29T10:01:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}),
                json!({"timestamp":"2026-07-29T10:01:01Z","type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-2","item":{"type":"UserMessage","id":"reply-item","content":[{"type":"text","text":format!("{}\n", async_question_reply())}]}}}),
            ],
        );
        let (messages, mut cursor) = match load_session_snapshot(&path_text, Some(&cursor)).unwrap()
        {
            SessionSnapshotLoad::Full {
                reason,
                messages,
                cursor: Some(cursor),
                ..
            } => {
                assert_eq!(reason, "unsafe-backward-reference");
                (messages, cursor)
            }
            _ => panic!("a delayed reply must revalidate its preceding call"),
        };
        assert_snapshot_matches_fresh(&messages, &path);
        let answer = messages
            .iter()
            .find(|message| message.uuid == "reply-item")
            .unwrap();
        assert_eq!(answer.subtype.as_deref(), Some(AUTHORED_USER_SUBTYPE));
        assert_eq!(
            answer.data.as_ref().unwrap()["questionReply"]["replies"][0]["toolCallId"],
            "question-1"
        );
        let mut projected = messages;
        for index in 0..2 {
            append_rollout_lines(
                &path,
                &[
                    json!({"timestamp":"2026-07-29T10:01:02Z","type":"response_item","payload":{"type":"message","role":"assistant","id":format!("active-{index}"),"content":[{"type":"output_text","text":format!("active answer {index}")}]}}),
                ],
            );
            match load_session_snapshot(&path_text, Some(&cursor)).unwrap() {
                SessionSnapshotLoad::Replace {
                    replace_from,
                    messages,
                    cursor: next,
                    ..
                } => {
                    projected.truncate(replace_from);
                    projected.extend(messages);
                    cursor = next;
                }
                _ => panic!("an accepted reply must not force another full active-task replay"),
            }
            assert_snapshot_matches_fresh(&projected, &path);
        }
    }

    #[test]
    #[serial]
    fn async_question_reply_snapshot_preserves_rejections_and_temporal_call_order() {
        for scenario in [
            "valid",
            "wrong-title",
            "duplicate-before",
            "duplicate-between",
            "duplicate-after",
            "wrong-tool",
            "mixed-content",
            "dropped-content",
            "whitespace",
        ] {
            let tmp = TempDir::new().unwrap();
            let codex_home = tmp.path().join(".codex");
            let sessions_dir = codex_home.join("sessions");
            fs::create_dir_all(&sessions_dir).unwrap();
            let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
            let mut lines = snapshot_fixture_prefix("reply-proof-order");
            let mut call = async_question_call();
            if scenario == "wrong-tool" {
                call["payload"]["name"] = json!("another_tool");
            }
            lines.insert(5, call);
            let reply = if scenario == "wrong-title" {
                async_question_reply().replace("Which receiver?", "A different question?")
            } else if scenario == "whitespace" {
                format!(" \r\n{}\n\t", async_question_reply())
            } else {
                async_question_reply()
            };
            lines.push(json!({"timestamp":"2026-07-29T10:01:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}));
            if scenario == "duplicate-before" {
                lines.push(async_question_call());
            }
            let mut raw = json!({"timestamp":"2026-07-29T10:01:01Z","type":"response_item","payload":{"type":"message","role":"user","id":"raw-reply","content":[{"type":"input_text","text":reply}]}});
            if matches!(scenario, "mixed-content" | "dropped-content") {
                raw["payload"]["content"].as_array_mut().unwrap().push(
                    if scenario == "mixed-content" {
                        json!({"type":"input_image","image_url":"https://example.test/image.png"})
                    } else {
                        json!({"type":"unknown_content","payload":"preserve rejection"})
                    },
                );
            }
            lines.push(raw);
            if scenario == "duplicate-between" {
                lines.push(async_question_call());
            }
            lines.push(json!({"timestamp":"2026-07-29T10:01:01Z","type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-2","item":{"type":"UserMessage","id":"reply-item","content":[{"type":"text","text":reply}]}}}));
            if scenario == "duplicate-after" {
                lines.push(async_question_call());
            }
            let path = write_rollout_lines(
                &sessions_dir,
                "rollout-2026-07-29T10-00-00-reply-proof-order.jsonl",
                &lines,
            );
            let (mut projected, cursor) =
                match load_session_snapshot(&path.to_string_lossy(), None).unwrap() {
                    SessionSnapshotLoad::Full {
                        messages,
                        cursor: Some(cursor),
                        ..
                    } => (messages, cursor),
                    _ => panic!("expected reply-bearing seed"),
                };
            let has_reply = projected.iter().any(|message| {
                message
                    .data
                    .as_ref()
                    .is_some_and(|data| data.get("questionReply").is_some())
            });
            assert_eq!(
                has_reply,
                matches!(scenario, "valid" | "duplicate-after" | "whitespace"),
                "{scenario}"
            );
            append_rollout_lines(
                &path,
                &[
                    json!({"timestamp":"2026-07-29T10:01:02Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"still working"}]}}),
                ],
            );
            match load_session_snapshot(&path.to_string_lossy(), Some(&cursor)).unwrap() {
                SessionSnapshotLoad::Replace {
                    replace_from,
                    messages,
                    ..
                } => {
                    projected.truncate(replace_from);
                    projected.extend(messages);
                }
                _ => panic!(
                    "accepted {scenario} reply must preserve its prior verdict during replay"
                ),
            }
            assert_snapshot_matches_fresh(&projected, &path);
        }
    }

    #[test]
    #[serial]
    fn async_question_reply_snapshot_reuses_paginated_ancestor_correlation() {
        let tmp = TempDir::new().unwrap();
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (_, base_path, current_path) = write_paginated_rollout_pair(&codex_home, false);
        let mut base: Vec<Value> = fs::read_to_string(&base_path)
            .unwrap()
            .lines()
            .take(2)
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let mut call = async_question_call();
        call["ordinal"] = json!(2);
        base.push(call);
        write_rollout_lines(
            base_path.parent().unwrap(),
            base_path.file_name().unwrap().to_str().unwrap(),
            &base,
        );
        let mut current: Vec<Value> = fs::read_to_string(&current_path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        current[0]["payload"]["history_base"]["end_byte_offset"] =
            json!(fs::metadata(&base_path).unwrap().len());
        current[0]["payload"]["history_base"]["end_ordinal_exclusive"] = json!(3);
        for line in &mut current {
            line["ordinal"] = json!(line["ordinal"].as_u64().unwrap() + 1);
        }
        write_rollout_lines(
            current_path.parent().unwrap(),
            current_path.file_name().unwrap().to_str().unwrap(),
            &current,
        );
        let mut cursor = match load_session_snapshot(&current_path.to_string_lossy(), None).unwrap()
        {
            SessionSnapshotLoad::Full {
                cursor: Some(cursor),
                ..
            } => cursor,
            _ => panic!("expected paginated seed"),
        };
        append_rollout_lines(
            &current_path,
            &[
                json!({"ordinal":6,"type":"event_msg","payload":{"type":"task_started","turn_id":"reply-turn"}}),
                json!({"ordinal":7,"type":"event_msg","payload":{"type":"item_completed","turn_id":"reply-turn","item":{"type":"UserMessage","id":"paginated-reply","content":[{"type":"text","text":async_question_reply()}]}}}),
            ],
        );
        let mut projected =
            match load_session_snapshot(&current_path.to_string_lossy(), Some(&cursor)).unwrap() {
                SessionSnapshotLoad::Full {
                    messages,
                    cursor: Some(next),
                    reason,
                    ..
                } => {
                    assert_eq!(reason, "unsafe-backward-reference");
                    cursor = next;
                    messages
                }
                _ => panic!("new reply must validate the inherited call"),
            };
        assert!(projected.iter().any(|message| message
            .data
            .as_ref()
            .is_some_and(|data| data.get("questionReply").is_some())));
        for index in 0..3 {
            append_rollout_lines(
                &current_path,
                &[assistant_message_line(
                    "2026-09-03T22:24:00Z",
                    8 + index,
                    "active output",
                )],
            );
            LOGICAL_ROLLOUT_MATERIALIZATION_COUNT.with(|count| count.set(0));
            match load_session_snapshot(&current_path.to_string_lossy(), Some(&cursor)).unwrap() {
                SessionSnapshotLoad::Replace {
                    replace_from,
                    messages,
                    cursor: next,
                    ..
                } => {
                    projected.splice(replace_from.., messages);
                    cursor = next;
                }
                _ => panic!("accepted paginated reply must replay only its mutable window"),
            }
            assert_eq!(
                LOGICAL_ROLLOUT_MATERIALIZATION_COUNT.with(std::cell::Cell::get),
                0
            );
            let complete = finalize_loaded_messages(parse_live_rollout(&current_path).unwrap());
            assert_eq!(message_values(&projected), message_values(&complete));
        }
    }

    #[test]
    #[serial]
    fn async_question_reply_snapshot_rejects_missing_corrupt_and_future_proofs() {
        let tmp = TempDir::new().unwrap();
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let mut lines = snapshot_fixture_prefix("reply-proof-corrupt");
        lines.insert(5, async_question_call());
        lines
            .push(json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}));
        let prefix = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        lines.push(json!({"type":"event_msg","payload":{"type":"user_message","message":async_question_reply()}}));
        let path = write_rollout_lines(
            &sessions_dir,
            "rollout-2026-07-29T10-00-00-reply-proof-corrupt.jsonl",
            &lines,
        );
        let encoded = match load_session_snapshot(&path.to_string_lossy(), None).unwrap() {
            SessionSnapshotLoad::Full {
                cursor: Some(cursor),
                ..
            } => cursor,
            _ => panic!("expected seed"),
        };
        append_rollout_lines(
            &path,
            &[assistant_message_line(
                "2026-07-29T10:02:00Z",
                100,
                "new output",
            )],
        );
        for scenario in [
            "missing",
            "record",
            "projection",
            "duplicate",
            "before-checkpoint",
            "after-accepted-line",
            "future-record",
            "old-version",
            "too-many",
        ] {
            let mut cursor = decode_snapshot_cursor(&encoded).unwrap();
            assert_eq!(cursor.question_reply_proofs.len(), 1);
            match scenario {
                "missing" => cursor.question_reply_proofs.clear(),
                "record" => {
                    cursor.question_reply_proofs[0].record_digest =
                        digest_bytes(b"different record");
                }
                "projection" => {
                    cursor.question_reply_proofs[0].projection_digest =
                        Some(digest_bytes(b"different projection"));
                }
                "duplicate" => cursor
                    .question_reply_proofs
                    .push(cursor.question_reply_proofs[0].clone()),
                "before-checkpoint" => {
                    cursor.question_reply_proofs[0].source_line = cursor.checkpoint.source_line;
                }
                "after-accepted-line" => {
                    cursor.question_reply_proofs[0].source_line = cursor.accepted_source_line + 1;
                }
                "future-record" => {
                    cursor.accepted_len = prefix.len() as u64;
                    cursor.accepted_digest = digest_bytes(prefix.as_bytes());
                }
                "old-version" => cursor.version -= 1,
                "too-many" => {
                    cursor.question_reply_proofs = vec![
                        cursor.question_reply_proofs[0].clone();
                        MAX_QUESTION_REPLY_PROOFS + 1
                    ];
                }
                _ => unreachable!(),
            }
            let encoded = encode_snapshot_cursor(&cursor).unwrap();
            match load_session_snapshot(&path.to_string_lossy(), Some(&encoded)).unwrap() {
                SessionSnapshotLoad::Full { messages, .. } => {
                    assert_snapshot_matches_fresh(&messages, &path);
                }
                _ => panic!("{scenario} must revalidate the complete source"),
            }
        }
    }

    #[test]
    #[serial]
    fn async_question_reply_snapshot_bounds_and_prunes_proofs() {
        let tmp = TempDir::new().unwrap();
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let mut lines = snapshot_fixture_prefix("reply-proof-bound");
        lines.insert(5, async_question_call());
        lines
            .push(json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}));
        for _ in 0..=MAX_QUESTION_REPLY_PROOFS {
            lines.push(json!({"type":"event_msg","payload":{"type":"user_message","message":async_question_reply()}}));
        }
        let path = write_rollout_lines(
            &sessions_dir,
            "rollout-2026-07-29T10-00-00-reply-proof-bound.jsonl",
            &lines,
        );
        let mut cursor = match load_session_snapshot(&path.to_string_lossy(), None).unwrap() {
            SessionSnapshotLoad::Full {
                cursor: Some(cursor),
                ..
            } => cursor,
            _ => panic!("expected seed"),
        };
        assert_eq!(
            decode_snapshot_cursor(&cursor)
                .unwrap()
                .question_reply_proofs
                .len(),
            MAX_QUESTION_REPLY_PROOFS
        );
        assert!(cursor.len() <= 64 * 1024);
        for terminal in [false, true] {
            append_rollout_lines(
                &path,
                &[if terminal {
                    json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-2"}})
                } else {
                    assistant_message_line("2026-07-29T10:02:00Z", 100, "new output")
                }],
            );
            cursor = match load_session_snapshot(&path.to_string_lossy(), Some(&cursor)).unwrap() {
                SessionSnapshotLoad::Full {
                    reason,
                    messages,
                    cursor: Some(next),
                    ..
                } => {
                    assert_eq!(reason, "unsafe-backward-reference");
                    assert_snapshot_matches_fresh(&messages, &path);
                    next
                }
                _ => panic!("missing bounded proof must force a full replay"),
            };
        }
        assert!(decode_snapshot_cursor(&cursor)
            .unwrap()
            .question_reply_proofs
            .is_empty());
        append_rollout_lines(
            &path,
            &[assistant_message_line(
                "2026-07-29T10:03:00Z",
                101,
                "after checkpoint",
            )],
        );
        assert!(matches!(
            load_session_snapshot(&path.to_string_lossy(), Some(&cursor)).unwrap(),
            SessionSnapshotLoad::Replace { .. }
        ));
    }

    fn write_snapshot_fixture(sessions_dir: &Path, session_id: &str) -> PathBuf {
        let path = sessions_dir.join(format!("rollout-2026-07-29T10-00-00-{session_id}.jsonl"));
        let lines = snapshot_fixture_prefix(session_id);
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, format!("{body}\n")).expect("snapshot fixture should be written");
        path
    }

    #[test]
    fn snapshot_replay_capture_accepts_growth_after_immutable_capture() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("capture.jsonl");
        let old = b"old\n";
        let captured = b"old\nnew\n{\"partial\":";
        fs::write(&path, captured).unwrap();
        let before = fs::metadata(&path).unwrap();
        let capture =
            CodexReplayCapture::new(captured, old.len(), old.len(), &digest_bytes(old)).unwrap();
        assert_eq!(
            capture.accepted_prefix(4).unwrap(),
            (8, digest_bytes(b"old\nnew\n"))
        );
        fs::write(&path, b"old\nnew\n{\"partial\":true}\nnext\n").unwrap();
        assert!(capture.confirm(&path, &before, 4).unwrap());
        assert_eq!(capture.bytes, b"new\n{\"partial\":");
        assert_eq!(capture.accepted_prefix(0).unwrap(), (4, digest_bytes(old)));
        assert!(capture.accepted_prefix(capture.bytes.len() + 1).is_none());
    }

    #[test]
    fn snapshot_replay_capture_matches_serial_hash_at_unaligned_large_splits() {
        let offset = ROLLOUT_HASH_WINDOW_BYTES + 17;
        let accepted = offset + MIN_PARALLEL_ROLLOUT_HASH_BYTES + 29;
        let end = accepted + MIN_PARALLEL_ROLLOUT_HASH_BYTES + 43;
        let mut bytes: Vec<u8> = (0..end + 5).map(|i| (i % 251) as u8).collect();
        for boundary in [offset, accepted, end] {
            bytes[boundary - 1] = b'\n';
        }
        let prior_digest = digest_bytes(&bytes[..accepted]);
        let capture = CodexReplayCapture::new(&bytes, offset, accepted, &prior_digest).unwrap();
        assert_eq!(
            capture.accepted_prefix(end - offset).unwrap(),
            (end, digest_bytes(&bytes[..end]))
        );
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("capture.jsonl");
        fs::write(&path, &bytes).unwrap();
        let before = fs::metadata(&path).unwrap();
        bytes.push(b'\n');
        fs::write(&path, &bytes).unwrap();
        assert!(capture.confirm(&path, &before, end - offset).unwrap());
        bytes[end - 2] ^= 1;
        fs::write(&path, &bytes).unwrap();
        assert!(!capture.confirm(&path, &before, end - offset).unwrap());
        bytes[offset - 2] ^= 1;
        assert!(matches!(
            CodexReplayCapture::new(&bytes, offset, accepted, &prior_digest),
            Err("prefix-mismatch")
        ));
    }

    #[test]
    fn snapshot_replay_capture_rejects_rewrites_of_old_and_new_accepted_bytes() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("capture.jsonl");
        for replacement in [
            b"OLD\nnew\nmore\n".as_slice(),
            b"old\nNEW\nmore\n",
            b"old\n",
            b"OLD\nnew\n",
        ] {
            fs::write(&path, b"old\nnew\n").unwrap();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(
                    std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
                ))
                .unwrap();
            let before = fs::metadata(&path).unwrap();
            let capture =
                CodexReplayCapture::new(b"old\nnew\n", 4, 4, &digest_bytes(b"old\n")).unwrap();
            fs::write(&path, replacement).unwrap();
            assert!(
                !capture.confirm(&path, &before, 4).unwrap(),
                "{replacement:?}"
            );
        }
    }

    #[test]
    fn snapshot_replay_capture_rejects_bad_bounds_and_unterminated_checkpoints() {
        let bytes = b"old\nnew\n";
        for (offset, accepted) in [(9, 9), (5, 4), (3, 4), (3, 8)] {
            assert!(
                CodexReplayCapture::new(bytes, offset, accepted, &digest_bytes(&bytes[..4]))
                    .is_err()
            );
        }
        assert!(CodexReplayCapture::new(bytes, 4, 4, &digest_bytes(b"bad\n")).is_err());
        let capture = CodexReplayCapture::new(bytes, 0, 4, &digest_bytes(b"old\n")).unwrap();
        assert!(capture.accepted_prefix(3).is_none());
        let mut oversized = vec![b' '; 64 * 1024 * 1024 + 1];
        oversized[0] = b'\n';
        assert!(matches!(
            CodexReplayCapture::new(&oversized, 0, 0, &digest_bytes(b"")),
            Err("replay-window-too-large")
        ));
        assert_eq!(
            CodexReplayCapture::new(
                &oversized,
                oversized.len(),
                oversized.len(),
                &digest_bytes(&oversized)
            )
            .unwrap()
            .bytes,
            Vec::<u8>::new()
        );
    }

    #[test]
    #[serial]
    fn snapshot_replay_capture_partial_canonical_event_catches_up_exactly() {
        let tmp = TempDir::new().unwrap();
        let codex_home = tmp.path().join(".codex");
        let sessions = codex_home.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let path = write_snapshot_fixture(&sessions, "captured-partial");
        let (mut cached, encoded) =
            match load_session_snapshot(&path.to_string_lossy(), None).unwrap() {
                SessionSnapshotLoad::Full {
                    messages,
                    cursor: Some(cursor),
                    ..
                } => (messages, cursor),
                _ => panic!("expected complete seed"),
            };
        let mut cursor = decode_snapshot_cursor(&encoded).unwrap();
        assert!(cursor.checkpoint.byte_offset > 0);
        append_rollout_lines(
            &path,
            &[
                json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}),
                user_message_line("2026-07-29T10:01:01Z", "second prompt"),
            ],
        );
        let canonical = json!({"timestamp":"2026-07-29T10:01:02Z","type":"event_msg","payload":{"type":"user_message","message":"second prompt"}}).to_string() + "\n";
        let split = canonical.len() - 10;
        use std::io::Write as _;
        File::options()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&canonical.as_bytes()[..split])
            .unwrap();
        let (mapped, before) = map_rollout_bytes(&path).unwrap();
        let capture = CodexReplayCapture::new(
            &mapped,
            usize::try_from(cursor.checkpoint.byte_offset).unwrap(),
            usize::try_from(cursor.accepted_len).unwrap(),
            &cursor.accepted_digest,
        )
        .unwrap();
        let mut outcome = capture.parse(&cursor).unwrap();
        let (accepted_end, accepted_digest) =
            capture.accepted_prefix(outcome.accepted_len).unwrap();
        let bounded = mapped[..accepted_end].to_vec();
        drop(mapped);
        File::options()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&canonical.as_bytes()[split..])
            .unwrap();
        let complete = fs::read(&path).unwrap();
        assert!(capture
            .confirm(&path, &before, outcome.accepted_len)
            .unwrap());
        cached.truncate(cursor.checkpoint.replace_from);
        cached.extend(outcome.messages);
        fs::write(&path, &bounded).unwrap();
        assert_snapshot_matches_fresh(&cached, &path);
        fs::write(&path, &complete).unwrap();
        outcome.checkpoint.byte_offset += cursor.checkpoint.byte_offset;
        cursor.accepted_len = u64::try_from(accepted_end).unwrap();
        cursor.accepted_digest = accepted_digest;
        cursor.accepted_source_line = outcome.accepted_source_line;
        cursor.question_reply_proofs = outcome.question_reply_proofs;
        cursor.checkpoint = outcome.checkpoint;
        let encoded = encode_snapshot_cursor(&cursor).unwrap();
        match load_session_snapshot(&path.to_string_lossy(), Some(&encoded)).unwrap() {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                ..
            } => {
                cached.truncate(replace_from);
                cached.extend(messages);
            }
            _ => panic!("completed canonical tail should replace the captured pending user"),
        }
        assert_snapshot_matches_fresh(&cached, &path);
    }

    #[test]
    #[serial]
    fn snapshot_replay_capture_rejects_append_at_unterminated_complete_checkpoint() {
        let tmp = TempDir::new().unwrap();
        let codex_home = tmp.path().join(".codex");
        let sessions = codex_home.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let path = write_snapshot_fixture(&sessions, "unterminated-checkpoint");
        let mut bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.pop(), Some(b'\n'));
        fs::write(&path, &bytes).unwrap();
        let encoded = match load_session_snapshot(&path.to_string_lossy(), None).unwrap() {
            SessionSnapshotLoad::Full {
                cursor: Some(cursor),
                ..
            } => cursor,
            _ => panic!("expected complete seed"),
        };
        assert_eq!(
            decode_snapshot_cursor(&encoded)
                .unwrap()
                .checkpoint
                .byte_offset,
            u64::try_from(bytes.len()).unwrap()
        );
        append_rollout_lines(
            &path,
            &[assistant_message_line(
                "2026-07-29T10:01:01Z",
                10,
                "concatenated",
            )],
        );
        match load_session_snapshot(&path.to_string_lossy(), Some(&encoded)).unwrap() {
            SessionSnapshotLoad::Full {
                reason, messages, ..
            } => {
                assert_eq!(reason, "invalid-checkpoint");
                assert_snapshot_matches_fresh(&messages, &path);
            }
            _ => panic!("unterminated checkpoint must not split a concatenated source line"),
        }
    }

    fn message_values(messages: &[ClaudeMessage]) -> Value {
        serde_json::to_value(messages).expect("messages should serialize")
    }

    fn assert_snapshot_matches_fresh(messages: &[ClaudeMessage], path: &Path) {
        let fresh = parse_rollout_file(path).expect("fresh complete parse should succeed");
        assert_eq!(message_values(messages), message_values(&fresh));

        let finalized_snapshot =
            crate::commands::multi_provider::finalize_loaded_messages(messages.to_vec());
        let finalized_fresh = crate::commands::multi_provider::finalize_loaded_messages(fresh);
        assert_eq!(
            message_values(&finalized_snapshot),
            message_values(&finalized_fresh)
        );
    }

    #[test]
    #[serial]
    fn snapshot_replays_a_bounded_completed_task_after_reopen() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", tmp.path());
        let mut lines = snapshot_fixture_prefix("replay-after-reopen");
        let close = lines.pop().unwrap();
        assert_eq!(close["payload"]["type"], "task_complete");
        lines.extend(
            (0..1000).map(|i| assistant_message_line("2026-07-29T10:00:05Z", i, "history")),
        );
        lines.push(close);
        let path = write_rollout_lines(&sessions, "rollout-replay-after-reopen.jsonl", &lines);
        let name = path.to_string_lossy();
        let SessionSnapshotLoad::Full {
            messages: prefix, ..
        } = load_session_snapshot(&name, None).unwrap()
        else {
            panic!("expected full history");
        };
        assert!(prefix.len() < 1024);
        let task_event = |kind: &str, id: &str| {
            json!({
                "timestamp":"2026-07-29T10:01:00Z","type":"event_msg","payload":{"type":kind,"turn_id":id}
            })
        };
        append_rollout_lines(
            &path,
            &[
                task_event("task_started", "second"),
                async_question_call(),
                json!({"type":"event_msg","timestamp":"2026-07-29T10:01:01Z","payload":{"type":"item_completed","turn_id":"second","item":{"type":"UserMessage","id":"answer","content":[{"type":"text","text":async_question_reply()}]}}}),
                task_event("task_complete", "second"),
            ],
        );
        let SessionSnapshotLoad::Full {
            messages: mut cached,
            cursor: Some(cursor),
            cursor_replace_from: Some(boundary),
            ..
        } = load_session_snapshot(&name, None).unwrap()
        else {
            panic!("expected reusable checkpoint");
        };
        assert_eq!(boundary, prefix.len());
        assert_eq!(
            decode_snapshot_cursor(&cursor)
                .unwrap()
                .question_reply_proofs
                .len(),
            1
        );
        append_rollout_lines(
            &path,
            &[
                task_event("task_started", "third"),
                assistant_message_line("2026-07-29T10:02:00Z", 1101, "next"),
            ],
        );
        let SessionSnapshotLoad::Replace {
            replace_from,
            messages,
            cursor,
            ..
        } = load_session_snapshot(&name, Some(&cursor)).unwrap()
        else {
            panic!("expected replacement after reopen");
        };
        assert_eq!(replace_from, prefix.len());
        cached.truncate(replace_from);
        cached.extend(messages);
        assert_snapshot_matches_fresh(&cached, &path);
        let before_large_task = cached.len();
        let mut large = (1102..1702)
            .map(|i| assistant_message_line("2026-07-29T10:02:01Z", i, "large task"))
            .collect::<Vec<_>>();
        large.push(
            json!({"type":"response_item","timestamp":"2026-07-29T10:02:02Z","payload":{
                "type":"function_call","call_id":"delayed","name":"exec_command","arguments":"{}"
            }}),
        );
        large.push(task_event("task_complete", "third"));
        append_rollout_lines(&path, &large);
        let SessionSnapshotLoad::Replace {
            replace_from,
            messages,
            cursor_replace_from,
            ..
        } = load_session_snapshot(&name, Some(&cursor)).unwrap()
        else {
            panic!("expected replacement for completed task");
        };
        cached.truncate(replace_from);
        cached.extend(messages);
        assert!(cached.len() > before_large_task + 512);
        assert_eq!(cursor_replace_from, cached.len());
        assert_snapshot_matches_fresh(&cached, &path);

        append_rollout_lines(
            &path,
            &[
                task_event("task_started", "fourth"),
                json!({"type":"response_item","timestamp":"2026-07-29T10:03:00Z","payload":{
                    "type":"function_call_output","call_id":"delayed","output":"late result"
                }}),
                task_event("task_complete", "fourth"),
            ],
        );
        let SessionSnapshotLoad::Full {
            messages,
            cursor_replace_from: Some(boundary),
            ..
        } = load_session_snapshot(&name, None).unwrap()
        else {
            panic!("expected a safe checkpoint after the late result");
        };
        assert_eq!(boundary, messages.len());
        assert_snapshot_matches_fresh(&messages, &path);
    }

    #[test]
    #[serial]
    fn snapshot_replacements_equal_fresh_complete_parses() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let path = write_snapshot_fixture(&sessions_dir, "snapshot-equality");
        let path_text = path.to_string_lossy();

        let (mut cached, initial_cursor) =
            match load_session_snapshot(&path_text, None).expect("initial snapshot") {
                SessionSnapshotLoad::Full {
                    reason,
                    messages,
                    cursor: Some(cursor),
                    ..
                } => {
                    assert_eq!(reason, "initial");
                    (messages, cursor)
                }
                _ => panic!("initial Codex snapshot should be complete and cursor-bearing"),
            };
        let initial_len = cached.len();
        assert_snapshot_matches_fresh(&cached, &path);

        append_rollout_lines(
            &path,
            &[
                json!({
                    "timestamp": "2026-07-29T10:01:00Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": "second prompt" }]
                    }
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:01Z",
                    "type": "event_msg",
                    "payload": { "type": "user_message", "message": "second prompt" }
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:02Z",
                    "type": "event_msg",
                    "payload": {
                        "type": "task_started",
                        "turn_id": "turn-2",
                        "model_context_window": 128000,
                        "collaboration_mode_kind": "default"
                    }
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:03Z",
                    "type": "response_item",
                    "payload": {
                        "id": "tool-2",
                        "type": "function_call",
                        "call_id": "call-2",
                        "name": "exec_command",
                        "arguments": "{\"cmd\":\"echo hi\"}"
                    }
                }),
                json!({
                    "timestamp":"2026-07-29T10:01:03.5Z", "type":"event_msg",
                    "payload":{"type":"task_complete","turn_id":"turn-2","error":{"codex_error_info":"server_overloaded"}}
                }),
            ],
        );

        let active_cursor =
            match load_session_snapshot(&path_text, Some(&initial_cursor)).expect("active delta") {
                SessionSnapshotLoad::Replace {
                    replace_from,
                    messages,
                    cursor,
                    ..
                } => {
                    assert_eq!(replace_from, initial_len);
                    cached.truncate(replace_from);
                    cached.extend(messages);
                    cursor
                }
                _ => panic!("an appended active turn should return a replacement suffix"),
            };
        assert_snapshot_matches_fresh(&cached, &path);

        append_rollout_lines(
            &path,
            &[
                json!({
                    "timestamp": "2026-07-29T10:01:04Z",
                    "type": "response_item",
                    "payload": {
                        "id": "result-2",
                        "type": "function_call_output",
                        "call_id": "call-2",
                        "output": "hi"
                    }
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:05Z",
                    "type": "event_msg",
                    "payload": {
                        "type": "token_count",
                        "info": {
                            "total_token_usage": {
                                "input_tokens": 50,
                                "output_tokens": 15,
                                "cached_input_tokens": 8,
                                "reasoning_output_tokens": 4
                            }
                        }
                    }
                }),
                json!({
                    "timestamp":"2026-07-29T10:01:05.5Z", "type":"response_item",
                    "payload":{"id":"reply-after-overload","type":"message","role":"assistant","content":[
                        {"type":"output_text","text":"Answer saved before this receipt"}
                    ]}
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:06Z",
                    "type": "event_msg",
                    "payload": {
                        "type": "task_complete",
                        "turn_id": "turn-2",
                        "duration_ms": 200,
                        "time_to_first_token_ms": 20,
                        "last_agent_message": "Answer saved before this receipt"
                    }
                }),
            ],
        );

        let completed_cursor = match load_session_snapshot(&path_text, Some(&active_cursor))
            .expect("completion delta")
        {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                cursor,
                ..
            } => {
                assert_eq!(replace_from, initial_len);
                cached.truncate(replace_from);
                cached.extend(messages);
                cursor
            }
            _ => panic!("an appended completion should replace the active turn"),
        };
        assert_snapshot_matches_fresh(&cached, &path);

        match load_session_snapshot(&path_text, Some(&completed_cursor))
            .expect("unchanged snapshot")
        {
            SessionSnapshotLoad::Unchanged { cursor } => {
                assert_eq!(cursor, completed_cursor);
            }
            _ => panic!("an identical source should return unchanged"),
        }

        let expected = format!(
            "sha256:{:x}",
            Sha256::digest(b"Answer saved before this receipt")
        );
        let confirmed = |messages: &[ClaudeMessage]| {
            let reply = messages
                .iter()
                .find(|message| message.uuid == "reply-after-overload")
                .unwrap();
            assert_eq!(
                reply
                    .data
                    .as_ref()
                    .and_then(|data| data.get("providerTurnId"))
                    .and_then(Value::as_str),
                Some("turn-2")
            );
            messages.iter().any(|message| {
                message.data.as_ref().is_some_and(|data| {
                    data["taskId"] == "turn-2" && data["finalAgentMessageSha256"] == expected
                })
            })
        };
        assert!(
            confirmed(&cached),
            "a completion appended after the cached prefix must acquire evidence"
        );
        let mut older = decode_snapshot_cursor(&completed_cursor).unwrap();
        older.version -= 1;
        let older = encode_snapshot_cursor(&older).unwrap();
        match load_session_snapshot(&path_text, Some(&older)).expect("historical refresh") {
            SessionSnapshotLoad::Full {
                reason, messages, ..
            } => {
                assert_eq!(reason, "incompatible-cursor");
                assert!(
                    confirmed(&messages),
                    "a previously cached completion must acquire evidence on refresh"
                );
            }
            _ => panic!("an old cursor cannot reuse a prefix without final-response evidence"),
        }
    }

    #[test]
    #[serial]
    fn snapshot_falls_back_when_the_verified_prefix_changes_or_shrinks() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let path = write_snapshot_fixture(&sessions_dir, "snapshot-prefix");
        let path_text = path.to_string_lossy();
        let cursor = match load_session_snapshot(&path_text, None).expect("initial snapshot") {
            SessionSnapshotLoad::Full {
                cursor: Some(cursor),
                ..
            } => cursor,
            _ => panic!("initial snapshot should carry a cursor"),
        };

        let original = fs::read_to_string(&path).expect("fixture should be readable");
        let changed = original.replace("first prompt", "FIRST prompt");
        assert_eq!(changed.len(), original.len());
        fs::write(&path, changed).expect("same-length rewrite should succeed");
        match load_session_snapshot(&path_text, Some(&cursor)).expect("rewrite fallback") {
            SessionSnapshotLoad::Full {
                reason, messages, ..
            } => {
                assert_eq!(reason, "prefix-mismatch");
                assert_eq!(
                    message_values(&messages),
                    message_values(&parse_rollout_file(&path).unwrap())
                );
            }
            _ => panic!("a rewritten prefix must force a complete snapshot"),
        }

        fs::write(
            &path,
            format!("{}\n", snapshot_fixture_prefix("snapshot-prefix")[0]),
        )
        .expect("truncation should succeed");
        match load_session_snapshot(&path_text, Some(&cursor)).expect("shrink fallback") {
            SessionSnapshotLoad::Full { reason, .. } => {
                assert_eq!(reason, "source-shrank");
            }
            _ => panic!("a shrunk source must force a complete snapshot"),
        }
    }

    #[test]
    #[serial]
    fn snapshot_falls_back_for_a_tool_result_targeting_the_retained_prefix() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let path = write_snapshot_fixture(&sessions_dir, "snapshot-backward");
        append_rollout_lines(
            &path,
            &[
                json!({
                    "timestamp": "2026-07-29T10:00:05.1Z",
                    "type": "response_item",
                    "payload": {
                        "id": "late-tool",
                        "type": "function_call",
                        "call_id": "late-call",
                        "name": "exec_command",
                        "arguments": "{\"cmd\":\"echo late\"}"
                    }
                }),
                json!({
                    "timestamp": "2026-07-29T10:00:08Z",
                    "type": "event_msg",
                    "payload": {
                        "type": "task_started",
                        "turn_id": "turn-late"
                    }
                }),
                json!({
                    "timestamp": "2026-07-29T10:00:09Z",
                    "type": "event_msg",
                    "payload": {
                        "type": "task_complete",
                        "turn_id": "turn-late"
                    }
                }),
            ],
        );
        let path_text = path.to_string_lossy();
        let cursor = match load_session_snapshot(&path_text, None).expect("initial snapshot") {
            SessionSnapshotLoad::Full {
                cursor: Some(cursor),
                ..
            } => cursor,
            _ => panic!("initial snapshot should carry a cursor"),
        };

        append_rollout_lines(
            &path,
            &[json!({
                "timestamp": "2026-07-29T10:00:10Z",
                "type": "response_item",
                "payload": {
                    "id": "late-result",
                    "type": "function_call_output",
                    "call_id": "late-call",
                    "output": "late"
                }
            })],
        );

        match load_session_snapshot(&path_text, Some(&cursor)).expect("safe fallback") {
            SessionSnapshotLoad::Full {
                reason, messages, ..
            } => {
                assert_eq!(reason, "unsafe-backward-reference");
                assert_eq!(
                    message_values(&messages),
                    message_values(&parse_rollout_file(&path).unwrap())
                );
            }
            _ => panic!("a backward tool result must force a complete snapshot"),
        }
    }

    #[test]
    #[serial]
    fn snapshot_replays_compaction_fork_metadata_and_steers_exactly() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let path = write_snapshot_fixture(&sessions_dir, "snapshot-structural");
        let path_text = path.to_string_lossy();

        let (mut cached, cursor) =
            match load_session_snapshot(&path_text, None).expect("initial snapshot") {
                SessionSnapshotLoad::Full {
                    messages,
                    cursor: Some(cursor),
                    ..
                } => (messages, cursor),
                _ => panic!("initial snapshot should carry a cursor"),
            };

        append_rollout_lines(
            &path,
            &[
                json!({
                    "timestamp": "2026-07-29T10:01:00Z",
                    "type": "session_meta",
                    "payload": { "id": "replayed-source-id", "cwd": "C:/old-repo" }
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:01Z",
                    "type": "compacted",
                    "payload": { "replacement_history": [{ "type": "message" }] }
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:01.005Z",
                    "type": "world_state",
                    "payload": {}
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:01.010Z",
                    "type": "turn_context",
                    "payload": {}
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:01.015Z",
                    "type": "event_msg",
                    "payload": { "type": "token_count" }
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:01.020Z",
                    "type": "event_msg",
                    "payload": { "type": "context_compacted" }
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:02Z",
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-2" }
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:03Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": "first mid-turn input" }]
                    }
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:04Z",
                    "type": "event_msg",
                    "payload": { "type": "user_message", "message": "first mid-turn input" }
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:05Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": "second mid-turn input" }]
                    }
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:06Z",
                    "type": "event_msg",
                    "payload": { "type": "user_message", "message": "second mid-turn input" }
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:07Z",
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-2" }
                }),
            ],
        );

        match load_session_snapshot(&path_text, Some(&cursor)).expect("structural delta") {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                ..
            } => {
                cached.truncate(replace_from);
                cached.extend(messages);
            }
            _ => panic!("append-only structural records should produce a replacement"),
        }
        assert_snapshot_matches_fresh(&cached, &path);
        assert!(
            cached
                .iter()
                .all(|message| message.session_id == "snapshot-structural"),
            "replayed fork metadata must not replace the destination session id"
        );
        assert_eq!(
            cached
                .iter()
                .filter(|message| message.subtype.as_deref() == Some("compact_boundary"))
                .count(),
            1
        );
        assert!(!cached
            .iter()
            .any(|message| message.subtype.as_deref() == Some("microcompact_boundary")));
        assert!(cached
            .iter()
            .any(|message| message.subtype.as_deref() == Some(STEER_SUBTYPE)));
    }

    #[test]
    #[serial]
    fn snapshot_replays_an_unconfirmed_fork_rollback_until_child_metadata_arrives() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let path = write_rollout_lines(
            &sessions_dir,
            "rollout-2026-08-29T10-00-00-snapshot-fork.jsonl",
            &[
                forked_session_meta_line_with(
                    "2026-08-29T10:00:00Z",
                    "snapshot-fork",
                    "C:/repo",
                    json!("snapshot-parent"),
                ),
                session_meta_line_with("2026-08-28T10:00:00Z", "snapshot-parent", "C:/repo"),
                json!({
                    "timestamp": "2026-08-28T10:00:01Z",
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "parent-final" }
                }),
                json!({
                    "timestamp": "2026-08-28T10:00:02Z",
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "parent-final" }
                }),
            ],
        );
        let path_text = path.to_string_lossy();
        let (mut cached, cursor) =
            match load_session_snapshot(&path_text, None).expect("initial snapshot") {
                SessionSnapshotLoad::Full {
                    messages,
                    cursor: Some(cursor),
                    ..
                } => (messages, cursor),
                _ => panic!("initial snapshot should carry a cursor"),
            };

        append_rollout_lines(
            &path,
            &[
                json!({
                    "timestamp": "2026-08-29T10:00:01Z",
                    "type": "event_msg",
                    "payload": { "type": "thread_rolled_back", "num_turns": 2 }
                }),
                json!({
                    "timestamp": "2026-08-29T10:00:02Z",
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "fork-first" }
                }),
            ],
        );
        let cursor = match load_session_snapshot(&path_text, Some(&cursor))
            .expect("unconfirmed fork delta")
        {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                cursor,
                ..
            } => {
                cached.truncate(replace_from);
                cached.extend(messages);
                cursor
            }
            _ => panic!("the unconfirmed rollback should remain replayable"),
        };
        assert_eq!(
            cached
                .iter()
                .find(|message| message.subtype.as_deref() == Some("thread_rolled_back"))
                .and_then(|message| message_data_str(message, "rollbackOrigin")),
            None
        );

        append_rollout_lines(
            &path,
            &[
                session_meta_line_with("2026-08-29T10:00:03Z", "snapshot-fork", "C:/repo"),
                json!({
                    "timestamp": "2026-08-29T10:00:04Z",
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "fork-first" }
                }),
            ],
        );
        match load_session_snapshot(&path_text, Some(&cursor)).expect("confirmed fork delta") {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                ..
            } => {
                cached.truncate(replace_from);
                cached.extend(messages);
            }
            _ => panic!("the confirmed rollback should replace the unclassified suffix"),
        }

        assert_snapshot_matches_fresh(&cached, &path);
        assert_eq!(
            cached
                .iter()
                .find(|message| message.subtype.as_deref() == Some("thread_rolled_back"))
                .and_then(|message| message_data_str(message, "rollbackOrigin")),
            Some("fork")
        );
    }

    #[test]
    #[serial]
    fn snapshot_replays_an_unconfirmed_zero_exclusion_fork_until_child_metadata_arrives() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let path = write_rollout_lines(
            &sessions_dir,
            "rollout-2026-08-30T10-00-00-snapshot-tip-fork.jsonl",
            &[
                forked_session_meta_line_with(
                    "2026-08-30T10:00:00Z",
                    "snapshot-tip-fork",
                    "C:/repo",
                    json!("snapshot-parent"),
                ),
                session_meta_line_with("2026-08-29T10:00:00Z", "snapshot-parent", "C:/repo"),
                json!({
                    "timestamp": "2026-08-29T10:00:01Z",
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "parent-final" }
                }),
                json!({
                    "timestamp": "2026-08-29T10:00:02Z",
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "parent-final" }
                }),
            ],
        );
        let path_text = path.to_string_lossy();
        let (mut cached, cursor) =
            match load_session_snapshot(&path_text, None).expect("initial snapshot") {
                SessionSnapshotLoad::Full {
                    messages,
                    cursor: Some(cursor),
                    ..
                } => (messages, cursor),
                _ => panic!("initial snapshot should carry a cursor"),
            };

        append_rollout_lines(
            &path,
            &[json!({
                "timestamp": "2026-08-30T10:00:01Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "fork-first" }
            })],
        );
        let cursor = match load_session_snapshot(&path_text, Some(&cursor))
            .expect("unconfirmed zero-exclusion fork delta")
        {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                cursor,
                ..
            } => {
                cached.truncate(replace_from);
                cached.extend(messages);
                cursor
            }
            _ => panic!("the unconfirmed child task should remain replayable"),
        };
        assert!(!cached
            .iter()
            .any(|message| message_fork_boundary(message).is_some()));

        append_rollout_lines(
            &path,
            &[
                session_meta_line_with("2026-08-30T10:00:02Z", "snapshot-tip-fork", "C:/repo"),
                json!({
                    "timestamp": "2026-08-30T10:00:03Z",
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "fork-first" }
                }),
            ],
        );
        match load_session_snapshot(&path_text, Some(&cursor))
            .expect("confirmed zero-exclusion fork delta")
        {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                ..
            } => {
                cached.truncate(replace_from);
                cached.extend(messages);
            }
            _ => panic!("the confirmed boundary should replace the unclassified suffix"),
        }

        assert_snapshot_matches_fresh(&cached, &path);
        let boundary = cached
            .iter()
            .find_map(|message| message_fork_boundary(message))
            .expect("confirmed task annotation should be retained");
        assert_eq!(boundary.get("origin").and_then(Value::as_str), Some("fork"));
        assert_eq!(
            boundary.get("parentSessionId").and_then(Value::as_str),
            Some("snapshot-parent")
        );
        assert_eq!(
            boundary.get("firstBranchTurnId").and_then(Value::as_str),
            Some("fork-first")
        );
    }

    #[test]
    #[serial]
    fn snapshot_correlates_a_compaction_split_across_refreshes() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let path = write_snapshot_fixture(&sessions_dir, "snapshot-split-compaction");
        let path_text = path.to_string_lossy();

        let (mut cached, cursor) =
            match load_session_snapshot(&path_text, None).expect("initial snapshot") {
                SessionSnapshotLoad::Full {
                    messages,
                    cursor: Some(cursor),
                    ..
                } => (messages, cursor),
                _ => panic!("initial snapshot should carry a cursor"),
            };

        append_rollout_lines(
            &path,
            &[
                json!({
                    "timestamp": "2026-07-29T10:01:00Z",
                    "type": "compacted",
                    "payload": { "replacement_history": [{ "type": "message" }] }
                }),
                json!({
                    "timestamp": "2026-07-29T10:01:00.005Z",
                    "type": "world_state",
                    "payload": {}
                }),
            ],
        );

        let cursor = match load_session_snapshot(&path_text, Some(&cursor))
            .expect("authoritative compaction delta")
        {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                cursor,
                ..
            } => {
                cached.truncate(replace_from);
                cached.extend(messages);
                cursor
            }
            _ => panic!("an appended compaction should produce a replacement"),
        };

        append_rollout_lines(
            &path,
            &[json!({
                "timestamp": "2026-07-29T10:01:00.020Z",
                "type": "event_msg",
                "payload": { "type": "context_compacted" }
            })],
        );

        match load_session_snapshot(&path_text, Some(&cursor)).expect("companion delta") {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                ..
            } => {
                cached.truncate(replace_from);
                cached.extend(messages);
            }
            _ => panic!("the appended companion should produce a replacement"),
        }
        assert_snapshot_matches_fresh(&cached, &path);
        assert_eq!(
            cached
                .iter()
                .filter(|message| message.subtype.as_deref() == Some("compact_boundary"))
                .count(),
            1
        );
        assert!(!cached
            .iter()
            .any(|message| message.subtype.as_deref() == Some("microcompact_boundary")));
    }

    #[test]
    #[serial]
    fn snapshot_compaction_pairing_preserves_bookkeeping_and_activity_boundaries() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let settings = json!({
            "type": "event_msg",
            "payload": {
                "type": "thread_settings_applied",
                "thread_id": "snapshot-compaction",
                "thread_settings": {}
            }
        });
        let notification = json!({
            "type": "event_msg",
            "payload": { "type": "context_compacted" }
        });
        let cases = [
            ("legacy", true, vec![], 0),
            ("settings", true, vec![settings.clone()], 0),
            ("standalone", false, vec![settings.clone()], 1),
            (
                "assistant-activity",
                true,
                vec![
                    settings.clone(),
                    json!({
                        "type": "response_item",
                        "payload": {
                            "type": "message",
                            "role": "assistant",
                            "content": [{ "type": "output_text", "text": "continued" }]
                        }
                    }),
                ],
                1,
            ),
            (
                "unknown-event",
                true,
                vec![
                    settings,
                    json!({ "type": "event_msg", "payload": { "type": "unknown_activity" } }),
                ],
                1,
            ),
            ("second-notification", true, vec![notification.clone()], 1),
        ];
        for (name, authoritative, intervening, expected_notifications) in cases {
            let path = write_snapshot_fixture(&sessions_dir, name);
            let path_text = path.to_string_lossy();
            let (mut cached, mut cursor) =
                match load_session_snapshot(&path_text, None).expect("initial snapshot") {
                    SessionSnapshotLoad::Full {
                        messages,
                        cursor: Some(cursor),
                        ..
                    } => (messages, cursor),
                    _ => panic!("initial snapshot should carry a cursor"),
                };
            let mut sequence = Vec::new();
            if authoritative {
                sequence.push(json!({
                    "type": "compacted",
                    "payload": { "replacement_history": [{ "type": "message" }] }
                }));
            }
            sequence.extend([
                json!({ "type": "world_state", "payload": {} }),
                json!({ "type": "turn_context", "payload": {} }),
            ]);
            sequence.extend(intervening);
            sequence.push(json!({ "type": "event_msg", "payload": { "type": "token_count" } }));
            sequence.push(notification.clone());
            // Refresh at every possible split, including immediately before and
            // after settings, and compare each resumed result with a full parse.
            for record in sequence {
                append_rollout_lines(&path, &[record]);
                match load_session_snapshot(&path_text, Some(&cursor)).expect("appended delta") {
                    SessionSnapshotLoad::Replace {
                        replace_from,
                        messages,
                        cursor: next_cursor,
                        ..
                    } => {
                        cached.truncate(replace_from);
                        cached.extend(messages);
                        cursor = next_cursor;
                    }
                    _ => panic!("{name}: appended records should produce a replacement"),
                }
                assert_snapshot_matches_fresh(&cached, &path);
            }
            assert_eq!(
                cached
                    .iter()
                    .filter(|message| message.subtype.as_deref() == Some("compact_boundary"))
                    .count(),
                usize::from(authoritative),
                "{name}: retain each authoritative boundary"
            );
            assert_eq!(
                cached
                    .iter()
                    .filter(|message| message.subtype.as_deref() == Some("microcompact_boundary"))
                    .count(),
                expected_notifications,
                "{name}: suppress only the paired notification"
            );
        }
    }

    #[test]
    #[serial]
    fn snapshot_rejects_invalid_and_incompatible_cursors() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let path = write_snapshot_fixture(&sessions_dir, "snapshot-cursor");
        let path_text = path.to_string_lossy();

        match load_session_snapshot(&path_text, Some("not-base64")).expect("invalid fallback") {
            SessionSnapshotLoad::Full { reason, .. } => {
                assert_eq!(reason, "invalid-cursor");
            }
            _ => panic!("an invalid cursor must force a complete snapshot"),
        }

        let encoded = match load_session_snapshot(&path_text, None).expect("initial snapshot") {
            SessionSnapshotLoad::Full {
                cursor: Some(cursor),
                ..
            } => cursor,
            _ => panic!("initial snapshot should carry a cursor"),
        };
        let mut cursor = decode_snapshot_cursor(&encoded).expect("cursor should decode");
        cursor.version = SNAPSHOT_CURSOR_VERSION - 1;
        let incompatible = encode_snapshot_cursor(&cursor).expect("cursor should encode");
        match load_session_snapshot(&path_text, Some(&incompatible)).expect("incompatible fallback")
        {
            SessionSnapshotLoad::Full { reason, .. } => {
                assert_eq!(reason, "incompatible-cursor");
            }
            _ => panic!("an incompatible cursor must force a complete snapshot"),
        }

        let mut cursor = decode_snapshot_cursor(&encoded).expect("cursor should decode");
        cursor.checkpoint.detached_active_lanes = vec![
            CodexDetachedActiveLane {
                turn_id: "duplicate".to_string(),
                authored_user_count: 0,
                overlap_ambiguous: true,
            },
            CodexDetachedActiveLane {
                turn_id: "duplicate".to_string(),
                authored_user_count: 1,
                overlap_ambiguous: false,
            },
        ];
        let invalid_checkpoint = encode_snapshot_cursor(&cursor).expect("cursor should encode");
        match load_session_snapshot(&path_text, Some(&invalid_checkpoint))
            .expect("invalid checkpoint fallback")
        {
            SessionSnapshotLoad::Full { reason, .. } => {
                assert_eq!(reason, "invalid-checkpoint");
            }
            _ => panic!("invalid detached lanes must force a complete snapshot"),
        }

        let archived_dir = codex_home.join("archived_sessions");
        fs::create_dir_all(&archived_dir).expect("archive directory should be created");
        let archived_path =
            archived_dir.join(path.file_name().expect("fixture should have a name"));
        fs::rename(&path, &archived_path).expect("fixture should move to the archive");
        match load_session_snapshot(&archived_path.to_string_lossy(), Some(&encoded))
            .expect("archive transition fallback")
        {
            SessionSnapshotLoad::Full { reason, .. } => {
                assert_eq!(reason, "incompatible-cursor");
            }
            _ => panic!("moving a rollout must invalidate its source-bound cursor"),
        }
    }

    #[test]
    #[serial]
    fn snapshot_excludes_an_incomplete_trailing_record_until_it_is_completed() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let path = write_snapshot_fixture(&sessions_dir, "snapshot-partial-line");
        let path_text = path.to_string_lossy();

        let partial = r#"{"timestamp":"2026-07-29T10:01:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"second"#;
        {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("rollout should open for append");
            write!(file, "{partial}").expect("partial record should append");
            file.sync_all().expect("partial rollout should flush");
        }

        let (initial_messages, cursor) =
            match load_session_snapshot(&path_text, None).expect("initial snapshot") {
                SessionSnapshotLoad::Full {
                    messages,
                    cursor: Some(cursor),
                    ..
                } => (messages, cursor),
                _ => panic!("a stable plain rollout should carry a cursor"),
            };
        assert_snapshot_matches_fresh(&initial_messages, &path);

        match load_session_snapshot(&path_text, Some(&cursor)).expect("unchanged partial tail") {
            SessionSnapshotLoad::Unchanged {
                cursor: unchanged_cursor,
            } => assert_eq!(unchanged_cursor, cursor),
            _ => panic!("an unchanged incomplete tail must not advance the cursor"),
        }

        {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("rollout should open for completion");
            writeln!(file, " prompt\"}}]}}}}").expect("record completion should append");
            file.sync_all().expect("completed rollout should flush");
        }

        let mut reconstructed = initial_messages;
        match load_session_snapshot(&path_text, Some(&cursor)).expect("completed tail delta") {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                ..
            } => {
                reconstructed.truncate(replace_from);
                reconstructed.extend(messages);
            }
            _ => panic!("completing the trailing record should produce a replacement"),
        }
        assert_snapshot_matches_fresh(&reconstructed, &path);
    }

    #[test]
    #[serial]
    fn snapshot_returns_a_cursorless_full_result_for_compressed_rollouts() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let plain = write_snapshot_fixture(&sessions_dir, "snapshot-compressed");
        let body = fs::read(&plain).expect("plain rollout should be readable");
        let compressed =
            sessions_dir.join("rollout-2026-07-29T10-00-00-snapshot-compressed.jsonl.zst");
        fs::write(
            &compressed,
            zstd::encode_all(&body[..], 3).expect("fixture should compress"),
        )
        .expect("compressed rollout should be written");
        fs::remove_file(&plain).expect("plain rollout should be removed");

        match load_session_snapshot(&compressed.to_string_lossy(), Some("ignored"))
            .expect("compressed fallback")
        {
            SessionSnapshotLoad::Full {
                reason,
                messages,
                cursor,
                ..
            } => {
                assert_eq!(reason, "unsupported-source");
                assert!(cursor.is_none());
                assert_snapshot_matches_fresh(&messages, &compressed);
            }
            _ => panic!("compressed rollouts must use a cursorless complete snapshot"),
        }
    }

    fn create_codex_state_db(codex_home: &Path, rows: &[(&str, &str, &str)]) {
        let conn = Connection::open(codex_home.join(STATE_DB_FILENAME))
            .expect("codex state db should be created");
        conn.execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                preview TEXT NOT NULL,
                first_user_message TEXT NOT NULL
            )",
            [],
        )
        .expect("threads table should be created");

        for (id, title, preview) in rows {
            conn.execute(
                "INSERT INTO threads (id, title, preview, first_user_message)
                 VALUES (?1, ?2, ?3, ?3)",
                rusqlite::params![id, title, preview],
            )
            .expect("thread row should be inserted");
        }
    }

    fn write_session_index(codex_home: &Path, entries: &[Value]) {
        let body = entries
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(codex_home.join(SESSION_INDEX_FILENAME), format!("{body}\n"))
            .expect("session index should be written");
    }

    #[test]
    fn map_exec_command_to_bash() {
        assert_eq!(map_codex_tool_name("exec_command"), "Bash");
        assert_eq!(map_codex_tool_name("shell"), "Bash");
        assert_eq!(map_codex_tool_name("write_stdin"), "Bash");
        assert_eq!(map_codex_tool_name("batch_execute"), "batch_execute");
    }

    #[test]
    fn normalize_bash_input_maps_cmd_to_command() {
        let mut input = json!({ "cmd": "pwd && ls -la" });
        normalize_tool_input("Bash", &mut input);
        assert_eq!(
            input.get("command").and_then(Value::as_str),
            Some("pwd && ls -la")
        );
    }

    #[test]
    fn normalize_bash_input_maps_command_array_to_string() {
        let mut input = json!({ "command": ["bash", "-lc", "pwd"] });
        normalize_tool_input("Bash", &mut input);
        assert_eq!(
            input.get("command").and_then(Value::as_str),
            Some("bash -lc pwd")
        );
    }

    #[test]
    fn normalize_tool_output_extracts_wrapped_output() {
        let wrapped = "Chunk ID: abc\nWall time: 0.01 seconds\nOutput:\nhello\nworld";
        let out = normalize_tool_output(Value::String(wrapped.to_string()));
        assert_eq!(out.as_str(), Some("hello\nworld"));
    }

    #[test]
    fn normalize_tool_output_extracts_json_output_field() {
        let out = normalize_tool_output(Value::String(
            r#"{"output":"done","metadata":{"exit_code":0}}"#.to_string(),
        ));
        assert_eq!(out.as_str(), Some("done"));
    }

    #[test]
    fn parse_nested_token_count_totals() {
        let payload = json!({
            "type": "token_count",
            "info": {
                "total_token_usage": {
                    "input_tokens": 120,
                    "output_tokens": 30
                }
            }
        });
        assert_eq!(
            extract_token_totals(&payload),
            Some(CodexTokenUsage {
                input: 120,
                output: 30,
                ..CodexTokenUsage::default()
            })
        );
    }

    #[test]
    fn zero_output_token_snapshots_wait_for_real_model_output() {
        let tmp = TempDir::new().expect("temp dir");
        let rollout_path = tmp
            .path()
            .join("rollout-2026-08-09-zero-token-snapshot.jsonl");
        let lines = [
            json!({"timestamp":"2026-08-09T10:00:00Z","type":"session_meta","payload":{"id":"zero-token-snapshot"}}),
            json!({"timestamp":"2026-08-09T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}),
            json!({"timestamp":"2026-08-09T10:00:02Z","type":"response_item","payload":{"id":"intro","type":"message","role":"assistant","content":[{"type":"output_text","text":"I will inspect it."}]}}),
            json!({"timestamp":"2026-08-09T10:00:03Z","type":"response_item","payload":{"id":"tool-call","type":"custom_tool_call","name":"exec","call_id":"call-1","input":"pwd"}}),
            json!({"timestamp":"2026-08-09T10:00:04Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call-1","output":"done"}}),
            json!({"timestamp":"2026-08-09T10:00:05Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":20}}}}),
            json!({"timestamp":"2026-08-09T10:00:06Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1"}}),
            json!({"timestamp":"2026-08-09T10:00:07Z","type":"compacted","payload":{"replacement_history":[{"type":"summary"}]}}),
            json!({"timestamp":"2026-08-09T10:00:08Z","type":"world_state","payload":{}}),
            json!({"timestamp":"2026-08-09T10:00:09Z","type":"turn_context","payload":{"model":"gpt-5.6-sol"}}),
            json!({"timestamp":"2026-08-09T10:00:10Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":20}}}}),
            json!({"timestamp":"2026-08-09T10:00:11Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}),
            json!({"timestamp":"2026-08-09T10:00:12Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":130,"cached_input_tokens":35,"output_tokens":20}}}}),
            json!({"timestamp":"2026-08-09T10:00:13Z","type":"response_item","payload":{"id":"final","type":"message","role":"assistant","content":[{"type":"output_text","text":"Done."}]}}),
            json!({"timestamp":"2026-08-09T10:00:14Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":180,"cached_input_tokens":45,"output_tokens":30}}}}),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{body}\n")).expect("write rollout");

        let messages = parse_rollout_file(&rollout_path).expect("parse rollout");
        let intro = messages
            .iter()
            .find(|message| message.uuid == "intro")
            .expect("intro message");
        assert!(intro.usage.is_none());

        let tool = messages
            .iter()
            .find(|message| message.uuid == "tool-call")
            .expect("tool call");
        assert_eq!(
            tool.usage.as_ref().and_then(|usage| usage.output_tokens),
            Some(20)
        );

        let final_message = messages
            .iter()
            .find(|message| message.uuid == "final")
            .expect("final message");
        let usage = final_message.usage.as_ref().expect("combined usage");
        assert_eq!(usage.input_tokens, Some(55));
        assert_eq!(usage.cache_read_input_tokens, Some(25));
        assert_eq!(usage.output_tokens, Some(10));
        let inference_usage = final_message
            .inference
            .as_ref()
            .and_then(|inference| inference.usage.as_ref())
            .expect("detailed combined usage");
        assert_eq!(inference_usage.input_tokens, Some(80));
        assert_eq!(inference_usage.cached_input_tokens, Some(25));
        assert_eq!(inference_usage.output_tokens, Some(10));
        assert!(messages.iter().all(|message| {
            message.usage.as_ref().and_then(|usage| usage.output_tokens) != Some(0)
        }));
    }

    #[test]
    #[serial]
    fn snapshot_cursor_preserves_pending_zero_output_usage() {
        let tmp = TempDir::new().expect("temp dir");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout_path = sessions_dir
            .join("rollout-2026-08-09T10-00-00-snapshot-pending-zero-output-usage.jsonl");
        fs::write(&rollout_path, "").expect("empty rollout");
        append_rollout_lines(
            &rollout_path,
            &[
                json!({"timestamp":"2026-08-09T10:00:00Z","type":"session_meta","payload":{"id":"snapshot-pending-zero-output-usage"}}),
                json!({"timestamp":"2026-08-09T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}),
                json!({"timestamp":"2026-08-09T10:00:02Z","type":"response_item","payload":{"id":"first","type":"message","role":"assistant","content":[{"type":"output_text","text":"First."}]}}),
                json!({"timestamp":"2026-08-09T10:00:03Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":20}}}}),
                json!({"timestamp":"2026-08-09T10:00:04Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1"}}),
                json!({"timestamp":"2026-08-09T10:00:05Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}),
                json!({"timestamp":"2026-08-09T10:00:06Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":130,"cached_input_tokens":35,"output_tokens":20}}}}),
                json!({"timestamp":"2026-08-09T10:00:07Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-2"}}),
            ],
        );
        let path_text = rollout_path.to_string_lossy();
        let (mut cached, cursor) =
            match load_session_snapshot(&path_text, None).expect("initial snapshot") {
                SessionSnapshotLoad::Full {
                    messages,
                    cursor: Some(cursor),
                    ..
                } => (messages, cursor),
                _ => panic!("initial snapshot should carry a cursor"),
            };

        append_rollout_lines(
            &rollout_path,
            &[
                json!({"timestamp":"2026-08-09T10:00:08Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-3"}}),
                json!({"timestamp":"2026-08-09T10:00:09Z","type":"response_item","payload":{"id":"final","type":"message","role":"assistant","content":[{"type":"output_text","text":"Final."}]}}),
                json!({"timestamp":"2026-08-09T10:00:10Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":180,"cached_input_tokens":45,"output_tokens":30}}}}),
                json!({"timestamp":"2026-08-09T10:00:11Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-3"}}),
            ],
        );

        match load_session_snapshot(&path_text, Some(&cursor)).expect("usage delta") {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                ..
            } => {
                cached.truncate(replace_from);
                cached.extend(messages);
            }
            _ => panic!("appended usage should produce a replacement"),
        }
        assert_snapshot_matches_fresh(&cached, &rollout_path);
        let final_message = cached
            .iter()
            .find(|message| message.uuid == "final")
            .expect("final message");
        let usage = final_message.usage.as_ref().expect("combined usage");
        assert_eq!(usage.input_tokens, Some(55));
        assert_eq!(usage.cache_read_input_tokens, Some(25));
        assert_eq!(usage.output_tokens, Some(10));
    }

    #[test]
    fn estimates_chatgpt_credits_from_supported_codex_usage() {
        let inference = InferenceMetadata {
            model: Some("gpt-5.6-sol".to_string()),
            model_provider: Some("openai".to_string()),
            service_tier: Some("default".to_string()),
            ..InferenceMetadata::default()
        };
        let usage = CodexTokenUsage {
            input: 1_000,
            cached: Some(800),
            output: 100,
            ..CodexTokenUsage::default()
        };

        let standard = codex_credit_estimate(&inference, usage, Some("prolite"))
            .expect("supported ChatGPT estimate");
        assert_eq!(standard.unit, "credits");
        assert_eq!(standard.kind, "estimated");
        assert_eq!(standard.rate_card_version, CODEX_CREDIT_RATE_CARD_VERSION);
        assert!((standard.value - 0.11).abs() < 1e-12);

        let priority = codex_credit_estimate(
            &InferenceMetadata {
                service_tier: Some("priority".to_string()),
                ..inference
            },
            usage,
            Some("prolite"),
        )
        .expect("supported Fast estimate");
        assert!((priority.value - 0.275).abs() < 1e-12);
    }

    #[test]
    fn omits_codex_credit_estimates_without_complete_billing_evidence() {
        let inference = InferenceMetadata {
            model: Some("gpt-5.6-sol".to_string()),
            model_provider: Some("openai".to_string()),
            service_tier: Some("default".to_string()),
            ..InferenceMetadata::default()
        };
        let usage = CodexTokenUsage {
            input: 1_000,
            output: 100,
            ..CodexTokenUsage::default()
        };

        assert_eq!(codex_credit_estimate(&inference, usage, None), None);
        assert_eq!(
            codex_credit_estimate(
                &InferenceMetadata {
                    model: Some("future-model".to_string()),
                    ..inference.clone()
                },
                usage,
                Some("prolite"),
            ),
            None
        );
        assert_eq!(
            codex_credit_estimate(
                &InferenceMetadata {
                    model_provider: Some("custom".to_string()),
                    ..inference.clone()
                },
                usage,
                Some("prolite"),
            ),
            None
        );
        assert_eq!(
            codex_credit_estimate(
                &InferenceMetadata {
                    service_tier: Some("future-tier".to_string()),
                    ..inference
                },
                usage,
                Some("prolite"),
            ),
            None
        );
    }

    #[test]
    fn normalizes_authoritative_turn_inference_metadata() {
        let tmp = TempDir::new().expect("temp dir");
        let rollout_path = tmp.path().join("rollout-2026-07-22-test-session.jsonl");
        let lines = [
            json!({"timestamp":"2026-07-22T10:00:00Z","type":"session_meta","payload":{"id":"test-session"}}),
            json!({"timestamp":"2026-07-22T10:00:01Z","type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{
                "model":"gpt-5.6-sol","model_provider_id":"openai","service_tier":"default",
                "reasoning_effort":"high","reasoning_summary":"none","personality":"pragmatic",
                "collaboration_mode":{"mode":"default"}
            }}}),
            json!({"timestamp":"2026-07-22T10:00:02Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1","model_context_window":258400,"collaboration_mode_kind":"default"}}),
            json!({"timestamp":"2026-07-22T10:00:03Z","type":"turn_context","payload":{"turn_id":"turn-1","model":"gpt-5.6-sol","effort":"high","summary":"auto"}}),
            json!({"timestamp":"2026-07-22T10:00:04Z","type":"response_item","payload":{"id":"a1","type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}}),
            json!({"timestamp":"2026-07-22T10:00:05Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{
                "input_tokens":100,"cached_input_tokens":40,"cache_write_input_tokens":3,
                "output_tokens":20,"reasoning_output_tokens":7
            }},"rate_limits":{"plan_type":"prolite"}}}),
            json!({"timestamp":"2026-07-22T10:00:06Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","duration_ms":1500,"time_to_first_token_ms":250}}),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{body}\n")).expect("write rollout");

        let messages = parse_rollout_file(&rollout_path).expect("parse rollout");
        let assistant = messages
            .iter()
            .find(|message| message.message_type == "assistant")
            .expect("assistant");
        let inference = assistant.inference.as_ref().expect("inference metadata");
        assert_eq!(inference.model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(inference.model_provider.as_deref(), Some("openai"));
        assert_eq!(inference.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(inference.reasoning_summary.as_deref(), Some("none"));
        assert_eq!(inference.service_tier.as_deref(), Some("default"));
        assert_eq!(inference.context_window, Some(258_400));
        assert_eq!(inference.interaction_mode.as_deref(), Some("default"));
        assert_eq!(inference.personality.as_deref(), Some("pragmatic"));
        assert_eq!(inference.duration_ms, Some(1500));
        assert_eq!(inference.time_to_first_token_ms, Some(250));
        assert_eq!(
            inference
                .usage
                .as_ref()
                .and_then(|usage| usage.input_tokens),
            Some(100)
        );
        assert_eq!(
            inference
                .usage
                .as_ref()
                .and_then(|usage| usage.reasoning_output_tokens),
            Some(7)
        );
        let cost = inference.cost.as_ref().expect("credit estimate");
        assert_eq!(cost.unit, "credits");
        assert_eq!(cost.kind, "estimated");
        assert_eq!(cost.rate_card_version, CODEX_CREDIT_RATE_CARD_VERSION);
        assert!((cost.value - 0.023).abs() < 1e-12);
    }

    #[test]
    fn normalize_custom_tool_input_wraps_apply_patch_text() {
        let mut input = Value::String("*** Begin Patch".to_string());
        normalize_custom_tool_input("apply_patch", &mut input);
        assert_eq!(
            input.get("patch").and_then(Value::as_str),
            Some("*** Begin Patch")
        );
    }

    #[test]
    fn normalize_web_search_input_extracts_query_and_type() {
        let input = normalize_web_search_input(json!({
            "type": "search",
            "query": "codex parser",
            "queries": ["codex parser", "codex rollout"]
        }));
        assert_eq!(
            input.get("query").and_then(Value::as_str),
            Some("codex parser")
        );
        assert_eq!(
            input.get("action_type").and_then(Value::as_str),
            Some("search")
        );
        assert!(input.get("queries").is_some());
    }

    #[test]
    fn convert_content_array_preserves_remote_and_local_image_locator_kinds() {
        let converted = convert_codex_content_array(
            Some(&json!([
                {
                    "type": "input_image",
                    "image_url": "data:image/png;base64,abc"
                },
                {
                    "type": "local_image",
                    "path": "C:\\screenshots\\local.png"
                }
            ])),
            None,
        )
        .expect("content should be converted");

        let arr = converted
            .as_array()
            .expect("converted content should be an array");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0].get("type").and_then(Value::as_str), Some("image"));
        assert_eq!(
            arr[0]
                .get("source")
                .and_then(|v| v.get("url"))
                .and_then(Value::as_str),
            Some("data:image/png;base64,abc")
        );
        assert_eq!(
            arr[1].get("source"),
            Some(&json!({
                "type": "path",
                "path": "C:\\screenshots\\local.png"
            }))
        );
    }

    #[test]
    fn legacy_user_event_preserves_remote_and_local_image_locator_kinds() {
        let content = legacy_user_event_content(&json!({
            "message": "Inspect both images.",
            "images": ["https://example.test/remote.png"],
            "local_images": ["C:\\screenshots\\local.png"]
        }))
        .expect("legacy user content should be converted");

        assert_eq!(
            content,
            json!([
                { "type": "text", "text": "Inspect both images." },
                {
                    "type": "image",
                    "source": { "type": "url", "url": "https://example.test/remote.png" }
                },
                {
                    "type": "image",
                    "source": { "type": "path", "path": "C:\\screenshots\\local.png" }
                }
            ])
        );
    }

    const PASTE_PATH: &str = "C:\\Users\\person\\.codex/attachments/d5aa3020-8ebb-49f9-b5fd-c1cfa3374e3a/Pasted text.txt";

    #[test]
    fn pasted_prompt_note_normalizes_matched_and_standalone_user_events_once() {
        let body = "  There was some issue it seems.\r\n\r\nKeep this line.  \r\n";
        let text = format!("\n# Files pasted by the user:\n\n## \"npm notice: private preview…\": {PASTE_PATH}\n\n## My request:\n{body}");
        let event = json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-1","item":{
            "type":"UserMessage","id":"user-1","client_id":"client-1","content":[{"type":"text","text":text}]
        }}});
        let mut raw = user_message_line("2026-12-27T10:00:00Z", &text);
        raw["payload"]["internal_chat_message_metadata_passthrough"] = json!({"turn_id":"turn-1"});
        for events in [vec![raw, event.clone()], vec![event]] {
            let dir = TempDir::new().unwrap();
            let path = write_rollout_lines(dir.path(), "rollout.jsonl", &events);
            let messages = parse_rollout_file(&path).unwrap();
            assert_eq!(messages.len(), 1);
            let message = &messages[0];
            assert_eq!(message.subtype.as_deref(), Some(AUTHORED_USER_SUBTYPE));
            assert_eq!(message.uuid, "user-1");
            assert_eq!(message.content, Some(json!([{"type":"text","text":body}])));
            assert_eq!(
                message.data,
                Some(json!({
                    "providerTurnId":"turn-1","clientMessageId":"client-1",
                    "promptArtifacts":[{"kind":"note","name":"Pasted text.txt",
                        "sourcePathSha256":format!("{:x}", Sha256::digest(PASTE_PATH.replace('\\', "/")))}]
                }))
            );
        }
    }

    #[test]
    fn pasted_prompt_note_keeps_order_images_and_empty_prompts() {
        let second =
            "/home/person/.codex/attachments/b4d80bf2-7006-4d93-bafe-fa818084cd0e/Pasted text.txt";
        let text = format!("# Files pasted by the user:\r\n\r\n## \"A\": {PASTE_PATH}\r\n\r\n## \"B\": {second}\r\n\r\n## My request:\r\n");
        let item = json!({"type":"message","role":"user","content":[
            {"type":"input_text","text":text},{"type":"input_image","image_url":"data:image/png;base64,AAAA"}
        ]});
        let message = convert_codex_item(&item, "session", None, "now", &mut 0).unwrap();
        let data = message.data.unwrap();
        let notes = data["promptArtifacts"].as_array().unwrap();
        assert_eq!(notes.len(), 2);
        assert_ne!(notes[0]["sourcePathSha256"], notes[1]["sourcePathSha256"]);
        assert_eq!(
            notes[1]["sourcePathSha256"],
            format!("{:x}", Sha256::digest(second))
        );
        assert_eq!(
            message.content,
            Some(
                json!([{"type":"image","source":{"type":"url","url":"data:image/png;base64,AAAA"}}])
            )
        );
    }

    #[test]
    fn pasted_prompt_note_preserves_unverified_wrappers_verbatim() {
        let text = format!(
            "# Files pasted by the user:\n\n## \"A\": {PASTE_PATH}\n\n## My request:\nBody"
        );
        for invalid in [
            format!("authored heading\n{text}"),
            text.replace("\"A\"", "A"),
            text.replace("Pasted text.txt", "other.txt"),
            text.replace("d5aa3020-", "bad-"),
            text.replace("/attachments/", "/elsewhere/"),
            text.replace("C:\\Users\\", "Users\\"),
            text.replace("## My request:", "## My request for Codex:"),
            text.replace(
                "## My request:",
                "## \"B\": /tmp/non-note.txt\n## My request:",
            ),
            text.replace("## My request:", ""),
        ] {
            let item = json!({"type":"message","role":"user","content":[{"type":"input_text","text":invalid}]});
            let message = convert_codex_item(&item, "session", None, "now", &mut 0).unwrap();
            assert_eq!(
                message.content,
                Some(json!([{"type":"text","text":invalid}]))
            );
            assert!(message.data.is_none());
        }
    }

    #[test]
    fn pasted_prompt_note_emits_safe_artifact_metadata() {
        let digest = format!("{:x}", Sha256::digest("C:/Users/person/.codex/attachments/d5aa3020-8ebb-49f9-b5fd-c1cfa3374e3a/pasted-text.txt"));
        let content = json!([{
            "type": "input_text",
            "text": "\n# Files mentioned by the user:\n\n## Build output: C:\\Users\\person\\.codex/attachments/d5aa3020-8ebb-49f9-b5fd-c1cfa3374e3a/pasted-text.txt\n\nThe attached pasted text file(s) contain the user's request. Read and act on that content.\n\n## My request for Codex:\n\n"
        }]);

        let carrier = codex_prompt_artifact_carrier(Some(&content))
            .expect("complete pasted-note wrapper should be detected");
        assert_eq!(
            carrier.data,
            json!({
                "promptArtifacts": [{
                    "kind": "note",
                    "name": "pasted-text.txt",
                    "sourcePathSha256": digest,
                    "label": "Build output"
                }]
            })
        );
        assert_eq!(carrier.request_body, "");
        let serialized = serde_json::to_string(&carrier.data).unwrap();
        assert!(!serialized.contains("Users"));
        assert!(!serialized.contains("d5aa3020"));

        let mut counter = 0;
        let mut message = convert_codex_item(
            &json!({ "type": "message", "role": "user", "content": content }),
            "session-1",
            None,
            "2026-07-21T12:00:00Z",
            &mut counter,
        )
        .expect("user message should be converted");
        merge_codex_message_provenance(
            &mut message,
            Some("turn-with-pasted-note"),
            Some("client-with-pasted-note"),
        );
        assert_eq!(
            message.data,
            Some(json!({
                "promptArtifacts": [{
                    "kind": "note",
                    "name": "pasted-text.txt",
                    "sourcePathSha256": digest,
                    "label": "Build output"
                }],
                "providerTurnId": "turn-with-pasted-note",
                "clientMessageId": "client-with-pasted-note"
            }))
        );
        assert!(message.content.is_none());
    }

    #[test]
    fn ordinary_prompt_files_emit_safe_artifact_metadata() {
        let content = json!([{
            "type": "input_text",
            "text": "\n# Files mentioned by the user:\n\n## Claude-Rust vs Go compilation speed.md: e:\\Programas\\Artificial Intelligence (Ai)\\Claude\\My Commit Message Generator\\Claude-Rust vs Go compilation speed.md\n\n## schema.sql: /home/person/project/schema.sql\n\n## My request for Codex:\nUse these files.\n"
        }]);

        let carrier = codex_prompt_artifact_carrier(Some(&content))
            .expect("complete file wrapper should be detected");
        assert_eq!(
            carrier.data,
            json!({
                "promptArtifacts": [
                    {
                        "kind": "file",
                        "name": "Claude-Rust vs Go compilation speed.md"
                    },
                    {
                        "kind": "file",
                        "name": "schema.sql"
                    }
                ]
            })
        );
        assert_eq!(carrier.request_body, "Use these files.\n");
        let serialized = serde_json::to_string(&carrier.data).unwrap();
        assert!(!serialized.contains("Programas"));
        assert!(!serialized.contains("/home/person"));

        let mut counter = 0;
        let message = convert_codex_item(
            &json!({ "type": "message", "role": "user", "content": content }),
            "session-1",
            None,
            "2026-07-22T21:11:44Z",
            &mut counter,
        )
        .expect("user message should be converted");
        assert_eq!(
            message.data,
            Some(json!({
                "promptArtifacts": [
                    {
                        "kind": "file",
                        "name": "Claude-Rust vs Go compilation speed.md"
                    },
                    {
                        "kind": "file",
                        "name": "schema.sql"
                    }
                ]
            }))
        );
        assert_eq!(
            message.content,
            Some(json!([{
                "type": "text",
                "text": "Use these files.\n"
            }]))
        );
    }

    #[test]
    fn prompt_artifacts_require_the_complete_owned_wrapper() {
        let mentioned = json!([{
            "type": "input_text",
            "text": "The log mentions C:\\tmp\\attachments\\d5aa3020-8ebb-49f9-b5fd-c1cfa3374e3a\\pasted-text.txt"
        }]);
        let outside = json!([{
            "type": "input_text",
            "text": "# Files mentioned by the user:\n\n## Build output: C:\\tmp\\pasted-text.txt\n\nThe attached pasted text file(s) contain the user's request. Read and act on that content.\n\n## My request for Codex:\n"
        }]);
        let relative = json!([{
            "type": "input_text",
            "text": "# Files mentioned by the user:\n\n## report.md: docs/report.md\n\n## My request for Codex:\n"
        }]);
        let mismatched = json!([{
            "type": "input_text",
            "text": "# Files mentioned by the user:\n\n## report.md: C:\\project\\other.md\n\n## My request for Codex:\n"
        }]);
        let incomplete = json!([{
            "type": "input_text",
            "text": "# Files mentioned by the user:\n\n## report.md: C:\\project\\report.md\n"
        }]);

        assert!(codex_prompt_artifact_carrier(Some(&mentioned)).is_none());
        assert!(codex_prompt_artifact_carrier(Some(&outside)).is_none());
        assert!(codex_prompt_artifact_carrier(Some(&relative)).is_none());
        assert!(codex_prompt_artifact_carrier(Some(&mismatched)).is_none());
        assert!(codex_prompt_artifact_carrier(Some(&incomplete)).is_none());

        let original_text = mismatched[0]["text"]
            .as_str()
            .expect("test input should contain text");
        let mut counter = 0;
        let message = convert_codex_item(
            &json!({ "type": "message", "role": "user", "content": mismatched }),
            "session-1",
            None,
            "2026-07-22T21:11:44Z",
            &mut counter,
        )
        .expect("unrecognized user prose should still be converted");
        assert_eq!(message.data, None);
        assert_eq!(
            message.content,
            Some(json!([{
                "type": "text",
                "text": original_text
            }]))
        );
    }

    #[test]
    fn convert_custom_tool_call_to_tool_use() {
        let mut counter = 0u64;
        let msg = convert_codex_item(
            &json!({
                "type": "custom_tool_call",
                "name": "apply_patch",
                "call_id": "call_patch_1",
                "input": "*** Begin Patch"
            }),
            "session-1",
            None,
            "2026-02-19T12:00:00Z",
            &mut counter,
        )
        .expect("custom_tool_call should be converted");

        assert_eq!(msg.message_type, "assistant");
        let arr = msg
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("content should be an array");
        assert_eq!(arr[0].get("type").and_then(Value::as_str), Some("tool_use"));
        assert_eq!(
            arr[0].get("name").and_then(Value::as_str),
            Some("apply_patch")
        );
        assert_eq!(
            arr[0]
                .get("input")
                .and_then(|v| v.get("patch"))
                .and_then(Value::as_str),
            Some("*** Begin Patch")
        );
    }

    #[test]
    fn convert_parallel_agent_function_calls_preserves_protocol_fields() {
        let fixtures = [
            (
                json!({
                    "type": "function_call",
                    "name": "spawn_agent",
                    "call_id": "call_spawn_1",
                    "arguments": "{\"message\":\"Check the API\"}"
                }),
                "spawn_agent",
            ),
            (
                json!({
                    "type": "function_call",
                    "name": "wait_agent",
                    "call_id": "call_wait_1",
                    "arguments": "{\"targets\":[\"agent-1\",\"agent-2\"]}"
                }),
                "wait_agent",
            ),
        ];
        let mut counter = 0u64;

        for (item, expected_name) in fixtures {
            let msg = convert_codex_item(
                &item,
                "session-1",
                None,
                "2026-07-07T00:00:00Z",
                &mut counter,
            )
            .expect("collaboration function call should be converted");
            let block = msg
                .content
                .as_ref()
                .and_then(Value::as_array)
                .and_then(|blocks| blocks.first())
                .expect("tool use block should exist");

            assert_eq!(block["type"], "tool_use");
            assert_eq!(block["name"], expected_name);
            assert!(block["input"].is_object());
        }
    }

    #[test]
    fn convert_custom_tool_call_output_to_tool_result() {
        let mut counter = 0u64;
        let msg = convert_codex_item(
            &json!({
                "type": "custom_tool_call_output",
                "call_id": "call_patch_1",
                "output": "{\"output\":\"Success. Updated files\",\"metadata\":{\"exit_code\":0}}"
            }),
            "session-1",
            None,
            "2026-02-19T12:00:01Z",
            &mut counter,
        )
        .expect("custom_tool_call_output should be converted");

        assert_eq!(msg.message_type, "user");
        let arr = msg
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("content should be an array");
        assert_eq!(
            arr[0].get("type").and_then(Value::as_str),
            Some("tool_result")
        );
        assert_eq!(
            arr[0].get("tool_use_id").and_then(Value::as_str),
            Some("call_patch_1")
        );
        assert_eq!(
            arr[0].get("content").and_then(Value::as_str),
            Some("Success. Updated files")
        );
    }

    #[test]
    fn convert_web_search_call_to_web_search_tool_use() {
        let mut counter = 0u64;
        let msg = convert_codex_item(
            &json!({
                "type": "web_search_call",
                "action": {
                    "type": "open_page",
                    "url": "https://example.com"
                }
            }),
            "session-1",
            None,
            "2026-02-19T12:00:02Z",
            &mut counter,
        )
        .expect("web_search_call should be converted");

        assert_eq!(msg.message_type, "assistant");
        let arr = msg
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("content should be an array");
        assert_eq!(arr[0].get("type").and_then(Value::as_str), Some("tool_use"));
        assert_eq!(
            arr[0].get("name").and_then(Value::as_str),
            Some("WebSearch")
        );
        assert_eq!(
            arr[0]
                .get("input")
                .and_then(|v| v.get("query"))
                .and_then(Value::as_str),
            Some("https://example.com")
        );
    }

    #[test]
    fn merge_tool_result_into_previous_tool_use_message() {
        let mut messages = vec![build_codex_message(
            "assistant-1".to_string(),
            "session-1",
            "2026-02-19T12:00:00Z".to_string(),
            "assistant",
            Some("assistant"),
            Some(json!([{
                "type": "tool_use",
                "id": "call_abc",
                "name": "Bash",
                "input": { "command": "pwd" }
            }])),
            None,
        )];

        let result_msg = build_codex_message(
            "user-1".to_string(),
            "session-1",
            "2026-02-19T12:00:01Z".to_string(),
            "user",
            Some("user"),
            Some(json!([{
                "type": "tool_result",
                "tool_use_id": "call_abc",
                "content": "ok"
            }])),
            None,
        );

        assert!(try_merge_tool_result_into_previous(
            &mut messages,
            &result_msg
        ));
        let merged_arr = messages[0]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("assistant message content should be an array");
        assert_eq!(merged_arr.len(), 2);
        assert_eq!(
            merged_arr[1].get("type").and_then(Value::as_str),
            Some("tool_result")
        );
    }

    #[test]
    fn merge_indexes_authoritative_view_image_payload_without_copying_it() {
        let path = r"C:\Users\Example\AppData\Local\Temp\result.png";
        let source = "data:image/png;base64,iVBORw0KGgo=";
        let mut messages = vec![build_codex_message(
            "assistant-image".to_string(),
            "session-1",
            "2026-08-17T12:00:00Z".to_string(),
            "assistant",
            Some("assistant"),
            Some(json!([{
                "type": "tool_use",
                "id": "call-image",
                "name": "exec",
                "input": {
                    "input": format!(
                        "const r = await tools.view_image({{path:{}}}); image(r.image_url);",
                        serde_json::to_string(path).unwrap()
                    )
                }
            }])),
            None,
        )];
        merge_codex_message_provenance(&mut messages[0], Some("turn-33"), None);
        let result_msg = build_codex_message(
            "user-image".to_string(),
            "session-1",
            "2026-08-17T12:00:01Z".to_string(),
            "user",
            Some("user"),
            Some(json!([{
                "type": "tool_result",
                "tool_use_id": "call-image",
                "content": [
                    { "type": "input_text", "text": "Image Size: 10x10." },
                    { "type": "input_image", "image_url": source }
                ]
            }])),
            None,
        );

        assert!(try_merge_tool_result_into_previous(
            &mut messages,
            &result_msg
        ));
        let artifacts = messages[0]
            .data
            .as_ref()
            .and_then(|data| data.get("imageArtifacts"))
            .and_then(Value::as_array)
            .expect("image artifact index should be present");
        assert_eq!(artifacts.len(), 1);
        let artifact = &artifacts[0];
        assert_eq!(artifact["version"], 1);
        assert_eq!(artifact["providerTurnId"], "turn-33");
        assert_eq!(artifact["sourceMessageUuid"], "assistant-image");
        assert_eq!(artifact["toolCallId"], "call-image");
        assert_eq!(artifact["toolResultContentIndex"], 1);
        assert_eq!(artifact["mediaType"], "image/png");
        assert_eq!(artifact["byteLength"], 8);
        assert_eq!(
            artifact["sha256"],
            format!("{:x}", Sha256::digest(b"\x89PNG\r\n\x1a\n"))
        );
        assert_eq!(artifact["correlation"]["kind"], "local_path");
        assert_eq!(artifact["correlation"]["value"], path);
        assert!(artifact.get("source").is_none());
        assert!(artifact.get("image_url").is_none());

        let merged = messages[0]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("merged content should remain available");
        assert_eq!(merged[1]["content"][1]["image_url"], source);
    }

    #[test]
    fn image_artifact_requires_exact_provider_turn_ownership() {
        let mut messages = vec![build_codex_message(
            "assistant-image".to_string(),
            "session-1",
            "2026-08-17T12:00:00Z".to_string(),
            "assistant",
            Some("assistant"),
            Some(json!([{
                "type": "tool_use",
                "id": "call-image",
                "name": "view_image",
                "input": { "path": "C:\\Temp\\result.png" }
            }])),
            None,
        )];
        let result_msg = build_codex_message(
            "user-image".to_string(),
            "session-1",
            "2026-08-17T12:00:01Z".to_string(),
            "user",
            Some("user"),
            Some(json!([{
                "type": "tool_result",
                "tool_use_id": "call-image",
                "content": [{
                    "type": "input_image",
                    "image_url": "data:image/png;base64,iVBORw0KGgo="
                }]
            }])),
            None,
        );

        assert!(try_merge_tool_result_into_previous(
            &mut messages,
            &result_msg
        ));
        assert!(messages[0]
            .data
            .as_ref()
            .and_then(|data| data.get("imageArtifacts"))
            .is_none());
        assert_eq!(
            messages[0]
                .content
                .as_ref()
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(2)
        );
    }

    #[test]
    fn view_image_locator_rejects_ambiguous_or_non_literal_exec_calls() {
        assert_eq!(
            codex_view_image_locator(&json!({
                "name": "view_image",
                "input": { "path": "C:\\Temp\\direct.png" }
            })),
            Some(r"C:\Temp\direct.png".to_string())
        );
        assert!(codex_view_image_locator(&json!({
            "name": "exec",
            "input": { "input": "tools.view_image({path:first}); tools.view_image({path:\"second.png\"});" }
        }))
        .is_none());
        assert!(codex_view_image_locator(&json!({
            "name": "exec",
            "input": { "input": "tools.view_image({path:someVariable});" }
        }))
        .is_none());
    }

    #[test]
    fn batched_view_image_locator_requires_a_complete_literal_binding_and_emission_bijection() {
        let reordered = r#"const [first, second] = await Promise.all([tools.view_image({path:"first.png"}), tools.view_image({path:"second.png"})]); image(second.image_url); image(first.image_url);"#;
        assert_eq!(
            codex_batched_view_image_locators(reordered),
            Some(vec!["second.png".to_string(), "first.png".to_string()])
        );

        for rejected in [
            r#"const [first, second] = await Promise.all([tools.view_image({path:firstPath}), tools.view_image({path:"second.png"})]); image(first.image_url); image(second.image_url);"#,
            r#"const [first, second] = await Promise.all([tools.view_image({path:"first" + suffix}), tools.view_image({path:"second.png"})]); image(first.image_url); image(second.image_url);"#,
            r#"const [first, second] = await Promise.all([tools.view_image({meta:{path:"wrong.png"}}), tools.view_image({path:"second.png"})]); image(first.image_url); image(second.image_url);"#,
            r#"const [first, second] = await Promise.all([tools.view_image({path:"first.png"}), tools.view_image({path:"second.png"})]); image(first.image_url);"#,
            r#"const [first, second] = await Promise.all([tools.view_image({path:"first.png"}), tools.view_image({path:"second.png"})]); image(first.image_url); image(first.image_url);"#,
            r#"const [first, second] = await Promise.all([tools.view_image({path:"first.png"}), tools.view_image({path:"second.png"})]); image(first.image_url); image(second.image_url); text("extra");"#,
        ] {
            assert!(codex_batched_view_image_locators(rejected).is_none());
        }
    }

    #[test]
    fn batched_view_image_locator_accepts_an_exact_result_array_emission_loop() {
        let ordered = r#"const results = await Promise.all([tools.view_image({path:"first.png"}), tools.view_image({path:"second.png"})]); for (const r of results) image(r.image_url);"#;
        assert_eq!(
            codex_batched_view_image_locators(ordered),
            Some(vec!["first.png".to_string(), "second.png".to_string()])
        );

        for rejected in [
            r#"const results = await Promise.all([tools.view_image({path:firstPath}), tools.view_image({path:"second.png"})]); for (const r of results) image(r.image_url);"#,
            r#"const results = await Promise.all([tools.view_image({path:"first.png"}), tools.view_image({path:"second.png"})]); for (const r of results.toReversed()) image(r.image_url);"#,
            r#"const results = await Promise.all([tools.view_image({path:"first.png"}), tools.view_image({path:"second.png"})]); for (const r of results) image(other.image_url);"#,
            r#"const results = await Promise.all([tools.view_image({path:"first.png"}), tools.view_image({path:"second.png"})]); for (const r of results) { image(r.image_url); }"#,
            r#"const results = await Promise.all([tools.view_image({path:"first.png"}), tools.view_image({path:"second.png"})]); for (const r of results) image(r.image_url); text("extra");"#,
        ] {
            assert!(codex_batched_view_image_locators(rejected).is_none());
        }
    }

    #[test]
    fn merge_correlates_structurally_provable_batched_view_images_per_output_block() {
        let first_path = r"C:\Temp\comparison-full-size.png";
        let second_path = r"C:\Temp\comparison-16px.png";
        let first_source = format!(
            "data:image/png;base64,{}",
            BASE64_STANDARD.encode(b"\x89PNG\r\n\x1a\nfirst")
        );
        let second_source = format!(
            "data:image/png;base64,{}",
            BASE64_STANDARD.encode(b"\x89PNG\r\n\x1a\nsecond")
        );
        let source = format!(
            "const [full, small] = await Promise.all([\n  tools.view_image({{path:{}, detail:\"original\"}}),\n  tools.view_image({{path:{}, detail:\"original\"}})\n]);\nimage(full.image_url);\nimage(small.image_url);",
            serde_json::to_string(first_path).unwrap(),
            serde_json::to_string(second_path).unwrap()
        );
        let mut messages = vec![build_codex_message(
            "assistant-batch".to_string(),
            "session-1",
            "2026-08-27T12:00:00Z".to_string(),
            "assistant",
            Some("assistant"),
            Some(json!([{
                "type": "tool_use",
                "id": "call-batch",
                "name": "exec",
                "input": { "input": source }
            }])),
            None,
        )];
        merge_codex_message_provenance(&mut messages[0], Some("turn-8"), None);
        let result_msg = build_codex_message(
            "user-batch".to_string(),
            "session-1",
            "2026-08-27T12:00:01Z".to_string(),
            "user",
            Some("user"),
            Some(json!([{
                "type": "tool_result",
                "tool_use_id": "call-batch",
                "content": [
                    { "type": "input_text", "text": "Two images." },
                    { "type": "input_image", "image_url": first_source },
                    { "type": "input_image", "image_url": second_source }
                ]
            }])),
            None,
        );

        assert!(try_merge_tool_result_into_previous(
            &mut messages,
            &result_msg
        ));
        let artifacts = messages[0].data.as_ref().unwrap()["imageArtifacts"]
            .as_array()
            .expect("batched artifacts should be indexed");
        assert_eq!(artifacts.len(), 2);
        assert_eq!(artifacts[0]["toolResultContentIndex"], 1);
        assert_eq!(artifacts[0]["correlation"]["value"], first_path);
        assert_eq!(artifacts[1]["toolResultContentIndex"], 2);
        assert_eq!(artifacts[1]["correlation"]["value"], second_path);
    }

    #[test]
    fn rollout_indexes_completed_image_generation_events_as_presented_canvas_artifacts() {
        let temp = TempDir::new().expect("temp directory should be created");
        let first = BASE64_STANDARD.encode(b"\x89PNG\r\n\x1a\ncanvas-first");
        let second = BASE64_STANDARD.encode(b"\x89PNG\r\n\x1a\ncanvas-second");
        let ignored = BASE64_STANDARD.encode(b"\x89PNG\r\n\x1a\nfailed");
        let path = write_rollout_lines(
            temp.path(),
            "rollout-2026-08-27T12-00-00-00000000-0000-0000-0000-000000000008.jsonl",
            &[
                json!({
                    "timestamp": "2026-08-27T12:00:00Z",
                    "type": "session_meta",
                    "payload": { "id": "00000000-0000-0000-0000-000000000008" }
                }),
                json!({
                    "timestamp": "2026-08-27T12:00:01Z",
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-8" }
                }),
                json!({
                    "timestamp": "2026-08-27T12:00:02Z",
                    "type": "event_msg",
                    "payload": {
                        "type": "image_generation_end",
                        "call_id": "exec-canvas-first",
                        "status": "completed",
                        "result": first,
                        "saved_path": "C:\\Users\\Example\\.codex\\generated_images\\session\\exec-canvas-first.png"
                    }
                }),
                json!({
                    "timestamp": "2026-08-27T12:00:03Z",
                    "type": "event_msg",
                    "payload": {
                        "type": "image_generation_end",
                        "call_id": "exec-canvas-failed",
                        "status": "failed",
                        "result": ignored,
                        "saved_path": "C:\\Users\\Example\\.codex\\generated_images\\session\\exec-canvas-failed.png"
                    }
                }),
                json!({
                    "timestamp": "2026-08-27T12:00:04Z",
                    "type": "event_msg",
                    "payload": {
                        "type": "image_generation_end",
                        "call_id": "exec-canvas-second",
                        "status": "completed",
                        "result": second,
                        "saved_path": "C:\\Users\\Example\\.codex\\generated_images\\session\\exec-canvas-second.png"
                    }
                }),
                json!({
                    "timestamp": "2026-08-27T12:00:05Z",
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-8" }
                }),
            ],
        );

        let messages = parse_rollout_file(&path).expect("rollout should parse");
        let canvas_messages = messages
            .iter()
            .filter(|message| {
                message
                    .data
                    .as_ref()
                    .and_then(|data| data.get("imageArtifacts"))
                    .is_some_and(|artifacts| {
                        artifacts.as_array().is_some_and(|artifacts| {
                            artifacts.iter().any(|artifact| {
                                artifact.get("sourceKind").and_then(Value::as_str)
                                    == Some("provider_rendered_image")
                            })
                        })
                    })
            })
            .collect::<Vec<_>>();
        assert_eq!(canvas_messages.len(), 2);
        for (index, message) in canvas_messages.iter().enumerate() {
            assert_eq!(
                message
                    .data
                    .as_ref()
                    .and_then(|data| data.get("providerTurnId"))
                    .and_then(Value::as_str),
                Some("turn-8")
            );
            let artifact = &message.data.as_ref().unwrap()["imageArtifacts"][0];
            assert_eq!(artifact["version"], 1);
            assert_eq!(artifact["sourceMessageUuid"], message.uuid);
            assert_eq!(artifact["sourceContentIndex"], 0);
            assert_eq!(artifact["sourceKind"], "provider_rendered_image");
            assert_eq!(artifact["presentationKind"], "canvas");
            assert_eq!(
                artifact["toolCallId"],
                if index == 0 {
                    "exec-canvas-first"
                } else {
                    "exec-canvas-second"
                }
            );
            assert_eq!(message.message_type, "progress");
            assert_eq!(message.content.as_ref().unwrap()[0]["type"], "image");
        }
    }

    #[test]
    fn rollout_omits_canvas_artifacts_when_task_ownership_overlaps() {
        let temp = TempDir::new().expect("temp directory should be created");
        let result = BASE64_STANDARD.encode(b"\x89PNG\r\n\x1a\nambiguous");
        let path = write_rollout_lines(
            temp.path(),
            "rollout-2026-08-27T12-00-00-00000000-0000-0000-0000-000000000009.jsonl",
            &[
                json!({
                    "timestamp": "2026-08-27T12:00:00Z",
                    "type": "session_meta",
                    "payload": { "id": "00000000-0000-0000-0000-000000000009" }
                }),
                json!({
                    "timestamp": "2026-08-27T12:00:01Z",
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-a" }
                }),
                json!({
                    "timestamp": "2026-08-27T12:00:02Z",
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-b" }
                }),
                json!({
                    "timestamp": "2026-08-27T12:00:03Z",
                    "type": "event_msg",
                    "payload": {
                        "type": "image_generation_end",
                        "call_id": "exec-canvas-ambiguous",
                        "status": "completed",
                        "result": result,
                        "saved_path": "C:\\Users\\Example\\.codex\\generated_images\\session\\exec-canvas-ambiguous.png"
                    }
                }),
                json!({
                    "timestamp": "2026-08-27T12:00:04Z",
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-b" }
                }),
                json!({
                    "timestamp": "2026-08-27T12:00:05Z",
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-a" }
                }),
            ],
        );

        let messages = parse_rollout_file(&path).expect("rollout should parse");
        assert!(messages.iter().all(|message| {
            message
                .data
                .as_ref()
                .and_then(|data| data.get("imageArtifacts"))
                .is_none()
        }));
    }

    #[test]
    fn image_data_url_requires_matching_supported_image_bytes() {
        assert_eq!(
            decode_image_data_url("data:image/png;base64,iVBORw0KGgo=")
                .map(|(media_type, bytes)| (media_type, bytes.len())),
            Some(("image/png", 8))
        );
        assert!(decode_image_data_url("data:image/jpeg;base64,iVBORw0KGgo=").is_none());
        assert!(decode_image_data_url("data:image/png;base64,aW1hZ2UtYnl0ZXM=").is_none());
        assert!(decode_image_data_url("data:text/plain;base64,aW1hZ2U=").is_none());
    }

    #[test]
    fn rollout_indexes_view_image_artifact_under_the_single_active_turn() {
        let temp = TempDir::new().expect("temp directory should be created");
        let path = write_rollout_lines(
            temp.path(),
            "rollout-2026-08-17T12-00-00-00000000-0000-0000-0000-000000000033.jsonl",
            &[
                json!({
                    "timestamp": "2026-08-17T12:00:00Z",
                    "type": "session_meta",
                    "payload": { "id": "00000000-0000-0000-0000-000000000033" }
                }),
                json!({
                    "timestamp": "2026-08-17T12:00:01Z",
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-33" }
                }),
                json!({
                    "timestamp": "2026-08-17T12:00:02Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": "Inspect it." }],
                        "internal_chat_message_metadata_passthrough": { "turn_id": "turn-33" }
                    }
                }),
                json!({
                    "timestamp": "2026-08-17T12:00:03Z",
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call",
                        "name": "exec",
                        "call_id": "call-image",
                        "input": "const r = await tools.view_image({path:\"C:\\\\Temp\\\\result.png\"}); image(r.image_url);"
                    }
                }),
                json!({
                    "timestamp": "2026-08-17T12:00:04Z",
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call_output",
                        "call_id": "call-image",
                        "output": [
                            { "type": "input_text", "text": "Image Size: 10x10." },
                            { "type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo=" }
                        ]
                    }
                }),
                json!({
                    "timestamp": "2026-08-17T12:00:05Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{
                            "type": "output_text",
                            "text": "![Result](</C:/Temp/result.png>)"
                        }],
                        "internal_chat_message_metadata_passthrough": { "turn_id": "turn-33" }
                    }
                }),
                json!({
                    "timestamp": "2026-08-17T12:00:06Z",
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-33" }
                }),
            ],
        );

        let messages = parse_rollout_file(&path).expect("rollout should parse");
        let tool_message = messages
            .iter()
            .find(|message| {
                message
                    .data
                    .as_ref()
                    .and_then(|data| data.get("imageArtifacts"))
                    .is_some()
            })
            .expect("tool message should carry the image artifact index");
        assert_eq!(
            tool_message
                .data
                .as_ref()
                .and_then(|data| data.get("providerTurnId")),
            Some(&Value::String("turn-33".to_string()))
        );
        let artifact = &tool_message.data.as_ref().unwrap()["imageArtifacts"][0];
        assert_eq!(artifact["correlation"]["value"], r"C:\Temp\result.png");
        assert_eq!(artifact["byteLength"], 8);
        assert!(messages.iter().any(|message| {
            message.message_type == "assistant"
                && message
                    .data
                    .as_ref()
                    .and_then(|data| data.get("providerTurnId"))
                    .and_then(Value::as_str)
                    == Some("turn-33")
                && message
                    .content
                    .as_ref()
                    .and_then(Value::as_array)
                    .is_some_and(|content| {
                        content.iter().any(|block| {
                            block.get("text").and_then(Value::as_str)
                                == Some("![Result](</C:/Temp/result.png>)")
                        })
                    })
        }));
    }

    #[test]
    fn rollout_indexes_direct_mcp_image_producer() {
        let temp = TempDir::new().expect("temp directory should be created");
        let path = write_rollout_lines(
            temp.path(),
            "rollout-2026-09-25T12-00-00-00000000-0000-0000-0000-000000000034.jsonl",
            &[
                json!({
                    "timestamp": "2026-09-25T12:00:00Z",
                    "type": "session_meta",
                    "payload": { "id": "00000000-0000-0000-0000-000000000034" }
                }),
                json!({
                    "timestamp": "2026-09-25T12:00:01Z",
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-34" }
                }),
                json!({
                    "timestamp": "2026-09-25T12:00:02Z",
                    "type": "response_item",
                    "payload": {
                        "type": "function_call",
                        "name": "js",
                        "namespace": "mcp__cua_repl",
                        "call_id": "call-direct",
                        "arguments": "{\"code\":\"await tab.getScreenshot()\"}"
                    }
                }),
                json!({
                    "timestamp": "2026-09-25T12:00:04Z",
                    "type": "response_item",
                    "payload": {
                        "type": "function_call_output",
                        "call_id": "call-direct",
                        "output": [{ "type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo=" }]
                    }
                }),
            ],
        );

        let messages = parse_rollout_file(&path).expect("rollout should parse");
        let artifact = messages
            .iter()
            .find_map(|message| message.data.as_ref()?.get("imageArtifacts")?.get(0))
            .expect("tool image should be indexed");
        assert_eq!(artifact["producer"]["kind"], "mcp");
        assert_eq!(artifact["producer"]["server"], "cua_repl");
        assert_eq!(artifact["producer"]["tool"], "js");
    }

    #[test]
    fn rollout_correlates_nested_mcp_image_producer_and_fails_closed_on_ambiguity() {
        let fixture = |name: &str, producers: &[(&str, &str, &str)]| {
            let temp = TempDir::new().expect("temp directory should be created");
            let mut lines = vec![
                json!({
                    "timestamp": "2026-09-25T12:00:00Z",
                    "type": "session_meta",
                    "payload": { "id": "00000000-0000-0000-0000-000000000035" }
                }),
                json!({
                    "timestamp": "2026-09-25T12:00:01Z",
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-35" }
                }),
                json!({
                    "timestamp": "2026-09-25T12:00:02Z",
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call",
                        "name": "exec",
                        "call_id": "call-envelope",
                        "input": "await tools.mcp__chrome_devtools__take_screenshot({});"
                    }
                }),
            ];
            for (index, (id, server, tool)) in producers.iter().enumerate() {
                lines.push(json!({
                    "timestamp": format!("2026-09-25T12:00:0{}Z", index + 3),
                    "type": "event_msg",
                    "payload": {
                        "type": "item_completed",
                        "turn_id": "turn-35",
                        "item": {
                            "type": "McpToolCall",
                            "id": id,
                            "server": server,
                            "tool": tool,
                            "status": "completed",
                            "result": { "content": [{ "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" }] }
                        }
                    }
                }));
            }
            lines.push(json!({
                "timestamp": "2026-09-25T12:00:09Z",
                "type": "response_item",
                "payload": {
                    "type": "custom_tool_call_output",
                    "call_id": "call-envelope",
                    "output": [{ "type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo=" }]
                }
            }));
            let path = write_rollout_lines(temp.path(), name, &lines);
            let messages = parse_rollout_file(&path).expect("rollout should parse");
            messages
                .iter()
                .find_map(|message| {
                    message
                        .data
                        .as_ref()?
                        .get("imageArtifacts")?
                        .get(0)
                        .cloned()
                })
                .expect("tool image should be indexed")
        };

        let artifact = fixture(
            "rollout-2026-09-25T12-00-00-00000000-0000-0000-0000-000000000035.jsonl",
            &[("inner-screenshot", "chrome-devtools", "take_screenshot")],
        );
        assert_eq!(artifact["producer"]["kind"], "mcp");
        assert_eq!(artifact["producer"]["server"], "chrome-devtools");
        assert_eq!(artifact["producer"]["tool"], "take_screenshot");

        let ambiguous = fixture(
            "rollout-2026-09-25T12-00-00-00000000-0000-0000-0000-000000000036.jsonl",
            &[
                ("inner-screenshot", "chrome-devtools", "take_screenshot"),
                ("inner-browser", "cua_repl", "js"),
            ],
        );
        assert!(ambiguous.get("producer").is_none());
    }

    #[test]
    fn merge_marks_failed_apply_patch_result_as_error() {
        let mut messages = vec![build_codex_message(
            "assistant-1".to_string(),
            "session-1",
            "2026-07-17T12:00:00Z".to_string(),
            "assistant",
            Some("assistant"),
            Some(json!([{
                "type": "tool_use",
                "id": "call_patch",
                "name": "apply_patch",
                "input": { "patch": "*** Begin Patch\n*** End Patch" }
            }])),
            None,
        )];
        let result_msg = build_codex_message(
            "user-1".to_string(),
            "session-1",
            "2026-07-17T12:00:01Z".to_string(),
            "user",
            Some("user"),
            Some(json!([{
                "type": "tool_result",
                "tool_use_id": "call_patch",
                "content": "apply_patch verification failed: expected context was not found"
            }])),
            None,
        );

        assert!(try_merge_tool_result_into_previous(
            &mut messages,
            &result_msg
        ));
        let result = messages[0]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .and_then(|blocks| blocks.get(1))
            .expect("merged tool result should exist");
        assert_eq!(result.get("is_error").and_then(Value::as_bool), Some(true));
    }

    #[test]
    fn merge_keeps_successful_apply_patch_result_non_error() {
        let mut messages = vec![build_codex_message(
            "assistant-1".to_string(),
            "session-1",
            "2026-07-17T12:00:00Z".to_string(),
            "assistant",
            Some("assistant"),
            Some(json!([{
                "type": "tool_use",
                "id": "call_patch",
                "name": "apply_patch",
                "input": { "patch": "*** Begin Patch\n*** End Patch" }
            }])),
            None,
        )];
        let result_msg = build_codex_message(
            "user-1".to_string(),
            "session-1",
            "2026-07-17T12:00:01Z".to_string(),
            "user",
            Some("user"),
            Some(json!([{
                "type": "tool_result",
                "tool_use_id": "call_patch",
                "content": "Success. Updated the following files:\nM src/lib.rs"
            }])),
            None,
        );

        assert!(try_merge_tool_result_into_previous(
            &mut messages,
            &result_msg
        ));
        let result = messages[0]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .and_then(|blocks| blocks.get(1))
            .expect("merged tool result should exist");
        assert!(result.get("is_error").is_none());
    }

    #[test]
    fn merge_does_not_reclassify_another_tool_result() {
        let mut messages = vec![build_codex_message(
            "assistant-1".to_string(),
            "session-1",
            "2026-07-17T12:00:00Z".to_string(),
            "assistant",
            Some("assistant"),
            Some(json!([{
                "type": "tool_use",
                "id": "call_shell",
                "name": "shell_command",
                "input": { "command": "echo test" }
            }])),
            None,
        )];
        let result_msg = build_codex_message(
            "user-1".to_string(),
            "session-1",
            "2026-07-17T12:00:01Z".to_string(),
            "user",
            Some("user"),
            Some(json!([{
                "type": "tool_result",
                "tool_use_id": "call_shell",
                "content": "apply_patch verification failed: quoted diagnostic"
            }])),
            None,
        );

        assert!(try_merge_tool_result_into_previous(
            &mut messages,
            &result_msg
        ));
        let result = messages[0]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .and_then(|blocks| blocks.get(1))
            .expect("merged tool result should exist");
        assert!(result.get("is_error").is_none());
    }

    #[test]
    fn saved_codex_file_changes_project_only_completed_owned_patch_paths() {
        let dir = tempfile::tempdir().unwrap();
        let event = |turn_id: &str, status: &str, path: &str| {
            json!({"type":"event_msg", "payload": {
                "type":"item_completed", "turn_id":turn_id,
                "item":{"type":"FileChange", "status":status, "id":"patch-1", "changes": {
                    (path):{"type":"update", "move_path":"C:\\repo\\after.md", "unified_diff":"private diff"},
                    "/repo/added.md":{"type":"add", "content":"private content"},
                    "/repo/deleted.md":{"type":"delete", "content":"private content"}
                }}
            }})
        };
        let path = write_rollout_lines(
            dir.path(),
            "rollout-file-changes.jsonl",
            &[
                json!({"type":"session_meta", "payload":{"id":"test-session"}}),
                json!({"type":"event_msg", "payload":{"type":"task_started", "turn_id":"owner"}}),
                event("other", "completed", "C:\\repo\\before.md"),
                event("owner", "failed", "C:\\repo\\before.md"),
                event("owner", "completed", "relative.md"),
                event("owner", "completed", "C:\\repo\\before.md"),
                json!({"type":"event_msg", "payload":{"type":"task_complete", "turn_id":"owner"}}),
                event("owner", "completed", "C:\\repo\\late.md"),
            ],
        );
        let messages = parse_rollout_file(&path).unwrap();
        let events = messages
            .iter()
            .filter_map(|message| message.data.as_ref())
            .filter(|data| data["type"] == "codex_file_change")
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0],
            &json!({
                "type":"codex_file_change", "providerTurnId":"owner", "itemId":"patch-1",
                "changes":[
                    {"path":"/repo/added.md", "kind":"add"},
                    {"path":"/repo/deleted.md", "kind":"delete"},
                    {"path":"C:\\repo\\before.md", "kind":"update", "movePath":"C:\\repo\\after.md"}
                ]
            })
        );
        assert_eq!(messages.last().unwrap().uuid, "codex-event-2");
    }

    #[test]
    fn legacy_patch_receipts_require_completed_success_and_an_active_named_owner() {
        let temp = TempDir::new().unwrap();
        let receipt = json!({"type":"event_msg","payload":{
            "type":"patch_apply_end","turn_id":"owner","call_id":"exec-patch",
            "success":true,"status":"completed","stdout":"private output","stderr":"",
            "changes":{
                "/repo/added":{"type":"add","content":"private text"},
                "/repo/deleted":{"type":"delete","content":"old text"},
                "/repo/before":{"type":"update","move_path":"/repo/after","unified_diff":"private diff"}
            }
        }});
        let mut rows = vec![
            json!({"type":"session_meta","payload":{"id":"session"}}),
            json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"owner"}}),
        ];
        let mut unconfirmed = Vec::new();
        for (field, invalid) in [
            ("type", json!("patch_apply_begin")),
            ("turn_id", json!("other")),
            ("turn_id", Value::Null),
            ("call_id", json!("   ")),
            ("call_id", Value::Null),
            ("success", json!(false)),
            ("success", json!("true")),
            ("success", Value::Null),
            ("status", json!("failed")),
            ("status", Value::Null),
            ("changes", Value::Null),
            ("changes", json!({})),
            (
                "changes",
                json!({"/ok":{"type":"update"},"relative":{"type":"add"}}),
            ),
            (
                "changes",
                json!({"/before":{"type":"update","move_path":"relative"}}),
            ),
            ("changes", json!({"/file":{"type":"unknown"}})),
            (
                "changes",
                json!({"/file":{"type":"add","move_path":"relative"}}),
            ),
            (
                "changes",
                json!({"/file":{"type":"delete","move_path":"/other"}}),
            ),
        ] {
            let mut row = receipt.clone();
            let item_id = format!("invalid-{}", rows.len());
            row["payload"]["call_id"] = json!(item_id);
            if matches!(field, "success" | "status" | "changes") {
                unconfirmed.push(json!({"type":"codex_file_change_unconfirmed","providerTurnId":"owner","itemId":item_id}));
            }
            if invalid.is_null() {
                row["payload"].as_object_mut().unwrap().remove(field);
            } else {
                row["payload"][field] = invalid;
            }
            rows.push(row);
        }
        rows.push(receipt.clone());
        rows.push(json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"owner"}}));
        rows.push(receipt);
        let path = write_rollout_lines(temp.path(), "rollout-legacy-patch.jsonl", &rows);
        let messages = parse_rollout_file(&path).unwrap();
        let rejected: Vec<_> = messages
            .iter()
            .filter_map(|m| m.data.as_ref())
            .filter(|d| d["type"] == "codex_file_change_unconfirmed")
            .collect();
        assert_eq!(rejected, unconfirmed.iter().collect::<Vec<_>>());
        let events: Vec<_> = messages
            .iter()
            .filter_map(|m| m.data.as_ref())
            .filter(|data| data["type"] == "codex_file_change")
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0],
            &json!({
                "type":"codex_file_change","providerTurnId":"owner","itemId":"exec-patch","changes":[
                    {"path":"/repo/added","kind":"add"},
                    {"path":"/repo/before","kind":"update","movePath":"/repo/after"},
                    {"path":"/repo/deleted","kind":"delete"}
                ]
            })
        );
        assert_eq!(messages.last().unwrap().uuid, "codex-event-2");
    }

    #[test]
    #[serial]
    fn legacy_patch_receipts_restore_file_sets_on_fresh_and_incremental_loads() {
        let temp = TempDir::new().unwrap();
        let sessions = temp.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", temp.path());
        let path = write_snapshot_fixture(&sessions, "legacy-patch");
        let files = [
            "/viewer/src-tauri/src/providers/codex.rs",
            "/viewer/CLAUDE.md",
            "/ccmsg/docs/providers/codex-support.md",
            "/ccmsg/docs/investigations/troubleshooting-journal.md",
            "/temp/saved-live.cjs",
        ];
        let append_receipts = |owner: &str, paths: &[&str]| {
            let mut rows =
                vec![json!({"type":"event_msg","payload":{"type":"task_started","turn_id":owner}})];
            for (i, path) in paths.iter().enumerate() {
                rows.push(json!({"type":"event_msg","payload":{
                    "type":"patch_apply_end","turn_id":owner,"call_id":format!("patch-{i}"),
                    "success":true,"status":"completed","changes":{(*path):{"type":"update","move_path":null}}
                }}));
            }
            rows.push(
                json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":owner}}),
            );
            append_rollout_lines(&path, &rows);
        };
        let expect_files = |messages: &[ClaudeMessage], owner: &str, expected: &[&str]| {
            let actual: Vec<_> = messages
                .iter()
                .filter_map(|m| m.data.as_ref())
                .filter(|d| d["type"] == "codex_file_change" && d["providerTurnId"] == owner)
                .map(|d| d["changes"][0]["path"].as_str().unwrap())
                .collect();
            assert_eq!(actual, expected);
        };
        append_receipts("turn-3", &files[..4]);
        let SessionSnapshotLoad::Full {
            mut messages,
            cursor: Some(cursor),
            ..
        } = load_session_snapshot(&path.to_string_lossy(), None).unwrap()
        else {
            panic!("expected a full snapshot with a cursor")
        };
        expect_files(&messages, "turn-3", &files[..4]);
        append_receipts("turn-7", &files);
        let SessionSnapshotLoad::Replace {
            replace_from,
            messages: suffix,
            ..
        } = load_session_snapshot(&path.to_string_lossy(), Some(&cursor)).unwrap()
        else {
            panic!("expected incremental replay")
        };
        messages.truncate(replace_from);
        messages.extend(suffix);
        expect_files(&messages, "turn-3", &files[..4]);
        expect_files(&messages, "turn-7", &files);
        assert_snapshot_matches_fresh(&messages, &path);
    }

    #[test]
    fn failed_apply_patch_result_recognizes_invalid_patch_output() {
        assert!(failed_apply_patch_result(&json!({
            "type": "tool_result",
            "content": "Invalid patch text"
        })));
    }

    #[test]
    fn build_codex_message_sets_tool_use_from_content() {
        let msg = build_codex_message(
            "assistant-1".to_string(),
            "session-1",
            "2026-02-19T12:00:00Z".to_string(),
            "assistant",
            Some("assistant"),
            Some(json!([{
                "type": "tool_use",
                "id": "call_1",
                "name": "Bash",
                "input": {"command": "pwd"}
            }])),
            None,
        );

        assert!(msg.tool_use.is_some());
        assert_eq!(
            msg.tool_use
                .as_ref()
                .and_then(|v| v.get("name"))
                .and_then(Value::as_str),
            Some("Bash")
        );
    }

    #[test]
    fn convert_task_started_event_to_progress_message() {
        let mut counter = 0u64;
        let msg = convert_codex_event(
            &json!({
                "type": "task_started",
                "turn_id": "turn_1"
            }),
            "session-1",
            "2026-02-19T12:00:00Z",
            &mut counter,
            true,
        )
        .expect("task_started should be converted");

        assert_eq!(msg.message_type, "progress");
        assert_eq!(
            msg.data
                .as_ref()
                .and_then(|v| v.get("status"))
                .and_then(Value::as_str),
            Some("started")
        );
    }

    #[test]
    fn convert_context_compacted_event_to_system_message() {
        let mut counter = 0u64;
        let msg = convert_codex_event(
            &json!({
                "type": "context_compacted"
            }),
            "session-1",
            "2026-02-19T12:00:00Z",
            &mut counter,
            true,
        )
        .expect("context_compacted should be converted");

        assert_eq!(msg.message_type, "system");
        assert_eq!(msg.subtype.as_deref(), Some("microcompact_boundary"));
    }

    #[test]
    fn convert_agent_reasoning_event_to_thinking_message() {
        let mut counter = 0u64;
        let msg = convert_codex_event(
            &json!({
                "type": "agent_reasoning",
                "text": "**Inspecting parsers**"
            }),
            "session-1",
            "2026-02-19T12:00:00Z",
            &mut counter,
            true,
        )
        .expect("agent_reasoning should be converted");

        assert_eq!(msg.message_type, "assistant");
        let arr = msg
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("content should be an array");
        assert_eq!(arr[0].get("type").and_then(Value::as_str), Some("thinking"));
        assert_eq!(
            arr[0].get("thinking").and_then(Value::as_str),
            Some("**Inspecting parsers**")
        );
    }

    #[test]
    fn convert_agent_reasoning_event_skips_empty_text() {
        let mut counter = 0u64;
        let msg = convert_codex_event(
            &json!({
                "type": "agent_reasoning",
                "text": "   "
            }),
            "session-1",
            "2026-02-19T12:00:00Z",
            &mut counter,
            true,
        );

        assert!(msg.is_none());
        assert_eq!(counter, 0);
    }

    #[test]
    fn convert_agent_message_event_not_handled() {
        // Ordinary notifications echo a response_item. Async delivery is projected at its source line.
        let mut counter = 0u64;
        let msg = convert_codex_event(
            &json!({
                "type": "agent_message",
                "message": "Working on requested changes"
            }),
            "session-1",
            "2026-02-19T12:00:00Z",
            &mut counter,
            true,
        );
        assert!(msg.is_none());
    }

    #[test]
    fn convert_user_message_event_not_handled() {
        // user_message events are skipped in load_messages() to avoid
        // duplicating response_item messages. convert_codex_event should
        // return None for them.
        let mut counter = 0u64;
        let msg = convert_codex_event(
            &json!({
                "type": "user_message",
                "message": "Please patch this file"
            }),
            "session-1",
            "2026-02-19T12:00:00Z",
            &mut counter,
            true,
        );
        assert!(msg.is_none());
    }

    #[test]
    fn load_messages_projects_legacy_user_event_without_record_ref() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("event-only-user-message.jsonl");
        let lines = [
            json!({
                "timestamp": "2026-08-13T10:00:00Z",
                "type": "session_meta",
                "payload": { "id": "event-only-user-message" }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:01Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-1" }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:02Z",
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "client_id": "client-1",
                    "message": "canonical prompt"
                }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let users = parse_rollout_file(&rollout_path)
            .expect("rollout should parse")
            .into_iter()
            .filter(|message| message.message_type == "user")
            .collect::<Vec<_>>();

        assert_eq!(users.len(), 1);
        assert_eq!(users[0].subtype.as_deref(), Some(AUTHORED_USER_SUBTYPE));
        assert_eq!(users[0].record_ref, None);
        assert_eq!(
            message_data_str(&users[0], "providerTurnId"),
            Some("turn-1")
        );
        assert_eq!(
            message_data_str(&users[0], "clientMessageId"),
            Some("client-1")
        );
        assert_eq!(
            users[0]
                .content
                .as_ref()
                .and_then(Value::as_array)
                .and_then(|content| content.first())
                .and_then(|block| block.get("text"))
                .and_then(Value::as_str),
            Some("canonical prompt")
        );
    }

    #[test]
    fn load_messages_keeps_unmatched_response_hidden_and_projects_canonical_event() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("mismatched-canonical-user-message.jsonl");
        let lines = [
            json!({
                "timestamp": "2026-08-13T10:00:00Z",
                "type": "session_meta",
                "payload": { "id": "mismatched-canonical-user-message" }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:01Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-1" }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:02Z",
                "type": "response_item",
                "payload": {
                    "id": "raw-context",
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "provider context" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-1" }
                }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:03Z",
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "client_id": "client-1",
                    "message": "canonical prompt"
                }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let users = parse_rollout_file(&rollout_path)
            .expect("rollout should parse")
            .into_iter()
            .filter(|message| message.message_type == "user")
            .collect::<Vec<_>>();

        assert_eq!(users.len(), 2);
        assert_eq!(users[0].uuid, "raw-context");
        assert_eq!(users[0].subtype.as_deref(), Some(INJECTED_CONTEXT_SUBTYPE));
        assert_eq!(users[1].subtype.as_deref(), Some(AUTHORED_USER_SUBTYPE));
        assert_eq!(
            message_data_str(&users[1], "clientMessageId"),
            Some("client-1")
        );
    }

    #[test]
    fn load_messages_projects_paginated_completed_user_item_with_record_ref() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("paginated-user-message.jsonl");
        let lines = [
            json!({
                "timestamp": "2026-08-13T10:00:00Z",
                "type": "session_meta",
                "payload": { "id": "paginated-user-message" }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:01Z",
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "thread_id": "paginated-user-message",
                    "turn_id": "turn-1",
                    "item": {
                        "type": "UserMessage",
                        "id": "canonical-user-1",
                        "client_id": "client-1",
                        "content": [{ "type": "text", "text": "canonical paginated prompt" }]
                    }
                }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let users = parse_rollout_file(&rollout_path)
            .expect("rollout should parse")
            .into_iter()
            .filter(|message| message.message_type == "user")
            .collect::<Vec<_>>();

        assert_eq!(users.len(), 1);
        assert_eq!(users[0].uuid, "canonical-user-1");
        assert_eq!(users[0].subtype.as_deref(), Some(AUTHORED_USER_SUBTYPE));
        let record_ref = users[0]
            .record_ref
            .as_ref()
            .expect("native completed user item should carry a record ref");
        assert_eq!(record_ref.version, 1);
        assert_eq!(record_ref.scope, "session");
        assert_eq!(record_ref.scheme, "codex-response-item");
        assert_eq!(record_ref.id, "canonical-user-1");
        assert_eq!(
            message_data_str(&users[0], "providerTurnId"),
            Some("turn-1")
        );
        assert_eq!(
            message_data_str(&users[0], "clientMessageId"),
            Some("client-1")
        );
    }

    #[test]
    fn load_messages_preserves_paginated_user_images() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("paginated-user-images.jsonl");
        let lines = [
            json!({
                "timestamp": "2026-08-13T10:00:00Z",
                "type": "session_meta",
                "payload": { "id": "paginated-user-images" }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:01Z",
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "turn_id": "turn-1",
                    "item": {
                        "type": "UserMessage",
                        "id": "canonical-user-1",
                        "content": [
                            { "type": "image", "image_url": "data:image/png;base64,remote" },
                            { "type": "local_image", "path": "C:\\screenshots\\local.png" }
                        ]
                    }
                }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let users = parse_rollout_file(&rollout_path)
            .expect("rollout should parse")
            .into_iter()
            .filter(|message| message.message_type == "user")
            .collect::<Vec<_>>();

        assert_eq!(users.len(), 1);
        assert_eq!(users[0].subtype.as_deref(), Some(AUTHORED_USER_SUBTYPE));
        assert_eq!(
            users[0].content,
            Some(json!([
                {
                    "type": "image",
                    "source": { "type": "url", "url": "data:image/png;base64,remote" }
                },
                {
                    "type": "image",
                    "source": { "type": "path", "path": "C:\\screenshots\\local.png" }
                }
            ]))
        );
    }

    #[test]
    fn paginated_user_image_wrapper_mismatch_keeps_local_paths() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp
            .path()
            .join("paginated-user-image-wrapper-mismatch.jsonl");
        let lines = [
            json!({
                "timestamp": "2026-09-22T12:28:50Z",
                "type": "session_meta",
                "payload": { "id": "paginated-user-image-wrapper-mismatch" }
            }),
            json!({
                "timestamp": "2026-09-22T12:28:51Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [
                        { "type": "input_text", "text": "Compare these images." },
                        { "type": "input_text", "text": "<image path=\"C:\\Temp\\first.png\">" },
                        { "type": "input_image", "image_url": "data:image/png;base64,first" },
                        { "type": "input_text", "text": "</image>" },
                        { "type": "input_text", "text": "<image path=\"C:\\Temp\\second.png\">" },
                        { "type": "input_image", "image_url": "data:image/png;base64,second" },
                        { "type": "input_text", "text": "</image>" }
                    ],
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": "turn-131"
                    }
                }
            }),
            json!({
                "timestamp": "2026-09-22T12:28:52Z",
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "turn_id": "turn-131",
                    "item": {
                        "type": "UserMessage",
                        "id": "canonical-user-131",
                        "content": [
                            { "type": "text", "text": "Compare these images." },
                            { "type": "local_image", "path": "C:\\Temp\\first.png" },
                            { "type": "local_image", "path": "C:\\Temp\\second.png" }
                        ]
                    }
                }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let users = parse_rollout_file(&rollout_path)
            .expect("rollout should parse")
            .into_iter()
            .filter(|message| message.message_type == "user")
            .collect::<Vec<_>>();

        assert_eq!(users.len(), 2);
        assert!(users
            .iter()
            .any(|message| message.subtype.as_deref() == Some(INJECTED_CONTEXT_SUBTYPE)));
        let authored = users
            .iter()
            .find(|message| message.subtype.as_deref() == Some(AUTHORED_USER_SUBTYPE))
            .expect("canonical user event should remain the authored message");
        assert_eq!(authored.uuid, "canonical-user-131");
        assert_eq!(
            authored.content,
            Some(json!([
                { "type": "text", "text": "Compare these images." },
                {
                    "type": "image",
                    "source": { "type": "path", "path": "C:\\Temp\\first.png" }
                },
                {
                    "type": "image",
                    "source": { "type": "path", "path": "C:\\Temp\\second.png" }
                }
            ]))
        );
    }

    #[test]
    fn load_messages_projects_only_exact_hook_prompt_response_items() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("hook-prompt.jsonl");
        let lines = [
            json!({
                "timestamp": "2026-08-13T10:00:00Z",
                "type": "session_meta",
                "payload": { "id": "hook-prompt" }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:01Z",
                "type": "response_item",
                "payload": {
                    "id": "hook-1",
                    "type": "message",
                    "role": "user",
                    "content": [
                        { "type": "input_text", "text": "<hook_prompt hook_run_id=\"run-1\">Retry &amp; test.</hook_prompt>" },
                        { "type": "input_text", "text": "<hook_prompt hook_run_id=\"run-2\">Then finish.</hook_prompt>" }
                    ]
                }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:02Z",
                "type": "response_item",
                "payload": {
                    "id": "lookalike",
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "prefix <hook_prompt hook_run_id=\"run-3\">not exact</hook_prompt>" }]
                }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let users = parse_rollout_file(&rollout_path)
            .expect("rollout should parse")
            .into_iter()
            .filter(|message| message.message_type == "user")
            .collect::<Vec<_>>();

        assert_eq!(users.len(), 2);
        assert_eq!(users[0].subtype.as_deref(), Some(HOOK_PROMPT_SUBTYPE));
        assert_eq!(users[1].subtype.as_deref(), Some(INJECTED_CONTEXT_SUBTYPE));
        assert_eq!(
            users[0]
                .content
                .as_ref()
                .and_then(Value::as_array)
                .map(|content| {
                    content
                        .iter()
                        .filter_map(|block| block.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                }),
            Some(vec!["Retry & test.", "Then finish."])
        );
        assert_eq!(
            users[0]
                .data
                .as_ref()
                .and_then(|data| data.get("hookPromptFragments"))
                .and_then(Value::as_array)
                .and_then(|fragments| fragments.first())
                .and_then(|fragment| fragment.get("hookRunId"))
                .and_then(Value::as_str),
            Some("run-1")
        );
    }

    #[test]
    fn paginated_user_items_in_one_turn_mark_later_input_as_steer_with_record_refs() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("paginated-steer.jsonl");
        let lines = [
            json!({
                "timestamp": "2026-08-13T10:00:00Z",
                "type": "session_meta",
                "payload": { "id": "paginated-steer" }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:01Z",
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "turn_id": "turn-1",
                    "item": { "type": "UserMessage", "id": "user-1", "content": [{ "type": "text", "text": "first" }] }
                }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:02Z",
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "turn_id": "turn-1",
                    "item": { "type": "UserMessage", "id": "user-2", "content": [{ "type": "text", "text": "second" }] }
                }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let users = parse_rollout_file(&rollout_path)
            .expect("rollout should parse")
            .into_iter()
            .filter(|message| message.message_type == "user")
            .collect::<Vec<_>>();

        assert_eq!(users.len(), 2);
        assert_eq!(users[0].subtype.as_deref(), Some(AUTHORED_USER_SUBTYPE));
        assert_eq!(users[1].subtype.as_deref(), Some(STEER_SUBTYPE));
        assert_eq!(
            users[0]
                .record_ref
                .as_ref()
                .map(|record_ref| record_ref.id.as_str()),
            Some("user-1")
        );
        assert_eq!(
            users[1]
                .record_ref
                .as_ref()
                .map(|record_ref| record_ref.id.as_str()),
            Some("user-2")
        );
    }

    #[test]
    fn convert_thread_rolled_back_to_system_boundary() {
        let mut counter = 0u64;
        let msg = convert_codex_event(
            &json!({
                "type": "thread_rolled_back",
                "num_turns": 2
            }),
            "session-1",
            "2026-07-16T03:06:56Z",
            &mut counter,
            true,
        )
        .expect("rollback event should be retained");

        assert_eq!(msg.message_type, "system");
        assert_eq!(msg.subtype.as_deref(), Some("thread_rolled_back"));
        assert_eq!(
            msg.data
                .as_ref()
                .and_then(|value| value.get("numTurns"))
                .and_then(Value::as_u64),
            Some(2)
        );
    }

    #[test]
    fn convert_turn_aborted_to_provider_neutral_interruption() {
        let mut counter = 0u64;
        let msg = convert_codex_event(
            &json!({
                "type": "turn_aborted",
                "turn_id": "turn-a",
                "reason": "interrupted",
                "started_at": 1_786_646_968,
                "completed_at": 1_786_647_014,
                "duration_ms": 46_359
            }),
            "session-1",
            "2026-08-13T18:50:14Z",
            &mut counter,
            true,
        )
        .expect("abort event should be retained");

        assert_eq!(msg.message_type, "system");
        assert_eq!(msg.subtype.as_deref(), Some("interruption"));
        assert_eq!(msg.duration_ms, Some(46_359));
        assert_eq!(
            msg.content,
            Some(json!([{ "type": "text", "text": "[interrupted]" }]))
        );
        assert_eq!(
            msg.data,
            Some(json!({
                "providerTurnId": "turn-a",
                "reason": "interrupted",
                "startedAt": 1_786_646_968,
                "completedAt": 1_786_647_014,
                "durationMs": 46_359
            }))
        );
    }

    #[test]
    fn convert_compacted_line_to_system_message() {
        let mut counter = 0u64;
        let msg = convert_codex_compacted(
            &json!({
                "message": "",
                "replacement_history": [{"type":"message"}]
            }),
            "session-1",
            "2026-02-19T12:00:00Z",
            &mut counter,
        );

        assert_eq!(msg.message_type, "system");
        assert_eq!(msg.subtype.as_deref(), Some("compact_boundary"));
        assert_eq!(
            msg.compact_metadata
                .as_ref()
                .and_then(|v| v.get("replacementHistoryCount"))
                .and_then(Value::as_u64),
            Some(1)
        );
    }

    #[test]
    #[serial]
    fn load_messages_parses_codex_rollout_end_to_end() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout_path = sessions_dir.join("rollout-2026-02-19.jsonl");

        let lines = vec![
            json!({
                "timestamp": "2026-02-19T12:00:00Z",
                "type": "session_meta",
                "payload": { "id": "sess-1" }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:01Z",
                "type": "turn_context",
                "payload": { "model": "gpt-5-codex" }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:02Z",
                "type": "response_item",
                "payload": {
                    "id": "item-1",
                    "type": "function_call",
                    "name": "exec_command",
                    "call_id": "call_1",
                    "arguments": "{\"cmd\":\"pwd\"}"
                }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:03Z",
                "type": "response_item",
                "payload": {
                    "id": "item-2",
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "{\"output\":\"/tmp\",\"metadata\":{\"exit_code\":0}}"
                }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:04Z",
                "type": "response_item",
                "payload": {
                    "id": "item-3",
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "done" }]
                }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:05Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": {
                            "input_tokens": 100,
                            "output_tokens": 20
                        }
                    }
                }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:06Z",
                "type": "event_msg",
                "payload": {
                    "type": "task_started",
                    "turn_id": "turn_1"
                }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:07Z",
                "type": "event_msg",
                "payload": {
                    "type": "task_complete",
                    "turn_id": "turn_1"
                }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:08.000Z",
                "type": "compacted",
                "payload": {
                    "replacement_history": [{ "type": "message" }, { "type": "summary" }]
                }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:08.020Z",
                "type": "event_msg",
                "payload": {
                    "type": "context_compacted"
                }
            }),
        ];

        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n")).expect("fixture should be written");

        let messages = load_messages(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
        )
        .expect("rollout should be parsed");

        assert_eq!(messages.len(), 5);
        assert_eq!(messages[0].message_type, "assistant");
        assert_eq!(messages[1].message_type, "assistant");
        assert_eq!(messages[2].message_type, "progress");
        assert_eq!(messages[3].message_type, "progress");
        assert_eq!(messages[4].message_type, "system");

        let first_blocks = messages[0]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("first message content should be an array");
        assert_eq!(first_blocks.len(), 2);
        assert_eq!(
            first_blocks[0].get("type").and_then(Value::as_str),
            Some("tool_use")
        );
        assert_eq!(
            first_blocks[1].get("type").and_then(Value::as_str),
            Some("tool_result")
        );
        assert_eq!(
            first_blocks[1].get("content").and_then(Value::as_str),
            Some("/tmp")
        );

        assert_eq!(
            messages[0]
                .tool_use
                .as_ref()
                .and_then(|v| v.get("name"))
                .and_then(Value::as_str),
            Some("Bash")
        );
        assert_eq!(messages[0].model.as_deref(), Some("gpt-5-codex"));
        assert_eq!(messages[1].model.as_deref(), Some("gpt-5-codex"));

        assert_eq!(
            messages[1].usage.as_ref().and_then(|u| u.input_tokens),
            Some(100)
        );
        assert_eq!(
            messages[1].usage.as_ref().and_then(|u| u.output_tokens),
            Some(20)
        );

        assert_eq!(
            messages[2]
                .data
                .as_ref()
                .and_then(|v| v.get("status"))
                .and_then(Value::as_str),
            Some("started")
        );
        assert_eq!(
            messages[3]
                .data
                .as_ref()
                .and_then(|v| v.get("status"))
                .and_then(Value::as_str),
            Some("completed")
        );
        assert_eq!(messages[4].subtype.as_deref(), Some("compact_boundary"));
        assert_eq!(
            messages[4]
                .compact_metadata
                .as_ref()
                .and_then(|v| v.get("replacementHistoryCount"))
                .and_then(Value::as_u64),
            Some(2)
        );

        assert!(messages
            .iter()
            .all(|m| m.provider.as_deref() == Some("codex")));
        assert!(messages.iter().all(|m| m.session_id == "sess-1"));
    }

    #[test]
    #[serial]
    fn load_messages_skips_duplicate_event_msg_for_user_and_agent() {
        // Codex logs user/assistant text in both response_item (type=message)
        // and event_msg (type=user_message / agent_message). Only the
        // response_item version should be kept.
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout_path = sessions_dir.join("rollout-dedup-test.jsonl");

        let lines = [
            json!({
                "timestamp": "2026-03-01T10:00:00Z",
                "type": "session_meta",
                "payload": { "id": "sess-dedup" }
            }),
            // User message via response_item (canonical)
            json!({
                "timestamp": "2026-03-01T10:00:01Z",
                "type": "response_item",
                "payload": {
                    "id": "item-u1",
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "hello" }]
                }
            }),
            // Duplicate user message via event_msg (should be skipped)
            json!({
                "timestamp": "2026-03-01T10:00:01Z",
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "message": "hello"
                }
            }),
            // Assistant message via response_item (canonical)
            json!({
                "timestamp": "2026-03-01T10:00:02Z",
                "type": "response_item",
                "payload": {
                    "id": "item-a1",
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "hi there" }]
                }
            }),
            // Duplicate assistant message via event_msg (should be skipped)
            json!({
                "timestamp": "2026-03-01T10:00:02Z",
                "type": "event_msg",
                "payload": {
                    "type": "agent_message",
                    "message": "hi there"
                }
            }),
            // Non-duplicate event (token_count) should still be processed
            json!({
                "timestamp": "2026-03-01T10:00:03Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": {
                            "input_tokens": 50,
                            "output_tokens": 10
                        }
                    }
                }
            }),
        ];

        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n")).expect("fixture should be written");

        let messages = load_messages(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
        )
        .expect("rollout should be parsed");

        // Only 2 messages: 1 user + 1 assistant (no duplicates from event_msg)
        // Before this fix, there were 4 messages (each duplicated by event_msg).
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].message_type, "user");
        assert_eq!(messages[1].message_type, "assistant");

        // Verify content is correct
        let user_text = messages[0]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .and_then(|arr| arr[0].get("text"))
            .and_then(Value::as_str);
        assert_eq!(user_text, Some("hello"));

        let assistant_text = messages[1]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .and_then(|arr| arr[0].get("text"))
            .and_then(Value::as_str);
        assert_eq!(assistant_text, Some("hi there"));

        // token_count event should still be applied to assistant message
        assert_eq!(
            messages[1].usage.as_ref().and_then(|u| u.input_tokens),
            Some(50)
        );
    }

    #[test]
    #[serial]
    fn load_messages_dedup_multi_turn_conversation() {
        // Simulates a realistic multi-turn Codex conversation where each
        // user/assistant message appears as both response_item and event_msg.
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout_path = sessions_dir.join("rollout-multiturn.jsonl");

        let lines = [
            json!({
                "timestamp": "2026-03-01T10:00:00Z",
                "type": "session_meta",
                "payload": { "id": "sess-multi" }
            }),
            // Turn 1: user
            json!({
                "timestamp": "2026-03-01T10:00:01Z",
                "type": "response_item",
                "payload": {
                    "id": "u1", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "first question" }]
                }
            }),
            json!({
                "timestamp": "2026-03-01T10:00:01Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": "first question" }
            }),
            // Turn 1: assistant
            json!({
                "timestamp": "2026-03-01T10:00:02Z",
                "type": "response_item",
                "payload": {
                    "id": "a1", "type": "message", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "first answer" }]
                }
            }),
            json!({
                "timestamp": "2026-03-01T10:00:02Z",
                "type": "event_msg",
                "payload": { "type": "agent_message", "message": "first answer" }
            }),
            // Turn 2: user
            json!({
                "timestamp": "2026-03-01T10:00:03Z",
                "type": "response_item",
                "payload": {
                    "id": "u2", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "follow-up" }]
                }
            }),
            json!({
                "timestamp": "2026-03-01T10:00:03Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": "follow-up" }
            }),
            // Turn 2: assistant
            json!({
                "timestamp": "2026-03-01T10:00:04Z",
                "type": "response_item",
                "payload": {
                    "id": "a2", "type": "message", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "second answer" }]
                }
            }),
            json!({
                "timestamp": "2026-03-01T10:00:04Z",
                "type": "event_msg",
                "payload": { "type": "agent_message", "message": "second answer" }
            }),
            // Turn 3: user (final, no assistant reply yet)
            json!({
                "timestamp": "2026-03-01T10:00:05Z",
                "type": "response_item",
                "payload": {
                    "id": "u3", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "one more thing" }]
                }
            }),
            json!({
                "timestamp": "2026-03-01T10:00:05Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": "one more thing" }
            }),
        ];

        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n")).expect("fixture should be written");

        let messages = load_messages(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
        )
        .expect("rollout should be parsed");

        // 5 messages: user, assistant, user, assistant, user (no duplicates)
        // Without the fix this would be 10 messages.
        assert_eq!(messages.len(), 5);

        let expected = [
            ("user", "first question"),
            ("assistant", "first answer"),
            ("user", "follow-up"),
            ("assistant", "second answer"),
            ("user", "one more thing"),
        ];
        for (i, (msg_type, text)) in expected.iter().enumerate() {
            assert_eq!(messages[i].message_type, *msg_type, "message {i} type");
            let actual_text = messages[i]
                .content
                .as_ref()
                .and_then(Value::as_array)
                .and_then(|arr| arr[0].get("text"))
                .and_then(Value::as_str);
            assert_eq!(actual_text, Some(*text), "message {i} content");
        }
    }

    #[test]
    #[serial]
    fn load_messages_marks_only_same_turn_steers() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout_path = sessions_dir.join("rollout-steer.jsonl");

        let lines = [
            json!({
                "timestamp": "2026-07-14T10:00:00Z",
                "type": "session_meta",
                "payload": { "id": "sess-steer" }
            }),
            json!({
                "timestamp": "2026-07-14T10:00:01Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-1" }
            }),
            // User-role context is model input, not an authored prompt, because it has
            // no matching user_message event. Its content intentionally uses an unknown
            // future wrapper so provenance cannot depend on a tag-name allowlist.
            json!({
                "timestamp": "2026-07-14T10:00:02Z",
                "type": "response_item",
                "payload": {
                    "id": "context-1", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "<future_host_context>opaque</future_host_context>" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-1" }
                }
            }),
            json!({
                "timestamp": "2026-07-14T10:00:02.5Z",
                "type": "world_state",
                "payload": {}
            }),
            json!({
                "timestamp": "2026-07-14T10:00:03Z",
                "type": "response_item",
                "payload": {
                    "id": "u1", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "start the work" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-1" }
                }
            }),
            json!({
                "timestamp": "2026-07-14T10:00:03Z",
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "client_id": "client-turn-1-primary",
                    "message": "start the work"
                }
            }),
            json!({
                "timestamp": "2026-07-14T10:00:04Z",
                "type": "response_item",
                "payload": {
                    "id": "a1", "type": "message", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "working" }]
                }
            }),
            json!({
                "timestamp": "2026-07-14T10:00:05Z",
                "type": "response_item",
                "payload": {
                    "id": "u2", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "focus on tests first" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-1" }
                }
            }),
            json!({
                "timestamp": "2026-07-14T10:00:05Z",
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "client_id": "client-turn-1-steer",
                    "message": "focus on tests first"
                }
            }),
            json!({
                "timestamp": "2026-07-14T10:00:06Z",
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": "turn-1" }
            }),
            json!({
                "timestamp": "2026-07-14T10:00:07Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-2" }
            }),
            json!({
                "timestamp": "2026-07-14T10:00:08Z",
                "type": "response_item",
                "payload": {
                    "id": "u3", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "ordinary follow-up" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-2" }
                }
            }),
            json!({
                "timestamp": "2026-07-14T10:00:08Z",
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "client_id": "client-turn-2-primary",
                    "message": "ordinary follow-up"
                }
            }),
            json!({
                "timestamp": "2026-07-14T10:00:09Z",
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": "turn-2" }
            }),
        ];

        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n"))
            .expect("rollout fixture should be written");

        let messages = load_messages(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
        )
        .expect("rollout should be parsed");
        let users = messages
            .iter()
            .filter(|message| message.message_type == "user")
            .collect::<Vec<_>>();

        assert_eq!(users.len(), 4);
        assert_eq!(
            users[0].subtype.as_deref(),
            Some("injected_context"),
            "unmatched user-role context receives provider provenance"
        );
        assert_eq!(
            users[1].subtype.as_deref(),
            Some(AUTHORED_USER_SUBTYPE),
            "the turn's first prompt is positively authored"
        );
        assert_eq!(users[2].subtype.as_deref(), Some(STEER_SUBTYPE));
        assert_eq!(
            users[3].subtype.as_deref(),
            Some(AUTHORED_USER_SUBTYPE),
            "the next task's first prompt resets steer detection and remains authored"
        );
        assert_eq!(message_data_str(users[0], "providerTurnId"), Some("turn-1"));
        assert_eq!(message_data_str(users[0], "clientMessageId"), None);
        assert_eq!(message_data_str(users[1], "providerTurnId"), Some("turn-1"));
        assert_eq!(
            message_data_str(users[1], "clientMessageId"),
            Some("client-turn-1-primary")
        );
        assert_eq!(message_data_str(users[2], "providerTurnId"), Some("turn-1"));
        assert_eq!(
            message_data_str(users[2], "clientMessageId"),
            Some("client-turn-1-steer")
        );
        assert_eq!(message_data_str(users[3], "providerTurnId"), Some("turn-2"));
        assert_eq!(
            message_data_str(users[3], "clientMessageId"),
            Some("client-turn-2-primary")
        );
    }

    #[test]
    fn load_messages_marks_interleaved_agent_context_as_injected() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("interleaved-agent-context.jsonl");
        let turn_id = "turn-resumed";
        let lines = [
            json!({
                "timestamp": "2026-08-12T19:57:11Z",
                "type": "session_meta",
                "payload": { "id": "interleaved-agent-context" }
            }),
            json!({
                "timestamp": "2026-08-12T19:57:11Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": turn_id }
            }),
            json!({
                "timestamp": "2026-08-12T19:57:11Z",
                "type": "session_meta",
                "payload": { "id": "interleaved-agent-context" }
            }),
            json!({
                "timestamp": "2026-08-12T19:57:12Z",
                "type": "response_item",
                "payload": {
                    "id": "agent-context", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "# AGENTS.md instructions\n\n<INSTRUCTIONS>opaque</INSTRUCTIONS>" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": turn_id }
                }
            }),
            json!({
                "timestamp": "2026-08-12T19:57:12Z",
                "type": "response_item",
                "payload": {
                    "id": "developer-after-agent-context", "type": "message", "role": "developer",
                    "content": [{ "type": "input_text", "text": "developer context" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": turn_id }
                }
            }),
            json!({
                "timestamp": "2026-08-12T19:57:12Z",
                "type": "response_item",
                "payload": {
                    "id": "environment-context", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "<environment_context>opaque</environment_context>" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": turn_id }
                }
            }),
            json!({
                "timestamp": "2026-08-12T19:57:12Z",
                "type": "response_item",
                "payload": {
                    "id": "developer-after-environment-context", "type": "message", "role": "developer",
                    "content": [{ "type": "input_text", "text": "more developer context" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": turn_id }
                }
            }),
            json!({
                "timestamp": "2026-08-12T19:57:12Z",
                "type": "world_state",
                "payload": { "full": true }
            }),
            json!({
                "timestamp": "2026-08-12T19:57:12Z",
                "type": "turn_context",
                "payload": { "turn_id": turn_id }
            }),
            json!({
                "timestamp": "2026-08-12T19:57:12Z",
                "type": "response_item",
                "payload": {
                    "id": "authored", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "Proceed with the fix." }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": turn_id }
                }
            }),
            json!({
                "timestamp": "2026-08-12T19:57:12Z",
                "type": "event_msg",
                "payload": {
                    "type": "user_message", "client_id": "client-authored",
                    "message": "Proceed with the fix."
                }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let messages = parse_rollout_file(&rollout_path).expect("rollout should parse");
        let users = messages
            .iter()
            .filter(|message| message.message_type == "user")
            .collect::<Vec<_>>();

        assert_eq!(users.len(), 3);
        assert_eq!(users[0].subtype.as_deref(), Some(INJECTED_CONTEXT_SUBTYPE));
        assert_eq!(users[1].subtype.as_deref(), Some(INJECTED_CONTEXT_SUBTYPE));
        assert_eq!(users[2].subtype.as_deref(), Some(AUTHORED_USER_SUBTYPE));
        assert_eq!(
            message_data_str(users[2], "clientMessageId"),
            Some("client-authored")
        );

        let mut cross_turn_developer = lines.to_vec();
        cross_turn_developer[4]["payload"]["internal_chat_message_metadata_passthrough"]
            ["turn_id"] = Value::String("other-turn".to_string());
        let cross_turn_path = tmp.path().join("cross-turn-developer-context.jsonl");
        write_terminal_context_fixture(&cross_turn_path, &cross_turn_developer, false);
        let cross_turn_users = parse_rollout_file(&cross_turn_path)
            .expect("cross-turn rollout should parse")
            .into_iter()
            .filter(|message| message.message_type == "user")
            .collect::<Vec<_>>();
        assert_eq!(
            cross_turn_users[0].subtype.as_deref(),
            Some(INJECTED_CONTEXT_SUBTYPE),
            "a cross-turn developer record remains raw-only model input"
        );
        assert_eq!(
            cross_turn_users[1].subtype.as_deref(),
            Some(INJECTED_CONTEXT_SUBTYPE),
            "a broken corridor cannot expose later raw candidates"
        );

        let mut post_boundary_developer = lines.to_vec();
        let developer = post_boundary_developer.remove(6);
        post_boundary_developer.insert(8, developer);
        let post_boundary_path = tmp.path().join("post-boundary-developer-context.jsonl");
        write_terminal_context_fixture(&post_boundary_path, &post_boundary_developer, false);
        let post_boundary_users = parse_rollout_file(&post_boundary_path)
            .expect("post-boundary rollout should parse")
            .into_iter()
            .filter(|message| message.message_type == "user")
            .collect::<Vec<_>>();
        assert_eq!(
            post_boundary_users[0].subtype.as_deref(),
            Some(INJECTED_CONTEXT_SUBTYPE),
            "developer records after the input boundary remain raw-only"
        );
        assert_eq!(
            post_boundary_users[1].subtype.as_deref(),
            Some(INJECTED_CONTEXT_SUBTYPE),
            "developer records after the input boundary cannot expose pending candidates"
        );
    }

    #[test]
    fn load_messages_classifies_overlapping_task_corridors_and_record_refs_per_turn() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("overlapping-task-context.jsonl");
        let authored = "keep our chat in English";
        let lines = [
            json!({
                "timestamp": "2026-07-30T16:22:23Z",
                "type": "session_meta",
                "payload": { "id": "overlapping-task-context" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.4Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-a" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:24.2Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-b" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:33Z",
                "type": "response_item",
                "payload": {
                    "id": "developer-b", "type": "message", "role": "developer",
                    "content": [{ "type": "input_text", "text": "permissions for B" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-b" }
                }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:33.1Z",
                "type": "response_item",
                "payload": {
                    "id": "context-b", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "<environment_context>B</environment_context>" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-b" }
                }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:33.2Z",
                "type": "world_state",
                "payload": { "full": false }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:33.3Z",
                "type": "turn_context",
                "payload": { "turn_id": "turn-b" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:33.4Z",
                "type": "response_item",
                "payload": {
                    "id": "authored-b", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": authored }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-b" }
                }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:33.5Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "client_id": "client-b", "message": authored }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:34Z",
                "type": "response_item",
                "payload": {
                    "id": "developer-a", "type": "message", "role": "developer",
                    "content": [{ "type": "input_text", "text": "permissions for A" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-a" }
                }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:34.1Z",
                "type": "response_item",
                "payload": {
                    "id": "context-a", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "<environment_context>A</environment_context>" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-a" }
                }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:34.2Z",
                "type": "world_state",
                "payload": { "full": false }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:34.3Z",
                "type": "turn_context",
                "payload": { "turn_id": "turn-a" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:34.4Z",
                "type": "response_item",
                "payload": {
                    "id": "authored-a", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": authored }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-a" }
                }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:34.5Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "client_id": "client-a", "message": authored }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:35Z",
                "type": "response_item",
                "payload": {
                    "id": "steer-a", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "steer A" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-a" }
                }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:35.1Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "client_id": "client-a-steer", "message": "steer A" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:36Z",
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": "turn-b" }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let users = parse_rollout_file(&rollout_path)
            .expect("rollout should parse")
            .into_iter()
            .filter(|message| message.message_type == "user")
            .collect::<Vec<_>>();

        assert_eq!(users.len(), 5);
        assert_eq!(users[0].uuid, "context-b");
        assert_eq!(users[0].subtype.as_deref(), Some(INJECTED_CONTEXT_SUBTYPE));
        assert_eq!(users[0].record_ref, None);
        assert_eq!(users[1].uuid, "authored-b");
        assert_eq!(users[1].subtype.as_deref(), Some(AUTHORED_USER_SUBTYPE));
        assert_eq!(
            users[1]
                .record_ref
                .as_ref()
                .map(|record_ref| record_ref.id.as_str()),
            Some("authored-b")
        );
        assert_eq!(
            message_data_str(&users[1], "clientMessageId"),
            Some("client-b")
        );
        assert_eq!(users[2].uuid, "context-a");
        assert_eq!(users[2].subtype.as_deref(), Some(INJECTED_CONTEXT_SUBTYPE));
        assert_eq!(users[2].record_ref, None);
        assert_eq!(users[3].uuid, "authored-a");
        assert_eq!(users[3].subtype.as_deref(), Some(AUTHORED_USER_SUBTYPE));
        assert_eq!(
            users[3]
                .record_ref
                .as_ref()
                .map(|record_ref| record_ref.id.as_str()),
            Some("authored-a")
        );
        assert_eq!(
            message_data_str(&users[3], "clientMessageId"),
            Some("client-a")
        );
        assert_eq!(users[4].uuid, "steer-a");
        assert_eq!(users[4].subtype.as_deref(), Some(STEER_SUBTYPE));
        assert_eq!(
            users[4]
                .record_ref
                .as_ref()
                .map(|record_ref| record_ref.id.as_str()),
            Some("steer-a")
        );
        assert_eq!(
            message_data_str(&users[4], "clientMessageId"),
            Some("client-a-steer")
        );
    }

    #[test]
    #[serial]
    fn snapshot_checkpoints_after_abort_and_does_not_taint_the_next_task() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout_path = sessions_dir.join("rollout-abort-checkpoint.jsonl");
        let initial_lines = [
            json!({
                "timestamp": "2026-08-13T10:00:00Z",
                "type": "session_meta",
                "payload": { "id": "abort-checkpoint" }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:00.1Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-a" }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:00.2Z",
                "type": "response_item",
                "payload": {
                    "id": "prompt-a", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "prompt A" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-a" }
                }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:00.3Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": "prompt A" }
            }),
            json!({
                "timestamp": "2026-08-13T10:00:00.4Z",
                "type": "event_msg",
                "payload": { "type": "turn_aborted", "turn_id": "turn-a", "reason": "interrupted" }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &initial_lines, false);
        let path_text = rollout_path.to_string_lossy();
        let (initial_messages, cursor) =
            match load_session_snapshot(&path_text, None).expect("initial snapshot") {
                SessionSnapshotLoad::Full {
                    messages,
                    cursor: Some(cursor),
                    ..
                } => (messages, cursor),
                _ => panic!("initial snapshot should carry a cursor"),
            };
        assert!(initial_messages
            .iter()
            .any(|message| message.subtype.as_deref() == Some("interruption")));

        append_rollout_lines(
            &rollout_path,
            &[
                json!({
                    "timestamp": "2026-08-13T10:00:01Z",
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-b" }
                }),
                json!({
                    "timestamp": "2026-08-13T10:00:01.1Z",
                    "type": "response_item",
                    "payload": {
                        "id": "assistant-b", "type": "message", "role": "assistant",
                        "content": [{ "type": "output_text", "text": "answer B" }]
                    }
                }),
                json!({
                    "timestamp": "2026-08-13T10:00:01.2Z",
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-b", "duration_ms": 222 }
                }),
            ],
        );

        match load_session_snapshot(&path_text, Some(&cursor)).expect("abort delta") {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                ..
            } => {
                assert_eq!(replace_from, initial_messages.len());
                assert_eq!(
                    messages
                        .iter()
                        .find(|message| message.uuid == "assistant-b")
                        .and_then(|message| message.inference.as_ref())
                        .and_then(|inference| inference.duration_ms),
                    Some(222),
                    "an aborted prior task must not make the next task overlap-ambiguous"
                );
            }
            _ => panic!("an abort should close its lane and checkpoint the accepted prefix"),
        }
    }

    #[test]
    #[serial]
    fn snapshot_keeps_an_overlapping_open_task_in_the_replaceable_suffix() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout_path = sessions_dir.join("rollout-overlapping-snapshot.jsonl");
        let initial_lines = [
            json!({
                "timestamp": "2026-07-30T16:22:23Z",
                "type": "session_meta",
                "payload": { "id": "overlapping-snapshot" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.1Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-a" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.2Z",
                "type": "response_item",
                "payload": {
                    "id": "context-a", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "<environment_context>A</environment_context>" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-a" }
                }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.3Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-b" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.4Z",
                "type": "response_item",
                "payload": {
                    "id": "authored-b", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "prompt B" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-b" }
                }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.5Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "client_id": "client-b", "message": "prompt B" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.6Z",
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": "turn-b" }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &initial_lines, false);
        let path_text = rollout_path.to_string_lossy();
        let (mut cached, cursor) =
            match load_session_snapshot(&path_text, None).expect("initial snapshot") {
                SessionSnapshotLoad::Full {
                    messages,
                    cursor: Some(cursor),
                    ..
                } => (messages, cursor),
                _ => panic!("initial snapshot should carry a cursor"),
            };

        append_rollout_lines(
            &rollout_path,
            &[
                json!({
                    "timestamp": "2026-07-30T16:22:24Z",
                    "type": "world_state",
                    "payload": {}
                }),
                json!({
                    "timestamp": "2026-07-30T16:22:24.1Z",
                    "type": "turn_context",
                    "payload": { "turn_id": "turn-a" }
                }),
                json!({
                    "timestamp": "2026-07-30T16:22:24.2Z",
                    "type": "response_item",
                    "payload": {
                        "id": "authored-a", "type": "message", "role": "user",
                        "content": [{ "type": "input_text", "text": "prompt A" }],
                        "internal_chat_message_metadata_passthrough": { "turn_id": "turn-a" }
                    }
                }),
                json!({
                    "timestamp": "2026-07-30T16:22:24.3Z",
                    "type": "event_msg",
                    "payload": { "type": "user_message", "client_id": "client-a", "message": "prompt A" }
                }),
                json!({
                    "timestamp": "2026-07-30T16:22:24.4Z",
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-a" }
                }),
            ],
        );

        match load_session_snapshot(&path_text, Some(&cursor)).expect("overlap delta") {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                ..
            } => {
                cached.truncate(replace_from);
                cached.extend(messages);
            }
            _ => panic!("the open overlapping task should keep its corridor replaceable"),
        }
        assert_snapshot_matches_fresh(&cached, &rollout_path);
        let context = cached
            .iter()
            .find(|message| message.uuid == "context-a")
            .expect("context A should be retained");
        assert_eq!(context.subtype.as_deref(), Some(INJECTED_CONTEXT_SUBTYPE));
    }

    #[test]
    fn unknown_task_completion_does_not_stamp_the_current_assistant_duration() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("unknown-overlap-completion.jsonl");
        let lines = [
            json!({
                "timestamp": "2026-07-30T16:22:23Z",
                "type": "session_meta",
                "payload": { "id": "unknown-overlap-completion" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.1Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-a" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.2Z",
                "type": "response_item",
                "payload": {
                    "id": "assistant-a", "type": "message", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "working" }]
                }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.3Z",
                "type": "event_msg",
                "payload": {
                    "type": "task_complete", "turn_id": "unknown-turn",
                    "duration_ms": 999, "time_to_first_token_ms": 111
                }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let assistant = parse_rollout_file(&rollout_path)
            .expect("rollout should parse")
            .into_iter()
            .find(|message| message.uuid == "assistant-a")
            .expect("assistant should be retained");
        assert_eq!(
            assistant
                .inference
                .as_ref()
                .and_then(|inference| inference.duration_ms),
            None
        );
        assert_eq!(
            assistant
                .inference
                .as_ref()
                .and_then(|inference| inference.time_to_first_token_ms),
            None
        );
    }

    #[test]
    fn overlapping_completion_does_not_stamp_a_turnless_assistant_from_another_task() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("overlapping-turnless-assistants.jsonl");
        let lines = [
            json!({
                "timestamp": "2026-07-30T16:22:23Z",
                "type": "session_meta",
                "payload": { "id": "overlapping-turnless-assistants" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.1Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-a" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.2Z",
                "type": "response_item",
                "payload": {
                    "id": "assistant-a", "type": "message", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "working A" }]
                }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.3Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-b" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.4Z",
                "type": "response_item",
                "payload": {
                    "id": "assistant-b", "type": "message", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "working B" }]
                }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.5Z",
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": "turn-a", "duration_ms": 111 }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.6Z",
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": "turn-b", "duration_ms": 222 }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let messages = parse_rollout_file(&rollout_path).expect("rollout should parse");
        let assistant_a = messages
            .iter()
            .find(|message| message.uuid == "assistant-a")
            .expect("assistant A should be retained");
        let assistant_b = messages
            .iter()
            .find(|message| message.uuid == "assistant-b")
            .expect("assistant B should be retained");
        assert_eq!(
            message_data_str(assistant_a, "providerTurnId"),
            None,
            "later overlap must revoke inferred ownership from earlier records"
        );
        assert_eq!(message_data_str(assistant_b, "providerTurnId"), None);
        assert_eq!(
            assistant_a
                .inference
                .as_ref()
                .and_then(|inference| inference.duration_ms),
            None,
            "A's ambiguous completion must not claim either turnless assistant"
        );
        assert_eq!(
            assistant_b
                .inference
                .as_ref()
                .and_then(|inference| inference.duration_ms),
            None,
            "a task that overlapped earlier must not regain the turnless fallback"
        );

        let mut reverse_lines = lines.clone();
        reverse_lines[5]["payload"]["turn_id"] = Value::String("turn-b".to_string());
        reverse_lines[5]["payload"]["duration_ms"] = Value::from(222);
        reverse_lines[6]["payload"]["turn_id"] = Value::String("turn-a".to_string());
        reverse_lines[6]["payload"]["duration_ms"] = Value::from(111);
        let reverse_path = tmp
            .path()
            .join("overlapping-turnless-assistants-reverse.jsonl");
        write_terminal_context_fixture(&reverse_path, &reverse_lines, false);
        let reverse_messages =
            parse_rollout_file(&reverse_path).expect("reverse rollout should parse");
        for assistant_id in ["assistant-a", "assistant-b"] {
            assert_eq!(
                reverse_messages
                    .iter()
                    .find(|message| message.uuid == assistant_id)
                    .and_then(|message| message.inference.as_ref())
                    .and_then(|inference| inference.duration_ms),
                None,
                "neither completion order may attribute duration without exact turn provenance"
            );
        }
    }

    #[test]
    fn malformed_or_pre_task_events_cannot_rehabilitate_pending_authorship() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let malformed_event_path = tmp.path().join("malformed-then-valid-user-event.jsonl");
        let malformed_event_lines = [
            json!({
                "timestamp": "2026-07-30T16:22:23Z",
                "type": "session_meta",
                "payload": { "id": "malformed-then-valid-user-event" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.1Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-a" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.2Z",
                "type": "response_item",
                "payload": {
                    "id": "candidate", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "prompt" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-a" }
                }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.3Z",
                "type": "event_msg",
                "payload": { "type": "user_message" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.4Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": "prompt" }
            }),
        ];
        write_terminal_context_fixture(&malformed_event_path, &malformed_event_lines, false);
        let malformed_candidate = parse_rollout_file(&malformed_event_path)
            .expect("malformed-event rollout should parse")
            .into_iter()
            .find(|message| message.uuid == "candidate")
            .expect("candidate should be retained");
        assert_eq!(
            malformed_candidate.subtype.as_deref(),
            Some(INJECTED_CONTEXT_SUBTYPE)
        );

        let pre_task_path = tmp.path().join("unscoped-before-task-start.jsonl");
        let pre_task_lines = [
            json!({
                "timestamp": "2026-07-30T16:22:23Z",
                "type": "session_meta",
                "payload": { "id": "unscoped-before-task-start" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.1Z",
                "type": "response_item",
                "payload": {
                    "id": "unscoped-candidate", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "prompt" }]
                }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.2Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-a" }
            }),
            json!({
                "timestamp": "2026-07-30T16:22:23.3Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": "prompt" }
            }),
        ];
        write_terminal_context_fixture(&pre_task_path, &pre_task_lines, false);
        let unscoped_candidate = parse_rollout_file(&pre_task_path)
            .expect("pre-task rollout should parse")
            .into_iter()
            .find(|message| message.uuid == "unscoped-candidate")
            .expect("unscoped candidate should be retained");
        assert_eq!(
            unscoped_candidate.subtype.as_deref(),
            Some(INJECTED_CONTEXT_SUBTYPE)
        );
    }

    #[test]
    fn load_messages_matches_captured_app_server_authorship_shape() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("app-server-authorship-oracle.jsonl");
        let authored_per_turn = [1usize, 1, 1, 1, 1, 2, 1, 1, 1, 1, 1, 2, 2, 1, 1];
        let mut lines = vec![json!({
            "timestamp": "2026-08-11T05:00:00Z",
            "type": "session_meta",
            "payload": { "id": "app-server-authorship-oracle" }
        })];
        let mut expected_client_ids = Vec::new();

        for (turn_index, authored_count) in authored_per_turn.into_iter().enumerate() {
            let turn_id = format!("turn-{}", turn_index + 1);
            lines.push(json!({
                "timestamp": "2026-08-11T05:00:01Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": turn_id }
            }));
            for authored_index in 0..authored_count {
                let text = format!("turn {} input {}", turn_index + 1, authored_index + 1);
                let client_id = format!("client-{}-{}", turn_index + 1, authored_index + 1);
                expected_client_ids.push(client_id.clone());
                lines.extend([
                    json!({
                        "timestamp": "2026-08-11T05:00:02Z",
                        "type": "response_item",
                        "payload": {
                            "id": format!("item-{}-{}", turn_index + 1, authored_index + 1),
                            "type": "message",
                            "role": "user",
                            "content": [{ "type": "input_text", "text": text }],
                            "internal_chat_message_metadata_passthrough": { "turn_id": turn_id }
                        }
                    }),
                    json!({
                        "timestamp": "2026-08-11T05:00:03Z",
                        "type": "event_msg",
                        "payload": {
                            "type": "user_message",
                            "client_id": client_id,
                            "message": text
                        }
                    }),
                ]);
            }
            if turn_index + 1 == authored_per_turn.len() {
                lines.extend([
                    json!({
                        "timestamp": "2026-08-11T05:00:04Z",
                        "type": "response_item",
                        "payload": {
                            "id": "terminal-context",
                            "type": "message",
                            "role": "user",
                            "content": [{ "type": "input_text", "text": "<environment_context>refresh</environment_context>" }],
                            "internal_chat_message_metadata_passthrough": { "turn_id": turn_id }
                        }
                    }),
                    json!({
                        "timestamp": "2026-08-11T05:00:05Z",
                        "type": "world_state",
                        "payload": {}
                    }),
                    json!({
                        "timestamp": "2026-08-11T05:00:06Z",
                        "type": "response_item",
                        "payload": {
                            "type": "reasoning",
                            "summary": [],
                            "encrypted_content": "opaque",
                            "internal_chat_message_metadata_passthrough": { "turn_id": turn_id }
                        }
                    }),
                ]);
            }
            lines.push(json!({
                "timestamp": "2026-08-11T05:00:07Z",
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": turn_id }
            }));
        }
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let messages = parse_rollout_file(&rollout_path).expect("oracle fixture should parse");
        let authored = messages
            .iter()
            .filter(|message| {
                matches!(
                    message.subtype.as_deref(),
                    Some(AUTHORED_USER_SUBTYPE | STEER_SUBTYPE)
                )
            })
            .collect::<Vec<_>>();
        let steers = authored
            .iter()
            .filter(|message| message.subtype.as_deref() == Some(STEER_SUBTYPE))
            .count();
        let client_ids = authored
            .iter()
            .filter_map(|message| {
                message
                    .data
                    .as_ref()
                    .and_then(|data| data.get("clientMessageId"))
                    .and_then(Value::as_str)
            })
            .collect::<Vec<_>>();
        let mut provider_turn_ids = authored
            .iter()
            .filter_map(|message| {
                message
                    .data
                    .as_ref()
                    .and_then(|data| data.get("providerTurnId"))
                    .and_then(Value::as_str)
            })
            .collect::<Vec<_>>();
        provider_turn_ids.sort_unstable();
        provider_turn_ids.dedup();

        assert_eq!(authored.len(), 18);
        assert_eq!(steers, 3);
        assert_eq!(client_ids, expected_client_ids);
        assert_eq!(provider_turn_ids.len(), 15);
        let context = messages
            .iter()
            .find(|message| message.uuid == "terminal-context")
            .expect("terminal context should remain projected");
        assert_eq!(context.subtype.as_deref(), Some(INJECTED_CONTEXT_SUBTYPE));
        assert_eq!(
            context
                .data
                .as_ref()
                .and_then(|data| data.get("providerTurnId"))
                .and_then(Value::as_str),
            Some("turn-15")
        );
        assert!(context
            .data
            .as_ref()
            .map_or(true, |data| data.get("clientMessageId").is_none()));
    }

    #[test]
    fn load_messages_rejects_cross_turn_boundary_in_ordinary_pairing() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("cross-turn-ordinary-boundary.jsonl");
        let lines = [
            json!({
                "timestamp": "2026-08-11T05:30:00Z",
                "type": "session_meta",
                "payload": { "id": "cross-turn-ordinary-boundary" }
            }),
            json!({
                "timestamp": "2026-08-11T05:30:01Z",
                "type": "response_item",
                "payload": {
                    "id": "context",
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "<environment_context>refresh</environment_context>" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-1" }
                }
            }),
            json!({
                "timestamp": "2026-08-11T05:30:02Z",
                "type": "turn_context",
                "payload": { "turn_id": "turn-2" }
            }),
            json!({
                "timestamp": "2026-08-11T05:30:03Z",
                "type": "response_item",
                "payload": {
                    "id": "authored",
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "real prompt" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-1" }
                }
            }),
            json!({
                "timestamp": "2026-08-11T05:30:04Z",
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "client_id": "client-real",
                    "message": "real prompt"
                }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let messages = parse_rollout_file(&rollout_path).expect("rollout should parse");
        let context = messages
            .iter()
            .find(|message| message.uuid == "context")
            .expect("context candidate should remain projected");
        let authored = messages
            .iter()
            .find(|message| message.uuid == "authored")
            .expect("authored message should remain projected");

        assert_eq!(
            context.subtype.as_deref(),
            Some(INJECTED_CONTEXT_SUBTYPE),
            "a boundary from another physical turn cannot expose raw model input"
        );
        assert_eq!(authored.subtype.as_deref(), Some(AUTHORED_USER_SUBTYPE));
        assert_eq!(message_data_str(authored, "providerTurnId"), Some("turn-1"));
        assert_eq!(
            message_data_str(authored, "clientMessageId"),
            Some("client-real")
        );

        let stale_boundary_path = tmp.path().join("stale-ordinary-boundary.jsonl");
        let stale_boundary_lines = [
            lines[0].clone(),
            lines[1].clone(),
            json!({
                "timestamp": "2026-08-11T05:30:01.5Z",
                "type": "turn_context",
                "payload": { "turn_id": "turn-1" }
            }),
            lines[2].clone(),
            lines[3].clone(),
            lines[4].clone(),
        ];
        write_terminal_context_fixture(&stale_boundary_path, &stale_boundary_lines, false);
        let stale_boundary_messages =
            parse_rollout_file(&stale_boundary_path).expect("rollout should parse");
        let stale_boundary_context = stale_boundary_messages
            .iter()
            .find(|message| message.uuid == "context")
            .expect("context candidate should remain projected");
        assert_eq!(
            stale_boundary_context.subtype.as_deref(),
            Some(INJECTED_CONTEXT_SUBTYPE),
            "a later cross-turn boundary cannot expose an earlier raw candidate"
        );

        let missing_candidate_turn_path = tmp.path().join("missing-candidate-turn.jsonl");
        let mut missing_candidate_turn_lines = lines.clone();
        missing_candidate_turn_lines[1]
            .get_mut("payload")
            .and_then(Value::as_object_mut)
            .expect("candidate payload should be an object")
            .remove("internal_chat_message_metadata_passthrough");
        write_terminal_context_fixture(
            &missing_candidate_turn_path,
            &missing_candidate_turn_lines,
            false,
        );
        let missing_candidate_turn_messages =
            parse_rollout_file(&missing_candidate_turn_path).expect("rollout should parse");
        let missing_candidate_turn_context = missing_candidate_turn_messages
            .iter()
            .find(|message| message.uuid == "context")
            .expect("context candidate should remain projected");
        assert_eq!(
            missing_candidate_turn_context.subtype.as_deref(),
            Some(INJECTED_CONTEXT_SUBTYPE),
            "a candidate without a physical turn remains raw-only"
        );
    }

    #[test]
    fn duplicate_canonical_client_id_does_not_hide_a_visible_steer() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("duplicate-client-id.jsonl");
        let lines = [
            json!({
                "timestamp": "2026-08-11T06:00:00Z",
                "type": "session_meta",
                "payload": { "id": "duplicate-client-id" }
            }),
            json!({
                "timestamp": "2026-08-11T06:00:01Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-1" }
            }),
            json!({
                "timestamp": "2026-08-11T06:00:02Z",
                "type": "response_item",
                "payload": {
                    "id": "primary",
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "primary" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-1" }
                }
            }),
            json!({
                "timestamp": "2026-08-11T06:00:03Z",
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "client_id": "duplicate-client",
                    "message": "primary"
                }
            }),
            json!({
                "timestamp": "2026-08-11T06:00:04Z",
                "type": "response_item",
                "payload": {
                    "id": "duplicate",
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "duplicate" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-1" }
                }
            }),
            json!({
                "timestamp": "2026-08-11T06:00:05Z",
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "client_id": "duplicate-client",
                    "message": "duplicate"
                }
            }),
            json!({
                "timestamp": "2026-08-11T06:00:06Z",
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": "turn-1" }
            }),
        ];
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let messages = parse_rollout_file(&rollout_path).expect("fixture should parse");
        let primary = messages
            .iter()
            .find(|message| message.uuid == "primary")
            .expect("primary input should be projected");
        let duplicate = messages
            .iter()
            .find(|message| message.uuid == "duplicate")
            .expect("duplicate canonical input should remain projected");
        assert_eq!(primary.subtype.as_deref(), Some(AUTHORED_USER_SUBTYPE));
        assert_eq!(
            message_data_str(primary, "clientMessageId"),
            Some("duplicate-client")
        );
        assert_eq!(duplicate.subtype.as_deref(), Some(STEER_SUBTYPE));
        assert_eq!(
            message_data_str(duplicate, "clientMessageId"),
            Some("duplicate-client")
        );
    }

    #[test]
    #[serial]
    fn load_messages_preserves_authored_injection_lookalike() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout_path = sessions_dir.join("rollout-authored-lookalike.jsonl");
        let authored =
            "# AGENTS.md instructions\n<INSTRUCTIONS>\nKeep this authored text.\n</INSTRUCTIONS>";
        let lines = [
            json!({
                "timestamp": "2026-08-07T10:00:00Z",
                "type": "session_meta",
                "payload": { "id": "authored-lookalike" }
            }),
            json!({
                "timestamp": "2026-08-07T10:00:01Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-1" }
            }),
            json!({
                "timestamp": "2026-08-07T10:00:01.5Z",
                "type": "response_item",
                "payload": {
                    "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "authored event was lost" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "other-turn" }
                }
            }),
            json!({
                "timestamp": "2026-08-07T10:00:01.75Z",
                "type": "world_state",
                "payload": {}
            }),
            json!({
                "timestamp": "2026-08-07T10:00:02Z",
                "type": "response_item",
                "payload": {
                    "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": authored }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": "turn-1" }
                }
            }),
            json!({
                "timestamp": "2026-08-07T10:00:03Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": authored }
            }),
            json!({
                "timestamp": "2026-08-07T10:00:04Z",
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": "turn-1" }
            }),
        ];
        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n"))
            .expect("rollout fixture should be written");

        let messages = load_messages(rollout_path.to_str().unwrap()).expect("rollout should parse");
        let users = messages
            .iter()
            .filter(|message| message.message_type == "user")
            .collect::<Vec<_>>();

        assert_eq!(
            users[0].subtype.as_deref(),
            Some(INJECTED_CONTEXT_SUBTYPE),
            "a cross-turn row with a missing canonical event remains raw-only"
        );
        assert_eq!(users[1].subtype.as_deref(), Some(AUTHORED_USER_SUBTYPE));
        assert_eq!(
            users[1]
                .content
                .as_ref()
                .and_then(Value::as_array)
                .and_then(|content| content.first())
                .and_then(|item| item.get("text"))
                .and_then(Value::as_str),
            Some(authored)
        );
    }

    fn terminal_context_fixture(
        active_turn_id: &str,
        prior_authored_turn_id: Option<&str>,
        context_turn_id: &str,
        include_boundary: bool,
        activity_turn_id: Option<&str>,
        include_second_pending: bool,
        terminal_turn_id: &str,
    ) -> Vec<Value> {
        let mut lines = vec![
            json!({
                "timestamp": "2026-08-11T04:00:00Z",
                "type": "session_meta",
                "payload": { "id": "terminal-context" }
            }),
            json!({
                "timestamp": "2026-08-11T04:00:01Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": active_turn_id }
            }),
        ];
        if let Some(prior_authored_turn_id) = prior_authored_turn_id {
            lines.extend([
                json!({
                    "timestamp": "2026-08-11T04:00:02Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message", "role": "user",
                        "content": [{ "type": "input_text", "text": "implement the change" }],
                        "internal_chat_message_metadata_passthrough": { "turn_id": prior_authored_turn_id }
                    }
                }),
                json!({
                    "timestamp": "2026-08-11T04:00:03Z",
                    "type": "event_msg",
                    "payload": { "type": "user_message", "message": "implement the change" }
                }),
            ]);
        }
        lines.push(json!({
            "timestamp": "2026-08-11T04:00:04Z",
            "type": "response_item",
            "payload": {
                "type": "message", "role": "user",
                "content": [{ "type": "input_text", "text": "<environment_context>refresh</environment_context>" }],
                "internal_chat_message_metadata_passthrough": { "turn_id": context_turn_id }
            }
        }));
        if include_second_pending {
            lines.push(json!({
                "timestamp": "2026-08-11T04:00:04.5Z",
                "type": "response_item",
                "payload": {
                    "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "second unresolved record" }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": active_turn_id }
                }
            }));
        }
        if include_boundary {
            lines.push(json!({
                "timestamp": "2026-08-11T04:00:05Z",
                "type": "world_state",
                "payload": { "full": false }
            }));
        }
        if let Some(activity_turn_id) = activity_turn_id {
            lines.push(json!({
                "timestamp": "2026-08-11T04:00:06Z",
                "type": "response_item",
                "payload": {
                    "type": "reasoning", "summary": [], "encrypted_content": "opaque",
                    "internal_chat_message_metadata_passthrough": { "turn_id": activity_turn_id }
                }
            }));
        }
        lines.push(json!({
            "timestamp": "2026-08-11T04:00:07Z",
            "type": "event_msg",
            "payload": { "type": "task_complete", "turn_id": terminal_turn_id }
        }));
        lines
    }

    fn write_terminal_context_fixture(path: &Path, lines: &[Value], malformed_gap: bool) {
        let mut serialized = lines.iter().map(Value::to_string).collect::<Vec<_>>();
        if malformed_gap {
            serialized.insert(serialized.len() - 1, "{malformed".to_string());
        }
        fs::write(path, format!("{}\n", serialized.join("\n")))
            .expect("terminal context fixture should be written");
    }

    #[test]
    fn load_messages_marks_completed_same_turn_context_refresh_as_injected() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("terminal-context.jsonl");
        let mut lines = terminal_context_fixture(
            "turn-1",
            Some("turn-1"),
            "turn-1",
            true,
            Some("turn-1"),
            false,
            "turn-1",
        );
        lines.splice(
            lines.len() - 1..lines.len() - 1,
            [
                json!({
                    "timestamp": "2026-08-11T04:00:06.1Z",
                    "type": "event_msg",
                    "payload": { "type": "token_count" }
                }),
                json!({
                    "timestamp": "2026-08-11T04:00:06.2Z",
                    "type": "event_msg",
                    "payload": { "type": "agent_message", "message": "duplicate activity" }
                }),
                json!({
                    "timestamp": "2026-08-11T04:00:06.3Z",
                    "type": "event_msg",
                    "payload": { "type": "patch_apply_end", "turn_id": "turn-1" }
                }),
                json!({
                    "timestamp": "2026-08-11T04:00:06.4Z",
                    "type": "response_item",
                    "payload": {
                        "type": "function_call_output",
                        "call_id": "call-1",
                        "output": "done",
                        "internal_chat_message_metadata_passthrough": { "turn_id": "turn-1" }
                    }
                }),
            ],
        );
        write_terminal_context_fixture(&rollout_path, &lines, false);

        let messages = parse_rollout_file(&rollout_path).expect("rollout should parse");
        let context = messages
            .iter()
            .find(|message| {
                message.message_type == "user"
                    && message
                        .content
                        .as_ref()
                        .is_some_and(|content| content.to_string().contains("environment_context"))
            })
            .expect("context refresh should remain in the base projection");
        assert_eq!(context.subtype.as_deref(), Some(INJECTED_CONTEXT_SUBTYPE));
        let authored = messages
            .iter()
            .find(|message| message.subtype.as_deref() == Some(AUTHORED_USER_SUBTYPE))
            .expect("authored prompt should remain projected");
        assert_eq!(message_data_str(authored, "providerTurnId"), Some("turn-1"));
        assert_eq!(message_data_str(authored, "clientMessageId"), None);
    }

    #[test]
    fn load_messages_terminal_context_inference_fails_open_without_each_proof() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let unexpected_valid_record = {
            let mut lines = terminal_context_fixture(
                "turn-1",
                Some("turn-1"),
                "turn-1",
                true,
                Some("turn-1"),
                false,
                "turn-1",
            );
            lines.insert(
                lines.len() - 1,
                json!({
                    "timestamp": "2026-08-11T04:00:06.5Z",
                    "type": "future_protocol_record",
                    "payload": { "turn_id": "turn-1" }
                }),
            );
            lines
        };
        let unexpected_event = {
            let mut lines = terminal_context_fixture(
                "turn-1",
                Some("turn-1"),
                "turn-1",
                true,
                Some("turn-1"),
                false,
                "turn-1",
            );
            lines.insert(
                lines.len() - 1,
                json!({
                    "timestamp": "2026-08-11T04:00:06.5Z",
                    "type": "event_msg",
                    "payload": { "type": "future_event", "turn_id": "turn-1" }
                }),
            );
            lines
        };
        let unexpected_response_item = {
            let mut lines = terminal_context_fixture(
                "turn-1",
                Some("turn-1"),
                "turn-1",
                true,
                Some("turn-1"),
                false,
                "turn-1",
            );
            lines.insert(
                lines.len() - 1,
                json!({
                    "timestamp": "2026-08-11T04:00:06.5Z",
                    "type": "response_item",
                    "payload": {
                        "type": "future_agent_activity",
                        "internal_chat_message_metadata_passthrough": { "turn_id": "turn-1" }
                    }
                }),
            );
            lines
        };
        let boundary_after_activity = {
            let mut lines = terminal_context_fixture(
                "turn-1",
                Some("turn-1"),
                "turn-1",
                true,
                Some("turn-1"),
                false,
                "turn-1",
            );
            lines.insert(
                lines.len() - 1,
                json!({
                    "timestamp": "2026-08-11T04:00:06.5Z",
                    "type": "turn_context",
                    "payload": { "turn_id": "turn-1" }
                }),
            );
            lines
        };
        let activity_before_boundary = {
            let mut lines = terminal_context_fixture(
                "turn-1",
                Some("turn-1"),
                "turn-1",
                true,
                Some("turn-1"),
                false,
                "turn-1",
            );
            lines.swap(5, 6);
            lines.insert(
                lines.len() - 1,
                json!({
                    "timestamp": "2026-08-11T04:00:06.5Z",
                    "type": "response_item",
                    "payload": {
                        "type": "reasoning",
                        "summary": [],
                        "encrypted_content": "opaque-again",
                        "internal_chat_message_metadata_passthrough": { "turn_id": "turn-1" }
                    }
                }),
            );
            lines
        };
        let mismatched_then_matching_completion = {
            let mut lines = terminal_context_fixture(
                "turn-1",
                Some("turn-1"),
                "turn-1",
                true,
                Some("turn-1"),
                false,
                "other-turn",
            );
            lines.push(json!({
                "timestamp": "2026-08-11T04:00:08Z",
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": "turn-1" }
            }));
            lines
        };
        let cross_turn_turn_context = {
            let mut lines = terminal_context_fixture(
                "turn-1",
                Some("turn-1"),
                "turn-1",
                true,
                Some("turn-1"),
                false,
                "turn-1",
            );
            lines[5] = json!({
                "timestamp": "2026-08-11T04:00:05Z",
                "type": "turn_context",
                "payload": { "turn_id": "other-turn" }
            });
            lines
        };
        let cross_turn_world_state = {
            let mut lines = terminal_context_fixture(
                "turn-1",
                Some("turn-1"),
                "turn-1",
                true,
                Some("turn-1"),
                false,
                "turn-1",
            );
            lines[5] = json!({
                "timestamp": "2026-08-11T04:00:05Z",
                "type": "world_state",
                "payload": { "turn_id": "other-turn" }
            });
            lines
        };
        let turn_context_without_turn_id = {
            let mut lines = terminal_context_fixture(
                "turn-1",
                Some("turn-1"),
                "turn-1",
                true,
                Some("turn-1"),
                false,
                "turn-1",
            );
            lines[5] = json!({
                "timestamp": "2026-08-11T04:00:05Z",
                "type": "turn_context",
                "payload": {}
            });
            lines
        };
        let malformed_world_state = {
            let mut lines = terminal_context_fixture(
                "turn-1",
                Some("turn-1"),
                "turn-1",
                true,
                Some("turn-1"),
                false,
                "turn-1",
            );
            lines[5] = json!({
                "timestamp": "2026-08-11T04:00:05Z",
                "type": "world_state",
                "payload": "malformed"
            });
            lines
        };
        let cases = [
            (
                "no-prior-authored-pair",
                terminal_context_fixture(
                    "turn-1",
                    None,
                    "turn-1",
                    true,
                    Some("turn-1"),
                    false,
                    "turn-1",
                ),
                false,
            ),
            (
                "cross-turn-prior-authored-pair",
                terminal_context_fixture(
                    "turn-1",
                    Some("other-turn"),
                    "turn-1",
                    true,
                    Some("turn-1"),
                    false,
                    "turn-1",
                ),
                false,
            ),
            (
                "cross-turn-context",
                terminal_context_fixture(
                    "turn-1",
                    Some("turn-1"),
                    "other-turn",
                    true,
                    Some("turn-1"),
                    false,
                    "turn-1",
                ),
                false,
            ),
            (
                "no-input-boundary",
                terminal_context_fixture(
                    "turn-1",
                    Some("turn-1"),
                    "turn-1",
                    false,
                    Some("turn-1"),
                    false,
                    "turn-1",
                ),
                false,
            ),
            (
                "no-agent-activity",
                terminal_context_fixture(
                    "turn-1",
                    Some("turn-1"),
                    "turn-1",
                    true,
                    None,
                    false,
                    "turn-1",
                ),
                false,
            ),
            (
                "cross-turn-agent-activity",
                terminal_context_fixture(
                    "turn-1",
                    Some("turn-1"),
                    "turn-1",
                    true,
                    Some("other-turn"),
                    false,
                    "turn-1",
                ),
                false,
            ),
            (
                "multiple-pending-records",
                terminal_context_fixture(
                    "turn-1",
                    Some("turn-1"),
                    "turn-1",
                    true,
                    Some("turn-1"),
                    true,
                    "turn-1",
                ),
                false,
            ),
            (
                "mismatched-terminal",
                terminal_context_fixture(
                    "turn-1",
                    Some("turn-1"),
                    "turn-1",
                    true,
                    Some("turn-1"),
                    false,
                    "other-turn",
                ),
                false,
            ),
            (
                "malformed-gap",
                terminal_context_fixture(
                    "turn-1",
                    Some("turn-1"),
                    "turn-1",
                    true,
                    Some("turn-1"),
                    false,
                    "turn-1",
                ),
                true,
            ),
            ("unexpected-valid-record", unexpected_valid_record, false),
            ("unexpected-event", unexpected_event, false),
            ("unexpected-response-item", unexpected_response_item, false),
            ("boundary-after-activity", boundary_after_activity, false),
            ("activity-before-boundary", activity_before_boundary, false),
            (
                "mismatched-then-matching-completion",
                mismatched_then_matching_completion,
                false,
            ),
            ("cross-turn-turn-context", cross_turn_turn_context, false),
            ("cross-turn-world-state", cross_turn_world_state, false),
            (
                "turn-context-without-turn-id",
                turn_context_without_turn_id,
                false,
            ),
            ("malformed-world-state", malformed_world_state, false),
        ];

        for (name, lines, malformed_gap) in cases {
            let rollout_path = tmp.path().join(format!("{name}.jsonl"));
            write_terminal_context_fixture(&rollout_path, &lines, malformed_gap);
            let messages = parse_rollout_file(&rollout_path).expect("rollout should parse");
            let unresolved = messages
                .iter()
                .find(|message| {
                    message.message_type == "user"
                        && message.content.as_ref().is_some_and(|content| {
                            content.to_string().contains("environment_context")
                        })
                })
                .expect("candidate should remain visible");
            assert_eq!(
                unresolved.subtype.as_deref(),
                Some(INJECTED_CONTEXT_SUBTYPE),
                "{name} must not expose raw model input"
            );
        }
    }

    #[test]
    #[serial]
    fn snapshot_reclassifies_same_turn_context_only_after_matching_completion() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let path = write_snapshot_fixture(&sessions_dir, "snapshot-terminal-context");
        let path_text = path.to_string_lossy();

        let mut active_lines = terminal_context_fixture(
            "turn-2",
            Some("turn-2"),
            "turn-2",
            true,
            Some("turn-2"),
            false,
            "turn-2",
        );
        active_lines.remove(0);
        active_lines.pop();
        append_rollout_lines(&path, &active_lines);

        let (mut cached, cursor) =
            match load_session_snapshot(&path_text, None).expect("unresolved snapshot") {
                SessionSnapshotLoad::Full {
                    messages,
                    cursor: Some(cursor),
                    ..
                } => (messages, cursor),
                _ => panic!("initial snapshot should carry a cursor"),
            };
        let unresolved = cached
            .iter()
            .find(|message| {
                message.message_type == "user"
                    && message
                        .content
                        .as_ref()
                        .is_some_and(|content| content.to_string().contains("environment_context"))
            })
            .expect("context refresh should be visible before completion");
        assert_eq!(
            unresolved.subtype.as_deref(),
            Some(INJECTED_CONTEXT_SUBTYPE)
        );

        append_rollout_lines(
            &path,
            &[json!({
                "timestamp": "2026-08-11T04:00:07Z",
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": "turn-2" }
            })],
        );
        match load_session_snapshot(&path_text, Some(&cursor)).expect("resolved replacement") {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                ..
            } => {
                cached.truncate(replace_from);
                cached.extend(messages);
            }
            _ => panic!("matching completion should replace the active suffix"),
        }
        assert_snapshot_matches_fresh(&cached, &path);
        assert!(cached.iter().any(|message| {
            message.subtype.as_deref() == Some(INJECTED_CONTEXT_SUBTYPE)
                && message
                    .content
                    .as_ref()
                    .is_some_and(|content| content.to_string().contains("environment_context"))
        }));
    }

    #[test]
    #[serial]
    fn snapshot_reclassifies_unresolved_context_after_authored_event_arrives() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let path = write_snapshot_fixture(&sessions_dir, "snapshot-injected-context");
        let path_text = path.to_string_lossy();

        append_rollout_lines(
            &path,
            &[
                json!({
                    "timestamp": "2026-08-07T10:01:00Z",
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-2" }
                }),
                json!({
                    "timestamp": "2026-08-07T10:01:01Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message", "role": "user",
                        "content": [{ "type": "input_text", "text": "<future_context>pending</future_context>" }],
                        "internal_chat_message_metadata_passthrough": { "turn_id": "turn-2" }
                    }
                }),
            ],
        );

        let (mut cached, cursor) =
            match load_session_snapshot(&path_text, None).expect("initial snapshot") {
                SessionSnapshotLoad::Full {
                    messages,
                    cursor: Some(cursor),
                    ..
                } => (messages, cursor),
                _ => panic!("initial snapshot should carry a cursor"),
            };
        let unresolved = cached
            .iter()
            .find(|message| {
                message.message_type == "user"
                    && message
                        .content
                        .as_ref()
                        .is_some_and(|content| content.to_string().contains("future_context"))
            })
            .expect("unresolved context should remain visible");
        assert_eq!(
            unresolved.subtype.as_deref(),
            Some(INJECTED_CONTEXT_SUBTYPE),
            "EOF without a canonical event must keep raw model input hidden"
        );

        append_rollout_lines(
            &path,
            &[
                json!({
                    "timestamp": "2026-08-07T10:01:01.5Z",
                    "type": "world_state",
                    "payload": {}
                }),
                json!({
                    "timestamp": "2026-08-07T10:01:02Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message", "role": "user",
                        "content": [{ "type": "input_text", "text": "authored prompt" }],
                        "internal_chat_message_metadata_passthrough": { "turn_id": "turn-2" }
                    }
                }),
                json!({
                    "timestamp": "2026-08-07T10:01:03Z",
                    "type": "event_msg",
                    "payload": {
                        "type": "user_message",
                        "client_id": "incremental-authored-client",
                        "message": "authored prompt"
                    }
                }),
                json!({
                    "timestamp": "2026-08-07T10:01:04Z",
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-2" }
                }),
            ],
        );

        match load_session_snapshot(&path_text, Some(&cursor)).expect("resolved replacement") {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                ..
            } => {
                cached.truncate(replace_from);
                cached.extend(messages);
            }
            _ => panic!("the active suffix should be replaced after append"),
        }
        assert_snapshot_matches_fresh(&cached, &path);
        assert!(cached.iter().any(|message| {
            message.subtype.as_deref() == Some("injected_context")
                && message
                    .content
                    .as_ref()
                    .is_some_and(|content| content.to_string().contains("future_context"))
        }));
        let authored = cached
            .iter()
            .find(|message| {
                message_data_str(message, "clientMessageId") == Some("incremental-authored-client")
            })
            .expect("appended authored input should be reclassified");
        assert_eq!(message_data_str(authored, "providerTurnId"), Some("turn-2"));
        assert_eq!(
            message_data_str(authored, "clientMessageId"),
            Some("incremental-authored-client")
        );
    }

    #[test]
    #[serial]
    fn load_sessions_includes_archived_sessions() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        let archived_dir = codex_home.join("archived_sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        fs::create_dir_all(&archived_dir).expect("archived dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);

        let project_cwd = "/Users/jack/client/claude-code-history-viewer";
        let active_rollout = sessions_dir.join("rollout-active.jsonl");
        let archived_rollout = archived_dir.join("rollout-archived.jsonl");
        let active_lines = [
            json!({
                "type": "session_meta",
                "payload": { "id": "active-session", "cwd": project_cwd }
            }),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "created_at": "2026-02-21T10:00:00Z",
                    "content": [{ "type": "input_text", "text": "active" }]
                }
            }),
        ];
        let archived_lines = [
            json!({
                "type": "session_meta",
                "payload": { "id": "archived-session", "cwd": project_cwd }
            }),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "created_at": "2026-02-21T11:00:00Z",
                    "content": [{ "type": "input_text", "text": "archived" }]
                }
            }),
        ];
        let active_content = active_lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let archived_content = archived_lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&active_rollout, format!("{active_content}\n"))
            .expect("active fixture should be written");
        fs::write(&archived_rollout, format!("{archived_content}\n"))
            .expect("archived fixture should be written");

        let sessions = load_sessions(&format!("codex://{project_cwd}"), false)
            .expect("sessions should be loaded");

        assert_eq!(sessions.len(), 2);
        let active = sessions
            .iter()
            .find(|s| s.actual_session_id == "active-session")
            .expect("active session should be listed");
        let archived = sessions
            .iter()
            .find(|s| s.actual_session_id == "archived-session")
            .expect("archived session should be listed");
        assert!(!is_archived_session_path(Path::new(&active.file_path)));
        assert!(is_archived_session_path(Path::new(&archived.file_path)));
    }

    #[test]
    #[serial]
    fn missing_cwd_sessions_load_from_unknown_project() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);

        let rollout_path = sessions_dir.join("rollout-no-cwd.jsonl");
        let lines = [
            json!({
                "type": "session_meta",
                "payload": { "id": "no-cwd-session" }
            }),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "created_at": "2026-02-21T10:00:00Z",
                    "content": [{ "type": "input_text", "text": "missing cwd" }]
                }
            }),
        ];
        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n")).expect("fixture should be written");

        let projects = scan_projects_from_path(
            codex_home
                .to_str()
                .expect("codex home path should be valid UTF-8"),
        )
        .expect("projects should be scanned");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].path, "codex://unknown");

        let sessions = load_sessions("codex://unknown", false).expect("sessions should be loaded");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].actual_session_id, "no-cwd-session");
    }

    #[test]
    #[serial]
    fn load_sessions_does_not_mark_generated_sqlite_title_as_renamed() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);

        let project_cwd = "/Users/jack/client/claude-code-history-viewer";
        write_codex_rollout(
            &sessions_dir,
            "rollout-native-title.jsonl",
            "native-title-session",
            project_cwd,
            "Original first prompt",
        );
        create_codex_state_db(
            &codex_home,
            &[(
                "native-title-session",
                "Generated Codex title",
                "Original first prompt",
            )],
        );
        write_session_index(
            &codex_home,
            &[json!({
                "id": "native-title-session",
                "thread_name": "Generated Codex title"
            })],
        );

        let sessions = load_sessions(&format!("codex://{project_cwd}"), false)
            .expect("sessions should be loaded");

        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].summary.as_deref(),
            Some("Generated Codex title")
        );
        assert!(!sessions[0].is_renamed);
    }

    #[test]
    #[serial]
    fn native_title_uses_latest_session_index_name_when_sqlite_title_is_preview() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let project_cwd = "/Users/jack/client/claude-code-history-viewer";
        write_codex_rollout(
            &sessions_dir,
            "rollout-index-title.jsonl",
            "index-title-session",
            project_cwd,
            "Original first prompt",
        );
        create_codex_state_db(
            &codex_home,
            &[(
                "index-title-session",
                "Original first prompt",
                "Original first prompt",
            )],
        );
        write_session_index(
            &codex_home,
            &[
                json!({"id":"index-title-session","thread_name":"Older title","updated_at":"2026-02-21T10:00:00Z"}),
                json!({"malformed":"ignored"}),
                json!({"id":"index-title-session","thread_name":"Persisted title","updated_at":"2026-02-21T11:00:00Z"}),
            ],
        );

        let sessions = load_sessions(&format!("codex://{project_cwd}"), false)
            .expect("sessions should be loaded");

        assert_eq!(sessions[0].summary.as_deref(), Some("Persisted title"));
        assert_eq!(
            sessions[0].title_history,
            vec!["Original first prompt", "Older title"]
        );
        assert!(sessions[0].is_renamed);
    }

    #[test]
    #[serial]
    fn native_title_prefers_paginated_sqlite_name_over_derived_title_and_index() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("09")
            .join("08");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let project_cwd = "/Users/jack/client/claude-code-history-viewer";
        write_codex_rollout(
            &sessions_dir,
            "rollout-paginated-name.jsonl",
            "paginated-name-session",
            project_cwd,
            "Original first prompt",
        );

        let conn = Connection::open(codex_home.join(STATE_DB_FILENAME))
            .expect("codex state db should be created");
        conn.execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                name TEXT,
                preview TEXT NOT NULL,
                first_user_message TEXT NOT NULL,
                history_mode TEXT NOT NULL
            )",
            [],
        )
        .expect("threads table should be created");
        conn.execute(
            "INSERT INTO threads (id, title, name, preview, first_user_message, history_mode)
             VALUES (?1, ?2, ?3, ?2, ?2, 'paginated')",
            rusqlite::params![
                "paginated-name-session",
                "Original first prompt",
                "Current explicit name"
            ],
        )
        .expect("paginated thread row should be inserted");
        drop(conn);
        write_session_index(
            &codex_home,
            &[json!({
                "id": "paginated-name-session",
                "thread_name": "Stale compatibility-index name"
            })],
        );

        let sessions = load_sessions(&format!("codex://{project_cwd}"), false)
            .expect("sessions should be loaded");

        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].summary.as_deref(),
            Some("Current explicit name")
        );
        assert_eq!(
            sessions[0].title_history,
            vec!["Original first prompt", "Stale compatibility-index name"]
        );
        assert!(sessions[0].is_renamed);
    }

    #[test]
    fn paginated_sqlite_name_preserves_generated_and_reset_rename_markers() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let conn = Connection::open(tmp.path().join(STATE_DB_FILENAME))
            .expect("codex state db should be created");
        conn.execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                name TEXT,
                preview TEXT NOT NULL,
                first_user_message TEXT NOT NULL,
                history_mode TEXT NOT NULL
            )",
            [],
        )
        .expect("threads table should be created");
        for (id, title, name, preview) in [
            (
                "generated-name-session",
                "Generated title",
                "Generated title",
                "Original first prompt",
            ),
            (
                "reset-name-session",
                "Generated title",
                "Original first prompt",
                "Original first prompt",
            ),
        ] {
            conn.execute(
                "INSERT INTO threads (id, title, name, preview, first_user_message, history_mode)
                 VALUES (?1, ?2, ?3, ?4, ?4, 'paginated')",
                rusqlite::params![id, title, name, preview],
            )
            .expect("paginated thread row should be inserted");
        }
        drop(conn);
        write_session_index(
            tmp.path(),
            &[
                json!({"id":"generated-name-session","thread_name":"Generated title"}),
                json!({"id":"reset-name-session","thread_name":"Temporary manual name"}),
                json!({"id":"reset-name-session","thread_name":"Original first prompt"}),
            ],
        );

        let titles = load_native_title_index(tmp.path().to_str().unwrap());
        let generated = titles
            .get("generated-name-session")
            .expect("generated title should be loaded");
        assert_eq!(generated.title, "Generated title");
        assert_eq!(generated.title_history, vec!["Original first prompt"]);
        assert!(!generated.is_renamed);

        let reset = titles
            .get("reset-name-session")
            .expect("reset title should be loaded");
        assert_eq!(reset.title, "Original first prompt");
        assert_eq!(
            reset.title_history,
            vec![
                "Original first prompt",
                "Generated title",
                "Temporary manual name"
            ]
        );
        assert!(!reset.is_renamed);
    }

    #[test]
    #[serial]
    fn native_title_treats_latest_preview_name_as_reset() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let project_cwd = "/Users/jack/client/claude-code-history-viewer";
        write_codex_rollout(
            &sessions_dir,
            "rollout-reset-title.jsonl",
            "reset-title-session",
            project_cwd,
            "Original first prompt",
        );
        create_codex_state_db(
            &codex_home,
            &[(
                "reset-title-session",
                "Original first prompt",
                "Original first prompt",
            )],
        );
        write_session_index(
            &codex_home,
            &[
                json!({"id":"reset-title-session","thread_name":"Temporary title","updated_at":"2026-02-21T10:00:00Z"}),
                json!({"id":"reset-title-session","thread_name":"Original first prompt","updated_at":"2026-02-21T11:00:00Z"}),
            ],
        );

        let sessions = load_sessions(&format!("codex://{project_cwd}"), false)
            .expect("sessions should be loaded");

        assert_eq!(
            sessions[0].summary.as_deref(),
            Some("Original first prompt")
        );
        assert!(!sessions[0].is_renamed);
    }

    #[test]
    #[serial]
    fn native_title_prefers_distinct_sqlite_title_over_legacy_index() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let project_cwd = "/Users/jack/client/claude-code-history-viewer";
        write_codex_rollout(
            &sessions_dir,
            "rollout-sqlite-title.jsonl",
            "sqlite-title-session",
            project_cwd,
            "Original first prompt",
        );
        create_codex_state_db(
            &codex_home,
            &[(
                "sqlite-title-session",
                "Current SQLite title",
                "Original first prompt",
            )],
        );
        write_session_index(
            &codex_home,
            &[
                json!({"id":"sqlite-title-session","thread_name":"Legacy index title","updated_at":"2026-02-21T10:00:00Z"}),
            ],
        );

        let sessions = load_sessions(&format!("codex://{project_cwd}"), false)
            .expect("sessions should be loaded");

        assert_eq!(sessions[0].summary.as_deref(), Some("Current SQLite title"));
        assert!(sessions[0].is_renamed);
    }

    #[test]
    #[serial]
    fn native_title_compares_with_preview_not_injected_first_user_message() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let project_cwd = "/Users/jack/client/claude-code-history-viewer";
        write_codex_rollout(
            &sessions_dir,
            "rollout-preview-title.jsonl",
            "preview-title-session",
            project_cwd,
            "Injected wrapper",
        );
        create_codex_state_db(
            &codex_home,
            &[(
                "preview-title-session",
                "Actual first prompt",
                "Actual first prompt",
            )],
        );
        let conn = Connection::open(codex_home.join(STATE_DB_FILENAME))
            .expect("codex state db should be readable");
        conn.execute(
            "UPDATE threads SET first_user_message = ?1 WHERE id = ?2",
            rusqlite::params!["Injected wrapper", "preview-title-session"],
        )
        .expect("first user message should be updated");

        let sessions = load_sessions(&format!("codex://{project_cwd}"), false)
            .expect("sessions should be loaded");

        assert_eq!(sessions[0].summary.as_deref(), Some("Actual first prompt"));
        assert!(!sessions[0].is_renamed);
    }

    #[test]
    fn native_title_uses_session_index_without_sqlite() {
        let tmp = TempDir::new().expect("temp dir should be created");
        write_session_index(
            tmp.path(),
            &[json!({
                "id": "index-only-session",
                "thread_name": "Persisted index-only title"
            })],
        );

        let titles = load_native_title_index(tmp.path().to_str().unwrap());
        let title = titles
            .get("index-only-session")
            .expect("index-only title should be loaded");

        assert_eq!(title.title, "Persisted index-only title");
        assert!(title.is_renamed);
    }

    #[test]
    fn native_title_marks_changed_index_history_when_latest_matches_sqlite() {
        let tmp = TempDir::new().expect("temp dir should be created");
        create_codex_state_db(
            tmp.path(),
            &[(
                "renamed-after-generation",
                "Manual title",
                "Original first prompt",
            )],
        );
        write_session_index(
            tmp.path(),
            &[
                json!({"id":"renamed-after-generation","thread_name":"Generated title"}),
                json!({"id":"renamed-after-generation","thread_name":"Manual title"}),
            ],
        );

        let titles = load_native_title_index(tmp.path().to_str().unwrap());
        let title = titles
            .get("renamed-after-generation")
            .expect("changed title history should be loaded");

        assert_eq!(title.title, "Manual title");
        assert_eq!(
            title.title_history,
            vec!["Original first prompt", "Generated title"]
        );
        assert!(title.is_renamed);
    }

    #[test]
    fn native_title_supports_legacy_database_without_preview() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let conn = Connection::open(tmp.path().join(STATE_DB_FILENAME))
            .expect("legacy Codex state db should be created");
        conn.execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                first_user_message TEXT NOT NULL
            )",
            [],
        )
        .expect("legacy threads table should be created");
        conn.execute(
            "INSERT INTO threads (id, title, first_user_message) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                "legacy-session",
                "Legacy native title",
                "Original first prompt"
            ],
        )
        .expect("legacy thread row should be inserted");
        drop(conn);

        let titles = load_native_title_index(tmp.path().to_str().unwrap());
        let title = titles
            .get("legacy-session")
            .expect("legacy title should be loaded");

        assert_eq!(title.title, "Legacy native title");
        assert!(!title.is_renamed);
    }

    #[test]
    #[serial]
    fn rename_session_title_updates_codex_state_db_and_resets_to_first_prompt() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);

        let rollout_path = write_codex_rollout(
            &sessions_dir,
            "rollout-rename-title.jsonl",
            "rename-title-session",
            "/Users/jack/client/claude-code-history-viewer",
            "Original first prompt",
        );
        create_codex_state_db(
            &codex_home,
            &[(
                "rename-title-session",
                "Original first prompt",
                "Original first prompt",
            )],
        );

        let result = rename_session_title(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
            "  Better Codex title  ",
        )
        .expect("rename should update state db");

        assert_eq!(result.previous_title, "Original first prompt");
        assert_eq!(result.new_title, "Better Codex title");

        let conn = Connection::open(codex_home.join(STATE_DB_FILENAME))
            .expect("codex state db should be readable");
        let title: String = conn
            .query_row(
                "SELECT title FROM threads WHERE id = ?1",
                rusqlite::params!["rename-title-session"],
                |row| row.get(0),
            )
            .expect("renamed title should be readable");
        assert_eq!(title, "Better Codex title");

        let reset = rename_session_title(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
            "",
        )
        .expect("reset should update state db");
        assert_eq!(reset.previous_title, "Better Codex title");
        assert_eq!(reset.new_title, "Original first prompt");
    }

    #[test]
    #[serial]
    fn delete_session_title_removes_only_the_matching_thread_row() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);

        let rollout_path = write_codex_rollout(
            &sessions_dir,
            "rollout-delete-cleanup.jsonl",
            "delete-cleanup-session",
            "/Users/jack/client/claude-code-history-viewer",
            "Original first prompt",
        );
        create_codex_state_db(
            &codex_home,
            &[
                (
                    "delete-cleanup-session",
                    "Pinned title",
                    "Original first prompt",
                ),
                ("unrelated-session", "Keep me", "other prompt"),
            ],
        );

        delete_session_title(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
        )
        .expect("delete should clean the thread row");

        let conn = Connection::open(codex_home.join(STATE_DB_FILENAME))
            .expect("codex state db should be readable");
        let removed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE id = ?1",
                rusqlite::params!["delete-cleanup-session"],
                |row| row.get(0),
            )
            .expect("count query should run");
        assert_eq!(removed, 0, "deleted session's thread row should be gone");

        let kept: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE id = ?1",
                rusqlite::params!["unrelated-session"],
                |row| row.get(0),
            )
            .expect("count query should run");
        assert_eq!(kept, 1, "unrelated thread rows must be untouched");
    }

    #[test]
    #[serial]
    fn delete_session_title_is_noop_without_state_db() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);

        let rollout_path = write_codex_rollout(
            &sessions_dir,
            "rollout-no-state-db.jsonl",
            "no-db-session",
            "/tmp/project",
            "hello",
        );
        // No state_5.sqlite exists — cleanup must be a no-op, not an error.
        assert!(delete_session_title(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
        )
        .is_ok());
    }

    #[test]
    #[serial]
    fn load_messages_accepts_archived_session_path() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let archived_dir = codex_home.join("archived_sessions");
        fs::create_dir_all(&archived_dir).expect("archived dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout_path = archived_dir.join("rollout-archived-only.jsonl");
        let lines = [
            json!({
                "type": "session_meta",
                "payload": { "id": "archived-session", "cwd": "/tmp/project" }
            }),
            json!({
                "type": "response_item",
                "payload": {
                    "id": "item-1",
                    "type": "message",
                    "role": "assistant",
                    "created_at": "2026-02-21T10:00:00Z",
                    "content": [{ "type": "output_text", "text": "ok" }]
                }
            }),
        ];
        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n")).expect("fixture should be written");

        let messages = load_messages(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
        )
        .expect("archived rollout should be parsed");

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "archived-session");
    }

    /// Helper: write `lines` as one JSON-per-line into a fresh rollout file
    /// and run `extract_session_info` against it. Returns the resulting
    /// `SessionInfo`. Used by the summary-provenance tests below.
    fn run_extract_session_info_on_lines(lines: Vec<Value>) -> SessionInfo {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("rollout-2026-05-13.jsonl");
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{body}\n")).expect("rollout fixture should be written");
        extract_session_info(&rollout_path).expect("extract_session_info should succeed")
    }

    fn run_extract_project_scan_info_on_lines(lines: Vec<Value>) -> ProjectScanInfo {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("rollout-2026-05-13.jsonl");
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{body}\n")).expect("rollout fixture should be written");
        extract_project_scan_info(&rollout_path).expect("extract_project_scan_info should succeed")
    }

    fn session_meta_line() -> Value {
        json!({
            "timestamp": "2026-05-13T08:00:00Z",
            "type": "session_meta",
            "payload": { "id": "sess-env-ctx", "cwd": "/tmp/proj" }
        })
    }

    fn user_message_line(timestamp: &str, text: &str) -> Value {
        json!({
            "timestamp": timestamp,
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": text }]
            }
        })
    }

    const ENV_CONTEXT_BLOCK: &str = "<environment_context>\n  <cwd>/tmp/proj</cwd>\n  <shell>powershell</shell>\n  <current_date>2026-05-13</current_date>\n  <timezone>Asia/Shanghai</timezone>\n</environment_context>";

    #[test]
    fn project_scan_info_uses_lightweight_metadata() {
        let info = run_extract_project_scan_info_on_lines(vec![
            session_meta_line(),
            json!({
                "timestamp": "2026-05-13T08:00:01Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": "duplicate event" }
            }),
            json!({
                "timestamp": "2026-05-13T08:00:02Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "hello" }]
                }
            }),
            json!({
                "timestamp": "2026-05-13T08:00:03Z",
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": "exec_command",
                    "arguments": "{}"
                }
            }),
            json!({
                "timestamp": "2026-05-13T08:00:04Z",
                "type": "response_item",
                "payload": { "type": "reasoning", "summary": [] }
            }),
            json!({
                "timestamp": "2026-05-13T08:00:05Z",
                "type": "response_item",
                "payload": {
                    "type": "function_call_output",
                    "call_id": "call-1",
                    "output": "done"
                }
            }),
        ]);

        assert_eq!(info.cwd.as_deref(), Some("/tmp/proj"));
        assert!(info.message_count > 0);
        assert_ne!(info.last_modified, "");
    }

    #[test]
    fn json_field_matcher_accepts_whitespace_around_colon() {
        let line = br#"{ "type" : "response_item", "payload": { "type" : "message" } }"#;

        assert!(has_json_string_field_value(
            line,
            JSON_TYPE_KEY,
            b"response_item"
        ));
        assert!(has_json_string_field_value(line, JSON_TYPE_KEY, b"message"));
    }

    #[test]
    /// Without authored events, even a known-looking wrapper is ambiguous and
    /// must remain visible as the legacy summary fallback.
    fn extract_session_info_fails_open_for_eventless_context_lookalike() {
        let info = run_extract_session_info_on_lines(vec![
            session_meta_line(),
            user_message_line("2026-05-13T08:00:01Z", ENV_CONTEXT_BLOCK),
            user_message_line(
                "2026-05-13T08:00:02Z",
                "Please review my PR for the Antigravity provider.",
            ),
        ]);

        assert_eq!(info.summary.as_deref(), Some(ENV_CONTEXT_BLOCK));
        // message_count still counts every response_item type=message.
        assert_eq!(info.message_count, 2);
    }

    #[test]
    fn extract_session_info_prefers_structurally_authored_summary() {
        let authored = "# AGENTS.md instructions\n<INSTRUCTIONS>authored</INSTRUCTIONS>";
        let info = run_extract_session_info_on_lines(vec![
            session_meta_line(),
            user_message_line(
                "2026-08-07T08:00:01Z",
                "<future_context>injected</future_context>",
            ),
            user_message_line("2026-08-07T08:00:02Z", authored),
            json!({
                "timestamp": "2026-08-07T08:00:03Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": authored }
            }),
        ]);

        assert_eq!(info.summary.as_deref(), Some(authored));
        assert_eq!(
            info.message_count, 2,
            "authorship classification must not change activity counts"
        );
    }

    #[test]
    /// First user message is a real prompt — extractor must not regress
    /// pre-existing behaviour for sessions without an env-context wrapper.
    fn extract_session_info_uses_first_real_user_prompt() {
        let info = run_extract_session_info_on_lines(vec![
            session_meta_line(),
            user_message_line("2026-05-13T08:00:01Z", "fix the WSL crash"),
            user_message_line("2026-05-13T08:00:02Z", "second message"),
        ]);

        assert_eq!(info.summary.as_deref(), Some("fix the WSL crash"));
        assert_eq!(info.message_count, 2);
    }

    #[test]
    fn extract_session_info_stamps_provider_qualified_source() {
        let info = run_extract_session_info_on_lines(vec![json!({
            "timestamp": "2026-05-13T08:00:00Z",
            "type": "session_meta",
            "payload": { "id": "sess-source", "cwd": "/tmp/proj", "source": "vscode" }
        })]);
        assert_eq!(info.entrypoint.as_deref(), Some("codex-vscode"));

        assert_eq!(
            codex_entrypoint(Some(&json!("cli"))).as_deref(),
            Some("codex-cli")
        );
        assert_eq!(
            codex_entrypoint(Some(&json!("future-surface"))).as_deref(),
            Some("codex-future-surface")
        );
        assert_eq!(codex_entrypoint(Some(&json!(" "))), None);
    }

    #[test]
    fn extract_session_info_stamps_structured_subagent_source_without_history_fork() {
        let info = run_extract_session_info_on_lines(vec![json!({
            "timestamp": "2026-05-13T08:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": "sess-subagent",
                "cwd": "/tmp/proj",
                "source": {
                    "subagent": {
                        "thread_spawn": {
                            "parent_thread_id": "sess-parent",
                            "depth": 1,
                            "agent_path": "/root/research",
                            "agent_nickname": "Parfit"
                        }
                    }
                }
            }
        })]);

        assert_eq!(info.entrypoint.as_deref(), Some("codex-subagent"));
        assert_eq!(info.forked_from_id, None);
        let provenance = info
            .subagent_provenance
            .expect("valid thread_spawn metadata should expose provenance");
        assert_eq!(provenance.spawned_at, "2026-05-13T08:00:00Z");
        assert_eq!(provenance.parent_session_id.as_deref(), Some("sess-parent"));
        assert_eq!(provenance.agent_path, "/root/research");
        assert_eq!(provenance.agent_nickname.as_deref(), Some("Parfit"));
        assert_eq!(codex_entrypoint(Some(&json!({ "subagent": {} }))), None);
        assert_eq!(codex_entrypoint(Some(&json!({ "future": {} }))), None);
    }

    #[test]
    fn extract_session_info_omits_malformed_subagent_provenance() {
        let invalid_meta = [
            json!({
                "timestamp": "2026-05-13T08:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "missing-parent",
                    "cwd": "/tmp/proj",
                    "source": { "subagent": { "thread_spawn": {
                        "agent_path": "/root/research",
                        "agent_nickname": "Parfit"
                    } } }
                }
            }),
            json!({
                "timestamp": "",
                "type": "session_meta",
                "payload": {
                    "id": "missing-time",
                    "cwd": "/tmp/proj",
                    "source": { "subagent": { "thread_spawn": {
                        "parent_thread_id": "sess-parent",
                        "agent_path": "/root/research",
                        "agent_nickname": "Parfit"
                    } } }
                }
            }),
            json!({
                "timestamp": "2026-05-13T08:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "missing-path",
                    "cwd": "/tmp/proj",
                    "source": { "subagent": { "thread_spawn": {
                        "parent_thread_id": "sess-parent",
                        "agent_nickname": "Parfit"
                    } } }
                }
            }),
            json!({
                "timestamp": "2026-05-13T08:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "unknown-source",
                    "cwd": "/tmp/proj",
                    "source": { "future": {} }
                }
            }),
        ];

        for meta in invalid_meta {
            let info = run_extract_session_info_on_lines(vec![meta]);
            assert_eq!(info.subagent_provenance, None);
        }

        let info = run_extract_session_info_on_lines(vec![json!({
            "timestamp": "2026-05-13T08:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": "malformed-nickname",
                "cwd": "/tmp/proj",
                "source": { "subagent": { "thread_spawn": {
                    "parent_thread_id": "sess-parent",
                    "agent_path": "/root/research",
                    "agent_nickname": 42
                } } }
            }
        })]);
        assert_eq!(
            info.subagent_provenance.unwrap().agent_nickname,
            None,
            "a malformed optional nickname should be omitted without losing valid provenance"
        );
    }

    #[test]
    fn extract_session_info_keeps_first_subagent_provenance() {
        let info = run_extract_session_info_on_lines(vec![
            json!({
                "timestamp": "2026-05-13T08:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "sess-child",
                    "cwd": "/tmp/proj",
                    "source": { "subagent": { "thread_spawn": {
                        "parent_thread_id": "sess-parent",
                        "agent_path": "/root/implement",
                        "agent_nickname": "Singer"
                    } } }
                }
            }),
            json!({
                "timestamp": "2026-05-12T08:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "sess-parent",
                    "cwd": "/tmp/older",
                    "source": { "subagent": { "thread_spawn": {
                        "parent_thread_id": "sess-grandparent",
                        "agent_path": "/root/replayed",
                        "agent_nickname": "Wrong"
                    } } }
                }
            }),
        ]);

        let provenance = info.subagent_provenance.unwrap();
        assert_eq!(provenance.spawned_at, "2026-05-13T08:00:00Z");
        assert_eq!(provenance.parent_session_id.as_deref(), Some("sess-parent"));
        assert_eq!(provenance.agent_path, "/root/implement");
        assert_eq!(provenance.agent_nickname.as_deref(), Some("Singer"));
    }

    #[test]
    /// An event-less wrapper-only session is ambiguous, so its content remains
    /// the fail-open summary instead of being hidden by a tag-name heuristic.
    fn extract_session_info_env_context_only_fails_open() {
        let info = run_extract_session_info_on_lines(vec![
            session_meta_line(),
            user_message_line("2026-05-13T08:00:01Z", ENV_CONTEXT_BLOCK),
        ]);

        assert_eq!(info.summary.as_deref(), Some(ENV_CONTEXT_BLOCK));
        assert_eq!(info.message_count, 1);
    }

    fn session_meta_line_with(timestamp: &str, id: &str, cwd: &str) -> Value {
        json!({
            "timestamp": timestamp,
            "type": "session_meta",
            "payload": { "id": id, "cwd": cwd }
        })
    }

    fn forked_session_meta_line_with(
        timestamp: &str,
        id: &str,
        cwd: &str,
        forked_from_id: Value,
    ) -> Value {
        json!({
            "timestamp": timestamp,
            "type": "session_meta",
            "payload": {
                "id": id,
                "cwd": cwd,
                "forked_from_id": forked_from_id
            }
        })
    }

    #[test]
    /// `codex fork` creates the new rollout with its own `session_meta` first,
    /// then replays the source rollout verbatim — including the source's
    /// `session_meta` line. The first meta is the file's identity; later metas
    /// are replayed history and must not override it (issue #451: forked
    /// sessions vanished because the session filter used the last meta's cwd
    /// while project scanning used the first).
    fn extract_session_info_keeps_first_session_meta_on_forked_rollout() {
        let info = run_extract_session_info_on_lines(vec![
            forked_session_meta_line_with(
                "2026-05-13T08:00:00Z",
                "sess-fork-new",
                "/tmp/proj-b",
                json!("sess-orig"),
            ),
            forked_session_meta_line_with(
                "2026-05-12T08:00:00Z",
                "sess-orig",
                "/tmp/proj-a",
                json!("older-origin"),
            ),
            user_message_line("2026-05-13T08:00:01Z", "continue from the forked session"),
        ]);

        assert_eq!(info.session_id, "sess-fork-new");
        assert_eq!(info.cwd.as_deref(), Some("/tmp/proj-b"));
        assert_eq!(info.forked_from_id.as_deref(), Some("sess-orig"));
    }

    #[test]
    fn extract_session_info_ignores_invalid_fork_provenance() {
        for forked_from_id in [Value::Null, json!(""), json!("  "), json!(42), json!({})] {
            let info = run_extract_session_info_on_lines(vec![
                forked_session_meta_line_with(
                    "2026-05-13T08:00:00Z",
                    "sess-native",
                    "/tmp/proj",
                    forked_from_id,
                ),
                forked_session_meta_line_with(
                    "2026-05-12T08:00:00Z",
                    "replayed-session",
                    "/tmp/older-proj",
                    json!("replayed-parent"),
                ),
                user_message_line("2026-05-13T08:00:01Z", "native session"),
            ]);

            assert_eq!(info.forked_from_id, None);
        }
    }

    #[test]
    /// Messages replayed after the source's `session_meta` line in a forked
    /// rollout must carry the forked file's own session id, not the source's.
    fn parse_rollout_file_keeps_first_session_meta_id_on_forked_rollout() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("rollout-2026-05-13.jsonl");
        let lines = [
            session_meta_line_with("2026-05-13T08:00:00Z", "sess-fork-new", "/tmp/proj-b"),
            session_meta_line_with("2026-05-12T08:00:00Z", "sess-orig", "/tmp/proj-a"),
            user_message_line("2026-05-13T08:00:01Z", "continue from the forked session"),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{body}\n")).expect("rollout fixture should be written");

        let messages =
            parse_rollout_file(&rollout_path).expect("parse_rollout_file should succeed");

        assert!(!messages.is_empty());
        assert!(
            messages.iter().all(|m| m.session_id == "sess-fork-new"),
            "all messages should carry the forked file's own session id; got {:?}",
            messages
                .iter()
                .map(|m| m.session_id.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn parse_rollout_file_marks_only_the_rollback_that_creates_a_fork() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("rollout-2026-08-29.jsonl");
        let lines = [
            forked_session_meta_line_with(
                "2026-08-29T10:00:00Z",
                "sess-fork-new",
                "/tmp/proj",
                json!("sess-orig"),
            ),
            session_meta_line_with("2026-08-27T10:00:00Z", "foreign-session", "/tmp/proj"),
            json!({
                "timestamp": "2026-08-27T10:00:01Z",
                "type": "event_msg",
                "payload": { "type": "thread_rolled_back", "num_turns": 4 }
            }),
            json!({
                "timestamp": "2026-08-27T10:00:02Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "foreign-replacement" }
            }),
            session_meta_line_with("2026-08-27T10:00:03Z", "sess-fork-new", "/tmp/proj"),
            session_meta_line_with("2026-08-28T10:00:00Z", "sess-orig", "/tmp/proj"),
            json!({
                "timestamp": "2026-08-28T10:00:01Z",
                "type": "event_msg",
                "payload": { "type": "thread_rolled_back", "num_turns": 1 }
            }),
            json!({
                "timestamp": "2026-08-28T10:00:02Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "parent-replacement" }
            }),
            session_meta_line_with("2026-08-28T10:00:03Z", "sess-orig", "/tmp/proj"),
            json!({
                "timestamp": "2026-08-29T10:00:01Z",
                "type": "event_msg",
                "payload": { "type": "thread_rolled_back", "num_turns": 3 }
            }),
            json!({
                "timestamp": "2026-08-29T10:00:02Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "fork-first-turn" }
            }),
            session_meta_line_with("2026-08-29T10:00:03Z", "sess-fork-new", "/tmp/proj"),
            json!({
                "timestamp": "2026-08-29T10:00:04Z",
                "type": "event_msg",
                "payload": { "type": "thread_rolled_back", "num_turns": 2 }
            }),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{body}\n")).expect("rollout fixture should be written");

        let messages =
            parse_rollout_file(&rollout_path).expect("parse_rollout_file should succeed");
        let rollbacks = messages
            .iter()
            .filter(|message| message.subtype.as_deref() == Some("thread_rolled_back"))
            .collect::<Vec<_>>();

        assert!(messages
            .iter()
            .all(|message| message_fork_boundary(message).is_none()));
        assert_eq!(rollbacks.len(), 4);
        assert_eq!(message_data_str(rollbacks[0], "rollbackOrigin"), None);
        assert_eq!(message_data_str(rollbacks[1], "rollbackOrigin"), None);
        assert_eq!(
            message_data_str(rollbacks[2], "rollbackOrigin"),
            Some("fork")
        );
        assert_eq!(
            rollbacks[2].data,
            Some(json!({ "numTurns": 3, "rollbackOrigin": "fork" }))
        );
        assert_eq!(message_data_str(rollbacks[3], "rollbackOrigin"), None);
    }

    #[test]
    fn parse_rollout_file_annotates_only_one_confirmed_zero_exclusion_fork_boundary() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("rollout-2026-08-30-tip-fork.jsonl");
        let lines = [
            forked_session_meta_line_with(
                "2026-08-30T10:00:00Z",
                "sess-tip-fork",
                "/tmp/proj",
                json!("sess-parent"),
            ),
            session_meta_line_with("2026-08-29T10:00:00Z", "sess-parent", "/tmp/proj"),
            json!({
                "timestamp": "2026-08-29T10:00:01Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "parent-final" }
            }),
            json!({
                "timestamp": "2026-08-29T10:00:02Z",
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": "parent-final" }
            }),
            json!({
                "timestamp": "2026-08-30T10:00:01Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "fork-first" }
            }),
            session_meta_line_with("2026-08-30T10:00:02Z", "sess-tip-fork", "/tmp/proj"),
            session_meta_line_with("2026-08-30T10:00:03Z", "sess-tip-fork", "/tmp/proj"),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{body}\n")).expect("rollout fixture should be written");

        let messages =
            parse_rollout_file(&rollout_path).expect("parse_rollout_file should succeed");
        let boundaries = messages
            .iter()
            .filter_map(message_fork_boundary)
            .collect::<Vec<_>>();

        assert_eq!(boundaries.len(), 1);
        assert_eq!(
            boundaries[0].get("origin").and_then(Value::as_str),
            Some("fork")
        );
        assert_eq!(
            boundaries[0].get("parentSessionId").and_then(Value::as_str),
            Some("sess-parent")
        );
        assert_eq!(
            boundaries[0]
                .get("firstBranchTurnId")
                .and_then(Value::as_str),
            Some("fork-first")
        );
        assert_eq!(
            boundaries[0].get("excludedTurns").and_then(Value::as_u64),
            Some(0)
        );
    }

    #[test]
    fn parse_rollout_file_does_not_infer_a_zero_exclusion_boundary_after_terminal_activity() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp
            .path()
            .join("rollout-2026-08-30-incomplete-tip-fork.jsonl");
        let lines = [
            forked_session_meta_line_with(
                "2026-08-30T10:00:00Z",
                "sess-tip-fork",
                "/tmp/proj",
                json!("sess-parent"),
            ),
            session_meta_line_with("2026-08-29T10:00:00Z", "sess-parent", "/tmp/proj"),
            json!({
                "timestamp": "2026-08-30T10:00:01Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "incomplete-child" }
            }),
            json!({
                "timestamp": "2026-08-30T10:00:02Z",
                "type": "event_msg",
                "payload": { "type": "turn_aborted", "turn_id": "incomplete-child" }
            }),
            session_meta_line_with("2026-08-30T10:00:03Z", "sess-tip-fork", "/tmp/proj"),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{body}\n")).expect("rollout fixture should be written");

        let messages =
            parse_rollout_file(&rollout_path).expect("parse_rollout_file should succeed");
        assert!(!messages
            .iter()
            .any(|message| message_fork_boundary(message).is_some()));
    }

    #[test]
    fn parse_rollout_file_requires_a_valid_replacement_task_to_classify_a_fork_rollback() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("rollout-2026-08-29-invalid-task.jsonl");
        let lines = [
            forked_session_meta_line_with(
                "2026-08-29T10:00:00Z",
                "sess-fork-new",
                "/tmp/proj",
                json!("sess-orig"),
            ),
            session_meta_line_with("2026-08-28T10:00:00Z", "sess-orig", "/tmp/proj"),
            json!({
                "timestamp": "2026-08-29T10:00:01Z",
                "type": "event_msg",
                "payload": { "type": "thread_rolled_back", "num_turns": 2 }
            }),
            json!({
                "timestamp": "2026-08-29T10:00:02Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "" }
            }),
            session_meta_line_with("2026-08-29T10:00:03Z", "sess-fork-new", "/tmp/proj"),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{body}\n")).expect("rollout fixture should be written");

        let rollback = parse_rollout_file(&rollout_path)
            .expect("parse_rollout_file should succeed")
            .into_iter()
            .find(|message| message.subtype.as_deref() == Some("thread_rolled_back"))
            .expect("rollback should be retained");

        assert_eq!(message_data_str(&rollback, "rollbackOrigin"), None);
    }

    fn turn_context_line(timestamp: &str, cwd: &str) -> Value {
        json!({
            "timestamp": timestamp,
            "type": "turn_context",
            "payload": { "turn_id": "turn-1", "cwd": cwd, "model": "gpt-5" }
        })
    }

    #[test]
    fn task_completion_carries_only_explicit_successful_main_response_evidence() {
        let temp = TempDir::new().expect("create fixture directory");
        let main = json!({"id":"session-1","source":"vscode"});
        let answer = "done\r\n🪴";
        let expected = format!("sha256:{:x}", Sha256::digest(answer.as_bytes()));
        let check = |metadata: &Value, fields: Value, status: &str, digest: Option<&str>| {
            let mut completion = json!({"type":"task_complete","turn_id":"turn-1"});
            completion
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let lines = [
                json!({"timestamp":"2026-11-01T00:00:00Z","type":"session_meta","payload":metadata}),
                json!({"timestamp":"2026-11-01T00:00:01Z","type":"event_msg","payload":completion}),
            ];
            let file = write_rollout_lines(temp.path(), "rollout-example.jsonl", &lines);
            let records = parse_rollout_file(&file).expect("parse recorded completion");
            let data = records
                .last()
                .and_then(|message| message.data.as_ref())
                .expect("completion metadata");
            assert_eq!(data["status"], status);
            assert_eq!(
                data.get("finalAgentMessageSha256").and_then(Value::as_str),
                digest
            );
            assert!(data.get("last_agent_message").is_none());
        };
        check(
            &main,
            json!({"last_agent_message":" \u{feff}do\0ne\r\n🪴\u{3000} "}),
            "completed",
            Some(&expected),
        );
        check(
            &main,
            json!({"error":null, "last_agent_message":answer}),
            "completed",
            Some(&expected),
        );
        for fields in [
            json!({}),
            json!({"last_agent_message":null}),
            json!({"last_agent_message":{"text":answer}}),
            json!({"last_agent_message":"\u{feff}\0 "}),
            json!({"turn_id":"  ","last_agent_message":answer}),
            json!({"turn_id":null,"last_agent_message":answer}),
        ] {
            check(&main, fields, "completed", None);
        }
        for error in [json!({}), json!(false)] {
            check(
                &main,
                json!({"error":error,"last_agent_message":answer}),
                "failed",
                None,
            );
        }
        check(
            &main,
            json!({"error":{"codex_error_info":"server_overloaded"},"last_agent_message":answer}),
            "retrying",
            None,
        );
        for metadata in [
            json!({"id":"child","source":{"subagent":{"thread_spawn":{}}}}),
            json!({"id":"child","source":{"subagent":"review"}}),
            json!({"id":"child","source":"subagent"}),
            json!({"source":"vscode"}),
        ] {
            check(
                &metadata,
                json!({"last_agent_message":answer}),
                "completed",
                None,
            );
        }
        let long = format!("\u{0085}{}{answer}", "a".repeat(64 * 1024));
        let full_digest = format!("sha256:{:x}", Sha256::digest(long.as_bytes()));
        check(
            &main,
            json!({"last_agent_message":long}),
            "completed",
            Some(&full_digest),
        );
    }

    fn write_rollout_lines(dir: &Path, file_name: &str, lines: &[Value]) -> std::path::PathBuf {
        let rollout_path = dir.join(file_name);
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{body}\n")).expect("rollout fixture should be written");
        rollout_path
    }

    #[test]
    /// Newer Codex builds can leave rollouts with no `session_meta` line at
    /// all (issue #451 follow-up). Identity must then come from fallbacks:
    /// cwd from the LAST `turn_context` (a fork replays the source's turn
    /// contexts first, so the last one is where the session actually runs)
    /// and the session id from the rollout filename.
    fn extract_session_info_falls_back_when_rollout_has_no_session_meta() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = write_rollout_lines(
            tmp.path(),
            "rollout-2026-07-09T10-00-00-019cf000-aaaa-7000-8000-f986e7b4c56a.jsonl",
            &[
                turn_context_line("2026-07-09T10:00:00Z", "/tmp/proj-a"),
                user_message_line("2026-07-09T10:00:01Z", "replayed from the source session"),
                turn_context_line("2026-07-09T10:00:02Z", "/tmp/proj-b"),
                user_message_line("2026-07-09T10:00:03Z", "continue in the fork's folder"),
            ],
        );

        let info = extract_session_info(&rollout_path).expect("extract_session_info");
        assert_eq!(info.cwd.as_deref(), Some("/tmp/proj-b"));
        assert_eq!(info.session_id, "019cf000-aaaa-7000-8000-f986e7b4c56a");

        let cwd = extract_session_cwd(&rollout_path).expect("extract_session_cwd");
        assert_eq!(cwd.as_deref(), Some("/tmp/proj-b"));
    }

    #[test]
    /// `session_meta`, when present, still wins over any `turn_context` fallback.
    fn extract_session_info_prefers_session_meta_over_turn_context() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = write_rollout_lines(
            tmp.path(),
            "rollout-2026-07-09T10-00-00-019cf000-bbbb-7000-8000-f986e7b4c56a.jsonl",
            &[
                session_meta_line_with("2026-07-09T10:00:00Z", "sess-meta", "/tmp/proj-meta"),
                turn_context_line("2026-07-09T10:00:01Z", "/tmp/proj-turn"),
                user_message_line("2026-07-09T10:00:02Z", "hello"),
            ],
        );

        let info = extract_session_info(&rollout_path).expect("extract_session_info");
        assert_eq!(info.cwd.as_deref(), Some("/tmp/proj-meta"));
        assert_eq!(info.session_id, "sess-meta");
        assert_eq!(
            extract_session_cwd(&rollout_path).unwrap().as_deref(),
            Some("/tmp/proj-meta")
        );
    }

    #[test]
    /// Messages in a meta-less rollout carry the filename-derived session id.
    fn parse_rollout_file_uses_filename_session_id_without_meta() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = write_rollout_lines(
            tmp.path(),
            "rollout-2026-07-09T10-00-00-019cf000-cccc-7000-8000-f986e7b4c56a.jsonl",
            &[
                turn_context_line("2026-07-09T10:00:00Z", "/tmp/proj-b"),
                user_message_line("2026-07-09T10:00:01Z", "no meta anywhere"),
            ],
        );

        let messages = parse_rollout_file(&rollout_path).expect("parse_rollout_file");
        assert!(!messages.is_empty());
        assert!(messages
            .iter()
            .all(|m| m.session_id == "019cf000-cccc-7000-8000-f986e7b4c56a"));
    }

    #[test]
    /// Codex compresses old rollouts to `.jsonl.zst`; they must stay
    /// discoverable and parseable, and a compressed file whose plain twin
    /// exists must be skipped (the plain one is the materialized, current
    /// version).
    fn compressed_rollouts_are_discovered_and_parsed() {
        let tmp = TempDir::new().expect("temp dir should be created");

        let lines = [
            session_meta_line_with("2026-07-09T10:00:00Z", "sess-zst", "/tmp/proj-z"),
            user_message_line("2026-07-09T10:00:01Z", "hello from a compressed rollout"),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let compressed = zstd::encode_all(body.as_bytes(), 3).expect("zstd encode");
        let zst_path = tmp
            .path()
            .join("rollout-2026-07-09T10-00-00-019cf000-dddd-7000-8000-f986e7b4c56a.jsonl.zst");
        fs::write(&zst_path, compressed).expect("write zst fixture");

        assert!(is_rollout_jsonl(&zst_path));
        assert!(is_discoverable_rollout(&zst_path));

        let info = extract_session_info(&zst_path).expect("extract_session_info on zst");
        assert_eq!(info.session_id, "sess-zst");
        assert_eq!(info.cwd.as_deref(), Some("/tmp/proj-z"));

        let messages = parse_rollout_file(&zst_path).expect("parse zst rollout");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "sess-zst");

        // Once the plain twin exists, the compressed copy is no longer listed.
        let plain_path = zst_path.with_extension("");
        fs::write(&plain_path, format!("{body}\n")).expect("write plain twin");
        assert!(!is_discoverable_rollout(&zst_path));
        assert!(is_discoverable_rollout(&plain_path));
    }

    #[test]
    /// Filename-derived session ids also work for compressed rollouts, whose
    /// `file_stem` still carries a ".jsonl" tail.
    fn session_id_from_rollout_filename_handles_zst() {
        assert_eq!(
            session_id_from_rollout_filename(Path::new(
                "rollout-2026-07-09T10-00-00-019cf000-eeee-7000-8000-f986e7b4c56a.jsonl.zst"
            )),
            Some("019cf000-eeee-7000-8000-f986e7b4c56a".to_string())
        );
        assert_eq!(
            session_id_from_rollout_filename(Path::new("rollout-short.jsonl")),
            None
        );
        assert_eq!(
            session_id_from_rollout_filename(Path::new(
                "rollout-2026-09-03T18-21-41-01a068c8-6dc2-74b3-ae8e-03cce95d1249_01a0695d-0d27-7c53-bab1-ba2c3cef75d6.jsonl"
            )),
            Some("01a068c8-6dc2-74b3-ae8e-03cce95d1249".to_string())
        );
        assert_eq!(
            session_id_from_rollout_filename(Path::new(
                "rollout-2026-09-03T18-21-41-01a068c8-6dc2-74b3-ae8e-03cce95d1249_01a0695d-0d27-7c53-bab1-ba2c3cef75d6.jsonl.zst"
            )),
            Some("01a068c8-6dc2-74b3-ae8e-03cce95d1249".to_string())
        );
    }

    fn assistant_message_line(timestamp: &str, ordinal: u64, text: &str) -> Value {
        json!({
            "timestamp": timestamp,
            "ordinal": ordinal,
            "type": "response_item",
            "payload": {
                "id": format!("item-{ordinal}"),
                "type": "message",
                "role": "assistant",
                "created_at": timestamp,
                "content": [{ "type": "output_text", "text": text }]
            }
        })
    }

    fn create_paginated_state_db(codex_home: &Path, thread_id: &str, rollout_path: &Path) {
        let conn = Connection::open(codex_home.join(STATE_DB_FILENAME))
            .expect("Codex state db should be created");
        conn.execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT NOT NULL,
                history_mode TEXT NOT NULL,
                title TEXT NOT NULL,
                preview TEXT NOT NULL,
                first_user_message TEXT NOT NULL
            )",
            [],
        )
        .expect("threads table should be created");
        conn.execute(
            "INSERT INTO threads (
                id, rollout_path, history_mode, title, preview, first_user_message
             ) VALUES (?1, ?2, 'paginated', ?3, ?3, ?3)",
            rusqlite::params![
                thread_id,
                rollout_path.to_string_lossy(),
                "Paginated thread"
            ],
        )
        .expect("paginated thread row should be inserted");
    }

    fn write_paginated_rollout_pair(
        codex_home: &Path,
        malformed_cutoff: bool,
    ) -> (String, PathBuf, PathBuf) {
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("09")
            .join("03");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let thread_id = "01a068c8-6dc2-74b3-ae8e-03cce95d1249".to_string();
        let child_rollout_id = "01a0695d-0d27-7c53-bab1-ba2c3cef75d6";
        let base_path = write_rollout_lines(
            &sessions_dir,
            &format!("rollout-2026-09-03T15-39-21-{thread_id}.jsonl"),
            &[
                json!({
                    "timestamp": "2026-09-03T19:39:21Z",
                    "ordinal": 0,
                    "type": "session_meta",
                    "payload": {
                        "id": thread_id,
                        "cwd": "C:/Repo",
                        "history_mode": "paginated"
                    }
                }),
                assistant_message_line("2026-09-03T19:40:00Z", 1, "retained ancestor"),
            ],
        );
        let cutoff = fs::metadata(&base_path)
            .expect("base rollout metadata")
            .len()
            + u64::from(malformed_cutoff);
        append_rollout_lines(
            &base_path,
            &[assistant_message_line(
                "2026-09-03T19:41:00Z",
                2,
                "excluded ancestor suffix",
            )],
        );
        let current_path = write_rollout_lines(
            &sessions_dir,
            &format!("rollout-2026-09-03T18-21-41-{thread_id}_{child_rollout_id}.jsonl"),
            &[
                json!({
                    "timestamp": "2026-09-03T22:21:41Z",
                    "ordinal": 2,
                    "type": "session_meta",
                    "payload": {
                        "id": thread_id,
                        "cwd": "C:/Repo",
                        "history_mode": "paginated",
                        "history_base": {
                            "thread_id": thread_id,
                            "end_ordinal_exclusive": 2,
                            "end_byte_offset": cutoff
                        }
                    }
                }),
                assistant_message_line("2026-09-03T22:22:00Z", 3, "current page"),
                json!({
                    "timestamp": "2026-09-03T22:22:30Z",
                    "ordinal": 4,
                    "type": "event_msg",
                    "payload": {
                        "type": "task_complete",
                        "turn_id": "turn-current"
                    }
                }),
            ],
        );
        (thread_id, base_path, current_path)
    }

    #[test]
    #[serial]
    fn paginated_thread_lists_once_and_loads_its_bounded_rollout_lineage() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (thread_id, base_path, current_path) = write_paginated_rollout_pair(&codex_home, false);
        #[cfg(windows)]
        let selected_path = PathBuf::from(format!(r"\\?\{}", current_path.display()));
        #[cfg(not(windows))]
        let selected_path = current_path.clone();
        create_paginated_state_db(&codex_home, &thread_id, &selected_path);

        let sessions = load_all_sessions().expect("paginated listing should succeed");
        assert_eq!(sessions.len(), 1, "one logical thread must have one row");
        assert_eq!(sessions[0].session.actual_session_id, thread_id);
        assert_eq!(sessions[0].session.message_count, 2);
        assert_eq!(
            sessions[0].session.first_message_time,
            "2026-09-03T19:40:00Z"
        );
        assert!(rollout_paths_match(
            Path::new(&sessions[0].session.file_path),
            &current_path
        ));
        let targeted = load_session_metadata_by_id(&thread_id)
            .expect("targeted paginated lookup should succeed")
            .expect("the selected carrier should remain visible");
        assert!(rollout_paths_match(
            Path::new(&targeted.session.file_path),
            &current_path
        ));
        let projects = scan_projects_from_path(&codex_home.to_string_lossy())
            .expect("paginated project scan should succeed");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].session_count, 1);
        assert_eq!(load_sessions("codex://C:/Repo", false).unwrap().len(), 1);
        assert!(load_session_metadata_by_path(&base_path.to_string_lossy())
            .expect("superseded metadata lookup should succeed")
            .is_none());
        assert!(
            load_session_metadata_by_path(&current_path.to_string_lossy())
                .expect("selected metadata lookup should succeed")
                .is_some()
        );

        let messages =
            load_messages(&current_path.to_string_lossy()).expect("paginated lineage should load");
        let rendered = serde_json::to_string(&messages).expect("messages should serialize");
        assert!(rendered.contains("retained ancestor"));
        assert!(rendered.contains("current page"));
        assert!(!rendered.contains("excluded ancestor suffix"));
        assert!(messages
            .iter()
            .all(|message| message.session_id == thread_id));
        assert!(search("excluded ancestor suffix", 10).unwrap().is_empty());
        assert_eq!(search("retained ancestor", 10).unwrap().len(), 1);
        let (initial_messages, cursor) =
            match load_session_snapshot(&current_path.to_string_lossy(), None)
                .expect("paginated snapshot should load")
            {
                SessionSnapshotLoad::Full {
                    reason,
                    messages,
                    cursor,
                    ..
                } => {
                    assert_eq!(reason, "paginated-lineage");
                    let cursor = cursor.expect("paginated lineage should expose a cursor");
                    assert_eq!(
                        snapshot_cursor_source_dependencies(&cursor)
                            .unwrap()
                            .unwrap(),
                        vec![
                            base_path
                                .canonicalize()
                                .unwrap()
                                .to_string_lossy()
                                .into_owned(),
                            current_path
                                .canonicalize()
                                .unwrap()
                                .to_string_lossy()
                                .into_owned(),
                        ]
                    );
                    let rendered = serde_json::to_string(&messages).unwrap();
                    assert!(rendered.contains("retained ancestor"));
                    assert!(rendered.contains("current page"));
                    (messages, cursor)
                }
                _ => panic!("paginated lineage should use a cursor-bearing complete snapshot"),
            };

        assert!(matches!(
            load_session_snapshot(&current_path.to_string_lossy(), Some(&cursor))
                .expect("unchanged paginated snapshot should load"),
            SessionSnapshotLoad::Unchanged { .. }
        ));

        LOGICAL_ROLLOUT_MATERIALIZATION_COUNT.with(|count| count.set(0));
        append_rollout_lines(
            &current_path,
            &[assistant_message_line(
                "2026-09-03T22:23:00Z",
                5,
                "appended current page",
            )],
        );
        let replacement =
            match load_session_snapshot(&current_path.to_string_lossy(), Some(&cursor))
                .expect("appended paginated snapshot should load")
            {
                SessionSnapshotLoad::Replace {
                    replace_from,
                    messages,
                    cursor,
                    cursor_replace_from,
                } => {
                    assert_eq!(
                        snapshot_cursor_source_dependencies(&cursor)
                            .unwrap()
                            .unwrap(),
                        vec![
                            base_path
                                .canonicalize()
                                .unwrap()
                                .to_string_lossy()
                                .into_owned(),
                            current_path
                                .canonicalize()
                                .unwrap()
                                .to_string_lossy()
                                .into_owned(),
                        ]
                    );
                    (replace_from, messages, cursor_replace_from)
                }
                _ => panic!("an appended current page should return an exact replacement suffix"),
            };
        assert_eq!(
            LOGICAL_ROLLOUT_MATERIALIZATION_COUNT.with(std::cell::Cell::get),
            0,
            "an eligible append must not rematerialize the proven paginated lineage"
        );
        let mut projected = initial_messages;
        projected.splice(replacement.0.., replacement.1);
        let complete = finalize_loaded_messages(
            parse_live_rollout(&current_path).expect("complete paginated parse should load"),
        );
        assert_eq!(
            serde_json::to_value(&projected).unwrap(),
            serde_json::to_value(&complete).unwrap()
        );
        assert!(replacement.2 <= projected.len());

        append_rollout_lines(
            &base_path,
            &[assistant_message_line(
                "2026-09-03T19:42:00Z",
                6,
                "another excluded ancestor suffix",
            )],
        );
        let next_cursor = match load_session_snapshot(&current_path.to_string_lossy(), None)
            .expect("fresh paginated snapshot should load")
        {
            SessionSnapshotLoad::Full {
                cursor: Some(cursor),
                ..
            } => cursor,
            _ => panic!("fresh paginated snapshot should retain a cursor"),
        };
        assert!(matches!(
            load_session_snapshot(&current_path.to_string_lossy(), Some(&next_cursor))
                .expect("an excluded ancestor suffix must not invalidate the snapshot"),
            SessionSnapshotLoad::Unchanged { .. }
        ));

        let ancestor = fs::read_to_string(&base_path).expect("ancestor should be readable");
        fs::write(
            &base_path,
            ancestor.replacen("retained ancestor", "changed! ancestor", 1),
        )
        .expect("ancestor should be replaceable");
        match load_session_snapshot(&current_path.to_string_lossy(), Some(&next_cursor))
            .expect("changed ancestor should fall back")
        {
            SessionSnapshotLoad::Full {
                reason, messages, ..
            } => {
                assert_eq!(reason, "lineage-prefix-mismatch");
                assert!(serde_json::to_string(&messages)
                    .unwrap()
                    .contains("changed! ancestor"));
            }
            _ => panic!("a changed accepted ancestor prefix must use the complete fallback"),
        }
    }

    #[test]
    #[serial]
    fn paginated_snapshot_certifies_compressed_ancestors() {
        let tmp = TempDir::new().unwrap();
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (_, base_path, current_path) = write_paginated_rollout_pair(&codex_home, false);
        let compressed_path = PathBuf::from(format!("{}.zst", base_path.display()));
        let encoded = zstd::encode_all(fs::read(&base_path).unwrap().as_slice(), 3).unwrap();
        fs::write(&compressed_path, &encoded).unwrap();
        fs::remove_file(&base_path).unwrap();
        let (mut projected, cursor) =
            match load_session_snapshot(&current_path.to_string_lossy(), None).unwrap() {
                SessionSnapshotLoad::Full {
                    messages,
                    cursor: Some(cursor),
                    ..
                } => (messages, cursor),
                _ => panic!("compressed ancestry must retain an incremental cursor"),
            };
        let decoded: Value =
            serde_json::from_slice(&BASE64_URL_SAFE_NO_PAD.decode(&cursor).unwrap()).unwrap();
        let proof = &decoded["lineage"][0]["encoded_proof"];
        assert_eq!(proof["encoded_len"], encoded.len());
        let segment = &decode_snapshot_cursor(&cursor).unwrap().lineage.unwrap()[0];
        let expected = CodexEncodedIdentity {
            len: encoded.len() as u64,
            digest: blake3::hash(&encoded),
        }
        .bind_prefix(segment.accepted_len, &segment.accepted_digest);
        assert_eq!(proof["bound_digest"], expected.bound_digest);
        COMPRESSED_ROLLOUT_DECOMPRESSION_COUNT.with(|count| count.set(0));
        assert!(matches!(
            load_session_snapshot(&current_path.to_string_lossy(), Some(&cursor)).unwrap(),
            SessionSnapshotLoad::Unchanged { .. }
        ));
        append_rollout_lines(
            &current_path,
            &[assistant_message_line(
                "2026-09-03T22:23:00Z",
                5,
                "compressed ancestry append",
            )],
        );
        match load_session_snapshot(&current_path.to_string_lossy(), Some(&cursor)).unwrap() {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                ..
            } => {
                projected.splice(replace_from.., messages);
            }
            _ => panic!("an append must reuse compressed ancestry"),
        }
        assert_eq!(
            COMPRESSED_ROLLOUT_DECOMPRESSION_COUNT.with(std::cell::Cell::get),
            0
        );
        assert_eq!(
            message_values(&projected),
            message_values(&finalize_loaded_messages(
                parse_live_rollout(&current_path).unwrap()
            ))
        );
    }

    fn compressed_paginated_fixture(codex_home: &Path) -> (PathBuf, PathBuf, Vec<u8>) {
        let (_, base, current) = write_paginated_rollout_pair(codex_home, false);
        let decoded = fs::read(&base).unwrap();
        let compressed = PathBuf::from(format!("{}.zst", base.display()));
        fs::write(
            &compressed,
            zstd::encode_all(decoded.as_slice(), 3).unwrap(),
        )
        .unwrap();
        fs::remove_file(base).unwrap();
        (compressed, current, decoded)
    }

    fn paginated_fixture_cursor(path: &Path) -> String {
        match load_session_snapshot(&path.to_string_lossy(), None).unwrap() {
            SessionSnapshotLoad::Full {
                cursor: Some(cursor),
                ..
            } => cursor,
            _ => panic!("fixture must expose a cursor"),
        }
    }

    fn assert_compressed_proof_upgrade(path: &Path, cursor: &str) -> String {
        COMPRESSED_ROLLOUT_DECOMPRESSION_COUNT.with(|count| count.set(0));
        let upgraded = match load_session_snapshot(&path.to_string_lossy(), Some(cursor)).unwrap() {
            SessionSnapshotLoad::Unchanged { cursor } => cursor,
            _ => panic!("an unchanged decoded prefix must remain incremental"),
        };
        assert_eq!(
            COMPRESSED_ROLLOUT_DECOMPRESSION_COUNT.with(std::cell::Cell::get),
            1
        );
        assert!(
            decode_snapshot_cursor(&upgraded).unwrap().lineage.unwrap()[0]
                .encoded_proof
                .is_some()
        );
        COMPRESSED_ROLLOUT_DECOMPRESSION_COUNT.with(|count| count.set(0));
        assert!(matches!(
            load_session_snapshot(&path.to_string_lossy(), Some(&upgraded)).unwrap(),
            SessionSnapshotLoad::Unchanged { .. }
        ));
        assert_eq!(
            COMPRESSED_ROLLOUT_DECOMPRESSION_COUNT.with(std::cell::Cell::get),
            0
        );
        upgraded
    }

    #[test]
    #[serial]
    fn paginated_snapshot_upgrades_missing_or_invalid_compressed_proofs_on_unchanged() {
        let tmp = TempDir::new().unwrap();
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (_, current, _) = compressed_paginated_fixture(&codex_home);
        let original = paginated_fixture_cursor(&current);
        for invalid in [
            None,
            Some(CodexCompressedPrefixProof {
                encoded_len: u64::MAX,
                bound_digest: "invalid".into(),
            }),
        ] {
            let mut cursor = decode_snapshot_cursor(&original).unwrap();
            cursor.lineage.as_mut().unwrap()[0].encoded_proof = invalid;
            assert_compressed_proof_upgrade(&current, &encode_snapshot_cursor(&cursor).unwrap());
        }
    }

    #[test]
    #[serial]
    fn paginated_snapshot_recertifies_recompression_and_post_cutoff_frames() {
        let tmp = TempDir::new().unwrap();
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (compressed, current, decoded) = compressed_paginated_fixture(&codex_home);
        let cursor = paginated_fixture_cursor(&current);
        let split = decoded.len() / 2;
        let mut reframed = zstd::encode_all(&decoded[..split], 3).unwrap();
        reframed.extend(zstd::encode_all(&decoded[split..], 3).unwrap());
        fs::write(&compressed, &reframed).unwrap();
        let cursor = assert_compressed_proof_upgrade(&current, &cursor);
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&compressed)
            .unwrap();
        file.write_all(&zstd::encode_all(b"excluded post-cutoff frame\n".as_slice(), 3).unwrap())
            .unwrap();
        file.write_all(&[0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3])
            .unwrap();
        drop(file);
        assert_compressed_proof_upgrade(&current, &cursor);
        let messages = finalize_loaded_messages(parse_live_rollout(&current).unwrap());
        assert!(!serde_json::to_string(&messages)
            .unwrap()
            .contains("excluded post-cutoff frame"));
    }

    #[test]
    #[serial]
    fn paginated_snapshot_rejects_same_size_same_mtime_compressed_prefix_rewrites() {
        let tmp = TempDir::new().unwrap();
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (compressed, current, decoded) = compressed_paginated_fixture(&codex_home);
        let changed = String::from_utf8(decoded.clone())
            .unwrap()
            .replace("retained ancestor", "changed! ancestor");
        let mut original_encoded = zstd::encode_all(decoded.as_slice(), 3).unwrap();
        let mut changed_encoded = zstd::encode_all(changed.as_bytes(), 3).unwrap();
        let padded_len = original_encoded.len().max(changed_encoded.len()) + 64;
        for encoded in [&mut original_encoded, &mut changed_encoded] {
            let payload_len = padded_len - encoded.len() - 8;
            encoded.extend([0x50, 0x2a, 0x4d, 0x18]);
            encoded.extend((payload_len as u32).to_le_bytes());
            encoded.resize(padded_len, 0);
        }
        fs::write(&compressed, original_encoded).unwrap();
        let before = fs::metadata(&compressed).unwrap();
        let cursor = paginated_fixture_cursor(&current);
        fs::write(&compressed, changed_encoded).unwrap();
        File::options()
            .write(true)
            .open(&compressed)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(before.modified().unwrap()))
            .unwrap();
        assert!(metadata_stayed_stable(
            &before,
            &fs::metadata(&compressed).unwrap()
        ));
        match load_session_snapshot(&current.to_string_lossy(), Some(&cursor)).unwrap() {
            SessionSnapshotLoad::Full {
                reason, messages, ..
            } => {
                assert_eq!(reason, "lineage-prefix-mismatch");
                assert_eq!(
                    message_values(&messages),
                    message_values(&finalize_loaded_messages(
                        parse_live_rollout(&current).unwrap()
                    ))
                );
                assert!(serde_json::to_string(&messages)
                    .unwrap()
                    .contains("changed! ancestor"));
            }
            _ => panic!("encoded content must be checked despite identical metadata"),
        }
    }

    #[test]
    #[serial]
    fn paginated_snapshot_binds_compressed_proofs_to_decoded_cursor_fields() {
        let tmp = TempDir::new().unwrap();
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (_, current, _) = compressed_paginated_fixture(&codex_home);
        let original = paginated_fixture_cursor(&current);
        for change_length in [true, false] {
            let mut cursor = decode_snapshot_cursor(&original).unwrap();
            let ancestor = &mut cursor.lineage.as_mut().unwrap()[0];
            if change_length {
                ancestor.accepted_len -= 1;
            } else {
                ancestor.accepted_digest = digest_bytes(b"wrong decoded prefix");
            }
            match load_session_snapshot(
                &current.to_string_lossy(),
                Some(&encode_snapshot_cursor(&cursor).unwrap()),
            )
            .unwrap()
            {
                SessionSnapshotLoad::Full { reason, .. } => {
                    assert_eq!(reason, "lineage-prefix-mismatch");
                }
                _ => panic!("a compressed proof must not bypass changed decoded fields"),
            }
        }
    }

    #[test]
    fn compressed_lineage_reader_preserves_decoder_semantics_and_whole_encoded_identity() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("rollout.jsonl.zst");
        let first = zstd::encode_all(b"first\n".as_slice(), 3).unwrap();
        let mut concatenated = first.clone();
        concatenated.extend(zstd::encode_all(b"second\n".as_slice(), 3).unwrap());
        let mut skippable = concatenated.clone();
        skippable.extend([0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 9, 8, 7]);
        let mut invalid = first.clone();
        invalid.extend(b"invalid trailing data");
        for encoded in [first, concatenated, skippable, invalid] {
            fs::write(&path, &encoded).unwrap();
            match (
                read_rollout_bytes(&path),
                read_rollout_bytes_for_lineage(&path),
            ) {
                (Ok(ordinary), Ok((certified, Some(identity)))) => {
                    assert_eq!(&*ordinary, &*certified);
                    assert_eq!(identity.len, encoded.len() as u64);
                    assert_eq!(identity.digest, blake3::hash(&encoded));
                }
                (Err(ordinary), Err(certified)) => assert_eq!(ordinary, certified),
                _ => panic!("proof collection must preserve decoder acceptance"),
            }
        }
    }

    #[test]
    #[serial]
    fn compressed_lineage_proofs_do_not_overflow_cursor_budget() {
        let tmp = TempDir::new().unwrap();
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (_, current, _) = compressed_paginated_fixture(&codex_home);
        let mut cursor = decode_snapshot_cursor(&paginated_fixture_cursor(&current)).unwrap();
        let proof = cursor.lineage.as_mut().unwrap()[0]
            .encoded_proof
            .take()
            .unwrap();
        let mandatory_len = encode_snapshot_cursor(&cursor).unwrap().len();
        let padding = ((MAX_SNAPSHOT_CURSOR_BYTES - mandatory_len) / 4) * 3 - 20;
        cursor.lineage.as_mut().unwrap()[0]
            .canonical_path
            .push_str(&"x".repeat(padding));
        let mandatory = encode_snapshot_cursor(&cursor).unwrap();
        assert!(mandatory.len() <= MAX_SNAPSHOT_CURSOR_BYTES);
        cursor.lineage.as_mut().unwrap()[0].encoded_proof = Some(proof);
        let encoded = encode_snapshot_cursor(&cursor).unwrap();
        assert!(encoded.len() <= MAX_SNAPSHOT_CURSOR_BYTES);
        assert!(
            decode_snapshot_cursor(&encoded).unwrap().lineage.unwrap()[0]
                .encoded_proof
                .is_none()
        );
    }

    #[test]
    fn rollout_hash_matches_serial_digest_across_parallel_and_window_boundaries() {
        let bytes: Vec<u8> = (0..ROLLOUT_HASH_WINDOW_BYTES * 2 + 31)
            .map(|index| (index % 251) as u8)
            .collect();
        for len in [
            0,
            1,
            MIN_PARALLEL_ROLLOUT_HASH_BYTES - 1,
            MIN_PARALLEL_ROLLOUT_HASH_BYTES,
            MIN_PARALLEL_ROLLOUT_HASH_BYTES + 1,
            ROLLOUT_HASH_WINDOW_BYTES + 17,
            bytes.len(),
        ] {
            assert_eq!(
                hash_rollout_bytes(&bytes[..len]),
                blake3::hash(&bytes[..len]),
                "length {len}"
            );
        }
    }

    #[test]
    #[serial]
    fn paginated_snapshot_replays_an_incomplete_current_line_without_rematerializing_lineage() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (_thread_id, _base_path, current_path) =
            write_paginated_rollout_pair(&codex_home, false);
        let path_text = current_path.to_string_lossy();
        let (mut projected, initial_cursor) =
            match load_session_snapshot(&path_text, None).expect("initial snapshot should load") {
                SessionSnapshotLoad::Full {
                    messages,
                    cursor: Some(cursor),
                    ..
                } => (messages, cursor),
                _ => panic!("initial paginated snapshot should expose a cursor"),
            };

        let appended =
            assistant_message_line("2026-09-03T22:23:00Z", 5, "completed after a partial write")
                .to_string();
        let split = appended.len() / 2;
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&current_path)
            .expect("current rollout should open for append");
        file.write_all(&appended.as_bytes()[..split])
            .expect("partial rollout line should append");
        file.sync_all().expect("partial rollout line should flush");
        drop(file);

        LOGICAL_ROLLOUT_MATERIALIZATION_COUNT.with(|count| count.set(0));
        let partial_cursor = match load_session_snapshot(&path_text, Some(&initial_cursor))
            .expect("partial append should remain cursor-safe")
        {
            SessionSnapshotLoad::Unchanged { cursor } => cursor,
            _ => panic!("an incomplete line must remain outside the accepted prefix"),
        };
        assert_eq!(
            LOGICAL_ROLLOUT_MATERIALIZATION_COUNT.with(std::cell::Cell::get),
            0,
            "a partial append must not rematerialize the proven lineage"
        );

        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&current_path)
            .expect("current rollout should reopen for append");
        file.write_all(&appended.as_bytes()[split..])
            .expect("remaining rollout line should append");
        file.write_all(b"\n")
            .expect("completed rollout line should terminate");
        file.sync_all()
            .expect("completed rollout line should flush");
        drop(file);

        LOGICAL_ROLLOUT_MATERIALIZATION_COUNT.with(|count| count.set(0));
        match load_session_snapshot(&path_text, Some(&partial_cursor))
            .expect("completed append should replay from the parser checkpoint")
        {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                ..
            } => {
                projected.splice(replace_from.., messages);
            }
            _ => panic!("the completed line should return an exact replacement"),
        }
        assert_eq!(
            LOGICAL_ROLLOUT_MATERIALIZATION_COUNT.with(std::cell::Cell::get),
            0,
            "completing a partial line must not rematerialize the proven lineage"
        );

        let complete = finalize_loaded_messages(
            parse_live_rollout(&current_path).expect("complete paginated parse should load"),
        );
        assert_eq!(message_values(&projected), message_values(&complete));
        assert!(serde_json::to_string(&projected)
            .unwrap()
            .contains("completed after a partial write"));
    }

    #[test]
    #[serial]
    fn paginated_snapshot_falls_back_when_the_checkpoint_precedes_the_current_carrier() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (_thread_id, _base_path, current_path) =
            write_paginated_rollout_pair(&codex_home, false);
        let path_text = current_path.to_string_lossy();
        let cursor = match load_session_snapshot(&path_text, None)
            .expect("initial paginated snapshot should load")
        {
            SessionSnapshotLoad::Full {
                cursor: Some(cursor),
                ..
            } => cursor,
            _ => panic!("initial paginated snapshot should expose a cursor"),
        };
        let mut decoded = decode_snapshot_cursor(&cursor).expect("cursor should decode");
        decoded.checkpoint.byte_offset = 0;
        decoded.checkpoint.source_line = 0;
        let ancestor_checkpoint = encode_snapshot_cursor(&decoded).expect("cursor should encode");
        append_rollout_lines(
            &current_path,
            &[assistant_message_line(
                "2026-09-03T22:23:00Z",
                5,
                "append after an ancestor checkpoint",
            )],
        );

        match load_session_snapshot(&path_text, Some(&ancestor_checkpoint))
            .expect("an ancestor checkpoint should fall back safely")
        {
            SessionSnapshotLoad::Full {
                reason, messages, ..
            } => {
                assert_eq!(reason, "checkpoint-before-current-carrier");
                assert!(serde_json::to_string(&messages)
                    .unwrap()
                    .contains("append after an ancestor checkpoint"));
            }
            _ => panic!("a checkpoint in ancestry must use the complete projection"),
        }
    }

    #[test]
    #[serial]
    fn paginated_snapshot_detaches_abandoned_ancestor_tasks_without_weakening_fallback() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("09")
            .join("28");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let thread_id = "01a0f000-0000-7000-8000-000000000001";
        let current_rollout_id = "01a0f000-0000-7000-8000-000000000002";
        let assistant = |ordinal: u64, turn_id: &str, text: &str| {
            json!({
                "timestamp": format!("2026-09-28T10:00:{ordinal:02}Z"),
                "ordinal": ordinal,
                "type": "response_item",
                "payload": {
                    "id": format!("assistant-{ordinal}"),
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": text }],
                    "internal_chat_message_metadata_passthrough": { "turn_id": turn_id }
                }
            })
        };
        let lifecycle = |ordinal: u64, event_type: &str, turn_id: &str| {
            json!({
                "timestamp": format!("2026-09-28T10:00:{ordinal:02}Z"),
                "ordinal": ordinal,
                "type": "event_msg",
                "payload": { "type": event_type, "turn_id": turn_id }
            })
        };

        let base_path = write_rollout_lines(
            &sessions_dir,
            &format!("rollout-2026-09-28T10-00-00-{thread_id}.jsonl"),
            &[
                json!({
                    "timestamp": "2026-09-28T10:00:00Z",
                    "ordinal": 0,
                    "type": "session_meta",
                    "payload": { "id": thread_id, "cwd": "C:/Repo", "history_mode": "paginated" }
                }),
                lifecycle(1, "task_started", "stale-a"),
                assistant(2, "stale-a", "stale task A output"),
                lifecycle(3, "task_started", "stale-b"),
                assistant(4, "stale-b", "stale task B output"),
                lifecycle(5, "task_started", "completed-ancestor"),
                assistant(6, "completed-ancestor", "completed ancestor output"),
                lifecycle(7, "task_complete", "completed-ancestor"),
            ],
        );
        let cutoff = fs::metadata(&base_path)
            .expect("base rollout metadata")
            .len();
        let current_path = write_rollout_lines(
            &sessions_dir,
            &format!("rollout-2026-09-28T11-00-00-{thread_id}_{current_rollout_id}.jsonl"),
            &[
                json!({
                    "timestamp": "2026-09-28T11:00:00Z",
                    "ordinal": 8,
                    "type": "session_meta",
                    "payload": {
                        "id": thread_id,
                        "cwd": "C:/Repo",
                        "history_mode": "paginated",
                        "history_base": {
                            "thread_id": thread_id,
                            "end_ordinal_exclusive": 8,
                            "end_byte_offset": cutoff
                        }
                    }
                }),
                lifecycle(9, "task_started", "completed-current"),
                assistant(10, "completed-current", "completed current output"),
                lifecycle(11, "task_complete", "completed-current"),
            ],
        );

        let path_text = current_path.to_string_lossy();
        let (initial_messages, cursor) = match load_session_snapshot(&path_text, None)
            .expect("initial paginated snapshot should load")
        {
            SessionSnapshotLoad::Full {
                messages,
                cursor: Some(cursor),
                cursor_replace_from: Some(cursor_replace_from),
                ..
            } => {
                assert_eq!(
                    cursor_replace_from,
                    messages.len(),
                    "completed later tasks should advance beyond abandoned ancestor lanes"
                );
                (messages, cursor)
            }
            _ => panic!("initial paginated snapshot should carry a checkpointed cursor"),
        };

        append_rollout_lines(
            &current_path,
            &[
                lifecycle(12, "task_started", "active-current"),
                assistant(13, "active-current", "active current output"),
            ],
        );
        let (mut projected, active_cursor) = match load_session_snapshot(&path_text, Some(&cursor))
            .expect("active append should load")
        {
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                cursor,
                ..
            } => {
                assert_eq!(replace_from, initial_messages.len());
                let mut projected = initial_messages;
                projected.splice(replace_from.., messages);
                (projected, cursor)
            }
            _ => panic!("active append should use the detached-lane replacement boundary"),
        };
        let fresh = crate::commands::multi_provider::finalize_loaded_messages(
            load_messages(&path_text).expect("fresh paginated parse should succeed"),
        );
        assert_eq!(message_values(&projected), message_values(&fresh));

        append_rollout_lines(&current_path, &[lifecycle(14, "task_complete", "stale-a")]);
        match load_session_snapshot(&path_text, Some(&active_cursor))
            .expect("a detached task reference should fall back safely")
        {
            SessionSnapshotLoad::Full {
                reason, messages, ..
            } => {
                assert_eq!(reason, "unsafe-backward-reference");
                projected = messages;
            }
            _ => panic!("a detached task reference must force a complete projection"),
        }
        let fresh = crate::commands::multi_provider::finalize_loaded_messages(
            load_messages(&path_text).expect("fresh paginated parse should succeed"),
        );
        assert_eq!(message_values(&projected), message_values(&fresh));
    }

    #[test]
    #[serial]
    fn paginated_sqlite_selection_does_not_resurrect_an_older_carrier_when_missing() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (thread_id, base_path, current_path) = write_paginated_rollout_pair(&codex_home, false);
        let missing_selected_path = current_path.with_file_name(format!(
            "rollout-2026-09-03T19-00-00-{thread_id}_01a069ff-0000-7000-8000-000000000000.jsonl"
        ));
        create_paginated_state_db(&codex_home, &thread_id, &missing_selected_path);

        assert!(load_all_sessions()
            .expect("missing selected rollout should fail closed")
            .is_empty());
        assert!(load_session_metadata_by_path(&base_path.to_string_lossy())
            .expect("older carrier lookup should succeed")
            .is_none());
        assert!(
            load_session_metadata_by_path(&current_path.to_string_lossy())
                .expect("newer stale carrier lookup should succeed")
                .is_none()
        );
    }

    #[test]
    #[serial]
    fn paginated_metadata_preserves_compressed_sqlite_selection_and_bounded_counts() {
        let tmp = TempDir::new().unwrap();
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (thread_id, base_path, current_path) = write_paginated_rollout_pair(&codex_home, false);
        create_paginated_state_db(&codex_home, &thread_id, &current_path);
        let compressed = current_path.with_extension("jsonl.zst");
        fs::write(
            &compressed,
            zstd::encode_all(fs::read(&current_path).unwrap().as_slice(), 1).unwrap(),
        )
        .unwrap();
        fs::remove_file(&current_path).unwrap();

        let cold = load_all_sessions().unwrap();
        assert_eq!(cold.len(), 1);
        assert_eq!(cold[0].session.message_count, 2);
        assert_eq!(cold[0].session.first_message_time, "2026-09-03T19:40:00Z");
        assert!(rollout_paths_match(
            Path::new(&cold[0].session.file_path),
            &compressed
        ));
        let parses = SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst);
        let warm = load_all_sessions().unwrap();
        assert_eq!(warm[0].session.message_count, 2);
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), parses);
        let targeted = load_session_metadata_by_id(&thread_id).unwrap().unwrap();
        assert_eq!(targeted.session.message_count, 2);
        assert!(load_session_metadata_by_path(&base_path.to_string_lossy())
            .unwrap()
            .is_none());
        assert_eq!(
            scan_projects_from_path(&codex_home.to_string_lossy()).unwrap()[0].message_count,
            2
        );
        assert_eq!(
            load_sessions("codex://C:/Repo", false).unwrap()[0].message_count,
            2
        );
        assert_eq!(
            load_messages(&compressed.to_string_lossy()).unwrap().len(),
            load_messages(&targeted.session.file_path).unwrap().len()
        );
        fs::write(
            &current_path,
            zstd::decode_all(fs::read(&compressed).unwrap().as_slice()).unwrap(),
        )
        .unwrap();
        let conn = Connection::open(codex_home.join("state_5.sqlite")).unwrap();
        conn.execute(
            "UPDATE threads SET rollout_path = ?1 WHERE id = ?2",
            rusqlite::params![compressed.to_string_lossy(), thread_id],
        )
        .unwrap();
        let materialized = load_all_sessions().unwrap();
        assert_eq!(materialized.len(), 1);
        assert_eq!(materialized[0].session.message_count, 2);
        assert!(rollout_paths_match(
            Path::new(&materialized[0].session.file_path),
            &current_path
        ));
    }

    #[test]
    #[serial]
    fn paginated_metadata_refreshes_ancestor_proofs_without_counting_excluded_tools() {
        let tmp = TempDir::new().unwrap();
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (thread_id, base_path, current_path) = write_paginated_rollout_pair(&codex_home, false);
        create_paginated_state_db(&codex_home, &thread_id, &current_path);
        append_rollout_lines(
            &base_path,
            &[json!({
                "timestamp": "2099-01-01T00:00:00Z", "ordinal": 3,
                "type": "response_item",
                "payload": {"type": "function_call", "name": "shell", "arguments": "{}"}
            })],
        );
        let first = load_all_sessions().unwrap();
        assert_eq!(first[0].session.message_count, 2);
        assert!(!first[0].session.has_tool_use);
        assert_eq!(first[0].session.last_message_time, "2026-09-03T22:22:00Z");
        let previous = fs::metadata(&base_path).unwrap().modified().unwrap();
        let changed = fs::read_to_string(&base_path)
            .unwrap()
            .replace("2026-09-03T19:40:00Z", "2026-09-03T19:39:59Z");
        fs::write(&base_path, changed).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&base_path)
            .unwrap()
            .set_modified(previous + std::time::Duration::from_secs(2))
            .unwrap();
        let targeted = load_session_metadata_by_id(&thread_id).unwrap().unwrap();
        assert_eq!(targeted.session.first_message_time, "2026-09-03T19:39:59Z");
        assert_eq!(targeted.session.message_count, 2);
        assert!(!targeted.session.has_tool_use);
    }

    #[test]
    #[serial]
    fn paginated_fork_replays_a_different_logical_parent_under_the_child_identity() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("09")
            .join("03");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let parent_id = "01a068c8-6dc2-74b3-ae8e-03cce95d1201";
        let child_id = "01a068c8-6dc2-74b3-ae8e-03cce95d1202";
        let child_rollout_id = "01a068c8-6dc2-74b3-ae8e-03cce95d1203";
        let parent_path = write_rollout_lines(
            &sessions_dir,
            &format!("rollout-2026-09-03T15-00-00-{parent_id}.jsonl"),
            &[
                json!({
                    "timestamp": "2026-09-03T19:00:00Z",
                    "ordinal": 0,
                    "type": "session_meta",
                    "payload": {
                        "id": parent_id,
                        "source":{"subagent":{"thread_spawn":{}}},
                        "cwd": "C:/Repo",
                        "history_mode": "paginated"
                    }
                }),
                assistant_message_line("2026-09-03T19:01:00Z", 1, "parent history"),
                json!({"timestamp":"2026-09-03T19:01:01Z","ordinal":2,"type":"event_msg","payload":{"type":"task_complete","turn_id":"inherited","last_agent_message":"parent history"}}),
            ],
        );
        let parent_cutoff = fs::metadata(&parent_path)
            .expect("parent rollout metadata")
            .len();
        append_rollout_lines(
            &parent_path,
            &[
                paginated_user_item_line(
                    "2026-09-03T19:02:00Z",
                    3,
                    "parent-superseded-turn",
                    "parent-superseded-user",
                    "parent superseded history",
                ),
                assistant_message_line("2026-09-03T19:02:01Z", 4, "parent superseded answer"),
                json!({
                    "timestamp": "2026-09-03T19:02:02Z",
                    "ordinal": 5,
                    "type": "event_msg",
                    "payload": {
                        "type": "task_complete",
                        "turn_id": "parent-superseded-turn"
                    }
                }),
            ],
        );
        let child_path = write_rollout_lines(
            &sessions_dir,
            &format!("rollout-2026-09-03T16-00-00-{child_id}_{child_rollout_id}.jsonl"),
            &[
                json!({
                    "timestamp": "2026-09-03T20:00:00Z",
                    "ordinal": 3,
                    "type": "session_meta",
                    "payload": {
                        "id": child_id,
                        "cwd": "C:/Repo",
                        "forked_from_id": parent_id,
                        "history_mode": "paginated",
                        "history_base": {
                            "thread_id": parent_id,
                            "end_ordinal_exclusive": 3,
                            "end_byte_offset": parent_cutoff
                        }
                    }
                }),
                assistant_message_line("2026-09-03T20:01:00Z", 4, "child history"),
                json!({"timestamp":"2026-09-03T20:01:01Z","ordinal":5,"type":"event_msg","payload":{"type":"task_complete","turn_id":"own","last_agent_message":"child history"}}),
            ],
        );
        create_paginated_state_db(&codex_home, child_id, &child_path);

        let messages = load_messages(&child_path.to_string_lossy())
            .expect("cross-thread fork lineage should load");
        let rendered = serde_json::to_string(&messages).expect("messages should serialize");
        assert!(rendered.contains("parent history"));
        assert!(rendered.contains("child history"));
        assert!(messages
            .iter()
            .all(|message| message.session_id == child_id));
        let receipt = |id: &str| {
            messages
                .iter()
                .filter_map(|m| m.data.as_ref())
                .find(|data| data["taskId"] == id)
                .unwrap()
        };
        assert!(receipt("inherited")
            .get(FINAL_AGENT_MESSAGE_SHA256)
            .is_none());
        assert_eq!(
            receipt("own")[FINAL_AGENT_MESSAGE_SHA256],
            format!("sha256:{:x}", Sha256::digest(b"child history"))
        );
        let history = load_session_history(&child_path.to_string_lossy())
            .expect("cross-thread history should remain available without parent tails");
        assert!(history.supplemental.is_empty());
        assert!(!serde_json::to_string(&history.primary)
            .unwrap()
            .contains("parent superseded history"));
    }

    #[test]
    #[serial]
    fn paginated_thread_rejects_a_cutoff_that_splits_its_base_rollout() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (_thread_id, _base_path, current_path) =
            write_paginated_rollout_pair(&codex_home, true);

        let error = load_messages(&current_path.to_string_lossy())
            .expect_err("misaligned history cutoff must fail closed");
        assert!(error.contains("history_base"), "unexpected error: {error}");
    }

    fn paginated_user_item_line(
        timestamp: &str,
        ordinal: u64,
        turn_id: &str,
        item_id: &str,
        text: &str,
    ) -> Value {
        json!({
            "timestamp": timestamp,
            "ordinal": ordinal,
            "type": "event_msg",
            "payload": {
                "type": "item_completed",
                "turn_id": turn_id,
                "item": {
                    "type": "UserMessage",
                    "id": item_id,
                    "content": [{ "type": "text", "text": text }]
                }
            }
        })
    }

    fn write_paginated_history_fixture(
        codex_home: &Path,
        tail_item_id: &str,
    ) -> (PathBuf, PathBuf) {
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("09")
            .join("29");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let thread_id = "01a10000-0000-7000-8000-000000000001";
        let rollout_id = "01a10000-0000-7000-8000-000000000002";
        let base_path = write_rollout_lines(
            &sessions_dir,
            &format!("rollout-2026-09-29T10-00-00-{thread_id}.jsonl"),
            &[
                json!({
                    "timestamp": "2026-09-29T13:00:00Z",
                    "ordinal": 0,
                    "type": "session_meta",
                    "payload": {
                        "id": thread_id,
                        "cwd": "C:/Repo",
                        "history_mode": "paginated"
                    }
                }),
                paginated_user_item_line(
                    "2026-09-29T13:00:01Z",
                    1,
                    "turn-retained",
                    "user-retained",
                    "retained user",
                ),
                json!({
                    "timestamp": "2026-09-29T13:00:02Z",
                    "ordinal": 2,
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-retained" }
                }),
            ],
        );
        let cutoff = fs::metadata(&base_path)
            .expect("base metadata should load")
            .len();
        append_rollout_lines(
            &base_path,
            &[
                paginated_user_item_line(
                    "2026-09-29T13:01:00Z",
                    3,
                    "turn-superseded",
                    tail_item_id,
                    "superseded user",
                ),
                assistant_message_line("2026-09-29T13:01:01Z", 4, "superseded answer"),
                json!({
                    "timestamp": "2026-09-29T13:01:02Z",
                    "ordinal": 5,
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-superseded" }
                }),
            ],
        );
        let current_path = write_rollout_lines(
            &sessions_dir,
            &format!("rollout-2026-09-29T11-00-00-{thread_id}_{rollout_id}.jsonl"),
            &[
                json!({
                    "timestamp": "2026-09-29T14:00:00Z",
                    "ordinal": 3,
                    "type": "session_meta",
                    "payload": {
                        "id": thread_id,
                        "cwd": "C:/Repo",
                        "history_mode": "paginated",
                        "history_base": {
                            "thread_id": thread_id,
                            "end_ordinal_exclusive": 3,
                            "end_byte_offset": cutoff
                        }
                    }
                }),
                paginated_user_item_line(
                    "2026-09-29T14:00:01Z",
                    4,
                    "turn-current",
                    "user-current",
                    "current user",
                ),
                assistant_message_line("2026-09-29T14:00:02Z", 5, "current answer"),
                json!({
                    "timestamp": "2026-09-29T14:00:03Z",
                    "ordinal": 6,
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-current" }
                }),
            ],
        );
        (base_path, current_path)
    }

    fn update_history_base_cutoff(current_path: &Path, ancestor_path: &Path, line_count: usize) {
        let ancestor = fs::read(ancestor_path).expect("ancestor fixture should be readable");
        let cutoff = ancestor
            .iter()
            .enumerate()
            .filter_map(|(index, byte)| (*byte == b'\n').then_some(index + 1))
            .nth(line_count - 1)
            .expect("ancestor fixture should contain the accepted prefix");
        let body = fs::read_to_string(current_path).expect("current fixture should be readable");
        let mut lines = body.lines().map(str::to_string).collect::<Vec<_>>();
        let mut header: Value =
            serde_json::from_str(&lines[0]).expect("current fixture header should parse");
        header["payload"]["history_base"]["end_byte_offset"] = json!(cutoff);
        lines[0] = header.to_string();
        fs::write(current_path, format!("{}\n", lines.join("\n")))
            .expect("current fixture should be replaceable");
    }

    #[test]
    #[serial]
    fn supplemental_history_preserves_primary_and_certifies_the_superseded_tail() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (base_path, current_path) =
            write_paginated_history_fixture(&codex_home, "user-superseded");

        let history = load_session_history(&current_path.to_string_lossy())
            .expect("supplemental history should load");
        let ordinary = finalize_loaded_messages(
            load_messages(&current_path.to_string_lossy()).expect("ordinary history should load"),
        );
        assert_eq!(history.schema_version, 1);
        assert_eq!(history.provider, "codex");
        assert_eq!(history.session_id, "01a10000-0000-7000-8000-000000000001");
        assert_eq!(
            serde_json::to_value(&history.primary).unwrap(),
            serde_json::to_value(&ordinary).unwrap(),
            "the primary lane must remain byte-shape equivalent to the ordinary dump"
        );
        assert_eq!(history.supplemental.len(), 1);
        let group = &history.supplemental[0];
        assert_eq!(group.reason, "superseded-history-base-tail");
        assert_eq!(group.carrier.scheme, "codex-rollout");
        assert_eq!(group.carrier.id, "01a10000-0000-7000-8000-000000000001");
        assert_eq!(group.accepted_prefix.byte_start, 0);
        assert_eq!(group.accepted_prefix.ordinal_start, 0);
        assert_eq!(group.accepted_prefix.ordinal_end_exclusive, 3);
        assert_eq!(
            group.tail.byte_start,
            group.accepted_prefix.byte_end_exclusive
        );
        assert_eq!(group.tail.ordinal_start, 3);
        assert_eq!(group.tail.ordinal_end_exclusive, 6);
        assert_eq!(group.source_fingerprint.algorithm, "blake3");
        assert_eq!(group.source_fingerprint.encoding, "base64url-no-pad");
        assert_eq!(group.source_fingerprint.byte_domain, "decoded-jsonl");
        assert_eq!(
            group.source_fingerprint.byte_length,
            fs::read(&base_path).unwrap().len() as u64
        );
        assert_eq!(group.anchors.before.id, "user-retained");
        assert_eq!(group.anchors.after.id, "user-current");
        let primary = serde_json::to_string(&history.primary).unwrap();
        let supplemental = serde_json::to_string(&group.messages).unwrap();
        assert!(primary.contains("retained user"));
        assert!(primary.contains("current user"));
        assert!(!primary.contains("superseded user"));
        assert!(supplemental.contains("superseded user"));
        assert!(supplemental.contains("superseded answer"));
    }

    #[test]
    #[serial]
    fn supplemental_history_uses_decoded_bounds_for_compressed_ancestors() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (base_path, current_path) =
            write_paginated_history_fixture(&codex_home, "user-superseded");
        let decoded = fs::read(&base_path).expect("base fixture should be readable");
        let compressed_path = PathBuf::from(format!("{}.zst", base_path.display()));
        fs::write(
            &compressed_path,
            zstd::encode_all(decoded.as_slice(), 3).expect("base fixture should compress"),
        )
        .expect("compressed ancestor should be written");
        fs::remove_file(&base_path).expect("plain ancestor should be removed");

        let history = load_session_history(&current_path.to_string_lossy())
            .expect("compressed supplemental history should load");
        assert_eq!(history.supplemental.len(), 1);
        let group = &history.supplemental[0];
        assert_eq!(group.source_fingerprint.byte_domain, "decoded-jsonl");
        assert_eq!(group.source_fingerprint.byte_length, decoded.len() as u64);
        assert_eq!(group.tail.byte_end_exclusive, decoded.len() as u64);
        assert!(serde_json::to_string(&group.messages)
            .unwrap()
            .contains("superseded user"));
    }

    #[test]
    #[serial]
    fn supplemental_history_preserves_oldest_to_newest_lineage_order() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (_base_path, middle_path) =
            write_paginated_history_fixture(&codex_home, "user-superseded");
        let middle_cutoff = fs::metadata(&middle_path)
            .expect("middle metadata should load")
            .len();
        append_rollout_lines(
            &middle_path,
            &[
                paginated_user_item_line(
                    "2026-09-29T14:01:00Z",
                    7,
                    "turn-middle-superseded",
                    "user-middle-superseded",
                    "middle superseded user",
                ),
                assistant_message_line("2026-09-29T14:01:01Z", 8, "middle superseded answer"),
                json!({
                    "timestamp": "2026-09-29T14:01:02Z",
                    "ordinal": 9,
                    "type": "event_msg",
                    "payload": {
                        "type": "task_complete",
                        "turn_id": "turn-middle-superseded"
                    }
                }),
            ],
        );
        let thread_id = "01a10000-0000-7000-8000-000000000001";
        let middle_rollout_id = "01a10000-0000-7000-8000-000000000002";
        let final_rollout_id = "01a10000-0000-7000-8000-000000000003";
        let final_path = write_rollout_lines(
            middle_path.parent().unwrap(),
            &format!("rollout-2026-09-29T12-00-00-{thread_id}_{final_rollout_id}.jsonl"),
            &[
                json!({
                    "timestamp": "2026-09-29T15:00:00Z",
                    "ordinal": 7,
                    "type": "session_meta",
                    "payload": {
                        "id": thread_id,
                        "cwd": "C:/Repo",
                        "history_mode": "paginated",
                        "history_base": {
                            "thread_id": middle_rollout_id,
                            "end_ordinal_exclusive": 7,
                            "end_byte_offset": middle_cutoff
                        }
                    }
                }),
                paginated_user_item_line(
                    "2026-09-29T15:00:01Z",
                    8,
                    "turn-final",
                    "user-final",
                    "final user",
                ),
                assistant_message_line("2026-09-29T15:00:02Z", 9, "final answer"),
                json!({
                    "timestamp": "2026-09-29T15:00:03Z",
                    "ordinal": 10,
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-final" }
                }),
            ],
        );

        let history = load_session_history(&final_path.to_string_lossy())
            .expect("recursive supplemental history should load");
        assert_eq!(history.supplemental.len(), 2);
        assert_eq!(
            history
                .supplemental
                .iter()
                .map(|group| group.carrier.id.as_str())
                .collect::<Vec<_>>(),
            vec![thread_id, middle_rollout_id]
        );
        assert!(serde_json::to_string(&history.supplemental[0].messages)
            .unwrap()
            .contains("superseded user"));
        assert!(serde_json::to_string(&history.supplemental[1].messages)
            .unwrap()
            .contains("middle superseded user"));
    }

    #[test]
    #[serial]
    fn supplemental_history_rejects_malformed_or_non_contiguous_tail_records() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (base_path, current_path) =
            write_paginated_history_fixture(&codex_home, "user-superseded");

        let body = fs::read_to_string(&base_path).expect("base fixture should be readable");
        fs::write(
            &base_path,
            body.replacen("\"ordinal\":3", "\"ordinal\":9", 1),
        )
        .expect("base fixture should be replaceable");
        let error = load_session_history(&current_path.to_string_lossy())
            .expect_err("ordinal drift in a supplemental tail must fail closed");
        assert!(error.contains("ordinal"), "unexpected error: {error}");

        let (base_path, current_path) =
            write_paginated_history_fixture(&codex_home, "user-superseded");
        let mut bytes = fs::read(&base_path).expect("base fixture should be readable");
        bytes.extend_from_slice(b"not-json\n");
        fs::write(&base_path, bytes).expect("base fixture should be replaceable");
        let error = load_session_history(&current_path.to_string_lossy())
            .expect_err("malformed supplemental JSON must fail closed");
        assert!(error.contains("JSON"), "unexpected error: {error}");
    }

    #[test]
    #[serial]
    fn supplemental_history_rejects_invalid_intermediate_accepted_prefix_records() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (base_path, current_path) =
            write_paginated_history_fixture(&codex_home, "user-superseded");
        let body = fs::read_to_string(&base_path).expect("base fixture should be readable");
        fs::write(
            &base_path,
            body.replacen("\"ordinal\":1", "\"ordinal\":7", 1),
        )
        .expect("base fixture should be replaceable");
        update_history_base_cutoff(&current_path, &base_path, 3);

        let error = load_session_history(&current_path.to_string_lossy())
            .expect_err("an accepted-prefix ordinal gap must fail closed");
        assert!(error.contains("ordinal"), "unexpected error: {error}");

        let (base_path, current_path) =
            write_paginated_history_fixture(&codex_home, "user-superseded");
        let body = fs::read_to_string(&base_path).expect("base fixture should be readable");
        let mut lines = body.lines().map(str::to_string).collect::<Vec<_>>();
        lines[1] = "not-json".to_string();
        fs::write(&base_path, format!("{}\n", lines.join("\n")))
            .expect("base fixture should be replaceable");
        update_history_base_cutoff(&current_path, &base_path, 3);

        let error = load_session_history(&current_path.to_string_lossy())
            .expect_err("malformed accepted-prefix JSON must fail closed");
        assert!(error.contains("JSON"), "unexpected error: {error}");
    }

    #[test]
    #[serial]
    fn supplemental_history_rejects_a_task_lane_crossing_the_cutoff() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (base_path, current_path) =
            write_paginated_history_fixture(&codex_home, "user-superseded");
        let body = fs::read_to_string(&base_path).expect("base fixture should be readable");
        fs::write(
            &base_path,
            body.replacen("\"type\":\"task_complete\"", "\"type\":\"task_started\"", 1),
        )
        .expect("base fixture should be replaceable");
        update_history_base_cutoff(&current_path, &base_path, 3);

        let error = load_session_history(&current_path.to_string_lossy())
            .expect_err("an active task lane at the cutoff must fail closed");
        assert!(
            error.contains("completed parser checkpoint"),
            "unexpected error: {error}"
        );
    }

    #[test]
    #[serial]
    fn supplemental_history_rejects_an_unresolved_overlapping_tail_lane() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (base_path, current_path) =
            write_paginated_history_fixture(&codex_home, "user-superseded");
        let prefix = fs::read(&base_path).expect("base fixture should be readable");
        let cutoff = prefix
            .iter()
            .enumerate()
            .filter_map(|(index, byte)| (*byte == b'\n').then_some(index + 1))
            .nth(2)
            .expect("base fixture should contain its accepted prefix");
        fs::write(&base_path, &prefix[..cutoff]).expect("base fixture should be truncated");
        append_rollout_lines(
            &base_path,
            &[
                json!({
                    "timestamp": "2026-09-29T13:01:00Z",
                    "ordinal": 3,
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "tail-stale" }
                }),
                paginated_user_item_line(
                    "2026-09-29T13:01:01Z",
                    4,
                    "tail-stale",
                    "user-tail-stale",
                    "stale overlapping user",
                ),
                json!({
                    "timestamp": "2026-09-29T13:01:02Z",
                    "ordinal": 5,
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "tail-completed" }
                }),
                paginated_user_item_line(
                    "2026-09-29T13:01:03Z",
                    6,
                    "tail-completed",
                    "user-tail-completed",
                    "completed overlapping user",
                ),
                assistant_message_line("2026-09-29T13:01:04Z", 7, "completed overlapping answer"),
                json!({
                    "timestamp": "2026-09-29T13:01:05Z",
                    "ordinal": 8,
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "tail-completed" }
                }),
            ],
        );

        let error = load_session_history(&current_path.to_string_lossy())
            .expect_err("an unresolved overlapping tail lane must fail closed");
        assert!(
            error.contains("tail does not end at a completed parser checkpoint"),
            "unexpected error: {error}"
        );
    }

    #[test]
    #[serial]
    fn supplemental_history_rejects_record_refs_duplicated_across_lanes() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (_base_path, current_path) =
            write_paginated_history_fixture(&codex_home, "user-current");

        let error = load_session_history(&current_path.to_string_lossy())
            .expect_err("a certified identity collision must reject supplemental history");
        assert!(error.contains("recordRef"), "unexpected error: {error}");
    }

    #[test]
    #[serial]
    fn supplemental_history_requires_certified_primary_anchors_on_both_sides() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (_base_path, current_path) =
            write_paginated_history_fixture(&codex_home, "user-superseded");
        let body = fs::read_to_string(&current_path).expect("current fixture should be readable");
        fs::write(&current_path, body.replacen("user-current", "", 1))
            .expect("current fixture should be replaceable");

        let error = load_session_history(&current_path.to_string_lossy())
            .expect_err("a supplemental tail without a following anchor must fail closed");
        assert!(
            error.contains("following primary anchor"),
            "unexpected error: {error}"
        );
    }

    #[test]
    #[serial]
    fn supplemental_history_source_revalidation_detects_excluded_tail_changes() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (base_path, current_path) =
            write_paginated_history_fixture(&codex_home, "user-superseded");
        let (_, _, carriers) = captured_logical_rollout_bytes(&codex_home, &current_path)
            .expect("history carriers should be captured");
        append_rollout_lines(
            &base_path,
            &[assistant_message_line(
                "2026-09-29T13:01:03Z",
                5,
                "late mutation",
            )],
        );

        let error = verify_captured_history_sources(&codex_home, &carriers)
            .expect_err("changed captured bytes must fail revalidation");
        assert!(error.contains("changed"), "unexpected error: {error}");
    }

    #[test]
    #[serial]
    fn supplemental_history_source_revalidation_rejects_new_ambiguous_carriers() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (base_path, current_path) =
            write_paginated_history_fixture(&codex_home, "user-superseded");
        let (_, _, carriers) = captured_logical_rollout_bytes(&codex_home, &current_path)
            .expect("history carriers should be captured");
        let duplicate_dir = codex_home
            .join("archived_sessions")
            .join("2026")
            .join("09")
            .join("29");
        fs::create_dir_all(&duplicate_dir).expect("archive fixture should be created");
        fs::copy(
            &base_path,
            duplicate_dir.join(base_path.file_name().unwrap()),
        )
        .expect("duplicate carrier should be written");

        let error = verify_captured_history_sources(&codex_home, &carriers)
            .expect_err("a newly ambiguous rollout id must fail revalidation");
        assert!(error.contains("ambiguous"), "unexpected error: {error}");
    }

    #[test]
    #[serial]
    fn supplemental_history_source_revalidation_rejects_a_new_plain_twin() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let (base_path, current_path) =
            write_paginated_history_fixture(&codex_home, "user-superseded");
        let decoded = fs::read(&base_path).expect("base fixture should be readable");
        let compressed_path = PathBuf::from(format!("{}.zst", base_path.display()));
        fs::write(
            &compressed_path,
            zstd::encode_all(decoded.as_slice(), 3).expect("base fixture should compress"),
        )
        .expect("compressed ancestor should be written");
        fs::remove_file(&base_path).expect("plain ancestor should be removed");
        let (_, _, carriers) = captured_logical_rollout_bytes(&codex_home, &current_path)
            .expect("compressed history carriers should be captured");
        fs::write(&base_path, &decoded).expect("plain twin should be materialized");

        let error = verify_captured_history_sources(&codex_home, &carriers)
            .expect_err("a newly materialized plain twin must fail revalidation");
        assert!(
            error.contains("identity changed"),
            "unexpected error: {error}"
        );
    }
}
