use super::{CodexRolloutHeader, CodexSessionListing};
use serde::Serialize;
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

const MAX_DECODED_HEADER: u64 = 1024 * 1024;
const MAX_ENCODED_HEADER: u64 = 4 * 1024 * 1024;

#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct CodexSessionSource {
    provider: &'static str,
    actual_session_id: String,
    file_path: String,
    is_hidden: bool,
    is_archived: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_path: Option<String>,
}

impl CodexSessionSource {
    pub(super) fn from_listing(listed: CodexSessionListing, include_project: bool) -> Self {
        Self {
            provider: "codex",
            actual_session_id: listed.session.actual_session_id,
            file_path: listed.session.file_path,
            is_hidden: false,
            is_archived: listed.is_archived,
            project_path: include_project.then_some(listed.project_path),
        }
    }
}

pub(crate) fn load(
    session_id: &str,
    include_project: bool,
) -> Result<Option<CodexSessionSource>, String> {
    if let Some(source) = indexed_source(session_id, include_project) {
        return Ok(Some(source));
    }
    Ok(super::load_session_metadata_by_id(session_id)?
        .map(|row| CodexSessionSource::from_listing(row, include_project)))
}

fn indexed_source(session_id: &str, include_project: bool) -> Option<CodexSessionSource> {
    if !super::is_canonical_session_id(session_id) {
        return None;
    }
    let base = super::get_base_path()?;
    crate::utils::require_absolute_path(&base, "Codex base path").ok()?;
    let base = PathBuf::from(base);
    let (selection, path) = super::indexed_rollout_selection(&base, session_id)?;
    // A readable zstd header alone cannot establish that the full selected carrier decodes.
    if include_project && !super::is_plain_rollout(&path) {
        return None;
    }
    let path_text = path.to_str()?;
    let archived = super::exact_rollout_path_provenance(&base, path_text).ok()??;
    let canonical_path = path.canonicalize().ok()?;
    let before = super::session_info_fingerprint(&path)?;
    let header = bounded_header(&path).ok()??;
    if header.session_id != session_id {
        return None;
    }
    let source = source_from_header(&base, &path, archived, include_project, header, None)?;
    let (confirmed_selection, confirmed_path) =
        super::indexed_rollout_selection(&base, session_id)?;
    if selection.rollout_path != confirmed_selection.rollout_path
        || selection.history_mode != confirmed_selection.history_mode
        || path != confirmed_path
        || super::exact_rollout_path_provenance(&base, path_text).ok()?? != archived
        || path.canonicalize().ok()? != canonical_path
        || super::session_info_fingerprint(&path)? != before
    {
        return None;
    }
    Some(source)
}

pub(super) fn source_from_header(
    base: &Path,
    path: &Path,
    archived: bool,
    include_project: bool,
    header: CodexRolloutHeader,
    cached: Option<&mut super::CodexSessionMetadataCache>,
) -> Option<CodexSessionSource> {
    if !supported_header(path, &header) {
        return None;
    }
    let project_path = if include_project {
        let cwd = header.cwd.filter(|cwd| !cwd.trim().is_empty())?;
        if let Some(bound) = header.history_base.as_ref() {
            if header.history_mode.as_deref() != Some("paginated") {
                return None;
            }
            let mut from_disk;
            let cache = if let Some(cache) = cached {
                cache
            } else {
                from_disk = super::load_session_metadata_cache(base);
                &mut from_disk
            };
            let ancestor = super::logical_session_ancestor(
                base,
                path,
                &header.session_id,
                header.first_ordinal,
                Some(bound),
                cache,
                &mut HashSet::new(),
            )
            .ok()??;
            // The full listing checks its summed message count. Each selected record uses
            // at least one byte, so the physical extent safely bounds the omitted count.
            ancestor
                .message_count
                .checked_add(usize::try_from(std::fs::metadata(path).ok()?.len()).ok()?)?;
        }
        Some(cwd)
    } else {
        None
    };
    Some(CodexSessionSource {
        provider: "codex",
        actual_session_id: header.session_id,
        file_path: path.to_str()?.to_string(),
        is_hidden: false,
        is_archived: archived,
        project_path,
    })
}

fn supported_header(path: &Path, header: &CodexRolloutHeader) -> bool {
    match header.history_mode.as_deref() {
        None => true,
        Some("paginated") => {
            super::rollout_file_identity(path)
                .is_some_and(|identity| identity.thread_id == header.session_id)
                && header.history_base.as_ref().map_or(true, |base| {
                    header.first_ordinal == Some(base.end_ordinal_exclusive)
                })
        }
        Some(_) => false,
    }
}

pub(super) fn bounded_header(path: &Path) -> Result<Option<CodexRolloutHeader>, String> {
    let file = File::open(path).map_err(|error| error.to_string())?;
    if super::is_plain_rollout(path) {
        header_from_reader(file)
    } else {
        let decoder =
            zstd::Decoder::new(file.take(MAX_ENCODED_HEADER)).map_err(|error| error.to_string())?;
        header_from_reader(decoder)
    }
}

fn header_from_reader(reader: impl Read) -> Result<Option<CodexRolloutHeader>, String> {
    let mut reader = BufReader::new(reader.take(MAX_DECODED_HEADER));
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader
            .read_until(b'\n', &mut line)
            .map_err(|error| error.to_string())?
            == 0
            || !line.ends_with(b"\n")
        {
            return Ok(None);
        }
        if let Some(header) = super::parse_rollout_header(&line)? {
            return Ok(Some(header));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile_paths::TestProfile;
    use crate::providers::codex::{self, SESSION_INFO_PARSE_COUNT};
    use rusqlite::{params, Connection};
    use serde_json::{json, Value};
    use std::fmt::Write;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;

    const ID: &str = "01a0bb2f-24a5-7712-8e2d-dbf43a5057d6";
    const OTHER: &str = "01a0903e-6b82-7df3-8892-5e67623a4b9c";

    fn fixture(archived: bool) -> (TestProfile, PathBuf) {
        let profile = TestProfile::new().unwrap();
        let root = profile.path().join(".codex").join(if archived {
            "archived_sessions"
        } else {
            "sessions"
        });
        fs::create_dir_all(&root).unwrap();
        let path = root.join(format!("rollout-2026-10-30T10-00-00-{ID}.jsonl"));
        write_rows(&path, &[header(ID), user()]);
        (profile, path)
    }

    fn header(id: &str) -> Value {
        json!({"type":"session_meta","payload":{"id":id,"cwd":"C:/Fixture"}})
    }

    fn user() -> Value {
        json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"fixture"}]}})
    }

    fn write_rows(path: &Path, rows: &[Value]) {
        let mut content = String::new();
        for row in rows {
            writeln!(content, "{row}").unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn select(profile: &TestProfile, path: &Path, mode: Option<&str>) {
        let conn = Connection::open(profile.path().join(".codex/state_5.sqlite")).unwrap();
        conn.execute_batch("CREATE TABLE IF NOT EXISTS threads(id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL, history_mode TEXT);").unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO threads VALUES (?1,?2,?3)",
            params![ID, path.to_string_lossy(), mode],
        )
        .unwrap();
    }

    fn expected() -> Result<Option<CodexSessionSource>, String> {
        Ok(codex::load_session_metadata_by_id(ID)?
            .map(|row| CodexSessionSource::from_listing(row, false)))
    }

    #[test]
    fn session_source_indexed_header_avoids_summary_parsing_and_matches_five_fields() {
        let (profile, path) = fixture(false);
        select(&profile, &path, None);
        let ordinary = expected().unwrap();
        SESSION_INFO_PARSE_COUNT.store(0, Ordering::SeqCst);
        fs::remove_file(
            profile
                .path()
                .join(".codex")
                .join(codex::SESSION_METADATA_CACHE_FILENAME),
        )
        .unwrap();
        let source = load(ID, false).unwrap();
        assert_eq!(source, ordinary);
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 0);
        let fields = serde_json::to_value(source.unwrap()).unwrap();
        assert_eq!(fields.as_object().unwrap().len(), 5);
        assert_eq!(fields["provider"], "codex");
    }

    #[test]
    fn session_source_project_uses_the_current_first_header_without_loading_summaries() {
        let (profile, path) = fixture(true);
        select(&profile, &path, Some("paginated"));
        for directory in ["C:/First", "C:/Moved project"] {
            let mut meta = header(ID);
            meta["ordinal"] = json!(0);
            meta["payload"]["history_mode"] = json!("paginated");
            meta["payload"]["cwd"] = json!(directory);
            write_rows(&path, &[meta, header(OTHER), user()]);
            SESSION_INFO_PARSE_COUNT.store(0, Ordering::SeqCst);
            let source = load(ID, true).unwrap().unwrap();
            assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 0);
            assert_eq!(source.project_path.as_deref(), Some(directory));
            assert!(source.is_archived);
            let listing = codex::load_session_metadata_by_id(ID).unwrap().unwrap();
            assert_eq!(source, CodexSessionSource::from_listing(listing, true));
        }
    }

    #[test]
    fn session_source_project_uses_the_last_context_when_the_header_has_no_cwd() {
        let (profile, path) = fixture(false);
        select(&profile, &path, None);
        let no_cwd = json!({"type":"session_meta","payload":{"id":ID}});
        let context = |cwd: &str| json!({"type":"turn_context","payload":{"cwd":cwd}});
        write_rows(
            &path,
            &[no_cwd.clone(), context("C:/Old"), context("C:/Current")],
        );
        assert!(indexed_source(ID, true).is_none());
        assert!(codex::unique_indexed_project_source(ID).is_none());
        assert_eq!(
            load(ID, true).unwrap().unwrap().project_path.as_deref(),
            Some("C:/Current")
        );
        write_rows(&path, &[no_cwd, user()]);
        assert_eq!(
            load(ID, true).unwrap().unwrap().project_path.as_deref(),
            Some("unknown")
        );
    }

    #[test]
    fn session_source_archived_and_compressed_twin_precedence_matches_metadata() {
        let (profile, path) = fixture(true);
        let bytes = fs::read(&path).unwrap();
        let compressed = path.with_extension("jsonl.zst");
        fs::write(&compressed, zstd::encode_all(bytes.as_slice(), 1).unwrap()).unwrap();
        select(&profile, &path, None);
        assert_eq!(load(ID, false), expected());
        assert_eq!(
            load(ID, false).unwrap().unwrap().file_path,
            path.to_string_lossy()
        );
        fs::remove_file(&path).unwrap();
        assert_eq!(load(ID, false), expected());
        let source = load(ID, false).unwrap().unwrap();
        assert_eq!(source.file_path, compressed.to_string_lossy());
        assert!(source.is_archived);
        assert!(indexed_source(ID, true).is_none());
        let listing = codex::load_session_metadata_by_id(ID).unwrap().unwrap();
        assert_eq!(
            load(ID, true).unwrap().unwrap(),
            CodexSessionSource::from_listing(listing, true)
        );
        fs::write(&path, bytes).unwrap();
        select(&profile, &compressed, None);
        assert_eq!(
            load(ID, false).unwrap().unwrap().file_path,
            path.to_string_lossy()
        );
    }

    #[test]
    fn session_source_fallback_preserves_metaless_no_index_and_ambiguity() {
        let (profile, path) = fixture(false);
        assert_eq!(load(ID, false), expected());
        write_rows(&path, &[user()]);
        assert_eq!(load(ID, false), expected());
        assert!(load(ID, false).unwrap().is_some());
        select(&profile, &path, None);
        assert_eq!(load(ID, false), expected());
        fs::remove_file(profile.path().join(".codex/state_5.sqlite")).unwrap();
        let other = path.with_file_name(format!("rollout-2026-10-30T11-00-00-{ID}.jsonl"));
        fs::copy(&path, other).unwrap();
        assert_eq!(load(ID, false), expected());
        assert!(load(ID, false).unwrap_err().contains("ambiguous"));
        assert!(load(ID, true).unwrap_err().contains("ambiguous"));
    }

    #[test]
    fn session_source_first_header_and_native_id_mismatch_do_not_guess() {
        let (profile, path) = fixture(false);
        select(&profile, &path, None);
        write_rows(&path, &[header(OTHER), header(ID), user()]);
        assert_eq!(load(ID, false), expected());
        assert!(load(ID, false).unwrap().is_none());
        write_rows(&path, &[header(ID), header(OTHER), user()]);
        assert_eq!(load(ID, false), expected());
        assert!(load(ID, false).unwrap().is_some());
    }

    #[test]
    fn session_source_missing_selected_paginated_carrier_does_not_resurrect() {
        let (profile, path) = fixture(false);
        let missing =
            path.with_file_name(format!("rollout-2026-10-30T11-00-00-{ID}_{OTHER}.jsonl"));
        select(&profile, &missing, Some("paginated"));
        assert_eq!(load(ID, false), expected());
        assert!(load(ID, false).unwrap().is_none());
    }

    #[test]
    fn session_source_paginated_header_with_null_sqlite_mode_avoids_ancestry_summary_work() {
        let (profile, path) = fixture(false);
        let mut meta = header(ID);
        meta["ordinal"] = json!(0);
        meta["payload"]["history_mode"] = json!("paginated");
        write_rows(&path, &[meta, user()]);
        #[cfg(windows)]
        let selected = PathBuf::from(format!(r"\\?\{}", path.display()));
        #[cfg(not(windows))]
        let selected = path.clone();
        select(&profile, &selected, None);
        SESSION_INFO_PARSE_COUNT.store(0, Ordering::SeqCst);
        let fast = load(ID, false).unwrap();
        assert_eq!(SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst), 0);
        assert_eq!(fast, expected().unwrap());
    }

    #[test]
    fn session_source_header_prefix_bounds_and_torn_lines_fall_back_without_changing_availability()
    {
        let (profile, path) = fixture(false);
        select(&profile, &path, None);
        let row = format!("{}\n", header(ID));
        let padding = usize::try_from(MAX_DECODED_HEADER).unwrap() - row.len();
        let at_bound = " ".repeat(padding) + &row;
        assert!(header_from_reader(at_bound.as_bytes()).unwrap().is_some());
        let oversized = " ".repeat(padding + 1) + &row;
        assert!(header_from_reader(oversized.as_bytes()).unwrap().is_none());
        for bytes in [
            oversized,
            header(ID).to_string(),
            format!("not-json\n{{\"type\":\"session_meta\"}}\n{row}"),
        ] {
            fs::write(&path, bytes).unwrap();
            assert!(indexed_source(ID, false).is_none());
            assert_eq!(load(ID, false), expected());
        }
    }

    #[test]
    fn session_source_encoded_header_limit_preserves_full_compressed_fallback() {
        let (profile, path) = fixture(false);
        let content = fs::read(&path).unwrap();
        let compressed = path.with_extension("jsonl.zst");
        let skip = u32::try_from(MAX_ENCODED_HEADER).unwrap();
        let mut bytes = vec![0x50, 0x2a, 0x4d, 0x18];
        bytes.extend_from_slice(&skip.to_le_bytes());
        bytes.resize(bytes.len() + usize::try_from(skip).unwrap(), 0);
        bytes.extend(zstd::encode_all(content.as_slice(), 1).unwrap());
        fs::write(&compressed, bytes).unwrap();
        fs::remove_file(&path).unwrap();
        select(&profile, &path, None);
        assert!(indexed_source(ID, false).is_none());
        assert_eq!(load(ID, false), expected());
        assert!(load(ID, false).unwrap().is_some());
    }

    #[test]
    fn session_source_unsafe_plain_twin_does_not_choose_compressed_or_escape_root() {
        let (profile, path) = fixture(false);
        let compressed = path.with_extension("jsonl.zst");
        fs::write(
            &compressed,
            zstd::encode_all(fs::read(&path).unwrap().as_slice(), 1).unwrap(),
        )
        .unwrap();
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        select(&profile, &compressed, Some("paginated"));
        assert!(indexed_source(ID, false).is_none());
        assert_eq!(load(ID, false), expected());
        assert!(load(ID, false).unwrap().is_none());
        let outside = profile
            .path()
            .join(format!("rollout-2026-10-30T10-00-00-{ID}.jsonl"));
        write_rows(&outside, &[header(ID), user()]);
        select(&profile, &outside, Some("paginated"));
        assert!(indexed_source(ID, false).is_none());
        assert_eq!(load(ID, false), expected());
        assert!(load(ID, false).unwrap().is_none());
    }

    #[test]
    fn session_source_selected_rotation_and_archive_change_are_live() {
        let (profile, path) = fixture(false);
        select(&profile, &path, None);
        let first = load(ID, false).unwrap().unwrap();
        let archive = profile.path().join(".codex").join("archived_sessions");
        fs::create_dir_all(&archive).unwrap();
        let next = archive.join(format!("rollout-2026-10-30T11-00-00-{ID}_{OTHER}.jsonl"));
        fs::copy(&path, &next).unwrap();
        select(&profile, &next, None);
        let second = load(ID, false).unwrap().unwrap();
        assert_ne!(first.file_path, second.file_path);
        assert!(!first.is_archived);
        assert!(second.is_archived);
        assert_eq!(Some(second), expected().unwrap());
    }

    #[test]
    fn session_source_project_proves_ancestry_without_reparsing_the_growing_current_carrier() {
        let (profile, path) = fixture(false);
        let mut ancestor = header(ID);
        ancestor["ordinal"] = json!(0);
        ancestor["payload"]["history_mode"] = json!("paginated");
        ancestor["payload"]["cwd"] = json!("C:/Ancestor");
        let cutoff = serde_json::to_vec(&ancestor).unwrap().len() + 1;
        let mut meta = header(ID);
        meta["ordinal"] = json!(1);
        meta["payload"]["history_mode"] = json!("paginated");
        meta["payload"]["history_base"] =
            json!({"thread_id":OTHER,"end_byte_offset":cutoff,"end_ordinal_exclusive":1});
        write_rows(&path, &[meta.clone(), user()]);
        select(&profile, &path, Some("paginated"));
        assert!(
            load(ID, false).unwrap().is_some(),
            "source only observes the selected carrier"
        );
        assert!(expected().unwrap().is_none());
        assert!(codex::load_session_metadata_by_path(path.to_str().unwrap()).is_err());
        assert!(codex::load_messages(path.to_str().unwrap()).is_err());
        assert!(load(ID, true).unwrap().is_none());
        let ancestor_path =
            path.with_file_name(format!("rollout-2026-10-30T09-00-00-{ID}_{OTHER}.jsonl"));
        write_rows(&ancestor_path, &[ancestor]);
        write_rows(&path, &[meta.clone(), user(), user()]);
        SESSION_INFO_PARSE_COUNT.store(0, Ordering::SeqCst);
        let source = load(ID, true).unwrap().unwrap();
        assert_eq!(
            SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst),
            1,
            "only the previously uncertified ancestor prefix needs a full metadata parse"
        );
        write_rows(&path, &[meta, user(), user(), user()]);
        SESSION_INFO_PARSE_COUNT.store(0, Ordering::SeqCst);
        assert_eq!(load(ID, true).unwrap().unwrap(), source);
        assert_eq!(
            codex::unique_indexed_project_source(ID).as_ref(),
            Some(&source)
        );
        assert_eq!(
            SESSION_INFO_PARSE_COUNT.load(Ordering::SeqCst),
            0,
            "appending to the current carrier preserves the ancestor prefix proof"
        );
        let listing = codex::load_session_metadata_by_id(ID).unwrap().unwrap();
        assert_eq!(listing.project_path, "C:/Fixture");
        assert_eq!(source, CodexSessionSource::from_listing(listing, true));

        let archive = profile.path().join(".codex/archived_sessions");
        fs::create_dir_all(&archive).unwrap();
        let duplicate = archive.join(ancestor_path.file_name().unwrap());
        fs::copy(&ancestor_path, &duplicate).unwrap();
        assert!(indexed_source(ID, true).is_none());
        assert!(codex::unique_indexed_project_source(ID).is_none());
        assert!(load(ID, true).unwrap().is_none());
        fs::remove_file(&duplicate).unwrap();

        fs::write(&ancestor_path, b"{}\n").unwrap();
        assert!(indexed_source(ID, true).is_none());
        assert!(codex::unique_indexed_project_source(ID).is_none());
        assert!(load(ID, true).unwrap().is_none());
        assert!(load(ID, false).unwrap().is_some());
    }

    #[test]
    fn session_source_project_revalidates_nested_ancestors_after_a_cache_hit() {
        let (profile, current_path) = fixture(false);
        let oldest_id = "01a0903e-6b82-7df3-8892-5e67623a4b9d";
        let ancestor_path = |id: &str| {
            current_path.with_file_name(format!("rollout-2026-10-29T10-00-00-{ID}_{id}.jsonl"))
        };
        let oldest_path = ancestor_path(oldest_id);
        let middle_path = ancestor_path(OTHER);
        let mut page = header(ID);
        page["ordinal"] = json!(0);
        page["payload"]["history_mode"] = json!("paginated");
        write_rows(&oldest_path, &[page.clone()]);
        for (previous_id, previous_path, path, ordinal) in [
            (oldest_id, &oldest_path, &middle_path, 1),
            (OTHER, &middle_path, &current_path, 2),
        ] {
            page["ordinal"] = json!(ordinal);
            page["payload"]["history_base"] = json!({
                "thread_id":previous_id, "end_byte_offset":fs::metadata(previous_path).unwrap().len(),
                "end_ordinal_exclusive":ordinal
            });
            write_rows(path, &[page.clone()]);
        }
        select(&profile, &current_path, Some("paginated"));
        assert!(indexed_source(ID, true).is_some());
        assert!(indexed_source(ID, true).is_some());

        let mut changed = header(ID);
        changed["ordinal"] = json!(9);
        changed["payload"]["history_mode"] = json!("paginated");
        write_rows(&oldest_path, &[changed, user()]);
        assert!(indexed_source(ID, true).is_none());
        assert!(load(ID, true).unwrap().is_none());
        fs::remove_file(&oldest_path).unwrap();
        assert!(indexed_source(ID, true).is_none());
        assert!(load(ID, true).unwrap().is_none());
    }
}
