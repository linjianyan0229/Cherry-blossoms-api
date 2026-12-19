import { useQuery, type UseQueryResult } from "@tanstack/react-query";
import { providersApi } from "@/lib/api/providers";
import type { AppId } from "@/lib/api/types";
import type { ApiKeyPoolUsage } from "@/types";

export const apiKeyPoolUsageKeys = {
  all: ["api-key-pool-usage"] as const,
  provider: (providerId: string, appId: AppId) =>
    [...apiKeyPoolUsageKeys.all, appId, providerId] as const,
};

export const useApiKeyPoolUsageQuery = (
  providerId: string,
  appId: AppId,
  {
    enabled,
    autoQueryInterval,
  }: { enabled: boolean; autoQueryInterval: number },
): UseQueryResult<ApiKeyPoolUsage[]> => {
  const intervalMs =
    autoQueryInterval > 0 ? Math.max(autoQueryInterval, 1) * 60 * 1000 : 0;

  return useQuery<ApiKeyPoolUsage[]>({
    queryKey: apiKeyPoolUsageKeys.provider(providerId, appId),
    queryFn: () => providersApi.queryApiKeyPoolUsage(providerId, appId),
    enabled: enabled && Boolean(providerId),
    staleTime: intervalMs || 5 * 60 * 1000,
    gcTime: 10 * 60 * 1000,
    // Account-only templates are polled by the ordinary usage query instead.
    refetchInterval: (query) =>
      query.state.data?.[0]?.perKeySupported === false
        ? false
        : intervalMs || false,
    refetchIntervalInBackground: true,
    refetchOnWindowFocus: false,
    retry: 1,
    retryDelay: 1500,
  });
};
