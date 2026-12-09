import { invoke } from "@tauri-apps/api/core";
import sites from "@/config/communitySites.json";
import type { NetworkErrorKind } from "./connectivity-check";

export const COMMUNITY_SITES = sites;

export interface CommunitySiteCheck {
  siteId: string;
  latencyMs: number | null;
  httpStatus: number | null;
  errorKind: NetworkErrorKind | null;
  checkedAt: number;
}

export const communitySitesApi = {
  check(siteId: string): Promise<CommunitySiteCheck> {
    return invoke("check_community_site", { siteId });
  },
};
