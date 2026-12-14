// Modified by RenCrow Switch Core, 2026-09-28: narrow read-only agent roles after inheritance.
//! Prepares child configuration from captured step settings and requested overrides.
//!
//! Spawn and reload share live runtime policy; role and model precedence, full-history
//! inheritance, and validation messages remain the same for each multi-agent version.

use crate::agent::role::DEFAULT_ROLE_NAME;
use crate::agent::role::apply_role_model_and_effort;
use crate::agent::role::apply_role_to_config;
use crate::agent::role::ensure_agent_role_enabled;
use crate::config::Config;
use crate::models_manager_binding::ModelsManagerBinding;
use crate::models_manager_binding::select_models_manager;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use codex_models_manager::manager::RefreshStrategy;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::models::BaseInstructions;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_protocol::protocol::MultiAgentVersion;

pub(crate) const MAX_SPAWN_AGENT_MODEL_OVERRIDES: usize = 5;

pub(crate) fn model_supports_multi_agent_backend(
    model: &ModelPreset,
    multi_agent_version: MultiAgentVersion,
) -> bool {
    multi_agent_version != MultiAgentVersion::V2
        || model.multi_agent_version != Some(MultiAgentVersion::Disabled)
}

/// Selects the existing spawn tool's role-inheritance rules.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpawnConfigVersion {
    V1,
    V2,
}

pub(crate) struct SpawnConfigOptions<'a> {
    pub(crate) version: SpawnConfigVersion,
    pub(crate) full_history_fork: bool,
    pub(crate) role_name: Option<&'a str>,
    pub(crate) model: Option<&'a str>,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
}

pub(crate) struct PreparedSpawnConfig {
    pub(crate) config: Config,
    pub(crate) role_name: Option<String>,
}

/// Resolves child settings before starting the thread, retaining the invoking tool's precedence.
pub(crate) async fn prepare_agent_spawn_config(
    session: &Session,
    step_context: &StepContext,
    options: SpawnConfigOptions<'_>,
) -> Result<PreparedSpawnConfig, String> {
    let turn = step_context.turn.as_ref();
    let mut config =
        build_agent_spawn_config(&session.get_base_instructions().await, step_context)?;
    let inherited_v1_full_history_role = if options.version == SpawnConfigVersion::V1
        && options.full_history_fork
        && options.role_name.is_none()
    {
        turn.session_source.get_agent_role()
    } else {
        None
    };
    let selected_role_name = options
        .role_name
        .or(inherited_v1_full_history_role.as_deref());
    ensure_agent_role_enabled(&config, options.role_name)?;
    if let Some(inherited_role_name) = inherited_v1_full_history_role.as_deref() {
        ensure_agent_role_enabled(&config, Some(inherited_role_name))?;
    }
    if options.version == SpawnConfigVersion::V1 && options.full_history_fork {
        reject_full_fork_agent_type_override(options.role_name)?;
    }
    let role_applied = !options.full_history_fork
        || (options.version == SpawnConfigVersion::V2 && options.role_name.is_some());
    // Keep configured defaults as unresolved candidates until the role and explicit arguments
    // have selected the final model. This avoids rejecting a lower-precedence model that is
    // replaced before it would be used, and resolves the winner against the final provider.
    let configured_model = turn.config.agent_default_subagent_model.as_deref();
    let configured_reasoning_effort = turn.config.agent_default_subagent_reasoning_effort.clone();
    if let Some(model) = configured_model {
        config.model = Some(model.to_owned());
    }
    if let Some(reasoning_effort) = configured_reasoning_effort.clone() {
        config.model_reasoning_effort = Some(reasoning_effort);
    }
    let role_changed_model_settings = if role_applied {
        let changed = apply_spawn_agent_role(&mut config, options.role_name).await?;
        if options.version == SpawnConfigVersion::V2
            && options.full_history_fork
            && config.developer_instructions.is_none()
        {
            config
                .developer_instructions
                .clone_from(&turn.developer_instructions);
        }
        changed
    } else if let Some(role_name) = inherited_v1_full_history_role.as_deref() {
        // The parent config already carries the role's runtime and security policy. Reapply the
        // role's model and effort after global defaults, without reapplying its other settings.
        apply_role_model_and_effort(&mut config, role_name).await?
    } else {
        false
    };
    // Explicit tool arguments outrank the role for both spawn versions. Each field is
    // independent: an explicit model does not discard the role's selected effort.
    let configured_model_survived_role =
        configured_model.filter(|model| config.model.as_deref() == Some(*model));
    let requested_model = options.model.or(configured_model_survived_role);
    apply_requested_spawn_agent_model_overrides(
        session,
        step_context,
        &mut config,
        requested_model,
        options.reasoning_effort.clone(),
        /*include_configured_defaults*/ false,
    )
    .await?;
    if requested_model.is_some()
        && configured_reasoning_effort.is_none()
        && options.reasoning_effort.is_none()
        && config.model_reasoning_effort.is_none()
        && !role_changed_model_settings
    {
        apply_selected_model_default_reasoning_effort(session, &mut config, turn).await;
    }
    if role_changed_model_settings
        || options.model.is_some()
        || options.reasoning_effort.is_some()
        || requested_model.is_some()
        || configured_reasoning_effort.is_some()
    {
        validate_final_spawn_agent_reasoning_effort(
            session,
            &config,
            turn,
            options.reasoning_effort.is_some()
                || (configured_reasoning_effort.is_some() && !role_changed_model_settings),
        )
        .await?;
    }
    apply_spawn_agent_service_tier(session, &mut config, turn).await?;
    apply_spawn_agent_runtime_overrides(&mut config, turn)?;
    apply_read_only_role_permissions(&mut config)?;

    // Remember an applied configured default so cold reload reapplies its restrictions.
    let configured_default_role = config
        .agent_roles
        .get(DEFAULT_ROLE_NAME)
        .is_some_and(|role| role.config_file.is_some());
    let role_name = persisted_spawn_role_name(
        options.full_history_fork,
        selected_role_name,
        configured_default_role,
    );
    Ok(PreparedSpawnConfig { config, role_name })
}

fn persisted_spawn_role_name(
    full_history_fork: bool,
    requested_role_name: Option<&str>,
    configured_default_role: bool,
) -> Option<String> {
    requested_role_name
        .or_else(|| (!full_history_fork && configured_default_role).then_some(DEFAULT_ROLE_NAME))
        .map(str::to_owned)
}

/// Builds the base config snapshot for a newly spawned sub-agent.
///
/// The returned config starts from the parent's effective config and then refreshes the
/// model selection and reasoning settings captured for the invoking step, plus the turn's
/// runtime approval policy, sandbox, and cwd. Role-specific overrides are layered
/// after this step; skipping this helper and cloning stale config state directly can send the child
/// agent out with the wrong provider or runtime policy.
pub(crate) fn build_agent_spawn_config(
    base_instructions: &BaseInstructions,
    step_context: &StepContext,
) -> Result<Config, String> {
    let mut config = build_agent_shared_config(step_context.turn.as_ref())?;
    let settings = &step_context.settings;
    config.model = Some(settings.model_info.slug.clone());
    config.model_reasoning_effort = settings.effective_reasoning_effort();
    config.model_reasoning_summary = Some(settings.reasoning_summary);
    config.base_instructions = Some(base_instructions.text.clone());
    config.base_instructions_provenance = base_instructions.provenance.clone();
    Ok(config)
}

pub(crate) fn build_agent_resume_config(turn: &TurnContext) -> Result<Config, String> {
    let mut config = build_agent_shared_config(turn)?;
    // For resume, keep base instructions sourced from rollout/session metadata.
    config.base_instructions = None;
    config.base_instructions_provenance = None;
    Ok(config)
}

fn build_agent_shared_config(turn: &TurnContext) -> Result<Config, String> {
    let base_config = turn.config.clone();
    let mut config = (*base_config).clone();
    // Preserve activation for history forks without freezing the parent's model-owned prompts.
    // Fresh child startup restores configured preferences from the retained snapshot.
    config.token_budget = turn.configured_token_budget.clone();
    config.model = Some(turn.model_info().slug.clone());
    config.model_provider = turn.provider.info().clone();
    config.model_reasoning_effort = turn
        .reasoning_effort()
        .or(turn.model_info().default_reasoning_level.as_ref())
        .cloned();
    config.model_reasoning_summary = Some(turn.reasoning_summary());
    config.developer_instructions = turn.developer_instructions.clone();
    if turn.multi_agent_version == MultiAgentVersion::V2
        && let Some(developer_instructions) = turn
            .config
            .multi_agent_v2
            .subagent_developer_instructions
            .clone()
    {
        config.developer_instructions = Some(developer_instructions);
    }
    apply_spawn_agent_runtime_overrides(&mut config, turn)?;

    Ok(config)
}

/// Applies the existing read-only role restriction after all thread settings are restored.
pub(crate) fn apply_read_only_role_permissions(config: &mut Config) -> Result<(), String> {
    if !config.rencrow_read_only {
        return Ok(());
    }
    let read_only = crate::agent::rencrow_read_only::read_only_profile(
        config.permissions.permission_profile(),
    )?;
    config
        .permissions
        .set_permission_profile(read_only)
        .map_err(|err| format!("read-only agent role is invalid: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::persisted_spawn_role_name;
    use crate::agent::role::DEFAULT_ROLE_NAME;

    #[test]
    fn configured_default_role_is_persisted_for_fresh_child() {
        assert_eq!(
            persisted_spawn_role_name(false, None, true),
            Some(DEFAULT_ROLE_NAME.to_string())
        );
    }

    #[test]
    fn configured_default_role_is_not_persisted_for_full_history_fork() {
        assert_eq!(persisted_spawn_role_name(true, None, true), None);
    }
}

fn reject_full_fork_agent_type_override(agent_type: Option<&str>) -> Result<(), String> {
    if agent_type.is_some() {
        return Err(
            "Full-history forked agents inherit the parent agent type; omit agent_type, or spawn without a full-history fork.".to_string());
    }
    Ok(())
}

/// Copies runtime-only turn state onto a child config before it is handed to `LocalAgentControl`.
///
/// These values are chosen by the live turn rather than persisted config, so leaving them stale can
/// make a child agent disagree with its parent about approval policy, cwd, or sandboxing.
fn apply_spawn_agent_runtime_overrides(
    config: &mut Config,
    turn: &TurnContext,
) -> Result<(), String> {
    config
        .permissions
        .approval_policy
        .set(turn.approval_policy())
        .map_err(|err| format!("approval_policy is invalid: {err}"))?;
    config.approvals_reviewer = turn.config.approvals_reviewer;
    #[allow(deprecated)]
    let turn_cwd = turn.cwd.clone();
    config.cwd = turn_cwd;
    config
        .permissions
        .set_permission_profile_from_session_snapshot(
            turn.config
                .permissions
                .permission_profile_state()
                .snapshot(),
        )
        .map_err(|err| format!("permission_profile is invalid: {err}"))?;
    Ok(())
}

async fn apply_requested_spawn_agent_model_overrides(
    session: &Session,
    step_context: &StepContext,
    config: &mut Config,
    requested_model: Option<&str>,
    requested_reasoning_effort: Option<ReasoningEffort>,
    include_configured_defaults: bool,
) -> Result<(), String> {
    let turn = step_context.turn.as_ref();
    let (requested_model, requested_reasoning_effort) = resolve_spawn_agent_model_overrides(
        requested_model,
        requested_reasoning_effort,
        turn.config.agent_default_subagent_model.as_deref(),
        turn.config.agent_default_subagent_reasoning_effort.clone(),
        include_configured_defaults,
    );
    if requested_model.is_none() && requested_reasoning_effort.is_none() {
        return Ok(());
    }
    let models_manager = models_manager_for_spawn_config(session, config, turn);

    if let Some(requested_model) = requested_model {
        let available_models = models_manager
            .list_models(RefreshStrategy::Offline, config.http_client_factory())
            .await;
        let selected_model_name = find_spawn_agent_model_name(
            &available_models,
            requested_model,
            turn.multi_agent_version,
        )?;
        config.model = Some(selected_model_name);
        if let Some(reasoning_effort) = requested_reasoning_effort {
            config.model_reasoning_effort = Some(reasoning_effort);
        }

        return Ok(());
    }

    if let Some(reasoning_effort) = requested_reasoning_effort {
        if config.model.is_none() {
            return Err(
                "spawn_agent could not resolve the child model for reasoning effort validation"
                    .to_string(),
            );
        }
        config.model_reasoning_effort = Some(reasoning_effort);
    }

    Ok(())
}

fn resolve_spawn_agent_model_overrides<'a>(
    requested_model: Option<&'a str>,
    requested_reasoning_effort: Option<ReasoningEffort>,
    configured_model: Option<&'a str>,
    configured_reasoning_effort: Option<ReasoningEffort>,
    include_configured_defaults: bool,
) -> (Option<&'a str>, Option<ReasoningEffort>) {
    (
        requested_model.or_else(|| {
            include_configured_defaults
                .then_some(configured_model)
                .flatten()
        }),
        requested_reasoning_effort.or_else(|| {
            include_configured_defaults
                .then_some(configured_reasoning_effort)
                .flatten()
        }),
    )
}

pub(crate) async fn apply_spawn_agent_service_tier(
    session: &Session,
    config: &mut Config,
    turn: &TurnContext,
) -> Result<(), String> {
    let Some(service_tier) = session.services.agent_control.root_service_tier() else {
        config.service_tier = None;
        return Ok(());
    };
    if service_tier == SERVICE_TIER_DEFAULT_REQUEST_VALUE {
        config.service_tier = Some(service_tier);
        return Ok(());
    }

    let model = config.model.clone().ok_or_else(|| {
        "spawn_agent could not resolve the child model for service tier validation".to_string()
    })?;
    let models_manager = models_manager_for_spawn_config(session, config, turn);
    let model_info = models_manager
        .get_model_info(model.as_str(), &config.to_models_manager_config())
        .await;

    config.service_tier = model_info
        .supports_service_tier(service_tier.as_str())
        .then_some(service_tier);
    Ok(())
}

async fn apply_spawn_agent_role(
    config: &mut Config,
    role_name: Option<&str>,
) -> Result<bool, String> {
    let previous_model = config.model.clone();
    let previous_reasoning_effort = config.model_reasoning_effort.clone();
    let previous_models_manager_binding = ModelsManagerBinding::from_config(config);
    apply_role_to_config(config, role_name).await?;
    Ok(config.model != previous_model
        || config.model_reasoning_effort != previous_reasoning_effort
        || ModelsManagerBinding::from_config(config) != previous_models_manager_binding)
}

async fn apply_selected_model_default_reasoning_effort(
    session: &Session,
    config: &mut Config,
    turn: &TurnContext,
) {
    let Some(model) = config.model.as_deref() else {
        return;
    };
    let models_manager = models_manager_for_spawn_config(session, config, turn);
    let model_info = models_manager
        .get_model_info(model, &config.to_models_manager_config())
        .await;
    config.model_reasoning_effort = model_info.default_reasoning_level;
}

async fn validate_final_spawn_agent_reasoning_effort(
    session: &Session,
    config: &Config,
    turn: &TurnContext,
    strict_when_metadata_is_unavailable: bool,
) -> Result<(), String> {
    let Some(reasoning_effort) = config.model_reasoning_effort.as_ref() else {
        return Ok(());
    };
    let model = config.model.as_deref().ok_or_else(|| {
        "spawn_agent could not resolve the child model for reasoning effort validation".to_string()
    })?;
    let models_manager = models_manager_for_spawn_config(session, config, turn);
    let model_info = models_manager
        .get_model_info(model, &config.to_models_manager_config())
        .await;
    if model_info.used_fallback_model_metadata && !strict_when_metadata_is_unavailable {
        return Ok(());
    }
    validate_spawn_agent_reasoning_effort(
        model,
        &model_info.supported_reasoning_levels,
        reasoning_effort,
    )
}

fn models_manager_for_spawn_config(
    session: &Session,
    config: &Config,
    turn: &TurnContext,
) -> SharedModelsManager {
    let inherited_binding = ModelsManagerBinding::new(
        turn.config.model_provider_id.clone(),
        turn.provider.info().clone(),
        turn.config.model_catalog.clone(),
    );
    select_models_manager(
        config,
        std::sync::Arc::clone(&session.services.auth_manager),
        &session.services.models_manager,
        &inherited_binding,
    )
}

fn find_spawn_agent_model_name(
    available_models: &[ModelPreset],
    requested_model: &str,
    multi_agent_version: MultiAgentVersion,
) -> Result<String, String> {
    available_models
        .iter()
        .find(|model| {
            model.model == requested_model
                && model_supports_multi_agent_backend(model, multi_agent_version)
        })
        .map(|model| model.model.clone())
        .ok_or_else(|| {
            let available = available_models
                .iter()
                .filter(|model| model.show_in_picker)
                .filter(|model| model_supports_multi_agent_backend(model, multi_agent_version))
                .take(MAX_SPAWN_AGENT_MODEL_OVERRIDES)
                .map(|model| model.model.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "Unknown model `{requested_model}` for spawn_agent. Available models: {available}"
            )
        })
}

fn validate_spawn_agent_reasoning_effort(
    model: &str,
    supported_reasoning_levels: &[ReasoningEffortPreset],
    requested_reasoning_effort: &ReasoningEffort,
) -> Result<(), String> {
    if supported_reasoning_levels
        .iter()
        .any(|preset| &preset.effort == requested_reasoning_effort)
    {
        return Ok(());
    }

    let supported = supported_reasoning_levels
        .iter()
        .map(|preset| preset.effort.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "Reasoning effort `{requested_reasoning_effort}` is not supported for model `{model}`. Supported reasoning efforts: {supported}"
    ))
}

// Modified by RenCrow: a cold V1 resume keeps the child's recorded model, role and effort.
pub(crate) async fn restore_recorded_agent_config(
    config: &mut Config,
    role: Option<&str>,
    model: Option<&str>,
    provider: &str,
    effort: Option<ReasoningEffort>,
) -> Result<(), String> {
    let permissions = config.permissions.clone();
    let reviewer = config.approvals_reviewer;
    let cwd = config.cwd.clone();
    if let Some(role) = role {
        apply_role_to_config(config, Some(role)).await?;
    }
    // Retain current parent constraints and reapply only the role's narrowing.
    config.permissions = permissions;
    config.approvals_reviewer = reviewer;
    config.cwd = cwd;
    if config.rencrow_read_only {
        let profile = crate::agent::rencrow_read_only::read_only_profile(
            config.permissions.permission_profile(),
        )?;
        config
            .permissions
            .set_permission_profile(profile)
            .map_err(|err| err.to_string())?;
    }
    if let Some(model) = model {
        config.model = Some(model.to_owned());
    }
    config.model_reasoning_effort = effort;
    if config.model_provider_id != provider {
        config.model_provider = config
            .model_providers
            .get(provider)
            .cloned()
            .ok_or_else(|| format!("Recorded child model provider `{provider}` is unavailable"))?;
        config.model_provider_id = provider.to_owned();
    }
    Ok(())
}

#[cfg(test)]
#[path = "child_config_rencrow_tests.rs"]
mod rencrow_tests;
