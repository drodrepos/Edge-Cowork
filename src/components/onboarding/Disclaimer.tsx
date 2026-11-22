import { useEffect, useMemo, useRef, useState } from "react";
import { Button, Icon } from "@/components/ui/primitives";
import * as api from "@/ipc/commands";
import type { Disclaimer as DisclaimerText } from "@/ipc/types";
import { inlineParts, parseDisclaimer } from "@/lib/disclaimer";
import { useAppStore } from "@/stores/appStore";
import { POINT_ICONS } from "./pointIcons";
import "./onboarding.css";

export function Disclaimer({ disclaimer }: { disclaimer: DisclaimerText }) {
  const doc = useMemo(() => parseDisclaimer(disclaimer.text), [disclaimer.text]);
  const agree = useAppStore((s) => s.agreeToDisclaimer);
  const heading = useRef<HTMLHeadingElement>(null);
  const list = useRef<HTMLUListElement>(null);
  const [more, setMore] = useState(false);
  const [readToEnd, setReadToEnd] = useState(false);
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);

  useEffect(() => {
    heading.current?.focus();
    const el = list.current;
    if (!el) return;
    const check = () => {
      const left = el.scrollTop + el.clientHeight < el.scrollHeight - 2;
      setMore(left);
      if (!left) setReadToEnd(true);
    };
    check();
    el.addEventListener("scroll", check);
    window.addEventListener("resize", check);
    return () => {
      el.removeEventListener("scroll", check);
      window.removeEventListener("resize", check);
    };
  }, []);

  const onAgree = async () => {
    setBusy(true);
    setProblem(null);
    try {
      await agree();
    } catch (e) {
      setProblem(String(e));
      setBusy(false);
    }
  };

  return (
    <div className="ec-onb__backdrop is-opaque" data-tauri-drag-region>
      <section
        className="ec-onb ec-onb--disclaimer"
        role="dialog"
        aria-modal="true"
        aria-labelledby="ec-onb-title"
      >
        <header className="ec-onb__head">
          <h1
            id="ec-onb-title"
            ref={heading}
            tabIndex={-1}
            className="ec-onb__title"
          >
            {doc.title}
          </h1>
          <p className="ec-onb__intro">{doc.intro}</p>
        </header>
        <ul
          ref={list}
          tabIndex={0}
          aria-label="Disclaimer"
          className={`ec-onb__points${more ? " has-more" : ""}`}
        >
          {doc.points.map((point, i) => (
            <li key={point.lead} className="ec-onb__point">
              <span className="ec-onb__pointicon">
                {POINT_ICONS[i] ? <Icon as={POINT_ICONS[i]} size={16} /> : null}
              </span>
              <p>
                <strong>{point.lead}</strong>{" "}
                {inlineParts(point.text).map((part, n) =>
                  "href" in part ? (
                    <a key={n} className="ec-onb__link" href={part.href}>
                      {part.link}
                    </a>
                  ) : (
                    <span key={n}>{part.text}</span>
                  ),
                )}
              </p>
            </li>
          ))}
        </ul>
        <footer className="ec-onb__foot">
          {problem ? (
            <span className="ec-onb__hint" role="alert">
              {problem}
            </span>
          ) : readToEnd ? null : (
            <span className="ec-onb__hint">Scroll to the end to continue.</span>
          )}
          <span className="ec-onb__grow" />
          <Button variant="outline" onClick={() => void api.quitApp()}>
            Quit
          </Button>
          <Button
            variant="filled"
            disabled={!readToEnd || busy}
            onClick={() => void onAgree()}
          >
            I understand and agree
          </Button>
        </footer>
      </section>
    </div>
  );
}
