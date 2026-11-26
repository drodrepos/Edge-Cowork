import { CircleArrowDown } from "lucide-react";
import { Icon } from "@/components/ui/primitives";
import { useAppStore } from "@/stores/appStore";
import "./updates.css";

/** The sidebar's quiet line once a check has found an update; it opens Settings › Updates. */
export function UpdateLine({ onOpen }: { onOpen: () => void }) {
  const status = useAppStore((s) => s.updates?.status);
  if (!status || !("version" in status)) return null;
  const ready = status.kind === "ready" || status.kind === "installing";
  return (
    <button className="ec-upd__line" title="Open Settings › Updates" onClick={onOpen}>
      <Icon as={CircleArrowDown} size={16} />
      {ready ? `Update ready: ${status.version}` : `Update available: ${status.version}`}
    </button>
  );
}
