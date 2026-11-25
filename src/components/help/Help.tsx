import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ComponentProps,
} from "react";
import { ChevronLeft, ChevronRight } from "lucide-react";
import ReactMarkdown, { type ExtraProps } from "react-markdown";
import remarkGfm from "remark-gfm";
import { DOCS, DOC_FILES } from "./docs";
import { linkKind, startTrail, step, visit } from "./trail";
import "./Help.css";

function Link({
  node: _,
  href = "",
  children,
  onOpen,
}: ComponentProps<"a"> & ExtraProps & { onOpen: (doc: number) => void }) {
  const kind = linkKind(href, children, DOC_FILES);
  if (kind === "web") {
    return (
      <a href={href} title={href}>
        {children}
      </a>
    );
  }
  if (kind === "plain") return <span>{children}</span>;
  return (
    <a
      className="ec-help__link"
      role="link"
      tabIndex={0}
      onClick={() => onOpen(kind.doc)}
      onKeyDown={(e) => {
        if (e.key === "Enter") onOpen(kind.doc);
      }}
    >
      {children}
    </a>
  );
}

function HistoryButton({
  back,
  target,
  onClick,
}: {
  back: boolean;
  target: number | undefined;
  onClick: () => void;
}) {
  const Chevron = back ? ChevronLeft : ChevronRight;
  const label =
    target === undefined
      ? back
        ? "Back"
        : "Forward"
      : `${back ? "Back to" : "Forward to"} ${DOCS[target].title}`;
  return (
    <span
      className="ec-help__tip"
      data-tip={target === undefined ? undefined : label}
    >
      <button
        className="ec-icon-btn"
        aria-label={label}
        disabled={target === undefined}
        onClick={onClick}
      >
        <Chevron size={16} strokeWidth={1.5} absoluteStrokeWidth />
      </button>
    </span>
  );
}

export function Help() {
  const [trail, setTrail] = useState(startTrail);
  const pane = useRef<HTMLDivElement>(null);
  const { doc, top } = trail.visits[trail.at];
  const before = trail.visits[trail.at - 1]?.doc;
  const after = trail.visits[trail.at + 1]?.doc;

  const scrolled = () => pane.current?.scrollTop ?? 0;
  const open = (next: number) => {
    if (next === doc) pane.current?.scrollTo(0, 0);
    else setTrail((t) => visit(t, next, scrolled()));
  };
  const go = (by: -1 | 1) => setTrail((t) => step(t, by, scrolled()));

  useLayoutEffect(() => {
    if (!pane.current) return;
    pane.current.scrollTop = top;
    pane.current.focus();
  }, [trail, top]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!e.metaKey || e.ctrlKey || e.altKey || e.shiftKey) return;
      if (e.key !== "[" && e.key !== "]") return;
      e.preventDefault();
      go(e.key === "[" ? -1 : 1);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  return (
    <div className="ec-help">
      <nav className="ec-help__nav" aria-label="Help topics">
        {DOCS.map((d, i) => (
          <button
            key={d.file}
            className={`ec-help__navitem${i === doc ? " is-active" : ""}`}
            aria-current={i === doc ? "page" : undefined}
            onClick={() => open(i)}
          >
            {d.title}
          </button>
        ))}
      </nav>
      <div className="ec-help__pane" ref={pane} tabIndex={-1}>
        <div className="ec-help__history">
          <HistoryButton back target={before} onClick={() => go(-1)} />
          <HistoryButton back={false} target={after} onClick={() => go(1)} />
        </div>
        <article className="ec-help__article ec-prose selectable">
          <ReactMarkdown
            remarkPlugins={[remarkGfm]}
            components={{ a: (props) => <Link {...props} onOpen={open} /> }}
            skipHtml
          >
            {DOCS[doc].text}
          </ReactMarkdown>
        </article>
      </div>
    </div>
  );
}
