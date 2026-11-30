import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useUpstreamRequestLogs } from "@/hooks/useUpstreamRequestLogs";
import type { UpstreamRequestLogSnapshot } from "@/types/usage";

const mocks = vi.hoisted(() => ({
  listen: vi.fn(),
  getLogs: vi.fn(),
  off: vi.fn(),
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: mocks.listen }));
vi.mock("@/lib/api/usage", () => ({
  usageApi: { getUpstreamRequestLogs: mocks.getLogs },
}));

const snapshot = (revision: number): UpstreamRequestLogSnapshot => ({
  revision,
  capacity: 1000,
  logs: [],
});
const deferred = <T,>() => {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
};

describe("useUpstreamRequestLogs", () => {
  let notify: () => void;
  beforeEach(() => {
    mocks.listen.mockReset().mockImplementation(async (_name, handler) => {
      notify = handler;
      return mocks.off;
    });
    mocks.getLogs.mockReset().mockResolvedValue(snapshot(1));
    mocks.off.mockReset();
  });
  afterEach(cleanup);

  it("loads only after subscription registration and catches events during the first snapshot", async () => {
    const registration = deferred<() => void>();
    const initial = deferred<UpstreamRequestLogSnapshot>();
    mocks.listen.mockImplementation((_name, handler) => {
      notify = handler;
      return registration.promise;
    });
    mocks.getLogs
      .mockReturnValueOnce(initial.promise)
      .mockResolvedValue(snapshot(2));
    const { result } = renderHook(() => useUpstreamRequestLogs());
    expect(mocks.getLogs).not.toHaveBeenCalled();
    await act(async () => registration.resolve(mocks.off));
    expect(mocks.listen).toHaveBeenCalledWith(
      "upstream-request-log-updated",
      expect.any(Function),
    );
    expect(mocks.getLogs).toHaveBeenCalledTimes(1);
    act(() => notify());
    await act(async () => initial.resolve(snapshot(1)));
    await waitFor(() => expect(result.current.snapshot.revision).toBe(2));
    expect(mocks.getLogs).toHaveBeenCalledTimes(2);
  });

  it("does not regress to a late snapshot with an older revision", async () => {
    const { result } = renderHook(() => useUpstreamRequestLogs());
    await waitFor(() => expect(result.current.snapshot.revision).toBe(1));
    mocks.getLogs.mockResolvedValue(snapshot(0));
    await act(async () => notify());
    expect(result.current.snapshot.revision).toBe(1);
  });

  it("coalesces notifications during a query and reads a fresh snapshot afterward", async () => {
    const initial = deferred<UpstreamRequestLogSnapshot>();
    mocks.getLogs
      .mockReturnValueOnce(initial.promise)
      .mockResolvedValue(snapshot(4));
    const { result } = renderHook(() => useUpstreamRequestLogs());
    await waitFor(() => expect(mocks.getLogs).toHaveBeenCalledTimes(1));
    act(() => {
      for (let index = 0; index < 10; index++) notify();
    });
    expect(mocks.getLogs).toHaveBeenCalledTimes(1);
    await act(async () => initial.resolve(snapshot(1)));
    await waitFor(() => expect(result.current.snapshot.revision).toBe(4));
    expect(mocks.getLogs).toHaveBeenCalledTimes(2);
  });

  it("retries failed registration before querying", async () => {
    mocks.listen.mockRejectedValueOnce(new Error("subscription failed"));
    const { result } = renderHook(() => useUpstreamRequestLogs());
    await waitFor(() =>
      expect(result.current.error).toBe("Error: subscription failed"),
    );
    expect(mocks.getLogs).not.toHaveBeenCalled();
    await act(async () => result.current.reload());
    await waitFor(() => expect(result.current.snapshot.revision).toBe(1));
    expect(result.current.error).toBeNull();
    expect(mocks.listen).toHaveBeenCalledTimes(2);
  });

  it("coalesces manual retries and cleans a pending retry subscription on unmount", async () => {
    const registration = deferred<() => void>();
    mocks.listen
      .mockRejectedValueOnce(new Error("subscription failed"))
      .mockReturnValueOnce(registration.promise);
    const { result, unmount } = renderHook(() => useUpstreamRequestLogs());
    await waitFor(() =>
      expect(result.current.error).toBe("Error: subscription failed"),
    );
    act(() => {
      for (let index = 0; index < 10; index++) result.current.reload();
    });
    expect(mocks.listen).toHaveBeenCalledTimes(2);
    expect(mocks.getLogs).not.toHaveBeenCalled();
    unmount();
    await act(async () => registration.resolve(mocks.off));
    expect(mocks.off).toHaveBeenCalledTimes(1);
    expect(mocks.getLogs).not.toHaveBeenCalled();
  });

  it("preserves the last snapshot on a query error and recovers on the next event", async () => {
    const { result } = renderHook(() => useUpstreamRequestLogs());
    await waitFor(() => expect(result.current.snapshot.revision).toBe(1));
    mocks.getLogs.mockRejectedValueOnce(new Error("offline"));
    await act(async () => notify());
    expect(result.current.error).toBe("Error: offline");
    expect(result.current.snapshot.revision).toBe(1);
    mocks.getLogs.mockResolvedValue(snapshot(3));
    await act(async () => notify());
    expect(result.current.snapshot.revision).toBe(3);
    expect(result.current.error).toBeNull();
  });

  it("unsubscribes and ignores a query result after unmount", async () => {
    const initial = deferred<UpstreamRequestLogSnapshot>();
    mocks.getLogs.mockReturnValue(initial.promise);
    const { unmount } = renderHook(() => useUpstreamRequestLogs());
    await waitFor(() => expect(mocks.getLogs).toHaveBeenCalledTimes(1));
    unmount();
    expect(mocks.off).toHaveBeenCalledTimes(1);
    await act(async () => {
      notify();
      initial.resolve(snapshot(9));
    });
    expect(mocks.getLogs).toHaveBeenCalledTimes(1);
  });

  it("cleans a subscription whose registration finishes after unmount", async () => {
    const registration = deferred<() => void>();
    mocks.listen.mockReturnValue(registration.promise);
    const { unmount } = renderHook(() => useUpstreamRequestLogs());
    unmount();
    await act(async () => registration.resolve(mocks.off));
    expect(mocks.off).toHaveBeenCalledTimes(1);
    expect(mocks.getLogs).not.toHaveBeenCalled();
  });
});
