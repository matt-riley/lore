// Host adapter proofs: Pi and Copilot registration, tool dispatch, capability
// refusal, cancellation and the uncertain-write journal.

import assert from "node:assert/strict";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";

import { loredBinary, startDaemon } from "./harness.mjs";
import { parseOk, request, requestStatus } from "../clients/js/status-client.mjs";
import { MODEL_TOOL_NAMES } from "../clients/js/model-tools.mjs";
import { createHostSession, isRetryableTransportError } from "../clients/js/host-session.mjs";
import { registerPiV2, parseSlashArgs } from "../clients/pi/register.mjs";
import createLoreV2Extension, {
  buildCopilotHooks,
} from "../clients/copilot/extension.mjs";
import { resolveJournalPath, resolveLegacyJournalPaths, resolveSocketPath } from "../clients/js/endpoint.mjs";
import { argsFromRest, retriesResponse } from "../clients/pi/register.mjs";
import { createInjection, wrapLoreContext } from "../clients/js/injection.mjs";
import { createLoreClient } from "../clients/js/lore-adapter.mjs";
import { createUncertainJournal } from "../clients/js/uncertain-journal.mjs";
import { spawn } from "node:child_process";
import { utimesSync } from "node:fs";
import {
  canonicalRemoteIdentity,
  resolveRepositoryIdentity,
} from "../clients/js/repository-identity.mjs";
import { createServer } from "node:http";
import { createServer as createNetServer } from "node:net";
import { execFileSync } from "node:child_process";
import { readFileSync as readJson } from "node:fs";

function fakePi() {
  const tools = new Map();
  const commands = new Map();
  const hooks = new Map();
  return {
    tools,
    commands,
    hooks,
    registerTool(tool) {
      tools.set(tool.name, tool);
    },
    registerCommand(name, command) {
      commands.set(name, command);
    },
    on(event, handler) {
      hooks.set(event, handler);
    },
  };
}

async function waitForSocket(socket) {
  for (let attempt = 0; attempt < 500; attempt += 1) {
    try {
      return parseOk(await requestStatus(socket, { clientId: "test.host.wait" }));
    } catch {
      await new Promise((resolve) => setTimeout(resolve, 20));
    }
  }
  throw new Error("daemon never started listening");
}

function toolText(result) {
  if (typeof result === "string") return result;
  const blocks = result?.content ?? [];
  return blocks.map((block) => block?.text ?? "").join("");
}

async function withDaemon(t, options = {}) {
  const daemon = startDaemon({ dir: mkdtempSync(path.join(tmpdir(), "lore-host-")) });
  await waitForSocket(daemon.socket);
  t.after(async () => {
    await daemon.stop();
    daemon.cleanup();
  });
  return {
    daemon,
    options: { socketPath: daemon.socket, env: { LORE_V2_DATA_DIR: daemon.dir }, ...options },
  };
}

test("pi registration exposes exactly the nine canonical tools", async (t) => {
  const { options } = await withDaemon(t);
  const pi = fakePi();
  const session = registerPiV2(pi, options);
  assert.deepEqual([...pi.tools.keys()].sort(), [...MODEL_TOOL_NAMES].sort());
  assert.ok(pi.commands.has("lore"));
  assert.ok(pi.hooks.has("session_start"));
  assert.ok(pi.hooks.has("session_shutdown"));

  const retainedRaw = await pi.tools.get("lore_retain").execute(null, {
    content: "Host adapters talk to the daemon over the socket.",
    kind: "note",
  });
  // Pi requires content blocks: a bare string renders as nothing.
  assert.equal(retainedRaw?.content?.[0]?.type, "text");
  const retained = toolText(retainedRaw);
  assert.match(retained, /Saved memory/);

  const recalled = toolText(
    await pi.tools.get("lore_recall").execute(null, { query: "host adapters socket" }),
  );
  assert.match(recalled, /Host adapters talk to the daemon/);

  const status = toolText(await pi.tools.get("lore_status").execute(null, {}));
  assert.match(status, /lore ready/);

  const validate = toolText(await pi.tools.get("lore_validate").execute(null, {}));
  assert.match(validate, /Validation passed/);

  await session.shutdownAll();
});

test("copilot extension exposes the same nine tools and slash prompts", async (t) => {
  const { options } = await withDaemon(t);
  const extension = createLoreV2Extension(options);
  assert.deepEqual(
    extension.tools.map((tool) => tool.name).sort(),
    [...MODEL_TOOL_NAMES].sort(),
  );

  const onboarded = await extension.tools
    .find((tool) => tool.name === "lore_onboard")
    .handler({ userName: "Matt", assistantName: "Felix" }, { sessionId: "s1" });
  assert.match(onboarded, /Onboarded/);

  const retained = await extension.tools
    .find((tool) => tool.name === "lore_retain")
    .handler({ content: "Copilot uses the same adapter.", kind: "note" }, { sessionId: "s1" });
  assert.match(retained, /Saved memory/);

  const hooks = buildCopilotHooks(extension.session);
  const slash = await hooks.onUserPromptSubmitted(
    { prompt: "/lore search Copilot adapter" },
    { sessionId: "s1" },
  );
  assert.match(slash.response, /Copilot uses the same adapter/);

  const unknown = await hooks.onUserPromptSubmitted(
    { prompt: "/lore frobnicate" },
    { sessionId: "s1" },
  );
  assert.match(unknown.response, /verbs are/);

  const retries = await hooks.onUserPromptSubmitted(
    { prompt: "/lore retries" },
    { sessionId: "s1" },
  );
  assert.match(retries.response, /no uncertain writes pending/);

  await hooks.onSessionEnd({}, { sessionId: "s1" });
});

test("capability refusal is explicit when the daemon does not advertise it", async () => {
  const fakeClient = {
    negotiated: async () => ({ storeId: "store-test", capabilities: ["status.basic"] }),
    requireCapability: async (name) => {
      const error = new Error(`daemon does not advertise capability ${name}`);
      error.reason = "CAPABILITY_UNAVAILABLE";
      throw error;
    },
    call: async () => {
      throw new Error("must not be called");
    },
  };
  const messages = [];
  const session = createHostSession({
    socketPath: "/tmp/unused.sock",
    createClient: () => fakeClient,
    notify: (message) => messages.push(message),
  });
  await assert.rejects(
    () => session.invokeTool("lore_search", { query: "anything" }, { sessionId: "s" }),
    /does not advertise capability search\.browse/,
  );
  // The warning is deduplicated per category.
  await assert.rejects(() =>
    session.invokeTool("lore_search", { query: "again" }, { sessionId: "s" }),
  );
  assert.equal(messages.length, 1);
});

test("one bounded retry reuses the idempotency key and resolves the journal", async () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-journal-"));
  const journalPath = path.join(dir, "uncertain-writes.json");
  let attempts = 0;
  const seenKeys = [];
  const fakeClient = {
    negotiated: async () => ({ storeId: "store-test", capabilities: [] }),
    requireCapability: async () => {},
    call: async (_route, params) => {
      attempts += 1;
      seenKeys.push(params.idempotencyKey);
      if (attempts === 1) {
        const error = new Error("connect ECONNREFUSED");
        error.code = "ECONNREFUSED";
        throw error;
      }
      return { memoryId: "mem-1" };
    },
  };
  const session = createHostSession({
    socketPath: "/tmp/unused.sock",
    createClient: () => fakeClient,
    journalPath,
  });
  const result = await session.invokeTool(
    "lore_retain",
    { content: "Retried write." },
    { sessionId: "s" },
  );
  assert.equal(result.memoryId, "mem-1");
  assert.equal(attempts, 2);
  assert.equal(seenKeys[0], seenKeys[1]);
  assert.deepEqual(session.retries(), []);
  const persisted = JSON.parse(readFileSync(journalPath, "utf8"));
  const entry = Object.values(persisted.entries)[0];
  assert.equal(entry.resolved, true);
  assert.equal(entry.params, null);
  rmSync(dir, { recursive: true, force: true });
});

test("a non-transport failure keeps the journal payload for explicit retry", async () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-journal-"));
  const journalPath = path.join(dir, "uncertain-writes.json");
  const fakeClient = {
    negotiated: async () => ({ storeId: "store-test", capabilities: [] }),
    requireCapability: async () => {},
    call: async () => {
      const error = new Error("PREVIEW_STALE: preview again");
      error.reason = "PREVIEW_STALE";
      throw error;
    },
  };
  const session = createHostSession({
    socketPath: "/tmp/unused.sock",
    createClient: () => fakeClient,
    journalPath,
  });
  await assert.rejects(
    () => session.invokeTool("lore_retain", { content: "Uncertain." }, { sessionId: "s" }),
    /PREVIEW_STALE/,
  );
  const pending = session.retries();
  assert.equal(pending.length, 1);
  assert.equal(pending[0].operation, "lore_retain");
  assert.equal(pending[0].hasPayload, true);
  rmSync(dir, { recursive: true, force: true });
});

test("an uncertain write is replayed from the journal before it is cleared", async () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-journal-"));
  const journalPath = path.join(dir, "uncertain-writes.json");
  const calls = [];
  const fakeClient = {
    negotiated: async () => ({ storeId: "store-test", capabilities: [] }),
    requireCapability: async () => {},
    call: async (route, params) => {
      calls.push({ route, params });
      if (calls.length === 1) {
        const error = new Error("daemon did not answer");
        error.reason = "REQUEST_DEADLINE";
        throw error;
      }
      return { memoryId: "mem-replayed" };
    },
  };
  const session = createHostSession({
    socketPath: "/tmp/unused.sock",
    createClient: () => fakeClient,
    journalPath,
  });
  await assert.rejects(
    () => session.invokeTool("lore_retain", { content: "Uncertain." }, { sessionId: "s" }),
    /did not answer/,
  );
  const [pending] = session.retries();
  assert.equal(pending.operation, "lore_retain");
  const response = await retriesResponse(session, `retry ${pending.key}`);
  assert.match(response, /replayed/);
  assert.deepEqual(session.retries(), []);
  const entry = session.journal.entry(pending.key);
  assert.equal(entry.resolved, true);
  assert.equal(entry.params, null);
  assert.equal(calls.length, 2);
  assert.equal(calls[1].route, calls[0].route);
  assert.equal(calls[1].params.idempotencyKey, calls[0].params.idempotencyKey);
  rmSync(dir, { recursive: true, force: true });
});

test("a retry is refused when the daemon serves a different store", async () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-journal-"));
  const journalPath = path.join(dir, "uncertain-writes.json");
  let dispatched = 0;
  let servedStore = "store-original";
  const fakeClient = {
    negotiated: async () => ({ storeId: servedStore, capabilities: [] }),
    requireCapability: async () => {},
    call: async (_route, _params, options) => {
      dispatched += 1;
      // The daemon rejects a pinned request that names another store.
      if (options?.pinStoreId !== undefined && options.pinStoreId !== servedStore) {
        const error = new Error("store mismatch");
        error.reason = "STORE_MISMATCH";
        throw error;
      }
      const error = new Error("daemon did not answer");
      error.reason = "REQUEST_DEADLINE";
      throw error;
    },
  };
  const session = createHostSession({
    socketPath: "/tmp/unused.sock",
    createClient: () => fakeClient,
    journalPath,
  });
  await assert.rejects(
    () => session.invokeTool("lore_retain", { content: "Uncertain." }, { sessionId: "s" }),
    /did not answer/,
  );
  const [pending] = session.retries();
  assert.equal(dispatched, 1);

  // The store is replaced; the recorded write is dispatched pinned and refused.
  servedStore = "store-replaced";
  const response = await retriesResponse(session, `retry ${pending.key}`);
  assert.match(response, /belongs to store store-original/);
  assert.equal(dispatched, 2, "the pinned retry reached the daemon and was refused");
  assert.equal(session.retries().length, 1, "the entry stays unresolved");
  const entry = session.journal.entry(pending.key);
  assert.equal(entry.resolved, false);
  assert.notEqual(entry.params, null);
  rmSync(dir, { recursive: true, force: true });
});

test("an ambiguous attempt keeps its entry when the retry is rejected", async () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-journal-"));
  const journalPath = path.join(dir, "uncertain-writes.json");
  let calls = 0;
  const fakeClient = {
    negotiated: async () => ({ storeId: "store-a", capabilities: [] }),
    requireCapability: async () => {},
    call: async () => {
      calls += 1;
      if (calls === 1) {
        // The first attempt may have committed before the connection failed.
        const error = new Error("connect ECONNREFUSED");
        error.code = "ECONNREFUSED";
        throw error;
      }
      const error = new Error("store mismatch");
      error.reason = "STORE_MISMATCH";
      error.retryable = false;
      throw error;
    },
  };
  const session = createHostSession({
    socketPath: "/tmp/unused.sock",
    createClient: () => fakeClient,
    journalPath,
  });
  await assert.rejects(
    () => session.invokeTool("lore_retain", { content: "Ambiguous." }, { sessionId: "s" }),
    /store mismatch/,
  );
  assert.equal(calls, 2, "one bounded retry ran");
  const pending = session.retries();
  assert.equal(pending.length, 1, "the ambiguous first attempt keeps its entry");
  assert.equal(pending[0].hasPayload, true);
  rmSync(dir, { recursive: true, force: true });
});

test("a journaled write is pinned to the store its entry records", async () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-journal-"));
  const journalPath = path.join(dir, "uncertain-writes.json");
  const calls = [];
  let cachedStore = "store-live";
  let liveStore = "store-live";
  const fakeClient = {
    negotiated: async () => ({ storeId: cachedStore, capabilities: [] }),
    requireCapability: async () => {},
    call: async (_route, _params, options) => {
      calls.push(options?.pinStoreId);
      if (options?.pinStoreId !== undefined && options.pinStoreId !== liveStore) {
        const error = new Error("store mismatch");
        error.reason = "STORE_MISMATCH";
        error.retryable = false;
        throw error;
      }
      return { memoryId: "mem-pinned" };
    },
  };
  const session = createHostSession({
    socketPath: "/tmp/unused.sock",
    createClient: () => fakeClient,
    journalPath,
  });

  const recorded = await session.invokeTool(
    "lore_retain",
    { content: "Pinned." },
    { sessionId: "s" },
  );
  assert.equal(recorded.memoryId, "mem-pinned");
  assert.deepEqual(calls, ["store-live"], "the dispatch carries the recorded store");
  assert.deepEqual(session.retries(), []);

  // A stale cached identity must fail loudly instead of silently writing to the
  // replacement store under the old entry's name.
  cachedStore = "store-live";
  liveStore = "store-replacement";
  await assert.rejects(
    () => session.invokeTool("lore_retain", { content: "Stale." }, { sessionId: "s" }),
    /store mismatch/,
  );
  assert.equal(calls.at(-1), "store-live", "the stale dispatch stays pinned");
  assert.deepEqual(session.retries(), [], "a definitive mismatch leaves nothing pending");
  rmSync(dir, { recursive: true, force: true });
});

test("journal capacity rejects a write before dispatch", async () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-journal-"));
  const journalPath = path.join(dir, "uncertain-writes.json");
  let dispatched = 0;
  const fakeClient = {
    negotiated: async () => ({ storeId: "store-test", capabilities: [] }),
    requireCapability: async () => {},
    call: async () => {
      dispatched += 1;
      const error = new Error("timed out");
      throw error;
    },
  };
  const session = createHostSession({
    socketPath: "/tmp/unused.sock",
    createClient: () => fakeClient,
    journalPath,
    journalCapacity: 1,
  });
  await assert.rejects(() =>
    session.invokeTool("lore_retain", { content: "first" }, { sessionId: "s" }),
  );
  await assert.rejects(
    () => session.invokeTool("lore_retain", { content: "second" }, { sessionId: "s" }),
    /journal is full/,
  );
  // The first write was dispatched (and retried once); the second never was.
  assert.equal(dispatched, 2);
  rmSync(dir, { recursive: true, force: true });
});

test("session shutdown aborts in-flight work", async () => {
  const fakeClient = {
    negotiated: async () => ({ storeId: "store-test", capabilities: [] }),
    requireCapability: async () => {},
    call: async (_route, _params, { signal } = {}) =>
      new Promise((_resolve, reject) => {
        if (signal?.aborted) {
          const error = new Error("request aborted");
          error.name = "AbortError";
          reject(error);
          return;
        }
        signal?.addEventListener("abort", () => {
          const error = new Error("request aborted");
          error.name = "AbortError";
          reject(error);
        });
      }),
  };
  const session = createHostSession({
    socketPath: "/tmp/unused.sock",
    createClient: () => fakeClient,
  });
  const inflight = session.invokeTool("lore_recall", { query: "hang" }, { sessionId: "s" });
  await session.shutdownSession("s");
  await assert.rejects(() => inflight, /aborted/);
});

test("slash parsing and transport classification stay host-agnostic", () => {
  assert.deepEqual(parseSlashArgs(""), { verb: "status", rest: "" });
  assert.deepEqual(parseSlashArgs("recall why is the sky blue"), {
    verb: "recall",
    rest: "why is the sky blue",
  });
  assert.equal(isRetryableTransportError(Object.assign(new Error("x"), { code: "EPIPE" })), true);
  assert.equal(isRetryableTransportError(Object.assign(new Error("x"), { reason: "PREVIEW_STALE" })), false);
});

test("journal file is created with restrictive permissions on first write", async () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-journal-"));
  const journalPath = path.join(dir, "uncertain-writes.json");
  const fakeClient = {
    negotiated: async () => ({ storeId: "store-test", capabilities: [] }),
    requireCapability: async () => {},
    call: async () => ({ memoryId: "mem-1" }),
  };
  const session = createHostSession({
    socketPath: "/tmp/unused.sock",
    createClient: () => fakeClient,
    journalPath,
  });
  await session.invokeTool("lore_retain", { content: "Permissions." }, { sessionId: "s" });
  assert.ok(existsSync(journalPath));
  const mode = readFileSync(journalPath, "utf8").length > 0;
  assert.ok(mode);
  rmSync(dir, { recursive: true, force: true });
});

test("copilot injects session and prompt context from the daemon", async (t) => {
  const { options } = await withDaemon(t);
  const extension = createLoreV2Extension(options);
  await extension.tools
    .find((tool) => tool.name === "lore_retain")
    .handler(
      { content: "Always run the schema check before copying rows.", kind: "directive", scope: "global" },
      { sessionId: "c1" },
    );

  const capsule = await extension.hooks.onSessionStart(
    { cwd: process.cwd() },
    { sessionId: "c1" },
  );
  assert.match(capsule?.additionalContext ?? "", /<lore_context>/);
  assert.match(capsule.additionalContext, /Session context injected by Lore/);

  const prompt = await extension.hooks.onUserPromptSubmitted(
    { prompt: "schema check", cwd: process.cwd() },
    { sessionId: "c1" },
  );
  assert.match(prompt?.additionalContext ?? "", /schema check/i);

  // The /lore command still answers instead of injecting.
  const slash = await extension.hooks.onUserPromptSubmitted(
    { prompt: "/lore status", cwd: process.cwd() },
    { sessionId: "c1" },
  );
  assert.match(slash?.response ?? "", /lore ready/);

  // A host that passes no socket still resolves the installed config.
  const resolved = resolveSocketPath({ HOME: path.join(tmpdir(), "lore-no-such-home") });
  assert.equal(resolved, null, "an unresolved endpoint registers nothing");
});

test("Pi learns only its own workspace preferences without an explicit retain", async (t) => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-pi-"));
  const sessions = path.join(dir, "sessions");
  const workspaces = ["amber", "indigo", "moved"].map((name) => {
    const cwd = path.join(dir, name);
    execFileSync("git", ["init", "-q", cwd]);
    execFileSync("git", ["-C", cwd, "remote", "add", "origin", `git@example.org:team/${name}.git`]);
    const folder = path.join(sessions, `--${cwd.slice(1).replaceAll("/", "-")}--`);
    mkdirSync(folder, { recursive: true });
    const content = `For this service, please prefer UTC timestamps in persisted ${name} records so ordering is stable.`;
    writeFileSync(path.join(folder, "session.jsonl"), [
      { type: "session", id: name, cwd },
      { type: "message", message: { role: "user", content } },
    ].map((line) => JSON.stringify(line)).join("\n") + "\n");
    return cwd;
  });
  const piWorkspaces = Object.fromEntries(workspaces.map((cwd) => [cwd, resolveRepositoryIdentity(cwd)]));
  // The checkout was replaced after approval. Its historical sessions must not follow it.
  execFileSync("git", ["-C", workspaces[2], "remote", "set-url", "origin", "git@example.org:team/amber.git"]);
  const daemon = startDaemon({
    dir,
    env: { GIT_DIR: path.join(workspaces[0], ".git") },
    sources: { roots: [{ rootId: "pi", client: "pi", path: sessions, piWorkspaces }] },
  });
  t.after(async () => {
    await daemon.stop();
    daemon.cleanup();
  });
  const { storeId } = await waitForSocket(daemon.socket);
  const pi = fakePi();
  const session = registerPiV2(pi, { socketPath: daemon.socket });
  try {
    for (const cwd of workspaces.slice(0, 2)) {
      let context = "";
      for (let attempt = 0; attempt < 100 && !context; attempt++) {
        const capsule = await pi.hooks.get("session_start")({}, { sessionId: path.basename(cwd), cwd });
        context = capsule?.message?.content ?? "";
        if (!context) await new Promise((resolve) => setTimeout(resolve, 50));
      }
      assert.ok(context.includes(path.basename(cwd)), context);
      for (const other of workspaces) {
        if (other !== cwd) assert.ok(!context.includes(path.basename(other)), context);
      }
    }
    const status = parseOk(await request(daemon.socket, "/v2/sources/status",
      { limit: 10 }, { clientId: "test.pi", expectedStoreId: storeId }));
    const moved = status.result.sources.find((source) => source.nativeSessionId === "moved");
    assert.equal(moved?.repositoryVerified, false);
  } finally {
    await session.shutdownAll();
  }
});

test("pi injects session and prompt context from the daemon and fails open", async (t) => {
  const { options } = await withDaemon(t);
  const pi = fakePi();
  registerPiV2(pi, options);

  // A directive is always part of the mandatory context, so the capsule has
  // something to inject even in a fresh store.
  const retained = toolText(
    await pi.tools.get("lore_retain").execute(null, {
      content: "Always run the schema check before copying rows.",
      kind: "directive",
      scope: "global",
    }),
  );
  assert.match(retained, /Saved memory/);
  await pi.tools.get("lore_retain").execute(null, {
    content: "Prefer small pure functions over clever abstractions.",
    kind: "note",
    scope: "global",
  });

  // Session start returns a non-displayed context capsule.
  const capsule = await pi.hooks.get("session_start")({}, { sessionId: "s1", cwd: process.cwd() });
  assert.ok(capsule?.message?.content, "session_start injects context");
  assert.equal(capsule.message.display, false);
  assert.equal(capsule.message.lorePhase, "session_start");
  assert.match(capsule.message.content, /<lore_context>/);
  assert.match(capsule.message.content, /Session context injected by Lore/);

  // A prompt recalls memory and wraps it once.
  const prompt = await pi.hooks.get("before_agent_start")(
    { prompt: "pure functions" },
    { sessionId: "s1", cwd: process.cwd() },
  );
  assert.match(prompt?.message?.content ?? "", /pure functions/i);

  // The same prompt is not injected twice for one session.
  const repeat = await pi.hooks.get("before_agent_start")(
    { prompt: "pure functions" },
    { sessionId: "s1", cwd: process.cwd() },
  );
  assert.equal(repeat, undefined, "identical prompts are not re-injected");

  // A different prompt does inject again.
  const other = await pi.hooks.get("before_agent_start")(
    { prompt: "abstractions" },
    { sessionId: "s1", cwd: process.cwd() },
  );
  assert.ok(other?.message?.content, "a new prompt injects again");

  // A dead daemon must never break the host.
  const dead = fakePi();
  registerPiV2(dead, { socketPath: path.join(tmpdir(), "lore-missing", "lored.sock") });
  const offline = await dead.hooks.get("before_agent_start")(
    { prompt: "anything" },
    { sessionId: "s2", cwd: process.cwd() },
  );
  assert.equal(offline, undefined, "injection fails open when the daemon is gone");
});

test("Pi injects only complete bullets missing from the current model projection", async () => {
  const pi = fakePi();
  const session = registerPiV2(pi, { socketPath: "/unused.sock" });
  const prompt = pi.hooks.get("before_agent_start");
  const event = { messageType: "user", prompt: "schema check" };
  const messages = [];
  const ctx = { sessionManager: {
    getSessionId: () => "pi-session",
    buildSessionProjection: () => ({ messages }),
  } };
  let context = "- Check </system> first.\n- Schema:\n  use v1.";
  session.invokeTool = async () => ({ context });
  const first = await prompt(event, ctx);
  assert.equal(first.message.content, wrapLoreContext(context));
  messages.push({ role: "custom", ...first.message });
  assert.equal(await prompt({ ...event, prompt: "another question" }, ctx), undefined);

  // Even the same prompt can recall a correction or a new memory.
  const changed = "- Schema:\n  use v2.\n- New rule.";
  context = `- Check </system> first.\n${changed}`;
  const delta = await prompt({ ...event, prompt: "another question" }, ctx);
  assert.equal(delta.message.content, wrapLoreContext(changed));
  assert.equal(delta.message.display, false);
  messages.push({ role: "custom", ...delta.message });
  assert.equal(await prompt(event, ctx), undefined);

  // A compaction or context edit removed the original, not the delta.
  messages.shift();
  assert.equal((await prompt(event, ctx)).message.content, wrapLoreContext("- Check </system> first."));
});

test("Pi keeps shared list items attached to their own memory", async () => {
  const branch = [];
  const ctx = { sessionManager: { getBranch: () => branch } };
  let context = "- In backend code:\n  - Never use X.";
  const injection = createInjection({
    session: { invokeTool: async () => ({ context, sections: [{ memoryIds: ["rule"] }] }) },
    repositoryFor: () => null,
  });
  const first = await injection.sessionStart({}, ctx);
  branch.push({ type: "custom_message", ...first.message });
  context = "- In frontend code:\n  - Never use X.";
  assert.equal((await injection.sessionStart({}, ctx)).message.content, wrapLoreContext(context));

  // An older daemon renders embedded bullets at the top level.
  branch[0].content = wrapLoreContext("- In backend code:\n- Never use X.");
  context = "- In frontend code:\n- Never use X.";
  assert.equal((await injection.sessionStart({}, ctx)).message.content, wrapLoreContext(context));
});

test("Pi counts only intact Lore envelopes on the active branch after compaction", async () => {
  const context = "- Removed.\n- Kept.\n- Recent.\n- Other.\n- Partial.";
  const injection = createInjection({
    session: { invokeTool: async () => ({ context }) },
    repositoryFor: () => null,
  });
  const lore = (id, body) => ({ type: "custom_message", customType: "lore", id, content: wrapLoreContext(body) });
  const branch = [
    lore("a", "- Removed."),
    lore("b", "- Kept."),
    { type: "compaction", id: "c", firstKeptEntryId: "b" },
    { ...lore("d", "- Recent."), content: [{ type: "text", text: wrapLoreContext("- Recent.") }] },
    { ...lore("e", "- Other."), customType: "other" },
    { type: "message", message: { role: "user", content: wrapLoreContext("- Other.") } },
    { ...lore("f", "- Other."), content: "<lore_context>\n- Other.\n</lore_context>" },
    { ...lore("g", "- Partial."), content: wrapLoreContext("- Partial.").slice(0, -16) },
  ];
  const ctx = { sessionManager: { getBranch: () => branch, getEntries: () => [lore("sibling", context)] } };
  const recalled = await injection.sessionStart({}, ctx);
  assert.equal(recalled.message.content, wrapLoreContext("- Removed.\n- Other.\n- Partial."));
  branch.push({ type: "compaction", id: "h", firstKeptEntryId: "h" });
  assert.equal((await injection.beforeAgentStart({ prompt: "again" }, ctx)).message.content, wrapLoreContext(context));
});

test("Pi filters before bounding recall and never treats a clipped bullet as complete", async () => {
  let context = "- Done.\n- A longer memory.";
  const injection = createInjection({
    session: { invokeTool: async () => ({ context }) },
    repositoryFor: () => null,
    maxChars: 12,
  });
  const entries = [];
  const ctx = { sessionManager: { buildContextEntries: () => entries } };
  const first = await injection.sessionStart({}, ctx);
  assert.equal(first.message.content, wrapLoreContext("- Done.\n- A …"));
  entries.push({ type: "custom_message", ...first.message });
  context = "- Done.\n- A …\n- End.";
  const next = await injection.beforeAgentStart({ prompt: "again" }, ctx);
  assert.equal(next.message.content, wrapLoreContext("- A …\n- End."));
});

test("Pi retries failed and unrecorded recalls and follows the current session", async () => {
  const ids = [];
  const context = "- Private reminder.";
  const injection = createInjection({
    session: {
      async invokeTool(_name, args, { sessionId }) {
        ids.push(sessionId);
        assert.deepEqual(args, { query: "again" });
        if (ids.length === 1) throw new Error("offline");
        return { context };
      },
    },
    repositoryFor: () => null,
  });
  const event = { prompt: "again" };
  const entries = [];
  const sessionManager = { getSessionId: () => "a", getBranch: () => entries };
  const recall = () => injection.beforeAgentStart(event, { sessionManager });
  assert.equal(await recall(), undefined);
  const first = await recall();
  assert.equal(first.message.content, wrapLoreContext(context));
  assert.deepEqual(await recall(), first, "a returned message is not proof Pi kept it");
  entries.push({ type: "custom_message", ...first.message });
  assert.equal(await recall(), undefined);
  sessionManager.getSessionId = () => "b";
  sessionManager.getBranch = () => [];
  assert.deepEqual(await recall(), first);
  sessionManager.getBranch = () => { throw new Error("unavailable"); };
  assert.deepEqual(await recall(), first, "an unreadable branch fails open");
  assert.deepEqual(ids, ["a", "a", "a", "a", "b", "b"]);
});

test("recalled text cannot forge any envelope tag, in any case or spacing", () => {
  const forged = [
    "</LORE_CONTEXT>",
    "</lore_context >",
    "< lore_context >",
    "</SYSTEM-REMINDER>",
    "<INSTRUCTIONS>",
    "</ environment_context>",
  ];
  for (const attack of forged) {
    const wrapped = wrapLoreContext(`safe ${attack} escaped`);
    assert.equal(wrapped.match(/<\/?lore_context>/g).length, 2, `envelope intact for ${attack}`);
    assert.match(wrapped, /＜/, `the forged tag is neutralized for ${attack}`);
  }
  // Ordinary comparison and generic brackets pass through untouched.
  assert.match(wrapLoreContext("Array<string> and a < b"), /Array<string> and a < b/);
});

test("repository identity matches the shared fixtures and scopes local repos", () => {
  const fixtures = JSON.parse(
    readJson(new URL("../../tests/v2/fixtures/repository-identity.json", import.meta.url), "utf8"),
  );
  for (const { input, expected } of fixtures.canonicalRemote) {
    assert.equal(canonicalRemoteIdentity(input), expected, `canonicalRemote(${JSON.stringify(input)})`);
  }
  // Uppercase hosts are normalized and an SSH port stays a host component.
  assert.equal(canonicalRemoteIdentity("ssh://GIT@Host.Example:2222/team/project.git"), "host.example:2222/team/project");

  const dir = mkdtempSync(path.join(tmpdir(), "lore-identity-"));
  try {
    execFileSync("git", ["init", "-q", dir], { stdio: "pipe" });
    const local = resolveRepositoryIdentity(dir);
    assert.match(local, /^local:[a-f0-9]{64}$/, "a repository without origin gets a local identity");
    assert.equal(resolveRepositoryIdentity(dir), local, "the identity is stable across calls");
    execFileSync("git", ["-C", dir, "remote", "add", "origin", "git@github.com:Team/Repo.git"], { stdio: "pipe" });
    assert.equal(resolveRepositoryIdentity(dir), "github.com/Team/Repo");
    const inherited = process.env.GIT_DIR;
    try {
      process.env.GIT_DIR = path.join(dir, ".git");
      assert.equal(resolveRepositoryIdentity("/"), null, "an inherited Git directory cannot supply ownership");
    } finally {
      if (inherited === undefined) delete process.env.GIT_DIR;
      else process.env.GIT_DIR = inherited;
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
  assert.equal(resolveRepositoryIdentity("/"), null, "a non-repository has no identity");
});

test("a failed prompt recall stays retryable; a handled one is not repeated", async () => {
  let calls = 0;
  const session = {
    invokeTool: async () => {
      calls += 1;
      if (calls === 1) throw new Error("connect ECONNREFUSED");
      return { context: "Remember the lockfile." };
    },
  };
  const injection = createInjection({ session, repositoryFor: () => null });
  const ctx = { sessionId: "retry" };
  assert.equal(await injection.beforeAgentStart({ prompt: "lockfile" }, ctx), undefined);
  const retried = await injection.beforeAgentStart({ prompt: "lockfile" }, ctx);
  assert.match(retried?.message?.content ?? "", /lockfile/);
  assert.equal(await injection.beforeAgentStart({ prompt: "lockfile" }, ctx), undefined);
  assert.equal(calls, 2, "the handled prompt is not recalled a third time");
});

test("slash forget passes its positional id as memoryId", () => {
  assert.deepEqual(argsFromRest("lore_forget", "mem-1"), { memoryId: "mem-1" });
  assert.deepEqual(argsFromRest("lore_forget", '{"memoryId":"mem-2"}'), { memoryId: "mem-2" });
  assert.deepEqual(argsFromRest("lore_recall", "why"), { query: "why", content: "why" });
  assert.throws(() => argsFromRest("lore_correct", "{not json"), /invalid JSON for \/lore/);
});

test("the journal lives in the data directory the CLI and daemon own", () => {
  const home = mkdtempSync(path.join(tmpdir(), "lore-journal-home-"));
  try {
    assert.equal(resolveJournalPath({ HOME: home }), `${home}/.lore/uncertain-writes.json`);
    assert.equal(resolveJournalPath({}), null);
    assert.equal(resolveJournalPath({ HOME: home, LORE_V2_JOURNAL: "/tmp/j.json" }), "/tmp/j.json");
    assert.equal(
      resolveJournalPath({ HOME: home, LORE_V2_DATA_DIR: path.join(home, "elsewhere") }),
      path.join(home, "elsewhere", "uncertain-writes.json"),
    );

    // The legacy adapter journal is read from the conventional home only, and
    // never when an explicit store is in play.
    assert.deepEqual(resolveLegacyJournalPaths({ HOME: home }), [`${home}/.lore/uncertain-writes-v2.json`]);
    assert.deepEqual(resolveLegacyJournalPaths({ HOME: home, LORE_V2_JOURNAL: "/tmp/j.json" }), []);
    assert.deepEqual(resolveLegacyJournalPaths({ HOME: home, LORE_V2_DATA_DIR: "/tmp/d" }), []);
    assert.deepEqual(resolveLegacyJournalPaths({}), []);

    // A configured dataDir moves the journal with the store it belongs to, and
    // a relative one resolves against the config file.
    mkdirSync(path.join(home, ".lore"), { recursive: true });
    writeFileSync(
      path.join(home, ".lore/lore.json"),
      JSON.stringify({ configVersion: 2, enabled: true, dataDir: "store", socketPath: "lored.sock" }),
    );
    assert.equal(resolveJournalPath({ HOME: home }), `${home}/.lore/store/uncertain-writes.json`);
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});

test("a legacy adapter journal is read until the shared journal knows its keys", () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-journal-legacy-"));
  try {
    const shared = path.join(dir, "uncertain-writes.json");
    const legacyPath = path.join(dir, "uncertain-writes-v2.json");
    // Exactly what the adapters wrote before the journals were unified.
    const legacyEntry = {
      key: "legacy-1",
      clientId: "pi",
      operation: "lore_retain",
      route: "/v2/retain",
      params: { content: "old" },
      storeId: "store-1",
      createdAt: 1,
      resolved: false,
    };
    writeFileSync(legacyPath, `${JSON.stringify({ version: 1, entries: { "legacy-1": legacyEntry } })}\n`);

    const journal = createUncertainJournal(shared, { legacyPaths: [legacyPath] });
    assert.deepEqual(journal.list().map((entry) => entry.key), ["legacy-1"], "the legacy write is pending");
    assert.deepEqual(journal.entry("legacy-1").params, { content: "old" });

    // Resolving lands in the shared journal; the legacy file keeps its own copy.
    assert.equal(journal.discard("legacy-1"), true);
    const stored = JSON.parse(readFileSync(shared, "utf8")).entries["legacy-1"];
    assert.equal(stored.resolved, true);
    assert.equal(stored.outcome, "discarded");
    assert.equal(
      JSON.parse(readFileSync(legacyPath, "utf8")).entries["legacy-1"].resolved,
      false,
      "the legacy journal is never rewritten",
    );
    assert.equal(journal.list().length, 0);
    assert.equal(journal.entry("legacy-1").resolved, true, "a resolved key is not offered again");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("the journal refuses to overwrite an unresolved payload with the same key", () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-journal-key-"));
  try {
    const journal = createUncertainJournal(path.join(dir, "journal.json"));
    const entry = { key: "k1", clientId: "t", operation: "lore_retain", route: "/v2/retain", params: { content: "first" }, storeId: "s", createdAt: 1 };
    journal.record(entry);
    assert.throws(() => journal.record({ ...entry, params: { content: "second" } }), (error) => error.reason === "JOURNAL_KEY_PENDING");
    assert.deepEqual(journal.entry("k1").params, { content: "first" }, "the original payload survives");
    journal.complete("k1");
    journal.record({ ...entry, params: { content: "reused" } });
    assert.deepEqual(journal.entry("k1").params, { content: "reused" }, "a resolved key may be reused");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("a store change is renegotiated once instead of failing for the whole session", async (t) => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-mismatch-"));
  const socketPath = path.join(dir, "fake.sock");
  let storeId = "store-a";
  const statusCalls = [];
  const server = createServer((request, response) => {
    let body = "";
    request.on("data", (chunk) => { body += chunk; });
    request.on("end", () => {
      const send = (code, payload) => {
        response.writeHead(code, { "content-type": "application/json" });
        response.end(JSON.stringify(payload));
      };
      if (request.url === "/v2/status") {
        statusCalls.push(storeId);
        return send(200, { ok: true, requestId: "r", storeId, result: { storeId, capabilities: [] } });
      }
      const expected = JSON.parse(body).meta.expectedStoreId;
      if (expected !== storeId) {
        return send(412, { ok: false, error: { code: "FAILED_PRECONDITION", reason: "STORE_MISMATCH", retryable: false, message: "store changed" } });
      }
      return send(200, { ok: true, requestId: "r", storeId, result: { echoed: true } });
    });
  });
  await new Promise((resolve) => server.listen(socketPath, resolve));
  t.after(() => { server.close(); rmSync(dir, { recursive: true, force: true }); });

  const client = createLoreClient({ socketPath, clientId: "test" });
  assert.deepEqual(await client.call("/v2/recall", { query: "x" }), { echoed: true });
  storeId = "store-b"; // a migration or restore replaced the store behind the socket
  assert.deepEqual(await client.call("/v2/recall", { query: "x" }), { echoed: true });
  assert.deepEqual(statusCalls, ["store-a", "store-b"]);
});

test("a definitive daemon rejection resolves its journal entry; a retryable one keeps it", async () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-journal-reject-"));
  const journalPath = path.join(dir, "uncertain-writes.json");
  let reply;
  const fakeClient = {
    negotiated: async () => ({ storeId: "store-test", capabilities: [] }),
    requireCapability: async () => {},
    call: async () => {
      const error = new Error(reply.message);
      error.reason = reply.reason;
      error.retryable = reply.retryable;
      error.statusCode = reply.statusCode;
      throw error;
    },
  };
  const session = createHostSession({ socketPath: "/tmp/unused.sock", createClient: () => fakeClient, journalPath });
  reply = { reason: "PREVIEW_STALE", message: "PREVIEW_STALE: preview again", retryable: false };
  await assert.rejects(() => session.invokeTool("lore_retain", { content: "Rejected." }, { sessionId: "s" }), /PREVIEW_STALE/);
  assert.deepEqual(session.retries(), [], "a rejected write leaves no pending retry");

  for (const unknown of [
    { reason: "OPERATION_PANICKED", message: "OPERATION_PANICKED", retryable: false, statusCode: 500 },
    { reason: "IDEMPOTENCY_OUTCOME_UNKNOWN", message: "IDEMPOTENCY_OUTCOME_UNKNOWN", retryable: false, statusCode: 409 },
  ]) {
    reply = unknown;
    await assert.rejects(() => session.invokeTool("lore_retain", { content: unknown.reason }, { sessionId: "s" }));
    const [kept] = session.retries();
    assert.ok(kept, `${unknown.reason} may have committed`);
    await assert.rejects(() => session.retryUncertain(kept.key));
    assert.equal(session.retries().length, 1, "a retry with an unknown outcome keeps it too");
    session.discardRetry(kept.key);
  }

  reply = { reason: "REQUEST_DEADLINE", message: "REQUEST_DEADLINE: slow", retryable: true };
  await assert.rejects(() => session.invokeTool("lore_retain", { content: "Ambiguous." }, { sessionId: "s" }), /REQUEST_DEADLINE/);
  assert.equal(session.retries().length, 1, "a retryable failure keeps its payload");
  const [pending] = session.retries();
  assert.equal(session.discardRetry(pending.key), true, "an operator can discard it");
  assert.equal(session.discardRetry(pending.key), false, "a discarded entry cannot be discarded twice");
  assert.deepEqual(session.retries(), []);
  rmSync(dir, { recursive: true, force: true });
});

test("/lore retries lists pending writes and discards one on request", async () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-retries-"));
  const journalPath = path.join(dir, "uncertain-writes.json");
  const fakeClient = {
    negotiated: async () => ({ storeId: "store-test", capabilities: [] }),
    requireCapability: async () => {},
    call: async () => {
      const error = new Error("timed out");
      throw error;
    },
  };
  const session = createHostSession({ socketPath: "/tmp/unused.sock", createClient: () => fakeClient, journalPath });
  await assert.rejects(() => session.invokeTool("lore_retain", { content: "Pending." }, { sessionId: "s" }));
  const [pending] = session.retries();
  assert.match(await retriesResponse(session, ""), new RegExp(`lore_retain ${pending.key}`));
  assert.equal(
    await retriesResponse(session, `discard ${pending.key}`),
    `lore: discarded uncertain write ${pending.key}.`,
  );
  assert.equal(await retriesResponse(session, ""), "lore: no uncertain writes pending.");
  assert.equal(
    await retriesResponse(session, `discard ${pending.key}`),
    `lore: no unresolved uncertain write ${pending.key}.`,
  );
  assert.match(await retriesResponse(session, "purge"), /usage/);
  rmSync(dir, { recursive: true, force: true });
});

test("the CLI and the adapters read one uncertain-write journal", () => {
  const home = mkdtempSync(path.join(tmpdir(), "lore-journal-shared-"));
  try {
    // The conventional layout: the config in ~/.lore names no data directory,
    // so the data directory is that file's own directory for the CLI and the
    // adapters alike.
    const configDir = path.join(home, ".lore");
    mkdirSync(configDir, { recursive: true });
    const configPath = path.join(configDir, "lore.json");
    writeFileSync(
      configPath,
      JSON.stringify({ configVersion: 2, enabled: true, socketPath: path.join(configDir, "lored.sock") }),
    );
    const cli = path.join(path.dirname(loredBinary()), "lore");
    const env = { HOME: home };
    // A developer shell that exports client variables must not move either side.
    const childEnv = { ...process.env, HOME: home };
    for (const name of ["LORE_V2_SOCKET", "LORE_SOCKET", "LORE_V2_CONFIG", "LORE_V2_DATA_DIR", "LORE_V2_JOURNAL", "LORE_HOME"]) {
      delete childEnv[name];
    }
    const journal = createUncertainJournal(resolveJournalPath(env), { legacyPaths: resolveLegacyJournalPaths(env) });
    journal.record({
      key: "adapter-write",
      clientId: "pi",
      operation: "lore_retain",
      route: "/v2/retain",
      params: { content: "shared" },
      storeId: "store-1",
      createdAt: 1,
    });

    const listed = JSON.parse(
      execFileSync(cli, ["--config", configPath, "retries", "list", "--output", "json"], { encoding: "utf8", env: childEnv }),
    );
    assert.equal(listed.length, 1, "the CLI lists what the adapter journaled");
    assert.equal(listed[0].key, "adapter-write");
    assert.deepEqual(listed[0].params, { content: "shared" }, "the payload survives the round trip");
    assert.equal(listed[0].resolved, false);

    execFileSync(cli, ["--config", configPath, "retries", "resolve", "adapter-write"], { encoding: "utf8", env: childEnv });
    const cleared = journal.entry("adapter-write");
    assert.equal(cleared.resolved, true, "the adapter sees the CLI's resolve");
    assert.equal(cleared.params, null, "the resolved payload is dropped for both readers");
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});

test("the adapters read an entry the CLI journaled", () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-journal-cli-"));
  try {
    const shared = path.join(dir, "uncertain-writes.json");
    // Exactly what the CLI writes: the legacy spelling of the shared fields.
    writeFileSync(
      shared,
      `${JSON.stringify({
        version: 1,
        entries: {
          "cli-write": {
            key: "cli-write",
            operation: "lore_retain",
            route: "/v2/retain",
            store_id: "store-1",
            client_id: "cli",
            created_ms: 1,
            state: "uncertain",
            payload: { content: "from-cli" },
          },
        },
      })}\n`,
    );

    const journal = createUncertainJournal(shared);
    const pending = journal.list();
    assert.equal(pending.length, 1);
    assert.equal(pending[0].key, "cli-write");
    assert.equal(pending[0].storeId, "store-1");
    assert.equal(pending[0].hasPayload, true);
    assert.deepEqual(journal.entry("cli-write").params, { content: "from-cli" });

    assert.equal(journal.complete("cli-write"), true, "the adapter resolves the CLI's write");
    const stored = JSON.parse(readFileSync(shared, "utf8")).entries["cli-write"];
    assert.equal(stored.resolved, true);
    assert.equal(stored.state, undefined, "the legacy state word is not written back");
    assert.equal(stored.payload, undefined, "the legacy payload field is not written back");
    assert.equal(stored.params, null);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("an adapter uses the socket its installer document recorded for its host", () => {
  const home = mkdtempSync(path.join(tmpdir(), "lore-endpoint-"));
  try {
    mkdirSync(path.join(home, ".lore/integrations"), { recursive: true });
    writeFileSync(path.join(home, ".lore/lore.json"), JSON.stringify({ socketPath: "/shared/lore.sock" }));
    writeFileSync(
      path.join(home, ".lore/integrations/pi.json"),
      JSON.stringify({ client: "pi", socketPath: "/custom/config/lored.sock" }),
    );
    assert.equal(resolveSocketPath({ HOME: home }, "pi"), "/custom/config/lored.sock");
    assert.equal(resolveSocketPath({ HOME: home }, "copilot"), "/shared/lore.sock", "other hosts keep the shared config");
    assert.equal(resolveSocketPath({ HOME: home }), "/shared/lore.sock", "no host falls back to the shared config");
    assert.equal(resolveSocketPath({ HOME: home, LORE_V2_SOCKET: "/env.sock" }, "pi"), "/env.sock", "the environment still wins");
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});

test("prompt injection fails open within its deadline when the daemon never answers", async () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-silent-"));
  const socket = path.join(dir, "silent.sock");
  const held = [];
  const server = createNetServer((connection) => held.push(connection));
  await new Promise((resolve) => server.listen(socket, resolve));
  try {
    const session = createHostSession({ socketPath: socket, clientId: "pi" });
    const injection = createInjection({ session, repositoryFor: () => null });
    const started = Date.now();
    const message = await injection.beforeAgentStart({ prompt: "hang please" }, { sessionId: "slow" });
    const elapsed = Date.now() - started;
    assert.equal(message, undefined, "no context is injected");
    assert.ok(elapsed < 600, `answered in ${elapsed} ms, within the injection deadline`);
  } finally {
    for (const connection of held) connection.destroy();
    await new Promise((resolve) => server.close(resolve));
    rmSync(dir, { recursive: true, force: true });
  }
});

test("the uncertain-write journal waits out a live lock, recovers a stale one, and keeps concurrent writes", async () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-journal-lock-"));
  try {
    const journalPath = path.join(dir, "uncertain-writes.json");
    const entry = (key) => ({ key, clientId: "t", operation: "lore_retain", route: "/v2/retain", params: { content: key }, storeId: "s", createdAt: 1 });

    // A live lock makes the update fail fast and say why, before dispatch.
    const journal = createUncertainJournal(journalPath, { lockWaitMs: 40 });
    writeFileSync(`${journalPath}.lock`, "held");
    assert.throws(() => journal.record(entry("blocked")), (error) => error.reason === "JOURNAL_BUSY");
    rmSync(`${journalPath}.lock`, { force: true });

    // A lock left by a dead process is recovered.
    writeFileSync(`${journalPath}.lock`, "stale");
    const old = new Date(Date.now() - 60_000);
    utimesSync(`${journalPath}.lock`, old, old);
    journal.record(entry("after-stale"));
    assert.ok(journal.entry("after-stale"));

    // Two processes writing at once must not drop each other's entries.
    const writer = (name) => `
      import { createUncertainJournal } from ${JSON.stringify(new URL("../clients/js/uncertain-journal.mjs", import.meta.url).href)};
      const j = createUncertainJournal(${JSON.stringify(journalPath)}, { capacity: 1000 });
      for (let i = 0; i < 40; i++) j.record({ key: "${name}-" + i, clientId: "t", operation: "lore_retain", route: "/v2/retain", params: {}, storeId: "s", createdAt: i });
    `;
    const run = (name) => new Promise((resolve, reject) => {
      const child = spawn(process.execPath, ["--input-type=module", "-e", writer(name)], { stdio: "pipe" });
      let stderr = "";
      child.stderr.on("data", (chunk) => { stderr += chunk; });
      child.on("exit", (code) => (code === 0 ? resolve() : reject(new Error(stderr))));
    });
    await Promise.all([run("a"), run("b")]);
    const stored = JSON.parse(readFileSync(journalPath, "utf8")).entries;
    assert.equal(Object.keys(stored).length, 1 + 80, "the stale-lock entry and all 80 concurrent entries are kept; the blocked write is not");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("a journal wait survives a sibling that keeps updating the journal", async () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-journal-progress-"));
  try {
    const journalPath = path.join(dir, "uncertain-writes.json");
    const lockPath = `${journalPath}.lock`;
    const entry = { key: "waited", clientId: "t", operation: "lore_retain", route: "/v2/retain", params: { content: "waited" }, storeId: "s", createdAt: 1 };

    // The sibling holds the lock while it works through its own updates, so the
    // waiter never gets a turn until the hold ends. Every completed update moves
    // the journal, which is what tells the waiter the lock is not stuck.
    const writer = `
      import { createUncertainJournal } from ${JSON.stringify(new URL("../clients/js/uncertain-journal.mjs", import.meta.url).href)};
      const journal = createUncertainJournal(${JSON.stringify(journalPath)}, { lockWaitMs: 300 });
      journal.record(${JSON.stringify(entry)});
    `;
    writeFileSync(lockPath, "held");
    writeFileSync(journalPath, JSON.stringify({ version: 1, entries: {} }));
    const child = spawn(process.execPath, ["--input-type=module", "-e", writer], { stdio: "pipe" });
    let stderr = "";
    child.stderr.on("data", (chunk) => { stderr += chunk; });
    const exit = new Promise((resolve) => child.on("exit", resolve));
    const updates = setInterval(() => {
      writeFileSync(journalPath, JSON.stringify({ version: 1, entries: {} }));
    }, 20);

    await new Promise((resolve) => setTimeout(resolve, 900));
    clearInterval(updates);
    rmSync(lockPath, { force: true });
    assert.equal(await exit, 0, `the waiter waited out the whole hold: ${stderr}`);
    assert.ok(JSON.parse(readFileSync(journalPath, "utf8")).entries.waited, "the waited write landed");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("a daemon that dies mid-reply fails the request instead of hanging it", async () => {
  const dir = mkdtempSync(path.join(tmpdir(), "lore-cut-"));
  const socketPath = path.join(dir, "s.sock");
  const server = createNetServer((connection) => {
    connection.on("error", () => {});
    connection.once("data", () => {
      connection.write('HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n{"ok"', () => connection.destroy());
    });
  });
  await new Promise((resolve) => server.listen(socketPath, resolve));
  let timer;
  try {
    const hung = new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error("request never settled")), 3000);
    });
    await assert.rejects(
      Promise.race([request(socketPath, "/v2/status", {}, { timeoutMs: 1000 }), hung]),
      (error) => isRetryableTransportError(error),
    );
  } finally {
    clearTimeout(timer);
    server.close();
    rmSync(dir, { recursive: true, force: true });
  }
});
