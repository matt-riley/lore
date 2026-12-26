//! Stage-4 capture behaviour: golden parsers per client, checkpoint
//! continuity and generation resets, gaps, and read-only source databases.

use std::path::{Path, PathBuf};

use lore_core::config::{Limits, ResolvedConfig, ResolvedSourceRoot, ResolvedSources};
use lore_core::ingestion::{
    capture_source, discover_page, parsers::ParserState, register_hinted_source,
};
use lore_core::store::Store;

const PI: &str = include_str!("../../../../tests/v2/fixtures/sources/pi.jsonl");
const CODEX: &str = include_str!("../../../../tests/v2/fixtures/sources/codex.jsonl");
const CLAUDE: &str = include_str!("../../../../tests/v2/fixtures/sources/claude.jsonl");
const ANTIGRAVITY: &str = include_str!("../../../../tests/v2/fixtures/sources/antigravity.jsonl");

fn sources_dir(dir: &Path) -> PathBuf {
    let path = dir.join("sources");
    std::fs::create_dir_all(&path).expect("sources dir");
    path
}

fn config(dir: &Path, client: &str, repository: Option<&str>) -> ResolvedConfig {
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
            roots: vec![ResolvedSourceRoot {
                root_id: format!("{client}-root"),
                client: client.to_string(),
                path: sources_dir(dir),
                repository: repository.map(str::to_string),
                pi_workspaces: Default::default(),
            }],
            sweep_seconds: 60,
            page_entries: 256,
            quantum_bytes: 64 * 1024,
            max_record_bytes: 1024 * 1024,
        },
    }
}

fn write(dir: &Path, name: &str, contents: &str) -> PathBuf {
    let path = sources_dir(dir).join(name);
    std::fs::write(&path, contents).expect("write source");
    path
}

fn register(
    store: &Store,
    config: &ResolvedConfig,
    path: &Path,
    hint: Option<&str>,
) -> lore_core::store::SourceRow {
    register_hinted_source(store, &config.sources.roots[0], path, hint, None, 1_000)
        .expect("register")
}

fn capture(
    store: &Store,
    config: &ResolvedConfig,
    row: &lore_core::store::SourceRow,
    now: i64,
) -> lore_core::ingestion::CaptureReport {
    capture_source(store, &config.sources, row, now)
}

fn parse_all(client: &str, contents: &str) -> Vec<lore_core::store::SourceRecord> {
    let mut parser =
        lore_core::ingestion::parsers::LineParser::new(client, "fixture", ParserState::default());
    let mut records = Vec::new();
    for line in contents.lines() {
        records.extend(parser.parse(line).records);
    }
    records
}

#[test]
fn pi_golden_fixture_normalizes_session_turns_tools_and_summaries() {
    let records = parse_all("pi", PI);
    let kinds: Vec<&str> = records.iter().map(|record| record.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec!["session", "user_turn", "assistant_turn", "tool", "summary"]
    );
    assert_eq!(records[1].turn_index, Some(1));
    assert_eq!(records[2].role.as_deref(), Some("assistant"));
    assert!(records[3].text.contains("capture.mjs"));
    assert_eq!(records[4].completeness, "summary");
}

#[test]
fn codex_golden_fixture_skips_analysis_channels() {
    let records = parse_all("codex", CODEX);
    let kinds: Vec<&str> = records.iter().map(|record| record.kind.as_str()).collect();
    assert_eq!(kinds, vec!["session", "user_turn", "assistant_turn"]);
    assert_eq!(records[1].turn_index, Some(1));
    assert!(
        records
            .iter()
            .all(|record| !record.text.contains("internal reasoning"))
    );
}

#[test]
fn claude_golden_fixture_preserves_parents_and_abandons_side_branches() {
    let mut parser = lore_core::ingestion::parsers::LineParser::new(
        "claude",
        "cl-golden-1",
        ParserState::default(),
    );
    let mut records = Vec::new();
    let mut corrections = Vec::new();
    for line in CLAUDE.lines() {
        let parsed = parser.parse(line);
        records.extend(parsed.records);
        corrections.extend(parsed.corrections);
    }
    assert_eq!(records.len(), 4, "meta record is skipped: {records:?}");
    assert_eq!(records[0].parent_key, None);
    assert!(
        records[1]
            .parent_key
            .as_deref()
            .unwrap_or_default()
            .ends_with('a')
    );
    // The last node returns to the main chain, so the side branch is abandoned.
    assert!(
        corrections
            .iter()
            .any(|(_, completeness)| completeness == "abandoned")
    );
}

#[test]
fn antigravity_golden_fixture_revises_step_two() {
    let mut parser = lore_core::ingestion::parsers::LineParser::new(
        "antigravity",
        "fixture",
        ParserState::default(),
    );
    let mut records = Vec::new();
    let mut corrections = Vec::new();
    for line in ANTIGRAVITY.lines() {
        let parsed = parser.parse(line);
        records.extend(parsed.records);
        corrections.extend(parsed.corrections);
    }
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].kind, "user_turn");
    assert_eq!(records[1].turn_index, Some(1));
    assert_eq!(records[2].turn_index, Some(1));
    assert_eq!(corrections.len(), 1);
}

#[test]
fn capture_is_atomic_and_append_continues_the_generation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config(dir.path(), "pi", None);
    let store = Store::open(&config).expect("open");
    let head: String = PI.lines().take(3).map(|line| format!("{line}\n")).collect();
    let path = write(dir.path(), "session.jsonl", &head);
    let row = register(&store, &config, &path, Some("pi-golden-1"));
    let report = capture(&store, &config, &row, 2_000);
    assert_eq!(report.state, "caught_up");
    let first_generation = report.generation.clone();
    let first_offset = report.offset;
    assert!(first_offset > 0);

    let claim = store
        .claim_extraction_intent("test", "rules-v1", 1_000, 2_100)
        .unwrap()
        .unwrap();
    // The extractor is still working when the next messages arrive.

    // Append: same generation, offset advances, no duplicate evidence.
    std::fs::write(&path, PI).expect("append");
    let row = store
        .source_by_id(&row.source_id)
        .expect("get")
        .expect("row");
    let report = capture(&store, &config, &row, 3_000);
    assert_eq!(
        report.generation, first_generation,
        "append keeps the generation"
    );
    assert!(report.offset > first_offset);
    assert!(!report.reset);
    let count = store
        .source_record_count(&row.source_id, &report.generation)
        .expect("count");
    assert_eq!(count, 5);

    assert!(!store.complete_extraction(&claim, 0, 3_050).unwrap());
    let claim = store
        .claim_extraction_intent("test", "rules-v1", 1_000, 3_100)
        .unwrap()
        .expect("appended evidence needs extraction");
    assert!(store.complete_extraction(&claim, 0, 3_200).unwrap());

    // Re-capturing an unchanged source is a no-op.
    let row = store
        .source_by_id(&row.source_id)
        .expect("get")
        .expect("row");
    let report = capture(&store, &config, &row, 4_000);
    assert_eq!(report.records, 0);
    assert_eq!(report.offset, row.offset);
    assert_eq!(store.extraction_pending().unwrap(), 0);

    std::fs::write(&path, format!("{PI}\n")).unwrap();
    let ignored = capture(&store, &config, &row, 5_000);
    assert!(ignored.offset > row.offset);
    assert_eq!(store.extraction_pending().unwrap(), 0);
}

#[test]
fn truncation_and_replacement_start_a_new_generation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config(dir.path(), "codex", None);
    let store = Store::open(&config).expect("open");
    let path = write(dir.path(), "session.jsonl", CODEX);
    let row = register(&store, &config, &path, Some("cx-golden-1"));
    let first = capture(&store, &config, &row, 2_000);
    assert!(first.records > 0);

    // Same-size replacement with different content resets the generation.
    let replaced = CODEX.replace(
        "Which table stores extraction intent?",
        "Which table stores capture evidence?   ",
    );
    std::fs::write(&path, replaced).expect("replace");
    let row = store
        .source_by_id(&row.source_id)
        .expect("get")
        .expect("row");
    let second = capture(&store, &config, &row, 3_000);
    assert_ne!(second.generation, first.generation);
    assert!(second.reset);
    assert_eq!(
        store
            .generation_disposition(&row.source_id, &first.generation)
            .expect("disposition"),
        Some("superseded".to_string())
    );

    // Truncation below the committed offset also resets.
    std::fs::write(&path, &CODEX[..20]).expect("truncate");
    let row = store
        .source_by_id(&row.source_id)
        .expect("get")
        .expect("row");
    let third = capture(&store, &config, &row, 4_000);
    assert_ne!(third.generation, second.generation);
}

#[test]
fn trailing_partial_records_are_retained_and_oversized_records_are_skipped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = config(dir.path(), "pi", None);
    config.sources.max_record_bytes = 2 * 1024;
    let store = Store::open(&config).expect("open");
    let oversized = format!(
        "{{\"type\":\"message\",\"pad\":\"{}\"}}\n",
        "x".repeat(4 * 1024)
    );
    let contents = format!("{}{}", PI, oversized);
    let path = write(dir.path(), "session.jsonl", &contents);
    let row = register(&store, &config, &path, Some("pi-golden-1"));
    let report = capture(&store, &config, &row, 2_000);
    assert_eq!(
        report.skipped, 1,
        "oversized record is counted, not materialized"
    );
    assert_eq!(
        store
            .source_record_count(&row.source_id, &report.generation)
            .expect("count"),
        5
    );
    assert!(
        store
            .source_records(&row.source_id, &report.generation, 100)
            .expect("records")
            .iter()
            .all(|record| record.text.len() < 64 * 1024)
    );

    // A partial trailing line is not consumed until it completes.
    let mut partial = PI.replace("pi-golden-1", "pi-partial-1");
    partial.truncate(partial.len() - 10);
    let path = write(dir.path(), "partial.jsonl", &partial);
    let row = register(&store, &config, &path, Some("pi-partial-1"));
    let report = capture(&store, &config, &row, 3_000);
    assert_eq!(report.state, "growing");
    assert!(report.offset < std::fs::metadata(&path).expect("meta").len() as i64);
    assert_eq!(
        store
            .source_record_count(&row.source_id, &report.generation)
            .expect("count"),
        4
    );
    std::fs::write(&path, PI.replace("pi-golden-1", "pi-partial-1")).expect("complete");
    let row = store
        .source_by_id(&row.source_id)
        .expect("get")
        .expect("row");
    let report = capture(&store, &config, &row, 4_000);
    assert_eq!(report.state, "caught_up");
    assert_eq!(
        store
            .source_record_count(&row.source_id, &report.generation)
            .expect("count"),
        5
    );
}

#[test]
fn missing_and_symlinked_sources_never_delete_evidence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config(dir.path(), "pi", None);
    let store = Store::open(&config).expect("open");
    let path = write(dir.path(), "session.jsonl", PI);
    let row = register(&store, &config, &path, Some("pi-golden-1"));
    let first = capture(&store, &config, &row, 2_000);
    assert_eq!(
        store
            .source_record_count(&row.source_id, &first.generation)
            .expect("count"),
        5
    );

    std::fs::remove_file(&path).expect("remove");
    let row = store
        .source_by_id(&row.source_id)
        .expect("get")
        .expect("row");
    let report = capture(&store, &config, &row, 3_000);
    assert_eq!(report.state, "unavailable");
    assert_eq!(
        store
            .source_record_count(&row.source_id, &first.generation)
            .expect("count"),
        5
    );

    // A symlink escaping the approved root is rejected as ambiguous.
    let outside = tempfile::tempdir().expect("outside");
    let target = outside.path().join("elsewhere.jsonl");
    std::fs::write(&target, PI).expect("outside file");
    let link = sources_dir(dir.path()).join("link.jsonl");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");
    let error = register_hinted_source(&store, &config.sources.roots[0], &link, None, None, 4_000)
        .expect_err("symlink escaping the root is rejected");
    assert_eq!(error.reason, "SOURCE_ESCAPED_ROOT");
}

#[test]
fn only_effective_corrections_invalidate_extraction_claims() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path(), "pi", None);
    let store = Store::open(&config).unwrap();
    let path = write(dir.path(), "session.jsonl", PI);
    let row = register(&store, &config, &path, None);
    capture(&store, &config, &row, 2_000);
    let row = store.source_by_id(&row.source_id).unwrap().unwrap();
    let record = store
        .source_records(&row.source_id, &row.generation, 1)
        .unwrap()
        .pop()
        .unwrap();
    let mut correction = lore_core::store::CaptureCommit {
        source_id: row.source_id,
        expected_generation: row.generation.clone(),
        expected_offset: row.offset,
        generation: row.generation,
        generation_seq: row.generation_seq,
        observed_size: row.observed_size,
        offset: row.offset,
        prefix_hash: row.prefix_hash,
        boundary_hash: row.boundary_hash,
        parser_version: row.parser_version,
        state: row.state,
        skipped_records: 0,
        pending_bytes: 0,
        last_error: None,
        records: vec![],
        corrections: [(record.evidence_key, "abandoned".into())].into(),
        parser_state: "{}".into(),
        retire: None,
        now_ms: 2_200,
    };
    for (time, valid) in [(2_200, false), (2_300, true)] {
        let claim = store
            .claim_extraction_intent("test", "rules-v1", 1_000, time - 1)
            .unwrap()
            .unwrap();
        correction.now_ms = time;
        store.commit_capture(&correction).unwrap().unwrap();
        assert_eq!(
            store.complete_extraction(&claim, 0, time + 1).unwrap(),
            valid
        );
    }
}

#[test]
fn capture_conflicts_do_not_advance_offsets() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config(dir.path(), "pi", None);
    let store = Store::open(&config).expect("open");
    let path = write(dir.path(), "session.jsonl", PI);
    let row = register(&store, &config, &path, Some("pi-golden-1"));
    let first = capture(&store, &config, &row, 2_000);
    // A second capture built on the pre-commit row must not move the checkpoint.
    let stale = capture(&store, &config, &row, 3_000);
    assert!(stale.conflict || stale.offset == row.offset);
    let current = store
        .source_by_id(&row.source_id)
        .expect("get")
        .expect("row");
    assert_eq!(current.offset, first.offset);
}

#[test]
fn copilot_sources_are_read_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config(dir.path(), "copilot", None);
    let store = Store::open(&config).expect("open");
    let path = sources_dir(dir.path()).join("session-store.db");
    {
        let connection = rusqlite::Connection::open(&path).expect("open db");
        connection
            .execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT, repository TEXT, branch TEXT, \
                 summary TEXT, created_at TEXT, updated_at TEXT); \
                 CREATE TABLE turns (session_id TEXT, turn_index INTEGER, user_message TEXT, \
                 assistant_response TEXT, timestamp TEXT); \
                 INSERT INTO sessions VALUES ('s1', '/work', 'owner/name', 'main', '', \
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:05Z'); \
                 INSERT INTO turns VALUES ('s1', 1, 'What is captured?', 'Rows and revisions.', \
                 '2026-01-01T00:00:05Z');",
            )
            .expect("schema");
    }
    let before = std::fs::metadata(&path).expect("meta").len();
    let row = register(&store, &config, &path, None);
    let report = capture(&store, &config, &row, 2_000);
    assert_eq!(report.state, "caught_up");
    assert_eq!(
        store
            .source_record_count(&row.source_id, &report.generation)
            .expect("count"),
        3
    );
    let after = std::fs::metadata(&path).expect("meta").len();
    assert_eq!(before, after, "host database bytes are untouched");

    // A rescan advances the Copilot cursor but must not bypass retry backoff.
    let claim = store
        .claim_extraction_intent("test", "rules-v1", 1_000, 2_100)
        .unwrap()
        .unwrap();
    assert!(store.fail_extraction(&claim, "temporary", 2_200).unwrap());
    let row = store.source_by_id(&row.source_id).unwrap().unwrap();
    let rescan = capture(&store, &config, &row, 2_201);
    assert!(rescan.offset > row.offset);
    assert!(
        store
            .claim_extraction_intent("test", "rules-v1", 1_000, 2_202)
            .unwrap()
            .is_none()
    );

    // Updates are picked up as new evidence revisions.
    {
        let connection = rusqlite::Connection::open(&path).expect("reopen");
        connection
            .execute(
                "UPDATE turns SET assistant_response = 'Rows, revisions and deletion.' WHERE turn_index = 1",
                [],
            )
            .expect("update");
        connection
            .execute(
                "INSERT INTO turns VALUES ('s1', 2, 'Second?', 'Second answer.', '2026-01-01T00:00:06Z')",
                [],
            )
            .expect("insert");
    }
    let row = store
        .source_by_id(&row.source_id)
        .expect("get")
        .expect("row");
    let report = capture(&store, &config, &row, 3_000);
    assert!(
        report.records >= 2,
        "changed and new turns are captured: {report:?}"
    );
}

#[test]
fn unknown_sqlite_schema_fails_without_hot_looping() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config(dir.path(), "copilot", None);
    let store = Store::open(&config).expect("open");
    let path = sources_dir(dir.path()).join("other.db");
    rusqlite::Connection::open(&path)
        .expect("open db")
        .execute_batch("CREATE TABLE unrelated (id INTEGER);")
        .expect("schema");
    let row = register(&store, &config, &path, None);
    let report = capture(&store, &config, &row, 2_000);
    assert_eq!(report.state, "failed");
    assert_eq!(report.reason.as_deref(), Some("SOURCE_UNKNOWN_SCHEMA"));
}

#[test]
fn unresolved_repository_hints_stay_unverified() {
    let dir = tempfile::tempdir().expect("tempdir");
    let verified_config = {
        let mut value = config(dir.path(), "pi", Some("owner/verified"));
        value.sources.roots[0].root_id = "pi-verified-root".to_string();
        value
    };
    let config = config(dir.path(), "pi", None);
    let store = Store::open(&config).expect("open");
    let path = write(dir.path(), "session.jsonl", PI);
    let row = register_hinted_source(
        &store,
        &config.sources.roots[0],
        &path,
        Some("pi-golden-1"),
        Some("owner/name"),
        1_000,
    )
    .expect("register");
    assert_eq!(row.repository.as_deref(), Some("owner/name"));
    assert!(
        !row.repository_verified,
        "a hint alone is not verified identity"
    );

    let verified = register_hinted_source(
        &store,
        &verified_config.sources.roots[0],
        &path,
        Some("pi-golden-1"),
        Some("ignored/hint"),
        1_000,
    )
    .expect("register verified");
    assert!(verified.repository_verified);
    assert_eq!(verified.repository.as_deref(), Some("owner/verified"));
}

#[test]
fn pi_workspace_approval_reprocesses_existing_evidence_once_and_resists_hints() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(dir.path(), "pi", None);
    let folder = sources_dir(dir.path()).join("--work-project--");
    std::fs::create_dir(&folder).unwrap();
    let path = write(dir.path(), "--work-project--/session.jsonl", PI);
    let store = Store::open(&config).unwrap();
    let row = register(&store, &config, &path, None);
    capture(&store, &config, &row, 2_000);
    let claim = store
        .claim_extraction_intent("test", "rules-v1", 1_000, 2_100)
        .unwrap()
        .unwrap();
    assert!(store.complete_extraction(&claim, 0, 2_200).unwrap());
    drop(store);

    config.sources.roots[0]
        .pi_workspaces
        .insert("/work/project".into(), "example.org/team/project".into());
    let store = Store::open(&config).unwrap();
    let row = store.source_by_id(&row.source_id).unwrap().unwrap();
    assert_eq!(capture(&store, &config, &row, 3_000).records, 0);
    let claim = store
        .claim_extraction_intent("test", "rules-v1", 1_000, 3_100)
        .unwrap()
        .unwrap();
    let row = register_hinted_source(
        &store,
        &config.sources.roots[0],
        &path,
        None,
        Some("wrong/project"),
        3_200,
    )
    .unwrap();
    assert!(row.repository_verified);
    assert_eq!(row.repository.as_deref(), Some("example.org/team/project"));
    capture(&store, &config, &row, 3_300);
    assert!(store.complete_extraction(&claim, 1, 3_400).unwrap());
    drop(store);

    config.sources.roots[0].pi_workspaces.clear();
    let store = Store::open(&config).unwrap();
    assert_eq!(store.approved_repository(&row, Some("/work/project")), None);
    capture(&store, &config, &row, 4_000);
    assert!(
        !store
            .source_by_id(&row.source_id)
            .unwrap()
            .unwrap()
            .repository_verified
    );
}

#[test]
fn pi_workspace_requires_one_matching_header_and_folder() {
    for (folder, fixture) in [
        ("--other--", PI.to_string()),
        (
            "--work-project--",
            PI.replace("/work/project", "/work-project"),
        ),
        ("--work-project--", PI.repeat(2)),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config(dir.path(), "pi", None);
        config.sources.roots[0]
            .pi_workspaces
            .insert("/work/project".into(), "example.org/team/project".into());
        let store = Store::open(&config).unwrap();
        std::fs::create_dir(sources_dir(dir.path()).join(folder)).unwrap();
        let path = write(dir.path(), &format!("{folder}/session.jsonl"), &fixture);
        let row = register(&store, &config, &path, None);
        assert!(capture(&store, &config, &row, 2_000).records > 0);
        assert!(
            !store
                .source_by_id(&row.source_id)
                .unwrap()
                .unwrap()
                .repository_verified
        );
    }
}

#[test]
fn source_identity_mismatch_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config(dir.path(), "pi", None);
    let store = Store::open(&config).expect("open");
    let path = write(dir.path(), "session.jsonl", PI);
    let error = register_hinted_source(
        &store,
        &config.sources.roots[0],
        &path,
        Some("not-the-header-id"),
        None,
        1_000,
    )
    .expect_err("mismatched native identity");
    assert_eq!(error.reason, "SOURCE_IDENTITY_MISMATCH");
}

#[test]
fn discovery_walks_nested_session_directories() {
    let dir = tempfile::tempdir().expect("dir");
    let root_dir = sources_dir(dir.path());
    // Pi and Claude nest sessions one level below the configured root.
    let nested = root_dir.join("--Users-someone-project--");
    std::fs::create_dir_all(&nested).expect("nested dir");
    std::fs::write(nested.join("session-a.jsonl"), PI).expect("nested session");
    std::fs::write(root_dir.join("top-level.jsonl"), PI).expect("top-level session");
    std::fs::write(nested.join("notes.txt"), "not a session").expect("noise");
    let config = config(dir.path(), "pi", None);
    let store = Store::open(&config).expect("open");
    let root = config.sources.roots.first().expect("root").clone();

    let (registered, _cursor, complete) =
        discover_page(&store, &root, None, 50, 1_000).expect("discover");
    assert!(complete);
    let paths: Vec<String> = registered
        .iter()
        .map(|row| row.canonical_path.clone())
        .collect();
    assert_eq!(paths.len(), 2, "both sessions discovered: {paths:?}");
    assert!(
        paths.iter().any(|path| path.ends_with("session-a.jsonl")),
        "nested session discovered: {paths:?}"
    );
    assert!(
        !paths.iter().any(|path| path.ends_with("notes.txt")),
        "non-session files ignored: {paths:?}"
    );
    // A second page with the cursor does not re-register the same files.
    let (_, cursor, _) = discover_page(&store, &root, None, 1, 1_000).expect("first page");
    let (again, _, _) =
        discover_page(&store, &root, cursor.as_deref(), 50, 1_000).expect("second page");
    assert!(
        !again.is_empty() || registered.len() == 1,
        "paging stays consistent"
    );
}

#[test]
fn claude_sessions_with_leading_control_records_still_register() {
    let dir = tempfile::tempdir().expect("dir");
    let root_dir = sources_dir(dir.path());
    let project = root_dir.join("-Users-someone-project-");
    std::fs::create_dir_all(&project).expect("project dir");
    // Claude Code writes queue bookkeeping before the first turn.
    let prefixed = format!(
        "{}\n{}\n{}",
        r#"{"type":"queue-operation","operation":"enqueue","timestamp":"2026-10-04T11:51:55.796Z","sessionId":"cl-golden-1"}"#,
        r#"{"type":"queue-operation","operation":"dequeue","timestamp":"2026-10-04T11:51:55.796Z","sessionId":"cl-golden-1"}"#,
        CLAUDE.trim_end()
    );
    std::fs::write(project.join("session.jsonl"), prefixed).expect("session file");
    let config = config(dir.path(), "claude", None);
    let store = Store::open(&config).expect("open");
    let root = config.sources.roots.first().expect("root").clone();

    let (registered, _cursor, _) = discover_page(&store, &root, None, 50, 1_000).expect("discover");
    assert_eq!(
        registered.len(),
        1,
        "a Claude session behind control records must still register"
    );
    assert_eq!(
        registered[0].native_session_id.as_deref(),
        Some("cl-golden-1"),
        "identity comes from the matched turn record, not the control lines"
    );
}

#[test]
fn a_record_larger_than_one_quantum_is_skipped_and_capture_moves_on() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = config(dir.path(), "pi", None);
    config.sources.quantum_bytes = 1024;
    config.sources.max_record_bytes = 2 * 1024;
    let store = Store::open(&config).expect("open");
    let oversized = format!(
        "{{\"type\":\"message\",\"pad\":\"{}\"}}\n",
        "x".repeat(10 * 1024)
    );
    let contents = format!(
        "{}{}",
        oversized,
        PI.replace("pi-golden-1", "pi-after-big-1")
    );
    let path = write(dir.path(), "big.jsonl", &contents);
    let row = register(&store, &config, &path, Some("pi-after-big-1"));
    let mut report = capture(&store, &config, &row, 2_000);
    for tick in 0..50 {
        if report.state == "caught_up" {
            break;
        }
        let row = store
            .source_by_id(&row.source_id)
            .expect("get")
            .expect("row");
        report = capture(&store, &config, &row, 2_100 + tick);
    }
    assert_eq!(
        report.state, "caught_up",
        "capture finishes past the oversized record"
    );
    assert_eq!(
        report.offset as u64,
        std::fs::metadata(&path).expect("meta").len()
    );
    assert!(report.skipped >= 1, "the oversized record is counted");
    assert_eq!(
        store
            .source_record_count(&row.source_id, &report.generation)
            .expect("count"),
        5,
        "the records after it are captured"
    );
}

#[test]
fn copilot_session_over_the_old_turn_cap_is_captured_in_full() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config(dir.path(), "copilot", None);
    let store = Store::open(&config).expect("open");
    let path = sources_dir(dir.path()).join("session-store.db");
    {
        let connection = rusqlite::Connection::open(&path).expect("open db");
        connection
            .execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT, repository TEXT, branch TEXT, \
                 summary TEXT, created_at TEXT, updated_at TEXT); \
                 CREATE TABLE turns (session_id TEXT, turn_index INTEGER, user_message TEXT, \
                 assistant_response TEXT, timestamp TEXT); \
                 INSERT INTO sessions VALUES ('long', '/work', 'owner/name', 'main', '', \
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:05Z'); \
                 INSERT INTO sessions VALUES ('short', '/work', 'owner/name', 'main', '', \
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:06Z'); \
                 INSERT INTO turns VALUES ('short', 1, 'Still captured?', 'Yes.', \
                 '2026-01-01T00:00:06Z');",
            )
            .expect("schema");
        // One more turn than the per-session cap, in the earlier session.
        connection
            .execute(
                "WITH RECURSIVE turn(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM turn WHERE n < 10001) \
                 INSERT INTO turns SELECT 'long', n, 'question ' || n, 'answer ' || n, \
                 '2026-01-01T00:00:05Z' FROM turn",
                [],
            )
            .expect("turns");
    }
    let mut row = register(&store, &config, &path, None);
    let (report, quanta) = capture_until_caught_up(&store, &config, &mut row);
    assert!(quanta > 1, "the long session spans several quanta");
    assert_eq!(
        store
            .source_record_count(&row.source_id, &report.generation)
            .expect("count"),
        // 10,001 turns of two records each, the long session record, then the short
        // session's question, answer and session record.
        20_003 + 3,
        "every turn of the long session is captured, and so is the short session"
    );
}

/// Capture one quantum after another until the pass reports caught_up, returning
/// the final report and how many quanta it took. Each quantum is bounded, so a
/// record count above the budget means a quantum overgrew.
fn capture_until_caught_up(
    store: &Store,
    config: &ResolvedConfig,
    row: &mut lore_core::store::SourceRow,
) -> (lore_core::ingestion::CaptureReport, usize) {
    let mut quanta = 0;
    loop {
        let report = capture(store, config, row, 2_000);
        assert_ne!(report.state, "failed", "{report:?}");
        assert_eq!(report.skipped, 0, "{report:?}");
        assert!(report.reason.is_none(), "{report:?}");
        // A quantum commits at most its record budget plus one turn page and session.
        assert!(report.records <= 2_048 + 512 + 1, "{report:?}");
        quanta += 1;
        *row = store
            .source_by_id(&row.source_id)
            .expect("row")
            .expect("row present");
        if report.state == "caught_up" {
            return (report, quanta);
        }
        assert!(quanta < 1_000, "capture never settled: {report:?}");
    }
}

#[test]
fn copilot_session_updated_between_quanta_does_not_skip_later_sessions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config(dir.path(), "copilot", None);
    let store = Store::open(&config).expect("open");
    let path = sources_dir(dir.path()).join("session-store.db");
    {
        let connection = rusqlite::Connection::open(&path).expect("open db");
        connection
            .execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT, repository TEXT, branch TEXT, \
                 summary TEXT, created_at TEXT, updated_at TEXT); \
                 CREATE TABLE turns (session_id TEXT, turn_index INTEGER, user_message TEXT, \
                 assistant_response TEXT, timestamp TEXT); \
                 INSERT INTO sessions VALUES ('long', '/work', 'owner/name', 'main', '', \
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:05Z'); \
                 INSERT INTO sessions VALUES ('short', '/work', 'owner/name', 'main', '', \
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:06Z'); \
                 INSERT INTO turns VALUES ('short', 1, 'Still captured?', 'Yes.', \
                 '2026-01-01T00:00:06Z');",
            )
            .expect("schema");
        connection
            .execute(
                "WITH RECURSIVE turn(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM turn WHERE n < 10001) \
                 INSERT INTO turns SELECT 'long', n, 'question ' || n, 'answer ' || n, \
                 '2026-01-01T00:00:05Z' FROM turn",
                [],
            )
            .expect("turns");
    }
    let mut row = register(&store, &config, &path, None);
    // The first quantum reads part of the long session and completes no session.
    let first = capture(&store, &config, &row, 2_000);
    assert_eq!(first.state, "growing", "{first:?}");
    // The long session gains activity while the pass is part-way through it. Its
    // stamp now sorts after the short session, which the pass must still reach.
    rusqlite::Connection::open(&path)
        .expect("reopen db")
        .execute(
            "UPDATE sessions SET updated_at = '2026-01-01T00:00:09Z' WHERE id = 'long'",
            [],
        )
        .expect("touch long session");
    row = store
        .source_by_id(&row.source_id)
        .expect("row")
        .expect("row present");
    let (report, _) = capture_until_caught_up(&store, &config, &mut row);
    assert_eq!(
        store
            .source_record_count(&row.source_id, &report.generation)
            .expect("count"),
        // The long session's 10,001 turns and its session record, then the short
        // session's question, answer and session record.
        20_003 + 3,
        "the short session is captured even though the long session moved past it"
    );
}

#[test]
fn a_hint_is_checked_against_the_identifying_record_not_the_first_line() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config(dir.path(), "claude", None);
    let store = Store::open(&config).expect("open");
    // Claude Code starts a transcript with bookkeeping records before the first turn.
    let path = write(
        dir.path(),
        "control-first.jsonl",
        "{\"type\":\"queue-operation\",\"operation\":\"enqueue\"}\n\
         {\"type\":\"user\",\"sessionId\":\"actual-session\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
    );
    let error = register_hinted_source(
        &store,
        &config.sources.roots[0],
        &path,
        Some("some-other-session"),
        None,
        1_000,
    )
    .expect_err("a hint must be compared with the identifying record");
    assert_eq!(error.reason, "SOURCE_IDENTITY_MISMATCH");

    let row = register_hinted_source(
        &store,
        &config.sources.roots[0],
        &path,
        Some("actual-session"),
        None,
        1_001,
    )
    .expect("matching hint registers");
    assert_eq!(row.native_session_id.as_deref(), Some("actual-session"));
}

#[test]
fn an_upgraded_parser_leaves_older_captures_alone_and_reads_new_evidence() {
    use lore_core::ingestion::is_unchanged;
    use std::io::Write;
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config(dir.path(), "claude", None);
    let store = Store::open(&config).expect("open");
    let path = write(dir.path(), "session.jsonl", CLAUDE);
    let row = register(&store, &config, &path, None);
    let first = capture(&store, &config, &row, lore_core::now_ms() + 1_000);
    let connection = rusqlite::Connection::open(&config.store_path).expect("open store");
    connection
        .execute_batch(
            "UPDATE sources SET parser_version = '1', \
             parser_state = json_remove(parser_state, '$.links'); \
             UPDATE source_records SET text = 'older reading';",
        )
        .expect("age the capture");
    let stored = || {
        let row = store
            .source_by_id(&row.source_id)
            .expect("get")
            .expect("row");
        let records = store
            .source_records(&row.source_id, &row.generation, 100)
            .expect("records");
        (row, records)
    };
    let (aged, before) = stored();
    assert!(is_unchanged(&store, &config.sources.roots[0], &aged));
    capture(&store, &config, &aged, lore_core::now_ms() + 2_000);
    let (aged, after) = stored();
    assert_eq!(after.len(), before.len());
    assert!(after.iter().all(|record| record.text == "older reading"));

    let mut file = std::fs::File::options()
        .append(true)
        .open(&path)
        .expect("open");
    writeln!(
        file,
        r#"{{"type":"user","uuid":"later","parentUuid":"never-seen","sessionId":"s","message":{{"content":"new evidence"}}}}"#
    )
    .expect("append");
    let second = capture(&store, &config, &aged, lore_core::now_ms() + 3_000);
    assert_eq!(second.generation, first.generation);
    let (row, records) = stored();
    assert_eq!(records.len(), before.len() + 1);
    assert!(records.iter().any(|record| record.text == "new evidence"));
    for old in &before {
        assert!(records.iter().any(|record| {
            record.evidence_key == old.evidence_key
                && record.text == old.text
                && record.completeness == old.completeness
        }));
    }
    assert_eq!(
        row.parser_version, "1",
        "the older capture stays identifiable"
    );
}

#[test]
fn a_sweep_skips_a_source_only_while_nothing_about_it_changed() {
    use lore_core::ingestion::is_unchanged;
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config(dir.path(), "pi", None);
    let root = &config.sources.roots[0];
    let store = Store::open(&config).expect("open");
    let path = write(dir.path(), "session.jsonl", PI);
    let row = register(&store, &config, &path, Some("pi-golden-1"));
    assert!(!is_unchanged(&store, root, &row), "not captured yet");
    capture(&store, &config, &row, lore_core::now_ms() + 1_000);
    let row = store
        .source_by_id(&row.source_id)
        .expect("get")
        .expect("row");
    assert!(is_unchanged(&store, root, &row));
    // A rewrite of the same length still counts as a change.
    let file = std::fs::File::options()
        .write(true)
        .open(&path)
        .expect("open");
    file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
        .expect("touch");
    assert!(!is_unchanged(&store, root, &row));
}

#[cfg(unix)]
#[test]
fn one_unreadable_folder_does_not_hide_the_other_sessions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let config = config(dir.path(), "pi", None);
    let store = Store::open(&config).expect("open");
    let closed = sources_dir(dir.path()).join("a-closed");
    std::fs::create_dir(&closed).expect("folder");
    write(dir.path(), "session.jsonl", PI);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    let page = discover_page(&store, &config.sources.roots[0], None, 256, 1_000);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    assert_eq!(page.expect("discover").0.len(), 1);
}
