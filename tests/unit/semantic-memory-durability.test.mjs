import assert from "node:assert/strict";
import { describe, test } from "node:test";

import { FTS5_AVAILABLE, withFixtureDb } from "../helpers/fixture-db.mjs";

const SKIP_NO_FTS5 = !FTS5_AVAILABLE
  ? "FTS5 not compiled into this Node.js SQLite build (Copilot CLI runtime has it; check your local Node install)"
  : false;

describe("LoreDb semantic memory durability verification", () => {
  test("insertSemanticMemory returns an id that is durably visible via an independent connection", { skip: SKIP_NO_FTS5 }, async () => {
    const { db, cleanup } = await withFixtureDb();

    try {
      const id = db.insertSemanticMemory({
        type: "user_preference",
        content: "Durability smoke test memory.",
        scope: "global",
        confidence: 1,
        tags: [],
      });

      assert.ok(id, "expected insertSemanticMemory to return a truthy id");
      // Should not throw: the row genuinely exists and is visible from a
      // brand-new connection, not just the writer's own cached connection.
      assert.doesNotThrow(() => db.verifySemanticMemoryDurability(id));
    } finally {
      cleanup();
    }
  });

  test("verifySemanticMemoryDurability throws when the id is not durably visible", { skip: SKIP_NO_FTS5 }, async () => {
    const { db, cleanup } = await withFixtureDb();

    try {
      assert.throws(
        () => db.verifySemanticMemoryDurability("id-that-was-never-inserted"),
        /did not durably persist/,
      );
    } finally {
      cleanup();
    }
  });

  test("upsert paths (manual and scoped matches) still pass durability verification", { skip: SKIP_NO_FTS5 }, async () => {
    const { db, cleanup } = await withFixtureDb();

    try {
      const firstId = db.insertSemanticMemory({
        type: "user_preference",
        content: "Repeated preference for dedup testing.",
        scope: "global",
        confidence: 0.8,
        tags: ["dedup"],
      });

      // Same type/content/scope should hit the scoped-match upsert path
      // (existing.id branch) rather than inserting a new row - this must
      // still pass durability verification using the existing row's id.
      const secondId = db.insertSemanticMemory({
        type: "user_preference",
        content: "Repeated preference for dedup testing.",
        scope: "global",
        confidence: 0.95,
        tags: ["dedup"],
      });

      assert.equal(secondId, firstId, "expected the scoped upsert to reuse the existing row's id");
      assert.doesNotThrow(() => db.verifySemanticMemoryDurability(secondId));
    } finally {
      cleanup();
    }
  });

  test("an explicit save replaces the text of the row its canonical key matches", { skip: SKIP_NO_FTS5 }, async () => {
    const { db, cleanup } = await withFixtureDb({ seed: false });
    try {
      const save = (content, source) => db.insertSemanticMemory({
        type: "decision", content, repository: "o/r", scope: "repo",
        metadata: { source, decisionChoice: "use sqlite" },
      });
      const first = save("Use SQLite because it is embedded.", "lore_retain");
      assert.equal(save("Use SQLite because it has FTS5.", "lore_retain"), first);
      const text = () => db.db.prepare("SELECT content FROM semantic_memory WHERE id = ?").get(first).content;
      assert.equal(text(), "Use SQLite because it has FTS5.");
      assert.equal(db.searchSemantic({ query: "fts5", repository: "o/r" })[0]?.id, first);
      assert.equal(db.searchSemantic({ query: "embedded", repository: "o/r", expandAliases: false }).length, 0);
      save("Use SQLite, inferred wording.", "rule_extractor");
      assert.equal(text(), "Use SQLite because it has FTS5.", "inferred text never replaces explicit text");
    } finally {
      cleanup();
    }
  });

  test("an unqueried listing returns the newest eligible rows past ineligible pages", { skip: SKIP_NO_FTS5 }, async () => {
    const { db, cleanup } = await withFixtureDb({ seed: false });
    try {
      db.withSemanticMemoryTransaction(() => {
        for (let index = 0; index < 150; index += 1) {
          db.insertSemanticMemory({
            type: "learned_rule", content: `Rule ${index}`, repository: index < 5 ? "o/r" : "o/other", scope: "repo",
            updatedAt: new Date(Date.UTC(2026, 0, 1, 0, index)).toISOString(),
          });
        }
      });
      const rows = db.searchSemantic({ query: "", repository: "o/r", types: ["learned_rule"], limit: 3 });
      assert.deepEqual(rows.map((row) => row.content), ["Rule 4", "Rule 3", "Rule 2"]);
    } finally {
      cleanup();
    }
  });

  test("the content watermark moves on a correction that leaves counts unchanged", { skip: SKIP_NO_FTS5 }, async () => {
    const { db, cleanup } = await withFixtureDb({ seed: false });
    try {
      const id = db.insertSemanticMemory({ type: "learned_rule", content: "Old", scope: "global" });
      db.db.prepare("UPDATE semantic_memory SET updated_at = '2020-01-01T00:00:00.000Z' WHERE id = ?").run(id);
      const before = db.getContentWatermark();
      assert.equal(db.getContentWatermark(), before);
      db.db.prepare("UPDATE semantic_memory SET content = 'New', updated_at = '2020-01-02T00:00:00.000Z' WHERE id = ?").run(id);
      assert.notEqual(db.getContentWatermark(), before);
    } finally {
      cleanup();
    }
  });

  test("a failed scope change leaves no row changed", { skip: SKIP_NO_FTS5 }, async () => {
    const { db, cleanup } = await withFixtureDb({ seed: false });
    try {
      const ids = ["One", "Two"].map((content) => db.insertSemanticMemory({
        type: "learned_rule", content, repository: "o/r", scope: "repo",
      }));
      const audit = db.insertScopeOverrideAudit.bind(db);
      let calls = 0;
      db.insertScopeOverrideAudit = (entry) => {
        calls += 1;
        if (calls === 2) throw new Error("audit failed");
        return audit(entry);
      };
      assert.throws(() => db.applyScopeChanges({
        targetType: "semantic", ids, scope: "global", actor: "test", reason: "test", source: "test",
      }), /audit failed/);
      const scopes = db.db.prepare("SELECT DISTINCT scope FROM semantic_memory").all().map((row) => row.scope);
      assert.deepEqual(scopes, ["repo"]);
    } finally {
      cleanup();
    }
  });
});
