//! Private Core → MXC helper contract. Never accepted as an MCP tool argument.
use serde::{Deserialize, Serialize};

pub const MAX_SETUP_BYTES: usize = 16 * 1024;
pub const MAX_BINDINGS_BYTES: usize = 16 * 1024;
pub const BUILT_INS: &[&str] = &[
    "android-gradle",
    "node-npm",
    "go",
    "rust-cargo",
    "python-pip",
];

// Only the helper (and synthetic tests) materialize sources. Keep script bytes
// separate from the identifier list so the controller need not link them.
fn source(id: &str) -> Option<&'static str> {
    Some(match id {
        "android-gradle" => concat!(
            "$agentSource = @'\n",
            include_str!("../../../scripts/windows/environments/MxcRealPath.java"),
            "\n'@\n",
            include_str!("../../../scripts/windows/environments/android-gradle.ps1")
        ),
        "node-npm" => include_str!("../../../scripts/windows/environments/node-npm.ps1"),
        "go" => include_str!("../../../scripts/windows/environments/go.ps1"),
        "rust-cargo" => include_str!("../../../scripts/windows/environments/rust-cargo.ps1"),
        "python-pip" => concat!(
            "$venvSource = @'\n",
            include_str!("../../../scripts/windows/environments/private_venv.py"),
            "\n'@\n",
            include_str!("../../../scripts/windows/environments/python-pip.ps1")
        ),
        _ => return None,
    })
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ToolSetup {
    BuiltIn { ids: Vec<String> },
    Append { ids: Vec<String>, snapshot: String },
    Exclusive { snapshot: String },
    Legacy { snapshot: String },
}

pub fn validate_snapshot(script: &str) -> Result<(), &'static str> {
    if script.len() > MAX_SETUP_BYTES || script.trim().is_empty() || script.contains('\0') {
        return Err("Expected a nonempty UTF-8 setup snapshot up to 16 KiB.");
    }
    Ok(())
}

impl ToolSetup {
    pub fn ids(&self) -> &[String] {
        match self {
            Self::BuiltIn { ids } | Self::Append { ids, .. } => ids,
            Self::Exclusive { .. } | Self::Legacy { .. } => &[],
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        let ids = self.ids();
        if ids.len() > BUILT_INS.len()
            || ids
                .iter()
                .enumerate()
                .any(|(i, id)| !BUILT_INS.contains(&id.as_str()) || ids[..i].contains(id))
        {
            return Err("Unknown or duplicate built-in environment.");
        }
        match self {
            Self::BuiltIn { .. } if ids.is_empty() => Err("Missing built-in environment."),
            Self::BuiltIn { .. } => Ok(()),
            Self::Append { snapshot, .. }
            | Self::Exclusive { snapshot }
            | Self::Legacy { snapshot } => validate_snapshot(snapshot),
        }
    }

    /// One bounded variable per step, at most one step per shipped profile
    /// and one snapshot. No script is embedded in another script or argv.
    pub fn step_environment(&self) -> Result<Vec<(String, String)>, &'static str> {
        self.validate()?;
        let mut names = self.ids().to_vec();
        let mut vars = Vec::with_capacity(names.len() + 2);
        for (i, id) in names.iter().enumerate() {
            let script = source(id).ok_or("Missing built-in environment script.")?;
            validate_snapshot(script)?;
            vars.push((format!("FORGEMCP_STEP_{i}"), script.to_owned()));
        }
        if let Self::Append { snapshot, .. }
        | Self::Exclusive { snapshot }
        | Self::Legacy { snapshot } = self
        {
            vars.push((format!("FORGEMCP_STEP_{}", names.len()), snapshot.clone()));
            names.push(
                if matches!(self, Self::Legacy { .. }) {
                    "legacy"
                } else {
                    "custom"
                }
                .into(),
            );
        }
        vars.push(("FORGEMCP_TOOL_SETUP".into(), names.join(",")));
        Ok(vars)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn setup_rejects_ambiguous_steps_and_invalid_data() {
        for input in [
            json!({"mode":"built-in", "ids":[]}),
            json!({"mode":"append", "ids":["go","go"], "snapshot":"#"}),
            json!({"mode":"append", "ids":["unknown"], "snapshot":"#"}),
            json!({"mode":"built-in", "ids":["go"], "snapshot":"#"}),
            json!({"mode":"exclusive", "ids":["go"], "snapshot":"#"}),
            json!({"mode":"legacy", "snapshot":"\0"}),
            json!({"mode":"exclusive", "snapshot":" "}),
            json!({"mode":"append", "ids":[], "snapshot":"x".repeat(MAX_SETUP_BYTES+1)}),
            json!({"mode":"future", "ids":["go"]}),
        ] {
            if let Ok(setup) = serde_json::from_value::<ToolSetup>(input) {
                assert!(setup.step_environment().is_err());
            }
        }
    }

    #[test]
    fn all_profiles_and_a_full_snapshot_fit_independently() {
        let snapshot = "\u{1}".repeat(MAX_SETUP_BYTES);
        let setup = ToolSetup::Append {
            ids: BUILT_INS.iter().map(|id| id.to_string()).collect(),
            snapshot: snapshot.clone(),
        };
        let wire = serde_json::to_vec(&setup).unwrap();
        // Even six-byte JSON escapes leave space in the bounded launch frame.
        assert!(wire.len() < 100 * 1024);
        assert_eq!(serde_json::from_slice::<ToolSetup>(&wire).unwrap(), setup);
        let vars = setup.step_environment().unwrap();
        assert_eq!(vars.len(), BUILT_INS.len() + 2);
        assert!(vars[0].1.contains("public final class MxcRealPath"));
        assert_eq!(vars[BUILT_INS.len()].1, snapshot);
        assert_eq!(
            vars.last().unwrap().1,
            format!("{},custom", BUILT_INS.join(","))
        );
    }
}
