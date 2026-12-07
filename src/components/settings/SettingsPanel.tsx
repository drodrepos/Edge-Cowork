import { type ReactNode, useEffect, useRef, useState } from "react";
import {
  BookOpen,
  Check,
  Cloud,
  Folder,
  Globe,
  Monitor,
  Plus,
  RefreshCw,
  Trash2,
  User,
  X,
} from "lucide-react";
import { SkillGuide } from "./SkillGuide";
import { useWindowReturns } from "@/lib/useWindowReturns";
import { pushEscapeLayer } from "@/lib/escapeStack";
import { useEditorDirty } from "@/lib/editGuard";
import * as api from "@/ipc/commands";
import type {
  Appearance,
  BackupStats,
  DiscoveredEndpoint,
  ModelConfig,
  NotificationPermission,
  Profile,
  SearchKind,
  SearchProviderConfig,
  SkillSummary,
  SkillText,
  Thinking,
} from "@/ipc/types";
import { useAppStore } from "@/stores/appStore";
import { folderName } from "@/lib/folderName";
import {
  Button,
  ConfirmDialog,
  Field,
  Icon,
  IconButton,
  SegmentedControl,
} from "@/components/ui/primitives";
import { THINKING_OPTIONS } from "@/lib/thinkingLevels";
import "./SettingsPanel.css";
import { formatBytes } from "@/lib/formatBytes";
import {
  INSTRUCTIONS_TRIMMED_HINT,
  PROFILE_INSTRUCTION_BYTES,
  utf8Length,
} from "@/lib/instructionsCap";
import { UNKNOWN_PROFILE } from "@/lib/profilePill";
import { SEARCH_KINDS, searchKindName } from "@/lib/searchKinds";
import { moveTasksBody, orphanRowText } from "@/lib/moveTasksBody";
import { modelRow } from "./modelRow";
import { UpdatesPane } from "@/components/updates/UpdatesPane";

export type Pane =
  | "models"
  | "search"
  | "folders"
  | "profiles"
  | "skills"
  | "notifications"
  | "appearance"
  | "updates";

/**
 * Claim Escape while an editor is open, so it closes just that editor and
 * the panel (with the draft inside it) survives.
 */
function useEscapeLayer(open: boolean, close: () => void) {
  const latest = useRef(close);
  latest.current = close;
  useEffect(() => {
    if (!open) return;
    return pushEscapeLayer(() => latest.current());
  }, [open]);
}

/**
 * The open pane belongs to the app, not to this panel: surfaces elsewhere
 * open Settings *on a pane they mean* — the profile switcher's "Manage
 * profiles…", the composer's model chip — and that must work whether the
 * panel is closed or already showing something else.
 */
export function SettingsPanel({
  pane,
  openTaskId,
  onSelectPane,
  onClose,
}: {
  pane: Pane;
  /** The task on screen behind Settings; null with none or a project window. */
  openTaskId: string | null;
  onSelectPane: (pane: Pane) => void;
  onClose: () => void;
}) {
  const appVersion = useAppStore((s) => s.appVersion);
  const panelRef = useRef<HTMLDivElement>(null);

  // Take focus on open — with ⌘, it otherwise stayed in the composer this
  // panel covers, so keystrokes landed in a control the user could not see —
  // and hand it back on close. The task view behind is marked `inert` by the
  // app, which is what keeps Tab out of it; the sidebar stays reachable on
  // purpose, so this is not a modal and must not behave like one.
  useEffect(() => {
    const previous = document.activeElement as HTMLElement | null;
    panelRef.current?.focus();
    return () => previous?.focus?.();
  }, []);

  return (
    <div
      className="ec-settings"
      role="dialog"
      aria-label="Settings"
      ref={panelRef}
      tabIndex={-1}
    >
      <header className="ec-settings__bar" data-tauri-drag-region>
        <span className="ec-settings__title">Settings</span>
        <IconButton icon={X} label="Close settings" onClick={onClose} />
      </header>

      <div className="ec-settings__body">
        <nav className="ec-settings__nav">
          {(
            [
              ["models", "Models"],
              ["search", "Web search"],
              ["folders", "Folder access"],
              ["profiles", "Profiles"],
              ["skills", "Skills"],
              ["notifications", "Notifications"],
              ["appearance", "Appearance"],
              ["updates", "Updates"],
            ] as [Pane, string][]
          ).map(([value, label]) => (
            <button
              key={value}
              className={`ec-settings__navitem${pane === value ? " is-active" : ""}`}
              onClick={() => onSelectPane(value)}
            >
              {label}
            </button>
          ))}
          {/* "1.0.0" reads as "v1.0"; a real patch (1.0.1) stays visible. */}
          <span className="ec-settings__version">
            Edge Cowork v{appVersion.replace(/\.0$/, "")}
          </span>
        </nav>

        <div className="ec-settings__pane">
          {pane === "models" ? <ModelsPane openTaskId={openTaskId} onChosen={onClose} /> : null}
          {pane === "search" ? <WebSearchPane /> : null}
          {pane === "folders" ? <FoldersPane /> : null}
          {pane === "profiles" ? <ProfilesPane onChosen={onClose} /> : null}
          {pane === "skills" ? <SkillsPane /> : null}
          {pane === "notifications" ? <NotificationsPane /> : null}
          {pane === "appearance" ? <AppearancePane /> : null}
          {pane === "updates" ? <UpdatesPane /> : null}
        </div>
      </div>
    </div>
  );
}

// ----------------------------------------------------------------- models

function ModelsPane({
  openTaskId,
  onChosen,
}: {
  openTaskId: string | null;
  onChosen: () => void;
}) {
  const settings = useAppStore((s) => s.settings);
  const saveModel = useAppStore((s) => s.saveModel);
  const deleteModel = useAppStore((s) => s.deleteModel);
  const chooseModel = useAppStore((s) => s.chooseModel);
  const checkToolUse = useAppStore((s) => s.checkToolUse);
  const checkingModels = useAppStore((s) => s.checkingModels);
  const checkProblems = useAppStore((s) => s.checkProblems);

  const [found, setFound] = useState<DiscoveredEndpoint[] | null>(null);
  const [scanning, setScanning] = useState(false);
  const [editing, setEditing] = useState<ModelConfig | null>(null);
  // Deleting a config also deletes its key from the keychain — confirmed,
  // never one accidental click.
  const [confirmDelete, setConfirmDelete] = useState<ModelConfig | null>(null);
  const [error, setError] = useState<string | null>(null);

  const scan = async () => {
    setScanning(true);
    setError(null);
    try {
      setFound(await api.detectLocalServers());
    } catch (e) {
      setError(String(e));
    } finally {
      setScanning(false);
    }
  };

  const addLocal = async (endpoint: DiscoveredEndpoint, modelId: string) => {
    const id = crypto.randomUUID();
    await saveModel(
      {
        id,
        label: modelId,
        kind: "local",
        base_url: endpoint.base_url,
        model: modelId,
        has_api_key: false,
        searches_web: false,
        thinking: "default",
        tool_use: "not_checked",
      },
      "keep",
    );
    void checkToolUse(id);
  };

  const choose = async (configId: string) => {
    setError(null);
    try {
      await chooseModel(configId, openTaskId);
      onChosen();
    } catch (e) {
      setError(String(e));
    }
  };

  const configs = settings?.model_configs ?? [];
  const openTask = useAppStore((s) =>
    s.sessions.find((meta) => meta.id === openTaskId),
  );
  const rowOf = (config: ModelConfig) =>
    modelRow(
      config,
      settings?.active_model_id ?? null,
      openTaskId ? { modelId: openTask?.model_id ?? null } : null,
    );

  const startNew = (kind: ModelConfig["kind"]) =>
    setEditing({
      id: crypto.randomUUID(),
      label: "",
      kind,
      base_url: "",
      model: "",
      has_api_key: false,
      searches_web: false,
      thinking: "default",
      tool_use: "not_checked",
    });

  return (
    <>
      <h2 className="ec-settings__pane-title">Models</h2>
      {openTaskId ? (
        <p className="ec-settings__lede">
          Choosing a model here also switches the model in the open task.
        </p>
      ) : null}
      <h2 className="ec-heading ec-settings__h2">On this Mac</h2>
      <p className="ec-settings__lede">
        Edge Cowork looks for model servers running on your computer. Start one,
        then scan to pick up the models it offers.
      </p>
      <div className="ec-settings__buttons">
        <Button
          variant="outline"
          icon={RefreshCw}
          onClick={scan}
          disabled={scanning}
        >
          {scanning ? "Scanning…" : "Scan for local models"}
        </Button>
        <Button
          variant="outline"
          icon={Plus}
          disabled={editing !== null}
          onClick={() => startNew("local")}
        >
          Add a local model by address
        </Button>
      </div>

      {found?.length === 0 ? (
        <p className="ec-settings__note">
          No model servers on this Mac answered on the usual ports. If yours
          uses another port, add it as a local model by address.
        </p>
      ) : null}

      {found?.map((endpoint) => (
        <div key={endpoint.base_url} className="ec-settings__found">
          <span className="ec-settings__foundurl mono">
            {endpoint.base_url}
          </span>
          {endpoint.model_ids.map((id) => {
            const added = configs.some(
              (c) => c.base_url === endpoint.base_url && c.model === id,
            );
            return (
              <button
                key={id}
                className="ec-settings__founditem"
                disabled={added}
                aria-label={added ? `${id}, added` : `Add ${id}`}
                onClick={() => void addLocal(endpoint, id)}
              >
                {added ? (
                  <Icon as={Check} size={13} />
                ) : (
                  <Icon as={Plus} size={13} />
                )}
                {id}
                {added ? (
                  <span className="ec-settings__founditem-added">Added</span>
                ) : null}
              </button>
            );
          })}
        </div>
      ))}

      <h2 className="ec-heading ec-settings__h2">Your models</h2>
      {configs.length === 0 ? (
        <p className="ec-settings__note">Nothing configured yet.</p>
      ) : (
        <ul className="ec-settings__models">
          {configs.map((config) => (
            <li key={config.id} className="ec-model">
              <div className="ec-model__static">
                <span className="ec-model__icon">
                  {config.kind === "cloud" ? (
                    <Icon as={Cloud} size={14} />
                  ) : (
                    <Icon as={Monitor} size={14} />
                  )}
                </span>
                <div className="ec-model__text">
                  <span className="ec-model__label">{config.label}</span>
                  <span className="ec-model__sub">
                    {config.kind === "cloud" ? "Cloud" : "On this Mac"} ·{" "}
                    {config.model}
                  </span>
                  <CheckStatus
                    toolUse={config.tool_use}
                    checking={checkingModels.includes(config.id)}
                    problem={checkProblems[config.id]}
                  />
                </div>
              </div>
              {config.tool_use === "works" &&
              !(config.id in checkProblems) ? null : (
                <Button
                  variant="outline"
                  className="ec-btn--row"
                  aria-label={`Check whether ${config.label} can use the app's tools`}
                  disabled={
                    editing !== null || checkingModels.includes(config.id)
                  }
                  onClick={() => void checkToolUse(config.id)}
                >
                  {config.tool_use === "not_checked" ? "Check" : "Check again"}
                </Button>
              )}
              {rowOf(config).thisTask ? (
                <span
                  className="ec-model__active"
                  title="The open task uses this model."
                >
                  This task
                </span>
              ) : null}
              {rowOf(config).active ? (
                <span
                  className="ec-model__active"
                  title="New tasks start with this model."
                >
                  Active
                </span>
              ) : null}
              {rowOf(config).select ? (
                <Button
                  variant="outline"
                  className="ec-btn--row"
                  aria-label={`Select ${config.label}`}
                  disabled={editing !== null}
                  onClick={() => void choose(config.id)}
                >
                  Select
                </Button>
              ) : null}
              <Button
                variant="outline"
                className="ec-btn--row"
                aria-label={`Edit ${config.label}`}
                disabled={editing !== null}
                onClick={() => setEditing(config)}
              >
                Edit
              </Button>
              <IconButton
                icon={Trash2}
                className="ec-btn--danger-hover"
                label={`Remove ${config.label}`}
                disabled={editing !== null}
                onClick={() => setConfirmDelete(config)}
              />
            </li>
          ))}
        </ul>
      )}

      <ConfirmDialog
        open={confirmDelete !== null}
        title="Remove this model?"
        body={`“${confirmDelete?.label ?? ""}” will be removed from Edge Cowork.${
          confirmDelete?.has_api_key
            ? " Its API key will also be deleted from your Mac’s keychain."
            : ""
        } Tasks that were using it will need another model chosen before they can continue.`}
        confirmLabel="Remove"
        onCancel={() => setConfirmDelete(null)}
        onConfirm={() => {
          const target = confirmDelete;
          setConfirmDelete(null);
          if (target) void deleteModel(target.id);
        }}
      />

      <Button
        variant="outline"
        icon={Plus}
        disabled={editing !== null}
        onClick={() => startNew("cloud")}
      >
        Add a cloud model
      </Button>

      {error ? <p className="ec-settings__error">{error}</p> : null}

      {editing ? (
        <ModelEditor
          key={editing.id}
          config={editing}
          onCancel={() => setEditing(null)}
          onSave={async (config, apiKey) => {
            const before = configs.find((c) => c.id === config.id);
            await saveModel(
              config,
              apiKey === undefined
                ? "keep"
                : apiKey === null
                  ? "clear"
                  : { set: apiKey },
            );
            setEditing(null);
            const saved = useAppStore
              .getState()
              .settings?.model_configs.find((c) => c.id === config.id);
            if (
              saved &&
              (!before ||
                apiKey !== undefined ||
                before.base_url !== saved.base_url ||
                before.model !== saved.model)
            ) {
              void checkToolUse(config.id);
            }
          }}
        />
      ) : null}
    </>
  );
}

/** A model's tool-use line. A check that could not tell is shown beneath
    the stored result, which still decides whether the model can be
    chosen. */
function CheckStatus({
  toolUse,
  checking,
  problem,
}: {
  toolUse: ModelConfig["tool_use"];
  checking: boolean;
  problem: string | undefined;
}) {
  if (checking) {
    return (
      <span className="ec-model__sub ec-model__sub--wrap">
        Checking… this can take a minute while the model loads.
      </span>
    );
  }
  const lineEnd = problem?.indexOf("\n") ?? -1;
  const sentence = lineEnd < 0 ? problem : problem?.slice(0, lineEnd);
  const detail = lineEnd < 0 ? "" : problem?.slice(lineEnd + 1).trim();
  return (
    <>
      {problem !== undefined && toolUse === "not_checked" ? null : (
        <span className="ec-model__sub ec-model__sub--wrap">
          {TOOL_USE_LINE[toolUse]}
        </span>
      )}
      {problem === undefined ? null : (
        <span className="ec-model__sub ec-model__sub--wrap">
          Couldn't check: {sentence}
        </span>
      )}
      {detail ? (
        <details className="ec-model__details">
          <summary>Details</summary>
          <pre className="selectable">{detail}</pre>
        </details>
      ) : null}
    </>
  );
}

const TOOL_USE_LINE: Record<ModelConfig["tool_use"], string> = {
  not_checked: "Not checked yet",
  works: "Can use the app's tools",
  answers_in_text:
    "Couldn't use the app's tools in a test, so it may only be able to chat.",
  unsupported:
    "This model does not support tools, so it cannot be used with this app",
};

function ModelEditor({
  config,
  onSave,
  onCancel,
}: {
  config: ModelConfig;
  onSave: (config: ModelConfig, apiKey?: string | null) => Promise<void>;
  onCancel: () => void;
}) {
  const [draft, setDraft] = useState(config);
  const [apiKey, setApiKey] = useState("");
  const [touched, setTouched] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  const local = draft.kind === "local";
  const valid = draft.label.trim() && draft.base_url.trim() && draft.model.trim();

  // A typed API key or any changed field is unsaved work; pane switches
  // consult this so they can confirm before unmounting it.
  useEditorDirty(touched || JSON.stringify(draft) !== JSON.stringify(config));

  // Escape closes this editor and stops there — the panel behind it (and
  // this draft) survives the keypress.
  useEscapeLayer(true, onCancel);

  const editorRef = useRef<HTMLDivElement>(null);
  const nameRef = useRef<HTMLInputElement>(null);
  useEffect(() => {
    editorRef.current?.scrollIntoView({ block: "start" });
    nameRef.current?.focus({ preventScroll: true });
  }, []);

  return (
    <div className="ec-editor" ref={editorRef}>
      <h3 className="ec-editor__title">
        {config.label
          ? `Edit ${config.label}`
          : local
            ? "Add a local model on this Mac"
            : "Add a model"}
      </h3>

      <Field label="Name">
        <input
          ref={nameRef}
          className="ec-input"
          value={draft.label}
          placeholder="What you'll see in the picker"
          onChange={(e) => setDraft({ ...draft, label: e.target.value })}
        />
      </Field>

      <Field
        label="Base URL"
        hint={
          local
            ? "The address your model server shows, up to and including the version, such as http://127.0.0.1:8080/v1. It must be on this Mac. Leave off /chat/completions; the app adds it."
            : "The address your provider gives for its API, up to and including the version, such as https://api.example.com/v1. Leave off /chat/completions; the app adds it."
        }
      >
        <input
          className="ec-input mono"
          value={draft.base_url}
          placeholder={local ? "http://127.0.0.1:…/v1" : "https://…/v1"}
          onChange={(e) => setDraft({ ...draft, base_url: e.target.value })}
        />
      </Field>

      <Field
        label="Model"
        hint="The model name the provider expects on the wire."
      >
        <input
          className="ec-input mono"
          value={draft.model}
          onChange={(e) => setDraft({ ...draft, model: e.target.value })}
        />
      </Field>

      <Field
        label="API key"
        hint={
          draft.has_api_key && !touched
            ? "A key is saved in your Mac's keychain. Type here to replace it."
            : local
              ? "Most local servers don't need one — leave this empty unless your server was started with an API key. Stored in your Mac's keychain, never in Edge Cowork's files."
              : "Stored in your Mac's keychain, never in Edge Cowork's files."
        }
      >
        <input
          className="ec-input"
          type="password"
          value={apiKey}
          placeholder={draft.has_api_key && !touched ? "•••• saved" : ""}
          onChange={(e) => {
            setApiKey(e.target.value);
            setTouched(true);
          }}
        />
      </Field>

      {local ? (
        <div className="ec-field">
          <span className="ec-field__label">Context window</span>
          <span className="ec-field__hint">
            The context window is set in your local model server, not here.
          </span>
        </div>
      ) : null}

      <div className="ec-field">
        <span className="ec-field__label">
          {draft.temperature === undefined
            ? "Temperature"
            : `Temperature — ${draft.temperature.toFixed(1)}`}
        </span>
        <label className="ec-check">
          <input
            type="checkbox"
            checked={draft.temperature === undefined}
            onChange={(e) =>
              setDraft({
                ...draft,
                temperature: e.target.checked ? undefined : 0.7,
              })
            }
          />
          <span className="ec-check__text">
            <span>Use the model's default</span>
          </span>
        </label>
        {draft.temperature === undefined ? null : (
          <input
            type="range"
            aria-label="Temperature"
            min={0}
            max={2}
            step={0.1}
            value={draft.temperature}
            onChange={(e) =>
              setDraft({ ...draft, temperature: Number(e.target.value) })
            }
          />
        )}
        <span className="ec-field__hint">
          Lower is more predictable and precise; higher is more varied and
          creative. The model's default is whatever its server or provider
          sets.
        </span>
      </div>

      <Field
        label="Thinking"
        hint="How much the model reasons before it answers. Which levels a model accepts varies — if unsure, leave on Model default."
      >
        <select
          className="ec-input"
          value={draft.thinking}
          onChange={(e) =>
            setDraft({ ...draft, thinking: e.target.value as Thinking })
          }
        >
          {THINKING_OPTIONS.map(([value, label]) => (
            <option key={value} value={value}>
              {label}
            </option>
          ))}
        </select>
      </Field>

      {local ? null : (
        <label className="ec-check">
          <input
            type="checkbox"
            checked={draft.searches_web}
            onChange={(e) =>
              setDraft({ ...draft, searches_web: e.target.checked })
            }
          />
          <span className="ec-check__text">
            <span>This model searches the web on its own</span>
            <span className="ec-field__hint">
              Only for services that search the web on every request by
              themselves. If yours searches only when asked, leave this off and
              add a search provider in Settings › Web search. While this is on,
              the composer's search chip reads “included with model” and Edge
              Cowork's own web search is not offered.
            </span>
          </span>
        </label>
      )}

      {saveError ? <p className="ec-settings__error">{saveError}</p> : null}

      <div className="ec-editor__actions">
        <Button variant="outline" onClick={onCancel}>
          Cancel
        </Button>
        <Button
          variant="filled"
          disabled={!valid || saving}
          onClick={async () => {
            setSaveError(null);
            setSaving(true);
            try {
              await onSave(draft, touched ? apiKey || null : undefined);
            } catch (e) {
              // Swallowing this used to leave the dialog looking frozen —
              // no save, no explanation.
              setSaveError(String(e));
            } finally {
              setSaving(false);
            }
          }}
        >
          {saving ? "Saving…" : "Save"}
        </Button>
      </div>
      {local ? null : (
        <p className="ec-settings__note ec-editor__after-save">
          When the Base URL, Model or API key changes, saving sends one short
          test request to check whether this model can use the app's tools.
        </p>
      )}
    </div>
  );
}

// --------------------------------------------------------------- profiles

// ---------------------------------------------------------- folder access

/**
 * View and revoke standing grants — deliberately nothing else. Granting
 * happens where the folder is used, in the task's own chip and dialog;
 * a Settings pane that could mint blanket access would undo the promise
 * that every grant was made in context.
 */
function FoldersPane() {
  const grants = useAppStore((s) => s.grants);
  const revokeGrant = useAppStore((s) => s.revokeGrant);
  const [error, setError] = useState<string | null>(null);
  // Retention is stated, not hidden — and stated from the backend's own
  // number, so this copy can never promise a window the GC doesn't keep.
  const [backupStats, setBackupStats] = useState<BackupStats | null>(null);
  const [clearing, setClearing] = useState(false);
  const [confirmClear, setConfirmClear] = useState(false);

  useEffect(() => {
    let cancelled = false;
    api
      .backupStats()
      .then((s) => {
        if (!cancelled) setBackupStats(s);
      })
      .catch(() => {
        // The section simply omits the figures until a retry.
      });
    return () => {
      cancelled = true;
    };
  }, []);

  return (
    <>
      <h2 className="ec-settings__pane-title">Folder access</h2>
      <p className="ec-settings__lede">
        Folders you marked “Always allow” — any task can attach them without
        asking you again. Revoking one only removes that shortcut: tasks it was
        already attached to keep the access you gave them.
      </p>

      {grants.length === 0 ? (
        <p className="ec-settings__lede">
          Nothing here yet. When you attach a folder to a task, choosing “Always
          allow” adds it to this list.
        </p>
      ) : (
        <ul className="ec-settings__models">
          {grants.map((grant) => (
            <li key={grant.path} className="ec-model">
              <span className="ec-model__icon">
                <Icon as={Folder} size={15} />
              </span>
              <span className="ec-model__text" title={grant.path}>
                <span className="ec-model__label">
                  {folderName(grant.path)}
                </span>
                <span className="ec-model__sub">
                  {grant.path} · last used {formatWhen(grant.last_used_at)}
                </span>
              </span>
              <Button
                variant="outline"
                className="ec-btn--row"
                onClick={async () => {
                  setError(null);
                  try {
                    await revokeGrant(grant.path);
                  } catch (e) {
                    setError(String(e));
                  }
                }}
              >
                Revoke
              </Button>
            </li>
          ))}
        </ul>
      )}
      {error ? <p className="ec-settings__error">{error}</p> : null}

      <h2 className="ec-heading ec-settings__h2">Backups</h2>
      <p className="ec-settings__lede">
        Before the agent first changes a file, a copy is kept for{" "}
        {backupStats?.retentionDays ?? 30} days
        {backupStats != null ? ` · ${formatBytes(backupStats.totalBytes)}` : ""}
        . Nothing is restored automatically: open a task's “Show file backups”
        and copy the file back where you want it.
      </p>
      <Button
        variant="outline"
        className="ec-btn--danger-hover"
        disabled={clearing || backupStats?.totalBytes === 0}
        onClick={() => setConfirmClear(true)}
      >
        {clearing ? "Clearing…" : "Clear now"}
      </Button>
      <ConfirmDialog
        open={confirmClear}
        title="Delete all file backups?"
        body="Every copy kept from before the agent changed a file will be deleted, for every task. This can't be undone."
        confirmLabel="Delete"
        onCancel={() => setConfirmClear(false)}
        onConfirm={async () => {
          setConfirmClear(false);
          setClearing(true);
          setError(null);
          try {
            setBackupStats(await api.clearBackups());
          } catch (e) {
            setError(String(e));
          } finally {
            setClearing(false);
          }
        }}
      />
    </>
  );
}

/** "12 KB", "3.4 MB" — coarse on purpose; this is a reassurance figure. */
/** "3:42 PM" today, "Aug 9" this year, "Aug 9, 2025" beyond. */
function formatWhen(ms: number): string {
  const then = new Date(ms);
  const now = new Date();
  if (then.toDateString() === now.toDateString()) {
    return then.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  }
  return then.toLocaleDateString([], {
    month: "short",
    day: "numeric",
    year: then.getFullYear() === now.getFullYear() ? undefined : "numeric",
  });
}

// ----------------------------------------------------------------- skills

/**
 * The user's skills and the built-in ones, as the engine read them. Read
 * again whenever the window regains focus: skills are added and edited
 * in Finder, and the list must not show what was there before.
 */
function SkillsPane() {
  const [listing, setListing] = useState<SkillSummary[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [copying, setCopying] = useState<string | null>(null);
  // Skills are added and edited in other programs: the list, and a guide
  // that is open, are read again each time the window is returned to.
  const returns = useWindowReturns();

  useEffect(() => {
    let cancelled = false;
    const load = () =>
      api
        .listSkills()
        .then((l) => {
          if (cancelled) return;
          setListing(l);
          setError(null);
        })
        .catch((e) => {
          if (!cancelled) setError(String(e));
        });
    void load();
    return () => {
      cancelled = true;
    };
  }, [returns]);

  const mine = listing?.filter((s) => s.origin === "user") ?? [];
  const builtIn = listing?.filter((s) => s.origin === "bundled") ?? [];

  return (
    <>
      <h2 className="ec-settings__pane-title">Skills</h2>
      <p className="ec-settings__lede">
        Skills are written guides for particular kinds of work. When a request
        matches one, the task loads it and follows it. To ask for one by name,
        type a slash and its name in your message, like /create-skill. Changes
        to your skills apply from your next message.
      </p>

      <h2 className="ec-heading ec-settings__h2">Your skills</h2>
      {listing && mine.length === 0 ? (
        <p className="ec-settings__lede">
          None yet. Ask for one in any task, such as “make a skill from what we
          just did”, or put a skill’s folder in your skills folder.
        </p>
      ) : (
        <ul className="ec-settings__models">
          {mine.map((skill) => (
            <SkillRow key={skill.name} skill={skill} returns={returns} />
          ))}
        </ul>
      )}
      <Button
        variant="outline"
        onClick={() => {
          setError(null);
          api.revealSkillsFolder().catch((e) => setError(String(e)));
        }}
      >
        Open skills folder
      </Button>

      <h2 className="ec-heading ec-settings__h2">Built in</h2>
      <p className="ec-settings__lede">
        These come with the app and can’t be edited. To change one, duplicate
        it to your skills and edit the copy; your copy is used instead.
      </p>
      <ul className="ec-settings__models">
        {builtIn.map((skill) => (
          <SkillRow
            key={skill.name}
            skill={skill}
            returns={returns}
            action={
              skill.replaced ? null : (
                <Button
                  variant="outline"
                  className="ec-btn--row"
                  disabled={copying !== null}
                  onClick={async () => {
                    setCopying(skill.name);
                    setError(null);
                    try {
                      setListing(await api.duplicateSkill(skill.name));
                    } catch (e) {
                      setError(String(e));
                    } finally {
                      setCopying(null);
                    }
                  }}
                >
                  {copying === skill.name ? "Copying…" : "Duplicate to your skills"}
                </Button>
              )
            }
          />
        ))}
      </ul>
      {error ? <p className="ec-settings__error">{error}</p> : null}
    </>
  );
}

/** A skill's row, and beneath it, once Read is pressed, the whole guide
    as the engine reads it now, with the names of its other files. */
function SkillRow({
  skill,
  returns,
  action,
}: {
  skill: SkillSummary;
  /** The times the window has been returned to. */
  returns: number;
  action?: ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const [shown, setShown] = useState<SkillText | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const sub = skill.problem
    ? `Not used: ${skill.problem}`
    : skill.replaced
      ? "Replaced by your skill of the same name."
      : skill.description;
  // Read when opened and again each time the window is returned to: a
  // skill is edited in other programs, as the list around it is.
  useEffect(() => {
    if (!open) return;
    let current = true;
    const read = () => {
      api.readSkill(skill.origin, skill.name).then(
        (text) => {
          if (!current) return;
          setShown(text);
          setProblem(null);
        },
        (e) => {
          if (!current) return;
          setShown(null);
          setProblem(String(e));
        },
      );
    };
    read();
    return () => {
      current = false;
    };
  }, [open, skill.origin, skill.name, returns]);
  const toggle = () => {
    setShown(null);
    setProblem(null);
    setOpen(!open);
  };
  return (
    <>
      <li className="ec-model">
        <span className="ec-model__icon">
          <Icon as={BookOpen} size={15} />
        </span>
        <span className="ec-model__text" title={skill.description || undefined}>
          <span className="ec-model__label">{skill.name}</span>
          <span
            className={`ec-model__sub${skill.problem ? " ec-model__sub--wrap" : ""}`}
          >
            {sub}
          </span>
        </span>
        <button
          className="ec-btn ec-btn--outline ec-btn--row"
          aria-expanded={open}
          onClick={toggle}
        >
          {open ? "Close" : "Read"}
        </button>
        {action}
      </li>
      {open ? (
        <li className="ec-skill">
          {problem ? <p className="ec-settings__error">{problem}</p> : null}
          {shown ? (
            <>
              <div className="ec-skill__text ec-prose selectable">
                <SkillGuide text={shown.text} />
              </div>
              {shown.files.length ? (
                <p className="ec-skill__files">
                  Other files in this skill: {shown.files.join(", ")}
                </p>
              ) : null}
            </>
          ) : problem ? null : (
            <p className="ec-skill__files">Reading…</p>
          )}
          {skill.origin === "user" ? (
            <button
              className="ec-btn ec-btn--outline"
              onClick={() =>
                api.revealSkill(skill.name).catch((e) => setProblem(String(e)))
              }
            >
              Show in Finder
            </button>
          ) : null}
        </li>
      ) : null}
    </>
  );
}

// --------------------------------------------------------------- profiles

function ProfilesPane({ onChosen }: { onChosen: () => void }) {
  const [choiceError, setChoiceError] = useState<string | null>(null);
  const profiles = useAppStore((s) => s.profiles);
  const sessions = useAppStore((s) => s.sessions);
  const activeProfileId = useAppStore((s) => s.activeProfileId);
  const saveProfile = useAppStore((s) => s.saveProfile);
  const setActiveProfile = useAppStore((s) => s.setActiveProfile);
  // One editor for both cases: an existing profile, or a freshly minted one
  // that only becomes real when saved.
  const [draft, setDraft] = useState<Profile | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  // The move dialog serves two cases: removing a profile (its tasks move
  // to another one first) and adopting tasks whose profile no longer
  // exists — `remove: null`. Closed when null.
  const [move, setMove] = useState<{ remove: Profile | null } | null>(null);
  // Which existing profile the editor is editing, if any: the editor is
  // inline below the list, so that profile can be removed — by this
  // pane, or by a move whose reply dropped it — while its editor is
  // open, and saving that draft would re-create it. The draft follows
  // the list: when its profile is no longer there, the editor closes.
  const [draftOf, setDraftOf] = useState<string | null>(null);

  useEscapeLayer(draft !== null, () => setDraft(null));
  useEffect(() => {
    if (draftOf && !profiles.some((p) => p.id === draftOf)) {
      setDraft(null);
      setDraftOf(null);
    }
  }, [profiles, draftOf]);

  // Same contract as the model editor: unsaved instructions must survive a
  // pane switch or get an explicit discard, never a silent one.
  const original = draft ? profiles.find((p) => p.id === draft.id) : undefined;
  useEditorDirty(
    draft !== null &&
      (original
        ? draft.name !== original.name ||
          draft.instructions !== original.instructions
        : draft.name.trim() !== "" || draft.instructions.trim() !== ""),
  );

  // Tasks whose profile no longer exists — a removed one from before
  // removal moved tasks, or a lost profiles.json. They wait here, named,
  // until the user says which profile takes them; nothing adopts them on
  // its own.
  const known = new Set(profiles.map((p) => p.id));
  const orphaned = sessions.filter((s) => !known.has(s.profile_id)).length;
  const tasksIn = (profileId: string) =>
    sessions.filter((s) => s.profile_id === profileId).length;
  // The backend caps in BYTES; a textarea's maxLength counts UTF-16
  // units, which let non-ASCII instructions be trimmed with no hint.
  const overCap =
    draft !== null &&
    utf8Length(draft.instructions) > PROFILE_INSTRUCTION_BYTES;

  const choose = async (profileId: string) => {
    setChoiceError(null);
    try {
      await setActiveProfile(profileId);
      onChosen();
    } catch (e) {
      setChoiceError(`Could not switch profiles: ${e}`);
    }
  };

  return (
    <>
      <h2 className="ec-settings__pane-title">Profiles</h2>
      <p className="ec-settings__lede">
        Each profile carries its own instructions — what you want the assistant
        to know, and how you want it to respond.
      </p>

      <ul className="ec-settings__models">
        {profiles.map((profile) => (
          <li key={profile.id} className="ec-model">
            <div className="ec-model__static">
              <span className="ec-model__icon">
                <Icon as={User} size={14} />
              </span>
              <span className="ec-model__text">
                <span className="ec-model__label">{profile.name}</span>
                <span className="ec-model__sub">
                  {profile.instructions
                    ? `${profile.instructions.slice(0, 60)}${profile.instructions.length > 60 ? "…" : ""}`
                    : "No instructions yet"}
                </span>
              </span>
            </div>
            {activeProfileId === profile.id ? (
              <span
                className="ec-model__active"
                title="New tasks start with this profile; existing tasks keep theirs."
              >
                Active
              </span>
            ) : (
              <Button
                variant="outline"
                className="ec-btn--row"
                aria-label={`Select ${profile.name}`}
                disabled={draft !== null}
                onClick={() => void choose(profile.id)}
              >
                Select
              </Button>
            )}
            <Button
              variant="outline"
              className="ec-btn--row"
              disabled={draft !== null}
              onClick={() => {
                setDraft(profile);
                setDraftOf(profile.id);
              }}
            >
              Edit
            </Button>
            {/* The app always keeps one profile so tasks have an owner. */}
            <IconButton
              icon={Trash2}
              className="ec-btn--danger-hover"
              label={
                profiles.length > 1
                  ? `Remove ${profile.name}`
                  : "The only profile can't be removed"
              }
              disabled={profiles.length <= 1}
              onClick={() => setMove({ remove: profile })}
            />
          </li>
        ))}
        {orphaned > 0 ? (
          <li className="ec-model">
            <span className="ec-model__static">
              <span className="ec-model__icon">
                <Icon as={User} size={14} />
              </span>
              <span className="ec-model__text">
                <span className="ec-model__label">{UNKNOWN_PROFILE}</span>
                <span className="ec-model__sub">{orphanRowText(orphaned)}</span>
              </span>
            </span>
            <Button
              variant="outline"
              className="ec-btn--row"
              disabled={draft !== null}
              onClick={() => setMove({ remove: null })}
            >
              Move tasks…
            </Button>
          </li>
        ) : null}
      </ul>
      {choiceError ? <p className="ec-settings__error">{choiceError}</p> : null}

      <Button
        variant="outline"
        icon={Plus}
        disabled={draft !== null}
        onClick={() => {
          setDraftOf(null);
          setDraft({
            id: crypto.randomUUID(),
            name: "",
            instructions: "",
            created_at: Date.now(),
          });
        }}
      >
        Add a profile
      </Button>

      {draft ? (
        <div className="ec-editor">
          <h3 className="ec-editor__title">
            {draft.name ? `Edit ${draft.name}` : "Add a profile"}
          </h3>
          <Field label="Name">
            <input
              className="ec-input"
              value={draft.name}
              placeholder="Work, Personal, Research…"
              onChange={(e) => setDraft({ ...draft, name: e.target.value })}
            />
          </Field>
          <Field
            label="Custom instructions"
            hint="Added at the start of every task run under this profile."
          >
            <textarea
              className="ec-input"
              rows={6}
              value={draft.instructions}
              aria-describedby={overCap ? "ec-profile-cap" : undefined}
              onChange={(e) =>
                setDraft({ ...draft, instructions: e.target.value })
              }
            />
          </Field>
          {/* Appended under the field, as the project editor does —
              never in place of the hint that says what the field is —
              and tied to the field for assistive tech, since it sits
              outside the label. */}
          {overCap ? (
            <p id="ec-profile-cap" className="ec-settings__hint">
              {INSTRUCTIONS_TRIMMED_HINT}
            </p>
          ) : null}
          {saveError ? <p className="ec-settings__error">{saveError}</p> : null}

          <div className="ec-editor__actions">
            <Button variant="outline" onClick={() => setDraft(null)}>
              Cancel
            </Button>
            <Button
              variant="filled"
              disabled={!draft.name.trim() || saving}
              onClick={async () => {
                // A silent failure here loses the instructions the user just
                // wrote while the editor looks like it saved.
                setSaveError(null);
                setSaving(true);
                try {
                  await saveProfile({ ...draft, name: draft.name.trim() });
                  setDraft(null);
                } catch (e) {
                  setSaveError(String(e));
                } finally {
                  setSaving(false);
                }
              }}
            >
              {saving ? "Saving…" : "Save"}
            </Button>
          </div>
        </div>
      ) : null}

      {move ? (
        <MoveTasksDialog
          remove={move.remove}
          profiles={profiles}
          activeProfileId={activeProfileId}
          count={move.remove ? tasksIn(move.remove.id) : orphaned}
          onClose={() => setMove(null)}
        />
      ) : null}
    </>
  );
}

/**
 * Removing a profile moves its tasks to another one first (user ruling,
 * 2026-08-23): the dialog names how many, offers a destination, and
 * never orphans silently. The same dialog adopts tasks whose profile
 * already vanished (`remove` null). Mounted fresh each time it opens,
 * so the picker's default is computed for that opening.
 */
function MoveTasksDialog({
  remove,
  profiles,
  activeProfileId,
  count,
  onClose,
}: {
  remove: Profile | null;
  profiles: Profile[];
  activeProfileId: string;
  count: number;
  onClose: () => void;
}) {
  const deleteProfile = useAppStore((s) => s.deleteProfile);
  const adoptOrphanedTasks = useAppStore((s) => s.adoptOrphanedTasks);
  const candidates = profiles.filter((p) => p.id !== remove?.id);
  // Default to where new tasks go — the active profile — unless that is
  // the one being removed; then the first that remains.
  const [target, setTarget] = useState(
    candidates.some((p) => p.id === activeProfileId)
      ? activeProfileId
      : (candidates[0]?.id ?? ""),
  );
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const body = moveTasksBody(count, remove?.name ?? null);

  const confirm = async () => {
    setBusy(true);
    setError(null);
    try {
      // The lists are applied as the backend reports them either way; a
      // problem keeps the dialog up with the reason — an unfinished move
      // says what moved and what could not, and confirming again retries
      // the rest.
      const problem = remove
        ? await deleteProfile(remove.id, target)
        : await adoptOrphanedTasks(target);
      if (problem) {
        setError(problem);
        return;
      }
      onClose();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <ConfirmDialog
      open
      title={remove ? "Remove this profile?" : "Move these tasks?"}
      body={body}
      confirmLabel={remove ? "Remove" : "Move"}
      confirmVariant={remove ? "danger" : "filled"}
      confirmDisabled={busy || !target}
      onCancel={() => {
        if (!busy) onClose();
      }}
      onConfirm={() => void confirm()}
      // The shell's rule for a destructive dialog: focus starts on
      // Cancel. The picker precedes the buttons in the DOM, so Radix
      // would land there first (fix-round review).
      onOpenAutoFocus={(e) => {
        e.preventDefault();
        (e.target as HTMLElement | null)
          ?.querySelector<HTMLElement>(".ec-dialog__actions button")
          ?.focus();
      }}
    >
      {count > 0 ? (
        <label className="ec-dialog__field">
          <span className="ec-field__label">Move tasks to</span>
          <select
            className="ec-input"
            value={target}
            disabled={busy}
            onChange={(e) => setTarget(e.target.value)}
          >
            {candidates.map((p) => (
              <option key={p.id} value={p.id}>
                {p.name}
              </option>
            ))}
          </select>
        </label>
      ) : null}
      {error ? <p className="ec-settings__error">{error}</p> : null}
    </ConfirmDialog>
  );
}

// ------------------------------------------------------------- appearance

function WebSearchPane() {
  const settings = useAppStore((s) => s.settings);
  const addSearchProvider = useAppStore((s) => s.addSearchProvider);
  const replaceSearchKey = useAppStore((s) => s.replaceSearchKey);
  const deleteSearchProvider = useAppStore((s) => s.deleteSearchProvider);
  const [editor, setEditor] = useState<
    { mode: "add" } | { mode: "replace"; provider: SearchProviderConfig } | null
  >(null);
  const [confirmDelete, setConfirmDelete] =
    useState<SearchProviderConfig | null>(null);
  const [error, setError] = useState<string | null>(null);

  const providers = settings?.search_providers ?? [];
  const available = SEARCH_KINDS.filter(
    (kind) => !providers.some((p) => p.kind === kind),
  );

  return (
    <>
      <h2 className="ec-settings__pane-title">Web search</h2>
      <p className="ec-settings__lede">
        Add a search provider to let tasks search the web with your own key.
        Each task picks a provider, or turns search off, from the search chip in
        the composer.
      </p>

      {providers.length === 0 ? (
        <p className="ec-settings__note">No search providers yet.</p>
      ) : (
        <ul className="ec-settings__models">
          {providers.map((provider) => (
            <li key={provider.id} className="ec-model">
              <div className="ec-model__static">
                <span className="ec-model__icon">
                  <Icon as={Globe} size={14} />
                </span>
                <span className="ec-model__text">
                  <span className="ec-model__label">
                    {searchKindName(provider.kind)}
                  </span>
                  <span className="ec-model__sub">
                    API key saved in your Mac's keychain
                  </span>
                </span>
              </div>
              <Button
                variant="outline"
                className="ec-btn--row"
                disabled={editor !== null}
                onClick={() => setEditor({ mode: "replace", provider })}
              >
                Replace key
              </Button>
              <IconButton
                icon={Trash2}
                className="ec-btn--danger-hover"
                label={`Remove ${searchKindName(provider.kind)}`}
                disabled={editor !== null}
                onClick={() => setConfirmDelete(provider)}
              />
            </li>
          ))}
        </ul>
      )}

      <ConfirmDialog
        open={confirmDelete !== null}
        title="Remove this search provider?"
        body={`${
          confirmDelete ? searchKindName(confirmDelete.kind) : ""
        } will be removed from Edge Cowork and its API key deleted from your Mac's keychain. Tasks that were using it switch to Search off.`}
        confirmLabel="Remove"
        onCancel={() => setConfirmDelete(null)}
        onConfirm={() => {
          const target = confirmDelete;
          setConfirmDelete(null);
          if (target)
            deleteSearchProvider(target.id).catch((e) => setError(String(e)));
        }}
      />

      <Button
        variant="outline"
        icon={Plus}
        disabled={available.length === 0 || editor !== null}
        onClick={() => setEditor({ mode: "add" })}
      >
        Add search provider
      </Button>
      <p className="ec-settings__note">
        Models marked “searches the web on its own” don't use these providers.
      </p>

      {error ? <p className="ec-settings__error">{error}</p> : null}

      {editor ? (
        <SearchProviderEditor
          key={editor.mode === "replace" ? editor.provider.id : "add"}
          kinds={available}
          provider={editor.mode === "replace" ? editor.provider : null}
          onCancel={() => setEditor(null)}
          onSave={async (kind, apiKey) => {
            if (editor.mode === "replace") {
              await replaceSearchKey(editor.provider.id, apiKey);
            } else {
              await addSearchProvider(kind, apiKey);
            }
            setEditor(null);
          }}
        />
      ) : null}
    </>
  );
}

function SearchProviderEditor({
  kinds,
  provider,
  onCancel,
  onSave,
}: {
  kinds: SearchKind[];
  provider: SearchProviderConfig | null;
  onCancel: () => void;
  onSave: (kind: SearchKind, apiKey: string) => Promise<void>;
}) {
  const [kind, setKind] = useState<SearchKind>(provider?.kind ?? kinds[0]);
  const [apiKey, setApiKey] = useState("");
  const [saveError, setSaveError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  useEditorDirty(apiKey.length > 0);
  useEscapeLayer(true, onCancel);

  return (
    <div className="ec-editor">
      <h3 className="ec-editor__title">
        {provider
          ? `Replace the ${searchKindName(provider.kind)} key`
          : "Add a search provider"}
      </h3>

      {provider ? null : (
        <Field
          label="Provider"
          hint="Get a key from the provider's developer dashboard."
        >
          <select
            className="ec-input"
            value={kind}
            onChange={(e) => setKind(e.target.value as SearchKind)}
          >
            {kinds.map((k) => (
              <option key={k} value={k}>
                {searchKindName(k)}
              </option>
            ))}
          </select>
        </Field>
      )}

      <Field
        label="API key"
        hint={
          provider
            ? "A key is saved in your Mac's keychain. The one you type replaces it."
            : "Stored in your Mac's keychain, never in Edge Cowork's files."
        }
      >
        <input
          className="ec-input"
          type="password"
          value={apiKey}
          onChange={(e) => setApiKey(e.target.value)}
        />
      </Field>

      {saveError ? <p className="ec-settings__error">{saveError}</p> : null}

      <div className="ec-editor__actions">
        <Button variant="outline" onClick={onCancel}>
          Cancel
        </Button>
        <Button
          variant="filled"
          disabled={!apiKey.trim() || saving}
          onClick={async () => {
            setSaveError(null);
            setSaving(true);
            try {
              await onSave(kind, apiKey);
            } catch (e) {
              setSaveError(String(e));
            } finally {
              setSaving(false);
            }
          }}
        >
          {saving ? "Saving…" : "Save"}
        </Button>
      </div>
    </div>
  );
}

function NotificationsPane() {
  const settings = useAppStore((s) => s.settings);
  const setNotifications = useAppStore((s) => s.setNotifications);
  const [permission, setPermission] = useState<NotificationPermission | null>(
    null,
  );
  const [error, setError] = useState<string | null>(null);
  const enabled = settings?.notifications ?? true;

  useEffect(() => {
    let live = true;
    const read = () => {
      api
        .notificationPermission()
        .then((p) => {
          if (live) setPermission(p);
        })
        .catch(() => {
          if (live) setPermission(null);
        });
    };
    read();
    window.addEventListener("focus", read);
    return () => {
      live = false;
      window.removeEventListener("focus", read);
    };
  }, []);

  const toggle = async (next: boolean) => {
    setError(null);
    try {
      await setNotifications(next);
      setPermission(await api.notificationPermission());
    } catch (e) {
      setError(`Could not change that setting: ${e}`);
    }
  };

  return (
    <>
      <h2 className="ec-settings__pane-title">Notifications</h2>
      <label className="ec-check">
        <input
          type="checkbox"
          checked={enabled}
          onChange={(e) => void toggle(e.target.checked)}
        />
        <span className="ec-check__text">
          <span>Notify when a task finishes or needs your input</span>
          <span className="ec-field__hint">
            Shown only while Edge Cowork is out of view. Banner style, sounds,
            the Dock badge, and previews are set in System Settings ›
            Notifications.
          </span>
        </span>
      </label>
      {enabled && permission === "denied" ? (
        <>
          <p className="ec-settings__note">
            macOS is blocking notifications from Edge Cowork. Allow them under
            Notifications in System Settings.
          </p>
          <Button
            variant="outline"
            onClick={() => void api.openNotificationSettings()}
          >
            Open System Settings
          </Button>
        </>
      ) : null}
      {enabled && permission === "unavailable" ? (
        <p className="ec-settings__note">
          This run is outside an app bundle, so macOS shows no notifications
          for it. The sidebar marks and the Dock badge still work.
        </p>
      ) : null}
      {error ? <p className="ec-settings__error">{error}</p> : null}
    </>
  );
}

function AppearancePane() {
  const settings = useAppStore((s) => s.settings);
  const setAppearance = useAppStore((s) => s.setAppearance);

  return (
    <>
      <h2 className="ec-settings__pane-title">Appearance</h2>
      <p className="ec-settings__lede">
        The window and the app icon both follow this setting.
      </p>
      <SegmentedControl<Appearance>
        value={settings?.appearance ?? "system"}
        options={[
          { value: "light", label: "Light" },
          { value: "dark", label: "Dark" },
          { value: "system", label: "System" },
        ]}
        onChange={(value) => void setAppearance(value)}
      />
    </>
  );
}
