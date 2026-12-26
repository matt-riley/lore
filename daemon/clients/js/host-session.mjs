// host-session.mjs — shared host adapter session behavior.
//
// Hosts own event translation and presentation. This module owns capability
// negotiation, per-session cancellation, the durable uncertain-write journal
// and one bounded automatic retry for mutations.

import { randomUUID } from "node:crypto";

import { createLoreClient } from "./lore-adapter.mjs";
import { toolByName } from "./model-tools.mjs";
import { createUncertainJournal } from "./uncertain-journal.mjs";

const RETRYABLE_CODES = new Set([
  "ECONNREFUSED",
  "ECONNRESET",
  "EPIPE",
  "ENOTFOUND",
  "ENOENT",
  "EAI_AGAIN",
]);

/** One automatic retry per interaction, only for transport failures. */
export function isRetryableTransportError(error) {
  if (!error || error.name === "AbortError") return false;
  if (RETRYABLE_CODES.has(error.code)) return true;
  const message = String(error.message ?? "");
  return /timed out|socket hang up|connection refused|no such file or directory/i.test(message);
}

/**
 * Whether the daemon refused a write outright, so nothing was committed. A
 * server fault may follow a commit, and an earlier attempt with an unknown
 * outcome proves nothing either way.
 */
function refusedOutright(error) {
  return error?.retryable === false
    && !(error.statusCode >= 500)
    && error.reason !== "IDEMPOTENCY_OUTCOME_UNKNOWN";
}

export function createHostSession({
  socketPath,
  clientId = "host-adapter",
  journalPath = null,
  journalLegacyPaths = [],
  journalCapacity = 100,
  createClient = createLoreClient,
  notify = () => {},
  now = () => Date.now(),
} = {}) {
  const client = createClient({ socketPath, clientId });
  const journal = journalPath
    ? createUncertainJournal(journalPath, { capacity: journalCapacity, legacyPaths: journalLegacyPaths })
    : null;
  const sessions = new Map();
  const warned = new Set();

  function warnOnce(category, message) {
    if (warned.has(category)) return;
    warned.add(category);
    try {
      notify(message);
    } catch {
      // Host notifications must never fail a tool call.
    }
  }

  function controllerFor(sessionId) {
    if (!sessionId) return null;
    let controller = sessions.get(sessionId);
    if (!controller || controller.signal.aborted) {
      controller = new AbortController();
      sessions.set(sessionId, controller);
    }
    return controller;
  }

  function signalFor(sessionId, hostSignal) {
    const controller = controllerFor(sessionId);
    const signals = [controller?.signal, hostSignal].filter(Boolean);
    if (signals.length === 0) return undefined;
    if (signals.length === 1) return signals[0];
    return AbortSignal.any(signals);
  }

  async function invokeTool(name, args = {}, { sessionId, signal: hostSignal } = {}) {
    const tool = toolByName(name);
    if (!tool) {
      const error = new Error(`unknown lore tool: ${name}`);
      error.reason = "UNKNOWN_TOOL";
      throw error;
    }
    const signal = signalFor(sessionId, hostSignal);
    if (tool.capability) {
      try {
        await client.requireCapability(tool.capability, { signal });
      } catch (error) {
        warnOnce(`capability:${tool.capability}`, `lore: ${error.message}`);
        throw error;
      }
    }
    const params = tool.buildParams(args);
    if (tool.kind !== "write") {
      return client.call(tool.route, params, { signal });
    }

    const key = args.idempotencyKey ?? randomUUID();
    const payload = { ...params, idempotencyKey: key };
    let recordedStore = null;
    if (journal) {
      const state = await client.negotiated({ signal });
      // Capacity failure rejects before dispatch; the write never leaves.
      journal.record({
        key,
        clientId,
        operation: tool.name,
        route: tool.route,
        params: payload,
        storeId: state.storeId,
        createdAt: now(),
      });
      // The entry names exactly one store, so the dispatch is pinned to it.
      // Following a replacement store instead would journal the write under a
      // store it never reached, stranding its only recovery record.
      recordedStore = state.storeId;
    }
    const dispatch = () =>
      recordedStore
        ? client.call(tool.route, payload, { signal, pinStoreId: recordedStore })
        : client.call(tool.route, payload, { signal });
    let ambiguous = false;
    let result;
    try {
      try {
        result = await dispatch();
      } catch (error) {
        if (!isRetryableTransportError(error)) throw error;
        // The request may have reached the daemon and committed; a definitive
        // rejection of the retry below says nothing about this attempt.
        ambiguous = true;
        result = await dispatch();
      }
    } catch (error) {
      // A definitive daemon rejection only proves nothing committed when no
      // earlier attempt was transport-ambiguous; anything else may have
      // committed and stays for retry.
      if (refusedOutright(error) && !ambiguous) journal?.discard(key);
      throw error;
    }
    journal?.complete(key);
    return result;
  }

  async function shutdownSession(sessionId) {
    const controller = sessions.get(sessionId);
    if (!controller) return;
    controller.abort();
    sessions.delete(sessionId);
    await Promise.resolve();
  }

  async function shutdownAll() {
    for (const controller of sessions.values()) controller.abort();
    sessions.clear();
  }

  return {
    client,
    journal,
    sessions,
    startSession(sessionId) {
      return controllerFor(sessionId);
    },
    signalFor,
    invokeTool,
    shutdownSession,
    shutdownAll,
    retries() {
      return journal ? journal.list() : [];
    },
    discardRetry(key) {
      return journal ? journal.discard(key) : false;
    },
    /**
     * Dispatch an unresolved write again with its original route and key. The
     * daemon replays the original acknowledgement when it committed, so the
     * entry is only cleared after a response arrives.
     */
    async retryUncertain(key) {
      const entry = journal?.entry(key);
      if (!entry || entry.resolved || entry.params === null) return null;
      let result;
      try {
        // The daemon is the authority on which store it serves, so the pinned
        // request is dispatched directly rather than compared against a cached
        // identity that may itself be stale.
        result = await client.call(entry.route, entry.params, { pinStoreId: entry.storeId });
      } catch (error) {
        // A mismatch is still uncertain: the write may have committed in the
        // recorded store, so the entry is kept. Any other definitive rejection
        // committed nothing.
        if (error?.reason === "STORE_MISMATCH") {
          const mismatch = new Error(
            `uncertain write ${key} belongs to store ${entry.storeId}; this daemon serves another store`,
          );
          mismatch.reason = "STORE_MISMATCH";
          throw mismatch;
        }
        if (refusedOutright(error)) journal.discard(key);
        throw error;
      }
      journal.complete(key);
      return { operation: entry.operation, result };
    },
  };
}

/**
 * Render a tool result for a host transcript, never throwing into the host.
 */
export async function renderToolCall(session, toolName, args, options = {}) {
  const tool = toolByName(toolName);
  try {
    const result = await session.invokeTool(toolName, args, options);
    return tool ? tool.present(result) : JSON.stringify(result);
  } catch (error) {
    if (error?.name === "AbortError") return "lore: request cancelled";
    return `lore unavailable: ${error.message}`;
  }
}
