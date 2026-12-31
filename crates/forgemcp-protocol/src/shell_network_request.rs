//! Private Core → Runner → MXC helper per-call network contract (PC4).
//!
//! Never accepted as an MCP tool argument. Only combinations verified in PC2
//! are representable here (`001` host loopback). Absence (`None`) preserves the
//! default offline `000` path without emitting any network field on the wire.
use crate::shell_network::{NetworkSwitches, ShellNetworkRole};
use serde::{Deserialize, Serialize};

pub const SHELL_NETWORK_V1_HOST_ONLY: &str = "host-only";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WireShellRole {
    ReadOnly,
    WorkspaceWrite,
}

impl From<ShellNetworkRole> for WireShellRole {
    fn from(role: ShellNetworkRole) -> Self {
        match role {
            ShellNetworkRole::ReadOnly => Self::ReadOnly,
            ShellNetworkRole::WorkspaceWrite => Self::WorkspaceWrite,
        }
    }
}

impl From<WireShellRole> for ShellNetworkRole {
    fn from(role: WireShellRole) -> Self {
        match role {
            WireShellRole::ReadOnly => Self::ReadOnly,
            WireShellRole::WorkspaceWrite => Self::WorkspaceWrite,
        }
    }
}

/// Versioned per-call network policy passed inside `HelperRequest::Shell` as
/// `shellNetworkV1`. Older helpers reject unknown fields and never silently run
/// a requested network call offline.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ShellNetworkRequestV1 {
    HostOnly {
        role: WireShellRole,
        #[serde(rename = "grantVersion")]
        grant_version: u64,
    },
}

impl ShellNetworkRequestV1 {
    pub fn host_only(role: ShellNetworkRole, grant_version: u64) -> Result<Self, &'static str> {
        if grant_version == 0 {
            return Err("Shell network grant version must be positive.");
        }
        Ok(Self::HostOnly {
            role: role.into(),
            grant_version,
        })
    }

    pub fn from_verified_switches(
        switches: NetworkSwitches,
        role: ShellNetworkRole,
        grant_version: u64,
    ) -> Result<Self, &'static str> {
        if switches != NetworkSwitches::HOST_ONLY {
            return Err("Only host-only loopback (001) is supported on shellNetworkV1.");
        }
        Self::host_only(role, grant_version)
    }

    pub fn mode_name(self) -> &'static str {
        match self {
            Self::HostOnly { .. } => SHELL_NETWORK_V1_HOST_ONLY,
        }
    }

    pub fn role(self) -> ShellNetworkRole {
        match self {
            Self::HostOnly { role, .. } => role.into(),
        }
    }

    pub fn grant_version(self) -> u64 {
        match self {
            Self::HostOnly { grant_version, .. } => grant_version,
        }
    }

    pub fn switches(self) -> NetworkSwitches {
        match self {
            Self::HostOnly { .. } => NetworkSwitches::HOST_ONLY,
        }
    }

    pub fn validate_for_role(self, expected_role: ShellNetworkRole) -> Result<(), &'static str> {
        if self.grant_version() == 0 {
            return Err("Shell network grant version must be positive.");
        }
        if self.role() != expected_role {
            return Err("Shell network role does not match the Shell access role.");
        }
        Ok(())
    }

    pub fn validate_for_access(self, access: &str) -> Result<(), &'static str> {
        let expected = match access {
            "read-only" => ShellNetworkRole::ReadOnly,
            "workspace-write" => ShellNetworkRole::WorkspaceWrite,
            _ => {
                return Err(
                    "Shell network policy is only valid for read-only or workspace-write Shell.",
                );
            }
        };
        self.validate_for_role(expected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell_network::NetworkMode;
    use serde_json::json;

    #[test]
    fn shell_network_v1_round_trips_only_verified_host_only_requests() {
        for role in [ShellNetworkRole::ReadOnly, ShellNetworkRole::WorkspaceWrite] {
            let request = ShellNetworkRequestV1::host_only(role, 7).unwrap();
            assert_eq!(request.role(), role);
            assert_eq!(request.grant_version(), 7);
            assert_eq!(request.switches(), NetworkSwitches::HOST_ONLY);
            assert_eq!(request.mode_name(), "host-only");
            assert!(request.validate_for_role(role).is_ok());
            assert!(request.validate_for_access(role.as_str()).is_ok());

            let encoded = serde_json::to_value(request).unwrap();
            assert_eq!(
                encoded,
                json!({
                    "mode": "host-only",
                    "role": role.as_str(),
                    "grantVersion": 7
                })
            );
            assert_eq!(
                serde_json::from_value::<ShellNetworkRequestV1>(encoded).unwrap(),
                request
            );
        }
    }

    #[test]
    fn shell_network_v1_rejects_unverified_modes_zero_version_role_mismatch_and_unknown_fields() {
        assert!(ShellNetworkRequestV1::host_only(ShellNetworkRole::ReadOnly, 0).is_err());
        for switches in [
            NetworkSwitches::DISABLED,
            NetworkMode::InternetOnly.switches(),
            NetworkMode::InternetAndHost.switches(),
            NetworkSwitches {
                egress_default: false,
                ingress_default: true,
                host_loopback: false,
            },
            NetworkSwitches {
                egress_default: false,
                ingress_default: true,
                host_loopback: true,
            },
            NetworkSwitches {
                egress_default: true,
                ingress_default: true,
                host_loopback: false,
            },
            NetworkSwitches {
                egress_default: true,
                ingress_default: true,
                host_loopback: true,
            },
        ] {
            assert!(
                ShellNetworkRequestV1::from_verified_switches(
                    switches,
                    ShellNetworkRole::ReadOnly,
                    1
                )
                .is_err()
            );
        }

        let ro = ShellNetworkRequestV1::host_only(ShellNetworkRole::ReadOnly, 1).unwrap();
        assert!(
            ro.validate_for_role(ShellNetworkRole::WorkspaceWrite)
                .is_err()
        );
        assert!(ro.validate_for_access("workspace-write").is_err());
        assert!(ro.validate_for_access("git").is_err());

        for bad in [
            json!({"mode": "disabled", "role": "read-only", "grantVersion": 1}),
            json!({"mode": "internet-only", "role": "read-only", "grantVersion": 1}),
            json!({"mode": "internet-and-host", "role": "read-only", "grantVersion": 1}),
            json!({"mode": "custom", "role": "read-only", "grantVersion": 1}),
            json!({"mode": "host-only", "role": "git", "grantVersion": 1}),
            json!({"mode": "host-only", "role": "read-only"}),
            json!({"mode": "host-only", "role": "read-only", "grantVersion": 1, "proxy": "http://127.0.0.1:8080"}),
            json!({"mode": "host-only", "role": "read-only", "grantVersion": 1, "allow": ["127.0.0.1"]}),
        ] {
            assert!(
                serde_json::from_value::<ShellNetworkRequestV1>(bad.clone()).is_err(),
                "{bad}"
            );
        }

        let zero_version: ShellNetworkRequestV1 = serde_json::from_value(json!({
            "mode": "host-only",
            "role": "read-only",
            "grantVersion": 0
        }))
        .unwrap();
        assert!(zero_version.validate_for_access("read-only").is_err());
    }
}
