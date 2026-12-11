import { useId, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { ChevronDown, FolderOpen, Loader2, RefreshCw } from "lucide-react";
import { Button } from "@/components/ui/button";
import { AppGlyph } from "@/components/shell/AppGlyph";
import { sessionsApi } from "@/lib/api/sessions";
import { toast } from "@/lib/toast";
import { cn } from "@/lib/utils";
import {
  appShortName,
  formatLogFullTime,
  formatLogTime,
  isKnownAppId,
} from "./RequestLogTable";
import { getRequestProviderLabel, usageProviderTitle } from "./providerLabel";
import { TablePagination, useClientPagination } from "./TablePagination";
import { usageTable } from "./usageTable";
import {
  findUsageSessionMeta,
  getUsageSessionPath,
  type ActiveUsageSession,
} from "./sessionStats";
import type { SessionMeta } from "@/types";

interface Props {
  sessions: ActiveUsageSession[];
  isLoading: boolean;
  error: string | null;
  onReload: () => void;
  filterKey: string;
}

function SessionRow({
  session,
  metadata,
  metadataLoading,
}: {
  session: ActiveUsageSession;
  metadata?: SessionMeta;
  metadataLoading: boolean;
}) {
  const { t } = useTranslation();
  const [expanded, setExpanded] = useState(false);
  const [opening, setOpening] = useState(false);
  const detailId = useId();
  const path = getUsageSessionPath(metadata);
  const title =
    metadata?.title ||
    metadata?.summary ||
    session.sessionId ||
    t("usage.sessions.unidentified");
  const openFolder = async () => {
    if (!path || opening) return;
    setOpening(true);
    try {
      if (!(await sessionsApi.revealPath(path)))
        throw new Error("Path was not opened");
    } catch {
      toast.error(t("usage.sessions.openFailed"));
    } finally {
      setOpening(false);
    }
  };
  return (
    <li className="border-b border-border last:border-b-0">
      <div className="flex items-center gap-2 px-4 py-2">
        <button
          type="button"
          aria-expanded={expanded}
          aria-controls={detailId}
          className="flex min-w-0 flex-1 items-center gap-3 rounded-control py-1 text-start focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          onClick={() => setExpanded((value) => !value)}
        >
          <ChevronDown
            aria-hidden="true"
            className={cn(
              "h-4 w-4 shrink-0 text-fg-3 transition-transform",
              !expanded && "-rotate-90",
            )}
          />
          {isKnownAppId(session.appType) && (
            <AppGlyph app={session.appType} size={18} />
          )}
          <span className="flex min-w-0 flex-1 flex-col gap-1">
            <span
              className="truncate text-body font-medium text-fg-1"
              title={title}
            >
              {title}
            </span>
            <span className="truncate text-caption text-fg-3" title={path}>
              {appShortName(session.appType)} ·{" "}
              {t("usage.sessions.requestCount", {
                count: session.requestCount,
              })}{" "}
              · {t("usage.sessions.modelCount", { count: session.modelCount })}
              {path && <span> · {path}</span>}
            </span>
          </span>
          <span className="inline-flex shrink-0 items-center gap-1.5 text-caption text-fg-2">
            <span
              aria-hidden="true"
              className="h-1.5 w-1.5 rounded-full bg-success-text"
            />
            {t("usage.sessions.activeRequests", { count: session.activeCount })}
          </span>
        </button>
        <Button
          type="button"
          variant="quiet"
          size="icon"
          className="shrink-0"
          aria-label={t("usage.sessions.openFolder")}
          title={
            metadataLoading
              ? t("usage.sessions.locating")
              : path || t("usage.sessions.noPath")
          }
          disabled={!path || opening}
          onClick={() => void openFolder()}
        >
          {opening || metadataLoading ? (
            <Loader2 aria-hidden="true" className="h-4 w-4 animate-spin" />
          ) : (
            <FolderOpen aria-hidden="true" className="h-4 w-4" />
          )}
        </Button>
      </div>
      {expanded && (
        <div id={detailId} className="border-t border-border bg-subtle/30">
          <dl className="flex flex-wrap gap-x-6 gap-y-2 px-4 py-3 text-caption">
            <div className="min-w-0">
              <dt className="text-fg-3">{t("usage.sessions.sessionId")}</dt>
              <dd className="m-0 break-all font-mono text-fg-2">
                {session.sessionId || t("usage.sessions.unidentified")}
              </dd>
            </div>
            {path && (
              <div className="min-w-0">
                <dt className="text-fg-3">{t("usage.sessions.directory")}</dt>
                <dd className="m-0 break-all text-fg-2">{path}</dd>
              </div>
            )}
          </dl>
          <div
            role="region"
            aria-label={t("usage.sessions.requests")}
            tabIndex={0}
            className="h-[240px] w-full overflow-auto overscroll-contain focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-inset focus-visible:ring-ring"
          >
            <table
              className={cn(usageTable.table, "min-w-[680px]")}
              aria-label={t("usage.sessions.requests")}
            >
              <thead className="sticky top-0 z-[1]">
                <tr className={usageTable.headRow}>
                  {[
                    "model",
                    "provider",
                    "statusColumn",
                    "started",
                    "replica",
                    "http",
                  ].map((column) => (
                    <th key={column} scope="col" className={usageTable.th}>
                      {t("usage.upstream.columns." + column)}
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {session.requests.map((request) => {
                  const provider = getRequestProviderLabel(request, t);
                  return (
                    <tr key={request.id} className={usageTable.row}>
                      <td className={cn(usageTable.td, usageTable.mono)}>
                        {request.model}
                      </td>
                      <td
                        className={usageTable.td}
                        title={usageProviderTitle(provider)}
                      >
                        {provider.label}
                      </td>
                      <td className={usageTable.td}>
                        {t("usage.upstream.status." + request.status)}
                      </td>
                      <td
                        className={usageTable.td}
                        title={formatLogFullTime(request.startedAt / 1000)}
                      >
                        {formatLogTime(request.startedAt / 1000)}
                      </td>
                      <td className={usageTable.td}>
                        {request.replicaIndex}/{request.replicaCount}
                      </td>
                      <td className={usageTable.td}>
                        {request.statusCode ?? "—"}
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        </div>
      )}
    </li>
  );
}

export function SessionStatsTable({
  sessions,
  isLoading,
  error,
  onReload,
  filterKey,
}: Props) {
  const { t } = useTranslation();
  // Only scan disk while viewing live sessions; transport events can arrive many times per second.
  const metadata = useQuery({
    queryKey: ["sessions"],
    queryFn: () => sessionsApi.list(),
    enabled: sessions.length > 0,
    staleTime: 30_000,
    refetchInterval: sessions.length > 0 ? 30_000 : false,
  });
  const pagination = useClientPagination(sessions, filterKey);
  const reload = () => {
    onReload();
    if (sessions.length) void metadata.refetch();
  };
  return (
    <div className="flex h-full min-h-0 flex-col overflow-hidden">
      <div className="flex shrink-0 items-center gap-3 border-b border-border px-4 py-3">
        <div className="min-w-0 flex-1">
          <h2 className="m-0 text-body font-medium text-fg-1">
            {t("usage.sessions.title")} ({sessions.length})
          </h2>
          <p className="m-0 mt-1 text-caption text-fg-3">
            {t("usage.sessions.help")}
          </p>
        </div>
        <Button
          type="button"
          variant="quiet"
          size="compact"
          aria-label={t("usage.sessions.refresh")}
          onClick={reload}
        >
          <RefreshCw className="h-3.5 w-3.5" />
        </Button>
      </div>
      {(error || metadata.isError) && (
        <p
          role="alert"
          className="m-0 shrink-0 border-b border-border px-4 py-2 text-caption text-danger-text"
        >
          {t(
            error
              ? "usage.upstream.loadFailed"
              : "usage.sessions.metadataFailed",
          )}
        </p>
      )}
      {isLoading && !sessions.length ? (
        <div
          role="status"
          className="flex items-center justify-center gap-2 py-10 text-body text-fg-3"
        >
          <Loader2 className="h-4 w-4 animate-spin" />
          {t("usage.upstream.loading")}
        </div>
      ) : sessions.length === 0 ? (
        <p className={cn("m-0 px-4", usageTable.empty)}>
          {t("usage.sessions.empty")}
        </p>
      ) : (
        <ul
          className="m-0 min-h-0 flex-1 list-none overflow-y-auto overscroll-contain p-0"
          aria-label={t("usage.sessions.title")}
        >
          {pagination.pageRows.map((session) => (
            <SessionRow
              key={session.key}
              session={session}
              metadata={findUsageSessionMeta(session, metadata.data ?? [])}
              metadataLoading={metadata.isFetching}
            />
          ))}
        </ul>
      )}
      <div className="shrink-0">
        <TablePagination
          page={pagination.page}
          totalPages={pagination.totalPages}
          total={pagination.total}
          onPageChange={pagination.setPage}
        />
      </div>
    </div>
  );
}
