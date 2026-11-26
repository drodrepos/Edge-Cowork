import { progressShare, progressText } from "@/lib/updateText";

export function Progress({ done, total }: { done: number; total: number | null }) {
  const share = progressShare(done, total);
  return (
    <div className="ec-upd__progress">
      <div
        className="ec-upd__track"
        role="progressbar"
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={total ? Math.round(share * 100) : undefined}
      >
        <div className="ec-upd__fill" style={{ width: `${share * 100}%` }} />
      </div>
      <span className="ec-upd__count">{progressText(done, total)}</span>
    </div>
  );
}
