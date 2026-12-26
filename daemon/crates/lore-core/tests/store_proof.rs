//! Stage-2 store behaviour: policy, receipts, rollback, durability and scope.

use std::path::Path;
use std::time::{Duration, Instant};

use lore_core::config::{Limits, ResolvedConfig};
use lore_core::store::Store;
use protocol::{ForgetParams, RecallParams, RetainParams, Scope};

fn config_with(dir: &Path, limits: Limits) -> ResolvedConfig {
    ResolvedConfig {
        enabled: true,
        config_path: None,
        data_dir: dir.to_path_buf(),
        socket_path: dir.join("test.sock"),
        store_path: dir.join("lore-v2.db"),
        limits,
        embedding_identity: None,
        embedding: None,
        sources: lore_core::config::ResolvedSources {
            roots: Vec::new(),
            sweep_seconds: 60,
            page_entries: 256,
            quantum_bytes: 4 * 1024 * 1024,
            max_record_bytes: 1024 * 1024,
        },
    }
}

fn open(dir: &Path) -> Store {
    Store::open(&config_with(dir, Limits::default())).expect("open store")
}

fn retain(key: &str, content: &str, scope: Scope, repository: Option<&str>) -> RetainParams {
    RetainParams {
        idempotency_key: key.to_string(),
        kind: "note".to_string(),
        content: content.to_string(),
        scope,
        repository: repository.map(str::to_string),
        confidence: None,
        expires_at_ms: None,
        tags: Vec::new(),
        source_session_id: None,
    }
}

fn recall(query: &str) -> RecallParams {
    RecallParams {
        query: query.to_string(),
        repository: None,
        include_other_repositories: false,
        limit: None,
        context_bytes: None,
    }
}

fn remember(store: &Store, key: &str, content: &str) -> String {
    store
        .retain(
            "client-a",
            &retain(key, content, Scope::Global, None),
            1_000,
        )
        .expect("retain")
        .memory_id
}

#[test]
fn retain_and_recall_round_trip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let result = store
        .retain(
            "client-a",
            &retain(
                "key-1",
                "The build uses pnpm workspaces.",
                Scope::Global,
                None,
            ),
            1_000,
        )
        .expect("retain");
    assert_eq!(result.write_result, "created");
    assert_eq!(result.embedding_status, "disabled");
    assert_eq!(result.committed_revision, "1");

    let recalled = store
        .recall(&recall("pnpm workspaces"), 2_000, 6, 8_192, None)
        .expect("recall");
    assert_eq!(recalled.records.len(), 1);
    assert_eq!(recalled.records[0].id, result.memory_id);
    assert_eq!(recalled.records[0].authority, "manual");
    assert_eq!(recalled.memory_revision, "1");
    assert_eq!(recalled.diagnostics.retrieval_mode, "lexical");
    assert_eq!(recalled.diagnostics.cache, "disabled");
    assert!(!recalled.context.is_empty());
}

#[test]
fn idempotent_retries_return_the_original_receipt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let params = retain("key-1", "A durable fact.", Scope::Global, None);
    let first = store.retain("client-a", &params, 1_000).expect("first");
    let second = store.retain("client-a", &params, 2_000).expect("retry");
    assert_eq!(first.memory_id, second.memory_id);
    assert_eq!(first.committed_revision, second.committed_revision);
    assert_eq!(store.status().expect("status").active_memories, 1);

    let conflicting = retain("key-1", "Different content.", Scope::Global, None);
    let error = store
        .retain("client-a", &conflicting, 3_000)
        .expect_err("conflict");
    assert_eq!(error.reason, "IDEMPOTENCY_CONFLICT");

    // A different client may reuse the key independently.
    let other = retain("key-1", "Different content.", Scope::Global, None);
    assert!(store.retain("client-b", &other, 3_000).is_ok());
}

#[test]
fn deep_validation_sees_the_current_index_after_forget() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let memory_id = remember(&store, "one", "Ephemeral content.");
    remember(&store, "two", "Persistent content.");
    for _ in 0..4 {
        assert_eq!(store.admin_validate(true).unwrap()["ok"], true);
    }
    store
        .forget(
            "client-a",
            &ForgetParams {
                idempotency_key: "forget".into(),
                memory_id,
                reason: None,
            },
            2_000,
        )
        .unwrap();
    for _ in 0..4 {
        let result = store.admin_validate(true).unwrap();
        assert_eq!(result["integrity"], "ok");
        assert_eq!(result["activeMemories"], 1);
    }
}

#[test]
fn deep_validation_still_detects_a_damaged_index() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    remember(&store, "one", "Original content.");
    // Corrupt only the fixture's shadow content, leaving the index untouched.
    let db = rusqlite::Connection::open(dir.path().join("lore-v2.db")).unwrap();
    assert_eq!(
        db.execute("UPDATE memory_fts_content SET c0 = 'different'", [])
            .unwrap(),
        1
    );
    let result = store.admin_validate(true).unwrap();
    assert_eq!(result["ok"], false);
    assert_ne!(result["integrity"], "ok");
}

#[test]
fn forget_hides_the_memory_and_is_idempotent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let memory_id = remember(&store, "key-1", "Ephemeral content.");

    let forgotten = store
        .forget(
            "client-a",
            &ForgetParams {
                idempotency_key: "forget-1".to_string(),
                memory_id: memory_id.clone(),
                reason: Some("no longer needed".to_string()),
            },
            2_000,
        )
        .expect("forget");
    assert_eq!(forgotten.write_result, "forgotten");
    assert_eq!(forgotten.committed_revision, "2");
    assert!(
        store
            .recall(&recall("ephemeral"), 3_000, 6, 8_192, None)
            .expect("recall")
            .records
            .is_empty()
    );

    let repeat = store
        .forget(
            "client-a",
            &ForgetParams {
                idempotency_key: "forget-2".to_string(),
                memory_id: memory_id.clone(),
                reason: None,
            },
            3_000,
        )
        .expect("repeat forget");
    assert_eq!(repeat.write_result, "alreadyForgotten");
    assert_eq!(repeat.committed_revision, "2");
    assert_eq!(store.status().expect("status").memory_revision, 2);

    let unknown = store.forget(
        "client-a",
        &ForgetParams {
            idempotency_key: "forget-3".to_string(),
            memory_id: "00000000-0000-4000-8000-000000000001".to_string(),
            reason: None,
        },
        3_000,
    );
    assert_eq!(unknown.expect_err("unknown").reason, "MEMORY_NOT_FOUND");

    // The tombstone removed content, kept the fingerprint and reset counters.
    let independent = rusqlite::Connection::open(dir.path().join("lore-v2.db")).expect("open");
    let (forgotten_flag, content, hash): (i64, String, String) = independent
        .query_row(
            "SELECT forgotten, content, content_hash FROM memories WHERE id = ?1",
            [&memory_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("row");
    assert_eq!(forgotten_flag, 1);
    assert!(content.is_empty());
    assert_eq!(hash.len(), 64);
    let suppressions: i64 = independent
        .query_row("SELECT COUNT(*) FROM suppressions", [], |row| row.get(0))
        .expect("count");
    assert_eq!(suppressions, 1);
    let status = store.status().expect("status");
    assert_eq!(status.active_memories, 0);
    assert_eq!(status.forgotten_memories, 1);

    // The original Retain receipt still replays, but the memory stays hidden.
    let replay = store
        .retain(
            "client-a",
            &retain("key-1", "Ephemeral content.", Scope::Global, None),
            4_000,
        )
        .expect("replay");
    assert_eq!(replay.memory_id, memory_id);
    assert!(
        store
            .recall(&recall("ephemeral"), 4_000, 6, 8_192, None)
            .expect("recall")
            .records
            .is_empty()
    );
}

#[test]
fn scope_policy_blocks_foreign_repositories() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let global = remember(
        &store,
        "g",
        "shared repository detail across all repositories",
    );
    let repo_a = store
        .retain(
            "client-a",
            &retain(
                "a",
                "alpha repository detail",
                Scope::Repo,
                Some("github.com/team/a"),
            ),
            1_000,
        )
        .expect("retain a")
        .memory_id;
    let repo_b = store
        .retain(
            "client-a",
            &retain(
                "b",
                "beta repository detail",
                Scope::Repo,
                Some("github.com/team/b"),
            ),
            1_000,
        )
        .expect("retain b")
        .memory_id;
    let transfer_b = store
        .retain(
            "client-a",
            &retain(
                "tb",
                "beta transferable repository detail lesson",
                Scope::Transferable,
                Some("github.com/team/b"),
            ),
            1_000,
        )
        .expect("retain tb")
        .memory_id;

    let ids = |params: RecallParams, store: &Store| -> Vec<String> {
        store
            .recall(&params, 5_000, 20, 8_192, None)
            .expect("recall")
            .records
            .into_iter()
            .map(|record| record.id)
            .collect()
    };

    let mut query = recall("repository detail");
    let global_only = ids(
        RecallParams {
            repository: None,
            ..query.clone()
        },
        &store,
    );
    assert!(global_only.contains(&global));
    assert!(!global_only.contains(&repo_a));
    assert!(!global_only.contains(&repo_b));

    query.repository = Some("github.com/team/a".to_string());
    let local = ids(query.clone(), &store);
    assert!(local.contains(&global));
    assert!(local.contains(&repo_a));
    assert!(!local.contains(&repo_b));
    assert!(!local.contains(&transfer_b));

    let cross = ids(
        RecallParams {
            include_other_repositories: true,
            ..query.clone()
        },
        &store,
    );
    assert!(cross.contains(&transfer_b));
    assert!(!cross.contains(&repo_b));

    let transferable = ids(recall("transferable lesson"), &store);
    assert!(transferable.is_empty(), "transferable rows stay private");

    let mut cross_transferable = recall("transferable lesson");
    cross_transferable.repository = Some("github.com/team/a".to_string());
    cross_transferable.include_other_repositories = true;
    assert!(ids(cross_transferable, &store).contains(&transfer_b));
}

#[test]
fn expiry_at_exactly_now_is_ineligible() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let mut params = retain("expiring", "temporary guidance", Scope::Global, None);
    params.expires_at_ms = Some(1_000);
    store.retain("client-a", &params, 0).expect("retain");

    let at_expiry = store
        .recall(&recall("temporary"), 1_000, 6, 8_192, None)
        .expect("recall");
    assert!(at_expiry.records.is_empty(), "expiry is exclusive");

    let before_expiry = store
        .recall(&recall("temporary"), 999, 6, 8_192, None)
        .expect("recall");
    assert_eq!(before_expiry.records.len(), 1);

    let expired = store
        .recall(&recall("temporary"), 1_001, 6, 8_192, None)
        .expect("recall");
    assert!(expired.records.is_empty());
}

#[test]
fn failpoint_rolls_back_everything() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let params = retain("rollback", "should not survive", Scope::Global, None);
    let error = store
        .retain_with_failpoint("client-a", &params, 1_000, true)
        .expect_err("injected failure");
    assert_eq!(error.reason, "INJECTED_FAILURE");

    let status = store.status().expect("status");
    assert_eq!(status.active_memories, 0);
    assert_eq!(status.memory_revision, 0);
    assert_eq!(status.receipts, 0);
    assert!(
        store
            .recall(&recall("survive"), 2_000, 6, 8_192, None)
            .expect("recall")
            .records
            .is_empty()
    );

    let retried = store.retain("client-a", &params, 2_000).expect("retry");
    assert_eq!(retried.committed_revision, "1");
}

#[test]
fn fts_metacharacters_unicode_and_ties_are_safe() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let unicode = remember(&store, "u", "naïve café 東京 notes");
    remember(&store, "t1", "identical tie content");
    remember(&store, "t2", "identical tie content");

    for hostile in ["\"", "NEAR(", "OR *", "\"\"", "a\"b", "*", "AND OR NOT"] {
        assert!(
            store
                .recall(&recall(hostile), 5_000, 6, 8_192, None)
                .is_ok(),
            "hostile query must not error: {hostile}"
        );
    }

    let unicode_hits = store
        .recall(&recall("café 東京"), 5_000, 6, 8_192, None)
        .expect("recall");
    assert_eq!(unicode_hits.records.len(), 1);
    assert_eq!(unicode_hits.records[0].id, unicode);

    let first = store
        .recall(&recall("identical tie"), 5_000, 6, 8_192, None)
        .expect("recall");
    let second = store
        .recall(&recall("identical tie"), 5_001, 6, 8_192, None)
        .expect("recall");
    let ids: Vec<String> = first
        .records
        .iter()
        .map(|record| record.id.clone())
        .collect();
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(ids, sorted, "ids break rank ties deterministically");
    assert_eq!(
        ids,
        second
            .records
            .iter()
            .map(|record| record.id.clone())
            .collect::<Vec<_>>()
    );
}

#[test]
fn quota_rejects_new_memories() {
    let dir = tempfile::tempdir().expect("tempdir");
    let limits = Limits {
        max_memories: 1,
        ..Limits::default()
    };
    let store = Store::open(&config_with(dir.path(), limits)).expect("open");
    remember(&store, "one", "first memory");
    let error = store
        .retain(
            "client-a",
            &retain("two", "second memory", Scope::Global, None),
            1_000,
        )
        .expect_err("quota");
    assert_eq!(error.reason, "STORE_QUOTA");
    assert_eq!(error.http, 429);
}

#[test]
fn acknowledged_writes_survive_a_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let memory_id;
    {
        let store = open(dir.path());
        let result = store
            .retain(
                "client-a",
                &retain(
                    "durable",
                    "acknowledged before restart",
                    Scope::Global,
                    None,
                ),
                1_000,
            )
            .expect("retain");
        memory_id = result.memory_id;
        assert_eq!(result.committed_revision, "1");
    }
    let reopened = open(dir.path());
    let recalled = reopened
        .recall(&recall("acknowledged"), 2_000, 6, 8_192, None)
        .expect("recall");
    assert_eq!(recalled.records.len(), 1);
    assert_eq!(recalled.records[0].id, memory_id);
    let replay = reopened
        .retain(
            "client-a",
            &retain(
                "durable",
                "acknowledged before restart",
                Scope::Global,
                None,
            ),
            3_000,
        )
        .expect("replay receipt");
    assert_eq!(replay.memory_id, memory_id);
    assert_eq!(reopened.status().expect("status").memory_revision, 1);
}

#[test]
fn expired_deadline_is_rejected_before_work() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    remember(&store, "one", "some content");
    let past = Instant::now() - Duration::from_millis(1);
    let error = store
        .recall(&recall("some content"), 2_000, 6, 8_192, Some(past))
        .expect_err("deadline");
    assert_eq!(error.reason, "REQUEST_DEADLINE");
    assert_eq!(error.http, 504);
}

#[test]
fn response_context_budget_omits_whole_records() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    remember(&store, "one", "first record content");
    remember(&store, "two", "second record content");
    let recalled = store
        .recall(&recall("record content"), 2_000, 6, 1, None)
        .expect("recall");
    assert_eq!(
        recalled.records.len(),
        2,
        "structured records stay complete"
    );
    assert!(recalled.context.is_empty(), "no partial context row fits");
    assert_eq!(recalled.sections[0].omitted, 2);
}

/// Regression: view requests must never take a second reader while holding
/// one. Two threads doing that on a two-connection pool deadlock each other
/// (each holds one reader and waits for the other's), which wedged the daemon
/// behind its blocking pool while the dashboard polled views.
#[test]
fn concurrent_views_do_not_deadlock_the_reader_pool() {
    use std::sync::Arc;
    use std::sync::mpsc;

    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(Store::open(&config_with(dir.path(), Limits::default())).expect("open"));
    let (sender, receiver) = mpsc::channel();
    let mut handles = Vec::new();
    for worker in 0..8 {
        let store = Arc::clone(&store);
        let sender = sender.clone();
        handles.push(std::thread::spawn(move || {
            for round in 0..25 {
                let result = if (worker + round) % 3 == 0 {
                    store.view_maintenance().map(|_| ())
                } else if (worker + round) % 3 == 1 {
                    store.view_overview(None).map(|_| ())
                } else {
                    store.view_filters().map(|_| ())
                };
                result.expect("view completes");
            }
            let _ = sender.send(worker);
        }));
    }
    drop(sender);
    let mut finished = 0;
    for _ in 0..8 {
        match receiver.recv_timeout(Duration::from_secs(20)) {
            Ok(_) => finished += 1,
            Err(_) => break,
        }
    }
    assert_eq!(
        finished, 8,
        "all view workers must finish; {finished}/8 completed before the deadline (deadlock on the reader pool)"
    );
    for handle in handles {
        handle.join().expect("join");
    }
}

/// Identical copies must not be rendered twice, and hygiene must be able to
/// retire the redundant rows reversibly.
#[test]
fn duplicate_content_is_collapsed_in_recall_and_retired_by_hygiene() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(&config_with(dir.path(), Limits::default())).expect("open");

    let mut ids = Vec::new();
    for key in ["dup-1", "dup-2", "dup-3"] {
        let outcome = store
            .retain(
                "client-dupes",
                &RetainParams {
                    idempotency_key: key.to_string(),
                    kind: "user_preference".to_string(),
                    content: "Always run the schema check before copying rows.".to_string(),
                    scope: Scope::Global,
                    repository: None,
                    tags: Vec::new(),
                    confidence: None,
                    expires_at_ms: None,
                    source_session_id: None,
                },
                1_000,
            )
            .expect("retain");
        ids.push(outcome.memory_id);
    }

    // Recall returns one copy even though the store holds three.
    let params = RecallParams {
        query: "schema check".to_string(),
        repository: None,
        include_other_repositories: false,
        limit: None,
        context_bytes: None,
    };
    let context = store
        .recall(&params, 2_000, 20, 16 * 1024, None)
        .expect("recall");
    let same_line: Vec<&str> = context
        .context
        .lines()
        .filter(|line| line.contains("schema check"))
        .collect();
    assert_eq!(
        same_line.len(),
        1,
        "identical content renders once: {:?}",
        context.context
    );
    let returned: Vec<String> = context
        .records
        .iter()
        .filter(|record| record.content.contains("schema check"))
        .map(|record| record.id.clone())
        .collect();
    assert_eq!(returned.len(), 1, "one record per body: {returned:?}");

    // Hygiene reports the two redundant copies, keeps the oldest, and rolls back.
    let candidates = store.hygiene_candidates(3_000, 50).expect("candidates");
    let duplicates: Vec<&serde_json::Value> = candidates
        .iter()
        .filter(|candidate| candidate["reason"] == "duplicate")
        .collect();
    assert_eq!(duplicates.len(), 2, "{candidates:?}");
    let redundant = duplicates
        .iter()
        .filter_map(|candidate| candidate["id"].as_str())
        .collect::<Vec<_>>();
    // All three were retained in the same millisecond, so the tie-break is the
    // id: the smallest one survives and the other two are redundant.
    let survivor = ids.iter().min().expect("a smallest id").clone();
    assert!(
        !redundant.contains(&survivor.as_str()),
        "the tie-break keeper survives: {redundant:?}"
    );
    for id in &ids {
        if id != &survivor {
            assert!(
                redundant.contains(&id.as_str()),
                "{id} is redundant: {redundant:?}"
            );
        }
    }

    // A hygiene apply belongs to a claimed run so its marker can be rolled back.
    let run_id = store
        .maintenance_claim("memoryHygiene", "global", "manual", false, 3_500)
        .expect("claim")
        .expect("a free claim");
    let applied = store
        .hygiene_apply(&candidates, &format!("hygiene-auto:{run_id}"), 4_000)
        .expect("apply");
    assert_eq!(applied, 2);
    // The runner records the marker and the applied ids on the run, and that
    // record is what rollback replays.
    store
        .maintenance_finish(
            &run_id,
            "complete",
            applied as i64,
            0,
            0,
            Some(serde_json::json!({
                "marker": format!("hygiene-auto:{run_id}"),
                "applied": candidates,
            })),
            4_100,
        )
        .expect("finish");
    let connection =
        rusqlite::Connection::open(&config_with(dir.path(), Limits::default()).store_path)
            .expect("open store");
    let forgotten: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM memories WHERE content LIKE 'Always run the schema check%' AND forgotten = 1",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(forgotten, 2, "redundant copies are forgotten");

    let restored = store.hygiene_rollback(&run_id).expect("rollback");
    assert_eq!(restored, 2, "the exact marker rolls back both copies");
    let active: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM memories WHERE content LIKE 'Always run the schema check%' AND forgotten = 0",
            [],
            |row| row.get(0),
        )
        .expect("count after rollback");
    assert_eq!(active, 3);
}

#[cfg(unix)]
#[test]
fn store_files_are_owner_only_even_when_a_looser_file_already_exists() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    // A store left behind with group/other access must be tightened on open.
    let database = dir.path().join("lore-v2.db");
    std::fs::write(&database, b"").expect("seed database file");
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o644))
        .expect("loosen seed file");

    let _store = open(dir.path());

    for name in ["lore-v2.db", "lore-v2.db-wal", "lore-v2.db-shm"] {
        let path = dir.path().join(name);
        let mode = std::fs::metadata(&path)
            .expect("store file exists")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{name} must be owner-only");
    }
}

const NO_VECTOR: lore_core::store::SemanticInput<'static> = lore_core::store::SemanticInput {
    identity: "",
    vector: None,
    min_similarity: 0.0,
    fallback_reason: Some("DISABLED"),
    cache_state: "disabled",
};

#[test]
fn crowded_standing_context_leaves_room_for_the_ranked_repo_hit() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let add = |kind: &str, body: &str, scope, repo| {
        let mut params = retain(body, body, scope, repo);
        params.kind = kind.into();
        store.retain("client-a", &params, 1_000).unwrap().memory_id
    };
    add("directive", "Redact secrets.", Scope::Global, None);
    add("user_identity", "Call me Sam.", Scope::Global, None);
    add("user_preference", &"p".repeat(229), Scope::Global, None);
    for i in 0..33 {
        add(
            "recurring_mistake",
            &format!("Reminder {i:02}: {}", "r".repeat(223)),
            Scope::Global,
            None,
        );
    }
    let body = "Zephyr uses a separate staging database.\n- Check the café logs.";
    let hit = add("note", body, Scope::Repo, Some("acme/ui"));
    add("note", "Zephyr", Scope::Repo, Some("acme/api"));
    let mut params = recall("unmatched");
    params.repository = Some("acme/ui".into());
    let standing = store.recall(&params, 2_000, 6, 8_192, None).unwrap();
    assert_eq!(standing.records.len(), 36);
    assert_eq!(standing.context.len(), 8_151);

    params.query = "zephyr".into();
    let snapshot = store.lexical_snapshot(&params, 2_000, None).unwrap();
    for result in [
        store.recall(&params, 2_000, 6, 8_192, None).unwrap(),
        store
            .recall_fused(&params, 2_000, 6, 8_192, Some(&snapshot), NO_VECTOR, None)
            .unwrap(),
    ] {
        let topical = result.sections.iter().find(|s| s.id == "topical").unwrap();
        assert_eq!(topical.memory_ids, std::slice::from_ref(&hit));
        assert_eq!(result.records.len(), 36);
        assert_eq!(result.records.last().unwrap().id, hit);
        assert!(
            result
                .context
                .starts_with("- Redact secrets.\n- Call me Sam.\n")
        );
        assert!(
            result
                .context
                .ends_with("database.\n  - Check the café logs.")
        );
        assert!(result.context.len() <= 8_192);
        assert!(result.diagnostics.mandatory_truncated);
        assert_eq!(result.diagnostics.mandatory_omitted, 1);
        assert_eq!(result.diagnostics.omitted_count, 1);
    }
}

#[test]
fn standing_matches_do_not_spend_the_topical_limit_or_yield_protected_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    for (kind, body) in [
        ("directive", "Redact secrets."),
        ("user_identity", "Call me Sam."),
        ("user_preference", "Prefer brevity."),
        ("recurring_mistake", "Do not forget the check."),
    ] {
        let mut params = retain(kind, body, Scope::Global, None);
        params.kind = kind.into();
        store.retain("client-a", &params, 1_000).unwrap();
    }
    let note = "The vault stores build secrets for staging.";
    remember(&store, "vault", note);
    let protected = "- Redact secrets.\n- Call me Sam.\n- Prefer brevity.";
    let exact = format!("{protected}\n- {note}");
    let query = recall("secrets");
    let run = |bytes| {
        store
            .recall_fused(&query, 2_000, 1, bytes, None, NO_VECTOR, None)
            .unwrap()
    };
    assert_eq!(run(exact.len() as u32).context, exact);
    assert_eq!(
        run(exact.len() as u32 - 1).context,
        format!("{protected}\n- Do not forget the check.")
    );
}

#[test]
fn empty_standing_sections_do_not_charge_a_separator_byte() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    for (kind, body) in [
        ("directive", "This directive is too long to render."),
        ("user_identity", "id"),
        ("user_preference", "pr"),
        ("recurring_mistake", "reminder"),
    ] {
        let mut params = retain(kind, body, Scope::Global, None);
        params.kind = kind.into();
        store.retain("client-a", &params, 1_000).unwrap();
    }
    remember(&store, "topic", "zephyr for staging");
    let result = store.recall(&recall("zephyr"), 2_000, 1, 30, None).unwrap();
    assert_eq!(result.context, "- id\n- pr\n- zephyr for staging");
    assert_eq!(result.diagnostics.mandatory_omitted, 2);
}

#[test]
fn project_preferences_survive_a_crowded_standing_context() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let add = |kind: &str, body: &str, scope, repo| {
        let mut params = retain(body, body, scope, repo);
        params.kind = kind.into();
        store.retain("client-a", &params, 1_000).unwrap().memory_id
    };
    let id = add(
        "user_preference",
        "Prefer native controls.",
        Scope::Repo,
        Some("acme/ui"),
    );
    let db = rusqlite::Connection::open(dir.path().join("lore-v2.db")).unwrap();
    db.execute(
        "UPDATE memories SET authority = 'auto' WHERE id = ?1",
        [&id],
    )
    .unwrap();
    add("directive", "Redact secrets.", Scope::Global, None);
    add("user_identity", "Call me Sam.", Scope::Global, None);
    add(
        "user_preference",
        "Prefer short answers with examples.",
        Scope::Global,
        None,
    );
    for i in 0..65 {
        add(
            "recurring_mistake",
            &format!("Reminder {i}: check the migration."),
            Scope::Global,
            None,
        );
    }

    let mut params = recall("zebra");
    params.repository = Some("acme/ui".into());
    let result = store.recall(&params, 2_000, 32, 64, None).unwrap();
    assert_eq!(
        result.context,
        "- Redact secrets.\n- Call me Sam.\n- Prefer native controls."
    );
    assert!(result.diagnostics.mandatory_truncated);
    assert!(result.sections.iter().any(|s| s.memory_ids.contains(&id)));

    let roomy = store.recall(&params, 2_000, 64, 8192, None).unwrap();
    assert!(roomy.context.contains("Reminder"));
    params.repository = Some("acme/api".into());
    let foreign = store.recall(&params, 2_000, 64, 8192, None).unwrap();
    assert!(!foreign.context.contains("native controls"));

    // Even a full shortlist of project preferences cannot evict directives or identity.
    params.repository = Some("acme/ui".into());
    for i in 0..65 {
        add(
            "user_preference",
            &format!("Theme {i}"),
            Scope::Repo,
            Some("acme/ui"),
        );
    }
    let crowded = store.recall(&params, 2_000, 32, 64, None).unwrap();
    assert!(
        crowded
            .context
            .starts_with("- Redact secrets.\n- Call me Sam.\n")
    );
}

#[test]
fn imported_automatic_tasks_are_topical_until_supported_by_current_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let mut task = retain(
        "old",
        "Pause the zephyr rollout.",
        Scope::Repo,
        Some("acme/ui"),
    );
    task.kind = "directive".into();
    let id = store.retain("client-a", &task, 1000).unwrap().memory_id;
    let db = rusqlite::Connection::open(dir.path().join("lore-v2.db")).unwrap();
    db.execute(
        "UPDATE memories SET authority = 'auto' WHERE id = ?1",
        [&id],
    )
    .unwrap();
    let evidence = |source| {
        db.execute("INSERT INTO memory_evidence (memory_id, source_id, generation, evidence_key, created_ms) VALUES (?1, ?2, 'g', 'key', 1000)", rusqlite::params![id, source]).unwrap();
    };
    let context = |query| {
        let mut params = recall(query);
        params.repository = Some("acme/ui".into());
        store.recall(&params, 2000, 6, 8192, None).unwrap().context
    };
    evidence("v1-import");
    assert!(!context("zebra").contains("zephyr"));
    assert!(context("zephyr").contains("zephyr"));
    evidence("current");
    assert!(context("zebra").contains("zephyr"));
}

#[test]
fn auto_extracted_global_directives_stay_out_of_standing_context() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let manual = store
        .retain(
            "client-a",
            &RetainParams {
                kind: "directive".to_string(),
                ..retain(
                    "manual-directive",
                    "Always use UTC timestamps in logs.",
                    Scope::Global,
                    None,
                )
            },
            1_000,
        )
        .expect("retain")
        .memory_id;
    // Extraction writes auto-authority rows directly; mirror that shape here.
    let connection = rusqlite::Connection::open(dir.path().join("lore-v2.db")).expect("open db");
    connection
        .execute(
            "INSERT INTO memories (id, kind, content, content_hash, scope, repository, authority, \
             confidence, tags_json, source_session_id, created_ms, updated_ms, expires_at_ms, revision, forgotten) \
             VALUES ('auto-directive', 'directive', 'Ship the diffuser with Copper Ore.', 'auto-hash', \
             'global', NULL, 'auto', 0.78, '[]', NULL, 1, 1, NULL, 1, 0)",
            [],
        )
        .expect("insert auto row");
    drop(connection);

    let recalled = store
        .recall(&recall("zebra"), 2_000, 6, 8_192, None)
        .expect("recall");
    let standing: Vec<&str> = recalled
        .sections
        .iter()
        .filter(|section| section.id == "directives")
        .flat_map(|section| section.memory_ids.iter().map(String::as_str))
        .collect();
    assert!(
        standing.contains(&manual.as_str()),
        "manual global directive is standing"
    );
    assert!(
        !standing.contains(&"auto-directive"),
        "auto global directive is not standing"
    );
}

#[test]
fn automatic_extraction_respects_the_memory_cap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = ResolvedConfig {
        limits: Limits {
            max_memories: 1,
            ..Limits::default()
        },
        ..config_with(dir.path(), Limits::default())
    };
    let store = Store::open(&config).expect("open");
    remember(&store, "manual", "The one memory allowed by the cap.");

    let proposal = |content: &str| lore_core::extraction::Proposal {
        kind: "user_preference".to_string(),
        content: content.to_string(),
        scope: "global".to_string(),
        repository: None,
        confidence: 0.9,
        evidence_key: format!("evidence-{content}"),
        turn_index: 1,
        source_role: "user".to_string(),
        rule_version: "test".to_string(),
        topic_key: content.to_lowercase(),
        retires: Vec::new(),
        correction: false,
    };
    let report = store
        .apply_proposals(
            "source-1",
            "generation-1",
            &[proposal("Prefer tabs."), proposal("Prefer spaces.")],
            2_000,
        )
        .expect("apply");
    assert_eq!(
        report.applied, 0,
        "no automatic memory is written past the cap"
    );
    assert_eq!(report.capped, 2);
    assert_eq!(store.status().expect("status").active_memories, 1);
}

#[test]
fn memory_view_pages_close_on_the_byte_budget_and_still_reach_every_memory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config_with(
        dir.path(),
        Limits {
            max_content_bytes: 64 * 1024,
            ..Limits::default()
        },
    );
    let store = Store::open(&config).expect("open");
    for index in 0..12 {
        store
            .retain(
                "client-a",
                &retain(
                    &format!("big-{index}"),
                    &format!("{index:03}{}", "x".repeat(60_000)),
                    Scope::Global,
                    None,
                ),
                1_000 + index,
            )
            .expect("retain large memory");
    }
    let mut seen = 0usize;
    let mut cursor: Option<String> = None;
    let mut pages = 0usize;
    loop {
        let page = store
            .view_memories(None, None, None, None, false, cursor.as_deref(), 50)
            .expect("page");
        let items = page["items"].as_array().expect("items");
        let encoded = serde_json::to_vec(&page).expect("encode").len();
        assert!(
            encoded <= 1024 * 1024,
            "a page fits the response limit ({encoded} bytes)"
        );
        seen += items.len();
        pages += 1;
        match page["nextCursor"].as_str() {
            Some(next) => cursor = Some(next.to_string()),
            None => break,
        }
    }
    assert_eq!(seen, 12, "every memory is reachable");
    assert!(
        pages >= 2,
        "the byte budget split the memories across pages"
    );
}

#[test]
fn a_correction_back_to_an_earlier_proposition_reactivates_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(&config_with(dir.path(), Limits::default())).expect("open");
    let proposal = |content: &str, retires: Vec<String>| lore_core::extraction::Proposal {
        kind: "user_preference".to_string(),
        content: content.to_string(),
        scope: "global".to_string(),
        repository: None,
        confidence: 0.9,
        evidence_key: format!("evidence-{content}"),
        turn_index: 1,
        source_role: "user".to_string(),
        rule_version: "test".to_string(),
        topic_key: content.to_lowercase(),
        retires,
        correction: true,
    };
    let a = "Prefer tabs.";
    let b = "Prefer spaces.";
    store
        .apply_proposals(
            "source-1",
            "generation-1",
            &[proposal(a, Vec::new())],
            1_000,
        )
        .expect("A");
    // B supersedes A.
    store
        .apply_proposals(
            "source-1",
            "generation-2",
            &[proposal(b, vec![a.to_lowercase()])],
            2_000,
        )
        .expect("B");
    // A supersedes B: A's own row must come back, not stay superseded.
    store
        .apply_proposals(
            "source-1",
            "generation-3",
            &[proposal(a, vec![b.to_lowercase()])],
            3_000,
        )
        .expect("A again");
    assert_eq!(
        store.status().expect("status").active_memories,
        1,
        "the corrected-back proposition is active"
    );
    let recalled = store
        .recall(&recall("tabs"), 4_000, 6, 8_192, None)
        .expect("recall");
    assert!(
        recalled.context.contains("Prefer tabs."),
        "the reactivated memory is searchable: {}",
        recalled.context
    );
}

#[test]
fn keyed_operations_stop_at_the_receipt_cap_but_known_keys_still_replay() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config_with(
        dir.path(),
        Limits {
            max_receipts: 1,
            ..Limits::default()
        },
    );
    let store = Store::open(&config).expect("open");
    assert!(
        store
            .lookup_receipt_json("c", "op", "k1")
            .expect("first lookup")
            .is_none()
    );
    store
        .store_receipt_json("c", "op", "k1", "hash", "{}", 1_000)
        .expect("store first receipt");
    let refused = store
        .lookup_receipt_json("c", "op", "k2")
        .expect_err("a new key is refused at the cap");
    assert_eq!(refused.reason, "STORE_QUOTA");
    assert!(
        store
            .lookup_receipt_json("c", "op", "k1")
            .expect("known key")
            .is_some(),
        "an existing receipt still replays at the cap"
    );
}

#[test]
fn the_memories_view_filters_by_lifecycle_state_and_reports_each_rows_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(&config_with(dir.path(), Limits::default())).expect("open");
    let proposal = |content: &str, retires: Vec<String>| lore_core::extraction::Proposal {
        kind: "user_preference".to_string(),
        content: content.to_string(),
        scope: "global".to_string(),
        repository: None,
        confidence: 0.9,
        evidence_key: format!("evidence-{content}"),
        turn_index: 1,
        source_role: "user".to_string(),
        rule_version: "test".to_string(),
        topic_key: content.to_lowercase(),
        retires,
        correction: true,
    };
    store
        .apply_proposals(
            "source-1",
            "generation-1",
            &[proposal("Prefer tabs.", Vec::new())],
            1_000,
        )
        .expect("A");
    store
        .apply_proposals(
            "source-1",
            "generation-2",
            &[proposal("Prefer spaces.", vec!["prefer tabs.".to_string()])],
            2_000,
        )
        .expect("B");

    let rows = |state: &str| {
        store
            .view_memories_in_state(None, None, None, None, state, None, 50)
            .expect("view")["items"]
            .as_array()
            .expect("items")
            .clone()
    };
    let superseded = rows("superseded");
    assert_eq!(superseded.len(), 1, "only the superseded row");
    assert_eq!(superseded[0]["content"], "Prefer tabs.");
    assert!(
        superseded[0]["supersededBy"].is_string(),
        "the row says what superseded it"
    );
    let active = rows("active");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0]["content"], "Prefer spaces.");
    assert!(active[0]["supersededBy"].is_null());
    assert_eq!(rows("all").len(), 2);
    assert!(
        store
            .view_memories_in_state(None, None, None, None, "bogus", None, 50)
            .is_err(),
        "an unknown state is refused"
    );
}

#[test]
fn forgetting_a_superseded_memory_keeps_the_active_count_honest() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(&config_with(dir.path(), Limits::default())).expect("open");
    let proposal = |content: &str, retires: Vec<String>| lore_core::extraction::Proposal {
        kind: "user_preference".to_string(),
        content: content.to_string(),
        scope: "global".to_string(),
        repository: None,
        confidence: 0.9,
        evidence_key: format!("evidence-{content}"),
        turn_index: 1,
        source_role: "user".to_string(),
        rule_version: "test".to_string(),
        topic_key: content.to_lowercase(),
        retires,
        correction: true,
    };
    store
        .apply_proposals(
            "source-1",
            "generation-1",
            &[proposal("Prefer tabs.", Vec::new())],
            1_000,
        )
        .expect("A");
    store
        .apply_proposals(
            "source-1",
            "generation-2",
            &[proposal("Prefer spaces.", vec!["prefer tabs.".to_string()])],
            2_000,
        )
        .expect("B");
    let superseded = store
        .view_memories_in_state(None, None, None, None, "superseded", None, 50)
        .expect("view")["items"][0]["id"]
        .as_str()
        .expect("superseded id")
        .to_string();
    store
        .forget(
            "client",
            &ForgetParams {
                idempotency_key: "forget-superseded".to_string(),
                memory_id: superseded,
                reason: None,
            },
            3_000,
        )
        .expect("forget the superseded row");
    let status = store.status().expect("status");
    assert_eq!(status.active_memories, 1, "only the live row is active");
    assert_eq!(status.forgotten_memories, 1);
}

#[test]
fn admin_search_pages_close_on_the_byte_budget_and_reach_every_match() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config_with(
        dir.path(),
        Limits {
            max_content_bytes: 64 * 1024,
            ..Limits::default()
        },
    );
    let store = Store::open(&config).expect("open");
    for index in 0..12 {
        store
            .retain(
                "client-a",
                &retain(
                    &format!("needle-{index}"),
                    &format!("needle {index:03}{}", "x".repeat(60_000)),
                    Scope::Global,
                    None,
                ),
                1_000 + index,
            )
            .expect("retain large memory");
    }
    let mut seen = 0usize;
    let mut cursor: Option<String> = None;
    let mut pages = 0usize;
    loop {
        let page = store
            .admin_search("needle", None, false, cursor.as_deref(), 50, 5_000)
            .expect("search page");
        let encoded = serde_json::to_vec(&page).expect("encode").len();
        assert!(
            encoded <= 1024 * 1024,
            "a page fits the response limit ({encoded} bytes)"
        );
        seen += page["items"].as_array().expect("items").len();
        pages += 1;
        match page["nextCursor"].as_str() {
            Some(next) => cursor = Some(next.to_string()),
            None => break,
        }
    }
    assert_eq!(seen, 12, "every match is reachable");
    assert!(pages >= 2, "the byte budget split the matches across pages");
}

#[test]
fn memory_view_text_search_matches_percent_and_underscore_literally() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(&config_with(dir.path(), Limits::default())).expect("open");
    remember(&store, "budget", "The budget is 50% this quarter.");
    remember(&store, "other", "The budget is 500 this quarter.");
    remember(&store, "snake", "Use snake_case names.");
    remember(&store, "camel", "Use snakexcase names.");
    let matches = |query: &str| {
        store
            .view_memories_in_state(None, None, None, Some(query), "all", None, 50)
            .expect("view")["items"]
            .as_array()
            .expect("items")
            .len()
    };
    assert_eq!(matches("50%"), 1, "% is literal, not a wildcard");
    assert_eq!(matches("snake_case"), 1, "_ is literal, not a wildcard");
}

#[test]
fn a_correction_preview_cannot_be_applied_after_the_memory_changed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(&config_with(dir.path(), Limits::default())).expect("open");
    let id = remember(&store, "target", "Original wording.");
    let stale = store
        .correct_preview(&id, Some("Corrected wording."), None, None, None, None)
        .expect("preview")["fingerprint"]
        .as_str()
        .expect("fingerprint")
        .to_string();
    store
        .forget(
            "client",
            &ForgetParams {
                idempotency_key: "forget-after-preview".to_string(),
                memory_id: id.clone(),
                reason: None,
            },
            2_000,
        )
        .expect("forget");
    let error = store
        .correct_apply(
            &id,
            Some("Corrected wording."),
            None,
            None,
            None,
            None,
            &stale,
            None,
            None,
            3_000,
        )
        .expect_err("a stale preview is refused");
    // The forgotten memory is refused by the check made under the writer lock.
    assert_eq!(error.reason, "MEMORY_NOT_ACTIVE");
    assert_eq!(
        store.status().expect("status").active_memories,
        0,
        "nothing was written"
    );
}

#[test]
fn a_pending_receipt_marks_an_operation_that_never_settled() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let hash = "a".repeat(64);
    let key = "admin-pending-1";

    // A marker is written before the operation runs.
    store
        .begin_receipt_json("client-a", "admin.onboard", key, &hash, 1_000)
        .expect("begin");
    let (stored_hash, response) = store
        .lookup_receipt_json("client-a", "admin.onboard", key)
        .expect("lookup")
        .expect("marker present");
    assert_eq!(stored_hash, hash);
    assert_eq!(response, lore_core::store::RECEIPT_PENDING);

    // Settling replaces the marker with the response.
    store
        .finish_receipt_json("client-a", "admin.onboard", key, r#"{"ok":true}"#)
        .expect("finish");
    let (_, response) = store
        .lookup_receipt_json("client-a", "admin.onboard", key)
        .expect("lookup")
        .expect("receipt present");
    assert_eq!(response, r#"{"ok":true}"#);

    // A failed operation's marker is removed, so the key can be tried again.
    let failed = "admin-pending-2";
    store
        .begin_receipt_json("client-a", "admin.onboard", failed, &hash, 1_000)
        .expect("begin");
    store
        .discard_receipt_json("client-a", "admin.onboard", failed)
        .expect("discard");
    assert!(
        store
            .lookup_receipt_json("client-a", "admin.onboard", failed)
            .expect("lookup")
            .is_none()
    );

    // A settled receipt is never overwritten by a late finish.
    store
        .finish_receipt_json("client-a", "admin.onboard", key, r#"{"ok":false}"#)
        .expect_err("a settled receipt is not pending");
    let (_, response) = store
        .lookup_receipt_json("client-a", "admin.onboard", key)
        .expect("lookup")
        .expect("receipt present");
    assert_eq!(response, r#"{"ok":true}"#);
}

#[test]
fn extraction_retry_settles_its_receipt_with_the_reset() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let receipt = lore_core::store::ReceiptRef {
        client_id: "client",
        operation: "extraction.retry",
        key: "extraction-retry-1",
        request_hash: "hash",
    };

    // A response that cannot be produced rolls the receipt back with the reset.
    store
        .reset_extraction_intents_with_receipt("rules-v1", 1_000, &receipt, |_| {
            Err(lore_core::error::CoreError::internal("NO_RESPONSE", "test"))
        })
        .expect_err("the response closure failed");
    assert!(
        store
            .lookup_receipt_json("client", "extraction.retry", "extraction-retry-1")
            .expect("lookup")
            .is_none(),
        "a failed reset leaves no receipt"
    );

    // A successful reset commits its receipt in the same transaction.
    let reset = store
        .reset_extraction_intents_with_receipt("rules-v1", 2_000, &receipt, |reset| {
            Ok(format!(r#"{{"reset":{reset}}}"#))
        })
        .expect("reset");
    let (hash, response) = store
        .lookup_receipt_json("client", "extraction.retry", "extraction-retry-1")
        .expect("lookup")
        .expect("receipt present");
    assert_eq!(hash, "hash");
    assert_eq!(response, format!(r#"{{"reset":{reset}}}"#));
}

fn plan(preview: &serde_json::Value) -> String {
    preview["fingerprint"]
        .as_str()
        .expect("fingerprint")
        .to_string()
}

#[test]
fn a_corrected_memory_is_still_found_by_its_tags() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let mut tagged = retain("tagged", "Original wording.", Scope::Global, None);
    tagged.tags = vec!["zanzibar".to_string()];
    let id = store
        .retain("client", &tagged, 1_000)
        .expect("retain")
        .memory_id;
    let correct = Some("Corrected wording.");
    let preview = store
        .correct_preview(&id, correct, None, None, None, None)
        .expect("preview");
    store
        .correct_apply(
            &id,
            correct,
            None,
            None,
            None,
            None,
            &plan(&preview),
            None,
            None,
            2_000,
        )
        .expect("correct");
    let context = store
        .recall(&recall("zanzibar"), 5, 4_096, 3_000, None)
        .expect("recall")
        .context;
    assert!(context.contains("Corrected wording."), "{context}");
}

#[test]
fn a_correction_meets_the_same_limits_as_a_new_memory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let id = remember(&store, "target", "Original wording.");
    let oversized = "x".repeat(Limits::default().max_content_bytes + 1);
    for (content, kind, scope, reason) in [
        (Some(oversized.as_str()), None, None, "CONTENT_TOO_LARGE"),
        (Some("  "), None, None, "INVALID_CONTENT"),
        (None, Some(""), None, "INVALID_TYPE"),
        (None, None, Some("planet"), "INVALID_SCOPE"),
        // The memory is global, so a repository needs a scope to go with it.
        (Some("New wording."), None, None, "INVALID_SCOPE"),
    ] {
        let error = store
            .correct_preview(&id, content, kind, scope, Some("github.com/a/b"), None)
            .expect_err("refused");
        assert_eq!(error.reason, reason);
    }
}

#[test]
fn a_purge_plan_goes_stale_when_a_selected_memory_changes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let ids = vec![remember(&store, "target", "Purge me.")];
    // Without the aggregates the plan must still bind to the exact rows.
    let stale = plan(
        &store
            .purge_preview(&ids, None, false, None, false)
            .expect("preview"),
    );
    let repo = Some("github.com/a/b");
    let scope = store
        .scope_override_preview(&ids, Some("repo"), repo, false)
        .expect("scope preview");
    store
        .scope_override_apply(
            &ids,
            Some("repo"),
            repo,
            false,
            &plan(&scope),
            "test",
            "moved",
            2_000,
        )
        .expect("scope");
    let error = store
        .purge_apply(&ids, None, false, None, false, &stale, None, None, 3_000)
        .expect_err("stale plan");
    assert_eq!(error.reason, "PREVIEW_STALE");
}

#[test]
fn purging_a_memory_held_by_hygiene_clears_its_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config_with(dir.path(), Limits::default());
    let store = Store::open(&config).expect("open");
    let id = remember(&store, "held", "Sensitive text.");
    let connection = rusqlite::Connection::open(&config.store_path).expect("open store");
    connection
        .execute("UPDATE memories SET forgotten = 1 WHERE id = ?1", [&id])
        .expect("hold");
    let ids = vec![id.clone()];
    let preview = store
        .purge_preview(&ids, None, false, None, true)
        .expect("preview");
    store
        .purge_apply(
            &ids,
            None,
            false,
            None,
            true,
            &plan(&preview),
            None,
            None,
            2_000,
        )
        .expect("purge");
    let content: String = connection
        .query_row("SELECT content FROM memories WHERE id = ?1", [&id], |row| {
            row.get(0)
        })
        .expect("row");
    assert_eq!(content, "");
}

#[test]
fn onboarding_one_preference_keeps_the_others() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let onboard = |input: lore_core::store::OnboardInput, now: i64| {
        store.onboard_apply(&input, now).expect("onboard");
        store
            .reflect(None, None, 10, false, now)
            .expect("reflect")
            .text
    };
    onboard(
        lore_core::store::OnboardInput {
            assistant_name: Some("Dr. Iris".to_string()),
            voice: Some("friendly".to_string()),
            humor: Some("light".to_string()),
            humor_frequency: Some("occasional".to_string()),
            collaborative: Some(true),
            ..Default::default()
        },
        1_000,
    );
    let text = onboard(
        lore_core::store::OnboardInput {
            humor_frequency: Some("frequent".to_string()),
            collaborative: Some(false),
            ..Default::default()
        },
        2_000,
    );
    assert!(
        text.contains(
            "The assistant's name is Dr. Iris. Speak with a friendly voice. \
             Humor: light, frequent. Do not default to a collaborative teammate posture."
        ),
        "{text}"
    );
}

#[test]
fn a_reflection_leaves_out_expired_memories() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open(dir.path());
    let mut expiring = retain("expiring", "Expired fact.", Scope::Global, None);
    expiring.expires_at_ms = Some(5_000);
    store.retain("client", &expiring, 1_000).expect("retain");
    remember(&store, "lasting", "Lasting fact.");
    let text = store
        .reflect(None, None, 10, false, 6_000)
        .expect("reflect")
        .text;
    assert!(text.contains("Lasting fact."), "{text}");
    assert!(!text.contains("Expired fact."), "{text}");
}

#[test]
fn a_repair_restores_tags_and_records_every_item() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = config_with(dir.path(), Limits::default());
    config.embedding_identity = Some("test:model:g0:d4:utf8-v1".to_string());
    let store = Store::open(&config).expect("open");
    let mut tagged = retain("tagged", "Some wording.", Scope::Global, None);
    tagged.tags = vec!["zanzibar".to_string()];
    store.retain("client", &tagged, 1_000).expect("retain");
    let connection = rusqlite::Connection::open(&config.store_path).expect("open store");
    connection
        .execute_batch("DELETE FROM memory_fts; DELETE FROM embedding_intents;")
        .expect("damage");
    let preview = store.repair_preview(u64::MAX).expect("preview");
    let ids: Vec<String> = preview["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .map(|candidate| candidate["id"].as_str().expect("id").to_string())
        .collect();
    assert_eq!(ids.len(), 2, "{preview}");
    let applied = store
        .repair_apply(&plan(&preview), &ids, u64::MAX, None, 2_000)
        .expect("repair");
    let run = store
        .run_status(applied["runId"].as_str().expect("run"), None, 10)
        .expect("status");
    assert_eq!(run["items"].as_array().map(Vec::len), Some(2), "{run}");
    // Admin requests carry the cursor as a string, so it is returned as one.
    let run_id = applied["runId"].as_str().expect("run");
    let first = store.run_status(run_id, None, 1).expect("first page");
    let cursor = first["nextCursor"].as_str().expect("string cursor");
    let last = store
        .run_status(run_id, cursor.parse().ok(), 1)
        .expect("last page");
    assert_eq!(last["items"][0], run["items"][1]);
    assert!(last["nextCursor"].is_null(), "{last}");
    let context = store
        .recall(&recall("zanzibar"), 5, 4_096, 3_000, None)
        .expect("recall")
        .context;
    assert!(context.contains("Some wording."), "{context}");
}
