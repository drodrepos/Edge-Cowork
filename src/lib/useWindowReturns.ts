import { useEffect, useState } from "react";

/** Counts the times the window has been returned to: what changed in
    another program is looked at again then. */
export function useWindowReturns(): number {
  const [returns, setReturns] = useState(0);
  useEffect(() => {
    const returned = () => setReturns((n) => n + 1);
    window.addEventListener("focus", returned);
    return () => window.removeEventListener("focus", returned);
  }, []);
  return returns;
}
