use crate::error::{WorkspaceError, WorkspaceResult};
use crate::model::{MAX_GLOB_PATTERN_CHARS, MAX_GLOB_PATTERNS};
use crate::path::ProjectPath;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

pub(crate) struct ProjectFilter {
    include: Option<GlobSet>,
    exclude: Option<GlobSet>,
    include_prefixes: Vec<IncludePrefix>,
    excluded_subtrees: Option<GlobSet>,
    exclude_all: bool,
    extensions: Vec<String>,
    prefixes: Vec<String>,
}

struct IncludePrefix {
    literal: String,
    exact: bool,
}

impl ProjectFilter {
    pub(crate) fn compile(
        extensions: &[String],
        path_prefixes: &[String],
        include_globs: &[String],
        exclude_globs: &[String],
    ) -> WorkspaceResult<Self> {
        if extensions.len() > 100 || path_prefixes.len() > 100 {
            return Err(WorkspaceError::denied(
                "At most 100 extension or path-prefix filters are allowed.",
            ));
        }
        let extensions = extensions
            .iter()
            .map(|extension| {
                if extension.is_empty() || extension.len() > 30 {
                    return Err(WorkspaceError::denied(
                        "Extensions must contain 1 through 30 characters.",
                    ));
                }
                let normalized = if extension.starts_with('.') {
                    extension.to_ascii_lowercase()
                } else {
                    format!(".{}", extension.to_ascii_lowercase())
                };
                Ok(normalized)
            })
            .collect::<WorkspaceResult<Vec<_>>>()?;
        let prefixes = path_prefixes
            .iter()
            .map(|prefix| {
                if prefix.is_empty() || prefix.len() > MAX_GLOB_PATTERN_CHARS {
                    return Err(WorkspaceError::denied(
                        "Path prefixes must contain 1 through 1000 characters.",
                    ));
                }
                let path = ProjectPath::parse(prefix)?;
                Ok(path.portable().trim_end_matches('/').to_owned())
            })
            .collect::<WorkspaceResult<Vec<_>>>()?;
        let includes = normalize_patterns(include_globs)?;
        let excludes = normalize_patterns(exclude_globs)?;
        let include_prefixes = includes
            .iter()
            .map(|pattern| {
                let end = pattern.find(['*', '?', '[', ']', '{', '}']);
                IncludePrefix {
                    literal: pattern[..end.unwrap_or(pattern.len())].to_owned(),
                    exact: end.is_none(),
                }
            })
            .collect();
        // A trailing /** excludes every descendant of any directory matched by
        // its prefix. Other exclusions cannot safely justify pruning a subtree.
        let excluded_subtrees = excludes
            .iter()
            .filter_map(|pattern| pattern.strip_suffix("/**"))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        Ok(Self {
            include: compile_patterns(&includes)?,
            exclude: compile_patterns(&excludes)?,
            include_prefixes,
            excluded_subtrees: compile_patterns(&excluded_subtrees)?,
            exclude_all: excludes.iter().any(|pattern| pattern == "**"),
            extensions,
            prefixes,
        })
    }

    /// False proves that no descendant can match. Unknown wildcard suffixes
    /// stay eligible; matching a directory alone never excludes its children.
    pub(crate) fn may_match_descendant(&self, directory: &str) -> bool {
        if self.exclude_all {
            return false;
        }
        if self.prefixes.is_empty()
            && self.include_prefixes.is_empty()
            && self.excluded_subtrees.is_none()
        {
            return true;
        }
        let directory = directory.trim_end_matches('/');
        let descendant_prefix = if directory == "." {
            String::new()
        } else {
            format!("{directory}/")
        };
        if !self.prefixes.is_empty()
            && !self.prefixes.iter().any(|prefix| {
                prefix == "."
                    || prefix == directory
                    || prefix.starts_with(&descendant_prefix)
                    || directory
                        .strip_prefix(prefix)
                        .is_some_and(|suffix| suffix.starts_with('/'))
            })
        {
            return false;
        }
        if !self.include_prefixes.is_empty()
            && !self.include_prefixes.iter().any(|prefix| {
                prefix.literal.starts_with(&descendant_prefix)
                    || (!prefix.exact && descendant_prefix.starts_with(&prefix.literal))
            })
        {
            return false;
        }
        // '.' is the virtual project root, not a component of candidate paths.
        if directory != "."
            && let Some(excluded) = &self.excluded_subtrees
        {
            let mut ancestor = directory;
            loop {
                if excluded.is_match(ancestor) {
                    return false;
                }
                let Some((parent, _)) = ancestor.rsplit_once('/') else {
                    break;
                };
                ancestor = parent;
            }
        }
        true
    }

    pub(crate) fn matches_path(&self, portable_path: &str) -> bool {
        let portable_path = portable_path.trim_end_matches('/');
        let prefix_match = self.prefixes.is_empty()
            || self.prefixes.iter().any(|prefix| {
                prefix == "."
                    || portable_path == prefix
                    || portable_path
                        .strip_prefix(prefix)
                        .is_some_and(|suffix| suffix.starts_with('/'))
            });
        prefix_match
            && self
                .include
                .as_ref()
                .is_none_or(|patterns| patterns.is_match(portable_path))
            && !self
                .exclude
                .as_ref()
                .is_some_and(|patterns| patterns.is_match(portable_path))
    }

    pub(crate) fn matches_extension(&self, name: &str) -> bool {
        if self.extensions.is_empty() {
            return true;
        }
        let extension = name
            .rfind('.')
            .map(|index| name[index..].to_ascii_lowercase())
            .unwrap_or_default();
        self.extensions.contains(&extension)
    }
}

fn compile_patterns(patterns: &[String]) -> WorkspaceResult<Option<GlobSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .backslash_escape(false)
            .build()
            .map_err(|_| WorkspaceError::denied("A project glob pattern is invalid."))?;
        builder.add(glob);
    }
    builder
        .build()
        .map(Some)
        .map_err(|_| WorkspaceError::denied("A project glob pattern is invalid."))
}

fn normalize_patterns(patterns: &[String]) -> WorkspaceResult<Vec<String>> {
    if patterns.len() > MAX_GLOB_PATTERNS {
        return Err(WorkspaceError::denied(format!(
            "At most {MAX_GLOB_PATTERNS} glob patterns are allowed."
        )));
    }
    patterns
        .iter()
        .map(|pattern| normalize_glob(pattern))
        .collect()
}

fn normalize_glob(pattern: &str) -> WorkspaceResult<String> {
    if pattern.is_empty() || pattern.len() > MAX_GLOB_PATTERN_CHARS {
        return Err(WorkspaceError::denied(format!(
            "Glob patterns must contain 1 through {MAX_GLOB_PATTERN_CHARS} characters."
        )));
    }
    if pattern.chars().any(char::is_control) {
        return Err(WorkspaceError::denied(
            "Glob patterns must not contain control characters.",
        ));
    }
    let portable = pattern.replace('\\', "/");
    let portable = portable.strip_prefix("./").unwrap_or(&portable);
    if portable.starts_with('/')
        || portable.starts_with("//")
        || portable
            .as_bytes()
            .get(1)
            .is_some_and(|second| *second == b':')
        || portable.split('/').any(|segment| segment == "..")
    {
        return Err(WorkspaceError::denied(
            "Glob patterns must be project-relative and must not traverse parents.",
        ));
    }
    Ok(portable.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_recursive_braces_and_excludes() {
        let filter = ProjectFilter::compile(
            &[],
            &[],
            &["src/**/*.{ts,vue}".to_owned()],
            &["**/*.test.ts".to_owned()],
        )
        .unwrap();
        assert!(filter.matches_path("src/main.ts"));
        assert!(filter.matches_path("src/ui/App.vue"));
        assert!(!filter.matches_path("src/main.test.ts"));
        assert!(!filter.matches_path("README.md"));
    }

    #[test]
    fn subtree_pruning_is_conservative_for_globs_and_prefixes() {
        let cases: &[&[&str]] = &[
            &[],
            &["src/**"],
            &["src/file.rs"],
            &["src"],
            &["**"],
            &["s*/**"],
            &["src?/file.rs"],
            &["{src,src2}/**"],
            &["**/*.rs"],
            &["src/[ab]*/**"],
            &["**/cache/**"],
            &["文/**"],
            &["src/**", "src2/**"],
            &["./src\\**"],
            &["src/{a,cache}/**"],
            &["src/**/cache/**"],
            &["**/**"],
            &["src/**/file.rs"],
            &["[!s]*/**"],
            &["src/**/*.test.rs"],
        ];
        let segments = ["src", "src2", "a", "b", "cache", "文"];
        let mut directories = vec![String::new()];
        for first in segments {
            directories.push(first.to_owned());
            for second in segments {
                directories.push(format!("{first}/{second}"));
                for third in segments {
                    directories.push(format!("{first}/{second}/{third}"));
                }
            }
        }
        let paths = directories
            .iter()
            .flat_map(|directory| {
                ["file.rs", "file.test.rs", "other.txt"].map(|name| {
                    if directory.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{directory}/{name}")
                    }
                })
            })
            .collect::<Vec<_>>();
        for include in cases {
            for exclude in cases {
                let includes = include
                    .iter()
                    .map(|value| (*value).to_owned())
                    .collect::<Vec<_>>();
                let excludes = exclude
                    .iter()
                    .map(|value| (*value).to_owned())
                    .collect::<Vec<_>>();
                let filter = ProjectFilter::compile(&[], &[], &includes, &excludes).unwrap();
                for path in &paths {
                    if !filter.matches_path(path) {
                        continue;
                    }
                    assert!(
                        filter.may_match_descendant("."),
                        "root containing {path}, includes={include:?}, excludes={exclude:?}"
                    );
                    let mut ancestor = path.as_str();
                    while let Some((parent, _)) = ancestor.rsplit_once('/') {
                        assert!(
                            filter.may_match_descendant(parent),
                            "pruned {parent} containing {path}, includes={include:?}, excludes={exclude:?}"
                        );
                        ancestor = parent;
                    }
                }
            }
        }
        let filter = ProjectFilter::compile(&[], &["src/a".to_owned()], &[], &[]).unwrap();
        for directory in [".", "src", "src/a", "src/a/cache"] {
            assert!(filter.may_match_descendant(directory));
        }
        for directory in ["src2", "src/ab", "src/b"] {
            assert!(!filter.may_match_descendant(directory));
        }
    }

    #[test]
    fn only_complete_subtree_exclusions_prune_descendants() {
        let filter = ProjectFilter::compile(&[], &[], &[], &["src".to_owned()]).unwrap();
        assert!(!filter.matches_path("src"));
        assert!(filter.may_match_descendant("src"));
        let filter = ProjectFilter::compile(&[], &[], &[], &["**/cache/**".to_owned()]).unwrap();
        assert!(!filter.may_match_descendant("cache"));
        assert!(!filter.may_match_descendant("src/cache/nested"));
        assert!(filter.may_match_descendant("src/cache2"));
        let filter = ProjectFilter::compile(&[], &[], &["src/file.rs".to_owned()], &[]).unwrap();
        assert!(filter.may_match_descendant("src"));
        assert!(!filter.may_match_descendant("src/nested"));
        assert!(!filter.may_match_descendant("src2"));
    }

    #[test]
    fn rejects_parent_globs() {
        assert!(ProjectFilter::compile(&[], &[], &["../**".to_owned()], &[]).is_err());
    }
}
