import { useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { Loader2, RefreshCw } from "lucide-react";
import { Button } from "@/components/ui/button";
import { AppGlyph } from "@/components/shell/AppGlyph";
import type { AppId } from "@/lib/api/types";
import type {
  UpstreamRequestLog,
  UpstreamRequestLogSnapshot,
  UpstreamRequestStatus,
} from "@/types/usage";
import { cn } from "@/lib/utils";
import {
  appShortName,
  formatLogFullTime,
  formatLogTime,
  isKnownAppId,
} from "./RequestLogTable";
import { TablePagination, useClientPagination } from "./TablePagination";
import { usageTable } from "./usageTable";
import { getRequestProviderLabel, usageProviderTitle } from "./providerLabel";

const STATUSES: UpstreamRequestStatus[] = [
  "sending",
  "receiving",
  "success",
  "failed",
  "cancelled",
];

export function isActiveUpstreamRequest(log: UpstreamRequestLog) {
  return log.status === "sending" || log.status === "receiving";
}

export function filterUpstreamRequestLogs(
  logs: readonly UpstreamRequestLog[],
  filters: {
    appType?: string;
    providerName?: string;
    model?: string;
    status?: UpstreamRequestStatus;
  },
) {
  return logs.filter((log) => {
    const appType = log.appType === "claude-desktop" ? "claude" : log.appType;
    return (
      (!filters.appType ||
        filters.appType === "all" ||
        appType === filters.appType) &&
      (!filters.providerName || log.providerName === filters.providerName) &&
      (!filters.model || log.model === filters.model) &&
      (!filters.status || log.status === filters.status)
    );
  });
}

export function formatTransportBytes(bytes: number) {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}

interface Props {
  snapshot: UpstreamRequestLogSnapshot;
  isLoading: boolean;
  error: string | null;
  onReload: () => void;
  appType?: string;
  providerName?: string;
  model?: string;
}

export function UpstreamRequestLogTable({
  snapshot,
  isLoading,
  error,
  onReload,
  appType,
  providerName,
  model,
}: Props) {
  const { t } = useTranslation();
  const [status, setStatus] = useState<UpstreamRequestStatus | undefined>();
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [now, setNow] = useState(Date.now);
  const rows = useMemo(
    () =>
      filterUpstreamRequestLogs(snapshot.logs, {
        appType,
        providerName,
        model,
        status,
      }),
    [snapshot.logs, appType, providerName, model, status],
  );
  const activeCount = rows.filter(isActiveUpstreamRequest).length;
  const detail = snapshot.logs.find((log) => log.id === selectedId);
  const detailProviderLabel = detail && getRequestProviderLabel(detail, t);
  const pagination = useClientPagination(
    rows,
    JSON.stringify([appType, providerName, model, status]),
  );

  useEffect(() => {
    if (!activeCount) return;
    setNow(Date.now());
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [activeCount]);

  return (
    <div>
      <div className="flex flex-wrap items-center gap-3 border-b border-border px-4 py-3">
        <p className="m-0 min-w-[200px] flex-1 text-caption text-fg-3">
          {t("usage.upstream.help", { capacity: snapshot.capacity })}
        </p>
        <span className="text-caption tabular-nums text-fg-2" role="status">
          {t("usage.upstream.active", { count: activeCount })}
        </span>
        <select
          aria-label={t("usage.upstream.statusFilter")}
          value={status ?? "all"}
          onChange={(event) =>
            setStatus(
              event.target.value === "all"
                ? undefined
                : (event.target.value as UpstreamRequestStatus),
            )
          }
          className="h-7 rounded-control border border-border bg-surface px-2 text-caption text-fg-2"
        >
          <option value="all">{t("usage.upstream.allStatuses")}</option>
          {STATUSES.map((value) => (
            <option key={value} value={value}>
              {t(`usage.upstream.status.${value}`)}
            </option>
          ))}
        </select>
        <Button
          type="button"
          variant="quiet"
          size="compact"
          aria-label={t("usage.upstream.refresh")}
          onClick={onReload}
        >
          <RefreshCw className="h-3.5 w-3.5" />
        </Button>
      </div>
      {error && (
        <p
          role="alert"
          className="m-0 border-b border-border px-4 py-2 text-caption text-danger-text"
        >
          {t("usage.upstream.loadFailed")}
        </p>
      )}
      {isLoading && !snapshot.logs.length ? (
        <div
          className="flex items-center justify-center gap-2 py-10 text-body text-fg-3"
          role="status"
        >
          <Loader2 className="h-4 w-4 animate-spin" />
          {t("usage.upstream.loading")}
        </div>
      ) : rows.length === 0 ? (
        <p className={cn("m-0 px-4", usageTable.empty)}>
          {t(
            snapshot.logs.length
              ? "usage.upstream.noMatches"
              : "usage.upstream.empty",
          )}
        </p>
      ) : (
        <>
          <div className={usageTable.scroller}>
            <table
              className={cn(usageTable.table, "min-w-[1160px]")}
              aria-label={t("usage.upstream.title")}
            >
              <thead>
                <tr className={usageTable.headRow}>
                  {[
                    "started",
                    "app",
                    "provider",
                    "model",
                    "statusColumn",
                    "replica",
                    "http",
                    "elapsed",
                    "requestBytes",
                    "responseBytes",
                    "details",
                  ].map((column) => (
                    <th key={column} scope="col" className={usageTable.th}>
                      {t(`usage.upstream.columns.${column}`)}
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {pagination.pageRows.map((log) => {
                  const active = isActiveUpstreamRequest(log);
                  const providerLabel = getRequestProviderLabel(log, t);
                  const elapsed = Math.max(
                    0,
                    (log.finishedAt ?? Math.max(now, log.updatedAt)) -
                      log.startedAt,
                  );
                  return (
                    <tr
                      key={log.id}
                      className={cn(usageTable.row, active && "bg-subtle/50")}
                    >
                      <td
                        className={usageTable.td}
                        title={formatLogFullTime(log.startedAt / 1000)}
                      >
                        {formatLogTime(log.startedAt / 1000)}
                      </td>
                      <td className={usageTable.td}>
                        <span className="inline-flex items-center gap-1.5">
                          {isKnownAppId(log.appType) && (
                            <AppGlyph app={log.appType as AppId} size={14} />
                          )}
                          {appShortName(log.appType)}
                        </span>
                      </td>
                      <td className={usageTable.td}>
                        <span
                          className="inline-block max-w-[180px] truncate align-middle"
                          title={usageProviderTitle(providerLabel)}
                        >
                          {providerLabel.shortLabel}
                        </span>
                      </td>
                      <td className={cn(usageTable.td, usageTable.mono)}>
                        <span
                          className="inline-block max-w-[180px] truncate align-middle"
                          title={log.model}
                        >
                          {log.model || "—"}
                        </span>
                      </td>
                      <td className={usageTable.td}>
                        <span
                          className={cn(
                            "inline-flex items-center gap-1 rounded-[4px] px-1.5 text-caption",
                            log.status === "failed"
                              ? "bg-danger-soft text-danger-text"
                              : log.status === "success"
                                ? "bg-success-soft text-success-text"
                                : "bg-subtle text-fg-2",
                          )}
                        >
                          {active && (
                            <Loader2
                              aria-hidden="true"
                              className="h-3 w-3 animate-spin"
                            />
                          )}
                          {t(`usage.upstream.status.${log.status}`)}
                        </span>
                        {log.selected && (
                          <span className="ms-1.5 text-caption text-success-text">
                            {t("usage.upstream.selected")}
                          </span>
                        )}
                      </td>
                      <td
                        className={cn(usageTable.td, usageTable.mono)}
                        title={`${log.requestGroupId}\n${log.batchId}`}
                      >
                        {log.replicaIndex}/{log.replicaCount}
                        <span className="ms-1.5 text-fg-3">
                          {log.batchId.slice(0, 8)}
                        </span>
                      </td>
                      <td className={usageTable.td}>{log.statusCode ?? "—"}</td>
                      <td className={usageTable.td}>
                        {(elapsed / 1000).toFixed(1)} s
                      </td>
                      <td
                        className={usageTable.td}
                        title={`${log.requestBytes} B`}
                      >
                        {formatTransportBytes(log.requestBytes)}
                      </td>
                      <td
                        className={usageTable.td}
                        title={`${log.responseBytes} B`}
                      >
                        {formatTransportBytes(log.responseBytes)}
                      </td>
                      <td className={usageTable.td}>
                        <button
                          type="button"
                          className="text-caption text-fg-2 hover:text-fg-1"
                          aria-label={t("usage.upstream.inspect", {
                            id: log.id,
                          })}
                          onClick={() =>
                            setSelectedId(selectedId === log.id ? null : log.id)
                          }
                        >
                          {t("usage.upstream.columns.details")}
                        </button>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
          <TablePagination {...pagination} onPageChange={pagination.setPage} />
        </>
      )}
      {detail && (
        <div
          className="grid gap-2 border-t border-border bg-subtle px-4 py-3 text-caption text-fg-2"
          aria-label={t("usage.upstream.detailTitle")}
        >
          <div className="flex items-center justify-between">
            <strong>{t("usage.upstream.detailTitle")}</strong>
            <button type="button" onClick={() => setSelectedId(null)}>
              {t("usage.upstream.closeDetails")}
            </button>
          </div>
          <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-1.5">
            {detailProviderLabel && (
              <>
                <dt>{t("usage.provider")}</dt>
                <dd
                  className="m-0 break-all"
                  title={usageProviderTitle(detailProviderLabel)}
                >
                  {detailProviderLabel.shortLabel}
                </dd>
              </>
            )}
            {[
              ["requestGroup", detail.requestGroupId],
              ["batch", detail.batchId],
              ["attempt", detail.id],
              ["target", detail.target],
              ["endpoint", `${detail.method} ${detail.endpoint}`],
              ["error", detail.error ?? "—"],
            ].map(([key, value]) => (
              <div key={key} className="contents">
                <dt>{t(`usage.upstream.detail.${key}`)}</dt>
                <dd className="m-0 break-all font-mono">{value}</dd>
              </div>
            ))}
          </dl>
        </div>
      )}
    </div>
  );
}
