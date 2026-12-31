//! Pure model of ProcessContainer defaults, without egress rules or a proxy.
//! These types describe a selection. They grant no access and have no wire format.

/// Shell roles are authorized independently for network access.
/// Controlled Git, health checks and tool discovery are never represented here.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ShellNetworkRole {
    ReadOnly,
    WorkspaceWrite,
}

impl ShellNetworkRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
        }
    }
}

/// The three independent settings, in SDK order. False means deny.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NetworkSwitches {
    pub egress_default: bool,
    pub ingress_default: bool,
    pub host_loopback: bool,
}

impl NetworkSwitches {
    pub const DISABLED: Self = Self {
        egress_default: false,
        ingress_default: false,
        host_loopback: false,
    };

    pub const HOST_ONLY: Self = Self {
        egress_default: false,
        ingress_default: false,
        host_loopback: true,
    };

    pub const fn is_disabled(self) -> bool {
        !self.egress_default && !self.ingress_default && !self.host_loopback
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NetworkMode {
    #[default]
    Disabled,
    HostOnly,
    InternetOnly,
    InternetAndHost,
    Custom(NetworkSwitches),
}

/// With these defaults, private outbound also requires private inbound.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrivateNetwork {
    Denied,
    InboundOnly,
    Bidirectional,
}

/// Requested directions only. Actual enforcement depends on Windows and MXC.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NetworkPreview {
    pub internet_outbound: bool,
    pub private_network: PrivateNetwork,
    /// The host loopback request covers both directions, without a port limit.
    pub host_loopback: bool,
}

impl NetworkMode {
    pub fn switches(self) -> NetworkSwitches {
        if let Self::Custom(switches) = self {
            return switches;
        }
        NetworkSwitches {
            egress_default: matches!(self, Self::InternetOnly | Self::InternetAndHost),
            ingress_default: false,
            host_loopback: matches!(self, Self::HostOnly | Self::InternetAndHost),
        }
    }
}

impl NetworkSwitches {
    /// Canonicalize a saved selection without changing any of its settings.
    pub fn mode(self) -> NetworkMode {
        match (
            self.egress_default,
            self.ingress_default,
            self.host_loopback,
        ) {
            (false, false, false) => NetworkMode::Disabled,
            (false, false, true) => NetworkMode::HostOnly,
            (true, false, false) => NetworkMode::InternetOnly,
            (true, false, true) => NetworkMode::InternetAndHost,
            (_, true, _) => NetworkMode::Custom(self),
        }
    }

    pub fn preview(self) -> NetworkPreview {
        NetworkPreview {
            internet_outbound: self.egress_default,
            private_network: match (self.egress_default, self.ingress_default) {
                (_, false) => PrivateNetwork::Denied,
                (false, true) => PrivateNetwork::InboundOnly,
                (true, true) => PrivateNetwork::Bidirectional,
            },
            host_loopback: self.host_loopback,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_deny_all_three_directions() {
        let disabled = NetworkSwitches {
            egress_default: false,
            ingress_default: false,
            host_loopback: false,
        };
        assert_eq!(NetworkSwitches::default(), disabled);
        assert_eq!(NetworkSwitches::DISABLED, disabled);
        assert!(NetworkSwitches::DISABLED.is_disabled());
        assert!(!NetworkSwitches::HOST_ONLY.is_disabled());
        assert_eq!(NetworkMode::HostOnly.switches(), NetworkSwitches::HOST_ONLY);
        assert_eq!(NetworkMode::default(), NetworkMode::Disabled);
        assert_eq!(NetworkMode::default().switches(), disabled);
        assert_eq!(ShellNetworkRole::ReadOnly.as_str(), "read-only");
        assert_eq!(ShellNetworkRole::WorkspaceWrite.as_str(), "workspace-write");
        assert!(ShellNetworkRole::ReadOnly < ShellNetworkRole::WorkspaceWrite);
    }

    #[test]
    fn all_eight_selections_preserve_the_requested_switches_and_directions() {
        use NetworkMode::*;
        use PrivateNetwork::*;

        // Egress, ingress, host loopback. None denotes a custom-only selection.
        for (bits, preset, internet_outbound, private_network, host_loopback) in [
            (0b000, Some(Disabled), false, Denied, false),
            (0b001, Some(HostOnly), false, Denied, true),
            (0b010, None, false, InboundOnly, false),
            (0b011, None, false, InboundOnly, true),
            (0b100, Some(InternetOnly), true, Denied, false),
            (0b101, Some(InternetAndHost), true, Denied, true),
            (0b110, None, true, Bidirectional, false),
            (0b111, None, true, Bidirectional, true),
        ] {
            let switches = NetworkSwitches {
                egress_default: bits & 0b100 != 0,
                ingress_default: bits & 0b010 != 0,
                host_loopback: bits & 0b001 != 0,
            };
            let mode = preset.unwrap_or(Custom(switches));
            assert_eq!(mode.switches(), switches, "{bits:03b}");
            assert_eq!(Custom(switches).switches(), switches, "{bits:03b}");
            assert_eq!(switches.mode(), mode, "{bits:03b}");
            assert_eq!(
                switches.preview(),
                NetworkPreview {
                    internet_outbound,
                    private_network,
                    host_loopback,
                },
                "{bits:03b}"
            );
        }
    }
}
