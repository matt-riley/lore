//! Maintenance inventory: candidates, exact hygiene markers and rollback.

use std::path::Path;

use lore_core::config::{Limits, ResolvedConfig, ResolvedMaintenance, ResolvedSources};
use lore_core::store::Store;
use protocol::{ForgetParams, RecallParams, RetainParams, Scope};

fn config(dir: &Path) -> ResolvedConfig {
    ResolvedConfig {
        enabled: true,
        config_path: None,
        data_dir: dir.to_path_buf(),
        socket_path: dir.join("test.sock"),
        store_path: dir.join("lore-v2.db"),
        limits: Limits::default(),
        embedding_identity: None,
        embedding: None,
        sources: ResolvedSources {
            roots: Vec::new(),
            sweep_seconds: 60,
            page_entries: 256,
            quantum_bytes: 4 * 1024 * 1024,
            max_record_bytes: 1024 * 1024,
        },
    }
}

fn recall(store: &Store, query: &str, now: i64) -> String {
    store
        .recall(
            &RecallParams {
                query: query.to_string(),
                repository: None,
                include_other_repositories: false,
                limit: Some(5),
                context_bytes: None,
            },
            now,
            5,
            4_096,
            None,
        )
        .expect("recall")
        .context
}

fn forgotten_flag(data_dir: &Path, memory_id: &str) -> i64 {
    let connection =
        rusqlite::Connection::open(data_dir.join("lore-v2.db")).expect("open for flag");
    connection
        .query_row(
            "SELECT forgotten FROM memories WHERE id = ?1",
            rusqlite::params![memory_id],
            |row| row.get(0),
        )
        .expect("flag")
}

fn marker_rows(data_dir: &Path) -> i64 {
    let connection =
        rusqlite::Connection::open(data_dir.join("lore-v2.db")).expect("open for markers");
    connection
        .query_row(
            "SELECT COUNT(*) FROM suppressions WHERE reason LIKE 'hygiene-auto:%'",
            [],
            |row| row.get(0),
        )
        .expect("markers")
}

fn retain(store: &Store, key: &str, content: &str, expires_at_ms: Option<i64>, now: i64) -> String {
    store
        .retain(
            "client-a",
            &RetainParams {
                idempotency_key: key.to_string(),
                kind: "note".to_string(),
                content: content.to_string(),
                scope: Scope::Global,
                repository: None,
                confidence: None,
                expires_at_ms,
                tags: Vec::new(),
                source_session_id: None,
            },
            now,
        )
        .expect("retain")
        .memory_id
}

#[test]
fn hygiene_reports_candidates_and_rolls_back_exactly() {
    let dir = tempfile::tempdir().expect("dir");
    let store = Store::open(&config(dir.path())).expect("open");
    let now = 2_000_000i64;
    let expired = retain(
        &store,
        "hyg-1",
        "Expired note body that must survive rollback.",
        Some(now - 1),
        now - 100,
    );
    let kept = retain(
        &store,
        "hyg-2",
        "Kept note body.",
        Some(now + 60_000),
        now - 100,
    );

    let candidates = store.hygiene_candidates(now, 10).expect("candidates");
    assert_eq!(candidates.len(), 1, "{candidates:?}");
    assert_eq!(candidates[0]["id"], expired);
    assert_ne!(candidates[0]["id"], kept);

    // Inventory defaults: hygiene is disabled, extraction and index upkeep on.
    let maintenance = ResolvedMaintenance::default();
    store
        .maintenance_sync(&maintenance, "global", now)
        .expect("sync");
    let tasks = store.maintenance_tasks("global").expect("tasks");
    assert_eq!(tasks.len(), 9);
    let by_name = |name: &str| tasks.iter().find(|task| task.task == name).expect("task");
    assert!(!by_name("memoryHygiene").enabled);
    assert!(by_name("deferredExtraction").enabled);
    assert!(by_name("indexUpkeep").enabled);
    assert!(!by_name("extractionRevalidation").enabled);
    assert_eq!(by_name("extractionRevalidation").cadence_seconds, 86_400);

    // A scheduled claim runs once; the second claim is refused while active.
    let run_id = store
        .maintenance_claim("memoryHygiene", "global", "manual", false, now)
        .expect("claim")
        .expect("claimed");
    assert!(
        store
            .maintenance_claim("memoryHygiene", "global", "manual", false, now)
            .expect("second claim")
            .is_none(),
        "one active claim per task and scope"
    );

    let marker = format!("hygiene-auto:{run_id}");
    let applied = store
        .hygiene_apply(&candidates, &marker, now)
        .expect("apply");
    assert_eq!(applied, 1);
    // Expiry hides the row from recall either way; the proof is the exact
    // forgotten/suppression marker lifecycle.
    assert_eq!(
        forgotten_flag(dir.path(), &expired),
        1,
        "apply marks the row"
    );
    assert_eq!(marker_rows(dir.path()), 1, "apply records its marker");
    assert!(recall(&store, "Kept note body", now).contains("Kept note body"));

    // The run records the exact marker and candidates for rollback.
    store
        .maintenance_finish(
            &run_id,
            "complete",
            applied as i64,
            0,
            0,
            Some(serde_json::json!({ "marker": marker, "applied": candidates })),
            now,
        )
        .expect("finish");

    // Content is preserved, not blanked, so rollback is byte-exact.
    let content: String = {
        let connection = rusqlite::Connection::open(config(dir.path()).store_path).expect("db");
        connection
            .query_row(
                "SELECT content FROM memories WHERE id = ?1",
                rusqlite::params![expired],
                |row| row.get(0),
            )
            .expect("content")
    };
    assert_eq!(content, "Expired note body that must survive rollback.");

    let restored = store.hygiene_rollback(&run_id).expect("rollback");
    assert_eq!(restored, 1);
    assert_eq!(
        forgotten_flag(dir.path(), &expired),
        0,
        "rollback un-forgets"
    );
    assert_eq!(marker_rows(dir.path()), 0, "rollback removes its marker");

    // The due time advanced by the cadence, so a sleeping daemon coalesces
    // missed intervals into one run on wake.
    let tasks = store.maintenance_tasks("global").expect("tasks");
    let hygiene = tasks
        .iter()
        .find(|task| task.task == "memoryHygiene")
        .expect("hygiene");
    assert_eq!(hygiene.runs, 1);
    assert!(hygiene.due_ms >= now + 60 * 1000);
}

#[test]
fn explicit_forget_of_a_held_memory_survives_hygiene_rollback() {
    let dir = tempfile::tempdir().expect("dir");
    let store = Store::open(&config(dir.path())).expect("open");
    let now = 2_000_000i64;
    let expired = retain(
        &store,
        "hyg-held",
        "Held note body the user later forgets.",
        Some(now - 1),
        now - 100,
    );
    let candidates = store.hygiene_candidates(now, 10).expect("candidates");
    let maintenance = ResolvedMaintenance::default();
    store
        .maintenance_sync(&maintenance, "global", now)
        .expect("sync");
    let run_id = store
        .maintenance_claim("memoryHygiene", "global", "manual", false, now)
        .expect("claim")
        .expect("claimed");
    let marker = format!("hygiene-auto:{run_id}");
    store
        .hygiene_apply(&candidates, &marker, now)
        .expect("apply");
    store
        .maintenance_finish(
            &run_id,
            "complete",
            1,
            0,
            0,
            Some(serde_json::json!({ "marker": marker, "applied": candidates })),
            now,
        )
        .expect("finish");

    // The user now forgets the held row explicitly.
    let forget = store
        .forget(
            "client-a",
            &ForgetParams {
                idempotency_key: "forget-held".to_string(),
                memory_id: expired.clone(),
                reason: Some("user request".to_string()),
            },
            now,
        )
        .expect("forget");
    assert_eq!(forget.write_result, "forgotten");

    // Rolling back hygiene must not undo the explicit deletion.
    let restored = store.hygiene_rollback(&run_id).expect("rollback");
    assert_eq!(restored, 0, "an explicit forget is not undone by rollback");
    assert_eq!(forgotten_flag(dir.path(), &expired), 1);
    let connection = rusqlite::Connection::open(config(dir.path()).store_path).expect("db");
    let content: String = connection
        .query_row(
            "SELECT content FROM memories WHERE id = ?1",
            rusqlite::params![expired],
            |row| row.get(0),
        )
        .expect("content");
    assert_eq!(content, "", "the explicitly forgotten content is cleared");
}

#[test]
fn hygiene_never_retires_the_longest_lived_copy() {
    let dir = tempfile::tempdir().expect("dir");
    let store = Store::open(&config(dir.path())).expect("open");
    let now = 2_000_000i64;
    let content = "Use the staging bucket for release artifacts.";
    let expired = retain(&store, "dup-1", content, Some(now - 1), now - 300);
    let expiring = retain(&store, "dup-2", content, Some(now + 60_000), now - 200);
    let permanent = retain(&store, "dup-3", content, None, now - 100);

    let candidates = store.hygiene_candidates(now, 10).expect("candidates");
    let ids: Vec<&str> = candidates
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .collect();
    assert_eq!(ids, [expired.as_str(), expiring.as_str()]);

    store
        .hygiene_apply(&candidates, "hygiene-auto:test", now)
        .expect("apply");
    assert_eq!(forgotten_flag(dir.path(), &permanent), 0);
    assert!(recall(&store, "staging bucket release", now).contains(content));
}

#[test]
fn hygiene_skips_a_candidate_that_changed_after_the_read() {
    let dir = tempfile::tempdir().expect("dir");
    let store = Store::open(&config(dir.path())).expect("open");
    let now = 2_000_000i64;
    let id = retain(&store, "stale-1", "Rotates weekly.", Some(now - 1), now - 9);
    let mut candidates = store.hygiene_candidates(now, 10).expect("candidates");
    candidates[0]["revision"] = 999.into();
    let applied = store
        .hygiene_apply(&candidates, "hygiene-auto:test", now)
        .expect("apply");
    assert_eq!(applied, 0);
    assert_eq!(forgotten_flag(dir.path(), &id), 0);
    assert_eq!(marker_rows(dir.path()), 0);
}

#[test]
fn a_run_left_open_by_a_dead_daemon_does_not_block_its_task() {
    let dir = tempfile::tempdir().expect("dir");
    let store = Store::open(&config(dir.path())).expect("open");
    let claim = |now| {
        store
            .maintenance_claim("indexUpkeep", "global", "scheduled", false, now)
            .expect("claim")
    };
    assert!(claim(1_000).is_some());
    assert!(claim(2_000).is_none());
    assert_eq!(store.maintenance_close_orphans(3_000).expect("close"), 1);
    assert!(claim(4_000).is_some());
}
