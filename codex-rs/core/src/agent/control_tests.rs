// Modified by RenCrow Switch Core, 2026-11-21: initialize accepted revision history fixtures.
// Modified by RenCrow Switch Core, 2026-09-22: handle durable compaction markers.
use super::*;
use crate::CodexThread;
use crate::StateDbHandle;
use crate::ThreadManager;
use crate::agent::agent_status_from_event;
use crate::agent::api::AgentInfo;
use crate::agent::api::AgentTarget;
use crate::agent::next_thread_spawn_depth;
use crate::agent::types::AgentMessage;
use crate::agent::types::LiveAgent;
use crate::agent::types::MessageDeliveryMode;
use crate::agent::types::ResolvedMultiAgentV2UsageHints;
use crate::agent::types::SpawnAgentForkMode;
use crate::agent::types::SpawnAgentOptions;
use crate::agent_communication::AgentCommunicationContext;
use crate::agent_communication::AgentCommunicationKind;
use crate::config::AgentRoleConfig;
use crate::config::Config;
use crate::config::ConfigBuilder;
use crate::context::ContextualUserFragment;
use crate::context::ManagedDeveloperInstructions;
use crate::context::MultiAgentRoleInstructions;
use crate::context::SubagentNotification;
use crate::init_state_db;
use crate::responses_metadata::CodexResponsesRequestKind;
use crate::session::SessionSettingsUpdate;
use crate::session::step_context::StepContext;
use crate::thread_manager::ForkSnapshot;
use crate::thread_manager::StartThreadOptions;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::multi_agents_common::thread_spawn_source;
use crate::tools::registry::ToolExecutor;
use assert_matches::assert_matches;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::Instructions;
use codex_extension_api::LoadInstructionsFuture;
use codex_extension_api::LoadedUserInstructions;
use codex_extension_api::ThreadInstructionsProvider;
use codex_extension_api::empty_extension_registry;
use codex_features::Feature;
use codex_history::CompactedItem;
use codex_history::InitialHistory;
use codex_history::ResponseItemEnvelope;
use codex_history::ResumedHistory;
use codex_history::RolloutItem;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_protocol::AgentPath;
use codex_protocol::ResponseItemId;
use codex_protocol::capabilities::CapabilityRootLocation;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::Settings;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::mcp::McpAttribution;
use codex_protocol::mcp::McpAttributionSource;
use codex_protocol::mcp::McpAttributionStatus;
use codex_protocol::mcp::OPENAI_FORM_EXTENSION_ID;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::InternalChatMessageMetadataPassthrough;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSettingsAppliedEvent;
use codex_protocol::protocol::ThreadSettingsSnapshot;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageRecord;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnEnvironmentSelections;
use codex_protocol::protocol::TurnStartedEvent;
use codex_thread_store::ArchiveThreadParams;
use codex_thread_store::InMemoryThreadStore;
use codex_thread_store::LocalThreadStore;
use codex_thread_store::LocalThreadStoreConfig;
use codex_thread_store::PersistContext;
use codex_thread_store::ThreadStore;
use codex_utils_path_uri::PathUri;
use core_test_support::responses::start_mock_server;
use core_test_support::responses::strip_response_item_ids;
use pretty_assertions::assert_eq;
use std::sync::RwLock;
use tempfile::TempDir;
use tokio::time::Duration;
use tokio::time::sleep;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use toml::Value as TomlValue;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

async fn test_config_with_cli_overrides(
    mut cli_overrides: Vec<(String, TomlValue)>,
) -> (TempDir, Config) {
    let home = TempDir::new().expect("create temp dir");
    cli_overrides.push((
        "model".to_string(),
        TomlValue::String("gpt-5.5".to_string()),
    ));
    let config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(home.path().to_path_buf())
        .cli_overrides(cli_overrides)
        .build()
        .await
        .expect("load default test config");
    (home, config)
}

#[cfg(test)]
#[path = "completion_review_legacy_tests.rs"]
mod completion_review_legacy_tests;

async fn test_config() -> (TempDir, Config) {
    test_config_with_cli_overrides(Vec::new()).await
}

fn text_input(text: &str) -> Vec<UserInput> {
    vec![UserInput::Text {
        text: text.to_string(),
        text_elements: Vec::new(),
    }]
}

fn captured_op_matches(actual: &(ThreadId, Op), expected: &(ThreadId, Op)) -> bool {
    if actual.0 != expected.0 {
        return false;
    }
    match (&actual.1, &expected.1) {
        (
            Op::InterAgentCommunication {
                communication: actual,
                ..
            },
            Op::InterAgentCommunication {
                communication: expected,
                ..
            },
        ) => actual == expected,
        _ => false,
    }
}

fn rollout_response_item(item: ResponseItem) -> RolloutItem {
    RolloutItem::ResponseItem(item.into())
}

fn user_message(text: &str) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: text.to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

fn assistant_message(text: &str, phase: Option<MessagePhase>) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "assistant".to_string(),
        content: vec![ContentItem::OutputText {
            text: text.to_string(),
        }],
        phase,
        internal_chat_message_metadata_passthrough: None,
    }
}

#[test]
fn register_session_root_skips_threads_with_explicit_parent() {
    let control = LocalAgentControl::default();

    control.register_session_root(ThreadId::new(), Some(ThreadId::new()));

    assert_eq!(control.state.agent_id_for_path(&AgentPath::root()), None);
}

fn spawn_agent_call(call_id: &str) -> ResponseItem {
    ResponseItem::FunctionCall {
        id: None,
        name: "spawn_agent".to_string(),
        namespace: None,
        arguments: "{}".to_string(),
        call_id: call_id.to_string(),
        encrypted_function_args: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

#[tokio::test]
async fn child_monitor_health_notice_is_recorded_once_without_starting_parent_turn() {
    use crate::agent::child_monitor::ChildMonitorPhase;
    use crate::agent::child_monitor::health::ChildHealthNotice;
    use crate::agent::child_monitor::health::ChildHealthNoticeKind;
    let mut harness = AgentControlHarness::new().await;
    harness
        .config
        .features
        .enable(codex_features::Feature::RencrowChildMonitor)
        .expect("monitor opt-in");
    let (parent_id, parent) = harness.start_thread().await;
    let child_id = ThreadId::new();
    let status_before = parent.session.agent_status_generation().await;
    let notice = ChildHealthNotice {
        kind: ChildHealthNoticeKind::ProgressSuspected,
        turn_id: Some("child-turn".to_string()),
        phase: ChildMonitorPhase::Generating,
        reason_code: "other_quiet".to_string(),
        observed_at_ms: 300_000,
        age_ms: Some(300_000),
        progress_sequence: 3,
    };
    let mut delivery = super::health::HealthDeliveryState::default();
    for _ in 0..2 {
        super::health::deliver(
            &harness.control,
            parent_id,
            child_id,
            notice.clone(),
            &mut delivery,
        )
        .await;
    }
    let history = parent.session.clone_history().await;
    let occurrences = serde_json::to_string(&history.raw_items().collect::<Vec<_>>())
        .expect("history JSON")
        .matches("<child_health_notification>")
        .count();
    assert_eq!(occurrences, 1);
    assert_eq!(
        parent.session.agent_status_generation().await,
        status_before
    );
    assert!(parent.session.active_turn.lock().await.is_none());
}

struct AgentControlHarness {
    _home: TempDir,
    config: Config,
    state_db: Option<StateDbHandle>,
    manager: ThreadManager,
    control: LocalAgentControl,
}

#[derive(Clone, Copy)]
struct PendingCompletionReceiptTask;

impl crate::tasks::SessionTask for PendingCompletionReceiptTask {
    fn kind(&self) -> crate::state::TaskKind {
        crate::state::TaskKind::Regular
    }

    fn span_name(&self) -> &'static str {
        "agent.control_tests.pending_completion_receipt_task"
    }

    async fn run(
        self: Arc<Self>,
        _session: Arc<crate::session::session::Session>,
        _ctx: Arc<crate::session::turn_context::TurnContext>,
        _input: Vec<crate::session::TurnInput>,
        cancellation_token: CancellationToken,
    ) -> crate::tasks::SessionTaskResult {
        cancellation_token.cancelled().await;
        Ok(None)
    }
}

async fn record_accepted_review_target(
    session: &Arc<crate::session::session::Session>,
) -> (TempDir, String) {
    let workspace = tempfile::tempdir().expect("accepted review workspace");
    let artifact_path = std::path::PathBuf::from("artifact.txt");
    std::fs::write(workspace.path().join(&artifact_path), "accepted artifact\n")
        .expect("write accepted review artifact");
    let artifact_paths = vec![artifact_path];
    let before = crate::task_check::hash_workspace_artifacts(workspace.path(), &artifact_paths)
        .expect("hash the accepted artifact before verification");
    let call_id = "accepted-review-artifact-check";
    session
        .begin_task_check(
            call_id.to_string(),
            crate::task_check::TaskEvidenceRequest {
                task_id: "task-a".into(),
                task_revision: 1,
                artifact_paths,
                check_kind: crate::task_check::TaskCheckKind::Verification,
            },
            workspace.path().to_path_buf(),
            before.clone(),
        )
        .await;
    let receipt = session
        .finish_task_check(call_id, 0, true, before.clone())
        .await
        .expect("successful accepted artifact verification receipt");
    let artifact_stamps = receipt
        .artifact_after
        .iter()
        .map(|stamp| {
            serde_json::json!({
                "path": stamp.path.to_string_lossy(),
                "sha256": stamp.sha256,
            })
        })
        .collect::<Vec<_>>();
    let fingerprint = codex_history::compaction_candidate::digest(&serde_json::json!({
        "task_id": receipt.task_id,
        "task_revision": receipt.task_revision,
        "workspace_root": receipt.workspace_root.to_string_lossy(),
        "artifacts": artifact_stamps,
    }))
    .expect("accepted artifact fingerprint");
    let target_artifact_ref = format!("task-check:{call_id}:{fingerprint}");

    let boundary = codex_history::task_context::BoundaryCandidate {
        version: 1,
        mode: codex_history::task_context::BoundaryMode::Task,
        thread_id: session.thread_id().to_string(),
        root_task_id: "root".into(),
        closed_task_id: "task-a".into(),
        revision: 2,
        closed_task_revision: 1,
        goal: "review the accepted artifact".into(),
        tasks: vec![codex_history::task_context::TaskState {
            id: "task-a".into(),
            purpose: "prepare the accepted review artifact".into(),
            status: codex_history::task_context::TaskStatus::Completed,
            depends_on: Vec::new(),
        }],
        current_task_id: None,
        artifact_ref: target_artifact_ref.clone(),
        verification_ref: target_artifact_ref.clone(),
        decisions: Vec::new(),
        constraints: Vec::new(),
        completion_state: None,
    };
    let candidate_hash = codex_history::archive_reference::content_sha256(
        &serde_json::to_string(&boundary).expect("serialize accepted task boundary"),
    );
    let accepted_task_state = codex_history::task_context::StoredTaskState {
        boundary,
        completed: std::collections::BTreeMap::from([(
            "task-a".into(),
            codex_history::task_context::AcceptedTaskReceipt {
                revision: 1,
                result: "accepted review artifact is ready".into(),
                artifact_ref: target_artifact_ref.clone(),
                verification_ref: target_artifact_ref.clone(),
            },
        )]),
        accepted_history: vec![],
        parent_review_ref: "review:task-a".into(),
        previous_revision: None,
        previous_state_hash: None,
        candidate_hash,
        boundary_nonce: "accepted-review-boundary".into(),
    };
    accepted_task_state
        .validate(&session.thread_id().to_string())
        .expect("accepted task boundary must be valid");

    let turn = session.new_default_turn().await;
    let turn_id = turn.sub_id.clone();
    session
        .spawn_task(turn, Vec::new(), PendingCompletionReceiptTask)
        .await;
    let history = session.clone_history().await;
    let history_hash =
        codex_history::compaction_candidate::history_digest(history.annotated_items())
            .expect("hash accepted task source history");
    let removed_refs = history
        .annotated_items()
        .iter()
        .enumerate()
        .map(
            |(index, item)| codex_history::task_checkpoint_metadata::TaskBoundarySourceRef {
                id: format!("item:{index}"),
                hash: codex_history::compaction_candidate::digest(&(&item.item, &item.metadata))
                    .expect("hash accepted task source item"),
            },
        )
        .collect();
    let summary_text = "Accepted artifact and verification receipt.";
    let summary = ResponseItemEnvelope::new(ResponseItem::Message {
        id: None,
        role: "user".into(),
        content: vec![ContentItem::InputText {
            text: summary_text.into(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: Some(InternalChatMessageMetadataPassthrough {
            content_item_kinds: Some(vec![ContentItemKind("compaction.summary".into())]),
            ..Default::default()
        }),
    });
    session
        .commit_task_boundary_checkpoint(
            history_hash.clone(),
            turn_id,
            vec![summary],
            summary_text.to_string(),
            accepted_task_state,
            codex_history::task_checkpoint_metadata::TaskBoundarySourceFence {
                history_hash,
                removed_refs,
            },
        )
        .await
        .expect("commit accepted task boundary for completion review");
    let stored_task_state = session
        .latest_rencrow_task_state()
        .await
        .expect("read accepted task boundary")
        .expect("accepted task boundary should be present");
    assert_eq!(
        stored_task_state.completed["task-a"].artifact_ref,
        target_artifact_ref
    );
    assert!(
        session
            .task_check_receipt(call_id)
            .await
            .is_some_and(|receipt| receipt.succeeded && receipt.exit_code == 0)
    );
    (workspace, target_artifact_ref)
}

impl AgentControlHarness {
    async fn new() -> Self {
        let (home, config) = test_config().await;
        Self::new_with_config(home, config).await
    }

    async fn new_with_config(home: TempDir, config: Config) -> Self {
        let state_db = init_state_db(&config).await;
        let manager = ThreadManager::with_models_provider_home_and_state_for_tests(
            CodexAuth::from_api_key("dummy"),
            config.model_provider.clone(),
            config.codex_home.to_path_buf(),
            std::sync::Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
            state_db.clone(),
        );
        let control = manager.agent_control();
        Self {
            _home: home,
            config,
            state_db,
            manager,
            control,
        }
    }

    async fn start_thread(&self) -> (ThreadId, Arc<CodexThread>) {
        let new_thread = self
            .manager
            .start_thread(StartThreadOptions::new(self.config.clone()))
            .await
            .expect("start thread");
        (new_thread.thread_id, new_thread.thread)
    }

    async fn start_paginated_thread(&self) -> (ThreadId, Arc<CodexThread>) {
        let new_thread = self
            .manager
            .start_thread(StartThreadOptions {
                history_mode: Some(ThreadHistoryMode::Paginated),
                environments: Some(Vec::new()),
                ..StartThreadOptions::new(self.config.clone())
            })
            .await
            .expect("start paginated thread");
        (new_thread.thread_id, new_thread.thread)
    }

    async fn spawn_anonymous_child(
        &self,
        parent_thread_id: ThreadId,
        options: SpawnAgentOptions,
    ) -> ThreadId {
        self.control
            .spawn_agent_with_metadata(
                self.config.clone(),
                text_input("child task"),
                Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    parent_thread_id,
                    depth: 1,
                    agent_path: None,
                    agent_nickname: None,
                    agent_role: None,
                })),
                options,
            )
            .await
            .expect("child spawn should succeed")
            .thread_id
    }
}

async fn persisted_originator(thread: &CodexThread) -> String {
    thread.ensure_rollout_materialized().await;
    thread
        .flush_rollout()
        .await
        .expect("thread rollout should flush");
    let stored_thread = thread
        .read_thread(
            /*include_archived*/ true, /*include_history*/ true,
        )
        .await
        .expect("thread should be readable");
    let history = stored_thread.history.expect("history should be loaded");
    history
        .items
        .iter()
        .find_map(|item| match item {
            RolloutItem::SessionMeta(meta_line) => Some(meta_line.meta.originator.clone()),
            RolloutItem::ResponseItem(_)
            | RolloutItem::InterAgentCommunication(_)
            | RolloutItem::InterAgentCommunicationMetadata { .. }
            | RolloutItem::EventMsg(_)
            | RolloutItem::Compacted(_)
            | RolloutItem::WorldState(_)
            | RolloutItem::RealtimeItem(_)
            | RolloutItem::RetainedContext(_)
            | RolloutItem::RenCrowCompactionCommit { .. }
            | RolloutItem::SecurityRiskScore(_)
            | RolloutItem::TokenUsageRecord(_)
            | RolloutItem::TurnContext(_) => None,
        })
        .expect("session metadata should be persisted")
}

fn has_subagent_notification<'a>(
    history_items: impl IntoIterator<Item = &'a ResponseItem>,
) -> bool {
    history_items.into_iter().any(|item| {
        let ResponseItem::Message { role, content, .. } = item else {
            return false;
        };
        if role != "user" {
            return false;
        }
        content.iter().any(|content_item| match content_item {
            ContentItem::InputText { text } | ContentItem::OutputText { text } => {
                SubagentNotification::matches_text(text)
            }
            ContentItem::InputImage { .. } | ContentItem::InputAudio { .. } => false,
        })
    })
}

fn count_subagent_notifications<'a>(
    history_items: impl IntoIterator<Item = &'a ResponseItem>,
) -> usize {
    history_items
        .into_iter()
        .filter(|item| {
            let ResponseItem::Message { role, content, .. } = item else {
                return false;
            };
            role == "user"
                && content.iter().any(|content_item| match content_item {
                    ContentItem::InputText { text } | ContentItem::OutputText { text } => {
                        SubagentNotification::matches_text(text)
                    }
                    ContentItem::InputImage { .. } | ContentItem::InputAudio { .. } => false,
                })
        })
        .count()
}

/// Returns true when any message item contains `needle` in a text span.
fn history_contains_text<'a>(
    history_items: impl IntoIterator<Item = &'a ResponseItem>,
    needle: &str,
) -> bool {
    history_items.into_iter().any(|item| {
        let ResponseItem::Message { content, .. } = item else {
            return false;
        };
        content.iter().any(|content_item| match content_item {
            ContentItem::InputText { text } | ContentItem::OutputText { text } => {
                text.contains(needle)
            }
            ContentItem::InputImage { .. } | ContentItem::InputAudio { .. } => false,
        })
    })
}

async fn wait_for_recorded_user_message(thread: &CodexThread, needle: &str) {
    timeout(Duration::from_secs(5), async {
        loop {
            let event = thread
                .next_event()
                .await
                .expect("event stream should stay open");
            if let EventMsg::ItemCompleted(ItemCompletedEvent {
                item: TurnItem::UserMessage(item),
                ..
            }) = event.msg
                && item.content.iter().any(
                    |input| matches!(input, UserInput::Text { text, .. } if text.contains(needle)),
                )
            {
                return;
            }
        }
    })
    .await
    .expect("timed out waiting for user message recording");
}

fn history_contains_assistant_inter_agent_communication<'a>(
    history_items: impl IntoIterator<Item = &'a ResponseItem>,
    expected: &InterAgentCommunication,
) -> bool {
    history_items.into_iter().any(|item| {
        let ResponseItem::Message { role, content, .. } = item else {
            return false;
        };
        if role != "assistant" {
            return false;
        }
        content.iter().any(|content_item| match content_item {
            ContentItem::OutputText { text } => {
                serde_json::from_str::<InterAgentCommunication>(text)
                    .ok()
                    .as_ref()
                    == Some(expected)
            }
            ContentItem::InputText { .. }
            | ContentItem::InputImage { .. }
            | ContentItem::InputAudio { .. } => false,
        })
    })
}

async fn wait_for_subagent_notification(parent_thread: &Arc<CodexThread>) -> bool {
    let wait = async {
        loop {
            let history = parent_thread.session.clone_history().await;
            if has_subagent_notification(history.raw_items()) {
                return true;
            }
            sleep(Duration::from_millis(25)).await;
        }
    };
    // CI can take several seconds to schedule the detached completion watcher,
    // especially on slower Windows runners.
    timeout(Duration::from_secs(10), wait).await.is_ok()
}

async fn persist_thread_for_tree_resume(thread: &Arc<CodexThread>, message: &str) {
    // These tests only need a durable resume fixture. Stop the child prompt
    // first so this marker records directly instead of waiting behind an
    // unrelated active turn.
    thread
        .session
        .abort_all_tasks(TurnAbortReason::Interrupted)
        .await;
    thread
        .inject_response_items(vec![user_message(message)])
        .await
        .expect("inject thread resume context");
    thread
        .session
        .ensure_rollout_materialized(PersistContext::Standard)
        .await;
    thread
        .session
        .flush_rollout()
        .await
        .expect("test thread rollout should flush");
}

/// Builds a request entirely in process; it does not install a transport or send anything.
/// The destination filtering behavior is covered separately in `client_tests`.
async fn mcp_attribution_in_constructed_request(thread: &CodexThread) -> McpAttribution {
    let turn_context = thread.session.new_default_turn().await;
    let step_context = StepContext::for_test(Arc::clone(&turn_context));
    let prompt = crate::session::turn::build_prompt(
        thread
            .session
            .clone_history()
            .await
            .for_prompt(&step_context.settings.model_info.input_modalities),
        &step_context,
        thread.session.get_prompt_base_instructions().await,
    );
    let metadata = thread
        .session
        .responses_metadata(&step_context, CodexResponsesRequestKind::Turn)
        .await;
    let request = thread
        .session
        .services
        .model_client
        .build_responses_request(
            &prompt,
            &step_context.settings.model_info,
            /*effort*/ None,
            ReasoningSummary::None,
            /*service_tier*/ None,
            &metadata,
            /*include_internal*/ true,
        )
        .expect("construct request");
    serde_json::from_str(
        request
            .client_metadata
            .as_ref()
            .and_then(|metadata| metadata.get("mcp_attribution"))
            .expect("request MCP attribution"),
    )
    .expect("valid request MCP attribution")
}

async fn wait_for_live_thread_spawn_children(
    control: &LocalAgentControl,
    parent_thread_id: ThreadId,
    expected_children: &[ThreadId],
) {
    let mut expected_children = expected_children.to_vec();
    expected_children.sort_by_key(std::string::ToString::to_string);

    timeout(Duration::from_secs(5), async {
        loop {
            let mut child_ids = control
                .open_thread_spawn_children(parent_thread_id)
                .await
                .expect("live child list should load")
                .into_iter()
                .map(|(thread_id, _)| thread_id)
                .collect::<Vec<_>>();
            child_ids.sort_by_key(std::string::ToString::to_string);
            if child_ids == expected_children {
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("expected persisted child tree");
}

async fn assert_thread_not_loaded(manager: &ThreadManager, thread_id: ThreadId) {
    match manager.get_thread(thread_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(id) => assert_eq!(*id, thread_id),
            _ => panic!("expected ThreadNotFound, got {err:?}"),
        },
        Ok(_) => panic!("expected thread not to be loaded"),
    }
}

#[tokio::test]
async fn send_input_errors_when_manager_dropped() {
    let control = LocalAgentControl::default();
    let err = control
        .send_input(
            ThreadId::new(),
            vec![UserInput::Text {
                text: "hello".to_string(),
                text_elements: Vec::new(),
            }],
            Default::default(),
        )
        .await
        .expect_err("send_input should fail without a manager");
    assert_eq!(
        err.to_string(),
        "unsupported operation: thread manager dropped"
    );
}

#[tokio::test]
async fn get_status_returns_not_found_without_manager() {
    let control = LocalAgentControl::default();
    let got = control.get_status(ThreadId::new()).await;
    assert_eq!(got, AgentStatus::NotFound);
}

#[tokio::test]
async fn on_event_updates_status_from_task_started() {
    let status = agent_status_from_event(&EventMsg::TurnStarted(TurnStartedEvent {
        turn_id: "turn-1".to_string(),
        root_turn_id: None,
        trace_id: None,
        started_at: None,
        model_context_window: None,
        collaboration_mode_kind: ModeKind::Default,
    }));
    assert_eq!(status, Some(AgentStatus::Running));
}

#[tokio::test]
async fn on_event_updates_status_from_task_complete() {
    for (error, expected) in [
        (None, AgentStatus::Completed(Some("done".to_string()))),
        (
            Some(ErrorEvent {
                misalignment: None,
                message: "denied".to_string(),
                codex_error_info: None,
            }),
            AgentStatus::Errored("denied".to_string()),
        ),
    ] {
        let status = agent_status_from_event(&EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id: "turn-1".to_string(),
            started_at: None,
            last_agent_message: Some("done".to_string()),
            error,
            completed_at: None,
            duration_ms: None,
            time_to_first_token_ms: None,
        }));
        assert_eq!(status, Some(expected));
    }
}

#[tokio::test]
async fn on_event_updates_status_from_error() {
    let status = agent_status_from_event(&EventMsg::Error(ErrorEvent {
        misalignment: None,
        message: "boom".to_string(),
        codex_error_info: None,
    }));

    let expected = AgentStatus::Errored("boom".to_string());
    assert_eq!(status, Some(expected));
}

#[tokio::test]
async fn on_event_updates_status_from_turn_aborted() {
    let status = agent_status_from_event(&EventMsg::TurnAborted(TurnAbortedEvent {
        turn_id: Some("turn-1".to_string()),
        started_at: None,
        reason: TurnAbortReason::Interrupted,
        completed_at: None,
        duration_ms: None,
    }));

    let expected = AgentStatus::Interrupted;
    assert_eq!(status, Some(expected));
}

#[tokio::test]
async fn on_event_updates_status_from_shutdown_complete() {
    let status = agent_status_from_event(&EventMsg::ShutdownComplete);
    assert_eq!(status, Some(AgentStatus::Shutdown));
}

#[tokio::test]
async fn spawn_agent_errors_when_manager_dropped() {
    let control = LocalAgentControl::default();
    let (_home, config) = test_config().await;
    let err = control
        .spawn_agent(config, text_input("hello"), /*session_source*/ None)
        .await
        .expect_err("spawn_agent should fail without a manager");
    assert_eq!(
        err.to_string(),
        "unsupported operation: thread manager dropped"
    );
}

#[tokio::test]
async fn resume_agent_errors_when_manager_dropped() {
    let control = LocalAgentControl::default();
    let (_home, config) = test_config().await;
    let err = control
        .resume_agent_from_rollout(config, ThreadId::new(), SessionSource::Exec)
        .await
        .expect_err("resume_agent should fail without a manager");
    assert_eq!(
        err.to_string(),
        "unsupported operation: thread manager dropped"
    );
}

#[tokio::test]
async fn send_input_errors_when_thread_missing() {
    let harness = AgentControlHarness::new().await;
    let thread_id = ThreadId::new();
    let err = harness
        .control
        .send_input(
            thread_id,
            vec![UserInput::Text {
                text: "hello".to_string(),
                text_elements: Vec::new(),
            }],
            Default::default(),
        )
        .await
        .expect_err("send_input should fail for missing thread");
    assert_matches!(
        err.details(),
        CodexErrorDetails::ThreadNotFound(id) if *id == thread_id
    );
}

#[tokio::test]
async fn get_status_returns_not_found_for_missing_thread() {
    let harness = AgentControlHarness::new().await;
    let status = harness.control.get_status(ThreadId::new()).await;
    assert_eq!(status, AgentStatus::NotFound);
}

#[tokio::test]
async fn get_status_returns_pending_init_for_new_thread() {
    let harness = AgentControlHarness::new().await;
    let (thread_id, _) = harness.start_thread().await;
    let status = harness.control.get_status(thread_id).await;
    assert_eq!(status, AgentStatus::PendingInit);
}

#[tokio::test]
async fn subscribe_status_errors_for_missing_thread() {
    let harness = AgentControlHarness::new().await;
    let thread_id = ThreadId::new();
    let err = harness
        .control
        .subscribe_status(thread_id)
        .await
        .expect_err("subscribe_status should fail for missing thread");
    assert_matches!(
        err.details(),
        CodexErrorDetails::ThreadNotFound(id) if *id == thread_id
    );
}

#[tokio::test]
async fn subscribe_status_updates_on_shutdown() {
    let harness = AgentControlHarness::new().await;
    let (thread_id, thread) = harness.start_thread().await;
    let mut status_rx = harness
        .control
        .subscribe_status(thread_id)
        .await
        .expect("subscribe_status should succeed");
    assert_eq!(status_rx.borrow().clone(), AgentStatus::PendingInit);

    let _ = thread
        .submit(Op::Shutdown {})
        .await
        .expect("shutdown should submit");

    let _ = status_rx.changed().await;
    assert_eq!(status_rx.borrow().clone(), AgentStatus::Shutdown);
}

#[tokio::test]
async fn send_input_submits_user_message() {
    let harness = AgentControlHarness::new().await;
    let (thread_id, thread) = harness.start_thread().await;

    let submission_id = harness
        .control
        .send_input(
            thread_id,
            vec![UserInput::Text {
                text: "hello from tests".to_string(),
                text_elements: Vec::new(),
            }],
            Default::default(),
        )
        .await
        .expect("send_input should succeed");
    assert!(!submission_id.is_empty());
    wait_for_recorded_user_message(thread.as_ref(), "hello from tests").await;
}

#[tokio::test]
async fn admitted_follow_up_is_running_and_late_previous_completion_cannot_regress_status() {
    let harness = AgentControlHarness::new().await;
    let (_, thread) = harness.start_thread().await;
    let old_turn = thread.session.new_default_turn().await;
    thread.session.record_started_turn(&old_turn.sub_id).await;
    let old_completion = || {
        EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id: old_turn.sub_id.clone(),
            started_at: None,
            last_agent_message: Some("old result".into()),
            error: None,
            completed_at: None,
            duration_ms: None,
            time_to_first_token_ms: None,
        })
    };
    thread
        .session
        .send_event(old_turn.as_ref(), old_completion())
        .await;
    assert_eq!(
        thread.agent_status().await,
        AgentStatus::Completed(Some("old result".into()))
    );

    thread.session.record_started_turn("follow-up-turn").await;
    assert_eq!(thread.agent_status().await, AgentStatus::Running);
    thread
        .session
        .send_event(old_turn.as_ref(), old_completion())
        .await;
    assert_eq!(thread.agent_status().await, AgentStatus::Running);
}

#[tokio::test]
async fn v1_completion_watcher_rearms_for_a_follow_up_turn() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, parent_thread) = harness.start_thread().await;
    let (child_thread_id, child_thread) = harness.start_thread().await;
    harness.control.maybe_start_completion_watcher(
        child_thread_id,
        Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id,
            depth: 1,
            agent_path: None,
            agent_nickname: None,
            agent_role: Some("explorer".into()),
        })),
        child_thread_id.to_string(),
        None,
    );

    for expected_count in [1, 2] {
        let turn = child_thread.session.new_default_turn().await;
        child_thread.session.record_started_turn(&turn.sub_id).await;
        child_thread
            .session
            .send_event(
                turn.as_ref(),
                EventMsg::TurnComplete(TurnCompleteEvent {
                    turn_id: turn.sub_id.clone(),
                    started_at: None,
                    last_agent_message: Some(format!("result {expected_count}")),
                    error: None,
                    completed_at: None,
                    duration_ms: None,
                    time_to_first_token_ms: None,
                }),
            )
            .await;
        timeout(Duration::from_secs(5), async {
            loop {
                let history = parent_thread.session.clone_history().await;
                if count_subagent_notifications(history.raw_items()) >= expected_count {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("watcher delivers each terminal generation");
    }
}

#[tokio::test]
async fn v2_terminal_result_uses_automatic_cas_to_wake_an_idle_parent() {
    let harness = AgentControlHarness::new().await;
    let mut config = harness.config.clone();
    config.rencrow_autonomous_completion = true;
    let _ = config.features.enable(Feature::MultiAgentV2);
    let parent = harness
        .manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start autonomous V2 parent");
    let parent_turn = "parent-before-child".to_string();
    parent
        .thread
        .session
        .record_started_turn(&parent_turn)
        .await;
    parent
        .thread
        .session
        .set_rencrow_completion_state(
            "root".into(),
            serde_json::json!({
                "contract_revision": 1,
                "conditions": [{
                    "id": "AC-1",
                    "revision": 1,
                    "result": "The parent completes the requested feature",
                    "scope": "repository",
                    "verification": "Run the accepted checks",
                    "acceptance_criteria": "The requested behavior passes",
                    "status": "open"
                }],
                "units": [{
                    "id": "unit-1",
                    "purpose": "Integrate the completed child result",
                    "status": "ready",
                    "condition_refs": ["AC-1"]
                }],
                "next_action": "Integrate the child result"
            }),
        )
        .await
        .expect("register open completion state");

    let child_path = AgentPath::root().join("worker").expect("child path");
    let child_thread_id = harness
        .control
        .spawn_agent(
            config,
            text_input("child work"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: parent.thread_id,
                depth: 1,
                agent_path: Some(child_path.clone()),
                agent_nickname: None,
                agent_role: Some("explorer".into()),
            })),
        )
        .await
        .expect("spawn V2 child");
    let child = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child is registered");
    let child_turn_id = child
        .session
        .autonomous_completion_previous_turn_id()
        .await
        .expect("spawned child turn id");

    harness
        .control
        .notify_parent_of_terminal_turn(
            crate::agent::api::AgentTurnOutcome {
                thread_id: child_thread_id,
                turn_id: child_turn_id,
                source: SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    parent_thread_id: parent.thread_id,
                    depth: 1,
                    agent_path: Some(child_path),
                    agent_nickname: None,
                    agent_role: Some("explorer".into()),
                }),
                parent_turn_id: Some(parent_turn.clone()),
                initiating_agent_path: None,
                status: AgentStatus::Completed(Some("child result".into())),
            },
            &codex_rollout_trace::ThreadTraceContext::disabled(),
        )
        .await;

    timeout(Duration::from_secs(5), async {
        loop {
            if parent
                .thread
                .session
                .autonomous_completion_previous_turn_id()
                .await
                .is_some_and(|turn_id| turn_id != parent_turn.as_str())
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("accepted V2 result wakes the parent through Automatic CAS");
}

#[tokio::test]
async fn send_inter_agent_communication_without_turn_queues_message_without_triggering_turn() {
    let harness = AgentControlHarness::new().await;
    let (thread_id, thread) = harness.start_thread().await;
    let communication = InterAgentCommunication::new(
        AgentPath::root(),
        AgentPath::try_from("/root/worker").expect("agent path"),
        Vec::new(),
        "hello from tests".to_string(),
        /*trigger_turn*/ false,
    );

    let submission_id = harness
        .control
        .send_inter_agent_communication(
            thread_id,
            communication.clone(),
            AgentCommunicationContext::new(AgentCommunicationKind::Message, ThreadId::new()),
            Default::default(),
        )
        .await
        .expect("send_inter_agent_communication should succeed");
    assert!(!submission_id.is_empty());

    let expected = (
        thread_id,
        Op::InterAgentCommunication {
            communication: communication.clone(),
            start_options: Default::default(),
        },
    );
    let captured = harness
        .manager
        .captured_ops()
        .into_iter()
        .find(|entry| captured_op_matches(entry, &expected));
    assert!(captured.is_some());

    timeout(Duration::from_secs(5), async {
        loop {
            if thread
                .session
                .input_queue
                .has_pending_input(&thread.session.active_turn)
                .await
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("inter-agent communication should stay pending");

    let history = thread.session.clone_history().await;
    assert!(!history_contains_assistant_inter_agent_communication(
        history.raw_items(),
        &communication
    ));
}

#[tokio::test]
async fn ensure_v2_agent_loaded_reloads_registered_unloaded_agent() {
    check_v2_agent_reload(V2ReloadRoute::Sender).await;
}

#[tokio::test]
async fn ensure_v2_child_loaded_preserves_evicted_parent_authority() {
    check_v2_agent_reload(V2ReloadRoute::NestedParent).await;
}

#[tokio::test]
async fn ensure_v2_agent_loaded_restores_role_security_for_sender_route() {
    check_v2_agent_reload(V2ReloadRoute::ReadOnlySender).await;
}

#[tokio::test]
async fn ensure_v2_agent_loaded_restores_role_security_for_owner_route() {
    check_v2_agent_reload(V2ReloadRoute::ReadOnlyNestedParent).await;
}

#[derive(Clone, Copy)]
enum V2ReloadRoute {
    Sender,
    NestedParent,
    ReadOnlySender,
    ReadOnlyNestedParent,
}

fn assert_read_only_profile(profile: &PermissionProfile) {
    let file_system = profile.file_system_sandbox_policy();
    assert_eq!(
        file_system.kind,
        codex_protocol::permissions::FileSystemSandboxKind::Restricted
    );
    assert!(
        file_system.entries.iter().all(|entry| {
            entry.access != codex_protocol::permissions::FileSystemAccessMode::Write
        })
    );
    assert_eq!(
        profile.network_sandbox_policy(),
        codex_protocol::permissions::NetworkSandboxPolicy::Restricted
    );
}

async fn spawn_v2_reload_test_child(
    control: &LocalAgentControl,
    mut config: Config,
    parent: &CodexThread,
    task_name: &str,
    role_name: Option<&str>,
) -> LiveAgent {
    if let Some(role_name) = role_name {
        crate::agent::role::apply_role_to_config(&mut config, Some(role_name))
            .await
            .expect("role should apply to test child");
        crate::agent::child_config::apply_read_only_role_permissions(&mut config)
            .expect("read-only role should narrow test child");
    }
    let source = thread_spawn_source(
        parent.session.thread_id,
        &parent.session_source,
        next_thread_spawn_depth(&parent.session_source),
        role_name,
        Some(task_name.to_string()),
    )
    .expect("child source");
    control
        .spawn_agent_with_metadata(
            config,
            text_input("hello child"),
            Some(source),
            SpawnAgentOptions {
                parent_thread_id: Some(parent.session.thread_id),
                ..Default::default()
            },
        )
        .await
        .expect("spawn_agent should succeed")
}

async fn check_v2_agent_reload(route: V2ReloadRoute) {
    let role_read_only = matches!(
        route,
        V2ReloadRoute::ReadOnlySender | V2ReloadRoute::ReadOnlyNestedParent
    );
    let role_name = role_read_only.then_some("explorer");
    let (home, mut config) = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    let _ = config.features.enable(Feature::Sqlite);
    config.model = Some("gpt-5.6-sol".to_string());
    config.multi_agent_v2.max_concurrent_threads_per_session = 3;
    config.permissions.allow_login_shell = true;
    config
        .permissions
        .set_permission_profile(if role_read_only {
            PermissionProfile::workspace_write()
        } else {
            PermissionProfile::read_only()
        })
        .expect("parent profile");
    if role_read_only {
        config.rencrow_tool_allowlist = Some(vec![
            "exec_command".to_string(),
            "apply_patch".to_string(),
            "view_image".to_string(),
        ]);
        let role_path = home.path().join("read-only-explorer.toml");
        tokio::fs::write(
            &role_path,
            r#"rencrow_tool_allowlist = ["exec_command", "view_image"]
rencrow_read_only = true
"#,
        )
        .await
        .expect("write read-only role config");
        config.agent_roles.insert(
            "explorer".to_string(),
            AgentRoleConfig {
                enabled: None,
                description: Some("read-only test role".to_string()),
                config_file: Some(role_path),
                nickname_candidates: None,
            },
        );
    }
    let harness = AgentControlHarness::new_with_config(home, config).await;
    let client_mcp_extensions =
        ClientMcpExtensions::new([(OPENAI_FORM_EXTENSION_ID.to_string(), serde_json::json!({}))]);
    let root = harness
        .manager
        .start_thread(StartThreadOptions {
            history_mode: Some(ThreadHistoryMode::Paginated),
            client_mcp_extensions: client_mcp_extensions.clone(),
            user_instructions: Some(LoadedUserInstructions {
                instructions: Some(Instructions {
                    text: "global instructions survive parent eviction".to_string(),
                    source: None,
                }),
                warnings: Vec::new(),
            }),
            thread_instructions_provider: Some(Arc::new(TestThreadInstructionsProvider {
                text: "thread instructions survive parent eviction".into(),
                shared: false,
            })),
            ..StartThreadOptions::new(harness.config.clone())
        })
        .await
        .expect("start root thread");
    let control = root.thread.session.services.agent_control.clone();
    let parent_thread = match route {
        V2ReloadRoute::Sender | V2ReloadRoute::ReadOnlySender => root.thread,
        V2ReloadRoute::NestedParent | V2ReloadRoute::ReadOnlyNestedParent => {
            let parent = spawn_v2_reload_test_child(
                &control,
                harness.config.clone(),
                &root.thread,
                "parent",
                None,
            )
            .await;
            harness
                .manager
                .get_thread(parent.thread_id)
                .await
                .expect("nested parent should exist")
        }
    };
    let parent_thread_id = parent_thread.session.thread_id;
    let inherited_instructions = parent_thread.session.inherited_instructions().await;
    assert!(inherited_instructions.user.is_some());
    assert!(inherited_instructions.thread.is_some());
    let mut child_config = harness.config.clone();
    child_config.model = Some("gpt-5.6-luna".to_string());
    let spawned_agent =
        spawn_v2_reload_test_child(&control, child_config, &parent_thread, "worker", role_name)
            .await;
    let agent_path = spawned_agent
        .metadata
        .agent_path
        .clone()
        .expect("agent path");
    let child_thread = harness
        .manager
        .get_thread(spawned_agent.thread_id)
        .await
        .expect("child thread should exist");
    if role_read_only {
        let child_config = child_thread.session.get_config().await;
        assert_eq!(
            child_config.rencrow_tool_allowlist,
            Some(vec!["exec_command".to_string(), "view_image".to_string()])
        );
        assert!(child_config.rencrow_read_only);
        let child_turn = child_thread.session.new_default_turn().await;
        assert_read_only_profile(&child_turn.permission_profile());
    }
    child_thread
        .inject_response_items(vec![assistant_message(
            "child persisted",
            Some(MessagePhase::FinalAnswer),
        )])
        .await
        .expect("child rollout should persist with v2 metadata");
    child_thread
        .shutdown_and_wait()
        .await
        .expect("child thread should shut down");
    let stored_child = child_thread
        .read_thread(
            /*include_archived*/ true, /*include_history*/ false,
        )
        .await
        .expect("child metadata should be readable");
    assert_eq!(stored_child.history_mode, ThreadHistoryMode::Paginated);

    assert!(
        harness
            .manager
            .remove_thread(&spawned_agent.thread_id)
            .await
            .is_some()
    );
    assert_matches!(
        control
            .inspect(parent_thread_id, AgentTarget::Id(spawned_agent.thread_id))
            .await
            .expect("inspect registered unloaded agent"),
        AgentInfo::Unloaded(_)
    );
    // Inspection must not restore the evicted runtime.
    match harness.manager.get_thread(spawned_agent.thread_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(id) => assert_eq!(*id, spawned_agent.thread_id),
            _ => panic!("expected ThreadNotFound, got {err:?}"),
        },
        Ok(_) => panic!("expected thread to be removed"),
    }

    let mut sender_config = harness.config.clone();
    sender_config.model_provider_id = "ollama".to_string();
    sender_config.model_provider = sender_config
        .model_providers
        .get("ollama")
        .cloned()
        .expect("ollama provider should be configured");

    let mut parent_turn = parent_thread.session.new_default_turn().await;
    match route {
        V2ReloadRoute::Sender | V2ReloadRoute::ReadOnlySender => control
            .ensure_v2_agent_loaded(sender_config, spawned_agent.thread_id, /*parent*/ None)
            .await
            .expect("known v2 agent should reload"),
        V2ReloadRoute::NestedParent | V2ReloadRoute::ReadOnlyNestedParent => {
            let environment = parent_turn
                .initial_environments
                .primary()
                .expect("parent environment");
            let mut owner_config = environment.config().clone();
            owner_config.allow_login_shell = false;
            let mut selection = environment.selection();
            selection.config = EnvironmentConfigState::Ready(owner_config);
            parent_thread
                .session
                .update_settings(SessionSettingsUpdate {
                    environments: Some(TurnEnvironmentSelections::new(
                        parent_turn.config.cwd.clone(),
                        vec![selection],
                    )),
                    ..Default::default()
                })
                .await
                .expect("save parent environments");
            parent_thread.session.mark_interrupted();
            // The fixture has no task runner to finish the turn or consume child results.
            *parent_thread.session.active_turn.lock().await = None;
            let _ = parent_thread
                .session
                .input_queue
                .drain_mailbox_input_items()
                .await;
            harness
                .manager
                .ensure_multi_agent_v2_child_loaded(spawned_agent.thread_id)
                .await
                .expect("known child should reload through its parent");
            parent_turn = parent_thread.session.new_default_turn().await;
            assert!(harness.manager.get_thread(parent_thread_id).await.is_err());
        }
    }
    let reloaded_child = harness
        .manager
        .get_thread(spawned_agent.thread_id)
        .await
        .expect("reloaded child thread should exist");
    if role_read_only {
        let reloaded_config = reloaded_child.session.get_config().await;
        assert_eq!(
            reloaded_config.rencrow_tool_allowlist,
            Some(vec!["exec_command".to_string(), "view_image".to_string()])
        );
        assert!(reloaded_config.rencrow_read_only);
        let reloaded_turn = reloaded_child.session.new_default_turn().await;
        assert_read_only_profile(&reloaded_turn.permission_profile());
    }
    let reloaded_instructions = reloaded_child.session.inherited_instructions().await;
    assert_eq!(
        (reloaded_instructions.user, reloaded_instructions.thread),
        (inherited_instructions.user, inherited_instructions.thread),
        "reloading a child must retain both parent snapshots, even if residency evicts the parent",
    );
    if matches!(
        route,
        V2ReloadRoute::NestedParent | V2ReloadRoute::ReadOnlyNestedParent
    ) {
        let reloaded_turn = reloaded_child.session.new_default_turn().await;
        if role_read_only {
            let child_environment = reloaded_turn
                .initial_environments
                .primary()
                .expect("reloaded child environment");
            let parent_environment = parent_turn
                .initial_environments
                .primary()
                .expect("parent environment");
            assert_read_only_profile(child_environment.permission_profile());
            assert_eq!(
                child_environment.selection().environment_id,
                parent_environment.selection().environment_id
            );
            assert_eq!(
                child_environment.selection().cwd,
                parent_environment.selection().cwd
            );
            assert_eq!(
                child_environment.workspace_roots(),
                parent_environment.workspace_roots()
            );
            assert!(
                parent_environment
                    .permission_profile()
                    .file_system_sandbox_policy()
                    .entries
                    .iter()
                    .any(|entry| entry.access
                        == codex_protocol::permissions::FileSystemAccessMode::Write)
            );
            assert_eq!(
                reloaded_child.client_mcp_extensions(),
                client_mcp_extensions
            );
        } else {
            assert_eq!(
                (
                    reloaded_turn.initial_environments.to_selections(),
                    reloaded_turn.permission_profile(),
                    reloaded_child.client_mcp_extensions(),
                ),
                (
                    parent_turn.initial_environments.to_selections(),
                    parent_turn.permission_profile(),
                    client_mcp_extensions,
                ),
            );
        }
        assert!(Arc::ptr_eq(
            &reloaded_child.session.services.exec_policy,
            &parent_thread.session.services.exec_policy,
        ));
    }
    assert_eq!(
        reloaded_child.config_snapshot().await.model,
        "gpt-5.6-luna",
        "residency reload must preserve the worker model instead of inheriting its parent model",
    );
    assert_eq!(
        (
            reloaded_child.config_snapshot().await.model_provider_id,
            reloaded_child
                .session
                .new_default_turn()
                .await
                .provider
                .info()
                .clone(),
        ),
        (
            stored_child.model_provider,
            harness.config.model_provider.clone()
        ),
        "residency reload must preserve the worker provider instead of inheriting its sender's provider",
    );

    let communication = InterAgentCommunication::new(
        AgentPath::root(),
        agent_path,
        Vec::new(),
        "hello after reload".to_string(),
        /*trigger_turn*/ false,
    );
    control
        .send_inter_agent_communication(
            spawned_agent.thread_id,
            communication.clone(),
            AgentCommunicationContext::new(AgentCommunicationKind::Message, ThreadId::new()),
            Default::default(),
        )
        .await
        .expect("send_inter_agent_communication should succeed after reload");
    let expected = (
        spawned_agent.thread_id,
        Op::InterAgentCommunication {
            communication,
            start_options: Default::default(),
        },
    );
    let captured = harness
        .manager
        .captured_ops()
        .into_iter()
        .find(|entry| captured_op_matches(entry, &expected));
    assert!(captured.is_some());
}

#[tokio::test]
async fn resume_agent_from_rollout_does_not_reopen_v2_descendants() {
    let (home, mut config) = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    let _ = config.features.enable(Feature::Sqlite);
    let harness = AgentControlHarness::new_with_config(home, config).await;
    let (parent_thread_id, parent_thread) = harness.start_thread().await;
    let worker_path = AgentPath::root().join("worker").expect("worker path");
    let worker_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello worker"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: Some(worker_path.clone()),
                agent_nickname: None,
                agent_role: Some("worker".to_string()),
            })),
        )
        .await
        .expect("worker spawn should succeed");
    let reviewer_path = worker_path.join("reviewer").expect("reviewer path");
    let reviewer_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello reviewer"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: worker_thread_id,
                depth: 2,
                agent_path: Some(reviewer_path.clone()),
                agent_nickname: None,
                agent_role: Some("reviewer".to_string()),
            })),
        )
        .await
        .expect("reviewer spawn should succeed");
    let sibling_thread_id = harness
        .spawn_anonymous_child(parent_thread_id, SpawnAgentOptions::default())
        .await;

    let worker_thread = harness
        .manager
        .get_thread(worker_thread_id)
        .await
        .expect("worker thread should exist");
    let reviewer_thread = harness
        .manager
        .get_thread(reviewer_thread_id)
        .await
        .expect("reviewer thread should exist");
    let sibling_thread = harness
        .manager
        .get_thread(sibling_thread_id)
        .await
        .expect("sibling thread should exist");
    persist_thread_for_tree_resume(&parent_thread, "parent persisted").await;
    persist_thread_for_tree_resume(&worker_thread, "worker persisted").await;
    persist_thread_for_tree_resume(&reviewer_thread, "reviewer persisted").await;
    persist_thread_for_tree_resume(&sibling_thread, "sibling persisted").await;
    wait_for_live_thread_spawn_children(
        &harness.control,
        parent_thread_id,
        &[worker_thread_id, sibling_thread_id],
    )
    .await;
    wait_for_live_thread_spawn_children(&harness.control, worker_thread_id, &[reviewer_thread_id])
        .await;

    let report = harness
        .manager
        .shutdown_all_threads_bounded(Duration::from_secs(5))
        .await;
    assert_eq!(report.submit_failed, Vec::<ThreadId>::new());
    assert_eq!(report.timed_out, Vec::<ThreadId>::new());

    let resumed_manager = ThreadManager::with_models_provider_home_and_state_for_tests(
        CodexAuth::from_api_key("dummy"),
        harness.config.model_provider.clone(),
        harness.config.codex_home.to_path_buf(),
        std::sync::Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        harness.state_db.clone(),
    );
    let resumed_control = resumed_manager.agent_control();
    let resumed_parent_thread_id = resumed_control
        .resume_agent_from_rollout(
            harness.config.clone(),
            parent_thread_id,
            SessionSource::Exec,
        )
        .await
        .expect("v2 root resume should succeed");
    assert_eq!(resumed_parent_thread_id, parent_thread_id);
    assert_ne!(
        resumed_control.get_status(parent_thread_id).await,
        AgentStatus::NotFound
    );
    assert_thread_not_loaded(&resumed_manager, worker_thread_id).await;
    assert_thread_not_loaded(&resumed_manager, reviewer_thread_id).await;
    assert_thread_not_loaded(&resumed_manager, sibling_thread_id).await;
    resumed_control
        .restore_v2_agent_metadata(&harness.config, parent_thread_id)
        .await;
    for thread_id in [worker_thread_id, sibling_thread_id] {
        assert!(resumed_control.ensure_agent_known(thread_id).is_ok());
    }

    resumed_control
        .close_agent(worker_thread_id)
        .await
        .expect("closing a restored sibling should succeed");

    let closed_worker = resumed_control.ensure_agent_known(worker_thread_id);
    let surviving_sibling = resumed_control.ensure_agent_known(sibling_thread_id);
    assert!(closed_worker.is_err());
    assert!(surviving_sibling.is_ok());
    assert_thread_not_loaded(&resumed_manager, sibling_thread_id).await;
}

struct TestThreadInstructionsProvider {
    text: RwLock<&'static str>,
    shared: bool,
}

impl ThreadInstructionsProvider for TestThreadInstructionsProvider {
    fn share_with_subagents(&self) -> bool {
        self.shared
    }

    fn load_thread_instructions(&self) -> LoadInstructionsFuture<'_> {
        let instructions = Instructions {
            text: self
                .text
                .read()
                .expect("read thread instructions")
                .to_string(),
            source: None,
        };
        Box::pin(async move {
            LoadedUserInstructions {
                instructions: Some(instructions),
                warnings: Vec::new(),
            }
        })
    }
}

#[test_case::test_case(false, false; "snapshot")]
#[test_case::test_case(true, false; "shared")]
#[test_case::test_case(false, true; "unshared_grandchild_without_loaded_parent")]
#[test_case::test_case(true, true; "shared_grandchild_without_loaded_parent")]
#[tokio::test]
async fn cold_resume_with_thread_instructions_preserves_lazy_v2_child_inheritance(
    shared: bool,
    nested: bool,
) {
    let (home, mut config) = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    let _ = config.features.enable(Feature::Sqlite);
    let harness = AgentControlHarness::new_with_config(home, config).await;
    let parent = harness
        .manager
        .start_thread(StartThreadOptions {
            thread_instructions_provider: Some(Arc::new(TestThreadInstructionsProvider {
                text: "initial thread instructions".into(),
                shared,
            })),
            ..StartThreadOptions::new(harness.config.clone())
        })
        .await
        .expect("start parent with thread instructions");
    let parent_thread_id = parent.thread_id;
    let control = &parent.thread.session.services.agent_control;
    let worker_thread_id = spawn_v2_reload_test_child(
        control,
        harness.config.clone(),
        &parent.thread,
        "worker",
        None,
    )
    .await
    .thread_id;
    let worker = harness
        .manager
        .get_thread(worker_thread_id)
        .await
        .expect("worker should be loaded");
    persist_thread_for_tree_resume(&parent.thread, "parent persisted").await;
    persist_thread_for_tree_resume(&worker, "worker persisted").await;
    wait_for_live_thread_spawn_children(control, parent_thread_id, &[worker_thread_id]).await;

    let target_thread_id = if nested {
        let grandchild_id =
            spawn_v2_reload_test_child(control, harness.config.clone(), &worker, "reviewer", None)
                .await
                .thread_id;
        let grandchild = harness
            .manager
            .get_thread(grandchild_id)
            .await
            .expect("grandchild is loaded");
        persist_thread_for_tree_resume(&grandchild, "grandchild persisted").await;
        wait_for_live_thread_spawn_children(control, worker_thread_id, &[grandchild_id]).await;
        grandchild_id
    } else {
        worker_thread_id
    };

    let stored_parent = parent
        .thread
        .read_thread(
            /*include_archived*/ true, /*include_history*/ true,
        )
        .await
        .expect("read parent history");
    let initial_history = InitialHistory::Resumed(ResumedHistory {
        conversation_id: parent_thread_id,
        history: Arc::new(stored_parent.history.expect("parent history").items),
        rollout_path: stored_parent.rollout_path,
    });
    let report = harness
        .manager
        .shutdown_all_threads_bounded(Duration::from_secs(5))
        .await;
    assert_eq!(report.submit_failed, Vec::<ThreadId>::new());
    assert_eq!(report.timed_out, Vec::<ThreadId>::new());

    let resumed_manager = ThreadManager::with_models_provider_home_and_state_for_tests(
        CodexAuth::from_api_key("dummy"),
        harness.config.model_provider.clone(),
        harness.config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        harness.state_db.clone(),
    );
    let provider: Arc<dyn ThreadInstructionsProvider> = Arc::new(TestThreadInstructionsProvider {
        text: "resumed thread instructions".into(),
        shared,
    });
    let resumed_parent = resumed_manager
        .start_thread(StartThreadOptions {
            initial_history,
            session_source: Some(SessionSource::Exec),
            thread_instructions_provider: Some(provider.clone()),
            ..StartThreadOptions::new(harness.config.clone())
        })
        .await
        .expect("cold resume parent with updated thread instructions");
    let thread_instructions = Instructions {
        text: "resumed thread instructions".to_string(),
        source: None,
    };
    assert_eq!(
        resumed_parent
            .thread
            .session
            .inherited_instructions()
            .await
            .thread,
        Some(thread_instructions.clone()),
    );
    assert_thread_not_loaded(&resumed_manager, worker_thread_id).await;

    if nested {
        let turn = resumed_parent.thread.session.new_default_turn().await;
        resumed_parent
            .thread
            .session
            .services
            .agent_control
            .send(crate::SendRequest {
                caller: parent_thread_id,
                target: crate::AgentTarget::Id(target_thread_id),
                resume_config: crate::agent::child_config::build_agent_resume_config(&turn)
                    .expect("capture resume config"),
                input: crate::AgentInput::Message {
                    message: AgentMessage::Plaintext("hello after resume".to_string()),
                    mode: MessageDeliveryMode::QueueOnly,
                },
                start_options: TurnStartOptions {
                    root_turn_id: turn.turn_metadata_state.root_turn_id(),
                    turn_trigger: turn.turn_metadata_state.current_turn_trigger(),
                    cyber_access_program: turn.cyber_access_program,
                    ..Default::default()
                },
            })
            .await
            .expect("message should reload the grandchild");
        assert_thread_not_loaded(&resumed_manager, worker_thread_id).await;
    } else {
        resumed_manager
            .ensure_multi_agent_v2_child_loaded(worker_thread_id)
            .await
            .expect("resume v2 worker on demand");
    }
    let resumed_target = resumed_manager
        .get_thread(target_thread_id)
        .await
        .expect("resumed target should be loaded");
    let inherited = resumed_target.session.inherited_instructions().await;
    let root_provider = resumed_parent
        .thread
        .session
        .inherited_instructions()
        .await
        .thread_provider;
    assert_eq!(
        inherited
            .thread_provider
            .as_ref()
            .map(|inherited| root_provider
                .as_ref()
                .is_some_and(|root| Arc::ptr_eq(inherited, root))),
        shared.then_some(true),
    );
    assert_eq!(
        inherited.thread,
        (!nested || shared).then_some(thread_instructions),
    );
}

#[test_case::test_case(false; "snapshot_is_not_shared")]
#[test_case::test_case(true; "shared_provider_survives")]
#[tokio::test]
async fn v2_sibling_reload_preserves_shared_instructions_after_root_unloads(shared: bool) {
    let (home, mut config) = test_config().await;
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("enable multi-agent v2");
    config
        .features
        .enable(Feature::Sqlite)
        .expect("enable SQLite");
    let harness = AgentControlHarness::new_with_config(home, config).await;
    let provider = Arc::new(TestThreadInstructionsProvider {
        text: "initial thread instructions".into(),
        shared,
    });
    let root = harness
        .manager
        .start_thread(StartThreadOptions {
            thread_instructions_provider: Some(provider.clone()),
            ..StartThreadOptions::new(harness.config.clone())
        })
        .await
        .expect("start root");
    let expected_provider = root
        .thread
        .session
        .inherited_instructions()
        .await
        .thread_provider;
    let control = &root.thread.session.services.agent_control;
    let sender_id = spawn_v2_reload_test_child(
        control,
        harness.config.clone(),
        &root.thread,
        "sender",
        None,
    )
    .await
    .thread_id;
    let target_id = spawn_v2_reload_test_child(
        control,
        harness.config.clone(),
        &root.thread,
        "target",
        None,
    )
    .await
    .thread_id;
    let sender = harness
        .manager
        .get_thread(sender_id)
        .await
        .expect("loaded sender");
    let target = harness
        .manager
        .get_thread(target_id)
        .await
        .expect("loaded target");
    persist_thread_for_tree_resume(&root.thread, "root persisted").await;
    persist_thread_for_tree_resume(&sender, "sender persisted").await;
    persist_thread_for_tree_resume(&target, "target persisted").await;
    target.shutdown_and_wait().await.expect("shut down target");
    assert!(harness.manager.remove_thread(&target_id).await.is_some());
    assert!(
        harness
            .manager
            .remove_thread(&root.thread_id)
            .await
            .is_some()
    );
    assert_thread_not_loaded(&harness.manager, root.thread_id).await;
    drop(root);
    drop(target);

    *provider.text.write().expect("update thread instructions") =
        "updated while target was unloaded";
    let sender_turn = sender.session.new_default_turn().await;
    sender
        .session
        .services
        .agent_control
        .send(crate::SendRequest {
            caller: sender_id,
            target: crate::AgentTarget::Id(target_id),
            resume_config: crate::agent::child_config::build_agent_resume_config(&sender_turn)
                .expect("capture resume config"),
            input: crate::AgentInput::Message {
                message: AgentMessage::Plaintext("wake the sibling".to_string()),
                mode: MessageDeliveryMode::QueueOnly,
            },
            start_options: TurnStartOptions {
                root_turn_id: sender_turn.turn_metadata_state.root_turn_id(),
                turn_trigger: sender_turn.turn_metadata_state.current_turn_trigger(),
                cyber_access_program: sender_turn.cyber_access_program,
                ..Default::default()
            },
        })
        .await
        .expect("reload target from its sibling");
    let resumed = harness
        .manager
        .get_thread(target_id)
        .await
        .expect("reloaded target");
    let inherited = resumed.session.inherited_instructions().await;
    assert_eq!(
        inherited
            .thread_provider
            .as_ref()
            .map(|provider| expected_provider
                .as_ref()
                .is_some_and(|root| Arc::ptr_eq(provider, root))),
        shared.then_some(true)
    );
    assert_eq!(
        inherited.thread.map(|instructions| instructions.text),
        shared.then(|| "updated while target was unloaded".to_string())
    );

    *provider.text.write().expect("update thread instructions") =
        "updated after target was reloaded";
    resumed
        .session
        .capture_step_context(
            resumed.session.new_default_turn().await,
            &CancellationToken::new(),
        )
        .await
        .expect("capture next request");
    assert_eq!(
        resumed
            .session
            .inherited_instructions()
            .await
            .thread
            .map(|instructions| instructions.text),
        shared.then(|| "updated after target was reloaded".to_string())
    );
}

#[tokio::test]
async fn resumed_root_reuses_or_freezes_surviving_shared_instructions() {
    let harness = AgentControlHarness::new().await;
    let id = ThreadId::new();
    let original = Arc::new(TestThreadInstructionsProvider {
        text: "shared snapshot".into(),
        shared: true,
    });
    let shared = harness
        .manager
        .agent_control()
        .root_thread_instructions_provider(id, Some(original.clone()))
        .expect("shared provider");
    let snapshot = shared.load_thread_instructions().await;
    let reused = harness
        .manager
        .agent_control()
        .root_thread_instructions_provider(id, /*provider*/ None)
        .expect("reuse the live tree's provider");
    assert!(Arc::ptr_eq(&shared, &reused));

    let private = Arc::new(TestThreadInstructionsProvider {
        text: "private replacement".into(),
        shared: false,
    });
    let root_only = harness
        .manager
        .agent_control()
        .root_thread_instructions_provider(id, Some(private.clone()))
        .expect("private root provider");
    *original.text.write().expect("update old provider") = "stale shared update";
    assert_eq!(shared.load_thread_instructions().await, snapshot);
    assert_eq!(
        root_only.load_thread_instructions().await,
        private.load_thread_instructions().await
    );
}

#[tokio::test]
async fn spawn_agent_creates_thread_and_sends_prompt() {
    let harness = AgentControlHarness::new().await;
    let thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("spawned"),
            /*session_source*/ None,
        )
        .await
        .expect("spawn_agent should succeed");
    let thread = harness
        .manager
        .get_thread(thread_id)
        .await
        .expect("thread should be registered");
    wait_for_recorded_user_message(thread.as_ref(), "spawned").await;
}

#[tokio::test]
async fn ephemeral_spawn_does_not_persist_agent_graph_edge() {
    let (home, mut config) = test_config().await;
    config.ephemeral = true;
    let harness = AgentControlHarness::new_with_config(home, config).await;
    let (parent_thread_id, _parent_thread) = harness.start_thread().await;
    let child_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("spawned"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            })),
        )
        .await
        .expect("ephemeral agent spawn should succeed");

    let persisted_children = harness
        .state_db
        .as_ref()
        .expect("manager should retain state db")
        .list_thread_spawn_children(parent_thread_id)
        .await
        .expect("persisted child list should load");
    assert_eq!(persisted_children, Vec::<ThreadId>::new());
    assert!(
        harness.manager.get_thread(child_thread_id).await.is_ok(),
        "ephemeral child should remain live"
    );
}

#[tokio::test]
async fn spawn_agent_fork_from_paginated_parent_uses_model_context_prefix() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, parent_thread) = harness.start_paginated_thread().await;
    parent_thread
        .inject_response_items(vec![user_message("paginated parent context")])
        .await
        .expect("inject paginated parent context");
    let turn_context = parent_thread.session.new_default_turn().await;
    let parent_spawn_call_id = "spawn-call-paginated".to_string();
    parent_thread
        .session
        .record_conversation_items(
            turn_context.as_ref(),
            turn_context.model_info(),
            &[spawn_agent_call(&parent_spawn_call_id)],
        )
        .await;
    parent_thread
        .session
        .persist_rollout_items(&[
            rollout_response_item(ResponseItem::Message {
                id: None,
                role: "developer".to_string(),
                content: vec![ContentItem::InputText {
                    text: "id-less inherited context".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }),
            RolloutItem::EventMsg(EventMsg::ItemCompleted(ItemCompletedEvent {
                thread_id: parent_thread_id,
                turn_id: "parent-turn".to_string(),
                item: TurnItem::UserMessage(UserMessageItem {
                    id: "parent-user".to_string(),
                    client_id: None,
                    content: Vec::new(),
                }),
                started_at_ms: Some(0),
                completed_at_ms: 1,
            })),
            RolloutItem::EventMsg(EventMsg::ThreadSettingsApplied(
                ThreadSettingsAppliedEvent {
                    thread_id: Some(parent_thread_id),
                    thread_settings: ThreadSettingsSnapshot {
                        disabled_plugin_ids: Vec::new(),
                        model: "parent-only-model".to_string(),
                        model_provider_id: "parent-only-provider".to_string(),
                        service_tier: None,
                        approval_policy: AskForApproval::Never,
                        approvals_reviewer: ApprovalsReviewer::User,
                        permission_profile: PermissionProfile::workspace_write(),
                        active_permission_profile: None,
                        cwd: harness.config.cwd.clone(),
                        runtime_workspace_roots: None,
                        reasoning_effort: None,
                        reasoning_summary: None,
                        personality: None,
                        collaboration_mode: CollaborationMode {
                            mode: ModeKind::Default,
                            settings: Settings {
                                model: "parent-only-model".to_string(),
                                reasoning_effort: None,
                                developer_instructions: None,
                            },
                        },
                    },
                },
            )),
        ])
        .await;

    let child_thread_id = harness
        .spawn_anonymous_child(
            parent_thread_id,
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some(parent_spawn_call_id),
                fork_mode: Some(SpawnAgentForkMode::FullHistory),
                ..Default::default()
            },
        )
        .await;
    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should be registered");
    assert!(
        history_contains_text(
            child_thread.session.clone_history().await.raw_items(),
            "paginated parent context",
        ),
        "bounded parent context should remain model-visible to the child"
    );
    child_thread.ensure_rollout_materialized().await;
    child_thread
        .flush_rollout()
        .await
        .expect("child rollout should flush");
    let rollout_path = child_thread
        .rollout_path()
        .expect("child rollout should exist");
    let lines = std::fs::read_to_string(&rollout_path)
        .expect("read child rollout")
        .lines()
        .map(|line| codex_rollout::parse_rollout_line(line).expect("parse rollout line"))
        .collect::<Vec<_>>();
    let RolloutItem::SessionMeta(meta_line) = &lines[0].item else {
        panic!("child rollout should start with session metadata");
    };
    assert_eq!(meta_line.meta.history_mode, ThreadHistoryMode::Paginated);
    assert_eq!(meta_line.meta.parent_thread_id, Some(parent_thread_id));
    assert_eq!(meta_line.meta.forked_from_id, Some(parent_thread_id));
    let prefix_end = usize::try_from(
        meta_line
            .meta
            .subagent_history_start_ordinal
            .expect("paginated child should mark its local history boundary"),
    )
    .expect("history boundary should fit in usize");
    let copied_prefix = &lines[1..prefix_end];
    let copied_idless_context = copied_prefix
        .iter()
        .find_map(|line| match &line.item {
            RolloutItem::ResponseItem(response_item)
                if serde_json::to_string(&response_item.item)
                    .expect("serialize response item")
                    .contains("id-less inherited context") =>
            {
                Some(response_item)
            }
            _ => None,
        })
        .expect("copied prefix should contain inherited response item");
    assert!(
        copied_idless_context.id().is_some_and(|id| !id.is_empty()),
        "copied model context should receive response item ids before persistence"
    );
    let copied_parent_context_count = lines
        .iter()
        .filter(|line| {
            serde_json::to_string(&line.item)
                .expect("serialize rollout item")
                .contains("paginated parent context")
        })
        .count();
    assert_eq!(
        copied_parent_context_count, 1,
        "copied model context should be persisted once"
    );
    assert!(
        !copied_prefix.iter().any(|line| {
            matches!(
                &line.item,
                RolloutItem::EventMsg(
                    EventMsg::ItemCompleted(_) | EventMsg::ThreadSettingsApplied(_)
                )
            )
        }),
        "copied non-structural presentation and metadata records should not enter the child rollout"
    );

    let _ = harness
        .control
        .shutdown_live_agent(child_thread_id)
        .await
        .expect("child shutdown should submit");
    let _ = parent_thread
        .submit(Op::Shutdown {})
        .await
        .expect("parent shutdown should submit");
}

#[tokio::test]
async fn spawn_agent_without_fork_from_paginated_parent_stays_fresh_and_paginated() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, parent_thread) = harness.start_paginated_thread().await;
    parent_thread
        .inject_response_items(vec![user_message("parent-only context")])
        .await
        .expect("inject parent-only context");

    let child_thread_id = harness
        .spawn_anonymous_child(
            parent_thread_id,
            SpawnAgentOptions {
                parent_thread_id: Some(parent_thread_id),
                ..Default::default()
            },
        )
        .await;
    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should be registered");
    assert!(
        !history_contains_text(
            child_thread.session.clone_history().await.raw_items(),
            "parent-only context",
        ),
        "fork_turns=none should not copy parent context"
    );
    child_thread.ensure_rollout_materialized().await;
    child_thread
        .flush_rollout()
        .await
        .expect("child rollout should flush");
    let meta = codex_rollout::read_session_meta_line(
        &child_thread
            .rollout_path()
            .expect("child rollout should exist"),
    )
    .await
    .expect("read child session metadata");
    assert_eq!(meta.meta.history_mode, ThreadHistoryMode::Paginated);
    assert_eq!(meta.meta.subagent_history_start_ordinal, None);

    let _ = harness
        .control
        .shutdown_live_agent(child_thread_id)
        .await
        .expect("child shutdown should submit");
    let _ = parent_thread
        .submit(Op::Shutdown {})
        .await
        .expect("parent shutdown should submit");
}

#[test_case::test_case(true; "thread context enabled")]
#[test_case::test_case(false; "thread context disabled")]
#[tokio::test]
async fn spawn_agent_fork_drops_inherited_token_usage_state(thread_context_enabled: bool) {
    let mut harness = AgentControlHarness::new().await;
    let _ = harness.config.features.disable(Feature::MultiAgentV2);
    harness
        .config
        .features
        .set_enabled(Feature::GuardianThreadContext, thread_context_enabled)
        .expect("test context mode");
    let (parent_thread_id, parent_thread) = harness.start_paginated_thread().await;
    let parent_usage = TokenUsage {
        total_tokens: 120,
        ..TokenUsage::default()
    };
    let parent_record = TokenUsageRecord {
        thread_id: parent_thread_id,
        turn_id: "parent-turn".to_string(),
        session_id: parent_thread.session.session_id(),
        root_turn_id: "parent-turn".to_string(),
        response_id: "parent-response".to_string(),
        usage: parent_usage.clone(),
        turn_token_usage: parent_usage.clone(),
        thread_token_usage: parent_usage,
    };
    let parent_spawn_call_id = "spawn-call-token-usage".to_string();
    parent_thread
        .session
        .persist_rollout_items(&[
            RolloutItem::Compacted(CompactedItem {
                message: String::new(),
                replacement_history: Some(vec![user_message("compacted parent context").into()]),
                retained_context: None,
                guardian_history: None,
                mcp_resource_origins: None,
                window_number: None,
                first_window_id: None,
                previous_window_id: None,
                window_id: None,
                compaction_response_id: None,
                latest_token_usage_record: Some(parent_record.clone()),
            }),
            RolloutItem::TokenUsageRecord(parent_record),
            rollout_response_item(spawn_agent_call(&parent_spawn_call_id)),
        ])
        .await;

    let child_thread_id = harness
        .spawn_anonymous_child(
            parent_thread_id,
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some(parent_spawn_call_id),
                fork_mode: Some(SpawnAgentForkMode::FullHistory),
                ..Default::default()
            },
        )
        .await;
    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should be registered");

    let child_usage = TokenUsage {
        total_tokens: 80,
        ..TokenUsage::default()
    };
    assert!(
        !child_thread
            .session
            .clone_history()
            .await
            .retained_context()
            .user_messages_complete(),
        "V1 forks lack complete retained authorization in both context modes"
    );
    let turn_context = child_thread.session.new_default_turn().await;
    child_thread
        .session
        .record_observed_response_completed(
            turn_context.as_ref(),
            "child-response",
            Some(&child_usage),
            /*usage_metadata*/ None,
        )
        .await;
    child_thread
        .flush_rollout()
        .await
        .expect("child rollout should flush");
    let rollout_path = child_thread
        .rollout_path()
        .expect("child rollout should exist");
    let lines = std::fs::read_to_string(&rollout_path)
        .expect("read child rollout")
        .lines()
        .map(|line| codex_rollout::parse_rollout_line(line).expect("parse rollout line"))
        .collect::<Vec<_>>();
    assert!(
        !lines.iter().any(|line| {
            matches!(
                &line.item,
                RolloutItem::TokenUsageRecord(record) if record.thread_id == parent_thread_id
            )
        }),
        "child rollout should not inherit parent token usage records"
    );
    assert!(
        lines.iter().all(|line| {
            !matches!(
                &line.item,
                RolloutItem::Compacted(compacted)
                    if compacted.latest_token_usage_record.is_some()
            )
        }),
        "child rollout should not inherit parent token usage checkpoints"
    );
    let child_record = lines.iter().rev().find_map(|line| match &line.item {
        RolloutItem::TokenUsageRecord(record) => Some(record),
        _ => None,
    });
    assert_eq!(
        child_record,
        Some(&TokenUsageRecord {
            thread_id: child_thread_id,
            turn_id: turn_context.sub_id.clone(),
            session_id: child_thread.session.session_id(),
            root_turn_id: turn_context.sub_id.clone(),
            response_id: "child-response".to_string(),
            usage: child_usage.clone(),
            turn_token_usage: child_usage.clone(),
            thread_token_usage: child_usage,
        })
    );
}

#[tokio::test]
async fn spawn_agent_numeric_fork_from_compacted_paginated_parent_clamps_to_provable_turns() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, parent_thread) = harness.start_paginated_thread().await;
    let parent_spawn_call_id = "spawn-call-paginated-numeric".to_string();
    parent_thread
        .session
        .persist_rollout_items(&[
            RolloutItem::Compacted(CompactedItem {
                message: String::new(),
                replacement_history: Some(vec![
                    ResponseItem::Message {
                        id: None,
                        role: "user".to_string(),
                        content: vec![ContentItem::InputText {
                            text: "compacted summary".to_string(),
                        }],
                        phase: None,
                        internal_chat_message_metadata_passthrough: None,
                    }
                    .into(),
                ]),
                retained_context: None,
                guardian_history: None,
                mcp_resource_origins: None,
                window_number: None,
                first_window_id: None,
                previous_window_id: None,
                window_id: None,
                compaction_response_id: None,
                latest_token_usage_record: None,
            }),
            rollout_response_item(ResponseItem::Message {
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputText {
                    text: "recent parent turn".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }),
            rollout_response_item(spawn_agent_call(&parent_spawn_call_id)),
        ])
        .await;

    let clamped_child_thread_id = harness
        .spawn_anonymous_child(
            parent_thread_id,
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some(parent_spawn_call_id),
                fork_mode: Some(SpawnAgentForkMode::LastNTurns(2)),
                ..Default::default()
            },
        )
        .await;
    let clamped_child_thread = harness
        .manager
        .get_thread(clamped_child_thread_id)
        .await
        .expect("clamped child thread should be registered");
    let clamped_history = clamped_child_thread.session.clone_history().await;
    assert!(
        history_contains_text(clamped_history.raw_items(), "recent parent turn"),
        "clamped numeric fork should keep the provable recent turn"
    );
    assert!(
        !history_contains_text(clamped_history.raw_items(), "compacted summary"),
        "clamped numeric fork should not expand into compacted parent context"
    );

    let _ = harness
        .control
        .shutdown_live_agent(clamped_child_thread_id)
        .await
        .expect("clamped child shutdown should submit");
    let _ = parent_thread
        .submit(Op::Shutdown {})
        .await
        .expect("parent shutdown should submit");
}

#[tokio::test]
async fn spawn_agent_can_fork_parent_thread_history_with_sanitized_items() {
    let managed_fragment = "<managed_developer_instructions>\nParent developer instructions.\n</managed_developer_instructions>";
    let persistent_fragment =
        "<persistent_mode>\nParent developer instructions.\n</persistent_mode>";
    let harness = AgentControlHarness::new().await;
    let mut parent_config = harness.config.clone();
    let _ = parent_config.features.enable(Feature::MultiAgentV2);
    let _ = parent_config
        .features
        .enable(Feature::GuardianThreadContext);
    parent_config.developer_instructions = Some("Parent developer instructions.".to_string());
    parent_config.multi_agent_v2.root_agent_usage_hint_text =
        Some("Parent root guidance.".to_string());
    parent_config.multi_agent_v2.subagent_usage_hint_text =
        Some("Parent subagent guidance.".to_string());
    let mut child_config = harness.config.clone();
    let _ = child_config.features.enable(Feature::MultiAgentV2);
    let _ = child_config.features.enable(Feature::GuardianThreadContext);
    child_config.developer_instructions = Some("Child developer instructions.".to_string());
    child_config.multi_agent_v2.subagent_developer_instructions =
        Some("Child developer instructions.".to_string());
    child_config.multi_agent_v2.root_agent_usage_hint_text =
        Some("Child root guidance.".to_string());
    child_config.multi_agent_v2.subagent_usage_hint_text =
        Some("Child subagent guidance.".to_string());
    let new_thread = harness
        .manager
        .start_thread(StartThreadOptions::new(parent_config.clone()))
        .await
        .expect("start parent thread");
    let parent_thread_id = new_thread.thread_id;
    let parent_thread = new_thread.thread;
    parent_thread
        .session
        .inject_no_new_turn(
            vec![user_message("parent seed context")],
            /*current_turn_context*/ None,
        )
        .await;
    let expected_parent_seed = parent_thread
        .session
        .clone_history()
        .await
        .raw_items()
        .next()
        .cloned()
        .expect("parent seed should be recorded");
    let turn_context = parent_thread.session.new_default_turn().await;
    let parent_spawn_call_id = "spawn-call-history".to_string();
    let trigger_message = InterAgentCommunication::new(
        AgentPath::root(),
        AgentPath::try_from("/root/worker").expect("agent path"),
        Vec::new(),
        "parent trigger message".to_string(),
        /*trigger_turn*/ true,
    );
    let standalone_output = ResponseItem::FunctionCallOutput {
        id: None,
        call_id: None,
        name: Some("notifications".to_string()),
        namespace: Some("slack".to_string()),
        output: FunctionCallOutputPayload::from_text("parent notification".to_string()),
        internal_chat_message_metadata_passthrough: None,
    };
    parent_thread
        .session
        .record_conversation_items(
            turn_context.as_ref(), turn_context.model_info(),
            &[
                ResponseItem::Message {
                    id: None,
                    role: "developer".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "Parent root guidance.".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    id: None,
                    role: "developer".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "Parent subagent guidance.".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    id: None,
                    role: "developer".to_string(),
                    content: vec![
                        ContentItem::InputText {
                            text: "Developer context before.\nParent developer instructions.\nDeveloper context after."
                                .to_string(),
                        },
                        ContentItem::InputText {
                            text: "<multi_agent_mode>Proactive multi-agent delegation is active.</multi_agent_mode>"
                                .to_string(),
                        },
                        ContentItem::InputText {
                            text: "Preserved developer context.".to_string(),
                        },
                        ContentItem::InputText {
                            text: managed_fragment.to_string(),
                        },
                        ContentItem::InputText {
                            text: persistent_fragment.to_string(),
                        },
                    ],
                    phase: None,
                    internal_chat_message_metadata_passthrough: Some(
                        InternalChatMessageMetadataPassthrough {
                            content_item_kinds: Some(vec![
                                ContentItemKind("generic.developer_instructions".to_string()),
                                ContentItemKind("multi_agent.mode_instructions".to_string()),
                                ContentItemKind("generic.developer_policy".to_string()),
                                ContentItemKind("managed_config.developer_instructions".to_string()),
                                ContentItemKind("persistent_mode.instructions".to_string()),
                            ]),
                            ..Default::default()
                        },
                    ),
                },
                assistant_message("parent commentary", Some(MessagePhase::Commentary)),
                assistant_message("parent final answer", Some(MessagePhase::FinalAnswer)),
                standalone_output,
                assistant_message("parent unknown phase", /*phase*/ None),
                ResponseItem::Reasoning {
                    id: Some(ResponseItemId::with_suffix("rs", "parent-reasoning")),
                    summary: Vec::new(),
                    content: None,
                    encrypted_content: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                trigger_message.to_response_input_item().into(),
                spawn_agent_call(&parent_spawn_call_id),
            ],
        )
        .await;
    let expected_standalone_output = parent_thread
        .session
        .clone_history()
        .await
        .raw_items()
        .find(|item| matches!(item, ResponseItem::FunctionCallOutput { call_id: None, .. }))
        .cloned()
        .expect("standalone output should be recorded");
    let parent_reference_context_item = turn_context.to_turn_context_item();
    parent_thread
        .session
        .persist_rollout_items(&[RolloutItem::TurnContext(
            parent_reference_context_item.clone(),
        )])
        .await;
    parent_thread
        .session
        .ensure_rollout_materialized(PersistContext::Standard)
        .await;
    parent_thread
        .session
        .flush_rollout()
        .await
        .expect("parent rollout should flush");
    let child_thread_id = harness
        .control
        .spawn_agent_with_metadata(
            child_config,
            text_input("child task"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            })),
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some(parent_spawn_call_id.clone()),
                fork_mode: Some(SpawnAgentForkMode::FullHistory),
                ..Default::default()
            },
        )
        .await
        .expect("forked spawn should succeed")
        .thread_id;

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should be registered");
    assert_ne!(child_thread_id, parent_thread_id);
    assert_eq!(
        child_thread.config_snapshot().await.history_mode,
        ThreadHistoryMode::Legacy
    );
    let history = child_thread.session.clone_history().await;
    let history_items = history.raw_items().cloned().collect::<Vec<_>>();
    let assistant_position = |history: &crate::context_manager::ContextManager| {
        history.annotated_items().iter().find(|item| {
            matches!(&item.item, ResponseItem::Message { role, phase: Some(MessagePhase::FinalAnswer), .. } if role == "assistant")
        }).expect("recorded final answer").metadata.as_ref().and_then(|metadata| metadata.user_input_order)
    };
    assert!(assistant_position(&parent_thread.session.clone_history().await).is_some());
    assert_eq!(assistant_position(&history), None);
    let expected_final_answer = parent_thread
        .session
        .clone_history()
        .await
        .raw_items()
        .find(|item| {
            matches!(
                item,
                ResponseItem::Message {
                    role,
                    phase: Some(MessagePhase::FinalAnswer),
                    ..
                } if role == "assistant"
            )
        })
        .cloned()
        .expect("parent final answer should be recorded");
    let mut expected_developer_message = ResponseItem::Message {
        id: None,
        role: "developer".to_string(),
        content: vec![
            ContentItem::InputText {
                text: "Developer context before.\nChild developer instructions.\nDeveloper context after."
                    .to_string(),
            },
            ContentItem::InputText {
                text: "Preserved developer context.".to_string(),
            },
            ContentItem::InputText {
                text: managed_fragment.to_string(),
            },
            ContentItem::InputText {
                text: persistent_fragment.to_string(),
            },
        ],
        phase: None,
        internal_chat_message_metadata_passthrough: Some(
            InternalChatMessageMetadataPassthrough {
                content_item_kinds: Some(vec![
                    ContentItemKind("generic.developer_instructions".to_string()),
                    ContentItemKind("generic.developer_policy".to_string()),
                    ContentItemKind("managed_config.developer_instructions".to_string()),
                    ContentItemKind("persistent_mode.instructions".to_string()),
                ]),
                ..Default::default()
            },
        ),
    };
    expected_developer_message.set_turn_id_if_missing(&turn_context.sub_id);
    expected_developer_message.set_create_time_if_missing(
        history_items[1]
            .executed_tool_call_metadata()
            .and_then(|metadata| metadata.create_time.clone())
            .expect("recorded developer message should have a creation timestamp"),
    );
    let expected_history = [
        expected_parent_seed,
        expected_developer_message,
        expected_final_answer,
        expected_standalone_output,
        ContextualUserFragment::into(MultiAgentRoleInstructions::Configured(
            "Child subagent guidance.".to_string(),
        )),
    ];
    assert_eq!(
        strip_response_item_ids(&history_items),
        strip_response_item_ids(&expected_history),
        "full-history forked child history should replace parent usage hints with the child subagent hint while filtering non-final assistant/tool chatter"
    );
    assert_eq!(
        serde_json::to_value(child_thread.session.reference_context_item().await)
            .expect("serialize child reference context item"),
        serde_json::to_value(Some(parent_reference_context_item))
            .expect("serialize expected reference context item"),
        "full-history forked child should preserve the parent diff baseline"
    );

    let mut no_hint_child_config = harness.config.clone();
    let _ = no_hint_child_config.features.enable(Feature::MultiAgentV2);
    no_hint_child_config.developer_instructions = Some(String::new());
    no_hint_child_config
        .multi_agent_v2
        .subagent_developer_instructions = Some(String::new());
    no_hint_child_config.multi_agent_v2.subagent_usage_hint_text = Some(String::new());
    let no_hint_child_thread_id = harness
        .control
        .spawn_agent_with_metadata(
            no_hint_child_config,
            text_input("child task without hints"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            })),
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some(parent_spawn_call_id.clone()),
                fork_mode: Some(SpawnAgentForkMode::FullHistory),
                ..Default::default()
            },
        )
        .await
        .expect("forked spawn should honor an empty subagent usage hint")
        .thread_id;
    let no_hint_child_thread = harness
        .manager
        .get_thread(no_hint_child_thread_id)
        .await
        .expect("no-hint child thread should be registered");
    let no_hint_history = no_hint_child_thread.session.clone_history().await;
    assert!(
        !history_contains_text(no_hint_history.raw_items(), "Child subagent guidance.")
            && !history_contains_text(
                no_hint_history.raw_items(),
                "You are an agent in a team of agents"
            ),
        "full-history forked child should not add configured or bundled subagent guidance"
    );
    assert!(
        !history_contains_text(
            no_hint_history.raw_items(),
            "Developer context before.\nParent developer instructions."
        ),
        "empty child developer instructions should remove parent developer instructions"
    );
    assert!(
        history_contains_text(no_hint_history.raw_items(), managed_fragment)
            && history_contains_text(no_hint_history.raw_items(), persistent_fragment),
        "clearing child instructions must preserve overlapping managed and persistent instructions"
    );
    assert!(
        history_contains_text(
            no_hint_history.raw_items(),
            "Developer context before.\n\nDeveloper context after."
        ),
        "empty child developer instructions should preserve surrounding developer context"
    );
    assert!(
        history_contains_text(no_hint_history.raw_items(), "Preserved developer context."),
        "empty child developer instructions should preserve unrelated developer fragments"
    );

    wait_for_recorded_user_message(child_thread.as_ref(), "child task").await;

    let _ = harness
        .control
        .shutdown_live_agent(child_thread_id)
        .await
        .expect("child shutdown should submit");
    let _ = harness
        .control
        .shutdown_live_agent(no_hint_child_thread_id)
        .await
        .expect("no-hint child shutdown should submit");
    let _ = parent_thread
        .submit(Op::Shutdown {})
        .await
        .expect("parent shutdown should submit");
}

#[test_case::test_case(true; "thread context enabled")]
#[test_case::test_case(false; "thread context disabled")]
#[tokio::test]
async fn spawn_agent_fork_strips_parent_usage_hints_from_compacted_history(
    thread_context_enabled: bool,
) {
    let harness = AgentControlHarness::new().await;
    let mut parent_config = harness.config.clone();
    parent_config
        .features
        .set_enabled(Feature::GuardianThreadContext, thread_context_enabled)
        .expect("test context mode");
    let _ = parent_config.features.enable(Feature::MultiAgentV2);
    parent_config.developer_instructions = Some("Parent developer instructions.".to_string());
    parent_config.multi_agent_v2.root_agent_usage_hint_text =
        Some("Parent root guidance.".to_string());
    parent_config.multi_agent_v2.subagent_usage_hint_text =
        Some("Parent subagent guidance.".to_string());
    let mut child_config = harness.config.clone();
    child_config
        .features
        .set_enabled(Feature::GuardianThreadContext, thread_context_enabled)
        .expect("test context mode");
    let _ = child_config.features.enable(Feature::MultiAgentV2);
    child_config.developer_instructions = Some("Child developer instructions.".to_string());
    child_config.multi_agent_v2.subagent_developer_instructions =
        Some("Child developer instructions.".to_string());
    child_config.multi_agent_v2.root_agent_usage_hint_text =
        Some("Child root guidance.".to_string());
    child_config.multi_agent_v2.subagent_usage_hint_text =
        Some("Child subagent guidance.".to_string());
    let new_thread = harness
        .manager
        .start_thread(StartThreadOptions::new(parent_config))
        .await
        .expect("start parent thread");
    let parent_thread_id = new_thread.thread_id;
    let parent_thread = new_thread.thread;
    let turn_context = parent_thread.session.new_default_turn().await;
    let parent_spawn_call_id = "spawn-call-compacted-usage-hints".to_string();
    let catalog_role = |base: &str| MultiAgentRoleInstructions::Composed {
        base: base.to_string(),
        marked: true,
        omit_update_plan_instructions: false,
        max_concurrency: 2,
        wait_agent_enabled: false,
        expose_model_overrides: false,
    };
    let parent_task = InterAgentCommunication::new(
        AgentPath::root(),
        AgentPath::root().join("worker").expect("valid worker path"),
        Vec::new(),
        "compacted parent delegated task".to_string(),
        /*trigger_turn*/ true,
    );
    let replacement_history = vec![
        ContextualUserFragment::into(crate::context::GuardianApprovedAction::new("parent-private-release".to_owned())),
        ResponseItem::Message {
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: "compacted parent summary".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        },
        ContextualUserFragment::into(catalog_role("Catalog parent root guidance.")),
        parent_task.to_model_input_item(),
        ResponseItem::Message {
            id: None,
            role: "developer".to_string(),
            content: vec![ContentItem::InputText {
                text: "Parent root guidance.".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::Message {
            id: None,
            role: "developer".to_string(),
            content: vec![
                ContentItem::InputText {
                    text: "Compacted context before.\nParent developer instructions.\nCompacted context after."
                        .to_string(),
                },
                ContentItem::InputText {
                    text: "<multi_agent_mode>Proactive multi-agent delegation is active.</multi_agent_mode>"
                        .to_string(),
                },
                ContentItem::InputText {
                    text: "Preserved compacted developer context.".to_string(),
                },
            ],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        },
    ];
    let answer_event: codex_history::RetainedContextEvent = serde_json::from_value(serde_json::json!({
        "type": "verified_answer", "turn_id": "parent-answer-turn", "call_id": "parent-answer-call",
        "questions": [{"question": "Parent-local action?", "answer": "Parent only."}]
    })).expect("verified answer fixture");
    let delivery = codex_history::ResponseItemEnvelope {
        item: serde_json::from_value(serde_json::json!({
            "type": "function_call_output", "id": "parent-delivery",
            "name": "send_message_to_thread", "output": "Parent delivery"
        }))
        .unwrap(),
        metadata: Some(codex_history::CodexHarnessMetadata {
            user_input_order: Some(7),
            sender_user_messages: Some(Box::new(codex_history::SenderUserMessages {
                receiver_turn_id: "parent-turn".to_owned(),
                receiver_message_id: "parent-delivery".to_owned(),
                text: "Parent-only sender context".to_owned(),
            })),
            ..Default::default()
        }),
    };
    let mut retained_context = codex_history::RetainedContext::default();
    retained_context.record(&answer_event);
    retained_context.record_sender_user_messages(delivery.metadata.as_ref().unwrap());
    parent_thread
        .session
        .persist_rollout_items(&[
            RolloutItem::Compacted(CompactedItem {
                message: String::new(),
                replacement_history: Some(
                    replacement_history
                        .into_iter()
                        .map(Into::into)
                        .chain([delivery.clone()])
                        .collect(),
                ),
                retained_context: Some(retained_context),
                guardian_history: Some(codex_history::GuardianHistoryCheckpoint(vec![
                    user_message("Parent-local approval must not be inherited."),
                ])),
                mcp_resource_origins: None,
                window_number: None,
                first_window_id: None,
                previous_window_id: None,
                window_id: None,
                compaction_response_id: None,
                latest_token_usage_record: None,
            }),
            RolloutItem::RetainedContext(answer_event),
            RolloutItem::ResponseItem(delivery),
            RolloutItem::TurnContext(turn_context.to_turn_context_item()),
            rollout_response_item(spawn_agent_call(&parent_spawn_call_id)),
        ])
        .await;
    parent_thread
        .session
        .ensure_rollout_materialized(PersistContext::Standard)
        .await;
    parent_thread
        .session
        .flush_rollout()
        .await
        .expect("parent rollout should flush");

    let child_thread_id = harness
        .control
        .spawn_agent_with_metadata(
            child_config,
            text_input("child task"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            })),
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some(parent_spawn_call_id),
                fork_mode: Some(SpawnAgentForkMode::FullHistory),
                multi_agent_v2_usage_hints: Some(ResolvedMultiAgentV2UsageHints {
                    root: None,
                    subagent: Some(catalog_role("Catalog child subagent guidance.")),
                }),
                ..Default::default()
            },
        )
        .await
        .expect("forked spawn should sanitize compacted usage hints")
        .thread_id;

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should be registered");
    let history = child_thread.session.clone_history().await;
    assert!(
        !history_contains_text(
            history.conversation_history_snapshot().review_items(),
            "Parent-local approval must not be inherited.",
        ),
        "a subagent must not inherit its parent review checkpoint",
    );
    assert_eq!(
        history_contains_text(history.raw_items(), "parent-private-release"),
        !thread_context_enabled,
        "only retained mode changes parent approval inheritance",
    );
    let mut inherited_context = codex_history::RetainedContext::default();
    if thread_context_enabled {
        inherited_context.reserve_order();
    } else {
        inherited_context.mark_user_messages_incomplete();
    }
    assert_eq!(history.retained_context(), &inherited_context);
    assert!(
        history_contains_text(history.raw_items(), "compacted parent summary"),
        "forked child history should retain compacted non-hint content"
    );
    assert!(
        !history_contains_text(history.raw_items(), "Catalog parent root guidance."),
        "forked child history should strip the resolved parent hint from compacted replacement history"
    );
    assert!(
        history_contains_text(history.raw_items(), "Catalog child subagent guidance."),
        "full-history forked child should add the resolved child hint after compacted-history sanitization"
    );
    assert!(
        !history
            .raw_items()
            .any(|item| matches!(item, ResponseItem::AgentMessage { .. })),
        "forked child history should not inherit compacted parent agent messages"
    );
    assert!(
        !history_contains_text(history.raw_items(), "Parent root guidance."),
        "forked child history should strip stale parent hints from compacted replacement history"
    );
    assert!(
        !history_contains_text(
            history.raw_items(),
            "Proactive multi-agent delegation is active."
        ),
        "forked child history should strip stale policy fragments from compound compacted messages"
    );
    assert!(
        !history_contains_text(history.raw_items(), "Parent developer instructions."),
        "forked child history should replace parent instructions in compacted replacement history"
    );
    assert!(
        history_contains_text(
            history.raw_items(),
            "Compacted context before.\nChild developer instructions.\nCompacted context after."
        ),
        "forked child history should replace compacted parent instructions without removing surrounding context"
    );
    assert!(
        history_contains_text(
            history.raw_items(),
            "Preserved compacted developer context."
        ),
        "forked child history should preserve unrelated compacted developer fragments"
    );

    let _ = harness
        .control
        .shutdown_live_agent(child_thread_id)
        .await
        .expect("child shutdown should submit");
    let _ = parent_thread
        .submit(Op::Shutdown {})
        .await
        .expect("parent shutdown should submit");
}

/// Full-history forks must restore child instructions when compaction discarded
/// the only matching parent instruction fragment from effective history.
#[tokio::test]
async fn spawn_agent_full_fork_restores_instructions_after_compaction_discards_parent_fragment() {
    let harness = AgentControlHarness::new().await;
    let mut parent_config = harness.config.clone();
    let _ = parent_config.features.enable(Feature::MultiAgentV2);
    parent_config.developer_instructions = Some("Parent developer instructions.".to_string());
    let mut child_config = parent_config.clone();
    child_config.developer_instructions = Some("Child developer instructions.".to_string());
    child_config.multi_agent_v2.subagent_developer_instructions =
        Some("Child developer instructions.".to_string());

    let new_thread = harness
        .manager
        .start_thread(StartThreadOptions::new(parent_config))
        .await
        .expect("start parent thread");
    let parent_thread_id = new_thread.thread_id;
    let parent_thread = new_thread.thread;
    let turn_context = parent_thread.session.new_default_turn().await;
    let parent_spawn_call_id = "spawn-call-compacted-stale-instructions".to_string();
    let replacement_history = vec![
        ResponseItem::Message {
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: "compacted parent summary".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::Message {
            id: None,
            role: "developer".to_string(),
            content: vec![ContentItem::InputText {
                text: "Preserved compacted developer context.".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        },
    ];

    // Preserve the parent's live baseline while its durable checkpoint omits the
    // developer fragment that appeared in obsolete pre-compaction history.
    parent_thread
        .session
        .replace_history(
            replacement_history.clone(),
            Some(turn_context.to_turn_context_item()),
        )
        .await;
    parent_thread
        .session
        .persist_rollout_items(&[
            rollout_response_item(ResponseItem::Message {
                id: None,
                role: "developer".to_string(),
                content: vec![ContentItem::InputText {
                    text: "Parent developer instructions.".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }),
            RolloutItem::Compacted(CompactedItem {
                message: String::new(),
                replacement_history: Some(
                    replacement_history.into_iter().map(Into::into).collect(),
                ),
                retained_context: None,
                guardian_history: None,
                mcp_resource_origins: None,
                window_number: None,
                first_window_id: None,
                previous_window_id: None,
                window_id: None,
                compaction_response_id: None,
                latest_token_usage_record: None,
            }),
            RolloutItem::TurnContext(turn_context.to_turn_context_item()),
            rollout_response_item(spawn_agent_call(&parent_spawn_call_id)),
        ])
        .await;
    parent_thread
        .session
        .ensure_rollout_materialized(PersistContext::Standard)
        .await;
    parent_thread
        .session
        .flush_rollout()
        .await
        .expect("parent rollout should flush");

    let child_thread_id = harness
        .control
        .spawn_agent_with_metadata(
            child_config,
            text_input("child task"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            })),
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some(parent_spawn_call_id),
                fork_mode: Some(SpawnAgentForkMode::FullHistory),
                ..Default::default()
            },
        )
        .await
        .expect("forked spawn should preserve effective compacted instructions")
        .thread_id;
    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should be registered");
    let history = child_thread.session.clone_history().await;
    assert!(
        history_contains_text(
            history.raw_items(),
            "Preserved compacted developer context."
        ),
        "full-history fork should preserve unrelated compacted developer fragments"
    );
    assert!(
        !history_contains_text(history.raw_items(), "Parent developer instructions."),
        "full-history fork should not restore stale pre-compaction parent instructions"
    );
    assert!(
        history_contains_text(history.raw_items(), "Child developer instructions."),
        "full-history fork should append child instructions absent from effective compacted history"
    );

    let _ = harness
        .control
        .shutdown_live_agent(child_thread_id)
        .await
        .expect("child shutdown should submit");
    let _ = parent_thread
        .submit(Op::Shutdown {})
        .await
        .expect("parent shutdown should submit");
}

/// A legacy compaction clears the child's baseline, so its first turn must
/// rebuild configured developer instructions exactly once.
#[tokio::test]
async fn spawn_agent_full_fork_legacy_compaction_rebuilds_child_instructions_once() {
    let managed_policy = "Managed policy for every agent.";
    let current_managed_fragment = format!(
        "<managed_developer_instructions>\n{managed_policy}\n</managed_developer_instructions>"
    );
    let stale_managed_fragment =
        "<managed_developer_instructions>\nOld managed policy.\n</managed_developer_instructions>";
    for (case, parent_developer_instructions) in [
        ("without parent instructions", None),
        (
            "with parent instructions",
            Some("Parent developer instructions."),
        ),
    ] {
        let harness = AgentControlHarness::new().await;
        let mut parent_config = harness.config.clone();
        let _ = parent_config.features.enable(Feature::MultiAgentV2);
        parent_config.developer_instructions = parent_developer_instructions.map(str::to_string);
        let mut requirements = parent_config.config_layer_stack.requirements().clone();
        requirements.additional_developer_instructions = Some(codex_config::Sourced::new(
            managed_policy.to_string(),
            codex_config::RequirementSource::Unknown,
        ));
        let mut requirements_toml = parent_config.config_layer_stack.requirements_toml().clone();
        requirements_toml.additional_developer_instructions = Some(managed_policy.to_string());
        parent_config.config_layer_stack = codex_config::ConfigLayerStack::new(
            parent_config
                .config_layer_stack
                .all_layers_low_to_high()
                .cloned()
                .collect(),
            requirements,
            requirements_toml,
        )
        .expect("managed requirements stack");
        let mut child_config = parent_config.clone();
        child_config.developer_instructions = Some("Child developer instructions.".to_string());
        child_config.multi_agent_v2.subagent_developer_instructions =
            Some("Child developer instructions.".to_string());

        let new_thread = harness
            .manager
            .start_thread(StartThreadOptions::new(parent_config))
            .await
            .expect("start parent thread");
        let parent_thread_id = new_thread.thread_id;
        let parent_thread = new_thread.thread;
        let turn_context = parent_thread.session.new_default_turn().await;
        let parent_spawn_call_id = match parent_developer_instructions {
            Some(_) => "spawn-call-legacy-compact-with-parent",
            None => "spawn-call-legacy-compact-without-parent",
        };
        let parent_user_message = ResponseItem::Message {
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: "parent task before legacy compaction".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };

        // A live parent can reestablish its baseline after resuming a rollout
        // whose older compaction record cannot restore that baseline to a child.
        parent_thread
            .session
            .replace_history(
                vec![parent_user_message.clone()],
                Some(turn_context.to_turn_context_item()),
            )
            .await;
        let mut rollout_items = vec![
            rollout_response_item(parent_user_message),
            RolloutItem::Compacted(CompactedItem {
                message: "legacy compacted summary".to_string(),
                replacement_history: None,
                retained_context: None,
                guardian_history: None,
                mcp_resource_origins: None,
                window_number: None,
                first_window_id: None,
                previous_window_id: None,
                window_id: None,
                compaction_response_id: None,
                latest_token_usage_record: None,
            }),
        ];
        if let Some(instructions) = parent_developer_instructions {
            rollout_items.push(rollout_response_item(ResponseItem::Message {
                id: None,
                role: "developer".to_string(),
                content: vec![ContentItem::InputText {
                    text: instructions.to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }));
        }
        rollout_items.push(rollout_response_item(ResponseItem::Message {
            id: None,
            role: "developer".to_string(),
            content: vec![ContentItem::InputText {
                text: stale_managed_fragment.to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }));
        rollout_items.push(RolloutItem::TurnContext(
            turn_context.to_turn_context_item(),
        ));
        rollout_items.push(rollout_response_item(spawn_agent_call(
            parent_spawn_call_id,
        )));
        parent_thread
            .session
            .persist_rollout_items(&rollout_items)
            .await;
        parent_thread
            .session
            .ensure_rollout_materialized(PersistContext::Standard)
            .await;
        parent_thread
            .session
            .flush_rollout()
            .await
            .expect("parent rollout should flush");

        let child_thread_id = harness
            .control
            .spawn_agent_with_metadata(
                child_config,
                text_input("child task"),
                Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    parent_thread_id,
                    depth: 1,
                    agent_path: None,
                    agent_nickname: None,
                    agent_role: None,
                })),
                SpawnAgentOptions {
                    fork_parent_spawn_call_id: Some(parent_spawn_call_id.to_string()),
                    fork_mode: Some(SpawnAgentForkMode::FullHistory),
                    ..Default::default()
                },
            )
            .await
            .expect("forked spawn should preserve legacy compacted history")
            .thread_id;
        let child_thread = harness
            .manager
            .get_thread(child_thread_id)
            .await
            .expect("child thread should be registered");
        while child_thread
            .session
            .reference_context_item()
            .await
            .is_none()
        {
            tokio::task::yield_now().await;
        }
        let history = child_thread.session.clone_history().await;
        let mut instruction_count = 0;
        let mut managed_instructions = Vec::new();
        for item in history.raw_items() {
            let ResponseItem::Message { role, content, .. } = item else {
                continue;
            };
            if role != "developer" {
                continue;
            }
            for content_item in content {
                if let ContentItem::InputText { text } = content_item {
                    instruction_count += usize::from(text == "Child developer instructions.");
                    if ManagedDeveloperInstructions::matches_text(text) {
                        managed_instructions.push(text.as_str());
                    }
                }
            }
        }
        assert_eq!(
            (instruction_count, managed_instructions),
            (1, vec![current_managed_fragment.as_str()]),
            "{case}: canonical context reconstruction must keep only the current child and managed developer instructions"
        );

        let _ = harness
            .control
            .shutdown_live_agent(child_thread_id)
            .await
            .expect("child shutdown should submit");
        let _ = parent_thread
            .submit(Op::Shutdown {})
            .await
            .expect("parent shutdown should submit");
    }
}

#[tokio::test]
async fn resume_and_cold_fork_restore_mcp_attribution_in_constructed_requests() {
    let harness = AgentControlHarness::new().await;
    let (source_thread_id, source_thread) = harness.start_thread().await;
    let turn_context = source_thread.session.new_default_turn().await;
    source_thread
        .session
        .record_conversation_items(
            turn_context.as_ref(),
            turn_context.model_info(),
            &[user_message("source turn")],
        )
        .await;
    let source = McpAttributionSource {
        connector_id: None,
        plugin_id: Some("messages@openai-bundled".to_string()),
        server_name: "messages".to_string(),
        tool_name: "search".to_string(),
        first_turn_id: turn_context.sub_id.clone(),
    };
    source_thread
        .session
        .services
        .executed_tool_calls
        .record_mcp_source(source.clone());
    source_thread
        .session
        .record_conversation_items(
            turn_context.as_ref(),
            turn_context.model_info(),
            &[assistant_message("source result", /*phase*/ None)],
        )
        .await;
    source_thread.ensure_rollout_materialized().await;
    source_thread
        .flush_rollout()
        .await
        .expect("flush source rollout");
    let rollout_path = source_thread.rollout_path().expect("source rollout path");
    source_thread
        .shutdown_and_wait()
        .await
        .expect("shutdown source thread");
    assert!(
        harness
            .manager
            .remove_thread(&source_thread_id)
            .await
            .is_some()
    );
    drop(source_thread);

    let forked = harness
        .manager
        .fork_thread(
            ForkSnapshot::Interrupted,
            StartThreadOptions::new(harness.config.clone()),
            rollout_path.clone(),
        )
        .await
        .expect("fork unloaded source thread");
    let resumed = harness
        .manager
        .resume_thread_from_rollout(
            harness.config.clone(),
            rollout_path,
            AuthManager::from_auth_for_testing(CodexAuth::from_api_key("dummy")),
            /*parent_trace*/ None,
            ClientMcpExtensions::default(),
        )
        .await
        .expect("resume source thread");
    let expected = McpAttribution {
        status: McpAttributionStatus::Complete,
        sources: vec![source],
    };
    assert_eq!(
        mcp_attribution_in_constructed_request(&forked.thread).await,
        expected
    );
    assert_eq!(
        mcp_attribution_in_constructed_request(&resumed.thread).await,
        expected
    );

    forked
        .thread
        .shutdown_and_wait()
        .await
        .expect("shutdown forked thread");
    resumed
        .thread
        .shutdown_and_wait()
        .await
        .expect("shutdown resumed thread");
}

#[tokio::test]
async fn spawn_agent_fork_flushes_parent_rollout_before_loading_history() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, parent_thread) = harness.start_thread().await;
    let turn_context = parent_thread.session.new_default_turn().await;
    let parent_spawn_call_id = "spawn-call-unflushed".to_string();
    parent_thread
        .session
        .record_conversation_items(
            turn_context.as_ref(),
            turn_context.model_info(),
            &[
                assistant_message("unflushed final answer", Some(MessagePhase::FinalAnswer)),
                spawn_agent_call(&parent_spawn_call_id),
            ],
        )
        .await;

    let child_thread_id = harness
        .control
        .spawn_agent_with_metadata(
            harness.config.clone(),
            text_input("child task"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            })),
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some(parent_spawn_call_id.clone()),
                fork_mode: Some(SpawnAgentForkMode::FullHistory),
                ..Default::default()
            },
        )
        .await
        .expect("forked spawn should flush parent rollout before loading history")
        .thread_id;

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should be registered");
    let history = child_thread.session.clone_history().await;
    assert!(
        history_contains_text(history.raw_items(), "unflushed final answer"),
        "forked child history should include unflushed assistant final answers after flushing the parent rollout"
    );

    let _ = harness
        .control
        .shutdown_live_agent(child_thread_id)
        .await
        .expect("child shutdown should submit");
    let _ = parent_thread
        .submit(Op::Shutdown {})
        .await
        .expect("parent shutdown should submit");
}

#[tokio::test]
async fn spawn_agent_fork_last_n_turns_keeps_only_recent_turns() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, parent_thread) = harness.start_thread().await;
    let old_turn_context = parent_thread.session.new_default_turn().await;
    parent_thread
        .session
        .record_conversation_items(
            old_turn_context.as_ref(),
            old_turn_context.model_info(),
            &[user_message("old parent context")],
        )
        .await;
    let source = McpAttributionSource {
        connector_id: None,
        plugin_id: None,
        server_name: "example".to_string(),
        tool_name: "search".to_string(),
        first_turn_id: old_turn_context.sub_id.clone(),
    };
    parent_thread
        .session
        .services
        .executed_tool_calls
        .record_mcp_source(source.clone());
    parent_thread
        .session
        .record_conversation_items(
            old_turn_context.as_ref(),
            old_turn_context.model_info(),
            &[assistant_message("old MCP result", /*phase*/ None)],
        )
        .await;
    let queued_communication = InterAgentCommunication::new(
        AgentPath::root(),
        AgentPath::try_from("/root/worker").expect("agent path"),
        Vec::new(),
        "queued message".to_string(),
        /*trigger_turn*/ false,
    );
    let queued_turn_context = parent_thread.session.new_default_turn().await;
    parent_thread
        .session
        .record_conversation_items(
            queued_turn_context.as_ref(),
            queued_turn_context.model_info(),
            &[queued_communication.to_response_input_item().into()],
        )
        .await;

    let triggered_communication = InterAgentCommunication::new(
        AgentPath::root(),
        AgentPath::try_from("/root/worker").expect("agent path"),
        Vec::new(),
        "triggered context".to_string(),
        /*trigger_turn*/ true,
    );
    let triggered_turn_context = parent_thread.session.new_default_turn().await;
    parent_thread
        .session
        .record_conversation_items(
            triggered_turn_context.as_ref(),
            triggered_turn_context.model_info(),
            &[triggered_communication.to_response_input_item().into()],
        )
        .await;
    parent_thread
        .inject_response_items(vec![user_message("current parent task")])
        .await
        .expect("inject current parent task");
    let spawn_turn_context = parent_thread.session.new_default_turn().await;
    let parent_spawn_call_id = "spawn-call-last-n".to_string();
    parent_thread
        .session
        .record_conversation_items(
            spawn_turn_context.as_ref(),
            spawn_turn_context.model_info(),
            &[spawn_agent_call(&parent_spawn_call_id)],
        )
        .await;
    parent_thread
        .session
        .persist_rollout_items(&[RolloutItem::TurnContext(
            spawn_turn_context.to_turn_context_item(),
        )])
        .await;
    parent_thread
        .session
        .ensure_rollout_materialized(PersistContext::Standard)
        .await;
    parent_thread
        .session
        .flush_rollout()
        .await
        .expect("parent rollout should flush");

    let child_thread_id = harness
        .control
        .spawn_agent_with_metadata(
            harness.config.clone(),
            text_input("child task"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            })),
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some(parent_spawn_call_id.clone()),
                fork_mode: Some(SpawnAgentForkMode::LastNTurns(2)),
                ..Default::default()
            },
        )
        .await
        .expect("forked spawn should keep only the last two turns")
        .thread_id;

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should be registered");
    let history = child_thread.session.clone_history().await;

    assert!(
        !history_contains_text(history.raw_items(), "old parent context"),
        "forked child history should drop parent context outside the requested last-N turn window"
    );
    assert!(
        !history_contains_text(history.raw_items(), "old MCP result"),
        "forked child history should drop the old result while retaining its attribution"
    );
    assert!(
        !history_contains_text(history.raw_items(), "queued message"),
        "forked child history should drop queued inter-agent messages outside the requested last-N turn window"
    );
    assert!(
        !history_contains_text(history.raw_items(), "triggered context"),
        "forked child history should filter assistant inter-agent messages even when they fall inside the requested last-N turn window"
    );
    assert!(
        history_contains_text(history.raw_items(), "current parent task"),
        "forked child history should keep the parent user message from the requested last-N turn window"
    );
    assert!(
        child_thread
            .session
            .reference_context_item()
            .await
            .is_none(),
        "last-N forked child should rebuild context after truncating the cached prefix"
    );
    assert_eq!(
        mcp_attribution_in_constructed_request(&child_thread).await,
        McpAttribution {
            status: McpAttributionStatus::Complete,
            sources: vec![source],
        }
    );

    let _ = harness
        .control
        .shutdown_live_agent(child_thread_id)
        .await
        .expect("child shutdown should submit");
    let _ = parent_thread
        .submit(Op::Shutdown {})
        .await
        .expect("parent shutdown should submit");
}

#[tokio::test]
async fn spawn_agent_fork_last_n_turns_drops_parent_startup_prefix_when_under_limit() {
    let harness = AgentControlHarness::new().await;
    let selected_capability_roots = vec![SelectedCapabilityRoot {
        id: "demo@1".to_string(),
        location: CapabilityRootLocation::Environment {
            environment_id: "build".to_string(),
            path: PathUri::parse("file:///plugins/demo").expect("plugin root URI"),
        },
    }];
    let mut thread_extension_init = ExtensionDataInit::new();
    thread_extension_init.insert(selected_capability_roots.clone());
    let parent = harness
        .manager
        .start_thread(StartThreadOptions {
            environments: Some(Vec::new()),
            thread_extension_init,
            ..StartThreadOptions::new(harness.config.clone())
        })
        .await
        .expect("start parent thread");
    let parent_thread_id = parent.thread_id;
    let parent_thread = parent.thread;
    let startup_turn_context = parent_thread.session.new_default_turn().await;
    parent_thread
        .session
        .record_conversation_items(
            startup_turn_context.as_ref(),
            startup_turn_context.model_info(),
            &[ResponseItem::Message {
                id: None,
                role: "developer".to_string(),
                content: vec![ContentItem::InputText {
                    text: "parent startup developer context".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }],
        )
        .await;
    parent_thread
        .inject_response_items(vec![user_message("current parent task")])
        .await
        .expect("inject current parent task");
    let spawn_turn_context = parent_thread.session.new_default_turn().await;
    let parent_spawn_call_id = "spawn-call-last-n-under-limit".to_string();
    parent_thread
        .session
        .record_conversation_items(
            spawn_turn_context.as_ref(),
            spawn_turn_context.model_info(),
            &[spawn_agent_call(&parent_spawn_call_id)],
        )
        .await;
    parent_thread
        .session
        .ensure_rollout_materialized(PersistContext::Standard)
        .await;
    parent_thread
        .session
        .flush_rollout()
        .await
        .expect("parent rollout should flush");

    let child_thread_id = harness
        .control
        .spawn_agent_with_metadata(
            harness.config.clone(),
            text_input("child task"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            })),
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some(parent_spawn_call_id),
                fork_mode: Some(SpawnAgentForkMode::LastNTurns(2)),
                ..Default::default()
            },
        )
        .await
        .expect("bounded forked spawn should drop startup prefix")
        .thread_id;

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should be registered");
    let history = child_thread.session.clone_history().await;
    assert!(
        history_contains_text(history.raw_items(), "current parent task"),
        "bounded fork should retain the requested recent parent turn"
    );
    assert!(
        !history_contains_text(history.raw_items(), "parent startup developer context"),
        "bounded fork should drop parent startup context even when fewer turns exist than requested"
    );
    assert_eq!(
        &child_thread.session.services.selected_capability_roots,
        &selected_capability_roots
    );
    assert!(
        child_thread
            .session
            .reference_context_item()
            .await
            .is_none(),
        "bounded forked child should still rebuild context after truncating the cached prefix"
    );

    let _ = harness
        .control
        .shutdown_live_agent(child_thread_id)
        .await
        .expect("child shutdown should submit");
    let _ = parent_thread
        .submit(Op::Shutdown {})
        .await
        .expect("parent shutdown should submit");
}

#[tokio::test]
async fn spawn_agent_fork_last_n_turns_strips_parent_usage_hints() {
    let persistent_fragment =
        "<persistent_mode>\nParent persistent instructions.\n</persistent_mode>";
    let harness = AgentControlHarness::new().await;
    let mut parent_config = harness.config.clone();
    let _ = parent_config.features.enable(Feature::MultiAgentV2);
    parent_config.developer_instructions = Some("Parent developer instructions.".to_string());
    parent_config.multi_agent_v2.root_agent_usage_hint_text =
        Some("Parent root guidance.".to_string());
    let mut child_config = harness.config.clone();
    let _ = child_config.features.enable(Feature::MultiAgentV2);
    child_config.developer_instructions = Some("Child developer instructions.".to_string());
    child_config.multi_agent_v2.subagent_developer_instructions =
        Some("Child developer instructions.".to_string());
    child_config.multi_agent_v2.subagent_usage_hint_text =
        Some("Child subagent guidance.".to_string());
    let new_thread = harness
        .manager
        .start_thread(StartThreadOptions::new(parent_config))
        .await
        .expect("start parent thread");
    let parent_thread_id = new_thread.thread_id;
    let parent_thread = new_thread.thread;
    parent_thread
        .inject_response_items(vec![user_message("parent task")])
        .await
        .expect("inject parent task");
    let turn_context = parent_thread.session.new_default_turn().await;
    let parent_spawn_call_id = "spawn-call-last-n-usage-hints".to_string();
    parent_thread
        .session
        .record_conversation_items(
            turn_context.as_ref(),
            turn_context.model_info(),
            &[
                ResponseItem::Message {
                    id: None,
                    role: "developer".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "Parent root guidance.".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    id: None,
                    role: "developer".to_string(),
                    content: vec![
                        ContentItem::InputText {
                            text: "Parent developer instructions.".to_string(),
                        },
                        ContentItem::InputText {
                            text: "Preserved bounded developer context.".to_string(),
                        },
                        ContentItem::InputText {
                            text: persistent_fragment.to_string(),
                        },
                    ],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                spawn_agent_call(&parent_spawn_call_id),
            ],
        )
        .await;
    parent_thread
        .session
        .ensure_rollout_materialized(PersistContext::Standard)
        .await;
    parent_thread
        .session
        .flush_rollout()
        .await
        .expect("parent rollout should flush");

    let child_thread_id = harness
        .control
        .spawn_agent_with_metadata(
            child_config,
            text_input("child task"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            })),
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some(parent_spawn_call_id),
                fork_mode: Some(SpawnAgentForkMode::LastNTurns(2)),
                ..Default::default()
            },
        )
        .await
        .expect("bounded forked spawn should sanitize parent usage hints")
        .thread_id;

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should be registered");
    let history = child_thread.session.clone_history().await;
    assert!(
        history_contains_text(history.raw_items(), "parent task"),
        "bounded fork should retain the requested recent parent turn"
    );
    assert!(
        !history_contains_text(history.raw_items(), "Parent root guidance."),
        "bounded fork should strip stale parent root hints before the child rebuilds startup context"
    );
    assert!(
        !history_contains_text(history.raw_items(), "Parent developer instructions."),
        "bounded fork should remove parent instructions before the child rebuilds startup context"
    );
    assert!(
        !history_contains_text(history.raw_items(), "Child developer instructions."),
        "bounded fork should not inject child instructions before its canonical context rebuild"
    );
    assert!(
        !history_contains_text(history.raw_items(), persistent_fragment),
        "bounded fork should remove persistent instructions before rebuilding context for the child's effort"
    );
    assert!(
        history_contains_text(history.raw_items(), "Preserved bounded developer context."),
        "bounded fork should preserve unrelated developer fragments"
    );

    let _ = harness
        .control
        .shutdown_live_agent(child_thread_id)
        .await
        .expect("child shutdown should submit");
    let _ = parent_thread
        .submit(Op::Shutdown {})
        .await
        .expect("parent shutdown should submit");
}

#[tokio::test]
async fn spawn_agent_respects_legacy_max_threads_alias() {
    let max_threads = 1usize;
    let (_home, config) = test_config_with_cli_overrides(vec![(
        "agents.max_threads".to_string(),
        TomlValue::Integer(max_threads as i64),
    )])
    .await;
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        std::sync::Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let control = manager.agent_control();

    let _ = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start thread");

    let first_agent_id = control
        .spawn_agent(
            config.clone(),
            text_input("hello"),
            /*session_source*/ None,
        )
        .await
        .expect("spawn_agent should succeed");

    let err = control
        .spawn_agent(
            config,
            text_input("hello again"),
            /*session_source*/ None,
        )
        .await
        .expect_err("spawn_agent should respect max threads");
    let CodexErrorDetails::AgentLimitReached {
        max_threads: seen_max_threads,
    } = err.details()
    else {
        panic!("expected AgentLimitReached");
    };
    assert_eq!(*seen_max_threads, max_threads);

    let _ = control
        .shutdown_live_agent(first_agent_id)
        .await
        .expect("shutdown agent");
}

#[tokio::test]
async fn spawn_agent_releases_slot_after_shutdown() {
    let max_threads = 1usize;
    let (_home, config) = test_config_with_cli_overrides(vec![(
        "agents.max_concurrent_threads_per_session".to_string(),
        TomlValue::Integer(max_threads as i64),
    )])
    .await;
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        std::sync::Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let control = manager.agent_control();

    let first_agent_id = control
        .spawn_agent(
            config.clone(),
            text_input("hello"),
            /*session_source*/ None,
        )
        .await
        .expect("spawn_agent should succeed");
    let _ = control
        .shutdown_live_agent(first_agent_id)
        .await
        .expect("shutdown agent");

    let second_agent_id = control
        .spawn_agent(
            config.clone(),
            text_input("hello again"),
            /*session_source*/ None,
        )
        .await
        .expect("spawn_agent should succeed after shutdown");
    let _ = control
        .shutdown_live_agent(second_agent_id)
        .await
        .expect("shutdown agent");
}

#[tokio::test]
async fn spawn_agent_limit_shared_across_clones() {
    let max_threads = 1usize;
    let (_home, config) = test_config_with_cli_overrides(vec![(
        "agents.max_concurrent_threads_per_session".to_string(),
        TomlValue::Integer(max_threads as i64),
    )])
    .await;
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        std::sync::Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let control = manager.agent_control();
    let cloned = control.clone();

    let first_agent_id = cloned
        .spawn_agent(
            config.clone(),
            text_input("hello"),
            /*session_source*/ None,
        )
        .await
        .expect("spawn_agent should succeed");

    let err = control
        .spawn_agent(
            config,
            text_input("hello again"),
            /*session_source*/ None,
        )
        .await
        .expect_err("spawn_agent should respect shared guard");
    let CodexErrorDetails::AgentLimitReached { max_threads } = err.details() else {
        panic!("expected AgentLimitReached");
    };
    assert_eq!(*max_threads, 1);

    let _ = control
        .shutdown_live_agent(first_agent_id)
        .await
        .expect("shutdown agent");
}

#[tokio::test]
async fn resume_agent_respects_max_threads_limit() {
    let max_threads = 1usize;
    let (_home, config) = test_config_with_cli_overrides(vec![(
        "agents.max_concurrent_threads_per_session".to_string(),
        TomlValue::Integer(max_threads as i64),
    )])
    .await;
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        std::sync::Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let control = manager.agent_control();

    let resumable_id = control
        .spawn_agent(
            config.clone(),
            text_input("hello"),
            /*session_source*/ None,
        )
        .await
        .expect("spawn_agent should succeed");
    let _ = control
        .shutdown_live_agent(resumable_id)
        .await
        .expect("shutdown resumable thread");

    let active_id = control
        .spawn_agent(
            config.clone(),
            text_input("occupy"),
            /*session_source*/ None,
        )
        .await
        .expect("spawn_agent should succeed for active slot");

    let err = control
        .resume_agent_from_rollout(config, resumable_id, SessionSource::Exec)
        .await
        .expect_err("resume should respect max threads");
    let CodexErrorDetails::AgentLimitReached {
        max_threads: seen_max_threads,
    } = err.details()
    else {
        panic!("expected AgentLimitReached");
    };
    assert_eq!(*seen_max_threads, max_threads);

    let _ = control
        .shutdown_live_agent(active_id)
        .await
        .expect("shutdown active thread");
}

#[tokio::test]
async fn resume_agent_releases_slot_after_resume_failure() {
    let max_threads = 1usize;
    let (_home, config) = test_config_with_cli_overrides(vec![(
        "agents.max_concurrent_threads_per_session".to_string(),
        TomlValue::Integer(max_threads as i64),
    )])
    .await;
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        std::sync::Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let control = manager.agent_control();

    let _ = control
        .resume_agent_from_rollout(config.clone(), ThreadId::new(), SessionSource::Exec)
        .await
        .expect_err("resume should fail for missing rollout path");

    let resumed_id = control
        .spawn_agent(config, text_input("hello"), /*session_source*/ None)
        .await
        .expect("spawn should succeed after failed resume");
    let _ = control
        .shutdown_live_agent(resumed_id)
        .await
        .expect("shutdown resumed thread");
}

#[tokio::test]
async fn spawn_child_completion_notifies_parent_history() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, parent_thread) = harness.start_thread().await;

    let child_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist");
    let _ = child_thread
        .submit(Op::Shutdown {})
        .await
        .expect("child shutdown should submit");

    assert_eq!(wait_for_subagent_notification(&parent_thread).await, true);
}

#[tokio::test]
async fn multi_agent_v2_completion_ignores_dead_direct_parent() {
    let harness = AgentControlHarness::new().await;
    let mut config = harness.config.clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    let root = harness
        .manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("root thread should start");
    let root_thread_id = root.thread_id;
    let root_thread = root.thread;
    let worker_path = AgentPath::root().join("worker_a").expect("worker path");
    let worker_thread_id = harness
        .control
        .spawn_agent(
            config.clone(),
            text_input("hello worker"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root_thread_id,
                depth: 1,
                agent_path: Some(worker_path.clone()),
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
        )
        .await
        .expect("worker spawn should succeed");
    let tester_path = worker_path.join("tester").expect("tester path");
    let tester_thread_id = harness
        .control
        .spawn_agent(
            config,
            text_input("hello tester"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: worker_thread_id,
                depth: 2,
                agent_path: Some(tester_path.clone()),
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
        )
        .await
        .expect("tester spawn should succeed");
    harness
        .control
        .shutdown_live_agent(worker_thread_id)
        .await
        .expect("worker shutdown should succeed");

    let tester_thread = harness
        .manager
        .get_thread(tester_thread_id)
        .await
        .expect("tester thread should exist");
    let tester_turn = tester_thread.session.new_default_turn().await;
    tester_thread
        .session
        .send_event(
            tester_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                turn_id: tester_turn.sub_id.clone(),
                started_at: None,
                last_agent_message: Some("done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;

    sleep(Duration::from_millis(100)).await;

    assert!(
        !harness
            .manager
            .captured_ops()
            .into_iter()
            .any(|(thread_id, op)| {
                thread_id == worker_thread_id
                    && matches!(
                        op,
                        Op::InterAgentCommunication { communication, .. }
                            if communication.author == tester_path
                                && communication.recipient == worker_path
                                && communication.content == "done"
                    )
            })
    );

    let root_history = root_thread.session.clone_history().await;
    assert!(!history_contains_assistant_inter_agent_communication(
        root_history.raw_items(),
        &InterAgentCommunication::new(
            tester_path,
            AgentPath::root(),
            Vec::new(),
            "done".to_string(),
            /*trigger_turn*/ true,
        )
    ));
    assert!(!has_subagent_notification(root_history.raw_items()));
}

#[tokio::test]
async fn multi_agent_v2_completion_queues_message_for_direct_parent() {
    let harness = AgentControlHarness::new().await;
    let (_root_thread_id, root_thread) = harness.start_thread().await;
    let (worker_thread_id, _worker_thread) = harness.start_thread().await;
    let mut tester_config = harness.config.clone();
    let _ = tester_config.features.enable(Feature::MultiAgentV2);
    let tester_thread_id = harness
        .manager
        .start_thread(StartThreadOptions::new(tester_config.clone()))
        .await
        .expect("tester thread should start")
        .thread_id;
    let tester_thread = harness
        .manager
        .get_thread(tester_thread_id)
        .await
        .expect("tester thread should exist");
    let worker_path = AgentPath::root().join("worker_a").expect("worker path");
    let tester_path = worker_path.join("tester").expect("tester path");
    harness.control.maybe_start_completion_watcher(
        tester_thread_id,
        Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: worker_thread_id,
            depth: 2,
            agent_path: Some(tester_path.clone()),
            agent_nickname: None,
            agent_role: Some("explorer".to_string()),
        })),
        tester_path.to_string(),
        Some(tester_path.clone()),
    );
    let tester_turn = tester_thread.session.new_default_turn().await;
    tester_thread
        .session
        .send_event(
            tester_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                turn_id: tester_turn.sub_id.clone(),
                started_at: None,
                last_agent_message: Some("done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;

    let expected_message = crate::session_prefix::format_inter_agent_completion_message(
        worker_path.clone(),
        tester_path.clone(),
        &AgentStatus::Completed(Some("done".to_string())),
    )
    .expect("completed status should render");
    let expected = (
        worker_thread_id,
        Op::InterAgentCommunication {
            communication: InterAgentCommunication::new(
                tester_path.clone(),
                worker_path.clone(),
                Vec::new(),
                expected_message.clone(),
                /*trigger_turn*/ false,
            ),
            start_options: Default::default(),
        },
    );

    timeout(Duration::from_secs(5), async {
        loop {
            let captured = harness
                .manager
                .captured_ops()
                .into_iter()
                .find(|entry| captured_op_matches(entry, &expected));
            if captured.is_some() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("completion watcher should queue a direct-parent message");

    let root_history = root_thread.session.clone_history().await;
    assert!(!history_contains_assistant_inter_agent_communication(
        root_history.raw_items(),
        &InterAgentCommunication::new(
            tester_path,
            AgentPath::root(),
            Vec::new(),
            expected_message,
            /*trigger_turn*/ false,
        )
    ));
}

#[tokio::test]
async fn completion_watcher_notifies_parent_when_child_is_missing() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, parent_thread) = harness.start_thread().await;
    let child_thread_id = ThreadId::new();

    harness.control.maybe_start_completion_watcher(
        child_thread_id,
        Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id,
            depth: 1,
            agent_path: None,
            agent_nickname: None,
            agent_role: Some("explorer".to_string()),
        })),
        child_thread_id.to_string(),
        /*child_agent_path*/ None,
    );

    assert_eq!(wait_for_subagent_notification(&parent_thread).await, true);

    let history = parent_thread.session.clone_history().await;
    assert_eq!(
        history_contains_text(
            history.raw_items(),
            &format!("\"agent_path\":\"{child_thread_id}\"")
        ),
        true
    );
    assert_eq!(
        history_contains_text(history.raw_items(), "\"status\":\"not_found\""),
        true
    );
}

#[tokio::test]
async fn spawn_thread_subagent_gets_random_nickname_in_session_source() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, _parent_thread) = harness.start_thread().await;

    let child_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should be registered");
    let snapshot = child_thread.config_snapshot().await;

    let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: seen_parent_thread_id,
        depth,
        agent_nickname,
        agent_role,
        ..
    }) = snapshot.session_source
    else {
        panic!("expected thread-spawn sub-agent source");
    };
    assert_eq!(seen_parent_thread_id, parent_thread_id);
    assert_eq!(depth, 1);
    assert!(agent_nickname.is_some());
    assert_eq!(agent_role, Some("explorer".to_string()));
}

#[tokio::test]
async fn spawn_thread_subagents_persist_parent_originator_across_new_and_truncated_fork() {
    let harness = AgentControlHarness::new().await;
    let parent = harness
        .manager
        .start_thread(StartThreadOptions {
            metrics_service_name: Some("codex_work_desktop".to_string()),
            environments: Some(Vec::new()),
            ..StartThreadOptions::new(harness.config.clone())
        })
        .await
        .expect("parent thread should start");
    let parent_originator = persisted_originator(&parent.thread).await;
    assert_eq!(parent_originator, "codex_work_desktop");

    let child_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: parent.thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should be registered");
    let child_originator = persisted_originator(&child_thread).await;
    assert_eq!(child_originator, parent_originator);

    let child = harness
        .control
        .spawn_agent_with_metadata(
            harness.config.clone(),
            text_input("hello forked child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: parent.thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some("spawn-call-last-n".to_string()),
                fork_mode: Some(SpawnAgentForkMode::LastNTurns(1)),
                ..Default::default()
            },
        )
        .await
        .expect("forked child spawn should succeed");

    let child_thread = harness
        .manager
        .get_thread(child.thread_id)
        .await
        .expect("child thread should be registered");
    let child_originator = persisted_originator(&child_thread).await;
    assert_eq!(child_originator, parent_originator);
}

#[tokio::test]
async fn spawn_thread_subagent_uses_role_specific_nickname_candidates() {
    let mut harness = AgentControlHarness::new().await;
    harness.config.agent_roles.insert(
        "researcher".to_string(),
        AgentRoleConfig {
            enabled: None,
            description: Some("Research role".to_string()),
            config_file: None,
            nickname_candidates: Some(vec!["Atlas".to_string()]),
        },
    );
    let (parent_thread_id, _parent_thread) = harness.start_thread().await;

    let child_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("researcher".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should be registered");
    let snapshot = child_thread.config_snapshot().await;

    let SessionSource::SubAgent(SubAgentSource::ThreadSpawn { agent_nickname, .. }) =
        snapshot.session_source
    else {
        panic!("expected thread-spawn sub-agent source");
    };
    assert_eq!(agent_nickname, Some("Atlas".to_string()));
}

#[tokio::test]
async fn resume_thread_subagent_restores_stored_metadata() {
    let (home, mut config) = test_config().await;
    config
        .permissions
        .set_permission_profile(PermissionProfile::workspace_write())
        .expect("parent workspace-write profile");
    let expected_read_only_profile = PermissionProfile::workspace_write()
        .intersect_with_read_only()
        .expect("workspace-write profile should have a read-only intersection");
    config.rencrow_tool_allowlist = Some(vec![
        "exec_command".to_string(),
        "apply_patch".to_string(),
        "view_image".to_string(),
    ]);
    let role_path = home.path().join("explorer-role.toml");
    tokio::fs::write(
        &role_path,
        r#"developer_instructions = "Role instructions"
model = "gpt-5.6-luna"
rencrow_tool_allowlist = ["exec_command", "view_image"]
rencrow_read_only = true
"#,
    )
    .await
    .expect("write explorer role config");
    config.agent_roles.insert(
        "explorer".to_string(),
        AgentRoleConfig {
            enabled: None,
            description: Some("Explorer role".to_string()),
            config_file: Some(role_path),
            nickname_candidates: None,
        },
    );
    let thread_store = Arc::new(InMemoryThreadStore::default());
    let auth_manager = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("dummy"));
    let manager = ThreadManager::new(
        &config,
        auth_manager.clone(),
        crate::thread_manager::build_models_manager(&config, auth_manager),
        crate::CodexAppsToolsCache::default(),
        SessionSource::Exec,
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        empty_extension_registry(),
        Arc::new(crate::test_support::EmptyUserInstructionsProvider),
        /*analytics_events_client*/ None,
        crate::thread_manager::passthrough_image_store(),
        thread_store.clone(),
        /*agent_graph_store*/ None,
        uuid::Uuid::new_v4().to_string(),
        /*attestation_provider*/ None,
        /*external_time_provider*/ None,
    );
    let control = manager.agent_control();
    let harness = AgentControlHarness {
        _home: home,
        config,
        state_db: None,
        manager,
        control,
    };
    let (parent_thread_id, _parent_thread) = harness.start_thread().await;
    let agent_path = AgentPath::from_string("/root/explorer".to_string())
        .expect("test agent path should be valid");
    let mut child_config = harness.config.clone();
    crate::agent::role::apply_role_to_config(&mut child_config, Some("explorer"))
        .await
        .expect("apply explorer role to initial child");
    crate::agent::child_config::apply_read_only_role_permissions(&mut child_config)
        .expect("narrow initial child profile");

    // Modified by RenCrow: cold resume must not inherit the parent's model/effort.
    child_config.model = Some("gpt-5.1-codex-mini".to_string());
    child_config.model_reasoning_effort =
        Some(codex_protocol::openai_models::ReasoningEffort::Medium);
    let child_thread_id = harness
        .control
        .spawn_agent(
            child_config,
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: Some(agent_path.clone()),
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist");
    child_thread
        .session
        .ensure_rollout_materialized(PersistContext::Standard)
        .await;
    child_thread
        .session
        .flush_rollout()
        .await
        .expect("flush child rollout");
    let mut status_rx = harness
        .control
        .subscribe_status(child_thread_id)
        .await
        .expect("status subscription should succeed");
    if matches!(status_rx.borrow().clone(), AgentStatus::PendingInit) {
        timeout(Duration::from_secs(5), async {
            loop {
                status_rx
                    .changed()
                    .await
                    .expect("child status should advance past pending init");
                if !matches!(status_rx.borrow().clone(), AgentStatus::PendingInit) {
                    break;
                }
            }
        })
        .await
        .expect("child should initialize before shutdown");
    }
    let original_snapshot = child_thread.config_snapshot().await;
    let original_config = child_thread.session.get_config().await;
    assert_eq!(
        original_config.rencrow_tool_allowlist,
        Some(vec!["exec_command".to_string(), "view_image".to_string()])
    );
    assert!(original_config.rencrow_read_only);
    assert_eq!(
        original_config.permissions.permission_profile(),
        &expected_read_only_profile
    );
    assert_eq!(original_snapshot.model, "gpt-5.1-codex-mini");
    let original_nickname = original_snapshot
        .session_source
        .get_nickname()
        .expect("spawned sub-agent should have a nickname");
    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(stored_thread) = thread_store
                .read_thread(ReadThreadParams {
                    thread_id: child_thread_id,
                    include_archived: true,
                    include_history: false,
                })
                .await
                && stored_thread.model.as_deref() == Some("gpt-5.1-codex-mini")
                && stored_thread.reasoning_effort
                    == Some(codex_protocol::openai_models::ReasoningEffort::Medium)
                && stored_thread.agent_nickname.is_some()
                && stored_thread.agent_role.as_deref() == Some("explorer")
                && stored_thread.agent_path.as_deref() == Some(agent_path.as_str())
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child thread metadata should be persisted to sqlite before shutdown");

    let _ = harness
        .control
        .shutdown_live_agent(child_thread_id)
        .await
        .expect("child shutdown should submit");

    let resumed_thread_id = harness
        .control
        .resume_agent_from_rollout(
            harness.config.clone(),
            child_thread_id,
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            }),
        )
        .await
        .expect("resume should succeed");
    assert_eq!(resumed_thread_id, child_thread_id);

    let resumed_child = harness
        .manager
        .get_thread(resumed_thread_id)
        .await
        .expect("resumed child thread should exist");
    let resumed_snapshot = resumed_child.config_snapshot().await;
    let resumed_config = resumed_child.session.get_config().await;
    assert_eq!(
        resumed_config.rencrow_tool_allowlist,
        Some(vec!["exec_command".to_string(), "view_image".to_string()])
    );
    assert!(resumed_config.rencrow_read_only);
    assert_eq!(
        resumed_config.permissions.permission_profile(),
        &expected_read_only_profile
    );
    assert_eq!(resumed_snapshot.model, "gpt-5.1-codex-mini");
    assert_eq!(
        resumed_snapshot.reasoning_effort,
        Some(codex_protocol::openai_models::ReasoningEffort::Medium)
    );
    let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: resumed_parent_thread_id,
        depth: resumed_depth,
        agent_path: resumed_agent_path,
        agent_nickname: resumed_nickname,
        agent_role: resumed_role,
        ..
    }) = resumed_snapshot.session_source
    else {
        panic!("expected thread-spawn sub-agent source");
    };
    assert_eq!(resumed_parent_thread_id, parent_thread_id);
    assert_eq!(resumed_depth, 1);
    assert_eq!(resumed_agent_path, Some(agent_path));
    assert_eq!(resumed_nickname, Some(original_nickname));
    assert_eq!(resumed_role, Some("explorer".to_string()));

    let _ = harness
        .control
        .shutdown_live_agent(resumed_thread_id)
        .await
        .expect("resumed child shutdown should submit");
}

async fn install_completion_review_deadline_fixture(
    parent_session: &Arc<crate::session::session::Session>,
    reviewer_thread_id: ThreadId,
    reviewer_turn_id: &str,
    reviewer_role: &str,
    target_artifact_ref: &str,
    deadline_unix_ms: i64,
) {
    let completion_state: codex_history::task_context::CompletionState =
        serde_json::from_value(serde_json::json!({
            "contract_revision": 1,
            "conditions": [{
                "id": "AC-1",
                "revision": 1,
                "result": "The accepted artifact is reviewed",
                "scope": "repository",
                "verification": "Inspect the accepted artifact",
                "acceptance_criteria": "The review result is host-collected",
                "status": "open",
                "evidence": [],
                "unmet_reason": null
            }],
            "units": [{
                "id": "review-unit-1",
                "purpose": "Review task-a",
                "status": "running",
                "kind": "review",
                "condition_refs": ["AC-1"],
                "depends_on": [],
                "evidence": [],
                "task_refs": [],
                "review_target": {"task_id": "task-a", "task_revision": 1},
                "review_evidence": {
                    "reviewer_thread_id": reviewer_thread_id.to_string(),
                    "reviewer_turn_id": reviewer_turn_id,
                    "reviewer_role": reviewer_role,
                    "spawn_call_id": "review-spawn-call-1",
                    "deadline_unix_ms": deadline_unix_ms,
                    "deadline_escalation": null,
                    "deadline_safety_fingerprint": null,
                    "wait_result_ref": null,
                    "terminal_status": null,
                    "wait_call_id": null,
                    "target_task_id": "task-a",
                    "target_task_revision": 1,
                    "target_artifact_ref": target_artifact_ref
                },
                "review_launch": null,
                "review_decision_reason": null
            }],
            "current_unit": "review-unit-1",
            "failed_approaches": [],
            "blocker": null,
            "next_action": "Wait for the reviewer",
            "paused": false,
            "consumed_host_events": [],
            "units_completed_since_review": 0,
            "plan_review_at": null,
            "plan_reviews": [],
            "product_progress_at": null,
            "runtime_recovery_at": null,
            "activity_at": null
        }))
        .expect("completion fixture should deserialize");
    crate::session::tests::install_host_completion_fixture(
        parent_session.as_ref(),
        "root",
        completion_state,
    )
    .await
    .expect("host test fixture should bind the exact review generation");
}

async fn install_typed_completion_review_deadline_fixture(
    parent_session: &Arc<crate::session::session::Session>,
    reviewer_thread_id: ThreadId,
    reviewer_turn_id: &str,
    reviewer_role: &str,
    reviewer_model: &str,
    target_artifact_ref: &str,
    deadline_unix_ms: i64,
) {
    // Mirror the canonical Bound attempt written after the owner observes the child's actual
    // generation. The caller supplies that generation and the test-shortened host deadline.
    let mut completion_state: codex_history::task_context::CompletionState =
        serde_json::from_value(serde_json::json!({
            "contract_revision": 1,
            "conditions": [{
                "id": "AC-1",
                "revision": 1,
                "result": "The accepted artifact is reviewed",
                "scope": "repository",
                "verification": "Inspect the accepted artifact",
                "acceptance_criteria": "The review result is host-collected",
                "status": "open",
                "evidence": [],
                "unmet_reason": null
            }],
            "units": [{
                "id": "review-unit-1",
                "purpose": "Review task-a",
                "status": "ready",
                "kind": "review",
                "condition_refs": ["AC-1"],
                "depends_on": [],
                "evidence": [],
                "task_refs": [],
                "review_target": {"task_id": "task-a", "task_revision": 1},
                "review_evidence": null,
                "review_launch": null,
                "review_decision_reason": null,
                "review_state": null
            }],
            "current_unit": "review-unit-1",
            "failed_approaches": [],
            "blocker": null,
            "next_action": "Wait for the reviewer",
            "paused": false,
            "consumed_host_events": [],
            "units_completed_since_review": 0,
            "plan_review_at": null,
            "plan_reviews": [],
            "product_progress_at": null,
            "runtime_recovery_at": null,
            "activity_at": null
        }))
        .expect("typed completion fixture should deserialize");
    let condition_refs = completion_state.units[0].condition_refs.clone();
    let conditions_sha256 = codex_history::task_context::completion_condition_definitions_sha256(
        &completion_state,
        &condition_refs,
    )
    .expect("fixture review condition should have a canonical digest");
    let attempt: codex_history::task_context::CompletionReviewAttempt =
        serde_json::from_value(serde_json::json!({
            "attempt_id": "review-spawn-call-1",
            "contract_revision": completion_state.contract_revision,
            "condition_refs": condition_refs,
            "conditions_sha256": conditions_sha256,
            "status": "bound",
            "launch_unknown_reason": null,
            "consumed_retry_authorization": null,
            "imported_from": null,
            "reviewer_thread_id": reviewer_thread_id.to_string(),
            "reviewer_turn_id": reviewer_turn_id,
            "reviewer_role": reviewer_role,
            "reviewer_model": reviewer_model,
            "target_task_id": "task-a",
            "target_task_revision": 1,
            "target_artifact_ref": target_artifact_ref,
            "deadline_unix_ms": deadline_unix_ms,
            "deadline_escalation": null,
            "deadline_safety_fingerprint": null,
            "terminal_source": null,
            "wait_result_ref": null,
            "wait_call_id": null,
            "adoption_reason": null
        }))
        .expect("typed active attempt should deserialize");
    let unit = &mut completion_state.units[0];
    unit.review_state = Some(codex_history::task_context::CompletionReviewState {
        version: 1,
        obligation_unit_id: unit.id.clone(),
        active_attempt: Some(attempt),
        historical_failure: None,
        retry_reservation_prior_historical_failure: None,
        previous_attempt_ref: None,
        retry_authorization: None,
        withdrawal: None,
        revalidation: None,
    });
    *unit = codex_history::task_context::project_completion_review_state(unit)
        .expect("typed attempt should project the exact bound reviewer identity");
    crate::session::tests::install_host_completion_fixture(
        parent_session.as_ref(),
        "root",
        completion_state,
    )
    .await
    .expect("host test fixture should persist the exact typed review generation");
}

#[tokio::test]
async fn expired_completion_review_deadline_aborts_only_the_bound_readonly_generation() {
    const REVIEWER_ROLE: &str = "completion_reviewer";
    const WORKER_ROLE: &str = "worker";

    let server = start_mock_server().await;
    let (request_arrival_tx, mut request_arrival_rx) =
        tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(move |request: &wiremock::Request| {
            let body = request
                .body_json::<serde_json::Value>()
                .expect("Responses API request body should be JSON");
            request_arrival_tx
                .send(body)
                .expect("test should keep the request-arrival receiver open");
            ResponseTemplate::new(200).set_delay(Duration::from_secs(60))
        })
        .expect(2)
        .mount(&server)
        .await;

    let (home, mut config) = test_config().await;
    config.model_provider.base_url = Some(format!("{}/v1", server.uri()));
    config.model_provider.supports_websockets = false;
    config.rencrow_execution_guard = Some(codex_config::RencrowExecutionGuard {
        task_kind: Some(codex_config::RencrowTaskKind::ReadOnly),
        ..Default::default()
    });
    config.agent_roles.insert(
        REVIEWER_ROLE.to_string(),
        AgentRoleConfig {
            enabled: Some(true),
            description: Some("Read-only completion reviewer".into()),
            config_file: None,
            nickname_candidates: None,
        },
    );
    let harness = AgentControlHarness::new_with_config(home, config).await;
    assert!(
        harness.state_db.is_some(),
        "V1 cold resume requires the SQLite-backed agent graph store"
    );
    let (parent_thread_id, parent_thread) = harness.start_thread().await;
    let control = parent_thread.session.services.agent_control.clone();
    let (_accepted_review_workspace, target_artifact_ref) =
        record_accepted_review_target(&parent_thread.session).await;

    let reviewer_thread_id = control
        .spawn_agent_with_metadata(
            harness.config.clone(),
            text_input("Review the accepted artifact. Stay read-only."),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: Some(
                    AgentPath::root()
                        .join(REVIEWER_ROLE)
                        .expect("reviewer agent path"),
                ),
                agent_nickname: None,
                agent_role: Some(REVIEWER_ROLE.into()),
            })),
            SpawnAgentOptions {
                parent_thread_id: Some(parent_thread_id),
                ..Default::default()
            },
        )
        .await
        .expect("registered completion reviewer should start")
        .thread_id;
    assert_eq!(
        control
            .get_agent_metadata(reviewer_thread_id)
            .and_then(|metadata| metadata.agent_role),
        Some(REVIEWER_ROLE.to_string()),
        "parent-bound registry should retain the reviewer role"
    );
    let worker_thread_id = control
        .spawn_agent_with_metadata(
            harness.config.clone(),
            text_input("Inspect the test fixture."),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: Some(
                    AgentPath::root()
                        .join(WORKER_ROLE)
                        .expect("worker agent path"),
                ),
                agent_nickname: None,
                agent_role: Some(WORKER_ROLE.into()),
            })),
            SpawnAgentOptions {
                parent_thread_id: Some(parent_thread_id),
                ..Default::default()
            },
        )
        .await
        .expect("registered ordinary worker should start")
        .thread_id;

    let reviewer_thread = harness
        .manager
        .get_thread(reviewer_thread_id)
        .await
        .expect("reviewer child remains registered");
    let worker_thread = harness
        .manager
        .get_thread(worker_thread_id)
        .await
        .expect("worker child remains registered");
    let expected_multi_agent_version = Some(codex_protocol::protocol::MultiAgentVersion::V1);
    assert_eq!(
        parent_thread.multi_agent_version(),
        expected_multi_agent_version,
        "test parent should use the requested agent protocol version"
    );
    assert_eq!(
        reviewer_thread.multi_agent_version(),
        expected_multi_agent_version,
        "reviewer should use the requested agent protocol version"
    );
    assert_eq!(
        worker_thread.multi_agent_version(),
        expected_multi_agent_version,
        "ordinary worker should use the requested agent protocol version"
    );

    let (reviewer_turn_id, reviewer_status) =
        reviewer_thread.session.agent_status_generation().await;
    let reviewer_turn_id = reviewer_turn_id.expect("reviewer regular turn generation");
    assert!(!crate::agent::status::is_final(&reviewer_status));
    let (worker_turn_id, worker_status) = worker_thread.session.agent_status_generation().await;
    let worker_turn_id = worker_turn_id.expect("worker regular turn generation");
    assert!(!crate::agent::status::is_final(&worker_status));

    let mut arrived_turns = Vec::with_capacity(2);
    for _ in 0..2 {
        let request = request_arrival_rx
            .recv()
            .await
            .expect("each child turn should dispatch a Responses API request");
        let client_metadata = request
            .get("client_metadata")
            .and_then(serde_json::Value::as_object)
            .expect("Responses API request should carry client metadata");
        let thread_id = client_metadata
            .get("thread_id")
            .and_then(serde_json::Value::as_str)
            .expect("Responses API request should identify its thread");
        let turn_id = client_metadata
            .get("turn_id")
            .and_then(serde_json::Value::as_str)
            .expect("Responses API request should identify its turn");
        arrived_turns.push((thread_id.to_string(), turn_id.to_string()));
    }
    assert_eq!(
        arrived_turns.len(),
        2,
        "both child requests should be observed at the mock model"
    );
    assert!(
        arrived_turns.contains(&(reviewer_thread_id.to_string(), reviewer_turn_id.clone())),
        "reviewer request should belong to the exact active reviewer generation"
    );
    assert!(
        arrived_turns.contains(&(worker_thread_id.to_string(), worker_turn_id.clone())),
        "worker request should belong to the exact active worker generation"
    );

    let wrong_generation = format!("{reviewer_turn_id}-stale");
    let wrong_generation_result = control
        .abort_completion_review_turn_if_model_only(
            parent_thread_id,
            reviewer_thread_id,
            &wrong_generation,
            REVIEWER_ROLE,
            None,
        )
        .await;
    assert!(matches!(
        wrong_generation_result,
        crate::agent::CompletionReviewAbort::Unsafe { .. }
    ));
    assert_eq!(
        reviewer_thread
            .session
            .agent_status_generation()
            .await
            .0
            .as_deref(),
        Some(reviewer_turn_id.as_str()),
        "a stale deadline identity must not stop the active generation"
    );

    install_completion_review_deadline_fixture(
        &parent_thread.session,
        reviewer_thread_id,
        &reviewer_turn_id,
        REVIEWER_ROLE,
        &target_artifact_ref,
        chrono::Utc::now().timestamp_millis() - 1,
    )
    .await;

    parent_thread
        .session
        .enforce_due_completion_review_deadlines()
        .await;

    let first = parent_thread
        .session
        .rencrow_completion_state("root")
        .await
        .expect("review deadline outcome should persist");
    assert!(
        !first.paused,
        "deadline fixture is active before thread shutdown"
    );
    let deadline_evidence = first.units[0].review_evidence.as_ref();
    let deadline_reason =
        deadline_evidence.and_then(|evidence| evidence.deadline_escalation.as_deref());
    let deadline_fingerprint =
        deadline_evidence.and_then(|evidence| evidence.deadline_safety_fingerprint.as_deref());

    let (observed_reviewer_turn_id, reviewer_status) = control
        .get_agent_status_generation(reviewer_thread_id)
        .await
        .expect("reviewer status remains observable");
    assert_eq!(
        observed_reviewer_turn_id.as_deref(),
        Some(reviewer_turn_id.as_str())
    );
    assert!(
        matches!(
            reviewer_status,
            AgentStatus::Errored(ref reason) if reason == "ReviewEnded"
        ),
        "expected reviewer generation {reviewer_turn_id} to end with ReviewEnded; observed status: {reviewer_status:?}; persisted deadline escalation: {deadline_reason:?}; safety fingerprint: {deadline_fingerprint:?}"
    );
    let (observed_worker_turn_id, worker_status) = control
        .get_agent_status_generation(worker_thread_id)
        .await
        .expect("ordinary worker status remains observable");
    assert_eq!(
        observed_worker_turn_id.as_deref(),
        Some(worker_turn_id.as_str())
    );
    assert!(!crate::agent::status::is_final(&worker_status));

    assert_eq!(
        first.units[0].status,
        codex_history::task_context::UnitStatus::Failed
    );
    let evidence = first.units[0]
        .review_evidence
        .as_ref()
        .expect("review generation evidence remains bound");
    assert_eq!(evidence.reviewer_turn_id, reviewer_turn_id);
    assert_eq!(evidence.wait_result_ref, None);
    assert!(
        evidence
            .deadline_escalation
            .as_deref()
            .is_some_and(|reason| reason.contains("exact model-only turn was stopped"))
    );
    let fingerprint = evidence
        .deadline_safety_fingerprint
        .as_deref()
        .expect("durable deadline outcome has a safety fingerprint");
    assert_eq!(fingerprint.len(), 64);
    assert!(fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(
        first
            .next_action
            .as_deref()
            .is_some_and(|action| action.contains("Do not wait for or resubmit the same reviewer"))
    );
    assert!(
        !parent_thread
            .session
            .has_pending_completion_review_deadline()
            .await
    );

    let reviewer_deadline_escalations = parent_thread
        .session
        .completion_review_deadline_escalations(&[reviewer_thread_id])
        .await;
    assert_eq!(
        reviewer_deadline_escalations
            .get(&reviewer_thread_id)
            .map(|(turn_id, _)| turn_id.as_str()),
        Some(reviewer_turn_id.as_str())
    );

    let reviewer_send_error = control
        .send_input(
            reviewer_thread_id,
            text_input("Please continue the expired review."),
            Default::default(),
        )
        .await
        .expect_err("same-generation reviewer input must be withheld after escalation");
    assert!(matches!(
        reviewer_send_error.details(),
        CodexErrorDetails::InvalidRequest(message)
            if message.contains("completion reviewer deadline expired")
                && message.contains("input was withheld")
    ));
    let (reviewer_turn_after_send, reviewer_status_after_send) = control
        .get_agent_status_generation(reviewer_thread_id)
        .await
        .expect("reviewer stays observable after denied input");
    assert_eq!(
        reviewer_turn_after_send.as_deref(),
        Some(reviewer_turn_id.as_str())
    );
    assert!(matches!(
        reviewer_status_after_send,
        AgentStatus::Errored(ref reason) if reason == "ReviewEnded"
    ));

    let worker_submission = control
        .send_input(
            worker_thread_id,
            text_input("Continue the ordinary worker task."),
            Default::default(),
        )
        .await
        .expect("ordinary worker steering must remain allowed");
    assert!(!worker_submission.is_empty());
    let (worker_turn_after_send, worker_status_after_send) = control
        .get_agent_status_generation(worker_thread_id)
        .await
        .expect("ordinary worker stays observable after steering");
    assert_eq!(
        worker_turn_after_send.as_deref(),
        Some(worker_turn_id.as_str())
    );
    assert!(!crate::agent::status::is_final(&worker_status_after_send));

    reviewer_thread.ensure_rollout_materialized().await;
    reviewer_thread
        .flush_rollout()
        .await
        .expect("ReviewEnded rollout should be flushed");
    let stored = reviewer_thread
        .read_thread(
            /*include_archived*/ true, /*include_history*/ true,
        )
        .await
        .expect("read durable reviewer history");
    assert!(stored.history.is_some_and(|history| {
        history.items.iter().any(|item| {
            matches!(
                item,
                RolloutItem::EventMsg(EventMsg::TurnAborted(event))
                    if event.turn_id.as_deref() == Some(reviewer_turn_id.as_str())
                        && event.reason == TurnAbortReason::ReviewEnded
            )
        })
    }));

    parent_thread
        .session
        .enforce_due_completion_review_deadlines()
        .await;
    let second = parent_thread
        .session
        .rencrow_completion_state("root")
        .await
        .expect("repeated deadline enforcement should remain observable");
    assert_eq!(
        second, first,
        "same expired generation is not escalated twice"
    );

    assert!(
        worker_thread
            .session
            .abort_turn_if_active(&worker_turn_id, TurnAbortReason::Interrupted)
            .await,
        "test cleanup should stop only the still-active worker generation"
    );

    // This is an isolated V1 Core integration path: the delayed Responses API
    // mock above intentionally leaves the reviewer unanswered; no external model
    // or gateway participates in this timeout and cold-resume regression.
    persist_thread_for_tree_resume(&parent_thread, "parent persisted after review timeout").await;
    persist_thread_for_tree_resume(&reviewer_thread, "reviewer persisted after ReviewEnded").await;
    let shutdown = harness
        .manager
        .shutdown_all_threads_bounded(Duration::from_secs(5))
        .await;
    assert!(shutdown.submit_failed.is_empty());
    assert!(shutdown.timed_out.is_empty());

    let resumed_manager = ThreadManager::with_models_provider_home_and_state_for_tests(
        CodexAuth::from_api_key("dummy"),
        harness.config.model_provider.clone(),
        harness.config.codex_home.to_path_buf(),
        std::sync::Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        harness.state_db.clone(),
    );
    let resumed_control = resumed_manager.agent_control();
    assert_eq!(
        resumed_control
            .resume_agent_from_rollout(
                harness.config.clone(),
                parent_thread_id,
                SessionSource::Exec,
            )
            .await
            .expect("parent cold resume should succeed"),
        parent_thread_id
    );
    assert!(
        resumed_control
            .ensure_agent_known(reviewer_thread_id)
            .is_ok(),
        "V1 tree resume should restore the persisted reviewer identity"
    );
    let resumed_parent = resumed_manager
        .get_thread(parent_thread_id)
        .await
        .expect("resumed parent remains loaded");
    let resumed_reviewer = resumed_manager
        .get_thread(reviewer_thread_id)
        .await
        .expect("V1 tree resume should reload the reviewer child");
    assert_eq!(
        resumed_reviewer.multi_agent_version(),
        Some(codex_protocol::protocol::MultiAgentVersion::V1)
    );
    let (resumed_reviewer_turn, resumed_reviewer_status) = resumed_control
        .get_agent_status_generation(reviewer_thread_id)
        .await
        .expect("resumed reviewer generation should remain observable");
    assert_eq!(
        resumed_reviewer_turn.as_deref(),
        Some(evidence.reviewer_turn_id.as_str())
    );
    assert!(matches!(
        resumed_reviewer_status,
        AgentStatus::Errored(ref reason) if reason == "ReviewEnded"
    ));
    let resumed_state = resumed_parent
        .session
        .rencrow_completion_state("root")
        .await
        .expect("deadline outcome should survive parent cold resume");
    assert!(resumed_state.paused, "unfinished parent pauses on shutdown");
    let mut expected_after_shutdown = first.clone();
    expected_after_shutdown.paused = true;
    assert_eq!(resumed_state, expected_after_shutdown);
    assert_eq!(
        resumed_state.units[0]
            .review_evidence
            .as_ref()
            .and_then(|evidence| evidence.wait_result_ref.as_deref()),
        None,
        "a timed-out reviewer without a result must not be represented as collected"
    );
    assert!(
        !resumed_parent
            .session
            .has_pending_completion_review_deadline()
            .await,
        "a terminally escalated generation must not become pending again after resume"
    );

    let retry_result = resumed_control
        .send_input(
            reviewer_thread_id,
            text_input("Retry the same expired completion review generation."),
            Default::default(),
        )
        .await
        .expect_err("cold resume must reject resubmitting the uncollected reviewer generation");
    assert!(matches!(
        retry_result.details(),
        CodexErrorDetails::InvalidRequest(message)
            if message.contains("completion reviewer deadline expired")
                && message.contains("input was withheld")
    ));
    assert!(
        request_arrival_rx.try_recv().is_err(),
        "the rejected follow-up must not dispatch another model request"
    );

    // Exercise the actual V1 wait handler after resume. This collects the terminal
    // ReviewEnded status into the parent's durable review result, while preserving
    // the earlier exact abort event as the source of failure evidence.
    let wait_call_id = "cold-resume-review-wait";
    let wait_turn = resumed_parent.session.new_default_turn().await;
    let wait_payload = ToolPayload::Function {
        arguments: serde_json::json!({
            "targets": [reviewer_thread_id.to_string()],
            "timeout_ms": 1000
        })
        .to_string(),
    };
    let wait_output = crate::tools::handlers::multi_agents::WaitAgentHandler::default()
        .handle(ToolInvocation {
            session: std::sync::Arc::clone(&resumed_parent.session),
            step_context: StepContext::for_test(std::sync::Arc::clone(&wait_turn)),
            turn: wait_turn,
            cancellation_token: CancellationToken::new(),
            tracker: std::sync::Arc::new(tokio::sync::Mutex::new(
                crate::turn_diff_tracker::TurnDiffTracker::default(),
            )),
            call_id: wait_call_id.to_string(),
            tool_name: codex_tools::ToolName::namespaced(
                crate::tools::handlers::multi_agents_spec::MULTI_AGENT_V1_NAMESPACE,
                "wait_agent",
            ),
            source: ToolCallSource::Direct,
            payload: wait_payload,
        })
        .await
        .expect("native wait_agent should collect the resumed terminal reviewer");
    let wait_result: serde_json::Value = serde_json::from_str(
        &crate::tools::context::ToolOutput::log_output(wait_output.as_ref()),
    )
    .expect("native wait_agent result should be JSON");
    assert_eq!(wait_result["timed_out"], false);
    let wait_statuses: std::collections::HashMap<String, AgentStatus> =
        serde_json::from_value(wait_result["status"].clone())
            .expect("native wait_agent should report terminal statuses");
    assert!(
        wait_statuses.values().any(
            |status| matches!(status, AgentStatus::Errored(reason) if reason == "ReviewEnded")
        )
    );
    let collected_state = resumed_parent
        .session
        .rencrow_completion_state("root")
        .await
        .expect("native wait result should update the parent review state");
    assert!(
        collected_state.paused,
        "cold-resume wait collection must not unpause the shutdown parent"
    );
    let collected_evidence = collected_state.units[0]
        .review_evidence
        .as_ref()
        .expect("review evidence should remain available after collection");
    assert_eq!(
        collected_state.units[0].status,
        codex_history::task_context::UnitStatus::Failed
    );
    assert!(collected_evidence.wait_result_ref.is_some());
    assert_eq!(
        collected_evidence.wait_call_id.as_deref(),
        Some(wait_call_id)
    );

    let resumed_abort = resumed_control
        .persisted_completion_review_abort_evidence(
            parent_thread_id,
            reviewer_thread_id,
            &evidence.reviewer_turn_id,
            REVIEWER_ROLE,
        )
        .await
        .expect("the exact ReviewEnded event remains collectable after cold resume");
    assert_eq!(
        resumed_abort.event.turn_id.as_deref(),
        Some(evidence.reviewer_turn_id.as_str())
    );
    assert_eq!(resumed_abort.owner.thread_id, reviewer_thread_id);
    assert_eq!(resumed_abort.owner.parent_thread_id, Some(parent_thread_id));
    assert_eq!(
        resumed_abort.owner.agent_role.as_deref(),
        Some(REVIEWER_ROLE)
    );
}

#[tokio::test]
async fn wait_agent_enforces_live_review_deadline_and_collects_once() {
    const REVIEWER_ROLE: &str = "completion_reviewer";

    let server = start_mock_server().await;
    let (request_arrival_tx, mut request_arrival_rx) =
        tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(move |request: &wiremock::Request| {
            let body = request
                .body_json::<serde_json::Value>()
                .expect("Responses API request body should be JSON");
            request_arrival_tx
                .send(body)
                .expect("test should keep the request-arrival receiver open");
            ResponseTemplate::new(200).set_delay(Duration::from_secs(60))
        })
        .expect(1)
        .mount(&server)
        .await;

    let (home, mut config) = test_config().await;
    config.model_provider.base_url = Some(format!("{}/v1", server.uri()));
    config.model_provider.supports_websockets = false;
    config.rencrow_execution_guard = Some(codex_config::RencrowExecutionGuard {
        task_kind: Some(codex_config::RencrowTaskKind::ReadOnly),
        ..Default::default()
    });
    config.agent_roles.insert(
        REVIEWER_ROLE.to_string(),
        AgentRoleConfig {
            enabled: Some(true),
            description: Some("Read-only completion reviewer".into()),
            config_file: None,
            nickname_candidates: None,
        },
    );
    let harness = AgentControlHarness::new_with_config(home, config).await;
    assert!(
        harness.state_db.is_some(),
        "cold resume requires the SQLite-backed agent graph store"
    );
    let (parent_thread_id, parent_thread) = harness.start_thread().await;
    let control = parent_thread.session.services.agent_control.clone();
    let (_accepted_review_workspace, target_artifact_ref) =
        record_accepted_review_target(&parent_thread.session).await;

    let reviewer_thread_id = control
        .spawn_agent_with_metadata(
            harness.config.clone(),
            text_input("Review the accepted artifact. Stay read-only."),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: Some(
                    AgentPath::root()
                        .join(REVIEWER_ROLE)
                        .expect("reviewer agent path"),
                ),
                agent_nickname: None,
                agent_role: Some(REVIEWER_ROLE.into()),
            })),
            SpawnAgentOptions {
                parent_thread_id: Some(parent_thread_id),
                ..Default::default()
            },
        )
        .await
        .expect("registered completion reviewer should start")
        .thread_id;
    let reviewer_thread = harness
        .manager
        .get_thread(reviewer_thread_id)
        .await
        .expect("reviewer child remains registered");
    let mut initial_thread_ids = harness.manager.list_thread_ids().await;
    initial_thread_ids.sort_by_key(std::string::ToString::to_string);
    let mut expected_initial_thread_ids = vec![parent_thread_id, reviewer_thread_id];
    expected_initial_thread_ids.sort_by_key(std::string::ToString::to_string);
    assert_eq!(
        initial_thread_ids, expected_initial_thread_ids,
        "isolated manager should contain only the parent and reviewer"
    );
    assert_eq!(
        parent_thread.multi_agent_version(),
        Some(codex_protocol::protocol::MultiAgentVersion::V1)
    );
    assert_eq!(
        reviewer_thread.multi_agent_version(),
        Some(codex_protocol::protocol::MultiAgentVersion::V1)
    );
    let (reviewer_turn_id, reviewer_status) =
        reviewer_thread.session.agent_status_generation().await;
    let reviewer_turn_id = reviewer_turn_id.expect("reviewer regular turn generation");
    assert!(!crate::agent::status::is_final(&reviewer_status));

    let request = timeout(Duration::from_secs(5), request_arrival_rx.recv())
        .await
        .expect("reviewer request should arrive at the loopback mock")
        .expect("reviewer request should remain observable");
    let metadata = request["client_metadata"]
        .as_object()
        .expect("Responses API request should carry client metadata");
    let reviewer_thread_id_string = reviewer_thread_id.to_string();
    assert_eq!(
        metadata
            .get("thread_id")
            .and_then(serde_json::Value::as_str),
        Some(reviewer_thread_id_string.as_str())
    );
    assert_eq!(
        metadata.get("turn_id").and_then(serde_json::Value::as_str),
        Some(reviewer_turn_id.as_str())
    );
    assert!(
        request_arrival_rx.try_recv().is_err(),
        "one reviewer generation should produce exactly one initial model request"
    );

    let deadline_unix_ms = chrono::Utc::now().timestamp_millis() + 2_500;
    let reviewer_model = reviewer_thread.config_snapshot().await.model;
    install_typed_completion_review_deadline_fixture(
        &parent_thread.session,
        reviewer_thread_id,
        &reviewer_turn_id,
        REVIEWER_ROLE,
        &reviewer_model,
        &target_artifact_ref,
        deadline_unix_ms,
    )
    .await;
    assert_eq!(
        parent_thread
            .session
            .next_completion_review_deadline(&[reviewer_thread_id])
            .await,
        Some(deadline_unix_ms),
        "the host deadline should be projected onto this exact reviewer"
    );
    let bound_review = parent_thread
        .session
        .rencrow_completion_state("root")
        .await
        .expect("typed review fixture should be installed");
    let bound_attempt = bound_review.units[0]
        .review_state
        .as_ref()
        .and_then(|review| review.active_attempt.as_ref())
        .expect("live deadline fixture should use the canonical active attempt");
    assert_eq!(
        bound_attempt.status,
        codex_history::task_context::CompletionReviewAttemptStatus::Bound
    );
    assert_eq!(bound_attempt.attempt_id, "review-spawn-call-1");
    assert_eq!(
        bound_attempt.reviewer_thread_id.as_deref(),
        Some(reviewer_thread_id_string.as_str())
    );
    assert_eq!(
        bound_attempt.reviewer_turn_id.as_deref(),
        Some(reviewer_turn_id.as_str())
    );
    assert_eq!(bound_attempt.deadline_unix_ms, Some(deadline_unix_ms));

    let wait_call_id = "live-review-deadline-wait";
    let wait_turn = parent_thread.session.new_default_turn().await;
    let wait_payload = ToolPayload::Function {
        arguments: serde_json::json!({
            "targets": [reviewer_thread_id.to_string()],
            "timeout_ms": 30_000
        })
        .to_string(),
    };
    let remaining_ms = deadline_unix_ms.saturating_sub(chrono::Utc::now().timestamp_millis());
    assert!(
        remaining_ms >= 1_000,
        "test must enter wait well before the deadline"
    );
    let minimum_wait =
        Duration::from_millis(remaining_ms as u64).saturating_sub(Duration::from_millis(100));
    let wait_started_at = std::time::Instant::now();
    let wait_output = timeout(
        Duration::from_secs(10),
        crate::tools::handlers::multi_agents::WaitAgentHandler::default().handle(ToolInvocation {
            session: std::sync::Arc::clone(&parent_thread.session),
            step_context: StepContext::for_test(std::sync::Arc::clone(&wait_turn)),
            turn: wait_turn,
            cancellation_token: CancellationToken::new(),
            tracker: std::sync::Arc::new(tokio::sync::Mutex::new(
                crate::turn_diff_tracker::TurnDiffTracker::default(),
            )),
            call_id: wait_call_id.to_string(),
            tool_name: codex_tools::ToolName::namespaced(
                crate::tools::handlers::multi_agents_spec::MULTI_AGENT_V1_NAMESPACE,
                "wait_agent",
            ),
            source: ToolCallSource::Direct,
            payload: wait_payload,
        }),
    )
    .await
    .expect("wait_agent should return after the bounded review deadline")
    .expect("wait_agent should collect the deadline terminal result");
    assert!(
        wait_started_at.elapsed() >= minimum_wait,
        "wait_agent must remain pending until the live deadline expires"
    );
    let wait_result: serde_json::Value = serde_json::from_str(
        &crate::tools::context::ToolOutput::log_output(wait_output.as_ref()),
    )
    .expect("wait_agent result should be JSON");
    assert_eq!(wait_result["timed_out"], false);
    let wait_statuses: std::collections::HashMap<String, AgentStatus> =
        serde_json::from_value(wait_result["status"].clone())
            .expect("wait_agent should report the terminal reviewer status");
    assert_eq!(wait_statuses.len(), 1);
    assert!(
        wait_statuses.values().any(
            |status| matches!(status, AgentStatus::Errored(reason) if reason == "ReviewEnded")
        )
    );
    let (collected_turn_id, reviewer_status) = control
        .get_agent_status_generation(reviewer_thread_id)
        .await
        .expect("reviewer terminal generation should remain observable");
    assert_eq!(
        collected_turn_id.as_deref(),
        Some(reviewer_turn_id.as_str())
    );
    assert!(matches!(
        reviewer_status,
        AgentStatus::Errored(ref reason) if reason == "ReviewEnded"
    ));
    assert!(
        request_arrival_rx.try_recv().is_err(),
        "deadline enforcement and collection must not dispatch a second reviewer request"
    );

    let collected_state = parent_thread
        .session
        .rencrow_completion_state("root")
        .await
        .expect("deadline and wait receipt should persist in host completion state");
    assert!(
        !collected_state.paused,
        "deadline fixture is active before thread shutdown"
    );
    assert_eq!(
        collected_state.units[0].status,
        codex_history::task_context::UnitStatus::Failed
    );
    let evidence = collected_state.units[0]
        .review_evidence
        .as_ref()
        .expect("collected review evidence should remain available");
    assert_eq!(evidence.reviewer_turn_id, reviewer_turn_id);
    assert!(evidence.wait_result_ref.is_some());
    assert_eq!(evidence.wait_call_id.as_deref(), Some(wait_call_id));
    assert!(
        evidence
            .deadline_escalation
            .as_deref()
            .is_some_and(|reason| reason.contains("exact model-only turn was stopped"))
    );
    let fingerprint = evidence
        .deadline_safety_fingerprint
        .as_deref()
        .expect("deadline terminal should persist its safety fingerprint");
    assert_eq!(fingerprint.len(), 64);
    assert!(fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(
        !parent_thread
            .session
            .has_pending_completion_review_deadline()
            .await,
        "collected terminal review should not leave a pending deadline"
    );

    reviewer_thread.ensure_rollout_materialized().await;
    reviewer_thread
        .flush_rollout()
        .await
        .expect("ReviewEnded event should be flushed");
    let stored = reviewer_thread
        .read_thread(
            /*include_archived*/ true, /*include_history*/ true,
        )
        .await
        .expect("read durable reviewer history");
    let review_ended_event_count = stored
        .history
        .expect("reviewer history should be present after flush")
        .items
        .iter()
        .filter(|item| {
            matches!(
                item,
                RolloutItem::EventMsg(EventMsg::TurnAborted(event))
                    if event.turn_id.as_deref() == Some(reviewer_turn_id.as_str())
                        && event.reason == TurnAbortReason::ReviewEnded
            )
        })
        .count();
    assert_eq!(
        review_ended_event_count, 1,
        "the exact reviewer generation should have one durable ReviewEnded event"
    );

    parent_thread.ensure_rollout_materialized().await;
    parent_thread
        .flush_rollout()
        .await
        .expect("parent completion snapshot should be flushed before cold resume");
    let shutdown = harness
        .manager
        .shutdown_all_threads_bounded(Duration::from_secs(5))
        .await;
    assert!(shutdown.submit_failed.is_empty());
    assert!(shutdown.timed_out.is_empty());

    let resumed_manager = ThreadManager::with_models_provider_home_and_state_for_tests(
        CodexAuth::from_api_key("dummy"),
        harness.config.model_provider.clone(),
        harness.config.codex_home.to_path_buf(),
        std::sync::Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        harness.state_db.clone(),
    );
    let resumed_control = resumed_manager.agent_control();
    assert_eq!(
        resumed_control
            .resume_agent_from_rollout(
                harness.config.clone(),
                parent_thread_id,
                SessionSource::Exec,
            )
            .await
            .expect("parent cold resume should succeed"),
        parent_thread_id
    );
    assert!(
        resumed_control
            .ensure_agent_known(reviewer_thread_id)
            .is_ok()
    );
    let mut resumed_thread_ids = resumed_manager.list_thread_ids().await;
    resumed_thread_ids.sort_by_key(std::string::ToString::to_string);
    let mut expected_resumed_thread_ids = vec![parent_thread_id, reviewer_thread_id];
    expected_resumed_thread_ids.sort_by_key(std::string::ToString::to_string);
    assert_eq!(
        resumed_thread_ids, expected_resumed_thread_ids,
        "cold resume should keep exactly the parent and existing reviewer threads"
    );
    let resumed_parent = resumed_manager
        .get_thread(parent_thread_id)
        .await
        .expect("resumed parent remains loaded");
    let resumed_reviewer = resumed_manager
        .get_thread(reviewer_thread_id)
        .await
        .expect("cold resume should restore the collected reviewer child");
    assert_eq!(
        resumed_reviewer.multi_agent_version(),
        Some(codex_protocol::protocol::MultiAgentVersion::V1)
    );
    let (resumed_reviewer_turn, resumed_reviewer_status) = resumed_control
        .get_agent_status_generation(reviewer_thread_id)
        .await
        .expect("resumed reviewer generation should remain observable");
    assert_eq!(
        resumed_reviewer_turn.as_deref(),
        Some(reviewer_turn_id.as_str())
    );
    assert!(matches!(
        resumed_reviewer_status,
        AgentStatus::Errored(ref reason) if reason == "ReviewEnded"
    ));
    let resumed_state = resumed_parent
        .session
        .rencrow_completion_state("root")
        .await
        .expect("deadline and collected wait receipt should survive cold resume");
    assert!(resumed_state.paused, "unfinished parent pauses on shutdown");
    let mut expected_after_shutdown = collected_state.clone();
    expected_after_shutdown.paused = true;
    assert_eq!(resumed_state, expected_after_shutdown);
    let resumed_evidence = resumed_state.units[0]
        .review_evidence
        .as_ref()
        .expect("cold-resumed review evidence should remain available");
    assert_eq!(resumed_evidence.reviewer_turn_id, reviewer_turn_id);
    assert!(resumed_evidence.wait_result_ref.is_some());
    assert_eq!(resumed_evidence.wait_call_id.as_deref(), Some(wait_call_id));
    assert!(
        !resumed_parent
            .session
            .has_pending_completion_review_deadline()
            .await,
        "collected ReviewEnded generation must not become pending after cold resume"
    );
    let resumed_abort = resumed_control
        .persisted_completion_review_abort_evidence(
            parent_thread_id,
            reviewer_thread_id,
            &reviewer_turn_id,
            REVIEWER_ROLE,
        )
        .await
        .expect("exact ReviewEnded evidence should remain durable after cold resume");
    assert_eq!(
        resumed_abort.event.turn_id.as_deref(),
        Some(reviewer_turn_id.as_str())
    );
    assert_eq!(resumed_abort.owner.thread_id, reviewer_thread_id);
    assert_eq!(resumed_abort.owner.parent_thread_id, Some(parent_thread_id));
    assert_eq!(
        resumed_abort.owner.agent_role.as_deref(),
        Some(REVIEWER_ROLE)
    );
    assert!(
        request_arrival_rx.try_recv().is_err(),
        "cold resume must not start or send another reviewer generation"
    );
    let resumed_shutdown = resumed_manager
        .shutdown_all_threads_bounded(Duration::from_secs(5))
        .await;
    assert!(resumed_shutdown.submit_failed.is_empty());
    assert!(resumed_shutdown.timed_out.is_empty());
}

#[tokio::test]
async fn role_security_overlay_preserves_resume_model_and_instructions() {
    let (home, mut config) = test_config().await;
    config.model = Some("gpt-5.6-sol".to_string());
    config.developer_instructions = Some("caller instructions".to_string());
    config.service_tier = Some("default".to_string());
    config.rencrow_tool_allowlist = Some(vec![
        "exec_command".to_string(),
        "apply_patch".to_string(),
        "view_image".to_string(),
    ]);
    let role_path = home.path().join("security-overlay-role.toml");
    tokio::fs::write(
        &role_path,
        r#"developer_instructions = "role instructions"
model = "gpt-5.6-luna"
service_tier = "priority"
rencrow_tool_allowlist = ["exec_command", "view_image"]
rencrow_read_only = true
"#,
    )
    .await
    .expect("write role config");
    config.agent_roles.insert(
        "custom".to_string(),
        AgentRoleConfig {
            enabled: None,
            description: Some("custom role".to_string()),
            config_file: Some(role_path),
            nickname_candidates: None,
        },
    );

    crate::agent::role::apply_role_security_to_config(&mut config, Some("custom"))
        .await
        .expect("apply security role overlay");

    assert_eq!(
        (
            config.model,
            config.developer_instructions,
            config.service_tier,
        ),
        (
            Some("gpt-5.6-sol".to_string()),
            Some("caller instructions".to_string()),
            Some("default".to_string()),
        )
    );
    assert_eq!(
        config.rencrow_tool_allowlist,
        Some(vec!["exec_command".to_string(), "view_image".to_string()])
    );
    assert!(config.rencrow_read_only);
}

#[tokio::test]
async fn resume_agent_from_rollout_reads_archived_rollout_path() {
    let harness = AgentControlHarness::new().await;
    let child_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello"),
            /*session_source*/ None,
        )
        .await
        .expect("child spawn should succeed");

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist");
    persist_thread_for_tree_resume(&child_thread, "persist before archiving").await;
    let _ = harness
        .control
        .shutdown_live_agent(child_thread_id)
        .await
        .expect("child shutdown should succeed");
    let store = LocalThreadStore::new(
        LocalThreadStoreConfig::from_config(&harness.config),
        harness.state_db.clone(),
    );
    store
        .archive_thread(ArchiveThreadParams {
            thread_id: child_thread_id,
        })
        .await
        .expect("child thread should archive");

    let resumed_thread_id = harness
        .control
        .resume_agent_from_rollout(harness.config.clone(), child_thread_id, SessionSource::Exec)
        .await
        .expect("resume should find archived rollout");
    assert_eq!(resumed_thread_id, child_thread_id);

    let _ = harness
        .control
        .shutdown_live_agent(child_thread_id)
        .await
        .expect("resumed child shutdown should succeed");
}

#[tokio::test]
async fn resume_agent_from_paginated_rollout_loads_model_context() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, parent_thread) = harness.start_paginated_thread().await;
    let child_thread_id = harness
        .spawn_anonymous_child(
            parent_thread_id,
            SpawnAgentOptions {
                parent_thread_id: Some(parent_thread_id),
                ..Default::default()
            },
        )
        .await;
    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist");
    assert_eq!(
        child_thread.config_snapshot().await.history_mode,
        ThreadHistoryMode::Paginated
    );
    persist_thread_for_tree_resume(&child_thread, "persist before resume").await;
    let _ = harness
        .control
        .shutdown_live_agent(child_thread_id)
        .await
        .expect("child shutdown should succeed");

    let resumed_thread_id = harness
        .control
        .resume_agent_from_rollout(harness.config.clone(), child_thread_id, SessionSource::Exec)
        .await
        .expect("resume should load paginated model context");
    assert_eq!(resumed_thread_id, child_thread_id);
    let resumed_thread = harness
        .manager
        .get_thread(resumed_thread_id)
        .await
        .expect("resumed child thread should exist");
    assert!(
        history_contains_text(
            resumed_thread.session.clone_history().await.raw_items(),
            "persist before resume",
        ),
        "resumed child should keep its persisted model context"
    );

    let _ = harness
        .control
        .shutdown_live_agent(child_thread_id)
        .await
        .expect("resumed child shutdown should succeed");
    let _ = parent_thread
        .submit(Op::Shutdown {})
        .await
        .expect("parent shutdown should submit");
}

#[tokio::test]
async fn list_agent_subtree_thread_ids_includes_anonymous_and_closed_descendants() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, _parent_thread) = harness.start_thread().await;
    let worker_path = AgentPath::root().join("worker").expect("worker path");
    let reviewer_path = AgentPath::root().join("reviewer").expect("reviewer path");

    let worker_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello worker"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: Some(worker_path.clone()),
                agent_nickname: None,
                agent_role: Some("worker".to_string()),
            })),
        )
        .await
        .expect("worker spawn should succeed");
    let worker_child_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello worker child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: worker_thread_id,
                depth: 2,
                agent_path: Some(
                    worker_path
                        .join("child")
                        .expect("worker child path should be valid"),
                ),
                agent_nickname: None,
                agent_role: Some("worker".to_string()),
            })),
        )
        .await
        .expect("worker child spawn should succeed");
    let no_path_child_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello anonymous child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: worker_thread_id,
                depth: 2,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("worker".to_string()),
            })),
        )
        .await
        .expect("no-path child spawn should succeed");
    let no_path_grandchild_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello anonymous grandchild"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: no_path_child_thread_id,
                depth: 3,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("worker".to_string()),
            })),
        )
        .await
        .expect("no-path grandchild spawn should succeed");
    let _reviewer_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello reviewer"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: Some(reviewer_path),
                agent_nickname: None,
                agent_role: Some("reviewer".to_string()),
            })),
        )
        .await
        .expect("reviewer spawn should succeed");

    let _ = harness
        .control
        .shutdown_live_agent(no_path_grandchild_thread_id)
        .await
        .expect("no-path grandchild shutdown should succeed");

    let mut worker_subtree_thread_ids = harness
        .manager
        .list_agent_subtree_thread_ids(worker_thread_id)
        .await
        .expect("worker subtree thread ids should load");
    worker_subtree_thread_ids.sort_by_key(ToString::to_string);
    let mut expected_worker_subtree_thread_ids = vec![
        worker_thread_id,
        worker_child_thread_id,
        no_path_child_thread_id,
        no_path_grandchild_thread_id,
    ];
    expected_worker_subtree_thread_ids.sort_by_key(ToString::to_string);
    assert_eq!(
        worker_subtree_thread_ids,
        expected_worker_subtree_thread_ids
    );

    let mut no_path_child_subtree_thread_ids = harness
        .manager
        .list_agent_subtree_thread_ids(no_path_child_thread_id)
        .await
        .expect("no-path subtree thread ids should load");
    no_path_child_subtree_thread_ids.sort_by_key(ToString::to_string);
    let mut expected_no_path_child_subtree_thread_ids =
        vec![no_path_child_thread_id, no_path_grandchild_thread_id];
    expected_no_path_child_subtree_thread_ids.sort_by_key(ToString::to_string);
    assert_eq!(
        no_path_child_subtree_thread_ids,
        expected_no_path_child_subtree_thread_ids
    );
}

#[tokio::test]
async fn list_agent_subtree_thread_ids_finds_live_descendants_of_unloaded_root() {
    let (_home, config) = test_config().await;
    let manager = ThreadManager::with_models_provider_home_and_state_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        std::sync::Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        /*state_db*/ None,
    );
    let control = manager.agent_control();
    let parent_thread_id = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("parent should start")
        .thread_id;

    let child_thread_id = control
        .spawn_agent(
            config.clone(),
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");
    let grandchild_thread_id = control
        .spawn_agent(
            config,
            text_input("hello grandchild"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: child_thread_id,
                depth: 2,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("worker".to_string()),
            })),
        )
        .await
        .expect("grandchild spawn should succeed");

    manager.remove_thread(&parent_thread_id).await;

    let mut subtree_thread_ids = manager
        .list_agent_subtree_thread_ids(parent_thread_id)
        .await
        .expect("live subtree should load");
    subtree_thread_ids.sort_by_key(ToString::to_string);
    let mut expected_subtree_thread_ids =
        vec![parent_thread_id, child_thread_id, grandchild_thread_id];
    expected_subtree_thread_ids.sort_by_key(ToString::to_string);

    assert_eq!(subtree_thread_ids, expected_subtree_thread_ids);
}

#[tokio::test]
async fn shutdown_agent_tree_closes_live_descendants() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, _parent_thread) = harness.start_thread().await;

    let child_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");
    let grandchild_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello grandchild"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: child_thread_id,
                depth: 2,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("worker".to_string()),
            })),
        )
        .await
        .expect("grandchild spawn should succeed");

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist");
    let grandchild_thread = harness
        .manager
        .get_thread(grandchild_thread_id)
        .await
        .expect("grandchild thread should exist");
    persist_thread_for_tree_resume(&child_thread, "child persisted").await;
    persist_thread_for_tree_resume(&grandchild_thread, "grandchild persisted").await;
    wait_for_live_thread_spawn_children(&harness.control, parent_thread_id, &[child_thread_id])
        .await;
    wait_for_live_thread_spawn_children(&harness.control, child_thread_id, &[grandchild_thread_id])
        .await;

    let _ = harness
        .control
        .shutdown_agent_tree(parent_thread_id)
        .await
        .expect("tree shutdown should succeed");

    assert_eq!(
        harness.control.get_status(parent_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        harness.control.get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        harness.control.get_status(grandchild_thread_id).await,
        AgentStatus::NotFound
    );

    let shutdown_ids = harness
        .manager
        .captured_ops()
        .into_iter()
        .filter_map(|(thread_id, op)| matches!(op, Op::Shutdown).then_some(thread_id))
        .collect::<Vec<_>>();
    let mut expected_shutdown_ids = vec![parent_thread_id, child_thread_id, grandchild_thread_id];
    expected_shutdown_ids.sort_by_key(std::string::ToString::to_string);
    let mut shutdown_ids = shutdown_ids;
    shutdown_ids.sort_by_key(std::string::ToString::to_string);
    assert_eq!(shutdown_ids, expected_shutdown_ids);
}

#[tokio::test]
async fn shutdown_agent_tree_closes_descendants_when_started_at_child() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, _parent_thread) = harness.start_thread().await;

    let child_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");
    let grandchild_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello grandchild"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: child_thread_id,
                depth: 2,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("worker".to_string()),
            })),
        )
        .await
        .expect("grandchild spawn should succeed");

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist");
    let grandchild_thread = harness
        .manager
        .get_thread(grandchild_thread_id)
        .await
        .expect("grandchild thread should exist");
    persist_thread_for_tree_resume(&child_thread, "child persisted").await;
    persist_thread_for_tree_resume(&grandchild_thread, "grandchild persisted").await;
    wait_for_live_thread_spawn_children(&harness.control, parent_thread_id, &[child_thread_id])
        .await;
    wait_for_live_thread_spawn_children(&harness.control, child_thread_id, &[grandchild_thread_id])
        .await;

    let _ = harness
        .control
        .close_agent(child_thread_id)
        .await
        .expect("child close should succeed");

    let _ = harness
        .control
        .shutdown_agent_tree(parent_thread_id)
        .await
        .expect("tree shutdown should succeed");

    assert_eq!(
        harness.control.get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        harness.control.get_status(grandchild_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        harness.control.get_status(parent_thread_id).await,
        AgentStatus::NotFound
    );

    let shutdown_ids = harness
        .manager
        .captured_ops()
        .into_iter()
        .filter_map(|(thread_id, op)| matches!(op, Op::Shutdown).then_some(thread_id))
        .collect::<Vec<_>>();
    let mut expected_shutdown_ids = vec![parent_thread_id, child_thread_id, grandchild_thread_id];
    expected_shutdown_ids.sort_by_key(std::string::ToString::to_string);
    let mut shutdown_ids = shutdown_ids;
    shutdown_ids.sort_by_key(std::string::ToString::to_string);
    assert_eq!(shutdown_ids, expected_shutdown_ids);
}

#[tokio::test]
async fn resume_agent_from_rollout_does_not_reopen_closed_descendants() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, parent_thread) = harness.start_thread().await;

    let child_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");
    let grandchild_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello grandchild"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: child_thread_id,
                depth: 2,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("worker".to_string()),
            })),
        )
        .await
        .expect("grandchild spawn should succeed");

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist");
    let grandchild_thread = harness
        .manager
        .get_thread(grandchild_thread_id)
        .await
        .expect("grandchild thread should exist");
    persist_thread_for_tree_resume(&parent_thread, "parent persisted").await;
    persist_thread_for_tree_resume(&child_thread, "child persisted").await;
    persist_thread_for_tree_resume(&grandchild_thread, "grandchild persisted").await;
    wait_for_live_thread_spawn_children(&harness.control, parent_thread_id, &[child_thread_id])
        .await;
    wait_for_live_thread_spawn_children(&harness.control, child_thread_id, &[grandchild_thread_id])
        .await;

    let _ = harness
        .control
        .close_agent(child_thread_id)
        .await
        .expect("child close should succeed");
    let _ = harness
        .control
        .shutdown_live_agent(parent_thread_id)
        .await
        .expect("parent shutdown should succeed");

    let resumed_parent_thread_id = harness
        .control
        .resume_agent_from_rollout(
            harness.config.clone(),
            parent_thread_id,
            SessionSource::Exec,
        )
        .await
        .expect("single-thread resume should succeed");
    assert_eq!(resumed_parent_thread_id, parent_thread_id);
    assert_ne!(
        harness.control.get_status(parent_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        harness.control.get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        harness.control.get_status(grandchild_thread_id).await,
        AgentStatus::NotFound
    );

    let _ = harness
        .control
        .shutdown_agent_tree(parent_thread_id)
        .await
        .expect("tree shutdown after resume should succeed");
}

#[tokio::test]
async fn resume_closed_child_reopens_open_descendants() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, parent_thread) = harness.start_thread().await;

    let child_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");
    let grandchild_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello grandchild"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: child_thread_id,
                depth: 2,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("worker".to_string()),
            })),
        )
        .await
        .expect("grandchild spawn should succeed");

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist");
    let grandchild_thread = harness
        .manager
        .get_thread(grandchild_thread_id)
        .await
        .expect("grandchild thread should exist");
    persist_thread_for_tree_resume(&parent_thread, "parent persisted").await;
    persist_thread_for_tree_resume(&child_thread, "child persisted").await;
    persist_thread_for_tree_resume(&grandchild_thread, "grandchild persisted").await;
    wait_for_live_thread_spawn_children(&harness.control, parent_thread_id, &[child_thread_id])
        .await;
    wait_for_live_thread_spawn_children(&harness.control, child_thread_id, &[grandchild_thread_id])
        .await;

    let _ = harness
        .control
        .close_agent(child_thread_id)
        .await
        .expect("child close should succeed");

    let resumed_child_thread_id = harness
        .control
        .resume_agent_from_rollout(
            harness.config.clone(),
            child_thread_id,
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            }),
        )
        .await
        .expect("child resume should succeed");
    assert_eq!(resumed_child_thread_id, child_thread_id);
    assert_ne!(
        harness.control.get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_ne!(
        harness.control.get_status(grandchild_thread_id).await,
        AgentStatus::NotFound
    );

    let _ = harness
        .control
        .close_agent(child_thread_id)
        .await
        .expect("child close after resume should succeed");
    let _ = harness
        .control
        .shutdown_live_agent(parent_thread_id)
        .await
        .expect("parent shutdown should succeed");
}

#[tokio::test]
async fn resume_agent_from_rollout_reopens_open_descendants_after_manager_shutdown() {
    let (home, mut config) = test_config().await;
    config.rencrow_tool_allowlist =
        Some(vec!["exec_command".to_string(), "apply_patch".to_string()]);
    for (role_name, contents) in [
        ("explorer", "rencrow_tool_allowlist = [\"exec_command\"]\n"),
        ("worker", "rencrow_tool_allowlist = [\"apply_patch\"]\n"),
    ] {
        let role_path = home.path().join(format!("{role_name}-role.toml"));
        tokio::fs::write(&role_path, contents)
            .await
            .expect("write recursive role config");
        config.agent_roles.insert(
            role_name.to_string(),
            AgentRoleConfig {
                enabled: None,
                description: Some(format!("{role_name} role")),
                config_file: Some(role_path),
                nickname_candidates: None,
            },
        );
    }
    let harness = AgentControlHarness::new_with_config(home, config).await;
    let (parent_thread_id, parent_thread) = harness.start_thread().await;

    let mut child_config = harness.config.clone();
    crate::agent::role::apply_role_to_config(&mut child_config, Some("explorer"))
        .await
        .expect("apply explorer role");
    let child_thread_id = harness
        .control
        .spawn_agent(
            child_config,
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");
    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist");
    let mut grandchild_config = child_thread.session.get_config().await.as_ref().clone();
    crate::agent::role::apply_role_to_config(&mut grandchild_config, Some("worker"))
        .await
        .expect("apply worker role");
    let grandchild_thread_id = harness
        .control
        .spawn_agent(
            grandchild_config,
            text_input("hello grandchild"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: child_thread_id,
                depth: 2,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("worker".to_string()),
            })),
        )
        .await
        .expect("grandchild spawn should succeed");

    let grandchild_thread = harness
        .manager
        .get_thread(grandchild_thread_id)
        .await
        .expect("grandchild thread should exist");
    persist_thread_for_tree_resume(&parent_thread, "parent persisted").await;
    persist_thread_for_tree_resume(&child_thread, "child persisted").await;
    persist_thread_for_tree_resume(&grandchild_thread, "grandchild persisted").await;
    wait_for_live_thread_spawn_children(&harness.control, parent_thread_id, &[child_thread_id])
        .await;
    wait_for_live_thread_spawn_children(&harness.control, child_thread_id, &[grandchild_thread_id])
        .await;

    let report = harness
        .manager
        .shutdown_all_threads_bounded(Duration::from_secs(5))
        .await;
    assert_eq!(report.submit_failed, Vec::<ThreadId>::new());
    assert_eq!(report.timed_out, Vec::<ThreadId>::new());

    let resumed_parent_thread_id = harness
        .control
        .resume_agent_from_rollout(
            harness.config.clone(),
            parent_thread_id,
            SessionSource::Exec,
        )
        .await
        .expect("tree resume should succeed");
    assert_eq!(resumed_parent_thread_id, parent_thread_id);
    assert_ne!(
        harness.control.get_status(parent_thread_id).await,
        AgentStatus::NotFound
    );
    assert_ne!(
        harness.control.get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_ne!(
        harness.control.get_status(grandchild_thread_id).await,
        AgentStatus::NotFound
    );
    let resumed_child = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("resumed child should be loaded");
    let resumed_grandchild = harness
        .manager
        .get_thread(grandchild_thread_id)
        .await
        .expect("resumed grandchild should be loaded");
    assert_eq!(
        resumed_child
            .session
            .get_config()
            .await
            .rencrow_tool_allowlist,
        Some(vec!["exec_command".to_string()])
    );
    assert_eq!(
        resumed_grandchild
            .session
            .get_config()
            .await
            .rencrow_tool_allowlist,
        Some(Vec::new())
    );

    let _ = harness
        .control
        .shutdown_agent_tree(parent_thread_id)
        .await
        .expect("tree shutdown after subtree resume should succeed");
}

#[tokio::test]
async fn resume_agent_from_rollout_uses_edge_data_when_descendant_metadata_source_is_stale() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, parent_thread) = harness.start_thread().await;

    let child_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");
    let grandchild_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello grandchild"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: child_thread_id,
                depth: 2,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("worker".to_string()),
            })),
        )
        .await
        .expect("grandchild spawn should succeed");

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist");
    let grandchild_thread = harness
        .manager
        .get_thread(grandchild_thread_id)
        .await
        .expect("grandchild thread should exist");
    persist_thread_for_tree_resume(&parent_thread, "parent persisted").await;
    persist_thread_for_tree_resume(&child_thread, "child persisted").await;
    persist_thread_for_tree_resume(&grandchild_thread, "grandchild persisted").await;
    wait_for_live_thread_spawn_children(&harness.control, parent_thread_id, &[child_thread_id])
        .await;
    wait_for_live_thread_spawn_children(&harness.control, child_thread_id, &[grandchild_thread_id])
        .await;

    let state_db = grandchild_thread
        .state_db()
        .expect("sqlite state db should be available");
    let mut stale_metadata = state_db
        .get_thread(grandchild_thread_id)
        .await
        .expect("grandchild metadata query should succeed")
        .expect("grandchild metadata should exist");
    stale_metadata.source =
        serde_json::to_string(&SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: ThreadId::new(),
            depth: 99,
            agent_path: None,
            agent_nickname: None,
            agent_role: Some("worker".to_string()),
        }))
        .expect("stale session source should serialize");
    state_db
        .upsert_thread(&stale_metadata)
        .await
        .expect("stale grandchild metadata should persist");

    let report = harness
        .manager
        .shutdown_all_threads_bounded(Duration::from_secs(5))
        .await;
    assert_eq!(report.submit_failed, Vec::<ThreadId>::new());
    assert_eq!(report.timed_out, Vec::<ThreadId>::new());

    let resumed_parent_thread_id = harness
        .control
        .resume_agent_from_rollout(
            harness.config.clone(),
            parent_thread_id,
            SessionSource::Exec,
        )
        .await
        .expect("tree resume should succeed");
    assert_eq!(resumed_parent_thread_id, parent_thread_id);
    assert_ne!(
        harness.control.get_status(parent_thread_id).await,
        AgentStatus::NotFound
    );
    assert_ne!(
        harness.control.get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_ne!(
        harness.control.get_status(grandchild_thread_id).await,
        AgentStatus::NotFound
    );

    let resumed_grandchild_snapshot = harness
        .manager
        .get_thread(grandchild_thread_id)
        .await
        .expect("resumed grandchild thread should exist")
        .config_snapshot()
        .await;
    let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: resumed_parent_thread_id,
        depth: resumed_depth,
        ..
    }) = resumed_grandchild_snapshot.session_source
    else {
        panic!("expected thread-spawn sub-agent source");
    };
    assert_eq!(resumed_parent_thread_id, child_thread_id);
    assert_eq!(resumed_depth, 2);

    let _ = harness
        .control
        .shutdown_agent_tree(parent_thread_id)
        .await
        .expect("tree shutdown after subtree resume should succeed");
}

#[tokio::test]
async fn resume_agent_from_rollout_skips_descendants_when_parent_resume_fails() {
    let harness = AgentControlHarness::new().await;
    let (parent_thread_id, parent_thread) = harness.start_thread().await;

    let child_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("explorer".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");
    let grandchild_thread_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello grandchild"),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: child_thread_id,
                depth: 2,
                agent_path: None,
                agent_nickname: None,
                agent_role: Some("worker".to_string()),
            })),
        )
        .await
        .expect("grandchild spawn should succeed");

    let child_thread = harness
        .manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist");
    let grandchild_thread = harness
        .manager
        .get_thread(grandchild_thread_id)
        .await
        .expect("grandchild thread should exist");
    persist_thread_for_tree_resume(&parent_thread, "parent persisted").await;
    persist_thread_for_tree_resume(&child_thread, "child persisted").await;
    persist_thread_for_tree_resume(&grandchild_thread, "grandchild persisted").await;
    wait_for_live_thread_spawn_children(&harness.control, parent_thread_id, &[child_thread_id])
        .await;
    wait_for_live_thread_spawn_children(&harness.control, child_thread_id, &[grandchild_thread_id])
        .await;

    let child_rollout_path = child_thread
        .rollout_path()
        .expect("child thread should have rollout path");
    let report = harness
        .manager
        .shutdown_all_threads_bounded(Duration::from_secs(5))
        .await;
    assert_eq!(report.submit_failed, Vec::<ThreadId>::new());
    assert_eq!(report.timed_out, Vec::<ThreadId>::new());
    tokio::fs::remove_file(&child_rollout_path)
        .await
        .expect("child rollout path should be removable");

    let resumed_parent_thread_id = harness
        .control
        .resume_agent_from_rollout(
            harness.config.clone(),
            parent_thread_id,
            SessionSource::Exec,
        )
        .await
        .expect("root resume should succeed");
    assert_eq!(resumed_parent_thread_id, parent_thread_id);
    assert_ne!(
        harness.control.get_status(parent_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        harness.control.get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        harness.control.get_status(grandchild_thread_id).await,
        AgentStatus::NotFound
    );

    let _ = harness
        .control
        .shutdown_agent_tree(parent_thread_id)
        .await
        .expect("tree shutdown after partial subtree resume should succeed");
}

#[tokio::test]
async fn resume_agent_from_rollout_adopts_the_caller_ceiling_for_unowned_thread() {
    let (home, mut config) = test_config().await;
    config
        .permissions
        .set_permission_profile(PermissionProfile::workspace_write())
        .expect("workspace-write profile");
    let harness = AgentControlHarness::new_with_config(home, config).await;

    let mut caller_config = harness.config.clone();
    caller_config.rencrow_tool_allowlist =
        Some(vec!["exec_command".to_string(), "view_image".to_string()]);
    caller_config.rencrow_read_only = true;
    let caller_new_thread = harness
        .manager
        .start_thread(StartThreadOptions::new(caller_config.clone()))
        .await
        .expect("start restricted caller thread");
    let caller_thread_id = caller_new_thread.thread_id;

    let target_new_thread = harness
        .manager
        .start_thread(StartThreadOptions::new(harness.config.clone()))
        .await
        .expect("start writable target thread");
    let target_thread_id = target_new_thread.thread_id;
    let target_profile = target_new_thread
        .thread
        .session
        .new_default_turn()
        .await
        .permission_profile();
    assert!(
        target_profile
            .file_system_sandbox_policy()
            .entries
            .iter()
            .any(|entry| entry.access == codex_protocol::permissions::FileSystemAccessMode::Write),
        "the target should record a writable entry before the resume",
    );
    persist_thread_for_tree_resume(&target_new_thread.thread, "target persisted").await;
    target_new_thread
        .thread
        .shutdown_and_wait()
        .await
        .expect("target thread should shut down");
    assert!(
        harness
            .manager
            .remove_thread(&target_thread_id)
            .await
            .is_some()
    );
    assert_thread_not_loaded(&harness.manager, target_thread_id).await;

    let caller_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: caller_thread_id,
        depth: 1,
        agent_path: None,
        agent_nickname: None,
        agent_role: None,
    });
    let resumed_thread_id = harness
        .control
        .resume_agent_from_rollout(caller_config, target_thread_id, caller_source)
        .await
        .expect("a thread without recorded parent ownership should resume under the caller");
    assert_eq!(resumed_thread_id, target_thread_id);

    let resumed_thread = harness
        .manager
        .get_thread(target_thread_id)
        .await
        .expect("resumed thread should be loaded");
    let resumed_config = resumed_thread.session.get_config().await;
    assert!(
        resumed_config.rencrow_read_only,
        "the caller read-only restriction must carry over",
    );
    assert_eq!(
        resumed_config.rencrow_tool_allowlist,
        Some(vec!["exec_command".to_string(), "view_image".to_string()]),
        "the caller tool allowlist must stay the ceiling",
    );
    assert_read_only_profile(
        &resumed_thread
            .session
            .new_default_turn()
            .await
            .permission_profile(),
    );
}

#[tokio::test]
async fn resume_agent_from_rollout_keeps_an_unrestricted_caller_config_when_owner_is_not_loaded() {
    let harness = AgentControlHarness::new().await;
    let (_caller_thread_id, caller_thread) = harness.start_thread().await;
    let (target_thread_id, target_thread) = harness.start_thread().await;

    persist_thread_for_tree_resume(&target_thread, "target persisted").await;
    target_thread
        .shutdown_and_wait()
        .await
        .expect("target thread should shut down");
    assert!(
        harness
            .manager
            .remove_thread(&target_thread_id)
            .await
            .is_some()
    );
    assert_thread_not_loaded(&harness.manager, target_thread_id).await;

    let caller_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: ThreadId::new(),
        depth: 1,
        agent_path: None,
        agent_nickname: None,
        agent_role: None,
    });
    let resumed_thread_id = harness
        .control
        .resume_agent_from_rollout(harness.config.clone(), target_thread_id, caller_source)
        .await
        .expect("an unrestricted caller should resume a thread without adding restrictions");
    assert_eq!(resumed_thread_id, target_thread_id);

    let resumed_thread = harness
        .manager
        .get_thread(target_thread_id)
        .await
        .expect("resumed thread should be loaded");
    let resumed_config = resumed_thread.session.get_config().await;
    let caller_config = caller_thread.session.get_config().await;
    assert_eq!(
        resumed_config.rencrow_read_only,
        caller_config.rencrow_read_only
    );
    assert_eq!(
        resumed_config.rencrow_tool_allowlist,
        caller_config.rencrow_tool_allowlist
    );
    assert_eq!(
        resumed_thread
            .session
            .new_default_turn()
            .await
            .permission_profile(),
        caller_thread
            .session
            .new_default_turn()
            .await
            .permission_profile(),
    );
}

#[tokio::test]
async fn ensure_v2_agent_loaded_rejects_a_parent_that_differs_from_the_recorded_owner() {
    let (home, mut config) = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    let _ = config.features.enable(Feature::Sqlite);
    let harness = AgentControlHarness::new_with_config(home, config).await;

    let (_owner_thread_id, owner_thread) = harness.start_paginated_thread().await;
    let child = spawn_v2_reload_test_child(
        &harness.control,
        harness.config.clone(),
        &owner_thread,
        "worker",
        /*role_name*/ None,
    )
    .await;
    let child_thread = harness
        .manager
        .get_thread(child.thread_id)
        .await
        .expect("child thread should exist");
    child_thread
        .inject_response_items(vec![assistant_message(
            "child persisted",
            Some(MessagePhase::FinalAnswer),
        )])
        .await
        .expect("child rollout should persist");
    child_thread
        .shutdown_and_wait()
        .await
        .expect("child thread should shut down");
    assert!(
        harness
            .manager
            .remove_thread(&child.thread_id)
            .await
            .is_some()
    );
    assert_thread_not_loaded(&harness.manager, child.thread_id).await;

    let sibling = spawn_v2_reload_test_child(
        &harness.control,
        harness.config.clone(),
        &owner_thread,
        "sibling",
        /*role_name*/ None,
    )
    .await;
    let sibling_thread = harness
        .manager
        .get_thread(sibling.thread_id)
        .await
        .expect("sibling thread should stay live");

    let err = harness
        .control
        .ensure_v2_agent_loaded(
            harness.config.clone(),
            child.thread_id,
            Some(sibling_thread),
        )
        .await
        .expect_err("a parent that differs from the recorded owner must be rejected");
    assert!(
        err.to_string()
            .contains("recorded parent ownership is inconsistent"),
        "unexpected error: {err}",
    );
}
