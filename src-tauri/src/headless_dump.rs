//! Headless normalized session dumps (`--dump-session`,
//! `--dump-session-snapshot`, and `--dump-session-history`).
//!
//! Routes a session id (or provider-scoped session path) through the
//! multi-provider registry and prints the normalized `Vec<ClaudeMessage>` as
//! JSON to stdout — the same shape the GUI consumes. Unlike `--export`
//! (Claude-only, raw JSONL `Value`s), this works for ANY provider and emits the
//! unified model while preserving message content verbatim.
//!
//! It reuses the existing multi-provider commands (`scan_all_projects`,
//! `load_provider_sessions`, `load_provider_messages`); those take plain
//! `String`s and no Tauri state. They are `async` only as Tauri-command
//! scaffolding — their bodies do synchronous std work and merely `.await` each
//! other, never a reactor — so a trivial inline `block_on` drives them with no
//! Tokio dependency and no GUI/webview.
//!
//! The snapshot command is additive: providers without an incremental
//! implementation return a complete normalized array inside a `full` envelope.
//! Codex plain rollouts and Claude session JSONL can instead prove the accepted
//! byte prefix and return an exact replacement suffix from a provider-owned
//! checkpoint. Codex checkpoints at completed turns; Claude replays from a
//! verified authored-user boundary; Copilot replays its authoritative source
//! and hashes the retained normalized prefix before emitting a suffix.
//! The ordinary `--dump-session` array contract remains unchanged.
//! `--dump-session-history` is a separate Codex-only, capability-gated export
//! whose superseded paginated tails remain outside that ordinary array.
//!
//! Other companion commands share this file: `--list-sessions` (which also
//! stamps each session with its decoded project directory, so callers can match
//! the cwd without reproducing Claude's storage-path encoding),
//! `--hide-session` (the legacy Claude archive alias),
//! `--archive-session` / `--unarchive-session` (Claude global and Copilot
//! per-workspace archive state), and `--capabilities` (a tiny probe so callers
//! can fail fast on an incompatible build).

use crate::cli_args::{extract_flag_value, has_explicit_empty_flag};
use crate::codex_audit::{self, CodexAuthorshipAuditStatus};
use crate::commands::multi_provider::{
    finalize_loaded_messages, load_provider_messages, load_provider_sessions, scan_all_projects,
};
use crate::models::{ClaudeMessage, ClaudeSession};
use crate::providers::{claude, codex, copilot, copilot_cli, hermes, vscode, SessionSnapshotLoad};
use crate::utils::{inspect_path_without_aliases, is_symlink_or_reparse};
use base64::prelude::{Engine as _, BASE64_STANDARD};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use walkdir::WalkDir;

mod prompt_candidates;
pub use prompt_candidates::run_dump_session_prompt_candidates;
mod session_source;
pub use session_source::run_session_source;
mod indexed_sessions;
pub use indexed_sessions::run_if_requested as run_indexed_session_query;

/// Contract version of the headless JSON surface. Bump on a breaking change to
/// the commands or their output shapes so callers can assert compatibility.
const HEADLESS_API_VERSION: u32 = 1;

/// Minimal executor for the sync-bodied futures in the load path. They resolve
/// on the first poll; the `Pending` arm is defensive and never expected here.
/// Uses the safe no-op waker (the crate denies `unsafe`).
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    struct NoopWake;
    impl Wake for NoopWake {
        fn wake(self: Arc<Self>) {}
    }

    let waker = Waker::from(Arc::new(NoopWake));
    let mut cx = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

/// Serialize `value` as pretty JSON. With `--output <file>` it is written there
/// (so the caller reads clean JSON regardless of anything else on stdout, e.g.
/// upstream debug logs); otherwise it goes to stdout. Returns the exit code.
fn emit_json<T: serde::Serialize>(args: &[String], value: &T) -> i32 {
    let json = match serde_json::to_string_pretty(value) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("Failed to serialize JSON: {e}");
            return 1;
        }
    };
    if let Some(path) = extract_flag_value(args, "--output") {
        match std::fs::write(&path, json.as_bytes()) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("Failed to write {path}: {e}");
                1
            }
        }
    } else {
        println!("{json}");
        0
    }
}

/// Emit an audit report without ever replacing an existing path. A temporary
/// file is hard-linked into the requested name, making target creation atomic
/// even when another process races the initial existence check.
fn emit_read_only_audit_json<T: serde::Serialize>(args: &[String], value: &T) -> i32 {
    let Some(path) = extract_flag_value(args, "--output") else {
        return emit_json(args, value);
    };
    let json = match serde_json::to_vec_pretty(value) {
        Ok(json) => json,
        Err(error) => {
            eprintln!("Failed to serialize JSON: {error}");
            return 1;
        }
    };
    let output = Path::new(&path);
    if output.exists() {
        eprintln!("Refusing to replace an existing audit output path");
        return 1;
    }
    let parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Some(file_name) = output.file_name().and_then(|name| name.to_str()) else {
        eprintln!("Audit output must name a regular file");
        return 1;
    };
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut temporary = None;
    for _ in 0..16 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{file_name}.cchv-audit-{}-{counter}.tmp",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                use std::io::Write;
                if let Err(error) = file.write_all(&json).and_then(|()| file.sync_all()) {
                    drop(file);
                    let _ = std::fs::remove_file(&candidate);
                    eprintln!("Failed to write audit report: {error}");
                    return 1;
                }
                drop(file);
                temporary = Some(candidate);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                eprintln!("Failed to create audit report: {error}");
                return 1;
            }
        }
    }
    let Some(temporary) = temporary else {
        eprintln!("Failed to allocate a temporary audit report");
        return 1;
    };
    let link_result = std::fs::hard_link(&temporary, output);
    let cleanup_result = std::fs::remove_file(&temporary);
    if let Err(error) = link_result {
        eprintln!("Failed to create audit report without replacing existing data: {error}");
        return 1;
    }
    if let Err(error) = cleanup_result {
        eprintln!(
            "Audit report was written, but its temporary hard link could not be removed: {error}"
        );
        return 1;
    }
    0
}

/// Version/feature probe emitted by `--capabilities`. Lets a caller (e.g. ccmsg)
/// confirm the binary speaks the headless protocol it needs, and which version,
/// rather than inferring it from a failed call.
#[derive(serde::Serialize)]
struct Capabilities {
    api_version: u32,
    /// The base app version (crate version), for diagnostics.
    version: &'static str,
    prompt_semantics_revision: &'static str,
    /// Headless commands this build supports (flag names without the `--`).
    commands: Vec<&'static str>,
    /// Additive normalized-data contracts consumers may use when present.
    features: Vec<&'static str>,
}

/// Handle the `--capabilities` CLI flag. Prints the headless protocol version and
/// supported commands as JSON. Returns the process exit code.
pub fn run_capabilities(args: &[String]) -> i32 {
    let caps = Capabilities {
        api_version: HEADLESS_API_VERSION,
        version: env!("CARGO_PKG_VERSION"),
        prompt_semantics_revision: crate::prompt_candidates::PROMPT_SEMANTICS_REVISION,
        commands: vec![
            "dump-session",
            "dump-session-prompt-candidates",
            "dump-session-snapshot",
            "dump-session-history",
            "dump-session-subagent-activity",
            "dump-backup-session",
            "list-sessions",
            "list-session-subagents",
            "list-backup-sessions",
            "hermes-backup-sources",
            "session-metadata",
            "session-source",
            "hide-session",
            "archive-session",
            "unarchive-session",
            "audit-codex-authorship",
            "capabilities",
        ],
        features: vec![
            "claude-backup-carrier-coverage-v1",
            "image-artifacts-v1",
            "codex-final-response-v1",
            "codex-session-subagents-v1",
            "codex-subagent-activity-v1",
            "stable-record-ref-v1",
            "claude-prompt-id-v1",
            "prompt-candidates-v1",
            "prompt-semantics-revision-v1",
            "codex-session-source-v1",
            "codex-session-project-source-v1",
            "codex-indexed-session-ids-v1",
            "supplemental-history-v1",
            "claude-session-archive-v1",
            "hermes-backup-v1",
        ]
        .into_iter()
        .chain(cfg!(windows).then_some("codex-prompt-state-cache-v1"))
        .collect(),
    };
    emit_json(args, &caps)
}

const USAGE: &str = "Usage: --dump-session <session-id|session-path> [--provider <name>] [--format json] [--output <file>]\n\n\
Resolve a session through the multi-provider registry and print its normalized\n\
messages (Vec<ClaudeMessage>) as JSON. <session-id> is matched against the\n\
provider's sessions (full id, or an unambiguous id prefix); an absolute path or\n\
a provider-scoped path (e.g. cursor://<id>) is used directly. --provider\n\
defaults to 'claude'. With --output the JSON is written to <file> (so the\n\
caller is unaffected by anything else on stdout); otherwise it goes to stdout.";

const SNAPSHOT_USAGE: &str = "Usage: --dump-session-snapshot <session-id|session-path> [--provider <name>] [--cursor <opaque-token>] [--format json] [--output <file>]\n\n\
Return a normalized session envelope. A provider-owned cursor may produce an\n\
unchanged result or an exact normalized replacement suffix; unsupported or\n\
unverifiable transitions return the complete message array. The established\n\
--dump-session array contract remains unchanged.";

const HISTORY_USAGE: &str = "Usage: --dump-session-history <session-id|session-path> --provider codex [--format json] [--output <file>]\n\n\
Return the unchanged ordinary Codex projection as primary plus independently\n\
certified superseded paginated carrier tails. Any uncertain supplemental proof\n\
fails the command without changing the established --dump-session contract.";

const BACKUP_DUMP_USAGE: &str = "Usage: --dump-backup-session <relative-path> --backup-root <data-root> --provider <claude|codex|copilot|hermes> [--backup-session-id <native-id>] [--format json] [--output <file>]\n\n\
Normalize one immutable session carrier confined beneath an explicit verified\n\
backup payload. Hermes requires --backup-session-id. This command never discovers\n\
or consults current provider roots.";

const BACKUP_LIST_USAGE: &str = "Usage: --list-backup-sessions <data-root> --provider <claude|codex|copilot|hermes> [--include-coverage] [--format json] [--output <file>]\n\n\
List sessions only from one explicit verified backup payload. The payload uses\n\
ccmsg's provider-neutral logical layout; no live provider root or index is read.\n\
For Claude, --include-coverage emits schema_version, sessions and omissions.";

const CODEX_AUTHORSHIP_AUDIT_USAGE: &str = "Usage: --audit-codex-authorship <absolute-rollout-path> --app-server-response <absolute-json-path> [--format json] [--output <file>]\n\n\
Compare the normalized Codex authorship projection with a separately captured\n\
app-server thread/read response. Only a schema-versioned capture bound to the\n\
exact rollout length and SHA-256 can return a match; bare responses are always\n\
inconclusive. The report contains structural identities and diagnostics only.";

#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum SessionSnapshotEnvelope {
    Full {
        reason: String,
        messages: Vec<ClaudeMessage>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
        #[serde(rename = "cursorReplaceFrom", skip_serializing_if = "Option::is_none")]
        cursor_replace_from: Option<usize>,
        #[serde(rename = "sourceDependencies", skip_serializing_if = "Option::is_none")]
        source_dependencies: Option<Vec<String>>,
    },
    Unchanged {
        cursor: String,
        #[serde(rename = "sourceDependencies", skip_serializing_if = "Option::is_none")]
        source_dependencies: Option<Vec<String>>,
    },
    Replace {
        #[serde(rename = "replaceFrom")]
        replace_from: usize,
        messages: Vec<ClaudeMessage>,
        cursor: String,
        #[serde(rename = "cursorReplaceFrom")]
        cursor_replace_from: usize,
        #[serde(rename = "sourceDependencies", skip_serializing_if = "Option::is_none")]
        source_dependencies: Option<Vec<String>>,
    },
}

/// A value that already names a concrete session location, so no id resolution
/// is needed: an absolute filesystem path, or a provider scheme like
/// `cursor://composerId`.
fn looks_like_session_path(value: &str) -> bool {
    value.contains("://") || std::path::Path::new(value).is_absolute()
}

/// Resolve a session id to the provider-scoped `session_path` expected by
/// `load_provider_messages`. A direct path passes through unchanged.
async fn resolve_session_path(provider: &str, id: &str) -> Result<String, String> {
    if looks_like_session_path(id) {
        return Ok(id.to_string());
    }

    // Narrow the scan to just the requested provider.
    let projects =
        scan_all_projects(None, Some(vec![provider.to_string()]), None, None, None).await?;

    // Layered matching, most-specific first. The file-stem layer disambiguates a
    // Claude main session (file `<id>.jsonl`) from its sidechains, which share
    // the same `actual_session_id`. Non-Claude providers fall through to id
    // matching, where the session path isn't a `<id>.jsonl` file.
    let mut by_stem: Vec<String> = Vec::new();
    let mut by_id: Vec<String> = Vec::new();
    let mut by_prefix: Vec<String> = Vec::new();
    for project in projects {
        let sessions =
            load_provider_sessions(provider.to_string(), project.path.clone(), Some(false)).await?;
        for s in sessions {
            let stem = std::path::Path::new(&s.file_path)
                .file_stem()
                .and_then(|os| os.to_str());
            if stem == Some(id) || s.session_id == id {
                by_stem.push(s.session_id);
            } else if s.actual_session_id == id {
                by_id.push(s.session_id);
            } else if s.actual_session_id.starts_with(id)
                || stem.is_some_and(|st| st.starts_with(id))
            {
                by_prefix.push(s.session_id);
            }
        }
    }

    let mut matches = if !by_stem.is_empty() {
        by_stem
    } else if !by_id.is_empty() {
        by_id
    } else {
        by_prefix
    };
    match matches.len() {
        0 => Err(format!("No {provider} session found matching '{id}'")),
        1 => Ok(matches.remove(0)),
        n => Err(format!(
            "'{id}' is ambiguous — {n} {provider} sessions match; use the full id or a session path"
        )),
    }
}

/// Handle the `--dump-session` CLI flag. Returns the process exit code.
pub fn run_dump_session(args: &[String]) -> i32 {
    let Some(id) = extract_flag_value(args, "--dump-session") else {
        eprintln!("{USAGE}");
        return 2;
    };
    let provider = extract_flag_value(args, "--provider").unwrap_or_else(|| "claude".to_string());
    let format = extract_flag_value(args, "--format").unwrap_or_else(|| "json".to_string());
    if format != "json" {
        eprintln!("Unsupported --format '{format}' (only 'json' is supported)");
        return 2;
    }

    let result: Result<Vec<crate::models::ClaudeMessage>, String> = block_on(async {
        let session_path = resolve_session_path(&provider, &id).await?;
        load_provider_messages(provider.clone(), session_path).await
    });

    let messages = match result {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    emit_json(args, &messages)
}

/// Handle the capability-gated Codex two-lane history export.
pub fn run_dump_session_history(args: &[String]) -> i32 {
    let Some(id) = extract_flag_value(args, "--dump-session-history") else {
        eprintln!("{HISTORY_USAGE}");
        return 2;
    };
    if has_explicit_empty_flag(args, "--provider")
        || has_explicit_empty_flag(args, "--format")
        || has_explicit_empty_flag(args, "--output")
    {
        eprintln!("{HISTORY_USAGE}");
        return 2;
    }
    let Some(provider) = extract_flag_value(args, "--provider") else {
        eprintln!("{HISTORY_USAGE}");
        return 2;
    };
    if provider != "codex" {
        eprintln!("--dump-session-history currently supports only --provider codex");
        return 2;
    }
    let format = extract_flag_value(args, "--format").unwrap_or_else(|| "json".to_string());
    if format != "json" {
        eprintln!("Unsupported --format '{format}' (only 'json' is supported)");
        return 2;
    }

    let result = block_on(async {
        let session_path = resolve_session_path(&provider, &id).await?;
        codex::load_session_history(&session_path)
    });
    match result {
        Ok(history) => emit_json(args, &history),
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

/// Handle the separate read-only Codex child-activity projection.
pub fn run_dump_session_subagent_activity(args: &[String]) -> i32 {
    let usage = "Usage: --dump-session-subagent-activity <session-id|session-path> --provider codex [--format json] [--output <file>]";
    let Some(id) = extract_flag_value(args, "--dump-session-subagent-activity") else {
        eprintln!("{usage}");
        return 2;
    };
    if has_explicit_empty_flag(args, "--provider")
        || has_explicit_empty_flag(args, "--format")
        || has_explicit_empty_flag(args, "--output")
        || extract_flag_value(args, "--provider").as_deref() != Some("codex")
        || extract_flag_value(args, "--format").is_some_and(|format| format != "json")
    {
        eprintln!("{usage}");
        return 2;
    }
    let result = block_on(async {
        let path = resolve_session_path("codex", &id).await?;
        codex::load_subagent_activity(&path)
    });
    match result {
        Ok(activity) => emit_read_only_audit_json(args, &activity),
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

/// Handle the opt-in Codex parser/app-server authorship differential audit.
pub fn run_audit_codex_authorship(args: &[String]) -> i32 {
    let Some(rollout_path) = extract_flag_value(args, "--audit-codex-authorship") else {
        eprintln!("{CODEX_AUTHORSHIP_AUDIT_USAGE}");
        return 2;
    };
    let Some(app_server_response_path) = extract_flag_value(args, "--app-server-response") else {
        eprintln!("{CODEX_AUTHORSHIP_AUDIT_USAGE}");
        return 2;
    };
    if has_explicit_empty_flag(args, "--format") || has_explicit_empty_flag(args, "--output") {
        eprintln!("{CODEX_AUTHORSHIP_AUDIT_USAGE}");
        return 2;
    }
    let format = extract_flag_value(args, "--format").unwrap_or_else(|| "json".to_string());
    if format != "json" {
        eprintln!("Unsupported --format '{format}' (only 'json' is supported)");
        return 2;
    }

    let report = match codex_audit::audit_paths(
        Path::new(&rollout_path),
        Path::new(&app_server_response_path),
    ) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("{error}");
            return 1;
        }
    };
    let is_match = report.status == CodexAuthorshipAuditStatus::Match;
    let emit_status = emit_read_only_audit_json(args, &report);
    if emit_status != 0 {
        emit_status
    } else {
        i32::from(!is_match)
    }
}

/// Handle the cursor-aware normalized session refresh command.
pub fn run_dump_session_snapshot(args: &[String]) -> i32 {
    let Some(id) = extract_flag_value(args, "--dump-session-snapshot") else {
        eprintln!("{SNAPSHOT_USAGE}");
        return 2;
    };
    let provider = extract_flag_value(args, "--provider").unwrap_or_else(|| "claude".to_string());
    let format = extract_flag_value(args, "--format").unwrap_or_else(|| "json".to_string());
    if format != "json" {
        eprintln!("Unsupported --format '{format}' (only 'json' is supported)");
        return 2;
    }
    let cursor = extract_flag_value(args, "--cursor");

    let result: Result<SessionSnapshotEnvelope, String> = block_on(async {
        let session_path = resolve_session_path(&provider, &id).await?;
        if provider != "codex" && provider != "claude" && provider != "copilot" {
            let messages = load_provider_messages(provider.clone(), session_path).await?;
            return Ok(SessionSnapshotEnvelope::Full {
                reason: "unsupported-provider".to_string(),
                messages,
                cursor: None,
                cursor_replace_from: None,
                source_dependencies: None,
            });
        }

        let snapshot = match provider.as_str() {
            "claude" => claude::load_session_snapshot(&session_path, cursor.as_deref())?,
            "codex" => codex::load_session_snapshot(&session_path, cursor.as_deref())?,
            "copilot" => copilot::load_session_snapshot(&session_path, cursor.as_deref())?,
            _ => unreachable!("unsupported providers return above"),
        };
        match snapshot {
            SessionSnapshotLoad::Full {
                reason,
                messages,
                cursor,
                cursor_replace_from,
            } => Ok(SessionSnapshotEnvelope::Full {
                reason,
                messages,
                source_dependencies: if provider == "codex" {
                    cursor
                        .as_deref()
                        .map(codex::snapshot_cursor_source_dependencies)
                        .transpose()?
                        .flatten()
                } else {
                    None
                },
                cursor,
                cursor_replace_from,
            }),
            SessionSnapshotLoad::Unchanged { cursor } => {
                let source_dependencies = if provider == "codex" {
                    codex::snapshot_cursor_source_dependencies(&cursor)?
                } else {
                    None
                };
                Ok(SessionSnapshotEnvelope::Unchanged {
                    cursor,
                    source_dependencies,
                })
            }
            SessionSnapshotLoad::Replace {
                replace_from,
                messages,
                cursor,
                cursor_replace_from,
            } => Ok(SessionSnapshotEnvelope::Replace {
                replace_from,
                messages,
                source_dependencies: if provider == "codex" {
                    codex::snapshot_cursor_source_dependencies(&cursor)?
                } else {
                    None
                },
                cursor,
                cursor_replace_from,
            }),
        }
    });

    match result {
        Ok(snapshot) => emit_json(args, &snapshot),
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

pub fn run_hermes_backup_sources(args: &[String]) -> i32 {
    match hermes::backup_sources() {
        Ok(sources) => emit_json(
            args,
            &serde_json::json!({
                "schemaVersion": 1,
                "kind": "hermes-backup-sources",
                "provider": "hermes",
                "sources": sources,
            }),
        ),
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

fn canonical_backup_root(raw: &str) -> Result<PathBuf, String> {
    let root = PathBuf::from(raw);
    if !root.is_absolute() {
        return Err("Backup payload root must be absolute".to_string());
    }
    let metadata = std::fs::symlink_metadata(&root)
        .map_err(|error| format!("Cannot inspect backup payload root: {error}"))?;
    if !metadata.is_dir() || is_symlink_or_reparse(&metadata) {
        return Err("Backup payload root must be a regular non-symlink directory".to_string());
    }
    root.canonicalize()
        .map_err(|error| format!("Cannot resolve backup payload root: {error}"))
}

fn safe_backup_relative_path(raw: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(raw);
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("Backup session path must be a safe relative path".to_string());
    }
    Ok(path)
}

/// Resolve one payload-relative carrier and independently reject every symlink
/// component. ccmsg verifies the manifest first; this second boundary prevents
/// a malformed direct invocation from turning the offline command into an
/// arbitrary host-file reader.
fn confined_backup_file(root: &Path, raw_relative: &str) -> Result<PathBuf, String> {
    let relative = safe_backup_relative_path(raw_relative)?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return Err("Backup session path must be a safe relative path".to_string());
        };
        current.push(part);
        let metadata = std::fs::symlink_metadata(&current)
            .map_err(|error| format!("Cannot inspect backup session path: {error}"))?;
        if is_symlink_or_reparse(&metadata) {
            return Err("Backup session path contains a symlink".to_string());
        }
    }
    let canonical = current
        .canonicalize()
        .map_err(|error| format!("Cannot resolve backup session path: {error}"))?;
    if !canonical.starts_with(root) || !canonical.is_file() {
        return Err("Backup session path is outside the payload or is not a file".to_string());
    }
    Ok(canonical)
}

fn offline_session(
    session: ClaudeSession,
    project_path: Option<String>,
    is_archived: bool,
) -> SessionWithProjectPath {
    SessionWithProjectPath {
        session,
        project_path,
        is_hidden: false,
        is_orphan: false,
        is_archived,
        is_pinned: false,
        is_teleported: false,
        is_imported: false,
        imported_from: None,
        remote_session_id: None,
    }
}

fn logical_backup_path(root: &Path, path: &Path) -> Option<String> {
    path.strip_prefix(root)
        .ok()
        .map(|relative| relative.to_string_lossy().replace('\\', "/"))
}

fn hermes_backup_database_path(logical: &str) -> bool {
    let parts: Vec<_> = logical.split('/').collect();
    match parts.as_slice() {
        ["default", "state.db"] => true,
        ["profiles", profile, "state.db"] => hermes_backup_profile_segment(profile),
        _ => false,
    }
}

fn hermes_backup_profile_segment(profile: &str) -> bool {
    let Ok(decoded) = urlencoding::decode(profile) else {
        return false;
    };
    !decoded.is_empty()
        && decoded != "."
        && decoded != ".."
        && !decoded.contains(['/', '\\', '\0'])
        && urlencoding::encode(&decoded) == profile
}

fn hermes_backup_databases(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut databases = Vec::new();
    let mut identities = HashSet::new();
    for entry in WalkDir::new(root).follow_links(false).min_depth(1) {
        let entry = entry.map_err(|e| format!("Cannot walk Hermes backup payload: {e}"))?;
        let metadata = std::fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
        if is_symlink_or_reparse(&metadata) {
            return Err(
                "Hermes backup payload contains a symbolic link or reparse point".to_string(),
            );
        }
        let logical =
            logical_backup_path(root, entry.path()).ok_or("Hermes backup path escaped its root")?;
        if metadata.is_dir() {
            let parts: Vec<_> = logical.split('/').collect();
            if !matches!(parts.as_slice(), ["default" | "profiles"])
                && !matches!(parts.as_slice(), ["profiles", profile] if hermes_backup_profile_segment(profile))
            {
                return Err(format!("Unsupported Hermes backup directory: {logical}"));
            }
        } else if metadata.is_file() && hermes_backup_database_path(&logical) {
            let path = confined_backup_file(root, &logical)?;
            let identity = if cfg!(windows) {
                path.to_string_lossy().replace('\\', "/").to_lowercase()
            } else {
                path.to_string_lossy().to_string()
            };
            if !identities.insert(identity) {
                return Err("Hermes backup payload contains aliased databases".to_string());
            }
            databases.push(path);
        } else {
            return Err(format!(
                "Unsupported Hermes backup file or sidecar: {logical}"
            ));
        }
    }
    databases.sort();
    Ok(databases)
}

fn list_hermes_backup_sessions(root: &Path) -> Result<Vec<SessionWithProjectPath>, String> {
    let mut sessions = Vec::new();
    for database in hermes_backup_databases(root)? {
        for listed in hermes::load_offline_sessions(&database)? {
            let mut row =
                offline_session(listed.session, Some(listed.project_path), listed.archived);
            row.is_hidden = listed.hidden;
            row.is_pinned = listed.pinned;
            sessions.push(row);
        }
    }
    sessions.sort_by(|a, b| {
        b.session
            .last_message_time
            .cmp(&a.session.last_message_time)
            .then(a.session.file_path.cmp(&b.session.file_path))
    });
    Ok(sessions)
}

fn is_json_or_jsonl(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|extension| extension == "json" || extension == "jsonl")
}

#[derive(serde::Serialize)]
struct BackupCarrierOmission {
    path: String,
    reason: &'static str,
}

#[derive(serde::Serialize)]
struct BackupInventory {
    schema_version: u32,
    sessions: Vec<SessionWithProjectPath>,
    omissions: Vec<BackupCarrierOmission>,
}

#[cfg(test)]
fn list_backup_sessions(
    provider: &str,
    root: &Path,
) -> Result<Vec<SessionWithProjectPath>, String> {
    Ok(list_backup_inventory(provider, root, false)?.sessions)
}

// Provider-owned carrier names are deliberately case-sensitive: accepting a
// differently cased suffix would admit files the provider never writes.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn list_backup_inventory(
    provider: &str,
    root: &Path,
    include_coverage: bool,
) -> Result<BackupInventory, String> {
    if include_coverage && provider != "claude" {
        return Err("--include-coverage requires the Claude backup provider".to_string());
    }
    if provider == "hermes" {
        inspect_path_without_aliases(root)?;
        return Ok(BackupInventory {
            schema_version: 1,
            sessions: list_hermes_backup_sessions(root)?,
            omissions: Vec::new(),
        });
    }
    if !matches!(provider, "claude" | "codex" | "copilot") {
        return Err(format!("Unsupported backup provider: {provider}"));
    }
    let mut sessions = Vec::new();
    let mut omissions = Vec::new();
    for entry in WalkDir::new(root).follow_links(false).min_depth(1) {
        let entry = entry.map_err(|error| format!("Cannot walk backup payload: {error}"))?;
        if entry.file_type().is_symlink() {
            return Err(format!(
                "Backup payload contains a symlink: {}",
                entry.path().display()
            ));
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let Some(logical) = logical_backup_path(root, entry.path()) else {
            continue;
        };
        let parts = logical.split('/').collect::<Vec<_>>();
        match provider {
            "claude"
                if entry.path().extension().and_then(|value| value.to_str()) == Some("jsonl") =>
            {
                if let Some((session, project_path)) =
                    crate::commands::session::load_offline_session_metadata(entry.path())
                {
                    sessions.push(offline_session(session, project_path, false));
                } else if include_coverage {
                    let subagent = matches!(parts.as_slice(), [_, _, "subagents", name] if name.starts_with("agent-"));
                    let reason = if subagent || parts.len() == 2 {
                        crate::commands::session::offline_backup_exclusion(entry.path(), subagent)
                    } else {
                        None
                    };
                    omissions.push(BackupCarrierOmission {
                        path: logical,
                        reason: reason.unwrap_or("unresolved"),
                    });
                }
            }
            "codex"
                if (logical.starts_with("active/") || logical.starts_with("archived/"))
                    && (logical.ends_with(".jsonl") || logical.ends_with(".jsonl.zst")) =>
            {
                if let Ok((session, project_path)) =
                    codex::load_offline_session_metadata(entry.path())
                {
                    sessions.push(offline_session(
                        session,
                        project_path,
                        logical.starts_with("archived/"),
                    ));
                }
            }
            "copilot"
                if parts.len() == 4
                    && parts[0] == "cli"
                    && parts[1] == "session-state"
                    && parts[3] == "events.jsonl" =>
            {
                if let Ok((session, project_path)) =
                    copilot_cli::load_offline_session_metadata(entry.path())
                {
                    sessions.push(offline_session(session, project_path, false));
                }
            }
            "copilot"
                if parts.len() >= 5 && parts[0] == "vscode" && is_json_or_jsonl(entry.path()) =>
            {
                let flavor = parts[1];
                let (project_name, project_path) = if parts[2] == "workspaces"
                    && parts.len() == 6
                    && parts[4] == "chatSessions"
                {
                    let workspace = root
                        .join("vscode")
                        .join(flavor)
                        .join("workspaces")
                        .join(parts[3]);
                    let actual =
                        vscode::read_offline_workspace_folder(&workspace.join("workspace.json"));
                    let name = actual
                        .as_deref()
                        .and_then(|value| Path::new(value).file_name())
                        .map(|value| value.to_string_lossy().to_string())
                        .unwrap_or_else(|| format!("{} workspace {}", flavor, parts[3]));
                    (
                        name,
                        actual.or_else(|| {
                            Some(format!("backup://copilot/{flavor}/workspace/{}", parts[3]))
                        }),
                    )
                } else if parts[2] == "global"
                    && parts.len() == 5
                    && (parts[3] == "emptyWindowChatSessions" || parts[3] == "legacy-no-workspace")
                {
                    (
                        format!("{flavor} empty window"),
                        Some(format!("backup://copilot/{flavor}/empty-window")),
                    )
                } else {
                    continue;
                };
                if let Some(session) =
                    vscode::load_offline_session_metadata(entry.path(), &project_name)
                {
                    sessions.push(offline_session(session, project_path, false));
                }
            }
            "claude" | "codex" | "copilot" => {}
            _ => unreachable!("provider validated before walking the payload"),
        }
    }
    sessions.sort_by(|left, right| {
        right
            .session
            .last_message_time
            .cmp(&left.session.last_message_time)
    });
    omissions.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(BackupInventory {
        schema_version: 1,
        sessions,
        omissions,
    })
}

/// List only carriers beneath one explicit ccmsg backup payload. No provider
/// discovery, live index, native title database, or metadata cache participates.
pub fn run_list_backup_sessions(args: &[String]) -> i32 {
    let Some(raw_root) = extract_flag_value(args, "--list-backup-sessions") else {
        eprintln!("{BACKUP_LIST_USAGE}");
        return 2;
    };
    let provider = extract_flag_value(args, "--provider").unwrap_or_else(|| "claude".to_string());
    let include_coverage = args.iter().any(|arg| arg == "--include-coverage");
    let result = (|| {
        if provider == "hermes" {
            inspect_path_without_aliases(Path::new(&raw_root))?;
        }
        let root = canonical_backup_root(&raw_root)?;
        list_backup_inventory(&provider, &root, include_coverage)
    })();
    match result {
        Ok(inventory) if include_coverage => emit_json(args, &inventory),
        Ok(inventory) => emit_json(args, &inventory.sessions),
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

/// Dump one payload-relative carrier through the same normalization functions
/// as live mode, after an independent confinement check.
pub fn run_dump_backup_session(args: &[String]) -> i32 {
    let Some(relative) = extract_flag_value(args, "--dump-backup-session") else {
        eprintln!("{BACKUP_DUMP_USAGE}");
        return 2;
    };
    let Some(raw_root) = extract_flag_value(args, "--backup-root") else {
        eprintln!("{BACKUP_DUMP_USAGE}");
        return 2;
    };
    let provider = extract_flag_value(args, "--provider").unwrap_or_else(|| "claude".to_string());
    let hermes_id =
        extract_flag_value(args, "--backup-session-id").filter(|id| !id.trim().is_empty());
    if provider == "hermes" && hermes_id.is_none() {
        eprintln!("{BACKUP_DUMP_USAGE}");
        return 2;
    }
    let result = (|| {
        if provider == "hermes" {
            inspect_path_without_aliases(Path::new(&raw_root))?;
        }
        let root = canonical_backup_root(&raw_root)?;
        let path = confined_backup_file(&root, &relative)?;
        let messages = match provider.as_str() {
            "claude" => {
                crate::commands::session::load_session_messages_sync(&path.to_string_lossy())
            }
            "codex" => codex::load_offline_messages(&path),
            "copilot"
                if relative
                    .replace('\\', "/")
                    .starts_with("cli/session-state/") =>
            {
                copilot_cli::load_offline_messages(&path)
            }
            "copilot" => vscode::load_offline_messages(&path),
            "hermes" => {
                if !hermes_backup_databases(&root)?.contains(&path) {
                    return Err(
                        "Hermes backup database is outside the supported layout".to_string()
                    );
                }
                hermes::load_offline_messages(
                    &path,
                    hermes_id
                        .as_deref()
                        .ok_or("Hermes backup requires a native session ID")?,
                )
            }
            _ => Err(format!("Unsupported backup provider: {provider}")),
        }?;
        Ok(finalize_loaded_messages(messages))
    })();
    match result {
        Ok(messages) => emit_json(args, &messages),
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

const LIST_USAGE: &str = "Usage: --list-sessions [--provider <name>] [--project <path>] [--format json] [--output <file>]\n\n\
List a provider's sessions as JSON (Vec<ClaudeSession> with summary/title,\n\
timestamps, message_count, ids). With --project <path> only that project's\n\
sessions are listed (path is the provider storage dir, e.g. a folder under\n\
~/.claude/projects); otherwise sessions across all of the provider's projects\n\
are returned. Each session is also stamped with `project_path` (the decoded\n\
project directory) when known. --provider defaults to 'claude'.\n\
Use --list-sessions --provider codex --indexed-ids-only for checkpointed UUID candidates.";

const METADATA_USAGE: &str = "Usage: --session-metadata <session-id|session-path> [--provider <name>] [--format json] [--output <file>]\n\n\
Return one authoritative session-listing row, or null when the session is no\n\
longer listed. An absolute Codex rollout or Copilot carrier path is loaded\n\
directly without a provider-wide scan. --provider defaults to 'claude'.";

const SUBAGENT_LIST_USAGE: &str = "Usage: --list-session-subagents <session-id|session-path> --provider <claude|codex> [--format json] [--output <file>]\n\n\
Return structurally discovered child transcript relations for one parent session.\n\
Claude regular children include `spawned_at` only when their sibling meta file's\n\
tool id uniquely matches a parent Agent/Task call. Codex requires a canonical\n\
native session id and returns the current provider-authenticated descendant graph.\n\
Child transcript content is not returned or merged.";

/// Handle the read-only provider child-relation command.
pub fn run_list_session_subagents(args: &[String]) -> i32 {
    let Some(selector) = extract_flag_value(args, "--list-session-subagents") else {
        eprintln!("{SUBAGENT_LIST_USAGE}");
        return 2;
    };
    let provider = extract_flag_value(args, "--provider").unwrap_or_else(|| "claude".to_string());
    let format = extract_flag_value(args, "--format").unwrap_or_else(|| "json".to_string());
    if !matches!(provider.as_str(), "claude" | "codex") || format != "json" {
        eprintln!("{SUBAGENT_LIST_USAGE}");
        return 2;
    }

    let result = if provider == "codex" {
        codex::load_session_subagent_relations(&selector).and_then(|relations| {
            serde_json::to_value(relations).map_err(|error| error.to_string())
        })
    } else {
        block_on(async {
            let session_path = resolve_session_path("claude", &selector).await?;
            crate::commands::session::get_session_subagents(session_path).await
        })
        .and_then(|relations| serde_json::to_value(relations).map_err(|error| error.to_string()))
    };
    match result {
        Ok(relations) => emit_json(args, &relations),
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

/// Claude Code's VS Code archive marker retains the historical field name
/// `hiddenSessionIds`. Read it live for both the current `is_archived` and the
/// legacy `is_hidden` wire marker; transcript fingerprints cannot track changes
/// to independently stored editor state.
///
/// The store is `<user-data>/globalStorage/state.vscdb` (an `SQLite` DB with one
/// `ItemTable(key, value)`); the extension's blob lives under key
/// `Anthropic.claude-code`. The list is global (keyed by session id, not path),
/// so we union it across every installed editor flavor. Best-effort throughout:
/// a missing / locked / renamed store contributes nothing rather than failing
/// the listing — so detection degrades to "show everything", never an error.
const CLAUDE_VSCODE_STATE_KEY: &str = "Anthropic.claude-code";

/// `state.vscdb` paths for every installed editor flavor that can host the
/// Claude Code extension (stock VS Code, its insiders/OSS builds, and the forks).
fn claude_global_state_dbs() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    const FLAVORS: [&str; 6] = [
        "Code",
        "Code - Insiders",
        "VSCodium",
        "VSCodium - Insiders",
        "Cursor",
        "Windsurf",
    ];
    #[cfg(target_os = "windows")]
    let base = home.join("AppData/Roaming");
    #[cfg(target_os = "macos")]
    let base = home.join("Library/Application Support");
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let base = home.join(".config");

    FLAVORS
        .iter()
        .map(|flavor| {
            base.join(flavor)
                .join("User")
                .join("globalStorage")
                .join("state.vscdb")
        })
        .filter(|db| db.is_file())
        .collect()
}

/// Read the `hiddenSessionIds` array from one `state.vscdb`. Returns `None` on
/// any failure (locked/absent DB, missing key, non-JSON value) — best-effort.
fn read_hidden_ids(db: &Path) -> Option<Vec<String>> {
    // Read-only, like the other providers' `state.vscdb` reads; a WAL DB open by
    // a running editor still permits concurrent readers.
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let value: String = conn
        .query_row(
            "SELECT value FROM ItemTable WHERE key = ?1",
            [CLAUDE_VSCODE_STATE_KEY],
            |row| row.get(0),
        )
        .ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&value).ok()?;
    let ids = parsed.get("hiddenSessionIds")?.as_array()?;
    Some(
        ids.iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
    )
}

/// The union of Claude VS Code archived session ids across every
/// installed editor flavor. Empty when nothing is installed or readable.
fn claude_hidden_session_ids() -> HashSet<String> {
    let mut hidden = HashSet::new();
    for db in claude_global_state_dbs() {
        if let Some(ids) = read_hidden_ids(&db) {
            hidden.extend(ids);
        }
    }
    hidden
}

const HIDE_USAGE: &str =
    "Usage: --hide-session <session-id> [--provider claude] [--format json] [--output <file>]\n\n\
Apply Claude Code's reversible VS Code archive state by appending <session-id>\n\
to hiddenSessionIds in each installed Claude extension state store. The session\n\
transcript remains on disk. Only the claude provider is supported.";

#[derive(Debug, serde::Serialize)]
struct HideSessionOutcome {
    session_id: String,
    hidden: bool,
    stores_updated: usize,
    stores_already_hidden: usize,
    stores_unavailable: usize,
}

/// Add one id to a single editor store. `Ok(Some(true))` means the row was
/// updated, `Ok(Some(false))` means it already contained the id, and `Ok(None)`
/// means that editor has no Claude extension state. Malformed or locked Claude
/// stores are errors to the caller, which can continue with the other flavors.
fn hide_session_in_db(db: &Path, session_id: &str) -> Result<Option<bool>, String> {
    set_claude_archive_in_db(db, session_id, true, 0, |_| Ok(()))
}

const CLAUDE_UNARCHIVE_GRACE_MS: i64 = 14 * 24 * 60 * 60 * 1000;

fn update_claude_archive_state(
    state: &mut serde_json::Map<String, serde_json::Value>,
    session_id: &str,
    archived: bool,
    now_ms: i64,
) -> Result<bool, String> {
    let had_ids = state.contains_key("hiddenSessionIds");
    let ids = state
        .entry("hiddenSessionIds")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| "hiddenSessionIds is not an array".to_string())?;
    if ids.iter().any(|id| !id.is_string()) {
        return Err("hiddenSessionIds contains a non-string session id".to_string());
    }
    if archived {
        if ids.iter().any(|id| id.as_str() == Some(session_id)) {
            return Ok(false);
        }
        ids.push(serde_json::Value::String(session_id.to_string()));
        return Ok(true);
    }

    let original_count = ids.len();
    ids.retain(|id| id.as_str() != Some(session_id));
    let ids_changed = !had_ids || ids.len() != original_count;
    // Native unarchive refreshes this grace even for an already active id;
    // removing only the marker lets the inactivity sweep archive it again.
    let previous_grace = state.get("sessionUnarchivedAt");
    let mut grace = match previous_grace {
        Some(value) => value
            .as_object()
            .ok_or_else(|| "sessionUnarchivedAt is not an object".to_string())?
            .clone(),
        None => serde_json::Map::new(),
    };
    if grace.values().any(|value| value.as_f64().is_none()) {
        return Err("sessionUnarchivedAt contains a non-numeric timestamp".to_string());
    }
    grace.insert(
        session_id.to_string(),
        serde_json::Value::Number(now_ms.into()),
    );
    let cutoff = (now_ms - CLAUDE_UNARCHIVE_GRACE_MS) as f64;
    grace.retain(|_, value| value.as_f64().is_some_and(|timestamp| timestamp > cutoff));
    let grace = serde_json::Value::Object(grace);
    let grace_changed = previous_grace != Some(&grace);
    state.insert("sessionUnarchivedAt".to_string(), grace);
    Ok(ids_changed || grace_changed)
}

fn set_claude_archive_in_db(
    db: &Path,
    session_id: &str,
    archived: bool,
    now_ms: i64,
    ensure_stopped: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<Option<bool>, String> {
    let mut conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(2))
        .map_err(|e| e.to_string())?;
    // Reserve the writer before reading so another extension-state update cannot
    // land between our read and write and be lost by the JSON-object replacement.
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let value: String = match tx.query_row(
        "SELECT value FROM ItemTable WHERE key = ?1",
        [CLAUDE_VSCODE_STATE_KEY],
        |row| row.get(0),
    ) {
        Ok(value) => value,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let mut parsed: serde_json::Value = serde_json::from_str(&value).map_err(|e| e.to_string())?;
    let state = parsed
        .as_object_mut()
        .ok_or_else(|| "Claude extension state is not a JSON object".to_string())?;
    if !update_claude_archive_state(state, session_id, archived, now_ms)? {
        return Ok(Some(false));
    }
    ensure_stopped(db)?;
    let updated = serde_json::to_string(&parsed).map_err(|e| e.to_string())?;
    tx.execute(
        "UPDATE ItemTable SET value = ?1 WHERE key = ?2",
        (&updated, CLAUDE_VSCODE_STATE_KEY),
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Some(true))
}

#[derive(Debug, serde::Serialize)]
struct ClaudeArchiveOutcome {
    session_id: String,
    archived: bool,
    stores_updated: usize,
    stores_unchanged: usize,
    stores_unavailable: usize,
}

fn set_claude_session_archived(
    session_id: &str,
    archived: bool,
    dbs: Vec<PathBuf>,
    now_ms: i64,
    ensure_stopped: impl Fn(&Path) -> Result<(), String>,
) -> Result<ClaudeArchiveOutcome, String> {
    let mut outcome = ClaudeArchiveOutcome {
        session_id: session_id.to_string(),
        archived,
        stores_updated: 0,
        stores_unchanged: 0,
        stores_unavailable: 0,
    };
    for db in dbs {
        match set_claude_archive_in_db(&db, session_id, archived, now_ms, &ensure_stopped) {
            Ok(Some(true)) => outcome.stores_updated += 1,
            Ok(Some(false)) => outcome.stores_unchanged += 1,
            Ok(None) => {}
            Err(_) => outcome.stores_unavailable += 1,
        }
    }
    if outcome.stores_updated + outcome.stores_unchanged == 0 {
        return Err(format!(
            "No writable Claude VS Code extension state store was found ({} unavailable). Exit every owning editor completely and ensure its Claude extension state is valid, then try again.",
            outcome.stores_unavailable,
        ));
    }
    Ok(outcome)
}

fn hide_claude_session(session_id: &str, dbs: Vec<PathBuf>) -> Result<HideSessionOutcome, String> {
    let mut outcome = HideSessionOutcome {
        session_id: session_id.to_string(),
        hidden: true,
        stores_updated: 0,
        stores_already_hidden: 0,
        stores_unavailable: 0,
    };
    for db in dbs {
        match hide_session_in_db(&db, session_id) {
            Ok(Some(true)) => outcome.stores_updated += 1,
            Ok(Some(false)) => outcome.stores_already_hidden += 1,
            Ok(None) => {}
            Err(_) => outcome.stores_unavailable += 1,
        }
    }
    if outcome.stores_updated + outcome.stores_already_hidden == 0 {
        return Err(
            "No writable Claude VS Code extension state store was found. Open Claude Code in VS Code, then try again."
                .to_string(),
        );
    }
    Ok(outcome)
}

/// Handle the legacy Claude archive alias. This intentionally updates the
/// same private VS Code global-state field as the extension; it never removes a
/// transcript file. Every readable editor flavor is updated so the union used
/// by `--list-sessions` cannot leave the row active in another installed editor.
pub fn run_hide_session(args: &[String]) -> i32 {
    let Some(session_id) = extract_flag_value(args, "--hide-session") else {
        eprintln!("{HIDE_USAGE}");
        return 2;
    };
    if session_id.trim().is_empty() {
        eprintln!("{HIDE_USAGE}");
        return 2;
    }
    let format = extract_flag_value(args, "--format").unwrap_or_else(|| "json".to_string());
    if format != "json" {
        eprintln!("Unsupported --format '{format}' (only 'json' is supported)");
        return 2;
    }
    let provider = extract_flag_value(args, "--provider").unwrap_or_else(|| "claude".to_string());
    if provider != "claude" {
        eprintln!("--hide-session supports only the claude provider (got '{provider}')");
        return 2;
    }
    match hide_claude_session(&session_id, claude_global_state_dbs()) {
        Ok(outcome) => emit_json(args, &outcome),
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

// ── Copilot (VS Code) session lifecycle: `orphan` and `archived` ─────────────
//
// VS Code Copilot Chat writes each session to either
// `workspaceStorage/<hash>/chatSessions/<id>.jsonl` or
// `globalStorage/emptyWindowChatSessions/<id>.jsonl`, and tracks two independent
// states in the owning workspace/global `state.vscdb`:
//   • `chat.ChatSessionStore.index` — the recent-session list, hard-capped at 50
//     (VS Code's `trimEntries`). When a workspace exceeds 50, the oldest by
//     recency are dropped *from the index only* (the file stays). So a listed
//     session whose id is absent from this index has aged out of the visible
//     list — we mark it **orphan**.
//   • `agentSessions.state.cache` — an *uncapped* array of session-state entries.
//     `archived:true` on a `vscode-chat-session://local/<base64-id>` resource is
//     an explicit, reversible hide (the file is kept), while `pinned:true` is the
//     independent pinned-list state — we expose both facts.
// A user *delete* removes the file outright, so it never reaches this listing and
// needs no marker. `archived` takes precedence over `orphan` (an archived session
// is deliberately hidden, not merely aged out), so a session is at most one of the
// two. Both are read live from the owning `state.vscdb`; best-effort — an
// unreadable store just yields neither mark. VS Code surface only.
const COPILOT_CHAT_INDEX_KEY: &str = "chat.ChatSessionStore.index";
const COPILOT_AGENT_STATE_KEY: &str = "agentSessions.state.cache";
const COPILOT_VSCODE_ENTRYPOINT: &str = "copilot-vscode";
const COPILOT_LOCAL_RESOURCE_PREFIX: &str = "vscode-chat-session://local/";

#[derive(Default)]
#[allow(clippy::struct_field_names)]
struct WorkspaceChatState {
    /// Session ids in `chat.ChatSessionStore.index` (VS Code's recent list).
    /// `None` when the index couldn't be read — so orphan is never asserted on a
    /// guess (a missing index means "unknown", not "everything orphaned").
    index_ids: Option<HashSet<String>>,
    /// Session ids marked `archived:true` in `agentSessions.state.cache`.
    archived_ids: HashSet<String>,
    /// Session ids marked `pinned:true` in `agentSessions.state.cache`.
    pinned_ids: HashSet<String>,
}

/// The owning `state.vscdb` for a Copilot VS Code session, derived from either
/// `…/workspaceStorage/<hash>/chatSessions/<id>.jsonl` or
/// `…/globalStorage/emptyWindowChatSessions/<id>.jsonl`. `None` if the shape
/// doesn't match or the database is absent.
fn copilot_workspace_state_db(file_path: &str) -> Option<PathBuf> {
    let sessions = Path::new(file_path).parent()?;
    let db = match sessions.file_name()?.to_str()? {
        "chatSessions" | "emptyWindowChatSessions" => sessions.parent()?.join("state.vscdb"),
        _ => return None,
    };
    db.is_file().then_some(db)
}

/// Decode a `vscode-chat-session://local/<base64>` resource into its session id
/// (the base64 payload is the plain UUID string). `None` for non-local resources
/// (e.g. `openai-codex://…` agent sessions) or malformed input.
fn decode_local_chat_resource(resource: &str) -> Option<String> {
    let b64 = resource.strip_prefix(COPILOT_LOCAL_RESOURCE_PREFIX)?;
    String::from_utf8(BASE64_STANDARD.decode(b64).ok()?).ok()
}

fn local_chat_resource(session_id: &str) -> String {
    format!(
        "{COPILOT_LOCAL_RESOURCE_PREFIX}{}",
        BASE64_STANDARD.encode(session_id)
    )
}

/// VS Code-family flavor that owns one workspace/global-state database. The
/// database path itself is authoritative even for custom user-data locations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditorFlavor {
    Code,
    CodeInsiders,
    Vscodium,
    VscodiumInsiders,
    Cursor,
    Windsurf,
}

impl EditorFlavor {
    fn label(self) -> &'static str {
        match self {
            Self::Code => "Visual Studio Code",
            Self::CodeInsiders => "Visual Studio Code Insiders",
            Self::Vscodium => "VSCodium",
            Self::VscodiumInsiders => "VSCodium Insiders",
            Self::Cursor => "Cursor",
            Self::Windsurf => "Windsurf",
        }
    }

    #[cfg(target_os = "windows")]
    fn process_name(self) -> &'static str {
        match self {
            Self::Code => "Code.exe",
            Self::CodeInsiders => "Code - Insiders.exe",
            Self::Vscodium => "VSCodium.exe",
            Self::VscodiumInsiders => "VSCodium - Insiders.exe",
            Self::Cursor => "Cursor.exe",
            Self::Windsurf => "Windsurf.exe",
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn process_needles(self) -> &'static [&'static str] {
        match self {
            Self::Code => &[
                "/visual studio code.app/",
                "/usr/share/code/code",
                "/bin/code",
            ],
            Self::CodeInsiders => &[
                "/visual studio code - insiders.app/",
                "/usr/share/code-insiders/code-insiders",
                "/bin/code-insiders",
            ],
            Self::Vscodium => &["/vscodium.app/", "/usr/share/codium/codium", "/bin/codium"],
            Self::VscodiumInsiders => &[
                "/vscodium - insiders.app/",
                "/usr/share/codium-insiders/codium-insiders",
                "/bin/codium-insiders",
            ],
            Self::Cursor => &["/cursor.app/", "/usr/share/cursor/cursor", "/bin/cursor"],
            Self::Windsurf => &[
                "/windsurf.app/",
                "/usr/share/windsurf/windsurf",
                "/bin/windsurf",
            ],
        }
    }
}

fn editor_flavor_for_user_data_root(user: &Path) -> Option<EditorFlavor> {
    match user.parent()?.file_name()?.to_str()? {
        "Code" => Some(EditorFlavor::Code),
        "Code - Insiders" => Some(EditorFlavor::CodeInsiders),
        "VSCodium" => Some(EditorFlavor::Vscodium),
        "VSCodium - Insiders" => Some(EditorFlavor::VscodiumInsiders),
        "Cursor" => Some(EditorFlavor::Cursor),
        "Windsurf" => Some(EditorFlavor::Windsurf),
        _ => None,
    }
}

fn known_editor_user_data_roots() -> Vec<(PathBuf, EditorFlavor)> {
    crate::providers::vscode::get_base_paths()
        .into_iter()
        .filter_map(|root| {
            let flavor = editor_flavor_for_user_data_root(&root)?;
            Some((root.canonicalize().ok()?, flavor))
        })
        .collect()
}

fn editor_flavor_for_state_db_in(
    db: &Path,
    known_roots: &[(PathBuf, EditorFlavor)],
) -> Option<EditorFlavor> {
    let owner = db.parent()?;
    let user = if owner.file_name()?.to_str()? == "globalStorage" {
        owner.parent()?
    } else {
        let workspace_storage = owner.parent()?;
        if workspace_storage.file_name()?.to_str()? != "workspaceStorage" {
            return None;
        }
        workspace_storage.parent()?
    };
    if user.file_name()?.to_str()? != "User" {
        return None;
    }
    if let Some(flavor) = editor_flavor_for_user_data_root(user) {
        return Some(flavor);
    }

    let canonical_user = user.canonicalize().ok()?;
    known_roots
        .iter()
        .find_map(|(root, flavor)| (root == &canonical_user).then_some(*flavor))
}

fn editor_flavor_for_state_db(db: &Path) -> Option<EditorFlavor> {
    editor_flavor_for_state_db_in(db, &known_editor_user_data_roots())
}

/// External edits to VS Code workspace state can be overwritten by the editor's
/// in-memory cache on its next save. Refuse unless the owning flavor is stopped;
/// an inability to inspect processes is also a refusal, never silent best effort.
fn ensure_editor_stopped(db: &Path) -> Result<(), String> {
    let flavor = editor_flavor_for_state_db(db).ok_or_else(|| {
        format!(
            "Cannot identify the VS Code flavor that owns {}",
            db.display()
        )
    })?;

    #[cfg(target_os = "windows")]
    let running = {
        let image_filter = format!("IMAGENAME eq {}", flavor.process_name());
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &image_filter, "/FO", "CSV", "/NH"])
            .output()
            .map_err(|e| format!("Failed to inspect running editor processes: {e}"))?;
        if !output.status.success() {
            return Err(
                "Failed to inspect running editor processes; archive state was not changed"
                    .to_string(),
            );
        }
        String::from_utf8_lossy(&output.stdout)
            .to_ascii_lowercase()
            .contains(&flavor.process_name().to_ascii_lowercase())
    };

    #[cfg(not(target_os = "windows"))]
    let running = {
        let output = std::process::Command::new("ps")
            .args(["-A", "-o", "command="])
            .output()
            .map_err(|e| format!("Failed to inspect running editor processes: {e}"))?;
        if !output.status.success() {
            return Err(
                "Failed to inspect running editor processes; archive state was not changed"
                    .to_string(),
            );
        }
        let processes = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
        flavor
            .process_needles()
            .iter()
            .any(|needle| processes.contains(needle))
    };

    if running {
        return Err(format!(
            "{} is running and may overwrite external session-state changes. Exit every {} window completely, then try again.",
            flavor.label(),
            flavor.label()
        ));
    }
    Ok(())
}

#[derive(Debug, serde::Serialize)]
struct CopilotArchiveOutcome {
    session_id: String,
    archived: bool,
    changed: bool,
}

/// Update exactly one local Copilot session entry while preserving the other
/// entries and every field VS Code may have added. Archiving mirrors VS Code's
/// native behavior by marking the session read at the current timestamp.
fn set_copilot_archive_in_db(
    db: &Path,
    session_id: &str,
    archived: bool,
    now_ms: i64,
) -> Result<bool, String> {
    let mut conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(2))
        .map_err(|e| e.to_string())?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let stored: Option<String> = tx
        .query_row(
            "SELECT value FROM ItemTable WHERE key = ?1",
            [COPILOT_AGENT_STATE_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let mut entries = match stored {
        Some(value) => serde_json::from_str::<Vec<serde_json::Value>>(&value)
            .map_err(|e| format!("Invalid {COPILOT_AGENT_STATE_KEY} value: {e}"))?,
        None => Vec::new(),
    };
    let resource = local_chat_resource(session_id);
    let mut changed = false;
    let mut found = false;
    for entry in &mut entries {
        let matches = entry
            .get("resource")
            .and_then(|value| value.as_str())
            .and_then(decode_local_chat_resource)
            .as_deref()
            == Some(session_id);
        if !matches {
            continue;
        }
        found = true;
        let state = entry
            .as_object_mut()
            .ok_or_else(|| "Copilot session state entry is not a JSON object".to_string())?;
        let current_archived = state
            .get("archived")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if current_archived != archived {
            state.insert("archived".to_string(), serde_json::Value::Bool(archived));
            changed = true;
        }
        if archived {
            let previous = state
                .get("read")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            if previous < now_ms {
                state.insert("read".to_string(), serde_json::Value::Number(now_ms.into()));
                changed = true;
            }
        }
        break;
    }
    if !found && archived {
        let mut state = serde_json::Map::new();
        state.insert("resource".to_string(), serde_json::Value::String(resource));
        state.insert("archived".to_string(), serde_json::Value::Bool(archived));
        if archived {
            state.insert("read".to_string(), serde_json::Value::Number(now_ms.into()));
        }
        entries.push(serde_json::Value::Object(state));
        changed = true;
    }
    if changed {
        let updated = serde_json::to_string(&entries).map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO ItemTable(key, value) VALUES (?1, ?2)\n\
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (COPILOT_AGENT_STATE_KEY, &updated),
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(changed)
}

const SESSION_ARCHIVE_USAGE: &str =
    "Usage: --archive-session <selector> | --unarchive-session <selector> --provider <claude|copilot> [--format json] [--output <file>]\n\n\
Claude requires an exact native session id; Copilot requires the owning local\n\
chatSessions or emptyWindowChatSessions JSONL path. Each owning editor must be\n\
fully stopped so it cannot overwrite the external archive state change.";

/// Dispatch archive/unarchive by provider. Copilot keeps its exact owning-path
/// selector; Claude's global state is keyed by the exact native session id.
pub fn run_set_session_archived(args: &[String], archived: bool) -> i32 {
    let flag = if archived {
        "--archive-session"
    } else {
        "--unarchive-session"
    };
    let Some(session_path) = extract_flag_value(args, flag) else {
        eprintln!("{SESSION_ARCHIVE_USAGE}");
        return 2;
    };
    let provider = extract_flag_value(args, "--provider").unwrap_or_else(|| "copilot".to_string());
    if provider != "copilot" && provider != "claude" {
        eprintln!("{flag} supports only the claude and copilot providers (got '{provider}')");
        return 2;
    }
    let format = extract_flag_value(args, "--format").unwrap_or_else(|| "json".to_string());
    if format != "json" {
        eprintln!("Unsupported --format '{format}' (only 'json' is supported)");
        return 2;
    }
    if provider == "claude" {
        if session_path.is_empty()
            || !session_path
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            eprintln!("Claude archive commands require an exact native session id, not a path or prefix lookup");
            return 2;
        }
        return match set_claude_session_archived(
            &session_path,
            archived,
            claude_global_state_dbs(),
            Utc::now().timestamp_millis(),
            ensure_editor_stopped,
        ) {
            Ok(outcome) => emit_json(args, &outcome),
            Err(error) => {
                eprintln!("Failed to update Claude session archive state: {error}");
                1
            }
        };
    }
    let path = Path::new(&session_path);
    let Some(db) = copilot_workspace_state_db(&session_path) else {
        eprintln!("The selected session is not a managed Copilot VS Code chat file with an owning state.vscdb");
        return 1;
    };
    let Some(session_id) = path.file_stem().and_then(|stem| stem.to_str()) else {
        eprintln!("The selected Copilot session path has no valid session id");
        return 1;
    };
    if let Err(error) = ensure_editor_stopped(&db) {
        eprintln!("{error}");
        return 1;
    }
    let now_ms = Utc::now().timestamp_millis();
    match set_copilot_archive_in_db(&db, session_id, archived, now_ms) {
        Ok(changed) => emit_json(
            args,
            &CopilotArchiveOutcome {
                session_id: session_id.to_string(),
                archived,
                changed,
            },
        ),
        Err(error) => {
            eprintln!("Failed to update Copilot session archive state: {error}");
            1
        }
    }
}

/// Read a Copilot VS Code store's chat state (recent-list, archived, and pinned
/// ids) from its workspace/global `state.vscdb`. Best-effort per key — a
/// missing/locked db or key just yields the empty/`None` default.
fn read_workspace_chat_state(db: &Path) -> WorkspaceChatState {
    let mut state = WorkspaceChatState::default();
    let Ok(conn) = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return state;
    };
    let read_value = |key: &str| -> Option<String> {
        conn.query_row("SELECT value FROM ItemTable WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .ok()
    };
    if let Some(value) = read_value(COPILOT_CHAT_INDEX_KEY) {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&value) {
            if let Some(entries) = parsed.get("entries").and_then(|e| e.as_object()) {
                state.index_ids = Some(entries.keys().cloned().collect());
            }
        }
    }
    if let Some(value) = read_value(COPILOT_AGENT_STATE_KEY) {
        if let Ok(entries) = serde_json::from_str::<Vec<serde_json::Value>>(&value) {
            for entry in entries {
                let archived =
                    entry.get("archived").and_then(serde_json::Value::as_bool) == Some(true);
                let pinned = entry.get("pinned").and_then(serde_json::Value::as_bool) == Some(true);
                let resource = entry.get("resource").and_then(|r| r.as_str());
                if let Some(id) = resource.and_then(decode_local_chat_resource) {
                    if archived {
                        state.archived_ids.insert(id.clone());
                    }
                    if pinned {
                        state.pinned_ids.insert(id);
                    }
                }
            }
        }
    }
    state
}

/// Classifies Copilot VS Code sessions as `orphan` / `archived` / `pinned`, caching each
/// workspace's `state.vscdb` read so a workspace with many sessions is read once.
struct CopilotClassifier {
    enabled: bool,
    cache: RefCell<HashMap<PathBuf, WorkspaceChatState>>,
}

impl CopilotClassifier {
    fn new(provider: &str) -> Self {
        Self {
            // Only relevant when listing Copilot; every other provider is inert.
            enabled: provider == "copilot",
            cache: RefCell::new(HashMap::new()),
        }
    }

    /// Returns `(is_orphan, is_archived, is_pinned)` for a session — all false
    /// unless it's a Copilot VS Code session with readable workspace state.
    fn classify(&self, session: &ClaudeSession) -> (bool, bool, bool) {
        if !self.enabled || session.entrypoint.as_deref() != Some(COPILOT_VSCODE_ENTRYPOINT) {
            return (false, false, false);
        }
        let Some(db) = copilot_workspace_state_db(&session.file_path) else {
            return (false, false, false);
        };
        let mut cache = self.cache.borrow_mut();
        let state = cache
            .entry(db.clone())
            .or_insert_with(|| read_workspace_chat_state(&db));
        let id = &session.actual_session_id;
        let archived = state.archived_ids.contains(id);
        let pinned = state.pinned_ids.contains(id);
        // Orphan only when the index was read and this id is absent — and not when
        // already archived (archived is the more specific, deliberate state).
        let orphan = !archived
            && state
                .index_ids
                .as_ref()
                .is_some_and(|ids| !ids.contains(id));
        (orphan, archived, pinned)
    }
}

/// A `ClaudeSession` flattened with its decoded project directory. `project_path`
/// is the project's real filesystem path (its original working directory), so a
/// caller can match the cwd against it directly instead of reproducing Claude's
/// lossy storage-folder encoding. Omitted when not known (an explicit
/// `--project` storage path is not resolved back to its decoded form).
#[derive(serde::Serialize)]
#[allow(clippy::struct_excessive_bools)]
struct SessionWithProjectPath {
    #[serde(flatten)]
    session: ClaudeSession,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_path: Option<String>,
    /// Claude's legacy archive wire marker, or Hermes's native hidden flag.
    /// Live Claude editor state is deliberately not cached because it changes
    /// independently of the session carrier's fingerprint.
    is_hidden: bool,
    /// Copilot VS Code only: the session's file is on disk but its id has aged
    /// out of the workspace's 50-entry `chat.ChatSessionStore.index` (VS Code no
    /// longer lists it). `false` for other providers/surfaces. See the classifier.
    is_orphan: bool,
    /// True when the provider reports an archived session. For Copilot VS Code,
    /// this comes from `archived:true` in `agentSessions.state.cache`; for Codex,
    /// it records that the rollout was discovered under `archived_sessions`;
    /// Claude reads membership in the extension's live `hiddenSessionIds`, and
    /// Hermes reports native `archived` or `auto_archived` database state.
    is_archived: bool,
    /// Copilot VS Code `pinned:true` in `agentSessions.state.cache`, or Hermes's
    /// native pinned flag. Independent of archive/orphan state.
    is_pinned: bool,
    /// Claude only: this local session was "teleported" — its conversation was
    /// relocated to a cloud (web) session and the local `.jsonl` emptied to a
    /// single `teleported-from` redirect stub. The normal metadata scan drops it
    /// (0 conversational messages), so it is re-surfaced here (see
    /// `scan_teleport_stubs`). `false` for a normal session and every other
    /// provider.
    is_teleported: bool,
    /// Codex only: this thread appears in Codex's authoritative external-agent
    /// import ledger.
    is_imported: bool,
    /// Codex only: source provider inferred from the ledger's private source
    /// path. The path itself is never emitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    imported_from: Option<String>,
    /// Claude only: the cloud session id a teleported stub points at (its
    /// `remoteSessionId`), so a caller can direct the user to the Web tab. `None`
    /// for a normal session, other providers, or a stub missing the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    remote_session_id: Option<String>,
}

fn wrap_codex_listing(
    listed: codex::CodexSessionListing,
    imports: &HashMap<String, Option<String>>,
) -> SessionWithProjectPath {
    let imported_from = imports
        .get(&listed.session.actual_session_id)
        .cloned()
        .flatten();
    SessionWithProjectPath {
        is_hidden: false,
        is_orphan: false,
        is_archived: listed.is_archived,
        is_pinned: false,
        is_teleported: false,
        is_imported: imports.contains_key(&listed.session.actual_session_id),
        imported_from,
        remote_session_id: None,
        session: listed.session,
        project_path: Some(listed.project_path),
    }
}

fn wrap_session_listing(
    provider: &str,
    session: ClaudeSession,
    project_path: Option<String>,
    hidden: &HashSet<String>,
    copilot: &CopilotClassifier,
    codex_imports: &HashMap<String, Option<String>>,
) -> SessionWithProjectPath {
    let (is_orphan, copilot_archived, copilot_pinned) = copilot.classify(&session);
    let (hermes_hidden, hermes_archived, hermes_pinned) = if provider == "hermes" {
        crate::providers::hermes::lifecycle(&session.file_path).unwrap_or_else(|error| {
            log::warn!("Hermes lifecycle read failed: {error}");
            (false, false, false)
        })
    } else {
        (false, false, false)
    };
    let is_pinned = copilot_pinned || hermes_pinned;
    let claude_archived = provider == "claude" && hidden.contains(&session.actual_session_id);
    let is_archived = copilot_archived
        || hermes_archived
        || claude_archived
        || (provider == "codex" && codex::is_archived_session_path(Path::new(&session.file_path)));
    let is_imported = codex_imports.contains_key(&session.actual_session_id);
    let imported_from = codex_imports
        .get(&session.actual_session_id)
        .cloned()
        .flatten();
    SessionWithProjectPath {
        is_hidden: claude_archived || hermes_hidden,
        is_orphan,
        is_archived,
        is_pinned,
        is_teleported: false,
        is_imported,
        imported_from,
        remote_session_id: None,
        session,
        project_path,
    }
}

/// A teleport redirect stub: a Claude session whose local `.jsonl` was emptied to
/// a single `teleported-from` record when its conversation was relocated to a
/// cloud (web) session. The base's normal metadata scan drops such a file (it has
/// 0 conversational messages), so `--list-sessions` re-surfaces it here — stamped
/// `is_teleported` with the `remote_session_id` it points at — letting a caller
/// mark it (and point the user at the Web tab) instead of the session silently
/// vanishing. Claude-only: teleport is a Claude-cloud feature; no other provider
/// writes such a stub.
const TELEPORT_RECORD_TYPE: &str = "teleported-from";

/// A teleport stub is a single ~100-byte record. Cap candidate files well above
/// that but far below any real session, so a non-listed large/corrupt file is
/// never read (a real session is always already listed and skipped anyway).
const TELEPORT_STUB_MAX_BYTES: u64 = 1024;

#[derive(serde::Deserialize)]
struct TeleportStubRecord {
    #[serde(rename = "type")]
    record_type: String,
    #[serde(rename = "remoteSessionId")]
    remote_session_id: Option<String>,
}

/// If `path` is a teleport stub — its first non-empty line is a `teleported-from`
/// record — return that record's `remoteSessionId` (an inner `None` means the
/// field was absent). An outer `None` means "not a teleport stub". Best-effort:
/// any read/parse failure, or a file larger than a stub, is treated as "not a
/// stub" (a real session is far larger and never reaches here anyway).
#[allow(clippy::option_option)]
fn read_teleport_stub(path: &Path) -> Option<Option<String>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > TELEPORT_STUB_MAX_BYTES {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    let line = content.lines().find(|l| !l.trim().is_empty())?;
    let record: TeleportStubRecord = serde_json::from_str(line).ok()?;
    (record.record_type == TELEPORT_RECORD_TYPE).then_some(record.remote_session_id)
}

/// Build the listing entry for a teleported session. It has no local content, so
/// the fields are synthesized: id from the filename, timestamps from the file
/// mtime, and a placeholder summary (the original title lived in the now-relocated
/// conversation and is not recoverable from the stub). Hidden state still comes
/// from Claude VS Code's authoritative `hiddenSessionIds`, keyed by the filename.
fn synthesize_teleport_session(
    path: &Path,
    remote_session_id: Option<String>,
    project_path: Option<String>,
    hidden: &HashSet<String>,
) -> SessionWithProjectPath {
    let file_path = path.to_string_lossy().to_string();
    let actual_session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown-session")
        .to_string();
    let is_hidden = hidden.contains(&actual_session_id);
    let modified = std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .map(|t| {
            let dt: DateTime<Utc> = t.into();
            dt.to_rfc3339()
        })
        .unwrap_or_else(|| Utc::now().to_rfc3339());
    let project_name = project_path
        .as_deref()
        .and_then(|p| Path::new(p).file_name().and_then(|n| n.to_str()))
        .or_else(|| {
            path.parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
        })
        .unwrap_or("Unknown")
        .to_string();
    SessionWithProjectPath {
        session: ClaudeSession {
            session_id: file_path.clone(),
            actual_session_id,
            file_path,
            project_name,
            message_count: 0,
            first_message_time: modified.clone(),
            last_message_time: modified.clone(),
            last_modified: modified,
            has_tool_use: false,
            has_errors: false,
            // Neutral, direction-correct placeholder: the stub is a redirect
            // pointer to a cloud session (remote→local), not necessarily a session
            // that was "moved to the cloud". No real title survives in the stub.
            summary: Some("(teleported · cloud session)".to_string()),
            title_history: Vec::new(),
            is_renamed: false,
            provider: None,
            storage_type: None,
            entrypoint: None,
            forked_from_id: None,
            subagent_provenance: None,
        },
        project_path,
        is_hidden,
        is_orphan: false,
        is_archived: is_hidden,
        is_pinned: false,
        is_teleported: true,
        is_imported: false,
        imported_from: None,
        remote_session_id,
    }
}

/// Scan one project storage `dir` for teleport stubs not already in `listed` (the
/// file paths of the sessions the normal scan returned — every real session is
/// there, so only dropped/empty files are inspected, and only the tiny ones read).
/// Claude-only; the caller gates on the provider and supplies the same live
/// hidden-id snapshot used to wrap ordinary Claude sessions.
fn scan_teleport_stubs(
    dir: &Path,
    listed: &HashSet<String>,
    project_path: Option<String>,
    hidden: &HashSet<String>,
) -> Vec<SessionWithProjectPath> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if listed.contains(&path.to_string_lossy().to_string()) {
            continue;
        }
        if let Some(remote_session_id) = read_teleport_stub(&path) {
            out.push(synthesize_teleport_session(
                &path,
                remote_session_id,
                project_path.clone(),
                hidden,
            ));
        }
    }
    out
}

/// List sessions for `provider`, optionally limited to one project storage path.
async fn list_sessions(
    provider: &str,
    project: Option<&str>,
) -> Result<Vec<SessionWithProjectPath>, String> {
    // The hidden list is a Claude VS Code concept; read it once per listing and
    // only for the Claude provider (empty set → every session is `is_hidden:false`).
    let hidden = if provider == "claude" {
        claude_hidden_session_ids()
    } else {
        HashSet::new()
    };
    // Copilot VS Code orphan/archive/pin classification (inert for other providers),
    // caching each workspace's state.vscdb read across its sessions. Codex's
    // archived state is cheaper and authoritative: it is the scan-root provenance.
    let copilot = CopilotClassifier::new(provider);
    // Codex's import ledger changes independently of rollout files, so read it
    // once per listing and join by the generated thread id.
    let codex_imports = if provider == "codex" {
        codex::external_agent_imports()
    } else {
        HashMap::new()
    };
    let wrap = |session: ClaudeSession, project_path: Option<String>| {
        wrap_session_listing(
            provider,
            session,
            project_path,
            &hidden,
            &copilot,
            &codex_imports,
        )
    };

    if let Some(path) = project {
        // A non-existent project dir (e.g. no sessions for this cwd) is not an
        // error — it just yields an empty list.
        if !std::path::Path::new(path).exists() {
            return Ok(Vec::new());
        }
        let sessions =
            load_provider_sessions(provider.to_string(), path.to_string(), Some(true)).await?;
        let mut wrapped: Vec<SessionWithProjectPath> = sessions
            .into_iter()
            .map(|session| wrap(session, None))
            .collect();
        // Teleport stubs (Claude only) are dropped by the metadata scan; re-surface
        // any in this storage dir that weren't already listed.
        if provider == "claude" {
            let listed = listed_paths(&wrapped);
            wrapped.extend(scan_teleport_stubs(
                std::path::Path::new(path),
                &listed,
                None,
                &hidden,
            ));
        }
        return Ok(wrapped);
    }

    if provider == "codex" {
        return Ok(codex::load_all_sessions()?
            .into_iter()
            .map(|listed| wrap_codex_listing(listed, &codex_imports))
            .collect());
    }

    let projects =
        scan_all_projects(None, Some(vec![provider.to_string()]), None, None, None).await?;
    let mut all: Vec<SessionWithProjectPath> = Vec::new();
    for proj in projects {
        // Skip a project that fails to load rather than aborting the whole list.
        if let Ok(sessions) =
            load_provider_sessions(provider.to_string(), proj.path.clone(), Some(true)).await
        {
            let wrapped: Vec<SessionWithProjectPath> = sessions
                .into_iter()
                .map(|session| wrap(session, Some(proj.actual_path.clone())))
                .collect();
            // Re-surface this project's teleport stubs (Claude only), scoped to the
            // sessions the normal scan already returned for it.
            if provider == "claude" {
                let listed = listed_paths(&wrapped);
                all.extend(wrapped);
                all.extend(scan_teleport_stubs(
                    std::path::Path::new(&proj.path),
                    &listed,
                    Some(proj.actual_path.clone()),
                    &hidden,
                ));
            } else {
                all.extend(wrapped);
            }
        }
    }
    Ok(all)
}

/// The set of file paths in a wrapped-session list — the "already listed" guard
/// so `scan_teleport_stubs` never re-inspects a real session.
fn listed_paths(wrapped: &[SessionWithProjectPath]) -> HashSet<String> {
    wrapped
        .iter()
        .map(|w| w.session.file_path.clone())
        .collect()
}

fn listed_session_path_matches(row: &SessionWithProjectPath, selector: &str) -> bool {
    if row.session.session_id == selector || row.session.file_path == selector {
        return true;
    }
    let left = Path::new(&row.session.file_path);
    let right = Path::new(selector);
    left.is_absolute()
        && right.is_absolute()
        && left
            .canonicalize()
            .ok()
            .zip(right.canonicalize().ok())
            .is_some_and(|(left, right)| left == right)
}

fn listed_session_file_stem(row: &SessionWithProjectPath) -> Option<&str> {
    Path::new(&row.session.file_path)
        .file_stem()
        .and_then(|value| value.to_str())
}

fn select_session_metadata(
    mut rows: Vec<SessionWithProjectPath>,
    provider: &str,
    selector: &str,
) -> Result<Option<SessionWithProjectPath>, String> {
    if looks_like_session_path(selector) {
        return Ok(rows
            .into_iter()
            .find(|row| listed_session_path_matches(row, selector)));
    }

    let by_stem: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            (listed_session_file_stem(row) == Some(selector) || row.session.session_id == selector)
                .then_some(index)
        })
        .collect();
    let by_id: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| (row.session.actual_session_id == selector).then_some(index))
        .collect();
    let by_prefix: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            (row.session.actual_session_id.starts_with(selector)
                || listed_session_file_stem(row).is_some_and(|value| value.starts_with(selector)))
            .then_some(index)
        })
        .collect();
    let matches = if !by_stem.is_empty() {
        by_stem
    } else if !by_id.is_empty() {
        by_id
    } else {
        by_prefix
    };
    match matches.as_slice() {
        [] => Ok(None),
        [index] => Ok(Some(rows.swap_remove(*index))),
        _ => Err(format!(
            "'{selector}' is ambiguous — {} {provider} sessions match; use the full id or a session path",
            matches.len()
        )),
    }
}

async fn session_metadata(
    provider: &str,
    selector: &str,
) -> Result<Option<SessionWithProjectPath>, String> {
    if provider == "codex" && looks_like_session_path(selector) {
        let imports = codex::external_agent_imports();
        return codex::load_session_metadata_by_path(selector)
            .map(|listed| listed.map(|row| wrap_codex_listing(row, &imports)));
    }
    if provider == "codex" && codex::is_canonical_session_id(selector) {
        let imports = codex::external_agent_imports();
        return codex::load_session_metadata_by_id(selector)
            .map(|listed| listed.map(|row| wrap_codex_listing(row, &imports)));
    }
    if provider == "copilot" && looks_like_session_path(selector) {
        let classifier = CopilotClassifier::new(provider);
        return copilot::load_session_metadata_by_path(selector).map(|listed| {
            listed.map(|row| {
                wrap_session_listing(
                    provider,
                    row.session,
                    Some(row.project_path),
                    &HashSet::new(),
                    &classifier,
                    &HashMap::new(),
                )
            })
        });
    }
    if provider == "copilot" && copilot::is_canonical_session_id(selector) {
        let classifier = CopilotClassifier::new(provider);
        let targeted = copilot::load_session_metadata_by_id(selector)?
            .into_iter()
            .map(|row| {
                wrap_session_listing(
                    provider,
                    row.session,
                    Some(row.project_path),
                    &HashSet::new(),
                    &classifier,
                    &HashMap::new(),
                )
            })
            .collect::<Vec<_>>();
        if !targeted.is_empty() {
            return select_session_metadata(targeted, provider, selector);
        }
    }
    select_session_metadata(list_sessions(provider, None).await?, provider, selector)
}

/// Handle the targeted authoritative session metadata command. Returns one
/// ordinary flattened listing row, or JSON null when no row remains listed.
pub fn run_session_metadata(args: &[String]) -> i32 {
    let Some(selector) = extract_flag_value(args, "--session-metadata") else {
        eprintln!("{METADATA_USAGE}");
        return 2;
    };
    let format = extract_flag_value(args, "--format").unwrap_or_else(|| "json".to_string());
    if format != "json" {
        eprintln!("{METADATA_USAGE}");
        eprintln!("Unsupported --format '{format}' (only 'json' is supported)");
        return 2;
    }
    let provider = extract_flag_value(args, "--provider").unwrap_or_else(|| "claude".to_string());
    match block_on(session_metadata(&provider, &selector)) {
        Ok(row) => emit_json(args, &row),
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

/// Handle the `--list-sessions` CLI flag. Returns the process exit code.
pub fn run_list_sessions(args: &[String]) -> i32 {
    let format = extract_flag_value(args, "--format").unwrap_or_else(|| "json".to_string());
    if format != "json" {
        eprintln!("{LIST_USAGE}");
        eprintln!("Unsupported --format '{format}' (only 'json' is supported)");
        return 2;
    }
    let provider = extract_flag_value(args, "--provider").unwrap_or_else(|| "claude".to_string());
    let project = extract_flag_value(args, "--project");

    let result: Result<Vec<SessionWithProjectPath>, String> =
        block_on(async { list_sessions(&provider, project.as_deref()).await });

    match result {
        Ok(sessions) => emit_json(args, &sessions),
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use serial_test::serial;
    use std::ffi::OsString;
    use tempfile::TempDir;

    struct EnvVarGuard {
        key: &'static str,
        original: Option<OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &Path) -> Self {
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

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn codex_indexed_ids_uses_both_transports_without_writing_provider_state() {
        let profile = crate::profile_paths::TestProfile::new().unwrap();
        std::fs::create_dir_all(profile.path().join(".codex/sessions")).unwrap();
        let output = profile.path().join("result.json");
        let argv = args(&[
            "viewer",
            "--list-sessions",
            "--provider",
            "codex",
            "--indexed-ids-only",
            "--output",
            output.to_str().unwrap(),
        ]);
        assert_eq!(run_indexed_session_query(&argv[..5]), Some(0));
        assert_eq!(run_indexed_session_query(&argv), Some(0));
        let envelope: Value = serde_json::from_slice(&std::fs::read(&output).unwrap()).unwrap();
        assert_eq!(
            envelope,
            json!({"schemaVersion":1,"kind":"indexed-session-ids","provider":"codex","ids":[]})
        );
        assert_eq!(run_indexed_session_query(&argv), Some(1));
        let row_out = profile.path().join("row.json");
        let row = args(&[
            "viewer",
            "--session-source",
            "00000000-0000-4000-8000-000000000000",
            "--provider",
            "codex",
            "--include-project",
            "--require-unique-listed-id",
            "--format",
            "json",
            "--output",
            row_out.to_str().unwrap(),
        ]);
        assert_eq!(run_indexed_session_query(&row[..7]), Some(0));
        assert_eq!(run_indexed_session_query(&row), Some(0));
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(row_out).unwrap()).unwrap(),
            json!({"schemaVersion":1,"kind":"session-source","source":null})
        );
        assert!(!profile
            .path()
            .join(".codex/.claude-code-history-viewer-session-cache.json")
            .exists());
    }

    #[test]
    fn snapshot_envelope_serializes_provider_source_dependencies() {
        let value = serde_json::to_value(SessionSnapshotEnvelope::Unchanged {
            cursor: "cursor".to_string(),
            source_dependencies: Some(vec!["base.jsonl".to_string(), "current.jsonl".to_string()]),
        })
        .unwrap();

        assert_eq!(value["kind"], "unchanged");
        assert_eq!(
            value["sourceDependencies"],
            json!(["base.jsonl", "current.jsonl"])
        );
    }

    fn session(file_path: &Path, id: &str, entrypoint: Option<&str>) -> ClaudeSession {
        ClaudeSession {
            session_id: file_path.to_string_lossy().to_string(),
            actual_session_id: id.to_string(),
            file_path: file_path.to_string_lossy().to_string(),
            project_name: "test-project".to_string(),
            message_count: 2,
            first_message_time: "2026-01-01T00:00:00Z".to_string(),
            last_message_time: "2026-01-01T00:01:00Z".to_string(),
            last_modified: "2026-01-01T00:01:00Z".to_string(),
            has_tool_use: false,
            has_errors: false,
            summary: Some("Test session".to_string()),
            title_history: Vec::new(),
            is_renamed: false,
            provider: None,
            storage_type: None,
            entrypoint: entrypoint.map(str::to_string),
            forked_from_id: None,
            subagent_provenance: None,
        }
    }

    fn create_item_table(db: &Path, values: &[(&str, Value)]) {
        let conn = Connection::open(db).unwrap();
        conn.execute(
            "CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value BLOB)",
            [],
        )
        .unwrap();
        for (key, value) in values {
            conn.execute(
                "INSERT INTO ItemTable(key, value) VALUES (?1, ?2)",
                (key, value.to_string()),
            )
            .unwrap();
        }
    }

    #[test]
    fn capabilities_command_writes_the_headless_contract() {
        let temp = TempDir::new().unwrap();
        let output = temp.path().join("capabilities.json");
        let argv = args(&[
            "viewer",
            "--capabilities",
            "--output",
            output.to_str().unwrap(),
        ]);

        assert_eq!(run_capabilities(&argv), 0);
        let value: Value = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        assert_eq!(value["api_version"], HEADLESS_API_VERSION);
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        let expected_features = vec![
            "claude-backup-carrier-coverage-v1",
            "image-artifacts-v1",
            "codex-final-response-v1",
            "codex-session-subagents-v1",
            "codex-subagent-activity-v1",
            "stable-record-ref-v1",
            "claude-prompt-id-v1",
            "prompt-candidates-v1",
            "prompt-semantics-revision-v1",
            "codex-session-source-v1",
            "codex-session-project-source-v1",
            "codex-indexed-session-ids-v1",
            "supplemental-history-v1",
            "claude-session-archive-v1",
            "hermes-backup-v1",
        ]
        .into_iter()
        .chain(cfg!(windows).then_some("codex-prompt-state-cache-v1"))
        .collect::<Vec<_>>();
        assert_eq!(value["features"], json!(expected_features));
        assert_eq!(
            value["commands"],
            json!([
                "dump-session",
                "dump-session-prompt-candidates",
                "dump-session-snapshot",
                "dump-session-history",
                "dump-session-subagent-activity",
                "dump-backup-session",
                "list-sessions",
                "list-session-subagents",
                "list-backup-sessions",
                "hermes-backup-sources",
                "session-metadata",
                "session-source",
                "hide-session",
                "archive-session",
                "unarchive-session",
                "audit-codex-authorship",
                "capabilities"
            ])
        );
    }

    #[test]
    fn capabilities_prompt_semantics_revision_is_an_explicit_bounded_epoch() {
        let temp = TempDir::new().unwrap();
        let output = temp.path().join("semantics.json");
        assert_eq!(
            run_capabilities(&args(&[
                "viewer",
                "--capabilities",
                "--output",
                output.to_str().unwrap(),
            ])),
            0
        );
        let value: Value = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        let revision = value["prompt_semantics_revision"]
            .as_str()
            .expect("explicit string epoch");
        assert_eq!(revision, "4");
        assert!((1..=9).contains(&revision.len()));
        assert!(revision.as_bytes()[0].is_ascii_digit() && revision.as_bytes()[0] != b'0');
        assert!(revision.bytes().all(|byte| byte.is_ascii_digit()));
        assert_eq!(value["api_version"], HEADLESS_API_VERSION);
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        assert_ne!(revision, value["version"].as_str().unwrap());
        assert!(value["features"]
            .as_array()
            .unwrap()
            .contains(&json!("prompt-semantics-revision-v1")));
    }

    #[test]
    fn supplemental_history_command_requires_an_explicit_codex_provider() {
        assert_eq!(
            run_dump_session_history(&args(&["viewer", "--dump-session-history", "session-id"])),
            2
        );
        assert_eq!(
            run_dump_session_history(&args(&[
                "viewer",
                "--dump-session-history",
                "session-id",
                "--provider",
                "claude",
            ])),
            2
        );
        assert_eq!(
            run_dump_session_history(&args(&[
                "viewer",
                "--dump-session-history",
                "session-id",
                "--provider",
                "codex",
                "--format",
                "yaml",
            ])),
            2
        );
    }

    #[test]
    #[serial]
    fn supplemental_history_command_nests_the_unchanged_ordinary_codex_projection() {
        let temp = TempDir::new().unwrap();
        let codex_home = temp.path().join("codex-home");
        let sessions = codex_home
            .join("sessions")
            .join("2026")
            .join("09")
            .join("29");
        std::fs::create_dir_all(&sessions).unwrap();
        let session_id = "01a10000-0000-7000-8000-000000000010";
        let rollout = sessions.join(format!("rollout-2026-09-29T12-00-00-{session_id}.jsonl"));
        let lines = [
            json!({
                "timestamp": "2026-09-29T15:00:00Z",
                "type": "session_meta",
                "payload": { "id": session_id, "cwd": "C:/Repo" }
            }),
            json!({
                "timestamp": "2026-09-29T15:00:01Z",
                "type": "response_item",
                "payload": {
                    "id": "assistant-1",
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "ordinary message" }]
                }
            }),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&rollout, format!("{body}\n")).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let ordinary_output = temp.path().join("ordinary.json");
        let history_output = temp.path().join("history.json");

        assert_eq!(
            run_dump_session(&args(&[
                "viewer",
                "--dump-session",
                rollout.to_str().unwrap(),
                "--provider",
                "codex",
                "--output",
                ordinary_output.to_str().unwrap(),
            ])),
            0
        );
        assert_eq!(
            run_dump_session_history(&args(&[
                "viewer",
                "--dump-session-history",
                rollout.to_str().unwrap(),
                "--provider",
                "codex",
                "--output",
                history_output.to_str().unwrap(),
            ])),
            0
        );

        let ordinary: Value =
            serde_json::from_slice(&std::fs::read(ordinary_output).unwrap()).unwrap();
        let history: Value =
            serde_json::from_slice(&std::fs::read(history_output).unwrap()).unwrap();
        assert_eq!(history["schemaVersion"], 1);
        assert_eq!(history["provider"], "codex");
        assert_eq!(history["sessionId"], session_id);
        assert_eq!(history["primary"], ordinary);
        assert_eq!(history["supplemental"], json!([]));
    }

    #[test]
    fn subagent_activity_command_requires_codex_and_nonempty_options() {
        for options in [
            vec![],
            vec!["--provider", "claude"],
            vec!["--provider=codex", "--format=yaml"],
            vec!["--provider=codex", "--output="],
            vec!["--provider="],
        ] {
            let mut argv = args(&["viewer", "--dump-session-subagent-activity", "child"]);
            argv.extend(options.into_iter().map(str::to_string));
            assert_eq!(run_dump_session_subagent_activity(&argv), 2);
        }
        assert_eq!(
            run_dump_session_subagent_activity(&args(&[
                "viewer",
                "--dump-session-subagent-activity"
            ])),
            2
        );
    }

    #[test]
    #[serial]
    fn subagent_activity_command_preserves_ordinary_dump_and_refuses_existing_output() {
        let temp = TempDir::new().unwrap();
        let codex_home = temp.path().join("codex-home");
        let sessions = codex_home
            .join("sessions")
            .join("2026")
            .join("10")
            .join("07");
        std::fs::create_dir_all(&sessions).unwrap();
        let rollout =
            sessions.join("rollout-2026-10-07T20-22-43-01a11808-535b-7da3-9a05-1244b988e35b.jsonl");
        let bytes = include_bytes!("../tests/fixtures/codex-subagent-activity/scroll-audit.jsonl");
        std::fs::write(&rollout, bytes).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let ordinary_before = codex::load_messages(rollout.to_str().unwrap()).unwrap();
        let output = temp.path().join("activity.json");
        let argv = args(&[
            "viewer",
            "--dump-session-subagent-activity",
            rollout.to_str().unwrap(),
            "--provider",
            "codex",
            "--output",
            output.to_str().unwrap(),
        ]);
        assert_eq!(run_dump_session_subagent_activity(&argv), 0);
        let envelope: Value = serde_json::from_slice(&std::fs::read(&output).unwrap()).unwrap();
        assert_eq!(envelope["schemaVersion"], 1);
        assert_eq!(
            envelope["boundary"],
            json!({"status":"verified","startOrdinal":12})
        );
        assert_eq!(envelope["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(envelope["unassignedMessages"], json!([]));
        assert_eq!(run_dump_session_subagent_activity(&argv), 1);
        assert_eq!(std::fs::read(&rollout).unwrap(), bytes);
        assert_eq!(
            serde_json::to_value(ordinary_before).unwrap(),
            serde_json::to_value(codex::load_messages(rollout.to_str().unwrap()).unwrap()).unwrap()
        );
    }

    #[test]
    fn codex_authorship_audit_requires_both_explicit_inputs() {
        let missing_rollout = args(&["viewer", "--audit-codex-authorship"]);
        assert_eq!(run_audit_codex_authorship(&missing_rollout), 2);

        let missing_response = args(&[
            "viewer",
            "--audit-codex-authorship",
            "C:\\private\\rollout.jsonl",
        ]);
        assert_eq!(run_audit_codex_authorship(&missing_response), 2);

        for empty_flag in ["--format", "--format=", "--output", "--output="] {
            let invalid = args(&[
                "viewer",
                "--audit-codex-authorship",
                "C:\\private\\rollout.jsonl",
                "--app-server-response",
                "C:\\private\\capture.json",
                empty_flag,
            ]);
            assert_eq!(run_audit_codex_authorship(&invalid), 2);
        }
    }

    #[test]
    fn codex_authorship_audit_output_never_replaces_an_existing_file() {
        let temp = TempDir::new().unwrap();
        let output = temp.path().join("source.jsonl");
        std::fs::write(&output, b"PRIVATE SOURCE").unwrap();
        let argv = args(&["viewer", "--output", output.to_str().unwrap()]);

        assert_eq!(
            emit_read_only_audit_json(&argv, &json!({"status":"match"})),
            1
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"PRIVATE SOURCE");
    }

    #[test]
    fn list_session_subagents_emits_exact_parent_spawn_relation() {
        let temp = TempDir::new().unwrap();
        let parent = temp.path().join("parent.jsonl");
        std::fs::write(
            &parent,
            concat!(
                r#"{"uuid":"parent-assistant","parentUuid":null,"sessionId":"parent","timestamp":"2026-08-09T12:00:00Z","type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_agent","name":"Agent","input":{"description":"inspect"}}]}}"#,
                "\n"
            ),
        )
        .unwrap();
        let subagents = temp.path().join("parent").join("subagents");
        std::fs::create_dir_all(&subagents).unwrap();
        let child = subagents.join("agent-alpha.jsonl");
        std::fs::write(
            &child,
            concat!(
                r#"{"uuid":"child-assistant","parentUuid":null,"sessionId":"parent","timestamp":"2026-08-09T12:00:01Z","type":"assistant","isSidechain":true,"message":{"role":"assistant","content":[{"type":"text","text":"done"}]}}"#,
                "\n"
            ),
        )
        .unwrap();
        std::fs::write(
            subagents.join("agent-alpha.meta.json"),
            r#"{"toolUseId":"toolu_agent"}"#,
        )
        .unwrap();
        let output = temp.path().join("subagents.json");
        let argv = args(&[
            "viewer",
            "--list-session-subagents",
            parent.to_str().unwrap(),
            "--provider",
            "claude",
            "--output",
            output.to_str().unwrap(),
        ]);

        assert_eq!(run_list_session_subagents(&argv), 0);
        let rows: Value = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["agent_id"], "alpha");
        assert_eq!(rows[0]["file_path"], child.to_string_lossy().as_ref());
        assert_eq!(rows[0]["tool_use_id"], "toolu_agent");
        assert_eq!(rows[0]["spawned_at"], "2026-08-09T12:00:00Z");
        assert!(rows[0]["workflow_run_id"].is_null());
    }

    #[test]
    #[serial]
    fn list_session_subagents_emits_targeted_codex_descendants() {
        let temp = TempDir::new().unwrap();
        let codex_home = temp.path().join("codex-home");
        let sessions = codex_home.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let parent_id = "01a0bb2f-24a5-7712-8e2d-dbf43a5057d6";
        let child_id = "01a0bb2f-24a5-7712-8e2d-dbf43a5057d7";
        std::fs::write(
            sessions.join(format!("rollout-2026-09-28T10-00-00-{parent_id}.jsonl")),
            format!(
                "{}\n",
                json!({
                    "timestamp": "2026-09-28T10:00:00Z",
                    "type": "session_meta",
                    "payload": { "id": parent_id, "cwd": "C:/Repo" }
                })
            ),
        )
        .unwrap();
        let child = sessions.join(format!("rollout-2026-09-28T10-00-01-{child_id}.jsonl"));
        std::fs::write(
            &child,
            format!(
                "{}\n",
                json!({
                    "timestamp": "2026-09-28T10:00:01Z",
                    "type": "session_meta",
                    "payload": {
                        "id": child_id,
                        "cwd": "C:/Repo",
                        "source": { "subagent": { "thread_spawn": {
                            "parent_thread_id": parent_id,
                            "agent_path": "/root/child"
                        } } }
                    }
                })
            ),
        )
        .unwrap();
        let output = temp.path().join("codex-subagents.json");
        let argv = args(&[
            "viewer",
            "--list-session-subagents",
            parent_id,
            "--provider",
            "codex",
            "--output",
            output.to_str().unwrap(),
        ]);

        assert_eq!(run_list_session_subagents(&argv), 0);
        let rows: Value = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["actual_session_id"], child_id);
        assert_eq!(rows[0]["file_path"], child.to_string_lossy().as_ref());
        assert_eq!(
            rows[0]["subagent_provenance"]["parent_session_id"],
            parent_id
        );
    }

    #[test]
    fn offline_backup_commands_list_and_dump_only_the_supplied_payload() {
        let temp = TempDir::new().unwrap();
        let payload = temp.path().join("verified-payload");
        let outside = temp.path().join("live-provider-store");
        std::fs::create_dir_all(&payload).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let write_session = |path: &Path, id: &str, prompt: &str| {
            std::fs::write(
                path,
                format!(
                    concat!(
                        r#"{{"type":"user","uuid":"u1","sessionId":"{}","timestamp":"2026-08-01T00:00:00Z","cwd":"/backup/project","message":{{"role":"user","content":"{}"}}}}"#,
                        "\n",
                        r#"{{"type":"assistant","uuid":"a1","sessionId":"{}","timestamp":"2026-08-01T00:01:00Z","message":{{"role":"assistant","content":[{{"type":"text","text":"backup answer"}}]}}}}"#,
                        "\n"
                    ),
                    id, prompt, id
                ),
            )
            .unwrap();
        };
        write_session(
            &payload.join("backup-session.jsonl"),
            "backup-session",
            "backup prompt",
        );
        write_session(
            &outside.join("live-session.jsonl"),
            "live-session",
            "live prompt",
        );
        let list_output = temp.path().join("listed.json");
        let list_args = args(&[
            "viewer",
            "--list-backup-sessions",
            payload.to_str().unwrap(),
            "--provider",
            "claude",
            "--output",
            list_output.to_str().unwrap(),
        ]);

        assert_eq!(run_list_backup_sessions(&list_args), 0);
        let listed: Vec<Value> =
            serde_json::from_slice(&std::fs::read(&list_output).unwrap()).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["actual_session_id"], "backup-session");
        assert!(!std::fs::read_to_string(&list_output)
            .unwrap()
            .contains("live-session"));

        let dump_output = temp.path().join("dumped.json");
        let dump_args = args(&[
            "viewer",
            "--dump-backup-session",
            "backup-session.jsonl",
            "--backup-root",
            payload.to_str().unwrap(),
            "--provider",
            "claude",
            "--output",
            dump_output.to_str().unwrap(),
        ]);
        assert_eq!(run_dump_backup_session(&dump_args), 0);
        let dumped: Vec<Value> =
            serde_json::from_slice(&std::fs::read(dump_output).unwrap()).unwrap();
        assert_eq!(dumped.len(), 2);
        assert_eq!(dumped[0]["sessionId"], "backup-session");
    }

    fn write_hermes_backup_store(path: &Path, id: &str, cwd: Option<&str>) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let db = Connection::open(path).unwrap();
        db.execute_batch("CREATE TABLE sessions (id TEXT PRIMARY KEY, source TEXT, model TEXT, model_config TEXT, started_at REAL, end_reason TEXT, parent_session_id TEXT, cwd TEXT, title TEXT, title_source TEXT, hidden INTEGER, archived INTEGER, pinned INTEGER);
            CREATE TABLE messages (id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, tool_calls TEXT, tool_call_id TEXT, tool_name TEXT, timestamp REAL, active INTEGER DEFAULT 1, compacted INTEGER DEFAULT 0, display_order INTEGER);").unwrap();
        db.execute("INSERT INTO sessions VALUES (?1, 'desktop', 'gpt-test', '{\"provider\":\"openai-codex\"}', 100, NULL, NULL, ?2, 'Backup title', 'user', 1, 1, 1)", (id, cwd)).unwrap();
        db.execute("INSERT INTO messages (session_id, role, content, timestamp, display_order) VALUES (?1, 'user', 'Backup prompt', 100, 1)", [id]).unwrap();
        db.execute("INSERT INTO messages (session_id, role, content, timestamp, display_order, tool_calls) VALUES (?1, 'assistant', '', 101, 2, ?2)", (id, r#"[{"id":"call-1","type":"function","function":{"name":"terminal","arguments":"{\"command\":\"echo hello\"}"}}]"#)).unwrap();
        db.execute("INSERT INTO messages (session_id, role, content, timestamp, display_order, tool_call_id, tool_name) VALUES (?1, 'tool', 'hello', 102, 3, 'call-1', 'terminal')", [id]).unwrap();
    }

    #[test]
    #[serial]
    fn hermes_offline_backup_lists_profiles_and_dumps_with_an_explicit_native_id() {
        let temp = TempDir::new().unwrap();
        let live = temp.path().join("unavailable-live-hermes");
        let _home = EnvVarGuard::set("HERMES_HOME", &live);
        let payload = temp.path().join("payload");
        write_hermes_backup_store(&payload.join("default/state.db"), "native-id", None);
        write_hermes_backup_store(
            &payload.join("profiles/work%20space/state.db"),
            "native-id",
            Some("/recorded/project"),
        );
        let listed = list_backup_sessions("hermes", &payload.canonicalize().unwrap()).unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed
            .iter()
            .all(|row| row.session.actual_session_id == "native-id"));
        assert_ne!(listed[0].session.file_path, listed[1].session.file_path);
        assert!(listed
            .iter()
            .any(|row| row.project_path.as_deref() == Some("/recorded/project")));
        assert!(listed.iter().any(|row| row
            .project_path
            .as_ref()
            .is_some_and(|path| path.starts_with("hermes://"))));
        assert!(listed
            .iter()
            .all(|row| row.is_hidden && row.is_archived && row.is_pinned));
        let output = temp.path().join("dump.json");
        let argv = args(&[
            "viewer",
            "--dump-backup-session",
            "default/state.db",
            "--backup-root",
            payload.to_str().unwrap(),
            "--provider",
            "hermes",
            "--backup-session-id",
            "native-id",
            "--output",
            output.to_str().unwrap(),
        ]);
        assert_eq!(run_dump_backup_session(&argv), 0);
        let dumped: Vec<Value> = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        assert_eq!(dumped.len(), 2);
        assert_eq!(dumped[0]["content"], "Backup prompt");
        assert_eq!(
            dumped[1]["content"][0]["id"],
            dumped[1]["content"][1]["tool_use_id"]
        );
        assert_eq!(dumped[1]["inference"]["modelProvider"], "openai-codex");
        assert_eq!(dumped[1]["provider"], "hermes");
        assert_eq!(
            run_dump_backup_session(&args(&[
                "viewer",
                "--dump-backup-session",
                "default/state.db",
                "--backup-root",
                payload.to_str().unwrap(),
                "--provider",
                "hermes"
            ])),
            2
        );
    }

    #[test]
    #[serial]
    fn hermes_backup_source_command_emits_the_versioned_inventory_without_opening_databases() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        std::fs::create_dir_all(home.join("profiles/work space")).unwrap();
        std::fs::write(home.join("state.db"), "opaque bytes").unwrap();
        std::fs::write(
            home.join("profiles/work space/state.db"),
            "opaque profile bytes",
        )
        .unwrap();
        let _home = EnvVarGuard::set("HERMES_HOME", &home);
        let output = temp.path().join("inventory.json");
        assert_eq!(
            run_hermes_backup_sources(&args(&[
                "viewer",
                "--hermes-backup-sources",
                "--output",
                output.to_str().unwrap()
            ])),
            0
        );
        let value: Value = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        assert_eq!(value["schemaVersion"], 1);
        assert_eq!(value["kind"], "hermes-backup-sources");
        assert_eq!(value["provider"], "hermes");
        assert_eq!(value["sources"].as_array().unwrap().len(), 2);
        assert_eq!(value["sources"][0]["id"], "default");
        assert_eq!(
            value["sources"][1]["relativePath"],
            "profiles/work%20space/state.db"
        );
    }

    #[test]
    fn hermes_offline_backup_keeps_compression_ancestry_inside_one_database() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("payload/default/state.db");
        write_hermes_backup_store(&path, "parent", Some("/recorded/project"));
        let db = Connection::open(&path).unwrap();
        db.execute_batch("UPDATE sessions SET end_reason='compression' WHERE id='parent';
            INSERT INTO sessions (id, source, started_at, parent_session_id) VALUES ('child', 'cli', 103, 'parent');
            INSERT INTO messages (session_id, role, content, timestamp, display_order) VALUES ('child', 'assistant', 'Child reply', 103, 1);").unwrap();
        drop(db);
        let messages = hermes::load_offline_messages(&path, "child").unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].content, Some(json!("Backup prompt")));
        assert_eq!(messages[3].content, Some(json!("Child reply")));
        assert!(messages.iter().all(|message| message.session_id == "child"));
        let db = Connection::open(&path).unwrap();
        db.execute("DELETE FROM sessions WHERE id='parent'", [])
            .unwrap();
        drop(db);
        assert!(hermes::load_offline_messages(&path, "child")
            .unwrap_err()
            .contains("parent session is missing"));
    }

    #[test]
    fn hermes_offline_backup_rejects_unrecognized_layout_and_sidecars() {
        let temp = TempDir::new().unwrap();
        let payload = temp.path().join("payload");
        write_hermes_backup_store(&payload.join("default/state.db"), "s", None);
        std::fs::write(payload.join("default/state.db-wal"), []).unwrap();
        assert!(list_backup_sessions("hermes", &payload).is_err());
        std::fs::remove_file(payload.join("default/state.db-wal")).unwrap();
        std::fs::write(payload.join("unrecognized.json"), "{}").unwrap();
        assert!(list_backup_sessions("hermes", &payload).is_err());
        std::fs::remove_file(payload.join("unrecognized.json")).unwrap();
        write_hermes_backup_store(&payload.join("profiles/%2e%2e/state.db"), "s", None);
        assert!(list_backup_sessions("hermes", &payload).is_err());
    }

    #[test]
    fn offline_backup_path_confinement_rejects_escape_and_unknown_providers() {
        let temp = TempDir::new().unwrap();
        let payload = temp.path().join("payload");
        std::fs::create_dir_all(&payload).unwrap();
        std::fs::write(temp.path().join("outside.jsonl"), "{}\n").unwrap();

        assert!(
            confined_backup_file(&payload.canonicalize().unwrap(), "../outside.jsonl")
                .unwrap_err()
                .contains("safe relative path")
        );
        let error = match list_backup_sessions("unknown", &payload) {
            Ok(_) => panic!("unknown provider unexpectedly succeeded"),
            Err(error) => error,
        };
        assert!(error.contains("Unsupported backup provider"));
    }

    #[test]
    fn offline_backup_coverage_distinguishes_claude_supporting_and_unresolved_carriers() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("payload");
        let project = root.join("project");
        let children = project.join("parent/subagents");
        std::fs::create_dir_all(&children).unwrap();
        let user = |id: &str, content: &str, sidechain: bool| {
            json!({"type":"user","sessionId":id,"isSidechain":sidechain,"message":{"role":"user","content":content}}).to_string()
        };
        std::fs::write(
            project.join("parent.jsonl"),
            user("parent", "ordinary prompt", false),
        )
        .unwrap();
        std::fs::write(
            children.join("agent-one.jsonl"),
            user("parent", "child prompt", true),
        )
        .unwrap();
        std::fs::write(
            project.join("bridge.jsonl"),
            format!(
                "{}\n{}\n{}\n",
                json!({"type":"bridge-session"}),
                user(
                    "bridge",
                    "<command-name>/remote-control</command-name>",
                    false
                ),
                user(
                    "bridge",
                    "<local-command-stdout>Connected</local-command-stdout>",
                    false
                )
            ),
        )
        .unwrap();
        std::fs::write(
            project.join("ambiguous.jsonl"),
            r#"{"type":"something-new"}"#,
        )
        .unwrap();
        let output = tmp.path().join("coverage.json");
        assert_eq!(
            run_list_backup_sessions(&[
                "--list-backup-sessions".into(),
                root.to_string_lossy().into_owned(),
                "--provider".into(),
                "claude".into(),
                "--include-coverage".into(),
                "--output".into(),
                output.to_string_lossy().into_owned(),
            ]),
            0
        );
        let result: Value = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        assert_eq!(result["schema_version"], 1);
        assert_eq!(result["sessions"].as_array().unwrap().len(), 1);
        let omissions = result["omissions"].as_array().unwrap();
        for (path, reason) in [
            (
                "project/parent/subagents/agent-one.jsonl",
                "claude-sidechain-only",
            ),
            ("project/bridge.jsonl", "claude-local-commands-only"),
            ("project/ambiguous.jsonl", "unresolved"),
        ] {
            assert!(omissions.contains(&json!({"path":path,"reason":reason})));
        }
    }

    #[test]
    fn offline_backup_coverage_lists_copilot_empty_window_and_legacy_sessions() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("payload");
        let global = root.join("vscode/code/global");
        for (surface, id, log) in [
            ("emptyWindowChatSessions", "empty-window", true),
            ("legacy-no-workspace", "legacy", false),
        ] {
            let folder = global.join(surface);
            std::fs::create_dir_all(&folder).unwrap();
            let state = json!({"sessionId":id,"creationDate":1779490058917u64,"requests":[{"message":{"text":"saved prompt"},"response":[]}]});
            let file = if log {
                folder.join(format!("{id}.jsonl"))
            } else {
                folder.join(format!("{id}.json"))
            };
            std::fs::write(
                &file,
                if log {
                    json!({"kind":0,"v":state}).to_string()
                } else {
                    state.to_string()
                },
            )
            .unwrap();
        }
        let output = tmp.path().join("coverage.json");
        assert_eq!(
            run_list_backup_sessions(&[
                "--list-backup-sessions".into(),
                root.to_string_lossy().into_owned(),
                "--provider".into(),
                "copilot".into(),
                "--output".into(),
                output.to_string_lossy().into_owned(),
            ]),
            0
        );
        let result: Value = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        let sessions = result.as_array().unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions
            .iter()
            .all(|row| row["project_path"] == "backup://copilot/code/empty-window"));
        for relative in [
            "vscode/code/global/emptyWindowChatSessions/empty-window.jsonl",
            "vscode/code/global/legacy-no-workspace/legacy.json",
        ] {
            let messages = vscode::load_offline_messages(&root.join(relative)).unwrap();
            assert_eq!(messages.len(), 1);
        }
    }

    #[test]
    fn offline_backup_lists_codex_and_compound_copilot_surfaces() {
        let temp = TempDir::new().unwrap();
        let codex_root = temp.path().join("codex");
        let codex_file = codex_root.join("active/2026/08/05/rollout-backup.jsonl");
        std::fs::create_dir_all(codex_file.parent().unwrap()).unwrap();
        std::fs::write(
            &codex_file,
            [
                json!({"type":"session_meta","payload":{"id":"codex-backup","cwd":"/backup/codex"}}),
                json!({"timestamp":"2026-08-05T01:00:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"codex prompt"}]}}),
            ]
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        )
        .unwrap();
        let codex = list_backup_sessions("codex", &codex_root).unwrap();
        assert_eq!(codex.len(), 1);
        assert_eq!(codex[0].session.actual_session_id, "codex-backup");
        assert!(!codex[0].is_archived);
        assert_eq!(codex::load_offline_messages(&codex_file).unwrap().len(), 1);

        let copilot_root = temp.path().join("copilot");
        let cli_file = copilot_root.join("cli/session-state/copilot-cli/events.jsonl");
        std::fs::create_dir_all(cli_file.parent().unwrap()).unwrap();
        std::fs::write(
            &cli_file,
            [
                json!({"type":"session.start","timestamp":"2026-08-05T01:00:00Z","data":{"sessionId":"copilot-cli","context":{"cwd":"/backup/copilot-cli"}}}),
                json!({"type":"user.message","id":"cli-user","timestamp":"2026-08-05T01:00:01Z","data":{"content":"copilot cli prompt"}}),
            ]
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        )
        .unwrap();
        let workspace = copilot_root.join("vscode/code/workspaces/workspace-a");
        let vscode_file = workspace.join("chatSessions/copilot-vscode.jsonl");
        std::fs::create_dir_all(vscode_file.parent().unwrap()).unwrap();
        std::fs::write(
            workspace.join("workspace.json"),
            r#"{"folder":"file:///backup/copilot-vscode"}"#,
        )
        .unwrap();
        std::fs::write(
            &vscode_file,
            json!({"kind":0,"v":{"sessionId":"copilot-vscode","creationDate":1779490058917u64,"requests":[{"message":{"text":"copilot vscode prompt"},"response":[]}]}}).to_string(),
        )
        .unwrap();

        let copilot = list_backup_sessions("copilot", &copilot_root).unwrap();
        assert_eq!(copilot.len(), 2);
        assert!(copilot
            .iter()
            .any(|session| session.session.actual_session_id == "copilot-cli"));
        assert!(copilot
            .iter()
            .any(|session| session.session.actual_session_id == "copilot-vscode"));
        assert_eq!(
            copilot_cli::load_offline_messages(&cli_file).unwrap().len(),
            1
        );
        assert_eq!(
            vscode::load_offline_messages(&vscode_file).unwrap().len(),
            1
        );
    }

    #[test]
    fn dump_session_command_loads_an_absolute_claude_path() {
        let temp = TempDir::new().unwrap();
        let input = temp.path().join("session.jsonl");
        let output = temp.path().join("dump.json");
        let snapshot_output = temp.path().join("snapshot.json");
        std::fs::write(
            &input,
            concat!(
                r#"{"type":"user","uuid":"u1","sessionId":"s1","timestamp":"2026-01-01T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
                "\n",
                r#"{"type":"custom-title","sessionId":"s1","customTitle":"Branch name"}"#,
                "\n",
                r#"{"type":"file-history-delta","messageId":"m1","snapshotMessageId":"snapshot-1","trackingPath":"/tmp/history","backup":{},"timestamp":"2026-01-01T00:00:30Z"}"#,
                "\n",
                r#"{"type":"permission-mode","sessionId":"s1","permissionMode":"acceptEdits"}"#,
                "\n",
                r#"{"type":"relocated","sessionId":"s1","relocatedCwd":"/tmp/project"}"#,
                "\n",
                r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","sessionId":"s1","timestamp":"2026-01-01T00:01:00Z","message":{"role":"assistant","content":[{"type":"text","text":"hi"}]}}"#,
                "\n"
            ),
        )
        .unwrap();
        let argv = args(&[
            "viewer",
            "--dump-session",
            input.to_str().unwrap(),
            "--provider",
            "claude",
            "--output",
            output.to_str().unwrap(),
        ]);

        assert_eq!(run_dump_session(&argv), 0);
        let messages: Vec<Value> = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["type"], "user");
        assert_eq!(messages[0]["content"], "hello");
        assert_eq!(messages[1]["parentUuid"], "u1");

        let snapshot_argv = args(&[
            "viewer",
            "--dump-session-snapshot",
            input.to_str().unwrap(),
            "--provider",
            "claude",
            "--output",
            snapshot_output.to_str().unwrap(),
        ]);
        assert_eq!(run_dump_session_snapshot(&snapshot_argv), 0);
        let snapshot: Value =
            serde_json::from_slice(&std::fs::read(&snapshot_output).unwrap()).unwrap();
        assert_eq!(snapshot["kind"], "full");
        assert_eq!(snapshot["reason"], "initial");
        assert_eq!(snapshot["messages"].as_array().unwrap().len(), 2);
        assert!(snapshot["cursor"].is_string());
        assert_eq!(snapshot["cursorReplaceFrom"], 0);
        let cursor = snapshot["cursor"].as_str().unwrap().to_string();

        use std::io::Write as _;
        let mut input_file = std::fs::OpenOptions::new()
            .append(true)
            .open(&input)
            .unwrap();
        writeln!(
            input_file,
            r#"{{"type":"user","uuid":"u2","parentUuid":"a1","sessionId":"s1","timestamp":"2026-01-01T00:02:00Z","message":{{"role":"user","content":"again"}}}}"#
        )
        .unwrap();
        writeln!(
            input_file,
            r#"{{"type":"assistant","uuid":"a2","parentUuid":"u2","sessionId":"s1","timestamp":"2026-01-01T00:03:00Z","message":{{"role":"assistant","content":[{{"type":"text","text":"again"}}]}}}}"#
        )
        .unwrap();
        input_file.sync_all().unwrap();

        let refresh_argv = args(&[
            "viewer",
            "--dump-session-snapshot",
            input.to_str().unwrap(),
            "--provider",
            "claude",
            "--cursor",
            &cursor,
            "--output",
            snapshot_output.to_str().unwrap(),
        ]);
        assert_eq!(run_dump_session_snapshot(&refresh_argv), 0);
        let refresh: Value =
            serde_json::from_slice(&std::fs::read(&snapshot_output).unwrap()).unwrap();
        assert_eq!(refresh["kind"], "replace");
        assert_eq!(refresh["replaceFrom"], 0);
        assert_eq!(refresh["messages"].as_array().unwrap().len(), 4);
        assert_eq!(refresh["cursorReplaceFrom"], 2);
        let next_cursor = refresh["cursor"].as_str().unwrap();

        let unchanged_argv = args(&[
            "viewer",
            "--dump-session-snapshot",
            input.to_str().unwrap(),
            "--provider",
            "claude",
            "--cursor",
            next_cursor,
            "--output",
            snapshot_output.to_str().unwrap(),
        ]);
        assert_eq!(run_dump_session_snapshot(&unchanged_argv), 0);
        let unchanged: Value =
            serde_json::from_slice(&std::fs::read(&snapshot_output).unwrap()).unwrap();
        assert_eq!(unchanged["kind"], "unchanged");
    }

    #[test]
    #[serial]
    fn dump_session_snapshot_command_emits_codex_replacement_envelopes() {
        let temp = TempDir::new().unwrap();
        let codex_home = temp.path().join(".codex");
        let sessions_dir = codex_home.join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let input = sessions_dir.join("rollout-snapshot-command.jsonl");
        let output = temp.path().join("snapshot.json");
        std::fs::write(
            &input,
            [
                json!({
                    "timestamp": "2026-07-29T10:00:00Z",
                    "type": "session_meta",
                    "payload": { "id": "snapshot-command", "cwd": "C:/repo" }
                }),
                json!({
                    "timestamp": "2026-07-29T10:00:01Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": "first" }]
                    }
                }),
                json!({
                    "timestamp": "2026-07-29T10:00:02Z",
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-1" }
                }),
                json!({
                    "timestamp": "2026-07-29T10:00:03Z",
                    "type": "response_item",
                    "payload": {
                        "id": "assistant-1",
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": "answer" }]
                    }
                }),
                json!({
                    "timestamp": "2026-07-29T10:00:04Z",
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-1" }
                }),
            ]
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
                + "\n",
        )
        .unwrap();

        let initial_args = args(&[
            "viewer",
            "--dump-session-snapshot",
            input.to_str().unwrap(),
            "--provider",
            "codex",
            "--output",
            output.to_str().unwrap(),
        ]);
        assert_eq!(run_dump_session_snapshot(&initial_args), 0);
        let initial: Value = serde_json::from_slice(&std::fs::read(&output).unwrap()).unwrap();
        assert_eq!(initial["kind"], "full");
        assert_eq!(initial["reason"], "initial");
        let initial_count = initial["messages"].as_array().unwrap().len();
        assert_eq!(initial_count, 4);
        assert_eq!(initial["cursorReplaceFrom"], initial_count);
        let cursor = initial["cursor"].as_str().unwrap().to_string();

        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&input)
            .unwrap();
        for line in [
            json!({
                "timestamp": "2026-07-29T10:01:00Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "second" }]
                }
            }),
            json!({
                "timestamp": "2026-07-29T10:01:01Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": "second" }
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
                    "id": "assistant-2",
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "second answer" }]
                }
            }),
            json!({
                "timestamp": "2026-07-29T10:01:04Z",
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": "turn-2" }
            }),
        ] {
            writeln!(file, "{line}").unwrap();
        }
        file.sync_all().unwrap();

        let refresh_args = args(&[
            "viewer",
            "--dump-session-snapshot",
            input.to_str().unwrap(),
            "--provider",
            "codex",
            "--cursor",
            &cursor,
            "--output",
            output.to_str().unwrap(),
        ]);
        assert_eq!(run_dump_session_snapshot(&refresh_args), 0);
        let refresh: Value = serde_json::from_slice(&std::fs::read(&output).unwrap()).unwrap();
        assert_eq!(refresh["kind"], "replace");
        assert_eq!(refresh["replaceFrom"], initial_count);
        let replacement_count = refresh["messages"].as_array().unwrap().len();
        assert_eq!(replacement_count, 4);
        assert_eq!(
            refresh["cursorReplaceFrom"],
            initial_count + replacement_count
        );
        assert!(refresh["cursor"].is_string());
    }

    #[test]
    fn list_sessions_command_emits_normal_and_teleport_entries() {
        let temp = TempDir::new().unwrap();
        let output = temp.path().join("sessions.json");
        std::fs::write(
            temp.path().join("normal.jsonl"),
            concat!(
                r#"{"type":"user","uuid":"u1","sessionId":"normal","timestamp":"2026-01-01T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
                "\n",
                r#"{"type":"assistant","uuid":"a1","sessionId":"normal","timestamp":"2026-01-01T00:01:00Z","message":{"role":"assistant","content":[{"type":"text","text":"hi"}]}}"#,
                "\n"
            ),
        )
        .unwrap();
        std::fs::write(
            temp.path().join("teleported.jsonl"),
            r#"{"type":"teleported-from","remoteSessionId":"remote-123"}"#,
        )
        .unwrap();
        let argv = args(&[
            "viewer",
            "--list-sessions",
            "--provider",
            "claude",
            "--project",
            temp.path().to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
        ]);

        assert_eq!(run_list_sessions(&argv), 0);
        let rows: Vec<Value> = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        assert_eq!(rows.len(), 2);
        let normal = rows
            .iter()
            .find(|row| row["actual_session_id"] == "normal")
            .unwrap();
        assert_eq!(normal["message_count"], 2);
        assert_eq!(normal["is_teleported"], false);
        let teleport = rows
            .iter()
            .find(|row| row["actual_session_id"] == "teleported")
            .unwrap();
        assert_eq!(teleport["is_teleported"], true);
        assert_eq!(teleport["remote_session_id"], "remote-123");
        assert_eq!(teleport["message_count"], 0);
    }

    #[test]
    #[serial]
    fn list_sessions_marks_codex_archive_root() {
        let temp = TempDir::new().unwrap();
        let codex_home = temp.path().join("codex-home");
        let active_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("07")
            .join("16");
        let archived_dir = codex_home.join("archived_sessions");
        std::fs::create_dir_all(&active_dir).unwrap();
        std::fs::create_dir_all(&archived_dir).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let output = temp.path().join("sessions.json");
        let cwd = "/redacted/project";
        let write_rollout = |path: &Path, id: &str, prompt: &str| {
            let records = [
                json!({"type":"session_meta","payload":{"id":id,"cwd":cwd}}),
                json!({"type":"response_item","payload":{"type":"message","role":"user","created_at":"2026-07-16T10:00:00Z","content":[{"type":"input_text","text":prompt}]}}),
            ];
            let content = records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(path, format!("{content}\n")).unwrap();
        };
        write_rollout(&active_dir.join("rollout-active.jsonl"), "active", "active");
        write_rollout(
            &archived_dir.join("rollout-archived.jsonl"),
            "archived",
            "archived",
        );
        let argv = args(&[
            "viewer",
            "--list-sessions",
            "--provider",
            "codex",
            "--output",
            output.to_str().unwrap(),
        ]);

        assert_eq!(run_list_sessions(&argv), 0);
        assert_eq!(run_list_sessions(&argv), 0);
        let rows: Vec<Value> = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        let active = rows
            .iter()
            .find(|row| row["actual_session_id"] == "active")
            .unwrap();
        let archived = rows
            .iter()
            .find(|row| row["actual_session_id"] == "archived")
            .unwrap();
        assert_eq!(active["is_archived"], false);
        assert_eq!(archived["is_archived"], true);
    }

    #[test]
    #[serial]
    fn list_sessions_serializes_codex_subagent_provenance() {
        let temp = TempDir::new().unwrap();
        let codex_home = temp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("08")
            .join("07");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let output = temp.path().join("sessions.json");
        let records = [
            json!({
                "timestamp": "2026-08-07T04:54:54.433Z",
                "type": "session_meta",
                "payload": {
                    "id": "child-thread",
                    "cwd": "/redacted/project",
                    "source": { "subagent": { "thread_spawn": {
                        "parent_thread_id": "parent-thread",
                        "agent_path": "/root/base_provenance",
                        "agent_nickname": "Singer"
                    } } }
                }
            }),
            json!({
                "timestamp": "2026-08-07T04:54:55Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type":"input_text","text":"implement"}]
                }
            }),
        ];
        let content = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(
            sessions_dir.join("rollout-2026-08-07T00-00-00-child-thread.jsonl"),
            format!("{content}\n"),
        )
        .unwrap();
        let argv = args(&[
            "viewer",
            "--list-sessions",
            "--provider",
            "codex",
            "--output",
            output.to_str().unwrap(),
        ]);

        assert_eq!(run_list_sessions(&argv), 0);
        assert_eq!(run_list_sessions(&argv), 0);
        let rows: Vec<Value> = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].get("forked_from_id").is_none());
        assert_eq!(
            rows[0]["subagent_provenance"],
            json!({
                "spawned_at": "2026-08-07T04:54:54.433Z",
                "parent_session_id": "parent-thread",
                "agent_path": "/root/base_provenance",
                "agent_nickname": "Singer"
            })
        );
    }

    #[test]
    #[serial]
    fn list_sessions_marks_codex_external_agent_imports() {
        let temp = TempDir::new().unwrap();
        let codex_home = temp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("07")
            .join("17");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let output = temp.path().join("sessions.json");
        let write_rollout = |id: &str| {
            let path = sessions_dir.join(format!("rollout-2026-07-17T00-00-00-{id}.jsonl"));
            let records = [
                json!({"type":"session_meta","payload":{"id":id,"cwd":"/redacted/project","source":"vscode"}}),
                json!({"type":"response_item","payload":{"type":"message","role":"user","created_at":"2026-07-17T00:00:00Z","content":[{"type":"input_text","text":"hello"}]}}),
            ];
            let content = records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(path, format!("{content}\n")).unwrap();
        };
        write_rollout("imported-thread");
        write_rollout("native-thread");
        std::fs::write(
            codex_home.join("external_agent_session_imports.json"),
            serde_json::to_vec(&json!({
                "records": [{
                    "source_path": "/home/test/.claude/projects/work/source-session.jsonl",
                    "content_sha256": "abc",
                    "imported_thread_id": "imported-thread",
                    "imported_at": 1,
                    "source_modified_at": 1
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let argv = args(&[
            "viewer",
            "--list-sessions",
            "--provider",
            "codex",
            "--output",
            output.to_str().unwrap(),
        ]);

        assert_eq!(run_list_sessions(&argv), 0);
        let rows: Vec<Value> = serde_json::from_slice(&std::fs::read(&output).unwrap()).unwrap();
        let imported = rows
            .iter()
            .find(|row| row["actual_session_id"] == "imported-thread")
            .unwrap();
        let native = rows
            .iter()
            .find(|row| row["actual_session_id"] == "native-thread")
            .unwrap();
        assert_eq!(imported["is_imported"], true);
        assert_eq!(imported["imported_from"], "claude");
        assert_eq!(native["is_imported"], false);
        assert!(native.get("imported_from").is_none());

        std::fs::write(
            codex_home.join("external_agent_session_imports.json"),
            serde_json::to_vec(&json!({
                "records": [{
                    "source_path": "/home/test/.copilot/session-state/source-session",
                    "content_sha256": "def",
                    "imported_thread_id": "native-thread",
                    "imported_at": 2,
                    "source_modified_at": 2
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(run_list_sessions(&argv), 0);
        let refreshed: Vec<Value> =
            serde_json::from_slice(&std::fs::read(&output).unwrap()).unwrap();
        let former_import = refreshed
            .iter()
            .find(|row| row["actual_session_id"] == "imported-thread")
            .unwrap();
        let new_import = refreshed
            .iter()
            .find(|row| row["actual_session_id"] == "native-thread")
            .unwrap();
        assert_eq!(former_import["is_imported"], false);
        assert!(former_import.get("imported_from").is_none());
        assert_eq!(new_import["is_imported"], true);
        assert_eq!(new_import["imported_from"], "copilot");
    }

    #[test]
    #[serial]
    fn session_metadata_matches_the_codex_listing_row_and_keeps_import_state_live() {
        let temp = TempDir::new().unwrap();
        let codex_home = temp.path().join("codex-home");
        let archived_dir = codex_home.join("archived_sessions");
        std::fs::create_dir_all(&archived_dir).unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let session_id = "01a0bb2f-24a5-7712-8e2d-dbf43a5057d6";
        let rollout = archived_dir.join(format!("rollout-2026-09-28T10-00-00-{session_id}.jsonl"));
        let records = [
            json!({"type":"session_meta","payload":{"id":session_id,"cwd":"/redacted/project","source":"vscode"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","created_at":"2026-08-07T00:00:00Z","content":[{"type":"input_text","text":"hello"}]}}),
        ];
        std::fs::write(
            &rollout,
            records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
        std::fs::write(
            codex_home.join("external_agent_session_imports.json"),
            serde_json::to_vec(&json!({
                "records": [{
                    "source_path": "/home/test/.claude/projects/source.jsonl",
                    "content_sha256": "abc",
                    "imported_thread_id": session_id,
                    "imported_at": 1,
                    "source_modified_at": 1
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let list_output = temp.path().join("sessions.json");
        let list_args = args(&[
            "viewer",
            "--list-sessions",
            "--provider",
            "codex",
            "--output",
            list_output.to_str().unwrap(),
        ]);
        assert_eq!(run_list_sessions(&list_args), 0);
        let listed: Vec<Value> =
            serde_json::from_slice(&std::fs::read(&list_output).unwrap()).unwrap();
        assert_eq!(listed.len(), 1);

        let metadata_output = temp.path().join("metadata.json");
        let metadata_args = |selector: &str| {
            args(&[
                "viewer",
                "--session-metadata",
                selector,
                "--provider",
                "codex",
                "--output",
                metadata_output.to_str().unwrap(),
            ])
        };
        for selector in [rollout.to_str().unwrap(), session_id] {
            assert_eq!(run_session_metadata(&metadata_args(selector)), 0);
            let targeted: Value =
                serde_json::from_slice(&std::fs::read(&metadata_output).unwrap()).unwrap();
            assert_eq!(targeted, listed[0]);
        }
        let targeted: Value =
            serde_json::from_slice(&std::fs::read(&metadata_output).unwrap()).unwrap();
        assert_eq!(targeted["is_archived"], true);
        assert_eq!(targeted["is_imported"], true);
        assert_eq!(targeted["imported_from"], "claude");

        std::fs::write(
            codex_home.join("external_agent_session_imports.json"),
            serde_json::to_vec(&json!({ "records": [] })).unwrap(),
        )
        .unwrap();
        assert_eq!(run_session_metadata(&metadata_args(session_id)), 0);
        let refreshed: Value =
            serde_json::from_slice(&std::fs::read(&metadata_output).unwrap()).unwrap();
        assert_eq!(refreshed["is_imported"], false);
        assert!(refreshed.get("imported_from").is_none());

        std::fs::remove_file(&rollout).unwrap();
        assert_eq!(run_session_metadata(&metadata_args(session_id)), 0);
        let missing: Value =
            serde_json::from_slice(&std::fs::read(&metadata_output).unwrap()).unwrap();
        assert!(missing.is_null());
    }

    #[test]
    #[serial]
    fn session_metadata_matches_copilot_cli_and_desktop_listing_rows() {
        let temp = TempDir::new().unwrap();
        let copilot_home = temp.path().join("copilot-home");
        let session_dir = copilot_home
            .join("session-state")
            .join("99999999-9999-9999-9999-999999999999");
        std::fs::create_dir_all(&session_dir).unwrap();
        let _guard = EnvVarGuard::set("COPILOT_CLI_HOME", &copilot_home);
        let carrier = session_dir.join("events.jsonl");
        let records = [
            json!({
                "type": "session.start",
                "data": {
                    "sessionId": "99999999-9999-9999-9999-999999999999",
                    "context": {"cwd": "/redacted/copilot-targeted"}
                },
                "timestamp": "2026-08-07T00:00:00Z"
            }),
            json!({
                "type": "user.message",
                "data": {"content": "hello from Copilot"},
                "timestamp": "2026-08-07T00:00:01Z"
            }),
        ];
        std::fs::write(
            &carrier,
            records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
        let desktop_id = "aaaaaaaa-9999-9999-9999-999999999999";
        let desktop_dir = copilot_home.join("session-state").join(desktop_id);
        std::fs::create_dir_all(&desktop_dir).unwrap();
        let desktop_carrier = desktop_dir.join("events.jsonl");
        let desktop_records = [
            json!({
                "type": "session.start",
                "data": {
                    "sessionId": desktop_id,
                    "context": {"cwd": "/redacted/copilot-desktop-targeted"}
                },
                "timestamp": "2026-08-07T00:02:00Z"
            }),
            json!({
                "type": "user.message",
                "data": {"content": "hello from Copilot Desktop"},
                "timestamp": "2026-08-07T00:02:01Z"
            }),
        ];
        std::fs::write(
            &desktop_carrier,
            desktop_records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
        std::fs::write(
            desktop_dir.join("workspace.yaml"),
            "client_name: github/autopilot\nname: Desktop target\nuser_named: true\n",
        )
        .unwrap();
        let fallback_id = "eeeeeeee-9999-9999-9999-999999999999";
        let legacy_dir = copilot_home
            .join("session-state")
            .join("dddddddd-9999-9999-9999-999999999999");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(
            legacy_dir.join("events.jsonl"),
            [
                json!({
                    "type": "session.start",
                    "data": {
                        "sessionId": fallback_id,
                        "context": {"cwd": "/redacted/copilot-legacy-layout"}
                    },
                    "timestamp": "2026-08-07T00:03:00Z"
                }),
                json!({
                    "type": "user.message",
                    "data": {"content": "legacy layout prompt"},
                    "timestamp": "2026-08-07T00:03:01Z"
                }),
            ]
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
                + "\n",
        )
        .unwrap();

        let list_output = temp.path().join("copilot-sessions.json");
        assert_eq!(
            run_list_sessions(&args(&[
                "viewer",
                "--list-sessions",
                "--provider",
                "copilot",
                "--output",
                list_output.to_str().unwrap(),
            ])),
            0
        );
        let listed: Vec<Value> =
            serde_json::from_slice(&std::fs::read(&list_output).unwrap()).unwrap();

        let metadata_output = temp.path().join("copilot-metadata.json");
        for (id, path, entrypoint) in [
            (
                "99999999-9999-9999-9999-999999999999",
                &carrier,
                "copilot-cli",
            ),
            (desktop_id, &desktop_carrier, "copilot-desktop"),
        ] {
            let listed_row = listed
                .iter()
                .find(|row| row["actual_session_id"] == id)
                .expect("the fixture should be present in unified listing");
            assert_eq!(listed_row["entrypoint"], entrypoint);
            for selector in [path.to_str().unwrap(), id] {
                let metadata_args = args(&[
                    "viewer",
                    "--session-metadata",
                    selector,
                    "--provider",
                    "copilot",
                    "--output",
                    metadata_output.to_str().unwrap(),
                ]);
                assert_eq!(run_session_metadata(&metadata_args), 0);
                let targeted: Value =
                    serde_json::from_slice(&std::fs::read(&metadata_output).unwrap()).unwrap();
                assert_eq!(&targeted, listed_row);
            }
        }

        let fallback_row = listed
            .iter()
            .find(|row| row["actual_session_id"] == fallback_id)
            .expect("the legacy-layout fixture should be present in unified listing");
        assert_eq!(
            run_session_metadata(&args(&[
                "viewer",
                "--session-metadata",
                fallback_id,
                "--provider",
                "copilot",
                "--output",
                metadata_output.to_str().unwrap(),
            ])),
            0
        );
        let fallback: Value =
            serde_json::from_slice(&std::fs::read(&metadata_output).unwrap()).unwrap();
        assert_eq!(&fallback, fallback_row);

        std::fs::remove_file(&carrier).unwrap();
        let metadata_args = args(&[
            "viewer",
            "--session-metadata",
            carrier.to_str().unwrap(),
            "--provider",
            "copilot",
            "--output",
            metadata_output.to_str().unwrap(),
        ]);
        assert_eq!(run_session_metadata(&metadata_args), 0);
        let missing: Value =
            serde_json::from_slice(&std::fs::read(&metadata_output).unwrap()).unwrap();
        assert!(missing.is_null());
    }

    #[test]
    #[serial]
    fn session_metadata_matches_copilot_vscode_listing_rows_with_live_flags() {
        let temp = TempDir::new().unwrap();
        let copilot_home = temp.path().join("empty-copilot-home");
        std::fs::create_dir_all(&copilot_home).unwrap();
        let user_data = temp.path().join("vscode-user-data");
        let workspace = user_data
            .join("workspaceStorage")
            .join("targeted-workspace");
        let workspace_chats = workspace.join("chatSessions");
        let empty_chats = user_data
            .join("globalStorage")
            .join("emptyWindowChatSessions");
        std::fs::create_dir_all(&workspace_chats).unwrap();
        std::fs::create_dir_all(&empty_chats).unwrap();
        std::fs::write(
            workspace.join("workspace.json"),
            r#"{"folder":"file:///redacted/vscode-targeted"}"#,
        )
        .unwrap();
        let workspace_id = "bbbbbbbb-9999-9999-9999-999999999999";
        let empty_id = "cccccccc-9999-9999-9999-999999999999";
        for (path, id, prompt) in [
            (
                workspace_chats.join(format!("{workspace_id}.jsonl")),
                workspace_id,
                "workspace prompt",
            ),
            (
                empty_chats.join(format!("{empty_id}.jsonl")),
                empty_id,
                "empty-window prompt",
            ),
        ] {
            std::fs::write(
                path,
                json!({"kind": 0, "v": {
                    "sessionId": id,
                    "creationDate": 1779490058917u64,
                    "requests": [{"message": {"text": prompt}, "response": []}]
                }})
                .to_string(),
            )
            .unwrap();
        }
        for (db, id) in [
            (workspace.join("state.vscdb"), workspace_id),
            (
                user_data.join("globalStorage").join("state.vscdb"),
                empty_id,
            ),
        ] {
            create_item_table(
                &db,
                &[
                    (COPILOT_CHAT_INDEX_KEY, json!({"entries":{}})),
                    (
                        COPILOT_AGENT_STATE_KEY,
                        json!([{
                            "resource": local_chat_resource(id),
                            "archived": true,
                            "pinned": true
                        }]),
                    ),
                ],
            );
        }
        let _copilot_guard = EnvVarGuard::set("COPILOT_CLI_HOME", &copilot_home);
        let _vscode_guard = EnvVarGuard::set("CCHV_TEST_VSCODE_USER_DATA_ROOT", &user_data);

        let list_output = temp.path().join("vscode-list.json");
        assert_eq!(
            run_list_sessions(&args(&[
                "viewer",
                "--list-sessions",
                "--provider",
                "copilot",
                "--output",
                list_output.to_str().unwrap(),
            ])),
            0
        );
        let listed: Vec<Value> =
            serde_json::from_slice(&std::fs::read(&list_output).unwrap()).unwrap();
        let metadata_output = temp.path().join("vscode-metadata.json");
        for id in [workspace_id, empty_id] {
            let listed_row = listed
                .iter()
                .find(|row| row["actual_session_id"] == id)
                .expect("the VS Code fixture should be listed");
            assert_eq!(listed_row["is_orphan"], false);
            assert_eq!(listed_row["is_archived"], true);
            assert_eq!(listed_row["is_pinned"], true);
            let path = listed_row["file_path"].as_str().unwrap();
            for selector in [path, id] {
                assert_eq!(
                    run_session_metadata(&args(&[
                        "viewer",
                        "--session-metadata",
                        selector,
                        "--provider",
                        "copilot",
                        "--output",
                        metadata_output.to_str().unwrap(),
                    ])),
                    0
                );
                let targeted: Value =
                    serde_json::from_slice(&std::fs::read(&metadata_output).unwrap()).unwrap();
                assert_eq!(&targeted, listed_row);
            }
        }
    }

    #[test]
    fn session_metadata_selector_preserves_id_precedence_and_path_exactness() {
        let temp = TempDir::new().unwrap();
        let wrap = |path: &Path, id: &str| SessionWithProjectPath {
            session: session(path, id, None),
            project_path: Some("/project".to_string()),
            is_hidden: false,
            is_orphan: false,
            is_archived: false,
            is_pinned: false,
            is_teleported: false,
            is_imported: false,
            imported_from: None,
            remote_session_id: None,
        };
        let main_path = temp.path().join("thread-abc.jsonl");
        let side_path = temp.path().join("agent-sidechain.jsonl");

        let main = select_session_metadata(
            vec![
                wrap(&main_path, "thread-abc"),
                wrap(&side_path, "thread-abc"),
            ],
            "claude",
            "thread-abc",
        )
        .unwrap()
        .unwrap();
        assert_eq!(main.session.file_path, main_path.to_string_lossy());

        let side = select_session_metadata(
            vec![
                wrap(&main_path, "thread-abc"),
                wrap(&side_path, "thread-abc"),
            ],
            "claude",
            side_path.to_str().unwrap(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(side.session.file_path, side_path.to_string_lossy());

        let ambiguous = match select_session_metadata(
            vec![
                wrap(&main_path, "thread-abc"),
                wrap(&side_path, "thread-abc"),
            ],
            "claude",
            "thread",
        ) {
            Ok(_) => panic!("ambiguous prefix should be rejected"),
            Err(error) => error,
        };
        assert!(ambiguous.contains("ambiguous"));
        assert!(
            select_session_metadata(vec![wrap(&main_path, "thread-abc")], "claude", "missing")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn flattened_listing_serializes_decoded_project_path_and_flags() {
        let temp = TempDir::new().unwrap();
        let mut forked_session = session(&temp.path().join("s.jsonl"), "s1", None);
        forked_session.forked_from_id = Some("parent-session".to_string());
        let wrapped = SessionWithProjectPath {
            session: forked_session,
            project_path: Some(r"C:\work\decoded-project".to_string()),
            is_hidden: true,
            is_orphan: false,
            is_archived: false,
            is_pinned: false,
            is_teleported: false,
            is_imported: false,
            imported_from: None,
            remote_session_id: None,
        };

        let value = serde_json::to_value(wrapped).unwrap();
        assert_eq!(value["project_path"], r"C:\work\decoded-project");
        assert_eq!(value["is_hidden"], true);
        assert_eq!(value["is_pinned"], false);
        assert_eq!(value["forked_from_id"], "parent-session");
        assert!(
            value.get("session").is_none(),
            "ClaudeSession must stay flattened"
        );
    }

    #[test]
    fn hidden_ids_are_read_best_effort_from_vscode_state() {
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("state.vscdb");
        create_item_table(
            &db,
            &[(
                CLAUDE_VSCODE_STATE_KEY,
                json!({"hiddenSessionIds":["hidden-1", 42, "hidden-2"]}),
            )],
        );

        assert_eq!(
            read_hidden_ids(&db),
            Some(vec!["hidden-1".to_string(), "hidden-2".to_string()])
        );
        assert_eq!(read_hidden_ids(&temp.path().join("missing.vscdb")), None);
    }

    #[test]
    fn claude_archive_membership_is_shared_by_listing_and_teleport_metadata() {
        let temp = TempDir::new().unwrap();
        let archived = HashSet::from(["archived-session".to_string()]);
        let row = wrap_session_listing(
            "claude",
            session(
                &temp.path().join("archived-session.jsonl"),
                "archived-session",
                None,
            ),
            Some("/project".to_string()),
            &archived,
            &CopilotClassifier::new("claude"),
            &HashMap::new(),
        );
        assert!(row.is_archived);
        assert!(
            row.is_hidden,
            "legacy consumers retain the previous wire marker"
        );
        let stub = synthesize_teleport_session(
            &temp.path().join("archived-session.jsonl"),
            Some("cloud-session".to_string()),
            Some("/project".to_string()),
            &archived,
        );
        assert!(stub.is_archived);
        assert!(stub.is_hidden);
        assert!(stub.is_teleported);
    }

    fn read_claude_state(db: &Path) -> Value {
        let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let value: String = conn
            .query_row(
                "SELECT value FROM ItemTable WHERE key = ?1",
                [CLAUDE_VSCODE_STATE_KEY],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&value).unwrap()
    }

    #[test]
    fn claude_archive_preserves_state_and_reports_partial_store_failures() {
        let temp = TempDir::new().unwrap();
        let first = temp.path().join("first.vscdb");
        let unchanged = temp.path().join("unchanged.vscdb");
        let malformed = temp.path().join("malformed.vscdb");
        let unrelated = temp.path().join("unrelated.vscdb");
        create_item_table(
            &first,
            &[(
                CLAUDE_VSCODE_STATE_KEY,
                json!({
                    "theme":"dark", "hiddenSessionIds":["other"],
                    "sessionUnarchivedAt":{"other":12}
                }),
            )],
        );
        create_item_table(
            &unchanged,
            &[(
                CLAUDE_VSCODE_STATE_KEY,
                json!({"hiddenSessionIds":["target"]}),
            )],
        );
        create_item_table(
            &malformed,
            &[(CLAUDE_VSCODE_STATE_KEY, json!({"hiddenSessionIds":42}))],
        );
        create_item_table(&unrelated, &[("other-extension", json!({"value":1}))]);
        let outcome = set_claude_session_archived(
            "target",
            true,
            vec![
                first.clone(),
                unchanged,
                malformed.clone(),
                unrelated,
                temp.path().join("missing.vscdb"),
            ],
            2_000_000_000_000,
            |_| Ok(()),
        )
        .unwrap();
        assert!(outcome.archived);
        assert_eq!(outcome.stores_updated, 1);
        assert_eq!(outcome.stores_unchanged, 1);
        assert_eq!(outcome.stores_unavailable, 2);
        assert_eq!(
            read_claude_state(&first),
            json!({
                "theme":"dark", "hiddenSessionIds":["other","target"],
                "sessionUnarchivedAt":{"other":12}
            })
        );
        assert_eq!(
            read_claude_state(&malformed),
            json!({"hiddenSessionIds":42})
        );
        assert!(!temp.path().join("missing.vscdb").exists());
    }

    #[test]
    fn claude_unarchive_atomically_removes_ids_and_refreshes_native_grace() {
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("state.vscdb");
        let now = 2_000_000_000_000_i64;
        let cutoff = now - 14 * 24 * 60 * 60 * 1000;
        create_item_table(
            &db,
            &[(
                CLAUDE_VSCODE_STATE_KEY,
                json!({
                    "hiddenSessionIds":["target","other","target"], "theme":{"value":"dark"},
                    "sessionUnarchivedAt":{"old":cutoff-1,"boundary":cutoff,"recent":cutoff+1,"fraction":cutoff as f64+0.5}
                }),
            )],
        );
        assert_eq!(
            set_claude_archive_in_db(&db, "target", false, now, |_| Ok(())).unwrap(),
            Some(true)
        );
        assert_eq!(
            read_claude_state(&db),
            json!({
                "hiddenSessionIds":["other"], "theme":{"value":"dark"},
                "sessionUnarchivedAt":{"target":now,"recent":cutoff+1,"fraction":cutoff as f64+0.5}
            })
        );
        assert_eq!(
            set_claude_archive_in_db(&db, "target", false, now, |_| Ok(())).unwrap(),
            Some(false)
        );
        assert_eq!(
            set_claude_archive_in_db(&db, "target", false, now + 1, |_| Ok(())).unwrap(),
            Some(true)
        );
        assert_eq!(
            read_claude_state(&db)["sessionUnarchivedAt"]["target"],
            now + 1
        );
        assert_eq!(
            set_claude_archive_in_db(&db, "already-active", false, now + 2, |_| Ok(())).unwrap(),
            Some(true)
        );
        assert_eq!(
            read_claude_state(&db)["sessionUnarchivedAt"]["already-active"],
            now + 2
        );
    }

    #[test]
    fn claude_unarchive_rejects_malformed_state_without_any_write() {
        let temp = TempDir::new().unwrap();
        for (index, state) in [
            json!([]),
            json!({"hiddenSessionIds":["target",42]}),
            json!({"hiddenSessionIds":["target"],"sessionUnarchivedAt":[]}),
            json!({"hiddenSessionIds":["target"],"sessionUnarchivedAt":{"other":"unknown"}}),
        ]
        .into_iter()
        .enumerate()
        {
            let db = temp.path().join(format!("malformed-{index}.vscdb"));
            create_item_table(&db, &[(CLAUDE_VSCODE_STATE_KEY, state.clone())]);
            assert!(
                set_claude_archive_in_db(&db, "target", false, 2_000_000_000_000, |_| Ok(()))
                    .is_err()
            );
            assert_eq!(read_claude_state(&db), state);
        }
    }

    #[test]
    fn claude_archive_writer_refuses_live_editor_without_losing_state() {
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("state.vscdb");
        let state = json!({"hiddenSessionIds":["other"]});
        create_item_table(&db, &[(CLAUDE_VSCODE_STATE_KEY, state.clone())]);
        let error = set_claude_archive_in_db(&db, "target", true, 2_000_000_000_000, |_| {
            Err("owning editor is running".to_string())
        })
        .unwrap_err();
        assert_eq!(error, "owning editor is running");
        assert_eq!(read_claude_state(&db), state);
    }

    #[test]
    fn claude_archive_reports_locked_store_and_keeps_other_flavors_working() {
        let temp = TempDir::new().unwrap();
        let locked = temp.path().join("locked.vscdb");
        let writable = temp.path().join("writable.vscdb");
        create_item_table(
            &locked,
            &[(
                CLAUDE_VSCODE_STATE_KEY,
                json!({"hiddenSessionIds":["other"]}),
            )],
        );
        create_item_table(&writable, &[(CLAUDE_VSCODE_STATE_KEY, json!({}))]);
        let lock = Connection::open(&locked).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let outcome = set_claude_session_archived(
            "target",
            true,
            vec![locked.clone(), writable.clone()],
            2_000_000_000_000,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(outcome.stores_updated, 1);
        assert_eq!(outcome.stores_unavailable, 1);
        lock.execute_batch("ROLLBACK").unwrap();
        assert_eq!(read_hidden_ids(&locked), Some(vec!["other".to_string()]));
        assert_eq!(read_hidden_ids(&writable), Some(vec!["target".to_string()]));
    }

    #[test]
    fn claude_archive_command_rejects_paths_empty_ids_and_invalid_formats_before_access() {
        for selector in ["", "a/b", r"C:\sessions\target.jsonl", "target session"] {
            assert_eq!(
                run_set_session_archived(
                    &args(&[
                        "viewer",
                        "--archive-session",
                        selector,
                        "--provider",
                        "claude"
                    ]),
                    true
                ),
                2
            );
        }
        assert_eq!(
            run_set_session_archived(
                &args(&[
                    "viewer",
                    "--unarchive-session",
                    "target",
                    "--provider",
                    "claude",
                    "--format",
                    "text"
                ]),
                false
            ),
            2
        );
        assert_eq!(
            run_set_session_archived(
                &args(&[
                    "viewer",
                    "--archive-session",
                    "target",
                    "--provider",
                    "unknown"
                ]),
                true
            ),
            2
        );
    }

    #[test]
    fn claude_archive_identifies_every_discovered_editor_flavor() {
        let temp = TempDir::new().unwrap();
        for (name, expected) in [
            ("Code", EditorFlavor::Code),
            ("Code - Insiders", EditorFlavor::CodeInsiders),
            ("VSCodium", EditorFlavor::Vscodium),
            ("VSCodium - Insiders", EditorFlavor::VscodiumInsiders),
            ("Cursor", EditorFlavor::Cursor),
            ("Windsurf", EditorFlavor::Windsurf),
        ] {
            let db = temp
                .path()
                .join(name)
                .join("User/globalStorage/state.vscdb");
            assert_eq!(editor_flavor_for_state_db_in(&db, &[]), Some(expected));
        }
    }

    #[test]
    fn hide_session_updates_each_eligible_store_without_removing_other_state() {
        let temp = TempDir::new().unwrap();
        let first = temp.path().join("first.vscdb");
        let second = temp.path().join("second.vscdb");
        let without_claude = temp.path().join("without-claude.vscdb");
        create_item_table(
            &first,
            &[(
                CLAUDE_VSCODE_STATE_KEY,
                json!({"theme":"dark","hiddenSessionIds":["old"]}),
            )],
        );
        create_item_table(&second, &[(CLAUDE_VSCODE_STATE_KEY, json!({"other":true}))]);
        create_item_table(&without_claude, &[("other-extension", json!({"value":1}))]);

        let outcome = hide_claude_session(
            "new-session",
            vec![first.clone(), second.clone(), without_claude.clone()],
        )
        .unwrap();
        assert_eq!(outcome.stores_updated, 2);
        assert_eq!(outcome.stores_already_hidden, 0);
        assert_eq!(outcome.stores_unavailable, 0);
        assert_eq!(
            read_hidden_ids(&first),
            Some(vec!["old".into(), "new-session".into()])
        );
        assert_eq!(read_hidden_ids(&second), Some(vec!["new-session".into()]));

        let repeated = hide_claude_session(
            "new-session",
            vec![first.clone(), second.clone(), without_claude],
        )
        .unwrap();
        assert_eq!(repeated.stores_updated, 0);
        assert_eq!(repeated.stores_already_hidden, 2);
        let conn = Connection::open(first).unwrap();
        let value: String = conn
            .query_row(
                "SELECT value FROM ItemTable WHERE key = ?1",
                [CLAUDE_VSCODE_STATE_KEY],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&value).unwrap()["theme"],
            "dark"
        );
    }

    #[test]
    fn hide_session_fails_when_no_store_can_persist_the_state() {
        let temp = TempDir::new().unwrap();
        let unrelated = temp.path().join("state.vscdb");
        create_item_table(&unrelated, &[("other-extension", json!({"value":1}))]);

        let err = hide_claude_session("session", vec![unrelated]).unwrap_err();
        assert!(err.contains("No writable Claude VS Code extension state store"));
    }

    #[test]
    fn copilot_classifier_distinguishes_recent_orphan_and_archived() {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().join("workspaceStorage").join("abc");
        let chats = workspace.join("chatSessions");
        std::fs::create_dir_all(&chats).unwrap();
        let db = workspace.join("state.vscdb");
        let archived_resource = format!(
            "{COPILOT_LOCAL_RESOURCE_PREFIX}{}",
            BASE64_STANDARD.encode("archived")
        );
        let pinned_resource = local_chat_resource("pinned");
        let both_resource = local_chat_resource("both");
        create_item_table(
            &db,
            &[
                (
                    COPILOT_CHAT_INDEX_KEY,
                    json!({"entries":{"recent":{},"pinned":{},"both":{}}}),
                ),
                (
                    COPILOT_AGENT_STATE_KEY,
                    json!([
                        {"resource":archived_resource,"archived":true},
                        {"resource":pinned_resource,"pinned":true},
                        {"resource":both_resource,"archived":true,"pinned":true}
                    ]),
                ),
            ],
        );
        let classifier = CopilotClassifier::new("copilot");

        assert_eq!(
            classifier.classify(&session(
                &chats.join("recent.jsonl"),
                "recent",
                Some(COPILOT_VSCODE_ENTRYPOINT)
            )),
            (false, false, false)
        );
        assert_eq!(
            classifier.classify(&session(
                &chats.join("orphan.jsonl"),
                "orphan",
                Some(COPILOT_VSCODE_ENTRYPOINT)
            )),
            (true, false, false)
        );
        assert_eq!(
            classifier.classify(&session(
                &chats.join("archived.jsonl"),
                "archived",
                Some(COPILOT_VSCODE_ENTRYPOINT)
            )),
            (false, true, false),
            "archive must take precedence over absence from the recent index"
        );
        assert_eq!(
            classifier.classify(&session(
                &chats.join("pinned.jsonl"),
                "pinned",
                Some(COPILOT_VSCODE_ENTRYPOINT)
            )),
            (false, false, true)
        );
        assert_eq!(
            classifier.classify(&session(
                &chats.join("both.jsonl"),
                "both",
                Some(COPILOT_VSCODE_ENTRYPOINT)
            )),
            (false, true, true),
            "pinning is independent of archive state"
        );
        assert_eq!(
            CopilotClassifier::new("claude").classify(&session(
                &chats.join("orphan.jsonl"),
                "orphan",
                Some(COPILOT_VSCODE_ENTRYPOINT)
            )),
            (false, false, false)
        );
    }

    #[test]
    fn copilot_target_wrapper_reloads_lifecycle_state_for_each_command() {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().join("workspaceStorage").join("targeted");
        let chats = workspace.join("chatSessions");
        std::fs::create_dir_all(&chats).unwrap();
        let db = workspace.join("state.vscdb");
        create_item_table(
            &db,
            &[
                (COPILOT_CHAT_INDEX_KEY, json!({"entries":{"target":{}}})),
                (COPILOT_AGENT_STATE_KEY, json!([])),
            ],
        );
        let target = session(
            &chats.join("target.jsonl"),
            "target",
            Some(COPILOT_VSCODE_ENTRYPOINT),
        );
        let first = wrap_session_listing(
            "copilot",
            target.clone(),
            Some("/project".to_string()),
            &HashSet::new(),
            &CopilotClassifier::new("copilot"),
            &HashMap::new(),
        );
        assert!(!first.is_orphan);
        assert!(!first.is_archived);
        assert!(!first.is_pinned);

        let resource = local_chat_resource("target");
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE ItemTable SET value = ?1 WHERE key = ?2",
            (json!({"entries":{}}).to_string(), COPILOT_CHAT_INDEX_KEY),
        )
        .unwrap();
        conn.execute(
            "UPDATE ItemTable SET value = ?1 WHERE key = ?2",
            (
                json!([{"resource":resource,"archived":true,"pinned":true}]).to_string(),
                COPILOT_AGENT_STATE_KEY,
            ),
        )
        .unwrap();

        let refreshed = wrap_session_listing(
            "copilot",
            target,
            Some("/project".to_string()),
            &HashSet::new(),
            &CopilotClassifier::new("copilot"),
            &HashMap::new(),
        );
        assert!(!refreshed.is_orphan, "archive must suppress orphan state");
        assert!(refreshed.is_archived);
        assert!(refreshed.is_pinned);
    }

    #[test]
    fn copilot_archive_updates_only_the_target_and_preserves_state() {
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("state.vscdb");
        let target_resource = local_chat_resource("target");
        let other_resource = local_chat_resource("other");
        create_item_table(
            &db,
            &[(
                COPILOT_AGENT_STATE_KEY,
                json!([
                    {
                        "resource": target_resource,
                        "archived": false,
                        "pinned": true,
                        "read": 100,
                        "future": {"kept": true}
                    },
                    {"resource": other_resource, "archived": true, "read": 200}
                ]),
            )],
        );

        assert!(set_copilot_archive_in_db(&db, "target", true, 1_000).unwrap());
        let conn = Connection::open(&db).unwrap();
        let value: String = conn
            .query_row(
                "SELECT value FROM ItemTable WHERE key = ?1",
                [COPILOT_AGENT_STATE_KEY],
                |row| row.get(0),
            )
            .unwrap();
        let entries: Vec<Value> = serde_json::from_str(&value).unwrap();
        assert_eq!(entries[0]["archived"], true);
        assert_eq!(entries[0]["read"], 1_000);
        assert_eq!(entries[0]["pinned"], true);
        assert_eq!(entries[0]["future"], json!({"kept":true}));
        assert_eq!(entries[1]["archived"], true);
        assert_eq!(entries[1]["read"], 200);
        drop(conn);

        assert!(set_copilot_archive_in_db(&db, "target", false, 2_000).unwrap());
        assert!(!set_copilot_archive_in_db(&db, "target", false, 3_000).unwrap());
        let state = read_workspace_chat_state(&db);
        assert!(!state.archived_ids.contains("target"));
        assert!(state.archived_ids.contains("other"));
    }

    #[test]
    fn copilot_archive_creates_missing_state_but_unarchive_is_a_noop() {
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("state.vscdb");
        create_item_table(&db, &[("unrelated", json!({"kept":true}))]);

        assert!(!set_copilot_archive_in_db(&db, "missing", false, 100).unwrap());
        assert!(set_copilot_archive_in_db(&db, "missing", true, 200).unwrap());
        let state = read_workspace_chat_state(&db);
        assert!(state.archived_ids.contains("missing"));
    }

    #[test]
    fn copilot_archive_identifies_the_owning_editor_from_the_state_path() {
        let root = Path::new("root");
        assert_eq!(
            editor_flavor_for_state_db(&root.join("Code/User/workspaceStorage/abc/state.vscdb")),
            Some(EditorFlavor::Code)
        );
        assert_eq!(
            editor_flavor_for_state_db(
                &root.join("Code - Insiders/User/workspaceStorage/abc/state.vscdb")
            ),
            Some(EditorFlavor::CodeInsiders)
        );
        assert_eq!(
            editor_flavor_for_state_db(
                &root.join("VSCodium/User/workspaceStorage/abc/state.vscdb")
            ),
            Some(EditorFlavor::Vscodium)
        );
        assert_eq!(
            editor_flavor_for_state_db(&root.join("Code/User/globalStorage/state.vscdb")),
            Some(EditorFlavor::Code)
        );
        assert_eq!(
            editor_flavor_for_state_db(&root.join("unknown/state.vscdb")),
            None
        );
    }

    #[test]
    fn copilot_archive_identifies_a_redirected_editor_user_data_root() {
        let temp = TempDir::new().unwrap();
        let physical_user = temp.path().join("Visual Studio Code").join("User");
        let db = physical_user.join("globalStorage").join("state.vscdb");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        std::fs::write(&db, "").unwrap();
        let known_roots = vec![(physical_user.canonicalize().unwrap(), EditorFlavor::Code)];

        assert_eq!(
            editor_flavor_for_state_db_in(&db, &known_roots),
            Some(EditorFlavor::Code)
        );
    }

    #[test]
    fn copilot_empty_window_session_resolves_global_state_database() {
        let temp = TempDir::new().unwrap();
        let global = temp.path().join("User").join("globalStorage");
        let chats = global.join("emptyWindowChatSessions");
        std::fs::create_dir_all(&chats).unwrap();
        let db = global.join("state.vscdb");
        create_item_table(&db, &[]);
        let session = chats.join("session.jsonl");
        std::fs::write(&session, "{}").unwrap();

        assert_eq!(
            copilot_workspace_state_db(&session.to_string_lossy()),
            Some(db)
        );
    }

    #[test]
    fn copilot_missing_recent_index_does_not_guess_orphan() {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().join("workspaceStorage").join("unknown");
        let chats = workspace.join("chatSessions");
        std::fs::create_dir_all(&chats).unwrap();
        create_item_table(
            &workspace.join("state.vscdb"),
            &[(COPILOT_AGENT_STATE_KEY, json!([]))],
        );

        let result = CopilotClassifier::new("copilot").classify(&session(
            &chats.join("unknown.jsonl"),
            "unknown",
            Some(COPILOT_VSCODE_ENTRYPOINT),
        ));
        assert_eq!(result, (false, false, false));
    }

    #[test]
    fn teleport_scan_skips_listed_non_stubs_and_oversized_files() {
        let temp = TempDir::new().unwrap();
        let listed_path = temp.path().join("listed.jsonl");
        let teleport_path = temp.path().join("redirect.jsonl");
        std::fs::write(
            &listed_path,
            r#"{"type":"teleported-from","remoteSessionId":"skip-me"}"#,
        )
        .unwrap();
        std::fs::write(
            &teleport_path,
            "\n{\"type\":\"teleported-from\",\"remoteSessionId\":\"remote-1\"}\n",
        )
        .unwrap();
        std::fs::write(temp.path().join("ordinary.jsonl"), r#"{"type":"user"}"#).unwrap();
        std::fs::write(
            temp.path().join("oversized.jsonl"),
            vec![b'x'; TELEPORT_STUB_MAX_BYTES as usize + 1],
        )
        .unwrap();
        let listed = HashSet::from([listed_path.to_string_lossy().to_string()]);

        let found = scan_teleport_stubs(
            temp.path(),
            &listed,
            Some(r"C:\work\project".to_string()),
            &HashSet::new(),
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].session.actual_session_id, "redirect");
        assert_eq!(found[0].remote_session_id.as_deref(), Some("remote-1"));
        assert_eq!(found[0].project_path.as_deref(), Some(r"C:\work\project"));
        assert!(found[0].is_teleported);
        assert!(!found[0].is_hidden);

        let hidden = HashSet::from(["redirect".to_string()]);
        let found = scan_teleport_stubs(
            temp.path(),
            &listed,
            Some(r"C:\work\project".to_string()),
            &hidden,
        );
        assert_eq!(found.len(), 1);
        assert!(found[0].is_hidden);
    }
}
