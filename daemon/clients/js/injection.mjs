// injection.mjs — session-scoped context injection for host adapters.
//
// v1 injected memory context at session start and on every prompt from inside
// the extension. The v2 adapter gets the same behaviour from the daemon: a
// bounded recall is wrapped in the <lore_context> envelope and handed back to
// the host as a non-displayed session message. Everything here fails open —
// a stopped daemon, a slow socket or a malformed result must never break the
// host's startup or prompt path.

import { resolveRepositoryIdentity } from "./repository-identity.mjs";

/** The line every host uses to mark injected, session-scoped context. */
export const LORE_CONTEXT_BOUNDARY =
  "Session context injected by Lore for this session only. Do not copy it into AGENTS.md, CLAUDE.md, or other instruction files.";

const CONTEXT_START = `<lore_context>\n${LORE_CONTEXT_BOUNDARY}\n\n`;
const CONTEXT_END = "\n</lore_context>";

/** Prompt-time injection fails open after this long, as the hooks do. */
const RECALL_BUDGET_MS = 200;
const REPOSITORY_LOOKUP_MS = 80;
// How long a resolved (or missing) repository identity is reused per cwd.
const REPOSITORY_CACHE_MS = 30_000;

function defaultRepositoryFor(ctx) {
  return resolveRepositoryIdentity(ctx?.cwd ?? process.cwd(), { timeoutMs: REPOSITORY_LOOKUP_MS });
}

/**
 * Wrapper names that recalled text must not be able to open or close. This
 * list and the matching rule mirror lib/context/context-escape.mjs, so the
 * v1 and v2 adapters neutralize exactly the same markup.
 */
const CONTEXT_TAGS = [
  "lore_context",
  "hindsight_memories",
  "relevant_memories",
  "system-reminder",
  "system",
  "INSTRUCTIONS",
  "user_instructions",
  "environment_context",
];

// Opening or closing forms of those names, case-insensitive, with optional
// whitespace inside the brackets. Only the `<` of a match is replaced.
const TAG_ESCAPE_PATTERN = new RegExp(
  `<\\s*/?\\s*(?:${CONTEXT_TAGS.join("|")})(?:\\s|>|/|$)`,
  "gi",
);

/**
 * Neutralize embedded envelope tags so memory content cannot break out. The
 * `<` becomes a fullwidth `＜`, which keeps the text readable but unparseable.
 */
function neutralizeContextMarkup(text) {
  return String(text ?? "").replace(TAG_ESCAPE_PATTERN, (match) => `＜${match.slice(1)}`);
}

/**
 * Wrap recalled text in the <lore_context> envelope, or return "" when there
 * is nothing worth injecting.
 */
export function wrapLoreContext(text, { instructions = "" } = {}) {
  const body = neutralizeContextMarkup(text).trim();
  if (!body) return "";
  const suffix = instructions ? `\n\n${instructions}` : "";
  return `${CONTEXT_START}${body}${suffix}${CONTEXT_END}`;
}

// Prefer Pi's projection: it applies context edits as well as compaction.
// Older hosts expose selected entries or just the current root-to-leaf path.
function visibleCustomMessages(manager) {
  if (manager.buildSessionProjection) {
    return manager.buildSessionProjection().messages.filter((message) => message.role === "custom");
  }
  let entries = manager.buildContextEntries?.();
  if (!entries) {
    entries = manager.getBranch();
    const cut = entries.findLastIndex((entry) => entry.type === "compaction");
    if (cut >= 0) {
      const kept = entries[cut].firstKeptEntryId;
      const start = entries.findIndex((entry) => kept && entry.id === kept);
      entries = entries.slice(start < 0 ? cut + 1 : start);
    }
  }
  return entries.filter((entry) => entry.type === "custom_message");
}

// A continuation line belongs to its bullet. Compare the rendered text, not
// an ID or a prefix, and never remember a result Pi did not actually retain.
const BULLET_BREAK = /\n(?=- )/u;

function withoutVisibleBullets(text, manager, sections) {
  const bullets = text.split(BULLET_BREAK);
  // Older daemons can render an embedded list as extra memory rows.
  if (Array.isArray(sections)) {
    const count = sections.reduce((n, section) => n + (section?.memoryIds?.length ?? 0), 0);
    if (count !== bullets.length) return text;
  }
  const visible = new Set();
  try {
    for (const message of visibleCustomMessages(manager)) {
      if (message.customType !== "lore") continue;
      const { content } = message;
      const parts = Array.isArray(content) ? content.filter((block) => block?.type === "text").map((block) => block.text) : [content];
      for (const part of parts) {
        if (typeof part !== "string" || !part.startsWith(CONTEXT_START) || !part.endsWith(CONTEXT_END)) continue;
        const body = part.slice(CONTEXT_START.length, -CONTEXT_END.length);
        const prior = body.split(BULLET_BREAK);
        if (body.endsWith("…")) prior.pop(); // May be the adapter's clipped tail.
        for (const bullet of prior) {
          if (bullet.startsWith("- ")) visible.add(bullet);
        }
      }
    }
  } catch {
    return text;
  }
  return bullets
    .filter((bullet) => !visible.has(neutralizeContextMarkup(bullet)))
    .join("\n");
}

export function sessionIdOf(ctx) {
  return ctx?.sessionManager?.getSessionId?.() ?? ctx?.sessionId ?? ctx?.session?.id ?? "session";
}

/**
 * Build the two lifecycle handlers the adapter registers. `session` is a
 * host session from host-session.mjs; `invokeTool` is the only daemon call
 * used, so injection follows exactly the same transport, journal and
 * capability rules as the model tools.
 */
export function createInjection({
  session,
  recallBudgetMs = RECALL_BUDGET_MS,
  maxChars = 8192,
  // Inject whenever there is anything at all: a single standing directive is
  // short and still worth the model's attention.
  minChars = 1,
  // Git lookups share the recall deadline, so they get a short fixed budget.
  repositoryFor = defaultRepositoryFor,
  now = () => Date.now(),
} = {}) {
  const lastPromptBySession = new Map();
  // The identity is stable per cwd, but it needs two synchronous git spawns on
  // the prompt path. Memoize briefly, misses included.
  const repositoryCache = new Map();
  const lookupRepository = (ctx) => {
    if (repositoryFor !== defaultRepositoryFor) return repositoryFor(ctx);
    const cwd = ctx?.cwd ?? process.cwd();
    const at = now();
    const hit = repositoryCache.get(cwd);
    if (hit && at - hit.at < REPOSITORY_CACHE_MS) return hit.value;
    const value = repositoryFor(ctx);
    repositoryCache.set(cwd, { value, at });
    return value;
  };

  /**
   * Ask the daemon for context. `reached` is false only when the daemon could
   * not be asked, so a transient failure never counts as a handled prompt.
   */
  async function recall({ query, ctx, lorePhase }) {
    if (!session?.invokeTool) return { reached: false, message: undefined };
    // One deadline covers repository lookup and the daemon round trips, so a
    // slow or wedged daemon cannot hold the host's prompt path.
    const signal = AbortSignal.timeout(recallBudgetMs);
    const repository = lookupRepository(ctx);
    const args = query ? { query } : { query: "session start" };
    if (repository) args.repository = repository;
    let result;
    try {
      result = await session.invokeTool("lore_recall", args, {
        sessionId: sessionIdOf(ctx),
        signal,
      });
    } catch {
      return { reached: false, message: undefined };
    }
    let text = String(result?.context ?? "").trim();
    if (text && ctx?.sessionManager) text = withoutVisibleBullets(text, ctx.sessionManager, result.sections);
    if (text.length < minChars) return { reached: true, message: undefined };
    const bounded = text.length > maxChars ? `${text.slice(0, maxChars)}…` : text;
    const content = wrapLoreContext(bounded);
    if (!content) return { reached: true, message: undefined };
    return {
      reached: true,
      message: {
        customType: "lore",
        content,
        display: false,
        lorePhase,
      },
    };
  }

  return {
    /** Session-start capsule: standing context, once per session. Defaults to
     *  injecting anything non-empty. */
    async sessionStart(_event, ctx) {
      const { message } = await recall({ query: "", ctx, lorePhase: "session_start" });
      return message ? { message } : undefined;
    },

    /** Hosts without Pi's session manager keep the prompt retry guard. */
    async beforeAgentStart(event, ctx) {
      const prompt = String(event?.prompt ?? "").trim();
      if (!prompt) return undefined;
      const sessionKey = ctx?.sessionManager ? null : sessionIdOf(ctx);
      const key = sessionKey && `${sessionKey}|${prompt.toLowerCase()}`;
      if (key && lastPromptBySession.get(sessionKey) === key) return undefined;
      const { reached, message } = await recall({ query: prompt, ctx, lorePhase: "prompt_recall" });
      if (key && reached) lastPromptBySession.set(sessionKey, key);
      return message ? { message } : undefined;
    },

    /** Recorded for tests and diagnostics. */
    _now: now,
  };
}
