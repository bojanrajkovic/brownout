//! Decides which gRPC calls a caller may make.

use std::collections::BTreeMap;
use std::fmt;

use bitflags::bitflags;
use serde::Deserialize;
use thiserror::Error;

bitflags! {
    /// The gRPC permissions that a caller has or that a call requires.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
    #[serde(from = "Vec<Permission>")]
    pub struct Permissions: u8 {
        /// Allows `Watch`.
        const READ = 1;
        /// Allows `RunCommand`.
        const COMMAND = 1 << 1;
        /// Allows setting `receive_shutdown_orders` on `Watch`. That call also requires `READ`.
        const SHUTDOWN = 1 << 2;
    }
}

impl Permissions {
    /// The permissions of a caller on the local Unix socket. `LOCAL` excludes `SHUTDOWN`, so a
    /// CLI session on the server's host never delays a shutdown.
    pub const LOCAL: Self = Self::READ.union(Self::COMMAND);

    /// Checks that these permissions include every permission in `required`.
    ///
    /// # Errors
    ///
    /// Returns [`Denied`] with the permissions that are missing.
    pub fn check(self, required: Self) -> Result<(), Denied> {
        let missing = required.difference(self);
        if missing.is_empty() {
            Ok(())
        } else {
            Err(Denied { missing })
        }
    }
}

/// One permission, as it's written in the config file.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Permission {
    Read,
    Command,
    Shutdown,
}

impl From<Vec<Permission>> for Permissions {
    fn from(permissions: Vec<Permission>) -> Self {
        permissions
            .into_iter()
            .map(|permission| match permission {
                Permission::Read => Self::READ,
                Permission::Command => Self::COMMAND,
                Permission::Shutdown => Self::SHUTDOWN,
            })
            .collect()
    }
}

/// A call requires permissions that the caller doesn't have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub struct Denied {
    missing: Permissions,
}

impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<String> = self
            .missing
            .iter_names()
            .map(|(name, _)| format!("`{}`", name.to_lowercase()))
            .collect();
        let noun = if names.len() == 1 {
            "permission"
        } else {
            "permissions"
        };
        write!(f, "the caller needs the {} {noun}", names.join(" and "))
    }
}

/// The permissions of each client, keyed by a DNS name in the client's certificate.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(try_from = "BTreeMap<String, Permissions>")]
pub struct PermissionMap(BTreeMap<String, Permissions>);

/// A key of `[grpc.clients]` has a wildcard. The server matches whole names only.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("`{0}` has a wildcard: list each client's DNS name instead")]
pub struct Wildcard(String);

/// Writes a DNS name in the form that the map compares. DNS names are case-insensitive, and a
/// name with a trailing dot is the same name.
pub(crate) fn normalize(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

impl TryFrom<BTreeMap<String, Permissions>> for PermissionMap {
    type Error = Wildcard;

    /// Builds the map. Two keys that are the same DNS name share the permissions of both.
    fn try_from(clients: BTreeMap<String, Permissions>) -> Result<Self, Wildcard> {
        let mut map = BTreeMap::new();
        for (name, permissions) in clients {
            if name.contains('*') {
                return Err(Wildcard(name));
            }
            *map.entry(normalize(&name)).or_default() |= permissions;
        }

        Ok(Self(map))
    }
}

impl PermissionMap {
    /// Returns the permissions of a certificate with these DNS names. A certificate with several
    /// names has the permissions of all of them.
    pub fn granted_to<'a>(&self, dns_names: impl IntoIterator<Item = &'a str>) -> Permissions {
        dns_names
            .into_iter()
            .filter_map(|name| self.0.get(&normalize(name)))
            .copied()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> PermissionMap {
        toml::from_str(
            r#"
            "client.example.internal" = ["read", "shutdown"]
            "Admin.example.internal" = ["read", "command"]
            "#,
        )
        .unwrap()
    }

    #[test]
    fn a_certificate_has_the_permissions_of_its_dns_name() {
        assert_eq!(
            map().granted_to(["client.example.internal"]),
            Permissions::READ | Permissions::SHUTDOWN
        );
    }

    #[test]
    fn dns_name_matching_ignores_case_and_a_trailing_dot() {
        assert_eq!(
            map().granted_to(["ADMIN.example.internal."]),
            Permissions::READ | Permissions::COMMAND
        );
    }

    #[test]
    fn a_certificate_with_two_names_has_the_permissions_of_both() {
        assert_eq!(
            map().granted_to(["client.example.internal", "admin.example.internal"]),
            Permissions::all()
        );
    }

    #[test]
    fn a_certificate_with_an_unlisted_name_has_no_permissions() {
        assert_eq!(
            map().granted_to(["other.example.internal"]),
            Permissions::empty()
        );
    }

    #[test]
    fn a_call_is_allowed_when_the_caller_has_every_required_permission() {
        let granted = Permissions::READ | Permissions::SHUTDOWN;

        assert_eq!(
            granted.check(Permissions::READ | Permissions::SHUTDOWN),
            Ok(())
        );
    }

    #[test]
    fn the_error_for_a_denied_call_includes_the_missing_permission() {
        let error = Permissions::READ
            .check(Permissions::READ | Permissions::SHUTDOWN)
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "the caller needs the `shutdown` permission"
        );
    }

    #[test]
    fn the_error_for_a_denied_call_lists_every_missing_permission() {
        let error = Permissions::empty()
            .check(Permissions::READ | Permissions::SHUTDOWN)
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "the caller needs the `read` and `shutdown` permissions"
        );
    }

    #[test]
    fn two_keys_for_the_same_dns_name_share_the_permissions_of_both() {
        let map: PermissionMap = toml::from_str(
            r#"
            "Admin.example.internal" = ["command"]
            "admin.example.internal" = ["read"]
            "#,
        )
        .unwrap();

        assert_eq!(
            map.granted_to(["admin.example.internal"]),
            Permissions::READ | Permissions::COMMAND
        );
    }

    #[test]
    fn parsing_rejects_a_wildcard_name() {
        let error =
            toml::from_str::<PermissionMap>(r#""*.example.internal" = ["read"]"#).unwrap_err();

        assert_eq!(
            error.message(),
            "`*.example.internal` has a wildcard: list each client's DNS name instead"
        );
    }

    #[test]
    fn a_local_caller_has_only_read_and_command() {
        assert!(Permissions::LOCAL.check(Permissions::SHUTDOWN).is_err());
        assert!(
            Permissions::LOCAL
                .check(Permissions::READ | Permissions::COMMAND)
                .is_ok()
        );
    }

    #[test]
    fn parsing_rejects_an_unknown_permission() {
        let result = toml::from_str::<PermissionMap>(r#""client.example.internal" = ["admin"]"#);

        assert!(result.is_err());
    }
}
