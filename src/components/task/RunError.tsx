import { X } from "lucide-react";
import { Icon } from "@/components/ui/primitives";

/**
 * Why a run stopped: a sentence for the user, then, from the first line
 * break on, the raw detail for debugging, out of the way until it is wanted.
 */
export function RunError({ message }: { message: string }) {
  const lineEnd = message.indexOf("\n");
  const sentence = lineEnd < 0 ? message : message.slice(0, lineEnd);
  const detail = lineEnd < 0 ? "" : message.slice(lineEnd + 1).trim();
  return (
    <div className="ec-task__error">
      <Icon as={X} size={14} />
      <div className="ec-task__error-body">
        <p className="selectable">{sentence}</p>
        {detail ? (
          <details>
            <summary>Details</summary>
            <pre className="selectable">{detail}</pre>
          </details>
        ) : null}
      </div>
    </div>
  );
}
