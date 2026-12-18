use crate::error::{WorkspaceError, WorkspaceResult};
use std::ffi::OsStr;
use std::path::{Component, Path};

const RESERVED_NAMESPACES: [&str; 3] = [".git", ".godot", ".forgemcp"];
const RESERVED_INTERNAL_PREFIXES: [&str; 1] = [".forgemcp-txn-"];

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ProjectPath {
    segments: Vec<String>,
}

impl ProjectPath {
    pub fn parse(input: &str) -> WorkspaceResult<Self> {
        Self::parse_internal(input, false)
    }

    pub(crate) fn parse_with_reserved(input: &str) -> WorkspaceResult<Self> {
        Self::parse_internal(input, true)
    }

    fn parse_internal(input: &str, allow_reserved: bool) -> WorkspaceResult<Self> {
        if input.contains('\0') {
            return Err(WorkspaceError::denied(
                "Paths may not contain NUL characters.",
            ));
        }
        if Path::new(input).is_absolute() || looks_like_windows_absolute(input) {
            return Err(WorkspaceError::denied(
                "Absolute paths are forbidden; use a project-relative path.",
            ));
        }

        let portable = input.replace('\\', "/");
        let mut segments = Vec::new();
        for segment in portable.split('/') {
            if segment.is_empty() || segment == "." {
                continue;
            }
            if segment == ".." {
                return Err(WorkspaceError::denied("Path escapes the project root."));
            }
            validate_segment(segment)?;
            let reserved_namespace = RESERVED_NAMESPACES
                .iter()
                .any(|reserved| segment.eq_ignore_ascii_case(reserved));
            if is_internal_reserved_segment(segment) || (!allow_reserved && reserved_namespace) {
                return Err(WorkspaceError::denied(format!(
                    "Reserved project namespace is not accessible: {}",
                    segment.to_ascii_lowercase()
                )));
            }
            segments.push(segment.to_owned());
        }
        Ok(Self { segments })
    }

    pub(crate) fn segments(&self) -> &[String] {
        &self.segments
    }

    pub fn portable(&self) -> String {
        if self.segments.is_empty() {
            ".".to_owned()
        } else {
            self.segments.join("/")
        }
    }

    pub(crate) fn parent_and_leaf(&self) -> WorkspaceResult<(Self, &str)> {
        let Some((leaf, parents)) = self.segments.split_last() else {
            return Err(WorkspaceError::denied(
                "The project root is not a regular file.",
            ));
        };
        Ok((
            Self {
                segments: parents.to_vec(),
            },
            leaf,
        ))
    }
}

pub(crate) fn is_internal_reserved_segment(segment: &str) -> bool {
    RESERVED_INTERNAL_PREFIXES.iter().any(|prefix| {
        segment
            .get(..prefix.len())
            .is_some_and(|value| value.eq_ignore_ascii_case(prefix))
    })
}

fn looks_like_windows_absolute(input: &str) -> bool {
    let bytes = input.as_bytes();
    input.starts_with('\\')
        || input.starts_with('/')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

fn validate_segment(segment: &str) -> WorkspaceResult<()> {
    if segment.chars().any(|character| {
        character <= '\u{1f}' || matches!(character, '<' | '>' | '"' | '|' | '?' | '*')
    }) {
        return Err(WorkspaceError::denied(
            "Control characters and Windows wildcard characters are forbidden in paths.",
        ));
    }
    if segment.contains(':') {
        return Err(WorkspaceError::denied(
            "Windows drive-relative paths and NTFS alternate data streams are forbidden.",
        ));
    }
    if segment.ends_with('.') || segment.ends_with(' ') {
        return Err(WorkspaceError::denied(
            "Path segments ending in a dot or space are forbidden.",
        ));
    }
    let stem = segment.split('.').next().unwrap_or(segment);
    let lower = stem.to_ascii_lowercase();
    let reserved = matches!(
        lower.as_str(),
        "con" | "prn" | "aux" | "nul" | "clock$" | "conin$" | "conout$"
    ) || lower.strip_prefix("com").is_some_and(|suffix| {
        matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
    }) || lower.strip_prefix("lpt").is_some_and(|suffix| {
        matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
    });
    if reserved {
        return Err(WorkspaceError::denied(format!(
            "Reserved Windows device path is forbidden: {segment}"
        )));
    }
    if Path::new(segment)
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
        || OsStr::new(segment).is_empty()
    {
        return Err(WorkspaceError::denied("The project path is invalid."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_portable_relative_paths() {
        assert_eq!(
            ProjectPath::parse("./src\\main.rs").unwrap().portable(),
            "src/main.rs"
        );
        assert_eq!(ProjectPath::parse(".").unwrap().portable(), ".");
    }

    #[test]
    fn rejects_escape_reserved_ads_and_devices() {
        for input in [
            "../outside",
            "/outside",
            "C:relative",
            "src/file:stream",
            ".git/config",
            "nested/.godot/cache",
            ".forgemcp-txn-1234-000-new",
            "nested/.ForgeMCP-Txn-1234-000-old",
            "CON.txt",
            "name. ",
        ] {
            assert!(ProjectPath::parse(input).is_err(), "{input}");
        }
        assert!(ProjectPath::parse_with_reserved(".forgemcp-txn-1234-000-new").is_err());
    }
}
