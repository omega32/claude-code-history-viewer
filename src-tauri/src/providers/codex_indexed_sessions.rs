use super::{
    exact_rollout_path_provenance, get_base_path, indexed_rollout_selection,
    is_canonical_session_id, is_discoverable_rollout, is_plain_rollout, metadata_cache_path,
    read_rollout_bytes, rollout_file_identity, session_info_fingerprint,
    session_metadata_cache_key,
    session_source::{bounded_header, source_from_header},
    state_db_path, CodexSessionMetadataCache, CodexSessionSource, SessionInfoFingerprint,
    SESSION_METADATA_CACHE_VERSION, STATE_DB_FILENAME,
};
use crate::utils::is_symlink_or_reparse;
use rusqlite::{Connection, OpenFlags};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const MAX_IDS: usize = 32_768;
const MAX_HEADER_PROBES: usize = 32;
const MAX_CACHE_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn indexed_session_ids() -> Vec<String> {
    get_base_path()
        .and_then(|base| checkpoint_ids(Path::new(&base)))
        .unwrap_or_default()
}

fn checkpoint_ids(base: &Path) -> Option<Vec<String>> {
    if !base.is_absolute() {
        return None;
    }
    let path = state_db_path(base.to_str()?);
    let journal = base.join(format!("{STATE_DB_FILENAME}-journal"));
    let metadata = fs::symlink_metadata(&path).ok()?;
    if !metadata.is_file() || is_symlink_or_reparse(&metadata) || journal.try_exists().ok()? {
        return None;
    }
    let before = session_info_fingerprint(&path)?;
    // SQLite's ordinary read-only mode can create WAL/SHM files even for a SELECT.
    // A checkpoint may omit new IDs; consumers verify every candidate in live state.
    let uri = format!("file:{}?immutable=1", urlencoding::encode(path.to_str()?));
    let conn = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()?;
    let ordinary_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_list WHERE schema='main' AND name='threads' AND type='table')",
        [], |row| row.get(0),
    ).ok()?;
    if !ordinary_table {
        return None;
    }
    let mut statement = conn.prepare("SELECT CASE WHEN typeof(id) = 'text' AND octet_length(id) = 36 THEN id END FROM main.threads LIMIT ?1").ok()?;
    let mut rows = statement.query([i64::try_from(MAX_IDS + 1).ok()?]).ok()?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next().ok()? {
        let id: String = row.get(0).ok()?;
        if ids.len() == MAX_IDS || !is_canonical_session_id(&id) {
            return None;
        }
        ids.push(id);
    }
    ids.sort_unstable();
    if ids.windows(2).any(|pair| pair[0] == pair[1])
        || session_info_fingerprint(&path)? != before
        || journal.try_exists().ok()?
    {
        return None;
    }
    Some(ids)
}

fn discovery_fingerprints(base: &Path) -> Option<BTreeMap<PathBuf, SessionInfoFingerprint>> {
    let mut files = BTreeMap::new();
    let mut entries = 0;
    for root in [base.join("sessions"), base.join("archived_sessions")] {
        match fs::symlink_metadata(&root) {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Ok(meta) if meta.is_dir() && !is_symlink_or_reparse(&meta) => {}
            _ => return None,
        }
        for entry in WalkDir::new(root).min_depth(1) {
            entries += 1;
            if entries > MAX_IDS {
                return None;
            }
            let entry = entry.ok()?;
            if entry.file_type().is_file() && is_discoverable_rollout(entry.path()) {
                let fingerprint = session_info_fingerprint(entry.path())?;
                files.insert(entry.into_path(), fingerprint);
            }
        }
    }
    Some(files)
}

fn bounded_cache(base: &Path) -> Option<CodexSessionMetadataCache> {
    let Ok(file) = File::open(metadata_cache_path(base)) else {
        return Some(CodexSessionMetadataCache::default());
    };
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if u64::try_from(bytes.len()).ok()? > MAX_CACHE_BYTES {
        return None;
    }
    Some(
        serde_json::from_slice::<CodexSessionMetadataCache>(&bytes)
            .ok()
            .filter(|cache| cache.version == SESSION_METADATA_CACHE_VERSION)
            .unwrap_or_default(),
    )
}

fn unique_project_in_discovery(
    base: &Path,
    selected: &Path,
    id: &str,
    files: &BTreeMap<PathBuf, SessionInfoFingerprint>,
) -> Option<CodexSessionSource> {
    let selected_fingerprint = files.get(selected)?;
    let archived = exact_rollout_path_provenance(base, selected.to_str()?).ok()??;
    if !is_plain_rollout(selected) {
        return None;
    }
    // Admission starts by mapping the whole plain file. Only the first session_meta
    // can reject a row or change its identity, project and ancestry; later malformed
    // JSON is skipped by the listing parser.
    let mapped_size = read_rollout_bytes(selected).ok()?.len();
    if u64::try_from(mapped_size).ok()? != selected_fingerprint.file_size {
        return None;
    }
    let current = bounded_header(selected).ok()??;
    if current.session_id != id {
        return None;
    }
    let mut cache = bounded_cache(base)?;
    let selected_key = session_metadata_cache_key(base, selected)?;
    let identity = rollout_file_identity(selected);
    if cache
        .entries
        .get(&selected_key)
        .filter(|entry| entry.fingerprint == *selected_fingerprint)
        .is_some_and(|entry| {
            let info = &entry.info;
            info.session_id != id
                || info.message_count > mapped_size
                || info.cwd != current.cwd
                || info.history_mode != current.history_mode
                || info.history_base != current.history_base
                || info.first_ordinal != current.first_ordinal
                || info.rollout_id.as_ref() != identity.as_ref().map(|file| &file.rollout_id)
        })
    {
        return None;
    }
    let grouped = current.history_mode.as_deref() == Some("paginated") && identity.is_some();
    let mut probes = 0;
    for (path, fingerprint) in files {
        if path == selected {
            continue;
        }
        let key = session_metadata_cache_key(base, path)?;
        let (same_id, other_grouped) = if let Some(hit) = cache
            .entries
            .get(&key)
            .filter(|hit| hit.fingerprint == *fingerprint)
        {
            (
                hit.info.session_id == id,
                hit.info.history_mode.as_deref() == Some("paginated")
                    && hit.info.rollout_id.is_some(),
            )
        } else {
            probes += 1;
            if probes > MAX_HEADER_PROBES {
                return None;
            }
            let header = bounded_header(path).ok()??;
            if header.session_id.is_empty() {
                return None;
            }
            (
                header.session_id == id,
                header.history_mode.as_deref() == Some("paginated")
                    && rollout_file_identity(path).is_some(),
            )
        };
        if same_id && !(grouped && other_grouped) {
            return None;
        }
    }
    source_from_header(base, selected, archived, true, current, Some(&mut cache))
}

pub(crate) fn unique_indexed_project_source(id: &str) -> Option<CodexSessionSource> {
    checked_indexed_project(id, || {})
}

fn checked_indexed_project(id: &str, after_proof: impl FnOnce()) -> Option<CodexSessionSource> {
    if !is_canonical_session_id(id) {
        return None;
    }
    let base = PathBuf::from(get_base_path()?);
    if !base.is_absolute() {
        return None;
    }
    let (selection, path) = indexed_rollout_selection(&base, id)?;
    let archived = exact_rollout_path_provenance(&base, path.to_str()?).ok()??;
    let canonical = path.canonicalize().ok()?;
    let files = discovery_fingerprints(&base)?;
    let mut source = unique_project_in_discovery(&base, &path, id, &files);
    after_proof();
    let observed_files = discovery_fingerprints(&base)?;
    if files != observed_files {
        // A live writer may append during discovery. Rebuild both proofs against
        // the new bytes once; growth alone never certifies an unchanged header.
        if files.len() != observed_files.len()
            || !files.iter().all(|(file, first)| {
                observed_files.get(file).is_some_and(|last| {
                    last == first || (is_plain_rollout(file) && last.file_size > first.file_size)
                })
            })
        {
            return None;
        }
        let fresh = unique_project_in_discovery(&base, &path, id, &observed_files)?;
        if source.as_ref().is_some_and(|prior| prior != &fresh)
            || observed_files != discovery_fingerprints(&base)?
        {
            return None;
        }
        source = Some(fresh);
    }
    let (confirmed, observed) = indexed_rollout_selection(&base, id)?;
    if selection.rollout_path != confirmed.rollout_path
        || selection.history_mode != confirmed.history_mode
        || path != observed
        || exact_rollout_path_provenance(&base, path.to_str()?).ok()?? != archived
        || path.canonicalize().ok()? != canonical
    {
        return None;
    }
    source
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile_paths::TestProfile;
    use rusqlite::params;
    use serde_json::json;
    use std::io::Write;
    use std::sync::atomic::Ordering;

    const ID: &str = "00000001-1000-4000-8000-000000000000";
    const OTHER: &str = "00000002-1000-4000-8000-000000000000";

    fn profile() -> (TestProfile, PathBuf) {
        let profile = TestProfile::new().unwrap();
        let base = profile.path().join(".codex");
        fs::create_dir_all(base.join("sessions")).unwrap();
        (profile, base)
    }

    #[test]
    fn indexed_ids_only_reads_checkpointed_ids_and_creates_no_sidecars() {
        let (_profile, base) = profile();
        assert_eq!(indexed_session_ids(), Vec::<String>::new());
        assert_eq!(fs::read_dir(&base).unwrap().count(), 1);
        let db = state_db_path(base.to_str().unwrap());
        let writer = Connection::open(&db).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE threads(id TEXT PRIMARY KEY);")
            .unwrap();
        writer
            .execute("INSERT INTO threads VALUES(?1)", [OTHER])
            .unwrap();
        writer
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        writer
            .execute("INSERT INTO threads VALUES(?1)", [ID])
            .unwrap();
        assert_eq!(indexed_session_ids(), [OTHER]);
        drop(writer);
        assert_eq!(fs::read_dir(&base).unwrap().count(), 2);
        assert_eq!(indexed_session_ids(), [ID, OTHER]);
        assert_eq!(fs::read_dir(&base).unwrap().count(), 2);
    }

    #[test]
    fn indexed_ids_only_rejects_malformed_duplicate_and_overflow_rows_as_one_miss() {
        let (_profile, base) = profile();
        let db = Connection::open(state_db_path(base.to_str().unwrap())).unwrap();
        db.execute_batch("CREATE TABLE threads(id);").unwrap();
        db.execute("INSERT INTO threads VALUES(?1)", [ID]).unwrap();
        for invalid in [ID, "wrong", "0000000A-1000-4000-8000-000000000000"] {
            db.execute("INSERT INTO threads VALUES(?1)", [invalid])
                .unwrap();
            assert_eq!(indexed_session_ids(), Vec::<String>::new());
            db.execute_batch("DELETE FROM threads WHERE rowid=2")
                .unwrap();
        }
        db.execute_batch("INSERT INTO threads VALUES(CAST(zeroblob(2097152) AS TEXT))")
            .unwrap();
        assert_eq!(indexed_session_ids(), Vec::<String>::new());
        db.execute_batch("DELETE FROM threads; WITH RECURSIVE ids(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM ids WHERE n<32767) INSERT INTO threads SELECT printf('%08x-0000-4000-8000-000000000000',n) FROM ids;").unwrap();
        assert_eq!(indexed_session_ids().len(), MAX_IDS);
        db.execute("INSERT INTO threads VALUES(?1)", [ID]).unwrap();
        assert_eq!(indexed_session_ids(), Vec::<String>::new());
    }

    fn write_meta(path: &Path, id: &str, mode: Option<&str>) {
        let row = json!({"type":"session_meta","ordinal":0,"payload":{"id":id,"cwd":"C:/fixture","history_mode":mode}});
        fs::write(path, format!("{row}\n")).unwrap();
    }

    fn append_message(path: &Path) {
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(
            file,
            r#"{{"type":"response_item","payload":{{"type":"message"}}}}"#
        )
        .unwrap();
    }

    #[test]
    fn indexed_ids_unique_source_refuses_a_matching_cache_count_that_breaks_listing_admission() {
        let (_profile, base) = profile();
        let root = base.join("sessions");
        let parent = root.join(format!("rollout-2026-12-08T08-00-00-{ID}_{OTHER}.jsonl"));
        write_meta(&parent, ID, Some("paginated"));
        let message = json!({"type":"response_item","ordinal":1,"payload":{"type":"message"}});
        writeln!(
            fs::OpenOptions::new().append(true).open(&parent).unwrap(),
            "{message}"
        )
        .unwrap();
        let current = root.join(format!("rollout-2026-12-08T09-00-00-{ID}.jsonl"));
        let header = json!({
            "type": "session_meta", "ordinal": 2,
            "payload": {
                "id": ID, "cwd": "C:/fixture", "history_mode": "paginated",
                "history_base": {
                    "thread_id": OTHER, "end_ordinal_exclusive": 2,
                    "end_byte_offset": fs::metadata(&parent).unwrap().len()
                }
            }
        });
        fs::write(&current, format!("{header}\n")).unwrap();
        let db = Connection::open(state_db_path(base.to_str().unwrap())).unwrap();
        db.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, history_mode TEXT);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES(?1,?2,'paginated')",
            params![ID, current.to_str().unwrap()],
        )
        .unwrap();

        let before = super::super::load_all_sessions().unwrap();
        assert_eq!(before.len(), 1);
        assert!(unique_indexed_project_source(ID).is_some());
        let mut cache = super::super::load_session_metadata_cache(&base);
        let key = session_metadata_cache_key(&base, &current).unwrap();
        cache.entries.get_mut(&key).unwrap().info.message_count = usize::MAX;
        super::super::save_session_metadata_cache(&base, &cache);
        assert_eq!(super::super::load_all_sessions().unwrap().len(), 0);
        assert!(unique_indexed_project_source(ID).is_none());
    }

    #[test]
    fn indexed_ids_unique_source_rechecks_growth_duplicates_and_selection_at_publication() {
        let (_profile, base) = profile();
        let dir = base.join("sessions");
        let current = dir.join(format!("rollout-2026-12-08T10-00-00-{ID}.jsonl"));
        let previous = dir.join(format!("rollout-2026-12-08T09-00-00-{ID}_{OTHER}.jsonl"));
        write_meta(&current, ID, Some("paginated"));
        write_meta(&previous, ID, Some("paginated"));
        let db = Connection::open(state_db_path(base.to_str().unwrap())).unwrap();
        db.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, history_mode TEXT);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES(?1,?2,'paginated')",
            params![ID, current.to_str().unwrap()],
        )
        .unwrap();
        let expected = unique_indexed_project_source(ID).unwrap();
        let duplicate = dir.join(format!("rollout-2026-12-08T08-00-00-{OTHER}.jsonl"));
        write_meta(&duplicate, OTHER, None);
        let counter = &super::super::SESSION_INFO_PARSE_COUNT;
        append_message(&current);
        counter.store(0, Ordering::SeqCst);
        let grown = checked_indexed_project(ID, || {
            append_message(&current);
            append_message(&duplicate);
        });
        assert_eq!(grown, Some(expected));
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        let changed_project = checked_indexed_project(ID, || {
            let bytes = fs::read_to_string(&current).unwrap();
            fs::write(
                &current,
                bytes.replace("C:/fixture", "C:/different-project"),
            )
            .unwrap();
        });
        assert!(changed_project.is_none());
        let rewritten = checked_indexed_project(ID, || {
            write_meta(&duplicate, ID, None);
            append_message(&duplicate);
            append_message(&duplicate);
        });
        assert!(rewritten.is_none());
        fs::remove_file(&duplicate).unwrap();
        let added = checked_indexed_project(ID, || {
            write_meta(&duplicate, ID, None);
        });
        assert!(added.is_none());
        fs::remove_file(duplicate).unwrap();
        let rotated = checked_indexed_project(ID, || {
            db.execute(
                "UPDATE threads SET rollout_path=?1 WHERE id=?2",
                params![previous.to_str().unwrap(), ID],
            )
            .unwrap();
        });
        assert!(rotated.is_none());
        let next = unique_indexed_project_source(ID).unwrap();
        assert_eq!(
            serde_json::to_value(next).unwrap()["file_path"],
            previous.to_str().unwrap()
        );
    }

    #[test]
    fn indexed_ids_unique_source_catches_unindexed_legacy_duplicates_and_preserves_paginated_grouping(
    ) {
        let (_profile, base) = profile();
        let current = base
            .join("sessions")
            .join(format!("rollout-2026-12-08T10-00-00-{ID}.jsonl"));
        write_meta(&current, ID, Some("paginated"));
        let db = Connection::open(state_db_path(base.to_str().unwrap())).unwrap();
        db.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, history_mode TEXT);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES(?1,?2,'paginated')",
            params![ID, current.to_str().unwrap()],
        )
        .unwrap();
        let archive = base.join("archived_sessions");
        fs::create_dir(&archive).unwrap();
        let previous = archive.join(format!("rollout-2026-12-08T09-00-00-{ID}_{OTHER}.jsonl"));
        write_meta(&previous, ID, Some("paginated"));
        let only = unique_indexed_project_source(ID).unwrap();
        let mut listed = super::super::load_all_sessions().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            only,
            CodexSessionSource::from_listing(listed.pop().unwrap(), true)
        );

        let misleading = archive.join(format!("rollout-2026-12-08T08-00-00-{OTHER}.jsonl"));
        write_meta(&misleading, ID, None);
        assert_eq!(indexed_session_ids(), [ID]);
        assert!(super::super::load_session_metadata_by_id(ID)
            .unwrap()
            .is_some());
        assert!(unique_indexed_project_source(ID).is_none());
        assert_eq!(super::super::load_all_sessions().unwrap().len(), 2);
        assert!(unique_indexed_project_source(ID).is_none());
        fs::remove_file(misleading).unwrap();
        assert!(unique_indexed_project_source(ID).is_some());
        fs::remove_file(current).unwrap();
        assert!(unique_indexed_project_source(ID).is_none());
    }

    #[test]
    fn indexed_ids_unique_source_defers_when_unrelated_identity_evidence_exceeds_the_probe_budget()
    {
        let (_profile, base) = profile();
        let root = base.join("sessions");
        let current = root.join(format!("rollout-2026-12-08T10-00-00-{ID}.jsonl"));
        write_meta(&current, ID, None);
        let db = Connection::open(state_db_path(base.to_str().unwrap())).unwrap();
        db.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, history_mode TEXT);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES(?1,?2,NULL)",
            params![ID, current.to_str().unwrap()],
        )
        .unwrap();
        for i in 0..=MAX_HEADER_PROBES {
            let id = format!("{i:08x}-0000-4000-8000-000000000000");
            write_meta(
                &root.join(format!("rollout-2026-12-08T09-00-00-{id}.jsonl")),
                &id,
                None,
            );
        }
        assert!(unique_indexed_project_source(ID).is_none());
        super::super::load_all_sessions().unwrap();
        assert!(unique_indexed_project_source(ID).is_some());
    }
}
