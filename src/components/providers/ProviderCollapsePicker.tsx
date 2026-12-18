import { useState } from "react";
import { ChevronsDownUp } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "@/components/ui/popover";
import type { AppId } from "@/lib/api";
import type { Provider } from "@/types";

export function useCollapsedProviders(appId: AppId) {
  const key = `cc-switch.collapsed-providers.${appId}`;
  const [collapsed, setCollapsed] = useState<Set<string>>(() => {
    try {
      const ids: unknown = JSON.parse(localStorage.getItem(key) ?? "[]");
      if (Array.isArray(ids))
        return new Set(ids.filter((id) => typeof id === "string"));
    } catch {
      // Ignore malformed preferences or unavailable storage.
    }
    return new Set();
  });

  function save(ids: Set<string>) {
    setCollapsed(ids);
    try {
      localStorage.setItem(key, JSON.stringify([...ids]));
    } catch {
      // Keep the current view usable even when storage is unavailable.
    }
  }
  return { collapsed, save };
}

interface ProviderCollapsePickerProps {
  providers: Provider[];
  compact: boolean;
  collapsed: ReadonlySet<string>;
  onSave: (ids: Set<string>) => void;
}

export function ProviderCollapsePicker({
  providers,
  compact,
  collapsed,
  onSave,
}: ProviderCollapsePickerProps) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const [draft, setDraft] = useState(new Set<string>());
  const title = t("provider.collapseProviders");

  return (
    <Popover
      open={open}
      onOpenChange={(next) => {
        if (next) setDraft(new Set(collapsed));
        setOpen(next);
      }}
    >
      <PopoverTrigger asChild>
        <Button
          type="button"
          size="compact"
          variant="quiet"
          className="shrink-0 px-2 text-caption text-fg-2"
          title={title}
          aria-label={title}
        >
          <ChevronsDownUp aria-hidden="true" className="h-4 w-4" />
          {!compact && title}
        </Button>
      </PopoverTrigger>
      <PopoverContent
        align="end"
        aria-label={title}
        className="w-80 rounded-panel bg-surface p-2"
      >
        <p className="px-2 py-1.5 text-caption text-fg-2">
          {t("provider.collapseHint")}
        </p>
        <div className="max-h-[min(45vh,360px)] overflow-y-auto">
          {providers.map(({ id, name, notes, websiteUrl }) => (
            <label
              key={id}
              className="flex cursor-pointer items-center gap-2 rounded-control px-2 py-1.5 hover:bg-subtle"
            >
              <Checkbox
                checked={draft.has(id)}
                onCheckedChange={(checked) => {
                  const next = new Set(draft);
                  if (checked) next.add(id);
                  else next.delete(id);
                  setDraft(next);
                }}
              />
              <span className="min-w-0">
                <span
                  className="block truncate text-body text-fg-1"
                  title={name}
                >
                  {name}
                </span>
                {(notes || websiteUrl) && (
                  <span className="block truncate text-caption text-fg-3">
                    {notes || websiteUrl}
                  </span>
                )}
              </span>
            </label>
          ))}
        </div>
        <div className="mt-2 flex items-center justify-end gap-2 border-t border-border pt-2">
          <Button
            type="button"
            size="compact"
            variant="quiet"
            className="me-auto"
            onClick={() => setDraft(new Set())}
          >
            {t("common.clear")}
          </Button>
          <Button
            type="button"
            size="compact"
            variant="quiet"
            onClick={() => setOpen(false)}
          >
            {t("common.cancel")}
          </Button>
          <Button
            type="button"
            size="compact"
            variant="solid"
            onClick={() => {
              onSave(
                new Set(
                  providers.filter((p) => draft.has(p.id)).map((p) => p.id),
                ),
              );
              setOpen(false);
            }}
          >
            {t("common.done")}
          </Button>
        </div>
      </PopoverContent>
    </Popover>
  );
}
