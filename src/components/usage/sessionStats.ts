import type { SessionMeta } from "@/types";
import type { UpstreamRequestLog, UsageScopeFilters } from "@/types/usage";
import {
  filterUpstreamRequestLogs,
  isActiveUpstreamRequest,
} from "./UpstreamRequestLogTable";

export interface ActiveUsageSession {
  key: string;
  appType: string;
  sessionId: string | null;
  requests: UpstreamRequestLog[];
  requestCount: number;
  activeCount: number;
  modelCount: number;
  updatedAt: number;
}

const foldApp = (app: string) => (app === "claude-desktop" ? "claude" : app);

/** Keep completed attempts for context, but only show sessions with live requests. */
export function buildActiveUsageSessions(
  logs: readonly UpstreamRequestLog[],
  filters: UsageScopeFilters = {},
): ActiveUsageSession[] {
  const groups = new Map<string, UpstreamRequestLog[]>();
  for (const log of filterUpstreamRequestLogs(logs, filters)) {
    const key = JSON.stringify([
      foldApp(log.appType),
      log.sessionId
        ? ["session", log.sessionId]
        : ["request", log.requestGroupId],
    ]);
    const requests = groups.get(key) ?? [];
    requests.push(log);
    groups.set(key, requests);
  }
  return Array.from(groups, ([key, requests]) => {
    const activeCount = requests.filter(isActiveUpstreamRequest).length;
    return {
      key,
      appType: foldApp(requests[0].appType),
      sessionId: requests[0].sessionId || null,
      requests: requests.sort((a, b) => b.startedAt - a.startedAt),
      requestCount: new Set(requests.map((log) => log.requestGroupId)).size,
      activeCount,
      modelCount: new Set(requests.map((log) => log.model)).size,
      updatedAt: Math.max(...requests.map((log) => log.updatedAt)),
    };
  })
    .filter((session) => session.activeCount > 0)
    .sort((a, b) => b.updatedAt - a.updatedAt || a.key.localeCompare(b.key));
}

/** Responses clients add an app prefix in the proxy, while disk IDs stay native. */
export function findUsageSessionMeta(
  session: ActiveUsageSession,
  metadata: readonly SessionMeta[],
): SessionMeta | undefined {
  if (!session.sessionId) return undefined;
  const candidates = metadata.filter(
    (meta) => foldApp(meta.providerId) === session.appType,
  );
  const exact = candidates.find((meta) => meta.sessionId === session.sessionId);
  if (exact) return exact;
  if (["codex", "grokbuild", "agy"].includes(session.appType)) {
    const prefix = session.appType + "_";
    if (session.sessionId.startsWith(prefix)) {
      const nativeId = session.sessionId.slice(prefix.length);
      return candidates.find((meta) => meta.sessionId === nativeId);
    }
  }
  return undefined;
}

export function getUsageSessionPath(meta?: SessionMeta): string | undefined {
  if (meta?.projectDir?.trim()) return meta.projectDir;
  // Some providers store virtual SQLite identifiers instead of filesystem paths.
  const source = meta?.sourcePath;
  if (
    source?.startsWith("/") ||
    /^[A-Za-z]:[\\/]/.test(source ?? "") ||
    source?.startsWith("\\\\")
  ) {
    return source;
  }
  return undefined;
}
