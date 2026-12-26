import assert from "node:assert/strict";
import { describe, test } from "node:test";

import {
  consumeLatestMemoryHygieneSummary,
  evaluateMemoryHygieneCandidate,
  formatLatestMemoryHygieneSummary,
  rollbackMemoryHygiene,
  runMemoryHygiene,
} from "../../lib/memory/memory-hygiene.mjs";
import { FEATURE_PROMPT_VERSION } from "../../lib/inference/typesafe-features.mjs";
import { LoreDb } from "../../lib/db/db.mjs";
import { FTS5_AVAILABLE, withFixtureDb } from "../helpers/fixture-db.mjs";

const SKIP_NO_FTS5 = !FTS5_AVAILABLE
  ? "FTS5 not compiled into this Node.js SQLite build"
  : false;

function buildMemory(overrides = {}) {
  return {
    id: "memory-1",
    type: "open_loop",
    content: "Promote commit bdfb41e into main.",
    scope: "repo",
    repository: "matt-riley/lore",
    updated_at: "2026-07-27T10:00:00.000Z",
    ...overrides,
  };
}

function buildEpisode(overrides = {}) {
  return {
    sessionId: "session-2",
    repository: "matt-riley/lore",
    updatedAt: "2026-07-28T10:00:00.000Z",
    summary: "",
    actions: [],
    decisions: [],
    openItems: [],
    ...overrides,
  };
}

describe("evaluateMemoryHygieneCandidate", () => {
  for (const token of ["20261201", "defaced"]) {
    test(`a shared "${token}" is not evidence of a shared commit`, async () => {
      const result = await evaluateMemoryHygieneCandidate({
        memory: buildMemory({ content: `Fix the ${token} report export.` }),
        episodes: [buildEpisode({ summary: `Merged the ${token} dashboard into main.`, actions: [`Completed and merged ${token}.`] })],
        repository: "matt-riley/lore",
        isCommitAncestor: async () => true,
      });
      assert.notEqual(result.disposition, "resolved");
    });
  }

  test("resolves a repo-scoped commit promotion when the commit is now an ancestor", async () => {
    const result = await evaluateMemoryHygieneCandidate({
      memory: buildMemory(),
      episodes: [],
      repository: "matt-riley/lore",
      isCommitAncestor: async (commit) => commit === "bdfb41e",
    });

    assert.equal(result.disposition, "resolved");
    assert.equal(result.evidenceKind, "git_ancestry");
    assert.equal(result.evidenceValue, "bdfb41e");
  });

  test("does not resolve a global item from repo-local Git ancestry alone", async () => {
    const result = await evaluateMemoryHygieneCandidate({
      memory: buildMemory({
        scope: "global",
        repository: null,
      }),
      episodes: [],
      repository: "matt-riley/lore",
      isCommitAncestor: async () => true,
    });

    assert.equal(result.disposition, "ambiguous");
    assert.equal(result.reason, "global_requires_explicit_completion");
  });

  test("resolves a global item only from an exact target and explicit later completion", async () => {
    const target = "Refresh the daily profile after CI migration work";
    const result = await evaluateMemoryHygieneCandidate({
      memory: buildMemory({
        type: "assistant_goal",
        content: `Current assistant goal: ${target}`,
        scope: "global",
        repository: null,
      }),
      episodes: [
        buildEpisode({
          repository: "another/repository",
          decisions: [`Completed: ${target}.`],
        }),
      ],
      repository: "matt-riley/lore",
      isCommitAncestor: async () => false,
    });

    assert.equal(result.disposition, "resolved");
    assert.equal(result.evidenceKind, "episode_completion");
  });

  test("keeps an item active when a later episode still lists the same target as open", async () => {
    const result = await evaluateMemoryHygieneCandidate({
      memory: buildMemory(),
      episodes: [
        buildEpisode({
          decisions: ["Merged commit bdfb41e into main."],
          openItems: ["Promote commit bdfb41e into main."],
        }),
      ],
      repository: "matt-riley/lore",
      isCommitAncestor: async () => true,
    });

    assert.equal(result.disposition, "negative_evidence");
    assert.equal(result.reason, "later_episode_still_open");
  });

  test("rejects negated, conditional, quoted, and partial completion claims", async () => {
    const cases = [
      ["negated", "PR #123 is not merged."],
      ["future", "PR #123 will be merged after review."],
      ["conditional", "PR #123 should be merged once CI passes."],
      ["quoted", 'The release notes example says "PR #123 is merged" as a sample.'],
      ["partial", "PR #123 is partially merged."],
    ];
    for (const [label, line] of cases) {
      const result = await evaluateMemoryHygieneCandidate({
        memory: buildMemory({ content: "Merge PR #123 after review." }),
        episodes: [buildEpisode({ summary: line })],
        repository: "matt-riley/lore",
        isCommitAncestor: async () => false,
      });
      assert.notEqual(result.disposition, "resolved", `${label}: ${line}`);
      assert.equal(result.reason, "no_high_confidence_evidence", `${label}: ${line}`);
    }
  });

  test("still resolves a plain affirmative completion for the same target", async () => {
    const result = await evaluateMemoryHygieneCandidate({
      memory: buildMemory({ content: "Merge PR #123 after review." }),
      episodes: [buildEpisode({ summary: "PR #123 is merged." })],
      repository: "matt-riley/lore",
      isCommitAncestor: async () => false,
    });

    assert.equal(result.disposition, "resolved");
    assert.equal(result.reason, "repo_explicit_completion");
  });

  test("does not complete an unrelated open_loop from all tests green", async () => {
    const result = await evaluateMemoryHygieneCandidate({
      memory: buildMemory({
        content: "Finish the auth migration for billing.",
      }),
      episodes: [
        buildEpisode({
          summary: "All tests green.",
          actions: ["all tests green"],
        }),
      ],
      repository: "matt-riley/lore",
      isCommitAncestor: async () => false,
    });

    assert.equal(result.disposition, "ambiguous");
    assert.equal(result.reason, "no_high_confidence_evidence");
  });

  test("does not use another repository's completion evidence for a repo-scoped item", async () => {
    const result = await evaluateMemoryHygieneCandidate({
      memory: buildMemory(),
      episodes: [
        buildEpisode({
          repository: "other/repository",
          decisions: ["Merged commit bdfb41e into main."],
        }),
      ],
      repository: "matt-riley/lore",
      isCommitAncestor: async () => false,
    });

    assert.equal(result.disposition, "ambiguous");
    assert.equal(result.reason, "commit_not_ancestor");
  });
});

describe("TypeSafe vagueness signal", () => {
  const featureConfig = () => ({
    typesafe: {
      enabled: true,
      apiKey: "hygiene-key",
      timeoutMs: 1000,
      features: { enabled: true, minDurability: 0.5, minSpecificity: 0.5, maxMemoriesPerRun: 24 },
    },
  });

  function scoringFetch(specificities, calls = []) {
    const fetchImpl = async (_url, options = {}) => {
      const body = JSON.parse(String(options.body));
      calls.push(body);
      const answers = {};
      body.state.memories.forEach((memory, index) => {
        answers[`durable_${index}`] = { type: "noul", noul: 0.9 };
        answers[`specific_${index}`] = { type: "score", score: specificities[memory.id] ?? 0.3, confidence: 0.8 };
      });
      return {
        ok: true,
        status: 200,
        json: async () => ({ model: "jev-latest", answers, usage: { input_tokens: 10, output_tokens: 2 } }),
      };
    };
    return { fetchImpl, calls };
  }

  test("flags a vague memory without resolving it", async () => {
    const evaluation = await evaluateMemoryHygieneCandidate({
      memory: buildMemory({ metadata: { typesafe: { specificity: 0.2, promptVersion: FEATURE_PROMPT_VERSION } } }),
      episodes: [],
      minSpecificityValue: 0.5,
    });
    assert.equal(evaluation.disposition, "vague");
    assert.equal(evaluation.reason, "low_specificity");
    assert.equal(evaluation.evidenceValue, 0.2);
  });

  test("leaves a specific memory to the evidence rules", async () => {
    const evaluation = await evaluateMemoryHygieneCandidate({
      memory: buildMemory({ metadata: { typesafe: { specificity: 1.6, promptVersion: FEATURE_PROMPT_VERSION } } }),
      episodes: [],
      minSpecificityValue: 0.5,
    });
    assert.notEqual(evaluation.disposition, "vague");
  });

  test("ignores stale scores from an older question", async () => {
    const evaluation = await evaluateMemoryHygieneCandidate({
      memory: buildMemory({ metadata: { typesafe: { specificity: 0.1, promptVersion: 1 } } }),
      episodes: [],
      minSpecificityValue: 0.5,
    });
    assert.notEqual(evaluation.disposition, "vague");
  });

  test("never supersedes a vague memory, even in apply mode", { skip: SKIP_NO_FTS5 }, async () => {
    const { db, cleanup } = await withFixtureDb();
    try {
      db.insertSemanticMemory({
        id: "vague-loop",
        type: "open_loop",
        content: "Improve that gate.",
        repository: "fixture-repo",
        scope: "repo",
        confidence: 1,
        metadata: { typesafe: { specificity: 0.1, promptVersion: FEATURE_PROMPT_VERSION } },
      });
      const { fetchImpl } = scoringFetch({});
      const result = await runMemoryHygiene({
        db,
        repository: "fixture-repo",
        mode: "apply",
        config: featureConfig(),
        fetchImpl,
      });
      assert.equal(result.vagueCount, 1);
      assert.equal(result.resolvedCount, 0);
      const rows = db.searchSemantic({ query: "", repository: "fixture-repo", limit: 5 });
      assert.equal(rows.some((row) => row.id === "vague-loop"), true, "a model score must not delete a memory");
    } finally {
      cleanup();
    }
  });

  test("scores unscored memories once and reuses them", { skip: SKIP_NO_FTS5 }, async () => {
    const { db, cleanup } = await withFixtureDb();
    try {
      db.insertSemanticMemory({
        id: "loop",
        type: "open_loop",
        content: "Promote commit bdfb41e into main.",
        repository: "fixture-repo",
        scope: "repo",
        confidence: 1,
      });
      const first = scoringFetch({ loop: 0.2 });
      await runMemoryHygiene({ db, repository: "fixture-repo", mode: "shadow", config: featureConfig(), fetchImpl: first.fetchImpl });
      assert.equal(first.calls.length, 1);

      const stored = db.searchSemantic({ query: "", repository: "fixture-repo", limit: 5 })
        .find((row) => row.id === "loop");
      assert.equal(stored.metadata.typesafe.specificity, 0.2);

      const second = scoringFetch({ loop: 0.2 });
      const rerun = await runMemoryHygiene({ db, repository: "fixture-repo", mode: "shadow", config: featureConfig(), fetchImpl: second.fetchImpl });
      assert.equal(second.calls.length, 0, "stored specificity must be reused");
      assert.equal(rerun.vagueCount, 1);
    } finally {
      cleanup();
    }
  });

  test("does not score anything when the feature is off", { skip: SKIP_NO_FTS5 }, async () => {
    const { db, cleanup } = await withFixtureDb();
    try {
      db.insertSemanticMemory({
        id: "loop",
        type: "open_loop",
        content: "Promote commit bdfb41e into main.",
        repository: "fixture-repo",
        scope: "repo",
        confidence: 1,
      });
      let requested = false;
      const result = await runMemoryHygiene({
        db,
        repository: "fixture-repo",
        mode: "shadow",
        config: { typesafe: { enabled: true, apiKey: "k", features: { enabled: false } } },
        fetchImpl: async () => {
          requested = true;
          throw new Error("should not be called");
        },
      });
      assert.equal(requested, false);
      assert.equal(result.vagueCount, 0);
    } finally {
      cleanup();
    }
  });
});

describe("runMemoryHygiene", () => {
  test("shadow mode records a candidate without superseding the memory", async () => {
    const artifacts = [];
    const forgotten = [];
    const db = {
      listActiveStabilisationMemories: () => [buildMemory()],
      listMemoryHygieneEpisodes: () => [],
      insertTrajectoryArtifact: (artifact) => {
        artifacts.push(artifact);
        return "artifact-shadow";
      },
      forgetMemory: (input) => forgotten.push(input),
    };

    const result = await runMemoryHygiene({
      db,
      repository: "matt-riley/lore",
      mode: "shadow",
      isCommitAncestor: async () => true,
    });

    assert.equal(result.resolvedCount, 0);
    assert.equal(result.candidateCount, 1);
    assert.deepStrictEqual(forgotten, []);
    assert.equal(artifacts[0].outcome, "candidate");
  });

  test("apply mode supersedes eligible memory with an automated marker and audit artifact", async () => {
    const artifacts = [];
    const forgotten = [];
    const db = {
      listActiveStabilisationMemories: () => [buildMemory()],
      listMemoryHygieneEpisodes: () => [],
      insertTrajectoryArtifact: (artifact) => {
        artifacts.push(artifact);
        return "artifact-apply";
      },
      forgetMemory: (input) => forgotten.push(input),
    };

    const result = await runMemoryHygiene({
      db,
      repository: "matt-riley/lore",
      mode: "apply",
      runId: "run-123",
      isCommitAncestor: async () => true,
    });

    assert.equal(result.resolvedCount, 1);
    assert.deepStrictEqual(forgotten, [{
      id: "memory-1",
      supersededBy: "auto-hygiene:run-123",
      actor: "memory_hygiene",
      reason: "auto-hygiene:run-123",
    }]);
    assert.equal(artifacts[0].outcome, "resolved");
    assert.equal(artifacts[0].context.marker, "auto-hygiene:run-123");
  });

  test("rollback reverses this run's suppression so retrieval works again after restart", async () => {
    const { db, config, cleanup } = await withFixtureDb();
    const query = "bdfb41e";
    try {
      db.insertSemanticMemory({ id: "hygiene-goal", type: "open_loop", content: `Promote commit ${query} into main.`, repository: "matt-riley/lore", scope: "repo", confidence: 0.9 });
      assert.equal(db.searchSemantic({ query, repository: "matt-riley/lore" }).length, 1);

      await runMemoryHygiene({ db, repository: "matt-riley/lore", mode: "apply", runId: "run-restore", isCommitAncestor: async () => true });
      assert.equal(db.searchSemantic({ query, repository: "matt-riley/lore" }).length, 0, "hygiene suppression blocks retrieval");
      const suppression = db.db.prepare("SELECT actor, reason FROM memory_suppression WHERE memory_id = ?").get("hygiene-goal");
      assert.equal(suppression.actor, "memory_hygiene");
      assert.equal(suppression.reason, "auto-hygiene:run-restore");

      const rolled = rollbackMemoryHygiene({ db, marker: "auto-hygiene:run-restore", actor: "operator", reason: "false positive" });
      assert.deepEqual(rolled.restoredMemoryIds, ["hygiene-goal"]);
      assert.equal(db.db.prepare("SELECT COUNT(*) n FROM memory_suppression WHERE memory_id = ?").get("hygiene-goal").n, 0, "run suppressions are reversed");
      assert.equal(db.searchSemantic({ query, repository: "matt-riley/lore" }).length, 1, "memory is retrievable after rollback");

      db.close();
      const reopened = new LoreDb(config);
      reopened.initialize();
      try {
        assert.equal(reopened.searchSemantic({ query, repository: "matt-riley/lore" }).length, 1, "retrieval eligibility survives restart");
      } finally {
        reopened.close();
      }
    } finally {
      cleanup();
    }
  });

  test("rollback leaves manual forget suppressions blocking retrieval", async () => {
    const { db, cleanup } = await withFixtureDb();
    try {
      db.insertSemanticMemory({ id: "hygiene-goal", type: "open_loop", content: "Promote commit bdfb41e into main.", repository: "matt-riley/lore", scope: "repo", confidence: 0.9 });
      db.insertSemanticMemory({ id: "manual-goal", type: "open_loop", content: "Promote commit feedface into main.", repository: "matt-riley/lore", scope: "repo", confidence: 0.9 });
      db.forgetMemory({ id: "manual-goal", actor: "user", reason: "manual_forget" });

      await runMemoryHygiene({ db, repository: "matt-riley/lore", mode: "apply", runId: "run-mixed", isCommitAncestor: async () => true });
      const rolled = rollbackMemoryHygiene({ db, marker: "auto-hygiene:run-mixed", actor: "operator", reason: "false positive" });
      assert.deepEqual(rolled.restoredMemoryIds, ["hygiene-goal"]);
      assert.equal(db.searchSemantic({ query: "bdfb41e", repository: "matt-riley/lore" }).length, 1);
      assert.equal(db.searchSemantic({ query: "feedface", repository: "matt-riley/lore" }).length, 0, "manual forget stays durable");
      assert.equal(db.db.prepare("SELECT COUNT(*) n FROM memory_suppression WHERE memory_id = ? AND actor = 'user'").get("manual-goal").n, 1);
    } finally {
      cleanup();
    }
  });
});

describe("rollbackMemoryHygiene", () => {
  test("restores only the requested automated marker and records rollback audit", () => {
    const artifacts = [];
    const restored = [];
    const db = {
      restoreMemoriesBySupersessionMarker: (marker) => {
        restored.push(marker);
        return ["memory-1", "memory-2"];
      },
      insertTrajectoryArtifact: (artifact) => {
        artifacts.push(artifact);
        return "artifact-rollback";
      },
    };

    const result = rollbackMemoryHygiene({
      db,
      marker: "auto-hygiene:run-123",
      actor: "operator",
      reason: "false positive",
    });

    assert.deepStrictEqual(restored, ["auto-hygiene:run-123"]);
    assert.deepStrictEqual(result.restoredMemoryIds, ["memory-1", "memory-2"]);
    assert.equal(artifacts[0].kind, "memory_hygiene_rollback");
    assert.equal(artifacts[0].context.marker, "auto-hygiene:run-123");
  });
});

describe("formatLatestMemoryHygieneSummary", () => {
  test("renders a bounded non-blocking summary from the latest completed run", () => {
    const db = {
      listTrajectoryArtifacts: () => [{
        created_at: "2026-07-28T10:00:00.000Z",
        context: {
          mode: "shadow",
          candidateCount: 1,
          resolvedCount: 0,
          ambiguousCount: 1,
          negativeEvidenceCount: 1,
          unresolvedItems: [
            {
              memoryType: "open_loop",
              scope: "repo",
              content: "Decide whether to publish the release.",
              disposition: "ambiguous",
            },
            {
              memoryType: "assistant_goal",
              scope: "global",
              content: "Current assistant goal: finish the migration.",
              disposition: "negative_evidence",
            },
          ],
        },
      }],
    };

    const summary = formatLatestMemoryHygieneSummary({
      db,
      repository: "fixture-repo",
    });

    assert.match(summary, /## Automated Memory Hygiene/);
    assert.match(summary, /mode=shadow candidates=1 resolved=0 ambiguous=1 negativeEvidence=1/);
    assert.match(summary, /Decide whether to publish the release/);
    assert.match(summary, /Non-blocking/);
  });

  test("consumes each summary artifact only once for a session", () => {
    const db = {
      listTrajectoryArtifacts: () => [{
        id: "hygiene-summary-1",
        context: {
          mode: "shadow",
          candidateCount: 1,
          resolvedCount: 0,
          ambiguousCount: 0,
          negativeEvidenceCount: 0,
          reviewItems: [{
            memoryType: "open_loop",
            scope: "repo",
            content: "Promote commit abc1234 into main.",
            disposition: "candidate",
          }],
        },
      }],
    };

    const first = consumeLatestMemoryHygieneSummary({
      db,
      repository: "fixture-repo",
      lastSurfacedArtifactId: null,
    });
    const second = consumeLatestMemoryHygieneSummary({
      db,
      repository: "fixture-repo",
      lastSurfacedArtifactId: first.artifactId,
    });

    assert.equal(first.artifactId, "hygiene-summary-1");
    assert.match(first.text, /Promote commit abc1234/);
    assert.equal(second, null);
  });
});

describe("LoreDb memory hygiene persistence", () => {
  test("lists active memories, applies markers, and restores only the requested marker", { skip: SKIP_NO_FTS5 }, async () => {
    const { db, cleanup } = await withFixtureDb();
    try {
      const firstId = db.insertSemanticMemory({
        id: "hygiene-db-1",
        type: "open_loop",
        content: "Promote commit abc1234 into main.",
        repository: "fixture-repo",
        scope: "repo",
        confidence: 0.9,
        tags: ["open-loop"],
      });
      const secondId = db.insertSemanticMemory({
        id: "hygiene-db-2",
        type: "assistant_goal",
        content: "Current assistant goal: finish release validation",
        repository: null,
        scope: "global",
        confidence: 0.9,
        tags: ["assistant-goal"],
      });

      const active = db.listActiveStabilisationMemories({
        repository: "fixture-repo",
        includeGlobal: true,
        limit: 10,
      });
      assert.deepStrictEqual(active.map((row) => row.id).sort(), [firstId, secondId].sort());

      db.forgetMemory({
        id: firstId,
        supersededBy: "auto-hygiene:run-db",
      });
      db.forgetMemory({
        id: secondId,
        supersededBy: "manual:other",
      });

      assert.deepStrictEqual(
        db.restoreMemoriesBySupersessionMarker("auto-hygiene:run-db"),
        [firstId],
      );
      const rows = db.db.prepare(`
        SELECT id, superseded_by
        FROM semantic_memory
        WHERE id IN (?, ?)
        ORDER BY id
      `).all(firstId, secondId).map((row) => ({ ...row }));
      assert.deepStrictEqual(rows, [
        { id: firstId, superseded_by: null },
        { id: secondId, superseded_by: "manual:other" },
      ]);
    } finally {
      cleanup();
    }
  });

  test("returns bounded episode evidence with parsed arrays", { skip: SKIP_NO_FTS5 }, async () => {
    const { db, cleanup } = await withFixtureDb();
    try {
      db.upsertEpisodeDigest({
        id: "episode-hygiene-1",
        sessionId: "session-hygiene-1",
        scope: "repo",
        repository: "fixture-repo",
        summary: "Completed release validation.",
        actions: ["Merged commit abc1234."],
        decisions: ["Release validation is complete."],
        openItems: ["Publish release notes."],
        significance: 0.8,
        dateKey: "2026-07-28",
      });

      const episodes = db.listMemoryHygieneEpisodes({
        repository: "fixture-repo",
        includeOtherRepositories: false,
        limit: 5,
      });

      assert.equal(episodes.length, 1);
      assert.deepStrictEqual(episodes[0].actions, ["Merged commit abc1234."]);
      assert.deepStrictEqual(episodes[0].decisions, ["Release validation is complete."]);
      assert.deepStrictEqual(episodes[0].openItems, ["Publish release notes."]);
    } finally {
      cleanup();
    }
  });

  test("prioritizes current-repository evidence before bounded cross-repository evidence", { skip: SKIP_NO_FTS5 }, async () => {
    const { db, cleanup } = await withFixtureDb();
    try {
      db.upsertEpisodeDigest({
        id: "episode-own",
        sessionId: "session-own",
        scope: "repo",
        repository: "fixture-repo",
        summary: "Completed the fixture release.",
        actions: [],
        decisions: [],
        openItems: [],
        significance: 0.8,
        dateKey: "2026-07-20",
        updatedAt: "2026-07-20T10:00:00.000Z",
      });
      for (let index = 0; index < 5; index += 1) {
        db.upsertEpisodeDigest({
          id: `episode-other-${index}`,
          sessionId: `session-other-${index}`,
          scope: "repo",
          repository: `other/repository-${index}`,
          summary: `Other repository activity ${index}.`,
          actions: [],
          decisions: [],
          openItems: [],
          significance: 0.8,
          dateKey: "2026-07-28",
        });
      }

      const episodes = db.listMemoryHygieneEpisodes({
        repository: "fixture-repo",
        includeOtherRepositories: true,
        limit: 2,
      });

      assert.equal(episodes.length, 2);
      assert.equal(episodes.some((episode) => episode.sessionId === "session-own"), true);
      assert.equal(episodes.some((episode) => episode.repository?.startsWith("other/")), true);
    } finally {
      cleanup();
    }
  });

  test("global episodes cannot crowd current-repository evidence out of the bounded window", { skip: SKIP_NO_FTS5 }, async () => {
    const { db, cleanup } = await withFixtureDb();
    try {
      db.upsertEpisodeDigest({
        id: "episode-own-global-pressure",
        sessionId: "session-own-global-pressure",
        scope: "repo",
        repository: "fixture-repo",
        summary: "Completed the fixture rollout.",
        actions: [],
        decisions: [],
        openItems: [],
        significance: 0.8,
        dateKey: "2026-07-20",
      });
      for (let index = 0; index < 5; index += 1) {
        db.upsertEpisodeDigest({
          id: `episode-global-${index}`,
          sessionId: `session-global-${index}`,
          scope: "global",
          repository: null,
          summary: `Global activity ${index}.`,
          actions: [],
          decisions: [],
          openItems: [],
          significance: 0.8,
          dateKey: "2026-07-28",
        });
      }

      const episodes = db.listMemoryHygieneEpisodes({
        repository: "fixture-repo",
        includeOtherRepositories: true,
        limit: 2,
      });

      assert.equal(episodes.length, 2);
      assert.equal(
        episodes.some((episode) => episode.sessionId === "session-own-global-pressure"),
        true,
      );
      assert.equal(episodes.some((episode) => episode.scope === "global"), true);
    } finally {
      cleanup();
    }
  });
});
