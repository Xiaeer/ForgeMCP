#![forbid(unsafe_code)]

pub mod shell_network;
pub mod shell_network_request;
pub mod tool_setup;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

const TOOL_CATALOG_JSON: &str = include_str!("tool-catalog.json");

pub const MULTI_PROJECT_INSTRUCTIONS: &str = concat!(
    "Select a registered project alias explicitly for every project-scoped tool call. ",
    "Never provide or request an absolute project path. Operate only inside the selected project ",
    "capability root, and do not reuse project-scoped results for another project."
);

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCatalog {
    pub format_version: u32,
    pub tools: BTreeMap<String, ToolContract>,
    pub modes: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolContract {
    pub title: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    pub annotations: Value,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

pub fn load_tool_catalog() -> Result<ToolCatalog, serde_json::Error> {
    serde_json::from_str(TOOL_CATALOG_JSON)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_expected_tool_surfaces() {
        let catalog = load_tool_catalog().expect("the current tool catalog must be valid JSON");
        let expected = [
            ("gateway-edit", 19),
            ("gateway-read-only", 9),
            ("gateway-sandboxed-exec", 28),
        ];
        for (mode, count) in expected {
            assert_eq!(catalog.modes[mode].len(), count, "{mode}");
        }
        assert_eq!(catalog.modes.len(), expected.len());
        assert_eq!(catalog.tools.len(), 28);
    }

    #[test]
    fn execution_contract_uses_only_generic_shell_entrypoints() {
        let catalog = load_tool_catalog().expect("the current tool catalog must be valid JSON");
        for removed in [
            "start_project_command",
            "start_project_shell",
            "start_project_shell_write",
            "execute_project_command",
            "execute_project_profile",
            "list_project_command_profiles",
            "list_project_tasks",
            "get_workspace_capabilities",
            "inspect_project_workspace",
        ] {
            assert!(!catalog.tools.contains_key(removed), "{removed}");
        }

        let sandboxed = &catalog.modes["gateway-sandboxed-exec"];
        for name in [
            "git_status",
            "git_diff",
            "git_stage",
            "git_unstage",
            "git_commit",
        ] {
            assert!(
                sandboxed.iter().any(|candidate| candidate == name),
                "{name}"
            );
        }

        for name in ["execute_project_shell", "execute_project_shell_write"] {
            let schema = &catalog.tools[name].input_schema;
            assert_eq!(schema["additionalProperties"], false, "{name}");
            let required = schema["required"].as_array().expect("required fields");
            assert!(
                !required.iter().any(|field| field == "network"),
                "{name} must keep network optional so omission stays offline"
            );
            let network = schema["properties"]
                .get("network")
                .expect("PC5 optional Shell network grant reference");
            assert_eq!(network["type"], serde_json::json!(["string", "null"]));
            let pattern = network["pattern"]
                .as_str()
                .expect("network reference must be pattern-constrained");
            assert!(pattern.starts_with("^sn1:"));
            assert!(pattern.contains(":host-only:v[1-9][0-9]*$"));
            let mode = &schema["properties"]["executionMode"];
            assert_eq!(mode["default"], "wait", "{name}");
            assert_eq!(mode["enum"], serde_json::json!(["wait", "background"]));
            assert!(
                catalog.tools[name].input_schema["properties"]
                    .get("expectedWorkspaceRevision")
                    .is_none(),
                "{name}"
            );
        }
    }

    #[test]
    fn catalog_contains_only_current_tool_contract_data() {
        let catalog = load_tool_catalog().expect("the current tool catalog must be valid JSON");
        assert_eq!(catalog.format_version, 3);
        assert!(
            catalog
                .tools
                .values()
                .all(|tool| tool.output_schema.is_some()),
            "every tool must publish an output schema"
        );
        assert!(!MULTI_PROJECT_INSTRUCTIONS.is_empty());
        for (mode, names) in &catalog.modes {
            let mut unique = std::collections::BTreeSet::new();
            for name in names {
                assert!(catalog.tools.contains_key(name), "{mode}: {name}");
                assert!(unique.insert(name), "duplicate {name} in {mode}");
            }
        }
        let referenced = catalog
            .modes
            .values()
            .flatten()
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(referenced.len(), catalog.tools.len());
    }
}
