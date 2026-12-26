import assert from "node:assert/strict";
import { describe, test } from "node:test";

import { assembleMemoryCapsule } from "../../lib/context/capsule-assembler.mjs";
import { FTS5_AVAILABLE, withFixtureDb } from "../helpers/fixture-db.mjs";

const SKIP_NO_FTS5 = !FTS5_AVAILABLE && "FTS5 not compiled into this Node.js SQLite build";

describe("recall gaps", { skip: SKIP_NO_FTS5 }, () => {
  test("an episode is found when only some of the query words occur in it", async () => {
    const { db, cleanup } = await withFixtureDb();
    try {
      const episode = (id, summary) => db.upsertEpisodeDigest({
        id, sessionId: id, scope: "repo", repository: "fixture-repo", summary, actions: [], decisions: [], learnings: [],
        filesChanged: [], refs: [], themes: [], openItems: [], significance: 5, dateKey: "2026-12-20",
      });
      episode("kiwi", "Rewrote the kiwi checkout retry handling.");
      episode("other", "Updated the changelog.");
      const search = (query) => db.searchEpisodes({ query, repository: "fixture-repo", limit: 5 }).map((row) => row.session_id ?? row.sessionId);
      assert.deepEqual(search("kiwi checkout"), ["kiwi"]);
      assert.deepEqual(search("kiwi checkout zeppelin"), ["kiwi"]);
    } finally {
      cleanup();
    }
  });

  test("a memory too large for the budget does not hide a smaller one", async () => {
    const { db, config, cleanup } = await withFixtureDb();
    try {
      const save = (id, content) => db.insertSemanticMemory({ id, type: "fact", content, repository: "fixture-repo", scope: "repo", confidence: 1, tags: [] });
      save("large", `Kiwi checkout retries: ${"kiwi checkout retries detail ".repeat(200)}`);
      save("small", "Kiwi checkout retries stop after three attempts.");
      const result = await assembleMemoryCapsule({
        prompt: "What do we know about kiwi checkout retries?",
        repository: "fixture-repo",
        db,
        sessionStore: null,
        config,
        includeTrace: true,
      });
      assert.match(result.text, /stop after three attempts/);
    } finally {
      cleanup();
    }
  });
});
