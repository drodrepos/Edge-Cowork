//! Integration: the full agent loop against the scriptable mock server —
//! multi-tool turns, approval parking, denial, ask_user, queued messages,
//! cancellation, and park/resume across a simulated app restart.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use edge_core::agent::events::AgentEvent;
use edge_core::agent::runtime::{AnsweredQuestions, RunOutcome, RuntimeConfig, SessionRuntime};
use edge_core::permission::{PermissionGate, PermissionMode, RiskTier, WEB_PAUSE_THRESHOLD};
use edge_core::protocol::ToolCall;
use edge_core::provider::openai_compat::OpenAiCompat;
use edge_core::sandbox::backup::BackupStore;
use edge_core::sandbox::{PathGuard, Trasher};
use edge_core::search::{Page, SearchError, SearchHit, SearchKind, SearchProvider, SearchQuery};
use edge_core::storage::paths::DataRoot;
use edge_core::storage::sessions::{
    ApprovalOutcome, SessionEntry, SessionStatus, SessionStore, StorageError, ToolResultStatus,
};
use edge_core::storage::settings::Thinking;
use edge_core::tools::interaction::AskUserArgs;
use edge_core::tools::trash::{TrashDetail, TrashItemKind};
use edge_core::tools::{ToolCtx, ToolRegistry};
use edge_mockoai::{MockServer, MockTurn, SseChunk};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::mpsc;

/// Test trasher: renames into a graveyard dir (integration tests can't see
/// the crate-internal cfg(test) mock).
struct GraveyardTrasher(PathBuf);

impl Trasher for GraveyardTrasher {
    fn trash(&self, path: &Path) -> Result<(), String> {
        let dest = self.0.join(path.file_name().ok_or("no name")?);
        std::fs::rename(path, dest).map_err(|e| e.to_string())
    }
}

struct Harness {
    mode: PermissionMode,
    grant: TempDir,
    _data: TempDir,
    _graveyard: TempDir,
    store: SessionStore,
    session_id: String,
    rt: SessionRuntime,
    events: mpsc::UnboundedReceiver<AgentEvent>,
    server: MockServer,
}

impl Harness {
    /// Build the harness with a script that may reference the grant dir —
    /// the closure receives the actual granted path.
    async fn start_scripted<F>(mode: PermissionMode, script: F) -> Self
    where
        F: FnOnce(&Path) -> Vec<MockTurn>,
    {
        let grant = TempDir::new().unwrap();
        let data = TempDir::new().unwrap();
        let graveyard = TempDir::new().unwrap();

        let turns = script(grant.path());
        let server = MockServer::start(turns).await;
        let store = SessionStore::new(DataRoot::at(data.path().into()));
        let meta = store
            .create(
                "test task",
                "profile-1",
                mode,
                Some("mock-model"),
                None,
                Vec::new(),
            )
            .unwrap();
        let (tx, rx) = mpsc::unbounded_channel();

        let rt = SessionRuntime::new(
            meta.clone(),
            store.clone(),
            Arc::new(OpenAiCompat::new(server.base_url.clone(), None)),
            Arc::new(ToolRegistry::standard()),
            ToolCtx {
                guard: PathGuard::new([grant.path().to_path_buf()]).unwrap(),
                trasher: Arc::new(GraveyardTrasher(graveyard.path().to_path_buf())),
                backup: Arc::new(BackupStore::new(
                    store.data_root().session_dir(&meta.id),
                    vec![grant.path().to_path_buf()],
                )),
                tmp_dir: store.data_root().tmp_dir(),
                pdf: Arc::new(edge_core::office::pdf::NoPdf),
            },
            PermissionGate::new(mode),
            RuntimeConfig {
                model: "mock-model".into(),
                temperature: None,
                profile_instructions: String::new(),
                project_instructions: String::new(),
                model_searches_web: false,
                thinking: Thinking::Default,
                skills: Default::default(),
            },
            tx,
        );

        Self {
            mode,
            grant,
            _data: data,
            _graveyard: graveyard,
            store,
            session_id: meta.id,
            rt,
            events: rx,
            server,
        }
    }

    async fn start(turns: Vec<MockTurn>, mode: PermissionMode) -> Self {
        Self::start_scripted(mode, |_| turns).await
    }

    /// Rebuild the runtime from disk, as after an app restart.
    fn reload(&mut self, mode: PermissionMode) {
        self.reload_with_profile(mode, "");
    }

    /// Same, with the session's profile instructions in play.
    fn reload_with_profile(&mut self, mode: PermissionMode, instructions: &str) {
        self.reload_full(
            mode,
            instructions,
            Arc::new(ToolRegistry::standard()),
            false,
        );
    }

    /// Same, with the registry and the model's web declaration the host
    /// would have composed.
    fn reload_full(
        &mut self,
        mode: PermissionMode,
        instructions: &str,
        registry: Arc<ToolRegistry>,
        model_searches_web: bool,
    ) {
        self.reload_config(
            mode,
            registry,
            RuntimeConfig {
                model: "mock-model".into(),
                temperature: None,
                profile_instructions: instructions.to_string(),
                project_instructions: String::new(),
                model_searches_web,
                thinking: Thinking::Default,
                skills: Default::default(),
            },
        );
    }

    /// Same, with the whole runtime config in the test's hands.
    fn reload_config(
        &mut self,
        mode: PermissionMode,
        registry: Arc<ToolRegistry>,
        config: RuntimeConfig,
    ) {
        // The mode a later rebuild must use is the CURRENT one, not the one
        // the harness started in: a test that tightens permissions mid-run
        // and then answers a card would otherwise have the answer land
        // under the looser mode and pass for the wrong reason (fifteenth
        // round). Production reads it from the session's own meta.
        self.mode = mode;
        // The graveyard is kept across reloads: it holds what delete_path
        // trashed, and silently replacing it made "answer a card" destroy
        // evidence a test may be about to assert on (fifteenth round).
        let graveyard = self._graveyard.path().to_path_buf();
        let (tx, rx) = mpsc::unbounded_channel();
        self.rt = SessionRuntime::load(
            &self.session_id,
            self.store.clone(),
            Arc::new(OpenAiCompat::new(self.server.base_url.clone(), None)),
            registry,
            ToolCtx {
                guard: PathGuard::new([self.grant.path().to_path_buf()]).unwrap(),
                trasher: Arc::new(GraveyardTrasher(graveyard.clone())),
                backup: Arc::new(BackupStore::new(
                    self.store.data_root().session_dir(&self.session_id),
                    vec![self.grant.path().to_path_buf()],
                )),
                tmp_dir: self.store.data_root().tmp_dir(),
                pdf: Arc::new(edge_core::office::pdf::NoPdf),
            },
            PermissionGate::new(mode),
            config,
            tx,
        )
        .unwrap();
        self.events = rx;
    }

    /// Answer a card the way production does. Every user action is its
    /// own Tauri command, and every command calls `build_runtime`, so the
    /// runtime that resolves a card is NEVER the one that presented it.
    /// Calling two actions on a single runtime instance tests a sequence
    /// the app cannot perform: that is how a crash-window guard living in
    /// resume()'s in-memory card passed for twelve rounds while production
    /// deleted the user's only pre-mutation copy (fourteenth round).
    /// Reach for this rather than a bare `rt.resolve_approval` whenever a
    /// test spans more than one user action.
    ///
    /// Like production, the rebuild starts a FRESH event stream: events
    /// emitted before the click are not in it. Drain what you need to
    /// assert on before calling this. The graveyard and every other piece
    /// of harness state survive.
    async fn user_resolves(
        &mut self,
        request_id: Option<&str>,
        approved: bool,
    ) -> Result<SessionStatus, edge_core::agent::runtime::RuntimeError> {
        self.reload(self.mode);
        self.rt
            .resolve_approval(request_id, approved, None, false)
            .await
    }

    fn grant_path(&self, rel: &str) -> String {
        self.grant.path().join(rel).to_string_lossy().into_owned()
    }

    fn entries(&self) -> Vec<SessionEntry> {
        self.store.entries(&self.session_id).unwrap()
    }

    /// The newest recorded status for a call. Sibling of [`Harness::tool_result`]
    /// — the delete-flow tests were copying this walk too.
    fn tool_status(&self, call_id: &str) -> ToolResultStatus {
        self.entries()
            .iter()
            .rev()
            .find_map(|e| match e {
                SessionEntry::Tool {
                    call_id: id,
                    status,
                    ..
                } if id == call_id => Some(*status),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no tool result was recorded for {call_id}"))
    }

    /// The newest recorded result for a call, as JSON text. Thirteen hand
    /// copies of this walk had accumulated before it was named, and each
    /// new refusal test added another (twenty-second round).
    fn tool_result(&self, call_id: &str) -> String {
        self.entries()
            .iter()
            .rev()
            .find_map(|e| match e {
                SessionEntry::Tool {
                    call_id: id,
                    result,
                    ..
                } if id == call_id => Some(result.to_string()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no tool result was recorded for {call_id}"))
    }

    fn drain_events(&mut self) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            out.push(e);
        }
        out
    }

    /// Append an entry to the session log, as the replay fixtures do.
    fn append(&self, e: &SessionEntry) {
        self.store.append(&self.session_id, e).unwrap();
    }

    fn log_path(&self) -> PathBuf {
        self.store
            .data_root()
            .session_dir(&self.session_id)
            .join("session.jsonl")
    }

    /// Make the session log unappendable (a directory sits at its path),
    /// returning the saved contents for [`Harness::heal_log`]. One
    /// definition on purpose: a drifted hand copy that forgot the
    /// create_dir would let the append recreate the file and silently
    /// test a weaker failure than intended (tenth round).
    fn break_log(&self) -> String {
        let log = self.log_path();
        let saved = std::fs::read_to_string(&log).unwrap();
        std::fs::remove_file(&log).unwrap();
        std::fs::create_dir(&log).unwrap();
        saved
    }

    /// Undo [`Harness::break_log`], restoring the saved contents.
    fn heal_log(&self, saved: String) {
        let log = self.log_path();
        std::fs::remove_dir(&log).unwrap();
        std::fs::write(&log, saved).unwrap();
    }

    /// The OPEN card's request id — the NEWEST PermissionRequest in the
    /// drained buffer. A drain window can span a re-present, and then the
    /// last request is the one on screen; taking the first named the
    /// superseded card (eleventh round).
    fn parked_request_id(&mut self) -> String {
        self.drain_events()
            .iter()
            .rev()
            .find_map(|e| match e {
                AgentEvent::PermissionRequest { request_id, .. } => Some(request_id.clone()),
                _ => None,
            })
            .expect("a card parked")
    }

    /// The mock server rejects histories a real provider would reject; any
    /// rejection means we built an invalid wire history.
    async fn assert_no_rejections(&self) {
        let rejections = self.server.rejections().await;
        assert!(
            rejections.is_empty(),
            "server rejected the request history: {rejections:?}"
        );
    }
}

#[tokio::test]
async fn multi_tool_turn_executes_reads_automatically() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::two_tool_calls(
                (
                    "c1",
                    "read_file",
                    &json!({"path": g.join("a.txt").to_string_lossy()}),
                ),
                ("c2", "list_dir", &json!({"path": g.to_string_lossy()})),
            ),
            MockTurn::text("Both done."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("a.txt"), "alpha").unwrap();

    h.rt.send_message("look around").unwrap();
    let status = h.rt.run_until_blocked().await.unwrap();
    assert_eq!(status, SessionStatus::Idle);

    let entries = h.entries();
    let tool_oks = entries
        .iter()
        .filter(|e| {
            matches!(
                e,
                SessionEntry::Tool {
                    status: ToolResultStatus::Ok,
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        tool_oks, 2,
        "both read-tier calls executed without approval"
    );

    // Second model request carried both tool results back.
    let requests = h.server.requests().await;
    assert_eq!(requests.len(), 2);
    let roles: Vec<&str> = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles.iter().filter(|r| **r == "tool").count(), 2);

    let events = h.drain_events();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolStarted { .. }))
            .count(),
        2
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::TurnFinished {
            action_count: 2,
            ..
        }
    )));
}

/// The frontend re-attaches a reopened view to a run in flight by the
/// steps the engine has persisted, so every persisted assistant step must
/// be announced with its entry id — in log order, and before that step's
/// calls dispatch — on every path through the persist funnel. Two tool
/// steps and a text step here, and the interleave is pinned per step:
/// before a step's ToolStarted, that step's marker (and every earlier
/// one) has already been announced.
#[tokio::test]
async fn every_persisted_step_is_announced_before_its_calls_dispatch() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "c1",
                "read_file",
                &json!({"path": g.join("a.txt").to_string_lossy()}),
            ),
            MockTurn::tool_call("c2", "list_dir", &json!({"path": g.to_string_lossy()})),
            MockTurn::text("Read it."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("a.txt"), "alpha").unwrap();
    h.rt.send_message("read a.txt").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);

    let events = h.drain_events();
    let announced: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::StepPersisted { entry_id } => Some(entry_id.as_str()),
            _ => None,
        })
        .collect();
    let entries = h.entries();
    let persisted: Vec<&str> = entries
        .iter()
        .filter_map(|e| match e {
            SessionEntry::Assistant { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(announced, persisted, "every assistant step, in log order");
    assert_eq!(announced.len(), 3);

    // Per step: the n-th ToolStarted can only follow the n-th marker.
    let mut markers = 0;
    let mut calls = 0;
    for e in &events {
        match e {
            AgentEvent::StepPersisted { .. } => markers += 1,
            AgentEvent::ToolStarted { call_id, .. } => {
                calls += 1;
                assert!(
                    markers >= calls,
                    "{call_id} dispatched before its step was announced ({markers} markers, {calls} calls)"
                );
            }
            _ => {}
        }
    }
    assert_eq!(calls, 2);
}

/// Settings promises a profile's instructions are "added at the start of
/// every task run under this profile". They were saved to disk and never
/// sent — no code path read them. Assert against the actual wire request.
#[tokio::test]
async fn profile_instructions_reach_the_model() {
    let mut h = Harness::start(
        vec![MockTurn::text("Understood.")],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.reload_with_profile(
        PermissionMode::AskToMakeChanges,
        "Always cite sources and prefer primary literature.",
    );

    h.rt.send_message("summarise this").unwrap();
    h.rt.run_until_blocked().await.unwrap();

    let requests = h.server.requests().await;
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert_eq!(requests[0]["messages"][0]["role"], "system");
    assert!(
        system.contains("Always cite sources and prefer primary literature."),
        "the profile's instructions never reached the model: {system}"
    );
    h.assert_no_rejections().await;
}

struct FakeSearch;

#[async_trait::async_trait]
impl SearchProvider for FakeSearch {
    fn kind(&self) -> SearchKind {
        SearchKind::Exa
    }
    async fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>, SearchError> {
        Ok(vec![SearchHit {
            title: "Cocoa report".into(),
            url: "https://example.com/cocoa".into(),
            snippet: format!("about {}", query.query),
            published: Some("2026-09-01".into()),
        }])
    }
    async fn read(&self, url: &str) -> Result<Page, SearchError> {
        Ok(Page {
            url: url.into(),
            title: Some("Cocoa report".into()),
            text: format!("Full text read through the provider for {url}"),
            published: None,
        })
    }
}

fn web_registry() -> Arc<ToolRegistry> {
    Arc::new(ToolRegistry::standard().with_web(Arc::new(FakeSearch)))
}

fn searches(count: usize) -> Vec<MockTurn> {
    (0..count)
        .map(|i| {
            MockTurn::tool_call(
                &format!("s{i}"),
                "web_search",
                &json!({"query": format!("question {i}")}),
            )
        })
        .collect()
}

fn check_in(events: &[AgentEvent]) -> Option<(Option<u32>, bool, RiskTier)> {
    events.iter().find_map(|e| match e {
        AgentEvent::PermissionRequest {
            paused_after,
            can_remember,
            tier,
            ..
        } => Some((*paused_after, *can_remember, *tier)),
        _ => None,
    })
}

/// The live run behind this: a task kept searching and reading until it was
/// stopped by hand. The 21st web action stops on a card, whose approval
/// outlasts the rebuilt engine and covers the rest of the run.
#[tokio::test]
async fn a_long_run_of_web_actions_stops_to_check_in_and_one_approval_covers_the_rest() {
    let mode = PermissionMode::AskToMakeChanges;
    let mut turns = searches(23);
    turns.push(MockTurn::text("Here is what I found."));
    let mut h = Harness::start(turns, mode).await;
    h.reload_full(mode, "", web_registry(), false);

    h.rt.send_message("research this").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert_eq!(
        check_in(&h.drain_events()),
        Some((Some(WEB_PAUSE_THRESHOLD), false, RiskTier::Network))
    );
    assert_eq!(
        h.entries()
            .iter()
            .filter(|e| matches!(e, SessionEntry::Tool { .. }))
            .count(),
        20
    );

    // Quit and reopen: the same card, the same count.
    h.reload_full(mode, "", web_registry(), false);
    assert_eq!(h.rt.gate().web_actions(), WEB_PAUSE_THRESHOLD);
    assert_eq!(
        h.rt.resume().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert_eq!(
        check_in(&h.drain_events()),
        Some((Some(WEB_PAUSE_THRESHOLD), false, RiskTier::Network))
    );

    // Answered on a rebuilt engine, as the app answers every card.
    h.reload_full(mode, "", web_registry(), false);
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    let events = h.drain_events();
    assert_eq!(check_in(&events), None, "no second card in this run");
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::TurnFinished {
            action_count: 23,
            ..
        }
    )));
}

/// The two pauses stay apart through a live run and a rebuilt engine:
/// approving more web reading leaves the file-change flag alone. Read while
/// the run is parked, since a run's end clears both.
#[tokio::test]
async fn approving_the_web_check_in_leaves_the_file_change_pause_alone() {
    let mode = PermissionMode::AskToMakeChanges;
    let mut h = Harness::start_scripted(mode, |g| {
        let mut turns = searches(21);
        turns.push(MockTurn::tool_call(
            "w1",
            "write_file",
            &json!({"path": g.join("notes.md").to_string_lossy(), "content": "a"}),
        ));
        turns.push(MockTurn::text("Done."));
        turns
    })
    .await;
    h.reload_full(mode, "", web_registry(), false);

    h.rt.send_message("research and save").unwrap();
    h.rt.run_until_blocked().await.unwrap();
    assert!(!h.rt.gate().is_web_resumed());

    h.reload_full(mode, "", web_registry(), false);
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingApproval,
        "parked on the write's own card"
    );
    assert!(h.rt.gate().is_web_resumed());
    assert!(!h.rt.gate().is_bulk_resumed());

    h.reload_full(mode, "", web_registry(), false);
    assert!(h.rt.gate().is_web_resumed());
    assert!(!h.rt.gate().is_bulk_resumed());
    assert_eq!(h.rt.gate().web_actions(), WEB_PAUSE_THRESHOLD);

    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
}

/// Declining leaves the limit in place: another web action, another card.
#[tokio::test]
async fn declining_the_web_check_in_does_not_let_the_next_action_through() {
    let mode = PermissionMode::AskToMakeChanges;
    let mut turns = searches(22);
    turns.push(MockTurn::text("I'll work with what I have."));
    let mut h = Harness::start(turns, mode).await;
    h.reload_full(mode, "", web_registry(), false);

    h.rt.send_message("research this").unwrap();
    h.rt.run_until_blocked().await.unwrap();
    h.drain_events();

    h.reload_full(mode, "", web_registry(), false);
    assert_eq!(
        h.rt.resolve_approval(None, false, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingApproval,
        "the model's next web action asks again"
    );
    assert_eq!(
        check_in(&h.drain_events()),
        Some((Some(WEB_PAUSE_THRESHOLD), false, RiskTier::Network))
    );

    h.reload_full(mode, "", web_registry(), false);
    assert_eq!(
        h.rt.resolve_approval(None, false, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
}

/// Each run has its own budget.
#[tokio::test]
async fn the_next_run_starts_with_a_fresh_count_of_web_actions() {
    let mode = PermissionMode::AskToMakeChanges;
    let mut turns = searches(15);
    turns.push(MockTurn::text("First answer."));
    turns.extend(searches(15));
    turns.push(MockTurn::text("Second answer."));
    let mut h = Harness::start(turns, mode).await;
    h.reload_full(mode, "", web_registry(), false);

    h.rt.send_message("first").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    h.reload_full(mode, "", web_registry(), false);
    h.rt.send_message("second").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    assert_eq!(check_in(&h.drain_events()), None);
}

fn tool_names(request: &serde_json::Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .map(|t| t["function"]["name"].as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn the_web_section_and_the_web_tools_follow_what_the_host_registered() {
    let mut h = Harness::start(
        vec![
            MockTurn::text("one"),
            MockTurn::text("two"),
            MockTurn::text("three"),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("first").unwrap();
    h.rt.run_until_blocked().await.unwrap();

    h.reload_full(
        PermissionMode::AskToMakeChanges,
        "",
        Arc::new(ToolRegistry::standard()),
        true,
    );
    h.rt.send_message("second").unwrap();
    h.rt.run_until_blocked().await.unwrap();

    h.reload_full(PermissionMode::AskToMakeChanges, "", web_registry(), false);
    h.rt.send_message("third").unwrap();
    h.rt.run_until_blocked().await.unwrap();

    let requests = h.server.requests().await;
    let system = |i: usize| requests[i]["messages"][0]["content"].as_str().unwrap();

    assert!(system(0).contains("You have no web access in this session"));
    assert!(!tool_names(&requests[0]).iter().any(|n| n == "web_search"));

    assert!(system(1).contains("Your model provider retrieves web content on your behalf"));
    assert!(!tool_names(&requests[1]).iter().any(|n| n == "web_search"));

    assert!(system(2).contains("Use web_search for anything time-sensitive"));
    let names = tool_names(&requests[2]);
    assert!(names.iter().any(|n| n == "web_search"), "{names:?}");
    assert!(names.iter().any(|n| n == "web_fetch"), "{names:?}");
    h.assert_no_rejections().await;
}

#[tokio::test]
async fn a_web_search_runs_unasked_when_only_changes_ask() {
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call("s1", "web_search", &json!({"query": "cocoa prices"})),
            MockTurn::text("Cocoa is up."),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.reload_full(PermissionMode::AskToMakeChanges, "", web_registry(), false);

    h.rt.send_message("what are cocoa prices doing").unwrap();
    let status = h.rt.run_until_blocked().await.unwrap();
    assert_eq!(status, SessionStatus::Idle);
    assert!(
        !h.drain_events()
            .iter()
            .any(|e| matches!(e, AgentEvent::PermissionRequest { .. })),
        "a search is a read: no card"
    );

    let requests = h.server.requests().await;
    let tool_msg = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap();
    let content = tool_msg["content"].as_str().unwrap();
    assert!(content.contains("Cocoa report"), "{content}");
    assert!(content.contains("https://example.com/cocoa"), "{content}");
    assert!(content.contains("about cocoa prices"), "{content}");
    assert!(content.contains("\"provider\":\"Exa\""), "{content}");
    h.assert_no_rejections().await;
}

#[tokio::test]
async fn a_web_search_parks_on_a_card_when_everything_asks() {
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call("s1", "web_search", &json!({"query": "cocoa prices"})),
            MockTurn::text("Cocoa is up."),
        ],
        PermissionMode::AskEveryTime,
    )
    .await;
    h.reload_full(PermissionMode::AskEveryTime, "", web_registry(), false);

    h.rt.send_message("what are cocoa prices doing").unwrap();
    let status = h.rt.run_until_blocked().await.unwrap();
    assert_eq!(status, SessionStatus::AwaitingApproval);
    let card = h.drain_events().into_iter().find_map(|e| match e {
        AgentEvent::PermissionRequest {
            tier,
            summary,
            can_remember,
            ..
        } => Some((tier, summary, can_remember)),
        _ => None,
    });
    let (tier, summary, can_remember) = card.expect("a card parked");
    assert_eq!(tier, RiskTier::Network);
    assert_eq!(summary, "Search the web for “cocoa prices”");
    assert!(can_remember);
    assert_eq!(h.server.request_count(), 1, "nothing ran before the answer");

    h.reload_full(PermissionMode::AskEveryTime, "", web_registry(), false);
    let status =
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap();
    assert_eq!(status, SessionStatus::Idle);
    assert!(h.tool_result("s1").contains("Cocoa report"));
    h.assert_no_rejections().await;
}

#[tokio::test]
async fn a_page_read_card_offers_no_always_allow_and_a_second_read_parks_again() {
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call("f1", "web_fetch", &json!({"url": "https://example.com/a"})),
            MockTurn::tool_call("f2", "web_fetch", &json!({"url": "https://example.com/b"})),
            MockTurn::text("Done."),
        ],
        PermissionMode::AskEveryTime,
    )
    .await;
    h.reload_full(PermissionMode::AskEveryTime, "", web_registry(), false);

    h.rt.send_message("read those").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let card = h.drain_events().into_iter().find_map(|e| match e {
        AgentEvent::PermissionRequest {
            tool,
            can_remember,
            summary,
            ..
        } => Some((tool, can_remember, summary)),
        _ => None,
    });
    let (tool, can_remember, summary) = card.expect("a card parked");
    assert_eq!(tool, "web_fetch");
    assert!(!can_remember, "a page read is judged one URL at a time");
    assert_eq!(summary, "Read https://example.com/a");

    h.reload_full(PermissionMode::AskEveryTime, "", web_registry(), false);
    let status = h.rt.resolve_approval(None, true, None, true).await.unwrap();
    assert_eq!(
        status,
        SessionStatus::AwaitingApproval,
        "the second read parks even though the first answer asked to remember"
    );
    let second = h.drain_events().into_iter().find_map(|e| match e {
        AgentEvent::PermissionRequest { summary, .. } => Some(summary),
        _ => None,
    });
    assert_eq!(second.as_deref(), Some("Read https://example.com/b"));
    assert!(
        h.tool_result("f1")
            .contains("Full text read through the provider for https://example.com/a"),
        "the approved read went through the provider"
    );
    h.assert_no_rejections().await;
}

#[tokio::test]
async fn write_parks_for_approval_then_executes_in_decision_order() {
    let target_rel = "out/report.md";
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("out/report.md").to_string_lossy(), "content": "# Report\nBody."}),
            ),
            MockTurn::text("Saved the report."),
        ]
    })
    .await;

    h.rt.send_message("write the report").unwrap();
    let status = h.rt.run_until_blocked().await.unwrap();
    assert_eq!(status, SessionStatus::AwaitingApproval);
    assert!(
        !h.grant.path().join(target_rel).exists(),
        "nothing written before approval"
    );

    let events = h.drain_events();
    let req = events.iter().find_map(|e| match e {
        AgentEvent::PermissionRequest {
            tier,
            destructive,
            can_remember,
            summary,
            ..
        } => Some((*tier, *destructive, *can_remember, summary.clone())),
        _ => None,
    });
    let (tier, destructive, can_remember, summary) = req.expect("permission request emitted");
    assert_eq!(tier, RiskTier::Write);
    assert!(!destructive);
    assert!(can_remember);
    assert!(summary.contains("report.md"));

    let status =
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap();
    assert_eq!(status, SessionStatus::Idle);
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join(target_rel)).unwrap(),
        "# Report\nBody."
    );

    // Decision-before-execution ordering in the log.
    let entries = h.entries();
    let decision_pos = entries
        .iter()
        .position(|e| matches!(e, SessionEntry::ApprovalDecision { .. }))
        .unwrap();
    let result_pos = entries
        .iter()
        .position(|e| matches!(e, SessionEntry::Tool { call_id, .. } if call_id == "w1"))
        .unwrap();
    assert!(decision_pos < result_pos);
}

/// The live run behind this: four cards ended with "1 action" over four
/// rows, because every answer rebuilds the runtime. The receipt counts the
/// rows the run leaves, the declined one too.
#[tokio::test]
async fn receipt_counts_every_row_of_a_run_that_parked_on_several_cards() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let write = |id: &str, name: &str| {
            MockTurn::tool_call(
                id,
                "write_file",
                &json!({"path": g.join(name).to_string_lossy(), "content": "a"}),
            )
        };
        vec![
            write("w1", "a.md"),
            write("w2", "b.md"),
            write("w3", "c.md"),
            MockTurn::text("Done."),
        ]
    })
    .await;

    h.rt.send_message("write them").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    for approved in [true, false] {
        h.reload(PermissionMode::AskToMakeChanges);
        assert_eq!(
            h.rt.resolve_approval(None, approved, None, false)
                .await
                .unwrap(),
            SessionStatus::AwaitingApproval
        );
    }
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );

    let receipts: Vec<u32> = h
        .drain_events()
        .iter()
        .filter_map(|e| match e {
            AgentEvent::TurnFinished { action_count, .. } => Some(*action_count),
            _ => None,
        })
        .collect();
    assert_eq!(receipts, [3]);
}

/// A long document cut off inside its tool call: no error, nothing written,
/// the step logged as stopped at the length limit rather than by the user.
#[tokio::test]
async fn a_tool_call_the_length_limit_cut_ends_the_run_with_a_length_stop() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn {
                chunks: vec![
                    SseChunk::ToolCallDelta {
                        index: Some(0),
                        id: Some("w1".into()),
                        name: Some("write_file".into()),
                        args_fragment: format!(
                            r#"{{"path":"{}","content":"The first ha"#,
                            g.join("report.md").to_string_lossy()
                        ),
                    },
                    SseChunk::FinishReason("length".into()),
                    SseChunk::Done,
                ],
            },
            MockTurn::text("It was cut off, so I'll write it in smaller pieces."),
        ]
    })
    .await;

    h.rt.send_message("write the report").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    assert!(
        !h.drain_events()
            .iter()
            .any(|e| matches!(e, AgentEvent::Error { .. }))
    );
    assert!(!h.grant.path().join("report.md").exists());
    let step = h
        .store
        .entries(&h.session_id)
        .unwrap()
        .into_iter()
        .find_map(|e| match e {
            SessionEntry::Assistant {
                stop,
                interrupted,
                tool_calls,
                ..
            } => Some((stop, interrupted, tool_calls.len())),
            _ => None,
        });
    assert_eq!(
        step,
        Some((Some(edge_core::protocol::StopReason::Length), false, 0))
    );

    // What the review found: the next request must tell the model that the
    // limit stopped it and that the action it was writing did not run.
    h.rt.send_message("continue").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    let requests = h.server.requests().await;
    let next = requests.last().unwrap();
    let replies: Vec<&str> = next["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert_eq!(replies, [edge_core::storage::replay::LENGTH_LIMIT_NOTE]);
    assert!(
        next["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains(edge_core::storage::replay::LENGTH_LIMIT_NOTE),
        "the system prompt explains the note"
    );
}

/// The sentence for the user reaches the card in the call's arguments, the
/// same on the card a rebuilt runtime shows again.
#[tokio::test]
async fn a_card_carries_the_model_s_reason_live_and_when_shown_again() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({
                    "path": g.join("a.md").to_string_lossy(),
                    "content": "a",
                    "reason": "Saving your notes",
                }),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let reason_on_card = |events: Vec<AgentEvent>| {
        events.iter().find_map(|e| match e {
            AgentEvent::PermissionRequest { args, .. } => args["reason"].as_str().map(String::from),
            _ => None,
        })
    };

    h.rt.send_message("save them").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert_eq!(
        reason_on_card(h.drain_events()).as_deref(),
        Some("Saving your notes")
    );

    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.resume().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert_eq!(
        reason_on_card(h.drain_events()).as_deref(),
        Some("Saving your notes")
    );
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("a.md")).unwrap(),
        "a"
    );
}

/// The app rebuilds the runtime for every IPC command, so an approval is
/// resolved on a runtime whose run clock hasn't started yet. The action
/// counter used to be zeroed when the loop started — erasing the approved
/// call from the "Worked for … · N actions" receipt.
#[tokio::test]
async fn receipt_counts_work_done_on_the_resume_path() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("out/a.md").to_string_lossy(), "content": "a"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;

    h.rt.send_message("write it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );

    // Fresh runtime for the decision, exactly as the app resolves it.
    h.reload(PermissionMode::AskToMakeChanges);
    let status =
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap();
    assert_eq!(status, SessionStatus::Idle);

    let events = h.drain_events();
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::TurnFinished {
                action_count: 1,
                ..
            }
        )),
        "the approved write must appear in the receipt"
    );
}

#[tokio::test]
async fn denial_with_message_reaches_the_model() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("draft.md").to_string_lossy(), "content": "x"}),
            ),
            MockTurn::text("Understood, I'll hold off."),
        ]
    })
    .await;

    h.rt.send_message("write something").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );

    let status =
        h.rt.resolve_approval(
            None,
            false,
            Some("Put it in notes.md instead".into()),
            false,
        )
        .await
        .unwrap();
    assert_eq!(status, SessionStatus::Idle);
    assert!(!h.grant.path().join("draft.md").exists());

    // The denied result is in the log…
    assert!(h.entries().iter().any(|e| matches!(
        e,
        SessionEntry::Tool {
            status: ToolResultStatus::Denied,
            ..
        }
    )));
    // …and the model actually saw the denial text in the follow-up request.
    let requests = h.server.requests().await;
    let follow_up = requests[1]["messages"].as_array().unwrap();
    let tool_msg = follow_up.iter().find(|m| m["role"] == "tool").unwrap();
    let content = tool_msg["content"].as_str().unwrap();
    assert!(content.contains("denied_by_user"));
    assert!(content.contains("notes.md instead"));
}

#[tokio::test]
async fn ask_user_parks_and_answers_flow_back() {
    let questions = json!({
        "questions": [{
            "question": "How long should the summary be?",
            "header": "Length",
            "options": [
                {"label": "One page (Recommended)", "description": "Key points only"},
                {"label": "Detailed", "description": "Full write-up"}
            ]
        }]
    });
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call("q1", "ask_user", &questions),
            MockTurn::text("One page it is."),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;

    h.rt.send_message("summarize my notes").unwrap();
    let status = h.rt.run_until_blocked().await.unwrap();
    assert_eq!(status, SessionStatus::AwaitingAnswer);
    assert!(
        h.drain_events()
            .iter()
            .any(|e| matches!(e, AgentEvent::AskUser { .. }))
    );

    let answers = json!({"How long should the summary be?": "One page (Recommended)"});
    let status =
        h.rt.answer_question(None, Some(answers.clone()))
            .await
            .unwrap();
    assert_eq!(status, SessionStatus::Idle);

    // The answer landed as the ask_user call's tool result…
    assert!(h.entries().iter().any(|e| matches!(
        e,
        SessionEntry::Tool { call_id, result, .. }
            if call_id == "q1" && result["answers"] == answers
    )));
    // …and reached the model.
    let requests = h.server.requests().await;
    let content = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(content.contains("One page"));
}

#[tokio::test]
async fn message_sent_while_parked_is_queued_and_joins_next_turn() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("doc.md").to_string_lossy(), "content": "hello"}),
            ),
            MockTurn::text("Done, with the title."),
        ]
    })
    .await;

    h.rt.send_message("write doc.md").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );

    // User keeps typing while the approval card is up.
    h.rt.send_message("also add a title at the top").unwrap();
    assert!(h.entries().iter().any(|e| matches!(
        e,
        SessionEntry::User { queued: true, content, .. } if content.contains("title")
    )));

    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );

    let requests = h.server.requests().await;
    let last = requests.last().unwrap()["messages"]
        .as_array()
        .unwrap()
        .clone();
    let users: Vec<&str> = last
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert!(
        users.iter().any(|u| u.contains("add a title")),
        "queued message joined the turn"
    );
    // …and it did not wedge itself between the tool call and its result.
    h.assert_no_rejections().await;
}

/// A queued user entry, as the host appends one behind a live run.
fn queued_entry(content: &str) -> SessionEntry {
    SessionEntry::User {
        id: edge_core::storage::new_id(),
        ts: edge_core::storage::now_ms(),
        content: content.into(),
        queued: true,
        skill_hints: Default::default(),
    }
}

fn user_ids(entries: &[SessionEntry]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|e| match e {
            SessionEntry::User { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

fn markers(entries: &[SessionEntry]) -> Vec<Option<String>> {
    entries
        .iter()
        .filter_map(|e| match e {
            SessionEntry::Assistant {
                answers_through, ..
            } => Some(answers_through.clone()),
            _ => None,
        })
        .collect()
}

/// A message sent while the reply STREAMS lands in the log before that
/// reply's entry, which never saw it. It must join the next turn — not be
/// read back as already answered.
#[tokio::test]
async fn message_sent_while_the_reply_streams_joins_the_next_turn() {
    // Each fragment waits 250 ms, so the stream is open for about a
    // second; the append lands at 150 ms. The log order is asserted
    // below, so a slip of the timing fails loudly instead of passing on
    // the ordinary post-step case (queueing unit review).
    let mut h = Harness::start(
        vec![
            MockTurn::slow_text("first reply, streaming slowly", 250),
            MockTurn::text("second reply, with the title"),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("write doc.md").unwrap();

    // The host appends the queued message mid-stream.
    let store = h.store.clone();
    let session = h.session_id.clone();
    let appended = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        store
            .append(&session, &queued_entry("also add a title"))
            .unwrap();
    });
    let status = h.rt.run_until_blocked().await.unwrap();
    appended.await.unwrap();
    assert_eq!(status, SessionStatus::Idle);

    let entries = h.entries();
    let ids = user_ids(&entries);
    assert_eq!(ids.len(), 2);
    let queued_at = entries
        .iter()
        .position(|e| matches!(e, SessionEntry::User { queued: true, .. }))
        .unwrap();
    let first_step_at = entries
        .iter()
        .position(|e| matches!(e, SessionEntry::Assistant { .. }))
        .unwrap();
    assert!(
        queued_at < first_step_at,
        "the queued message landed before the first reply's entry: {entries:?}"
    );
    assert_eq!(
        markers(&entries),
        vec![Some(ids[0].clone()), Some(ids[1].clone())],
        "each step records the newest message its request held"
    );

    let requests = h.server.requests().await;
    assert_eq!(requests.len(), 2, "the queued message earned a second turn");
    let second = requests[1]["messages"].as_array().unwrap();
    let roles: Vec<&str> = second.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(
        &roles[1..],
        ["user", "assistant", "user"],
        "the queued message follows the reply that never saw it"
    );
    assert_eq!(second.last().unwrap()["content"], "also add a title");

    // The turn-start events announce what each request held.
    let announced: Vec<Option<String>> = h
        .drain_events()
        .into_iter()
        .filter_map(|e| match e {
            AgentEvent::TurnStarted {
                answers_through, ..
            } => Some(answers_through),
            _ => None,
        })
        .collect();
    assert_eq!(announced, vec![Some(ids[0].clone()), Some(ids[1].clone())]);
    h.assert_no_rejections().await;
}

/// A Stop ends the run it interrupted and nothing more: what was queued
/// behind the stopped reply waits, and the next run answers it.
#[tokio::test]
async fn a_stop_leaves_the_queued_message_for_the_next_run() {
    let mut h = Harness::start(
        vec![
            MockTurn::slow_text("this reply gets stopped", 60),
            MockTurn::text("now the title"),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("write doc.md").unwrap();

    let store = h.store.clone();
    let session = h.session_id.clone();
    let token = h.rt.cancel_token();
    let side = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        store
            .append(&session, &queued_entry("also add a title"))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        token.cancel();
    });
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    side.await.unwrap();

    let entries = h.entries();
    let ids = user_ids(&entries);
    let last_step = entries
        .iter()
        .rev()
        .find(|e| matches!(e, SessionEntry::Assistant { .. }));
    assert!(
        matches!(last_step, Some(SessionEntry::Assistant { interrupted: true, answers_through: Some(m), .. }) if *m == ids[0]),
        "the stopped step still records what it saw: {entries:?}"
    );
    assert_eq!(h.server.requests().await.len(), 1, "a Stop does not run on");
    assert_eq!(
        edge_core::storage::replay::replay(&entries).unanswered_users,
        vec![ids[1].clone()],
        "the queued message is still waiting"
    );

    // The next run — a fresh message, as the composer sends one, in a
    // runtime rebuilt as the app rebuilds one per drive — answers both,
    // the queued one first.
    h.reload(PermissionMode::AskToMakeChanges);
    h.rt.send_message("and a footer").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    let requests = h.server.requests().await;
    let second = requests[1]["messages"].as_array().unwrap();
    let tail: Vec<&str> = second[second.len() - 3..]
        .iter()
        .map(|m| m["content"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(
        tail,
        [
            "this reply gets stopped\n\n[This reply was cut off here.]",
            "also add a title",
            "and a footer"
        ],
        "the stopped reply is marked cut off; the queued message follows it"
    );
    h.assert_no_rejections().await;
}

/// The host finishes a quiet run itself, so it can do so under the lock its
/// message appends take. A message that lands between the loop's last
/// read and that finish is found by `needs_turn` and answered by the same
/// run; only a run that is truly quiet is finished — with its receipt.
#[tokio::test]
async fn a_quiet_run_is_finished_by_the_host_after_a_last_look_at_the_log() {
    let mut h = Harness::start(
        vec![MockTurn::text("first"), MockTurn::text("second")],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("go").unwrap();
    assert_eq!(h.rt.run_until_quiet().await.unwrap(), RunOutcome::Quiet);
    assert_eq!(
        h.store.load_meta(&h.session_id).unwrap().status,
        SessionStatus::Running,
        "quiet is not finished: the status is the host's to settle"
    );
    assert!(
        !h.drain_events()
            .iter()
            .any(|e| matches!(e, AgentEvent::TurnFinished { .. })),
        "no receipt before the host's decision"
    );

    // The race: a message appended after the last read, before the finish.
    h.append(&queued_entry("one more thing"));
    assert!(h.rt.needs_turn().unwrap(), "the last look finds it");
    assert_eq!(h.rt.run_until_quiet().await.unwrap(), RunOutcome::Quiet);
    assert_eq!(
        h.server.requests().await.len(),
        2,
        "the same run answered it"
    );

    assert!(!h.rt.needs_turn().unwrap());
    assert_eq!(h.rt.finish_run().unwrap(), SessionStatus::Idle);
    assert_eq!(
        h.store.load_meta(&h.session_id).unwrap().status,
        SessionStatus::Idle
    );
    assert_eq!(
        h.drain_events()
            .iter()
            .filter(|e| matches!(e, AgentEvent::TurnFinished { .. }))
            .count(),
        1,
        "one receipt, for the whole run"
    );
    h.assert_no_rejections().await;
}

/// A Stop pressed while an approved tool runs is honoured once the tool
/// is done: the run ends there instead of going on to the next request,
/// and the token is not swapped out under the host's copy.
#[tokio::test]
async fn a_stop_during_an_approved_tool_ends_the_run_after_it() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("doc.md").to_string_lossy(), "content": "hello"}),
            ),
            MockTurn::text("never requested"),
        ]
    })
    .await;
    h.rt.send_message("write doc.md").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    // The host's clone of the token: Stop lands while the tool runs.
    let token = h.rt.cancel_token();
    token.cancel();
    h.drain_events();

    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert!(
        h.grant.path().join("doc.md").exists(),
        "the approved write ran"
    );
    assert_eq!(
        h.server.requests().await.len(),
        1,
        "the run did not go on to another request"
    );
    let events = h.drain_events();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::TurnFinished { .. })),
        "the run ended with its receipt"
    );
    assert!(
        h.rt.cancel_token().is_cancelled(),
        "the host's token still names this run"
    );
}

/// From the moment an approval is acted on, the status says running — a
/// quit while the tool works must read as interrupted, not as a card
/// still up over a settled log.
#[tokio::test]
async fn acting_on_an_approval_sets_running_before_the_tool_starts() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("doc.md").to_string_lossy(), "content": "hello"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    h.rt.send_message("write doc.md").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    h.drain_events();
    h.rt.resolve_approval(None, true, None, false)
        .await
        .unwrap();
    let events = h.drain_events();
    let running = events.iter().position(|e| {
        matches!(
            e,
            AgentEvent::TaskState {
                state: SessionStatus::Running
            }
        )
    });
    let started = events
        .iter()
        .position(|e| matches!(e, AgentEvent::ToolStarted { .. }));
    assert!(
        matches!((running, started), (Some(r), Some(t)) if r < t),
        "running is announced before the tool starts: {events:?}"
    );
}

fn run_ended_events(entries: &[SessionEntry]) -> usize {
    entries
        .iter()
        .filter(|e| matches!(e, SessionEntry::Event { kind, .. } if kind == "run_ended"))
        .count()
}

/// The host's question after a run ends: was a message logged AFTER the
/// run's recorded end? The finish appends a `run_ended` event; only a
/// message after it counts. One queued while the reply streamed or a
/// tool ran sits before the event and waits; so does the very message a
/// Stop cut short before any step landed.
#[tokio::test]
async fn only_a_message_logged_after_the_recorded_end_counts_as_sent_after_the_run() {
    // A Stop before any step: the stopped message is inside the mark.
    let mut h = Harness::start(
        vec![MockTurn::text("never requested")],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("reorganise the folder").unwrap();
    h.rt.cancel_token().cancel();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    assert!(
        !h.entries()
            .iter()
            .any(|e| matches!(e, SessionEntry::Assistant { .. })),
        "no step landed"
    );
    assert_eq!(run_ended_events(&h.entries()), 1, "the end was recorded");
    assert_eq!(h.server.requests().await.len(), 0);
    assert_eq!(
        h.rt.user_sent_after_finish().unwrap(),
        None,
        "the stopped message is not re-driven"
    );

    // A message logged after the recorded end counts.
    h.append(&queued_entry("sent after the stop"));
    let ids = user_ids(&h.entries());
    assert_eq!(
        h.rt.user_sent_after_finish().unwrap().as_deref(),
        Some(ids[1].as_str())
    );

    // A message queued while the reply streamed, then a Stop: inside the
    // mark, so it waits for the next send.
    let mut h = Harness::start(
        vec![MockTurn::slow_text("this reply gets stopped", 60)],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("write doc.md").unwrap();
    let store = h.store.clone();
    let session = h.session_id.clone();
    let token = h.rt.cancel_token();
    let side = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        store
            .append(&session, &queued_entry("also add a title"))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        token.cancel();
    });
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    side.await.unwrap();
    assert_eq!(h.rt.user_sent_after_finish().unwrap(), None);

    // Driving on after a Stop needs a live token, and the host gets it.
    let fresh = h.rt.restart_cancel();
    assert!(!fresh.is_cancelled());
    assert!(!h.rt.cancel_token().is_cancelled());
}

/// A parked status on disk must always mean an open card in the log —
/// that status decides whether the next message queues behind a card.
/// So "running" is written BEFORE the entry that settles the card: a
/// failed decision write then leaves "running" over a card the log still
/// holds, which a rebuilt runtime reads straight back as parked; and a
/// failed status write leaves the card open in memory and in the log.
#[tokio::test]
async fn a_parked_status_always_means_an_open_card() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("doc.md").to_string_lossy(), "content": "hello"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    h.rt.send_message("write doc.md").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );

    // The status write fails (the session directory refuses new files):
    // nothing settles, the card stays open, in memory as on disk.
    let dir = h.store.data_root().session_dir(&h.session_id);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let failed = h.rt.resolve_approval(None, true, None, false).await;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(failed.is_err());
    assert_eq!(h.rt.status(), SessionStatus::AwaitingApproval);
    assert!(
        !h.entries()
            .iter()
            .any(|e| matches!(e, SessionEntry::ApprovalDecision { .. })),
        "no decision landed"
    );
    assert_eq!(
        h.store.load_meta(&h.session_id).unwrap().status,
        SessionStatus::AwaitingApproval
    );

    // The decision write fails (the log refuses appends): "running" had
    // already landed, and the card is put back on disk with the card in
    // memory — an open card always has a parked status, so the next
    // message queues behind it rather than reading as fresh.
    let log = h.log_path();
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o444)).unwrap();
    h.drain_events();
    let failed = h.rt.resolve_approval(None, true, None, false).await;
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(failed.is_err());
    assert_eq!(h.rt.status(), SessionStatus::AwaitingApproval);
    assert_eq!(
        h.store.load_meta(&h.session_id).unwrap().status,
        SessionStatus::AwaitingApproval,
        "the card is open, so the status says parked"
    );
    // The restore announces nothing: a parked status with no card would
    // show the frontend's "card could not be loaded" affordance. It
    // re-reads the log after the error and rebuilds the card there.
    let announced: Vec<SessionStatus> = h
        .drain_events()
        .into_iter()
        .filter_map(|e| match e {
            AgentEvent::TaskState { state } => Some(state),
            _ => None,
        })
        .collect();
    assert_eq!(
        announced,
        vec![SessionStatus::Running],
        "only the running status was announced; the restore was silent"
    );
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(h.rt.status(), SessionStatus::AwaitingApproval);
    assert_eq!(
        h.rt.resume().await.unwrap(),
        SessionStatus::AwaitingApproval,
        "the card is re-presented from the log"
    );

    // The retry goes through.
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert!(h.grant.path().join("doc.md").exists());
}

/// A run whose end could not be recorded is never driven on from: with
/// no event to judge against, the check would read the run's own message
/// as sent after the end, and a dead model server with an unwritable log
/// looped forever (third-round review). Fail closed.
#[tokio::test]
async fn a_run_whose_end_was_not_recorded_never_drives_on() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = Harness::start(
        vec![MockTurn::text("never requested")],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("go").unwrap();
    let log = h.log_path();
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o444)).unwrap();
    h.rt.cancel_token().cancel();
    let status = h.rt.run_until_blocked().await;
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(status.unwrap(), SessionStatus::Idle, "the run still ends");
    assert_eq!(run_ended_events(&h.entries()), 0, "the end did not land");
    assert!(
        h.drain_events().iter().any(|e| matches!(
            e,
            AgentEvent::Error { message, recoverable: true } if message.contains("couldn't be written")
        )),
        "the user is told the log could not be written"
    );
    assert_eq!(
        h.rt.user_sent_after_finish().unwrap(),
        None,
        "no end on record: nothing can count as sent after it"
    );
    h.append(&queued_entry("even this"));
    assert_eq!(h.rt.user_sent_after_finish().unwrap(), None);
}

/// The fifth restore site: a degraded re-park whose own card cannot be
/// appended hands the ORIGINAL card back — with its parked status, like
/// the other four sites, since Running had landed at the top.
#[tokio::test]
async fn a_failed_repark_restores_the_original_card_with_its_status() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("locked.md").to_string_lossy(), "content": "new"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().join("locked.md");
    std::fs::write(&file, "original").unwrap();
    // Unreadable: the card-time clone fails, and so will the re-take.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    h.rt.send_message("rewrite").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let requests_before = h
        .entries()
        .iter()
        .filter(|e| matches!(e, SessionEntry::ApprovalRequest { .. }))
        .count();

    // Approving re-takes the clone, which fails, so the runtime re-parks a
    // degraded card — whose request cannot be appended.
    let log = h.log_path();
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o444)).unwrap();
    let failed = h.rt.resolve_approval(None, true, None, false).await;
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(failed.is_err(), "the degraded card could not be parked");
    assert_eq!(
        h.entries()
            .iter()
            .filter(|e| matches!(e, SessionEntry::ApprovalRequest { .. }))
            .count(),
        requests_before,
        "no new request landed"
    );
    assert_eq!(h.rt.status(), SessionStatus::AwaitingApproval);
    assert_eq!(
        h.store.load_meta(&h.session_id).unwrap().status,
        SessionStatus::AwaitingApproval,
        "the original card is back, with its status"
    );

    // The retry answers the original card and runs.
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
}

/// The target check's restore site: a check the log cannot answer (the
/// log is unreadable) hands the card back with its parked status.
#[tokio::test]
async fn a_failed_target_check_restores_the_card_with_its_status() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("doc.md").to_string_lossy(), "content": "replaced"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().join("doc.md");
    std::fs::write(&file, "original").unwrap();
    h.rt.send_message("rewrite doc.md").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );

    // The check reads the log to see whether the file was read in full;
    // an unreadable log is no answer, and the card comes back.
    let log = h.log_path();
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o000)).unwrap();
    let failed = h.rt.resolve_approval(None, true, None, false).await;
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(failed.is_err());
    assert_eq!(h.rt.status(), SessionStatus::AwaitingApproval);
    assert_eq!(
        h.store.load_meta(&h.session_id).unwrap().status,
        SessionStatus::AwaitingApproval
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "original");
}

/// A card re-presented after a crash (its decision already in the log)
/// is parked like any other, on disk as in memory, and a failed
/// resolution puts it back the same way. Whether a message queues behind
/// it is the log's call (the decided request has no result), never this
/// status's.
#[tokio::test]
async fn a_re_presented_card_is_parked_like_any_other() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("doc.md").to_string_lossy(), "content": "replaced"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().join("doc.md");
    std::fs::write(&file, "original").unwrap();
    h.rt.send_message("rewrite doc.md").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let request_id = h
        .entries()
        .iter()
        .find_map(|e| match e {
            SessionEntry::ApprovalRequest { id, .. } => Some(id.clone()),
            _ => None,
        })
        .unwrap();
    // The crash window: the decision landed, nothing ran, the app died.
    h.append(&SessionEntry::ApprovalDecision {
        request_id,
        ts: 9,
        decision: ApprovalOutcome::Approved,
        message: None,
        remember: false,
    });
    h.store
        .set_status(&h.session_id, SessionStatus::Running)
        .unwrap();
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.resume().await.unwrap(),
        SessionStatus::AwaitingApproval,
        "a write with an unknown outcome is asked again"
    );
    assert_eq!(h.rt.status(), SessionStatus::AwaitingApproval);
    assert_eq!(
        h.store.load_meta(&h.session_id).unwrap().status,
        SessionStatus::AwaitingApproval,
        "parked on disk as in memory"
    );

    let log = h.log_path();
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o000)).unwrap();
    let failed = h.rt.resolve_approval(None, true, None, false).await;
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(failed.is_err());
    assert_eq!(h.rt.status(), SessionStatus::AwaitingApproval);
    assert_eq!(
        h.store.load_meta(&h.session_id).unwrap().status,
        SessionStatus::AwaitingApproval,
        "the card came back with its status"
    );

    // The retry answers the card held in memory and runs.
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "replaced");
}

/// An ask_user call the validator rejects is answered with its error on
/// resume, as dispatch answers it — never parked: nothing could draw a
/// card for it, and a park nobody can answer is a task that never
/// replies again. Reached only when a crash fell between the step and
/// its dispatch.
#[tokio::test]
async fn an_unparsable_question_on_resume_is_answered_with_an_error_not_parked() {
    let mut h = Harness::start(
        vec![MockTurn::text("Fine, no questions.")],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("go").unwrap();
    let u1 = user_ids(&h.entries())[0].clone();
    h.append(&SessionEntry::Assistant {
        id: "a1".into(),
        ts: 2,
        content: None,
        tool_calls: vec![ToolCall {
            id: "q1".into(),
            name: "ask_user".into(),
            arguments: json!({"questions": "not a list"}),
        }],
        model: "mock-model".into(),
        usage: None,
        stop: None,
        interrupted: false,
        thinking: None,
        thinking_ms: None,
        answers_through: Some(u1),
    });
    h.store
        .set_status(&h.session_id, SessionStatus::Running)
        .unwrap();
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.status(),
        SessionStatus::AwaitingAnswer,
        "replay parks on the call"
    );

    assert_eq!(h.rt.resume().await.unwrap(), SessionStatus::Idle);
    assert!(
        h.entries().iter().any(|e| matches!(
            e,
            SessionEntry::Tool { call_id, status: ToolResultStatus::Error, .. } if call_id == "q1"
        )),
        "the call is answered with its error"
    );
    assert_eq!(
        h.store.load_meta(&h.session_id).unwrap().status,
        SessionStatus::Idle
    );
    assert!(
        !h.drain_events()
            .iter()
            .any(|e| matches!(e, AgentEvent::AskUser { .. })),
        "no card was announced"
    );
    assert_eq!(
        h.server.requests().await.len(),
        1,
        "the model was told and replied"
    );
}

/// The answer-record restore site: an answer the log refuses hands the
/// question back with its parked status.
#[tokio::test]
async fn a_failed_answer_record_restores_the_question_with_its_status() {
    use std::os::unix::fs::PermissionsExt;
    let questions = json!({
        "questions": [{
            "question": "How long should the summary be?",
            "header": "Length",
            "options": [
                {"label": "One page (Recommended)", "description": "Key points only"},
                {"label": "Detailed", "description": "Full write-up"}
            ]
        }]
    });
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call("q1", "ask_user", &questions),
            MockTurn::text("One page it is."),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("summarise").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingAnswer
    );
    let answers = json!({"How long should the summary be?": "One page (Recommended)"});
    let log = h.log_path();
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o444)).unwrap();
    let failed = h.rt.answer_question(None, Some(answers.clone())).await;
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(failed.is_err());
    assert_eq!(h.rt.status(), SessionStatus::AwaitingAnswer);
    assert_eq!(
        h.store.load_meta(&h.session_id).unwrap().status,
        SessionStatus::AwaitingAnswer
    );
    assert_eq!(
        h.rt.answer_question(None, Some(answers)).await.unwrap(),
        SessionStatus::Idle
    );
}

/// A run that started no turn and ran no action — a drive that found the
/// log already answered — records its end but earns no receipt.
#[tokio::test]
async fn a_run_that_did_nothing_records_its_end_without_a_receipt() {
    let mut h = Harness::start(
        vec![MockTurn::text("Done.")],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("go").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    assert_eq!(run_ended_events(&h.entries()), 1);
    assert_eq!(
        h.drain_events()
            .iter()
            .filter(|e| matches!(e, AgentEvent::TurnFinished { .. }))
            .count(),
        1
    );

    // Nothing left to do: a second drive ends at once.
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(h.rt.resume().await.unwrap(), SessionStatus::Idle);
    assert_eq!(h.server.requests().await.len(), 1, "no request was made");
    assert_eq!(
        run_ended_events(&h.entries()),
        2,
        "its end is still recorded"
    );
    assert!(
        !h.drain_events()
            .iter()
            .any(|e| matches!(e, AgentEvent::TurnFinished { .. })),
        "no receipt for a run that did nothing"
    );
}

/// A crash mid-run, then the user's next message: the budget a
/// remembered rule already spent is restored, not refilled (queueing
/// unit review — the new queued rule made that message a run boundary
/// before any run had started for it).
#[tokio::test]
async fn a_message_after_a_crash_does_not_refill_the_blast_radius_budget() {
    let mut h = Harness::start(vec![], PermissionMode::AskToMakeChanges).await;
    let write = |id: &str| ToolCall {
        id: id.into(),
        name: "write_file".into(),
        arguments: json!({"path": h.grant_path("a.md"), "content": "x"}),
    };
    let calls = vec![write("c1"), write("c2"), write("c3")];
    h.rt.send_message("tidy up").unwrap();
    let u1 = user_ids(&h.entries())[0].clone();
    h.append(&SessionEntry::Assistant {
        id: "a1".into(),
        ts: 2,
        content: None,
        tool_calls: calls,
        model: "mock-model".into(),
        usage: None,
        stop: None,
        interrupted: false,
        thinking: None,
        thinking_ms: None,
        answers_through: Some(u1),
    });
    for id in ["c1", "c2", "c3"] {
        h.append(&SessionEntry::Tool {
            call_id: id.into(),
            ts: 3,
            name: "write_file".into(),
            status: ToolResultStatus::Ok,
            result: json!({"ok": true}),
        });
    }
    // The crash: status left running. Then the user's fresh message.
    h.store
        .set_status(&h.session_id, SessionStatus::Running)
        .unwrap();
    h.rt.send_message("and now this").unwrap();
    assert!(
        !h.entries()
            .iter()
            .any(|e| matches!(e, SessionEntry::User { queued: true, .. })),
        "a message to a crashed session is fresh"
    );

    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(h.rt.status(), SessionStatus::Interrupted);
    assert_eq!(
        h.rt.gate().rule_mutations(),
        3,
        "the three unattended writes still count toward the pause card"
    );
}

#[tokio::test]
async fn cancellation_persists_partial_output_as_interrupted() {
    let h = Harness::start(
        vec![MockTurn::slow_text(
            "this reply takes a while to stream",
            100,
        )],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    let mut h = h;

    h.rt.send_message("go").unwrap();
    let token = h.rt.cancel_token();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        token.cancel();
    });

    let status = h.rt.run_until_blocked().await.unwrap();
    assert_eq!(status, SessionStatus::Idle);

    let entries = h.entries();
    let interrupted = entries.iter().any(|e| {
        matches!(
            e,
            SessionEntry::Assistant {
                interrupted: true,
                stop: None,
                ..
            }
        )
    });
    assert!(
        interrupted,
        "partial assistant entry persisted as interrupted: {entries:?}"
    );
}

#[tokio::test]
async fn park_survives_restart_and_resumes_to_completion() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("kept.md").to_string_lossy(), "content": "still here"}),
            ),
            MockTurn::text("Wrote it after the restart."),
        ]
    })
    .await;

    h.rt.send_message("write kept.md").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let requests_before = h
        .entries()
        .iter()
        .filter(|e| matches!(e, SessionEntry::ApprovalRequest { .. }))
        .count();
    assert_eq!(requests_before, 1);

    // "Quit the app": drop the runtime, rebuild purely from disk.
    h.reload(PermissionMode::AskToMakeChanges);
    let status = h.rt.resume().await.unwrap();
    assert_eq!(status, SessionStatus::AwaitingApproval);

    // The card re-renders from the log — no duplicate request entry.
    assert!(
        h.drain_events()
            .iter()
            .any(|e| matches!(e, AgentEvent::PermissionRequest { .. }))
    );
    let requests_after = h
        .entries()
        .iter()
        .filter(|e| matches!(e, SessionEntry::ApprovalRequest { .. }))
        .count();
    assert_eq!(requests_after, 1);

    let status =
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap();
    assert_eq!(status, SessionStatus::Idle);
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("kept.md")).unwrap(),
        "still here"
    );
}

/// Crash window, read tier: decision=approved persisted, no result, tool is
/// read-only → re-runs silently on resume.
#[tokio::test]
async fn crash_window_read_reruns_silently() {
    let mut h = Harness::start(
        vec![MockTurn::text("Read it — the file says alpha.")],
        PermissionMode::AskEveryTime,
    )
    .await;
    std::fs::write(h.grant.path().join("a.txt"), "alpha").unwrap();

    // Manufacture the pre-crash log by hand.
    let call = ToolCall {
        id: "c1".into(),
        name: "read_file".into(),
        arguments: json!({"path": h.grant_path("a.txt")}),
    };
    let sid = h.session_id.clone();
    h.store
        .append(
            &sid,
            &SessionEntry::User {
                id: "u1".into(),
                ts: 1,
                content: "read a.txt".into(),
                queued: false,
                skill_hints: Default::default(),
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::Assistant {
                id: "a1".into(),
                ts: 2,
                content: None,
                tool_calls: vec![call],
                model: "mock-model".into(),
                usage: None,
                stop: Some(edge_core::protocol::StopReason::ToolCalls),
                interrupted: false,
                thinking: None,
                thinking_ms: None,
                answers_through: None,
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::ApprovalRequest {
                id: "r1".into(),
                ts: 0,
                call_id: "c1".into(),
                tool: "read_file".into(),
                summary: "Read a.txt".into(),
                risk: RiskTier::Read,
                paused_after: None,
                backup_id: None,
                backup_fresh: false,
                backup_error: None,
                backup_rearm: false,
                escalation: None,
                target_digest: None,
                trash_detail: None,
                can_remember: false,
                preview: None,
                paths: Vec::new(),
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::ApprovalDecision {
                request_id: "r1".into(),
                ts: 0,
                decision: ApprovalOutcome::Approved,
                message: None,
                remember: false,
            },
        )
        .unwrap();
    // CRASH here: no tool result.

    h.reload(PermissionMode::AskEveryTime);
    let status = h.rt.resume().await.unwrap();
    assert_eq!(status, SessionStatus::Idle);

    // The read ran without any new PermissionRequest event.
    let events = h.drain_events();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::PermissionRequest { .. }))
    );
    let entries = h.entries();
    assert!(entries.iter().any(|e| matches!(
        e,
        SessionEntry::Tool { call_id, status: ToolResultStatus::Ok, .. } if call_id == "c1"
    )));
    // Exactly one decision entry — the replayed one was honored, not rewritten.
    assert_eq!(
        entries
            .iter()
            .filter(|e| matches!(e, SessionEntry::ApprovalDecision { .. }))
            .count(),
        1
    );
}

/// Crash window, write tier: decision=approved persisted, no result → the
/// user is asked again rather than silently re-running a write.
#[tokio::test]
async fn crash_window_write_reasks_the_user() {
    let mut h = Harness::start(
        vec![MockTurn::text("Wrote it.")],
        PermissionMode::AskToMakeChanges,
    )
    .await;

    let call = ToolCall {
        id: "c1".into(),
        name: "write_file".into(),
        arguments: json!({"path": h.grant_path("w.md"), "content": "body"}),
    };
    let sid = h.session_id.clone();
    h.store
        .append(
            &sid,
            &SessionEntry::User {
                id: "u1".into(),
                ts: 1,
                content: "write w.md".into(),
                queued: false,
                skill_hints: Default::default(),
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::Assistant {
                id: "a1".into(),
                ts: 2,
                content: None,
                tool_calls: vec![call],
                model: "mock-model".into(),
                usage: None,
                stop: Some(edge_core::protocol::StopReason::ToolCalls),
                interrupted: false,
                thinking: None,
                thinking_ms: None,
                answers_through: None,
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::ApprovalRequest {
                id: "r1".into(),
                ts: 0,
                call_id: "c1".into(),
                tool: "write_file".into(),
                summary: "Write w.md".into(),
                risk: RiskTier::Write,
                paused_after: None,
                backup_id: None,
                backup_fresh: false,
                backup_error: None,
                backup_rearm: false,
                escalation: None,
                target_digest: None,
                trash_detail: None,
                can_remember: false,
                preview: None,
                paths: Vec::new(),
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::ApprovalDecision {
                request_id: "r1".into(),
                ts: 0,
                decision: ApprovalOutcome::Approved,
                message: None,
                remember: false,
            },
        )
        .unwrap();
    // CRASH: outcome unknown for a write.

    h.reload(PermissionMode::AskToMakeChanges);
    let status = h.rt.resume().await.unwrap();
    assert_eq!(
        status,
        SessionStatus::AwaitingApproval,
        "write must be re-confirmed"
    );
    assert!(
        h.drain_events()
            .iter()
            .any(|e| matches!(e, AgentEvent::PermissionRequest { .. }))
    );
    assert!(!h.grant.path().join("w.md").exists());

    // User confirms; the file lands and the run completes.
    let status =
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap();
    assert_eq!(status, SessionStatus::Idle);
    assert!(h.grant.path().join("w.md").exists());
}

/// Crash window, denied: the denial was decided but its result entry never
/// landed → resume completes the record and moves on.
#[tokio::test]
async fn crash_window_denied_completes_the_record() {
    let mut h = Harness::start(
        vec![MockTurn::text("Okay, skipping that.")],
        PermissionMode::AskToMakeChanges,
    )
    .await;

    let call = ToolCall {
        id: "c1".into(),
        name: "write_file".into(),
        arguments: json!({"path": h.grant_path("no.md"), "content": "x"}),
    };
    let sid = h.session_id.clone();
    h.store
        .append(
            &sid,
            &SessionEntry::User {
                id: "u1".into(),
                ts: 1,
                content: "write no.md".into(),
                queued: false,
                skill_hints: Default::default(),
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::Assistant {
                id: "a1".into(),
                ts: 2,
                content: None,
                tool_calls: vec![call],
                model: "mock-model".into(),
                usage: None,
                stop: Some(edge_core::protocol::StopReason::ToolCalls),
                interrupted: false,
                thinking: None,
                thinking_ms: None,
                answers_through: None,
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::ApprovalRequest {
                id: "r1".into(),
                ts: 0,
                call_id: "c1".into(),
                tool: "write_file".into(),
                summary: "Write no.md".into(),
                risk: RiskTier::Write,
                paused_after: None,
                backup_id: None,
                backup_fresh: false,
                backup_error: None,
                backup_rearm: false,
                escalation: None,
                target_digest: None,
                trash_detail: None,
                can_remember: false,
                preview: None,
                paths: Vec::new(),
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::ApprovalDecision {
                request_id: "r1".into(),
                ts: 0,
                decision: ApprovalOutcome::Denied,
                message: Some("don't".into()),
                remember: false,
            },
        )
        .unwrap();

    h.reload(PermissionMode::AskToMakeChanges);
    let status = h.rt.resume().await.unwrap();
    assert_eq!(status, SessionStatus::Idle);
    assert!(!h.grant.path().join("no.md").exists());
    assert!(h.entries().iter().any(|e| matches!(
        e,
        SessionEntry::Tool { call_id, status: ToolResultStatus::Denied, .. } if call_id == "c1"
    )));
}

#[tokio::test]
async fn the_files_a_task_changes_are_announced_as_they_land_and_read_back_from_the_log() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let notes = g.join("notes.md").to_string_lossy().into_owned();
        let renamed = g.join("renamed.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("w1", "write_file", &json!({"path": notes, "content": "v1"})),
            MockTurn::tool_call("w2", "write_file", &json!({"path": notes, "content": "v2"})),
            MockTurn::tool_call(
                "m1",
                "move_path",
                &json!({"source": notes, "destination": renamed}),
            ),
            MockTurn::tool_call(
                "d1",
                "delete_path",
                &json!({"paths": [renamed], "reason": "done with it"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let notes = h
        .grant
        .path()
        .join("notes.md")
        .to_string_lossy()
        .into_owned();
    let renamed = h
        .grant
        .path()
        .join("renamed.md")
        .to_string_lossy()
        .into_owned();
    let registry = ToolRegistry::standard();
    let changed = |events: &[AgentEvent]| -> Vec<(Vec<String>, u64)> {
        events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::FileChanged { changed, version } => Some((changed.clone(), *version)),
                _ => None,
            })
            .collect()
    };
    let log = |h: &Harness| {
        let logged = edge_core::agent::changes::from_log(&h.entries(), &registry);
        (logged.list, logged.version)
    };

    h.rt.send_message("write twice, rename, delete").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval,
        "the write parks on its card"
    );
    assert!(
        changed(&h.drain_events()).is_empty(),
        "nothing changed before the approval"
    );
    assert_eq!(log(&h), (Vec::new(), 0));

    h.reload_full(
        PermissionMode::AskToMakeChanges,
        "",
        Arc::new(ToolRegistry::standard()),
        false,
    );
    let status =
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap();
    assert_eq!(
        status,
        SessionStatus::AwaitingApproval,
        "parked on the second write"
    );
    let events = h.drain_events();
    assert_eq!(
        changed(&events),
        vec![(vec![notes.clone()], 1)],
        "the whole list, stamped with the log's tool-result count"
    );
    let finished = events
        .iter()
        .position(|e| matches!(e, AgentEvent::ToolFinished { call_id, .. } if call_id == "w1"))
        .unwrap();
    let announced = events
        .iter()
        .position(|e| matches!(e, AgentEvent::FileChanged { .. }))
        .unwrap();
    assert!(
        finished < announced,
        "the row settles before the change is named"
    );
    assert_eq!(log(&h), (vec![notes.clone()], 1));

    h.reload_full(
        PermissionMode::AskToMakeChanges,
        "",
        Arc::new(ToolRegistry::standard()),
        false,
    );
    let status =
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap();
    assert_eq!(
        status,
        SessionStatus::AwaitingApproval,
        "parked on the move"
    );
    assert!(
        changed(&h.drain_events()).is_empty(),
        "a repeat write of the same file is not announced"
    );
    assert!(
        h.entries().iter().any(|e| matches!(
            e,
            SessionEntry::Tool { call_id, status: ToolResultStatus::Ok, .. } if call_id == "w2"
        )),
        "though the write itself went through"
    );
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "v2");
    assert_eq!(
        log(&h),
        (vec![notes.clone()], 2),
        "and the log counts its result"
    );

    h.reload_full(
        PermissionMode::AskToMakeChanges,
        "",
        Arc::new(ToolRegistry::standard()),
        false,
    );
    let status =
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap();
    assert_eq!(
        status,
        SessionStatus::AwaitingApproval,
        "parked on the deletion"
    );
    assert_eq!(
        changed(&h.drain_events()),
        vec![(vec![renamed.clone()], 3)],
        "the rename re-addresses the file in the list"
    );
    assert_eq!(log(&h), (vec![renamed.clone()], 3));

    h.reload_full(
        PermissionMode::AskToMakeChanges,
        "",
        Arc::new(ToolRegistry::standard()),
        false,
    );
    let status =
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap();
    assert_eq!(status, SessionStatus::Idle);
    assert_eq!(changed(&h.drain_events()), vec![(Vec::new(), 4)]);
    assert_eq!(log(&h), (Vec::new(), 4));
    h.assert_no_rejections().await;
}

#[tokio::test]
async fn update_plan_renders_progress_and_never_parks() {
    let plan = json!({
        "steps": [
            {"title": "Read the folder", "status": "active"},
            {"title": "Write the summary", "status": "pending"},
            {"title": "Verify the output", "status": "pending"}
        ],
        "note": "Starting with a scan"
    });
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call("p1", "update_plan", &plan),
            MockTurn::text("Plan set."),
        ],
        PermissionMode::AskEveryTime,
    )
    .await;

    h.rt.send_message("start planning").unwrap();
    // Even in ask-every-time mode, plan updates never require approval.
    let status = h.rt.run_until_blocked().await.unwrap();
    assert_eq!(status, SessionStatus::Idle);

    let events = h.drain_events();
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Progress { steps, .. } if steps.len() == 3
    )));
    assert!(h.rt.plan().is_some());
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::PermissionRequest { .. }))
    );
}

// ---------------------------------------------------------------------------
// Regressions for the defects found in review
// ---------------------------------------------------------------------------

/// A Stop ends only the run it interrupted. Reusing a fired CancellationToken
/// made every later turn abort before reading a single event.
#[tokio::test]
async fn session_still_works_after_a_stop() {
    let mut h = Harness::start(
        vec![
            MockTurn::slow_text("this one gets interrupted", 100),
            MockTurn::text("Second answer, delivered in full."),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;

    h.rt.send_message("first").unwrap();
    let token = h.rt.cancel_token();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        token.cancel();
    });
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);

    // The next message must actually reach the model and produce a reply
    // — in a runtime rebuilt as the app rebuilds one per drive.
    h.reload(PermissionMode::AskToMakeChanges);
    h.rt.send_message("second").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);

    let replied = h.entries().iter().any(|e| {
        matches!(
            e,
            SessionEntry::Assistant { content: Some(c), interrupted: false, .. }
                if c.contains("Second answer")
        )
    });
    assert!(replied, "the turn after a stop must complete normally");
    h.assert_no_rejections().await;
}

/// An interrupted turn persists an assistant entry with no content and no
/// tool calls; it must still serialize as a valid assistant message.
#[tokio::test]
async fn empty_interrupted_entry_does_not_poison_later_turns() {
    let mut h = Harness::start(
        vec![
            MockTurn::slow_text("never arrives", 400),
            MockTurn::text("Fresh start."),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;

    h.rt.send_message("go").unwrap();
    let token = h.rt.cancel_token();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        token.cancel();
    });
    h.rt.run_until_blocked().await.unwrap();

    // An entry with neither content nor tool_calls is now in the log.
    assert!(h.entries().iter().any(|e| matches!(
        e,
        SessionEntry::Assistant { content, tool_calls, .. }
            if content.is_none() && tool_calls.is_empty()
    )));

    h.reload(PermissionMode::AskToMakeChanges);
    h.rt.send_message("try again").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    h.assert_no_rejections().await;
}

/// A crash between two auto-approved calls must not orphan the second one:
/// its tool_call_id would stay unanswered in every later request.
#[tokio::test]
async fn crash_between_calls_finishes_the_orphaned_call() {
    let mut h = Harness::start(
        vec![MockTurn::text("Both accounted for.")],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    std::fs::write(h.grant.path().join("a.txt"), "alpha").unwrap();

    let sid = h.session_id.clone();
    let c1 = ToolCall {
        id: "c1".into(),
        name: "read_file".into(),
        arguments: json!({"path": h.grant_path("a.txt")}),
    };
    let c2 = ToolCall {
        id: "c2".into(),
        name: "list_dir".into(),
        arguments: json!({"path": h.grant_path("")}),
    };
    h.store
        .append(
            &sid,
            &SessionEntry::User {
                id: "u1".into(),
                ts: 1,
                content: "look".into(),
                queued: false,
                skill_hints: Default::default(),
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::Assistant {
                id: "a1".into(),
                ts: 2,
                content: None,
                tool_calls: vec![c1, c2],
                model: "mock-model".into(),
                usage: None,
                stop: Some(edge_core::protocol::StopReason::ToolCalls),
                interrupted: false,
                thinking: None,
                thinking_ms: None,
                answers_through: None,
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::Tool {
                call_id: "c1".into(),
                ts: 0,
                name: "read_file".into(),
                status: ToolResultStatus::Ok,
                result: json!({"content": "alpha"}),
            },
        )
        .unwrap();
    // CRASH: c2 was never dispatched.

    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(h.rt.resume().await.unwrap(), SessionStatus::Idle);

    assert!(
        h.entries().iter().any(|e| matches!(
            e,
            SessionEntry::Tool { call_id, .. } if call_id == "c2"
        )),
        "the orphaned call must be executed, not dropped"
    );
    h.assert_no_rejections().await;
}

/// "Always allow" is persisted in the log so it can be rebuilt; it must
/// survive a restart, and it must cover only the folder the user approved.
#[tokio::test]
async fn remembered_approval_survives_restart_and_stays_scoped() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("reports/one.md").to_string_lossy(), "content": "1"}),
            ),
            MockTurn::tool_call(
                "w2",
                "write_file",
                &json!({"path": g.join("reports/two.md").to_string_lossy(), "content": "2"}),
            ),
            MockTurn::tool_call(
                "w3",
                "write_file",
                &json!({"path": g.join("elsewhere/three.md").to_string_lossy(), "content": "3"}),
            ),
            MockTurn::text("All done."),
        ]
    })
    .await;

    h.rt.send_message("write the reports").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );

    // Approve with "always allow" — the card was about reports/one.md.
    let status = h.rt.resolve_approval(None, true, None, true).await.unwrap();
    // The second write is in the same folder, so it runs unprompted; the
    // third is in a different folder and must still ask.
    assert_eq!(
        status,
        SessionStatus::AwaitingApproval,
        "out-of-scope write must re-ask"
    );
    assert!(
        h.grant.path().join("reports/two.md").exists(),
        "in-scope write ran unprompted"
    );
    assert!(!h.grant.path().join("elsewhere/three.md").exists());

    // Settle the out-of-scope request so the log has no pending interaction.
    h.rt.resolve_approval(None, false, Some("not that folder".into()), false)
        .await
        .unwrap();

    // "Quit and reopen": a fresh runtime with a fresh, empty gate. The grant
    // has to come back from the log, so an in-scope write still runs
    // unprompted rather than parking for approval again.
    let four = h.grant_path("reports/four.md");
    let sid = h.session_id.clone();
    h.store
        .append(
            &sid,
            &SessionEntry::Assistant {
                id: "a9".into(),
                ts: 9,
                content: None,
                tool_calls: vec![ToolCall {
                    id: "w4".into(),
                    name: "write_file".into(),
                    arguments: json!({"path": four, "content": "4"}),
                }],
                model: "mock-model".into(),
                usage: None,
                stop: Some(edge_core::protocol::StopReason::ToolCalls),
                interrupted: false,
                thinking: None,
                thinking_ms: None,
                answers_through: None,
            },
        )
        .unwrap();

    h.reload(PermissionMode::AskToMakeChanges);
    h.rt.resume().await.unwrap();
    assert!(
        std::path::Path::new(&four).exists(),
        "the remembered grant must survive a restart for the folder it covered"
    );
    assert!(
        !h.drain_events()
            .iter()
            .any(|e| matches!(e, AgentEvent::PermissionRequest { .. })),
        "an in-scope write must not re-prompt after restart"
    );
}

/// A provider that is simply down must not strand the session showing
/// Running — it reports the failure and returns to Idle so the user can retry.
#[tokio::test]
async fn unreachable_provider_reports_and_returns_to_idle() {
    let grant = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let graveyard = TempDir::new().unwrap();
    let store = SessionStore::new(DataRoot::at(data.path().into()));
    let meta = store
        .create(
            "offline",
            "p",
            PermissionMode::AskToMakeChanges,
            Some("mock-model"),
            None,
            Vec::new(),
        )
        .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();

    let mut rt = SessionRuntime::new(
        meta.clone(),
        store.clone(),
        // Nothing is listening here.
        Arc::new(OpenAiCompat::new("http://127.0.0.1:1/v1", None)),
        Arc::new(ToolRegistry::standard()),
        ToolCtx {
            guard: PathGuard::new([grant.path().to_path_buf()]).unwrap(),
            trasher: Arc::new(GraveyardTrasher(graveyard.path().to_path_buf())),
            backup: Arc::new(BackupStore::new(
                store.data_root().session_dir(&meta.id),
                vec![grant.path().to_path_buf()],
            )),
            tmp_dir: store.data_root().tmp_dir(),
            pdf: Arc::new(edge_core::office::pdf::NoPdf),
        },
        PermissionGate::new(PermissionMode::AskToMakeChanges),
        RuntimeConfig {
            model: "mock-model".into(),
            temperature: None,
            profile_instructions: String::new(),
            project_instructions: String::new(),
            model_searches_web: false,
            thinking: Thinking::Default,
            skills: Default::default(),
        },
        tx,
    );

    rt.send_message("are you there?").unwrap();
    assert_eq!(rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    assert_eq!(
        store.load_meta(&meta.id).unwrap().status,
        SessionStatus::Idle
    );

    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Error {
                recoverable: true,
                ..
            }
        )),
        "the failure must be reported to the user: {events:?}"
    );

    // And the session is usable again: the next message is not marked queued.
    rt.send_message("retry").unwrap();
    assert!(store.entries(&meta.id).unwrap().iter().any(|e| matches!(
        e,
        SessionEntry::User { content, queued: false, .. } if content == "retry"
    )));
}

/// Seed the log with a run in flight under a remembered rule: c0 approved
/// by hand with the rule remembered, c1 through c20 written under it, no
/// card open. One seeding site on purpose: a diverged hand-copy would let
/// a test exercise a log shape the engine never writes (ninth round).
fn seed_covered_writes(h: &Harness) {
    let calls: Vec<ToolCall> = (0..22)
        .map(|i| ToolCall {
            id: format!("c{i}"),
            name: "write_file".into(),
            arguments: json!({"path": h.grant_path(&format!("f{i}.md")), "content": "x"}),
        })
        .collect();

    h.append(&SessionEntry::User {
        id: "u1".into(),
        ts: 1,
        content: "go".into(),
        queued: false,
        skill_hints: Default::default(),
    });
    h.append(&SessionEntry::Assistant {
        id: "a1".into(),
        ts: 2,
        content: None,
        tool_calls: calls,
        model: "m".into(),
        usage: None,
        stop: None,
        interrupted: false,
        thinking: None,
        thinking_ms: None,
        answers_through: None,
    });
    // The rule came from an explicit click on the first call's card…
    h.append(&SessionEntry::ApprovalRequest {
        id: "r0".into(),
        ts: 3,
        call_id: "c0".into(),
        tool: "write_file".into(),
        summary: "Write f0.md".into(),
        risk: RiskTier::Write,
        paused_after: None,
        backup_id: None,
        backup_fresh: false,
        backup_error: None,
        backup_rearm: false,
        escalation: None,
        target_digest: None,
        trash_detail: None,
        can_remember: false,
        preview: None,
        paths: Vec::new(),
    });
    h.append(&SessionEntry::ApprovalDecision {
        request_id: "r0".into(),
        ts: 4,
        decision: ApprovalOutcome::Approved,
        message: None,
        remember: true,
    });
    // …which then covered twenty writes unattended…
    for i in 0..21 {
        h.append(&SessionEntry::Tool {
            call_id: format!("c{i}"),
            ts: 5,
            name: "write_file".into(),
            status: ToolResultStatus::Ok,
            result: json!({}),
        });
    }
}

/// The shared pause-card shape: the covered writes, then the twenty-second
/// call (c21) parked on the blast-radius pause card — carrying
/// `backup_error` when a test needs the bare-backup shape on it.
fn seed_covered_pause(h: &Harness, backup_error: Option<String>) {
    seed_covered_writes(h);
    // …and the twenty-second call parked on the pause card.
    h.append(&SessionEntry::ApprovalRequest {
        id: "rp".into(),
        ts: 6,
        call_id: "c21".into(),
        tool: "write_file".into(),
        summary: "Write f21.md".into(),
        risk: RiskTier::Write,
        paused_after: Some(20),
        backup_id: None,
        backup_fresh: false,
        backup_error,
        backup_rearm: false,
        escalation: None,
        target_digest: None,
        trash_detail: None,
        can_remember: false,
        preview: None,
        paths: Vec::new(),
    });
}

/// A run cut off with no card open (a force quit mid-stream) restores its
/// budget the same way, whether its file still says `running` or the
/// launch pass has already written `interrupted` over it.
#[tokio::test]
async fn blast_radius_state_survives_a_cut_off_run() {
    let mut h = Harness::start(vec![], PermissionMode::AskToMakeChanges).await;
    seed_covered_writes(&h);
    h.store
        .update_meta(&h.session_id, |m| {
            m.status = SessionStatus::Running;
            true
        })
        .unwrap();
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(h.rt.gate().rule_mutations(), 20);

    assert_eq!(h.store.interrupt_cut_off_runs().unwrap(), 1);
    assert_eq!(
        h.store.load_meta(&h.session_id).unwrap().status,
        SessionStatus::Interrupted
    );
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.gate().rule_mutations(),
        20,
        "the launch write must not refill the budget"
    );
}

/// The same for "keep approving": a pause card approved, one more write
/// under it, then the cut. The flag holds under both spellings.
#[tokio::test]
async fn keep_approving_survives_a_cut_off_run() {
    let mut h = Harness::start(vec![], PermissionMode::AskToMakeChanges).await;
    seed_covered_pause(&h, None);
    h.append(&SessionEntry::ApprovalDecision {
        request_id: "rp".into(),
        ts: 7,
        decision: ApprovalOutcome::Approved,
        message: None,
        remember: false,
    });
    h.append(&SessionEntry::Tool {
        call_id: "c21".into(),
        ts: 8,
        name: "write_file".into(),
        status: ToolResultStatus::Ok,
        result: json!({}),
    });
    h.store
        .update_meta(&h.session_id, |m| {
            m.status = SessionStatus::Running;
            true
        })
        .unwrap();
    h.reload(PermissionMode::AskToMakeChanges);
    assert!(h.rt.gate().is_bulk_resumed());

    assert_eq!(h.store.interrupt_cut_off_runs().unwrap(), 1);
    h.reload(PermissionMode::AskToMakeChanges);
    assert!(
        h.rt.gate().is_bulk_resumed(),
        "the launch write must not forget keep approving"
    );
}

/// Reviewer reproductions (2026-08-09): every drive command rebuilds the
/// runtime — and with it the gate — so the blast-radius budget refilled on
/// each card answer and "keep approving" was forgotten at the next park.
/// The log knows better; load must ask it.
#[tokio::test]
async fn blast_radius_state_survives_reload_while_parked() {
    fn write_result(h: &Harness, call_id: &str) {
        h.append(&SessionEntry::Tool {
            call_id: call_id.into(),
            ts: 5,
            name: "write_file".into(),
            status: ToolResultStatus::Ok,
            result: json!({}),
        });
    }

    let mut h = Harness::start(vec![], PermissionMode::AskToMakeChanges).await;
    seed_covered_pause(&h, None);

    // Parked on the pause card, the budget is spent — denying it must not
    // hand the model twenty more silent writes.
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(h.rt.gate().rule_mutations(), 20);
    assert!(!h.rt.gate().is_bulk_resumed());

    // The user approves the card, and the run later parks on a question:
    // "keep approving" must still be in force in the next drive's gate.
    h.append(&SessionEntry::ApprovalDecision {
        request_id: "rp".into(),
        ts: 7,
        decision: ApprovalOutcome::Approved,
        message: None,
        remember: false,
    });
    write_result(&h, "c21");
    h.append(&SessionEntry::Assistant {
        id: "a2".into(),
        ts: 9,
        content: None,
        tool_calls: vec![ToolCall {
            id: "q1".into(),
            name: "ask_user".into(),
            arguments: json!({"questions": []}),
        }],
        model: "m".into(),
        usage: None,
        stop: None,
        interrupted: false,
        thinking: None,
        thinking_ms: None,
        answers_through: None,
    });
    h.reload(PermissionMode::AskToMakeChanges);
    assert!(h.rt.gate().is_bulk_resumed());

    // The run completes: the next run starts fresh, exactly as run_ended()
    // leaves a live gate.
    h.append(&SessionEntry::Tool {
        call_id: "q1".into(),
        ts: 10,
        name: "ask_user".into(),
        status: ToolResultStatus::Ok,
        result: json!({"skipped": true}),
    });
    h.append(&SessionEntry::Assistant {
        id: "a3".into(),
        ts: 11,
        content: Some("done".into()),
        tool_calls: vec![],
        model: "m".into(),
        usage: None,
        stop: None,
        interrupted: false,
        thinking: None,
        thinking_ms: None,
        answers_through: None,
    });
    // …and records its end, which is where the next run's budget begins.
    h.append(&SessionEntry::Event {
        kind: "run_ended".into(),
        ts: 11,
        data: json!({}),
    });
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(h.rt.gate().rule_mutations(), 0);
    assert!(!h.rt.gate().is_bulk_resumed());

    // A later run in the same session counts only its own writes.
    h.append(&SessionEntry::User {
        id: "u2".into(),
        ts: 12,
        content: "more".into(),
        queued: false,
        skill_hints: Default::default(),
    });
    h.append(&SessionEntry::Assistant {
        id: "a4".into(),
        ts: 13,
        content: None,
        tool_calls: vec![
            ToolCall {
                id: "c30".into(),
                name: "write_file".into(),
                arguments: json!({"path": h.grant_path("g.md"), "content": "y"}),
            },
            ToolCall {
                id: "c31".into(),
                name: "write_file".into(),
                arguments: json!({"path": h.grant_path("h.md"), "content": "z"}),
            },
        ],
        model: "m".into(),
        usage: None,
        stop: None,
        interrupted: false,
        thinking: None,
        thinking_ms: None,
        answers_through: None,
    });
    write_result(&h, "c30");
    h.append(&SessionEntry::ApprovalRequest {
        id: "r31".into(),
        ts: 14,
        call_id: "c31".into(),
        tool: "write_file".into(),
        summary: "Write h.md".into(),
        risk: RiskTier::Write,
        paused_after: None,
        backup_id: None,
        backup_fresh: false,
        backup_error: None,
        backup_rearm: false,
        escalation: None,
        target_digest: None,
        trash_detail: None,
        can_remember: false,
        preview: None,
        paths: Vec::new(),
    });
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(h.rt.gate().rule_mutations(), 1);
}

/// Reviewer reproduction (2026-08-09): resume() recomputed a restored
/// card's tier with the static tier(), so an overwriting move — a deletion
/// by arguments — came back after a restart as an ordinary, rememberable
/// write with focus on Allow.
#[tokio::test]
async fn restored_card_keeps_the_argument_escalated_tier() {
    let mut h = Harness::start(vec![], PermissionMode::AskToMakeChanges).await;
    let args = json!({
        "source": h.grant_path("a.md"),
        "destination": h.grant_path("b.md"),
        "overwrite": true,
    });
    h.store
        .append(
            &h.session_id,
            &SessionEntry::User {
                id: "u1".into(),
                ts: 1,
                content: "move it".into(),
                queued: false,
                skill_hints: Default::default(),
            },
        )
        .unwrap();
    h.store
        .append(
            &h.session_id,
            &SessionEntry::Assistant {
                id: "a1".into(),
                ts: 2,
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "move_path".into(),
                    arguments: args,
                }],
                model: "m".into(),
                usage: None,
                stop: None,
                interrupted: false,
                thinking: None,
                thinking_ms: None,
                answers_through: None,
            },
        )
        .unwrap();
    h.store
        .append(
            &h.session_id,
            &SessionEntry::ApprovalRequest {
                id: "r1".into(),
                ts: 3,
                call_id: "c1".into(),
                tool: "move_path".into(),
                summary: "Move a.md over b.md".into(),
                risk: RiskTier::Delete,
                paused_after: None,
                backup_id: None,
                backup_fresh: false,
                backup_error: None,
                backup_rearm: false,
                escalation: None,
                target_digest: None,
                trash_detail: None,
                can_remember: false,
                preview: None,
                paths: Vec::new(),
            },
        )
        .unwrap();

    h.reload(PermissionMode::AskToMakeChanges);
    let status = h.rt.resume().await.unwrap();
    assert_eq!(status, SessionStatus::AwaitingApproval);

    let events = h.drain_events();
    let card = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::PermissionRequest {
                tier,
                destructive,
                can_remember,
                ..
            } => Some((*tier, *destructive, *can_remember)),
            _ => None,
        })
        .expect("the parked card is re-emitted on resume");
    assert_eq!(card.0, RiskTier::Delete, "per-arguments tier survives");
    assert!(card.1, "destructive styling survives");
    assert!(!card.2, "no Always-allow the gate would refuse");
}

/// The clone-before-first-mutation contract, end to end: an approved write
/// to a pre-existing file leaves the original in the session's backups
/// folder and records the backup id on the approval entry.
#[tokio::test]
async fn approved_write_backs_up_the_original_first() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("notes.md").to_string_lossy(), "content": "rewritten"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("notes.md"), "original").unwrap();

    h.rt.send_message("rewrite it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );

    // The file changed; the backup holds it as the session found it.
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("notes.md")).unwrap(),
        "rewritten"
    );
    let backups = h
        .store
        .data_root()
        .session_dir(&h.session_id)
        .join("backups");
    // The approval entry names the backup; the id resolves to the clone.
    let backup_id = h
        .entries()
        .iter()
        .find_map(|e| match e {
            SessionEntry::ApprovalRequest { backup_id, .. } => backup_id.clone(),
            _ => None,
        })
        .expect("the approval entry names the backup");
    assert!(backup_id.ends_with("notes.md"), "got {backup_id}");
    assert_eq!(
        std::fs::read_to_string(backups.join(&backup_id)).unwrap(),
        "original"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-10, fourth xhigh round) plus the user's
/// "re-arm on override" decision: after Settings "Clear now", the first
/// mutation of a previously-backed-up file raises the override card ONCE.
/// Approving it re-takes a baseline of the file's current content, so the
/// next mutation is protected normally — never a card per write for the
/// rest of the session with no way out.
#[tokio::test]
async fn override_approval_rearms_the_baseline_instead_of_looping() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("notes.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("w1", "write_file", &json!({"path": path, "content": "v1"})),
            MockTurn::text("One."),
            // Each later turn re-reads first: a file this task has already
            // written is one the user may have edited since, so the
            // read-before-overwrite rule applies to it like any other
            // (eighteenth round).
            MockTurn::tool_call("r2", "read_file", &json!({"path": path})),
            MockTurn::tool_call("w2", "write_file", &json!({"path": path, "content": "v2"})),
            MockTurn::text("Two."),
            MockTurn::tool_call("r3", "read_file", &json!({"path": path})),
            MockTurn::tool_call("w3", "write_file", &json!({"path": path, "content": "v3"})),
            MockTurn::text("Three."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("notes.md"), "original").unwrap();
    let session_dir = h.store.data_root().session_dir(&h.session_id);

    // Turn 1: a normally protected write.
    h.rt.send_message("edit 1").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    h.drain_events();

    // The user presses Settings > Clear now mid-session.
    std::fs::remove_dir_all(session_dir.join("backups")).unwrap();

    // Turn 2: the forfeit surfaces — once.
    h.rt.send_message("edit 2").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let err = h.drain_events().iter().find_map(|e| match e {
        AgentEvent::PermissionRequest { backup_error, .. } => backup_error.clone(),
        _ => None,
    });
    assert!(
        err.expect("the forfeit rides the card")
            .contains("cleared or expired"),
        "the card explains what was lost"
    );
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("notes.md")).unwrap(),
        "v2"
    );
    h.drain_events();

    // Turn 3: protection re-armed — an ordinary card, not the error card.
    h.rt.send_message("edit 3").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let entry = h.entries();
    let (backup_id, backup_fresh, backup_error) = entry
        .iter()
        .rev()
        .find_map(|e| match e {
            SessionEntry::ApprovalRequest {
                backup_id,
                backup_fresh,
                backup_error,
                ..
            } => Some((backup_id.clone(), *backup_fresh, backup_error.clone())),
            _ => None,
        })
        .expect("turn 3 raised a card");
    assert_eq!(backup_error, None, "the loop must be broken");
    let backup_id = backup_id.expect("turn 3 is protected by the re-armed baseline");
    assert!(!backup_fresh, "the healed record is reused, not re-cloned");
    assert_eq!(
        std::fs::read_to_string(session_dir.join("backups").join(&backup_id)).unwrap(),
        "v1",
        "the re-armed baseline is the content the override card saw"
    );
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproductions (2026-08-10, fifth xhigh round, findings 1+3)
/// plus the user's rule: an approval executes only with the protection its
/// card displayed. A baseline swept while the card sat parked (Clear now,
/// the 30-day GC) re-presents the card with the forfeit warning — never a
/// silent re-arm — and approving THAT card re-arms from the current
/// content, then executes. (Rewrites the fourth round's expectation of a
/// silent re-arm: the user adopted "degradation re-presents the card".)
#[tokio::test]
async fn a_baseline_lost_while_parked_forfeits_and_rearms_on_the_second_card() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("notes.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("w1", "write_file", &json!({"path": path, "content": "v1"})),
            MockTurn::text("Done."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("notes.md"), "original").unwrap();
    let session_dir = h.store.data_root().session_dir(&h.session_id);

    h.rt.send_message("edit").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    h.drain_events();
    // While the card is parked, the baseline vanishes (Clear now / expiry).
    std::fs::remove_dir_all(session_dir.join("backups")).unwrap();

    // The Allow lands on a card whose protection is gone: nothing may run.
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingApproval,
        "the degraded approval re-presents instead of executing"
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("notes.md")).unwrap(),
        "original",
        "nothing ran on the strength of the stale card"
    );
    let events = h.drain_events();
    let (err, rearm) = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::PermissionRequest {
                backup_error,
                backup_rearm,
                ..
            } => backup_error.clone().map(|er| (er, *backup_rearm)),
            _ => None,
        })
        .expect("the re-presented card carries the forfeit");
    assert!(err.contains("cleared or expired"), "{err}");
    assert!(rearm, "approving the new card re-takes a baseline first");

    // Approving the honest card re-arms from the current content and runs.
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("notes.md")).unwrap(),
        "v1"
    );
    let held: Vec<String> = walkdir_files(&session_dir.join("backups"))
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect();
    assert_eq!(
        held,
        vec!["original".to_string()],
        "the re-arm cloned pre-write content before the write ran"
    );
    h.assert_no_rejections().await;
}

/// Fifth-round finding 1: the shell's tree clone got no approve-time
/// re-check at all — a clone swept while the card sat parked let the
/// command run across the granted folders with zero restorable copy,
/// behind a card that showed no warning.
#[tokio::test]
async fn a_swept_shell_tree_clone_represents_the_card_instead_of_running() {
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call(
                "s1",
                "run_command",
                &json!({"command": "echo made-it > out.txt"}),
            ),
            MockTurn::text("Ran it."),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    std::fs::write(h.grant.path().join("existing.md"), "before shell").unwrap();

    h.rt.send_message("run it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    h.drain_events();
    let backups = h
        .store
        .data_root()
        .session_dir(&h.session_id)
        .join("backups");
    std::fs::remove_dir_all(&backups).unwrap();

    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingApproval,
        "the degraded approval re-presents instead of executing"
    );
    assert!(
        !h.grant.path().join("out.txt").exists(),
        "the command did not run"
    );
    let events = h.drain_events();
    let (err, rearm) = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::PermissionRequest {
                backup_error,
                backup_rearm,
                ..
            } => backup_error.clone().map(|er| (er, *backup_rearm)),
            _ => None,
        })
        .expect("the re-presented shell card carries the loss");
    assert!(err.contains("cleared or expired"), "{err}");
    assert!(!rearm, "a tree clone is never re-taken behind the card");

    // Approving the honest card runs bare, exactly as it says.
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("out.txt"))
            .unwrap()
            .trim(),
        "made-it"
    );
    h.assert_no_rejections().await;
}

/// Fifth-round finding 2: the single-file override card promised "takes a
/// new backup of its current version", but a deterministic re-take failure
/// was discarded (`let _ =`) and the write ran with no backup at all. A
/// failed re-take now re-presents the card as "nothing restorable"; only
/// approving THAT card runs — and it runs bare, exactly as worded.
#[tokio::test]
async fn a_failed_rearm_represents_the_card_and_the_second_approval_runs_bare() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("locked.md").to_string_lossy(), "content": "new"}),
            ),
            MockTurn::text("Done."),
            // Re-read before the second write: this task wrote the file in
            // turn one, so the rule wants a fresh look before replacing it
            // (eighteenth round).
            MockTurn::tool_call(
                "r2",
                "read_file",
                &json!({"path": g.join("locked.md").to_string_lossy()}),
            ),
            MockTurn::tool_call(
                "w2",
                "write_file",
                &json!({"path": g.join("locked.md").to_string_lossy(), "content": "newer"}),
            ),
            MockTurn::text("Two."),
        ]
    })
    .await;
    let file = h.grant.path().join("locked.md");
    std::fs::write(&file, "original").unwrap();
    // Unreadable: the card-time clone fails, and so will any re-take.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();

    h.rt.send_message("rewrite").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let first = h.drain_events();
    let rearm = first
        .iter()
        .find_map(|e| match e {
            AgentEvent::PermissionRequest {
                backup_error: Some(_),
                backup_rearm,
                ..
            } => Some(*backup_rearm),
            _ => None,
        })
        .expect("the card carries the backup failure");
    assert!(rearm, "the first override card promises a re-take");

    // Approving re-runs the identical clone, which fails identically: the
    // write must not run on the strength of a promise that just broke.
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingApproval,
        "a failed re-take re-presents instead of executing"
    );
    assert!(
        !h.entries()
            .iter()
            .any(|e| matches!(e, SessionEntry::Tool { call_id, .. } if call_id == "w1")),
        "no tool result: the degraded approval did not execute"
    );
    let second = h.drain_events();
    let rearm2 = second
        .iter()
        .find_map(|e| match e {
            AgentEvent::PermissionRequest {
                backup_error: Some(_),
                backup_rearm,
                ..
            } => Some(*backup_rearm),
            _ => None,
        })
        .expect("the retry card still carries the failure");
    assert!(!rearm2, "the second card promises nothing it cannot do");

    // The write itself becomes possible again; the bare card's approval
    // runs bare — no backup is quietly taken behind copy saying otherwise.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
    let backups = h
        .store
        .data_root()
        .session_dir(&h.session_id)
        .join("backups");
    assert!(
        walkdir_files(&backups).is_empty(),
        "bare means bare: the card said nothing is restorable"
    );
    h.drain_events();

    // Sixth round: the bare run left the path with NO record, so this next
    // mutation silently cloned the agent's own content as a fresh, clean
    // "original". The forfeit must ride the record: another override card,
    // never a clean baseline.
    h.rt.send_message("again").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let (err, rearm) = h
        .drain_events()
        .iter()
        .find_map(|e| match e {
            AgentEvent::PermissionRequest {
                backup_error,
                backup_rearm,
                ..
            } => backup_error.clone().map(|er| (er, *backup_rearm)),
            _ => None,
        })
        .expect("the forfeit rides the next mutation's card");
    assert!(err.contains("approved to run without a backup"), "{err}");
    assert!(rearm, "protection can re-arm behind the override card");
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "newer");
    let held: Vec<String> = walkdir_files(&backups)
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect();
    assert_eq!(
        held,
        vec!["new".to_string()],
        "the re-arm behind the card holds the pre-write content"
    );
    h.assert_no_rejections().await;
}

/// Sixth round: a decision names the card it answers. A click that races
/// the card swap (a double-click on Allow whose first click re-presented
/// the card) must be rejected — never land on the forfeit card the user
/// has not seen.
#[tokio::test]
async fn a_stale_click_cannot_answer_the_represented_card() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("notes.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("w1", "write_file", &json!({"path": path, "content": "v1"})),
            MockTurn::text("Done."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("notes.md"), "original").unwrap();
    let session_dir = h.store.data_root().session_dir(&h.session_id);

    h.rt.send_message("edit").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();
    std::fs::remove_dir_all(session_dir.join("backups")).unwrap();

    // Click 1, aimed at r1: consumed by the re-present.
    assert_eq!(
        h.rt.resolve_approval(Some(&r1), true, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r2 = h.parked_request_id();
    assert_ne!(r1, r2);

    // Click 2, still aimed at r1: rejected, nothing runs, the honest card
    // stays open.
    h.rt.resolve_approval(Some(&r1), true, None, false)
        .await
        .expect_err("a stale click must not answer the unseen card");
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("notes.md")).unwrap(),
        "original"
    );

    // A decision aimed at the card actually on screen proceeds.
    assert_eq!(
        h.rt.resolve_approval(Some(&r2), true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("notes.md")).unwrap(),
        "v1"
    );
    h.assert_no_rejections().await;
}

/// Sixth round: a target the guard cannot resolve at approve time is a
/// degradation, not a clean heal — the silent skip let an approval whose
/// card displayed full protection execute with none.
#[tokio::test]
async fn an_unverifiable_target_represents_instead_of_executing() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("sub/notes.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("w1", "write_file", &json!({"path": path, "content": "v1"})),
            MockTurn::text("Done."),
        ]
    })
    .await;
    std::fs::create_dir_all(h.grant.path().join("sub")).unwrap();
    std::fs::write(h.grant.path().join("sub/notes.md"), "original").unwrap();
    let session_dir = h.store.data_root().session_dir(&h.session_id);

    h.rt.send_message("edit").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    h.drain_events();
    // While parked: the baseline is swept AND the target's parent becomes
    // a symlink pointing outside the grant (the reviewer's directory-swap
    // race), so the approve-time re-check cannot resolve the target.
    std::fs::remove_dir_all(session_dir.join("backups")).unwrap();
    std::fs::remove_dir_all(h.grant.path().join("sub")).unwrap();
    std::os::unix::fs::symlink(std::env::temp_dir(), h.grant.path().join("sub")).unwrap();

    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingApproval,
        "an unverifiable target re-presents instead of executing"
    );
    let err = h
        .drain_events()
        .iter()
        .find_map(|e| match e {
            AgentEvent::PermissionRequest { backup_error, .. } => backup_error.clone(),
            _ => None,
        })
        .expect("the re-presented card carries the failure");
    assert!(!err.is_empty());

    // The user, seeing the truth, declines; nothing has run.
    assert_eq!(
        h.rt.resolve_approval(None, false, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    h.assert_no_rejections().await;
}

/// The user's 2026-08-11 decision (reversing the sixth round's in-memory
/// carry, which the seventh round proved never worked in the real app —
/// the Tauri layer rebuilds the runtime per command): an "Always allow"
/// clicked on a card that gets superseded is DROPPED with that card. The
/// honest replacement never offers the checkbox, no rule is armed, its
/// decision records remember=false, and the intent is re-expressed on a
/// later ordinary card.
#[tokio::test]
async fn a_remember_on_a_superseded_card_is_dropped_with_it() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("a.md").to_string_lossy(), "content": "new a"}),
            ),
            MockTurn::text("One."),
            MockTurn::tool_call(
                "w2",
                "write_file",
                &json!({"path": g.join("b.md").to_string_lossy(), "content": "new b"}),
            ),
            MockTurn::text("Two."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("a.md"), "old a").unwrap();
    std::fs::write(h.grant.path().join("b.md"), "old b").unwrap();
    let session_dir = h.store.data_root().session_dir(&h.session_id);

    h.rt.send_message("edit a").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    std::fs::remove_dir_all(session_dir.join("backups")).unwrap();

    // "Always allow" + Allow, consumed by the re-present: the checkbox
    // dies with the withdrawn card.
    assert_eq!(
        h.rt.resolve_approval(None, true, None, true).await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("a.md")).unwrap(),
        "new a"
    );
    // The honest card's decision is truthful: no remember it never offered.
    assert!(
        !h.entries()
            .iter()
            .any(|e| matches!(e, SessionEntry::ApprovalDecision { remember: true, .. })),
        "no decision may carry a remember the final card never offered"
    );
    h.drain_events();

    // No rule was armed: the next same-scope write cards again, and the
    // user can re-express the choice there.
    h.rt.send_message("edit b").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval,
        "the dropped checkbox armed nothing"
    );
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("b.md")).unwrap(),
        "new b"
    );
    h.assert_no_rejections().await;
}

/// Seventh round: with nothing pending, a stale approval click must hear
/// the accurate "already answered" guidance — not be told to answer a
/// replacement card that does not exist.
#[tokio::test]
async fn a_click_after_resolution_hears_already_answered() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("a.md").to_string_lossy(), "content": "new"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("a.md"), "old").unwrap();

    h.rt.send_message("edit").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();
    assert_eq!(
        h.rt.resolve_approval(Some(&r1), true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );

    // A duplicated or delayed click lands after everything resolved.
    let err =
        h.rt.resolve_approval(Some(&r1), true, None, false)
            .await
            .expect_err("nothing is pending");
    assert!(
        err.to_string().contains("already answered"),
        "the guidance must not point at a card that does not exist: {err}"
    );
    h.assert_no_rejections().await;
}

/// Eighth round: a duplicated or delayed approval click that lands while
/// an ask_user question is parked must hear "already answered" WITHOUT
/// consuming the question — the error path's take() destroyed the parked
/// Question and left the card on screen unanswerable.
#[tokio::test]
async fn a_stale_click_never_consumes_a_parked_question() {
    let questions = json!({
        "questions": [{
            "question": "Which tone?",
            "header": "Tone",
            "options": [
                {"label": "Formal", "description": "Business"},
                {"label": "Casual", "description": "Friendly"}
            ]
        }]
    });
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("a.md").to_string_lossy(), "content": "new"}),
            ),
            MockTurn::tool_call("q1", "ask_user", &questions),
            MockTurn::text("Done."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("a.md"), "old").unwrap();

    h.rt.send_message("edit, then ask").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();
    assert_eq!(
        h.rt.resolve_approval(Some(&r1), true, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingAnswer
    );

    // The duplicated click lands while the question is on screen. The
    // guidance must point at the question — "send a message" while parked
    // only queues, so it would steer the user away from the one action
    // that actually carries on (ninth round).
    let err =
        h.rt.resolve_approval(Some(&r1), true, None, false)
            .await
            .expect_err("no approval is pending");
    assert!(
        err.to_string().contains("already answered")
            && err
                .to_string()
                .contains("Answer the question now on screen"),
        "the stale click hears the accurate next step: {err}"
    );
    assert!(
        !err.to_string().contains("Send a message"),
        "queued-only advice must not be offered while a question is parked: {err}"
    );

    // The question survives the stale click and is still answerable.
    let qs = AskUserArgs::parse(&questions).unwrap();
    let answers = json!({"Which tone?": "Formal"});
    assert_eq!(
        h.rt.answer_question(
            Some(AnsweredQuestions {
                call_id: "q1",
                questions: &qs
            }),
            Some(answers)
        )
        .await
        .unwrap(),
        SessionStatus::Idle,
        "the stale click must not have consumed the parked question"
    );
    h.assert_no_rejections().await;
}

/// Tenth round: the question card must be emitted BEFORE its status
/// event, the order park_approval already uses. Status-first opened a
/// gap in which the frontend renders "parked, no card" — flashing the
/// reload affordance before every question card.
#[tokio::test]
async fn the_question_card_precedes_its_status_event() {
    let questions = json!({
        "questions": [{
            "question": "Which tone?",
            "header": "Tone",
            "options": [
                {"label": "Formal", "description": "Business"},
                {"label": "Casual", "description": "Friendly"}
            ]
        }]
    });
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call("q1", "ask_user", &questions),
            MockTurn::text("Done."),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;

    h.rt.send_message("ask me").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingAnswer
    );
    let events = h.drain_events();
    let card = events
        .iter()
        .position(|e| matches!(e, AgentEvent::AskUser { .. }))
        .expect("the question card event");
    let status = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AgentEvent::TaskState {
                    state: SessionStatus::AwaitingAnswer
                }
            )
        })
        .expect("the parked status event");
    assert!(
        card < status,
        "the card arrives before the status that announces it, so no \
         frame ever shows parked-without-card ({card} vs {status})"
    );
    h.assert_no_rejections().await;
}

/// Ninth round, the mirror of the eighth: a stale or duplicated ANSWER
/// submit that lands while an approval is parked must hear accurate
/// guidance WITHOUT consuming the approval — answer_question's unguarded
/// take() destroyed the parked card and stranded the turn.
#[tokio::test]
async fn a_stale_answer_never_consumes_a_parked_approval() {
    let questions = json!({
        "questions": [{
            "question": "Which tone?",
            "header": "Tone",
            "options": [
                {"label": "Formal", "description": "Business"},
                {"label": "Casual", "description": "Friendly"}
            ]
        }]
    });
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call("q1", "ask_user", &questions),
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("a.md").to_string_lossy(), "content": "new"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("a.md"), "old").unwrap();

    h.rt.send_message("ask, then edit").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingAnswer
    );
    let qs = AskUserArgs::parse(&questions).unwrap();
    let answers = json!({"Which tone?": "Formal"});
    assert_eq!(
        h.rt.answer_question(
            Some(AnsweredQuestions {
                call_id: "q1",
                questions: &qs
            }),
            Some(answers.clone())
        )
        .await
        .unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // The duplicated submit lands while the approval card is on screen.
    let err =
        h.rt.answer_question(
            Some(AnsweredQuestions {
                call_id: "q1",
                questions: &qs,
            }),
            Some(answers),
        )
        .await
        .expect_err("no question is pending");
    assert!(
        err.to_string().contains("Answer the card now on screen"),
        "the stale submit hears the accurate next step: {err}"
    );

    // The approval survives the stale submit and still executes.
    assert_eq!(
        h.rt.resolve_approval(Some(&r1), true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle,
        "the stale submit must not have consumed the parked approval"
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("a.md")).unwrap(),
        "new"
    );
    h.assert_no_rejections().await;
}

/// Ninth round: a decision names the card it answers — the rule the
/// approval path has carried since the sixth round now covers questions.
/// A delayed retry of question set A's submit must never be recorded as
/// the answer to a later question set B.
#[tokio::test]
async fn a_stale_answer_cannot_answer_a_newer_question() {
    let ask = |text: &str| {
        json!({
            "questions": [{
                "question": text,
                "header": "Choice",
                "options": [
                    {"label": "First", "description": "one"},
                    {"label": "Second", "description": "two"}
                ]
            }]
        })
    };
    let qa_json = ask("Which tone?");
    let qb_json = ask("Delete which folder?");
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call("qa", "ask_user", &qa_json),
            MockTurn::tool_call("qb", "ask_user", &qb_json),
            MockTurn::text("Done."),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    let qa = AskUserArgs::parse(&qa_json).unwrap();
    let qb = AskUserArgs::parse(&qb_json).unwrap();

    h.rt.send_message("two questions").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingAnswer
    );
    let answers_a = json!({"Which tone?": "Formal"});
    assert_eq!(
        h.rt.answer_question(
            Some(AnsweredQuestions {
                call_id: "qa",
                questions: &qa
            }),
            Some(answers_a.clone())
        )
        .await
        .unwrap(),
        SessionStatus::AwaitingAnswer,
        "question set B parks next"
    );

    // A's delayed retry lands while B is on screen: rejected, and B's
    // answer slot stays empty.
    let err =
        h.rt.answer_question(
            Some(AnsweredQuestions {
                call_id: "qa",
                questions: &qa,
            }),
            Some(answers_a),
        )
        .await
        .expect_err("A was already answered");
    assert!(
        err.to_string().contains("already answered"),
        "the retry hears what happened: {err}"
    );
    assert!(
        !h.entries().iter().any(|e| matches!(
            e,
            SessionEntry::Tool { call_id, .. } if call_id == "qb"
        )),
        "B must not have been answered by A's retry"
    );

    // B is still answerable with B's own answers.
    let answers_b = json!({"Delete which folder?": "First"});
    assert_eq!(
        h.rt.answer_question(
            Some(AnsweredQuestions {
                call_id: "qb",
                questions: &qb
            }),
            Some(answers_b.clone())
        )
        .await
        .unwrap(),
        SessionStatus::Idle
    );
    assert!(
        h.entries().iter().any(|e| matches!(
            e,
            SessionEntry::Tool { call_id, result, .. }
                if call_id == "qb" && result["answers"] == answers_b
        )),
        "B's recorded answers are the user's answers to B"
    );
    h.assert_no_rejections().await;
}

/// Tenth round: models REUSE call ids — the id alone cannot name a
/// question card. A stale retry whose call id matches the newer parked
/// question must still be rejected when the QUESTIONS differ; only a
/// byte-identical set may match (and then the answer is the same either
/// way).
#[tokio::test]
async fn a_reused_call_id_cannot_carry_answers_to_different_questions() {
    let ask = |text: &str| {
        json!({
            "questions": [{
                "question": text,
                "header": "Choice",
                "options": [
                    {"label": "First", "description": "one"},
                    {"label": "Second", "description": "two"}
                ]
            }]
        })
    };
    let qa_json = ask("Which tone?");
    let qb_json = ask("Delete which folder?");
    // The model reuses "q1" for BOTH question sets.
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call("q1", "ask_user", &qa_json),
            MockTurn::tool_call("q1", "ask_user", &qb_json),
            MockTurn::text("Done."),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    let qa = AskUserArgs::parse(&qa_json).unwrap();
    let qb = AskUserArgs::parse(&qb_json).unwrap();

    h.rt.send_message("two questions, one id").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingAnswer
    );
    let answers_a = json!({"Which tone?": "Formal"});
    assert_eq!(
        h.rt.answer_question(
            Some(AnsweredQuestions {
                call_id: "q1",
                questions: &qa
            }),
            Some(answers_a.clone())
        )
        .await
        .unwrap(),
        SessionStatus::AwaitingAnswer,
        "question set B parks next, under the same call id"
    );

    // A's delayed retry arrives — as in production — at a FRESH runtime
    // rebuilt from the log (the identity must be log-derivable, or a
    // rebuilt engine and the frontend disagree about which card is open).
    // It matches on id but NOT on questions: rejected.
    h.reload(PermissionMode::AskToMakeChanges);
    h.rt.answer_question(
        Some(AnsweredQuestions {
            call_id: "q1",
            questions: &qa,
        }),
        Some(answers_a.clone()),
    )
    .await
    .expect_err("the questions on screen are not the ones this submit answers");
    let answered = |h: &Harness| {
        h.entries()
            .iter()
            .filter(|e| matches!(e, SessionEntry::Tool { call_id, .. } if call_id == "q1"))
            .count()
    };
    assert_eq!(answered(&h), 1, "B must not carry A's answers");

    // B answers normally under the shared id — again through a rebuilt
    // runtime, which must accept the legitimate submit.
    h.reload(PermissionMode::AskToMakeChanges);
    let answers_b = json!({"Delete which folder?": "First"});
    assert_eq!(
        h.rt.answer_question(
            Some(AnsweredQuestions {
                call_id: "q1",
                questions: &qb
            }),
            Some(answers_b.clone())
        )
        .await
        .unwrap(),
        SessionStatus::Idle
    );
    assert!(
        h.entries().iter().any(|e| matches!(
            e,
            SessionEntry::Tool { call_id, result, .. }
                if call_id == "q1" && result["answers"] == answers_b
        )),
        "B's recorded answers are the user's answers to B"
    );
    h.assert_no_rejections().await;
}

/// Twelfth round: undoing a failed approve must restore the RECORD the
/// re-take replaced, not just remove the clone — discard() erases the
/// record too, so a Forfeit silently became "no record" and the file's
/// NEXT mutation rebaselined agent-written content as the user's
/// original with an ordinary-looking card (the sixth-round
/// silent-rebaseline hole, re-opened by the eleventh round's undo).
/// The test crosses the reload boundary and asserts the invariant the
/// Forfeit record exists for: the next mutation still cards honestly.
#[tokio::test]
async fn a_forfeit_survives_a_failed_approve_and_its_denial() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("locked.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("w1", "write_file", &json!({"path": path, "content": "v1"})),
            MockTurn::text("One."),
            // See the note in the rearm test: a file this task wrote is
            // re-read before it is replaced (eighteenth round).
            MockTurn::tool_call("r2", "read_file", &json!({"path": path})),
            MockTurn::tool_call("w2", "write_file", &json!({"path": path, "content": "v2"})),
            MockTurn::text("Two."),
            MockTurn::tool_call("r3", "read_file", &json!({"path": path})),
            MockTurn::tool_call("w3", "write_file", &json!({"path": path, "content": "v3"})),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("locked.md"), "original").unwrap();
    let session_dir = h.store.data_root().session_dir(&h.session_id);

    // Turn one establishes the Forfeit: a broken backup index cards the
    // write (re-take promised), the re-take fails too (bare card), the
    // index heals, and approving the bare card records the forfeit and
    // runs the write.
    std::fs::create_dir_all(session_dir.join("backup-index.json")).unwrap();
    h.rt.send_message("turn one").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingApproval,
        "the failed re-take re-presents the bare card"
    );
    std::fs::remove_dir(session_dir.join("backup-index.json")).unwrap();
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle,
        "the bare approval records the forfeit and runs"
    );

    // Turn two: the next mutation cards through the forfeit chain
    // (re-take promised). Approving it re-takes successfully — replacing
    // the Forfeit record — but the decision append fails, so the undo
    // must put the Forfeit BACK, not erase the file's record.
    h.rt.send_message("turn two").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r2 = h.parked_request_id();
    let saved = h.break_log();
    h.rt.resolve_approval(Some(&r2), true, None, false)
        .await
        .expect_err("the decision could not land");
    h.heal_log(saved);
    // The same two guarantees the sibling test makes, asserted here too:
    // without them this reproduction passes even if a regression moved the
    // execution ahead of the decision append, or left the re-take's clone
    // behind (thirteenth round).
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("locked.md")).unwrap(),
        "v1",
        "the failed approve ran nothing"
    );
    let leftovers: Vec<_> = walkdir_files(&session_dir.join("backups"));
    assert!(
        leftovers.is_empty(),
        "the failed approve undid its own re-take: {leftovers:?}"
    );

    // As in production, the user's Deny arrives in a FRESH runtime.
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.resolve_approval(Some(&r2), false, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );

    // The invariant the record exists for: the file's NEXT mutation must
    // still present the honest override card — under the erased record it
    // silently rebaselined agent-written content and showed an
    // ordinary-looking card instead.
    h.rt.send_message("turn three").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let card = h
        .entries()
        .iter()
        .rev()
        .find_map(|e| match e {
            SessionEntry::ApprovalRequest {
                call_id,
                backup_error,
                ..
            } if call_id == "w3" => Some(backup_error.clone()),
            _ => None,
        })
        .expect("the third write parked on a card");
    let card = card.expect(
        "the forfeit chain still cards honestly; a clean backup here means \
         agent content was silently rebaselined as the user's original",
    );
    // WHICH record came back matters: a stale BackedUp would also produce
    // an error card here ("cleared or expired"), so asserting only that
    // SOME error exists cannot tell a correct restore from a wrong one
    // (thirteenth round).
    assert!(
        card.contains("approved to run without a backup"),
        "the record restored must be the Forfeit itself, not some other \
         error-producing record — a stale copy record says \"cleared or \
         expired\" instead: {card}"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, fourteenth xhigh round): an
/// approve-time re-take can write a created-by-session record, and the
/// log never learns the path — the card was logged before the re-take
/// ran. If the process then dies before the tool result, the re-asked
/// card carries no trace of that record and no denial could take it
/// back, so the path stayed exempt from backups forever. The cleanup is
/// therefore derived from the call and the filesystem, not from what the
/// card remembers: a record for a path with no file is a lie whoever
/// wrote it.
#[tokio::test]
async fn a_denial_clears_a_created_record_the_card_never_knew_about() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("ghost.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call(
                "g1",
                "write_file",
                &json!({"path": path, "content": "agent draft"}),
            ),
            MockTurn::text("Declined."),
            MockTurn::tool_call(
                "g2",
                "write_file",
                &json!({"path": path, "content": "agent revision"}),
            ),
            MockTurn::text("Asked again."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("ghost.md");

    // Card time with an unreadable index: the computation records nothing,
    // so the card's log entry carries no created path at all — the shape
    // an approve-time re-take's record is invisible in.
    let session_dir = h.store.data_root().session_dir(&h.session_id);
    std::fs::create_dir_all(session_dir.join("backup-index.json")).unwrap();
    h.rt.send_message("write it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();
    std::fs::remove_dir(session_dir.join("backup-index.json")).unwrap();

    // Now the record appears — as a re-take would write it — with nothing
    // in the log naming it.
    let side = BackupStore::new(session_dir.clone(), vec![h.grant.path().to_path_buf()]);
    side.ensure_backup(&file).unwrap();
    assert!(!file.exists(), "nothing was created");

    assert_eq!(
        h.user_resolves(Some(&r1), false).await.unwrap(),
        SessionStatus::Idle
    );

    // The user creates the file themselves; the agent's next write to it
    // must be backed up.
    std::fs::write(&file, "the user's own ghost").unwrap();
    h.rt.send_message("now revise it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let (backup_id, backup_error) = card_backup(&h, "g2");
    assert_eq!(backup_error, None, "nothing should have gone wrong");
    let backup_id = backup_id.expect(
        "a created-by-session record for a path with no file is a lie and \
         must not survive the denial, whoever wrote it",
    );
    assert_clone_holds(&h, &backup_id, "the user's own ghost");
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, fifteenth round): the fourteenth
/// round narrowed the deny-side cleanup to "no decision is on disk",
/// which also caught DENIALS interrupted before their result landed. A
/// denial is unambiguous evidence the tool never ran — the decision is
/// always persisted first — so completing one must still discard the copy
/// the refused request took. Only an APPROVED decision leaves the outcome
/// unknown.
#[tokio::test]
async fn a_denial_completed_after_a_restart_still_discards_the_refused_copy() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "d1",
                "write_file",
                &json!({"path": g.join("private.md").to_string_lossy(), "content": "agent edit"}),
            ),
            MockTurn::text("Understood."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("private.md"), "the user's file").unwrap();
    let backups = h
        .store
        .data_root()
        .session_dir(&h.session_id)
        .join("backups");

    h.rt.send_message("edit it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();
    assert!(
        !walkdir_files(&backups).is_empty(),
        "the card took a copy of the user's file"
    );

    // The user denies; the decision lands, then the app dies before the
    // denial's result is appended.
    h.append(&SessionEntry::ApprovalDecision {
        request_id: r1.clone(),
        ts: 5,
        decision: ApprovalOutcome::Denied,
        message: None,
        remember: false,
    });

    // On relaunch the interrupted denial is completed.
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(h.rt.resume().await.unwrap(), SessionStatus::Idle);

    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("private.md")).unwrap(),
        "the user's file",
        "the refused change never ran"
    );
    let leftovers = walkdir_files(&backups);
    assert!(
        leftovers.is_empty(),
        "a copy of a file the user refused must not survive the denial, whenever it \
         was completed: {leftovers:?}"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, sixteenth round): "a Denied
/// decision means the tool never ran" is false when the denial FOLLOWS an
/// approval for the same request. Approve, crash before the result, deny
/// on the re-ask, crash again — the replayed card comes back as Denied
/// while the file already holds agent content, and completing that denial
/// deleted the user's only copy. What decides is whether the request was
/// EVER approved, not what the user last said.
#[tokio::test]
async fn a_denial_after_an_approval_keeps_the_copy_the_approval_may_have_used() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("notes.md").to_string_lossy(), "content": "agent edit"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().join("notes.md");
    std::fs::write(&file, "the user's original").unwrap();
    let backups = h
        .store
        .data_root()
        .session_dir(&h.session_id)
        .join("backups");

    h.rt.send_message("edit it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // Approved, the write runs, and the app dies before the result lands.
    h.append(&SessionEntry::ApprovalDecision {
        request_id: r1.clone(),
        ts: 5,
        decision: ApprovalOutcome::Approved,
        message: None,
        remember: false,
    });
    std::fs::write(&file, "agent edit").unwrap();

    // The card is re-asked; the user, unsure, denies — and the app dies
    // AGAIN before the denial's result lands. The log now ends with a
    // Denied entry after an Approved one, and no result for either.
    h.append(&SessionEntry::ApprovalDecision {
        request_id: r1.clone(),
        ts: 6,
        decision: ApprovalOutcome::Denied,
        message: None,
        remember: false,
    });

    // On the next relaunch the interrupted denial is completed. It must
    // STILL keep the copy: the approval before it may have run — and did.
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(h.rt.resume().await.unwrap(), SessionStatus::Idle);

    let copies = walkdir_files(&backups);
    assert_eq!(
        copies.len(),
        1,
        "the user's only pre-change copy must survive: {copies:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&copies[0]).unwrap(),
        "the user's original"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, sixteenth round): on a crash-window
/// re-ask the decision is already on disk, so the re-append is skipped —
/// and with it an "always allow" choice made on that card. The gate rule
/// is rebuilt from the log on every command, so a choice that never
/// reaches the log silently evaporates.
#[tokio::test]
async fn an_always_allow_choice_survives_a_crash_window_reask() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("notes.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("w1", "write_file", &json!({"path": path, "content": "one"})),
            MockTurn::text("First."),
            MockTurn::tool_call("w2", "write_file", &json!({"path": path, "content": "two"})),
            MockTurn::text("Second."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("notes.md"), "original").unwrap();

    h.rt.send_message("edit it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // Approved, then the app dies before the result lands.
    h.append(&SessionEntry::ApprovalDecision {
        request_id: r1.clone(),
        ts: 5,
        decision: ApprovalOutcome::Approved,
        message: None,
        remember: false,
    });

    // On the re-ask the user approves again and ticks "always allow".
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.resolve_approval(Some(&r1), true, None, true)
            .await
            .unwrap(),
        SessionStatus::Idle
    );

    // The next write must run unattended. It arrives in a FRESH runtime,
    // as every command does in production, so the gate is rebuilt from the
    // log — which is the only place the choice can have survived.
    h.reload(PermissionMode::AskToMakeChanges);
    h.rt.send_message("edit it again").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::Idle,
        "the remembered choice must have been logged; a second card here \
         means it was dropped"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, seventeenth round): when the
/// approve-time recheck for a parked create card cannot take its copy, it
/// must still OFFER to take one on the second approval — the offer every
/// other single-file backup failure carries. Built without it, the
/// override card ran bare and the file that had appeared was overwritten
/// with no copy at all.
#[tokio::test]
async fn a_create_card_that_cannot_copy_still_offers_to_retake() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "n1",
                "write_file",
                &json!({"path": g.join("notes.md").to_string_lossy(), "content": "agent draft"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("notes.md");
    let session_dir = h.store.data_root().session_dir(&h.session_id);
    assert!(!file.exists(), "the path starts empty");

    h.rt.send_message("write it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // A file appears at the path, and the backup index breaks, so the
    // approve-time copy cannot be taken.
    std::fs::write(&file, "the user's own notes").unwrap();
    std::fs::create_dir_all(session_dir.join("backup-index.json")).unwrap();

    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::AwaitingApproval,
        "the failed copy re-presents the card instead of running bare"
    );
    let (_, backup_error) = card_backup(&h, "n1");
    assert!(backup_error.is_some(), "the card says the copy failed");
    let rearm = h
        .entries()
        .iter()
        .rev()
        .find_map(|e| match e {
            SessionEntry::ApprovalRequest {
                call_id,
                backup_rearm,
                ..
            } if call_id == "n1" => Some(*backup_rearm),
            _ => None,
        })
        .expect("the re-presented card was logged");
    assert!(
        rearm,
        "the re-presented card must offer to take a copy on the second \
         approval; without it the override runs bare and the file that \
         appeared is overwritten with nothing saved"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, seventeenth round): the same
/// approve-time recheck must not run in the crash window. A decision
/// already on disk means the tool MAY have run, so a file at the path can
/// be the agent's OWN output — copying it would record that draft as the
/// version from before this task's changes, and a restore would hand it
/// back as the user's original.
#[tokio::test]
async fn a_crash_window_reapprove_does_not_baseline_the_agents_own_draft() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "n1",
                "write_file",
                &json!({"path": g.join("notes.md").to_string_lossy(), "content": "agent draft"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("notes.md");
    let backups = h
        .store
        .data_root()
        .session_dir(&h.session_id)
        .join("backups");

    h.rt.send_message("write it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // Approved; the tool creates the file; the app dies before the result.
    h.append(&SessionEntry::ApprovalDecision {
        request_id: r1.clone(),
        ts: 5,
        decision: ApprovalOutcome::Approved,
        message: None,
        remember: false,
    });
    std::fs::write(&file, "agent draft").unwrap();

    // The card is re-asked and approved again.
    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );

    let copies = walkdir_files(&backups);
    assert!(
        copies.is_empty(),
        "the agent's own draft must not be copied as this path's pre-change \
         version: {copies:?}"
    );
    // Eighteenth round: skipping the copy is only half of it. With no
    // record either, the NEXT change to this path clones the draft as a
    // clean "original" — the sixth round's hole, reopened by the fix for
    // the seventeenth. The forfeit is what keeps that path on the override
    // card instead.
    assert_eq!(
        index_kind(&h, &file),
        Some("forfeit".to_string()),
        "a path whose copy was skipped must say so in the index"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, eighteenth round): the OTHER half of
/// the crash window. The seventeenth round stopped the approve-time
/// recheck from copying the agent's own draft by skipping it whenever a
/// decision was already on disk — which also skipped it when the tool
/// never ran and the file at the path is the USER'S. Their file was then
/// overwritten with no copy and no record at all.
///
/// The two halves are told apart by reading the file: it either holds
/// exactly what this call would write, or it does not.
#[tokio::test]
async fn a_crash_window_reapprove_copies_a_file_the_user_put_there() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "n1",
                "write_file",
                &json!({"path": g.join("notes.md").to_string_lossy(), "content": "agent draft"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("notes.md");
    let backups = h
        .store
        .data_root()
        .session_dir(&h.session_id)
        .join("backups");
    assert!(!file.exists(), "the path starts empty");

    h.rt.send_message("write it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // Approved, and the app dies BEFORE the tool runs. While it is down
    // the user writes the file themselves.
    h.append(&SessionEntry::ApprovalDecision {
        request_id: r1.clone(),
        ts: 5,
        decision: ApprovalOutcome::Approved,
        message: None,
        remember: false,
    });
    std::fs::write(&file, "the user's own notes").unwrap();

    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );

    let copies = walkdir_files(&backups);
    assert_eq!(
        copies.len(),
        1,
        "the file the user put there must be copied before it is replaced: {copies:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&copies[0]).unwrap(),
        "the user's own notes",
        "and the copy must hold THEIR content, not the agent's"
    );
    h.assert_no_rejections().await;
}

/// The user's 2026-08-13 decision, rebuilt after the seventeenth round
/// found six ways the tracked version of it went wrong. A whole-file
/// write is composed from whatever the assistant last read. If the user
/// has edited the file since — the ordinary case of steering the output
/// between turns — writing that content discards their edits, and the
/// copy the backup holds is from before ANY edits, so it does not contain
/// them either. The call is refused until the assistant reads again.
///
/// Asked of the log, not of tracked state: nothing to keep in sync and
/// nothing another tool can quietly disarm.
#[tokio::test]
async fn a_wholesale_write_is_refused_until_the_file_is_read_again() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("report.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("r1", "read_file", &json!({"path": path})),
            MockTurn::text("Read it."),
            // A new user message later, it rewrites from that old picture.
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "the assistant's rewrite"}),
            ),
            MockTurn::text("Refused."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("report.md");
    std::fs::write(&file, "the original").unwrap();

    h.rt.send_message("have a look").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);

    // The user refines it themselves, then asks for more.
    std::fs::write(&file, "the original, with the user's careful edits").unwrap();
    h.rt.send_message("now tidy it up").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::Idle,
        "the write is refused before any card: there is nothing to approve"
    );

    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "the original, with the user's careful edits",
        "the user's edits survive"
    );
    let refusal = h.tool_result("w1");
    assert!(
        refusal.contains("stale_overwrite") && refusal.contains("not what you last read"),
        "the refusal must name itself and say what to do: {refusal}"
    );
    // Eighteenth round: the refusal is a row in the live action feed like
    // any other tool result, and the feed builds a row on ToolStarted. A
    // finish with no start is dropped, so emitting only the finish made
    // every refusal invisible until the transcript was rebuilt.
    let feed: Vec<_> = h
        .drain_events()
        .into_iter()
        .filter_map(|e| match e {
            AgentEvent::ToolStarted { call_id, .. } if call_id == "w1" => Some("started"),
            AgentEvent::ToolFinished { call_id, .. } if call_id == "w1" => Some("finished"),
            _ => None,
        })
        .collect();
    assert_eq!(
        feed,
        vec!["started", "finished"],
        "a refused call must open a row before it closes one"
    );
    h.assert_no_rejections().await;
}

/// The refusal has to be a detour, not a wall: the model reads the file
/// and writes it, in the same run, and that write goes through. Also the
/// test that the rule reads the CURRENT log — the check runs twice in one
/// run, with the recovering read recorded between them, so a lookup that
/// did not see that read would refuse forever.
#[tokio::test]
async fn a_refused_write_lands_once_the_model_reads_the_file() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("report.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("r1", "read_file", &json!({"path": path})),
            MockTurn::text("Read it."),
            // Next turn: writes from the old picture and is refused...
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "composed from the old picture"}),
            ),
            // ...reads, and writes again.
            MockTurn::tool_call("r2", "read_file", &json!({"path": path})),
            MockTurn::tool_call(
                "w2",
                "write_file",
                &json!({"path": path, "content": "composed from what is there now"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("report.md");
    std::fs::write(&file, "the original").unwrap();

    h.rt.send_message("have a look").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);

    std::fs::write(&file, "the original, with the user's careful edits").unwrap();
    h.rt.send_message("now tidy it up").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval,
        "the second write reached its card"
    );
    let r1 = h.parked_request_id();
    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "composed from what is there now",
        "the write that follows a fresh read must run"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, eighteenth round): the rule counted
/// only reads, so a file the task CREATED was exempt from it forever —
/// and that is the file the user is likeliest to have edited, because it
/// is the draft they asked for. Their edits were overwritten by the
/// assistant's memory of what it wrote, and the pre-task copy does not
/// hold them either: there was no file before the task.
#[tokio::test]
async fn a_file_this_task_wrote_is_re_read_before_it_is_replaced() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("draft.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "the assistant's draft"}),
            ),
            MockTurn::text("Made it."),
            // A turn later it rewrites the whole thing from memory.
            MockTurn::tool_call(
                "w2",
                "write_file",
                &json!({"path": path, "content": "the assistant's draft, plus a conclusion"}),
            ),
            MockTurn::text("Refused."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("draft.md");

    h.rt.send_message("write me a draft").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();
    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );

    // The user rewrites two paragraphs of the draft, then asks for more.
    std::fs::write(&file, "the user's own version of the draft").unwrap();
    h.rt.send_message("now add a conclusion").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::Idle,
        "the second write is refused before any card"
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "the user's own version of the draft",
        "the user's edits to the assistant's own draft survive"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, eighteenth round): every whole-file
/// write parks on a card, and a card outlives restarts. The log cannot
/// answer whether the file moved on while it sat there — the read is in
/// the same turn as the write, so "read since the user last spoke" stays
/// true for as long as the card waits. The copy taken when the card was
/// made is what answers it.
#[tokio::test]
async fn a_parked_write_is_refused_when_the_file_changed_under_the_card() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("report.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("r1", "read_file", &json!({"path": path})),
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "the assistant's rewrite"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("report.md");
    std::fs::write(&file, "the original").unwrap();

    h.rt.send_message("tidy this up").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // The user edits the file themselves before answering the card.
    std::fs::write(&file, "the original, with the user's careful edits").unwrap();

    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "the original, with the user's careful edits",
        "approving a card whose file has moved on must not run the stale write"
    );
    let refusal = h.tool_result("w1");
    assert!(
        refusal.contains("has changed since this was proposed"),
        "the model is told what actually happened: {refusal}"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, twentieth round): a whole-file
/// write to a file the assistant NEVER read has no digest in the log, so
/// the log rule passes it — correctly, since it holds no stale picture.
/// But the write still must not land on top of an edit the user makes
/// while its card is parked. Deleting the card-copy comparison in the
/// nineteenth round left that case with nothing at all: the write ran,
/// and the copy taken at card time is from before the edit, so the edit
/// was in neither place.
#[tokio::test]
async fn a_blind_write_is_refused_when_the_file_changed_under_the_card() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            // No read anywhere: the model writes the file blind.
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({
                    "path": g.join("report.md").to_string_lossy(),
                    "content": "the assistant's rewrite",
                }),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("report.md");
    std::fs::write(&file, "the original").unwrap();

    h.rt.send_message("rewrite it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // The user edits the file themselves before answering the card.
    std::fs::write(&file, "the original, with the user's careful edits").unwrap();

    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "the original, with the user's careful edits",
        "a blind write must not overwrite an edit made while its card waited"
    );
    // And for the right reason: unchanged bytes alone would also hold if
    // the write simply failed (twenty-first round).
    let refusal = h.tool_result("w1");
    assert!(
        refusal.contains("stale_overwrite")
            && refusal.contains("has changed since this was proposed"),
        "the guard fired and said why: {refusal}"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, twentieth round): the refusal for a
/// partial look told the model to continue with an offset, and an offset
/// read records no digest — so following the instruction could never
/// clear the refusal, and any file past the default read limit looped to
/// the turn cap. The instruction now names the thing that works, and this
/// is the test that it does.
#[tokio::test]
async fn a_partial_read_is_cleared_by_reading_the_whole_file() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("long.md").to_string_lossy().into_owned();
        vec![
            // A truncated read, then a write: refused.
            MockTurn::tool_call("r1", "read_file", &json!({"path": path, "limit": 2})),
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "one\ntwo\n"}),
            ),
            // The model does what the refusal says: reads it in one call.
            MockTurn::tool_call("r2", "read_file", &json!({"path": path, "limit": 500})),
            MockTurn::tool_call(
                "w2",
                "write_file",
                &json!({"path": path, "content": "the whole thing, rewritten"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("long.md");
    std::fs::write(&file, "one\ntwo\nthree\nfour\nfive\n").unwrap();

    h.rt.send_message("shorten it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval,
        "the second write, after a complete read, reaches its card"
    );
    let refusal = h.tool_result("w1");
    assert!(
        refusal.contains("read_file takes a limit"),
        "the refusal names a step that actually clears it: {refusal}"
    );
    let r1 = h.parked_request_id();
    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "the whole thing, rewritten"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, twentieth round): the rule read ANY
/// successful tool result carrying a `path`, so what counted as a look was
/// an untyped convention rather than something a tool opts into. Two
/// consequences, and this covers the dangerous one: a result from some
/// other tool that happened to carry a field named `digest` would have
/// been read as a complete look at the file, licensing an overwrite of a
/// file the assistant never saw in that state.
#[tokio::test]
async fn only_the_tools_that_record_digests_count_as_a_look() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("report.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("r1", "read_file", &json!({"path": path})),
            MockTurn::text("Read it."),
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "the assistant's rewrite"}),
            ),
            MockTurn::text("Refused."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("report.md");
    std::fs::write(&file, "the original").unwrap();

    h.rt.send_message("have a look").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);

    // The user edits the file, and some OTHER tool records a result for
    // that path carrying the file's current digest.
    let edited = "the original, with the user's careful edits";
    std::fs::write(&file, edited).unwrap();
    h.append(&SessionEntry::Assistant {
        id: "as1".into(),
        ts: 8,
        content: None,
        tool_calls: vec![ToolCall {
            id: "s1".into(),
            name: "shell".into(),
            arguments: json!({"command": "touch report.md"}),
        }],
        model: "mock-model".into(),
        usage: None,
        stop: Some(edge_core::protocol::StopReason::ToolCalls),
        interrupted: false,
        thinking: None,
        thinking_ms: None,
        answers_through: None,
    });
    h.append(&SessionEntry::Tool {
        call_id: "s1".into(),
        ts: 9,
        name: "shell".into(),
        status: ToolResultStatus::Ok,
        result: json!({
            "path": file.to_string_lossy(),
            "digest": edge_core::digest::of_bytes(edited.as_bytes()),
        }),
    });

    h.rt.send_message("now tidy it up").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::Idle,
        "the write is refused: only read_file and write_file speak here"
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        edited,
        "another tool's result must not vouch for a file the assistant never saw"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, twentieth round): a targeted edit
/// carries a `path` and no digest, so under the shape-matching rule it
/// downgraded a complete read to "partial" — and the ordinary read, edit,
/// rewrite turn was refused with a message that was simply false. It is
/// still refused, because the edit changed the file, but for the true
/// reason and with the instruction that fits it.
#[tokio::test]
async fn an_edit_leaves_the_read_speaking_for_what_was_seen() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("report.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("r1", "read_file", &json!({"path": path})),
            MockTurn::tool_call(
                "e1",
                "edit_file",
                &json!({"path": path, "old_text": "original", "new_text": "revised"}),
            ),
            MockTurn::text("Edited."),
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "a full rewrite"}),
            ),
            MockTurn::text("Refused."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("report.md");
    std::fs::write(&file, "the original").unwrap();

    h.rt.send_message("fix the wording").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();
    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );

    h.rt.send_message("now restructure it").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    let refusal = h.tool_result("w1");
    assert!(
        refusal.contains("not what you last read"),
        "the reason must be the true one, not that the read fell short: {refusal}"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, twenty-second round): the same
/// question, asked for a tool that is not a whole-file write. The fix a
/// round earlier was made inside a write-only check, so edit_file on a
/// path holding no file still recorded a permanent "no backup was taken
/// here" against it — and once a file appeared there, every later change
/// was routed onto the "nothing restorable" card.
#[tokio::test]
async fn an_edit_of_a_missing_file_earns_no_forfeit() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "e1",
                "edit_file",
                &json!({
                    "path": g.join("gone.md").to_string_lossy(),
                    "old_text": "a",
                    "new_text": "b",
                }),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("gone.md");
    assert!(!file.exists(), "the path holds no file");

    h.rt.send_message("fix it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // Approved, then the app dies before the tool runs. An edit that ran
    // would have left a file behind, so the empty path is proof it did not.
    h.append(&SessionEntry::ApprovalDecision {
        request_id: r1.clone(),
        ts: 5,
        decision: ApprovalOutcome::Approved,
        message: None,
        remember: false,
    });

    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        index_kind(&h, &file),
        None,
        "a call that left no file behind did not run, so nothing is forfeit"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, twenty-first round): the
/// crash-window question read the call's CONTENT before it read the file,
/// so a malformed write_file answered "cannot tell" where it should have
/// answered a flat no — and the caller's conservative reading of "cannot
/// tell" recorded a forfeit against a path the write never touched, which
/// forces every later change there onto the "nothing restorable" card.
#[tokio::test]
async fn a_malformed_write_earns_no_forfeit_in_the_crash_window() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            // `content` as a number: the call is rejected on execution.
            MockTurn::tool_call(
                "n1",
                "write_file",
                &json!({"path": g.join("notes.md").to_string_lossy(), "content": 12345}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("notes.md");
    assert!(!file.exists(), "the path starts empty");

    h.rt.send_message("write it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // Approved, then the app dies before the tool runs. Nothing appears at
    // the path, because the call could never have written anything.
    h.append(&SessionEntry::ApprovalDecision {
        request_id: r1.clone(),
        ts: 5,
        decision: ApprovalOutcome::Approved,
        message: None,
        remember: false,
    });

    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        index_kind(&h, &file),
        None,
        "a call that wrote nothing must not forfeit the path's future backups"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, twentieth round): the partial branch
/// refused a file it could not read, while the documented rule — and the
/// other branch — let one through. The model would read (same I/O error),
/// write, and be refused identically until the turn cap. The file is
/// hashed once now, before any branch, so one answer covers them all.
///
/// The target is made unreadable by becoming a DIRECTORY, not by mode
/// bits: chmod 000 does not stop root, so under a root CI container the
/// mode-bits version asserted the right outcome for the wrong reason, and
/// the skip added to say so went to a stderr libtest swallows for passing
/// tests (twenty-third round). A directory refuses everyone.
///
/// The branch under test is "the digest could not be taken", which does
/// not distinguish why — EISDIR and EACCES reach it alike — so the name
/// says target rather than file, and does not promise coverage of one
/// particular errno (twenty-fourth round).
#[tokio::test]
async fn an_unreadable_target_is_left_to_the_write_to_report() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("locked.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("r1", "read_file", &json!({"path": path, "limit": 1})),
            MockTurn::text("Read some of it."),
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "rewritten"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("locked.md");
    std::fs::write(&file, "one\ntwo\nthree\n").unwrap();

    // A truncated read: the last look is PARTIAL.
    h.rt.send_message("have a look").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);

    // Then the path stops being a readable file.
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();

    h.rt.send_message("rewrite it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval,
        "a target that cannot be read is the write's error to report, not a refusal to loop on"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, nineteenth round): the guard that
/// compared the card's own copy only worked for a file's FIRST write in a
/// task. Every later card carries the baseline an earlier mutation took,
/// so the comparison was skipped and edits made while the SECOND card sat
/// on screen were overwritten. Asking whether the file is what the
/// assistant last read has no such first-time-only condition.
#[tokio::test]
async fn a_second_card_for_the_same_file_protects_edits_too() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("report.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("r1", "read_file", &json!({"path": path})),
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "first"}),
            ),
            MockTurn::text("One."),
            MockTurn::tool_call("r2", "read_file", &json!({"path": path})),
            MockTurn::tool_call(
                "w2",
                "write_file",
                &json!({"path": path, "content": "second"}),
            ),
            MockTurn::text("Two."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("report.md");
    std::fs::write(&file, "the original").unwrap();

    // Turn one: read, write, approve. The path now has a baseline, so
    // every later card for it carries backup_fresh = false.
    h.rt.send_message("tidy this up").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();
    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );

    // Turn two: read, write, and the user edits while THAT card waits.
    h.rt.send_message("again please").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r2 = h.parked_request_id();
    // Positively: find the card and assert what it carries. Asserting
    // "no card with backup_fresh" instead also passed when there was no
    // card at all, so a change that stopped carding w2 would have left
    // the comment false and the test green (twentieth round).
    let second_card_fresh = h
        .entries()
        .iter()
        .rev()
        .find_map(|e| match e {
            SessionEntry::ApprovalRequest {
                call_id,
                backup_fresh,
                ..
            } if call_id == "w2" => Some(*backup_fresh),
            _ => None,
        })
        .expect("the second write was carded");
    assert!(
        !second_card_fresh,
        "the second card carries the earlier baseline, which is the shape that used to skip \
         the check"
    );
    std::fs::write(&file, "first, with the user's careful edits").unwrap();

    assert_eq!(
        h.user_resolves(Some(&r2), true).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "first, with the user's careful edits",
        "the second card protects the user's edits like the first"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, nineteenth round): read_file's
/// `truncated` flag only means "there are lines after this window", so a
/// read that STARTS at an offset reported a complete look and licensed a
/// write that deleted everything before the window. The digest rides only
/// a read that began at line 1 with nothing left after it.
#[tokio::test]
async fn an_offset_read_does_not_license_a_whole_file_write() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("long.md").to_string_lossy().into_owned();
        vec![
            // The tail of the file, and nothing after it: truncated is
            // false, and the old rule read that as "seen it all".
            MockTurn::tool_call("r1", "read_file", &json!({"path": path, "offset": 4})),
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "four\nfive\n"}),
            ),
            MockTurn::text("Refused."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("long.md");
    let whole = "one\ntwo\nthree\nfour\nfive\n";
    std::fs::write(&file, whole).unwrap();

    h.rt.send_message("trim it").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        whole,
        "the lines before the read window are still there"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, nineteenth round): an approval card
/// is a pause the user spends at their files, and the rule it replaced
/// could not see it — a second write queued behind the parked one was
/// checked against a picture taken before the pause. Nothing about this
/// rule depends on noticing pauses.
#[tokio::test]
async fn a_file_edited_while_a_card_waits_is_not_overwritten_by_the_queue() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let a = g.join("a.md").to_string_lossy().into_owned();
        let b = g.join("b.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("ra", "read_file", &json!({"path": a})),
            MockTurn::tool_call("rb", "read_file", &json!({"path": b})),
            // Both writes announced together: the first parks, the second
            // waits in the queue behind it.
            MockTurn::two_tool_calls(
                (
                    "wa",
                    "write_file",
                    &json!({"path": a, "content": "rewritten a"}),
                ),
                (
                    "wb",
                    "write_file",
                    &json!({"path": b, "content": "rewritten b"}),
                ),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let root = h.grant.path().canonicalize().unwrap();
    std::fs::write(root.join("a.md"), "original a").unwrap();
    std::fs::write(root.join("b.md"), "original b").unwrap();

    h.rt.send_message("rewrite both").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );

    // Ten minutes at the card, spent editing the OTHER file.
    std::fs::write(
        root.join("b.md"),
        "original b, with the user's careful edits",
    )
    .unwrap();

    let r1 = h.parked_request_id();
    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle,
        "a.md runs; the queued write of b.md is refused before it can even be carded"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("a.md")).unwrap(),
        "rewritten a"
    );
    let refusal = h.tool_result("wb");
    assert!(
        refusal.contains("stale_overwrite"),
        "the queued write is refused, not carded and not run: {refusal}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("b.md")).unwrap(),
        "original b, with the user's careful edits",
        "a write queued behind a parked card is checked against the file as it is now"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, nineteenth round): in the crash
/// window the write may already have run, and refusing it then told the
/// user "nothing was changed" about a file that had in fact been
/// rewritten. A file holding exactly this call's own output is not
/// something to protect from this call.
#[tokio::test]
async fn a_write_that_already_ran_is_not_refused_as_stale() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("report.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("r1", "read_file", &json!({"path": path})),
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "the assistant's rewrite"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("report.md");
    std::fs::write(&file, "the original").unwrap();

    h.rt.send_message("tidy this up").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // Approved; the write runs; the app dies before the result lands.
    h.append(&SessionEntry::ApprovalDecision {
        request_id: r1.clone(),
        ts: 5,
        decision: ApprovalOutcome::Approved,
        message: None,
        remember: false,
    });
    std::fs::write(&file, "the assistant's rewrite").unwrap();

    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );
    let result = h.tool_result("w1");
    assert!(
        !result.contains("stale_overwrite"),
        "a write whose output is already on disk must not be reported as changing nothing: \
         {result}"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, nineteenth round): in the crash
/// window, a path that holds NO file is decisive evidence the create never
/// ran — a create that ran leaves a file. Reading that as "undecided"
/// recorded a forfeit against a path holding nothing, and every later
/// change to it was then forced onto the "nothing restorable" card.
#[tokio::test]
async fn a_create_that_never_ran_earns_no_forfeit() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "n1",
                "write_file",
                &json!({"path": g.join("notes.md").to_string_lossy(), "content": "agent draft"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("notes.md");
    assert!(!file.exists(), "the path starts empty");

    h.rt.send_message("write it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // Approved, then the app dies BEFORE the tool runs. Nobody touches the
    // path while it is down.
    h.append(&SessionEntry::ApprovalDecision {
        request_id: r1.clone(),
        ts: 5,
        decision: ApprovalOutcome::Approved,
        message: None,
        remember: false,
    });

    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        index_kind(&h, &file),
        None,
        "a create that left no file behind did not run, so nothing is forfeit"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, nineteenth round): the check keys on
/// the PATH argument alone. Keying it on a well-formed (path, content)
/// pair narrowed the rule to well-formed calls, so a write whose content
/// was not a string skipped every check on its way to being rejected —
/// including the crash-window branch, which recorded a forfeit for it.
#[tokio::test]
async fn a_malformed_write_is_still_inside_the_rule() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("report.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("r1", "read_file", &json!({"path": path})),
            MockTurn::text("Read it."),
            // `content` as a number, which providers do emit.
            MockTurn::tool_call("w1", "write_file", &json!({"path": path, "content": 12345})),
            MockTurn::text("Refused."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("report.md");
    std::fs::write(&file, "the original").unwrap();

    h.rt.send_message("have a look").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    std::fs::write(&file, "the original, with the user's careful edits").unwrap();
    h.rt.send_message("now tidy it up").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);

    let refusal = h.tool_result("w1");
    assert!(
        refusal.contains("stale_overwrite"),
        "a malformed call is still a call at this path: {refusal}"
    );
    h.assert_no_rejections().await;
}

/// Typing does not change a file, so it does not refuse a write
/// (2026-08-13, nineteenth round). The previous rule reset a freshness
/// window on every user message, which meant a message typed while the
/// assistant was working refused its next write and cost a re-read — kept
/// deliberately then, because the log could not tell "typed" from "typed
/// and edited". Asking whether the FILE changed answers that question
/// directly, and the awkward trade disappears with it.
#[tokio::test]
async fn typing_while_the_assistant_works_does_not_refuse_its_write() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("report.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("r1", "read_file", &json!({"path": path})),
            MockTurn::text("Read it."),
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "the assistant's rewrite"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("report.md");
    std::fs::write(&file, "the original").unwrap();

    h.rt.send_message("have a look").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);

    // "also make it shorter", typed while the assistant was still working:
    // the entry lands immediately, marked queued. The file is untouched.
    h.append(&SessionEntry::User {
        id: "u2".into(),
        ts: 9,
        content: "also make it shorter".into(),
        queued: true,
        skill_hints: Default::default(),
    });
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval,
        "the write reaches its card: nothing about the file has changed"
    );
    let r1 = h.parked_request_id();
    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "the assistant's rewrite"
    );
    h.assert_no_rejections().await;
}

/// A question on screen is one of the longest pauses in the product: the
/// user stands at the file while it waits. The rule this began as tried to
/// notice the pause, and missed it — an answer is recorded as an
/// `ask_user` tool result, not a user entry (eighteenth round). Asking
/// whether the FILE changed needs no such list of pauses to notice, and
/// this pins that the case stays covered.
#[tokio::test]
async fn edits_made_while_a_question_waits_are_not_overwritten() {
    let questions = json!({
        "questions": [{
            "question": "One page or two?",
            "header": "Length",
            "options": [
                {"label": "One", "description": "Tighter"},
                {"label": "Two", "description": "Fuller"}
            ]
        }]
    });
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("report.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("r1", "read_file", &json!({"path": path})),
            MockTurn::tool_call("q1", "ask_user", &questions),
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "the assistant's rewrite"}),
            ),
            MockTurn::text("Refused."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("report.md");
    std::fs::write(&file, "the original").unwrap();

    h.rt.send_message("tidy this up").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingAnswer
    );

    // Ten minutes at the file while the question waits.
    std::fs::write(&file, "the original, with the user's careful edits").unwrap();
    assert_eq!(
        h.rt.answer_question(None, Some(json!({"Length": "One"})))
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "the original, with the user's careful edits",
        "edits made while a question waited are edits like any other"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, eighteenth round): a TRUNCATED read
/// satisfied the rule, and the refusal text sent the model off to read and
/// then "write a replacement based on what is there now". Read 1500 lines
/// of a 4000-line file, write 1500 back, and the rest is gone — with the
/// rule having both accepted the partial picture and asked for the write.
#[tokio::test]
async fn a_partial_read_does_not_license_a_whole_file_write() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("long.md").to_string_lossy().into_owned();
        vec![
            // Reads the first two lines only.
            MockTurn::tool_call("r1", "read_file", &json!({"path": path, "limit": 2})),
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "one\ntwo\n"}),
            ),
            MockTurn::text("Refused."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("long.md");
    let whole = "one\ntwo\nthree\nfour\nfive\n";
    std::fs::write(&file, whole).unwrap();

    h.rt.send_message("shorten it").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        whole,
        "the lines the assistant never read are still there"
    );
    let refusal = h.tool_result("w1");
    assert!(
        refusal.contains("not read all of"),
        "the model is told which way the picture is short: {refusal}"
    );
    h.assert_no_rejections().await;
}

/// The other side of it: having read the file since the user last spoke,
/// the assistant writes it without interference. A guard that made the
/// ordinary path awkward would not be worth having — the previous
/// attempt refused the assistant's own follow-up work and blamed the user
/// for it.
#[tokio::test]
async fn a_wholesale_write_runs_when_the_file_was_read_this_time() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("report.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("r1", "read_file", &json!({"path": path})),
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": path, "content": "the assistant's rewrite"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("report.md");
    std::fs::write(&file, "the original").unwrap();

    h.rt.send_message("tidy it up").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval,
        "read then write in one exchange: the write reaches its card"
    );
    let r1 = h.parked_request_id();
    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "the assistant's rewrite"
    );
    h.assert_no_rejections().await;
}

/// A file the assistant has never read is not one it holds a stale
/// picture of, so the rule stays out of the way — writing it blind is a
/// different thing, covered by the card and the pre-change copy.
#[tokio::test]
async fn a_file_never_read_is_written_without_a_refusal() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("notes.md").to_string_lossy(), "content": "fresh"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("notes.md"), "whatever was here").unwrap();

    h.rt.send_message("replace it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, sixteenth round): a card for a path
/// that held no file parks with no backup at all. If a file appears there
/// while the card sits open — the user writes one themselves — approving
/// used to overwrite it with no copy and no warning, because neither
/// approve-time recheck fires for that card shape. "A file is always
/// copied before it is changed" has to hold for this shape too.
#[tokio::test]
async fn a_file_that_appears_under_a_parked_create_card_is_still_copied() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "n1",
                "write_file",
                &json!({"path": g.join("notes.md").to_string_lossy(), "content": "agent draft"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("notes.md");
    assert!(!file.exists(), "the path starts empty");

    h.rt.send_message("write it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();
    let (backup_id, backup_error) = card_backup(&h, "n1");
    assert_eq!(backup_id, None, "nothing existed to copy at card time");
    assert_eq!(backup_error, None);

    // While the card waits, the user writes their own file there.
    std::fs::write(&file, "hours of the user's work").unwrap();

    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "agent draft",
        "the approved write ran"
    );

    // ...and their work is recoverable.
    let copies = walkdir_files(
        &h.store
            .data_root()
            .session_dir(&h.session_id)
            .join("backups"),
    );
    assert_eq!(
        copies.len(),
        1,
        "the file that appeared must be copied before it is overwritten: {copies:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&copies[0]).unwrap(),
        "hours of the user's work"
    );
    h.assert_no_rejections().await;
}

/// The promise the deleted exemption existed to keep, now kept by a
/// label instead (the user's 2026-08-13 decision): a file the assistant
/// creates IS copied before its next revision — there is no path where
/// protection is silently off — but that copy is recorded as the
/// assistant's own work, so a restore can never offer it back as the
/// user's original.
#[tokio::test]
async fn an_assistant_created_file_is_copied_and_labelled_as_its_own_work() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("draft.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call(
                "k1",
                "write_file",
                &json!({"path": path, "content": "agent draft"}),
            ),
            MockTurn::text("Made it."),
            // The revision re-reads first — the user may have edited the
            // draft between the two turns, which is exactly what the
            // read-before-overwrite rule is for (eighteenth round).
            MockTurn::tool_call("k2r", "read_file", &json!({"path": path})),
            MockTurn::tool_call(
                "k2",
                "write_file",
                &json!({"path": path, "content": "agent revision"}),
            ),
            MockTurn::text("Revised it."),
        ]
    })
    .await;
    let file = h.grant.path().canonicalize().unwrap().join("draft.md");
    // The assistant creates the file, for real, through the tool.
    h.rt.send_message("make a draft").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();
    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "agent draft");
    let (backup_id, _) = card_backup(&h, "k1");
    assert_eq!(backup_id, None, "nothing existed to copy at creation");

    // Its next revision copies the draft — protection is never off —
    // and the copy is labelled as the assistant's work.
    h.rt.send_message("revise it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let (backup_id, backup_error) = card_backup(&h, "k2");
    assert_eq!(backup_error, None);
    let backup_id = backup_id.expect("the draft is copied before it is revised");
    assert_clone_holds(&h, &backup_id, "agent draft");
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-13, fourteenth xhigh round): the
/// created-by-session record is written BEFORE the mutation runs, so a
/// mutation that fails leaves a record claiming a creation that never
/// happened — and that record exempts the path from every later backup.
/// The thirteenth round applied the take-back on denial only, so nothing
/// covered a failed execution.
#[tokio::test]
async fn a_failed_creation_takes_back_its_own_record() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("locked/report.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call(
                "f1",
                "write_file",
                &json!({"path": path, "content": "agent draft"}),
            ),
            MockTurn::text("Could not write."),
            MockTurn::tool_call(
                "f2",
                "write_file",
                &json!({"path": path, "content": "agent revision"}),
            ),
            MockTurn::text("Asked again."),
        ]
    })
    .await;
    // A directory the write cannot create into: the card's backup
    // computation records the creation, then the write itself fails.
    let dir = h.grant.path().join("locked");
    std::fs::create_dir(&dir).unwrap();
    let set_mode = |mode: u32| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&dir).unwrap().permissions();
            perms.set_mode(mode);
            std::fs::set_permissions(&dir, perms).unwrap();
        }
    };
    set_mode(0o555);

    h.rt.send_message("write the report").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();
    // Approved — and the write fails, so nothing is created.
    assert_eq!(
        h.user_resolves(Some(&r1), true).await.unwrap(),
        SessionStatus::Idle
    );
    assert!(
        !dir.join("report.md").exists(),
        "the write really did fail (this test cannot run as root)"
    );

    // The user fixes the folder and writes the file themselves.
    set_mode(0o755);
    std::fs::write(dir.join("report.md"), "the user's own report").unwrap();

    // The agent's next write must be backed up: a leftover record from the
    // creation that never happened would exempt the path silently.
    h.rt.send_message("now revise it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let (backup_id, backup_error) = card_backup(&h, "f2");
    assert_eq!(backup_error, None, "nothing should have gone wrong");
    let backup_id = backup_id.expect(
        "the user's own file must be cloned before the agent overwrites it; \
         no backup means the failed creation left its record behind",
    );
    assert_clone_holds(&h, &backup_id, "the user's own report");
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-12, thirteenth xhigh round): the undo
/// for a failed decision append was hung off "a clone was taken", but an
/// approve-time re-take of a path whose file is GONE takes no clone — it
/// writes the created-by-session record instead. That write survived the
/// failed approval, permanently exempting the path from backups. Crosses
/// the reload boundary, as production does on every command.
#[tokio::test]
async fn a_failed_approve_undoes_a_retake_that_took_no_clone() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("fresh.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call(
                "n1",
                "write_file",
                &json!({"path": path, "content": "agent draft"}),
            ),
            MockTurn::text("Declined."),
            MockTurn::tool_call(
                "n2",
                "write_file",
                &json!({"path": path, "content": "agent revision"}),
            ),
            MockTurn::text("Asked again."),
        ]
    })
    .await;
    let file = h.grant.path().join("fresh.md");
    let session_dir = h.store.data_root().session_dir(&h.session_id);

    // Card time: the index is unreadable, so nothing is recorded and the
    // card parks as the override shape promising a re-take.
    std::fs::create_dir_all(session_dir.join("backup-index.json")).unwrap();
    h.rt.send_message("make it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // Approve time: the index recovers, so the re-take runs — and for a
    // path with no file it records the creation and takes NO clone. The
    // decision then fails to land, so that record must be taken back.
    std::fs::remove_dir(session_dir.join("backup-index.json")).unwrap();
    let saved = h.break_log();
    h.rt.resolve_approval(Some(&r1), true, None, false)
        .await
        .expect_err("the decision could not land");
    h.heal_log(saved);
    assert!(!file.exists(), "nothing ran");

    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.resolve_approval(Some(&r1), false, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );

    // The user creates the file themselves and the agent asks to change
    // it: the leftover record would silently disarm this backup.
    std::fs::write(&file, "the user's own draft").unwrap();
    h.rt.send_message("now edit it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let (backup_id, backup_error) = card_backup(&h, "n2");
    assert_eq!(backup_error, None, "nothing should have gone wrong");
    let backup_id = backup_id.expect(
        "the re-take's created-by-session record must have been undone with \
         the failed approval; left behind, it exempts the path from backups",
    );
    assert_clone_holds(&h, &backup_id, "the user's own draft");
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-12, thirteenth xhigh round): a DENIED
/// creation left the "session created this path" record behind. The
/// session never created the file, but the record exempts the path from
/// every later backup — so a file the user puts there afterwards is
/// overwritten with no restorable copy and no warning on the card. Crosses
/// the reload boundary because production answers every card in a fresh
/// runtime rebuilt from the log.
#[tokio::test]
async fn a_denied_creation_still_protects_the_users_own_file() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("notes.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call(
                "c1",
                "write_file",
                &json!({"path": path, "content": "agent draft"}),
            ),
            MockTurn::text("Declined."),
            MockTurn::tool_call(
                "c2",
                "write_file",
                &json!({"path": path, "content": "agent revision"}),
            ),
            MockTurn::text("Asked again."),
        ]
    })
    .await;
    let file = h.grant.path().join("notes.md");
    assert!(!file.exists(), "the path starts out empty");

    // The agent proposes creating the file; the card's backup computation
    // records the creation before anything runs.
    h.rt.send_message("make notes").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // The user denies, in a fresh runtime as in production.
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.resolve_approval(Some(&r1), false, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert!(!file.exists(), "the denied creation did not run");

    // The user then creates the file themselves, with content they care
    // about, and the agent asks to change it.
    std::fs::write(&file, "the user's own notes").unwrap();
    h.rt.send_message("now edit it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let (backup_id, backup_error) = card_backup(&h, "c2");
    assert_eq!(backup_error, None, "nothing should have gone wrong");
    let backup_id = backup_id.expect(
        "the user's own file must be backed up before the agent changes it; \
         no backup here means the denied creation left the path exempt",
    );
    assert_clone_holds(&h, &backup_id, "the user's own notes");
    h.assert_no_rejections().await;
}

/// Tenth/eleventh round: when the promised re-take SUCCEEDS but the
/// decision append then fails, the resolution must UNDO the clone it
/// took — recording it on the in-memory card (the tenth round's fix)
/// evaporates at the per-command runtime rebuild production always
/// performs, so a retried Deny in a fresh runtime discarded nothing and
/// a copy of a file the user refused to let the agent touch survived
/// (the sixth-round surveillance-by-accident rule). The test crosses
/// the reload boundary exactly where production does.
#[tokio::test]
async fn a_denied_retry_after_a_failed_approve_keeps_no_copy() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("locked.md").to_string_lossy(), "content": "new"}),
            ),
            MockTurn::text("Understood."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("locked.md"), "original").unwrap();
    // Card time: the backup index is unwritable, so the card parks as the
    // override shape (backup_error + re-take promise).
    let session_dir = h.store.data_root().session_dir(&h.session_id);
    std::fs::create_dir_all(session_dir.join("backup-index.json")).unwrap();

    h.rt.send_message("edit").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // Approve time: the backup disk recovered (the re-take will succeed)
    // but the LOG is now unappendable, so the decision cannot land.
    std::fs::remove_dir(session_dir.join("backup-index.json")).unwrap();
    let saved = h.break_log();
    h.rt.resolve_approval(Some(&r1), true, None, false)
        .await
        .expect_err("the decision could not land");
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("locked.md")).unwrap(),
        "original",
        "nothing ran"
    );

    // The failed resolution must have UNDONE its re-take on the spot: an
    // in-memory record of the clone cannot survive the rebuild below, so
    // leaving the clone until "the retry discards it" leaks it instead.
    let leftovers: Vec<_> = walkdir_files(&session_dir.join("backups"));
    assert!(
        leftovers.is_empty(),
        "a failed approve leaves no clone behind: {leftovers:?}"
    );

    // The disk recovers, and — as in production, where every command
    // rebuilds the runtime from the log — the user's Deny arrives in a
    // FRESH runtime whose card is replayed from the request entry.
    h.heal_log(saved);
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.resolve_approval(Some(&r1), false, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("locked.md")).unwrap(),
        "original"
    );
    let leftovers: Vec<_> = walkdir_files(&session_dir.join("backups"));
    assert!(
        leftovers.is_empty(),
        "the refused file's clone must be discarded: {leftovers:?}"
    );
    h.assert_no_rejections().await;
}

/// Ninth round: the decision is consumed only once it is on disk. A
/// transient failure writing the ApprovalDecision entry used to leave
/// pending empty — nothing recorded, nothing executed, and every retry
/// heard a false "already answered" for as long as the runtime lived.
#[tokio::test]
async fn a_failed_decision_append_keeps_the_card_open() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("a.md").to_string_lossy(), "content": "new"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("a.md"), "old").unwrap();

    h.rt.send_message("edit").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let r1 = h.parked_request_id();

    // The log becomes unappendable exactly when the user clicks Approve.
    let saved = h.break_log();
    h.rt.resolve_approval(Some(&r1), true, None, false)
        .await
        .expect_err("the decision could not land");
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("a.md")).unwrap(),
        "old",
        "nothing may run without its decision on disk"
    );

    // The disk recovers; the SAME card is still the open one and the
    // retry decides and executes it.
    h.heal_log(saved);
    // Eighteenth round: the read-before-overwrite check asks the LOG, and
    // an unreadable log is an error, not a verdict. Answering it as "not
    // read recently" would have recorded a refusal telling the model to
    // read the file — which does not make the log readable — and the run
    // would spin there until the turn cap.
    assert!(
        !h.entries().iter().any(|e| matches!(
            e,
            SessionEntry::Tool { call_id, .. } if call_id == "w1"
        )),
        "a log that cannot be read must not be reported to the model as a refusal"
    );
    assert_eq!(
        h.rt.resolve_approval(Some(&r1), true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle,
        "the retry answers the still-open card, not a ghost"
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("a.md")).unwrap(),
        "new"
    );
    h.assert_no_rejections().await;
}

/// Ninth round, the question-side mirror: an answer whose Tool entry
/// cannot land must leave the question parked — the old path destroyed it
/// in-instance while recording nothing, so every retry heard "no question
/// is pending" with the card still on screen.
#[tokio::test]
async fn a_failed_answer_append_keeps_the_question_open() {
    let questions = json!({
        "questions": [{
            "question": "Which tone?",
            "header": "Tone",
            "options": [
                {"label": "Formal", "description": "Business"},
                {"label": "Casual", "description": "Friendly"}
            ]
        }]
    });
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call("q1", "ask_user", &questions),
            MockTurn::text("Done."),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;

    h.rt.send_message("ask me").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingAnswer
    );

    let saved = h.break_log();
    let qs = AskUserArgs::parse(&questions).unwrap();
    let answers = json!({"Which tone?": "Formal"});
    h.rt.answer_question(
        Some(AnsweredQuestions {
            call_id: "q1",
            questions: &qs,
        }),
        Some(answers.clone()),
    )
    .await
    .expect_err("the answer could not land");

    h.heal_log(saved);
    assert_eq!(
        h.rt.answer_question(
            Some(AnsweredQuestions {
                call_id: "q1",
                questions: &qs
            }),
            Some(answers.clone())
        )
        .await
        .unwrap(),
        SessionStatus::Idle,
        "the retry answers the still-open question"
    );
    let recorded = h
        .entries()
        .iter()
        .filter(|e| {
            matches!(
                e,
                SessionEntry::Tool { call_id, result, .. }
                    if call_id == "q1" && result["answers"] == answers
            )
        })
        .count();
    assert_eq!(recorded, 1, "the answer landed exactly once");
    h.assert_no_rejections().await;
}

/// Seventh round: the bare card's forfeit record is the whole point of
/// the bare path — a record that cannot be written must block the
/// execution with an honest error, never be swallowed (the same IO
/// failure class that produced the backup error card in the first place).
#[tokio::test]
async fn an_unrecordable_forfeit_blocks_the_bare_write() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("locked.md").to_string_lossy(), "content": "new"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("locked.md"), "original").unwrap();
    // The backup index is unwritable (a directory sits at its path), so
    // card-time backups fail, the re-take fails, AND the forfeit record
    // will fail — the same failing disk all the way down.
    let session_dir = h.store.data_root().session_dir(&h.session_id);
    std::fs::create_dir_all(session_dir.join("backup-index.json")).unwrap();

    h.rt.send_message("edit").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    // Card 1 (re-take promised) → re-present; card 2 (bare) → the forfeit
    // record fails, so nothing may run.
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle,
        "the failed bookkeeping errors the call and the run moves on"
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("locked.md")).unwrap(),
        "original",
        "nothing may run without the forfeit on record"
    );
    let errored = h.entries().iter().any(|e| {
        matches!(
            e,
            SessionEntry::Tool { status: ToolResultStatus::Error, result, .. }
                if result.to_string().contains("Nothing was changed")
        )
    });
    assert!(errored, "the model hears an honest bookkeeping error");
    h.assert_no_rejections().await;
}

/// Eighth round: approving the pause card means "keep approving
/// automatically for the rest of this run" — that promise must hold even
/// when the approved call itself then dies on failed forfeit bookkeeping.
/// The blocking early return skipped resume_bulk, so every later call in
/// the turn carded individually, contradicting what the card displayed.
#[tokio::test]
async fn a_blocked_forfeit_still_honors_the_pause_cards_promise() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "c22",
                "write_file",
                &json!({"path": g.join("f22.md").to_string_lossy(), "content": "y"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;

    // A remembered rule covered twenty writes, and the twenty-second call
    // parked on the pause card — which ALSO carries a backup error (the
    // bare shape), so approving it goes through forfeit bookkeeping.
    seed_covered_pause(&h, Some("the disk failed".into()));
    h.reload(PermissionMode::AskToMakeChanges);
    assert!(!h.rt.gate().is_bulk_resumed());

    // The forfeit record write will fail: a directory sits at the index.
    std::fs::write(h.grant.path().join("f21.md"), "original").unwrap();
    let session_dir = h.store.data_root().session_dir(&h.session_id);
    std::fs::create_dir_all(session_dir.join("backup-index.json")).unwrap();

    // Approving the pause card: the call errors on bookkeeping. The run
    // parks again — the broken index (needed above to fail the forfeit)
    // also fails c22's own backup, so the honest-card rule re-presents —
    // but "keep approving" must still be in force, and c22's card must be
    // that backup card, never a SECOND pause card re-asking what the user
    // just answered.
    assert_eq!(
        h.rt.resolve_approval(Some("rp"), true, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert!(
        h.rt.gate().is_bulk_resumed(),
        "the pause card's promise covers the rest of the run"
    );
    let c22_card = h
        .entries()
        .iter()
        .rev()
        .find_map(|e| match e {
            SessionEntry::ApprovalRequest {
                call_id,
                paused_after,
                backup_error,
                ..
            } if call_id == "c22" => Some((*paused_after, backup_error.clone())),
            _ => None,
        })
        .expect("c22 parked on a card");
    assert_eq!(
        c22_card.0, None,
        "the budget question was answered; only the backup may card c22"
    );
    assert!(c22_card.1.is_some(), "c22's card is the honest backup card");
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("f21.md")).unwrap(),
        "original",
        "the blocked call still did not run"
    );
    h.assert_no_rejections().await;
}

/// Fifth-round finding 3, the crash-window shape: an approved write that
/// executed, crashed before its result landed, and was re-asked used to
/// silently re-arm on approval after a Clear now — recording post-mutation
/// content as the restorable "original" behind an ordinary-looking card.
/// The forfeit card must be seen before any mid-session content becomes a
/// baseline.
#[tokio::test]
async fn a_crash_window_reask_with_a_swept_baseline_shows_the_forfeit_card() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let path = g.join("notes.md").to_string_lossy().into_owned();
        vec![
            MockTurn::tool_call("w1", "write_file", &json!({"path": path, "content": "v1"})),
            MockTurn::text("One."),
            MockTurn::text("Two."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("notes.md"), "original").unwrap();
    let session_dir = h.store.data_root().session_dir(&h.session_id);

    // Turn 1 establishes a real baseline and a real approval flow.
    h.rt.send_message("edit").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let baseline_id = h
        .entries()
        .iter()
        .find_map(|e| match e {
            SessionEntry::ApprovalRequest { backup_id, .. } => backup_id.clone(),
            _ => None,
        })
        .expect("turn 1 took a baseline");
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    h.drain_events();

    // Simulate the crash window on a second write: announced, carded with
    // the existing baseline, decision persisted, tool executed (the file
    // already holds its output) — but no result entry before the crash.
    let sid = h.session_id.clone();
    h.store
        .append(
            &sid,
            &SessionEntry::User {
                id: "u2".into(),
                ts: 10,
                content: "again".into(),
                queued: false,
                skill_hints: Default::default(),
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::Assistant {
                id: "a2".into(),
                ts: 11,
                content: None,
                tool_calls: vec![
                    // The read a real second turn now performs before
                    // replacing a file this task already wrote; without it
                    // the re-asked card is refused rather than re-presented,
                    // which is a different test (eighteenth round).
                    ToolCall {
                        id: "r2read".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": h.grant_path("notes.md")}),
                    },
                    ToolCall {
                        id: "w2".into(),
                        name: "write_file".into(),
                        arguments: json!({"path": h.grant_path("notes.md"), "content": "v2"}),
                    },
                ],
                model: "mock-model".into(),
                usage: None,
                stop: Some(edge_core::protocol::StopReason::ToolCalls),
                interrupted: false,
                thinking: None,
                thinking_ms: None,
                answers_through: None,
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::Tool {
                call_id: "r2read".into(),
                ts: 11,
                name: "read_file".into(),
                status: ToolResultStatus::Ok,
                result: json!({
                    // The resolved path, as read_file itself records it:
                    // the check matches on what the guard returns.
                    "path": h.grant.path().canonicalize().unwrap().join("notes.md")
                        .to_string_lossy(),
                    "total_lines": 1,
                    "truncated": false,
                    "content": "     1\tv1\n",
                }),
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::ApprovalRequest {
                id: "r2".into(),
                ts: 12,
                call_id: "w2".into(),
                tool: "write_file".into(),
                summary: "Write notes.md".into(),
                risk: RiskTier::Write,
                paused_after: None,
                backup_id: Some(baseline_id),
                backup_fresh: false,
                backup_error: None,
                backup_rearm: false,
                escalation: None,
                target_digest: None,
                trash_detail: None,
                can_remember: false,
                preview: None,
                paths: Vec::new(),
            },
        )
        .unwrap();
    h.store
        .append(
            &sid,
            &SessionEntry::ApprovalDecision {
                request_id: "r2".into(),
                ts: 13,
                decision: ApprovalOutcome::Approved,
                message: None,
                remember: false,
            },
        )
        .unwrap();
    std::fs::write(h.grant.path().join("notes.md"), "v2").unwrap();
    // CRASH. On relaunch the write is re-asked; the user Clears backups
    // before answering.
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.resume().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    h.drain_events();
    std::fs::remove_dir_all(session_dir.join("backups")).unwrap();

    // The re-asked, ordinary-looking card must not silently re-arm.
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingApproval,
        "the swept baseline re-presents the forfeit card"
    );
    let events = h.drain_events();
    let (err, rearm) = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::PermissionRequest {
                backup_error,
                backup_rearm,
                ..
            } => backup_error.clone().map(|er| (er, *backup_rearm)),
            _ => None,
        })
        .expect("the forfeit card appears before any re-arm");
    assert!(err.contains("cleared or expired"), "{err}");
    assert!(rearm);

    // Only now — with "the original can't be restored" acknowledged — does
    // the current (post-crash-window) content become the new baseline.
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    let held: Vec<String> = walkdir_files(&session_dir.join("backups"))
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect();
    assert_eq!(
        held,
        vec!["v2".to_string()],
        "mid-session content became a baseline only behind the override card"
    );
    h.assert_no_rejections().await;
}

/// A failed backup is never a silent skip: the card carries the error,
/// approving it is the explicit override — and even a rule-covered write
/// that would have run unattended is forced back onto a card.
#[tokio::test]
async fn failed_backup_blocks_the_write_behind_an_override_card() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("a.md").to_string_lossy(), "content": "new a"}),
            ),
            MockTurn::tool_call(
                "w2",
                "write_file",
                &json!({"path": g.join("b.md").to_string_lossy(), "content": "new b"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("a.md"), "old a").unwrap();
    std::fs::write(h.grant.path().join("b.md"), "old b").unwrap();
    // Break the backup store: a *file* where its directory must go.
    let session_dir = h.store.data_root().session_dir(&h.session_id);
    std::fs::write(session_dir.join("backups"), b"in the way").unwrap();

    h.rt.send_message("rewrite both").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let first = h.drain_events();
    let err = first.iter().find_map(|e| match e {
        AgentEvent::PermissionRequest { backup_error, .. } => backup_error.clone(),
        _ => None,
    });
    assert!(
        err.expect("card carries the backup failure")
            .contains("a.md"),
        "the error names the file"
    );

    // Fifth round: approving the promise card re-runs the clone, which
    // fails identically — the write must not run yet. The card comes back
    // promising nothing ("nothing restorable").
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingApproval,
        "a failed re-take re-presents instead of executing"
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("a.md")).unwrap(),
        "old a",
        "nothing ran on the strength of the broken promise"
    );

    // Approve the bare card with "always allow": the override writes a.md
    // un-backed-up, and the now rule-covered b.md must STILL come back as
    // a card — a failed backup forces even auto-approved mutations to ask.
    assert_eq!(
        h.rt.resolve_approval(None, true, None, true).await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("a.md")).unwrap(),
        "new a"
    );
    let second = h.drain_events();
    let err2 = second.iter().rev().find_map(|e| match e {
        AgentEvent::PermissionRequest { backup_error, .. } => backup_error.clone(),
        _ => None,
    });
    assert!(
        err2.expect("rule-covered write still asks")
            .contains("b.md"),
        "second card names b.md"
    );

    // b.md walks the same two-card path: promise, honest retry, then run.
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingApproval,
        "b.md's re-take fails the same way"
    );
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("b.md")).unwrap(),
        "new b"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-09): the backup was taken at card time,
/// so a DENIED mutation still left a copy of the user's file in the
/// session's backups for 30 days — retaining exactly what they refused.
#[tokio::test]
async fn denied_mutation_leaves_no_backup_copy() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("secret.md").to_string_lossy(), "content": "overwrite"}),
            ),
            MockTurn::text("Understood."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("secret.md"), "private original").unwrap();

    h.rt.send_message("rewrite it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert_eq!(
        h.rt.resolve_approval(None, false, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );

    // The file is untouched — and so is the backup store: no clone of a
    // file the user refused to let the agent modify.
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("secret.md")).unwrap(),
        "private original"
    );
    let backups = h
        .store
        .data_root()
        .session_dir(&h.session_id)
        .join("backups");
    let leftovers: Vec<_> = walkdir_files(&backups);
    assert!(
        leftovers.is_empty(),
        "denied clone must be discarded: {leftovers:?}"
    );

    // And a later APPROVED mutation still gets a correct fresh baseline.
    h.rt.send_message("try again").unwrap();
    h.assert_no_rejections().await;
}

/// The newest card for `call_id`, as its log entry recorded it: the clone
/// it took and the error it carried. One definition — two tests had
/// hand-copied the same rev()/find_map and the same assertions, and hand
/// copies drift on their comments first and their assertions next
/// (fourteenth round).
fn card_backup(h: &Harness, call_id: &str) -> (Option<String>, Option<String>) {
    h.entries()
        .iter()
        .rev()
        .find_map(|e| match e {
            SessionEntry::ApprovalRequest {
                call_id: id,
                backup_id,
                backup_error,
                ..
            } if id == call_id => Some((backup_id.clone(), backup_error.clone())),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no card was logged for {call_id}"))
}

/// The `kind` the backup index records for `file`, if it records
/// anything. Read from the file the next runtime would read, not from an
/// in-memory copy — "no record at all" is a distinct, dangerous state, and
/// only the file tells the two apart.
fn index_kind(h: &Harness, file: &std::path::Path) -> Option<String> {
    let path = h
        .store
        .data_root()
        .session_dir(&h.session_id)
        .join("backup-index.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let index: serde_json::Value = serde_json::from_str(&raw).ok()?;
    index
        .get("files")?
        .get(file.to_string_lossy().as_ref())?
        .get("kind")?
        .as_str()
        .map(str::to_string)
}

/// Assert the clone `backup_id` names holds exactly `content`.
fn assert_clone_holds(h: &Harness, backup_id: &str, content: &str) {
    let clone = h
        .store
        .data_root()
        .session_dir(&h.session_id)
        .join("backups")
        .join(backup_id);
    assert_eq!(
        std::fs::read_to_string(&clone).unwrap(),
        content,
        "the restorable copy holds the wrong content"
    );
}

fn walkdir_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    if !dir.exists() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out
}

/// The shell's happy path: always a card (never rememberable), the granted
/// subtree cloned before anything runs, and the command confined.
#[tokio::test]
async fn shell_command_cards_with_a_tree_clone_and_runs_confined() {
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call(
                "s1",
                "run_command",
                &json!({"command": "echo made-it > out.txt"}),
            ),
            MockTurn::text("Ran it."),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    std::fs::write(h.grant.path().join("existing.md"), "before shell").unwrap();

    h.rt.send_message("run it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );

    let events = h.drain_events();
    let card = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::PermissionRequest {
                tier,
                can_remember,
                escalation,
                ..
            } => Some((*tier, *can_remember, escalation.clone())),
            _ => None,
        })
        .expect("shell card");
    assert_eq!(card.0, RiskTier::Shell);
    assert!(!card.1, "shell is never rememberable");
    assert!(card.2.is_none(), "a working profile needs no escalation");

    // The tree clone is already on the card, holding pre-command content.
    let backup_id = h
        .entries()
        .iter()
        .find_map(|e| match e {
            SessionEntry::ApprovalRequest { backup_id, .. } => backup_id.clone(),
            _ => None,
        })
        .expect("tree clone recorded on the approval entry");
    let grant_name = h
        .grant
        .path()
        .canonicalize()
        .unwrap()
        .file_name()
        .unwrap()
        .to_os_string();
    let clone_root = h
        .store
        .data_root()
        .session_dir(&h.session_id)
        .join("backups")
        .join(&backup_id);
    assert_eq!(
        std::fs::read_to_string(clone_root.join(&grant_name).join("existing.md")).unwrap(),
        "before shell"
    );

    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("out.txt"))
            .unwrap()
            .trim(),
        "made-it"
    );
    h.assert_no_rejections().await;
}

/// Denying a shell card discards the tree clone it caused — the backups
/// folder must not retain a copy taken for a command the user refused.
#[tokio::test]
async fn denied_shell_command_discards_the_tree_clone() {
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call("s1", "run_command", &json!({"command": "echo nope"})),
            MockTurn::text("Understood."),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    std::fs::write(h.grant.path().join("f.md"), "x").unwrap();

    h.rt.send_message("run").unwrap();
    h.rt.run_until_blocked().await.unwrap();
    let backups = h
        .store
        .data_root()
        .session_dir(&h.session_id)
        .join("backups");
    assert!(
        !walkdir_files(&backups).is_empty(),
        "the clone exists while parked"
    );

    assert_eq!(
        h.rt.resolve_approval(None, false, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert!(
        walkdir_files(&backups).is_empty(),
        "a denied command's tree clone is discarded"
    );
    h.assert_no_rejections().await;
}

/// The fail-closed contract, end to end: a grant whose path cannot be
/// safely quoted means no profile can be built — the request routes to the
/// escalation card BEFORE approval, and approving it is the explicit,
/// per-command decision to run unconfined. At no point does anything run
/// unconfined silently.
#[tokio::test]
async fn broken_confinement_routes_to_escalation_and_approval_runs_unconfined() {
    let outer = TempDir::new().unwrap();
    let grant = outer.path().join("he\"llo");
    std::fs::create_dir_all(&grant).unwrap();
    let data = TempDir::new().unwrap();
    let graveyard = TempDir::new().unwrap();
    let server = MockServer::start(vec![
        MockTurn::tool_call(
            "s1",
            "run_command",
            &json!({"command": "echo escaped > done.txt"}),
        ),
        MockTurn::text("Done."),
    ])
    .await;
    let store = SessionStore::new(DataRoot::at(data.path().into()));
    let meta = store
        .create(
            "t",
            "p",
            PermissionMode::AskToMakeChanges,
            Some("m"),
            None,
            Vec::new(),
        )
        .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut rt = SessionRuntime::new(
        meta.clone(),
        store.clone(),
        Arc::new(OpenAiCompat::new(server.base_url.clone(), None)),
        Arc::new(ToolRegistry::standard()),
        ToolCtx {
            guard: PathGuard::new([grant.clone()]).unwrap(),
            trasher: Arc::new(GraveyardTrasher(graveyard.path().to_path_buf())),
            backup: Arc::new(BackupStore::new(
                store.data_root().session_dir(&meta.id),
                vec![grant.clone()],
            )),
            tmp_dir: store.data_root().tmp_dir(),
            pdf: Arc::new(edge_core::office::pdf::NoPdf),
        },
        PermissionGate::new(PermissionMode::AskToMakeChanges),
        RuntimeConfig {
            model: "mock-model".into(),
            temperature: None,
            profile_instructions: String::new(),
            project_instructions: String::new(),
            model_searches_web: false,
            thinking: Thinking::Default,
            skills: Default::default(),
        },
        tx,
    );

    rt.send_message("run it").unwrap();
    assert_eq!(
        rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );

    let mut escalation = None;
    while let Ok(e) = rx.try_recv() {
        if let AgentEvent::PermissionRequest {
            escalation: esc,
            can_remember,
            ..
        } = e
        {
            assert!(!can_remember, "escalations are never rememberable");
            escalation = esc;
        }
    }
    let reason = escalation.expect("an unbuildable profile routes to the escalation card");
    assert!(reason.contains("quoted"), "names the boundary: {reason}");

    assert_eq!(
        rt.resolve_approval(None, true, None, false).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(grant.join("done.txt"))
            .unwrap()
            .trim(),
        "escaped"
    );
}

/// Reviewer reproduction (2026-08-09): replay dropped the logged backup_id,
/// so denying a shell card AFTER a restart could not discard the tree clone
/// — a full copy of every granted folder, taken for a command the user then
/// refused, lingered for 30 days. Persisting backup_id/backup_fresh lets the
/// post-restart deny clean it up.
#[tokio::test]
async fn deny_after_restart_discards_the_shell_tree_clone() {
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call("s1", "run_command", &json!({"command": "echo hi"})),
            MockTurn::text("Understood."),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    std::fs::write(h.grant.path().join("f.md"), "x").unwrap();

    h.rt.send_message("run").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let backups = h
        .store
        .data_root()
        .session_dir(&h.session_id)
        .join("backups");
    assert!(!walkdir_files(&backups).is_empty(), "tree clone taken");

    // Simulate quitting on the parked card and relaunching.
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.resume().await.unwrap(),
        SessionStatus::AwaitingApproval
    );

    // Deny the restored card — the clone the refused command caused must go.
    assert_eq!(
        h.rt.resolve_approval(None, false, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert!(
        walkdir_files(&backups).is_empty(),
        "the refused command's tree clone must be discarded after restart"
    );
    h.assert_no_rejections().await;
}

/// Reviewer reproduction (2026-08-09, second xhigh round): restoring
/// backup_fresh across a restart let the CRASH-WINDOW deny path discard a
/// baseline for a mutation that had already executed — deleting the only
/// copy of the user's pre-edit content. A denial cleans up only a clone
/// whose action never ran.
#[tokio::test]
async fn crash_window_denial_keeps_the_baseline_of_an_executed_write() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("notes.md").to_string_lossy(), "content": "agent's edit"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("notes.md"), "the user's original").unwrap();

    h.rt.send_message("rewrite it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );

    // The user approves and the write executes, but the app dies before the
    // Tool result is appended: exactly the crash window. Reproduce it by
    // logging the decision and the mutation, then reloading.
    let request_id = h
        .entries()
        .iter()
        .find_map(|e| match e {
            SessionEntry::ApprovalRequest { id, .. } => Some(id.clone()),
            _ => None,
        })
        .expect("approval request logged");
    h.store
        .append(
            &h.session_id,
            &SessionEntry::ApprovalDecision {
                request_id,
                ts: 5,
                decision: ApprovalOutcome::Approved,
                message: None,
                remember: false,
            },
        )
        .unwrap();
    std::fs::write(h.grant.path().join("notes.md"), "agent's edit").unwrap();

    let backups = h
        .store
        .data_root()
        .session_dir(&h.session_id)
        .join("backups");
    assert!(!walkdir_files(&backups).is_empty(), "baseline was captured");

    // Relaunch: resume re-asks because a write's outcome is unknown.
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.resume().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    // The user, unsure whether it ran, declines — and that click is its
    // OWN Tauri command, so it lands in a runtime rebuilt from the log,
    // not the one resume() just adjusted in memory. Answering on this
    // instance is what made the guard look like it worked for twelve
    // rounds (fourteenth round).
    assert_eq!(
        h.user_resolves(None, false).await.unwrap(),
        SessionStatus::Idle
    );

    // The mutation already happened, so its baseline is the only copy of
    // the user's original — declining must not destroy it.
    let kept = walkdir_files(&backups);
    assert_eq!(kept.len(), 1, "the baseline must survive: {kept:?}");
    assert_eq!(
        std::fs::read_to_string(&kept[0]).unwrap(),
        "the user's original"
    );
    h.assert_no_rejections().await;
}

/// The card a deletion parks on, as the UI receives it: destructive,
/// never rememberable, and itemised.
fn deletion_card(events: &[AgentEvent]) -> Option<(bool, bool, Option<TrashDetail>)> {
    events.iter().find_map(|e| match e {
        AgentEvent::PermissionRequest {
            destructive,
            can_remember,
            trash_detail,
            ..
        } => Some((
            *destructive,
            *can_remember,
            trash_detail.as_deref().cloned(),
        )),
        _ => None,
    })
}

/// The delete flow end to end. The card a deletion parks on itemises what
/// goes to the Trash — each entry's kind and size — both when first shown and when re-shown by a runtime rebuilt from the
/// log after a restart; approving moves the entries to the Trash and the
/// model is told what went.
#[tokio::test]
async fn a_deletion_card_itemises_the_trash_and_approval_moves_the_entries_there() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "d1",
                "delete_path",
                &json!({
                    "paths": [
                        g.join("old.md").to_string_lossy(),
                        g.join("drafts").to_string_lossy(),
                    ],
                    "reason": "Superseded by the new draft"
                }),
            ),
            MockTurn::text("Gone."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("old.md"), "0123456789").unwrap();
    let drafts = h.grant.path().join("drafts");
    std::fs::create_dir(&drafts).unwrap();
    std::fs::write(drafts.join("a.md"), "abc").unwrap();
    std::fs::write(drafts.join("b.md"), "de").unwrap();

    h.rt.send_message("remove the old draft and the drafts folder")
        .unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );

    let (destructive, can_remember, detail) =
        deletion_card(&h.drain_events()).expect("a card was shown");
    assert!(destructive, "a deletion card is destructive");
    assert!(!can_remember, "a deletion is never rememberable");
    let detail = detail.expect("a deletion card itemises the Trash");
    assert_eq!(detail.items.len(), 2, "{detail:?}");
    assert_eq!(detail.items[0].kind, TrashItemKind::File);
    assert_eq!(detail.items[0].bytes, Some(10));
    assert_eq!(detail.items[0].items, None);
    assert_eq!(detail.items[1].kind, TrashItemKind::Folder);
    assert_eq!(detail.items[1].items, Some(2));
    assert_eq!(detail.items[1].bytes, Some(5));
    assert!(!detail.items[1].capped);

    // The log holds the same itemisation: it is what the UI rebuilds a
    // parked card from after a restart, and the record of what was
    // proposed.
    let logged = h.entries().iter().find_map(|e| match e {
        SessionEntry::ApprovalRequest { trash_detail, .. } => trash_detail.clone(),
        _ => None,
    });
    assert_eq!(logged.as_ref(), Some(&detail));

    // Relaunch with the card parked: the rebuilt runtime re-shows it with
    // the itemisation it was made with.
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.resume().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let (_, _, reshown) = deletion_card(&h.drain_events()).expect("the parked card is re-shown");
    assert_eq!(reshown.as_ref(), Some(&detail));

    // The user approves — from a runtime rebuilt from the log, as the
    // production click is.
    assert_eq!(
        h.user_resolves(None, true).await.unwrap(),
        SessionStatus::Idle
    );
    assert!(
        !h.grant.path().join("old.md").exists(),
        "the file left the folder"
    );
    assert!(!drafts.exists(), "the folder left the folder");
    let graveyard = h._graveyard.path();
    assert_eq!(
        std::fs::read_to_string(graveyard.join("old.md")).unwrap(),
        "0123456789",
        "the file is in the Trash, intact"
    );
    assert_eq!(
        std::fs::read_to_string(graveyard.join("drafts").join("a.md")).unwrap(),
        "abc",
        "the folder is in the Trash, contents intact"
    );
    assert_eq!(h.tool_status("d1"), ToolResultStatus::Ok);
    let result = h.tool_result("d1");
    assert!(
        result.contains("\"trashed\"") && result.contains("old.md") && result.contains("drafts"),
        "{result}"
    );
    assert!(result.contains("can be restored"), "{result}");
    h.assert_no_rejections().await;
}

/// Denying a deletion leaves the entry where it is, and the model is told
/// the user said no — with their message, so it can adjust rather than
/// retry.
#[tokio::test]
async fn a_denied_deletion_leaves_the_file_and_carries_the_users_message() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "d1",
                "delete_path",
                &json!({"paths": [g.join("notes.md").to_string_lossy()], "reason": "clutter"}),
            ),
            MockTurn::text("Understood, keeping it."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("notes.md"), "keep me").unwrap();

    h.rt.send_message("tidy up").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let (destructive, _, detail) = deletion_card(&h.drain_events()).expect("a card was shown");
    assert!(destructive);
    assert!(detail.is_some());

    assert_eq!(
        h.rt.resolve_approval(None, false, Some("Keep it, I still need it".into()), false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(h.grant.path().join("notes.md")).unwrap(),
        "keep me",
        "nothing moved"
    );
    assert!(
        std::fs::read_dir(h._graveyard.path())
            .unwrap()
            .next()
            .is_none(),
        "nothing reached the Trash"
    );
    assert_eq!(h.tool_status("d1"), ToolResultStatus::Denied);
    let result = h.tool_result("d1");
    assert!(result.contains("Keep it, I still need it"), "{result}");
    h.assert_no_rejections().await;
}

/// Branching at a parked deletion card is refused: the child would hold
/// the SAME undecided action over the same folders, and deciding it in
/// one session falsifies the card still showing in the other (live run
/// of 2026-08-23 — approving in the branch moved the file while the
/// parent's card kept promising to). Only completed turns are branch
/// points; once the card is answered, the same cut succeeds and the
/// child carries the decided call.
#[tokio::test]
async fn a_parked_turn_cannot_be_branched_until_its_card_is_answered() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![
            MockTurn::tool_call(
                "d1",
                "delete_path",
                &json!({"paths": [g.join("old.md").to_string_lossy()], "reason": "superseded"}),
            ),
            MockTurn::text("Gone."),
        ]
    })
    .await;
    std::fs::write(h.grant.path().join("old.md"), "0123456789").unwrap();

    h.rt.send_message("remove the old draft").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert!(
        deletion_card(&h.drain_events()).is_some(),
        "a card was shown"
    );

    // Cut at the tool-calling assistant turn — the entry the UI's branch
    // affordance names.
    let cut = h
        .entries()
        .iter()
        .rev()
        .find_map(|e| e.id().map(String::from))
        .expect("the parked turn has an id");
    let parent_id = h.session_id.clone();

    // Refused while the card is open, and the refusal leaves no trace.
    assert!(matches!(
        h.store.branch(&parent_id, &cut, "second try"),
        Err(StorageError::BranchUnsettled(_))
    ));
    assert_eq!(h.store.list().unwrap().len(), 1, "no child was created");
    assert!(
        !h.entries()
            .iter()
            .any(|e| matches!(e, SessionEntry::Event { .. })),
        "no branch_created event was written"
    );

    // The card is untouched by the refusal: a rebuilt runtime re-shows
    // it, and answering it works.
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(
        h.rt.resume().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert!(
        deletion_card(&h.drain_events()).is_some(),
        "the card is still parked"
    );
    assert_eq!(
        h.user_resolves(None, true).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(h.tool_status("d1"), ToolResultStatus::Ok);

    // Settled now — the same cut branches, and the child carries the
    // decided call: request, decision, and result, so its history replays
    // as done rather than re-presenting the card.
    let child = h.store.branch(&parent_id, &cut, "second try").unwrap();
    h.session_id = child.id.clone();
    assert_eq!(h.tool_status("d1"), ToolResultStatus::Ok);
    let copied = h.entries();
    assert!(
        copied
            .iter()
            .any(|e| matches!(e, SessionEntry::ApprovalDecision { .. })),
        "the decision rode along: {copied:?}"
    );
    // A runtime rebuilt from the child's log parks nothing.
    h.reload(PermissionMode::AskToMakeChanges);
    assert_eq!(h.rt.resume().await.unwrap(), SessionStatus::Idle);
    assert!(
        deletion_card(&h.drain_events()).is_none(),
        "no card re-appears in the child"
    );
    h.assert_no_rejections().await;
}

// ------------------------------------------------------------ reasoning

/// A chunk carrying reasoning in a named delta field.
fn reasoning_chunk(field: &str, text: &str) -> SseChunk {
    SseChunk::Raw(
        json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {field: text}, "finish_reason": null}]
        })
        .to_string(),
    )
}

fn thinking_of(entries: &[SessionEntry]) -> Vec<(Option<String>, Option<String>, bool, bool)> {
    entries
        .iter()
        .filter_map(|e| match e {
            SessionEntry::Assistant {
                content,
                thinking,
                thinking_ms,
                interrupted,
                ..
            } => Some((
                content.clone(),
                thinking.clone(),
                thinking_ms.is_some(),
                *interrupted,
            )),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn reasoning_lands_on_the_step_and_stays_out_of_the_next_request() {
    let mut h = Harness::start(
        vec![
            MockTurn {
                chunks: vec![
                    reasoning_chunk("reasoning_content", "Let me weigh "),
                    reasoning_chunk("reasoning", "the options."),
                    SseChunk::Text("Done.".into()),
                    SseChunk::FinishReason("stop".into()),
                    SseChunk::Done,
                ],
            },
            MockTurn::text("Again."),
        ],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("think about it").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    let events = h.drain_events();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::ThinkingStarted))
            .count(),
        1,
        "announced once per step: {events:?}"
    );
    assert_eq!(
        thinking_of(&h.entries()),
        vec![(
            Some("Done.".into()),
            Some("Let me weigh the options.".into()),
            true,
            false
        )]
    );

    h.rt.send_message("again").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    let requests = h.server.requests().await;
    assert_eq!(requests.len(), 2);
    let second = requests[1].to_string();
    assert!(
        !second.contains("weigh the options"),
        "reasoning is never echoed: {second}"
    );
    let assistant = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .unwrap();
    assert_eq!(assistant["content"], "Done.");
}

#[tokio::test]
async fn inline_think_tags_split_across_deltas_never_reach_the_prose() {
    let mut h = Harness::start(
        vec![MockTurn {
            chunks: vec![
                SseChunk::Text("<thi".into()),
                SseChunk::Text("nk>Plan it.</th".into()),
                SseChunk::Text("ink>\n\nHere.".into()),
                SseChunk::FinishReason("stop".into()),
                SseChunk::Done,
            ],
        }],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("go").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    let streamed: String = h
        .drain_events()
        .iter()
        .filter_map(|e| match e {
            AgentEvent::TextDelta { delta } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(streamed, "Here.", "no tag reaches the live text");
    assert_eq!(
        thinking_of(&h.entries()),
        vec![(Some("Here.".into()), Some("Plan it.".into()), true, false)]
    );
}

#[tokio::test]
async fn a_stop_mid_thought_keeps_the_partial_reasoning_on_the_interrupted_step() {
    let mut h = Harness::start(
        vec![MockTurn {
            chunks: vec![
                reasoning_chunk("reasoning_content", "first thought, "),
                SseChunk::DelayMs(60),
                reasoning_chunk("reasoning_content", "second thought,"),
                SseChunk::DelayMs(600),
                reasoning_chunk("reasoning_content", " never seen"),
                SseChunk::Text("nor this".into()),
                SseChunk::FinishReason("stop".into()),
                SseChunk::Done,
            ],
        }],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("go").unwrap();
    let token = h.rt.cancel_token();
    let side = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        token.cancel();
    });
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    side.await.unwrap();
    assert_eq!(
        thinking_of(&h.entries()),
        vec![(
            None,
            Some("first thought, second thought,".into()),
            true,
            true
        )]
    );
}

#[tokio::test]
async fn an_empty_think_block_announces_nothing_and_records_nothing() {
    let mut h = Harness::start(
        vec![MockTurn {
            chunks: vec![
                SseChunk::Text("<think>\n".into()),
                SseChunk::Text("\n</think>\n\nHi.".into()),
                SseChunk::FinishReason("stop".into()),
                SseChunk::Done,
            ],
        }],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("go").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    let events = h.drain_events();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::ThinkingStarted)),
        "a blank block is not thinking: {events:?}"
    );
    assert_eq!(
        thinking_of(&h.entries()),
        vec![(Some("Hi.".into()), None, false, false)]
    );
}

#[tokio::test]
async fn the_thinking_span_excludes_the_tool_call_arguments_that_follow() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |grant| {
        let path = grant.to_string_lossy().into_owned();
        vec![
            MockTurn {
                chunks: vec![
                    reasoning_chunk("reasoning_content", "plan"),
                    SseChunk::DelayMs(80),
                    SseChunk::ToolCallDelta {
                        index: Some(0),
                        id: Some("c1".into()),
                        name: Some("list_dir".into()),
                        args_fragment: "{\"path\":".into(),
                    },
                    SseChunk::DelayMs(500),
                    SseChunk::ToolCallDelta {
                        index: Some(0),
                        id: None,
                        name: None,
                        args_fragment: format!("\"{path}\"}}"),
                    },
                    SseChunk::FinishReason("tool_calls".into()),
                    SseChunk::Done,
                ],
            },
            MockTurn::text("done"),
        ]
    })
    .await;
    h.rt.send_message("look").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    let spans: Vec<Option<u64>> = h
        .entries()
        .iter()
        .filter_map(|e| match e {
            SessionEntry::Assistant { thinking_ms, .. } => Some(*thinking_ms),
            _ => None,
        })
        .collect();
    let first = spans[0].expect("the step thought");
    assert!(
        first < 400,
        "the half-second of argument streaming is not thinking: {first}ms"
    );
    assert_eq!(spans[1], None, "the reply step did not think");

    let order: Vec<&str> = h
        .drain_events()
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ThinkingStarted => Some("thinking-started"),
            AgentEvent::ThinkingEnded => Some("thinking-ended"),
            AgentEvent::ToolStarted { .. } => Some("tool-started"),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        vec!["thinking-started", "thinking-ended", "tool-started"],
        "the view hears the run end before the arguments stream"
    );
}

#[tokio::test]
async fn the_thinking_and_temperature_settings_shape_the_request() {
    let mut h = Harness::start(
        vec![MockTurn::text("ok"), MockTurn::text("ok")],
        PermissionMode::AskToMakeChanges,
    )
    .await;
    h.rt.send_message("one").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);

    h.reload_config(
        PermissionMode::AskToMakeChanges,
        Arc::new(ToolRegistry::standard()),
        RuntimeConfig {
            model: "mock-model".into(),
            temperature: Some(0.7),
            profile_instructions: String::new(),
            project_instructions: String::new(),
            model_searches_web: false,
            thinking: Thinking::High,
            skills: Default::default(),
        },
    );
    h.rt.send_message("two").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);

    let requests = h.server.requests().await;
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0].get("reasoning_effort").is_none(),
        "model default sends nothing: {}",
        requests[0]
    );
    assert!(
        requests[0].get("temperature").is_none(),
        "no temperature set sends none: {}",
        requests[0]
    );
    assert_eq!(requests[1]["reasoning_effort"], "high");
    assert_eq!(requests[1]["temperature"], 0.7);
}

/// Skills end to end: the prompt lists the skill, a message naming its
/// keywords reaches the model with the note, loading it runs without a
/// card even under "Ask every time", and saving one parks on a card that
/// offers no "Always allow" — in the event and on the log entry a card
/// restored after a restart reads.
#[tokio::test]
async fn a_skill_is_listed_hinted_loaded_without_a_card_and_saved_only_on_a_card() {
    let mode = PermissionMode::AskEveryTime;
    let mut h = Harness::start(
        vec![
            MockTurn::tool_call("c1", "use_skill", &json!({"name": "notes"})),
            MockTurn::tool_call(
                "c2",
                "save_skill",
                &json!({
                    "name": "tidy-notes",
                    "description": "Tidy a set of meeting notes into decisions and actions.",
                    "keywords": "tidy notes",
                    "body": "# Tidy notes\n\n1. List the decisions.",
                }),
            ),
            MockTurn::text("Saved."),
        ],
        mode,
    )
    .await;
    let skills_dir = h._data.path().join("skills");
    std::fs::create_dir_all(skills_dir.join("notes")).unwrap();
    std::fs::write(
        skills_dir.join("notes/SKILL.md"),
        "---\nname: notes\ndescription: Work with meeting notes.\nmetadata:\n  keywords: meeting notes\n---\n\nGroup by decision.\n",
    )
    .unwrap();
    let dirs = edge_core::skills::SkillDirs {
        bundled: None,
        user: skills_dir.clone(),
    };
    let registry = Arc::new(ToolRegistry::standard().with_skills(dirs.clone()));
    let config = RuntimeConfig {
        model: "mock-model".into(),
        skills: dirs,
        ..Default::default()
    };
    h.reload_config(mode, registry.clone(), config.clone());

    h.rt.send_message("Please tidy my meeting notes.").unwrap();
    let status = h.rt.run_until_blocked().await.unwrap();
    assert_eq!(status, SessionStatus::AwaitingApproval);

    let requests = h.server.requests().await;
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("Available skills:\n- notes: Work with meeting notes."));
    let tools: Vec<&str> = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert!(tools.contains(&"use_skill") && tools.contains(&"save_skill"));
    let asked = requests[0]["messages"][1]["content"].as_str().unwrap();
    assert!(asked.starts_with("Please tidy my meeting notes.\n\n[Note from the app:"));
    assert!(asked.contains("the notes skill"));

    let entries = h.entries();
    assert!(entries.iter().any(|e| matches!(
        e,
        SessionEntry::User { content, skill_hints, .. }
            if content == "Please tidy my meeting notes." && skill_hints.mentioned == ["notes"]
    )));
    assert_eq!(h.tool_status("c1"), ToolResultStatus::Ok);
    assert!(h.tool_result("c1").contains("Group by decision."));
    let card = entries
        .iter()
        .filter_map(|e| match e {
            SessionEntry::ApprovalRequest {
                call_id,
                tool,
                risk,
                can_remember,
                summary,
                ..
            } => Some((
                call_id.as_str(),
                tool.as_str(),
                *risk,
                *can_remember,
                summary.clone(),
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        card,
        vec![(
            "c2",
            "save_skill",
            RiskTier::Write,
            false,
            "Save a new skill: tidy-notes".to_string()
        )],
        "loading ran without a card; only the save asked"
    );
    let events = h.drain_events();
    let shown = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::PermissionRequest {
                tool,
                can_remember: false,
                preview: Some(preview),
                ..
            } if tool == "save_skill" => Some(preview.clone()),
            _ => None,
        })
        .expect("the save card carries the text it will write");
    assert!(shown.starts_with("---\nname: tidy-notes\n"));
    let logged = entries.iter().find_map(|e| match e {
        SessionEntry::ApprovalRequest { preview, .. } => preview.clone(),
        _ => None,
    });
    assert_eq!(
        logged.as_deref(),
        Some(shown.as_str()),
        "a restored card shows the same"
    );
    assert!(!skills_dir.join("tidy-notes").exists());

    // Answered in a runtime rebuilt from the log, as the app does.
    h.reload_config(mode, registry, config);
    let status =
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap();
    assert_eq!(status, SessionStatus::Idle);
    let saved = std::fs::read_to_string(skills_dir.join("tidy-notes/SKILL.md")).unwrap();
    assert_eq!(saved, shown, "the file is exactly what the card showed");
    assert!(saved.contains("keywords: \"tidy notes\""));
}

/// A card an ordinary write makes still offers "Always allow", and its
/// log entry says so for the restored card.
#[tokio::test]
async fn an_ordinary_write_card_records_that_it_offers_always_allow() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        vec![MockTurn::tool_call(
            "c1",
            "write_file",
            &json!({"path": g.join("new.txt").to_string_lossy(), "content": "hi"}),
        )]
    })
    .await;
    h.rt.send_message("write it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert!(h.entries().iter().any(|e| matches!(
        e,
        SessionEntry::ApprovalRequest {
            can_remember: true,
            ..
        }
    )));
}

/// Hands back the golden workbook the builder made from the budget spec.
struct GoldenEngine(Vec<u8>);

#[async_trait::async_trait]
impl edge_core::docengine::DocEngine for GoldenEngine {
    async fn xlsx_create(&self, _spec: &serde_json::Value) -> Result<Vec<u8>, String> {
        Ok(self.0.clone())
    }
    async fn docx_create(&self, _spec: &serde_json::Value) -> Result<Vec<u8>, String> {
        Err("not in these tests".into())
    }
    async fn pptx_create(&self, _spec: &serde_json::Value) -> Result<Vec<u8>, String> {
        Err("not in these tests".into())
    }
}

/// Spreadsheets end to end: a workbook is created on one card and edited
/// on another, the edit's card lists the cell changes and a restored card
/// shows the same, and the task's changed-file list — rebuilt from the
/// log as a reopened task does — names the file once.
#[tokio::test]
async fn a_spreadsheet_is_created_then_edited_each_on_its_own_card() {
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/xlsx");
    let mut args: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(golden.join("budget.args.json")).unwrap())
            .unwrap();
    let bytes = std::fs::read(golden.join("budget.xlsx")).unwrap();
    let mode = PermissionMode::AskToMakeChanges;
    let mut h = Harness::start_scripted(mode, |g| {
        let path = g.join("budget.xlsx");
        args["path"] = json!(path.to_string_lossy());
        vec![
            MockTurn::tool_call("c1", "create_xlsx", &args),
            MockTurn::tool_call(
                "c2",
                "edit_xlsx",
                &json!({
                    "path": path.to_string_lossy(),
                    "changes": [{"sheet": "Budget", "cell": "C2", "expect": 1850, "value": 1900}]
                }),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let path = h.grant_path("budget.xlsx");
    let registry = Arc::new(ToolRegistry::standard().with_docengine(Arc::new(GoldenEngine(bytes))));
    let config = RuntimeConfig {
        model: "mock-model".into(),
        ..Default::default()
    };
    h.reload_config(mode, registry.clone(), config.clone());

    h.rt.send_message("Make me a budget spreadsheet.").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let cards = |h: &Harness| {
        h.entries()
            .iter()
            .filter_map(|e| match e {
                SessionEntry::ApprovalRequest {
                    tool,
                    summary,
                    preview,
                    ..
                } => Some((tool.clone(), summary.clone(), preview.clone())),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        cards(&h),
        [(
            "create_xlsx".to_string(),
            "Create budget.xlsx".to_string(),
            None
        )]
    );
    assert!(!Path::new(&path).exists());

    h.reload_config(mode, registry.clone(), config.clone());
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert_eq!(h.tool_status("c1"), ToolResultStatus::Ok);
    assert!(Path::new(&path).exists());
    let edit_card = format!("{path}\n\nBudget!C2: 1850 → 1900");
    let shown = h.drain_events().into_iter().find_map(|e| match e {
        AgentEvent::PermissionRequest {
            tool,
            preview: Some(preview),
            ..
        } if tool == "edit_xlsx" => Some(preview),
        _ => None,
    });
    assert_eq!(shown.as_deref(), Some(edit_card.as_str()));
    assert_eq!(cards(&h)[1].2.as_deref(), Some(edit_card.as_str()));

    h.reload_config(mode, registry, config);
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(h.tool_status("c2"), ToolResultStatus::Ok);
    assert!(h.tool_result("c2").contains("\"applied\":1"));

    let changed = edge_core::agent::changes::from_log(&h.entries(), &ToolRegistry::standard()).list;
    assert_eq!(changed, [path]);
}

/// Check 8's run (2026-09-24): the model's first create_xlsx arguments
/// were garbled — a row ended inside a formula string — and each refused
/// call had cost the user an approval. A call its tool can already tell
/// will fail is refused before any card, with the tool's own reasons; the
/// corrected call is asked about as usual. The same holds for an edit
/// whose `expect` no longer matches and a skill save with an unusable
/// name.
#[tokio::test]
async fn a_call_that_cannot_run_is_refused_before_its_card() {
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/xlsx");
    let mut good: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(golden.join("budget.args.json")).unwrap())
            .unwrap();
    let bytes = std::fs::read(golden.join("budget.xlsx")).unwrap();
    let mode = PermissionMode::AskToMakeChanges;
    let mut h = Harness::start_scripted(mode, |g| {
        let path = g.join("budget-cloud.xlsx");
        good["path"] = json!(path.to_string_lossy());
        let garbled = json!({
            "path": path.to_string_lossy(),
            "sheets": [{"name": "Monthly Budget", "rows": [
                ["Category", "Monthly Amount", "Share of Total"],
                ["Phone", 80, "=IFERROR(B6/$B$7,0)],["]
            ]}]
        });
        vec![
            MockTurn::tool_call("c1", "create_xlsx", &garbled),
            MockTurn::tool_call("c2", "create_xlsx", &good),
            MockTurn::tool_call(
                "c3",
                "edit_xlsx",
                &json!({
                    "path": path.to_string_lossy(),
                    "changes": [{"sheet": "Budget", "cell": "C2", "expect": 9999, "value": 1}]
                }),
            ),
            MockTurn::tool_call(
                "c4",
                "save_skill",
                &json!({"name": "Not A Name", "description": "x", "body": "y"}),
            ),
            MockTurn::text("Done."),
        ]
    })
    .await;
    let path = h.grant_path("budget-cloud.xlsx");
    let registry = Arc::new(
        ToolRegistry::standard()
            .with_docengine(Arc::new(GoldenEngine(bytes)))
            .with_skills(edge_core::skills::SkillDirs {
                bundled: None,
                user: h._data.path().join("skills"),
            }),
    );
    let config = RuntimeConfig {
        model: "mock-model".into(),
        ..Default::default()
    };
    h.reload_config(mode, registry.clone(), config.clone());

    h.rt.send_message("Make me a budget spreadsheet.").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    assert_eq!(h.tool_status("c1"), ToolResultStatus::Error);
    assert!(
        h.tool_result("c1")
            .contains("the character ']' has no meaning in a formula"),
        "{}",
        h.tool_result("c1")
    );
    let cards = |h: &Harness| {
        h.entries()
            .iter()
            .filter_map(|e| match e {
                SessionEntry::ApprovalRequest { call_id, .. } => Some(call_id.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        cards(&h),
        ["c2"],
        "only the call that can run is asked about"
    );
    let events = h.drain_events();
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolFinished { call_id, status: ToolResultStatus::Error, .. } if call_id == "c1"
        )),
        "the refused call shows as a failed action"
    );

    h.reload_config(mode, registry, config);
    assert_eq!(
        h.rt.resolve_approval(None, true, None, false)
            .await
            .unwrap(),
        SessionStatus::Idle
    );
    assert!(Path::new(&path).exists());
    assert_eq!(cards(&h), ["c2"], "the edit and the save asked nothing");
    assert!(
        h.tool_result("c3")
            .contains("does not hold what you expected"),
        "{}",
        h.tool_result("c3")
    );
    assert_eq!(h.tool_status("c4"), ToolResultStatus::Error);
    assert!(!h._data.path().join("skills/Not A Name").exists());
}

/// The reviewer's case: the Keychain refuses the model's key while a card
/// waits. The card is still answered — the decision is recorded first —
/// and the key's reason is shown when the run then calls the model.
#[tokio::test]
async fn a_card_is_answered_while_the_models_key_cannot_be_read() {
    let mode = PermissionMode::AskToMakeChanges;
    let mut h = Harness::start_scripted(mode, |g| {
        vec![MockTurn::tool_call(
            "c1",
            "write_file",
            &json!({"path": g.join("a.txt").to_string_lossy(), "content": "x"}),
        )]
    })
    .await;
    h.rt.send_message("write it").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );

    let reason = "The API key for Cloud could not be read from your keychain (denied).";
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut rt = SessionRuntime::load(
        &h.session_id,
        h.store.clone(),
        Arc::new(edge_core::provider::Unavailable(reason.into())),
        Arc::new(ToolRegistry::standard()),
        ToolCtx {
            guard: PathGuard::new([h.grant.path().to_path_buf()]).unwrap(),
            trasher: Arc::new(GraveyardTrasher(h._graveyard.path().to_path_buf())),
            backup: Arc::new(BackupStore::new(
                h.store.data_root().session_dir(&h.session_id),
                vec![h.grant.path().to_path_buf()],
            )),
            tmp_dir: h.store.data_root().tmp_dir(),
            pdf: Arc::new(edge_core::office::pdf::NoPdf),
        },
        PermissionGate::new(mode),
        RuntimeConfig {
            model: "mock-model".into(),
            ..Default::default()
        },
        tx,
    )
    .expect("a runtime whose model is unavailable still loads");
    assert_eq!(
        rt.resolve_approval(None, false, None, false).await.unwrap(),
        SessionStatus::Idle
    );
    assert_eq!(h.tool_status("c1"), ToolResultStatus::Denied);
    assert!(!h.grant.path().join("a.txt").exists());

    let mut shown = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let AgentEvent::Error { message, .. } = event {
            shown.push(message);
        }
    }
    assert_eq!(shown, [reason], "the run's error banner carries the reason");
}

/// The live run of 2026-09-28: a model sent the same refused edit_docx
/// call over and over until the user pressed Stop. Once a tool has failed
/// the same way three times since the user last wrote, the model gets one
/// turn with no tools, told why, and the run ends with its explanation.
/// The count is read from the log, so it survives the rebuilt runtime that
/// answers a card between the attempts.
#[tokio::test]
async fn a_tool_failing_the_same_way_three_times_ends_the_run_with_an_explanation() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let missing = json!({"path": g.join("gone.txt").to_string_lossy()});
        vec![
            MockTurn::tool_call("r1", "read_file", &missing),
            MockTurn::tool_call("r2", "read_file", &missing),
            MockTurn::tool_call(
                "w1",
                "write_file",
                &json!({"path": g.join("note.md").to_string_lossy(), "content": "x"}),
            ),
            MockTurn::tool_call("r3", "read_file", &missing),
            MockTurn::text("I could not find gone.txt in the working folder."),
        ]
    })
    .await;

    h.rt.send_message("read gone.txt").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let request_id = h.parked_request_id();
    let status = h.user_resolves(Some(&request_id), true).await.unwrap();
    assert_eq!(status, SessionStatus::Idle);

    let requests = h.server.requests().await;
    assert_eq!(requests.len(), 5, "no fourth read was asked for");
    let last = &requests[4];
    assert_eq!(last["tool_choice"], "none");
    assert!(!tool_names(last).is_empty(), "the tools stay listed");
    let note = last["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        note.contains(
            "Note from the app: the same call to read_file failed 3 times with the same error"
        ),
        "{note}"
    );
    for earlier in &requests[..4] {
        assert!(earlier.get("tool_choice").is_none());
    }
    // The note reached the model only; the log holds the explanation.
    let entries = h.entries();
    assert!(!format!("{entries:?}").contains("Note from the app"));
    assert!(matches!(
        entries.iter().rev().find(|e| matches!(e, SessionEntry::Assistant { .. })),
        Some(SessionEntry::Assistant { content: Some(text), .. }) if text.starts_with("I could not find gone.txt")
    ));
    h.assert_no_rejections().await;
}

/// A model that answers the explanation turn with a call anyway: the call
/// is recorded as not run, and the run ends.
#[tokio::test]
async fn a_call_sent_instead_of_the_explanation_is_not_run() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let missing = json!({"path": g.join("gone.txt").to_string_lossy()});
        vec![
            MockTurn::tool_call("r1", "read_file", &missing),
            MockTurn::tool_call("r2", "read_file", &missing),
            MockTurn::tool_call("r3", "read_file", &missing),
            MockTurn::tool_call("r4", "read_file", &missing),
        ]
    })
    .await;
    h.rt.send_message("read gone.txt").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    assert_eq!(h.server.requests().await.len(), 4);
    assert_eq!(h.tool_status("r4"), ToolResultStatus::Error);
    assert!(
        h.tool_result("r4")
            .contains("Not run: read_file had failed the same way 3 times")
    );
    assert_eq!(run_ended_events(&h.entries()), 1);
    // The row reads as the tool names it, and the user hears why the task
    // stopped, since the model gave no words (the review's reproduction:
    // a local server that ignores the text-only request).
    let events = h.drain_events();
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolFinished { call_id, summary, tier: Some(RiskTier::Read), .. }
            if call_id == "r4" && summary.starts_with("Read ")
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Error { message, .. } if message.starts_with("The task stopped: the same step failed 3 times")
    )));
}

/// The review's reproduction: a model that answers the explanation turn
/// with no words at all. The user still hears why the task stopped.
#[tokio::test]
async fn an_empty_explanation_still_tells_the_user_why_the_task_stopped() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        let missing = json!({"path": g.join("gone.txt").to_string_lossy()});
        vec![
            MockTurn::tool_call("r1", "read_file", &missing),
            MockTurn::tool_call("r2", "read_file", &missing),
            MockTurn::tool_call("r3", "read_file", &missing),
            MockTurn::text(""),
        ]
    })
    .await;
    h.rt.send_message("read gone.txt").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    assert_eq!(h.server.requests().await.len(), 4);
    assert!(h.drain_events().iter().any(|e| matches!(
        e,
        AgentEvent::Error { message, .. } if message.starts_with("The task stopped: the same step failed 3 times")
    )));
}

/// Review of the PDF unit: the card listed paths resolved through links
/// while its Trash list kept them as written, so a deletion showed twice
/// (a trailing slash) or named a link's target. Both lists now spell each
/// path as the call wrote it.
#[tokio::test]
async fn a_delete_card_lists_each_entry_once_as_the_call_wrote_it() {
    let mut raw = String::new();
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        std::fs::create_dir(g.join("old-drafts")).unwrap();
        std::fs::write(g.join("old-drafts/a.txt"), "x").unwrap();
        raw = format!("{}/", g.join("old-drafts").to_string_lossy());
        vec![MockTurn::tool_call(
            "c1",
            "delete_path",
            &json!({"paths": [raw.clone()], "reason": "tidy"}),
        )]
    })
    .await;
    h.rt.send_message("tidy up").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let (paths, items) = h
        .drain_events()
        .into_iter()
        .find_map(|e| match e {
            AgentEvent::PermissionRequest {
                paths,
                trash_detail,
                ..
            } => Some((paths, trash_detail.unwrap().items)),
            _ => None,
        })
        .expect("a deletion card");
    assert_eq!(paths, vec![raw.clone()]);
    let listed: Vec<String> = items.iter().map(|i| i.path.clone()).collect();
    assert_eq!(listed, vec![raw], "the two lists spell the entry alike");
}

/// First live run of the PDF tools, 2026-09-30: a new PDF placing a
/// picture from a working folder showed a card naming only the new file.
/// The card lists every path the call names, the picture it reads beside
/// the file it writes, and its log entry holds the same list for a card
/// restored after a restart.
#[tokio::test]
async fn a_create_card_lists_the_picture_it_reads_beside_the_file_it_writes() {
    const DOT: [u8; 70] = [
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0x64,
        0xF8, 0xCF, 0x50, 0x0F, 0x00, 0x03, 0x86, 0x01, 0x80, 0x5A, 0x34, 0x7D, 0x6B, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let mut expected = Vec::new();
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |g| {
        std::fs::write(g.join("logo.png"), DOT).unwrap();
        let pdf = g.join("brief.pdf");
        expected = vec![
            pdf.to_string_lossy().into_owned(),
            g.join("logo.png").to_string_lossy().into_owned(),
        ];
        vec![MockTurn::tool_call(
            "c1",
            "create_pdf",
            &json!({
                "path": pdf.to_string_lossy(),
                "content": "# Brief\n\n![Logo](logo.png)\n",
                "page_size": "letter"
            }),
        )]
    })
    .await;
    h.rt.send_message("make the brief").unwrap();
    assert_eq!(
        h.rt.run_until_blocked().await.unwrap(),
        SessionStatus::AwaitingApproval
    );
    let shown = h
        .drain_events()
        .into_iter()
        .find_map(|e| match e {
            AgentEvent::PermissionRequest { tool, paths, .. } if tool == "create_pdf" => {
                Some(paths)
            }
            _ => None,
        })
        .expect("a card for the new PDF");
    assert_eq!(shown, expected);
    let logged = h.entries().into_iter().find_map(|e| match e {
        SessionEntry::ApprovalRequest { paths, .. } => Some(paths),
        _ => None,
    });
    assert_eq!(logged, Some(expected), "a restored card lists the same");
}

/// High review of the PDF unit's fix round: leaving an empty reply off the
/// wire made the last message the user's again, so the engine owed the
/// model another turn and asked again without end; and two user messages
/// in a row are refused by chat templates that need turns to alternate.
/// An empty reply goes back as a short marker instead.
#[tokio::test]
async fn an_empty_reply_is_not_asked_again_and_goes_back_as_a_marker() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |_| {
        vec![MockTurn::text(""), MockTurn::text("Here it is.")]
    })
    .await;
    h.rt.send_message("summarize it").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    assert_eq!(h.server.requests().await.len(), 1, "asked once");
    assert!(!h.rt.needs_turn().unwrap(), "no reply is owed");

    h.rt.send_message("are you there?").unwrap();
    h.rt.run_until_blocked().await.unwrap();
    let requests = h.server.requests().await;
    let roles: Vec<(String, String)> = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] != "system")
        .map(|m| {
            (
                m["role"].as_str().unwrap().to_string(),
                m["content"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    assert_eq!(
        roles,
        [
            ("user".to_string(), "summarize it".to_string()),
            (
                "assistant".to_string(),
                "[This reply was empty.]".to_string()
            ),
            ("user".to_string(), "are you there?".to_string()),
        ]
    );
}

/// A harness whose catalog holds an xlsx and a docx skill, as the app's
/// bundled ones are named, so both formats' tools start out held back.
async fn with_format_skills(turns: Vec<MockTurn>) -> Harness {
    with_format_skills_scripted(|_| turns).await
}

async fn with_format_skills_scripted<F>(script: F) -> Harness
where
    F: FnOnce(&Path) -> Vec<MockTurn>,
{
    let mode = PermissionMode::AskToMakeChanges;
    let mut h = Harness::start_scripted(mode, script).await;
    let skills_dir = h._data.path().join("skills");
    for (name, keywords) in [("xlsx", "spreadsheet"), ("docx", "word document")] {
        std::fs::create_dir_all(skills_dir.join(name)).unwrap();
        std::fs::write(
            skills_dir.join(name).join("SKILL.md"),
            format!(
                "---\nname: {name}\ndescription: Make or change {name} files.\nmetadata:\n  keywords: {keywords}\n---\n\nCheck every total.\n"
            ),
        )
        .unwrap();
    }
    let dirs = edge_core::skills::SkillDirs {
        bundled: None,
        user: skills_dir,
    };
    let registry = Arc::new(ToolRegistry::standard().with_skills(dirs.clone()));
    let config = RuntimeConfig {
        model: "mock-model".into(),
        skills: dirs,
        ..Default::default()
    };
    h.reload_config(mode, registry, config);
    h
}

fn tools_sent(request: &serde_json::Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap().to_string())
        .collect()
}

fn sent(request: &serde_json::Value, tool: &str) -> bool {
    tools_sent(request).iter().any(|t| t == tool)
}

/// A format's tools are not sent until the model loads the format's
/// skill, and from then on they are, the other formats' still held back.
#[tokio::test]
async fn a_formats_tools_arrive_once_its_skill_is_loaded() {
    let mut h = with_format_skills(vec![
        MockTurn::tool_call("c1", "use_skill", &json!({"name": "xlsx"})),
        MockTurn::text("Ready."),
        MockTurn::text("Still ready."),
    ])
    .await;
    h.rt.send_message("Lay out the team's costs in a file.")
        .unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);

    let requests = h.server.requests().await;
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("come with the docx, xlsx, pptx, and pdf skills"));
    for held in ["create_xlsx", "edit_xlsx", "create_docx", "edit_docx"] {
        assert!(
            !sent(&requests[0], held),
            "{held} was sent before its skill"
        );
    }
    for always in [
        "read_document",
        "write_file",
        "move_path",
        "delete_path",
        "use_skill",
    ] {
        assert!(
            sent(&requests[0], always),
            "{always} is sent on every request"
        );
    }
    // No pptx or pdf skill is listed here, so nothing could bring those
    // tools in later: they are sent from the start.
    assert!(sent(&requests[0], "create_pptx") && sent(&requests[0], "edit_pdf"));

    assert!(sent(&requests[1], "create_xlsx") && sent(&requests[1], "edit_xlsx"));
    assert!(!sent(&requests[1], "create_docx"));
    let order = tools_sent(&requests[1]);
    let at = |t: &str| order.iter().position(|o| o == t).unwrap();
    assert!(at("read_document") < at("create_xlsx") && at("edit_xlsx") < at("write_file"));

    // A restart reads the same log and sends the same tools.
    h.reload(PermissionMode::AskToMakeChanges);
    let skills_dir = h._data.path().join("skills");
    let dirs = edge_core::skills::SkillDirs {
        bundled: None,
        user: skills_dir,
    };
    h.reload_config(
        PermissionMode::AskToMakeChanges,
        Arc::new(ToolRegistry::standard().with_skills(dirs.clone())),
        RuntimeConfig {
            model: "mock-model".into(),
            skills: dirs,
            ..Default::default()
        },
    );
    h.rt.send_message("And now?").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    let requests = h.server.requests().await;
    assert!(sent(&requests[2], "create_xlsx") && !sent(&requests[2], "create_docx"));
}

/// The user's own words bring the tools in with the first request, so a
/// model that never loads a skill still has them.
#[tokio::test]
async fn a_formats_tools_arrive_when_the_users_message_mentions_it() {
    let mut h = with_format_skills(vec![MockTurn::text("On it.")]).await;
    h.rt.send_message("Make me a spreadsheet of the team's costs.")
        .unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    let requests = h.server.requests().await;
    assert!(sent(&requests[0], "create_xlsx") && sent(&requests[0], "edit_xlsx"));
    assert!(!sent(&requests[0], "create_docx"));
}

/// "Update the budget in my folder": the message names no format, the
/// model finds the workbook by looking, and reading it brings the tools.
#[tokio::test]
async fn a_formats_tools_arrive_once_a_file_of_it_is_read() {
    let mut h = with_format_skills_scripted(|grant| {
        vec![
            MockTurn::tool_call(
                "c1",
                "read_document",
                &json!({"path": grant.join("budget.xlsx").to_string_lossy()}),
            ),
            MockTurn::text("Read."),
        ]
    })
    .await;
    h.rt.send_message("Update the budget in my folder.")
        .unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    let requests = h.server.requests().await;
    assert!(!sent(&requests[0], "edit_xlsx"));
    assert!(sent(&requests[1], "edit_xlsx") && !sent(&requests[1], "edit_docx"));
}

/// Review of 2026-10-10: a model sent to create_xlsx by a refusal calls
/// it without ever having been sent its definition. The call runs and
/// fails on its guessed arguments, and the next request carries the
/// definition, so the second try is not blind.
#[tokio::test]
async fn a_formats_tools_arrive_once_one_of_them_is_called() {
    let mut h = with_format_skills_scripted(|grant| {
        vec![
            MockTurn::tool_call(
                "c1",
                "create_xlsx",
                &json!({"path": grant.join("costs.xlsx").to_string_lossy(), "table": "a,b"}),
            ),
            MockTurn::text("I will try again."),
        ]
    })
    .await;
    h.rt.send_message("Lay out the team's costs in a file.")
        .unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    assert_eq!(h.tool_status("c1"), ToolResultStatus::Error);
    let requests = h.server.requests().await;
    assert!(!sent(&requests[0], "create_xlsx"));
    assert!(sent(&requests[1], "create_xlsx") && sent(&requests[1], "edit_xlsx"));
    assert!(!sent(&requests[1], "create_docx"));
}

/// Text written into a document's name would be a file no program opens:
/// the call fails before any card, and the error names the way through.
#[tokio::test]
async fn the_text_tools_refuse_a_document_name_before_any_card() {
    let mut h = Harness::start_scripted(PermissionMode::AskEveryTime, |grant| {
        vec![
            MockTurn::tool_call(
                "c1",
                "write_file",
                &json!({"path": grant.join("costs.xlsx").to_string_lossy(), "content": "a,b\n1,2\n"}),
            ),
            MockTurn::text("I will load the skill."),
        ]
    })
    .await;
    h.rt.send_message("Lay out the costs.").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    assert_eq!(h.tool_status("c1"), ToolResultStatus::Error);
    let result = h.tool_result("c1");
    assert!(result.contains("create_xlsx or edit_xlsx"));
    assert!(result.contains("load the xlsx skill with use_skill"));
    assert!(!h.grant.path().join("costs.xlsx").exists());
    assert!(
        !h.entries()
            .iter()
            .any(|e| matches!(e, SessionEntry::ApprovalRequest { .. })),
        "a call that cannot run asks nothing"
    );
}

/// Live check, 2026-10-10. End to end: a turn that ends in thinking alone
/// is logged as a reply, and the model's next request holds it as what
/// it said; thinking before a tool call stays thinking.
#[tokio::test]
async fn an_answer_written_as_thinking_is_logged_and_replayed_as_the_reply() {
    let mut h = Harness::start_scripted(PermissionMode::AskToMakeChanges, |grant| {
        vec![
            MockTurn::tool_call("c1", "list_dir", &json!({"path": grant.to_string_lossy()})),
            MockTurn::text("<think>Done. The folder is empty.</think>"),
            MockTurn::text("You are welcome."),
        ]
    })
    .await;
    h.rt.send_message("What is in my folder?").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    let last = h
        .entries()
        .into_iter()
        .rev()
        .find(|e| matches!(e, SessionEntry::Assistant { .. }))
        .unwrap();
    assert!(
        matches!(
            &last,
            SessionEntry::Assistant { content: Some(text), thinking: None, thinking_ms: None, tool_calls, .. }
                if text == "Done. The folder is empty." && tool_calls.is_empty()
        ),
        "{last:?}"
    );

    h.rt.send_message("Thanks.").unwrap();
    assert_eq!(h.rt.run_until_blocked().await.unwrap(), SessionStatus::Idle);
    let requests = h.server.requests().await;
    let sent = serde_json::to_string(&requests[2]["messages"]).unwrap();
    assert!(sent.contains("Done. The folder is empty."), "{sent}");
}
