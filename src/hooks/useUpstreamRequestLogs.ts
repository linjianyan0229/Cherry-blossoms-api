import { useCallback, useEffect, useRef, useState } from "react";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { usageApi } from "@/lib/api/usage";
import type { UpstreamRequestLogSnapshot } from "@/types/usage";

const EMPTY_SNAPSHOT: UpstreamRequestLogSnapshot = {
  revision: 0,
  capacity: 1000,
  logs: [],
};

/** Subscribe before loading so the first request cannot fall between both. */
export function useUpstreamRequestLogs() {
  const [snapshot, setSnapshot] = useState(EMPTY_SNAPSHOT);
  const [isLoading, setIsLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const refreshRef = useRef<() => void>(() => {});
  const reload = useCallback(() => refreshRef.current(), []);

  useEffect(() => {
    let disposed = false;
    let subscribed = false;
    let dirty = true;
    let loading = false;
    let registering = false;
    let unlisten: UnlistenFn | undefined;

    const drain = async () => {
      if (!subscribed || loading || disposed) return;
      loading = true;
      try {
        while (dirty && !disposed) {
          dirty = false;
          try {
            const next = await usageApi.getUpstreamRequestLogs();
            if (disposed) return;
            setSnapshot((current) =>
              next.revision >= current.revision ? next : current,
            );
            setError(null);
          } catch (failure) {
            if (!disposed) setError(String(failure));
          } finally {
            if (!disposed) setIsLoading(false);
          }
        }
      } finally {
        loading = false;
      }
    };

    const refresh = () => {
      dirty = true;
      void drain();
    };
    const subscribe = async () => {
      if (registering || disposed) return;
      registering = true;
      try {
        const off = await listen("upstream-request-log-updated", refresh);
        if (disposed) {
          off();
          return;
        }
        unlisten = off;
        subscribed = true;
        refresh();
      } catch (failure) {
        if (!disposed) {
          setError(String(failure));
          setIsLoading(false);
        }
      } finally {
        registering = false;
      }
    };
    refreshRef.current = () => {
      if (subscribed) refresh();
      else void subscribe();
    };
    void subscribe();

    return () => {
      disposed = true;
      unlisten?.();
      refreshRef.current = () => {};
    };
  }, []);

  return { snapshot, isLoading, error, reload };
}
