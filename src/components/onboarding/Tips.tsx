import { useEffect, useRef, useState, type ReactNode } from "react";
import * as Dialog from "@radix-ui/react-dialog";
import {
  BookOpen,
  Cloud,
  Folder,
  Globe,
  Layers,
  Monitor,
  Plus,
  RefreshCw,
  ShieldCheck,
  ShieldQuestion,
  User,
  type LucideIcon,
} from "lucide-react";
import { Button, Icon } from "@/components/ui/primitives";
import { SEARCH_OFF } from "@/components/task/searchChipState";
import "./onboarding.css";

export const SKIP_NOTICE =
  "You can open the tips again at any time from Help › Show Tips.";

/** How the tips ended: skipped part way, closed or finished, or by the
    last tip's button to Settings › Models. */
export type TipsEnd = "skip" | "close" | "settings";

/** The left button's meaning on tip `i`, which Escape shares. */
export function leftEnd(firstRun: boolean, i: number, count: number): TipsEnd {
  return firstRun && i < count - 1 ? "skip" : "close";
}

function Chip({ icon, label, mark, kind = "" }: { icon: LucideIcon; label: string; mark?: boolean; kind?: string }) {
  return (
    <span className={`ec-composer__chip ${kind}${mark ? " ec-onb__mark" : ""}`}>
      <Icon as={icon} size={14} />
      <span className="ec-composer__chip-label">{label}</span>
    </span>
  );
}

function Row({ icon, label, sub, end }: { icon: LucideIcon; label: string; sub: string; end?: ReactNode }) {
  return (
    <li className="ec-model">
      <div className="ec-model__static">
        <span className="ec-model__icon">
          <Icon as={icon} size={14} />
        </span>
        <span className="ec-model__text">
          <span className="ec-model__label">{label}</span>
          <span className="ec-model__sub">{sub}</span>
        </span>
      </div>
      {end}
    </li>
  );
}

const Bars = ({ n = 2 }: { n?: number }) => (
  <div className="ec-onb__bars">
    {Array.from({ length: n }, (_, k) => (
      <span key={k} className="ec-onb__bar" />
    ))}
  </div>
);

function Composer({ mark }: { mark: string[] }) {
  return (
    <div className="ec-onb__composer">
      <span className="ec-onb__placeholder">Describe a task…</span>
      <div className="ec-composer__footer">
        <Chip icon={Folder} label="Q3 Board Pack" kind="ec-composer__chip--folder" mark={mark.includes("folder")} />
        <Chip icon={ShieldCheck} label="Ask to make changes" mark={mark.includes("mode")} />
        <Chip icon={Monitor} label="Local 9B" mark={mark.includes("model")} />
        <Chip icon={Globe} label={SEARCH_OFF} mark={mark.includes("search")} />
      </div>
    </div>
  );
}

const ART: ReactNode[] = [
  <div className="ec-onb__win">
    <div className="ec-onb__win-side" />
    <div className="ec-onb__win-main">
      <div className="ec-onb__win-convo">
        <Bars n={3} />
        <Composer mark={["model", "search"]} />
      </div>
    </div>
  </div>,

  <div className="ec-onb__win">
    <div className="ec-onb__win-main">
      <div className="ec-onb__win-convo">
        <section className="ec-card ec-card--approval ec-onb__card">
          <header className="ec-card__head">
            <Icon as={ShieldQuestion} size={15} />
            <span className="ec-card__title">Edit board-summary.docx</span>
          </header>
          <div className="ec-card__actions">
            <span className="ec-btn ec-btn--ghost">Don't allow</span>
            <span className="ec-btn ec-btn--outline">Always allow</span>
            <span className="ec-btn ec-btn--filled">Allow</span>
          </div>
        </section>
        <Composer mark={["folder", "mode"]} />
      </div>
      <aside className="ec-onb__win-rail">
        <h3 className="ec-heading ec-rail__caption">Working folders</h3>
        <ul className="ec-rail__list">
          <li className="ec-rail__row">
            <span className="ec-rail__leaf">
              <Icon as={Folder} size={14} />
              <span className="ec-rail__name">Q3 Board Pack</span>
            </span>
          </li>
        </ul>
        <span className="ec-onb__grow" />
        <span className="ec-rail__link ec-onb__mark">Show file backups</span>
      </aside>
    </div>
  </div>,

  <div className="ec-onb__win">
    <div className="ec-onb__win-side ec-onb__sidebar">
      <div className="ec-sidebar__section">
        <h2 className="ec-heading">Projects</h2>
      </div>
      <div className="ec-session ec-session--project ec-onb__mark">
        <span className="ec-session__open">
          <Icon as={Layers} size={16} />
          <span className="ec-session__title">Q3 board pack</span>
        </span>
      </div>
      <div className="ec-sidebar__section">
        <h2 className="ec-heading">Recents</h2>
      </div>
      <div className="ec-session is-active ec-onb__mark">
        <span className="ec-session__open">
          <span className="ec-session__title">Summarize the Q3 survey responses</span>
        </span>
      </div>
      <span className="ec-onb__grow" />
      <span className="ec-sidebar__profile ec-onb__mark">
        <Icon as={User} size={16} />
        Personal
      </span>
    </div>
    <div className="ec-onb__win-main">
      <div className="ec-onb__win-convo ec-onb__win-convo--top">
        <Bars n={4} />
      </div>
    </div>
  </div>,

  <div className="ec-onb__art-stack ec-onb__art-stack--tight">
    <div className="ec-onb__minor">
      <h2 className="ec-heading">Your skills</h2>
      <ul className="ec-settings__models ec-onb__rows">
        <Row icon={BookOpen} label="board-style" sub="Short paragraphs, numbers first." />
      </ul>
    </div>
    <h2 className="ec-heading">Built in</h2>
    <ul className="ec-settings__models ec-onb__rows">
      <Row
        icon={BookOpen}
        label="docx"
        sub="Make or change Word documents (.docx)"
        end={<span className="ec-btn ec-btn--outline ec-btn--row ec-onb__mark">Duplicate to your skills</span>}
      />
    </ul>
  </div>,

  <div className="ec-onb__art-stack ec-onb__art-stack--tight ec-onb__art-stack--settings">
    <h2 className="ec-heading">On this Mac</h2>
    <div className="ec-onb__art-buttons">
      <span className="ec-btn ec-btn--outline ec-onb__mark"><Icon as={RefreshCw} size={14} />Scan for local models</span>
      <span className="ec-btn ec-btn--outline"><Icon as={Plus} size={14} />Add a local model by address</span>
    </div>
    <div className="ec-onb__minor">
      <h2 className="ec-heading">Your models</h2>
      <ul className="ec-settings__models ec-onb__rows ec-onb__rows--two">
        <Row icon={Monitor} label="Local 9B" sub="On this Mac · local-model-9b" />
        <Row icon={Cloud} label="Cloud large" sub="Cloud · cloud-large-2" />
      </ul>
    </div>
    <div className="ec-onb__art-buttons">
      <span className="ec-btn ec-btn--outline ec-onb__mark"><Icon as={Plus} size={14} />Add a cloud model</span>
    </div>
  </div>,
];

const B = ({ children }: { children: ReactNode }) => <strong>{children}</strong>;

const TIPS: { title: string; body: ReactNode }[] = [
  {
    title: "You choose where your work goes",
    body: (
      <>
        <p>Your files and tasks are kept on this Mac. Only the model and search provider you choose see your work.</p>
        <ul>
          <li><B>The model menu below the message box</B> shows which model a task uses. Settings › Models marks each model <span className="ec-onb__inline"><Icon as={Monitor} size={13} />On this Mac</span> or <span className="ec-onb__inline"><Icon as={Cloud} size={13} />Cloud</span>. A model on this Mac keeps your messages and files here, while a cloud model receives them under your account with that provider.</li>
          <li><B>The search menu beside it</B> turns web search on or off for each task. When search is on, what you search for, and the addresses of pages the app reads, go to your search provider, even with a model on this Mac.</li>
        </ul>
        <p>What each provider keeps, and for how long, depends on its terms and your account with that provider.</p>
      </>
    ),
  },
  {
    title: "Nothing changes without you",
    body: (
      <ul>
        <li><B>Working folders below the message box:</B> add the folders a task may use. The app works only in them.</li>
        <li><B>A card asks first:</B> before a change, choose Allow, Always allow or Don’t allow. Deleting files and running commands always asks for permission.</li>
        <li><B>The approvals menu:</B> “Ask every time” shows a card for every action; “Ask to make changes” lets the app read freely in the working folders and still asks before any change.</li>
        <li><B>If something goes wrong:</B> files the app deletes go to the Trash, so you can restore them (if needed). Before the app first changes a file, or runs a command, it keeps a backup copy for 30 days, under “Show file backups” in the task’s side panel. If a copy can’t be saved, the card says so first.</li>
      </ul>
    ),
  },
  {
    title: "Tasks, projects and profiles",
    body: (
      <ul>
        <li><B>Tasks:</B> each task is one conversation, with its own folders and model.</li>
        <li><B>Projects:</B> a project groups related tasks, which start with its folders and follow its instructions.</li>
        <li><B>Profiles:</B> a profile holds your preferences, such as how you like replies written, and keeps its tasks together. You start in Personal, and you can add others, such as Work, in Settings.</li>
      </ul>
    ),
  },
  {
    title: "Skills",
    body: (
      <>
        <p>Skills are written guides for particular kinds of work.</p>
        <ul>
          <li>The app comes with skills for documents, spreadsheets, slide decks and PDFs, and uses one when a request matches it.</li>
          <li>Ask a model in any task for a new skill, either from scratch or from the task you just completed. You can also manually put skills in your skills folder: Settings › Skills › Open skills folder.</li>
          <li>To change a built-in skill, duplicate it to your skills in Settings and edit the copy.</li>
        </ul>
      </>
    ),
  },
  {
    title: "Add a model",
    body: (
      <>
        <p>Nothing works until the app has a model.</p>
        <ul>
          <li><B>On this Mac:</B> start a model server, then choose “Scan for local models” to add the models it offers.</li>
          <li><B>In the cloud:</B> add a model with a key from a provider.</li>
        </ul>
        <p>Keys for cloud models and search providers are kept in your Mac’s keychain, never in Edge Cowork’s files, and each key is sent only to its own provider.</p>
      </>
    ),
  },
];

export function Tips({
  firstRun,
  onEnd,
}: {
  firstRun: boolean;
  onEnd: (end: TipsEnd) => void;
}) {
  const [i, setI] = useState(0);
  const heading = useRef<HTMLHeadingElement>(null);
  const [text, setText] = useState<HTMLDivElement | null>(null);
  const [more, setMore] = useState(false);
  useEffect(() => {
    if (!text) return;
    text.scrollTop = 0;
    heading.current?.focus();
    const check = () =>
      setMore(text.scrollTop + text.clientHeight < text.scrollHeight - 2);
    check();
    text.addEventListener("scroll", check);
    window.addEventListener("resize", check);
    return () => {
      text.removeEventListener("scroll", check);
      window.removeEventListener("resize", check);
    };
  }, [text, i]);
  const last = i === TIPS.length - 1;
  const tip = TIPS[i];
  const left = () => onEnd(leftEnd(firstRun, i, TIPS.length));
  return (
    <Dialog.Root
      open
      onOpenChange={(open) => {
        if (!open) left();
      }}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="ec-onb__backdrop" data-tauri-drag-region>
          <Dialog.Content
            className="ec-onb ec-onb--tips"
            aria-describedby={undefined}
            onOpenAutoFocus={(e) => {
              e.preventDefault();
              heading.current?.focus();
            }}
            onPointerDownOutside={(e) => e.preventDefault()}
            onInteractOutside={(e) => e.preventDefault()}
          >
            <div className="ec-onb__art" aria-hidden="true">
              {ART[i]}
            </div>
            <div
              ref={setText}
              className={`ec-onb__text${more ? " has-more" : ""}`}
            >
              <p className="ec-onb__step">
                Tip {i + 1} of {TIPS.length}
              </p>
              <Dialog.Title asChild>
                <h1 ref={heading} tabIndex={-1} className="ec-onb__title">
                  {tip.title}
                </h1>
              </Dialog.Title>
              <div className="ec-onb__body">{tip.body}</div>
            </div>
            <footer className="ec-onb__foot">
              <Button variant="ghost" onClick={left}>
                {firstRun ? (last ? "Done" : "Skip tips") : "Close"}
              </Button>
              <span className="ec-onb__grow" />
              <span className="ec-onb__dots" aria-hidden="true">
                {TIPS.map((_, n) => (
                  <span
                    key={n}
                    className={`ec-onb__dot${n === i ? " is-on" : ""}`}
                  />
                ))}
              </span>
              <span className="ec-onb__grow" />
              {i > 0 ? (
                <Button variant="outline" onClick={() => setI(i - 1)}>
                  Back
                </Button>
              ) : null}
              {last ? (
                <Button variant="filled" onClick={() => onEnd("settings")}>
                  Open Settings › Models
                </Button>
              ) : (
                <Button variant="filled" onClick={() => setI(i + 1)}>
                  Next
                </Button>
              )}
            </footer>
          </Dialog.Content>
        </Dialog.Overlay>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
