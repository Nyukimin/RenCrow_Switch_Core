// Modified by RenCrow Switch Core, 2026-09-28: read-only agent roles (ROLE_TOOL_POLICY.md).
//! `rencrow_read_only` in an agent role file narrows that role's sandbox to read-only on top of
//! the permissions the child inherited, so an agent that follows an instruction embedded in data
//! it reads cannot change files. It only narrows: readable paths and read denials are preserved,
//! while writes and networking are removed.

use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::PermissionProfileSnapshot;
use codex_protocol::protocol::EnvironmentConfig;

/// Removes write access from an inherited permission profile.
pub(crate) fn read_only_profile(profile: &PermissionProfile) -> Result<PermissionProfile, String> {
    profile
        .intersect_with_read_only()
        .ok_or_else(|| "a read-only agent role cannot narrow an external sandbox".to_string())
}

/// Narrows an owner-provided environment configuration for a read-only role.
///
/// Attachment and workspace ownership remain unchanged. The concrete permissions are projected
/// without retaining the source profile's named identity, which may describe a writable profile.
pub(crate) fn read_only_environment_config(
    config: &EnvironmentConfig,
) -> Result<EnvironmentConfig, String> {
    let permission_profile = read_only_profile(config.permission_profile.permission_profile())?;
    let mut config = config.clone();
    config.permission_profile = PermissionProfileSnapshot::active_with_profile_workspace_roots(
        permission_profile,
        ActivePermissionProfile::read_only(),
        config.permission_profile.profile_workspace_roots().to_vec(),
    );
    Ok(config)
}

#[cfg(test)]
#[path = "rencrow_read_only_tests.rs"]
mod tests;
