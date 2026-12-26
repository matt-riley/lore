/**
 * lore-doctor.mjs — observe-only incident classifier for the Lore stack.
 *
 * Reads signals from already-available surfaces (maintenance task states,
 * trajectory artifacts, improvement artifact counts, and session-start latency
 * metrics), classifies them into typed incidents, and optionally records an
 * additive doctor-report trajectory artifact.  No trusted-source mutation occurs.
 */

import { existsSync, readFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";

import { checkProposalSections } from "../lifecycle/review-gate.mjs";
import { resolveLoreHomeFromConfig } from "../core/lore-paths.mjs";
import { detectPinnedVersionManager } from "../clients/stable-node-path.mjs";
import { collectInstallHealthSignals, isExecutable } from "./install-health.mjs";

// ---------------------------------------------------------------------------
// Incident kind constants
// ---------------------------------------------------------------------------

const INCIDENT_KINDS = Object.freeze({
  MAINTENANCE_TASK_FAILED: "maintenance_task_failed",
  MAINTENANCE_TASK_ATTENTION: "maintenance_task_attention",
  REPLAY_CORPUS_ATTENTION: "replay_corpus_attention",
  VALIDATION_CORPUS_ATTENTION: "validation_corpus_attention",
  TRAJECTORY_REPLAY_FAILURES: "trajectory_replay_failures",
  TRAJECTORY_VALIDATION_MISSES: "trajectory_validation_misses",
  TRAJECTORY_LATENCY_OUTLIERS: "trajectory_latency_outliers",
  LATENCY_WARNING: "latency_warning",
  BACKLOG_STALE: "backlog_stale",
  UNANSWERED_WORK_STALL: "unanswered_work_stall",
  PROPOSAL_REVIEW_FINDING: "proposal_review_finding",
  INSTALL_MANIFEST_UNREADABLE: "install_manifest_unreadable",
  INSTALL_HOOK_FILE_INVALID: "install_hook_file_invalid",
  INSTALL_NODE_MISSING: "install_node_missing",
  INSTALL_ENTRY_MISSING: "install_entry_missing",
  INSTALL_NODE_VERSION_PINNED: "install_node_version_pinned",
  INSTALL_DUPLICATE_SCOPE: "install_duplicate_scope",
  INGESTION_CHECKPOINT_FAILURES: "ingestion_checkpoint_failures",
  MAINTENANCE_RUN_STALE: "maintenance_run_stale",
});

const SEVERITY_RANK = Object.freeze({ critical: 3, warning: 2, info: 1 });
const STALL_WINDOWS_HOURS = Object.freeze({
  maintenance: 24,
  deferredRunning: 2,
  deferredDue: 6,
});
const MAINTENANCE_RUN_STALE_HOURS = 24 * 7;

function nowIso() {
  return new Date().toISOString();
}

function clampLimit(value, fallback, { min = 1, max = 50 } = {}) {
  const numeric = Number(value);
  return Number.isFinite(numeric) ? Math.min(max, Math.max(min, Math.round(numeric))) : fallback;
}

// ---------------------------------------------------------------------------
// Proposal-doc structural review helpers (observe-only, no mutation)
// ---------------------------------------------------------------------------

function readProposalSignals(db, { limit = 5 } = {}) {
  const rows = db.listImprovementArtifacts({ status: "active", hasProposal: true, limit });
  return rows.map((row) => ({
    id: row.id,
    title: row.title ?? "",
    proposalPath: row.proposal_path ?? null,
    reviewState: row.review_state ?? "none",
  }));
}

function classifyProposalReview(proposals, repoRoot) {
  const incidents = [];
  for (const p of proposals) {
    if (!p.proposalPath) continue;
    let text;
    try {
      text = readFileSync(path.join(repoRoot, p.proposalPath), "utf8");
    } catch (err) {
      incidents.push({
        kind: INCIDENT_KINDS.PROPOSAL_REVIEW_FINDING,
        severity: "info",
        summary: `Proposal file for '${p.title}' could not be read (${err.code ?? err.message})`,
        context: {
          improvementArtifactId: p.id,
          proposalPath: p.proposalPath,
          reviewState: p.reviewState,
          unreadable: true,
          errorCode: err.code ?? null,
        },
      });
      continue;
    }
    if (!text.trim()) continue;
    const missing = checkProposalSections(text);
    if (missing.length === 0) continue;
    incidents.push({
      kind: INCIDENT_KINDS.PROPOSAL_REVIEW_FINDING,
      severity: "info",
      summary: `Proposal for '${p.title}' is missing section(s): ${missing.join(", ")}`,
      context: {
        improvementArtifactId: p.id,
        proposalPath: p.proposalPath,
        reviewState: p.reviewState,
        missingSections: missing,
      },
    });
  }
  return incidents;
}

// ---------------------------------------------------------------------------
// Signal readers — all read-only DB or metric queries
// ---------------------------------------------------------------------------

function readMaintenanceSignals(db) {
  const taskStates = db.listMaintenanceTaskStates();
  return taskStates.map((state) => ({
    taskName: state.task_name,
    lastStatus: state.last_status,
    totalFailures: state.total_failures ?? 0,
    totalNeedsAttention: state.total_needs_attention ?? 0,
    totalRuns: state.total_runs ?? 0,
    lastSummary: state.lastSummary ?? {},
    lastCompletedAt: state.last_completed_at ?? null,
  }));
}

function readTrajectorySignals(db, { repository, limit } = {}) {
  const recent = db.listTrajectoryArtifacts({ repository, limit });
  const counts = {
    replay_failure: 0,
    validation_miss: 0,
    latency_outlier: 0,
    other: 0,
  };
  for (const row of recent) {
    if (row.kind === "replay_failure") {
      counts.replay_failure += 1;
    } else if (row.kind === "validation_miss") {
      counts.validation_miss += 1;
    } else if (row.kind === "latency_outlier") {
      counts.latency_outlier += 1;
    } else {
      counts.other += 1;
    }
  }
  return { recent, counts };
}

function readStatsSignals(db) {
  return db.getStats();
}

function readLatencySignals(metrics) {
  if (!metrics) {
    return null;
  }
  const sessionStart = metrics.sessionStart ?? null;
  if (!sessionStart) {
    return null;
  }
  return {
    p95Ms: sessionStart.p95Ms ?? null,
    targetMs: sessionStart.targetMs ?? null,
    samples: sessionStart.samples ?? 0,
    exceedsTarget: sessionStart.p95Ms != null
      && sessionStart.targetMs != null
      && sessionStart.p95Ms > sessionStart.targetMs,
  };
}

// Stored timestamps are ISO strings, so the threshold must be one too: SQLite's
// datetime() form sorts before every ISO timestamp of the same day.
function isoHoursAgo(hours) {
  return new Date(Date.now() - hours * 60 * 60 * 1000).toISOString();
}

function readUnansweredStallSignals(db, { repository } = {}) {
  const repo = typeof repository === "string" && repository.trim().length > 0
    ? repository.trim()
    : null;
  const staleMaintenanceCount = db.db.prepare(`
    SELECT COUNT(*) AS count
    FROM maintenance_task_state
    WHERE last_status IN ('failed', 'needs_attention')
      AND (last_completed_at IS NULL OR last_completed_at <= ?)
  `).get(isoHoursAgo(STALL_WINDOWS_HOURS.maintenance))?.count ?? 0;

  const stalledDeferredRunningCount = db.db.prepare(`
    SELECT COUNT(*) AS count
    FROM deferred_extraction
    WHERE status = 'running'
      AND started_at IS NOT NULL
      AND started_at <= ?
      AND (? IS NULL OR repository = ? OR repository IS NULL OR repository = '')
  `).get(
    isoHoursAgo(STALL_WINDOWS_HOURS.deferredRunning),
    repo,
    repo,
  )?.count ?? 0;

  const staleDeferredDueCount = db.db.prepare(`
    SELECT COUNT(*) AS count
    FROM deferred_extraction
    WHERE status IN ('pending', 'failed')
      AND available_at <= ?
      AND (? IS NULL OR repository = ? OR repository IS NULL OR repository = '')
  `).get(
    isoHoursAgo(STALL_WINDOWS_HOURS.deferredDue),
    repo,
    repo,
  )?.count ?? 0;

  return {
    staleMaintenanceCount,
    stalledDeferredRunningCount,
    staleDeferredDueCount,
  };
}

function readIngestionCheckpointFailures(db) {
  try {
    const codeCounts = db.db.prepare(`
      SELECT client, failure_code, COUNT(*) AS count
      FROM ingestion_checkpoint
      WHERE failure_code IS NOT NULL
      GROUP BY client, failure_code
      ORDER BY count DESC, client, failure_code
    `).all();
    const rows = db.db.prepare(`
      SELECT client, session_id, repository, failure_code, updated_at
      FROM ingestion_checkpoint
      WHERE failure_code IS NOT NULL
      ORDER BY updated_at DESC
      LIMIT 20
    `).all();
    const hasAggregateCounts = codeCounts.every((item) => Number.isSafeInteger(item.count));
    const aggregateCount = hasAggregateCounts
      ? codeCounts.reduce((total, item) => total + item.count, 0)
      : rows.length;
    return {
      count: Math.max(aggregateCount, rows.length),
      codeCounts: hasAggregateCounts && aggregateCount >= rows.length ? codeCounts : [],
      rows,
    };
  } catch {
    return { count: 0, codeCounts: [], rows: [] };
  }
}

function readLastMaintenanceRun(db) {
  try {
    const row = db.db.prepare(`
      SELECT id, trigger, status, completed_at, updated_at
      FROM maintenance_run
      ORDER BY updated_at DESC
      LIMIT 1
    `).get();
    return row && typeof row.id === "string" ? row : null;
  } catch {
    return null;
  }
}

// ---------------------------------------------------------------------------
// Classifiers — each returns a (possibly empty) array of incidents
// ---------------------------------------------------------------------------

function buildMaintenanceFailureIncident(state) {
  return {
    kind: INCIDENT_KINDS.MAINTENANCE_TASK_FAILED,
    severity: "critical",
    summary: `Maintenance task '${state.taskName}' last run failed (totalFailures=${state.totalFailures}, totalRuns=${state.totalRuns})`,
    context: {
      taskName: state.taskName,
      lastStatus: state.lastStatus,
      totalFailures: state.totalFailures,
      totalRuns: state.totalRuns,
      lastCompletedAt: state.lastCompletedAt,
      lastSummaryError: state.lastSummary?.error ?? null,
    },
  };
}

function readReplayAttentionCounts(state) {
  return {
    mustPassFailed: state.lastSummary?.mustPassFailed ?? 0,
    rankingTargetPartial: state.lastSummary?.rankingTargetPartial ?? 0,
    rankingTargetMissing: state.lastSummary?.rankingTargetMissing ?? 0,
  };
}

function buildReplayCorpusAttentionIncident(state, attention) {
  const replayAttentionCount = attention.mustPassFailed
    + attention.rankingTargetPartial
    + attention.rankingTargetMissing;
  const summary = attention.mustPassFailed > 0
    ? `Replay corpus reported ${attention.mustPassFailed} must-pass failure(s) in last run`
    : `Replay corpus reported ${replayAttentionCount} ranking attention signal(s) in last run`;
  return {
    kind: INCIDENT_KINDS.REPLAY_CORPUS_ATTENTION,
    severity: "warning",
    summary,
    context: {
      taskName: state.taskName,
      mustPassFailed: attention.mustPassFailed,
      rankingTargetPartial: attention.rankingTargetPartial,
      rankingTargetMissing: attention.rankingTargetMissing,
      caseIds: state.lastSummary?.caseIds ?? [],
      lastCompletedAt: state.lastCompletedAt,
    },
  };
}

function buildValidationCorpusAttentionIncident(state, validationFailed) {
  return {
    kind: INCIDENT_KINDS.VALIDATION_CORPUS_ATTENTION,
    severity: "warning",
    summary: `Validation corpus reported ${validationFailed} failure(s) in last run`,
    context: {
      taskName: state.taskName,
      failed: validationFailed,
      total: state.lastSummary?.total ?? 0,
      caseIds: state.lastSummary?.caseIds ?? [],
      lastCompletedAt: state.lastCompletedAt,
    },
  };
}

function buildMaintenanceAttentionIncident(state) {
  return {
    kind: INCIDENT_KINDS.MAINTENANCE_TASK_ATTENTION,
    severity: "info",
    summary: `Maintenance task '${state.taskName}' reported needs_attention (totalNeedsAttention=${state.totalNeedsAttention})`,
    context: {
      taskName: state.taskName,
      lastStatus: state.lastStatus,
      totalNeedsAttention: state.totalNeedsAttention,
      totalRuns: state.totalRuns,
      lastCompletedAt: state.lastCompletedAt,
    },
  };
}

function hasReplayAttentionCounts(replayAttention) {
  return replayAttention.mustPassFailed > 0
    || replayAttention.rankingTargetPartial > 0
    || replayAttention.rankingTargetMissing > 0;
}

function buildTaskSpecificAttentionIncident(state) {
  if (state.taskName === "replayCorpus") {
    const replayAttention = readReplayAttentionCounts(state);
    return hasReplayAttentionCounts(replayAttention)
      ? buildReplayCorpusAttentionIncident(state, replayAttention)
      : null;
  }
  if (state.taskName === "validationCorpus") {
    const validationFailed = state.lastSummary?.failed ?? 0;
    return validationFailed > 0
      ? buildValidationCorpusAttentionIncident(state, validationFailed)
      : null;
  }
  return null;
}

function classifyMaintenanceTask(state) {
  if (state.lastStatus === "failed") {
    return buildMaintenanceFailureIncident(state);
  }
  if (state.lastStatus !== "needs_attention") {
    return null;
  }
  return buildTaskSpecificAttentionIncident(state) ?? buildMaintenanceAttentionIncident(state);
}

function classifyMaintenanceTasks(taskStates) {
  const incidents = [];
  for (const state of taskStates) {
    const incident = classifyMaintenanceTask(state);
    if (incident) {
      incidents.push(incident);
    }
  }
  return incidents;
}

function classifyTrajectorySignals(signals) {
  const incidents = [];
  if (signals.counts.replay_failure > 0) {
    incidents.push({
      kind: INCIDENT_KINDS.TRAJECTORY_REPLAY_FAILURES,
      severity: signals.counts.replay_failure >= 3 ? "warning" : "info",
      summary: `${signals.counts.replay_failure} replay-failure trajectory artifact(s) recorded recently`,
      context: { recentReplayFailures: signals.counts.replay_failure },
    });
  }
  if (signals.counts.validation_miss > 0) {
    incidents.push({
      kind: INCIDENT_KINDS.TRAJECTORY_VALIDATION_MISSES,
      severity: signals.counts.validation_miss >= 3 ? "warning" : "info",
      summary: `${signals.counts.validation_miss} validation-miss trajectory artifact(s) recorded recently`,
      context: { recentValidationMisses: signals.counts.validation_miss },
    });
  }
  if (signals.counts.latency_outlier > 0) {
    incidents.push({
      kind: INCIDENT_KINDS.TRAJECTORY_LATENCY_OUTLIERS,
      severity: "info",
      summary: `${signals.counts.latency_outlier} latency-outlier trajectory artifact(s) recorded recently`,
      context: { recentLatencyOutliers: signals.counts.latency_outlier },
    });
  }
  return incidents;
}

function classifyLatency(latencySignals) {
  if (!latencySignals || !latencySignals.exceedsTarget) {
    return [];
  }
  return [
    {
      kind: INCIDENT_KINDS.LATENCY_WARNING,
      severity: "warning",
      summary: `Session-start P95 latency ${Math.round(latencySignals.p95Ms)}ms exceeds target ${Math.round(latencySignals.targetMs)}ms`,
      context: {
        p95Ms: Math.round(latencySignals.p95Ms),
        targetMs: Math.round(latencySignals.targetMs),
        samples: latencySignals.samples,
      },
    },
  ];
}

function classifyBacklogStats(stats) {
  const active = stats.improvementActiveCount ?? 0;
  const proposal = stats.improvementProposalCount ?? 0;
  if (active > 20) {
    return [
      {
        kind: INCIDENT_KINDS.BACKLOG_STALE,
        severity: "info",
        summary: `Evolution ledger has ${active} active artifacts (${proposal} with proposals); consider a backlog review`,
        context: {
          improvementActiveCount: active,
          improvementProposalCount: proposal,
          improvementResolvedCount: stats.improvementResolvedCount ?? 0,
        },
      },
    ];
  }
  return [];
}

function classifyUnansweredWorkStall(signals) {
  const total = signals.staleMaintenanceCount
    + signals.stalledDeferredRunningCount
    + signals.staleDeferredDueCount;
  if (total === 0) {
    return [];
  }
  const severity = signals.stalledDeferredRunningCount > 0 || signals.staleMaintenanceCount > 0
    ? "warning"
    : "info";
  return [
    {
      kind: INCIDENT_KINDS.UNANSWERED_WORK_STALL,
      severity,
      summary: `Detected ${total} stalled/unanswered work signal(s) from maintenance/deferred queues`,
      context: {
        staleMaintenanceCount: signals.staleMaintenanceCount,
        stalledDeferredRunningCount: signals.stalledDeferredRunningCount,
        staleDeferredDueCount: signals.staleDeferredDueCount,
        maintenanceWindowHours: STALL_WINDOWS_HOURS.maintenance,
        deferredRunningWindowHours: STALL_WINDOWS_HOURS.deferredRunning,
        deferredDueWindowHours: STALL_WINDOWS_HOURS.deferredDue,
      },
    },
  ];
}

function classifyInstallHealth(signals) {
  const incidents = [];
  if (signals.manifestError) {
    incidents.push({
      kind: INCIDENT_KINDS.INSTALL_MANIFEST_UNREADABLE,
      severity: "warning",
      summary: `Install manifest ${signals.manifestPath} ${signals.manifestError}`,
      context: { manifestPath: signals.manifestPath },
    });
  }
  for (const entry of signals.clients) {
    if (entry.missing) continue; // Recorded but the file is gone; setup/remove owns that, not doctor.
    if (entry.error) {
      incidents.push({
        kind: INCIDENT_KINDS.INSTALL_HOOK_FILE_INVALID,
        severity: "warning",
        summary: `${entry.client} hook file could not be read: ${entry.target} (${entry.error})`,
        context: { client: entry.client, target: entry.target },
      });
      continue;
    }
    // Every hook event carries the same node/entry pair, so report each
    // distinct path once per client rather than once per event.
    const seenPaths = new Set();
    for (const { command, parsed } of entry.commands) {
      const pathKey = `${parsed.nodePath}\0${parsed.entryPath}`;
      if (seenPaths.has(pathKey)) continue;
      seenPaths.add(pathKey);
      if (!isExecutable(parsed.nodePath)) {
        incidents.push({
          kind: INCIDENT_KINDS.INSTALL_NODE_MISSING,
          severity: "critical",
          summary: `${entry.client} hook points at a missing or non-executable Node binary: ${parsed.nodePath}`,
          context: { client: entry.client, target: entry.target, nodePath: parsed.nodePath, command },
        });
      } else {
        const versionManager = detectPinnedVersionManager(parsed.nodePath);
        if (versionManager) {
          incidents.push({
            kind: INCIDENT_KINDS.INSTALL_NODE_VERSION_PINNED,
            severity: "info",
            summary: `${entry.client} hook pins a ${versionManager}-managed Node path (${parsed.nodePath}); rerun \`npm run setup\` to pick up a stable path`,
            context: { client: entry.client, target: entry.target, nodePath: parsed.nodePath, versionManager },
          });
        }
      }
      if (!existsSync(parsed.entryPath)) {
        incidents.push({
          kind: INCIDENT_KINDS.INSTALL_ENTRY_MISSING,
          severity: "critical",
          summary: `${entry.client} hook points at a missing lore-cli.mjs: ${parsed.entryPath}`,
          context: { client: entry.client, target: entry.target, entryPath: parsed.entryPath, command },
        });
      }
    }
  }
  for (const duplicate of signals.duplicates) {
    incidents.push({
      kind: INCIDENT_KINDS.INSTALL_DUPLICATE_SCOPE,
      severity: "warning",
      summary: `${duplicate.client} has Lore hooks installed in both global (${duplicate.globalTarget}) and project scope (${duplicate.projectTarget}) for ${duplicate.cwd}; hooks may fire twice`,
      context: duplicate,
    });
  }
  return incidents;
}

function summarizeFailureCodes(rows) {
  const counts = new Map();
  for (const row of rows) {
    const key = `${row.client}:${row.failure_code}`;
    counts.set(key, (counts.get(key) ?? 0) + 1);
  }
  return [...counts].map(([key, count]) => `${key}×${count}`);
}

function classifyIngestionCheckpointFailures(failures) {
  if (!failures.count) return [];
  const byClientCode = failures.codeCounts.length
    ? failures.codeCounts.map((row) => `${row.client}:${row.failure_code}×${row.count}`)
    : summarizeFailureCodes(failures.rows);
  return [
    {
      kind: INCIDENT_KINDS.INGESTION_CHECKPOINT_FAILURES,
      severity: "warning",
      summary: `${failures.count} ingestion checkpoint(s) recorded a failure code`,
      context: {
        byClientCode,
        failuresTruncated: failures.rows.length < failures.count,
        failures: failures.rows.map((row) => ({
          client: row.client,
          sessionId: row.session_id,
          repository: row.repository,
          failureCode: row.failure_code,
          updatedAt: row.updated_at,
        })),
      },
    },
  ];
}

function classifyMaintenanceRunAge(lastRun) {
  if (!lastRun) return [];
  const updatedAt = lastRun.completed_at || lastRun.updated_at;
  const ageMs = updatedAt ? Date.now() - new Date(updatedAt).getTime() : NaN;
  if (!Number.isFinite(ageMs) || ageMs < MAINTENANCE_RUN_STALE_HOURS * 60 * 60 * 1000) return [];
  return [
    {
      kind: INCIDENT_KINDS.MAINTENANCE_RUN_STALE,
      severity: "info",
      summary: `Last maintenance run was ${Math.round(ageMs / (60 * 60 * 1000))}h ago (status: ${lastRun.status})`,
      context: { lastRunId: lastRun.id, status: lastRun.status, updatedAt },
    },
  ];
}

// ---------------------------------------------------------------------------
// Report summary builder
// ---------------------------------------------------------------------------

function summarizeIncidents(incidents) {
  let critical = 0;
  let warning = 0;
  let info = 0;
  for (const inc of incidents) {
    const rank = SEVERITY_RANK[inc.severity] ?? 1;
    if (rank >= SEVERITY_RANK.critical) {
      critical += 1;
    } else if (rank >= SEVERITY_RANK.warning) {
      warning += 1;
    } else {
      info += 1;
    }
  }
  return { critical, warning, info };
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

function tryRecordDoctorArtifact(runtime, { repository, incidents, critical, warning, info, trace }) {
  const overallSeverity = critical > 0 ? "critical" : warning > 0 ? "warning" : "info";
  const summaryLine = incidents.length === 1
    ? incidents[0].summary
    : `${incidents.length} incident(s) classified: ${critical} critical, ${warning} warning, ${info} info`;
  try {
    return runtime.db.insertTrajectoryArtifact({
      kind: "doctor_report",
      repository: repository ?? null,
      sourceKind: "doctor",
      summary: summaryLine,
      severity: overallSeverity,
      outcome: "observed",
      context: {
        incidentCount: incidents.length,
        criticalCount: critical,
        warningCount: warning,
        infoCount: info,
        incidentKinds: incidents.map((inc) => inc.kind),
      },
      trace,
    });
  } catch {
    return null;
  }
}

/**
 * Run the observe-only doctor pass.  Reads existing signals, classifies
 * incidents, and optionally records an additive trajectory artifact.
 *
 * @param {object} options
 * @param {object} options.runtime  - The active Lore runtime
 * @param {string|null} [options.repository] - Current repository scope
 * @param {boolean} [options.dryRun=false] - If true, skip recording the artifact
 * @param {number} [options.trajectoryLimit=20] - Max trajectory artifacts to scan
 * @param {NodeJS.ProcessEnv} [options.env] - Injectable for install-health checks; defaults to process.env
 * @param {string} [options.home] - Injectable for install-health checks; defaults to os.homedir()
 * @param {string} [options.cwd] - Injectable for the duplicate-scope check; defaults to process.cwd()
 * @returns {{ generatedAt, repository, incidentCount, criticalCount, warningCount,
 *             infoCount, incidents, signals, recordedArtifactId }}
 */
export function runDoctorObservation({
  runtime,
  repository = null,
  dryRun = false,
  trajectoryLimit = 20,
  env = process.env,
  home = os.homedir(),
  cwd = process.cwd(),
} = {}) {
  const generatedAt = nowIso();
  const boundedLimit = clampLimit(trajectoryLimit, 20);

  // --- collect signals ---
  const maintenanceSignals = readMaintenanceSignals(runtime.db);
  const trajectorySignals = readTrajectorySignals(runtime.db, {
    repository: repository ?? undefined,
    limit: boundedLimit,
  });
  const statsSignals = readStatsSignals(runtime.db);
  const latencySignals = readLatencySignals(runtime.metrics ?? null);
  const proposalSignals = readProposalSignals(runtime.db);
  const repoRoot = resolveLoreHomeFromConfig(runtime.config);
  const unansweredStallSignals = readUnansweredStallSignals(runtime.db, {
    repository: repository ?? undefined,
  });
  // Only look at install health when the runtime's own resolved Lore home is
  // known (never fall back to re-deriving one from the real environment —
  // that would make doctor read real host state a bare-config runtime never
  // asked it to touch). `null` here means "skip"; resolveLoreHomeFromConfig's
  // own default would otherwise call resolveLorePaths() against process.env.
  const installHomeForHealth = resolveLoreHomeFromConfig(runtime.config, null);
  const installHealthSignals = installHomeForHealth
    ? collectInstallHealthSignals({ loreHome: installHomeForHealth, env, home, cwd })
    : { manifestPath: null, manifestError: null, clients: [], duplicates: [] };
  const ingestionCheckpointFailures = readIngestionCheckpointFailures(runtime.db);
  const lastMaintenanceRun = readLastMaintenanceRun(runtime.db);

  // --- classify ---
  const incidents = [
    ...classifyMaintenanceTasks(maintenanceSignals),
    ...classifyTrajectorySignals(trajectorySignals),
    ...classifyLatency(latencySignals),
    ...classifyBacklogStats(statsSignals),
    ...classifyProposalReview(proposalSignals, repoRoot),
    ...classifyUnansweredWorkStall(unansweredStallSignals),
    ...classifyInstallHealth(installHealthSignals),
    ...classifyIngestionCheckpointFailures(ingestionCheckpointFailures),
    ...classifyMaintenanceRunAge(lastMaintenanceRun),
  ];

  // Sort most-severe first for predictable output
  incidents.sort((a, b) => (SEVERITY_RANK[b.severity] ?? 1) - (SEVERITY_RANK[a.severity] ?? 1));

  const { critical, warning, info } = summarizeIncidents(incidents);

  let recordedArtifactId = null;
  if (!dryRun && incidents.length > 0) {
    recordedArtifactId = tryRecordDoctorArtifact(runtime, {
      repository,
      incidents,
      critical,
      warning,
      info,
      trace: {
        maintenanceTaskCount: maintenanceSignals.length,
        trajectoryScanned: trajectorySignals.recent.length,
        latencyChecked: latencySignals != null,
        proposalScanned: proposalSignals.length,
        unansweredWorkSignals: unansweredStallSignals,
        installClientsChecked: installHealthSignals.clients.length,
      },
    });
  }

  return {
    generatedAt,
    repository,
    incidentCount: incidents.length,
    criticalCount: critical,
    warningCount: warning,
    infoCount: info,
    incidents,
    signals: {
      maintenanceTaskCount: maintenanceSignals.length,
      trajectoryRecentCount: trajectorySignals.recent.length,
      trajectoryCounts: trajectorySignals.counts,
      latency: latencySignals,
      improvementActiveCount: statsSignals.improvementActiveCount ?? 0,
      unansweredWorkStall: unansweredStallSignals,
      installHealth: {
        manifestPath: installHealthSignals.manifestPath,
        clientsChecked: installHealthSignals.clients.length,
        duplicateInstalls: installHealthSignals.duplicates.length,
      },
      ingestionCheckpointFailures: ingestionCheckpointFailures.count,
      lastMaintenanceRun: lastMaintenanceRun
        ? { id: lastMaintenanceRun.id, status: lastMaintenanceRun.status, updatedAt: lastMaintenanceRun.completed_at || lastMaintenanceRun.updated_at }
        : null,
    },
    recordedArtifactId,
  };
}
