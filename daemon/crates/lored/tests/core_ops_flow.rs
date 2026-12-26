//! Onboarding, maintenance, reflection, deferred processing and backfill.

use std::path::Path;
use std::time::Duration;

use protocol::RequestMeta;
use serde_json::{Value, json};

mod support;
use support::Daemon;

fn meta(store_id: Option<&str>) -> RequestMeta {
    RequestMeta {
        client_id: "test.rust.coreops".to_string(),
        request_id: format!("request-{}", uuid::Uuid::new_v4()),
        session_id: None,
        expected_store_id: store_id.map(str::to_string),
        timeout_ms: None,
        required_capabilities: Vec::new(),
    }
}

async fn call(socket: &Path, route: &str, params: Value, store_id: Option<&str>) -> (u16, Value) {
    for _ in 0..500 {
        if let Ok(outcome) = lore::request(socket, route, meta(store_id), params.clone()).await {
            let body = serde_json::from_str::<Value>(&outcome.body).unwrap_or(Value::Null);
            return (outcome.status_code, body);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "daemon never accepted requests; stderr:\n{}",
        support::stderr_for(socket)
    );
}

async fn store_id(daemon: &Daemon) -> String {
    let (_, status) = call(&daemon.socket, "/v2/status", json!({}), None).await;
    status["storeId"].as_str().expect("store").to_string()
}

async fn retain(socket: &Path, store_id: &str, key: &str, kind: &str, content: &str) -> String {
    let (code, body) = call(
        socket,
        "/v2/retain",
        json!({
            "idempotencyKey": key,
            "type": kind,
            "content": content,
            "scope": "global"
        }),
        Some(store_id),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    body["result"]["memoryId"]
        .as_str()
        .expect("memory id")
        .to_string()
}

#[tokio::test]
async fn onboard_is_idempotent_and_updates_in_place() {
    let daemon = Daemon::start();
    let store_id = store_id(&daemon).await;

    let (code, onboarded) = call(
        &daemon.socket,
        "/v2/admin/onboard",
        json!({
            "idempotencyKey": "onboard-1",
            "userName": "Matt",
            "assistantName": "Felix",
            "voice": "collaborative",
            "warmth": "warm",
            "collaborative": true,
            "useNameNaturally": true
        }),
        Some(&store_id),
    )
    .await;
    assert_eq!(code, 200, "{onboarded}");
    let assistant = onboarded["result"]["assistant"]["memoryId"]
        .as_str()
        .expect("assistant slot")
        .to_string();
    let user = onboarded["result"]["user"]["memoryId"]
        .as_str()
        .expect("user slot")
        .to_string();
    assert_eq!(onboarded["result"]["assistant"]["created"], true);

    // Repeating the same input keeps both memory ids and creates nothing.
    let (_, repeat) = call(
        &daemon.socket,
        "/v2/admin/onboard",
        json!({
            "idempotencyKey": "onboard-2",
            "userName": "Matt",
            "assistantName": "Felix",
            "voice": "collaborative",
            "warmth": "warm",
            "collaborative": true,
            "useNameNaturally": true
        }),
        Some(&store_id),
    )
    .await;
    assert_eq!(repeat["result"]["assistant"]["memoryId"], assistant);
    assert_eq!(repeat["result"]["user"]["memoryId"], user);
    assert_eq!(repeat["result"]["assistant"]["created"], false);

    // A changed voice updates the same slot instead of duplicating it.
    let (code, updated) = call(
        &daemon.socket,
        "/v2/admin/onboard",
        json!({ "idempotencyKey": "onboard-3", "assistantName": "Felix", "voice": "playful" }),
        Some(&store_id),
    )
    .await;
    assert_eq!(code, 200, "{updated}");
    assert_eq!(updated["result"]["assistant"]["memoryId"], assistant);

    let (code, recall) = call(
        &daemon.socket,
        "/v2/recall",
        json!({ "query": "assistant voice", "limit": 5 }),
        Some(&store_id),
    )
    .await;
    assert_eq!(code, 200, "{recall}");
    let context = recall["result"]["context"].as_str().unwrap_or("");
    assert!(context.contains("playful"), "{context}");
    assert!(!context.contains("collaborative voice"), "{context}");
    // Preferences the update did not mention stay, as they do in v1.
    assert!(context.contains("Warmth: warm."), "{context}");

    let (_, invalid) = call(
        &daemon.socket,
        "/v2/admin/onboard",
        json!({ "idempotencyKey": "onboard-4" }),
        Some(&store_id),
    )
    .await;
    assert_eq!(invalid["error"]["reason"], "ADMIN_ARGUMENT_INVALID");
}

#[tokio::test]
async fn maintenance_inventory_reports_and_refuses_unknown_tasks() {
    let daemon = Daemon::start();
    let store_id = store_id(&daemon).await;
    let _retained = retain(
        &daemon.socket,
        &store_id,
        "core-maint-1",
        "note",
        "Retained for the maintenance inventory check.",
    )
    .await;

    // Status lists the ported inventory and its run history.
    let (code, status) = call(
        &daemon.socket,
        "/v2/admin/maintenance",
        json!({ "action": "status" }),
        Some(&store_id),
    )
    .await;
    assert_eq!(code, 200, "{status}");
    assert_eq!(
        status["result"]["taskStates"]
            .as_array()
            .expect("states")
            .len(),
        9
    );

    // A manual dry run of deferred extraction is bounded and recorded.
    let (code, dry) = call(
        &daemon.socket,
        "/v2/admin/maintenance",
        json!({ "action": "run", "idempotencyKey": "maint-dry-1", "task": "deferredExtraction", "dryRun": true }),
        Some(&store_id),
    )
    .await;
    assert_eq!(code, 200, "{dry}");
    assert_eq!(dry["result"]["state"], "complete");
    assert_eq!(dry["result"]["dryRun"], true);
    assert!(dry["result"]["runId"].as_str().is_some());

    // Unknown tasks are refused with the known inventory named.
    let (code, unknown) = call(
        &daemon.socket,
        "/v2/admin/maintenance",
        json!({ "action": "run", "idempotencyKey": "maint-unknown-1", "task": "not_a_task" }),
        Some(&store_id),
    )
    .await;
    assert_eq!(code, 400, "{unknown}");
    assert_eq!(unknown["error"]["reason"], "ADMIN_ARGUMENT_INVALID");
}

#[tokio::test]
async fn reflect_builds_and_optionally_persists_a_digest() {
    let daemon = Daemon::start();
    let store_id = store_id(&daemon).await;
    retain(
        &daemon.socket,
        &store_id,
        "core-reflect-1",
        "user_preference",
        "Prefer concise commit messages.",
    )
    .await;
    retain(
        &daemon.socket,
        &store_id,
        "core-reflect-2",
        "standing_directive",
        "Always run the test suite before pushing.",
    )
    .await;

    let (code, digest) = call(
        &daemon.socket,
        "/v2/admin/reflect",
        json!({ "limit": 10 }),
        Some(&store_id),
    )
    .await;
    assert_eq!(code, 200, "{digest}");
    let text = digest["result"]["text"].as_str().expect("text");
    assert!(text.contains("concise commit messages"), "{text}");
    assert!(text.contains("run the test suite"), "{text}");
    assert!(digest["result"]["persisted"].is_null());
    assert_eq!(
        digest["result"]["memoryIds"].as_array().expect("ids").len(),
        2
    );

    let (code, persisted) = call(
        &daemon.socket,
        "/v2/admin/reflect",
        json!({ "limit": 10, "persist": true, "idempotencyKey": "reflect-persist-1" }),
        Some(&store_id),
    )
    .await;
    assert_eq!(code, 200, "{persisted}");
    let memory_id = persisted["result"]["persisted"]
        .as_str()
        .expect("persisted id");

    let (_, recall) = call(
        &daemon.socket,
        "/v2/recall",
        json!({ "query": "reflection digest", "limit": 5 }),
        Some(&store_id),
    )
    .await;
    assert!(
        recall["result"]["context"]
            .as_str()
            .unwrap_or("")
            .contains("Reflection"),
        "{recall}"
    );

    // The query itself is never persisted: a query that matches nothing
    // yields an empty digest.
    let (_, empty) = call(
        &daemon.socket,
        "/v2/admin/reflect",
        json!({ "query": "zzzz-no-such-term", "persist": true, "idempotencyKey": "reflect-empty-1" }),
        Some(&store_id),
    )
    .await;
    assert_eq!(empty["result"]["text"], "");
    assert!(empty["result"]["persisted"].is_null());
    assert!(!memory_id.is_empty());
}

#[tokio::test]
async fn deferred_process_and_backfill_are_bounded_noops_without_sources() {
    let daemon = Daemon::start();
    let store_id = store_id(&daemon).await;

    let (code, deferred) = call(
        &daemon.socket,
        "/v2/admin/deferred-process",
        json!({ "limit": 4 }),
        Some(&store_id),
    )
    .await;
    assert_eq!(code, 200, "{deferred}");
    assert_eq!(deferred["result"]["claimed"], 0);

    let (code, backfill) = call(
        &daemon.socket,
        "/v2/admin/backfill",
        json!({}),
        Some(&store_id),
    )
    .await;
    assert_eq!(code, 200, "{backfill}");
    assert_eq!(backfill["result"]["roots"], 0);
    assert_eq!(backfill["result"]["discovered"], 0);
}

#[tokio::test]
async fn keyed_admin_writes_are_replayed_and_conflicting_reuse_is_refused() {
    let daemon = Daemon::start();
    let store_id = store_id(&daemon).await;
    retain(
        &daemon.socket,
        &store_id,
        "receipt-source",
        "note",
        "Retries of admin writes must not duplicate records.",
    )
    .await;

    let params = json!({ "limit": 10, "persist": true, "idempotencyKey": "reflect-once" });
    let (code, first) = call(
        &daemon.socket,
        "/v2/admin/reflect",
        params.clone(),
        Some(&store_id),
    )
    .await;
    assert_eq!(code, 200, "{first}");
    let persisted = first["result"]["persisted"].clone();
    assert!(persisted.is_string(), "{first}");

    // The same request after a lost response returns the stored result and writes nothing new.
    let (code, replay) = call(&daemon.socket, "/v2/admin/reflect", params, Some(&store_id)).await;
    assert_eq!(code, 200, "{replay}");
    assert_eq!(
        replay["result"]["persisted"], persisted,
        "replay returns the first result"
    );
    let (_, status) = call(&daemon.socket, "/v2/status", json!({}), Some(&store_id)).await;
    let memories = status["result"]["counts"]["activeMemories"]
        .as_str()
        .expect("count");

    // The same key with different parameters is a conflict, not a second write.
    let (code, conflict) = call(
        &daemon.socket,
        "/v2/admin/reflect",
        json!({ "limit": 3, "persist": true, "idempotencyKey": "reflect-once" }),
        Some(&store_id),
    )
    .await;
    assert_eq!(code, 409, "{conflict}");
    let (_, after) = call(&daemon.socket, "/v2/status", json!({}), Some(&store_id)).await;
    assert_eq!(
        after["result"]["counts"]["activeMemories"]
            .as_str()
            .expect("count"),
        memories
    );
}

#[tokio::test]
async fn explain_refuses_a_context_budget_beyond_the_configured_maximum() {
    let daemon = Daemon::start();
    let store_id = store_id(&daemon).await;
    let (code, body) = call(
        &daemon.socket,
        "/v2/admin/explain",
        json!({ "query": "anything", "contextBytes": 100_000_000u64 }),
        Some(&store_id),
    )
    .await;
    assert_eq!(code, 400, "{body}");
    assert_eq!(body["error"]["reason"], "INVALID_CONTEXT_BYTES");
}
