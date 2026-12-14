use super::*;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::PermissionProfileSnapshot;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::EnvironmentConfig;
use pretty_assertions::assert_eq;

fn writable_attachment_config(source: &EnvironmentConfig) -> EnvironmentConfig {
    let file_system = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry::new(
            FileSystemPath::Special {
                value: FileSystemSpecialPath::Root,
            },
            FileSystemAccessMode::Write,
        ),
        FileSystemSandboxEntry::new(
            FileSystemPath::GlobPattern {
                pattern: "private/**".to_string(),
            },
            FileSystemAccessMode::Deny,
        ),
    ]);
    let permission_profile =
        PermissionProfile::from_runtime_permissions(&file_system, NetworkSandboxPolicy::Enabled);
    let mut config = source.clone();
    config.permission_profile = PermissionProfileSnapshot::active_with_profile_workspace_roots(
        permission_profile,
        ActivePermissionProfile::new("writable"),
        source.permission_profile.profile_workspace_roots().to_vec(),
    );
    config
}

#[tokio::test]
async fn ready_environment_projection_preserves_owner_data_and_removes_stale_profile_identity() {
    let (_session, turn_context, _rx) = make_session_and_context_with_rx().await;
    let source_config = turn_context
        .initial_environments
        .primary()
        .expect("initial environment")
        .config()
        .clone();
    let mut selection = turn_context
        .initial_environments
        .primary()
        .expect("initial environment")
        .selection
        .clone();
    let owner_config = writable_attachment_config(&source_config);
    selection.config = EnvironmentConfigState::Ready(owner_config.clone());

    let projected =
        super::super::environment::bound_environment_selections(&[selection.clone()], true)
            .expect("managed ready environment can be narrowed");
    let EnvironmentConfigState::Ready(projected_config) = &projected[0].config else {
        panic!("ready attachment remains ready");
    };
    let (file_system, network) = projected_config
        .permission_profile
        .permission_profile()
        .to_runtime_permissions();
    assert_eq!(network, NetworkSandboxPolicy::Restricted);
    assert!(
        file_system
            .entries
            .iter()
            .all(|entry| entry.access != FileSystemAccessMode::Write)
    );
    assert!(file_system.entries.iter().any(|entry| {
        entry.path
            == FileSystemPath::GlobPattern {
                pattern: "private/**".to_string(),
            }
            && entry.access == FileSystemAccessMode::Deny
    }));
    assert_eq!(
        projected_config.workspace_roots,
        owner_config.workspace_roots
    );
    assert_eq!(
        projected_config.selected_capability_roots,
        owner_config.selected_capability_roots
    );
    assert_eq!(
        projected_config
            .permission_profile
            .profile_workspace_roots(),
        owner_config.permission_profile.profile_workspace_roots()
    );
    assert_eq!(
        projected_config
            .permission_profile
            .active_permission_profile()
            .map(|profile| profile.id.clone()),
        Some(":read-only".to_string())
    );

    selection.config = EnvironmentConfigState::Pending;
    let pending =
        super::super::environment::bound_environment_selections(&[selection.clone()], true)
            .expect("pending selection is retained");
    assert_eq!(pending[0].config, EnvironmentConfigState::Pending);
    assert_eq!(pending[0].workspace_roots, selection.workspace_roots);
}

#[tokio::test]
async fn pending_ready_callback_and_settings_rebind_keep_read_only_role_ceiling() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    let mut selection = turn_context
        .initial_environments
        .primary()
        .expect("initial environment")
        .selection
        .clone();
    let source_config = turn_context
        .initial_environments
        .primary()
        .expect("initial environment")
        .config()
        .clone();
    let owner_config = writable_attachment_config(&source_config);
    selection.config = EnvironmentConfigState::Pending;

    {
        let mut state = session.state.lock().await;
        let mut config = (*state.session_configuration.original_config_do_not_use).clone();
        config.rencrow_read_only = true;
        state.session_configuration.original_config_do_not_use = Arc::new(config);
    }

    session
        .update_settings(SessionSettingsUpdate {
            environments: Some(TurnEnvironmentSelections::new(
                turn_context.config.cwd.clone(),
                vec![selection.clone()],
            )),
            permission_profile: Some(PermissionProfile::workspace_write()),
            active_permission_profile: Some(ActivePermissionProfile::new("writable")),
            ..Default::default()
        })
        .await
        .expect("settings update is narrowed before publication");

    let published_config = session.get_config().await;
    let (thread_fs, thread_network) = published_config
        .permissions
        .permission_profile()
        .to_runtime_permissions();
    assert_eq!(thread_network, NetworkSandboxPolicy::Restricted);
    assert!(
        thread_fs
            .entries
            .iter()
            .all(|entry| entry.access != FileSystemAccessMode::Write)
    );
    assert_eq!(
        published_config
            .permissions
            .active_permission_profile()
            .map(|profile| profile.id.clone()),
        Some(":read-only".to_string())
    );
    assert!(published_config.permissions.network.is_none());

    session
        .environment_ready(&selection, owner_config.clone())
        .await
        .expect("owner-ready callback is narrowed before publication");
    let state = session.state.lock().await;
    let ready = state
        .session_configuration
        .environments
        .iter()
        .find(|environment| environment.environment_id == selection.environment_id)
        .expect("attached environment remains selected");
    let EnvironmentConfigState::Ready(ready_config) = &ready.config else {
        panic!("pending attachment becomes ready");
    };
    let (attachment_fs, attachment_network) = ready_config
        .permission_profile
        .permission_profile()
        .to_runtime_permissions();
    assert_eq!(attachment_network, NetworkSandboxPolicy::Restricted);
    assert!(
        attachment_fs
            .entries
            .iter()
            .all(|entry| entry.access != FileSystemAccessMode::Write)
    );
    assert!(attachment_fs.entries.iter().any(|entry| {
        entry.path
            == FileSystemPath::GlobPattern {
                pattern: "private/**".to_string(),
            }
            && entry.access == FileSystemAccessMode::Deny
    }));
    assert_eq!(ready_config.workspace_roots, owner_config.workspace_roots);
    assert_eq!(
        ready_config
            .permission_profile
            .active_permission_profile()
            .map(|profile| profile.id.clone()),
        Some(":read-only".to_string())
    );
}
