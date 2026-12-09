import { useIsFetching, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import {
  Activity,
  ExternalLink,
  HeartHandshake,
  Loader2,
  RefreshCw,
} from "lucide-react";
import { AppPageHeader } from "@/components/shell/AppPageHeader";
import { Button } from "@/components/ui/button";
import { communitySitesApi, COMMUNITY_SITES } from "@/lib/api/communitySites";
import { settingsApi } from "@/lib/api/settings";
import { toast } from "@/lib/toast";
import { cn } from "@/lib/utils";

const CHECK_KEY = ["community-site-checks"] as const;

export function CommunitySitesPage() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const checking = useIsFetching({ queryKey: CHECK_KEY }) > 0;

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <AppPageHeader
        icon={<HeartHandshake className="h-5 w-5" strokeWidth={1.5} />}
        title={t("communitySites.title")}
        actions={
          <Button
            variant="solid"
            size="regular"
            disabled={checking}
            onClick={() =>
              void client.refetchQueries(
                { queryKey: CHECK_KEY, type: "active" },
                { cancelRefetch: false },
              )
            }
          >
            {checking ? (
              <Loader2 className="h-4 w-4 animate-spin" />
            ) : (
              <RefreshCw className="h-4 w-4" />
            )}
            {t(
              checking ? "communitySites.checking" : "communitySites.checkAll",
            )}
          </Button>
        }
      />
      <div
        id="main-content"
        className="min-h-0 flex-1 overflow-y-auto scroll-stable px-6 pb-8 pt-5"
      >
        <div className="mb-5 flex items-start gap-3 rounded-panel border border-border bg-subtle px-4 py-3">
          <Activity
            aria-hidden="true"
            className="mt-0.5 h-4 w-4 shrink-0 text-fg-2"
          />
          <div className="space-y-1">
            <p className="m-0 text-body text-fg-1">
              {t("communitySites.description")}
            </p>
            <p className="m-0 text-caption text-fg-3">
              {t("communitySites.measurement")}
            </p>
          </div>
        </div>
        <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
          {COMMUNITY_SITES.map((site) => (
            <SiteCard key={site.id} site={site} />
          ))}
        </div>
      </div>
    </div>
  );
}

function SiteCard({ site }: { site: (typeof COMMUNITY_SITES)[number] }) {
  const { t, i18n } = useTranslation();
  const { data, isFetching, isError, refetch } = useQuery({
    queryKey: [...CHECK_KEY, site.id],
    queryFn: () => communitySitesApi.check(site.id),
    staleTime: 60_000,
    retry: false,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  });
  const status = data?.httpStatus;
  const state = isFetching
    ? "checking"
    : isError
      ? "checkFailed"
      : !data
        ? "pending"
        : data.errorKind || status == null
          ? "unreachable"
          : status >= 200 && status < 400
            ? "available"
            : [401, 403, 429, 451].includes(status)
              ? "restricted"
              : status >= 500
                ? "serverError"
                : "httpError";
  const showResult = !isError && data != null;
  const checkedAt = data
    ? new Date(data.checkedAt).toLocaleTimeString(
        i18n.resolvedLanguage || i18n.language,
        { hour: "2-digit", minute: "2-digit", second: "2-digit" },
      )
    : null;

  return (
    <article
      aria-label={site.name}
      className="flex min-w-0 flex-col rounded-panel border border-border bg-surface"
    >
      <div className="flex items-center justify-between gap-3 px-5 pb-3 pt-4">
        <h2 className="m-0 text-section text-fg-1">{site.name}</h2>
        <span
          role="status"
          className={cn(
            "inline-flex shrink-0 items-center gap-1.5 rounded-full px-2.5 py-1 text-caption",
            state === "available"
              ? "bg-success-soft text-success-text"
              : [
                    "unreachable",
                    "checkFailed",
                    "serverError",
                    "httpError",
                  ].includes(state)
                ? "bg-danger-soft text-danger-text"
                : "bg-subtle text-fg-2",
          )}
        >
          {isFetching ? (
            <Loader2 aria-hidden="true" className="h-3 w-3 animate-spin" />
          ) : (
            <span
              aria-hidden="true"
              className="h-1.5 w-1.5 rounded-full bg-current"
            />
          )}
          {t(`communitySites.states.${state}`)}
        </span>
      </div>
      <dl className="m-0 grid flex-1 grid-cols-[auto_minmax(0,1fr)] content-start gap-x-3 gap-y-3 px-5 pb-4 text-body">
        <dt className="text-fg-3">{t("communitySites.address")}</dt>
        <dd className="m-0 min-w-0">
          <a
            href={site.url}
            target="_blank"
            rel="noopener noreferrer"
            className="break-all text-fg-2 underline decoration-border-strong underline-offset-4 hover:text-action-text"
            onClick={(event) => {
              event.preventDefault();
              void settingsApi
                .openExternal(site.url)
                .catch(() => toast.error(t("communitySites.openFailed")));
            }}
          >
            {site.url}
            <ExternalLink aria-hidden="true" className="ms-1 inline h-3 w-3" />
          </a>
        </dd>
        <dt className="text-fg-3">{t("communitySites.requirement")}</dt>
        <dd className="m-0 text-fg-1">
          {t(`communitySites.requirements.${site.requirement}`)}
        </dd>
        <dt className="text-fg-3">{t("communitySites.responseTime")}</dt>
        <dd className="m-0 flex flex-wrap items-center gap-x-3 gap-y-1 text-fg-1">
          <span className="tabular-nums">
            {showResult && data.latencyMs != null
              ? `${data.latencyMs} ms`
              : "—"}
          </span>
          {showResult && status != null && (
            <span className="text-caption text-fg-3">HTTP {status}</span>
          )}
          {showResult && data.errorKind && (
            <span className="text-caption text-danger-text">
              {t(`communitySites.errors.${data.errorKind}`)}
            </span>
          )}
        </dd>
      </dl>
      <div className="flex items-center justify-between gap-3 border-t border-border px-5 py-2.5">
        <span className="text-caption text-fg-3">
          {checkedAt
            ? t("communitySites.checkedAt", { time: checkedAt })
            : t("communitySites.notChecked")}
        </span>
        <Button
          variant="quiet"
          size="compact"
          disabled={isFetching}
          aria-label={t("communitySites.checkSite", { name: site.name })}
          onClick={() => void refetch({ cancelRefetch: false })}
        >
          <RefreshCw aria-hidden="true" className="h-3.5 w-3.5" />
          {t("communitySites.recheck")}
        </Button>
      </div>
    </article>
  );
}
